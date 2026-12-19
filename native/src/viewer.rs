use std::cell::RefCell;
use std::rc::{Rc, Weak};
use std::sync::Arc;

use filmlab_engine::darkroom::DepthMap;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{AllocAnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{NSAutoresizingMaskOptions, NSView, NSWindowOrderingMode};
use objc2_core_foundation::CGSize;
use objc2_core_graphics::{CGColor, CGColorSpace};
use objc2_foundation::{NSRunLoop, NSRunLoopCommonModes};
use objc2_quartz_core::{CAFrameRateRange, CALayer, CAMetalDisplayLink, CAMetalDisplayLinkDelegate, CAMetalDisplayLinkUpdate, CAMetalDrawable, CAMetalLayer};
use rayon::prelude::*;

use crate::camera::{Camera, Native, Rect, Region, Size, rect_of};
use crate::depth::f32_to_f16;
use crate::develop::DisplayFrame;
use crate::glass::renderer_view;
use crate::gpu::{Gpu, GpuTexture, Screen};

pub struct EncodedDepthScan {
    pub id: u64,
    pub width: u32,
    pub height: u32,
    pub data: Vec<u16>,
}

pub fn encode_depth_scan_offscreen(map: &DepthMap) -> Option<EncodedDepthScan> {
    let (w, h) = (map.width as u32, map.height as u32);
    if w < 2 || h < 2 || map.metres.len() != map.width * map.height {
        return None;
    }
    Some(EncodedDepthScan { id: map.id, width: w, height: h, data: encode_depth_scan(map) })
}

const SHADER: &str = r#"
struct Quad {
  rect: vec4f,
  region: vec4f,
  depth_x: vec4f,
  depth_y: vec4f,
  scan: vec4f,
  env: vec4f,
  view: vec4f,
  hover: vec4f,
  sampling: vec4f,
}
@group(0) @binding(0) var photo: texture_2d<f32>;
@group(0) @binding(1) var pick: sampler;
@group(0) @binding(2) var<uniform> quad: Quad;

@group(1) @binding(0) var depth_tex: texture_2d<f32>;
@group(1) @binding(1) var before_tex: texture_2d<f32>;
@group(1) @binding(2) var smooth_pick: sampler;
@group(1) @binding(3) var compare_tex: texture_2d<f32>;
@group(1) @binding(4) var hover_tex: texture_2d<f32>;

const RUBY: vec3f = vec3f(1.0, 0.251, 0.251);
const HOVER_FILL: f32 = 0.38;

struct Out { @builtin(position) at: vec4f, @location(0) uv: vec2f }

@vertex fn vertex(@builtin(vertex_index) i: u32) -> Out {
  let corner = vec2f(f32((i == 1u) || (i == 2u) || (i == 4u)), f32((i == 2u) || (i == 4u) || (i == 5u)));
  let at = mix(quad.rect.xy, quad.rect.zw, corner);
  return Out(vec4f(at, 0.0, 1.0), corner);
}

const LUMA: vec3f = vec3f(0.2126, 0.7152, 0.0722);

fn lin(c: vec3f) -> vec3f {
  return pow(max(c, vec3f(0.0)), vec3f(2.2));
}

fn enc(c: vec3f) -> vec3f {
  return pow(max(c, vec3f(0.0)), vec3f(1.0 / 2.2));
}

fn ign(p: vec2f) -> f32 {
  return fract(52.9829189 * fract(dot(p, vec2f(0.06711056, 0.00583715))));
}

fn hash2(p: vec2f) -> f32 {
  return fract(sin(dot(p, vec2f(127.1, 311.7))) * 43758.5453);
}

fn vnoise(p: vec2f) -> f32 {
  let i = floor(p);
  let f = fract(p);
  let u = f * f * (3.0 - 2.0 * f);
  return mix(
    mix(hash2(i), hash2(i + vec2f(1.0, 0.0)), u.x),
    mix(hash2(i + vec2f(0.0, 1.0)), hash2(i + vec2f(1.0, 1.0)), u.x),
    u.y,
  );
}

fn opal_light(t: f32) -> vec3f {
  let u = clamp(t, 0.0, 1.0);
  let cyan = vec3f(0.68, 0.90, 1.00);
  let orchid = vec3f(0.84, 0.74, 1.00);
  let rose = vec3f(1.00, 0.78, 0.86);
  let pearl = vec3f(1.00, 0.92, 0.80);
  let a = mix(cyan, orchid, smoothstep(0.0, 0.42, u));
  let b = mix(a, rose, smoothstep(0.35, 0.74, u));
  return mix(b, pearl, smoothstep(0.68, 1.0, u));
}

fn shoulder_luma(c: vec3f) -> vec3f {
  let l = max(dot(c, LUMA), 1e-5);
  let k = select(l, 0.84 + 0.16 * (1.0 - exp(-(l - 0.84) / 0.26)), l > 0.84);
  return c * (k / l);
}

fn depth_uv_of(frame_uv: vec2f) -> vec2f {
  return clamp(
    vec2f(
      dot(quad.depth_x.xyz, vec3f(frame_uv, 1.0)),
      dot(quad.depth_y.xyz, vec3f(frame_uv, 1.0)),
    ),
    vec2f(0.001),
    vec2f(0.999),
  );
}

fn safe_uv(uv: vec2f, offset: vec2f, ref_logz: f32) -> vec2f {
  let cand = clamp(uv + offset, vec2f(0.0), vec2f(1.0));
  let f_uv = mix(quad.region.xy, quad.region.zw, cand);
  let tap_logz = textureSampleLevel(depth_tex, smooth_pick, depth_uv_of(f_uv), 0.0).a;
  let same_surface = 1.0 - smoothstep(0.05, 0.14, abs(tap_logz - ref_logz));
  return clamp(uv + offset * same_surface, vec2f(0.0), vec2f(1.0));
}

fn prism_sample(tex: texture_2d<f32>, uv: vec2f, chroma: vec2f, ref_logz: f32, map_region: bool) -> vec3f {
  let ur = safe_uv(uv, chroma, ref_logz);
  let ub = safe_uv(uv, -chroma, ref_logz);
  let pr = select(ur, mix(quad.region.xy, quad.region.zw, ur), map_region);
  let pg = select(uv, mix(quad.region.xy, quad.region.zw, uv), map_region);
  let pb = select(ub, mix(quad.region.xy, quad.region.zw, ub), map_region);
  return vec3f(
    textureSampleLevel(tex, smooth_pick, pr, 0.0).r,
    textureSampleLevel(tex, smooth_pick, pg, 0.0).g,
    textureSampleLevel(tex, smooth_pick, pb, 0.0).b,
  );
}

fn apply_clipping(rgb: vec3f, flags: u32) -> vec3f {
  if flags == 0u {
    return rgb;
  }
  if (flags & 2u) != 0u && max(rgb.r, max(rgb.g, rgb.b)) >= 0.995 {
    return mix(rgb, vec3f(0.96, 0.22, 0.20), 0.85);
  }
  if (flags & 1u) != 0u && min(rgb.r, min(rgb.g, rgb.b)) <= 0.005 {
    return mix(rgb, vec3f(0.18, 0.52, 0.98), 0.85);
  }
  return rgb;
}

fn hover_coverage(frame_uv: vec2f, dx: f32, dy: f32) -> f32 {
  return textureSampleLevel(hover_tex, smooth_pick, frame_uv + vec2f(dx, dy) * quad.hover.yz, 0.0).r;
}

fn hover_over(rgb: vec3f, frame_uv: vec2f) -> vec3f {
  if quad.hover.x < 0.5 {
    return rgb;
  }
  let c = hover_coverage(frame_uv, 0.0, 0.0);
  let tl = hover_coverage(frame_uv, -1.0, -1.0);
  let t = hover_coverage(frame_uv, 0.0, -1.0);
  let tr = hover_coverage(frame_uv, 1.0, -1.0);
  let l = hover_coverage(frame_uv, -1.0, 0.0);
  let r = hover_coverage(frame_uv, 1.0, 0.0);
  let bl = hover_coverage(frame_uv, -1.0, 1.0);
  let b = hover_coverage(frame_uv, 0.0, 1.0);
  let br = hover_coverage(frame_uv, 1.0, 1.0);
  let gx = (tr + 2.0 * r + br) - (tl + 2.0 * l + bl);
  let gy = (bl + 2.0 * b + br) - (tl + 2.0 * t + tr);
  let contour = select(0.0, clamp(length(vec2f(gx, gy)) * 0.5, 0.0, 1.0), c > 0.5);
  return mix(rgb, RUBY, max(c * HOVER_FILL, contour));
}

@fragment fn fragment(input: Out) -> @location(0) vec4f {
  let rim_env = quad.scan.y;
  let veil_env = quad.env.x;
  let wake_env = quad.env.y;
  let has_before = quad.scan.z;
  let scan_active = max(max(rim_env, veil_env), wake_env);
  let frame_uv = mix(quad.region.xy, quad.region.zw, input.uv);
  let compare_mode = quad.view.x;
  let split_x = quad.view.y;
  let clip_flags = u32(quad.view.z + 0.5);
  let has_compare = quad.view.w;
  if scan_active <= 0.0001 && has_before < 0.5 {
    if compare_mode > 0.5 && compare_mode < 1.5 && has_compare > 0.5 && frame_uv.x < split_x {
      return vec4f(textureSampleLevel(compare_tex, smooth_pick, frame_uv, quad.sampling.y).rgb, 1.0);
    }
    let rgb = textureSampleLevel(photo, pick, input.uv, quad.sampling.x).rgb;
    return vec4f(hover_over(apply_clipping(rgb, clip_flags), frame_uv), 1.0);
  }

  let scan_t = quad.scan.x;
  let aspect = max(quad.scan.w, 0.1);
  let time_s = quad.env.z;
  let lens_px = quad.env.w;

  let ds = textureSampleLevel(depth_tex, smooth_pick, depth_uv_of(frame_uv), 0.0);
  let field = ds.r;
  let n_xy = ds.gb;
  let logz_u = ds.a;

  let s = field - scan_t;
  let g = vec2f(dpdx(field), dpdy(field));
  let g_len = length(g);
  let cliff = smoothstep(0.010, 0.036, g_len);

  let w_rim = max(0.022, 1.65 * g_len);
  let rim = exp(-(s / w_rim) * (s / w_rim));
  let halo = exp(-(s / (w_rim * 2.4)) * (s / (w_rim * 2.4)));
  let veil = smoothstep(-w_rim * 0.9, w_rim * 1.1, s) * exp(-max(s, 0.0) / 0.135);
  let wake = smoothstep(0.0, 0.04, s) * exp(-max(s, 0.0) / 0.28);
  let reveal = smoothstep(-0.75 * w_rim, 0.75 * w_rim, s);

  let px = vec2f(abs(dpdx(input.uv).x), abs(dpdy(input.uv).y));
  let smooth_dir = normalize(vec2f(0.16, -0.98) + n_xy * 0.45);
  let chroma = smooth_dir * px * lens_px * rim * rim_env * (1.0 - 0.5 * cliff);

  let after = lin(prism_sample(photo, input.uv, chroma, logz_u, false));
  var before = after;
  if has_before > 0.5 {
    before = lin(prism_sample(before_tex, input.uv, chroma, logz_u, true));
  }
  let base = mix(before, after, reveal);

  let nz = sqrt(max(1.0 - clamp(dot(n_xy, n_xy), 0.0, 0.90), 0.10));
  let surf_n = normalize(vec3f(n_xy * 0.85, nz));

  let light_dir = normalize(vec3f(0.22, -0.78, 0.58));
  let half_v = normalize(light_dir + vec3f(0.0, 0.0, 1.0));
  let ndoth = max(dot(surf_n, half_v), 0.0);
  let fresnel = pow(1.0 - clamp(surf_n.z, 0.0, 1.0), 2.4) * (1.0 - 0.55 * cliff);
  let grazing = clamp(dot(surf_n, light_dir) - light_dir.z, -0.18, 0.26);

  let q = frame_uv * vec2f(aspect, 1.0);
  let drift = vnoise(q * 1.45 + vec2f(0.0, -time_s * 0.14));
  let phase = clamp(0.16 + 2.4 * max(s, 0.0) + 0.22 * drift + 0.28 * (1.0 - surf_n.z), 0.0, 1.0);
  let prism_col = opal_light(phase);
  let crest_col = mix(opal_light(0.14 + 0.24 * drift), vec3f(0.96, 0.98, 1.0), 0.52);

  let base_l = max(dot(base, LUMA), 0.0);
  let headroom = mix(1.0, 0.34, smoothstep(0.22, 0.80, base_l));
  let shadow_gate = mix(0.32, 1.0, smoothstep(0.012, 0.12, base_l));

  var out_lin = base * exp2(0.16 * grazing * (rim * 0.7 + veil * 0.5) * veil_env);

  let veil_alpha = clamp(veil * 0.19 * veil_env * shadow_gate * mix(1.0, 0.55, smoothstep(0.30, 0.85, base_l)), 0.0, 0.22);
  let screen_veil = out_lin + (vec3f(1.0) - clamp(out_lin, vec3f(0.0), vec3f(1.0))) * prism_col * veil_alpha;
  out_lin = screen_veil;

  let sheen = (pow(ndoth, 24.0) * 0.65 + fresnel * 0.45) * (rim * 1.1 + veil * 0.55) * (1.0 - 0.45 * cliff);
  out_lin += crest_col * rim * 0.28 * rim_env * headroom;
  out_lin += prism_col * halo * 0.09 * rim_env * headroom * shadow_gate;
  out_lin += mix(prism_col, vec3f(1.0, 0.99, 0.97), 0.50) * sheen * 0.30 * rim_env * headroom;

  let region_span = quad.region.zw - quad.region.xy;
  let is_detail = min(region_span.x, region_span.y) < 0.95;
  let step = px * select(5.0, 2.0, is_detail);
  let coarse = (
    lin(textureSampleLevel(photo, smooth_pick, input.uv, 0.0).rgb)
    + lin(textureSampleLevel(photo, smooth_pick, clamp(input.uv + vec2f(step.x, step.y), vec2f(0.0), vec2f(1.0)), 0.0).rgb)
    + lin(textureSampleLevel(photo, smooth_pick, clamp(input.uv + vec2f(-step.x, step.y), vec2f(0.0), vec2f(1.0)), 0.0).rgb)
    + lin(textureSampleLevel(photo, smooth_pick, clamp(input.uv + vec2f(step.x, -step.y), vec2f(0.0), vec2f(1.0)), 0.0).rgb)
    + lin(textureSampleLevel(photo, smooth_pick, clamp(input.uv + vec2f(-step.x, -step.y), vec2f(0.0), vec2f(1.0)), 0.0).rgb)
  ) * 0.2;
  let hi = max(dot(coarse, LUMA) - 0.56, 0.0);
  out_lin += vec3f(1.0, 0.36, 0.14) * hi * 0.32 * wake * wake_env;

  let final_srgb = enc(shoulder_luma(max(out_lin, vec3f(0.0))));
  let dither = (ign(input.at.xy) - 0.5) / 255.0;
  return vec4f(hover_over(clamp(final_srgb + dither, vec3f(0.0), vec3f(1.0)), frame_uv), 1.0);
}
"#;

const MIP_SHADER: &str = r#"
@group(0) @binding(0) var finer: texture_2d<f32>;

@vertex fn vertex(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
  let corner = vec2f(f32((i << 1u) & 2u), f32(i & 2u));
  return vec4f(corner * 2.0 - 1.0, 0.0, 1.0);
}

fn tap(at: vec2i) -> vec3f {
  let last = vec2i(textureDimensions(finer)) - 1;
  return pow(max(textureLoad(finer, min(at, last), 0).rgb, vec3f(0.0)), vec3f(2.2));
}

@fragment fn fragment(@builtin(position) at: vec4f) -> @location(0) vec4f {
  let base = vec2i(at.xy) * 2;
  let mean = (tap(base) + tap(base + vec2i(1, 0)) + tap(base + vec2i(0, 1)) + tap(base + vec2i(1, 1))) * 0.25;
  return vec4f(pow(mean, vec3f(1.0 / 2.2)), 1.0);
}
"#;

#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub enum CompareView {
    #[default]
    Normal,
    Split(f32),
    SideBySide,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Layer {
    Fit,
    Detail,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Scan {
    pub scan_t: f32,
    pub rim_env: f32,
    pub veil_env: f32,
    pub wake_env: f32,
    pub time_s: f32,
    pub has_before: bool,
    pub depth_affine: [f32; 6],
}

enum Backing {
    Owned(wgpu::Texture),
    Shared(Arc<GpuTexture>),
    Pyramid { texture: wgpu::Texture, source: Option<Arc<GpuTexture>> },
}

impl Backing {
    fn texture(&self) -> &wgpu::Texture {
        match self {
            Backing::Owned(t) | Backing::Pyramid { texture: t, .. } => t,
            Backing::Shared(g) => g.texture(),
        }
    }

    fn destroy(self) {
        match self {
            Backing::Owned(t) | Backing::Pyramid { texture: t, .. } => t.destroy(),
            Backing::Shared(_) => {}
        }
    }
}

struct Shown {
    id: u64,
    region: Region,
    size: (u32, u32),
    backing: Backing,
    view: wgpu::TextureView,
    uniform: wgpu::Buffer,
    nearest: wgpu::BindGroup,
    linear: wgpu::BindGroup,
}

impl Shown {
    fn destroy(self) {
        self.backing.destroy();
        self.uniform.destroy();
    }
}

struct DepthTex {
    id: u64,
    texture: wgpu::Texture,
    view: wgpu::TextureView,
}

impl DepthTex {
    fn destroy(self) {
        self.texture.destroy();
    }
}

struct HoverMask {
    size: (u32, u32),
    texture: wgpu::Texture,
    view: wgpu::TextureView,
}

/// When the input behind the next frame happened, kept only when profiling: the time from it to the frame's
/// present is plotted in Tracy.
#[derive(Default)]
struct InputMark {
    #[cfg(feature = "profile")]
    at: Option<std::time::Instant>,
}

impl InputMark {
    #[cfg(feature = "profile")]
    fn set(&mut self, at: std::time::Instant) {
        self.at = Some(at);
    }

    #[cfg(not(feature = "profile"))]
    fn set(&mut self, _: std::time::Instant) {}

    #[cfg(feature = "profile")]
    fn presented(&mut self) {
        if let Some(at) = self.at.take()
            && let Some(client) = tracy_client::Client::running()
        {
            client.plot(tracy_client::plot_name!("input to present ms"), at.elapsed().as_secs_f64() * 1000.0);
        }
    }

    #[cfg(not(feature = "profile"))]
    fn presented(&mut self) {}
}

struct BeforeTex {
    id: u64,
    size: (u32, u32),
    backing: Backing,
    view: wgpu::TextureView,
}

impl BeforeTex {
    fn destroy(self) {
        self.backing.destroy();
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Scene {
    pub camera: Camera,
    pub native: Native,
    pub stage: Rect,
    pub drawable: (u32, u32),
    pub background: [f64; 3],
    pub scan: Option<Scan>,
    pub compare: CompareView,
    pub clipping: u8,
}

/// The photo layer and the display link that presents into it once a vsync while a scene waits, paused otherwise.
struct Target {
    layer: Retained<CAMetalLayer>,
    link: Retained<CAMetalDisplayLink>,
    _vsync: Retained<Vsync>,
    drawable: Option<(u32, u32)>,
    largest: u32,
    scale: Option<f64>,
}

/// Downsamples a texture's first level into the rest, averaging in linear light, so a frame drawn smaller than its
/// pixels is filtered trilinearly instead of skipping texels.
struct Mipper {
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
}

/// Everything the viewer draws with. The display link and the editor reach it through one `RefCell` on the main
/// thread: the editor hands it scenes and frames, the display link presents the latest scene at the next vsync.
struct Canvas {
    me: Weak<RefCell<Canvas>>,
    screen: Screen,
    view: Retained<NSView>,
    target: Option<Target>,
    parked: bool,
    parked_background: Option<[f64; 3]>,
    pipeline: wgpu::RenderPipeline,
    binds: wgpu::BindGroupLayout,
    scan_binds: wgpu::BindGroupLayout,
    nearest: wgpu::Sampler,
    linear: wgpu::Sampler,
    mipper: Mipper,
    fallback_depth_view: wgpu::TextureView,
    fallback_before_view: wgpu::TextureView,
    fallback_hover_view: wgpu::TextureView,
    hover: Option<HoverMask>,
    input: InputMark,
    depth: Option<DepthTex>,
    before: Option<BeforeTex>,
    compare: Option<Shown>,
    scan_bind: wgpu::BindGroup,
    fit: Option<Shown>,
    detail: Option<Shown>,
    pending: Option<Scene>,
    drawn: Option<Scene>,
    dirty: bool,
    needs_poll: bool,
}

pub struct Viewer {
    canvas: Rc<RefCell<Canvas>>,
}

const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Bgra8Unorm;
const PYRAMID_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;
const UNIFORM_BYTES: u64 = 144;
const HOVER_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::R8Unorm;
const VSYNC_RATE: CAFrameRateRange = CAFrameRateRange { minimum: 60.0, maximum: 120.0, preferred: 120.0 };

impl Viewer {
    pub fn new(window: &gpui_kit::Window, gpu: &Gpu) -> Option<Viewer> {
        let mtm = MainThreadMarker::new()?;
        let gpui = renderer_view(window)?;
        let parent = unsafe { gpui.superview() }?;
        let view = NSView::initWithFrame(NSView::alloc(mtm), parent.bounds());
        let screen = gpu.screen()?;
        crate::gpu::register_screen(&screen.device, &screen.queue);
        let plain = CALayer::new();
        let bg = crate::ui::theme::browse_background_rgb();
        let [r, g, b] = bg;
        plain.setBackgroundColor(Some(&CGColor::new_srgb(r, g, b, 1.0)));
        view.setLayer(Some(&plain));
        view.setWantsLayer(true);
        view.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable);
        parent.addSubview_positioned_relativeTo(&view, NSWindowOrderingMode::Below, None);
        let device = &screen.device;
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor { label: Some("viewer"), source: wgpu::ShaderSource::Wgsl(SHADER.into()) });
        let binds = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: None,
            entries: &[
                texture_entry(0),
                sampler_entry(1),
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Buffer { ty: wgpu::BufferBindingType::Uniform, has_dynamic_offset: false, min_binding_size: None },
                    count: None,
                },
            ],
        });
        let scan_binds = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: None,
            entries: &[texture_entry(0), texture_entry(1), sampler_entry(2), texture_entry(3), texture_entry(4)],
        });
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor { label: None, bind_group_layouts: &[Some(&binds), Some(&scan_binds)], immediate_size: 0 });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("viewer"),
            layout: Some(&layout),
            vertex: wgpu::VertexState { module: &module, entry_point: Some("vertex"), compilation_options: Default::default(), buffers: &[] },
            fragment: Some(wgpu::FragmentState { module: &module, entry_point: Some("fragment"), compilation_options: Default::default(), targets: &[Some(FORMAT.into())] }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });
        let nearest = device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Nearest,
            min_filter: wgpu::FilterMode::Nearest,
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            ..Default::default()
        });
        let linear = device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Linear,
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            ..Default::default()
        });
        let mipper = Mipper::new(device);
        let fallback_depth = screen.texture_rgba16f(1, 1);
        screen.write_rgba16f(&fallback_depth, 1, 1, &[f32_to_f16(0.5), 0, 0, f32_to_f16(0.5)]);
        let fallback_depth_view = fallback_depth.create_view(&Default::default());
        let fallback_before = screen.texture_rgba(1, 1);
        screen.write_rgba(&fallback_before, 1, 1, &[0, 0, 0, 255]);
        let fallback_before_view = fallback_before.create_view(&Default::default());
        let fallback_hover = hover_texture(device, (1, 1));
        let fallback_hover_view = fallback_hover.create_view(&Default::default());
        let scan_bind = build_scan_bind(
            device,
            &scan_binds,
            ScanViews { depth: &fallback_depth_view, before: &fallback_before_view, compare: &fallback_before_view, hover: &fallback_hover_view },
            &linear,
        );
        let canvas = Rc::new_cyclic(|me| {
            RefCell::new(Canvas {
                me: me.clone(),
                screen,
                view,
                target: None,
                parked: true,
                parked_background: Some(bg),
                pipeline,
                binds,
                scan_binds,
                nearest,
                linear,
                mipper,
                fallback_depth_view,
                fallback_before_view,
                fallback_hover_view,
                hover: None,
                input: InputMark::default(),
                depth: None,
                before: None,
                compare: None,
                scan_bind,
                fit: None,
                detail: None,
                pending: None,
                drawn: None,
                dirty: true,
                needs_poll: false,
            })
        });
        Some(Viewer { canvas })
    }

    pub fn show(&mut self, layer: Layer, frame: Option<&DisplayFrame>) {
        self.canvas.borrow_mut().show(layer, frame);
    }

    pub fn set_compare(&mut self, frame: Option<&DisplayFrame>) {
        self.canvas.borrow_mut().set_compare(frame);
    }

    pub fn set_depth(&mut self, encoded: Option<&EncodedDepthScan>) {
        self.canvas.borrow_mut().set_depth(encoded);
    }

    pub fn set_before(&mut self, frame: Option<&DisplayFrame>) {
        self.canvas.borrow_mut().set_before(frame);
    }

    /// Shades a coverage mask over the photo, one byte a texel from 0 (outside) to 255 (inside) and spanning the
    /// whole frame: a translucent rubylith with a one-pixel contour, drawn by the viewer itself so a mask that
    /// follows the pointer costs no layout and no image atlas. `None` takes it away.
    pub fn set_hover_mask(&mut self, mask: Option<(u32, u32, &[u8])>) {
        self.canvas.borrow_mut().set_hover_mask(mask);
    }

    /// Notes when the input behind the frames being shown happened, for the latency plot while profiling.
    pub fn mark_input(&mut self, at: std::time::Instant) {
        self.canvas.borrow_mut().input.set(at);
    }

    pub fn has(&self, layer: Layer) -> bool {
        let canvas = self.canvas.borrow();
        match layer {
            Layer::Fit => canvas.fit.is_some(),
            Layer::Detail => canvas.detail.is_some(),
        }
    }

    pub fn park(&mut self, background: [f64; 3]) {
        self.canvas.borrow_mut().park(background);
    }

    pub fn unpark(&mut self) {
        self.canvas.borrow_mut().parked = false;
    }

    /// Asks for `scene` at the next vsync and wakes the display link for it; false when it is already on screen.
    pub fn draw(&mut self, scene: Scene) -> bool {
        self.canvas.borrow_mut().request(scene)
    }
}

impl Canvas {
    fn show(&mut self, layer: Layer, frame: Option<&DisplayFrame>) {
        let slot = match layer {
            Layer::Fit => self.fit.take(),
            Layer::Detail => self.detail.take(),
        };
        let shown = self.upload_shown(slot, frame, layer == Layer::Fit);
        match layer {
            Layer::Fit => self.fit = shown,
            Layer::Detail => self.detail = shown,
        }
        self.dirty = true;
    }

    fn upload_shown(&mut self, slot: Option<Shown>, frame: Option<&DisplayFrame>, mipped: bool) -> Option<Shown> {
        match frame {
            None => {
                if let Some(old) = slot {
                    old.destroy();
                    self.needs_poll = true;
                }
                None
            }
            Some(f) if mipped => Some(self.upload_pyramid(slot, f)),
            Some(f) if f.gpu.is_some() => {
                let gpu = f.gpu.as_ref().unwrap().clone();
                match slot {
                    Some(mut s) if matches!(&s.backing, Backing::Shared(prev) if Arc::ptr_eq(prev, &gpu)) => {
                        s.id = f.id;
                        s.region = f.region;
                        Some(s)
                    }
                    Some(s) => {
                        let uniform = s.uniform;
                        s.backing.destroy();
                        self.needs_poll = true;
                        Some(self.make_shared(f.id, gpu, f.region, Some(uniform)))
                    }
                    None => {
                        self.needs_poll = true;
                        Some(self.make_shared(f.id, gpu, f.region, None))
                    }
                }
            }
            Some(f) => {
                let (kept, old) = match slot {
                    Some(s) if matches!(s.backing, Backing::Owned(_)) && s.size == (f.width, f.height) => (Some(s), None),
                    other => (None, other),
                };
                if let Some(old) = old {
                    old.destroy();
                    self.needs_poll = true;
                }
                let mut shown = kept.unwrap_or_else(|| self.make(f.id, (f.width, f.height)));
                shown.id = f.id;
                self.screen.write_rgba(shown.backing.texture(), f.width, f.height, &f.rgba);
                shown.region = f.region;
                self.needs_poll = true;
                Some(shown)
            }
        }
    }

    /// Copies a frame into a texture with every mip level and fills the levels, keeping the texture (and the bind
    /// groups made for it) from one frame to the next while the size stays.
    fn upload_pyramid(&mut self, slot: Option<Shown>, frame: &DisplayFrame) -> Shown {
        let size = frame.gpu.as_ref().map_or((frame.width, frame.height), |g| (g.width, g.height));
        let mut shown = match slot {
            Some(s) if matches!(s.backing, Backing::Pyramid { .. }) && s.size == size => s,
            other => {
                let uniform = other.map(|old| {
                    old.backing.destroy();
                    old.uniform
                });
                let texture = pyramid_texture(&self.screen.device, size);
                self.build_shown(frame.id, Backing::Pyramid { texture, source: None }, size, frame.region, uniform)
            }
        };
        if let Backing::Pyramid { texture, source } = &mut shown.backing {
            match &frame.gpu {
                Some(gpu) => self.mipper.fill(&self.screen, texture, Some(gpu.texture())),
                None => {
                    self.screen.write_rgba(texture, size.0, size.1, &frame.rgba);
                    self.mipper.fill(&self.screen, texture, None);
                }
            }
            *source = frame.gpu.clone();
        }
        shown.id = frame.id;
        shown.region = frame.region;
        self.needs_poll = true;
        shown
    }

    fn set_compare(&mut self, frame: Option<&DisplayFrame>) {
        let wanted = frame.map(|f| f.id);
        if self.compare.as_ref().map(|c| c.id) == wanted {
            return;
        }
        let slot = self.compare.take();
        self.compare = self.upload_shown(slot, frame, true);
        self.rebuild_scan_bind();
    }

    fn set_depth(&mut self, encoded: Option<&EncodedDepthScan>) {
        let wanted = encoded.map(|e| e.id);
        if self.depth.as_ref().map(|d| d.id) == wanted {
            return;
        }
        if let Some(old) = self.depth.take() {
            old.destroy();
            self.needs_poll = true;
        }
        self.depth = encoded.map(|e| {
            let texture = self.screen.texture_rgba16f(e.width, e.height);
            self.screen.write_rgba16f(&texture, e.width, e.height, &e.data);
            let view = texture.create_view(&Default::default());
            self.needs_poll = true;
            DepthTex { id: e.id, texture, view }
        });
        self.rebuild_scan_bind();
    }

    fn set_before(&mut self, frame: Option<&DisplayFrame>) {
        let wanted = frame.map(|f| f.id);
        if self.before.as_ref().map(|b| b.id) == wanted {
            return;
        }
        let slot = self.before.take();
        self.before = match frame {
            None => {
                if let Some(old) = slot {
                    old.destroy();
                    self.needs_poll = true;
                }
                None
            }
            Some(f) if f.gpu.is_some() => {
                if let Some(old) = slot {
                    old.destroy();
                }
                let gpu = f.gpu.as_ref().unwrap().clone();
                let view = gpu.texture().create_view(&Default::default());
                self.needs_poll = true;
                Some(BeforeTex { id: f.id, size: (f.width, f.height), backing: Backing::Shared(gpu), view })
            }
            Some(f) => {
                let (kept, old) = match slot {
                    Some(b) if matches!(b.backing, Backing::Owned(_)) && b.size == (f.width, f.height) => (Some(b), None),
                    other => (None, other),
                };
                if let Some(old) = old {
                    old.destroy();
                    self.needs_poll = true;
                }
                let id = f.id;
                let mut tex = kept.unwrap_or_else(|| {
                    let texture = self.screen.texture_rgba(f.width, f.height);
                    let view = texture.create_view(&Default::default());
                    BeforeTex { id, size: (f.width, f.height), backing: Backing::Owned(texture), view }
                });
                tex.id = id;
                self.screen.write_rgba(tex.backing.texture(), f.width, f.height, &f.rgba);
                self.needs_poll = true;
                Some(tex)
            }
        };
        self.rebuild_scan_bind();
    }

    fn rebuild_scan_bind(&mut self) {
        let views = ScanViews {
            depth: self.depth.as_ref().map_or(&self.fallback_depth_view, |d| &d.view),
            before: self.before.as_ref().map_or(&self.fallback_before_view, |b| &b.view),
            compare: self.compare.as_ref().map_or(&self.fallback_before_view, |c| &c.view),
            hover: self.hover.as_ref().map_or(&self.fallback_hover_view, |h| &h.view),
        };
        self.scan_bind = build_scan_bind(&self.screen.device, &self.scan_binds, views, &self.linear);
        self.dirty = true;
    }

    fn set_hover_mask(&mut self, mask: Option<(u32, u32, &[u8])>) {
        let Some((width, height, coverage)) = mask.filter(|(w, h, coverage)| *w > 0 && *h > 0 && coverage.len() == *w as usize * *h as usize) else {
            if let Some(old) = self.hover.take() {
                old.texture.destroy();
                self.needs_poll = true;
                self.rebuild_scan_bind();
            }
            return;
        };
        let reused = self.hover.as_ref().is_some_and(|m| m.size == (width, height));
        if !reused {
            if let Some(old) = self.hover.take() {
                old.texture.destroy();
            }
            let texture = hover_texture(&self.screen.device, (width, height));
            let view = texture.create_view(&Default::default());
            self.hover = Some(HoverMask { size: (width, height), texture, view });
        }
        if let Some(mask) = &self.hover {
            self.screen.queue.write_texture(
                mask.texture.as_image_copy(),
                coverage,
                wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(width), rows_per_image: Some(height) },
                wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
            );
        }
        self.needs_poll = true;
        if reused {
            self.dirty = true;
        } else {
            self.rebuild_scan_bind();
        }
    }

    fn make(&self, id: u64, size: (u32, u32)) -> Shown {
        let texture = self.screen.texture_rgba(size.0, size.1);
        self.build_shown(id, Backing::Owned(texture), size, crate::camera::WHOLE, None)
    }

    fn make_shared(&self, id: u64, gpu: Arc<GpuTexture>, region: Region, uniform: Option<wgpu::Buffer>) -> Shown {
        let size = (gpu.width, gpu.height);
        self.build_shown(id, Backing::Shared(gpu), size, region, uniform)
    }

    fn build_shown(&self, id: u64, backing: Backing, size: (u32, u32), region: Region, uniform: Option<wgpu::Buffer>) -> Shown {
        let view = backing.texture().create_view(&Default::default());
        let uniform = uniform.unwrap_or_else(|| {
            self.screen.device.create_buffer(&wgpu::BufferDescriptor {
                label: None,
                size: UNIFORM_BYTES,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        });
        let bind = |sampler: &wgpu::Sampler| {
            self.screen.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: None,
                layout: &self.binds,
                entries: &[
                    wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&view) },
                    wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::Sampler(sampler) },
                    wgpu::BindGroupEntry { binding: 2, resource: uniform.as_entire_binding() },
                ],
            })
        };
        let (nearest, linear) = (bind(&self.nearest), bind(&self.linear));
        Shown { id, region, size, backing, view, uniform, nearest, linear }
    }

    // why: in Browse the viewer shows only the background; a plain layer filled with it stands in for the Metal
    // layer, whose window-sized drawables go with it
    fn park(&mut self, background: [f64; 3]) {
        if self.parked {
            if self.parked_background != Some(background) {
                let [r, g, b] = background;
                if let Some(layer) = self.view.layer() {
                    layer.setBackgroundColor(Some(&CGColor::new_srgb(r, g, b, 1.0)));
                }
                self.parked_background = Some(background);
            }
            return;
        }
        let plain = CALayer::new();
        let [r, g, b] = background;
        plain.setBackgroundColor(Some(&CGColor::new_srgb(r, g, b, 1.0)));
        self.view.setLayer(Some(&plain));
        self.parked_background = Some(background);
        self.target = None;
        self.pending = None;
        if let Some(old) = self.fit.take() {
            old.destroy();
        }
        if let Some(old) = self.detail.take() {
            old.destroy();
        }
        if let Some(old) = self.depth.take() {
            old.destroy();
        }
        if let Some(old) = self.before.take() {
            old.destroy();
        }
        if let Some(old) = self.compare.take() {
            old.destroy();
        }
        if let Some(old) = self.hover.take() {
            old.texture.destroy();
        }
        let views = ScanViews { depth: &self.fallback_depth_view, before: &self.fallback_before_view, compare: &self.fallback_before_view, hover: &self.fallback_hover_view };
        self.scan_bind = build_scan_bind(&self.screen.device, &self.scan_binds, views, &self.linear);
        self.drawn = None;
        self.needs_poll = false;
        self.parked = true;
        crate::gpu::clear_screen_pool();
        let _ = self.screen.device.poll(wgpu::PollType::Poll);
        self.screen.queue.on_submitted_work_done(crate::perf::poll_screen_soon);
    }

    fn request(&mut self, scene: Scene) -> bool {
        if self.parked || (!self.dirty && self.pending.is_none() && self.drawn == Some(scene)) {
            return false;
        }
        if self.target.is_none() {
            self.target = MainThreadMarker::new().and_then(|mtm| Target::new(&self.screen, &self.view, self.me.clone(), mtm));
        }
        // why: before a photo's first frame the layer only shows the background, which a 1×1 drawable stretched
        // over it shows as well
        let empty = self.fit.is_none() && self.detail.is_none();
        let Some(target) = self.target.as_mut() else { return false };
        if let Some(window) = self.view.window() {
            target.rescale(window.backingScaleFactor());
        }
        target.resize(if empty { (1, 1) } else { scene.drawable });
        self.pending = Some(scene);
        target.link.setPaused(false);
        true
    }

    fn present(&mut self, update: &CAMetalDisplayLinkUpdate) {
        if let Some(scene) = self.pending.take() {
            let _zone = crate::profile::zone!("present");
            let drawable = update.drawable();
            if self.encode(scene, &drawable).is_some() {
                self.drawn = Some(scene);
                self.dirty = false;
                self.input.presented();
                crate::profile::presented();
            }
        }
        if let Some(target) = &self.target {
            target.link.setPaused(true);
        }
    }

    fn encode(&mut self, scene: Scene, drawable: &ProtocolObject<dyn CAMetalDrawable>) -> Option<()> {
        let output = self.wrap_drawable(drawable);
        let target = output.create_view(&Default::default());
        let mut encoder = self.screen.device.create_command_encoder(&Default::default());
        let binds: Vec<&wgpu::BindGroup> = match scene.compare {
            CompareView::SideBySide => {
                let gap = 6.0;
                let half_w = ((scene.stage.width - gap) / 2.0).max(1.0);
                let left_stage = Rect { x: scene.stage.x, y: scene.stage.y, width: half_w, height: scene.stage.height };
                let right_stage = Rect { x: scene.stage.x + half_w + gap, y: scene.stage.y, width: half_w, height: scene.stage.height };
                let half_vp = Size { width: half_w, height: scene.stage.height };
                let half_cam = crate::camera::camera_of(crate::camera::Zoom::Fit, scene.native, half_vp);
                let left_scene = Scene { stage: left_stage, camera: half_cam, compare: CompareView::Normal, clipping: 0, scan: None, ..scene };
                let right_scene = Scene { stage: right_stage, camera: half_cam, compare: CompareView::Normal, ..scene };
                let mut list = Vec::new();
                if let Some(compare) = &self.compare {
                    list.push(self.bind(compare, left_scene));
                }
                for shown in [&self.fit, &self.detail].into_iter().flatten() {
                    list.push(self.bind(shown, right_scene));
                }
                list
            }
            _ => [&self.fit, &self.detail].into_iter().flatten().map(|shown| self.bind(shown, scene)).collect(),
        };
        {
            let [r, g, b] = scene.background;
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: None,
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &target,
                    resolve_target: None,
                    depth_slice: None,
                    ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color { r, g, b, a: 1.0 }), store: wgpu::StoreOp::Store },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(1, &self.scan_bind, &[]);
            for bind in binds {
                pass.set_bind_group(0, bind, &[]);
                pass.draw(0..6, 0..1);
            }
        }
        self.screen.queue.submit([encoder.finish()]);
        present_after_submitted(&self.screen.queue, drawable)?;
        // why: wgpu frees dropped textures and spent upload staging only after the submission completes and is polled
        let _ = self.screen.device.poll(wgpu::PollType::Poll);
        if std::mem::take(&mut self.needs_poll) {
            self.screen.queue.on_submitted_work_done(crate::perf::poll_screen_soon);
        }
        Some(())
    }

    // why: a display link hands out its own drawables and must be the only one taking them from the layer, so the
    // drawable's Metal texture is wrapped for wgpu instead of going through a wgpu surface
    fn wrap_drawable(&self, drawable: &ProtocolObject<dyn CAMetalDrawable>) -> wgpu::Texture {
        let raw = drawable.texture();
        let (width, height): (usize, usize) = unsafe { (msg_send![&*raw, width], msg_send![&*raw, height]) };
        let (width, height) = (width as u32, height as u32);
        let kind = unsafe { msg_send![&*raw, textureType] };
        let extent = wgpu::hal::CopyExtent { width, height, depth: 1 };
        let hal = unsafe { wgpu::hal::metal::Device::texture_from_raw(raw, FORMAT, kind, 1, 1, extent, None) };
        let desc = wgpu::TextureDescriptor {
            label: Some("viewer drawable"),
            size: wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        };
        unsafe { self.screen.device.create_texture_from_hal::<wgpu::hal::api::Metal>(hal, &desc, wgpu::TextureUses::UNINITIALIZED) }
    }

    fn bind<'a>(&self, shown: &'a Shown, scene: Scene) -> &'a wgpu::BindGroup {
        let viewport = Size { width: scene.stage.width, height: scene.stage.height };
        let r = rect_of(scene.camera, shown.region, scene.native, viewport);
        let (x, y) = (scene.stage.x + r.x, scene.stage.y + r.y);
        let (dw, dh) = (f64::from(scene.drawable.0.max(1)), f64::from(scene.drawable.1.max(1)));
        let ndc = |px: f64, py: f64| [(px / dw * 2.0 - 1.0) as f32, (1.0 - py / dh * 2.0) as f32];
        let [x0, y0] = ndc(x, y);
        let [x1, y1] = ndc(x + r.width, y + r.height);
        let full_r = rect_of(scene.camera, crate::camera::WHOLE, scene.native, viewport);
        let aspect = (full_r.width / full_r.height.max(1.0)) as f32;
        let lens_px = (full_r.width.min(full_r.height) * 0.0028).clamp(2.0, 3.6) as f32;
        let (scan_t, rim_env, veil_env, wake_env, time_s, has_before, aff) = match scene.scan {
            Some(s) if self.depth.is_some() => (
                s.scan_t,
                s.rim_env,
                s.veil_env,
                s.wake_env,
                s.time_s,
                if s.has_before && self.before.is_some() { 1.0 } else { 0.0 },
                s.depth_affine,
            ),
            _ => (0.0, 0.0, 0.0, 0.0, 0.0, 0.0, [1.0, 0.0, 0.0, 0.0, 1.0, 0.0]),
        };
        let (compare_mode, split_x) = match scene.compare {
            CompareView::Split(pos) => (1.0f32, pos.clamp(0.0, 1.0)),
            CompareView::Normal | CompareView::SideBySide => (0.0f32, 0.5f32),
        };
        let has_compare = if self.compare.is_some() { 1.0f32 } else { 0.0f32 };
        let has_hover = if self.hover.is_some() { 1.0f32 } else { 0.0f32 };
        let hover_step = ((shown.region.u1 - shown.region.u0) / r.width.max(1.0), (shown.region.v1 - shown.region.v0) / r.height.max(1.0));
        let photo_lod = mip_level_for(shown.size, r);
        let compare_lod = self.compare.as_ref().map_or(0.0, |c| mip_level_for(c.size, full_r));
        let words = [
            x0, y0, x1, y1,
            shown.region.u0 as f32, shown.region.v0 as f32, shown.region.u1 as f32, shown.region.v1 as f32,
            aff[0], aff[1], aff[2], 0.0,
            aff[3], aff[4], aff[5], 0.0,
            scan_t, rim_env, has_before, aspect,
            veil_env, wake_env, time_s, lens_px,
            compare_mode, split_x, f32::from(scene.clipping), has_compare,
            has_hover, hover_step.0 as f32, hover_step.1 as f32, 0.0,
            photo_lod, compare_lod, 0.0, 0.0,
        ];
        self.screen.queue.write_buffer(&shown.uniform, 0, bytemuck::cast_slice(&words));
        let active = rim_env.max(veil_env).max(wake_env) > 0.0001 || has_before > 0.5 || compare_mode > 0.5 || scene.clipping != 0;
        // why: at 1:1 each texel lands on one device pixel, so nearest keeps the engine's exact values
        let exact = !active && (r.width - f64::from(shown.size.0)).abs() < 0.5 && (r.height - f64::from(shown.size.1)).abs() < 0.5;
        if exact { &shown.nearest } else { &shown.linear }
    }
}

/// The mip level whose texels land one to a device pixel when a `size` texture is drawn over `on_screen`: 0 when it
/// is drawn at its size or larger.
fn mip_level_for(size: (u32, u32), on_screen: Rect) -> f32 {
    let shrink = (f64::from(size.0) / on_screen.width.max(1.0)).max(f64::from(size.1) / on_screen.height.max(1.0));
    shrink.log2().max(0.0) as f32
}

fn present_after_submitted(queue: &wgpu::Queue, drawable: &ProtocolObject<dyn CAMetalDrawable>) -> Option<()> {
    let hal = unsafe { queue.as_hal::<wgpu::hal::api::Metal>() }?;
    let buffer: Option<Retained<AnyObject>> = unsafe { msg_send![hal.as_raw(), commandBuffer] };
    let buffer = buffer?;
    unsafe {
        let _: () = msg_send![&*buffer, presentDrawable: drawable];
        let _: () = msg_send![&*buffer, commit];
    }
    Some(())
}

fn texture_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Texture { sample_type: wgpu::TextureSampleType::Float { filterable: true }, view_dimension: wgpu::TextureViewDimension::D2, multisampled: false },
        count: None,
    }
}

fn sampler_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry { binding, visibility: wgpu::ShaderStages::FRAGMENT, ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering), count: None }
}

impl Mipper {
    fn new(device: &wgpu::Device) -> Mipper {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor { label: Some("viewer mips"), source: wgpu::ShaderSource::Wgsl(MIP_SHADER.into()) });
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: None,
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture { sample_type: wgpu::TextureSampleType::Float { filterable: false }, view_dimension: wgpu::TextureViewDimension::D2, multisampled: false },
                count: None,
            }],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor { label: None, bind_group_layouts: &[Some(&layout)], immediate_size: 0 });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("viewer mips"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState { module: &module, entry_point: Some("vertex"), compilation_options: Default::default(), buffers: &[] },
            fragment: Some(wgpu::FragmentState { module: &module, entry_point: Some("fragment"), compilation_options: Default::default(), targets: &[Some(PYRAMID_FORMAT.into())] }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });
        Mipper { pipeline, layout }
    }

    /// Fills `pyramid`'s levels below the first, after copying `source` into the first when given.
    fn fill(&self, screen: &Screen, pyramid: &wgpu::Texture, source: Option<&wgpu::Texture>) {
        let _zone = crate::profile::zone!("viewer mips");
        let mut encoder = screen.device.create_command_encoder(&Default::default());
        if let Some(source) = source {
            encoder.copy_texture_to_texture(source.as_image_copy(), pyramid.as_image_copy(), pyramid.size());
        }
        let level = |mip: u32| pyramid.create_view(&wgpu::TextureViewDescriptor { base_mip_level: mip, mip_level_count: Some(1), ..Default::default() });
        for mip in 1..pyramid.mip_level_count() {
            let (finer, coarser) = (level(mip - 1), level(mip));
            let bind = screen.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: None,
                layout: &self.layout,
                entries: &[wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&finer) }],
            });
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: None,
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &coarser,
                    resolve_target: None,
                    depth_slice: None,
                    ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::BLACK), store: wgpu::StoreOp::Store },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &bind, &[]);
            pass.draw(0..3, 0..1);
        }
        screen.queue.submit([encoder.finish()]);
    }
}

fn pyramid_texture(device: &wgpu::Device, size: (u32, u32)) -> wgpu::Texture {
    let levels = u32::BITS - size.0.max(size.1).max(1).leading_zeros();
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some("viewer pyramid"),
        size: wgpu::Extent3d { width: size.0.max(1), height: size.1.max(1), depth_or_array_layers: 1 },
        mip_level_count: levels,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: PYRAMID_FORMAT,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::RENDER_ATTACHMENT,
        view_formats: &[],
    })
}

struct ScanViews<'a> {
    depth: &'a wgpu::TextureView,
    before: &'a wgpu::TextureView,
    compare: &'a wgpu::TextureView,
    hover: &'a wgpu::TextureView,
}

fn build_scan_bind(device: &wgpu::Device, layout: &wgpu::BindGroupLayout, views: ScanViews, sampler: &wgpu::Sampler) -> wgpu::BindGroup {
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: None,
        layout,
        entries: &[
            wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(views.depth) },
            wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(views.before) },
            wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::Sampler(sampler) },
            wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::TextureView(views.compare) },
            wgpu::BindGroupEntry { binding: 4, resource: wgpu::BindingResource::TextureView(views.hover) },
        ],
    })
}

fn hover_texture(device: &wgpu::Device, size: (u32, u32)) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some("hover mask"),
        size: wgpu::Extent3d { width: size.0, height: size.1, depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: HOVER_FORMAT,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    })
}

fn encode_depth_scan(map: &DepthMap) -> Vec<u16> {
    let (w, h) = (map.width, map.height);
    let n = w * h;
    let mut logs = Vec::with_capacity(n / 4 + 1);
    let step = (n / 16384).max(1);
    for &z in map.metres.iter().step_by(step) {
        if z.is_finite() && z > 0.0 && z < 2990.0 {
            logs.push(z.clamp(0.1, 2990.0).ln());
        }
    }
    let (lo, hi) = if logs.len() >= 16 {
        logs.sort_unstable_by(f32::total_cmp);
        let p2 = logs[(logs.len() * 2) / 100];
        let p98 = logs[(logs.len() * 98) / 100];
        (p2, p98)
    } else {
        (0.0, 0.0)
    };
    let span = hi - lo;
    let mut arrival = vec![0.0f32; n];
    let mut logz_norm = vec![1.0f32; n];
    let mut raw_logz = vec![f32::NAN; n];
    if span < 0.05 {
        for y in 0..h {
            let v = 1.0 - y as f32 / (h.saturating_sub(1).max(1)) as f32;
            arrival[y * w..(y + 1) * w].fill(v);
            logz_norm[y * w..(y + 1) * w].fill(v);
        }
    } else {
        const BINS: usize = 256;
        let mut hist = [0u32; BINS];
        let inv = 1.0 / span;
        let mut count = 0u32;
        for (i, &z) in map.metres.iter().enumerate() {
            if z.is_finite() && z > 0.0 && z < 2990.0 {
                let lz = z.clamp(0.1, 2990.0).ln();
                raw_logz[i] = lz;
                let u = ((lz - lo) * inv).clamp(0.0, 1.0);
                let b = ((u * (BINS - 1) as f32).round() as usize).min(BINS - 1);
                hist[b] += 1;
                count += 1;
            }
        }
        let mut cdf = [0.0f32; BINS];
        let mut acc = 0.0f32;
        let denom = count.max(1) as f32;
        for (slot, &h_val) in cdf.iter_mut().zip(&hist) {
            let density = (h_val as f32 / denom * BINS as f32).clamp(0.4, 2.4);
            acc += density / BINS as f32;
            *slot = acc;
        }
        let cdf_max = acc.max(1e-5);
        for v in &mut cdf {
            *v /= cdf_max;
        }
        let wm1 = w.saturating_sub(1).max(1) as f32;
        let hm1 = h.saturating_sub(1).max(1) as f32;
        for y in 0..h {
            let v_up = 1.0 - y as f32 / hm1;
            let sky_curtain = 0.88 + 0.14 * v_up;
            for x in 0..w {
                let i = y * w + x;
                let lz = raw_logz[i];
                let sweep = 0.22 * (x as f32 / wm1) + 0.78 * v_up;
                if !lz.is_finite() {
                    arrival[i] = sky_curtain;
                    logz_norm[i] = 1.0;
                } else {
                    let linear = ((lz - lo) * inv).clamp(0.0, 1.0);
                    let f = linear * (BINS - 1) as f32;
                    let idx = (f.floor() as usize).min(BINS - 2);
                    let frac = f - idx as f32;
                    let eq = cdf[idx] * (1.0 - frac) + cdf[idx + 1] * frac;
                    let t = (0.64 * linear + 0.36 * eq) * 0.74 + 0.18 * sweep;
                    let tail = ((linear - 0.88) / 0.12).clamp(0.0, 1.0);
                    arrival[i] = t + tail * 0.08 * v_up;
                    logz_norm[i] = linear;
                }
            }
        }
        arrival = bilateral_smooth(&arrival, &logz_norm, w, h, 6, 0.085);
    }

    let f_px = map.f_px.max(w.max(h) as f32 * 0.35);
    let cx = w as f32 * 0.5;
    let cy = h as f32 * 0.5;
    let mut nx_buf = vec![0.0f32; n];
    let mut ny_buf = vec![0.0f32; n];
    const JUMP_LOG: f32 = 0.14;
    nx_buf
        .par_chunks_mut(w)
        .zip(ny_buf.par_chunks_mut(w))
        .enumerate()
        .for_each(|(y, (nx_row, ny_row))| {
            let ym = y.saturating_sub(1);
            let yp = (y + 1).min(h - 1);
            let py = y as f32 - cy;
            for x in 0..w {
                let i = y * w + x;
                let lc = raw_logz[i];
                if !lc.is_finite() {
                    continue;
                }
                let xm = x.saturating_sub(1);
                let xp = (x + 1).min(w - 1);
                let ll = raw_logz[y * w + xm];
                let lr = raw_logz[y * w + xp];
                let lu = raw_logz[ym * w + x];
                let ld = raw_logz[yp * w + x];
                let ok_l = ll.is_finite() && (ll - lc).abs() < JUMP_LOG;
                let ok_r = lr.is_finite() && (lr - lc).abs() < JUMP_LOG;
                let ok_u = lu.is_finite() && (lu - lc).abs() < JUMP_LOG;
                let ok_d = ld.is_finite() && (ld - lc).abs() < JUMP_LOG;
                let lx = match (ok_l, ok_r) {
                    (true, true) => 0.5 * (lr - ll),
                    (false, true) => lr - lc,
                    (true, false) => lc - ll,
                    (false, false) => 0.0,
                };
                let ly = match (ok_u, ok_d) {
                    (true, true) => 0.5 * (ld - lu),
                    (false, true) => ld - lc,
                    (true, false) => lc - lu,
                    (false, false) => 0.0,
                };
                let px = x as f32 - cx;
                let vx = f_px * lx;
                let vy = f_px * ly;
                let vz = (1.0 + px * lx + py * ly).max(0.25);
                let inv_len = 1.0 / (vx * vx + vy * vy + vz * vz).sqrt().max(1e-5);
                nx_row[x] = (vx * inv_len).clamp(-0.95, 0.95);
                ny_row[x] = (vy * inv_len).clamp(-0.95, 0.95);
            }
        });
    let (nx_smooth, ny_smooth) = rayon::join(
        || blur3(&blur3(&blur3(&nx_buf, w, h), w, h), w, h),
        || blur3(&blur3(&blur3(&ny_buf, w, h), w, h), w, h),
    );

    let mut out = vec![0u16; n * 4];
    out.par_chunks_mut(w * 4).enumerate().for_each(|(y, row)| {
        let row_off = y * w;
        for x in 0..w {
            let i = row_off + x;
            let base = x * 4;
            row[base] = f32_to_f16(arrival[i].clamp(0.0, 1.08));
            row[base + 1] = f32_to_f16(nx_smooth[i]);
            row[base + 2] = f32_to_f16(ny_smooth[i]);
            row[base + 3] = f32_to_f16(logz_norm[i].clamp(0.0, 1.0));
        }
    });
    out
}

fn bilateral_smooth(src: &[f32], guide: &[f32], w: usize, h: usize, passes: usize, sigma_r: f32) -> Vec<f32> {
    let mut cur = src.to_vec();
    let mut tmp = vec![0.0f32; w * h];
    let inv_2s2 = 0.5 / (sigma_r * sigma_r);
    const WEIGHTS: [f32; 5] = [0.12, 0.22, 0.32, 0.22, 0.12];
    const LUT_N: usize = 1024;
    let lut: [f32; LUT_N + 1] = std::array::from_fn(|i| {
        let dg = i as f32 / LUT_N as f32;
        (-(dg * dg) * inv_2s2).exp()
    });
    let range_w = |dg: f32| -> f32 {
        let idx = ((dg.abs() * LUT_N as f32) as usize).min(LUT_N);
        lut[idx]
    };
    for _ in 0..passes {
        tmp.par_chunks_mut(w).enumerate().for_each(|(y, dst)| {
            let row = y * w;
            for x in 0..w {
                let g0 = guide[row + x];
                let mut sum = 0.0f32;
                let mut wsum = 0.0f32;
                for (k, &sw) in WEIGHTS.iter().enumerate() {
                    let nx = (x as isize + k as isize - 2).clamp(0, w.saturating_sub(1) as isize) as usize;
                    let wt = sw * range_w(guide[row + nx] - g0);
                    sum += cur[row + nx] * wt;
                    wsum += wt;
                }
                dst[x] = sum / wsum.max(1e-6);
            }
        });
        cur.par_chunks_mut(w).enumerate().for_each(|(y, dst)| {
            let row = y * w;
            for x in 0..w {
                let g0 = guide[row + x];
                let mut sum = 0.0f32;
                let mut wsum = 0.0f32;
                for (k, &sw) in WEIGHTS.iter().enumerate() {
                    let ny = (y as isize + k as isize - 2).clamp(0, h.saturating_sub(1) as isize) as usize;
                    let idx = ny * w + x;
                    let wt = sw * range_w(guide[idx] - g0);
                    sum += tmp[idx] * wt;
                    wsum += wt;
                }
                dst[x] = sum / wsum.max(1e-6);
            }
        });
    }
    cur
}

fn blur3(src: &[f32], w: usize, h: usize) -> Vec<f32> {
    let mut tmp = vec![0.0f32; w * h];
    tmp.par_chunks_mut(w).enumerate().for_each(|(y, dst)| {
        let row = &src[y * w..][..w];
        for x in 0..w {
            let xm = x.saturating_sub(1);
            let xp = (x + 1).min(w - 1);
            dst[x] = 0.25 * row[xm] + 0.5 * row[x] + 0.25 * row[xp];
        }
    });
    let mut dst = vec![0.0f32; w * h];
    dst.par_chunks_mut(w).enumerate().for_each(|(y, out)| {
        let ym = &tmp[y.saturating_sub(1) * w..][..w];
        let yc = &tmp[y * w..][..w];
        let yp = &tmp[(y + 1).min(h - 1) * w..][..w];
        for x in 0..w {
            out[x] = 0.25 * ym[x] + 0.5 * yc[x] + 0.25 * yp[x];
        }
    });
    dst
}

impl Drop for Viewer {
    fn drop(&mut self) {
        let mut canvas = self.canvas.borrow_mut();
        canvas.target = None;
        canvas.view.removeFromSuperview();
    }
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "FilmlabViewerVsync"]
    #[ivars = Weak<RefCell<Canvas>>]
    struct Vsync;

    unsafe impl NSObjectProtocol for Vsync {}

    unsafe impl CAMetalDisplayLinkDelegate for Vsync {
        #[unsafe(method(metalDisplayLink:needsUpdate:))]
        fn needs_update(&self, _link: &CAMetalDisplayLink, update: &CAMetalDisplayLinkUpdate) {
            if let Some(canvas) = self.ivars().upgrade()
                && let Ok(mut canvas) = canvas.try_borrow_mut()
            {
                canvas.present(update);
            }
        }
    }
);

impl Vsync {
    fn new(mtm: MainThreadMarker, canvas: Weak<RefCell<Canvas>>) -> Retained<Vsync> {
        let this = Vsync::alloc(mtm).set_ivars(canvas);
        unsafe { msg_send![super(this), init] }
    }
}

impl Target {
    fn new(screen: &Screen, view: &NSView, canvas: Weak<RefCell<Canvas>>, mtm: MainThreadMarker) -> Option<Target> {
        let layer = CAMetalLayer::new();
        {
            let device = unsafe { screen.device.as_hal::<wgpu::hal::api::Metal>() }?;
            layer.setDevice(Some(&**device.raw_device()));
        }
        layer.setOpaque(true);
        // why: the engine's pixels are sRGB; naming the layer's space lets macOS colour-manage them to the
        // display, rather than showing them as the panel's native (P3) values
        let srgb = CGColorSpace::with_name(Some(unsafe { objc2_core_graphics::kCGColorSpaceSRGB }));
        layer.setColorspace(srgb.as_deref());
        view.setLayer(Some(&layer));
        let vsync = Vsync::new(mtm, canvas);
        let link = CAMetalDisplayLink::initWithMetalLayer(CAMetalDisplayLink::alloc(), &layer);
        link.setDelegate(Some(ProtocolObject::from_ref(&*vsync)));
        link.setPreferredFrameLatency(1.0);
        link.setPreferredFrameRateRange(VSYNC_RATE);
        link.setPaused(true);
        unsafe { link.addToRunLoop_forMode(&NSRunLoop::mainRunLoop(), NSRunLoopCommonModes) };
        Some(Target { layer, link, _vsync: vsync, drawable: None, largest: screen.device.limits().max_texture_dimension_2d, scale: None })
    }

    fn rescale(&mut self, scale: f64) {
        if self.scale != Some(scale) {
            self.layer.setContentsScale(scale);
            self.scale = Some(scale);
        }
    }

    fn resize(&mut self, drawable: (u32, u32)) {
        let (w, h) = (drawable.0.min(self.largest), drawable.1.min(self.largest));
        if self.drawable == Some((w, h)) || w == 0 || h == 0 {
            return;
        }
        self.layer.setDrawableSize(CGSize::new(f64::from(w), f64::from(h)));
        self.drawable = Some((w, h));
    }
}

impl Drop for Target {
    fn drop(&mut self) {
        self.link.invalidate();
    }
}
