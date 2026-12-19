mod ahead;
mod gate;
mod history;
mod marks;
pub mod pan;
pub mod plans;
mod shared;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use filmlab_engine::core::{self, Commands, Engine, Facts, Wanted};
use filmlab_engine::darkroom::{DepthMap, SceneSemantics, SemanticKind, TIER_SAM3};
use gpui_kit::{App, AppContext, Context, Entity, EventEmitter, Task};
use serde_json::{Value, json};

use crate::camera::{Camera, Native, Region, Size, WHOLE, Zoom, camera_of, mix_log_scale};
use crate::film::{FilmSettings, render_film};
use crate::library::{Library, PhotoState, ensure_luts};
use crate::settings::Settings;
use ahead::Neighbour;
use gate::decode_gate;
use marks::{Flat, Marks, Replay};
use plans::{Inputs, Layer, Level, Plan, fit_plan, plans, same_plan};
use shared::Shared;

const SAVE_DELAY: Duration = Duration::from_millis(700);
const GESTURE_SETTLE: Duration = Duration::from_millis(140);
const ZOOM_ANIMATION: f64 = 0.22;
const DEPTH_SCAN_DURATION: f32 = 2.60;
const ML_DWELL: Duration = Duration::from_millis(250);
const FULL_ZOOM_TTL: Duration = Duration::from_secs(30);
/// Quiet time before neighbouring photos are rendered ahead, and before the open photo's full-size source is decoded
/// for zooming.
const IDLE_AFTER: Duration = Duration::from_millis(60);
const FULL_AFTER: Duration = Duration::from_millis(1200);
const EMBEDDED_EDGE_MIN: f64 = 480.0;
const EMBEDDED_EDGE_UNSIZED: usize = 1600;
const SAME_SHAPE_SLACK: f64 = 0.02;
const DOZE_AFTER: Duration = Duration::from_secs(30);
const SAM3_IDLE: Duration = Duration::from_secs(45);
const SAM3_LEAVE_MASKS: Duration = Duration::from_secs(15);
const PREFETCH: &str = "prefetch";
/// Edits closer together than this are a slider being dragged; until it rests this long, a layer whose full frame
/// renders slower than FAST_RENDER is drawn as a draft.
const DRAG_GAP: Duration = Duration::from_millis(80);
/// A layer whose last full frame took no longer than this is rendered in full while dragging too: a draft would only
/// add a blurry frame and a sharp pop.
const FAST_RENDER_MS: f32 = 10.0;

#[derive(Clone, Debug)]
pub struct Step {
    pub label: String,
    pub key: String,
    pub settings: Settings,
    pub film: Option<FilmSettings>,
    pub at: Instant,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Status {
    Idle,
    Loading,
    Ready,
    Failed,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Compare {
    After,
    Before,
    Split,
    SideBySide,
}

#[derive(Clone, PartialEq, Debug, Default)]
pub enum CompareSource {
    #[default]
    Original,
    Snapshot {
        name: String,
        settings: Box<Settings>,
        film: Option<Box<FilmSettings>>,
    },
}

impl CompareSource {
    pub fn label(&self) -> String {
        match self {
            CompareSource::Original => "Original".into(),
            CompareSource::Snapshot { name, .. } => name.clone(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Dropper {
    WhiteBalance,
    PointColor,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tool {
    Edit,
    Crop,
    Heal,
    Masks,
}

impl Tool {
    fn drafts_while_dragging(self) -> bool {
        matches!(self, Tool::Edit | Tool::Masks)
    }
}

/// A rendered frame replaced the one on screen and nothing else the editor lays out changed: the viewer can show it
/// without the editor being rebuilt.
pub struct FrameLanded;

impl EventEmitter<FrameLanded> for Develop {}

#[derive(Clone, Copy, PartialEq)]
struct LandingShape {
    size: (u32, u32),
    region: Region,
    drafting: bool,
    scanning: Option<bool>,
}

/// What was on screen before a film look was previewed, put back when the preview ends without an edit.
struct BeforePreview {
    shown: HashMap<bool, Plan>,
    fit: Option<Arc<DisplayFrame>>,
    detail: Option<Arc<DisplayFrame>>,
    last_full_detail: Option<Plan>,
}

pub struct RenderJob {
    pub engine: Arc<Mutex<Engine>>,
    pub key: String,
    pub preview_key: String,
    pub settings: Settings,
    pub film: Option<FilmSettings>,
    pub facts: Value,
    pub path: Option<std::path::PathBuf>,
    pub before: Option<Settings>,
}

impl RenderJob {
    pub fn is_full(&self) -> bool {
        self.key != self.preview_key
    }
}

static FRAME_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

pub(super) fn next_frame_id() -> u64 {
    FRAME_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

pub struct DisplayFrame {
    pub id: u64,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    pub gpu: Option<Arc<crate::gpu::GpuTexture>>,
    pub region: Region,
    pub histogram: Vec<u32>,
}

impl DisplayFrame {
    pub fn rgba_bytes(&self) -> &[u8] {
        if !self.rgba.is_empty() {
            &self.rgba
        } else if let Some(gpu) = &self.gpu {
            gpu.read_rgba()
        } else {
            &[]
        }
    }
}

pub struct CurveInput {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    made_from: MadeFrom,
}

/// What a curve input frame shows: the photo's fit view as drawn without its tone curve.
#[derive(PartialEq)]
struct MadeFrom {
    photo_id: String,
    level: Level,
    uncurved: Settings,
    film: Option<FilmSettings>,
    view: Value,
}

impl CurveInput {
    pub fn mean_around(&self, u: f64, v: f64, reach: f64) -> Option<[u8; 3]> {
        if !(0.0..1.0).contains(&u) || !(0.0..1.0).contains(&v) {
            return None;
        }
        let (w, h) = (self.width as usize, self.height as usize);
        let (x, y) = ((u * w as f64) as usize, (v * h as f64) as usize);
        let r = (reach * w as f64).round() as usize;
        let (columns, rows) = (x.saturating_sub(r)..=(x + r).min(w - 1), y.saturating_sub(r)..=(y + r).min(h - 1));
        let (mut sum, mut n) = ([0u64; 3], 0u64);
        for row in rows {
            let line = self.rgba.get((row * w + columns.start()) * 4..(row * w + columns.end() + 1) * 4)?;
            for p in line.as_chunks::<4>().0 {
                sum.iter_mut().zip(p).for_each(|(s, c)| *s += u64::from(*c));
                n += 1;
            }
        }
        (n > 0).then(|| sum.map(|s| u8::try_from((s + n / 2) / n).unwrap_or(u8::MAX)))
    }
}

struct Animation {
    from: Camera,
    to: Camera,
    started: Instant,
}

#[derive(Clone)]
struct Wish(Arc<AtomicBool>);

#[derive(Clone)]
struct Queued {
    token: u64,
    decode: Decode,
    wish: Wish,
}

impl Wish {
    fn new() -> Wish {
        Wish(Arc::new(AtomicBool::new(true)))
    }

    fn drop_it(&self) {
        self.0.store(false, Ordering::Relaxed);
    }

    fn alive(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }

    fn wanted(&self) -> Wanted {
        let wish = self.0.clone();
        Arc::new(move || wish.load(Ordering::Relaxed))
    }
}

struct Running {
    plan: Plan,
    curve_input: bool,
    wish: Wish,
}

struct Prerendered {
    plan: Plan,
    frame: Arc<DisplayFrame>,
}

type ControlValues = Arc<HashMap<String, f64>>;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum RestState {
    Active,
    Shallow,
    Deep,
}

pub struct Develop {
    library: Entity<Library>,
    pub photo_id: Option<String>,
    pub facts: Option<Value>,
    parsed_facts: Option<Arc<Facts>>,
    pub base: Option<PhotoState>,
    pub before: Option<Settings>,
    pub settings: Option<Settings>,
    pub film: Option<FilmSettings>,
    pub revision: u64,
    pub history: Vec<Step>,
    pub cursor: usize,
    pub status: Status,
    pub error: Option<String>,
    pub compare: Compare,
    pub compare_source: CompareSource,
    pub compare_fit: Option<Arc<DisplayFrame>>,
    compare_gen: u64,
    pub split_pos: f32,
    pub show_shadow_clipping: bool,
    pub show_highlight_clipping: bool,
    pub dropper: Option<Dropper>,
    pub tool: Tool,
    pub zoom: Zoom,
    pub overlay: Option<Value>,
    pub fit: Option<Arc<DisplayFrame>>,
    pub detail: Option<Arc<DisplayFrame>>,
    pub viewport: Size,
    pub camera: Camera,
    pub native: Native,
    commands: Commands,
    commands_dirty: bool,
    path: Option<std::path::PathBuf>,
    engine: Shared,
    ahead_engine: Shared,
    loading: HashMap<String, u64>,
    decoding: HashSet<String>,
    retry_decode: HashMap<String, Queued>,
    decode_wishes: HashMap<String, (u64, Wish)>,
    decode_seq: u64,
    ready: HashSet<String>,
    shown: HashMap<bool, Plan>,
    last_full_detail: Option<Plan>,
    running: Option<Running>,
    /// The last zoomed window rendered was dropped for a newer edit, so the next one is let finish.
    dropped_detail: bool,
    dropped_fit: bool,
    draft_divisor: f64,
    /// How long the last full frame of each layer took to render, keyed like `shown`.
    full_render_ms: HashMap<bool, f32>,
    settle: Option<Task<()>>,
    save: Option<Task<()>>,
    doze: Option<Task<()>>,
    full_ttl: Option<Task<()>>,
    animation: Option<Animation>,
    last_request: Instant,
    photo_gen: u64,
    photo_gen_atomic: Arc<AtomicU64>,
    ml_cancel: Arc<AtomicBool>,
    pub applied: Option<Applied>,
    /// Fit frames of the neighbouring photos, rendered while idle so the arrow keys show them at once.
    prerendered: HashMap<String, Prerendered>,
    prerendering: Option<Wish>,
    idle: Option<Task<()>>,
    opened: Instant,
    first_frame: Option<u64>,
    step: isize,
    edited: Option<Instant>,
    /// Live while a slider is being dragged; it ends DRAG_GAP after the last edit and asks for the full frame.
    dragging: Option<Task<()>>,
    marks_dirty: bool,
    rest_state: RestState,
    /// Controls an agent set that nobody has touched since (control id, or `film.…` for the film look, to the value
    /// it set); the inspector draws them amber until you change them.
    pub agent_marks: Marks,
    flat: Arc<Flat>,
    replay: Replay,
    pub curve_input: Option<Arc<CurveInput>>,
    curve_input_wanted: bool,
    depth_loading: HashSet<String>,
    depth_ready: HashSet<String>,
    depth_maps: HashMap<String, Arc<DepthMap>>,
    /// Photos whose depth map is the Neural Engine's quick estimate, shown while the metric one is still coming.
    depth_previews: HashSet<String>,
    depth_encoded: HashMap<u64, Arc<crate::viewer::EncodedDepthScan>>,
    depth_encoding: HashSet<u64>,
    depth_scan: Option<DepthScan>,
    last_digital_fit: HashMap<String, Arc<DisplayFrame>>,
    sem_loading: HashSet<String>,
    sem_sam_loading: HashSet<String>,
    sem_sam_unload: Option<Task<()>>,
    masks_prepare_cancel: Arc<AtomicBool>,
    pending_sam3_manual: bool,
    sem_ready: HashSet<String>,
    sem_maps: HashMap<String, Arc<SceneSemantics>>,
    controls_cache: Mutex<(u64, Option<ControlValues>)>,
    film_preview: Option<FilmSettings>,
    before_preview: Option<BeforePreview>,
}

#[derive(Clone)]
pub struct Sam3Context {
    pub photo_id: String,
    pub photo_gen: u64,
    pub encoded_key: String,
    pub prev_key: String,
    pub full_key: String,
    pub path: std::path::PathBuf,
    pub facts: String,
    pub settings: filmlab_engine::core::DevelopSettings,
    pub look_hash: u64,
    pub semantics: Option<Arc<SceneSemantics>>,
    engine: Shared,
}

impl Sam3Context {
    pub fn decoded(&self) -> Option<core::Decoded> {
        self.engine.with(|engine| engine.decoded(&self.prev_key)).ok().flatten()
    }

    pub fn decoded_best(&self) -> Option<core::Decoded> {
        self.engine
            .with(|engine| engine.decoded(&self.full_key).or_else(|| engine.decoded(&self.prev_key)))
            .ok()
            .flatten()
    }
}

struct DepthScan {
    photo_id: String,
    started: Option<Instant>,
    before: Option<Arc<DisplayFrame>>,
    affine: [f32; 6],
}

pub struct DepthScanFrame {
    pub depth_encoded: Option<Arc<crate::viewer::EncodedDepthScan>>,
    pub before: Option<Arc<DisplayFrame>>,
    pub scan: crate::viewer::Scan,
}

pub const POINT_CURVES: [&str; 4] = ["master", "red", "green", "blue"];

// why: a run of slider edits in one section (exposure, then contrast, then highlights) is one change in the history
// and undoes as one; keys of slider edits are their control ids, so the section comes from the controls catalog
fn section_of(key: &str) -> Option<&'static str> {
    static SECTIONS: std::sync::LazyLock<HashMap<String, String>> = std::sync::LazyLock::new(|| {
        let raw: Vec<Value> = core::controls().ok().and_then(|j| serde_json::from_str(&j).ok()).unwrap_or_default();
        raw.iter().filter_map(|c| Some((c["id"].as_str()?.to_string(), c["section"].as_str()?.to_string()))).collect()
    });
    let mut sections = key.split(',').map(|id| SECTIONS.get(id).map(String::as_str));
    let first = sections.next()??;
    sections.all(|s| s == Some(first)).then(|| section_title(first))
}

fn section_title(section: &str) -> &'static str {
    match section {
        "light" => "Light",
        "curve" => "Tone curve",
        "color" => "Color",
        "mixer" => "Color mixer",
        "bwMix" | "bw_mix" => "B&W mix",
        "grading" => "Color grading",
        "effects" => "Effects",
        "vignette" => "Vignette",
        "grain" => "Grain",
        "detail" => "Detail",
        "optics" => "Optics",
        "geometry" => "Geometry",
        "profile" => "Profile",
        "calibration" => "Calibration",
        "pointColor" | "point_color" => "Point color",
        "redEye" | "red_eye" => "Red eye",
        _ => "Edit",
    }
}

pub(crate) fn source_key(id: &str, level: Level) -> String {
    format!("{id}#{}", level.tag())
}

fn is_detail(layer: Layer) -> bool {
    layer == Layer::Detail
}

fn only_crop_differs(before: &Settings, after: &Settings) -> bool {
    if before.crop == after.crop {
        return false;
    }
    let mut recropped = before.clone();
    let crop = &mut recropped.edit().crop;
    crop.geometry = after.crop.geometry;
    crop.aspect = after.crop.aspect;
    recropped == *after
}

fn same_shape(native: Native, width: u32, height: u32) -> bool {
    let shown = native.0 / native.1.max(1.0);
    let preview = f64::from(width) / f64::from(height.max(1));
    (shown - preview).abs() <= shown * SAME_SHAPE_SLACK
}

impl Develop {
    pub fn new(library: Entity<Library>) -> Develop {
        Develop {
            library,
            photo_id: None,
            facts: None,
            parsed_facts: None,
            base: None,
            before: None,
            settings: None,
            film: None,
            revision: 0,
            history: Vec::new(),
            cursor: 0,
            status: Status::Idle,
            error: None,
            compare: Compare::After,
            compare_source: CompareSource::Original,
            compare_fit: None,
            compare_gen: 0,
            split_pos: 0.5,
            show_shadow_clipping: false,
            show_highlight_clipping: false,
            dropper: None,
            tool: Tool::Edit,
            zoom: Zoom::Fit,
            overlay: None,
            fit: None,
            detail: None,
            viewport: Size::default(),
            camera: Camera { scale: 1.0, cx: 0.5, cy: 0.5 },
            native: (1.0, 1.0),
            commands: Commands::new(),
            commands_dirty: false,
            path: None,
            engine: Shared::default(),
            ahead_engine: Shared::default(),
            loading: HashMap::new(),
            decoding: HashSet::new(),
            retry_decode: HashMap::new(),
            decode_wishes: HashMap::new(),
            decode_seq: 0,
            ready: HashSet::new(),
            shown: HashMap::new(),
            last_full_detail: None,
            running: None,
            dropped_detail: false,
            dropped_fit: false,
            draft_divisor: 2.0,
            full_render_ms: HashMap::new(),
            settle: None,
            save: None,
            doze: None,
            full_ttl: None,
            animation: None,
            last_request: Instant::now(),
            photo_gen: 0,
            photo_gen_atomic: Arc::new(AtomicU64::new(0)),
            ml_cancel: Arc::default(),
            applied: None,
            prerendered: HashMap::new(),
            prerendering: None,
            idle: None,
            opened: Instant::now(),
            first_frame: None,
            step: 1,
            edited: None,
            dragging: None,
            marks_dirty: false,
            rest_state: RestState::Active,
            agent_marks: Marks::new(),
            flat: Arc::default(),
            replay: Replay::default(),
            curve_input: None,
            curve_input_wanted: false,
            depth_loading: HashSet::new(),
            depth_ready: HashSet::new(),
            depth_maps: HashMap::new(),
            depth_previews: HashSet::new(),
            depth_encoded: HashMap::new(),
            depth_encoding: HashSet::new(),
            depth_scan: None,
            last_digital_fit: HashMap::new(),
            sem_loading: HashSet::new(),
            sem_sam_loading: HashSet::new(),
            sem_sam_unload: None,
            masks_prepare_cancel: Arc::default(),
            pending_sam3_manual: false,
            sem_ready: HashSet::new(),
            sem_maps: HashMap::new(),
            controls_cache: Mutex::new((0, None)),
            film_preview: None,
            before_preview: None,
        }
    }

    pub fn depth_estimating(&self) -> bool {
        self.photo_id.as_deref().is_some_and(|id| self.depth_loading.contains(id))
    }

    pub(crate) fn scene_analysis_pending(&self) -> bool {
        (self.needs_depth() && self.depth_estimating())
            || (self.needs_semantics() && self.photo_id.as_ref().is_some_and(|id| self.sem_loading.contains(id) || self.sem_sam_loading.contains(id)))
    }

    pub fn has_depth(&self) -> bool {
        self.photo_id.as_deref().is_some_and(|id| self.depth_maps.contains_key(id))
    }

    pub fn sam3_refining(&self) -> bool {
        self.photo_id.as_deref().is_some_and(|id| self.sem_sam_loading.contains(id))
    }

    pub fn has_sam3(&self) -> bool {
        self.photo_id
            .as_deref()
            .and_then(|id| self.sem_maps.get(id))
            .is_some_and(|s| (s.tiers & TIER_SAM3) != 0)
    }

    pub fn can_refine_sam3(&self) -> bool {
        crate::semantics::sam3::available()
            && !self.sam3_refining()
            && !self.has_sam3()
            && self.photo_id.as_deref().is_some_and(|id| self.sem_maps.contains_key(id))
    }

    pub fn set_sam3_auto(&mut self, on: bool, cx: &mut Context<Develop>) {
        crate::semantics::sam3::set_auto_refine_enabled(on);
        if on {
            self.ensure_sam3_refinement(cx);
        } else {
            self.schedule_sam3_unload(cx);
        }
        cx.notify();
    }

    pub fn refine_sam3_now(&mut self, cx: &mut Context<Develop>) {
        self.pending_sam3_manual = true;
        self.run_sam3_refinement(true, cx);
    }

    pub fn photo_gen(&self) -> u64 {
        self.photo_gen
    }

    pub fn is_dragging(&self) -> bool {
        self.dragging.is_some()
    }

    pub fn current_semantics(&self) -> Option<Arc<SceneSemantics>> {
        self.sem_maps.get(self.photo_id.as_deref()?).cloned()
    }

    pub fn suggested_mask_targets(&self) -> Vec<crate::semantics::sam3::MaskTarget> {
        crate::semantics::sam3::suggest_targets(self.current_semantics().as_deref())
    }

    pub fn sam3_context(&self) -> Option<Sam3Context> {
        let photo_id = self.photo_id.clone()?;
        let path = self.path.clone()?;
        let facts = self.facts.as_ref()?.to_string();
        let defaults = self.before.as_ref()?;
        let (settings, look_hash) = crate::semantics::sam3::sam3_render_settings(defaults, self.settings.as_deref());
        let encoded_key = crate::semantics::sam3::encoded_key(&path, look_hash);
        let prev_key = source_key(&photo_id, Level::Preview);
        let full_key = source_key(&photo_id, Level::Full);
        let semantics = self.sem_maps.get(&photo_id).cloned();
        Some(Sam3Context {
            photo_id,
            photo_gen: self.photo_gen,
            encoded_key,
            prev_key,
            full_key,
            path,
            facts,
            settings,
            look_hash,
            semantics,
            engine: self.engine.clone(),
        })
    }

    pub fn semantic_summary(&self) -> Option<String> {
        let sem = self.sem_maps.get(self.photo_id.as_deref()?)?;
        if sem.is_empty() {
            return None;
        }
        let mut parts: Vec<String> = Vec::new();
        let faces = sem.faces.len();
        if faces == 1 {
            parts.push("1 face".into());
        } else if faces > 1 {
            parts.push(format!("{faces} faces"));
        }
        if sem.plane(SemanticKind::Person).is_some() && faces == 0 {
            parts.push("person".into());
        } else if sem.plane(SemanticKind::Subject).is_some() {
            parts.push("subject".into());
        }
        if sem.plane(SemanticKind::Sky).is_some() {
            parts.push("sky".into());
        }
        if sem.plane(SemanticKind::Foliage).is_some() {
            parts.push("foliage".into());
        }
        if sem.plane(SemanticKind::Water).is_some() {
            parts.push("water".into());
        }
        if sem.plane(SemanticKind::Snow).is_some() {
            parts.push("snow".into());
        }
        if (sem.tiers & TIER_SAM3) != 0 {
            parts.push("SAM 3".into());
        }
        (!parts.is_empty()).then(|| parts.join(" · "))
    }

    fn depth_affine(&self) -> [f32; 6] {
        let (Some(facts), Some(settings)) = (self.parsed_facts.as_deref(), self.settings.as_ref().or(self.before.as_ref())) else {
            return [1.0, 0.0, 0.0, 0.0, 1.0, 0.0];
        };
        let req = core::MapRequest {
            width: 1000,
            height: 1000,
            apply_crop: self.tool != Tool::Crop,
            points: vec![[0.0, 0.0], [1000.0, 0.0], [0.0, 1000.0]],
            to_image: true,
        };
        let pts = core::mapped_points(facts, settings, &req);
        let [p0, px, py] = match pts.as_slice() {
            [a, b, c] => [*a, *b, *c],
            _ => return [1.0, 0.0, 0.0, 0.0, 1.0, 0.0],
        };
        [(px[0] - p0[0]) as f32, (py[0] - p0[0]) as f32, p0[0] as f32, (px[1] - p0[1]) as f32, (py[1] - p0[1]) as f32, p0[1] as f32]
    }

    fn arm_depth_scan(&mut self, before: Option<Arc<DisplayFrame>>) {
        if crate::ui::motion::reduced() {
            return;
        }
        let Some(photo_id) = self.photo_id.clone() else { return };
        let affine = self.depth_affine();
        self.depth_scan = Some(DepthScan { photo_id, started: None, before, affine });
    }

    fn ensure_depth_encoded(&mut self, map: &Arc<DepthMap>, cx: &mut Context<Develop>) {
        let id = map.id;
        if self.depth_encoded.contains_key(&id) || !self.depth_encoding.insert(id) {
            return;
        }
        let map = map.clone();
        cx.spawn(async move |this, cx| {
            let encoded = cx
                .background_spawn(async move {
                    crate::perf::background(|| crate::viewer::encode_depth_scan_offscreen(&map))
                })
                .await;
            let _ = this.update(cx, |develop, cx| {
                develop.depth_encoding.remove(&id);
                if let Some(encoded) = encoded {
                    if develop.depth_encoded.len() >= 4 {
                        develop.depth_encoded.clear();
                    }
                    develop.depth_encoded.insert(id, Arc::new(encoded));
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub fn replay_depth_scan(&mut self, cx: &mut Context<Develop>) {
        if crate::ui::motion::reduced() {
            return;
        }
        let Some(photo_id) = self.photo_id.clone() else { return };
        let Some(map) = self.depth_maps.get(&photo_id).cloned() else {
            return;
        };
        self.ensure_depth_encoded(&map, cx);
        let affine = self.depth_affine();
        let before = self.last_digital_fit.get(&photo_id).cloned();
        self.depth_scan = Some(DepthScan { photo_id, started: Some(Instant::now()), before, affine });
        cx.notify();
    }

    pub fn depth_scan_frame(&self) -> Option<DepthScanFrame> {
        let scan = self.depth_scan.as_ref()?;
        let started = scan.started?;
        if self.photo_id.as_deref() != Some(scan.photo_id.as_str()) {
            return None;
        }
        let t = started.elapsed().as_secs_f32();
        let depth = self.depth_maps.get(&scan.photo_id)?;
        let depth_encoded = self.depth_encoded.get(&depth.id).cloned();
        let travel = (t / 2.20).clamp(0.0, 1.0);
        let p = 0.42 * travel + 0.58 * crate::ui::motion::bezier(0.32, 0.0, 0.24, 1.0)(travel);
        let scan_t = 1.05 + (-0.12 - 1.05) * p;
        let smoothstep = |a: f32, b: f32, x: f32| {
            let u = ((x - a) / (b - a)).clamp(0.0, 1.0);
            u * u * (3.0 - 2.0 * u)
        };
        let rim_env = smoothstep(0.0, 0.26, t) * (1.0 - smoothstep(1.75, 2.25, t));
        let veil_env = smoothstep(0.05, 0.34, t) * (1.0 - smoothstep(1.85, 2.42, t));
        let wake_env = smoothstep(0.20, 0.55, t) * (-(t - 1.90).max(0.0) / 0.25).exp();
        let before = scan.before.clone().filter(|b| {
            self.fit.as_ref().is_some_and(|f| {
                let ra = f64::from(b.width) / f64::from(b.height.max(1));
                let rb = f64::from(f.width) / f64::from(f.height.max(1));
                (ra - rb).abs() < 0.02
            })
        });
        let has_before = before.is_some();
        Some(DepthScanFrame {
            depth_encoded,
            before,
            scan: crate::viewer::Scan { scan_t, rim_env, veil_env, wake_env, time_s: t, has_before, depth_affine: scan.affine },
        })
    }

    fn needs_depth(&self) -> bool {
        self.settings.as_ref().is_some_and(|s| s.needs_depth(self.film.as_ref()))
    }

    fn attach_depth(&self, id: &str, map: Arc<DepthMap>, cx: &mut Context<Develop>) {
        let prev_key = source_key(id, Level::Preview);
        let full_key = source_key(id, Level::Full);
        let m_prev = map.clone();
        self.tidy(
            &self.engines_for(Level::Preview),
            move |engine| {
                if engine.has(&prev_key) {
                    engine.set_depth(&prev_key, Some(m_prev.clone()));
                }
            },
            cx,
        );
        self.tidy(
            &self.engines_for(Level::Full),
            move |engine| {
                if engine.has(&full_key) {
                    engine.set_depth(&full_key, Some(map.clone()));
                }
            },
            cx,
        );
    }

    fn ensure_depth(&mut self, dwell: Duration, cx: &mut Context<Develop>) {
        if !self.needs_depth() || self.dragging.is_some() {
            return;
        }
        let (Some(id), Some(path), Some(facts), Some(defaults)) = (self.photo_id.clone(), self.path.clone(), self.facts.clone(), self.before.clone()) else {
            return;
        };
        if let Some(existing) = self.depth_maps.get(&id).cloned() {
            if self.depth_ready.insert(id.clone()) {
                self.attach_depth(&id, existing.clone(), cx);
            }
            if self.depth_scan.is_some() {
                self.ensure_depth_encoded(&existing, cx);
            }
            if !self.depth_previews.contains(&id) {
                return;
            }
        }
        if self.depth_loading.contains(&id) || !crate::depth::can_estimate() {
            return;
        }
        self.depth_loading.insert(id.clone());
        let photo_gen = self.photo_gen;
        let cancel = self.ml_cancel.clone();
        let facts_str = facts.to_string();
        let defaults = (*defaults).clone();
        let prev_key = source_key(&id, Level::Preview);
        let shared = self.engine.clone();
        cx.spawn(async move |this, cx| {
            let path_cache = path.clone();
            let cached = cx
                .background_spawn(async move { crate::cache::key(&path_cache).and_then(|k| crate::cache::depth(&k)) })
                .await;
            let computed = if let Some(map) = cached {
                Ok(map)
            } else {
                if !dwell.is_zero() {
                    cx.background_executor().timer(dwell).await;
                }
                if cancel.load(Ordering::Relaxed) {
                    Err("depth estimation cancelled".into())
                } else {
                    let cancel_bg = cancel.clone();
                    let (quick_tx, quick_rx) = futures::channel::oneshot::channel::<DepthMap>();
                    let estimate = cx.background_spawn(async move {
                        let decoded = shared.with(|engine| engine.decoded(&prev_key)).ok().flatten();
                        let mut quick_tx = Some(quick_tx);
                        crate::depth::estimate_progressive(&path, &facts_str, &defaults, decoded, Some(&cancel_bg), &mut |quick| {
                            if let Some(tx) = quick_tx.take() {
                                let _ = tx.send(quick.clone());
                            }
                        })
                    });
                    if let Ok(quick) = quick_rx.await {
                        let id = id.clone();
                        let _ = this.update(cx, |develop, cx| {
                            let showing_quick = develop.depth_previews.contains(&id) && develop.depth_maps.contains_key(&id);
                            if !showing_quick && develop.publish_depth(&id, photo_gen, quick, cx) {
                                develop.depth_previews.insert(id);
                            }
                        });
                    }
                    estimate.await
                }
            };
            let _ = this.update(cx, |develop, cx| {
                develop.depth_loading.remove(&id);
                match computed {
                    Ok(map) => {
                        if develop.publish_depth(&id, photo_gen, map, cx) {
                            develop.depth_previews.remove(&id);
                        }
                    }
                    Err(err) if !cancel.load(Ordering::Relaxed) && develop.photo_gen == photo_gen => {
                        eprintln!("depth: {id}: {err}");
                    }
                    Err(_) => {}
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Hands a photo's depth map to the engines and renders with it, when that photo is still the one open; false
    /// when it is not.
    fn publish_depth(&mut self, id: &str, photo_gen: u64, map: DepthMap, cx: &mut Context<Develop>) -> bool {
        if self.photo_gen != photo_gen || self.photo_id.as_deref() != Some(id) {
            return false;
        }
        let map = Arc::new(map);
        if self.depth_maps.len() >= 4 {
            let current = self.photo_id.clone();
            self.depth_maps.retain(|k, _| current.as_deref() == Some(k.as_str()));
        }
        self.depth_maps.insert(id.to_string(), map.clone());
        self.depth_ready.insert(id.to_string());
        self.attach_depth(id, map.clone(), cx);
        if self.depth_scan.is_some() {
            self.ensure_depth_encoded(&map, cx);
        }
        self.revision += 1;
        self.request_render(cx);
        cx.notify();
        true
    }

    fn attach_semantics(&self, id: &str, sem: Arc<SceneSemantics>, cx: &mut Context<Develop>) {
        let prev_key = source_key(id, Level::Preview);
        let full_key = source_key(id, Level::Full);
        let s_prev = sem.clone();
        self.tidy(
            std::slice::from_ref(&self.engine),
            move |engine| {
                if engine.has(&prev_key) {
                    engine.set_semantics(&prev_key, Some(s_prev.clone()));
                }
                if engine.has(&full_key) {
                    engine.set_semantics(&full_key, Some(sem.clone()));
                }
            },
            cx,
        );
    }

    fn needs_semantics(&self) -> bool {
        self.tool == Tool::Masks || self.settings.as_ref().is_some_and(|s| s.needs_semantics(self.film.as_ref()))
    }

    fn publish_semantics(&mut self, id: &str, sem: SceneSemantics, cx: &mut Context<Develop>) {
        if self.sem_maps.len() >= 8 && !self.sem_maps.contains_key(id) {
            self.sem_maps.clear();
        }
        let sem = Arc::new(sem);
        let previous = self.sem_maps.insert(id.to_string(), sem.clone());
        let affects_render = !sem.is_empty() || previous.is_some_and(|map| !map.is_empty());
        self.sem_ready.insert(id.to_string());
        self.attach_semantics(id, sem, cx);
        if affects_render && self.needs_semantics() {
            self.revision += 1;
            if self.dragging.is_none() {
                self.request_render(cx);
            }
        }
    }

    fn ensure_semantics(&mut self, cx: &mut Context<Develop>) {
        if !self.needs_semantics() {
            return;
        }
        let (Some(id), Some(path), Some(facts), Some(defaults)) = (self.photo_id.clone(), self.path.clone(), self.facts.clone(), self.before.clone()) else {
            return;
        };
        if let Some(existing) = self.sem_maps.get(&id).cloned() {
            if self.sem_ready.insert(id.clone()) {
                self.attach_semantics(&id, existing, cx);
            }
            return;
        }
        if self.sem_loading.contains(&id) || !crate::semantics::available() {
            return;
        }
        let prev_key = source_key(&id, Level::Preview);
        let preview_ready = self.ready.contains(&prev_key);
        self.sem_loading.insert(id.clone());
        let photo_gen = self.photo_gen;
        let cancel = self.ml_cancel.clone();
        let facts_str = facts.to_string();
        let defaults = (*defaults).clone();
        let shared = self.engine.clone();
        cx.spawn(async move |this, cx| {
            let path_cache = path.clone();
            let cached = cx
                .background_spawn(async move { crate::cache::key(&path_cache).and_then(|k| crate::cache::semantics(&k)) })
                .await;
            let computed = if let Some(sem) = cached {
                Some(Ok(sem))
            } else if !preview_ready {
                None
            } else {
                cx.background_executor().timer(ML_DWELL).await;
                if cancel.load(Ordering::Relaxed) {
                    None
                } else {
                    let cancel_bg = cancel.clone();
                    Some(
                        cx.background_spawn(async move {
                            let decoded = shared.with(|engine| engine.decoded(&prev_key)).ok().flatten();
                            crate::semantics::estimate_for_file_cancellable(&path, &facts_str, &defaults, decoded, Some(&cancel_bg))
                        })
                        .await,
                    )
                }
            };
            let _ = this.update(cx, |develop, cx| {
                develop.sem_loading.remove(&id);
                if develop.photo_gen != photo_gen || develop.photo_id.as_deref() != Some(id.as_str()) {
                    return;
                }
                let Some(computed) = computed else {
                    if !preview_ready && !cancel.load(Ordering::Relaxed) && develop.ready.contains(&source_key(&id, Level::Preview)) {
                        develop.ensure_semantics(cx);
                    }
                    return;
                };
                match computed {
                    Ok(sem) => {
                        develop.publish_semantics(&id, sem, cx);
                        if develop.pending_sam3_manual {
                            develop.run_sam3_refinement(true, cx);
                        }
                    }
                    Err(err) if !cancel.load(Ordering::Relaxed) => {
                        eprintln!("semantics: {id}: {err}");
                    }
                    Err(_) => {}
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn schedule_sam3_unload(&mut self, cx: &mut Context<Develop>) {
        self.schedule_sam3_unload_after(SAM3_IDLE, cx);
    }

    fn schedule_sam3_unload_after(&mut self, wait: Duration, cx: &mut Context<Develop>) {
        self.sem_sam_unload = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(wait).await;
            let _ = this.update(cx, |develop, _| {
                develop.sem_sam_unload = None;
                if develop.sem_sam_loading.is_empty() {
                    crate::semantics::release_models();
                }
            });
        }));
    }

    pub fn touch_sam3(&mut self, cx: &mut Context<Develop>) {
        let wait = if self.tool == Tool::Masks { SAM3_IDLE } else { SAM3_LEAVE_MASKS };
        self.schedule_sam3_unload_after(wait, cx);
    }

    pub fn prewarm_sam3(&mut self, cx: &mut Context<Develop>) {
        if self.tool != Tool::Masks || !crate::semantics::sam3::available() {
            return;
        }
        let Some(ctx) = self.sam3_context() else { return };
        if !self.ready.contains(&ctx.prev_key) || crate::semantics::sam3::is_encoded_for(&ctx.encoded_key) {
            return;
        }
        self.masks_prepare_cancel.store(true, Ordering::Release);
        self.masks_prepare_cancel = Arc::new(AtomicBool::new(false));
        let cancel_tool = self.masks_prepare_cancel.clone();
        let cancel_photo = self.ml_cancel.clone();
        let photo_gen = ctx.photo_gen;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(220)).await;
            if cancel_tool.load(Ordering::Acquire) || cancel_photo.load(Ordering::Acquire) {
                return;
            }
            let _ = cx
                .background_spawn(async move {
                    let decoded = ctx.decoded();
                    crate::semantics::sam3::prepare(
                        &ctx.encoded_key,
                        &ctx.path,
                        &ctx.facts,
                        &ctx.settings,
                        decoded,
                        crate::semantics::sam3::JobOwner::UiPrepare(photo_gen),
                        Some(&cancel_tool),
                    )
                })
                .await;
            let _ = this.update(cx, |develop, cx| {
                develop.touch_sam3(cx);
            });
        })
        .detach();
    }

    fn ensure_sam3_refinement(&mut self, cx: &mut Context<Develop>) {
        if !crate::semantics::sam3::auto_refine_enabled() {
            return;
        }
        self.run_sam3_refinement(false, cx);
    }

    fn run_sam3_refinement(&mut self, manual: bool, cx: &mut Context<Develop>) {
        if !crate::semantics::sam3::available() {
            return;
        }
        let Some(ctx) = self.sam3_context() else { return };
        let id = ctx.photo_id.clone();
        if self.sem_sam_loading.contains(&id) || self.depth_loading.contains(&id) || !self.ready.contains(&ctx.prev_key) {
            return;
        }
        let Some(base) = self.sem_maps.get(&id).cloned() else { return };
        if (base.tiers & TIER_SAM3) != 0 {
            return;
        }
        if !manual && !crate::semantics::sam3::should_auto_refine(&base) {
            return;
        }
        self.sem_sam_unload = None;
        self.pending_sam3_manual = false;
        self.sem_sam_loading.insert(id.clone());
        let photo_gen = self.photo_gen;
        let cancel = self.ml_cancel.clone();
        cx.spawn(async move |this, cx| {
            let cancel_bg = cancel.clone();
            let computed = cx
                .background_spawn(async move {
                    let decoded = ctx.decoded();
                    let target = crate::semantics::sam3::RefineTarget {
                        photo_key: &ctx.encoded_key,
                        path: &ctx.path,
                        facts: &ctx.facts,
                        defaults: &ctx.settings,
                        decoded,
                    };
                    crate::semantics::sam3::refine_for_file(&target, &base, manual, Some(&cancel_bg))
                })
                .await;
            let _ = this.update(cx, |develop, cx| {
                develop.sem_sam_loading.remove(&id);
                if develop.photo_gen == photo_gen && develop.photo_id.as_deref() == Some(id.as_str()) {
                    match computed {
                        Ok(sem) => develop.publish_semantics(&id, sem, cx),
                        Err(err) if !cancel.load(Ordering::Relaxed) => {
                            eprintln!("sam3 refine: {id}: {err}");
                        }
                        Err(_) => {}
                    }
                }
                let wait = if develop.tool == Tool::Masks { SAM3_IDLE } else { SAM3_LEAVE_MASKS };
                develop.schedule_sam3_unload_after(wait, cx);
                cx.notify();
            });
        })
        .detach();
    }

    pub fn library(&self) -> &Entity<Library> {
        &self.library
    }

    pub fn planned_revision(&self) -> u64 {
        self.revision + u64::from(self.compare == Compare::Before) * (1 << 40) + (self.compare_gen << 41)
    }

    fn compare_settings(&self) -> Option<&Settings> {
        match &self.compare_source {
            CompareSource::Original => self.before.as_ref(),
            CompareSource::Snapshot { settings, .. } => Some(settings.as_ref()),
        }
    }

    fn compare_film(&self) -> Option<FilmSettings> {
        match &self.compare_source {
            CompareSource::Original => None,
            CompareSource::Snapshot { film, .. } => render_film(film.as_deref()),
        }
    }

    fn shown_settings(&self) -> Option<&Settings> {
        if self.compare == Compare::Before { self.compare_settings() } else { self.settings.as_ref() }
    }

    fn inputs(&self) -> Option<Inputs> {
        if self.status != Status::Ready {
            return None;
        }
        self.opened_inputs()
    }

    fn opened_inputs(&self) -> Option<Inputs> {
        let settings = self.shown_settings()?.clone();
        self.framed(settings, self.shown_film(), self.overlay.clone())
    }

    fn shown_film(&self) -> Option<FilmSettings> {
        if self.compare == Compare::Before { self.compare_film() } else { render_film(self.film_preview.as_ref().or(self.film.as_ref())) }
    }

    fn outdated_preview(&self, plan: &Plan) -> bool {
        plan.revision == self.planned_revision() && plan.film != self.shown_film()
    }

    /// Draws the photo with `film` in place of its film look without editing it: nothing goes into the history or the
    /// sidecar. `None` ends the preview and puts back what was on screen before it.
    pub fn set_film_preview(&mut self, film: Option<FilmSettings>, cx: &mut Context<Develop>) {
        let film = film.filter(|f| self.film.as_ref() != Some(f));
        if film == self.film_preview {
            return;
        }
        if self.film_preview.is_none() {
            self.before_preview = Some(BeforePreview { shown: self.shown.clone(), fit: self.fit.clone(), detail: self.detail.clone(), last_full_detail: self.last_full_detail.clone() });
        }
        self.film_preview = film;
        if self.film_preview.is_none()
            && let Some(before) = self.before_preview.take()
            && before.shown.get(&false).is_some_and(|plan| plan.revision == self.planned_revision() && plan.film == self.shown_film())
        {
            self.shown = before.shown;
            self.fit = before.fit;
            self.detail = before.detail;
            self.last_full_detail = before.last_full_detail;
        }
        self.request_render(cx);
    }

    fn end_film_preview(&mut self) {
        self.film_preview = None;
        self.before_preview = None;
    }

    fn inputs_of(&self, settings: Settings, film: Option<FilmSettings>, overlay: Option<Value>) -> Option<Inputs> {
        if self.status != Status::Ready {
            return None;
        }
        self.framed(settings, film, overlay)
    }

    fn framed(&self, settings: Settings, film: Option<FilmSettings>, overlay: Option<Value>) -> Option<Inputs> {
        let photo_id = self.photo_id.clone()?;
        let apply_crop = self.tool != Tool::Crop;
        let [w, h] = core::frame_size_of(self.parsed_facts.as_ref()?, &settings, apply_crop);
        Some(Inputs { photo_id, revision: self.planned_revision(), settings, film, overlay, apply_crop, native: (w as f64, h as f64) })
    }

    /// The open photo's facts as the engine reads them.
    pub fn engine_facts(&self) -> Option<Arc<Facts>> {
        self.parsed_facts.clone()
    }

    fn target_zoom(&self) -> Zoom {
        self.zoom
    }

    pub fn open_photo(&mut self, id: &str, cx: &mut Context<Develop>) {
        let library = self.library.read(cx);
        if let (Some(from), Some(to)) = (self.photo_id.as_deref().and_then(|p| library.index_of(p)), library.index_of(id))
            && from != to
        {
            self.step = if to > from { 1 } else { -1 };
        }
        let Some(record) = library.record(id) else { return };
        let (Some(probed), Some(state)) = (record.probed.clone(), record.state.clone()) else { return };
        let thumb_look = record.film;
        let path = record.file.path.clone();
        let unedited = state.film().is_none() && state.settings == probed.defaults;
        let in_memory = library
            .picture(id)
            .filter(|p| if p.film.is_some() { p.film == thumb_look } else { thumb_look.is_none() && unedited })
            .and_then(crate::pictures::Picture::rgba);
        self.flush(cx);
        let left = self.photo_id.clone().filter(|p| p != id);
        let outgoing = left.as_ref().and_then(|left_id| {
            let plan = self.shown.get(&false)?.clone();
            let frame = self.fit.clone()?;
            (plan.photo_id == *left_id
                && !plans::is_draft(&plan)
                && plan.level == Level::Preview
                && plan.overlay.is_none()
                && self.compare == Compare::After
                && self.tool != Tool::Crop)
                .then_some((left_id.clone(), plan, frame))
        });
        let film = state.film();
        self.ml_cancel.store(true, Ordering::Release);
        self.masks_prepare_cancel.store(true, Ordering::Release);
        self.pending_sam3_manual = false;
        crate::model_queue::wake_all();
        if !self.depth_loading.is_empty() {
            crate::depth::cancel_active();
        }
        self.ml_cancel = Arc::default();
        self.masks_prepare_cancel = Arc::default();
        self.photo_gen = self.photo_gen.wrapping_add(1);
        self.photo_gen_atomic.store(self.photo_gen, Ordering::Relaxed);
        crate::semantics::sam3::abort_ui_for_stale_gen(self.photo_gen);
        self.doze = None;
        self.full_ttl = None;
        self.marks_dirty = false;
        self.commands_dirty = false;
        self.photo_id = Some(id.to_string());
        self.path = Some(path.clone());
        self.facts = Some(probed.facts.clone());
        self.parsed_facts = serde_json::from_value(probed.facts.clone()).ok().map(Arc::new);
        self.before = Some(probed.defaults.clone());
        self.settings = Some(state.settings.clone());
        self.film = film.clone();
        self.end_film_preview();
        self.base = Some(state.clone());
        self.revision += 1;
        self.opened = Instant::now();
        self.history = vec![Step { label: "Opened".into(), key: "open".into(), settings: state.settings.clone(), film, at: self.opened }];
        self.remark();
        self.cursor = 0;
        self.status = Status::Loading;
        self.error = None;
        self.compare = Compare::After;
        self.compare_source = CompareSource::Original;
        self.compare_fit = None;
        self.compare_gen = self.compare_gen.wrapping_add(1);
        self.dropper = None;
        self.zoom = Zoom::Fit;
        self.overlay = None;
        self.fit = None;
        self.detail = None;
        self.last_full_detail = None;
        self.dropped_detail = false;
        self.dropped_fit = false;
        self.draft_divisor = 2.0;
        self.curve_input = None;
        self.depth_scan = None;
        self.last_digital_fit.retain(|k, _| k == id);
        self.shown.clear();
        self.applied = None;
        self.rest_state = RestState::Active;
        self.stop_unwanted();
        self.stop_prerender();
        self.commands.attach(path.clone());
        if let Err(e) = self.open_commands(&state.settings) {
            self.error = Some(e);
        }
        let neighbours = self.neighbours(id, cx);
        let mut keep: HashSet<String> = [source_key(id, Level::Preview), source_key(id, Level::Full)].into();
        keep.extend(neighbours.iter().map(|n| source_key(&n.id, Level::Preview)));
        let stale: Vec<String> = self.ready.iter().chain(self.loading.keys()).filter(|k| !keep.contains(*k)).cloned().collect();
        for key in &stale {
            self.ready.remove(key);
            self.forget_decode(key);
            if let Some((evicted_id, _)) = key.rsplit_once('#') {
                self.depth_ready.remove(evicted_id);
                self.sem_ready.remove(evicted_id);
                self.depth_maps.remove(evicted_id);
                self.depth_previews.remove(evicted_id);
                self.sem_maps.remove(evicted_id);
            }
        }
        self.let_go(stale, cx);
        if let Some(left) = left {
            self.forget_views(&left, cx);
        }
        let wanted: HashSet<&str> = neighbours.iter().map(|n| n.id.as_str()).collect();
        let mut adopt = self.prerendered.remove(id);
        self.prerendered.retain(|n, _| wanted.contains(n.as_str()));
        if let Some((left_id, plan, frame)) = outgoing
            && wanted.contains(left_id.as_str())
        {
            self.prerendered.insert(left_id, Prerendered { plan, frame });
        }
        if self.ready.contains(&source_key(id, Level::Preview)) {
            self.status = Status::Ready;
        }
        if let Some(pre) = adopt.take() {
            self.adopt(pre.plan, pre.frame);
        }
        let shown_from_memory = self.fit.is_none() && in_memory.is_some();
        if self.fit.is_none()
            && let Some((width, height, rgba)) = in_memory
        {
            self.show_first_frame(self.photo_gen, width, height, rgba, cx);
        }
        if self.fit.is_none()
            && !shown_from_memory
            && let Some(look) = thumb_look
        {
            let thumb_path = path.clone();
            let photo_gen = self.photo_gen;
            cx.spawn(async move |this, cx| {
                let px = cx
                    .background_spawn(async move {
                        let key = crate::cache::key(&thumb_path)?;
                        crate::cache::thumbnail(&key, look)
                    })
                    .await;
                let Some(px) = px else { return };
                let _ = this.update(cx, |develop, cx| develop.show_first_frame(photo_gen, px.width, px.height, px.rgba, cx));
            })
            .detach();
        } else if thumb_look.is_none() && unedited && self.showing_first_frame() {
            self.show_embedded_preview(path.clone(), cx);
        }
        self.sync_camera();
        self.ensure_depth(ML_DWELL, cx);
        self.ensure_semantics(cx);
        if self.status == Status::Ready {
            self.pump(cx);
        }
        let own = Decode { key: source_key(id, Level::Preview), facts: probed.facts_str().into_owned(), path, level: Level::Preview, urgent: true };
        self.decode_in_turn(vec![own], cx);
        cx.notify();
    }

    fn showing_first_frame(&self) -> bool {
        self.fit.as_ref().is_none_or(|f| self.first_frame == Some(f.id))
    }

    fn show_first_frame(&mut self, photo_gen: u64, width: u32, height: u32, rgba: Vec<u8>, cx: &mut Context<Develop>) {
        let sharper = self.fit.as_ref().is_none_or(|f| width.max(height) > f.width.max(f.height));
        let fits = self.opened_inputs().is_some_and(|i| same_shape(i.native, width, height));
        if self.photo_gen != photo_gen || !self.showing_first_frame() || !sharper || !fits {
            return;
        }
        let frame = DisplayFrame { id: next_frame_id(), width, height, rgba, gpu: None, region: WHOLE, histogram: Vec::new() };
        self.first_frame = Some(frame.id);
        self.fit = Some(Arc::new(frame));
        cx.notify();
    }

    fn embedded_edge(&self) -> usize {
        let long = self.viewport.width.max(self.viewport.height);
        if long < 1.0 { EMBEDDED_EDGE_UNSIZED } else { long.clamp(EMBEDDED_EDGE_MIN, plans::PREVIEW_EDGE) as usize }
    }

    fn show_embedded_preview(&mut self, path: std::path::PathBuf, cx: &mut Context<Develop>) {
        let edge = self.embedded_edge();
        let photo_gen = self.photo_gen;
        cx.spawn(async move |this, cx| {
            let preview = cx
                .background_spawn(async move {
                    let _zone = crate::profile::zone!("embedded first frame", edge);
                    filmlab_engine::preview::embedded_preview(&path, edge)
                })
                .await;
            let Some(preview) = preview else { return };
            let _ = this.update(cx, |develop, cx| develop.show_first_frame(photo_gen, preview.width, preview.height, preview.rgba, cx));
        })
        .detach();
    }

    fn next_decode_token(&mut self) -> u64 {
        self.decode_seq = self.decode_seq.wrapping_add(1);
        self.decode_seq
    }

    fn take_wanted(&mut self, key: &str, token: u64) -> bool {
        if self.decode_wishes.get(key).is_some_and(|(t, _)| *t == token) {
            self.decode_wishes.remove(key);
        }
        if self.loading.get(key) == Some(&token) {
            self.loading.remove(key);
            true
        } else {
            false
        }
    }

    fn forget_decode(&mut self, key: &str) {
        self.loading.remove(key);
        self.retry_decode.remove(key);
        if let Some((_, wish)) = self.decode_wishes.remove(key) {
            wish.drop_it();
        }
    }

    fn retry_pending_decode(&mut self, key: &str, cx: &mut Context<Develop>) {
        if let Some(next) = self.retry_decode.remove(key)
            && self.loading.get(key) == Some(&next.token)
            && !self.ready.contains(key)
        {
            self.spawn_decodes(vec![next], cx);
            return;
        }
        if self.photo_id.as_deref().is_some_and(|id| source_key(id, Level::Preview) == key)
            && !self.ready.contains(key)
            && !self.loading.contains_key(key)
        {
            self.ensure_preview(cx);
        }
    }

    // why: one urgent decode at a time, each on every fast core: the first is ready in about the time of one cold open,
    // where side by side they all took several times that. Decoding ahead has a lane of its own on the background
    // cores, so a photo opened never waits behind it. A decode already running that is still wanted is let finish; one
    // another queue runs is parked in `retry_decode`, and one nobody wants any more is skipped
    fn decode_in_turn(&mut self, mut wanted: Vec<Decode>, cx: &mut Context<Develop>) {
        wanted.retain(|d| !self.ready.contains(&d.key) && !(self.decoding.contains(&d.key) && self.loading.contains_key(&d.key)));
        let queued: Vec<Queued> = wanted
            .into_iter()
            .map(|decode| {
                let token = self.next_decode_token();
                let wish = Wish::new();
                self.loading.insert(decode.key.clone(), token);
                self.decode_wishes.insert(decode.key.clone(), (token, wish.clone()));
                Queued { token, decode, wish }
            })
            .collect();
        self.spawn_decodes(queued, cx);
    }

    fn spawn_decodes(&mut self, queued: Vec<Queued>, cx: &mut Context<Develop>) {
        if queued.is_empty() {
            return;
        }
        let (preview, full) = (self.engines_for(Level::Preview), self.engines_for(Level::Full));
        let gen_atomic = self.photo_gen_atomic.clone();
        let expected_gen = self.photo_gen;
        cx.spawn(async move |this, cx| {
            for next in queued {
                let start = this.update(cx, |develop, _| {
                    let d = &next.decode;
                    if develop.loading.get(&d.key) != Some(&next.token) || develop.ready.contains(&d.key) {
                        return false;
                    }
                    if !develop.decoding.insert(d.key.clone()) {
                        develop.retry_decode.insert(d.key.clone(), next.clone());
                        return false;
                    }
                    true
                });
                match start {
                    Ok(true) => {}
                    Ok(false) => continue,
                    Err(_) => return,
                }
                let Queued { token, decode: d, wish } = next;
                let engines = if d.level == Level::Full { full.clone() } else { preview.clone() };
                let key = d.key.clone();
                let gen_check = gen_atomic.clone();
                let loaded = cx
                    .background_spawn(async move {
                        let _zone = crate::profile::zone!("decode photo", key = %d.key, urgent = d.urgent);
                        let early = (d.level == Level::Preview).then(|| take_early_decode(&d.path)).flatten();
                        let decoded = match early {
                            Some(pre) => pre,
                            None => {
                                let gate = decode_gate().take(d.urgent);
                                let superseded = if d.urgent { gen_check.load(Ordering::Relaxed) != expected_gen } else { !wish.alive() };
                                if superseded {
                                    drop(gate);
                                    return Ok(false);
                                }
                                let decode = || {
                                    let bytes = std::fs::read(&d.path).map_err(|e| e.to_string())?;
                                    core::decode_vec(&d.facts, bytes, d.level.max_edge())
                                };
                                let decoded = if d.urgent { crate::perf::decode(decode) } else { crate::perf::background(decode) }?;
                                drop(gate);
                                decoded
                            }
                        };
                        if !wish.alive() {
                            crate::perf::collect_current_thread();
                            return Ok(false);
                        }
                        insert(&engines, &d.key, decoded, d.urgent)?;
                        crate::perf::collect_current_thread();
                        Ok(true)
                    })
                    .await;
                let landed = this.update(cx, |develop, cx| {
                    develop.decoding.remove(&key);
                    match loaded {
                        Ok(true) => develop.landed(key.clone(), token, Ok(()), cx),
                        Ok(false) => {
                            develop.take_wanted(&key, token);
                        }
                        Err(e) => develop.landed(key.clone(), token, Err(e), cx),
                    }
                    develop.retry_pending_decode(&key, cx);
                });
                if landed.is_err() {
                    return;
                }
            }
        })
        .detach();
    }

    // why: a decode can land after the photo changed; it counts only when its own token is still in `loading`, so a
    // decode evicted by a switch can't satisfy a later reopen of the same photo
    fn landed(&mut self, key: String, token: u64, loaded: Result<(), String>, cx: &mut Context<Develop>) {
        let wanted = self.take_wanted(&key, token);
        let current = self.photo_id.as_deref().map(|id| source_key(id, Level::Preview)) == Some(key.clone());
        match loaded {
            Ok(()) if wanted => {
                self.retry_decode.remove(&key);
                if let Some((id, _)) = key.rsplit_once('#') {
                    let level = if key.ends_with("#full") { Level::Full } else { Level::Preview };
                    let engines = self.engines_for(level);
                    if let Some(map) = self.depth_maps.get(id).cloned() {
                        let k = key.clone();
                        self.tidy(
                            &engines,
                            move |engine| {
                                if engine.has(&k) {
                                    engine.set_depth(&k, Some(map.clone()));
                                }
                            },
                            cx,
                        );
                    }
                    if let Some(sem) = self.sem_maps.get(id).cloned() {
                        let k = key.clone();
                        self.tidy(
                            &engines,
                            move |engine| {
                                if engine.has(&k) {
                                    engine.set_semantics(&k, Some(sem.clone()));
                                }
                            },
                            cx,
                        );
                    }
                }
                self.ready.insert(key);
                crate::perf::settle_soon();
                if current {
                    if self.status == Status::Loading {
                        self.status = Status::Ready;
                        self.sync_camera();
                    }
                    self.ensure_semantics(cx);
                    if self.tool == Tool::Masks {
                        self.prewarm_sam3(cx);
                    }
                    if matches!(self.compare, Compare::Split | Compare::SideBySide) {
                        self.ensure_compare_fit(cx);
                    }
                }
                self.pump(cx);
            }
            Ok(()) => self.let_go(vec![key], cx),
            Err(e) if wanted && current => {
                self.status = Status::Failed;
                self.error = Some(e);
            }
            Err(_) => {}
        }
        cx.notify();
    }

    // why: the next two photos in the direction of travel and the one behind are the likely next opens; their preview
    // decodes stay while they are, as many as the ring's budget holds
    fn neighbours(&self, id: &str, cx: &Context<Develop>) -> Vec<Neighbour> {
        let library = self.library.read(cx);
        let Some(at) = library.index_of(id) else { return Vec::new() };
        let order = ahead::prefetch_order(at, library.photos.len(), self.step)
            .into_iter()
            .filter_map(|i| library.photos.get(i))
            .filter_map(|r| {
                let probed = r.probed.as_ref()?;
                Some(Neighbour {
                    id: r.file.id.clone(),
                    facts: probed.facts_str().into_owned(),
                    path: r.file.path.clone(),
                    bytes: ahead::decoded_bytes(&probed.facts, plans::PREVIEW_EDGE),
                })
            })
            .collect();
        ahead::ring(order)
    }

    fn runnable(&self, plan: &Plan) -> Option<Plan> {
        if self.ready.contains(&source_key(&plan.photo_id, plan.level)) {
            return Some(plan.clone());
        }
        if plan.layer == Layer::Detail && self.fit.is_some() {
            return None;
        }
        self.ready
            .contains(&source_key(&plan.photo_id, Level::Preview))
            .then(|| Plan { level: Level::Preview, ..plan.clone() })
    }

    fn next_plan(&self) -> Option<Plan> {
        let inputs = self.inputs()?;
        let dragging = self.dragging.is_some() && self.tool.drafts_while_dragging();
        let covered = self.target_zoom() != Zoom::Fit && self.detail.is_some();
        let detail_ref = self.last_full_detail.as_ref().or_else(|| self.shown.get(&true));
        for wanted in plans(&inputs, self.target_zoom(), self.viewport, detail_ref) {
            let drafting = dragging && !self.renders_fast(wanted.layer);
            // why: zoomed, the window on screen hides the fit frame; a drag's frames go to the window alone
            let wanted = match wanted.layer {
                Layer::Fit if dragging && covered => continue,
                Layer::Fit if drafting => plans::draft_plan(&wanted),
                Layer::Detail if drafting => plans::draft_detail_plan(&wanted, self.draft_divisor),
                _ => wanted,
            };
            if same_plan(self.shown.get(&is_detail(wanted.layer)), &wanted) {
                continue;
            }
            if let Some(plan) = self.runnable(&wanted)
                && !same_plan(self.shown.get(&is_detail(plan.layer)), &plan)
            {
                return Some(plan);
            }
        }
        None
    }

    fn renders_fast(&self, layer: Layer) -> bool {
        self.full_render_ms.get(&is_detail(layer)).is_some_and(|ms| *ms <= FAST_RENDER_MS)
    }

    fn drop_stale_detail(&mut self) {
        let stale = self.detail.is_some() && self.inputs().is_none_or(|i| self.shown.get(&true).is_none_or(|p| p.photo_id != i.photo_id || p.revision != i.revision));
        if stale && self.target_zoom() == Zoom::Fit {
            self.shown.remove(&true);
            self.last_full_detail = None;
            self.detail = None;
        }
    }

    fn unwanted(&self, running: &Running) -> bool {
        let plan = &running.plan;
        if self.photo_id.as_deref() != Some(plan.photo_id.as_str()) {
            return true;
        }
        if running.curve_input {
            return self.dragging.is_some() || self.next_plan().is_some();
        }
        if self.outdated_preview(plan) {
            return true;
        }
        let superseded = plan.revision != self.planned_revision();
        let zoomed = self.target_zoom() != Zoom::Fit;
        match plan.layer {
            Layer::Detail if !zoomed => true,
            Layer::Detail if plans::is_draft(plan) => self.dragging.is_none(),
            Layer::Detail => {
                if superseded && !self.dropped_detail {
                    return true;
                }
                let next_detail = self.next_plan().filter(|p| p.layer == Layer::Detail);
                next_detail.is_some_and(|next| next.view != plan.view || next.level != plan.level) && !self.dropped_detail
            }
            Layer::Fit if plans::is_draft(plan) => self.dragging.is_none(),
            Layer::Fit => superseded && (zoomed || !self.dropped_fit),
        }
    }

    // why: an edit makes the zoomed window being rendered for the one before it worth nothing, so it is dropped for
    // the new one; but never twice running, so edits that come faster than the window renders still show
    fn stop_unwanted(&mut self) {
        if let Some(running) = &self.running
            && self.unwanted(running)
        {
            running.wish.drop_it();
            if !running.curve_input {
                match running.plan.layer {
                    Layer::Detail => self.dropped_detail = !plans::is_draft(&running.plan),
                    Layer::Fit => self.dropped_fit = !plans::is_draft(&running.plan),
                }
            }
        }
    }

    fn stop_prerender(&mut self) {
        if let Some(wish) = &self.prerendering {
            wish.drop_it();
        }
    }

    fn engines_for(&self, level: Level) -> Vec<Shared> {
        match level {
            Level::Preview => vec![self.engine.clone(), self.ahead_engine.clone()],
            Level::Full => vec![self.engine.clone()],
        }
    }

    fn tidy(&self, engines: &[Shared], chore: impl Fn(&mut Engine) + Send + Sync + 'static, cx: &mut Context<Develop>) {
        let chore = Arc::new(chore);
        for shared in engines {
            let chore = chore.clone();
            if shared.enqueue(move |engine| chore(engine)) {
                let shared = shared.clone();
                cx.background_spawn(async move {
                    shared.drain_background();
                })
                .detach();
            }
        }
    }

    // why: a photo left for another keeps its preview decode while it's a neighbour, so coming back shows it at once,
    // but not its stage caches and film scenes (on the GPU as well), which only make its own edits quick
    fn forget_views(&self, id: &str, cx: &mut Context<Develop>) {
        let key = source_key(id, Level::Preview);
        self.tidy(&self.engines_for(Level::Preview), move |engine| engine.forget_views(&key), cx);
    }

    fn let_go(&self, keys: Vec<String>, cx: &mut Context<Develop>) {
        if keys.is_empty() {
            return;
        }
        let engines = self.engines_for(Level::Preview);
        self.tidy(
            &engines,
            // why: a release runs once the engine's lock is free, often after the pools went quiet and handed memory
            // back, and nothing else would hand back the decodes it frees
            move |engine| {
                for key in &keys {
                    engine.release(key);
                }
                crate::perf::settle_soon();
            },
            cx,
        );
    }

    pub fn pump(&mut self, cx: &mut Context<Develop>) {
        self.stop_unwanted();
        if self.running.is_some() {
            return;
        }
        if self.settle.is_some() && self.pan_ahead(cx) {
            return;
        }
        self.drop_stale_detail();
        let Some(plan) = self.next_plan() else {
            if self.measure_curve_input(cx) {
                return;
            }
            self.schedule_idle(cx);
            self.schedule_doze(cx);
            return;
        };
        self.doze = None;
        self.idle = None;
        self.stop_prerender();
        let wish = Wish::new();
        let rendering = self.rendering(&plan, &wish, cx);
        self.running = Some(Running { plan: plan.clone(), curve_input: false, wish });
        cx.spawn(async move |this, cx| {
            let (rendered, took) = rendering.await;
            let elapsed_ms = took.as_secs_f32() * 1000.0;
            let _ = this.update(cx, |develop, cx| {
                develop.running = None;
                let mut pixels_only = false;
                match rendered {
                    Ok(None) => {}
                    Ok(Some(_)) if develop.outdated_preview(&plan) => {}
                    Ok(Some(mut f)) => {
                        if develop.photo_id.as_deref() == Some(plan.photo_id.as_str()) {
                            let before = develop.landing_shape(plan.layer);
                            if plan.layer == Layer::Detail && plans::is_draft(&plan) && elapsed_ms > 12.0 {
                                develop.draft_divisor = 4.0;
                            }
                            if !plans::is_draft(&plan) {
                                develop.full_render_ms.insert(is_detail(plan.layer), elapsed_ms);
                            }
                            let region = match (plan.layer, plan.view["window"].as_array()) {
                                (Layer::Detail, Some(w)) => {
                                    let (ww, wh) = (w[2].as_f64().unwrap_or(1.0), w[3].as_f64().unwrap_or(1.0));
                                    let r = plan.region;
                                    Region { u0: r.u0, v0: r.v0, u1: r.u0 + (r.u1 - r.u0) * f64::from(f.width) / ww, v1: r.v0 + (r.v1 - r.v0) * f64::from(f.height) / wh }
                                }
                                _ => WHOLE,
                            };
                            let gpu = f.take_gpu_frame().and_then(crate::gpu::take_presented);
                            let frame = Arc::new(DisplayFrame {
                                id: next_frame_id(),
                                width: f.width,
                                height: f.height,
                                rgba: f.take_rgba(),
                                gpu,
                                region,
                                histogram: f.take_histogram(),
                            });
                            match plan.layer {
                                Layer::Fit => {
                                    let waiting_depth = develop.depth_loading.contains(&plan.photo_id);
                                    let ready_depth = develop.depth_maps.contains_key(&plan.photo_id) && develop.needs_depth();
                                    let affine = develop.depth_scan.as_ref().is_some_and(|s| s.photo_id == plan.photo_id && s.started.is_none() && ready_depth).then(|| develop.depth_affine());
                                    if let Some(scan) = develop.depth_scan.as_mut()
                                        && scan.photo_id == plan.photo_id
                                        && scan.started.is_none()
                                    {
                                        if let Some(aff) = affine {
                                            scan.affine = aff;
                                            scan.started = Some(Instant::now());
                                        } else if waiting_depth {
                                            scan.before = Some(frame.clone());
                                        }
                                    }
                                    develop.fit = Some(frame);
                                    develop.dropped_fit = false;
                                }
                                Layer::Detail => {
                                    let ready_depth = develop.depth_maps.contains_key(&plan.photo_id) && develop.needs_depth();
                                    if ready_depth
                                        && let Some(scan) = develop.depth_scan.as_mut()
                                        && scan.photo_id == plan.photo_id
                                        && scan.started.is_none()
                                    {
                                        scan.before = None;
                                        scan.started = Some(Instant::now());
                                    }
                                    develop.detail = Some(frame);
                                    develop.dropped_detail = false;
                                    if !plans::is_draft(&plan) {
                                        develop.last_full_detail = Some(plan.clone());
                                    }
                                }
                            }
                            let layer = plan.layer;
                            develop.shown.insert(is_detail(layer), plan);
                            let histogram_unseen = layer == Layer::Detail || develop.dragging.is_some();
                            pixels_only = histogram_unseen && before.is_some() && before == develop.landing_shape(layer);
                        }
                    }
                    Err(e) => {
                        develop.status = Status::Failed;
                        develop.error = Some(e);
                    }
                }
                if pixels_only {
                    cx.emit(FrameLanded);
                } else {
                    cx.notify();
                }
                develop.pump(cx);
            });
        })
        .detach();
    }

    /// Renders `plan` in the background, with how long the engine took to.
    fn rendering(&self, plan: &Plan, wish: &Wish, cx: &mut Context<Develop>) -> Task<(Result<Option<core::Frame>, String>, Duration)> {
        let engine = self.engine.clone();
        let wanted = wish.wanted();
        let key = source_key(&plan.photo_id, plan.level);
        let mut view = plan.view.clone();
        if let Some(o) = &plan.overlay {
            view["overlay"] = o.clone();
        }
        if let Some(f) = &plan.film {
            view["film"] = f.to_value();
        }
        if view.get("curveInput") != Some(&json!(true)) {
            view["zeroCopy"] = json!(true);
        }
        let settings = plan.settings.clone();
        let film = plan.film.clone();
        let zone = crate::profile::span!("render develop", layer = ?plan.layer, level = ?plan.level, revision = plan.revision, view = %plan.view);
        cx.background_spawn(async move {
            let _zone = zone.entered();
            // why: the lock is taken outside the render pool; a pool thread waiting on it while helping a
            // render that holds it would deadlock the pool
            let started = Instant::now();
            let rendered = engine
                .with(|engine| {
                    ensure_luts(engine, film.as_ref())?;
                    crate::perf::interactive(|| engine.render_develop_while(&key, &settings, &view.to_string(), Some(wanted)))
                })
                .and_then(|rendered| rendered);
            (rendered, started.elapsed())
        })
    }

    pub fn watch_curve_input(&mut self, wanted: bool, cx: &mut Context<Develop>) {
        if std::mem::replace(&mut self.curve_input_wanted, wanted) != wanted && wanted {
            self.pump(cx);
        }
    }

    fn curve_input_plan(&self) -> Option<(Plan, MadeFrom)> {
        if !self.curve_input_wanted || self.dragging.is_some() || self.compare != Compare::After {
            return None;
        }
        let inputs = self.inputs_of(self.settings.clone()?, render_film(self.film.as_ref()), None)?;
        let mut plan = self.runnable(&fit_plan(&inputs, self.viewport))?;
        let mut uncurved = plan.settings.clone();
        uncurved.edit().curve = Default::default();
        let made_from = MadeFrom { photo_id: plan.photo_id.clone(), level: plan.level, uncurved, film: plan.film.clone(), view: plan.view.clone() };
        if self.curve_input.as_ref().is_some_and(|c| c.made_from == made_from) {
            return None;
        }
        plan.view["curveInput"] = json!(true);
        Some((plan, made_from))
    }

    fn measure_curve_input(&mut self, cx: &mut Context<Develop>) -> bool {
        let Some((plan, made_from)) = self.curve_input_plan() else { return false };
        let wish = Wish::new();
        let rendering = self.rendering(&plan, &wish, cx);
        let photo_id = plan.photo_id.clone();
        self.running = Some(Running { plan, curve_input: true, wish });
        cx.spawn(async move |this, cx| {
            let (rendered, _) = rendering.await;
            let _ = this.update(cx, |develop, cx| {
                develop.running = None;
                let (width, height, rgba) = match rendered {
                    Ok(None) => return develop.pump(cx),
                    Ok(Some(mut f)) => (f.width, f.height, f.take_rgba()),
                    Err(_) => (0, 0, Vec::new()),
                };
                if develop.photo_id.as_deref() == Some(photo_id.as_str()) {
                    develop.curve_input = Some(Arc::new(CurveInput { width, height, rgba, made_from }));
                }
                cx.notify();
                develop.pump(cx);
            });
        })
        .detach();
        true
    }

    fn sync_camera(&mut self) {
        if self.animation.is_some() {
            return;
        }
        if let Some(inputs) = self.opened_inputs() {
            self.native = inputs.native;
            self.camera = camera_of(self.target_zoom(), inputs.native, self.viewport);
        }
    }

    pub fn request_render(&mut self, cx: &mut Context<Develop>) {
        self.last_request = Instant::now();
        self.ensure_preview(cx);
        self.sync_camera();
        self.pump(cx);
        cx.notify();
    }

    fn ensure_preview(&mut self, cx: &mut Context<Develop>) {
        let (Some(id), Some(path), Some(facts)) = (self.photo_id.clone(), self.path.clone(), self.facts.clone()) else {
            return;
        };
        let key = source_key(&id, Level::Preview);
        if self.ready.contains(&key) || self.loading.contains_key(&key) {
            return;
        }
        let own = Decode { key, facts: facts.to_string(), path, level: Level::Preview, urgent: true };
        self.decode_in_turn(vec![own], cx);
    }

    pub fn set_viewport(&mut self, viewport: Size, cx: &mut Context<Develop>) {
        let next = Size { width: viewport.width.round(), height: viewport.height.round() };
        if next == self.viewport {
            return;
        }
        self.viewport = next;
        self.request_render(cx);
    }

    pub fn idle_for(&self, wait: Duration) -> bool {
        let loading_needed = self.photo_id.as_ref().is_some_and(|id| {
            self.loading.contains_key(&source_key(id, Level::Preview))
                || (self.target_zoom() != Zoom::Fit && self.loading.contains_key(&source_key(id, Level::Full)))
        });
        self.running.is_none() && !loading_needed && self.next_plan().is_none() && self.last_request.elapsed() >= wait
    }

    pub fn tick(&mut self) -> bool {
        let mut active = false;
        if let Some(a) = &self.animation {
            let t = (a.started.elapsed().as_secs_f64() / ZOOM_ANIMATION).min(1.0);
            let eased = 1.0 - (1.0 - t).powi(3);
            self.camera = mix_log_scale(a.from, a.to, eased);
            if t >= 1.0 {
                self.animation = None;
            }
            active = true;
        }
        if let Some(scan) = &self.depth_scan
            && let Some(started) = scan.started
        {
            if started.elapsed().as_secs_f32() >= DEPTH_SCAN_DURATION {
                self.depth_scan = None;
                self.depth_encoded.clear();
            }
            active = true;
        }
        active
    }

    // why: only a zoomed view needs the full-size decode (about 300 MB for a 24 MP raw), so it is read on the
    // first zoom rather than with every photo
    pub fn ensure_full(&mut self, cx: &mut Context<Develop>) {
        self.decode_full(true, cx);
    }

    // why: a zoom waits on this decode, so it takes the fast cores; decoding ahead while the user only looks yields to
    // their edits
    fn decode_full(&mut self, urgent: bool, cx: &mut Context<Develop>) {
        let (Some(id), Some(path), Some(facts)) = (self.photo_id.clone(), self.path.clone(), self.facts.clone()) else { return };
        let key = source_key(&id, Level::Full);
        if self.ready.contains(&key) || self.loading.contains_key(&key) {
            return;
        }
        let long = facts["width"].as_f64().unwrap_or(0.0).max(facts["height"].as_f64().unwrap_or(0.0));
        if long <= plans::PREVIEW_EDGE {
            return;
        }
        let token = self.next_decode_token();
        self.loading.insert(key.clone(), token);
        let engines = self.engines_for(Level::Full);
        let facts = facts.to_string();
        let cancel = self.ml_cancel.clone();
        cx.spawn(async move |this, cx| {
            let loaded = {
                let key = key.clone();
                cx.background_spawn(async move {
                    let _gate = decode_gate().take(urgent);
                    if cancel.load(Ordering::Relaxed) {
                        return Err("decode cancelled".into());
                    }
                    let decode = || {
                        let bytes = std::fs::read(&path).map_err(|e| e.to_string())?;
                        let original = core::extract_original(&bytes);
                        let decoded = core::decode_vec(&facts, bytes, Level::Full.max_edge())?;
                        Ok::<_, String>((decoded, original))
                    };
                    let (decoded, original) = if urgent { crate::perf::decode(decode) } else { crate::perf::background(decode) }?;
                    if cancel.load(Ordering::Relaxed) {
                        return Err("decode cancelled".into());
                    }
                    let res = insert_with_original(&engines, &key, decoded, Some(original), urgent);
                    crate::perf::collect_current_thread();
                    res
                })
                .await
            };
            let _ = this.update(cx, |develop, cx| develop.landed(key, token, loaded, cx));
        })
        .detach();
    }

    // why: a zoomed window's caches (full-size stages, its film scene, the whole-frame look) are worth keeping only
    // while zoomed
    fn forget_zoom(&mut self, cx: &mut Context<Develop>) {
        let Some(id) = self.photo_id.clone() else { return };
        self.detail = None;
        self.last_full_detail = None;
        self.draft_divisor = 2.0;
        self.shown.remove(&true);
        self.tidy(
            std::slice::from_ref(&self.engine),
            move |engine| {
                for level in [Level::Preview, Level::Full] {
                    engine.forget_view(&source_key(&id, level), "loupe-zoom");
                }
            },
            cx,
        );
        self.schedule_full_ttl(cx);
    }

    fn schedule_full_ttl(&mut self, cx: &mut Context<Develop>) {
        let Some(id) = self.photo_id.clone() else { return };
        let full = source_key(&id, Level::Full);
        if !self.ready.contains(&full) {
            return;
        }
        let photo_gen = self.photo_gen;
        self.full_ttl = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(FULL_ZOOM_TTL).await;
            let _ = this.update(cx, |develop, cx| {
                develop.full_ttl = None;
                if develop.photo_gen == photo_gen
                    && develop.target_zoom() == Zoom::Fit
                    && develop.ready.remove(&full)
                {
                    let key = full.clone();
                    develop.tidy(
                        std::slice::from_ref(&develop.engine),
                        move |engine| {
                            engine.release(&key);
                            crate::perf::settle_soon();
                        },
                        cx,
                    );
                }
            });
        }));
    }

    pub fn forget_mcp(&self, cx: &mut Context<Develop>) {
        let Some(id) = self.photo_id.clone() else { return };
        self.tidy(
            std::slice::from_ref(&self.engine),
            move |engine| {
                for level in [Level::Preview, Level::Full] {
                    engine.forget_view(&source_key(&id, level), crate::mcp::tools::look::STAGES);
                }
            },
            cx,
        );
    }

    pub fn drop_gpu_views(&mut self, cx: &mut Context<Develop>) {
        let Some(id) = self.photo_id.clone() else { return };
        self.doze = None;
        self.tidy(
            std::slice::from_ref(&self.engine),
            move |engine| {
                for level in [Level::Preview, Level::Full] {
                    engine.forget_views(&source_key(&id, level));
                }
                crate::perf::settle_soon();
            },
            cx,
        );
    }

    fn schedule_doze(&mut self, cx: &mut Context<Develop>) {
        self.doze = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(DOZE_AFTER).await;
            let _ = this.update(cx, |develop, cx| {
                develop.doze = None;
                if develop.idle_for(DOZE_AFTER) {
                    develop.doze_now(cx);
                }
            });
        }));
    }

    pub fn doze_now(&mut self, cx: &mut Context<Develop>) {
        let Some(id) = self.photo_id.clone() else { return };
        if self.status != Status::Ready
            || self.target_zoom() != Zoom::Fit
            || self.dragging.is_some()
            || self.running.is_some()
            || self.prerendering.is_some()
            || !self.loading.is_empty()
        {
            return;
        }
        let preview = source_key(&id, Level::Preview);
        self.tidy(
            std::slice::from_ref(&self.engine),
            move |engine| {
                engine.forget_view(&preview, "draft");
                engine.forget_view(&preview, "draft-zoom");
                engine.forget_view(&preview, crate::mcp::tools::look::STAGES);
            },
            cx,
        );
        let own = source_key(&id, Level::Preview);
        let drop_neighbours: Vec<String> = self.ready.iter().filter(|k| k.ends_with("#preview") && **k != own).cloned().collect();
        for key in &drop_neighbours {
            self.ready.remove(key);
        }
        self.let_go(drop_neighbours, cx);
        if self.depth_scan.is_none() {
            self.last_digital_fit.clear();
            self.depth_encoded.clear();
        }
        self.library.update(cx, |l, cx| l.trim_pictures(8 << 20, cx));
        crate::library::release_idle_engines();
        crate::gpu::trim();
        crate::perf::settle_soon();
    }

    pub fn unload(&mut self, cx: &mut Context<Develop>) {
        self.unload_inner(true, cx);
    }

    pub fn abort_without_flush(&mut self, cx: &mut Context<Develop>) {
        self.save = None;
        self.unload_inner(false, cx);
    }

    fn unload_inner(&mut self, flush: bool, cx: &mut Context<Develop>) {
        if flush {
            self.flush(cx);
        }
        self.ml_cancel.store(true, Ordering::Release);
        self.masks_prepare_cancel.store(true, Ordering::Release);
        self.pending_sam3_manual = false;
        crate::model_queue::wake_all();
        if !self.depth_loading.is_empty() {
            crate::depth::cancel_active();
        }
        self.ml_cancel = Arc::default();
        self.masks_prepare_cancel = Arc::default();
        self.photo_gen = self.photo_gen.wrapping_add(1);
        self.photo_gen_atomic.store(self.photo_gen, Ordering::Relaxed);
        crate::semantics::sam3::abort_ui_for_stale_gen(self.photo_gen);
        self.doze = None;
        self.full_ttl = None;
        self.idle = None;
        self.marks_dirty = false;
        self.commands_dirty = false;
        self.retry_decode.clear();
        for (_, (_, wish)) in self.decode_wishes.drain() {
            wish.drop_it();
        }
        let keys: Vec<String> = self.ready.drain().chain(self.loading.drain().map(|(k, _)| k)).collect();
        self.let_go(keys, cx);
        self.tidy(&self.engines_for(Level::Preview), |engine| engine.clear_luts(), cx);
        self.commands.detach();
        self.end_film_preview();
        self.photo_id = None;
        self.path = None;
        self.fit = None;
        self.detail = None;
        self.compare_fit = None;
        self.dropper = None;
        self.last_full_detail = None;
        self.dropped_detail = false;
        self.dropped_fit = false;
        self.draft_divisor = 2.0;
        self.curve_input = None;
        self.depth_scan = None;
        self.shown.clear();
        self.prerendered.clear();
        self.depth_maps.clear();
        self.depth_previews.clear();
        self.depth_encoded.clear();
        self.depth_encoding.clear();
        self.depth_ready.clear();
        self.sem_maps.clear();
        self.sem_ready.clear();
        self.last_digital_fit.clear();
        crate::semantics::release_models();
        crate::library::release_idle_engines();
        self.stop_prerender();
        self.rest_state = RestState::Active;
        self.status = Status::Idle;
        self.stop_unwanted();
        crate::gpu::reset();
        crate::perf::settle_soon();
        cx.notify();
    }

    pub fn reload_luts(&mut self, cx: &mut Context<Develop>) {
        self.tidy(&self.engines_for(Level::Preview), |engine| engine.clear_luts(), cx);
        self.invalidate_renders(cx);
    }

    pub fn invalidate_renders(&mut self, cx: &mut Context<Develop>) {
        self.shown.clear();
        self.prerendered.clear();
        self.last_full_detail = None;
        self.compare_fit = None;
        self.compare_gen = self.compare_gen.wrapping_add(1);
        self.stop_unwanted();
        self.stop_prerender();
        if self.photo_id.is_some() {
            if matches!(self.compare, Compare::Split | Compare::SideBySide) {
                self.ensure_compare_fit(cx);
            }
            self.request_render(cx);
        }
        cx.notify();
    }

    pub fn reset_all(&mut self, cx: &mut Context<Develop>) {
        let Some(before) = self.before.clone() else { return };
        if self.settings.as_ref() == Some(&before) && self.film.is_none() {
            return;
        }
        self.commands_dirty = true;
        self.commit(before, "Reset all", "develop.reset", None, cx);
    }

    pub fn restore_snapshot(&mut self, name: &str, settings: Settings, film: Option<FilmSettings>, cx: &mut Context<Develop>) {
        self.commands_dirty = true;
        self.commit(settings, &format!("Snapshot: {name}"), &format!("snapshot:{name}"), film, cx);
    }

    pub fn apply_paste(&mut self, partial: &Value, film: Option<Option<FilmSettings>>, label: &str, cx: &mut Context<Develop>) {
        let Some(current) = self.settings.as_ref() else { return };
        let next = Settings::from(core::apply_profile_to(current, partial, 1.0));
        let next_film = match film {
            Some(f) => f,
            None => self.film.clone(),
        };
        if self.settings.as_ref() == Some(&next) && self.film == next_film {
            return;
        }
        self.commands_dirty = true;
        self.commit(next, label, "paste", next_film, cx);
    }

    pub fn reload_from_library(&mut self, cx: &mut Context<Develop>) {
        if self.unsaved() {
            return;
        }
        let Some(id) = self.photo_id.clone() else { return };
        let Some(state) = self.library.read(cx).record(&id).and_then(|r| r.state.clone()) else { return };
        let film = state.film();
        if self.settings.as_ref() == Some(&state.settings) && self.film == film {
            return;
        }
        self.base = Some(state.clone());
        self.commands_dirty = true;
        self.commit(state.settings, "Reloaded from disk", "external.reload", film, cx);
    }

    /// Lets go of idle caches and, after `full_quiet`, the full-size decode when the window is in the background.
    pub fn rest(&mut self, quiet: Duration, full_quiet: Duration, cx: &mut Context<Develop>) -> bool {
        let Some(id) = self.photo_id.clone() else { return false };
        if self.status != Status::Ready || self.target_zoom() != Zoom::Fit || !self.loading.is_empty() || self.prerendering.is_some() || !self.idle_for(quiet) {
            return false;
        }
        let target = if self.idle_for(full_quiet) { RestState::Deep } else { RestState::Shallow };
        if self.rest_state == target || (self.rest_state == RestState::Deep && target == RestState::Shallow) {
            return false;
        }
        let was_active = self.rest_state == RestState::Active;
        self.rest_state = target;
        if was_active {
            self.doze_now(cx);
            self.forget_views(&id, cx);
            self.prerendered.clear();
            self.depth_encoded.clear();
            if self.sem_sam_loading.is_empty() {
                crate::semantics::release_models();
            }
            let extra_neighbours: Vec<String> = self
                .ready
                .iter()
                .filter(|k| k.ends_with("#preview") && !k.starts_with(&format!("{id}#")))
                .cloned()
                .collect();
            for k in &extra_neighbours {
                self.ready.remove(k);
            }
            self.let_go(extra_neighbours, cx);
        }
        if target == RestState::Deep {
            let full = source_key(&id, Level::Full);
            if self.ready.remove(&full) {
                self.tidy(
                    std::slice::from_ref(&self.engine),
                    move |engine| {
                        engine.release(&full);
                        crate::perf::settle_soon();
                    },
                    cx,
                );
            }
        }
        crate::gpu::reset();
        crate::gpu::poll_screen();
        crate::perf::settle_soon();
        true
    }

    pub fn memory_pressure(&mut self, critical: bool, cx: &mut Context<Develop>) {
        self.doze_now(cx);
        if self.sem_sam_loading.is_empty() {
            crate::semantics::release_models();
        }
        if !critical {
            return;
        }
        crate::semantics::vision::forget_instances();
        let Some(id) = self.photo_id.clone() else {
            crate::gpu::reset();
            crate::perf::settle_soon();
            return;
        };
        let keep_preview = source_key(&id, Level::Preview);
        let drop_keys: Vec<String> = self
            .ready
            .iter()
            .filter(|k| **k != keep_preview && (self.target_zoom() == Zoom::Fit || !k.ends_with("#full")))
            .cloned()
            .collect();
        for k in &drop_keys {
            self.ready.remove(k);
        }
        self.let_go(drop_keys, cx);
        self.prerendered.clear();
        self.last_digital_fit.clear();
        self.tidy(&self.engines_for(Level::Preview), |engine| engine.clear_luts(), cx);
        crate::gpu::reset();
        crate::gpu::poll_screen();
        crate::perf::settle_soon();
    }

    /// Decodes again what `rest` let go of, and any neighbour preview missing by then: the next photo's first, then
    /// the open photo's full-size source, then the others.
    pub fn wake(&mut self, cx: &mut Context<Develop>) {
        if self.rest_state == RestState::Active {
            return;
        }
        self.rest_state = RestState::Active;
        self.doze = None;
        self.ensure_preview(cx);
        self.ensure_depth(ML_DWELL, cx);
        self.ensure_semantics(cx);
        self.schedule_idle(cx);
    }

    pub fn set_zoom(&mut self, zoom: Zoom, animate: bool, gesture: bool, cx: &mut Context<Develop>) {
        self.last_request = Instant::now();
        if zoom == Zoom::Fit && self.zoom != Zoom::Fit {
            self.forget_zoom(cx);
        } else if zoom != Zoom::Fit {
            self.full_ttl = None;
            self.ensure_full(cx);
        }
        if self.zoom != zoom {
            self.draft_divisor = 2.0;
        }
        self.zoom = zoom;
        self.stop_unwanted();
        let target = camera_of(zoom, self.native, self.viewport);
        if animate {
            self.animation = Some(Animation { from: self.camera, to: target, started: Instant::now() });
        } else {
            self.animation = None;
            self.camera = target;
        }
        self.settle = None;
        if gesture {
            self.settle = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(GESTURE_SETTLE).await;
                let _ = this.update(cx, |develop, cx| {
                    develop.settle = None;
                    develop.pump(cx);
                });
            }));
        }
        self.pump(cx);
        cx.notify();
    }

    /// Shows a neighbour's frame rendered ahead, when it was made from the same settings at the same size.
    fn adopt(&mut self, plan: Plan, frame: Arc<DisplayFrame>) {
        let Some(inputs) = self.opened_inputs() else { return };
        let fit = fit_plan(&inputs, self.viewport);
        let wanted = self.runnable(&fit).unwrap_or(Plan { level: Level::Preview, ..fit });
        if self.target_zoom() == Zoom::Fit && plan.look == wanted.look && plan.settings == wanted.settings && plan.view == wanted.view && plan.level == wanted.level {
            self.fit = Some(frame);
            self.shown.insert(false, Plan { revision: wanted.revision, ..plan });
        }
    }

    fn schedule_idle(&mut self, cx: &mut Context<Develop>) {
        self.idle = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(IDLE_AFTER).await;
            let _ = this.update(cx, |develop, cx| {
                develop.idle = None;
                develop.ahead(cx);
            });
        }));
    }

    fn neighbour_inputs(&self, id: &str, cx: &Context<Develop>) -> Option<Inputs> {
        let library = self.library.read(cx);
        let record = library.record(id)?;
        let (probed, state) = (record.probed.as_ref()?, record.state.as_ref()?);
        let facts: Facts = serde_json::from_value(probed.facts.clone()).ok()?;
        let [w, h] = core::frame_size_of(&facts, &state.settings, true);
        Some(Inputs { photo_id: id.to_string(), revision: 0, settings: state.settings.clone(), film: render_film(state.film().as_ref()), overlay: None, apply_crop: true, native: (w as f64, h as f64) })
    }

    // why: while the user looks at a photo, the neighbours' fit frames are rendered one at a time (and their stage caches
    // dropped) so switching shows the finished photo at once; then the open photo's full-size source is decoded so the
    // first zoom is quick, on Macs with the memory for it
    fn ahead(&mut self, cx: &mut Context<Develop>) {
        if self.status != Status::Ready
            || self.prerendering.is_some()
            || self.running.is_some()
            || self.dragging.is_some()
            || self.settle.is_some()
            || self.animation.is_some()
            || self.viewport.width < 1.0
        {
            return;
        }
        let Some(current) = self.photo_id.clone() else { return };
        let neighbours = self.neighbours(&current, cx);
        for Neighbour { id, facts, path, .. } in neighbours {
            let Some(inputs) = self.neighbour_inputs(&id, cx) else { continue };
            let plan = Plan { level: Level::Preview, ..fit_plan(&inputs, self.viewport) };
            let key = source_key(&id, Level::Preview);
            if !self.ready.contains(&key) {
                if !self.loading.contains_key(&key) {
                    self.decode_in_turn(vec![Decode { key, facts, path, level: Level::Preview, urgent: false }], cx);
                }
                return;
            }
            let fresh = self.prerendered.get(&id).is_some_and(|pre| pre.plan.look == plan.look && pre.plan.settings == plan.settings && pre.plan.view == plan.view);
            if fresh {
                continue;
            }
            let wish = Wish::new();
            let wanted = wish.wanted();
            self.prerendering = Some(wish);
            let engine = self.ahead_engine.clone();
            let mut view = plan.view.clone();
            view["stages"] = json!(PREFETCH);
            if let Some(f) = &plan.film {
                view["film"] = f.to_value();
            }
            let (settings, film) = (plan.settings.clone(), plan.film.clone());
            cx.spawn(async move |this, cx| {
                let rendered = cx
                    .background_spawn(async move {
                        let cache_key = crate::cache::key(&path);
                        let cached_sem = cache_key.as_ref().filter(|_| settings.needs_semantics(film.as_ref())).and_then(crate::cache::semantics).map(Arc::new);
                        let cached_depth = cache_key.as_ref().filter(|_| settings.needs_depth(film.as_ref())).and_then(crate::cache::depth).map(Arc::new);
                        let out = engine.with(|engine| {
                            if let Some(d) = cached_depth {
                                engine.set_depth(&key, Some(d));
                            }
                            if let Some(s) = cached_sem {
                                engine.set_semantics(&key, Some(s));
                            }
                            ensure_luts(engine, film.as_ref())?;
                            let frame = crate::perf::background(|| engine.render_develop_while(&key, &settings, &view.to_string(), Some(wanted)));
                            engine.forget_views(&key);
                            engine.set_depth(&key, None);
                            engine.set_semantics(&key, None);
                            frame
                        })?;
                        crate::gpu::trim_scratch();
                        crate::perf::collect_current_thread();
                        out
                    })
                    .await;
                let _ = this.update(cx, |develop, cx| {
                    develop.prerendering = None;
                    if let Ok(Some(mut f)) = rendered {
                        let frame = Arc::new(DisplayFrame { id: next_frame_id(), width: f.width, height: f.height, rgba: f.take_rgba(), gpu: None, region: WHOLE, histogram: f.take_histogram() });
                        develop.prerendered.insert(id, Prerendered { plan, frame });
                    }
                    if develop.last_request.elapsed() >= IDLE_AFTER {
                        develop.ahead(cx);
                    }
                });
            })
            .detach();
            return;
        }
        let opened = self.opened.elapsed();
        if opened < FULL_AFTER {
            let wait = FULL_AFTER - opened;
            self.idle = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(wait).await;
                let _ = this.update(cx, |develop, cx| {
                    develop.idle = None;
                    develop.ahead(cx);
                });
            }));
        } else {
            self.ensure_sam3_refinement(cx);
        }
    }

    fn schedule_save(&mut self, cx: &mut Context<Develop>) {
        self.save = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SAVE_DELAY).await;
            let _ = this.update(cx, |develop, cx| {
                develop.save = None;
                develop.save_now(cx);
            });
        }));
    }

    fn save_now(&mut self, cx: &mut Context<Develop>) {
        let (Some(id), Some(base), Some(settings)) = (self.photo_id.clone(), self.base.clone(), self.settings.clone()) else { return };
        // why: flags, rating and label can change in the library while the photo is open (grid, agents); an edit keeps them
        let base = self.library.read(cx).record(&id).and_then(|r| r.state.clone()).unwrap_or(base);
        let state = PhotoState { settings, film: self.film.as_ref().map(|f| f.normalized().to_value()), ..base };
        self.library.update(cx, |library, cx| library.persist(&id, state, cx));
    }

    /// An edit is waiting for the save delay before it's written.
    pub fn unsaved(&self) -> bool {
        self.save.is_some()
    }

    pub fn flush(&mut self, cx: &mut Context<Develop>) {
        if self.save.take().is_some() {
            self.save_now(cx);
        }
    }

    fn open_commands(&mut self, settings: &Settings) -> Result<(), String> {
        let facts = self.parsed_facts.as_ref().ok_or("the photo's facts couldn't be read")?;
        self.commands.open_settings(facts, (**settings).clone())
    }

    fn flush_commands(&mut self) {
        if std::mem::take(&mut self.commands_dirty)
            && let Some(settings) = self.settings.clone()
        {
            let _ = self.open_commands(&settings);
        }
    }

    fn commit(&mut self, settings: Settings, label: &str, key: &str, film: Option<FilmSettings>, cx: &mut Context<Develop>) {
        let now = Instant::now();
        let discrete = key.starts_with("agent.")
            || matches!(
                key,
                "film.bypass"
                    | "film.physical"
                    | "film.physical.stock"
                    | "film.physical.mode"
                    | "film.physical.outputMode"
                    | "film.physical.paper"
                    | "film.physical.format"
                    | "film.physical.auto_print"
                    | "film.physical.autoPrint"
                    | "film.physical.tungsten"
                    | "film.physical.tungstenFilter"
                    | "film.negative"
                    | "film.print"
                    | "film.utility"
                    | "film.gauge"
                    | "film.halation.on"
                    | "film.dust.on"
                    | "film.reset"
                    | "treatment"
                    | "wb.mode"
            );
        let is_drag = !discrete && self.edited.is_some_and(|t| now.duration_since(t) < DRAG_GAP);
        if key.starts_with("profile") && self.parsed_facts.is_some() {
            if is_drag {
                self.commands_dirty = true;
            } else {
                self.commands_dirty = false;
                let _ = self.open_commands(&settings);
            }
        }
        let was_phys = self.film.as_ref().and_then(FilmSettings::active_physical);
        let now_phys = film.as_ref().and_then(FilmSettings::active_physical);
        let phys_noop = was_phys.is_some()
            && was_phys == now_phys
            && self.compare == Compare::After
            && self.settings.as_ref().is_some_and(|prev| core::physical_render_equal(prev, &settings));
        let crop_unseen = self.tool == Tool::Crop
            && self.compare == Compare::After
            && self.film == film
            && self.settings.as_ref().is_some_and(|prev| only_crop_differs(prev, &settings));
        let unchanged_look = phys_noop || crop_unseen;
        let entered_physical = was_phys.is_none() && now_phys.is_some_and(|p| p.depth_sculpt > 0.0);
        let enabled_depth = was_phys.is_some_and(|p| p.depth_sculpt <= 0.0) && now_phys.is_some_and(|p| p.depth_sculpt > 0.0);
        let prev_fit = (entered_physical || enabled_depth).then(|| self.fit.clone()).flatten();
        let step = Step { label: label.to_string(), key: key.to_string(), settings: settings.clone(), film: film.clone(), at: now };
        history::record(&mut self.history, &mut self.cursor, step, section_of);
        if self.tool != Tool::Crop {
            let dropped = history::cap(&mut self.history, &mut self.cursor, &mut self.replay);
            self.applied = self.applied.take().and_then(|applied| Some(Applied { step: applied.step.checked_sub(dropped)?, ..applied }));
        }
        self.settings = Some(settings);
        self.film = film;
        self.end_film_preview();
        if !unchanged_look {
            self.revision += 1;
        }
        if self.compare == Compare::Before {
            self.compare = Compare::After;
        }
        if is_drag {
            self.drag(cx);
        }
        let by_agent = key.starts_with("agent.");
        if !by_agent && self.dragging.is_some() {
            self.marks_dirty = true;
            if !self.agent_marks.is_empty() {
                for id in key.split(',') {
                    self.agent_marks.remove(id);
                }
            }
        } else {
            self.marks_dirty = false;
            self.mark(by_agent);
        }
        if (entered_physical || enabled_depth) && !by_agent {
            if entered_physical
                && let (Some(id), Some(frame)) = (self.photo_id.clone(), prev_fit.clone())
            {
                if self.last_digital_fit.len() >= 4 {
                    self.last_digital_fit.retain(|k, _| k == &id);
                }
                self.last_digital_fit.insert(id, frame);
            }
            self.arm_depth_scan(prev_fit);
        }
        self.edited = Some(now);
        self.ensure_depth(Duration::ZERO, cx);
        self.ensure_semantics(cx);
        if !unchanged_look {
            self.request_render(cx);
        } else {
            cx.notify();
        }
        self.schedule_save(cx);
    }

    // why: a slider drag sends an edit every frame; drawing each at a quarter of the pixels keeps up with the hand
    // (about 4x faster), and the full frame follows as soon as the slider rests
    fn drag(&mut self, cx: &mut Context<Develop>) {
        self.dragging = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(DRAG_GAP).await;
            let _ = this.update(cx, |develop, cx| {
                develop.dragging = None;
                develop.flush_commands();
                if std::mem::take(&mut develop.marks_dirty) {
                    develop.mark(false);
                }
                develop.ensure_depth(Duration::ZERO, cx);
                develop.pump(cx);
            });
        }));
    }

    pub fn release(&mut self, cx: &mut Context<Develop>) {
        if self.dragging.take().is_some() {
            self.flush_commands();
            if std::mem::take(&mut self.marks_dirty) {
                self.mark(false);
            }
            self.ensure_depth(Duration::ZERO, cx);
            self.pump(cx);
        }
    }

    /// What the editor lays out around a layer's frame: its size and region, whether it's a draft and whether the
    /// depth scan has begun. A frame that lands with the same shape changes only the pixels the viewer shows.
    fn landing_shape(&self, layer: Layer) -> Option<LandingShape> {
        let frame = match layer {
            Layer::Fit => self.fit.as_ref(),
            Layer::Detail => self.detail.as_ref(),
        }?;
        Some(LandingShape {
            size: (frame.width, frame.height),
            region: frame.region,
            drafting: self.drafting(),
            scanning: self.depth_scan.as_ref().map(|s| s.started.is_some()),
        })
    }

    /// When the person last asked for something new on screen: an edit, or a zoom or pan.
    pub fn last_input(&self) -> Instant {
        self.edited.map_or(self.last_request, |edited| edited.max(self.last_request))
    }

    /// A frame on screen is a draft drawn mid-drag; the full frame follows.
    pub fn drafting(&self) -> bool {
        let shown = if self.target_zoom() != Zoom::Fit {
            self.shown.get(&true)
        } else {
            self.shown.get(&false)
        };
        self.dragging.is_some() || shown.is_some_and(plans::is_draft)
    }

    pub fn run_commands_atomic(&mut self, steps: &[(&str, Value)], label: &str, key: &str, cx: &mut Context<Develop>) -> Option<Vec<Value>> {
        let prior = self.settings.clone()?;
        self.flush_commands();
        let mut results = Vec::with_capacity(steps.len());
        let mut last_settings = None;
        let mut active_mask: Option<u64> = None;
        for (command, raw_params) in steps {
            let mut params = raw_params.clone();
            if let Some(id) = active_mask
                && let Some(obj) = params.as_object_mut()
                && obj.get("id").and_then(Value::as_str) == Some("$activeMask")
            {
                obj.insert("id".into(), json!(id));
            }
            match self.commands.run_settings(command, &params) {
                Ok((res, next)) => {
                    if let Some(id) = res.get("activeMask").and_then(Value::as_u64) {
                        active_mask = Some(id);
                    }
                    results.push(res);
                    last_settings = Some(next);
                }
                Err(e) => {
                    let _ = self.open_commands(&prior);
                    self.error = Some(e);
                    cx.notify();
                    return None;
                }
            }
        }
        if let Some(next) = last_settings {
            let film = self.film.clone();
            self.commit(next.into(), label, key, film, cx);
        }
        Some(results)
    }

    pub fn update_mask_component_edge(&mut self, mask_id: u32, comp_idx: usize, edge: f64, cx: &mut Context<Develop>) {
        let Some(cur) = self.settings.clone() else { return };
        let mut next = (*cur).clone();
        let Some(mask) = next.masks.iter_mut().find(|m| m.id == mask_id) else { return };
        let Some(comp) = mask.components.get_mut(comp_idx) else { return };
        let clamped = edge.clamp(-100.0, 100.0);
        match &mut comp.shape {
            lightcraft_develop::MaskShape::Object { edge: e, .. } | lightcraft_develop::MaskShape::Prompt { edge: e, .. } => {
                if (*e - clamped).abs() < 1e-6 {
                    return;
                }
                *e = clamped;
            }
            _ => return,
        }
        self.commands_dirty = true;
        let film = self.film.clone();
        self.commit(Settings::from(next), "Mask edge", &format!("mask.edge:{mask_id}:{comp_idx}"), film, cx);
    }

    pub fn replace_mask_component_seg(
        &mut self,
        photo_gen: u64,
        mask_id: u32,
        comp_idx: usize,
        new_seg: lightcraft_develop::SegMask,
        cx: &mut Context<Develop>,
    ) -> bool {
        if self.photo_gen != photo_gen {
            return false;
        }
        let Some(cur) = self.settings.clone() else { return false };
        let mut next = (*cur).clone();
        let Some(mask) = next.masks.iter_mut().find(|m| m.id == mask_id) else { return false };
        let Some(comp) = mask.components.get_mut(comp_idx) else { return false };
        match &mut comp.shape {
            lightcraft_develop::MaskShape::Object { seg, detail, .. } | lightcraft_develop::MaskShape::Prompt { seg, detail, .. } => {
                *seg = Some(new_seg);
                detail.clear();
            }
            _ => return false,
        }
        self.commands_dirty = true;
        let film = self.film.clone();
        self.commit(Settings::from(next), "Selection scope", &format!("mask.scope:{mask_id}:{comp_idx}"), film, cx);
        true
    }

    pub fn amend_mask_details(
        &mut self,
        photo_gen: u64,
        mask_id: u32,
        comp_idx: usize,
        expected_seg: &lightcraft_develop::SegMask,
        patches: Vec<lightcraft_develop::SegMask>,
        cx: &mut Context<Develop>,
    ) -> bool {
        if self.photo_gen != photo_gen || patches.is_empty() {
            return false;
        }
        let patches: Vec<lightcraft_develop::SegMask> = patches.into_iter().take(lightcraft_develop::segmask::MAX_DETAIL).collect();
        let matches_seg = |shape: &lightcraft_develop::MaskShape| -> bool {
            match shape {
                lightcraft_develop::MaskShape::Object { seg, .. } | lightcraft_develop::MaskShape::Prompt { seg, .. } => seg.as_ref() == Some(expected_seg),
                _ => false,
            }
        };
        let splice = |s: &Settings| -> Option<Settings> {
            let mut next = (**s).clone();
            let mask = next.masks.iter_mut().find(|m| m.id == mask_id)?;
            let comp = mask.components.get_mut(comp_idx)?;
            if !matches_seg(&comp.shape) {
                return None;
            }
            match &mut comp.shape {
                lightcraft_develop::MaskShape::Object { detail, .. } | lightcraft_develop::MaskShape::Prompt { detail, .. } => {
                    *detail = patches.clone();
                }
                _ => return None,
            }
            Some(Settings::from(next))
        };
        let Some(cur) = self.settings.as_ref().and_then(splice) else { return false };
        self.settings = Some(cur);
        for step in &mut self.history {
            if let Some(updated) = splice(&step.settings) {
                step.settings = updated;
            }
        }
        self.commands_dirty = true;
        self.revision += 1;
        self.request_render(cx);
        self.schedule_save(cx);
        cx.notify();
        true
    }

    pub fn command(&mut self, command: &str, params: Value, label: &str, key: &str, cx: &mut Context<Develop>) -> Option<Value> {
        self.settings.as_ref()?;
        self.flush_commands();
        let (result, settings) = match self.commands.run_settings(command, &params) {
            Ok(out) => out,
            Err(e) => {
                self.error = Some(e);
                cx.notify();
                return None;
            }
        };
        let film = self.film.clone();
        self.commit(settings.into(), label, key, film, cx);
        Some(result)
    }

    /// Runs a LightCraft command for an agent: the engine's own error on failure, and a history step only when
    /// the photo's settings changed. Returns the command's result and whether the photo changed.
    pub fn try_command(&mut self, command: &str, params: Value, label: &str, key: &str, cx: &mut Context<Develop>) -> Result<(Value, bool), String> {
        let current = self.settings.clone().ok_or("no photo is open; open_photo first")?;
        self.flush_commands();
        let (result, settings) = self.commands.run_settings(command, &params)?;
        let settings = Settings::from(settings);
        let changed = settings != current;
        if changed {
            let film = self.film.clone();
            self.commit(settings, label, key, film, cx);
        }
        Ok((result, changed))
    }

    /// Every LightCraft command as (id, params doc).
    pub fn command_catalog(&self) -> Vec<(&'static str, &'static str)> {
        self.commands.catalog()
    }

    pub fn command_label(&self, id: &str) -> Option<&'static str> {
        self.commands.label_of(id)
    }

    /// Puts back a saved state of the open photo (settings and film) as one new history step.
    pub fn restore(&mut self, settings: Settings, film: Option<FilmSettings>, label: &str, key: &str, cx: &mut Context<Develop>) -> Result<(), String> {
        self.facts.as_ref().ok_or("no photo is open; open_photo first")?;
        self.open_commands(&settings)?;
        self.commit(settings, label, key, film, cx);
        Ok(())
    }

    /// Runs a LightCraft command that changes the session but not the photo (e.g. `mask.select`), so it
    /// leaves history, rendering and saving alone.
    pub fn run(&mut self, command: &str, params: Value) -> Option<Value> {
        self.flush_commands();
        let out = self.commands.run(command, &params.to_string()).ok()?;
        serde_json::from_str::<Value>(&out).ok().map(|v| v["result"].clone())
    }

    pub fn edit_controls(&mut self, values: &[(&str, f64)], label: &str, cx: &mut Context<Develop>) {
        let mut keys: Vec<&str> = values.iter().map(|(k, _)| *k).collect();
        keys.sort_unstable();
        // why: the Temp slider is in kelvin for raw photos and -100..100 for rendered ones, while develop.set stores kelvin
        let facts = self.parsed_facts.clone();
        let setting = |k: &str, v: f64| if k == "wb.temp" { facts.as_ref().map_or(v, |f| core::temp_setting_for(f, v)) } else { v };
        let map: serde_json::Map<String, Value> = values.iter().map(|(k, v)| ((*k).to_string(), json!(setting(k, *v)))).collect();
        self.command("develop.set", json!({"values": map}), label, &keys.join(","), cx);
    }

    pub fn edit_settings(&mut self, partial: Value, label: &str, key: &str, cx: &mut Context<Develop>) {
        self.command("develop.merge", json!({"settings": partial, "label": label}), label, key, cx);
    }

    pub fn edit_film(&mut self, film: FilmSettings, label: &str, key: &str, cx: &mut Context<Develop>) {
        let Some(settings) = self.settings.clone() else { return };
        self.commit(settings, label, key, Some(film), cx);
    }

    pub fn go_to(&mut self, index: usize, cx: &mut Context<Develop>) {
        let Some(step) = self.history.get(index).cloned() else { return };
        self.settings = Some(step.settings);
        self.film = step.film;
        self.end_film_preview();
        self.cursor = index;
        self.revision += 1;
        if self.compare == Compare::Before {
            self.compare = Compare::After;
        }
        if let Some(settings) = self.settings.clone() {
            let _ = self.open_commands(&settings);
        }
        self.remark();
        self.ensure_depth(Duration::ZERO, cx);
        self.ensure_semantics(cx);
        self.request_render(cx);
        self.schedule_save(cx);
    }

    /// Updates the agent's marks after a change: an agent's edit marks what it changed, anyone else's clears it.
    fn mark(&mut self, by_agent: bool) {
        let now = Arc::new(self.settings.as_ref().map(|s| marks::flatten(s, self.film.as_ref())).unwrap_or_default());
        marks::apply(&mut self.agent_marks, marks::changed(&self.flat, &now, by_agent), &now, by_agent);
        if !by_agent {
            self.agent_marks.retain(|id, _| now.contains_key(id));
        }
        self.replay.extend(&self.history, self.cursor, Some(now.clone()));
        self.flat = now;
    }

    /// Sets the agent's marks to what replaying history up to the current step gives.
    pub fn remark(&mut self) {
        (self.flat, self.agent_marks) = self.replay.at(&self.history, self.cursor, None).unwrap_or_default();
    }

    pub fn undo(&mut self, cx: &mut Context<Develop>) {
        if self.cursor > 0 {
            self.go_to(self.cursor - 1, cx);
        }
    }

    pub fn redo(&mut self, cx: &mut Context<Develop>) {
        self.go_to(self.cursor + 1, cx);
    }

    pub fn set_tool(&mut self, tool: Tool, cx: &mut Context<Develop>) {
        let prev = self.tool;
        self.tool = tool;
        self.dropper = None;
        if (prev == Tool::Crop) != (tool == Tool::Crop) && self.zoom != Zoom::Fit {
            self.set_zoom(Zoom::Fit, false, false, cx);
        }
        if tool != Tool::Edit && matches!(self.compare, Compare::Split | Compare::SideBySide) {
            self.compare = Compare::After;
        }
        if tool != Tool::Masks {
            self.overlay = None;
            if prev == Tool::Masks {
                self.masks_prepare_cancel.store(true, Ordering::Release);
                crate::model_queue::wake_all();
                self.schedule_sam3_unload_after(SAM3_LEAVE_MASKS, cx);
            }
        } else {
            self.sem_sam_unload = None;
            self.ensure_semantics(cx);
            self.prewarm_sam3(cx);
        }
        self.request_render(cx);
    }

    pub fn set_overlay(&mut self, overlay: Option<Value>, cx: &mut Context<Develop>) {
        self.overlay = overlay;
        self.request_render(cx);
    }

    pub fn set_compare(&mut self, compare: Compare, cx: &mut Context<Develop>) {
        if self.compare == compare {
            return;
        }
        self.compare = compare;
        if matches!(compare, Compare::Split | Compare::SideBySide) {
            self.ensure_compare_fit(cx);
        }
        self.request_render(cx);
    }

    pub fn set_compare_source(&mut self, source: CompareSource, cx: &mut Context<Develop>) {
        if self.compare_source == source {
            return;
        }
        self.compare_source = source;
        self.compare_fit = None;
        self.compare_gen = self.compare_gen.wrapping_add(1);
        if matches!(self.compare, Compare::Split | Compare::SideBySide) {
            self.ensure_compare_fit(cx);
        }
        self.request_render(cx);
    }

    pub fn set_split_pos(&mut self, pos: f32, cx: &mut Context<Develop>) {
        self.split_pos = pos.clamp(0.02, 0.98);
        cx.notify();
    }

    pub fn clipping_flags(&self) -> u8 {
        u8::from(self.show_shadow_clipping) | (u8::from(self.show_highlight_clipping) << 1)
    }

    pub fn toggle_clipping(&mut self, cx: &mut Context<Develop>) {
        let on = !(self.show_shadow_clipping || self.show_highlight_clipping);
        self.show_shadow_clipping = on;
        self.show_highlight_clipping = on;
        cx.notify();
    }

    pub fn toggle_shadow_clipping(&mut self, cx: &mut Context<Develop>) {
        self.show_shadow_clipping = !self.show_shadow_clipping;
        cx.notify();
    }

    pub fn toggle_highlight_clipping(&mut self, cx: &mut Context<Develop>) {
        self.show_highlight_clipping = !self.show_highlight_clipping;
        cx.notify();
    }

    pub fn toggle_dropper(&mut self, dropper: Dropper, cx: &mut Context<Develop>) {
        self.dropper = if self.dropper == Some(dropper) { None } else { Some(dropper) };
        cx.notify();
    }

    pub fn ensure_compare_fit(&mut self, cx: &mut Context<Develop>) {
        if self.compare_fit.is_some() {
            return;
        }
        let (Some(id), Some(settings)) = (self.photo_id.clone(), self.compare_settings().cloned()) else { return };
        let key = source_key(&id, Level::Preview);
        if !self.ready.contains(&key) {
            return;
        }
        let film = self.compare_film();
        let viewport = self.viewport;
        let max_w = (viewport.width.round() as u32).clamp(256, 2048);
        let max_h = (viewport.height.round() as u32).clamp(256, 2048);
        let photo_gen = self.photo_gen;
        let compare_gen = self.compare_gen;
        let engine = self.engine.clone();
        let mut view = json!({"maxW": max_w, "maxH": max_h});
        if let Some(f) = &film {
            view["film"] = f.to_value();
        }
        let view_str = view.to_string();
        cx.spawn(async move |this, cx| {
            let rendered = cx
                .background_spawn(async move {
                    crate::perf::interactive(|| {
                        engine.with(|eng| {
                            if !eng.has(&key) {
                                return Err("source not decoded".into());
                            }
                            ensure_luts(eng, film.as_ref())?;
                            eng.render_develop(&key, &settings, &view_str)
                        })?
                    })
                })
                .await;
            let _ = this.update(cx, |develop, cx| {
                if develop.photo_gen != photo_gen || develop.compare_gen != compare_gen {
                    return;
                }
                if let Ok(mut f) = rendered {
                    let gpu = f.take_gpu_frame().and_then(crate::gpu::take_presented);
                    develop.compare_fit = Some(Arc::new(DisplayFrame {
                        id: next_frame_id(),
                        width: f.width,
                        height: f.height,
                        rgba: f.take_rgba(),
                        gpu,
                        region: WHOLE,
                        histogram: Vec::new(),
                    }));
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub fn section_enabled(&self, section: &str) -> bool {
        if section == "film" {
            return self.film.as_ref().is_none_or(|f| !f.bypass);
        }
        self.settings.as_ref().is_none_or(|s| s.section_enabled(section))
    }

    pub fn toggle_section_enabled(&mut self, section: &str, cx: &mut Context<Develop>) {
        if section == "film" {
            let Some(mut film) = self.film.clone() else { return };
            film.bypass = !film.bypass;
            let Some(settings) = self.settings.clone() else { return };
            let label = if film.bypass { "Disable Film" } else { "Enable Film" };
            self.commit(settings, label, "film.bypass", Some(film), cx);
            return;
        }
        let on = !self.section_enabled(section);
        let label = format!("{} {}", if on { "Enable" } else { "Disable" }, section);
        self.command("develop.sectionEnabled", json!({"section": section, "enabled": on}), &label, &format!("section.{section}"), cx);
    }

    pub fn reset_section(&mut self, section: &str, cx: &mut Context<Develop>) {
        if section == "film" {
            let Some(settings) = self.settings.clone() else { return };
            if self.film.is_some() {
                self.commit(settings, "Reset Film", "film.reset", None, cx);
            }
            return;
        }
        let (Some(before), Some(current)) = (self.before.as_ref(), self.settings.as_ref()) else { return };
        let before_val = before.to_value();
        let keys: &[&str] = match section {
            "light" => &["light"],
            "curve" => &["tone_curve"],
            "color" => &["white_balance", "color"],
            "mixer" => &["mixer", "bw_mix", "point_colors"],
            "grading" => &["grading"],
            "detail" => &["detail", "enhance"],
            "effects" => &["effects", "vignette", "grain"],
            "optics" => &["optics"],
            "geometry" => &["geometry"],
            "calibration" => &["calibration"],
            _ => return,
        };
        let mut partial = serde_json::Map::new();
        for &k in keys {
            if let Some(v) = before_val.get(k) {
                partial.insert(k.to_string(), v.clone());
            }
        }
        if partial.is_empty() {
            return;
        }
        let next = Settings::from(core::apply_profile_to(current, &Value::Object(partial), 1.0));
        if &next != current {
            self.commands_dirty = true;
            let film = self.film.clone();
            self.commit(next, &format!("Reset {section}"), &format!("reset.{section}"), film, cx);
        }
    }

    pub fn run_async_command(
        &mut self,
        command: &'static str,
        params: Value,
        label: &'static str,
        key: &'static str,
        on_done: impl FnOnce(Result<Value, String>, &mut Context<Develop>) + 'static,
        cx: &mut Context<Develop>,
    ) {
        let (Some(facts), Some(settings)) = (self.parsed_facts.clone(), self.settings.clone()) else {
            on_done(Err("no photo open".into()), cx);
            return;
        };
        let path = self.path.clone();
        let photo_gen = self.photo_gen;
        let revision = self.revision;
        cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_spawn(async move {
                    crate::perf::interactive(|| {
                        let mut cmds = Commands::new();
                        cmds.open_settings(&facts, (*settings).clone())?;
                        if let Some(p) = path {
                            cmds.attach(p);
                        }
                        let (result, next) = cmds.run_settings(command, &params)?;
                        Ok::<(Value, Settings), String>((result, Settings::from(next)))
                    })
                })
                .await;
            let _ = this.update(cx, |develop, cx| {
                if develop.photo_gen != photo_gen || develop.revision != revision {
                    return;
                }
                match outcome {
                    Ok((result, next)) => {
                        if develop.settings.as_ref() != Some(&next) {
                            develop.commands_dirty = true;
                            let film = develop.film.clone();
                            develop.commit(next, label, key, film, cx);
                        }
                        on_done(Ok(result), cx);
                    }
                    Err(e) => on_done(Err(e), cx),
                }
            });
        })
        .detach();
    }

    pub fn rgb_at(&self, uv: Option<(f64, f64)>, cx: &App) -> Option<[u8; 3]> {
        uv.and_then(|(u, v)| {
            if !(0.0..1.0).contains(&u) || !(0.0..1.0).contains(&v) {
                return None;
            }
            if let Some(fit) = &self.fit
                && !fit.rgba.is_empty()
                && fit.width > 0
                && fit.height > 0
            {
                let x = ((u * f64::from(fit.width)) as usize).min(fit.width as usize - 1);
                let y = ((v * f64::from(fit.height)) as usize).min(fit.height as usize - 1);
                let i = (y * fit.width as usize + x) * 4;
                if let Some(px) = fit.rgba.get(i..i + 3) {
                    return Some([px[0], px[1], px[2]]);
                }
            }
            if let Some(id) = &self.photo_id
                && let Some(pic) = self.library.read(cx).picture(id)
                && let Some(bytes) = pic.image.as_bytes(0)
            {
                let size = pic.image.size(0);
                let (w, h) = (size.width.0 as usize, size.height.0 as usize);
                if w > 0 && h > 0 {
                    let x = ((u * w as f64) as usize).min(w - 1);
                    let y = ((v * h as f64) as usize).min(h - 1);
                    let i = (y * w + x) * 4;
                    if let Some(px) = bytes.get(i..i + 3) {
                        // why: RenderImage stores BGRA bytes on macOS
                        return Some([px[2], px[1], px[0]]);
                    }
                }
            }
            None
        })
    }

    /// What an off-screen render of the open photo needs: its engine, decoded sources and settings. `before` takes
    /// the photo as it was opened, without film.
    pub fn render_job(&self, before: bool, preferred: Level) -> Option<RenderJob> {
        let id = self.photo_id.clone()?;
        let settings = if before { self.before.clone()? } else { self.settings.clone()? };
        let film = if before { None } else { render_film(self.film.as_ref()) };
        let levels = match preferred {
            Level::Preview => [Level::Preview, Level::Full],
            Level::Full => [Level::Full, Level::Preview],
        };
        let level = levels.into_iter().find(|&level| self.ready.contains(&source_key(&id, level)))?;
        Some(RenderJob {
            engine: self.engine.engine(),
            key: source_key(&id, level),
            preview_key: source_key(&id, Level::Preview),
            settings,
            film,
            facts: self.facts.clone()?,
            path: self.path.clone(),
            before: self.before.clone(),
        })
    }

    /// The engine and key holding `id`'s decode at `max_edge` (0: full size), when it is the open photo and that
    /// decode is ready.
    pub fn decode_at(&self, id: &str, max_edge: usize) -> Option<(Arc<Mutex<Engine>>, String)> {
        let level = [Level::Preview, Level::Full].into_iter().find(|l| l.max_edge() == max_edge)?;
        let key = source_key(self.photo_id.as_deref().filter(|open| *open == id)?, level);
        self.ready.contains(&key).then(|| (self.engine.engine(), key))
    }

    /// Whether the full-resolution source is decoded, or the photo is small enough that the preview is full size.
    pub fn full_ready(&self) -> bool {
        let Some(id) = &self.photo_id else { return false };
        let long = self.facts.as_ref().map_or(0.0, |f| f["width"].as_f64().unwrap_or(0.0).max(f["height"].as_f64().unwrap_or(0.0)));
        self.ready.contains(&source_key(id, Level::Full)) || (long <= plans::PREVIEW_EDGE && self.ready.contains(&source_key(id, Level::Preview)))
    }

    /// The plan behind the frame on screen (the fit frame, or the zoomed window's).
    pub fn shown_plan(&self, detail: bool) -> Option<&Plan> {
        self.shown.get(&detail)
    }

    pub(crate) fn committed_fit(&self) -> Option<(&str, &DisplayFrame)> {
        if self.tool != Tool::Edit || self.compare != Compare::After || self.film_preview.is_some() || self.drafting() || self.scene_analysis_pending() {
            return None;
        }
        let wanted = fit_plan(&self.inputs()?, self.viewport);
        if !same_plan(self.shown_plan(false), &wanted) {
            return None;
        }
        Some((self.photo_id.as_deref()?, self.fit.as_deref()?))
    }

    pub fn ml_maps(&self, id: &str) -> (Option<Arc<DepthMap>>, Option<Arc<SceneSemantics>>) {
        (self.depth_maps.get(id).cloned(), self.sem_maps.get(id).cloned())
    }

    pub fn control_values(&self) -> HashMap<String, f64> {
        self.control_values_arc().as_ref().clone()
    }

    pub fn control_values_arc(&self) -> Arc<HashMap<String, f64>> {
        if let Ok(mut cache) = self.controls_cache.lock() {
            if cache.0 == self.revision
                && let Some(map) = cache.1.as_ref()
            {
                return map.clone();
            }
            let values: HashMap<String, f64> = self
                .settings
                .as_ref()
                .map(|s| core::values_of(s).into_iter().map(|(k, v)| (k.to_string(), v)).collect())
                .unwrap_or_default();
            let map = Arc::new(values);
            *cache = (self.revision, Some(map.clone()));
            return map;
        }
        Arc::new(self.settings.as_ref().map(|s| core::values_of(s).into_iter().map(|(k, v)| (k.to_string(), v)).collect()).unwrap_or_default())
    }

    // why: re-applying the same profile at the same step starts again from
    // the settings it first saw, so the amount replaces the earlier application instead of stacking
    /// Applies a profile's look at `amount`; `film` is none when the profile leaves film alone, and holds no film when
    /// it carries film off.
    pub fn apply_profile(&mut self, profile_id: &str, partial: &Value, amount: f64, label: &str, film: Option<Option<FilmSettings>>, cx: &mut Context<Develop>) {
        let Some(settings) = self.settings.clone() else { return };
        let (before, before_film) = match &self.applied {
            Some(a) if a.profile_id == profile_id && a.step == self.cursor && a.photo_id == self.photo_id => (a.before.clone(), a.before_film.clone()),
            _ => (settings, self.film.clone()),
        };
        let next = Settings::from(core::apply_profile_to(&before, partial, amount));
        let applied = film.map_or_else(|| before_film.clone(), |film| crate::film::blend(before_film.as_ref(), film.as_ref(), amount));
        self.commit(next, label, &format!("profile:{profile_id}"), applied, cx);
        self.applied = Some(Applied { profile_id: profile_id.to_string(), before, before_film, step: self.cursor, photo_id: self.photo_id.clone() });
    }
}

/// A profile applied at the current step: the settings and film it started from, so applying it again at another
/// amount starts from them rather than stacking.
pub struct Applied {
    pub profile_id: String,
    pub before: Settings,
    pub before_film: Option<FilmSettings>,
    pub step: usize,
    pub photo_id: Option<String>,
}

/// A source to decode: the photo's file at a level, on the interactive pool when the photo on screen waits for it.
#[derive(Clone)]
struct Decode {
    key: String,
    facts: String,
    path: std::path::PathBuf,
    level: Level,
    urgent: bool,
}

enum EarlyDecode {
    Empty,
    Running(crate::cache::Key),
    Ready(crate::cache::Key, Box<core::Decoded>),
}

struct EarlySlot {
    state: Mutex<EarlyDecode>,
    done: std::sync::Condvar,
    discard: AtomicBool,
}

fn early_slot() -> &'static EarlySlot {
    static SLOT: std::sync::OnceLock<EarlySlot> = std::sync::OnceLock::new();
    SLOT.get_or_init(|| EarlySlot { state: Mutex::new(EarlyDecode::Empty), done: std::sync::Condvar::new(), discard: AtomicBool::new(false) })
}

pub fn predecode_last_session() {
    if !crate::preferences::config().reopen_last_folder {
        return;
    }
    let slot = early_slot();
    let _ = std::thread::Builder::new().name("filmlab-predecode".into()).spawn(move || {
        let Some(home) = std::env::var_os("HOME") else { return };
        let state_path = std::path::PathBuf::from(home).join("Library/Application Support/Filmlab/state.json");
        let Ok(text) = std::fs::read_to_string(state_path) else { return };
        let Ok(val) = serde_json::from_str::<Value>(&text) else { return };
        let (Some(folder), Some(photo)) = (val["folder"].as_str(), val["photo"].as_str()) else { return };
        let path = std::path::PathBuf::from(folder).join(photo);
        let Some(key) = crate::cache::key(&path) else { return };
        let Some(probe_json) = crate::cache::probe(&key) else { return };
        let Ok(probed) = serde_json::from_str::<Value>(&probe_json) else { return };
        let facts = probed["facts"].to_string();
        if facts == "null" || slot.discard.load(Ordering::Relaxed) {
            return;
        }
        {
            let Ok(mut s) = slot.state.lock() else { return };
            if !matches!(*s, EarlyDecode::Empty) || slot.discard.load(Ordering::Relaxed) {
                return;
            }
            *s = EarlyDecode::Running(key);
        }
        let decoded = crate::perf::decode(|| {
            let bytes = std::fs::read(&path).ok()?;
            core::decode_vec(&facts, bytes, Level::Preview.max_edge()).ok()
        });
        crate::perf::collect_current_thread();
        if let Ok(mut s) = slot.state.lock() {
            *s = if slot.discard.load(Ordering::Relaxed) {
                EarlyDecode::Empty
            } else {
                match decoded {
                    Some(d) => EarlyDecode::Ready(key, Box::new(d)),
                    None => EarlyDecode::Empty,
                }
            };
        }
        slot.done.notify_all();
    });
}

fn take_early_decode(path: &std::path::Path) -> Option<core::Decoded> {
    let key = crate::cache::key(path)?;
    let slot = early_slot();
    let mut s = slot.state.lock().ok()?;
    while matches!(&*s, EarlyDecode::Running(k) if *k == key) {
        s = slot.done.wait(s).ok()?;
    }
    match std::mem::replace(&mut *s, EarlyDecode::Empty) {
        EarlyDecode::Ready(k, d) if k == key => Some(*d),
        other => {
            slot.discard.store(true, Ordering::Relaxed);
            if matches!(other, EarlyDecode::Running(_)) {
                *s = other;
            }
            None
        }
    }
}

fn insert(engines: &[Shared], key: &str, decoded: core::Decoded, urgent: bool) -> Result<(), String> {
    insert_with_original(engines, key, decoded, None, urgent)
}

fn insert_with_original(
    engines: &[Shared],
    key: &str,
    decoded: core::Decoded,
    original: Option<core::OriginalMetadata>,
    urgent: bool,
) -> Result<(), String> {
    let (main, others) = engines.split_first().ok_or("no engine to decode into")?;
    for other in others {
        let (key, decoded) = (key.to_string(), decoded.clone());
        other.later(move |engine| engine.insert(&key, decoded));
    }
    if urgent {
        main.with(|engine| {
            engine.insert(key, decoded);
            if let Some(original) = original {
                engine.insert_original(key, original);
            }
        })
    } else {
        let key = key.to_string();
        main.later(move |engine| {
            engine.insert(&key, decoded);
            if let Some(original) = original {
                engine.insert_original(&key, original);
            }
        });
        Ok(())
    }
}
