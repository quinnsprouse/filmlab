use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use objc2::Message;

use filmlab_engine::gpu::{Block, Program, ReadInto, Words};
use rayon::prelude::*;

const SHADER: &str = concat!(include_str!("film.wgsl"), "\n", include_str!("darkroom.wgsl"), "\n", include_str!("develop.wgsl"));
const PARAMS_SLOT: u64 = 512;
const PARAMS_MIN_BYTES: u64 = 352;
const BIND_GROUP_CAP: usize = 256;
const SPARE: usize = 1;
const SPARE_MAX_BYTES: u64 = 16 << 20;
// uploads smaller than this (the tables, dust and taps) go through queue.write_buffer
const STAGED: usize = 1 << 20;
const SLICE: Duration = Duration::from_millis(2);
const STALL: Duration = Duration::from_secs(10);
const STORAGE: [u32; 15] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
const WRITABLE: [u32; 4] = [2, 7, 9, 11];

fn is_static_table(id: &str) -> bool {
    matches!(
        id,
        "log2"
            | "exp2"
            | "base"
            | "tone"
            | "consts"
            | "knee"
            | "domain"
            | "cos"
            | "transfer"
            | "dwg"
            | "mask"
            | "domain index"
            | "base index"
            | "transfer index"
    )
}

type BindKey = (u64, [u64; STORAGE.len()]);

struct Stored {
    id: u64,
    buffer: wgpu::Buffer,
    words: usize,
    holds: Option<String>,
    static_writes: HashSet<(usize, String)>,
}

struct Upload {
    buffer: wgpu::Buffer,
    after: wgpu::SubmissionIndex,
}

#[derive(Default)]
struct Store {
    next_id: u64,
    order: Vec<String>,
    buffers: HashMap<String, Stored>,
    bind_groups: HashMap<BindKey, wgpu::BindGroup>,
    // why: a frame-sized buffer freed by one render (an edit's old scene and texture, an export band's) is the size
    // the next one asks for; reusing it skips Metal's allocation and wgpu's zero fill. trim and reset drop them
    spare: Vec<wgpu::Buffer>,
    // why: a frame-sized upload (an edit's scene) is past the spare cap, but the next edit's scene is its size, and a
    // buffer it was mapped into before skips wgpu's zero fill of the whole frame on the CPU; only one is held, till trim
    refill: Option<wgpu::Buffer>,
    params: Option<(u64, wgpu::Buffer, u64)>,
    params_staging: Vec<u8>,
    staging: Option<(wgpu::Buffer, u64)>,
    upload: Option<Upload>,
}

impl Store {
    fn touch(&mut self, name: &str) {
        if self.order.last().is_some_and(|last| last == name) {
            return;
        }
        if let Some(index) = self.order.iter().position(|key| key == name) {
            self.order[index..].rotate_left(1);
        } else if kept(name.split(':').next().unwrap_or("")).is_some() {
            self.order.push(name.to_owned());
        }
    }

    fn alloc_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    fn evict_binds(&mut self, id: u64) {
        self.bind_groups.retain(|(params_id, ids), _| *params_id != id && !ids.contains(&id));
    }

    fn free(&mut self, buffer: wgpu::Buffer) {
        if buffer.size() > SPARE_MAX_BYTES {
            if buffer.usage().contains(wgpu::BufferUsages::MAP_WRITE) {
                self.refill.replace(buffer).inspect(wgpu::Buffer::destroy);
            } else {
                buffer.destroy();
            }
            return;
        }
        self.spare.push(buffer);
        let mut total: u64 = self.spare.iter().map(wgpu::Buffer::size).sum();
        while self.spare.len() > SPARE || total > SPARE_MAX_BYTES {
            let gone = self.spare.remove(0);
            total = total.saturating_sub(gone.size());
            gone.destroy();
        }
    }

    fn reuse(&mut self, bytes: u64, usage: wgpu::BufferUsages) -> Option<wgpu::Buffer> {
        if self.refill.as_ref().is_some_and(|b| fits(b, bytes, usage)) {
            return self.refill.take();
        }
        let at = self.spare.iter().enumerate().filter(|(_, b)| fits(b, bytes, usage)).min_by_key(|(_, b)| b.size()).map(|(k, _)| k)?;
        Some(self.spare.remove(at))
    }
}

fn fits(buffer: &wgpu::Buffer, bytes: u64, usage: wgpu::BufferUsages) -> bool {
    buffer.usage() == usage && buffer.size() >= bytes && buffer.size() <= bytes + bytes / 2
}

// why: `keep:` images (a slider's image from before its own stage, re-run as the slider moves) live while one is
// dragged and go with trim once work settles; two can be kept, so one slider's doesn't evict another's
fn kept(kind: &str) -> Option<usize> {
    match kind {
        "scene" => Some(3),
        "lut" => Some(16),
        "phys" => Some(6),
        "tex" => Some(4),
        "keep" => Some(18),
        "dev" => Some(16),
        _ => None,
    }
}

// why: one film program runs at a time, from upload through readback; a thumbnail's, a neighbour's or an export
// band's program waits while one someone is looking at waits, rather than racing it for the store
#[derive(Default)]
struct Turns {
    state: Mutex<Waiting>,
    changed: std::sync::Condvar,
}

#[derive(Default)]
struct Waiting {
    busy: bool,
    urgent: usize,
}

struct Turn<'a>(&'a Turns);

impl Turns {
    fn take(&self, urgent: bool) -> Option<Turn<'_>> {
        let mut state = self.state.lock().ok()?;
        state.urgent += usize::from(urgent);
        while state.busy || (!urgent && state.urgent > 0) {
            state = self.changed.wait(state).ok()?;
        }
        state.urgent -= usize::from(urgent);
        state.busy = true;
        Some(Turn(self))
    }
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        if let Ok(mut state) = self.0.state.lock() {
            state.busy = false;
        }
        self.0.changed.notify_all();
    }
}

pub struct Gpu {
    pub instance: wgpu::Instance,
    pub adapter: wgpu::Adapter,
    pub device: wgpu::Device,
    pub queue: wgpu::Queue,
    layout: wgpu::BindGroupLayout,
    pipeline_layout: wgpu::PipelineLayout,
    module: wgpu::ShaderModule,
    pipelines: HashMap<&'static str, OnceLock<wgpu::ComputePipeline>>,
    dummies: Vec<(u32, wgpu::Buffer)>,
    store: Mutex<Store>,
    turns: Turns,
    mappable: bool,
    stalled_until: Mutex<Option<Instant>>,
    epoch: AtomicU64,
    readbacks: Mutex<Vec<wgpu::Buffer>>,
}

struct Presented {
    id: u64,
    width: u32,
    height: u32,
    texture: wgpu::Texture,
}

impl Presented {
    fn publish(self) {
        let shown = Arc::new(GpuTexture { width: self.width, height: self.height, texture: Some(self.texture), rgba_cache: OnceLock::new() });
        if let Ok(mut map) = presented_map().lock() {
            if map.len() >= 8 {
                map.clear();
            }
            map.insert(self.id, shown);
        }
    }
}

// why: a presented frame is waited for, and its small reads copied out, after the program gives up its turn and the
// store, so the next program encodes and submits while this one's GPU work finishes
#[derive(Default)]
struct Landing {
    after: Option<wgpu::SubmissionIndex>,
    readback: Option<wgpu::Buffer>,
    presented: Option<Presented>,
}

fn copy_bytes_fast(dst: &mut [u8], src: &[u8]) {
    const PAR_THRESHOLD: usize = 8 << 20;
    const CHUNK: usize = 4 << 20;
    if dst.len() < PAR_THRESHOLD {
        dst.copy_from_slice(src);
        return;
    }
    dst.par_chunks_mut(CHUNK).zip(src.par_chunks(CHUNK)).for_each(|(d, s)| d.copy_from_slice(s));
}

fn copy_into_mapped(buffer: &wgpu::Buffer, src: &[u8]) -> bool {
    const PAR_THRESHOLD: usize = 8 << 20;
    const CHUNK: usize = 4 << 20;
    let chunk = if src.len() < PAR_THRESHOLD { src.len().max(1) } else { CHUNK };
    let mut views = Vec::with_capacity(src.len().div_ceil(chunk));
    for (k, part) in src.chunks(chunk).enumerate() {
        let at = (k * chunk) as u64;
        match buffer.slice(at..at + part.len() as u64).get_mapped_range_mut() {
            Ok(view) => views.push((view, part)),
            Err(_) => return false,
        }
    }
    views.into_par_iter().for_each(|(mut view, part)| view.copy_from_slice(part));
    true
}

fn bits<'a>(words: &Words<'a>) -> &'a [u32] {
    match *words {
        Words::Float(w) => bytemuck::cast_slice(w),
        Words::Bits(w) => w,
    }
}

fn packed(words: &Words) -> Vec<u32> {
    bits(words).chunks(3).flat_map(|c| [c[0], c.get(1).copied().unwrap_or(0), c.get(2).copied().unwrap_or(0), 0]).collect()
}

impl Gpu {
    pub fn open() -> Option<Arc<Gpu>> {
        let _zone = crate::profile::zone!("gpu open");
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor { backends: wgpu::Backends::METAL, ..wgpu::InstanceDescriptor::new_without_display_handle() });
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions { power_preference: wgpu::PowerPreference::HighPerformance, ..Default::default() })).ok()?;
        let limits = adapter.limits();
        let required = wgpu::Limits {
            max_buffer_size: limits.max_buffer_size,
            max_storage_buffer_binding_size: limits.max_storage_buffer_binding_size,
            max_storage_buffers_per_shader_stage: STORAGE.len() as u32,
            max_compute_workgroup_storage_size: limits.max_compute_workgroup_storage_size,
            ..wgpu::Limits::default()
        };
        // why: with unified memory a storage buffer the CPU can map is read back where the shader wrote it, without a
        // copy to a staging buffer first; a discrete GPU would reach such a buffer over the bus
        let unified = adapter.get_info().device_type == wgpu::DeviceType::IntegratedGpu;
        let mappable = if unified { wgpu::Features::MAPPABLE_PRIMARY_BUFFERS } else { wgpu::Features::empty() };
        let features = adapter.features() & (mappable | crate::profile::GPU_FEATURES);
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor { label: Some("filmlab"), required_limits: required, required_features: features, ..Default::default() })).ok()?;
        let mut entries = vec![wgpu::BindGroupLayoutEntry {
            binding: 0,
            visibility: wgpu::ShaderStages::COMPUTE,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: true,
                min_binding_size: wgpu::BufferSize::new(PARAMS_MIN_BYTES),
            },
            count: None,
        }];
        entries.extend(STORAGE.iter().map(|&b| wgpu::BindGroupLayoutEntry {
            binding: b,
            visibility: wgpu::ShaderStages::COMPUTE,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Storage { read_only: !WRITABLE.contains(&b) },
                has_dynamic_offset: false,
                min_binding_size: None,
            },
            count: None,
        }));
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor { label: None, entries: &entries });
        // why: the film shader is our own and only indexes inside its buffers, so wgpu's per-access clamps and
        // loop guards are dropped; the CPU parity check would show any read outside them
        let checks = wgpu::ShaderRuntimeChecks { bounds_checks: false, force_loop_bounding: false, ..wgpu::ShaderRuntimeChecks::default() };
        let module = unsafe { device.create_shader_module_trusted(wgpu::ShaderModuleDescriptor { label: Some("film"), source: wgpu::ShaderSource::Wgsl(shader().into()) }, checks) };
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor { label: None, bind_group_layouts: &[Some(&layout)], immediate_size: 0 });
        let pipelines = entry_points().map(|name| (name, OnceLock::new())).collect();
        let dummies = STORAGE
            .iter()
            .map(|&b| (b, device.create_buffer(&wgpu::BufferDescriptor { label: None, size: 16, usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST, mapped_at_creation: false })))
            .collect();
        let mappable = features.contains(wgpu::Features::MAPPABLE_PRIMARY_BUFFERS);
        Some(Arc::new(Gpu {
            instance,
            adapter,
            device,
            queue,
            layout,
            pipeline_layout,
            module,
            pipelines,
            dummies,
            store: Mutex::default(),
            turns: Turns::default(),
            mappable,
            stalled_until: Mutex::new(None),
            epoch: AtomicU64::new(0),
            readbacks: Mutex::default(),
        }))
    }

    // why: on unified memory shared buffers return pages to macOS immediately on destroy (whereas private buffers
    // linger in AGXMetal's driver heap), and write-combined uploads stay separate from CPU-readable buffers
    fn usage(&self, written: bool) -> wgpu::BufferUsages {
        let shared = wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC | wgpu::BufferUsages::COPY_DST;
        match (self.mappable, written) {
            (false, _) => shared,
            (true, false) => shared | wgpu::BufferUsages::MAP_READ,
            (true, true) => shared | wgpu::BufferUsages::MAP_WRITE,
        }
    }

    fn ensure(&self, store: &mut Store, name: &str, size: usize, written: bool) {
        let usage = self.usage(written);
        let kind = name.split(':').next().unwrap_or("");
        let limit = kept(kind);
        if store.buffers.get(name).is_some_and(|s| s.words >= size && s.buffer.usage() == usage) {
            if limit.is_some() {
                store.touch(name);
            }
            return;
        }
        if let Some(old) = store.buffers.remove(name) {
            store.evict_binds(old.id);
            store.free(old.buffer);
        }
        let words = size.max(4);
        let buffer = store.reuse((words * 4) as u64, usage).unwrap_or_else(|| self.device.create_buffer(&wgpu::BufferDescriptor { label: None, size: (words * 4) as u64, usage, mapped_at_creation: false }));
        let id = store.alloc_id();
        store.buffers.insert(name.to_string(), Stored { id, buffer, words, holds: None, static_writes: HashSet::new() });
        let Some(limit) = limit else { return };
        store.touch(name);
        let mut recent = store.order.iter().enumerate().rev().filter(|(_, k)| k.split(':').next() == Some(kind));
        if let Some((index, _)) = recent.nth(limit)
            && let Some(old) = store.buffers.remove(&store.order.remove(index))
        {
            store.evict_binds(old.id);
            store.free(old.buffer);
        }
    }

    fn upload_into(&self, store: &mut Store, name: &str, block: &Block, pack: bool) {
        let len = block.words.len();
        let words = if pack { len / 3 * 4 } else { len };
        if store.buffers.get(name).is_some_and(|t| t.words >= words && t.holds.as_deref() == Some(block.id.as_str())) {
            store.touch(name);
            return;
        }
        let large = words * 4 >= STAGED;
        let mapped = large && self.mappable;
        self.ensure(store, name, words, mapped);
        if store.buffers.get(name).is_none_or(|t| t.holds.as_deref() == Some(block.id.as_str())) {
            return;
        }
        let data = if pack { std::borrow::Cow::Owned(packed(&block.words)) } else { std::borrow::Cow::Borrowed(bits(&block.words)) };
        let bytes: &[u8] = bytemuck::cast_slice(&data);
        let written = match (large, mapped) {
            (true, true) => store.buffers.get(name).is_some_and(|target| self.write_mapped(&target.buffer, bytes)),
            (true, false) => self.stage(store, name, bytes),
            _ => false,
        };
        if !written {
            let Some(target) = store.buffers.get(name) else { return };
            self.queue.write_buffer(&target.buffer, 0, bytes);
        }
        if let Some(target) = store.buffers.get_mut(name) {
            target.holds = Some(block.id.clone());
        }
    }

    fn write_mapped(&self, target: &wgpu::Buffer, bytes: &[u8]) -> bool {
        let slice = target.slice(..bytes.len() as u64);
        if self.map(&slice, wgpu::MapMode::Write).is_none() {
            return false;
        }
        let written = copy_into_mapped(target, bytes);
        target.unmap();
        written
    }

    // why: on a discrete GPU, queue.write_buffer makes a staging buffer per call, and a frame's worth of fresh pages
    // costs more than the copy; one kept staging buffer is mapped again once its last copy is done, which an upload never waits on, and a
    // new one is zeroed by the GPU (its first copy) rather than by wgpu on the CPU
    fn stage(&self, store: &mut Store, name: &str, bytes: &[u8]) -> bool {
        let size = bytes.len() as u64;
        let Some(target) = store.buffers.get(name).map(|t| t.buffer.clone()) else { return false };
        if store.upload.as_ref().is_none_or(|u| u.buffer.size() < size) {
            if let Some(old) = store.upload.take() {
                old.buffer.destroy();
            }
            let room = (size + size / 3 + 3) & !3;
            let buffer = self.device.create_buffer(&wgpu::BufferDescriptor { label: None, size: room, usage: wgpu::BufferUsages::MAP_WRITE | wgpu::BufferUsages::COPY_SRC, mapped_at_creation: false });
            let mut encoder = self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
            encoder.copy_buffer_to_buffer(&buffer, 0, &target, 0, Some(size));
            let after = self.queue.submit([encoder.finish()]);
            store.upload = Some(Upload { buffer, after });
        }
        let Some(upload) = store.upload.as_mut() else { return false };
        if !self.write_mapped(&upload.buffer, bytes) {
            return false;
        }
        let mut encoder = self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        encoder.copy_buffer_to_buffer(&upload.buffer, 0, &target, 0, Some(size));
        upload.after = self.queue.submit([encoder.finish()]);
        true
    }

    fn is_stalled(&self) -> bool {
        let Ok(mut until) = self.stalled_until.lock() else { return false };
        match *until {
            Some(t) if Instant::now() < t => true,
            Some(_) => {
                *until = None;
                false
            }
            None => false,
        }
    }

    // why: a wait holds wgpu's device lock, so each is a short slice and a GPU that stops answering is given up on
    // (the engine then finishes the frame on the CPU) rather than waited on for good; after a brief cooldown the GPU
    // is retried so a one-off stall never permanently disables hardware rendering
    fn settle<T>(&self, mut ready: impl FnMut() -> Option<T>) -> Option<T> {
        let started = Instant::now();
        loop {
            if let Some(done) = ready() {
                return Some(done);
            }
            if started.elapsed() > STALL {
                eprintln!("gpu: timed out after {}s, cooling off for 5s", STALL.as_secs());
                if let Ok(mut until) = self.stalled_until.lock() {
                    *until = Some(Instant::now() + Duration::from_secs(5));
                }
                return None;
            }
            let _ = self.device.poll(wgpu::PollType::Wait { submission_index: None, timeout: Some(SLICE) });
        }
    }

    fn map(&self, slice: &wgpu::BufferSlice, mode: wgpu::MapMode) -> Option<()> {
        let (tx, rx) = std::sync::mpsc::channel();
        slice.map_async(mode, move |r| {
            let _ = tx.send(r);
        });
        let Some(result) = self.settle(|| rx.try_recv().ok()) else {
            slice.buffer().unmap();
            return None;
        };
        result.ok()
    }

    fn execute(&self, mut program: Program) -> Option<()> {
        if self.is_stalled() {
            return None;
        }
        let _zone = crate::profile::zone!(
            "gpu program",
            passes = program.passes.len(),
            first = program.passes.first().map_or("", |p| p.entry),
            buffer_mb = program.buffers.iter().map(|b| b.words * 4).sum::<usize>() / 1_048_576
        );
        objc2::rc::autoreleasepool(|_| {
            let landing = self.execute_inner(&mut program)?;
            self.land(landing, &mut program)
        })
    }

    fn land(&self, landing: Landing, program: &mut Program) -> Option<()> {
        let Some(after) = landing.after else { return Some(()) };
        match landing.readback {
            Some(readback) => {
                let total: u64 = program.reads.iter().map(|r| r.into.byte_len() as u64).sum();
                let slice = readback.slice(..total);
                self.map(&slice, wgpu::MapMode::Read)?;
                {
                    let mapped = slice.get_mapped_range().ok()?;
                    let mut at = 0usize;
                    for r in program.reads.iter_mut() {
                        let bytes = r.into.byte_len();
                        match &mut r.into {
                            ReadInto::Float(f) => bytemuck::cast_slice_mut(f).copy_from_slice(&mapped[at..at + bytes]),
                            ReadInto::Bytes(b) => b.copy_from_slice(&mapped[at..at + bytes]),
                        }
                        at += bytes;
                    }
                }
                readback.unmap();
                if let Ok(mut pool) = self.readbacks.lock() {
                    pool.push(readback);
                }
            }
            None => self.reach(after)?,
        }
        if let Some(presented) = landing.presented {
            presented.publish();
        }
        Some(())
    }

    fn reach(&self, after: wgpu::SubmissionIndex) -> Option<()> {
        self.settle(|| self.device.poll(wgpu::PollType::Wait { submission_index: Some(after.clone()), timeout: Some(Duration::ZERO) }).ok().map(|_| ()))
    }

    fn readback(&self, bytes: u64) -> wgpu::Buffer {
        let pooled = self.readbacks.lock().ok().and_then(|mut pool| {
            let at = pool.iter().position(|b| b.size() >= bytes)?;
            Some(pool.swap_remove(at))
        });
        pooled.unwrap_or_else(|| {
            self.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("present-reads"),
                size: bytes.max(4096),
                usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        })
    }

    // why: the viewer samples a texture of its own device; wrapping the same Metal texture for this device lets the
    // film's RGBA8 go into it with one copy in the program's own submission
    fn adopt(&self, screen: &wgpu::Texture, width: u32, height: u32) -> Option<wgpu::Texture> {
        let raw = {
            let hal = unsafe { screen.as_hal::<wgpu::hal::api::Metal>() }?;
            hal.raw_handle().retain()
        };
        let kind = unsafe { objc2::msg_send![&*raw, textureType] };
        let extent = wgpu::hal::CopyExtent { width, height, depth: 1 };
        let hal = unsafe { wgpu::hal::metal::Device::texture_from_raw(raw, wgpu::TextureFormat::Rgba8Unorm, kind, 1, 1, extent, None) };
        let desc = wgpu::TextureDescriptor {
            label: Some("photo-gpu-film"),
            size: wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        };
        Some(unsafe { self.device.create_texture_from_hal::<wgpu::hal::api::Metal>(hal, &desc, wgpu::TextureUses::UNINITIALIZED) })
    }

    fn present_into_screen(&self, encoder: &mut wgpu::CommandEncoder, store: &Store, target: &filmlab_engine::gpu::PresentTarget) -> Option<Presented> {
        let texture = alloc_screen_texture(target.width, target.height)?;
        let adopted = self.adopt(&texture, target.width, target.height)?;
        let src = &store.buffers.get(&target.buffer)?.buffer;
        encoder.copy_buffer_to_texture(
            wgpu::TexelCopyBufferInfo {
                buffer: src,
                layout: wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(target.row_stride_pixels * 4), rows_per_image: Some(target.height) },
            },
            wgpu::TexelCopyTextureInfo { texture: &adopted, mip_level: 0, origin: wgpu::Origin3d::ZERO, aspect: wgpu::TextureAspect::All },
            wgpu::Extent3d { width: target.width, height: target.height, depth_or_array_layers: 1 },
        );
        Some(Presented { id: target.id, width: target.width, height: target.height, texture })
    }

    fn pipeline(&self, entry: &str) -> &wgpu::ComputePipeline {
        let lock = self.pipelines.get(entry).unwrap_or_else(|| panic!("film.wgsl has no compute entry point `{entry}`"));
        lock.get_or_init(|| {
            self.device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some(entry),
                layout: Some(&self.pipeline_layout),
                module: &self.module,
                entry_point: Some(entry),
                compilation_options: wgpu::PipelineCompilationOptions { zero_initialize_workgroup_memory: false, ..Default::default() },
                cache: None,
            })
        })
    }

    pub fn warm_darkroom(self: &Arc<Self>) {
        let gpu = self.clone();
        std::thread::Builder::new()
            .name("filmlab-warm".into())
            .spawn(move || {
                const ENTRIES: [&str; 23] = [
                    "darkroomOpticsCa",
                    "darkroomBlur3",
                    "darkroomExpose",
                    "darkroomMtfTiled",
                    "darkroomMtfTiled4",
                    "darkroomHalationSource",
                    "darkroomAccum1",
                    "darkroomHalationApply",
                    "darkroomHalationFirstPlane4",
                    "darkroomFirstPlane",
                    "darkroomDirBlend",
                    "darkroomDevelopGrain",
                    "darkroomDevelopGrain4",
                    "grainFieldTiled",
                    "darkroomGrainApply",
                    "darkroomSamples",
                    "darkroomFinishSrgb8",
                    "filmFinishSrgb8",
                    "filmFinishGrainSrgb8",
                    "histogramSrgb8",
                    "maskOverlaySrgb8",
                    "developScene",
                    "developSrgb8",
                ];
                gpu.warm_entries(&ENTRIES);
            })
            .ok();
    }

    fn warm_entries(&self, entries: &[&str]) {
        let mut missing: Vec<&str> = entries
            .iter()
            .copied()
            .filter(|e| self.pipelines.get(e).is_some_and(|lock| lock.get().is_none()))
            .collect();
        missing.sort_unstable();
        missing.dedup();
        if missing.len() > 1 {
            missing.par_iter().for_each(|&entry| {
                self.pipeline(entry);
            });
        } else if let Some(&entry) = missing.first() {
            self.pipeline(entry);
        }
    }

    fn execute_inner(&self, program: &mut Program) -> Option<Landing> {
        self.epoch.fetch_add(1, Ordering::Relaxed);
        let needed: Vec<&str> = program.passes.iter().map(|p| p.entry).collect();
        self.warm_entries(&needed);
        let pipelines: Vec<&wgpu::ComputePipeline> = program.passes.iter().map(|p| self.pipeline(p.entry)).collect();
        let _turn = self.turns.take(crate::perf::urgent())?;
        let mut store = self.store.lock().ok()?;
        let store = &mut *store;
        if program.keep.iter().any(|k| k.need && store.buffers.get(k.buffer).and_then(|b| b.holds.as_deref()) != Some(k.id.as_str())) {
            return None;
        }
        let scope = cfg!(debug_assertions).then(|| self.device.push_error_scope(wgpu::ErrorFilter::Validation));
        for spec in &program.buffers {
            match &spec.upload {
                Some(block) => self.upload_into(store, &spec.name, block, spec.pack),
                None => self.ensure(store, &spec.name, spec.words, false),
            }
        }
        for w in &program.writes {
            let target = store.buffers.get_mut(w.buffer)?;
            if w.buffer == "tables" && is_static_table(&w.block.id) {
                if target.static_writes.contains(&(w.offset, w.block.id.clone())) {
                    continue;
                }
                self.queue.write_buffer(&target.buffer, (w.offset * 4) as u64, bytemuck::cast_slice(bits(&w.block.words)));
                target.static_writes.insert((w.offset, w.block.id.clone()));
                continue;
            }
            target.holds = None;
            self.queue.write_buffer(&target.buffer, (w.offset * 4) as u64, bytemuck::cast_slice(bits(&w.block.words)));
        }
        let bytes = (program.passes.len().max(1) as u64) * PARAMS_SLOT;
        if store.params.as_ref().is_none_or(|(_, _, size)| *size < bytes) {
            let buffer = self.device.create_buffer(&wgpu::BufferDescriptor { label: None, size: bytes, usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST, mapped_at_creation: false });
            let pid = store.alloc_id();
            if let Some((old_id, old, _)) = store.params.replace((pid, buffer, bytes)) {
                store.evict_binds(old_id);
                old.destroy();
            }
        }
        let (params_id, params) = {
            let (pid, buf, _) = store.params.as_ref()?;
            (*pid, buf.clone())
        };
        if !program.passes.is_empty() {
            let staged_len = program.passes.len() * PARAMS_SLOT as usize;
            store.params_staging.resize(staged_len, 0);
            store.params_staging[..staged_len].fill(0);
            for (k, pass) in program.passes.iter().enumerate() {
                let src = bytemuck::cast_slice(&pass.params);
                let off = k * PARAMS_SLOT as usize;
                store.params_staging[off..off + src.len()].copy_from_slice(src);
            }
            self.queue.write_buffer(&params, 0, &store.params_staging[..staged_len]);
        }
        let mut encoder = self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        // why: a copy target (the frame's LUTs side by side) that already holds these sources at these offsets is left as it is
        let mut targets: Vec<&str> = program.copies.iter().map(|c| c.to).collect();
        targets.dedup();
        let mut filled = Vec::new();
        for to in targets {
            let copies = program.copies.iter().filter(|c| c.to == to);
            let sources: Option<Vec<String>> = copies.clone().map(|c| store.buffers.get(&c.from).and_then(|f| f.holds.as_ref()).map(|h| format!("{h}@{}", c.offset))).collect();
            let holds = sources.map(|s| s.join(","));
            let target = store.buffers.get_mut(to)?;
            let held = holds.is_some() && target.holds == holds;
            target.holds = None;
            filled.push((to, holds));
            if held {
                continue;
            }
            for c in copies {
                let from = store.buffers.get(&c.from)?;
                encoder.copy_buffer_to_buffer(&from.buffer, 0, &store.buffers.get(to)?.buffer, (c.offset * 4) as u64, Some((from.words * 4) as u64));
            }
        }
        for name in &program.clears {
            let target = store.buffers.get_mut(*name)?;
            target.holds = None;
            encoder.clear_buffer(&target.buffer, 0, None);
        }
        for (_, name) in program.passes.iter().flat_map(|p| &p.bind).filter(|(b, _)| WRITABLE.contains(b)) {
            store.buffers.get_mut(name)?.holds = None;
        }
        if store.bind_groups.len() > BIND_GROUP_CAP {
            store.bind_groups.clear();
        }
        let bind_keys: Vec<BindKey> = program
            .passes
            .iter()
            .map(|pass| {
                let mut ids = [0u64; STORAGE.len()];
                for (slot, (binding, _)) in self.dummies.iter().enumerate() {
                    if let Some((_, name)) = pass.bind.iter().find(|(b, _)| b == binding) {
                        ids[slot] = store.buffers.get(name)?.id;
                        if name.starts_with("tex:") {
                            store.touch(name);
                        }
                    }
                }
                let key = (params_id, ids);
                if !store.bind_groups.contains_key(&key) {
                    let mut entries = Vec::with_capacity(STORAGE.len() + 1);
                    entries.push(wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                            buffer: &params,
                            offset: 0,
                            size: wgpu::BufferSize::new(PARAMS_SLOT),
                        }),
                    });
                    for (binding, dummy) in &self.dummies {
                        let buffer = match pass.bind.iter().find(|(b, _)| b == binding) {
                            Some((_, name)) => &store.buffers.get(name)?.buffer,
                            None => dummy,
                        };
                        entries.push(wgpu::BindGroupEntry { binding: *binding, resource: buffer.as_entire_binding() });
                    }
                    let bg = self.device.create_bind_group(&wgpu::BindGroupDescriptor { label: None, layout: &self.layout, entries: &entries });
                    store.bind_groups.insert(key, bg);
                }
                Some(key)
            })
            .collect::<Option<Vec<_>>>()?;
        let timer = crate::profile::PassTimer::new(&self.device, &self.queue, program.passes.len());
        // why: one compute pass holds every dispatch (a serial Metal encoder orders them), instead of an encoder each;
        // timing passes needs one each, as Metal timestamps only a pass's start and end
        let mut compute = timer.is_none().then(|| encoder.begin_compute_pass(&wgpu::ComputePassDescriptor::default()).forget_lifetime());
        for (k, ((pass, key), pipeline)) in program.passes.iter().zip(&bind_keys).zip(pipelines).enumerate() {
            let bind = store.bind_groups.get(key)?;
            let offset = (k as u32) * (PARAMS_SLOT as u32);
            let groups = (pass.groups[0].max(1) as u32, pass.groups[1].max(1) as u32);
            if let Some(compute) = compute.as_mut() {
                compute.set_pipeline(pipeline);
                compute.set_bind_group(0, bind, &[offset]);
                compute.dispatch_workgroups(groups.0, groups.1, 1);
                continue;
            }
            let mut timed = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor { label: Some(pass.entry), timestamp_writes: timer.as_ref().map(|t| t.writes(k)) });
            timed.set_pipeline(pipeline);
            timed.set_bind_group(0, bind, &[offset]);
            timed.dispatch_workgroups(groups.0, groups.1, 1);
        }
        drop(compute);
        if let Some(target) = program.present.as_ref() {
            let presented = self.present_into_screen(&mut encoder, store, target)?;
            let total: u64 = program.reads.iter().map(|r| r.into.byte_len() as u64).sum();
            let readback = (total > 0).then(|| self.readback(total));
            if let Some(out) = readback.as_ref() {
                let mut offset = 0u64;
                for r in &program.reads {
                    let bytes = r.into.byte_len() as u64;
                    encoder.copy_buffer_to_buffer(&store.buffers.get(&r.buffer)?.buffer, 0, out, offset, Some(bytes));
                    offset += bytes;
                }
            }
            let after = self.queue.submit([encoder.finish()]);
            if let Some(scope) = scope
                && pollster::block_on(scope.pop()).is_some()
            {
                return None;
            }
            mark(store, program, filled);
            self.report(timer, program);
            return Some(Landing { after: Some(after), readback, presented: Some(presented) });
        }
        let total: u64 = program.reads.iter().map(|r| r.into.byte_len() as u64).sum();
        if self.mappable {
            self.queue.submit([encoder.finish()]);
            if let Some(scope) = scope
                && pollster::block_on(scope.pop()).is_some()
            {
                return None;
            }
            for read in program.reads.iter_mut().filter(|r| !r.into.is_empty()) {
                let buffer = store.buffers.get(&read.buffer)?.buffer.clone();
                let slice = buffer.slice(..read.into.byte_len() as u64);
                self.map(&slice, wgpu::MapMode::Read)?;
                let mapped = slice.get_mapped_range().ok()?;
                match &mut read.into {
                    ReadInto::Float(f) => copy_bytes_fast(bytemuck::cast_slice_mut(f), &mapped),
                    ReadInto::Bytes(b) => copy_bytes_fast(b, &mapped),
                }
                drop(mapped);
                buffer.unmap();
            }
            mark(store, program, filled);
            self.report(timer, program);
            return Some(Landing::default());
        }
        if total > 0 && store.staging.as_ref().is_none_or(|(_, size)| *size < total) {
            let buffer = self.device.create_buffer(&wgpu::BufferDescriptor { label: None, size: total, usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST, mapped_at_creation: false });
            if let Some((old, _)) = store.staging.replace((buffer, total)) {
                old.destroy();
            }
        }
        let mut offset = 0u64;
        for r in &program.reads {
            let bytes = r.into.byte_len() as u64;
            if let Some((out, _)) = &store.staging {
                encoder.copy_buffer_to_buffer(&store.buffers.get(&r.buffer)?.buffer, 0, out, offset, Some(bytes));
            }
            offset += bytes;
        }
        self.queue.submit([encoder.finish()]);
        if let Some(scope) = scope
            && pollster::block_on(scope.pop()).is_some()
        {
            return None;
        }
        if total == 0 {
            mark(store, program, filled);
            self.report(timer, program);
            return Some(Landing::default());
        }
        let out = store.staging.as_ref()?.0.clone();
        let slice = out.slice(..total);
        self.map(&slice, wgpu::MapMode::Read)?;
        {
            let mapped = slice.get_mapped_range().ok()?;
            let mut at = 0usize;
            for r in program.reads.iter_mut() {
                let bytes = r.into.byte_len();
                match &mut r.into {
                    ReadInto::Float(f) => bytemuck::cast_slice_mut(f).copy_from_slice(&mapped[at..at + bytes]),
                    ReadInto::Bytes(b) => b.copy_from_slice(&mapped[at..at + bytes]),
                }
                at += bytes;
            }
        }
        out.unmap();
        mark(store, program, filled);
        self.report(timer, program);
        Some(Landing::default())
    }

    fn report(&self, timer: Option<crate::profile::PassTimer>, program: &Program) {
        let Some(timer) = timer else { return };
        if self.done().is_none() {
            return;
        }
        let mut encoder = self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        timer.resolve(&mut encoder);
        self.queue.submit([encoder.finish()]);
        timer.report(program.passes.iter().map(|p| p.entry), |slice| self.map(slice, wgpu::MapMode::Read));
    }

    fn done(&self) -> Option<()> {
        let (tx, rx) = std::sync::mpsc::channel();
        self.queue.on_submitted_work_done(move || {
            let _ = tx.send(());
        });
        self.settle(|| rx.try_recv().ok())
    }
}

fn mark(store: &mut Store, program: &Program, filled: Vec<(&str, Option<String>)>) {
    for (to, holds) in filled {
        if let Some(b) = store.buffers.get_mut(to) {
            b.holds = holds;
        }
    }
    for k in program.keep.iter().filter(|k| !k.need) {
        if let Some(b) = store.buffers.get_mut(k.buffer) {
            b.holds = Some(k.id.clone());
        }
    }
    for m in &program.made {
        if let Some(b) = store.buffers.get_mut(&m.buffer) {
            b.holds = Some(m.id.clone());
        }
    }
}

fn entry_points() -> impl Iterator<Item = &'static str> {
    SHADER.split("@compute").skip(1).filter_map(|after| after.split_once("fn ")?.1.split_once('(').map(|(name, _)| name.trim()))
}

// why: naga can't evaluate bitcast in a const expression; each one is a
// finite f32 written by its bits, so it becomes a decimal literal that parses back to the same bits
fn shader() -> String {
    const OPEN: &str = "bitcast<f32>(0x";
    let mut out = String::with_capacity(SHADER.len());
    let mut rest = SHADER;
    while let Some(at) = rest.find(OPEN) {
        out.push_str(&rest[..at]);
        let tail = &rest[at + OPEN.len()..];
        let end = tail.find("u)").unwrap_or(0);
        match u32::from_str_radix(&tail[..end], 16) {
            Ok(bits) if end > 0 => {
                out.push_str(&format!("{:.16e}f", f64::from(f32::from_bits(bits))));
                rest = &tail[end + 2..];
            }
            _ => {
                out.push_str(OPEN);
                rest = tail;
            }
        }
    }
    out.push_str(rest);
    out
}

impl Gpu {
    /// Bytes Metal holds for the process's GPU device: every buffer and texture of the film renders, the viewer and gpui.
    pub fn allocated(&self) -> u64 {
        let hal = unsafe { self.device.as_hal::<wgpu::hal::api::Metal>() };
        hal.map_or(0, |d| {
            let device: &objc2::runtime::AnyObject = d.raw_device().as_ref();
            unsafe { objc2::msg_send![device, currentAllocatedSize] }
        })
    }
}

static SHARED: std::sync::OnceLock<Arc<Gpu>> = std::sync::OnceLock::new();
static SCREEN: Mutex<Option<(wgpu::Device, wgpu::Queue)>> = Mutex::new(None);
static SCREEN_POOL: Mutex<Vec<((u32, u32), wgpu::Texture)>> = Mutex::new(Vec::new());
static PRESENTED: OnceLock<Mutex<HashMap<u64, Arc<GpuTexture>>>> = OnceLock::new();

fn presented_map() -> &'static Mutex<HashMap<u64, Arc<GpuTexture>>> {
    PRESENTED.get_or_init(|| Mutex::new(HashMap::new()))
}

pub struct GpuTexture {
    pub width: u32,
    pub height: u32,
    texture: Option<wgpu::Texture>,
    rgba_cache: OnceLock<Vec<u8>>,
}

impl GpuTexture {
    pub fn texture(&self) -> &wgpu::Texture {
        self.texture.as_ref().expect("gpu texture dropped")
    }

    pub fn read_rgba(&self) -> &[u8] {
        self.rgba_cache.get_or_init(|| {
            let Some((device, queue)) = SCREEN.lock().ok().and_then(|s| s.clone()) else {
                return Vec::new();
            };
            let Some(tex) = self.texture.as_ref() else {
                return Vec::new();
            };
            let (w, h) = (self.width, self.height);
            let row_bytes = (w * 4).div_ceil(256) * 256;
            let total = u64::from(row_bytes) * u64::from(h);
            let staging = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("present-readback"),
                size: total,
                usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
            encoder.copy_texture_to_buffer(
                wgpu::TexelCopyTextureInfo { texture: tex, mip_level: 0, origin: wgpu::Origin3d::ZERO, aspect: wgpu::TextureAspect::All },
                wgpu::TexelCopyBufferInfo {
                    buffer: &staging,
                    layout: wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(row_bytes), rows_per_image: Some(h) },
                },
                wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
            );
            let sub = queue.submit([encoder.finish()]);
            let slice = staging.slice(..);
            let (tx, rx) = std::sync::mpsc::channel();
            slice.map_async(wgpu::MapMode::Read, move |r| {
                let _ = tx.send(r);
            });
            let _ = device.poll(wgpu::PollType::Wait { submission_index: Some(sub), timeout: Some(STALL) });
            let mut out = vec![0u8; w as usize * h as usize * 4];
            if rx.try_recv().ok().and_then(Result::ok).is_some()
                && let Ok(mapped) = slice.get_mapped_range()
            {
                let tight = w as usize * 4;
                let stride = row_bytes as usize;
                for y in 0..h as usize {
                    out[y * tight..(y + 1) * tight].copy_from_slice(&mapped[y * stride..y * stride + tight]);
                }
            }
            staging.unmap();
            staging.destroy();
            let _ = device.poll(wgpu::PollType::Poll);
            out
        })
    }
}

impl Drop for GpuTexture {
    fn drop(&mut self) {
        let Some(tex) = self.texture.take() else { return };
        let screen = SCREEN.lock().ok().and_then(|s| s.clone());
        if let Some((_, queue)) = screen {
            let sz = (self.width, self.height);
            queue.on_submitted_work_done(move || {
                if let Ok(mut pool) = SCREEN_POOL.lock()
                    && pool.len() < 4
                {
                    pool.push((sz, tex));
                    return;
                }
                tex.destroy();
                crate::perf::poll_screen_soon();
            });
        } else {
            tex.destroy();
        }
    }
}

pub fn blit_composite(
    old: &GpuTexture,
    old_rect: [usize; 4],
    strip: &GpuTexture,
    strip_rect: [usize; 4],
    dst_rect: [usize; 4],
) -> Option<Arc<GpuTexture>> {
    let (device, queue) = SCREEN.lock().ok()?.clone()?;
    let (dst_w, dst_h) = (dst_rect[2] as u32, dst_rect[3] as u32);
    let dst_tex = alloc_screen_texture(dst_w, dst_h)?;
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
    let mut copy_rect = |src: &wgpu::Texture, from: [usize; 4]| {
        let x0 = dst_rect[0].max(from[0]);
        let y0 = dst_rect[1].max(from[1]);
        let x1 = (dst_rect[0] + dst_rect[2]).min(from[0] + from[2]);
        let y1 = (dst_rect[1] + dst_rect[3]).min(from[1] + from[3]);
        if x1 <= x0 || y1 <= y0 {
            return;
        }
        encoder.copy_texture_to_texture(
            wgpu::TexelCopyTextureInfo {
                texture: src,
                mip_level: 0,
                origin: wgpu::Origin3d { x: (x0 - from[0]) as u32, y: (y0 - from[1]) as u32, z: 0 },
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyTextureInfo {
                texture: &dst_tex,
                mip_level: 0,
                origin: wgpu::Origin3d { x: (x0 - dst_rect[0]) as u32, y: (y0 - dst_rect[1]) as u32, z: 0 },
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::Extent3d { width: (x1 - x0) as u32, height: (y1 - y0) as u32, depth_or_array_layers: 1 },
        );
    };
    copy_rect(old.texture(), old_rect);
    copy_rect(strip.texture(), strip_rect);
    queue.submit([encoder.finish()]);
    Some(Arc::new(GpuTexture { width: dst_w, height: dst_h, texture: Some(dst_tex), rgba_cache: OnceLock::new() }))
}

fn alloc_screen_texture(width: u32, height: u32) -> Option<wgpu::Texture> {
    if let Ok(mut pool) = SCREEN_POOL.lock()
        && let Some(pos) = pool.iter().position(|(sz, _)| *sz == (width, height))
    {
        return Some(pool.remove(pos).1);
    }
    let (device, queue) = SCREEN.lock().ok()?.clone()?;
    let tex = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("photo-gpu"),
        size: wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::COPY_DST
            | wgpu::TextureUsages::COPY_SRC
            | wgpu::TextureUsages::RENDER_ATTACHMENT,
        view_formats: &[],
    });
    // why: wgpu marks newly created textures uninitialized and lazily clears them to zero on first use, which would
    // wipe pixels written via Metal HAL blit; clearing once on allocation marks the texture initialized for life
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
    let view = tex.create_view(&Default::default());
    let pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: None,
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            view: &view,
            resolve_target: None,
            depth_slice: None,
            ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT), store: wgpu::StoreOp::Store },
        })],
        depth_stencil_attachment: None,
        timestamp_writes: None,
        occlusion_query_set: None,
        multiview_mask: None,
    });
    drop(pass);
    let sub = queue.submit([encoder.finish()]);
    let _ = device.poll(wgpu::PollType::Wait { submission_index: Some(sub), timeout: Some(STALL) });
    Some(tex)
}

pub fn take_presented(id: u64) -> Option<Arc<GpuTexture>> {
    presented_map().lock().ok()?.remove(&id)
}

pub fn clear_screen_pool() {
    if let Ok(mut pool) = SCREEN_POOL.lock() {
        for (_, tex) in pool.drain(..) {
            tex.destroy();
        }
    }
    if let Ok(mut map) = presented_map().lock() {
        map.clear();
    }
    poll_screen();
}

pub fn register_screen(device: &wgpu::Device, queue: &wgpu::Queue) {
    if let Ok(mut slot) = SCREEN.lock() {
        *slot = Some((device.clone(), queue.clone()));
    }
}

pub fn poll_screen() {
    let device = SCREEN.lock().ok().and_then(|s| s.as_ref().map(|(d, _)| d.clone()));
    if let Some(device) = device {
        objc2::rc::autoreleasepool(|_| {
            let _ = device.poll(wgpu::PollType::Poll);
        });
    }
}

impl Gpu {
    fn release(&self, keep: fn(&str) -> bool, expected_epoch: Option<u64>) {
        // why: filmlab-settle is a long-lived thread; without an autorelease pool Metal defers freeing destroyed
        // MTLBuffers and command buffers until the thread exits
        objc2::rc::autoreleasepool(|_| {
            let Ok(mut store) = self.store.lock() else { return };
            if expected_epoch.is_some_and(|e| self.epoch.load(Ordering::Relaxed) != e) {
                return;
            }
            let gone: Vec<String> = store.buffers.keys().filter(|k| !keep(k)).cloned().collect();
            for name in gone {
                if let Some(stored) = store.buffers.remove(&name) {
                    store.evict_binds(stored.id);
                    stored.buffer.destroy();
                }
            }
            store.order.retain(|k| keep(k));
            let drop_kept = !keep("keep:detail");
            if drop_kept {
                store.bind_groups.clear();
                filmlab_engine::gpu::clear_kept_keys();
            }
            let refill = store.refill.take();
            for spare in store.spare.drain(..).chain(refill) {
                spare.destroy();
            }
            // why: the upload buffer stays while it's about the size of a kept scene, so the next edit's upload doesn't
            // make it again; one grown by a zoom or an export goes
            let scene = store.buffers.iter().filter(|(k, _)| k.starts_with("scene:")).map(|(_, b)| b.buffer.size()).max().unwrap_or(0);
            if store.upload.as_ref().is_some_and(|u| u.buffer.size() > scene + scene / 2) {
                store.upload.take().inspect(|u| u.buffer.destroy());
            }
            if let Some((old, _)) = store.staging.take() {
                old.destroy();
            }
            if let Ok(mut pool) = self.readbacks.lock() {
                pool.drain(..).for_each(|b| b.destroy());
            }
            if drop_kept {
                if let Some((_, old, _)) = store.params.take() {
                    old.destroy();
                }
                store.params_staging.clear();
                store.params_staging.shrink_to_fit();
            }
            drop(store);
            if drop_kept {
                clear_screen_pool();
            }
            // why: destroyed buffers are freed once the device sees their last submission finish and polls; done() alone
            // returns without polling when the queue is already idle
            let _ = self.done();
            let _ = self.device.poll(wgpu::PollType::Poll);
        });
    }
}

fn keep_trim(name: &str) -> bool {
    !name.starts_with("tmp:") && !name.starts_with("keep:")
}

fn keep_scratch(name: &str) -> bool {
    !name.starts_with("tmp:")
}

fn keep_reset(name: &str) -> bool {
    name.starts_with("lut:") || name.starts_with("phys:exp:") || name == "phys:srgb_lut"
}

// why: a render holds the store while it runs, and freeing waits for the GPU, so neither happens on the thread that
// asked (the main thread, between frames)
fn release_later(keep: fn(&str) -> bool, expect_idle: bool) {
    let Some(gpu) = SHARED.get().cloned() else { return };
    let epoch = expect_idle.then(|| gpu.epoch.load(Ordering::Relaxed));
    std::thread::spawn(move || {
        gpu.release(keep, epoch);
    });
}

// why: scratch buffers grow to the largest render (a zoomed window, an export band) and would stay that size; once
// rendering settles they're dropped and the next render makes them again at its own size
pub fn trim() {
    release_later(keep_trim, true);
}

pub fn trim_scratch() {
    release_later(keep_scratch, true);
}

pub fn trim_scratch_now() {
    let Some(gpu) = SHARED.get() else { return };
    let epoch = gpu.epoch.load(Ordering::Relaxed);
    gpu.release(keep_scratch, Some(epoch));
}

pub fn trim_now() {
    let Some(gpu) = SHARED.get() else { return };
    let epoch = gpu.epoch.load(Ordering::Relaxed);
    gpu.release(keep_trim, Some(epoch));
}

/// Drops every buffer, film textures included, for when no photo is open.
pub fn reset() {
    release_later(keep_reset, false);
}

/// Bytes Metal holds for the process, or 0 before the GPU is open.
pub fn allocated() -> u64 {
    SHARED.get().map_or(0, |gpu| gpu.allocated())
}

pub fn share(gpu: &Arc<Gpu>) {
    let _ = SHARED.set(gpu.clone());
}

pub struct Runner(pub Arc<Gpu>);

impl filmlab_engine::Runner for Runner {
    fn run(&self, program: Program) -> bool {
        self.0.execute(program).is_some()
    }

    fn upload(&self, block: Block) {
        if self.0.is_stalled() {
            return;
        }
        self.0.epoch.fetch_add(1, Ordering::Relaxed);
        objc2::rc::autoreleasepool(|_| {
            if let Ok(mut store) = self.0.store.lock() {
                self.0.upload_into(&mut store, &block.id, &block, false);
                // why: an upload waits for the next submit; flushing it here keeps its staging memory from piling up
                self.0.queue.submit(std::iter::empty());
                let _ = self.0.device.poll(wgpu::PollType::Poll);
            }
        });
    }

    fn forget(&self, name: &str) {
        let freed = {
            let Ok(mut store) = self.0.store.lock() else { return };
            if let Some(stored) = store.buffers.remove(name) {
                store.evict_binds(stored.id);
                store.free(stored.buffer);
                store.order.retain(|k| k != name);
                true
            } else {
                false
            }
        };
        if freed {
            crate::perf::settle_soon();
        }
    }

    fn present_supported(&self) -> bool {
        SCREEN.lock().ok().is_some_and(|s| s.is_some())
    }
}

// why: wgpu reconfigures a surface only once its device is idle, and fails if another thread submits meanwhile; the
// viewer's own device is idle between its frames whatever the film renders and thumbnails are doing, and its frames
// don't queue behind their work
/// The device the viewer draws and presents with, apart from the one renders run on.
pub struct Screen {
    pub instance: wgpu::Instance,
    pub device: wgpu::Device,
    pub queue: wgpu::Queue,
}

impl Gpu {
    pub fn screen(&self) -> Option<Screen> {
        let required_limits = wgpu::Limits { max_texture_dimension_2d: self.adapter.limits().max_texture_dimension_2d, ..wgpu::Limits::default() };
        let (device, queue) = pollster::block_on(self.adapter.request_device(&wgpu::DeviceDescriptor { label: Some("screen"), required_limits, ..Default::default() })).ok()?;
        Some(Screen { instance: self.instance.clone(), device, queue })
    }
}

impl Screen {
    pub fn texture_rgba(&self, width: u32, height: u32) -> wgpu::Texture {
        self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("photo"),
            size: wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        })
    }

    pub fn write_rgba(&self, texture: &wgpu::Texture, width: u32, height: u32, rgba: &[u8]) {
        self.queue.write_texture(
            wgpu::TexelCopyTextureInfo { texture, mip_level: 0, origin: wgpu::Origin3d::ZERO, aspect: wgpu::TextureAspect::All },
            rgba,
            wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(width * 4), rows_per_image: Some(height) },
            wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
        );
    }

    pub fn texture_rgba16f(&self, width: u32, height: u32) -> wgpu::Texture {
        self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("depth-scan"),
            size: wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba16Float,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        })
    }

    pub fn write_rgba16f(&self, texture: &wgpu::Texture, width: u32, height: u32, data: &[u16]) {
        self.queue.write_texture(
            wgpu::TexelCopyTextureInfo { texture, mip_level: 0, origin: wgpu::Origin3d::ZERO, aspect: wgpu::TextureAspect::All },
            bytemuck::cast_slice(data),
            wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(width * 8), rows_per_image: Some(height) },
            wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
        );
    }
}
