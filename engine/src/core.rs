use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;

use lightcraft_engine::Session;
use lightcraft_engine::catalog::{Catalog, ColorLabel, Flag, MediaKind, Meta, Op, Photo, PhotoId, Source};
use lightcraft_engine::develop::{CONTROLS, EmbeddedLens, SettingsGroup, apply_partial, controls as specs, extract_groups};
use lightcraft_engine::pipeline::local::{effective_wb, normalize_wb};
use lightcraft_engine::export::{ExportOptions, MetadataPolicy, encode_rendered, export_metadata, output_size};
use lightcraft_engine::media::{DecodedSource, SourceLevel, source_info};
use lightcraft_engine::pipeline::geometry::Frame as Geometry;
use lightcraft_engine::pipeline::masks::Mattes;
use lightcraft_engine::pipeline::{self, MaskView, OutputDepth, OutputSpace, Overlay, PixelWindow, Quality, RenderRequest, ScenePlanes, SourceInfo, StageCache};
use lightcraft_engine::sidecar::{OWNED, OWNED_IF_STATED, merge_into, parse_sidecar, sidecar_packet};
use serde::{Deserialize, Serialize};

pub use lightcraft_engine::develop::{DevelopSettings, WbMode};
pub use lightcraft_engine::pipeline::stop::Wanted;
use lightcraft_engine::pipeline::stop;

use crate::darkroom::{BloomField, Darkroom, DepthField, DepthMap, PhysicalRequest, PrintMeter, SceneSemantics, SemanticKind, SemanticPlane, TIER_EMBEDDED};
use crate::film::{Capture, Developer, FilmChain, FilmRequest, Light, LutLibrary, Scan, Scene, Textured, Toned};
use crate::texture::{self, Region, Size};
use serde_json::Value;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Facts {
    pub name: String,
    pub format: String,
    pub kind: MediaKind,
    pub width: u32,
    pub height: u32,
    pub captured: Option<String>,
    pub meta: Meta,
    pub as_shot_wb: Option<(f64, f64)>,
    pub embedded_lens: Option<EmbeddedLens>,
    pub preview_only: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Probed {
    facts: Facts,
    defaults: DevelopSettings,
    embedded_xmp: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PhotoState {
    pub settings: DevelopSettings,
    pub rating: u8,
    pub flag: Flag,
    pub label: Option<ColorLabel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub film: Option<Value>,
}

const FILMLAB_NS: &str = "http://ns.filmlab.app/1.0/";

fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

fn xml_unescape(text: &str) -> String {
    text.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'").replace("&amp;", "&")
}

fn with_film(packet: String, film: Option<&Value>) -> String {
    let Some(film) = film else { return packet };
    let Some(close) = packet.find("  </rdf:Description>") else { return packet };
    let mut out = packet.clone();
    out.insert_str(close, &format!("   <fl:film>{}</fl:film>\n", xml_escape(&film.to_string())));
    match out.find("xmlns:lc=") {
        Some(at) => out.insert_str(at, &format!("xmlns:fl=\"{FILMLAB_NS}\"\n    ")),
        None => return packet,
    }
    out
}

pub fn film_of(packet: &str) -> Option<Value> {
    let element = packet.split_once("<fl:film>").and_then(|(_, rest)| rest.split_once("</fl:film>")).map(|(v, _)| v);
    let attribute = packet.split_once("fl:film=\"").and_then(|(_, rest)| rest.split_once('"')).map(|(v, _)| v);
    serde_json::from_str(&xml_unescape(element.or(attribute)?)).ok()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ViewRequest {
    max_w: usize,
    max_h: usize,
    #[serde(default = "yes")]
    apply_crop: bool,
    #[serde(default)]
    stages: Option<String>,
    #[serde(default)]
    window: Option<[usize; 4]>,
    #[serde(default)]
    overlay: Option<OverlayRequest>,
    #[serde(default)]
    film: Option<FilmRequest>,
    #[serde(default)]
    curve_input: bool,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    zero_copy: bool,
}

#[derive(Deserialize, Clone, Copy, Default)]
#[serde(rename_all = "camelCase")]
enum MaskViewRequest {
    #[default]
    Color,
    ColorOnBw,
    ImageOnBlack,
    ImageOnWhite,
    WhiteOnBlack,
    Contour,
}

impl MaskViewRequest {
    fn view(self) -> MaskView {
        match self {
            MaskViewRequest::Color => MaskView::Color,
            MaskViewRequest::ColorOnBw => MaskView::ColorOnBw,
            MaskViewRequest::ImageOnBlack => MaskView::ImageOnBlack,
            MaskViewRequest::ImageOnWhite => MaskView::ImageOnWhite,
            MaskViewRequest::WhiteOnBlack => MaskView::WhiteOnBlack,
            MaskViewRequest::Contour => MaskView::Contour,
        }
    }
}

#[derive(Deserialize, Clone, Copy)]
#[serde(tag = "kind", rename_all = "camelCase")]
enum OverlayRequest {
    Mask {
        id: u16,
        #[serde(default)]
        view: MaskViewRequest,
        color: [u8; 3],
        opacity: u8,
    },
    AllMasks {
        #[serde(default)]
        view: MaskViewRequest,
        color: [u8; 3],
        opacity: u8,
    },
    Spots {
        threshold: u8,
    },
}

impl OverlayRequest {
    fn overlay(self) -> Overlay {
        match self {
            OverlayRequest::Mask { id, view, color, opacity } => Overlay::Mask { id, view: view.view(), color, opacity: opacity.min(100) },
            OverlayRequest::AllMasks { view, color, opacity } => Overlay::AllMasks { view: view.view(), color, opacity: opacity.min(100) },
            OverlayRequest::Spots { threshold } => Overlay::Spots(threshold.min(100)),
        }
    }
}

fn yes() -> bool {
    true
}

impl ViewRequest {
    fn request(&self) -> RenderRequest {
        RenderRequest {
            max_w: self.max_w,
            max_h: self.max_h,
            quality: if self.draft { Quality::Draft } else { Quality::Full },
            apply_crop: self.apply_crop,
            overlay: self.overlay.map_or(Overlay::None, OverlayRequest::overlay),
            space: OutputSpace::Srgb,
            depth: OutputDepth::U8,
            proof: None,
            window: self.window.map(|[x, y, w, h]| PixelWindow { x, y, w, h }),
            display: None,
        }
    }
}

pub type Fallible<T> = Result<T, String>;

fn fail(e: impl std::fmt::Display) -> String {
    e.to_string()
}

fn parse<T: for<'de> Deserialize<'de>>(json: &str) -> Fallible<T> {
    serde_json::from_str(json).map_err(fail)
}

fn to_json(v: &impl Serialize) -> Fallible<String> {
    serde_json::to_string(v).map_err(fail)
}

fn photo_of(f: &Facts) -> Photo {
    let mut p = Photo::new(PhotoId(1), Source::File { path: f.name.clone() }, &f.name, &f.format, f.width.max(1), f.height.max(1), "");
    p.kind = f.kind;
    p.meta = f.meta.clone();
    p.captured = f.captured.clone();
    p.as_shot_wb = f.as_shot_wb;
    p.embedded_lens = f.embedded_lens;
    p.set_preview_only(f.preview_only.clone());
    p
}

const NOT_RENDERED: [&str; 4] = ["detail.sharpenRadius", "detail.sharpenDetail", "detail.nrContrast", "enhance.denoise"];

pub fn controls() -> Fallible<String> {
    let rendered: Vec<_> = CONTROLS.iter().filter(|c| !NOT_RENDERED.contains(&c.id)).collect();
    to_json(&rendered)
}

pub fn probe(name: &str, bytes: &[u8]) -> Fallible<String> {
    probed_json(name, lightcraft_engine::files::probe_bytes(name, bytes).map_err(fail)?)
}

pub fn probe_of_file(path: &std::path::Path) -> Fallible<String> {
    use crate::skeleton::planned_bytes;
    use lightcraft_raw::sparse::{header_plan, preview_plan};
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let headers = planned_bytes(path, header_plan).map_err(fail)?;
    if let Ok(info) = lightcraft_engine::files::probe_bytes(&name, &headers)
        && info.preview_only.is_none()
    {
        return probed_json(&name, info);
    }
    let previews = planned_bytes(path, preview_plan).map_err(fail)?;
    probed_json(&name, lightcraft_engine::files::probe_bytes(&name, &previews).map_err(fail)?)
}

fn probed_json(name: &str, info: lightcraft_engine::media::ProbeInfo) -> Fallible<String> {
    let facts = Facts {
        name: name.to_string(),
        format: info.format,
        kind: info.kind,
        width: info.width,
        height: info.height,
        captured: info.captured,
        meta: info.meta,
        as_shot_wb: info.as_shot_wb,
        embedded_lens: info.embedded_lens,
        preview_only: info.preview_only,
    };
    let defaults = photo_of(&facts).import_defaults();
    let embedded_xmp = info.xmp.filter(|_| facts.kind == MediaKind::Raw);
    to_json(&Probed { facts, defaults, embedded_xmp })
}

pub fn read_sidecar(facts: &str, xmp: &str) -> Fallible<String> {
    let f: Facts = parse(facts)?;
    let mut p = photo_of(&f);
    p.develop = Arc::new(p.import_defaults());
    let target = lightcraft_engine::crs::Target::for_file(f.kind, &f.format, f.preview_only.is_some(), &f.meta.camera);
    let sc = parse_sidecar(xmp, target).map_err(fail)?;
    merge_into(&mut p, &sc, "");
    to_json(&PhotoState { settings: (*p.develop).clone(), rating: p.rating, flag: p.flag, label: p.label, film: film_of(xmp) })
}

pub fn write_sidecar(facts: &str, state: &str, existing: Option<String>) -> Fallible<String> {
    let f: Facts = parse(facts)?;
    let s: PhotoState = parse(state)?;
    let film = s.film.clone();
    let p = edited_photo(&f, s);
    let fresh = with_film(sidecar_packet(&p, &Catalog::default()), film.as_ref());
    match existing.filter(|old| !old.trim().is_empty()) {
        None => Ok(fresh),
        Some(old) => {
            let owned: Vec<&str> = OWNED.iter().copied().chain(["fl:*"]).collect();
            let rules = lightcraft_meta::MergeRules { owned: &owned, owned_if_present: OWNED_IF_STATED };
            lightcraft_meta::merge_xmp(&old, &fresh, rules).map_err(fail)
        }
    }
}

pub fn extract_profile(settings: &str, groups: &str) -> Fallible<String> {
    let s: DevelopSettings = parse(settings)?;
    let g: Vec<SettingsGroup> = parse(groups)?;
    to_json(&extract_groups(&s, &g))
}

pub fn apply_profile(settings: &str, partial: &str, amount: f64) -> Fallible<String> {
    to_json(&apply_profile_to(&parse(settings)?, &parse(partial)?, amount))
}

pub fn apply_profile_to(settings: &DevelopSettings, partial: &Value, amount: f64) -> DevelopSettings {
    apply_partial(settings, partial, amount)
}

pub fn control_values(settings: &str) -> Fallible<String> {
    to_json(&values_of(&parse(settings)?))
}

/// Every control's value in `settings`, by control id.
pub fn values_of(settings: &DevelopSettings) -> HashMap<&'static str, f64> {
    CONTROLS.iter().filter_map(|c| specs::get(settings, c.id).map(|v| (c.id, v))).collect()
}

fn kelvin_scale(p: &Photo) -> bool {
    p.develops_raw() && !p.relative_wb()
}

fn k_to_rel(k: f64) -> f64 {
    ((1e6 / 6500.0 - 1e6 / k) / 0.8).clamp(-100.0, 100.0)
}

fn rel_to_k(r: f64) -> f64 {
    1e6 / (1e6 / 6500.0 - r * 0.8)
}

/// The settings value for a Temp slider position: kelvin for raw photos, the relative -100..100 scale (converted to
/// the kelvin LightCraft stores) for rendered ones.
pub fn temp_setting(facts: &str, slider: f64) -> Fallible<f64> {
    Ok(temp_setting_for(&parse(facts)?, slider))
}

pub fn temp_setting_for(facts: &Facts, slider: f64) -> f64 {
    if kelvin_scale(&photo_of(facts)) { slider } else { rel_to_k(slider) }
}

/// The white balance the Temp and Tint sliders show: kelvin for raw photos, -100..100 for rendered ones.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WhiteBalanceView {
    pub mode: WbMode,
    pub temp: f64,
    pub tint: f64,
    pub kelvin: bool,
}

pub fn white_balance(facts: &str, settings: &str) -> Fallible<String> {
    to_json(&white_balance_of(&parse(facts)?, &parse(settings)?))
}

pub fn white_balance_of(facts: &Facts, d: &DevelopSettings) -> WhiteBalanceView {
    let p = photo_of(facts);
    let kelvin = kelvin_scale(&p);
    let (temp, tint) = if d.wb.mode == WbMode::AsShot && p.relative_wb() {
        (6500.0, 0.0)
    } else if kelvin {
        effective_wb(&source_info(&p), d)
    } else {
        (d.wb.temp, d.wb.tint)
    };
    if kelvin {
        WhiteBalanceView { mode: d.wb.mode, temp, tint, kelvin }
    } else {
        WhiteBalanceView { mode: d.wb.mode, temp: k_to_rel(temp), tint: tint.clamp(-100.0, 100.0), kelvin }
    }
}

pub fn set_controls(facts: &str, settings: &str, values: &str) -> Fallible<String> {
    let p = photo_of(&parse(facts)?);
    let info = source_info(&p);
    let mut d: DevelopSettings = parse(settings)?;
    let values: Vec<(String, f64)> = parse::<HashMap<String, f64>>(values)?.into_iter().collect();
    let touches_wb = values.iter().any(|(k, _)| k == "wb.temp" || k == "wb.tint");
    if touches_wb {
        normalize_wb(&mut d, &info);
        if d.wb.mode == WbMode::AsShot {
            d.wb.temp = info.as_shot_temp;
            d.wb.tint = info.as_shot_tint;
        }
    }
    for (k, v) in &values {
        let v = if k == "wb.temp" && !kelvin_scale(&p) { rel_to_k(*v) } else { *v };
        specs::set(&mut d, k, v);
        if k == "wb.temp" || k == "wb.tint" {
            d.wb.mode = WbMode::Custom;
        }
    }
    to_json(&d)
}

pub fn set_white_balance_mode(facts: &str, settings: &str, mode: &str) -> Fallible<String> {
    let p = photo_of(&parse(facts)?);
    let info = source_info(&p);
    let mut d: DevelopSettings = parse(settings)?;
    let mode: WbMode = parse(mode)?;
    let (t, tint) = match mode {
        WbMode::AsShot => (info.as_shot_temp, info.as_shot_tint),
        WbMode::Auto => return Err("Auto white balance needs the photo's pixels: use Engine::auto_white_balance".into()),
        m => m
            .preset()
            .map(|(t, ti)| if info.raw && !info.relative_wb { (t, ti) } else { (6500.0 * t / 5500.0, ti) })
            .unwrap_or((info.as_shot_temp, info.as_shot_tint)),
    };
    normalize_wb(&mut d, &info);
    d.wb.mode = mode;
    d.wb.temp = t.clamp(2000.0, 50000.0);
    d.wb.tint = tint.clamp(-150.0, 150.0);
    to_json(&d)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ExportPlan {
    width: usize,
    height: usize,
    max_edge: usize,
}

fn edited_photo(f: &Facts, state: PhotoState) -> Photo {
    let mut p = photo_of(f);
    p.develop = Arc::new(state.settings);
    p.rating = state.rating.min(5);
    p.flag = state.flag;
    p.label = state.label;
    p
}

fn source_edge_needed(p: &Photo, out_long: usize) -> usize {
    let (w, h) = (f64::from(p.width.max(1)), f64::from(p.height.max(1)));
    let r = p.develop.crop.geometry.rect;
    let shown = (r.width() * w).max(r.height() * h);
    if !shown.is_finite() || shown < 1.0 {
        return out_long;
    }
    let needed = out_long as f64 * w.max(h) / shown;
    if needed.is_finite() { needed.min(usize::MAX as f64 / 2.0) as usize } else { out_long }
}

pub fn export_plan(facts: &str, state: &str, options: &str) -> Fallible<String> {
    let p = edited_photo(&parse(facts)?, parse(state)?);
    let o: ExportOptions = parse(options)?;
    let (width, height) = output_size(&p, &o);
    let level = SourceLevel::for_size(source_edge_needed(&p, width.max(height)));
    let max_edge = if level == SourceLevel::Full { 0 } else { level.max_edge() };
    to_json(&ExportPlan { width, height, max_edge })
}

/// Points to map between a frame of `width` by `height` pixels and normalized image coordinates (`to_image`), or
/// back.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MapRequest {
    pub width: usize,
    pub height: usize,
    #[serde(default = "yes")]
    pub apply_crop: bool,
    pub points: Vec<[f64; 2]>,
    pub to_image: bool,
}

pub fn map_points(facts: &str, settings: &str, request: &str) -> Fallible<String> {
    to_json(&mapped_points(&parse(facts)?, &parse(settings)?, &parse(request)?))
}

pub fn mapped_points(f: &Facts, d: &DevelopSettings, r: &MapRequest) -> Vec<[f64; 2]> {
    let frame = Geometry::new(f.width.max(1) as usize, f.height.max(1) as usize, d, r.apply_crop);
    let (w, h) = (r.width.max(1), r.height.max(1));
    let affine = if r.to_image { frame.out_to_norm(w, h) } else { frame.norm_to_out(w, h) };
    r.points
        .iter()
        .map(|&[x, y]| {
            let p = affine.apply(lightcraft_geom::Point::new(x, y));
            [p.x, p.y]
        })
        .collect()
}

fn native_frame(width: u32, height: u32, s: &DevelopSettings) -> Size {
    let (w, h) = pipeline::native_output_size(width.max(1) as usize, height.max(1) as usize, s);
    Size { w: w.round().max(1.0) as usize, h: h.round().max(1.0) as usize }
}

pub fn native_size(facts: &str, settings: &str) -> Fallible<String> {
    let f: Facts = parse(facts)?;
    let d: DevelopSettings = parse(settings)?;
    let (w, h) = pipeline::native_output_size(f.width.max(1) as usize, f.height.max(1) as usize, &d);
    to_json(&[w.round().max(1.0) as usize, h.round().max(1.0) as usize])
}

// why: in crop mode the loupe shows the uncropped frame, so its layout needs that frame's size
pub fn frame_size(facts: &str, settings: &str, apply_crop: bool) -> Fallible<String> {
    to_json(&frame_size_of(&parse(facts)?, &parse(settings)?, apply_crop))
}

pub fn frame_size_of(f: &Facts, d: &DevelopSettings, apply_crop: bool) -> [usize; 2] {
    let (w, h) = Geometry::new(f.width.max(1) as usize, f.height.max(1) as usize, d, apply_crop).native_size();
    [w.round().max(1.0) as usize, h.round().max(1.0) as usize]
}

pub fn normalize_settings(settings: &str) -> Fallible<String> {
    let s: DevelopSettings = parse(settings)?;
    to_json(&s)
}

pub fn focal_length_35mm(bytes: &[u8]) -> Option<f32> {
    let meta = lightcraft_meta::extract(bytes);
    meta.focal_length_35mm.map(|v| v as f32).filter(|v| v.is_finite() && *v > 4.0)
}

pub fn focal_length_35mm_of_file(path: &std::path::Path) -> std::io::Result<Option<f32>> {
    match crate::skeleton::tiff_skeleton(path, crate::skeleton::Pixels::None)? {
        Some(skeleton) => Ok(focal_length_35mm(&skeleton)),
        None => Ok(focal_length_35mm(&std::fs::read(path)?)),
    }
}

pub fn embedded_semantics_of_file(path: &std::path::Path) -> std::io::Result<Option<SceneSemantics>> {
    match crate::skeleton::tiff_skeleton(path, crate::skeleton::Pixels::SemanticMasks)? {
        Some(skeleton) => Ok(embedded_semantics(&skeleton)),
        None => Ok(embedded_semantics(&std::fs::read(path)?)),
    }
}

pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    pub histogram: Vec<u32>,
    pub gpu_frame: Option<u64>,
}

impl Frame {
    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn take_rgba(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.rgba)
    }

    pub fn take_histogram(&mut self) -> Vec<u32> {
        std::mem::take(&mut self.histogram)
    }

    pub fn take_gpu_frame(&mut self) -> Option<u64> {
        self.gpu_frame.take()
    }
}

#[derive(Clone)]
struct Loaded {
    source: DecodedSource,
    header: SourceInfo,
    fingerprint: u64,
    requested_edge: usize,
    width: u32,
    height: u32,
    depth: Option<DepthPlane>,
    mattes: Option<Arc<Mattes>>,
}

impl Loaded {
    fn grain_seed(&self) -> u32 {
        (self.fingerprint ^ (self.fingerprint >> 32)) as u32
    }

    fn set_semantic_mattes(&mut self, mattes: Option<Arc<Mattes>>) {
        self.header.mattes = mattes;
        self.join_mattes();
    }

    fn set_depth(&mut self, depth: Option<DepthPlane>) {
        self.depth = depth;
        self.join_mattes();
    }

    fn join_mattes(&mut self) {
        self.mattes = match &self.depth {
            Some(d) => Some(Arc::new(self.header.mattes.as_deref().cloned().unwrap_or_default().with_depth(d.plane.clone()))),
            None => self.header.mattes.clone(),
        };
    }

    fn depth_id(&self) -> Option<u64> {
        self.depth.as_ref().map(|d| d.id)
    }
}

#[derive(Clone)]
struct DepthPlane {
    id: u64,
    plane: Arc<lightcraft_raster::Image<f32>>,
}

const DEPTH_NEAREST_M: f32 = 0.1;
const DEPTH_FARTHEST_M: f32 = 500.0;

impl DepthPlane {
    fn of(dm: &DepthMap) -> DepthPlane {
        let stops: Vec<f32> = dm
            .metres
            .iter()
            .map(|&m| if m.is_finite() { m.clamp(DEPTH_NEAREST_M, DEPTH_FARTHEST_M) } else { DEPTH_FARTHEST_M }.log2())
            .collect();
        let (near, far) = percentiles(&stops, 0.02, 0.98);
        let span = (far - near).max(1e-3);
        let data = stops.iter().map(|&s| ((s - near) / span).clamp(0.0, 1.0)).collect();
        DepthPlane { id: dm.id, plane: Arc::new(lightcraft_raster::Image { width: dm.width, height: dm.height, data }) }
    }
}

fn percentiles(values: &[f32], lo: f32, hi: f32) -> (f32, f32) {
    if values.is_empty() {
        return (0.0, 1.0);
    }
    let mut sorted = values.to_vec();
    let last = sorted.len() - 1;
    let at = |sorted: &mut [f32], q: f32| *sorted.select_nth_unstable_by(((last as f32 * q).round() as usize).min(last), f32::total_cmp).1;
    (at(&mut sorted, lo), at(&mut sorted, hi))
}

pub fn has_depth_range(s: &DevelopSettings) -> bool {
    s.masks.iter().filter(|mask| mask.visible).any(|mask| mask.components.iter().any(|c| matches!(c.shape, lightcraft_engine::develop::MaskShape::DepthRange { .. })))
}

pub fn normalized_depth_plane(dm: &DepthMap) -> (usize, usize, Vec<f32>) {
    let plane = DepthPlane::of(dm).plane;
    (plane.width, plane.height, plane.data.clone())
}

fn sample_grid_bilinear(data: &[f32], w: usize, h: usize, u: f64, v: f64) -> f32 {
    if w == 0 || h == 0 || data.len() < w * h {
        return 0.0;
    }
    let fx = (u.clamp(0.0, 1.0) * (w.saturating_sub(1) as f64)) as f32;
    let fy = (v.clamp(0.0, 1.0) * (h.saturating_sub(1) as f64)) as f32;
    let x0 = (fx.floor() as usize).min(w - 1);
    let y0 = (fy.floor() as usize).min(h - 1);
    let x1 = (x0 + 1).min(w - 1);
    let y1 = (y0 + 1).min(h - 1);
    let tx = fx - x0 as f32;
    let ty = fy - y0 as f32;
    let p00 = data[y0 * w + x0];
    let p10 = data[y0 * w + x1];
    let p01 = data[y1 * w + x0];
    let p11 = data[y1 * w + x1];
    let top = p00 + (p10 - p00) * tx;
    let bot = p01 + (p11 - p01) * tx;
    top + (bot - top) * ty
}

#[derive(Clone)]
enum FilmScan {
    Lut(Scan),
    Print(PrintMeter),
}

enum Process {
    Lut(Box<Developer>),
    Print(Box<Darkroom>),
}

pub trait FieldStore: Send + Sync {
    fn load(&self, key: u64) -> Option<Vec<u8>>;
    fn store(&self, key: u64, bytes: &[u8]);
}

static FIELD_STORE: std::sync::OnceLock<Box<dyn FieldStore>> = std::sync::OnceLock::new();

pub fn install_field_store(store: Box<dyn FieldStore>) -> bool {
    FIELD_STORE.set(store).is_ok()
}

fn hash_bytes_fast(mut h: u64, bytes: &[u8]) -> u64 {
    let (chunks, rem) = bytes.as_chunks::<8>();
    for c in chunks {
        h = (h ^ u64::from_le_bytes(*c)).wrapping_mul(0x100_0000_01b3);
    }
    for &b in rem {
        h = (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3);
    }
    h
}

fn hash_f32s_fast(mut h: u64, vals: &[f32]) -> u64 {
    let (pairs, rem) = vals.as_chunks::<2>();
    for p in pairs {
        let w = u64::from(p[0].to_bits()) | (u64::from(p[1].to_bits()) << 32);
        h = (h ^ w).wrapping_mul(0x100_0000_01b3);
    }
    for &v in rem {
        h = (h ^ u64::from(v.to_bits())).wrapping_mul(0x100_0000_01b3);
    }
    h
}

fn depth_field_disk_key(scene: &Scene, dm: &DepthMap, semantics: Option<&SceneSemantics>, otn: [f64; 6]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64 ^ 2u64;
    for v in [scene.region.w as u64, scene.region.h as u64, dm.width as u64, dm.height as u64, u64::from(dm.f_px.to_bits())] {
        h = (h ^ v).wrapping_mul(0x100_0000_01b3);
    }
    for f in otn {
        h = (h ^ f.to_bits()).wrapping_mul(0x100_0000_01b3);
    }
    h = hash_f32s_fast(h, scene.rgb.as_flattened());
    h = hash_f32s_fast(h, &dm.metres);
    if let Some(sem) = semantics {
        for v in [sem.width as u64, sem.height as u64, u64::from(sem.tiers), sem.planes.len() as u64, sem.faces.len() as u64] {
            h = (h ^ v).wrapping_mul(0x100_0000_01b3);
        }
        for p in &sem.planes {
            for v in [u64::from(p.kind as u8), u64::from(p.tier), u64::from(p.reliability.to_bits())] {
                h = (h ^ v).wrapping_mul(0x100_0000_01b3);
            }
            h = hash_bytes_fast(h, &p.alpha);
        }
        for f in &sem.faces {
            for b in f.box_norm {
                h = (h ^ u64::from(b.to_bits())).wrapping_mul(0x100_0000_01b3);
            }
            h = (h ^ u64::from(f.reliability.to_bits())).wrapping_mul(0x100_0000_01b3);
        }
    }
    h
}

fn plain_srgb8_curves(s: &DevelopSettings, req: &RenderRequest, is_physical: bool) -> Option<Option<[lightcraft_color::spline::Lut1; 3]>> {
    if req.overlay != Overlay::None
        || req.space != OutputSpace::Srgb
        || req.depth != OutputDepth::U8
        || req.proof.is_some()
        || req.display.is_some()
        || !s.masks.iter().all(|m| !m.visible || (m.adjust.saturation == 0.0 && m.adjust.hue == 0.0 && m.adjust.color_sat == 0.0))
    {
        return None;
    }
    if is_physical {
        return Some(None);
    }
    let eff = s.effective();
    let effects = eff.section_enabled("effects");
    if eff.hdr.peak() > 1.0
        || (effects && (eff.vignette.amount != 0.0 || eff.grain.amount != 0.0))
        || !pipeline::colorops::ColorOps::new(&eff).is_identity()
        || pipeline::lut::get(&eff.profile.id).is_some()
    {
        return None;
    }
    let curves = pipeline::finish::curve_luts(&eff.curve);
    if curves.is_some() && (eff.curve.refine_saturation / 100.0) < 1.0 {
        return None;
    }
    Some(curves)
}

enum MaskAlpha {
    Scaled { id: u32, base: Arc<lightcraft_raster::Plane>, gain: f32 },
    Union { ids: String, plane: lightcraft_raster::Plane },
}

/// A mask overlay the film's sRGB frame can carry itself: the alpha is taken from the masks the scene's capture
/// evaluated, which are the ones LightCraft's final pass would draw from.
struct FilmMaskOverlay {
    alpha: MaskAlpha,
    view: MaskView,
    color: [u8; 3],
    opacity: u8,
}

impl FilmMaskOverlay {
    /// `Some(None)` without an overlay, `None` when the overlay needs LightCraft's final pass.
    fn of(overlay: Overlay, settings: &DevelopSettings, scene: &Scene) -> Option<Option<FilmMaskOverlay>> {
        let (view, color, opacity) = match overlay {
            Overlay::None => return Some(None),
            Overlay::Mask { view, color, opacity, .. } | Overlay::AllMasks { view, color, opacity } => (view, color, opacity),
            _ => return None,
        };
        let kept = scene.masks.as_deref()?;
        let effective = settings.effective();
        if !pipeline::masks::same_masks(kept, &effective.masks, scene.region.w, scene.region.h) {
            return None;
        }
        let alpha = match overlay {
            Overlay::Mask { id, .. } => {
                let shown = kept.iter().find(|e| e.id == u32::from(id))?;
                MaskAlpha::Scaled { id: shown.id, base: shown.base.clone(), gain: shown.gain() }
            }
            _ => {
                let mut planes = kept.iter().map(|e| e.alpha());
                let Some(mut union) = planes.next() else { return Some(None) };
                for plane in planes {
                    union.data.iter_mut().zip(&plane.data).for_each(|(u, a)| *u = u.max(*a));
                }
                let ids = kept.iter().map(|e| format!("{}*{:08x}", e.id, e.gain().to_bits())).collect::<Vec<_>>().join(",");
                MaskAlpha::Union { ids, plane: union }
            }
        };
        Some(Some(FilmMaskOverlay { alpha, view, color, opacity }))
    }

    fn on_gpu<'a>(&'a self, scene: &Scene, out: Region) -> crate::gpu::MaskOverlay<'a> {
        let (content, alpha, gain) = match &self.alpha {
            MaskAlpha::Scaled { id, base, gain } => (format!("one:{id}"), &base.data[..], *gain),
            MaskAlpha::Union { ids, plane } => (format!("all:{ids}"), &plane.data[..], 1.0),
        };
        crate::gpu::MaskOverlay {
            scene: scene.id,
            content,
            alpha,
            plane: Size { w: scene.region.w, h: scene.region.h },
            at: (out.x - scene.region.x, out.y - scene.region.y),
            gain,
            view: self.view,
            color: self.color,
            opacity: self.opacity,
        }
    }

    fn draw(&self, image: &mut lightcraft_raster::Rgba8) {
        let scaled;
        let plane = match &self.alpha {
            MaskAlpha::Scaled { base, gain, .. } => {
                scaled = lightcraft_raster::Plane { width: base.width, height: base.height, data: base.data.iter().map(|v| v * gain).collect() };
                &scaled
            }
            MaskAlpha::Union { plane, .. } => plane,
        };
        pipeline::visualize::mask_view(image, plane, self.view, self.color, self.opacity);
    }
}

struct WholeContext<'a> {
    grain_seed: u32,
    depth: Option<&'a Arc<DepthMap>>,
    semantics: Option<&'a Arc<SceneSemantics>>,
    geom: (u32, u32, &'a DevelopSettings, bool),
    look_key: u64,
    draft: bool,
    cached_depth: Option<EngineDepth>,
    cached_bloom: Option<EngineBloom>,
}

const LOOK_KEEP: Option<usize> = Some(4);

impl Process {
    fn margin(&self, frame: Size) -> usize {
        match self {
            Process::Lut(dev) => dev.texture.map_or(0, |p| texture::margin(frame, &p)),
            Process::Print(dark) => dark.margin(frame),
        }
    }

    fn textured_in_slot(&self, scene: &Scene, out: Region, keep: Option<usize>) -> Textured {
        match self {
            Process::Lut(dev) => dev.textured(scene, out),
            Process::Print(dark) => dark.textured_in_slot(scene, out, keep),
        }
    }

    fn band(&self, scene: &Scene, out: Region) -> Textured {
        match self {
            Process::Lut(dev) => dev.band(scene, out),
            Process::Print(dark) => dark.textured_in_slot(scene, out, None),
        }
    }

    fn textured_on_cpu(&self, scene: &Scene, out: Region) -> Textured {
        match self {
            Process::Lut(dev) => dev.textured_on_cpu(scene, out),
            Process::Print(dark) => dark.textured_on_cpu(scene, out),
        }
    }

    fn scan(&self, textured: &Textured, auto: bool) -> Option<FilmScan> {
        match self {
            Process::Lut(dev) => dev.scan(textured, auto).map(FilmScan::Lut),
            Process::Print(dark) => dark.scan(textured).map(FilmScan::Print),
        }
    }

    fn empty_scan(&self) -> FilmScan {
        match self {
            Process::Lut(dev) => FilmScan::Lut(Scan::measure(&mut [], dev.light, false)),
            Process::Print(_) => FilmScan::Print(PrintMeter::default()),
        }
    }

    fn finish(&self, textured: &Textured, scan: &FilmScan) -> Option<Toned> {
        match (self, scan) {
            (Process::Lut(dev), FilmScan::Lut(scan)) => dev.finish(textured, scan),
            (Process::Print(dark), FilmScan::Print(meter)) => dark.finish(textured, *meter),
            _ => None,
        }
    }

    fn finish_into(&self, textured: &Textured, scan: &FilmScan, out: &mut [[f32; 3]]) -> bool {
        match (self, scan) {
            (Process::Lut(dev), FilmScan::Lut(scan)) => dev.finish_into(textured, scan, out),
            (Process::Print(dark), FilmScan::Print(meter)) => dark.finish_into(textured, *meter, out),
            _ => false,
        }
    }

    fn finish_srgb8_into(
        &self,
        textured: &Textured,
        scan: &FilmScan,
        curves: Option<&[lightcraft_color::spline::Lut1; 3]>,
        out: &mut [[u8; 4]],
    ) -> bool {
        match (self, scan) {
            (Process::Lut(dev), FilmScan::Lut(scan)) => dev.finish_srgb8_into(textured, scan, curves, out),
            (Process::Print(dark), FilmScan::Print(meter)) => dark.finish_srgb8_into(textured, *meter, out),
            _ => false,
        }
    }

    fn finish_srgb8_present(
        &self,
        textured: &Textured,
        scan: &FilmScan,
        curves: Option<&[lightcraft_color::spline::Lut1; 3]>,
        overlay: Option<&crate::gpu::MaskOverlay<'_>>,
    ) -> Option<(u64, Vec<u32>)> {
        if !textured.gpu {
            return None;
        }
        match (self, scan) {
            (Process::Lut(dev), FilmScan::Lut(scan)) => crate::gpu::finish_srgb8_present_overlaid(dev, textured, scan, curves, overlay),
            (Process::Print(dark), FilmScan::Print(meter)) => crate::gpu::darkroom_finish_srgb8_present_overlaid(dark, textured, *meter, overlay),
            _ => None,
        }
    }

    fn textured_key(&self, request: &FilmRequest) -> String {
        match self {
            Process::Lut(dev) => textured_key(request, dev),
            Process::Print(dark) => dark.textured_key(),
        }
    }

    fn scan_key(&self, request: &FilmRequest) -> String {
        match self {
            Process::Lut(dev) => scan_key(request, dev),
            Process::Print(dark) => dark.scan_key(),
        }
    }

    fn toned_key(&self, request: &FilmRequest) -> String {
        match self {
            Process::Lut(dev) => format!("{}{:?}", scan_key(request, dev), request),
            Process::Print(dark) => dark.toned_key(),
        }
    }

    fn update_for_whole(&mut self, ctx: &mut WholeContext<'_>, whole: &mut CachedScene) {
        match self {
            Process::Lut(dev) => measure_ceiling(dev, whole),
            Process::Print(dark) => {
                let request = dark.request;
                let field = ctx.depth_field(whole, request);
                let bloom = ctx.bloom_field(whole, request);
                let (w, h, settings, crop) = ctx.geom;
                let transform = out_to_norm_matrix(w, h, settings, crop, 1, 1);
                **dark = Darkroom::for_scene_with_cached(request, dark.light, &whole.scene, bloom, field, ctx.semantics.cloned(), transform);
                dark.grain_seed = ctx.grain_seed;
            }
        }
    }
}

impl WholeContext<'_> {
    fn depth_field(&mut self, whole: &mut CachedScene, request: PhysicalRequest) -> Option<Arc<DepthField>> {
        let map = self.depth.filter(|_| request.depth_sculpt > 0.0)?;
        let region = whole.scene.region;
        if region.w.min(region.h) <= 64 {
            return None;
        }
        let inputs = (map.id, self.semantics.map_or(0, |s| s.id));
        let key = FieldKey { inputs, look: self.look_key, region };
        let field = if let Some((_, field)) = whole.depth_field.as_ref().filter(|(k, _)| *k == inputs) {
            field.clone()
        } else if let Some((_, field)) = self.cached_depth.as_ref().filter(|(k, _)| {
            k.inputs == inputs && k.look == key.look && (self.draft || k.region == region)
        }) {
            field.clone()
        } else {
            self.load_depth_field(&whole.scene, map)?
        };
        whole.depth_field = Some((inputs, field.clone()));
        self.cached_depth = Some((key, field.clone()));
        Some(field)
    }

    fn load_depth_field(&self, scene: &Scene, map: &DepthMap) -> Option<Arc<DepthField>> {
        let (w, h, settings, crop) = self.geom;
        let transform = out_to_norm_matrix(w, h, settings, crop, scene.region.w, scene.region.h);
        let semantics = self.semantics.map(Arc::as_ref);
        let store = FIELD_STORE.get().map(|store| (store, depth_field_disk_key(scene, map, semantics, transform)));
        if let Some((store, key)) = store
            && let Some(bytes) = store.load(key)
            && let Some(field) = DepthField::from_bytes(&bytes)
        {
            return Some(Arc::new(field));
        }
        let field = spent!("film depth field", DepthField::build_with_semantics(scene, map, semantics, transform))?;
        if let Some((store, key)) = store {
            store.store(key, &field.to_bytes());
        }
        Some(Arc::new(field))
    }

    fn bloom_field(&mut self, whole: &mut CachedScene, request: PhysicalRequest) -> Option<Arc<BloomField>> {
        let format = request.format.short_edge_mm();
        let inputs = (format.to_bits(), request.lens_character.to_bits());
        let key = FieldKey { inputs, look: self.look_key, region: whole.scene.region };
        let bloom = if let Some((_, cached)) = whole.bloom.as_ref().filter(|(k, _)| *k == inputs) {
            cached.clone()
        } else if let Some((_, cached)) = self.cached_bloom.as_ref().filter(|(k, _)| *k == key) {
            cached.clone()
        } else {
            BloomField::build(&whole.scene, format, request.lens_character).map(Arc::new)
        };
        whole.bloom = Some((inputs, bloom.clone()));
        self.cached_bloom = Some((key, bloom.clone()));
        bloom
    }
}

fn out_to_norm_matrix(width: u32, height: u32, s: &DevelopSettings, apply_crop: bool, w: usize, h: usize) -> [f64; 6] {
    let affine = Geometry::new(width.max(1) as usize, height.max(1) as usize, s, apply_crop).out_to_norm(w.max(1), h.max(1));
    let p0 = affine.apply(lightcraft_geom::Point::new(0.0, 0.0));
    let px = affine.apply(lightcraft_geom::Point::new(1.0, 0.0));
    let py = affine.apply(lightcraft_geom::Point::new(0.0, 1.0));
    [px.x - p0.x, py.x - p0.x, p0.x, px.y - p0.y, py.y - p0.y, p0.y]
}

struct CachedScene {
    key: u64,
    scene: Arc<Scene>,
    ceiling: Option<(CeilingKey, f32)>,
    bloom: Option<CachedBloom>,
    depth_field: Option<((u64, u64), Arc<DepthField>)>,
    textured: Option<(String, Arc<Textured>)>,
    scan: Option<(String, FilmScan)>,
    toned: Option<(String, Arc<Toned>)>,
}

// what the halation's ceiling depends on besides the scene: contrast and the utility LUT
type CeilingKey = (u32, Option<u64>);
type CachedBloom = ((u32, u32), Option<Arc<BloomField>>);
type EngineDepth = (FieldKey<(u64, u64)>, Arc<DepthField>);
type EngineBloom = (FieldKey<(u32, u32)>, Option<Arc<BloomField>>);

#[derive(Clone, Copy, PartialEq, Eq)]
struct FieldKey<T> {
    inputs: T,
    look: u64,
    region: Region,
}

impl CachedScene {
    fn new(key: u64, scene: Scene) -> CachedScene {
        CachedScene { key, scene: Arc::new(scene), ceiling: None, bloom: None, depth_field: None, textured: None, scan: None, toned: None }
    }

    fn look(&self, key: u64) -> CachedScene {
        CachedScene {
            key,
            scene: self.scene.clone(),
            ceiling: self.ceiling,
            bloom: self.bloom.clone(),
            depth_field: self.depth_field.clone(),
            textured: self.textured.clone(),
            scan: self.scan.clone(),
            toned: None,
        }
    }

    fn textured_in_slot(&mut self, proc: &Process, key: &str, out: Region, keep: Option<usize>) -> Arc<Textured> {
        if let Some((k, t)) = &self.textured
            && *k == key
        {
            return t.clone();
        }
        let t = Arc::new(proc.textured_in_slot(&self.scene, out, keep));
        self.textured = Some((key.to_string(), t.clone()));
        t
    }

    fn on_gpu_in_slot(&mut self, proc: &Process, key: &str, out: Region, keep: Option<usize>) -> Option<Arc<Textured>> {
        if !crate::gpu::installed() {
            return None;
        }
        crate::gpu::prefetch(&self.scene);
        let t = Arc::new(proc.textured_in_slot(&self.scene, out, keep));
        if !t.gpu {
            return None;
        }
        self.textured = Some((key.to_string(), t.clone()));
        Some(t)
    }

    fn on_cpu(&mut self, proc: &Process, key: &str, out: Region) -> Arc<Textured> {
        let t = Arc::new(proc.textured_on_cpu(&self.scene, out));
        self.textured = Some((key.to_string(), t.clone()));
        t
    }

    // why: a texture kept on the GPU can be dropped there (or the device lost), so retry on the GPU once before
    // falling back to redoing the texture on the CPU
    fn scan(&mut self, proc: &Process, keys: (&str, &str), textured: Arc<Textured>, out: Region, auto: bool, keep: Option<usize>) -> (FilmScan, Arc<Textured>) {
        if let Some((k, scan)) = &self.scan
            && *k == keys.1
        {
            return (scan.clone(), textured);
        }
        let (scan, textured) = match proc.scan(&textured, auto) {
            Some(scan) => (scan, textured),
            None => {
                let retried = if textured.gpu {
                    self.on_gpu_in_slot(proc, keys.0, out, keep).and_then(|t| proc.scan(&t, auto).map(|s| (s, t)))
                } else {
                    None
                };
                match retried {
                    Some(hit) => hit,
                    None => {
                        let t = self.on_cpu(proc, keys.0, out);
                        (proc.scan(&t, auto).unwrap_or_else(|| proc.empty_scan()), t)
                    }
                }
            }
        };
        self.scan = Some((keys.1.to_string(), scan.clone()));
        (scan, textured)
    }
}

/// A photo decoded outside any engine, so a slow raw decode never holds an engine's lock.
#[derive(Clone)]
pub struct Decoded(Loaded);

impl Decoded {
    pub fn requested_edge(&self) -> usize {
        self.0.requested_edge
    }
}

pub fn decode(facts: &str, bytes: &[u8], max_edge: usize) -> Fallible<Decoded> {
    decode_source(facts, Cow::Borrowed(bytes), max_edge)
}

pub fn decode_vec(facts: &str, bytes: Vec<u8>, max_edge: usize) -> Fallible<Decoded> {
    decode_source(facts, Cow::Owned(bytes), max_edge)
}

fn decode_source(facts: &str, bytes: Cow<'_, [u8]>, max_edge: usize) -> Fallible<Decoded> {
    let _zone = zone!("decode", max_edge, bytes = bytes.len());
    let f: Facts = parse(facts)?;
    let edge = if max_edge == 0 { usize::MAX } else { max_edge };
    let fingerprint = hash_bytes_fast(0xcbf2_9ce4_8422_2325 ^ bytes.len() as u64, &bytes);
    let mut header = source_info(&photo_of(&f));
    if let Some(sem) = embedded_semantics(&bytes) {
        header.mattes = sem.mattes();
    }
    let (image, info) = match bytes {
        Cow::Borrowed(bytes) => lightcraft_engine::files::load_bytes(bytes, edge),
        Cow::Owned(bytes) => lightcraft_engine::files::load_vec(bytes, edge),
    }.map_err(fail)?;
    let source = DecodedSource::new(Arc::new(image), Some(info));
    let mattes = header.mattes.clone();
    Ok(Decoded(Loaded { source, header, fingerprint, requested_edge: max_edge, width: f.width, height: f.height, depth: None, mattes }))
}

pub fn embedded_semantics(bytes: &[u8]) -> Option<SceneSemantics> {
    let raw_masks = lightcraft_raw::semantic_masks(bytes);
    if raw_masks.is_empty() {
        return None;
    }
    let mut w = 0usize;
    let mut h = 0usize;
    let mut planes = Vec::new();
    for m in raw_masks {
        if m.sub_area.is_some() || m.width < 2 || m.height < 2 || m.data.len() != m.width * m.height {
            continue;
        }
        let lower = m.name.to_ascii_lowercase();
        let kind = if lower.contains("sky") {
            SemanticKind::Sky
        } else if lower.contains("skin") {
            SemanticKind::Skin
        } else if lower.contains("person") || lower.contains("portrait") || lower.contains("hair") {
            SemanticKind::Person
        } else {
            continue;
        };
        if w == 0 {
            w = m.width;
            h = m.height;
        }
        if m.width != w || m.height != h {
            continue;
        }
        let alpha: Vec<u8> = m.data.iter().map(|&v| ((u32::from(v) + 128) >> 8).min(255) as u8).collect();
        if let Some(existing) = planes.iter_mut().find(|p: &&mut SemanticPlane| p.kind == kind) {
            for (dst, src) in existing.alpha.iter_mut().zip(alpha) {
                *dst = (*dst).max(src);
            }
        } else {
            planes.push(SemanticPlane { kind, tier: TIER_EMBEDDED, reliability: 0.96, alpha });
        }
    }
    (!planes.is_empty()).then(|| SceneSemantics::new(w, h, planes, Vec::new(), Vec::new(), TIER_EMBEDDED))
}

#[derive(Default)]
pub struct Engine {
    sources: HashMap<String, Loaded>,
    originals: HashMap<String, lightcraft_meta::Metadata>,
    stages: HashMap<String, Arc<StageCache>>,
    luts: LutLibrary,
    scenes: HashMap<String, CachedScene>,
    looks: HashMap<String, CachedScene>,
    depths: HashMap<String, Arc<DepthMap>>,
    depth_planes: HashMap<String, DepthPlane>,
    semantics: HashMap<String, Arc<SceneSemantics>>,
    depth_fields: HashMap<String, EngineDepth>,
    blooms: HashMap<String, EngineBloom>,
    scene_captures: u64,
}

const DISPLAY_GROUPS: [&str; 9] = ["curve", "color", "mixer", "bw_mix", "point_colors", "grading", "vignette", "grain", "treatment"];

fn look_key(source: &str, s: &DevelopSettings, req: &RenderRequest, sem_id: u64, depth_id: Option<u64>, is_physical: bool) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut v = s.to_json();
    if let Some(map) = v.as_object_mut() {
        for group in DISPLAY_GROUPS {
            map.remove(group);
        }
        if !req.apply_crop && let Some(crop) = map.get_mut("crop").and_then(Value::as_object_mut) {
            crop.retain(|key, _| matches!(key.as_str(), "flip_h" | "flip_v"));
        }
        if let Some(light) = map.get_mut("light").and_then(Value::as_object_mut) {
            for k in ["contrast", "whites", "blacks"] {
                light.remove(k);
            }
        }
    }
    let overlay_key = match req.overlay {
        Overlay::PointColorRange(_) => req.overlay.key(),
        _ => Overlay::None.key(),
    };
    let eff_sem = if is_physical || !s.masks.is_empty() { sem_id } else { 0 };
    let eff_depth = if has_depth_range(s) { depth_id } else { None };
    let mut h = std::collections::hash_map::DefaultHasher::new();
    source.hash(&mut h);
    v.to_string().hash(&mut h);
    (req.apply_crop, overlay_key, eff_sem, eff_depth).hash(&mut h);
    h.finish()
}

fn view_key(look: u64, req: &RenderRequest, region: Region) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (look, req.max_w, req.max_h, req.window.map(|w| (w.x, w.y, w.w, w.h)), (region.x, region.y, region.w, region.h)).hash(&mut h);
    h.finish()
}

#[derive(Clone, Copy)]
enum Lane {
    View,
    Look,
}

struct FilmJob<'a> {
    luts: &'a LutLibrary,
    film: Option<&'a FilmRequest>,
    light: Light,
    grain_seed: u32,
    view: Option<CachedScene>,
    look: Option<CachedScene>,
    look_key: u64,
    native: Size,
    depth: Option<Arc<DepthMap>>,
    semantics: Option<Arc<SceneSemantics>>,
    depth_geom: (u32, u32, &'a DevelopSettings, bool),
    cached_depth: Option<EngineDepth>,
    cached_bloom: Option<EngineBloom>,
    curve_input: bool,
    draft: bool,
    zero_copy: bool,
    keep_slot: Option<usize>,
}

struct FilmOutcome {
    rendered: Option<pipeline::Rendered>,
    gpu_frame: Option<GpuFrame>,
    keep: Option<Region>,
    view: Option<CachedScene>,
    look: Option<CachedScene>,
    cached_depth: Option<EngineDepth>,
    cached_bloom: Option<EngineBloom>,
}

// why: the pixels leave as bytes without a copy, and a zoomed window's margin is cut off its rows in parallel
fn cropped(w: usize, h: usize, rgba: Vec<[u8; 4]>, keep: Option<Region>) -> (usize, usize, Vec<u8>) {
    use rayon::prelude::*;
    match keep {
        Some(k) if (k.w, k.h) != (w, h) => {
            let mut out = vec![0u8; k.w * k.h * 4];
            out.par_chunks_mut(k.w.max(1) * 4).enumerate().for_each(|(j, row)| row.copy_from_slice(rgba[(k.y + j) * w + k.x..][..k.w].as_flattened()));
            (k.w, k.h, out)
        }
        _ => (w, h, rgba.into_flattened()),
    }
}

pub fn physical_render_equal(a: &DevelopSettings, b: &DevelopSettings) -> bool {
    physical_scene_settings(a) == physical_scene_settings(b)
}

fn physical_scene_settings(s: &DevelopSettings) -> DevelopSettings {
    let mut optics = s.optics;
    optics.vignetting = 0.0;
    let mut detail = s.detail;
    detail.sharpen_amount = 0.0;
    DevelopSettings {
        crop: s.crop,
        geometry: s.geometry.clone(),
        orientation: s.orientation,
        optics,
        detail,
        spots: s.spots.clone(),
        red_eye: s.red_eye.clone(),
        masks: s.masks.clone(),
        enhance: s.enhance,
        disabled_sections: s.disabled_sections.clone(),
        ..DevelopSettings::default()
    }
}

fn light_of(s: &DevelopSettings, req: &RenderRequest) -> Light {
    let effective = s.effective();
    let s = pipeline::settings_for(&effective, req);
    Light { contrast: s.light.contrast as f32, whites: s.light.whites as f32, blacks: s.light.blacks as f32 }
}

fn capture_scene(region: Region, render: impl Fn() -> pipeline::Rendered) -> Scene {
    let capture = Arc::new(Capture::new(region));
    pipeline::film_hook::with_tone_hook(capture.clone(), render);
    match Arc::try_unwrap(capture) {
        Ok(owned) => owned.into_scene(),
        Err(shared) => shared.scene(),
    }
}

fn capture_resident(region: Region, resident: Option<ScenePlanes>, render: impl Fn() -> pipeline::Rendered) -> Scene {
    resident.and_then(|planes| crate::gpu::developed_scene(&planes, region)).unwrap_or_else(|| capture_scene(region, render))
}

// why: scan levels belong to the whole frame, so a zoomed window measures them on this small
// render of it rather than on the part it shows; an export uses the same render so it matches
const LOOK_EDGE: usize = 1024;
const EXPORT_BAND: usize = 1024;

fn textured_key(request: &FilmRequest, dev: &Developer) -> String {
    let ceiling = dev.texture.and_then(|t| t.halation).map(|h| h.ceiling);
    format!("{:?}{}{}{ceiling:?}", request.utility, request.texture_key(), dev.light.contrast)
}

fn scan_key(request: &FilmRequest, dev: &Developer) -> String {
    format!("{}{:?}{:?}{}{:?}", textured_key(request, dev), request.negative, request.print, request.auto_scan, dev.light)
}

/// The small render of the whole frame that scan levels and the halation's ceiling are measured on.
struct Renders<R, D> {
    render: R,
    develop: D,
}

impl<R: Fn(&RenderRequest) -> pipeline::Rendered, D: Fn(&RenderRequest) -> Option<ScenePlanes>> Renders<R, D> {
    fn capture(&self, region: Region, req: &RenderRequest) -> Scene {
        capture_resident(region, (self.develop)(req), || (self.render)(req))
    }
}

fn on_cpu(render: impl Fn(&RenderRequest) -> pipeline::Rendered) -> Renders<impl Fn(&RenderRequest) -> pipeline::Rendered, impl Fn(&RenderRequest) -> Option<ScenePlanes>> {
    Renders { render, develop: |_: &RenderRequest| None }
}

fn look_request(req: &RenderRequest) -> RenderRequest {
    RenderRequest { max_w: LOOK_EDGE, max_h: LOOK_EDGE, window: None, ..*req }
}

fn whole_look(
    req: &RenderRequest,
    size_of: impl Fn(&RenderRequest) -> (usize, usize),
    renders: &Renders<impl Fn(&RenderRequest) -> pipeline::Rendered, impl Fn(&RenderRequest) -> Option<ScenePlanes>>,
    look_key: u64,
) -> CachedScene {
    let whole = look_request(req);
    let (lw, lh) = size_of(&whole);
    CachedScene::new(look_key, renders.capture(Region::whole(lw, lh), &whole))
}

/// Sets the halation's ceiling from `cached`, a render of the whole frame (halation::Headroom), which keeps it while
/// what it depends on stays.
fn measure_ceiling(dev: &mut Developer, cached: &mut CachedScene) {
    if dev.texture.is_some_and(|t| t.halation.is_some()) {
        let key = (dev.light.contrast.to_bits(), dev.chain.utility.as_ref().map(|u| u.id));
        let ceiling = match cached.ceiling {
            Some((k, ceiling)) if k == key => ceiling,
            _ => {
                let ceiling = spent!("film ceiling", dev.chain.ceiling(&cached.scene, dev.light.contrast));
                cached.ceiling = Some((key, ceiling));
                ceiling
            }
        };
        note!(ceiling, "film halation ceiling");
        dev.texture = dev.texture.map(|t| t.with_ceiling(ceiling));
    }
}

fn build_process(luts: &LutLibrary, request: &FilmRequest, light: Light, native: Size) -> Fallible<Option<Process>> {
    if let Some(phys) = request.physical {
        return Ok(Some(Process::Print(Box::new(Darkroom::new(phys, light, 0.0)))));
    }
    let Some(chain) = FilmChain::new(luts, request)? else { return Ok(None) };
    Ok(Some(Process::Lut(Box::new(Developer { chain, light, texture: request.texture_params(native), grain: request.finished_grain() }))))
}

fn whole_scan(proc: &Process, request: &FilmRequest, look: &mut CachedScene, keep: Option<usize>) -> FilmScan {
    if matches!(proc, Process::Print(dark) if !dark.request.auto_print) {
        return proc.empty_scan();
    }
    let scan_key = proc.scan_key(request);
    if let Some((_, scan)) = look.scan.as_ref().filter(|(k, _)| *k == scan_key) {
        return scan.clone();
    }
    crate::gpu::prefetch(&look.scene);
    let region = look.scene.region;
    let textured_key = proc.textured_key(request);
    let textured = look.textured_in_slot(proc, &textured_key, region, keep);
    look.scan(proc, (&textured_key, &scan_key), textured, region, request.auto_scan, keep).0
}

fn export_rgba(frame: Size, data: Vec<[u8; 4]>) -> pipeline::Rendered {
    let image = lightcraft_raster::Rgba8 { width: frame.w, height: frame.h, data };
    pipeline::Rendered { image, histogram: lightcraft_raster::Histogram::of_hdr(&[], 0.0), deep: None }
}

fn finish_export_pixels(proc: &Process, scene: &Scene, textured: &Textured, mut write: impl FnMut(&Textured) -> bool) -> Fallible<()> {
    if write(textured) || stop::stopped() {
        return Ok(());
    }
    if textured.gpu && write(&proc.textured_on_cpu(scene, textured.region)) {
        return Ok(());
    }
    Err("the film stage failed on the CPU".into())
}

fn render_export_bands(
    proc: &Process,
    scan: &FilmScan,
    whole: &Scene,
    req: &RenderRequest,
    bands: bool,
    direct_srgb: bool,
    render: impl Fn(&RenderRequest) -> pipeline::Rendered,
) -> Fallible<Option<pipeline::Rendered>> {
    let frame = whole.frame;
    let Size { w: fw, h: fh } = frame;
    let margin = proc.margin(frame);
    let band = |y: usize| Region { x: 0, y, w: fw, h: EXPORT_BAND.min(fh - y) };
    let part = |out: Region| {
        let scene = whole.part(out.grown(margin, frame));
        crate::gpu::prefetch(&scene);
        scene
    };
    // why: with `bands`, the final pass is made a band at a time (`Toned::band`), each while the GPU textures the
    // next band, and no toned copy of the whole frame is kept; every row is the one the whole frame's pass makes.
    // Otherwise the bands' toned rows are read back into the frame's own, without a buffer of their own and a copy
    let mut rgb = if bands { Vec::new() } else { vec![[0.0f32; 3]; fw * fh] };
    let mut image: Vec<[u8; 4]> = Vec::with_capacity(if bands { fw * fh } else { 0 });
    let mut scene = (fh > 0).then(|| spent!("export band part", part(band(0))));
    let mut tex = scene.as_ref().map(|s| spent!("export band textured", proc.band(s, band(0))));
    for y in (0..fh).step_by(EXPORT_BAND) {
        if stop::stopped() {
            return Ok(None);
        }
        let out = band(y);
        let (Some(this), Some(textured)) = (scene.take(), tex.take()) else { break };
        // why: the next band is cut and sent to the GPU while the GPU textures this one
        let next = (y + EXPORT_BAND < fh).then(|| spent!("export band part", part(band(y + EXPORT_BAND))));
        let mut own = Vec::new();
        if direct_srgb {
            image.resize((y + out.h) * fw, [0; 4]);
            let rows = &mut image[y * fw..];
            finish_export_pixels(proc, &this, &textured, |t| spent!("export band finish srgb8", proc.finish_srgb8_into(t, scan, None, rows)))?;
        } else {
            let rows = if bands {
                own = vec![[0.0f32; 3]; out.w * out.h];
                &mut own[..]
            } else {
                &mut rgb[y * fw..(y + out.h) * fw]
            };
            finish_export_pixels(proc, &this, &textured, |t| spent!("export band finish", proc.finish_into(t, scan, rows)))?;
        }
        if stop::stopped() {
            return Ok(None);
        }
        tex = next.as_ref().map(|s| spent!("export band textured", proc.band(s, band(y + EXPORT_BAND))));
        scene = next;
        if bands && !direct_srgb {
            let toned = Arc::new(Toned { region: out, rgb: own, masks: whole.masks.clone(), part: true });
            let rendered = spent!("export band final", pipeline::film_hook::with_tone_hook(toned, || render(req)));
            if stop::stopped() {
                return Ok(None);
            }
            if (rendered.image.width, rendered.image.height) != (fw, out.h) {
                return Err("an export band's final pass made the wrong rows".into());
            }
            image.extend_from_slice(&rendered.image.data);
        }
    }
    if stop::stopped() {
        return Ok(None);
    }
    if bands {
        return Ok(Some(export_rgba(frame, image)));
    }
    let toned = Arc::new(Toned { region: Region::whole(fw, fh), rgb, masks: whole.masks.clone(), part: false });
    let rendered = spent!("export final", pipeline::film_hook::with_tone_hook(toned, || render(req)));
    Ok((!stop::stopped()).then_some(rendered))
}

type GpuFrame = (u64, usize, usize, Vec<u32>);

fn digital_on_gpu(job: &FilmJob<'_>, planes: &ScenePlanes) -> Option<(Option<pipeline::Rendered>, Option<GpuFrame>)> {
    let (w, h) = (planes.width, planes.height);
    if job.zero_copy
        && let Some((id, histogram)) = spent!("digital present", crate::gpu::developed_srgb8_present(planes))
    {
        return Some((None, Some((id, w, h, histogram))));
    }
    let mut data = vec![[0u8; 4]; w * h];
    if !spent!("digital srgb8", crate::gpu::developed_srgb8_into(planes, &mut data)) {
        return None;
    }
    let image = lightcraft_raster::Rgba8 { width: w, height: h, data };
    let histogram = lightcraft_raster::Histogram::of_srgb8(&image);
    Some((Some(pipeline::Rendered { image, histogram, deep: None }), None))
}

fn film_render(
    job: FilmJob<'_>,
    req: &RenderRequest,
    size_of: impl Fn(&RenderRequest) -> (usize, usize),
    render: impl Fn(&RenderRequest, Lane) -> pipeline::Rendered,
    develop: impl Fn(&RenderRequest, Lane) -> Option<ScenePlanes>,
) -> Fallible<FilmOutcome> {
    let plain = |job: FilmJob<'_>| {
        let digital = develop(req, Lane::View).filter(|p| p.display.is_some()).and_then(|planes| digital_on_gpu(&job, &planes));
        let (rendered, gpu_frame) = digital.unwrap_or_else(|| (Some(render(req, Lane::View)), None));
        FilmOutcome { rendered, gpu_frame, keep: None, view: job.view, look: job.look, cached_depth: job.cached_depth, cached_bloom: job.cached_bloom }
    };
    let Some(request) = job.film else { return Ok(plain(job)) };
    let Some(mut proc) = build_process(job.luts, request, job.light, job.native)? else { return Ok(plain(job)) };
    let looks = Renders { render: |r: &RenderRequest| render(r, Lane::Look), develop: |r: &RenderRequest| develop(r, Lane::Look) };
    let (fw, fh) = size_of(req);
    let frame = Size { w: fw, h: fh };
    let window = req.window.map(|w| w.clamped(fw, fh));
    let out = window.map_or(Region::whole(fw, fh), |w| Region { x: w.x, y: w.y, w: w.w, h: w.h });
    let region = if window.is_some() { out.grown(proc.margin(frame), frame) } else { out };
    let key = view_key(job.look_key, req, region);
    // why: the final pass renders the captured (grown) window too, so LightCraft's stage cache hits, but makes
    // only the window's own pixels, as each depends on nothing around it; an overlay is drawn from the whole pass
    // (spots find their edges there), which is cut down afterwards
    let capture = RenderRequest { window: window.map(|_| PixelWindow { x: region.x, y: region.y, w: region.w, h: region.h }), ..*req };
    let finished_alone = window.is_some() && req.overlay == Overlay::None;
    let cached_depth = job.cached_depth;
    let cached_bloom = job.cached_bloom;
    let mut view = match job.view.filter(|c| c.key == key) {
        Some(c) => c,
        None => {
            let scene = spent!("film capture", capture_resident(region, develop(&capture, Lane::View), || render(&capture, Lane::View)));
            if stop::stopped() {
                return Ok(FilmOutcome { rendered: None, gpu_frame: None, keep: None, view: None, look: job.look, cached_depth, cached_bloom });
            }
            let fresh = CachedScene::new(key, scene);
            spent!("film prefetch", crate::gpu::prefetch(&fresh.scene));
            fresh
        }
    };
    // why: a zoomed window takes the halation's ceiling from the whole frame, as its scan levels, so it glows as the
    // fit view and the export do
    let mut look = window.and(job.look).filter(|cached| {
        let region = cached.scene.region;
        cached.key == job.look_key && (request.physical.is_none() || (region.w, region.h) == size_of(&look_request(req)))
    });
    if window.is_some() {
        look.get_or_insert_with(|| whole_look(req, &size_of, &looks, job.look_key));
        if stop::stopped() {
            return Ok(FilmOutcome { rendered: None, gpu_frame: None, keep: None, view: Some(view), look: None, cached_depth, cached_bloom });
        }
    }
    let mut whole_ctx = WholeContext {
        grain_seed: job.grain_seed,
        depth: job.depth.as_ref(),
        semantics: job.semantics.as_ref(),
        geom: job.depth_geom,
        look_key: job.look_key,
        draft: job.draft,
        cached_depth,
        cached_bloom,
    };
    match look.as_mut() {
        Some(whole) => proc.update_for_whole(&mut whole_ctx, whole),
        None => proc.update_for_whole(&mut whole_ctx, &mut view),
    }
    let (cached_depth, cached_bloom) = (whole_ctx.cached_depth, whole_ctx.cached_bloom);
    if stop::stopped() {
        return Ok(FilmOutcome { rendered: None, gpu_frame: None, keep: None, view: Some(view), look, cached_depth, cached_bloom });
    }
    let textured_key = proc.textured_key(request);
    let scan_key = proc.scan_key(request);
    let mut textured = spent!("film textured", view.textured_in_slot(&proc, &textured_key, out, job.keep_slot));
    if stop::stopped() {
        return Ok(FilmOutcome { rendered: None, gpu_frame: None, keep: None, view: Some(view), look, cached_depth, cached_bloom });
    }
    let (scan, look) = if let Some(mut look) = look {
        let scan = whole_scan(&proc, request, &mut look, LOOK_KEEP);
        (scan, look)
    } else {
        let (scan, kept) = spent!("film scan", view.scan(&proc, (&textured_key, &scan_key), textured.clone(), out, request.auto_scan, job.keep_slot));
        textured = kept;
        (scan, view.look(job.look_key))
    };
    if stop::stopped() {
        return Ok(FilmOutcome { rendered: None, gpu_frame: None, keep: None, view: Some(view), look: Some(look), cached_depth, cached_bloom });
    }
    let cpu_print = request.physical.is_some() && req.overlay == Overlay::None;
    let mask_overlay = (!job.curve_input && (cpu_print || crate::gpu::installed()))
        .then(|| FilmMaskOverlay::of(req.overlay, job.depth_geom.2, &view.scene))
        .flatten();
    let unmarked = RenderRequest { overlay: Overlay::None, ..*req };
    let fast_curves = mask_overlay.as_ref().and_then(|_| plain_srgb8_curves(job.depth_geom.2, &unmarked, request.physical.is_some()));
    let mask_overlay = mask_overlay.flatten();
    if let Some(curves) = fast_curves.as_ref() {
        if job.zero_copy && crate::gpu::present_supported() {
            let on_gpu = mask_overlay.as_ref().map(|m| m.on_gpu(&view.scene, out));
            let mut presented = spent!("film finish present", proc.finish_srgb8_present(&textured, &scan, curves.as_ref(), on_gpu.as_ref()));
            if presented.is_none()
                && let Some(retried) = view.on_gpu_in_slot(&proc, &textured_key, out, job.keep_slot)
            {
                presented = spent!("film finish present", proc.finish_srgb8_present(&retried, &scan, curves.as_ref(), on_gpu.as_ref()));
            }
            if stop::stopped() {
                return Ok(FilmOutcome { rendered: None, gpu_frame: None, keep: None, view: Some(view), look: Some(look), cached_depth, cached_bloom });
            }
            if let Some((id, hist)) = presented {
                return Ok(FilmOutcome {
                    rendered: None,
                    gpu_frame: Some((id, out.w, out.h, hist)),
                    keep: None,
                    view: Some(view),
                    look: Some(look),
                    cached_depth,
                    cached_bloom,
                });
            }
        }
        let drawable = mask_overlay.is_none() || out == view.scene.region;
        let mut data = vec![[0u8; 4]; out.w * out.h];
        let mut ok = drawable && (textured.gpu || cpu_print)
            && spent!("film finish srgb8", proc.finish_srgb8_into(&textured, &scan, curves.as_ref(), &mut data));
        if drawable
            && !ok
            && let Some(retried) = view.on_gpu_in_slot(&proc, &textured_key, out, job.keep_slot)
        {
            ok = spent!("film finish srgb8", proc.finish_srgb8_into(&retried, &scan, curves.as_ref(), &mut data));
        }
        if stop::stopped() {
            return Ok(FilmOutcome { rendered: None, gpu_frame: None, keep: None, view: Some(view), look: Some(look), cached_depth, cached_bloom });
        }
        if ok {
            let mut image = lightcraft_raster::Rgba8 { width: out.w, height: out.h, data };
            let histogram = lightcraft_raster::Histogram::of_srgb8(&image);
            if let Some(m) = mask_overlay.as_ref() {
                m.draw(&mut image);
            }
            let rendered = pipeline::Rendered { image, histogram, deep: None };
            return Ok(FilmOutcome { rendered: Some(rendered), gpu_frame: None, keep: None, view: Some(view), look: Some(look), cached_depth, cached_bloom });
        }
    }
    let toned_key = proc.toned_key(request);
    let toned = match view.toned.as_ref().filter(|(k, _)| *k == toned_key) {
        Some((_, t)) => t.clone(),
        None => {
            let t = match spent!("film finish", proc.finish(&textured, &scan)) {
                Some(t) => t,
                None => {
                    let retried = if textured.gpu {
                        view.on_gpu_in_slot(&proc, &textured_key, out, job.keep_slot).and_then(|g| proc.finish(&g, &scan))
                    } else {
                        None
                    };
                    match retried {
                        Some(t) => t,
                        None => {
                            let cpu = view.on_cpu(&proc, &textured_key, out);
                            proc.finish(&cpu, &scan).ok_or("the film stage failed on the CPU")?
                        }
                    }
                }
            };
            let t = Arc::new(Toned { masks: view.scene.masks.clone(), part: finished_alone, ..t });
            if request.physical.is_none() || req.overlay != Overlay::None {
                view.toned = Some((toned_key, t.clone()));
            }
            t
        }
    };
    let rendered = spent!("film final", pipeline::film_hook::with_tone_hook(toned, || render(&capture, Lane::View)));
    let keep = window.filter(|_| !finished_alone).map(|_| Region { x: out.x - region.x, y: out.y - region.y, w: out.w, h: out.h });
    Ok(FilmOutcome { rendered: Some(rendered), gpu_frame: None, keep, view: Some(view), look: Some(look), cached_depth, cached_bloom })
}

#[derive(Clone, Default)]
pub struct CachedFields {
    depth: Option<EngineDepth>,
    bloom: Option<EngineBloom>,
}

impl CachedFields {
    pub fn is_empty(&self) -> bool {
        self.depth.is_none() && self.bloom.is_none()
    }
}

impl Engine {
    pub fn new() -> Engine {
        Engine::default()
    }

    pub fn load(&mut self, key: &str, facts: &str, bytes: &[u8], max_edge: usize) -> Fallible<()> {
        let decoded = decode(facts, bytes, max_edge)?;
        self.insert(key, decoded);
        self.originals.insert(key.to_string(), lightcraft_meta::extract(bytes));
        Ok(())
    }

    pub fn load_vec(&mut self, key: &str, facts: &str, bytes: Vec<u8>, max_edge: usize) -> Fallible<()> {
        let original = lightcraft_meta::extract(&bytes);
        let decoded = decode_vec(facts, bytes, max_edge)?;
        self.insert(key, decoded);
        self.originals.insert(key.to_string(), original);
        Ok(())
    }

    pub fn take_fields(&mut self, key: &str) -> CachedFields {
        CachedFields { depth: self.depth_fields.remove(key), bloom: self.blooms.remove(key) }
    }

    pub fn insert_fields(&mut self, key: &str, fields: CachedFields) {
        if let Some(df) = fields.depth {
            self.depth_fields.insert(key.to_string(), df);
        }
        if let Some(bl) = fields.bloom {
            self.blooms.insert(key.to_string(), bl);
        }
    }

    pub fn insert(&mut self, key: &str, decoded: Decoded) {
        let mut loaded = decoded.0;
        if let Some(old) = self.sources.get(key) {
            if old.fingerprint != loaded.fingerprint {
                self.release(key);
            } else if !Arc::ptr_eq(&old.source.image, &loaded.source.image) {
                self.forget_views(key);
            }
        }
        if let Some(semantics) = self.semantics.get(key) {
            loaded.set_semantic_mattes(semantics.mattes());
        }
        if let Some(plane) = self.depth_planes.get(key) {
            loaded.set_depth(Some(plane.clone()));
        }
        self.sources.insert(key.to_string(), loaded);
    }

    /// The decode loaded as `key`, for another engine to [`Engine::insert`] (its pixels are shared, not copied): an
    /// export of the photo on screen can take the loupe's decode at the size it needs instead of decoding again.
    pub fn decoded(&self, key: &str) -> Option<Decoded> {
        let l = self.sources.get(key)?;
        Some(Decoded(l.clone()))
    }

    /// Reads the original file's metadata for `key`'s exports, as [`Engine::load`] does besides the pixels.
    pub fn read_original(&mut self, key: &str, bytes: &[u8]) {
        self.originals.insert(key.to_string(), lightcraft_meta::extract(bytes));
    }

    pub fn scene_captures(&self) -> u64 {
        self.scene_captures
    }

    pub fn has(&self, key: &str) -> bool {
        self.sources.contains_key(key)
    }

    pub fn set_depth(&mut self, key: &str, depth: Option<Arc<DepthMap>>) {
        let plane = match depth {
            Some(d) => {
                let plane = match self.depth_planes.get(key) {
                    Some(p) if p.id == d.id => p.clone(),
                    _ => DepthPlane::of(&d),
                };
                self.depths.insert(key.to_string(), d);
                self.depth_planes.insert(key.to_string(), plane.clone());
                Some(plane)
            }
            None => {
                self.depths.remove(key);
                self.depth_planes.remove(key);
                None
            }
        };
        let Some(loaded) = self.sources.get_mut(key) else {
            return;
        };
        if loaded.depth_id() == plane.as_ref().map(|p| p.id) {
            return;
        }
        loaded.set_depth(plane);
        self.forget_looks(key);
    }

    fn forget_looks(&mut self, key: &str) {
        let prefix = format!("{key}:");
        self.stages.retain(|k, _| !k.starts_with(&prefix));
        self.scenes.retain(|k, _| !k.starts_with(&prefix));
        self.looks.remove(key);
    }

    pub fn set_semantics(&mut self, key: &str, semantics: Option<Arc<SceneSemantics>>) {
        match semantics {
            Some(s) => {
                if let Some(loaded) = self.sources.get_mut(key) {
                    loaded.set_semantic_mattes(s.mattes());
                }
                self.semantics.insert(key.to_string(), s);
            }
            None => {
                if let Some(loaded) = self.sources.get_mut(key) {
                    loaded.set_semantic_mattes(None);
                }
                self.semantics.remove(key);
            }
        }
        self.forget_looks(key);
    }

    fn effective_info(loaded: &Loaded) -> SourceInfo {
        let mut info = loaded.source.info_or(loaded.header.clone());
        if let Some(mattes) = &loaded.mattes {
            info.mattes = Some(mattes.clone());
        }
        info
    }

    pub fn semantics(&self, key: &str) -> Option<Arc<SceneSemantics>> {
        self.semantics.get(key).cloned()
    }

    fn resolve_semantics(&mut self, key: &str, w: u32, h: u32) -> Option<Arc<SceneSemantics>> {
        if let Some(s) = self.semantics.get(key) {
            return Some(s.clone());
        }
        if std::env::var("FILMLAB_SEMANTICS").is_ok_and(|v| v == "synthetic") {
            let (sw, sh) = if w >= h {
                (512usize, ((512 * h.max(1) as usize) / w.max(1) as usize).max(64))
            } else {
                (((512 * w.max(1) as usize) / h.max(1) as usize).max(64), 512usize)
            };
            let s = Arc::new(SceneSemantics::synthetic(sw, sh));
            self.set_semantics(key, Some(s.clone()));
            return Some(s);
        }
        None
    }

    pub fn depth(&self, key: &str) -> Option<Arc<DepthMap>> {
        self.depths.get(key).cloned()
    }

    pub fn depth_sample(&self, key: &str, u: f64, v: f64) -> Option<(f32, f32)> {
        let dm = self.depths.get(key)?;
        let metres = sample_grid_bilinear(&dm.metres, dm.width, dm.height, u, v);
        let z = if let Some(dp) = self.depth_planes.get(key) {
            sample_grid_bilinear(&dp.plane.data, dp.plane.width, dp.plane.height, u, v)
        } else {
            let dp = DepthPlane::of(dm);
            sample_grid_bilinear(&dp.plane.data, dp.plane.width, dp.plane.height, u, v)
        };
        Some((z, metres))
    }

    fn resolve_depth(&mut self, key: &str, w: u32, h: u32) -> Option<Arc<DepthMap>> {
        if let Some(d) = self.depths.get(key) {
            return Some(d.clone());
        }
        if std::env::var("FILMLAB_DEPTH").is_ok_and(|v| v == "synthetic") {
            let (dw, dh) = if w >= h {
                (512usize, ((512 * h.max(1) as usize) / w.max(1) as usize).max(64))
            } else {
                (((512 * w.max(1) as usize) / h.max(1) as usize).max(64), 512usize)
            };
            let d = Arc::new(DepthMap::synthetic(dw, dh));
            self.set_depth(key, Some(d.clone()));
            return Some(d);
        }
        None
    }

    pub fn forget_view(&mut self, key: &str, stages: &str) {
        let view = format!("{key}:{stages}");
        self.stages.remove(&view);
        self.scenes.remove(&view);
        if stages == "loupe-zoom" || stages == "loupe" {
            self.stages.remove(&format!("{key}:look"));
            self.looks.remove(key);
        }
        if stages == "loupe-zoom" {
            self.depth_fields.remove(key);
            self.blooms.remove(key);
        }
    }

    pub fn forget_views(&mut self, key: &str) {
        self.forget_looks(key);
        self.depth_fields.remove(key);
        self.blooms.remove(key);
    }

    pub fn release(&mut self, key: &str) {
        self.sources.remove(key);
        self.originals.remove(key);
        self.depths.remove(key);
        self.depth_planes.remove(key);
        self.semantics.remove(key);
        self.forget_views(key);
    }

    pub fn render(&mut self, key: &str, settings: &str, view: &str) -> Fallible<Frame> {
        self.render_develop(key, &parse(settings)?, view)
    }

    pub fn render_while(&mut self, key: &str, settings: &str, view: &str, wanted: Option<Wanted>) -> Fallible<Option<Frame>> {
        self.render_develop_while(key, &parse(settings)?, view, wanted)
    }

    pub fn render_develop(&mut self, key: &str, settings: &DevelopSettings, view: &str) -> Fallible<Frame> {
        self.render_develop_while(key, settings, view, None)?.ok_or_else(|| fail("a render nobody stopped came back stopped"))
    }

    pub fn render_develop_while(&mut self, key: &str, settings: &DevelopSettings, view: &str, wanted: Option<Wanted>) -> Fallible<Option<Frame>> {
        pipeline::film_hook::without_tone_hook(|| stop::while_wanted(wanted, || self.render_frame(key, settings, view)))
    }

    fn render_frame(&mut self, key: &str, s: &DevelopSettings, view: &str) -> Fallible<Option<Frame>> {
        let (loaded_w, loaded_h) = {
            let loaded = self.sources.get(key).ok_or_else(|| fail(format!("{key} is not loaded")))?;
            (loaded.width, loaded.height)
        };
        let v: ViewRequest = parse(view)?;
        let req = v.request();
        let is_physical = v.film.as_ref().and_then(|f| f.physical).is_some();
        let clean_s;
        let s = if is_physical {
            clean_s = physical_scene_settings(s);
            &clean_s
        } else {
            s
        };
        let depth = if v.film.as_ref().and_then(|f| f.physical).is_some_and(|p| p.depth_sculpt > 0.0) {
            self.resolve_depth(key, loaded_w, loaded_h)
        } else {
            None
        };
        let semantics = self.resolve_semantics(key, loaded_w, loaded_h);
        let sem_id = semantics.as_ref().map_or(0, |s| s.id);
        let loaded = self.sources.get(key).ok_or_else(|| fail(format!("{key} is not loaded")))?;
        let _zone = zone!("render frame", zoomed = req.window.is_some(), draft = v.draft, film = v.film.is_some());
        let src = &loaded.source;
        let info = Self::effective_info(loaded);
        let fresh = || Arc::new(StageCache::with_capacity(1));
        let is_prefetch = v.stages.as_deref() == Some("prefetch");
        let keep_stages = !is_prefetch;
        let keep_slot = match v.stages.as_deref() {
            Some("loupe") => Some(0),
            Some("loupe-zoom") => Some(1),
            Some("draft") => Some(2),
            Some("draft-zoom") => Some(3),
            _ => None,
        };
        let cache = if keep_stages {
            v.stages.as_ref().map(|name| self.stages.entry(format!("{key}:{name}")).or_insert_with(fresh).clone())
        } else {
            None
        };
        let look_cache = (keep_stages && v.film.is_some() && req.window.is_some()).then(|| self.stages.entry(format!("{key}:look")).or_insert_with(fresh).clone());
        let stored = v.stages.as_ref().map(|name| format!("{key}:{name}"));
        let held_view = stored.as_ref().and_then(|k| self.scenes.remove(k));
        let held_look = if v.draft { self.looks.get(key).map(|c| c.look(c.key)) } else { self.looks.remove(key) };
        let held_scene_ids = [&held_view, &held_look].map(|c| c.as_ref().map(|c| c.scene.id));
        let job = FilmJob {
            luts: &self.luts,
            film: v.film.as_ref(),
            light: if is_physical { Light::default() } else { light_of(s, &req) },
            grain_seed: loaded.grain_seed(),
            view: held_view,
            look: held_look,
            look_key: look_key(key, s, &req, sem_id, loaded.depth_id(), is_physical),
            native: native_frame(loaded.width, loaded.height, s),
            depth,
            semantics,
            depth_geom: (loaded_w, loaded_h, s, req.apply_crop),
            cached_depth: if v.draft { self.depth_fields.get(key).cloned() } else { self.depth_fields.remove(key) },
            cached_bloom: if v.draft { self.blooms.get(key).cloned() } else { self.blooms.remove(key) },
            curve_input: v.curve_input,
            draft: v.draft,
            zero_copy: v.zero_copy,
            keep_slot,
        };
        let size_of = |r: &RenderRequest| pipeline::output_size(src.image.width, src.image.height, s, r);
        let rendered = || {
            let cache_of = |lane: Lane| match lane {
                Lane::View => cache.as_deref(),
                Lane::Look => look_cache.as_deref(),
            };
            let render = |r: &RenderRequest, lane: Lane| match cache_of(lane) {
                Some(cache) => pipeline::render_cached(&src.image, &info, s, r, cache),
                None => pipeline::render(&src.image, &info, s, r),
            };
            let develop = |r: &RenderRequest, lane: Lane| {
                let cache = cache_of(lane).filter(|_| crate::gpu::develops_on_gpu())?;
                spent!("resident planes", pipeline::scene_planes(&src.image, &info, s, r, Some(cache)))
            };
            film_render(job, &req, size_of, render, develop)
        };
        let outcome = if v.curve_input { pipeline::film_hook::with_curve_input(rendered) } else { rendered() }?;
        let keep = outcome.keep;
        let captured: std::collections::HashSet<u64> =
            [&outcome.view, &outcome.look].into_iter().flatten().map(|c| c.scene.id).filter(|id| !held_scene_ids.contains(&Some(*id))).collect();
        self.scene_captures += captured.len() as u64;
        if let (Some(k), Some(view)) = (stored, outcome.view) {
            self.scenes.insert(k, view);
        }
        if let Some(look) = outcome.look.filter(|_| !v.draft) {
            self.looks.insert(key.to_string(), look);
        }
        if !v.draft {
            if let Some(df) = outcome.cached_depth {
                self.depth_fields.insert(key.to_string(), df);
            }
            if let Some(bl) = outcome.cached_bloom {
                self.blooms.insert(key.to_string(), bl);
            }
        }
        if let Some((id, w, h, histogram)) = outcome.gpu_frame.filter(|_| !stop::stopped()) {
            return Ok(Some(Frame { width: w as u32, height: h as u32, rgba: Vec::new(), histogram, gpu_frame: Some(id) }));
        }
        let Some(mut rendered) = outcome.rendered.filter(|_| !stop::stopped()) else { return Ok(None) };
        let histogram = if v.draft { pipeline::drag_hdr_histogram } else { pipeline::hdr_histogram };
        if let Some(h) = spent!("hdr histogram", histogram(&src.image, &info, s, &req)) {
            rendered.histogram = h;
        }
        if stop::stopped() {
            return Ok(None);
        }
        let (width, height, rgba) = spent!("crop", cropped(rendered.image.width, rendered.image.height, rendered.image.data, keep));
        Ok(Some(Frame { width: width as u32, height: height as u32, rgba, histogram: rendered.histogram.to_words(), gpu_frame: None }))
    }

    pub fn load_lut(&mut self, id: &str, text: &str) -> Fallible<()> {
        self.luts.insert(id, text)
    }

    pub fn has_lut(&self, id: &str) -> bool {
        self.luts.has(id)
    }

    pub fn clear_luts(&mut self) {
        self.luts.clear();
    }

    pub fn export(&mut self, key: &str, facts: &str, state: &str, options: &str, film: &str) -> Fallible<Vec<u8>> {
        let rendered = self
            .render_export_while(key, facts, state, options, film, None)?
            .ok_or_else(|| fail("an export nobody stopped came back stopped"))?;
        encode_export(rendered)
    }

    pub fn render_export_while(
        &mut self,
        key: &str,
        facts: &str,
        state: &str,
        options: &str,
        film: &str,
        wanted: Option<Wanted>,
    ) -> Fallible<Option<RenderedExport>> {
        let Some(captured) = self.capture_export_while(key, facts, state, options, film, wanted.clone())? else {
            return Ok(None);
        };
        finish_export_while(captured, wanted)
    }

    pub fn capture_export_while(
        &mut self,
        key: &str,
        facts: &str,
        state: &str,
        options: &str,
        film: &str,
        wanted: Option<Wanted>,
    ) -> Fallible<Option<CapturedExport>> {
        pipeline::film_hook::without_tone_hook(|| stop::while_wanted(wanted, || self.capture_export_file(key, facts, state, options, film)))
    }

    fn capture_export_file(&mut self, key: &str, facts: &str, state: &str, options: &str, film: &str) -> Fallible<Option<CapturedExport>> {
        let _zone = zone!("export capture stage");
        if stop::stopped() {
            return Ok(None);
        }
        let film: Option<FilmRequest> = parse(film)?;
        let physical = film.as_ref().and_then(|f| f.physical);
        let p = edited_photo(&parse(facts)?, parse(state)?);
        let develop = if physical.is_some() { physical_scene_settings(&p.develop) } else { (*p.develop).clone() };
        let options: ExportOptions = parse(options)?;
        let (max_w, max_h) = output_size(&p, &options);
        let req = RenderRequest {
            max_w,
            max_h,
            quality: Quality::Full,
            apply_crop: true,
            overlay: Overlay::None,
            space: options.effective_space(),
            depth: options.effective_depth(),
            proof: None,
            window: None,
            display: None,
        };
        let depth = physical.filter(|r| r.depth_sculpt > 0.0).and_then(|_| self.resolve_depth(key, p.width, p.height));
        let semantics = self.resolve_semantics(key, p.width, p.height);
        let loaded = self.sources.get(key).ok_or_else(|| fail(format!("{key} is not loaded")))?;
        let info = Self::effective_info(loaded);
        let meta = export_metadata(&p, &Catalog::default(), &options).map(|m| {
            let mut m = match self.originals.get(key) {
                Some(original) => with_original(m, original, &options),
                None => m,
            };
            if options.metadata != MetadataPolicy::Copyright {
                m.label = p.label.map(|l| format!("{l:?}"));
            }
            m.software = Some("Filmlab".into());
            m
        });
        let render = |r: &RenderRequest| pipeline::render(&loaded.source.image, &info, &develop, r);
        let size_of = |r: &RenderRequest| pipeline::output_size(loaded.source.image.width, loaded.source.image.height, &develop, r);
        let process = |request: &FilmRequest| {
            let light = if physical.is_some() { Light::default() } else { light_of(&develop, &req) };
            build_process(&self.luts, request, light, native_frame(p.width, p.height, &develop))
        };
        let rendered = if let Some(request) = film && let Some(mut proc) = process(&request)? {
            let mut context = WholeContext {
                grain_seed: loaded.grain_seed(),
                depth: depth.as_ref(),
                semantics: semantics.as_ref(),
                geom: (p.width, p.height, &develop, req.apply_crop),
                look_key: 0,
                draft: false,
                cached_depth: None,
                cached_bloom: None,
            };
            let mut look = whole_look(&req, size_of, &on_cpu(&render), 0);
            if stop::stopped() {
                return Ok(None);
            }
            proc.update_for_whole(&mut context, &mut look);
            if stop::stopped() {
                return Ok(None);
            }
            let (w, h) = size_of(&req);
            let bands = req.depth == OutputDepth::U8 && !pipeline::plan_reads_pixels(&develop);
            let whole_gpu = bands && crate::gpu::installed() && w.saturating_mul(h) <= 36_000_000;
            let srgb = plain_srgb8_curves(&develop, &req, physical.is_some());
            let capture = || spent!("export capture", capture_scene(Region::whole(w, h), || render(&req)));
            if whole_gpu && physical.is_some() {
                let whole = capture();
                if stop::stopped() {
                    return Ok(None);
                }
                let finish = srgb.is_none().then(|| ExportFinish { source: loaded.source.clone(), info, develop, req });
                let stage = PhysicalExportStage { proc, request, look, whole, finish, options, meta };
                return Ok(Some(CapturedExport::Physical(Box::new(stage))));
            }
            let scan = spent!("export scan", whole_scan(&proc, &request, &mut look, LOOK_KEEP));
            drop(look);
            if stop::stopped() {
                return Ok(None);
            }
            let whole = capture();
            if stop::stopped() {
                return Ok(None);
            }
            if whole_gpu && let Some(curves) = &srgb {
                crate::gpu::prefetch(&whole);
                let textured = spent!("export whole textured", proc.band(&whole, whole.region));
                if textured.gpu && !stop::stopped() {
                    let mut data = vec![[0; 4]; w * h];
                    if spent!("export whole finish srgb8", proc.finish_srgb8_into(&textured, &scan, curves.as_ref(), &mut data)) {
                        let rendered = export_rgba(whole.frame, data);
                        return Ok((!stop::stopped()).then(|| CapturedExport::Ready(Box::new(RenderedExport { rendered, options, meta }))));
                    }
                }
            }
            let direct_srgb = bands && physical.is_some() && srgb.is_some();
            let Some(rendered) = render_export_bands(&proc, &scan, &whole, &req, bands, direct_srgb, render)? else {
                return Ok(None);
            };
            rendered
        } else {
            render(&req)
        };
        Ok((!stop::stopped()).then(|| CapturedExport::Ready(Box::new(RenderedExport { rendered, options, meta }))))
    }

    pub fn insert_original(&mut self, key: &str, original: OriginalMetadata) {
        self.originals.insert(key.to_string(), original.0);
    }

    pub fn original(&self, key: &str) -> Option<OriginalMetadata> {
        self.originals.get(key).cloned().map(OriginalMetadata)
    }
}

#[derive(Clone)]
pub struct OriginalMetadata(lightcraft_meta::Metadata);

pub fn extract_original(bytes: &[u8]) -> OriginalMetadata {
    OriginalMetadata(lightcraft_meta::extract(bytes))
}

pub struct RenderedExport {
    rendered: pipeline::Rendered,
    options: ExportOptions,
    meta: Option<lightcraft_meta::Metadata>,
}

pub enum CapturedExport {
    Ready(Box<RenderedExport>),
    Physical(Box<PhysicalExportStage>),
}

pub struct PhysicalExportStage {
    proc: Process,
    request: FilmRequest,
    look: CachedScene,
    whole: Scene,
    finish: Option<ExportFinish>,
    options: ExportOptions,
    meta: Option<lightcraft_meta::Metadata>,
}

struct ExportFinish {
    source: DecodedSource,
    info: SourceInfo,
    develop: DevelopSettings,
    req: RenderRequest,
}

pub fn finish_export_while(captured: CapturedExport, wanted: Option<Wanted>) -> Fallible<Option<RenderedExport>> {
    pipeline::film_hook::without_tone_hook(|| stop::while_wanted(wanted, || finish_export_stage(captured)))
}

fn finish_export_stage(captured: CapturedExport) -> Fallible<Option<RenderedExport>> {
    if stop::stopped() {
        return Ok(None);
    }
    let stage = match captured {
        CapturedExport::Ready(rendered) => return Ok(Some(*rendered)),
        CapturedExport::Physical(stage) => stage,
    };
    let _zone = zone!("export gpu stage");
    let PhysicalExportStage { proc, request, mut look, whole, finish, options, meta } = *stage;
    let scan = spent!("export scan", whole_scan(&proc, &request, &mut look, None));
    drop(look);
    if stop::stopped() {
        return Ok(None);
    }
    crate::gpu::prefetch(&whole);
    let textured = spent!("export whole textured", proc.band(&whole, whole.region));
    if stop::stopped() {
        return Ok(None);
    }
    let pixels = whole.region.w * whole.region.h;
    let rendered = if let Some(finish) = finish {
        let mut rgb = vec![[0.0; 3]; pixels];
        finish_export_pixels(&proc, &whole, &textured, |t| spent!("export whole finish", proc.finish_into(t, &scan, &mut rgb)))?;
        if stop::stopped() {
            return Ok(None);
        }
        let toned = Arc::new(Toned { region: whole.region, rgb, masks: whole.masks.clone(), part: false });
        spent!("export whole final", pipeline::film_hook::with_tone_hook(toned, || {
            pipeline::render(&finish.source.image, &finish.info, &finish.develop, &finish.req)
        }))
    } else {
        let mut data = vec![[0; 4]; pixels];
        finish_export_pixels(&proc, &whole, &textured, |t| spent!("export whole finish srgb8", proc.finish_srgb8_into(t, &scan, None, &mut data)))?;
        export_rgba(whole.frame, data)
    };
    Ok((!stop::stopped()).then_some(RenderedExport { rendered, options, meta }))
}

pub fn encode_export(item: RenderedExport) -> Fallible<Vec<u8>> {
    spent!("export encode", encode_rendered(&item.rendered, &item.options, item.meta.as_ref()))
}

fn trimmed(text: &Option<String>) -> Option<String> {
    text.as_deref().map(str::trim).filter(|t| !t.is_empty()).map(String::from)
}

// why: LightCraft's export writes the fields its catalog keeps, and an export should carry the rest of the original's
// metadata as a raw developer's would: make apart from the model, serial numbers, lens, flash, exposure bias and
// program, metering, white balance, 35 mm focal length, GPS with altitude, the capture time with its zone, and the
// creator's text; the export's policy (camera details, location) still decides what goes out
fn with_original(mut out: lightcraft_meta::Metadata, original: &lightcraft_meta::Metadata, o: &ExportOptions) -> lightcraft_meta::Metadata {
    macro_rules! fill {
        ($($field:ident),*) => {$(
            if out.$field.is_none() {
                out.$field = original.$field.clone();
            }
        )*};
    }
    macro_rules! fill_text {
        ($($field:ident),*) => {$(
            if trimmed(&out.$field).is_none() {
                out.$field = trimmed(&original.$field);
            }
        )*};
    }
    fill_text!(artist, copyright, usage_terms, copyright_url);
    fill!(copyright_marked);
    if o.metadata == MetadataPolicy::Copyright {
        return out;
    }
    fill_text!(title, caption, alt_text, extended_description);
    if out.keywords.is_empty() {
        out.keywords.clone_from(&original.keywords);
        out.hierarchical_keywords.clone_from(&original.hierarchical_keywords);
    }
    if original.capture_time.is_some() {
        out.capture_time = original.capture_time;
    }
    if !o.remove_location {
        fill_text!(sublocation, city, state, country);
        if original.gps.is_some() {
            out.gps = original.gps;
        }
    }
    if o.metadata != MetadataPolicy::All {
        return out;
    }
    if let (Some(make), Some(model)) = (trimmed(&original.make), trimmed(&original.model)) {
        out.make = Some(make);
        out.model = Some(model);
    }
    fill_text!(serial_number, lens_make, lens_model, lens_serial_number);
    fill!(lens_spec, exposure_time, f_number, iso, focal_length, focal_length_35mm, flash, exposure_bias, exposure_program, metering_mode, white_balance);
    out
}

pub struct Commands {
    session: Session,
    photo: Option<PhotoId>,
    file: Arc<std::sync::Mutex<Option<std::path::PathBuf>>>,
}

impl Default for Commands {
    fn default() -> Self {
        let file: Arc<std::sync::Mutex<Option<std::path::PathBuf>>> = Arc::default();
        let mut session = Session::new();
        let source = file.clone();
        session.media.file_loader = Some(Arc::new(move |_path: &str, max_edge: usize| {
            let path = source.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let path = path.ok_or("the photo's pixels aren't available yet; try again in a moment")?;
            let bytes = std::fs::read(&path).map_err(|e| e.to_string())?;
            lightcraft_engine::files::load_vec(bytes, max_edge)
        }));
        Commands { session, photo: None, file }
    }
}

impl Commands {
    pub fn new() -> Commands {
        Commands::default()
    }

    pub fn open(&mut self, facts: &str, settings: &str) -> Fallible<()> {
        self.open_settings(&parse(facts)?, parse(settings)?)
    }

    pub fn open_settings(&mut self, f: &Facts, d: DevelopSettings) -> Fallible<()> {
        if let Some(previous) = self.photo.take() {
            self.session.catalog.apply(Op::RemovePhoto { id: previous }).map_err(fail)?;
        }
        let id = self.session.catalog.alloc_photo_id();
        let mut p = photo_of(f);
        p.id = id;
        p.develop = Arc::new(d);
        self.session.catalog.apply(Op::AddPhoto { photo: Box::new(p) }).map_err(fail)?;
        self.session.execute("library.select", &serde_json::json!({"ids": [id.0], "active": id.0})).map_err(fail)?;
        self.photo = Some(id);
        Ok(())
    }

    pub fn detach(&mut self) {
        *self.file.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// The photo's file, read only when a command needs its pixels.
    pub fn attach(&mut self, path: std::path::PathBuf) {
        *self.file.lock().unwrap_or_else(|e| e.into_inner()) = Some(path);
    }

    /// Every command the session knows, as (id, params doc).
    pub fn catalog(&self) -> Vec<(&'static str, &'static str)> {
        self.session.commands().into_iter().map(|c| (c.id, c.params)).collect()
    }

    /// A command's own name, as LightCraft's menus show it.
    pub fn label_of(&self, id: &str) -> Option<&'static str> {
        self.session.commands().into_iter().find(|c| c.id == id).map(|c| c.label)
    }

    pub fn run(&mut self, command: &str, params: &str) -> Fallible<String> {
        let (result, settings) = self.run_settings(command, &parse(params)?)?;
        to_json(&serde_json::json!({"result": result, "settings": &*settings}))
    }

    /// Runs a command on the open photo: its result, and the photo's settings after it.
    pub fn run_settings(&mut self, command: &str, params: &Value) -> Fallible<(Value, Arc<DevelopSettings>)> {
        let id = self.photo.ok_or("no photo is open")?;
        let result = self.session.execute(command, params).map_err(fail)?;
        let settings = self.session.develop_of(id).ok_or("the photo left the session")?;
        Ok((result, settings))
    }
}

