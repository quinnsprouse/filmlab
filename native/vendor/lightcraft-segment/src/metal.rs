use std::collections::HashMap;
use std::sync::{LazyLock, Mutex, PoisonError};

use candle_core::backend::BackendStorage;
use candle_core::metal_backend::DeviceId;
use candle_core::{CpuStorage, CustomOp1, DType, Layout, MetalDevice, MetalStorage, Shape, Storage, Tensor};
use candle_metal_kernels::metal::{ComputePipeline, Library};
use objc2_foundation::NSString;
use objc2_metal::{MTLCompileOptions, MTLDevice, MTLLanguageVersion, MTLResourceUsage, MTLSize};

use crate::Result;

const THREADGROUP: usize = 256;
const ACTIVATION: &str = include_str!("activation.metal");

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum Source {
    Elementwise,
    TensorOps,
    Attention,
}

impl Source {
    fn code(self) -> String {
        match self {
            Source::Elementwise => format!("{ACTIVATION}\n{}", include_str!("fused.metal")),
            Source::TensorOps => format!("{ACTIVATION}\n{}", include_str!("tensor_ops.metal")),
            Source::Attention => include_str!("attention.metal").to_owned(),
        }
    }

    fn kernels_checked_on_compile(self) -> &'static [&'static str] {
        match self {
            Source::Elementwise => &[],
            Source::TensorOps => &["linear_f16", "channels_f16"],
            Source::Attention => &["window_attention_f16"],
        }
    }

    fn compile(self, device: &MetalDevice) -> Option<Compiled> {
        let options = MTLCompileOptions::new();
        if self != Source::Elementwise {
            options.setLanguageVersion(MTLLanguageVersion::Version4_0);
        }
        let library = match device.metal_device().as_ref().newLibraryWithSource_options_error(&NSString::from_str(&self.code()), Some(&options)) {
            Ok(raw) => Library::new(raw),
            Err(why) => {
                log::warn!("SAM 3 Metal kernels did not compile, using candle's: {why}");
                return None;
            }
        };
        let mut compiled = Compiled { library, pipelines: HashMap::new() };
        for name in self.kernels_checked_on_compile() {
            if let Err(why) = compiled.pipeline(device, name) {
                log::warn!("SAM 3 Metal kernel {name} is unavailable, using candle's: {why}");
                return None;
            }
        }
        Some(compiled)
    }
}

struct Compiled {
    library: Library,
    pipelines: HashMap<&'static str, ComputePipeline>,
}

impl Compiled {
    fn pipeline(&mut self, device: &MetalDevice, name: &'static str) -> candle_core::Result<ComputePipeline> {
        if let Some(p) = self.pipelines.get(name) {
            return Ok(p.clone());
        }
        let function = self.library.get_function(name, None).map_err(candle_core::Error::wrap)?;
        let raw = device
            .metal_device()
            .as_ref()
            .newComputePipelineStateWithFunction_error(function.as_ref())
            .map_err(|why| candle_core::Error::Msg(format!("{name}: {why}")))?;
        let p = ComputePipeline::new(raw);
        self.pipelines.insert(name, p.clone());
        Ok(p)
    }
}

type Libraries = HashMap<(DeviceId, Source), Option<Compiled>>;

static COMPILED: LazyLock<Mutex<Libraries>> = LazyLock::new(Mutex::default);

fn with_library<T>(device: &MetalDevice, source: Source, use_it: impl FnOnce(Option<&mut Compiled>) -> T) -> T {
    let mut compiled = COMPILED.lock().unwrap_or_else(PoisonError::into_inner);
    use_it(compiled.entry((device.id(), source)).or_insert_with(|| source.compile(device)).as_mut())
}

pub fn supports(device: &MetalDevice, source: Source) -> bool {
    with_library(device, source, |c| c.is_some())
}

fn pipeline(device: &MetalDevice, source: Source, name: &'static str) -> candle_core::Result<ComputePipeline> {
    with_library(device, source, |c| match c {
        Some(c) => c.pipeline(device, name),
        None => candle_core::bail!("{name}: its Metal library did not compile"),
    })
}

pub fn narrow(v: usize) -> Result<u32> {
    u32::try_from(v).map_err(|_| crate::Error::Model(format!("{v} exceeds a kernel's 32-bit index")))
}

#[repr(C)]
pub struct ColumnsParams {
    pub count: u32,
    pub columns: u32,
}

#[repr(C)]
pub struct HeadParams {
    pub side: u32,
    pub window: u32,
    pub heads: u32,
    pub head_dim: u32,
    pub part: u32,
}

#[repr(C)]
pub struct BoxParams {
    pub queries: u32,
    pub side: u32,
    pub heads: u32,
}

#[repr(C)]
pub struct PlaneParams {
    pub count: u32,
    pub plane: u32,
    pub channels: u32,
}

#[repr(C)]
pub struct ImageParams {
    pub channels: u32,
    pub height: u32,
    pub width: u32,
}

#[repr(C)]
pub struct GemmParams {
    pub rows: i32,
    pub columns: i32,
    pub inner: i32,
    pub epilogue: i32,
}

#[repr(C)]
pub struct ShuffleParams {
    pub channels: u32,
    pub height: u32,
    pub width: u32,
    pub gelu: u32,
}

#[repr(C)]
pub struct ChannelNormParams {
    pub channels: u32,
    pub pixels: u32,
    pub eps: f32,
}

#[repr(C)]
pub struct AttentionParams {
    pub side: u32,
    pub window: u32,
    pub heads: u32,
    pub scale: f32,
}

pub enum Params {
    Columns(ColumnsParams),
    Heads(HeadParams),
    Box(BoxParams),
    Planes(PlaneParams),
    Image(ImageParams),
    Gemm(GemmParams),
    Attention(AttentionParams),
    Shuffle(ShuffleParams),
    ChannelNorm(ChannelNormParams),
}

pub enum Grid {
    Threads(usize),
    Groups { across: usize, down: usize, threads: usize },
}

pub struct Launch {
    pub kernel: &'static str,
    pub source: Source,
    pub params: Params,
    pub shape: Shape,
    pub dtype: DType,
    pub grid: Grid,
    pub inputs: Vec<Tensor>,
}

impl Launch {
    pub fn run(self) -> Result<Tensor> {
        let Some(first) = self.inputs.first() else { return Err(crate::Error::Model(format!("{} without inputs", self.kernel))) };
        Ok(first.apply_op1_no_bwd(&self)?)
    }

    fn name(&self) -> candle_core::Result<&'static str> {
        if self.source != Source::Elementwise {
            return Ok(self.kernel);
        }
        Ok(match (self.kernel, self.dtype) {
            (k, DType::F32) => elementwise_name(k, "f32")?,
            (k, DType::F16) => elementwise_name(k, "f16")?,
            (k, other) => candle_core::bail!("{k} does not run in {other:?}"),
        })
    }

    fn encode(&self, first: &MetalStorage, first_layout: &Layout) -> candle_core::Result<(MetalStorage, Shape)> {
        let device = first.device();
        let pipeline = pipeline(device, self.source, self.name()?)?;
        let mut bound = vec![(first.clone(), first_layout.clone())];
        for extra in self.inputs.iter().skip(1) {
            let (storage, layout) = extra.storage_and_layout();
            let Storage::Metal(storage) = &*storage else { candle_core::bail!("{} input is not on Metal", self.kernel) };
            bound.push((storage.clone(), layout.clone()));
        }
        let count = self.shape.elem_count();
        let output = device.new_buffer(count, self.dtype, self.kernel)?;
        let encoder = device.command_encoder()?;
        encoder.set_label(self.kernel);
        encoder.set_compute_pipeline_state(&pipeline);
        for (index, (storage, layout)) in bound.iter().enumerate() {
            let Some((start, _)) = layout.contiguous_offsets() else { candle_core::bail!("{} needs contiguous inputs", self.kernel) };
            encoder.set_buffer(index, Some(storage.buffer()), start * storage.dtype().size_in_bytes());
            encoder.use_resource(storage.buffer(), MTLResourceUsage::Read);
        }
        let slot = bound.len();
        encoder.set_buffer(slot, Some(&output), 0);
        encoder.use_resource(&*output, MTLResourceUsage::Write);
        match &self.params {
            Params::Columns(p) => encoder.set_bytes(slot + 1, p),
            Params::Heads(p) => encoder.set_bytes(slot + 1, p),
            Params::Box(p) => encoder.set_bytes(slot + 1, p),
            Params::Planes(p) => encoder.set_bytes(slot + 1, p),
            Params::Image(p) => encoder.set_bytes(slot + 1, p),
            Params::Gemm(p) => encoder.set_bytes(slot + 1, p),
            Params::Attention(p) => encoder.set_bytes(slot + 1, p),
            Params::Shuffle(p) => encoder.set_bytes(slot + 1, p),
            Params::ChannelNorm(p) => encoder.set_bytes(slot + 1, p),
        }
        match self.grid {
            Grid::Threads(threads) => {
                let width = pipeline.max_total_threads_per_threadgroup().min(THREADGROUP);
                encoder.dispatch_threads(MTLSize { width: threads, height: 1, depth: 1 }, MTLSize { width, height: 1, depth: 1 });
            }
            Grid::Groups { across, down, threads } => {
                encoder.dispatch_thread_groups(MTLSize { width: across, height: down, depth: 1 }, MTLSize { width: threads, height: 1, depth: 1 });
            }
        }
        drop(encoder);
        Ok((MetalStorage::new(output, device.clone(), count, self.dtype), self.shape.clone()))
    }
}

fn elementwise_name(kernel: &'static str, suffix: &str) -> candle_core::Result<&'static str> {
    static NAMES: LazyLock<Mutex<HashMap<(&'static str, String), &'static str>>> = LazyLock::new(Mutex::default);
    let mut names = NAMES.lock().unwrap_or_else(PoisonError::into_inner);
    Ok(*names.entry((kernel, suffix.to_owned())).or_insert_with(|| String::leak(format!("{kernel}_{suffix}"))))
}

impl CustomOp1 for Launch {
    fn name(&self) -> &'static str {
        self.kernel
    }

    fn cpu_fwd(&self, _: &CpuStorage, _: &Layout) -> candle_core::Result<(CpuStorage, Shape)> {
        candle_core::bail!("{} runs on Metal only", self.kernel)
    }

    fn metal_fwd(&self, s: &MetalStorage, l: &Layout) -> candle_core::Result<(MetalStorage, Shape)> {
        self.encode(s, l)
    }
}
