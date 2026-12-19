use std::collections::VecDeque;
use std::hash::{Hash, Hasher};
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use filmlab_engine::core::{Decoded, DevelopSettings, Engine};
use filmlab_engine::darkroom::{SceneSemantics, SemanticKind, SemanticPlane, TIER_SAM3};
use lightcraft_develop::SegMask;
use lightcraft_segment::remote::{CANCELLED, Cached, Canceller, Client, Failure, Operation, Request, Response};
use lightcraft_segment::{INPUT, MASK_SIDE, best_device, is_model_dir, mask};
use serde_json::json;

use crate::cache::{self, Sam3Cached};
use crate::masks::segment;
use crate::ml::frame::{self, Crop, MlFrame};
use crate::ml::{face_parse, matting};
use crate::model_queue::Priority;

const WORKER_ENV: &str = "FILMLAB_SAM3_WORKER";
const ADDR_ENV: &str = "FILMLAB_SAM3_ADDR";
const MODEL_DIR_ENV: &str = "FILMLAB_SAM3_MODEL_DIR";
const AVAILABLE_TTL: Duration = Duration::from_secs(15);
const L1_CAPACITY: usize = 64;
const MATTE_DETAIL_SIDE: usize = 512;
const RECYCLE_ENV: &str = "FILMLAB_SAM3_RECYCLE_ENCODES";
const RECYCLE_ENCODES: usize = 200;
const WORKER_IDLE: Duration = Duration::from_secs(60);
const WARM_WORKER_IDLE: Duration = Duration::from_secs(600);
const IDLE_MARGIN: Duration = Duration::from_secs(5);
const EXIT_WAIT: Duration = Duration::from_secs(2);
const HANG_UP_WAIT: Duration = Duration::from_secs(1);
const EMBED_CACHE_ENV: &str = "FILMLAB_SAM3_EMBED_CACHE_DIR";
const MIN_DETAIL_BOUNDARY: usize = 24;
const BOUNDARY_LOGIT: f32 = 2.2;
const MATTE_COVERAGE: f64 = 0.15;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum JobOwner {
    UiAuto(u64),
    UiPrepare(u64),
    UiDetail(u64),
    UiInteractive(u64),
    Mcp,
}

impl JobOwner {
    fn ui_gen(self) -> Option<u64> {
        match self {
            JobOwner::UiAuto(g) | JobOwner::UiPrepare(g) | JobOwner::UiDetail(g) | JobOwner::UiInteractive(g) => Some(g),
            JobOwner::Mcp => None,
        }
    }
}

/// How worn a worker is: the photos it has encoded, whose buffers candle's Metal pool keeps, and when it last answered,
/// since it exits on its own after `worker_idle()` without a request.
struct Wear {
    encodes: usize,
    used: Instant,
}

#[derive(Debug, PartialEq, Eq)]
enum Retire {
    Recycle,
    Idle,
}

impl Wear {
    fn new() -> Wear {
        Wear { encodes: 0, used: Instant::now() }
    }

    fn due(&self, new_photo: bool, limit: usize) -> Option<Retire> {
        if self.used.elapsed() + IDLE_MARGIN >= worker_idle() {
            Some(Retire::Idle)
        } else if new_photo && self.encodes >= limit {
            Some(Retire::Recycle)
        } else {
            None
        }
    }
}

fn worker_idle() -> Duration {
    if crate::model_queue::roomy_for_warm_models() { WARM_WORKER_IDLE } else { WORKER_IDLE }
}

fn recycle_limit() -> usize {
    std::env::var(RECYCLE_ENV).ok().and_then(|v| v.trim().parse().ok()).filter(|n| *n > 0).unwrap_or(RECYCLE_ENCODES)
}

/// A worker that left by itself after its idle time exits cleanly; one that was killed or crashed does not.
fn left_idle(failure: &Failure, exit: Option<ExitStatus>, aborted: bool) -> bool {
    matches!(failure, Failure::Closed(_)) && !aborted && exit.is_some_and(|status| status.success())
}

fn wait_exit(child: &mut Child, wait: Duration) -> Option<ExitStatus> {
    let deadline = Instant::now() + wait;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
            _ => return None,
        }
    }
}

struct WorkerSession {
    child: Child,
    client: Client,
    photo: Option<u64>,
    wear: Wear,
}

impl WorkerSession {
    fn shutdown(&mut self) {
        let pid = self.child.id();
        if let Ok(mut active) = ACTIVE_CHILD.lock() {
            if active.pid == pid {
                active.pid = 0;
                active.inflight = None;
            }
            active.last_encoded_key = None;
        }
        let hung_up = self.client.canceller().is_ok_and(|c| c.hang_up().is_ok());
        if !hung_up || wait_exit(&mut self.child, HANG_UP_WAIT).is_none() {
            let _ = self.child.kill();
        }
        let _ = self.child.wait();
    }
}

struct ActiveChild {
    pid: u32,
    inflight: Option<(Priority, JobOwner, String)>,
    canceller: Option<Canceller>,
    active_leases: usize,
    last_encoded_key: Option<String>,
}

impl ActiveChild {
    fn stop_inflight(&mut self) -> Option<u32> {
        self.inflight = None;
        if self.canceller.take().is_some_and(|c| c.cancel().is_ok()) {
            return None;
        }
        self.last_encoded_key = None;
        Some(std::mem::replace(&mut self.pid, 0)).filter(|&pid| pid != 0)
    }

    fn request_was_stopped(&self) -> bool {
        self.canceller.is_none()
    }
}

fn interrupt(mut active: MutexGuard<'_, ActiveChild>) {
    let unresponsive = active.stop_inflight();
    drop(active);
    if let Some(pid) = unresponsive {
        kill_pid(pid);
    }
}

static WORKER: Mutex<Option<WorkerSession>> = Mutex::new(None);
static ACTIVE_CHILD: Mutex<ActiveChild> = Mutex::new(ActiveChild {
    pid: 0,
    inflight: None,
    canceller: None,
    active_leases: 0,
    last_encoded_key: None,
});
static AVAILABLE_CACHE: Mutex<Option<(Instant, bool)>> = Mutex::new(None);
static AUTO_REFINE: OnceLock<AtomicBool> = OnceLock::new();

#[derive(Clone)]
struct L1Entry {
    key: (u64, u64, String),
    epoch: u64,
    value: Sam3Cached,
}

static L1_CACHE: OnceLock<Mutex<VecDeque<L1Entry>>> = OnceLock::new();

fn l1_cache() -> &'static Mutex<VecDeque<L1Entry>> {
    L1_CACHE.get_or_init(|| Mutex::new(VecDeque::with_capacity(L1_CAPACITY)))
}

fn cache_get(file_key: Option<cache::Key>, look_hash: u64, prompt: &str) -> Option<Sam3Cached> {
    let key = file_key?;
    let ep = cache::epoch();
    let k = (key.raw(), look_hash, prompt.to_string());
    if let Ok(mut l1) = l1_cache().lock() {
        l1.retain(|e| e.epoch == ep);
        if let Some(pos) = l1.iter().position(|e| e.key == k)
            && let Some(entry) = l1.remove(pos)
        {
            let val = entry.value.clone();
            l1.push_front(entry);
            return Some(val);
        }
    }
    let disk = cache::sam3_mask(&key, look_hash, prompt)?;
    if cache::epoch() == ep
        && let Ok(mut l1) = l1_cache().lock()
    {
        if l1.len() >= L1_CAPACITY {
            l1.pop_back();
        }
        l1.push_front(L1Entry { key: k, epoch: ep, value: disk.clone() });
    }
    Some(disk)
}

pub fn cache_put(file_key: Option<cache::Key>, look_hash: u64, prompt: &str, value: Sam3Cached, start_epoch: u64) {
    let Some(key) = file_key else { return };
    if cache::epoch() != start_epoch {
        return;
    }
    let k = (key.raw(), look_hash, prompt.to_string());
    if let Ok(mut l1) = l1_cache().lock() {
        l1.retain(|e| e.epoch == start_epoch && e.key != k);
        if l1.len() >= L1_CAPACITY {
            l1.pop_back();
        }
        l1.push_front(L1Entry { key: k, epoch: start_epoch, value: value.clone() });
    }
    cache::store_sam3_mask(&key, look_hash, prompt, &value, start_epoch);
}

fn auto_pref_path() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(PathBuf::from(home).join("Library/Application Support/Filmlab/sam3_auto.txt"))
}

fn auto_flag() -> &'static AtomicBool {
    AUTO_REFINE.get_or_init(|| {
        let initial = auto_pref_path()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .is_none_or(|s| s.trim() != "0");
        AtomicBool::new(initial)
    })
}

pub fn auto_refine_enabled() -> bool {
    synthetic_mode() || auto_flag().load(Ordering::Relaxed)
}

pub fn set_auto_refine_enabled(on: bool) {
    auto_flag().store(on, Ordering::Relaxed);
    if let Some(path) = auto_pref_path() {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        crate::files::write_atomic_soon(path, if on { b"1".to_vec() } else { b"0".to_vec() });
    }
}

fn synthetic_mode() -> bool {
    std::env::var("FILMLAB_SAM3").is_ok_and(|v| v == "synthetic")
}

pub fn default_install_dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(PathBuf::from(home).join("Library/Application Support/Filmlab/Models/sam3"))
}

pub fn model_dir() -> Option<PathBuf> {
    for env in ["FILMLAB_SAM3_DIR", "LIGHTCRAFT_SAM3_DIR"] {
        if let Some(p) = std::env::var_os(env).filter(|v| !v.is_empty()) {
            let dir = PathBuf::from(p);
            if is_model_dir(&dir) {
                return Some(dir);
            }
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        let base = PathBuf::from(home).join("Library/Application Support");
        for rel in ["Filmlab/Models/sam3", "LightCraft/models/sam3"] {
            let dir = base.join(rel);
            if is_model_dir(&dir) {
                return Some(dir);
            }
        }
    }
    None
}

pub fn installed() -> bool {
    model_dir().is_some()
}

pub fn available() -> bool {
    if synthetic_mode() {
        return true;
    }
    if let Ok(cache) = AVAILABLE_CACHE.lock()
        && let Some((at, ok)) = *cache
        && at.elapsed() < AVAILABLE_TTL
    {
        return ok;
    }
    let ok = installed();
    if let Ok(mut cache) = AVAILABLE_CACHE.lock() {
        *cache = Some((Instant::now(), ok));
    }
    ok
}

pub fn is_encoded_for(key: &str) -> bool {
    ACTIVE_CHILD
        .lock()
        .is_ok_and(|a| a.pid != 0 && a.last_encoded_key.as_deref() == Some(key))
}

fn kill_pid(pid: u32) {
    if pid != 0 {
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGKILL);
        }
    }
}

pub fn abort_inflight() {
    let active = ACTIVE_CHILD.lock().unwrap_or_else(|e| e.into_inner());
    if active.inflight.is_some() {
        interrupt(active);
    }
}

pub fn abort_auto() {
    let active = ACTIVE_CHILD.lock().unwrap_or_else(|e| e.into_inner());
    let is_auto = active.inflight.as_ref().is_some_and(|(p, _, _)| *p == Priority::AutoSam3);
    if is_auto {
        interrupt(active);
    }
}

pub fn preempt_for_interactive(target_key: Option<&str>) {
    let active = ACTIVE_CHILD.lock().unwrap_or_else(|e| e.into_inner());
    let should_preempt = match &active.inflight {
        Some((Priority::AutoSam3 | Priority::DetailSam3, owner, _)) => *owner != JobOwner::Mcp,
        Some((Priority::PrepareSam3, owner, key)) => *owner != JobOwner::Mcp && target_key.is_none_or(|t| t != key.as_str()),
        _ => false,
    };
    if should_preempt {
        interrupt(active);
    }
}

pub fn abort_ui_for_stale_gen(current_gen: u64) {
    let active = ACTIVE_CHILD.lock().unwrap_or_else(|e| e.into_inner());
    let stale = active
        .inflight
        .as_ref()
        .is_some_and(|(_, owner, _)| owner.ui_gen().is_some_and(|g| g != current_gen));
    if stale {
        interrupt(active);
    }
}

pub fn shutdown_worker() {
    if let Ok(mut slot) = WORKER.lock()
        && let Some(mut session) = slot.take()
    {
        session.shutdown();
    }
}

pub fn shutdown_worker_if_idle() {
    let idle = ACTIVE_CHILD.lock().is_ok_and(|a| a.active_leases == 0);
    if !idle {
        return;
    }
    if let Ok(mut slot) = WORKER.try_lock()
        && ACTIVE_CHILD.lock().is_ok_and(|a| a.active_leases == 0)
        && let Some(mut session) = slot.take()
    {
        session.shutdown();
    }
}

pub fn worker_running() -> bool {
    ACTIVE_CHILD.lock().is_ok_and(|a| a.pid != 0)
}

pub fn shutdown_worker_soon() {
    let _ = thread::Builder::new().name("filmlab-sam3-stop".into()).spawn(shutdown_worker_if_idle);
}

pub fn run_worker() -> i32 {
    let Some(addr_str) = std::env::var(ADDR_ENV).ok() else {
        eprintln!("sam3 worker: missing {ADDR_ENV}");
        return 1;
    };
    let Ok(addr) = addr_str.parse::<SocketAddr>() else {
        eprintln!("sam3 worker: invalid address {addr_str}");
        return 1;
    };
    let Some(dir) = std::env::var_os(MODEL_DIR_ENV).map(PathBuf::from).or_else(model_dir) else {
        eprintln!("sam3 worker: model files missing");
        return 1;
    };
    match lightcraft_segment::remote::serve(addr, &dir, best_device(), worker_idle()) {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("sam3 worker: {err}");
            1
        }
    }
}

fn free_loopback_addr() -> Result<SocketAddr, String> {
    let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
    listener.local_addr().map_err(|e| e.to_string())
}

fn ensure_worker(slot: &mut Option<WorkerSession>) -> Result<&mut WorkerSession, String> {
    let alive = slot.as_mut().is_some_and(|session| matches!(session.child.try_wait(), Ok(None)));
    if alive {
        return slot.as_mut().ok_or_else(|| "SAM 3 worker missing".into());
    }
    if let Some(mut dead) = slot.take() {
        dead.shutdown();
    }
    let dir = model_dir().ok_or_else(|| "SAM 3 model is not installed".to_string())?;
    let addr = free_loopback_addr()?;
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut command = Command::new(exe);
    command.env(WORKER_ENV, "1").env(ADDR_ENV, addr.to_string()).env(MODEL_DIR_ENV, &dir);
    if let Some(embed_dir) = cache::sam3_embed_dir() {
        command.env(EMBED_CACHE_ENV, embed_dir);
    }
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|e| format!("failed to launch SAM 3 worker: {e}"))?;
    let deadline = Instant::now() + Duration::from_secs(10);
    let addr_str = addr.to_string();
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            return Err(format!("SAM 3 worker exited early with {status}"));
        }
        if let Ok(client) = Client::connect(&addr_str) {
            if let Ok(mut active) = ACTIVE_CHILD.lock() {
                active.pid = child.id();
                active.last_encoded_key = None;
            }
            *slot = Some(WorkerSession { child, client, photo: None, wear: Wear::new() });
            return slot.as_mut().ok_or_else(|| "SAM 3 worker missing".into());
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err("timed out waiting for SAM 3 worker".into());
        }
        thread::sleep(Duration::from_millis(40));
    }
}

pub fn sam3_render_settings(defaults: &DevelopSettings, current: Option<&DevelopSettings>) -> (DevelopSettings, u64) {
    let mut settings = defaults.clone();
    let mut ev_bucket = 0i32;
    if let Some(cur) = current {
        settings.orientation = cur.orientation;
        let delta = cur.light.exposure - defaults.light.exposure;
        if delta.abs() >= 1.0 {
            ev_bucket = delta.round() as i32;
            settings.light.exposure = defaults.light.exposure + f64::from(ev_bucket);
        }
    }
    let mut h = std::collections::hash_map::DefaultHasher::new();
    frame::DECODE_EDGE.hash(&mut h);
    std::mem::discriminant(&settings.orientation).hash(&mut h);
    ev_bucket.hash(&mut h);
    (settings, h.finish())
}

pub fn encoded_key(path: &Path, look_hash: u64) -> String {
    let f = cache::key(path).map_or(0, cache::Key::raw);
    format!("{f:016x}:{look_hash:016x}")
}

fn worker_photo(encoded_key: &str) -> Option<u64> {
    let (file, look) = encoded_key.split_once(':')?;
    let file = u64::from_str_radix(file, 16).ok().filter(|f| *f != 0)?;
    let look = u64::from_str_radix(look, 16).ok()?;
    Some(cache::hash(&[&file.to_le_bytes(), &look.to_le_bytes()]))
}

fn render_rgb_input(path: &Path, facts: &str, settings: &DevelopSettings, decoded: Option<Decoded>) -> Result<(Vec<u8>, usize, usize), String> {
    Ok(frame::frame(path, facts, settings, decoded)?.rgb_within(INPUT))
}

fn request_frame(req: &SegmentRequest<'_>) -> Result<Arc<MlFrame>, String> {
    frame::frame(req.path, req.facts, req.settings, req.decoded.clone())
}

fn boundary_cells_in(coarse: &[f32], rect: [f64; 4]) -> usize {
    let side = MASK_SIDE;
    if coarse.len() < side * side {
        return 0;
    }
    let cell = |v: f64| ((v * side as f64) as usize).min(side);
    let (x0, y0) = (cell(rect[0]), cell(rect[1]));
    let (x1, y1) = (cell(rect[2]).max(x0 + 1).min(side), cell(rect[3]).max(y0 + 1).min(side));
    let mut count = 0;
    for y in y0..y1 {
        for x in x0..x1 {
            let l = coarse[y * side + x];
            let inside = l > 0.0;
            let crossing = l.abs() < BOUNDARY_LOGIT
                || (x + 1 < x1 && (coarse[y * side + x + 1] > 0.0) != inside)
                || (y + 1 < y1 && (coarse[(y + 1) * side + x] > 0.0) != inside);
            if crossing {
                count += 1;
            }
        }
    }
    count
}

fn detail_has_boundary(coarse: &[f32], rect: [f64; 4]) -> bool {
    boundary_cells_in(coarse, rect) >= MIN_DETAIL_BOUNDARY
}

fn covers_much_of_frame(coarse: &[f32]) -> bool {
    let side = MASK_SIDE;
    let mut bounds: Option<[usize; 4]> = None;
    for (i, _) in coarse.iter().take(side * side).enumerate().filter(|(_, l)| **l > 0.0) {
        let (x, y) = (i % side, i / side);
        let b = bounds.get_or_insert([x, y, x, y]);
        *b = [b[0].min(x), b[1].min(y), b[2].max(x), b[3].max(y)];
    }
    bounds.is_some_and(|[x0, y0, x1, y1]| ((x1 - x0 + 1) * (y1 - y0 + 1)) as f64 >= MATTE_COVERAGE * (side * side) as f64)
}

fn detail_matte_band(text: Option<&str>, coarse: &[f32]) -> Option<matting::TrimapBand> {
    if !matting::available() {
        return None;
    }
    text.and_then(segment::matte_band_for_prompt).or_else(|| covers_much_of_frame(coarse).then_some(matting::TrimapBand::Tight))
}

pub enum RgbSource<'a> {
    Render,
    Frame { rgba: &'a [u8], w: usize, h: usize },
}

fn shrink_rgba(rgba: &[u8], w: usize, h: usize, max_side: usize) -> Result<(Vec<u8>, usize, usize), String> {
    if w == 0 || h == 0 || rgba.len() < w * h * 4 {
        return Err(format!("expected {w}x{h} RGBA, got {} bytes", rgba.len()));
    }
    let scale = (max_side as f64 / w.max(h) as f64).min(1.0);
    let dw = ((w as f64 * scale).round() as usize).max(1);
    let dh = ((h as f64 * scale).round() as usize).max(1);
    let span = |i: usize, src: usize, dst: usize| (i * src / dst, ((i + 1) * src / dst).max(i * src / dst + 1).min(src));
    let mut out = Vec::with_capacity(dw * dh * 3);
    for y in 0..dh {
        let (y0, y1) = span(y, h, dh);
        for x in 0..dw {
            let (x0, x1) = span(x, w, dw);
            let mut sum = [0u32; 3];
            for sy in y0..y1 {
                for px in rgba[(sy * w + x0) * 4..(sy * w + x1) * 4].as_chunks::<4>().0 {
                    for (s, &c) in sum.iter_mut().zip(px) {
                        *s += u32::from(c);
                    }
                }
            }
            let n = ((y1 - y0) * (x1 - x0)) as u32;
            out.extend(sum.map(|s| ((s + n / 2) / n) as u8));
        }
    }
    Ok((out, dw, dh))
}

fn source_rgb(req: &SegmentRequest<'_>, source: &RgbSource<'_>) -> Result<(Vec<u8>, usize, usize), String> {
    match *source {
        RgbSource::Render => render_rgb_input(req.path, req.facts, req.settings, req.decoded.clone()),
        RgbSource::Frame { rgba, w, h } => shrink_rgba(rgba, w, h, INPUT),
    }
}

fn detail_crop(req: &SegmentRequest<'_>, rect: [f64; 4]) -> Result<Crop, String> {
    let shared = request_frame(req)?;
    match req.decoded.clone() {
        Some(decoded) if shared.pixels_across(rect) < INPUT as f64 => render_window(req.facts, req.settings, decoded, rect),
        _ => Ok(shared.crop(rect, INPUT)),
    }
}

fn render_window(facts: &str, settings: &DevelopSettings, decoded: Decoded, rect: [f64; 4]) -> Result<Crop, String> {
    let fval: serde_json::Value = serde_json::from_str(facts).unwrap_or_default();
    let raw_w = fval["width"].as_f64().unwrap_or(2048.0).max(1.0);
    let raw_h = fval["height"].as_f64().unwrap_or(2048.0).max(1.0);
    let swapped = settings.orientation.to_exif() >= 5;
    let (src_w, src_h) = if swapped { (raw_h, raw_w) } else { (raw_w, raw_h) };
    let rw = (rect[2] - rect[0]).clamp(0.05, 1.0);
    let rh = (rect[3] - rect[1]).clamp(0.05, 1.0);
    let scale = (INPUT as f64 / (rw * src_w)).min(INPUT as f64 / (rh * src_h)).min(1.0);
    let fw = (src_w * scale).round().max(64.0) as usize;
    let fh = (src_h * scale).round().max(64.0) as usize;
    let x0 = ((rect[0] * fw as f64).floor().max(0.0) as usize).min(fw.saturating_sub(1));
    let y0 = ((rect[1] * fh as f64).floor().max(0.0) as usize).min(fh.saturating_sub(1));
    let x1 = ((rect[2] * fw as f64).ceil() as usize).clamp(x0 + 1, fw);
    let y1 = ((rect[3] * fh as f64).ceil() as usize).clamp(y0 + 1, fh);
    let ww = (x1 - x0).min(INPUT);
    let wh = (y1 - y0).min(INPUT);
    let actual_rect = [
        x0 as f64 / fw as f64,
        y0 as f64 / fh as f64,
        (x0 + ww) as f64 / fw as f64,
        (y0 + wh) as f64 / fh as f64,
    ];
    let mut engine = Engine::new();
    engine.insert("sam", decoded);
    let view = json!({"maxW": fw, "maxH": fh, "applyCrop": false, "window": [x0, y0, ww, wh]}).to_string();
    let frame = engine.render_develop("sam", settings, &view)?;
    let (w, h) = (frame.width as usize, frame.height as usize);
    let mut rgb = Vec::with_capacity(w * h * 3);
    for px in frame.rgba.as_chunks::<4>().0 {
        rgb.push(px[0]);
        rgb.push(px[1]);
        rgb.push(px[2]);
    }
    Ok(Crop { rgb, width: w, height: h, rect: actual_rect })
}

struct LeaseGuard;

impl LeaseGuard {
    fn acquire() -> Self {
        let mut active = ACTIVE_CHILD.lock().unwrap_or_else(|e| e.into_inner());
        active.active_leases += 1;
        LeaseGuard
    }
}

impl Drop for LeaseGuard {
    fn drop(&mut self) {
        let mut active = ACTIVE_CHILD.lock().unwrap_or_else(|e| e.into_inner());
        active.active_leases = active.active_leases.saturating_sub(1);
    }
}

struct InflightGuard;

impl Drop for InflightGuard {
    fn drop(&mut self) {
        let mut active = ACTIVE_CHILD.lock().unwrap_or_else(|e| e.into_inner());
        active.inflight = None;
        active.canceller = None;
    }
}

fn send_operation_response(
    photo_key: &str,
    priority: Priority,
    owner: JobOwner,
    temporary: bool,
    cancel: Option<&AtomicBool>,
    rgb_provider: impl FnOnce() -> Result<(Vec<u8>, usize, usize), String>,
    operation: Operation,
) -> Result<Response, String> {
    let _lease = LeaseGuard::acquire();
    let target_key = (!temporary).then_some(photo_key);
    let _gpu = crate::model_queue::lock_for_sam3(priority, cancel, target_key).ok_or_else(|| CANCELLED.to_string())?;
    if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
        return Err(CANCELLED.into());
    }
    let mut slot = WORKER.lock().unwrap_or_else(|e| e.into_inner());
    let _inflight = InflightGuard;
    let photo = (!temporary).then(|| worker_photo(photo_key)).flatten();
    let mut pixels = Pixels { provide: Some(rgb_provider), rgb: None };
    let mut retried = false;
    loop {
        retire_worn(&mut slot, photo, temporary);
        let session = ensure_worker(&mut slot)?;
        let pid = session.child.id();
        watch(session, priority, owner, photo_key, cancel)?;
        let attempt = match photo {
            Some(key) => match session.client.request_cached(key, operation.clone()) {
                Ok(Cached::Ready(res)) => Ok(Sent { res, with_image: false }),
                Ok(Cached::NeedsImage) => send_image(&mut session.client, operation.clone().keyed(key), false, &mut pixels)?,
                Err(failure) => Err(failure),
            },
            None => send_image(&mut session.client, operation.clone(), temporary, &mut pixels)?,
        };
        let failure = match attempt {
            Ok(Sent { res, with_image }) => {
                session.wear.used = Instant::now();
                if !temporary {
                    session.wear.encodes += usize::from(with_image);
                    remember_photo(session, photo, photo_key);
                }
                return Ok(res);
            }
            Err(failure) if failure.is_cancelled() => {
                session.wear.used = Instant::now();
                if !temporary {
                    forget_encoded(session);
                }
                return Err(CANCELLED.into());
            }
            Err(failure) => failure,
        };
        let aborted = ACTIVE_CHILD.lock().is_ok_and(|a| a.pid != pid) || cancel.is_some_and(|c| c.load(Ordering::Acquire));
        let exit = if matches!(failure, Failure::Closed(_)) && !aborted { wait_exit(&mut session.child, EXIT_WAIT) } else { None };
        if let Some(mut dead) = slot.take() {
            dead.shutdown();
        }
        if retried || !left_idle(&failure, exit, aborted) {
            return Err(failure.to_string());
        }
        eprintln!("sam3: worker had exited idle; starting a fresh one");
        retried = true;
    }
}

struct Pixels<F> {
    provide: Option<F>,
    rgb: Option<(Vec<u8>, usize, usize)>,
}

impl<F: FnOnce() -> Result<(Vec<u8>, usize, usize), String>> Pixels<F> {
    fn get(&mut self) -> Result<(&[u8], usize, usize), String> {
        if self.rgb.is_none() {
            let provide = self.provide.take().ok_or_else(|| "SAM 3 image already used".to_string())?;
            self.rgb = Some(provide()?);
        }
        let (bytes, w, h) = self.rgb.as_ref().ok_or_else(|| "SAM 3 image missing".to_string())?;
        Ok((bytes, *w, *h))
    }
}

struct Sent {
    res: Response,
    with_image: bool,
}

fn watch(session: &WorkerSession, priority: Priority, owner: JobOwner, photo_key: &str, cancel: Option<&AtomicBool>) -> Result<(), String> {
    let canceller = session.client.canceller()?;
    let mut active = ACTIVE_CHILD.lock().unwrap_or_else(|e| e.into_inner());
    if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
        return Err(CANCELLED.into());
    }
    active.pid = session.child.id();
    active.inflight = Some((priority, owner, photo_key.to_string()));
    active.canceller = Some(canceller);
    Ok(())
}

fn send_image<F: FnOnce() -> Result<(Vec<u8>, usize, usize), String>>(
    client: &mut Client,
    operation: Operation,
    temporary: bool,
    pixels: &mut Pixels<F>,
) -> Result<Result<Sent, Failure>, String> {
    let (bytes, width, height) = pixels.get()?;
    if ACTIVE_CHILD.lock().unwrap_or_else(|e| e.into_inner()).request_was_stopped() {
        return Err(CANCELLED.into());
    }
    let req = Request { width, height, temporary, operation };
    Ok(client.request_response(&req, bytes).map(|res| Sent { res, with_image: true }))
}

fn remember_photo(session: &mut WorkerSession, photo: Option<u64>, photo_key: &str) {
    session.photo = photo;
    if let Ok(mut active) = ACTIVE_CHILD.lock() {
        active.last_encoded_key = photo.map(|_| photo_key.to_string());
    }
}

fn forget_encoded(session: &mut WorkerSession) {
    session.photo = None;
    if let Ok(mut active) = ACTIVE_CHILD.lock() {
        active.last_encoded_key = None;
    }
}

fn retire_worn(slot: &mut Option<WorkerSession>, photo: Option<u64>, temporary: bool) {
    let Some(session) = slot.as_mut() else { return };
    let new_photo = !temporary && (photo.is_none() || session.photo != photo);
    let Some(why) = session.wear.due(new_photo, recycle_limit()) else { return };
    eprintln!("sam3: retiring worker ({why:?}) after {} photos", session.wear.encodes);
    if let Some(mut worn) = slot.take() {
        worn.shutdown();
    }
}

fn send_operation(
    photo_key: &str,
    priority: Priority,
    owner: JobOwner,
    temporary: bool,
    cancel: Option<&AtomicBool>,
    rgb_provider: impl FnOnce() -> Result<(Vec<u8>, usize, usize), String>,
    operation: Operation,
) -> Result<Option<Vec<f32>>, String> {
    match send_operation_response(photo_key, priority, owner, temporary, cancel, rgb_provider, operation)? {
        Response::Mask(m) => Ok(m),
        Response::Multi { best, mut masks } => Ok(if best < masks.len() { Some(masks.swap_remove(best)) } else { masks.into_iter().next() }),
        Response::Instances { merged, .. } => Ok(merged),
    }
}

pub fn prepare(
    photo_key: &str,
    path: &Path,
    facts: &str,
    settings: &DevelopSettings,
    decoded: Option<Decoded>,
    owner: JobOwner,
    cancel: Option<&AtomicBool>,
) -> Result<(), String> {
    if !available() || synthetic_mode() || is_encoded_for(photo_key) {
        return Ok(());
    }
    let _ = send_operation(
        photo_key,
        Priority::PrepareSam3,
        owner,
        false,
        cancel,
        || render_rgb_input(path, facts, settings, decoded),
        Operation::Prepare,
    )?;
    Ok(())
}

#[derive(Debug, PartialEq)]
pub enum Hover {
    Mask(Vec<u8>),
    Busy,
    Cold,
}

pub fn hover(photo_key: &str, point: [f32; 2], owner: JobOwner) -> Result<Hover, String> {
    let Some(photo) = worker_photo(photo_key).filter(|_| !synthetic_mode() && is_encoded_for(photo_key)) else {
        return Ok(Hover::Cold);
    };
    let _lease = LeaseGuard::acquire();
    let mut slot = match WORKER.try_lock() {
        Ok(slot) => slot,
        Err(std::sync::TryLockError::WouldBlock) => return Ok(Hover::Busy),
        Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
    };
    let Some(session) = slot.as_mut().filter(|s| s.photo == Some(photo)) else {
        return Ok(Hover::Cold);
    };
    let _inflight = InflightGuard;
    watch(session, Priority::InteractiveSam3, owner, photo_key, None)?;
    match session.client.hover_point(photo, point.map(|v| v.clamp(0.0, 1.0))) {
        Ok(Cached::Ready(mask)) => {
            session.wear.used = Instant::now();
            Ok(Hover::Mask(mask))
        }
        Ok(Cached::NeedsImage) => {
            forget_encoded(session);
            Ok(Hover::Cold)
        }
        Err(failure) if failure.is_cancelled() => Err(CANCELLED.into()),
        Err(Failure::Closed(why)) => {
            if let Some(mut dead) = slot.take() {
                dead.shutdown();
            }
            Err(why)
        }
        Err(Failure::Refused(why)) => Err(why),
    }
}

pub fn hover_logits(mask: &[u8]) -> Vec<f32> {
    mask.iter()
        .map(|&level| {
            let p = (f32::from(level) + 0.5) / 256.0;
            (p / (1.0 - p)).ln()
        })
        .collect()
}

fn padded_crop(x0: f64, y0: f64, x1: f64, y1: f64) -> Option<[f64; 4]> {
    let bw = (x1 - x0).max(0.0);
    let bh = (y1 - y0).max(0.0);
    if bw < 0.01 || bh < 0.01 || bw * bh > 0.45 || bw.max(bh) > 0.78 {
        return None;
    }
    let pad = (bw.max(bh) * 0.25).max(0.04);
    let cx = 0.5 * (x0 + x1);
    let cy = 0.5 * (y0 + y1);
    let mut rw = (bw + 2.0 * pad).clamp(0.16, 0.82);
    let mut rh = (bh + 2.0 * pad).clamp(0.16, 0.82);
    if rw > rh * 2.0 {
        rh = (rw * 0.5).min(0.82);
    } else if rh > rw * 2.0 {
        rw = (rh * 0.5).min(0.82);
    }
    let nx0 = (cx - 0.5 * rw).clamp(0.0, 1.0 - rw);
    let ny0 = (cy - 0.5 * rh).clamp(0.0, 1.0 - rh);
    let nx1 = (nx0 + rw).min(1.0);
    let ny1 = (ny0 + rh).min(1.0);
    if (nx1 - nx0).max(ny1 - ny0) > 0.84 {
        return None;
    }
    Some([nx0, ny0, nx1, ny1])
}

fn rect_iou(a: [f64; 4], b: [f64; 4]) -> f64 {
    let ix0 = a[0].max(b[0]);
    let iy0 = a[1].max(b[1]);
    let ix1 = a[2].min(b[2]);
    let iy1 = a[3].min(b[3]);
    let inter = (ix1 - ix0).max(0.0) * (iy1 - iy0).max(0.0);
    let aa = (a[2] - a[0]).max(0.0) * (a[3] - a[1]).max(0.0);
    let ab = (b[2] - b[0]).max(0.0) * (b[3] - b[1]).max(0.0);
    let u = aa + ab - inter;
    if u <= 1e-9 { 0.0 } else { inter / u }
}

pub fn plan_detail_region(logits: &[f32]) -> Option<[f64; 4]> {
    let side = MASK_SIDE;
    if logits.len() < side * side {
        return None;
    }
    let (mut min_x, mut min_y, mut max_x, mut max_y) = (side, side, 0usize, 0usize);
    let mut pos = 0usize;
    for y in 0..side {
        for x in 0..side {
            if logits[y * side + x] > 0.0 {
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
                pos += 1;
            }
        }
    }
    if pos < 12 || min_x > max_x || min_y > max_y {
        return None;
    }
    padded_crop(min_x as f64 / side as f64, min_y as f64 / side as f64, (max_x + 1) as f64 / side as f64, (max_y + 1) as f64 / side as f64)
}

pub fn plan_detail_regions(logits: &[f32], instance_boxes: &[[f32; 4]], max_patches: usize) -> Vec<[f64; 4]> {
    let cap = max_patches.min(lightcraft_develop::segmask::MAX_DETAIL);
    let side = MASK_SIDE;
    if cap == 0 || logits.len() < side * side {
        return Vec::new();
    }
    if let Some(single) = plan_detail_region(logits)
        && instance_boxes.len() <= 1
    {
        return vec![single];
    }
    if instance_boxes.len() >= 2 {
        let mut candidates: Vec<[f64; 4]> = instance_boxes
            .iter()
            .filter_map(|b| {
                let c = padded_crop(f64::from(b[0]), f64::from(b[1]), f64::from(b[2]), f64::from(b[3]))?;
                let span = (c[2] - c[0]).max(c[3] - c[1]);
                (span <= 0.62).then_some(c)
            })
            .collect();
        candidates.sort_by(|a, b| {
            let aa = (a[2] - a[0]) * (a[3] - a[1]);
            let ab = (b[2] - b[0]) * (b[3] - b[1]);
            aa.total_cmp(&ab)
        });
        let mut crops: Vec<[f64; 4]> = Vec::new();
        for c in candidates {
            if !crops.iter().any(|prev| rect_iou(*prev, c) > 0.35) {
                crops.push(c);
                if crops.len() >= cap {
                    break;
                }
            }
        }
        if !crops.is_empty() {
            return crops;
        }
    }
    let mut edge = vec![false; side * side];
    let mut edge_count = 0usize;
    let (mut emin_y, mut emax_y) = (side, 0usize);
    for y in 0..side {
        for x in 0..side {
            let l = logits[y * side + x];
            let pos = l > 0.0;
            let crossing = l.abs() < 2.2
                || (x + 1 < side && (logits[y * side + x + 1] > 0.0) != pos)
                || (y + 1 < side && (logits[(y + 1) * side + x] > 0.0) != pos);
            if crossing {
                edge[y * side + x] = true;
                edge_count += 1;
                emin_y = emin_y.min(y);
                emax_y = emax_y.max(y);
            }
        }
    }
    if edge_count < 24 {
        return Vec::new();
    }
    let band_y0 = emin_y as f64 / side as f64;
    let band_y1 = (emax_y + 1) as f64 / side as f64;
    let candidates: Vec<[f64; 4]> = if band_y1 - band_y0 <= 0.48 {
        let cy = 0.5 * (band_y0 + band_y1);
        let h = ((band_y1 - band_y0) + 0.16).clamp(0.42, 0.58);
        let y0 = (cy - 0.5 * h).clamp(0.0, 1.0 - h);
        let y1 = (y0 + h).min(1.0);
        vec![[0.0, y0, 0.56, y1], [0.44, y0, 1.0, y1]]
    } else {
        vec![
            [0.0, 0.0, 0.58, 0.58],
            [0.42, 0.0, 1.0, 0.58],
            [0.0, 0.42, 0.58, 1.0],
            [0.42, 0.42, 1.0, 1.0],
        ]
    };
    let mut scored: Vec<(usize, [f64; 4])> = candidates
        .into_iter()
        .filter_map(|r| {
            let x0 = ((r[0] * side as f64).floor() as usize).min(side - 1);
            let y0 = ((r[1] * side as f64).floor() as usize).min(side - 1);
            let x1 = ((r[2] * side as f64).ceil() as usize).clamp(x0 + 1, side);
            let y1 = ((r[3] * side as f64).ceil() as usize).clamp(y0 + 1, side);
            let mut count = 0usize;
            for y in y0..y1 {
                for x in x0..x1 {
                    if edge[y * side + x] {
                        count += 1;
                    }
                }
            }
            (count >= 24).then_some((count, r))
        })
        .collect();
    scored.sort_by_key(|a| std::cmp::Reverse(a.0));
    scored.into_iter().take(cap).map(|(_, r)| r).collect()
}

fn patch_iou_and_recall(coarse: &[f32], fine: &[f32], rect: [f64; 4]) -> (f32, f32) {
    let side = MASK_SIDE;
    let (mut inter, mut union, mut strong_coarse, mut strong_kept) = (0usize, 0usize, 0usize, 0usize);
    for y in (0..side).step_by(2) {
        let ny = rect[1] + ((y as f64 + 0.5) / side as f64) * (rect[3] - rect[1]);
        let cy = ((ny * side as f64).floor() as usize).min(side - 1);
        for x in (0..side).step_by(2) {
            let nx = rect[0] + ((x as f64 + 0.5) / side as f64) * (rect[2] - rect[0]);
            let cx = ((nx * side as f64).floor() as usize).min(side - 1);
            let cl = coarse[cy * side + cx];
            let fl = fine[y * side + x];
            let a = cl > 0.0;
            let b = fl > 0.0;
            if a && b {
                inter += 1;
            }
            if a || b {
                union += 1;
            }
            if cl > 2.5 {
                strong_coarse += 1;
                if fl > -0.25 {
                    strong_kept += 1;
                }
            }
        }
    }
    let iou = if union == 0 { 0.0 } else { inter as f32 / union as f32 };
    let recall = if strong_coarse < 16 { 1.0 } else { strong_kept as f32 / strong_coarse as f32 };
    (iou, recall)
}

fn patch_iou(coarse: &[f32], fine: &[f32], rect: [f64; 4]) -> f32 {
    patch_iou_and_recall(coarse, fine, rect).0
}

fn clamp_detail_to_coarse(coarse: &[f32], fine: &mut [f32], rect: [f64; 4]) {
    let side = MASK_SIDE;
    if coarse.len() < side * side || fine.len() < side * side {
        return;
    }
    let mut near_pos = vec![false; side * side];
    let pad = 8usize;
    for y in 0..side {
        let ny = rect[1] + ((y as f64 + 0.5) / side as f64) * (rect[3] - rect[1]);
        let cy = ((ny * side as f64).floor() as usize).min(side - 1);
        for x in 0..side {
            let nx = rect[0] + ((x as f64 + 0.5) / side as f64) * (rect[2] - rect[0]);
            let cx = ((nx * side as f64).floor() as usize).min(side - 1);
            if coarse[cy * side + cx] > -1.5 {
                let y0 = y.saturating_sub(pad);
                let y1 = (y + pad).min(side - 1);
                let x0 = x.saturating_sub(pad);
                let x1 = (x + pad).min(side - 1);
                for yy in y0..=y1 {
                    let row = yy * side;
                    for xx in x0..=x1 {
                        near_pos[row + xx] = true;
                    }
                }
            }
        }
    }
    for y in 0..side {
        let ny = rect[1] + ((y as f64 + 0.5) / side as f64) * (rect[3] - rect[1]);
        let cy = ((ny * side as f64).floor() as usize).min(side - 1);
        for x in 0..side {
            let i = y * side + x;
            if !near_pos[i] {
                let nx = rect[0] + ((x as f64 + 0.5) / side as f64) * (rect[2] - rect[0]);
                let cx = ((nx * side as f64).floor() as usize).min(side - 1);
                let cl = coarse[cy * side + cx];
                if cl < -2.5 {
                    fine[i] = fine[i].min(cl);
                }
            }
        }
    }
}

fn synthetic_text_logits(prompt: &str) -> Option<Vec<f32>> {
    let lower = prompt.to_lowercase();
    let side = MASK_SIDE;
    let mut logits = vec![-6.0f32; side * side];
    let mut hit = false;
    for y in 0..side {
        let v = y as f32 / (side - 1) as f32;
        for x in 0..side {
            let u = x as f32 / (side - 1) as f32;
            let inside = if lower.contains("sky") {
                v < 0.34
            } else if lower.contains("tree") || lower.contains("grass") || lower.contains("foliage") || lower.contains("plant") {
                v > 0.52 && u < 0.55
            } else if lower.contains("water") || lower.contains("ocean") || lower.contains("river") || lower.contains("lake") {
                v > 0.65 && u > 0.45
            } else if lower.contains("snow") || lower.contains("ice") {
                false
            } else {
                (u - 0.5).hypot(v - 0.5) < 0.22
            };
            if inside {
                logits[y * side + x] = 6.0;
                hit = true;
            }
        }
    }
    hit.then_some(logits)
}

fn synthetic_click_logits(clicks: &[[f32; 3]]) -> Vec<f32> {
    let side = MASK_SIDE;
    let mut logits = vec![-6.0f32; side * side];
    for y in 0..side {
        let v = y as f32 / (side - 1) as f32;
        for x in 0..side {
            let u = x as f32 / (side - 1) as f32;
            let mut val = -6.0f32;
            for &[cx, cy, pos] in clicks {
                let d = (u - cx).hypot(v - cy);
                if pos > 0.5 && d < 0.16 {
                    val = val.max(6.0 * (1.0 - d / 0.16));
                } else if pos <= 0.5 && d < 0.10 {
                    val = -6.0;
                }
            }
            logits[y * side + x] = val;
        }
    }
    logits
}

const SKY_HINTS: &[&str] = &["sky", "cloud", "cloudy", "sunset", "sunrise", "horizon", "overcast", "blue_sky", "landscape", "mountain"];
const FOLIAGE_HINTS: &[&str] = &["grass", "tree", "trees", "forest", "plant", "foliage", "garden", "park", "meadow", "woods", "leaf", "jungle"];
const WATER_HINTS: &[&str] = &["water", "ocean", "sea", "river", "lake", "beach", "harbor", "coast", "pool", "waterfall"];
const SNOW_HINTS: &[&str] = &["snow", "glacier", "ice", "winter", "ski"];
const MOUNTAIN_HINTS: &[&str] = &["mountain", "peak", "hill", "cliff", "canyon", "valley", "alps"];
const BUILDING_HINTS: &[&str] = &["building", "architecture", "house", "skyscraper", "bridge", "tower", "city", "street", "church", "castle"];
const VEHICLE_HINTS: &[&str] = &["car", "vehicle", "automobile", "truck", "motorcycle", "bicycle", "bus", "train", "boat", "airplane"];
const ANIMAL_HINTS: &[&str] = &["dog", "cat", "bird", "horse", "animal", "wildlife", "pet", "deer", "bear", "cow"];

fn has_class_hint(classes: &[(String, f32)], needles: &[&str], min_conf: f32) -> bool {
    classes.iter().any(|(name, conf)| {
        if *conf < min_conf {
            return false;
        }
        let lower = name.to_lowercase();
        needles.iter().any(|n| lower.contains(n))
    })
}

fn plane_coverage(sem: &SceneSemantics, kind: SemanticKind) -> f32 {
    let Some(plane) = sem.plane(kind) else { return 0.0 };
    if plane.alpha.is_empty() {
        return 0.0;
    }
    let count = plane.alpha.iter().filter(|&&v| v >= 96).count();
    count as f32 / plane.alpha.len() as f32
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MaskTarget {
    pub key: &'static str,
    pub label: &'static str,
    pub prompt: &'static str,
    pub fallback_prompt: Option<&'static str>,
    pub exclude_prompt: Option<&'static str>,
    pub threshold: f32,
    pub invert_component: bool,
    pub default_refine: f64,
    pub gate_by_person: bool,
    pub gate_by_face: bool,
    pub refine_with_tracker: bool,
    pub skin_complete: bool,
}

pub const TARGET_SKY: MaskTarget = MaskTarget {
    key: "sky",
    label: "Sky",
    prompt: "sky",
    fallback_prompt: None,
    exclude_prompt: None,
    threshold: 0.45,
    invert_component: false,
    default_refine: 65.0,
    gate_by_person: false,
    gate_by_face: false,
    refine_with_tracker: false,
    skin_complete: false,
};

pub const TARGET_SKIN: MaskTarget = MaskTarget {
    key: "skin",
    label: "Skin",
    prompt: "human skin, face, neck, chest, arm, hand, leg",
    fallback_prompt: Some("skin"),
    exclude_prompt: Some("eye, eyebrow, lip, teeth, hair, clothing"),
    threshold: 0.34,
    invert_component: false,
    default_refine: 55.0,
    gate_by_person: true,
    gate_by_face: false,
    refine_with_tracker: false,
    skin_complete: true,
};

pub const TARGET_FACE_SKIN: MaskTarget = MaskTarget {
    key: "face_skin",
    label: "Face Skin",
    prompt: "face, neck, ear",
    fallback_prompt: Some("face skin"),
    exclude_prompt: Some("eye, eyebrow, lip, teeth, hair, clothing"),
    threshold: 0.34,
    invert_component: false,
    default_refine: 50.0,
    gate_by_person: true,
    gate_by_face: true,
    refine_with_tracker: false,
    skin_complete: true,
};

pub const TARGET_HAIR: MaskTarget = MaskTarget {
    key: "hair",
    label: "Hair",
    prompt: "human hair",
    fallback_prompt: Some("hair"),
    exclude_prompt: None,
    threshold: 0.38,
    invert_component: false,
    default_refine: 75.0,
    gate_by_person: true,
    gate_by_face: false,
    refine_with_tracker: false,
    skin_complete: false,
};

pub const TARGET_CLOTHES: MaskTarget = MaskTarget {
    key: "clothes",
    label: "Clothes",
    prompt: "clothing, shirt, jacket, dress, pants",
    fallback_prompt: Some("clothes"),
    exclude_prompt: Some("human skin, face, hand"),
    threshold: 0.42,
    invert_component: false,
    default_refine: 55.0,
    gate_by_person: true,
    gate_by_face: false,
    refine_with_tracker: true,
    skin_complete: false,
};

pub const TARGET_EYES: MaskTarget = MaskTarget {
    key: "eyes",
    label: "Eyes",
    prompt: "eye",
    fallback_prompt: Some("human eyes"),
    exclude_prompt: None,
    threshold: 0.35,
    invert_component: false,
    default_refine: 45.0,
    gate_by_person: true,
    gate_by_face: true,
    refine_with_tracker: false,
    skin_complete: false,
};

pub const TARGET_LIPS: MaskTarget = MaskTarget {
    key: "lips",
    label: "Lips",
    prompt: "lips, mouth",
    fallback_prompt: Some("lips"),
    exclude_prompt: Some("teeth"),
    threshold: 0.35,
    invert_component: false,
    default_refine: 45.0,
    gate_by_person: true,
    gate_by_face: true,
    refine_with_tracker: false,
    skin_complete: false,
};

pub const TARGET_PERSON: MaskTarget = MaskTarget {
    key: "person",
    label: "Person",
    prompt: "person",
    fallback_prompt: None,
    exclude_prompt: None,
    threshold: 0.45,
    invert_component: false,
    default_refine: 60.0,
    gate_by_person: false,
    gate_by_face: false,
    refine_with_tracker: true,
    skin_complete: false,
};

pub const TARGET_PEOPLE: MaskTarget = MaskTarget {
    key: "people",
    label: "People",
    prompt: "person",
    fallback_prompt: None,
    exclude_prompt: None,
    threshold: 0.45,
    invert_component: false,
    default_refine: 60.0,
    gate_by_person: false,
    gate_by_face: false,
    refine_with_tracker: true,
    skin_complete: false,
};

pub const TARGET_SUBJECT: MaskTarget = MaskTarget {
    key: "subject",
    label: "Subject",
    prompt: "foreground subject",
    fallback_prompt: Some("main object"),
    exclude_prompt: None,
    threshold: 0.45,
    invert_component: false,
    default_refine: 60.0,
    gate_by_person: false,
    gate_by_face: false,
    refine_with_tracker: true,
    skin_complete: false,
};

pub const TARGET_BACKGROUND: MaskTarget = MaskTarget {
    key: "background",
    label: "Background",
    prompt: "foreground subject",
    fallback_prompt: Some("person"),
    exclude_prompt: None,
    threshold: 0.45,
    invert_component: true,
    default_refine: 60.0,
    gate_by_person: false,
    gate_by_face: false,
    refine_with_tracker: true,
    skin_complete: false,
};

pub const TARGET_FOLIAGE: MaskTarget = MaskTarget {
    key: "foliage",
    label: "Foliage",
    prompt: "trees, grass, plants, foliage",
    fallback_prompt: Some("foliage"),
    exclude_prompt: Some("sky"),
    threshold: 0.42,
    invert_component: false,
    default_refine: 70.0,
    gate_by_person: false,
    gate_by_face: false,
    refine_with_tracker: false,
    skin_complete: false,
};

pub const TARGET_WATER: MaskTarget = MaskTarget {
    key: "water",
    label: "Water",
    prompt: "water, ocean, river, lake",
    fallback_prompt: Some("water"),
    exclude_prompt: Some("sky, clouds"),
    threshold: 0.45,
    invert_component: false,
    default_refine: 55.0,
    gate_by_person: false,
    gate_by_face: false,
    refine_with_tracker: false,
    skin_complete: false,
};

pub const TARGET_SNOW: MaskTarget = MaskTarget {
    key: "snow",
    label: "Snow",
    prompt: "snow, glacier, ice",
    fallback_prompt: Some("snow"),
    exclude_prompt: Some("sky"),
    threshold: 0.45,
    invert_component: false,
    default_refine: 55.0,
    gate_by_person: false,
    gate_by_face: false,
    refine_with_tracker: false,
    skin_complete: false,
};

pub const TARGET_MOUNTAINS: MaskTarget = MaskTarget {
    key: "mountains",
    label: "Mountains",
    prompt: "mountain",
    fallback_prompt: Some("hills"),
    exclude_prompt: Some("sky, water"),
    threshold: 0.45,
    invert_component: false,
    default_refine: 60.0,
    gate_by_person: false,
    gate_by_face: false,
    refine_with_tracker: false,
    skin_complete: false,
};

pub const TARGET_BUILDINGS: MaskTarget = MaskTarget {
    key: "buildings",
    label: "Buildings",
    prompt: "building",
    fallback_prompt: Some("architecture"),
    exclude_prompt: Some("sky"),
    threshold: 0.45,
    invert_component: false,
    default_refine: 60.0,
    gate_by_person: false,
    gate_by_face: false,
    refine_with_tracker: true,
    skin_complete: false,
};

pub const TARGET_VEHICLE: MaskTarget = MaskTarget {
    key: "vehicle",
    label: "Vehicle",
    prompt: "car, vehicle",
    fallback_prompt: None,
    exclude_prompt: None,
    threshold: 0.45,
    invert_component: false,
    default_refine: 60.0,
    gate_by_person: false,
    gate_by_face: false,
    refine_with_tracker: true,
    skin_complete: false,
};

pub const TARGET_ANIMAL: MaskTarget = MaskTarget {
    key: "animal",
    label: "Animal",
    prompt: "animal",
    fallback_prompt: None,
    exclude_prompt: None,
    threshold: 0.45,
    invert_component: false,
    default_refine: 65.0,
    gate_by_person: false,
    gate_by_face: false,
    refine_with_tracker: true,
    skin_complete: false,
};

pub fn portrait_targets(sem: Option<&SceneSemantics>) -> Vec<MaskTarget> {
    let Some(sem) = sem else { return Vec::new() };
    if sem.faces.is_empty() && plane_coverage(sem, SemanticKind::Person) < 0.025 {
        return Vec::new();
    }
    let mut out = vec![TARGET_SKIN, TARGET_HAIR, TARGET_CLOTHES];
    if !sem.faces.is_empty() {
        out.insert(0, TARGET_FACE_SKIN);
        out.push(TARGET_EYES);
        out.push(TARGET_LIPS);
    }
    out
}

pub fn target_by_key(key: &str) -> Option<MaskTarget> {
    match key.trim().to_ascii_lowercase().as_str() {
        "sky" => Some(TARGET_SKY),
        "skin" => Some(TARGET_SKIN),
        "face_skin" | "face" => Some(TARGET_FACE_SKIN),
        "hair" => Some(TARGET_HAIR),
        "clothes" | "clothing" => Some(TARGET_CLOTHES),
        "eyes" | "eye" => Some(TARGET_EYES),
        "lips" | "mouth" => Some(TARGET_LIPS),
        "person" => Some(TARGET_PERSON),
        "people" => Some(TARGET_PEOPLE),
        "subject" | "foreground" => Some(TARGET_SUBJECT),
        "background" | "backdrop" => Some(TARGET_BACKGROUND),
        "foliage" | "greenery" | "trees" => Some(TARGET_FOLIAGE),
        "water" => Some(TARGET_WATER),
        "snow" => Some(TARGET_SNOW),
        "mountains" | "mountain" => Some(TARGET_MOUNTAINS),
        "buildings" | "building" => Some(TARGET_BUILDINGS),
        "vehicle" | "car" => Some(TARGET_VEHICLE),
        "animal" | "pet" => Some(TARGET_ANIMAL),
        _ => None,
    }
}

pub fn suggest_targets(sem: Option<&SceneSemantics>) -> Vec<MaskTarget> {
    let Some(sem) = sem else { return Vec::new() };
    let mut out: Vec<MaskTarget> = Vec::new();
    let mut push = |t: MaskTarget| {
        if out.len() < 5 && !out.iter().any(|e| e.key == t.key) {
            out.push(t);
        }
    };
    let person_cov = plane_coverage(sem, SemanticKind::Person);
    let subject_cov = plane_coverage(sem, SemanticKind::Subject);
    let sky_cov = plane_coverage(sem, SemanticKind::Sky);
    let has_person = !sem.faces.is_empty() || person_cov >= 0.025;
    if has_person {
        push(if sem.faces.len() > 1 { TARGET_PEOPLE } else { TARGET_PERSON });
        if !sem.faces.is_empty() || plane_coverage(sem, SemanticKind::Skin) >= 0.005 {
            push(TARGET_SKIN);
        }
        push(MaskTarget { prompt: "person", fallback_prompt: Some("foreground subject"), ..TARGET_BACKGROUND });
    } else if subject_cov >= 0.025 {
        push(TARGET_SUBJECT);
        push(TARGET_BACKGROUND);
    }
    if sky_cov >= 0.04 || has_class_hint(&sem.classes, SKY_HINTS, 0.35) || has_class_hint(&sem.classes, &["outdoor"], 0.60) {
        push(TARGET_SKY);
    }
    if plane_coverage(sem, SemanticKind::Foliage) >= 0.04 || has_class_hint(&sem.classes, FOLIAGE_HINTS, 0.38) {
        push(TARGET_FOLIAGE);
    }
    if plane_coverage(sem, SemanticKind::Water) >= 0.04 || has_class_hint(&sem.classes, WATER_HINTS, 0.38) {
        push(TARGET_WATER);
    }
    if plane_coverage(sem, SemanticKind::Snow) >= 0.04 || has_class_hint(&sem.classes, SNOW_HINTS, 0.38) {
        push(TARGET_SNOW);
    }
    if has_class_hint(&sem.classes, MOUNTAIN_HINTS, 0.42) {
        push(TARGET_MOUNTAINS);
    }
    if has_class_hint(&sem.classes, BUILDING_HINTS, 0.42) {
        push(TARGET_BUILDINGS);
    }
    if has_class_hint(&sem.classes, VEHICLE_HINTS, 0.45) {
        push(TARGET_VEHICLE);
    }
    if has_class_hint(&sem.classes, ANIMAL_HINTS, 0.45) {
        push(TARGET_ANIMAL);
    }
    drop(push);
    if out.is_empty() {
        out.extend([TARGET_SUBJECT, TARGET_BACKGROUND, TARGET_SKY]);
    }
    out
}

pub fn describe_placeholder(sem: Option<&SceneSemantics>) -> String {
    let targets = suggest_targets(sem);
    let examples: Vec<&str> = targets.iter().take(3).map(|t| t.label).collect();
    if examples.is_empty() {
        "Describe object (e.g. sky, skin, jacket)…".into()
    } else {
        format!("Describe (e.g. {})…", examples.join(", ").to_lowercase())
    }
}

fn gate_logits_with_person_in_rect(logits: &mut [f32], sem: &SceneSemantics, rect: [f64; 4]) {
    let Some(person_plane) = sem.plane(SemanticKind::Person).or_else(|| sem.plane(SemanticKind::Subject)) else {
        return;
    };
    let side = MASK_SIDE;
    if logits.len() < side * side || sem.width == 0 || sem.height == 0 {
        return;
    }
    let rw = rect[2] - rect[0];
    let rh = rect[3] - rect[1];
    let mut person_grid = vec![0.0f32; side * side];
    for y in 0..side {
        let v = (rect[1] + ((y as f64 + 0.5) / side as f64) * rh) as f32;
        for x in 0..side {
            let u = (rect[0] + ((x as f64 + 0.5) / side as f64) * rw) as f32;
            person_grid[y * side + x] = SceneSemantics::sample_plane(person_plane, sem.width, sem.height, u, v);
        }
    }
    let mut dilated = vec![0.0f32; side * side];
    for y in 0..side {
        let y0 = y.saturating_sub(2);
        let y1 = (y + 2).min(side - 1);
        for x in 0..side {
            let x0 = x.saturating_sub(2);
            let x1 = (x + 2).min(side - 1);
            let mut m = 0.0f32;
            for yy in y0..=y1 {
                for xx in x0..=x1 {
                    m = m.max(person_grid[yy * side + xx]);
                }
            }
            dilated[y * side + x] = m;
        }
    }
    for (l, &p) in logits.iter_mut().zip(&dilated) {
        let t = ((p - 0.10) / 0.35).clamp(0.0, 1.0);
        let gate = t * t * (3.0 - 2.0 * t);
        if gate < 1.0 {
            *l = (*l) * gate + (-10.0) * (1.0 - gate);
        }
    }
}

fn gate_logits_with_faces_in_rect(logits: &mut [f32], sem: &SceneSemantics, rect: [f64; 4]) {
    if sem.faces.is_empty() {
        return;
    }
    let side = MASK_SIDE;
    if logits.len() < side * side {
        return;
    }
    let rw = rect[2] - rect[0];
    let rh = rect[3] - rect[1];
    for y in 0..side {
        let v = (rect[1] + ((y as f64 + 0.5) / side as f64) * rh) as f32;
        for x in 0..side {
            let u = (rect[0] + ((x as f64 + 0.5) / side as f64) * rw) as f32;
            let mut best = 0.0f32;
            for face in &sem.faces {
                let [bx, by, bw, bh] = face.box_norm;
                let cx = bx + 0.5 * bw;
                let cy = by + 0.58 * bh;
                let rx = (bw * 0.85).max(0.02);
                let ry = (bh * 0.95).max(0.02);
                let d = ((u - cx) / rx).hypot((v - cy) / ry);
                let t = (1.0 - ((d - 0.72) / 0.35).clamp(0.0, 1.0)).clamp(0.0, 1.0);
                best = best.max(t * t * (3.0 - 2.0 * t));
            }
            if best < 1.0 {
                let l = &mut logits[y * side + x];
                *l = (*l) * best + (-10.0) * (1.0 - best);
            }
        }
    }
}

fn gate_logits_with_target(logits: &mut [f32], sem: Option<&SceneSemantics>, gate_person: bool, gate_face: bool, rect: [f64; 4]) {
    let Some(sem) = sem else { return };
    if gate_person {
        gate_logits_with_person_in_rect(logits, sem, rect);
    }
    if gate_face {
        gate_logits_with_faces_in_rect(logits, sem, rect);
    }
}

pub fn should_auto_refine(sem: &SceneSemantics) -> bool {
    if synthetic_mode() {
        return true;
    }
    has_class_hint(&sem.classes, SKY_HINTS, 0.45)
        || has_class_hint(&sem.classes, FOLIAGE_HINTS, 0.45)
        || has_class_hint(&sem.classes, WATER_HINTS, 0.45)
        || has_class_hint(&sem.classes, SNOW_HINTS, 0.45)
}

fn logits_to_plane(kind: SemanticKind, logits: &[f32], w: usize, h: usize) -> Option<SemanticPlane> {
    let cov = mask::alpha(logits, MASK_SIDE, w, h);
    let mut alpha = vec![0u8; w * h];
    let mut nonzero = 0usize;
    for (dst, &v) in alpha.iter_mut().zip(&cov) {
        let b = (v.clamp(0.0, 1.0) * 255.0).round() as u8;
        if b > 20 {
            nonzero += 1;
        }
        *dst = b;
    }
    (nonzero >= 64).then_some(SemanticPlane { kind, tier: TIER_SAM3, reliability: 0.94, alpha })
}

pub struct RefineTarget<'a> {
    pub photo_key: &'a str,
    pub path: &'a Path,
    pub facts: &'a str,
    pub defaults: &'a DevelopSettings,
    pub decoded: Option<Decoded>,
}

pub fn refine_for_file(
    target: &RefineTarget<'_>,
    base: &SceneSemantics,
    manual: bool,
    cancel: Option<&AtomicBool>,
) -> Result<SceneSemantics, String> {
    let RefineTarget { photo_key, path, facts, defaults, decoded } = target;
    let _zone = crate::profile::zone!("sam3 refine");
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err("SAM 3 refinement cancelled".into());
    }
    if (base.tiers & TIER_SAM3) != 0 {
        return Ok(base.clone());
    }
    let cache_key = cache::key(path);
    if let Some(cached) = cache_key.as_ref().and_then(cache::semantics)
        && (cached.tiers & TIER_SAM3) != 0
    {
        return Ok(cached);
    }
    if !available() {
        return Err("SAM 3 model is not installed".into());
    }
    let (_, look_hash) = sam3_render_settings(defaults, None);
    let start_epoch = cache::epoch();
    let mut queries: Vec<(SemanticKind, &str)> = Vec::new();
    let force_env = manual || synthetic_mode();
    if force_env || has_class_hint(&base.classes, SKY_HINTS, 0.30) || has_class_hint(&base.classes, &["outdoor"], 0.65) {
        queries.push((SemanticKind::Sky, TARGET_SKY.prompt));
    }
    if force_env || has_class_hint(&base.classes, FOLIAGE_HINTS, 0.30) {
        queries.push((SemanticKind::Foliage, TARGET_FOLIAGE.prompt));
    }
    if has_class_hint(&base.classes, WATER_HINTS, 0.20) {
        queries.push((SemanticKind::Water, TARGET_WATER.prompt));
    }
    if has_class_hint(&base.classes, SNOW_HINTS, 0.20) {
        queries.push((SemanticKind::Snow, TARGET_SNOW.prompt));
    }
    if queries.is_empty() {
        queries.push((SemanticKind::Sky, TARGET_SKY.prompt));
    }

    let (w, h) = (base.width.max(1), base.height.max(1));
    let mut planes = Vec::new();
    if synthetic_mode() {
        for (kind, prompt) in queries {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Err("SAM 3 refinement cancelled".into());
            }
            if let Some(logits) = synthetic_text_logits(prompt)
                && let Some(plane) = logits_to_plane(kind, &logits, w, h)
            {
                planes.push(plane);
            }
        }
    } else {
        let priority = if manual { Priority::InteractiveSam3 } else { Priority::AutoSam3 };
        let owner = if manual { JobOwner::UiInteractive(0) } else { JobOwner::UiAuto(0) };
        let mut rgb_cache: Option<(Vec<u8>, usize, usize)> = None;
        for (kind, prompt) in queries {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Err("SAM 3 refinement cancelled".into());
            }
            let logits = send_operation(
                photo_key,
                priority,
                owner,
                false,
                cancel,
                || {
                    if let Some(buf) = rgb_cache.take() {
                        Ok(buf)
                    } else {
                        render_rgb_input(path, facts, defaults, decoded.clone())
                    }
                },
                Operation::Text(prompt.to_string()),
            )?;
            let seg = logits.as_deref().map(|l| SegMask::from_logits(MASK_SIDE, l));
            cache_put(
                cache_key,
                look_hash,
                prompt,
                Sam3Cached { coarse: seg, details: Vec::new(), boxes: Vec::new() },
                start_epoch,
            );
            if let Some(logits) = logits
                && let Some(plane) = logits_to_plane(kind, &logits, w, h)
            {
                planes.push(plane);
            }
        }
    }

    let sam_sem = SceneSemantics::new(w, h, planes, Vec::new(), Vec::new(), TIER_SAM3);
    let merged = base.merged(&sam_sem);
    if !synthetic_mode()
        && let Some(k) = &cache_key
    {
        cache::store_semantics(k, &merged);
    }
    Ok(merged)
}

pub struct SegmentRequest<'a> {
    pub photo_key: &'a str,
    pub path: &'a Path,
    pub facts: &'a str,
    pub settings: &'a DevelopSettings,
    pub look_hash: u64,
    pub decoded: Option<Decoded>,
    pub semantics: Option<&'a SceneSemantics>,
    pub owner: JobOwner,
    pub cancel: Option<&'a AtomicBool>,
}

pub struct ClicksMultiResult {
    pub best: usize,
    pub candidates: Vec<(SegMask, Vec<f32>)>,
}

pub fn segment_prompt_ex(
    req: &SegmentRequest<'_>,
    clicks: &[[f32; 3]],
    box_rect: Option<[f32; 4]>,
) -> Result<(SegMask, Vec<f32>), String> {
    if clicks.is_empty() && box_rect.is_none() {
        return Err("at least one click or box is required".into());
    }
    if !available() {
        return Err(missing_model_message());
    }
    let logits = if synthetic_mode() {
        if let Some([x0, y0, x1, y1]) = box_rect {
            synthetic_click_logits(&[[0.5 * (x0 + x1), 0.5 * (y0 + y1), 1.0]])
        } else {
            synthetic_click_logits(clicks)
        }
    } else {
        let op = match box_rect {
            Some(b) => Operation::Prompt { clicks: clicks.to_vec(), box_rect: Some(b) },
            None => Operation::Clicks(clicks.to_vec()),
        };
        send_operation(
            req.photo_key,
            Priority::InteractiveSam3,
            req.owner,
            false,
            req.cancel,
            || render_rgb_input(req.path, req.facts, req.settings, req.decoded.clone()),
            op,
        )?
        .ok_or_else(|| "SAM 3 did not return a mask".to_string())?
    };
    Ok((SegMask::from_logits(MASK_SIDE, &logits), logits))
}

pub fn segment_clicks_multi_ex(req: &SegmentRequest<'_>, clicks: &[[f32; 3]]) -> Result<ClicksMultiResult, String> {
    if clicks.is_empty() {
        return Err("at least one click is required".into());
    }
    if !available() {
        return Err(missing_model_message());
    }
    if synthetic_mode() {
        let base = synthetic_click_logits(clicks);
        let seg = SegMask::from_logits(MASK_SIDE, &base);
        return Ok(ClicksMultiResult { best: 1, candidates: vec![(seg.clone(), base.clone()), (seg.clone(), base.clone()), (seg, base)] });
    }
    let resp = send_operation_response(
        req.photo_key,
        Priority::InteractiveSam3,
        req.owner,
        false,
        req.cancel,
        || render_rgb_input(req.path, req.facts, req.settings, req.decoded.clone()),
        Operation::ClicksMulti(clicks.to_vec()),
    )?;
    match resp {
        Response::Multi { best, masks } if !masks.is_empty() => {
            let candidates: Vec<(SegMask, Vec<f32>)> = masks.into_iter().map(|l| (SegMask::from_logits(MASK_SIDE, &l), l)).collect();
            let best = best.min(candidates.len() - 1);
            Ok(ClicksMultiResult { best, candidates })
        }
        Response::Mask(Some(l)) => Ok(ClicksMultiResult { best: 0, candidates: vec![(SegMask::from_logits(MASK_SIDE, &l), l)] }),
        _ => Err("SAM 3 did not return a mask".into()),
    }
}

pub fn segment_clicks_ex(req: &SegmentRequest<'_>, clicks: &[[f32; 3]]) -> Result<(SegMask, Vec<f32>), String> {
    segment_prompt_ex(req, clicks, None)
}

pub fn segment_clicks(
    photo_key: &str,
    path: &Path,
    facts: &str,
    defaults: &DevelopSettings,
    decoded: Option<Decoded>,
    clicks: &[[f32; 3]],
) -> Result<SegMask, String> {
    let (settings, look_hash) = sam3_render_settings(defaults, None);
    let req = SegmentRequest {
        photo_key,
        path,
        facts,
        settings: &settings,
        look_hash,
        decoded,
        semantics: None,
        owner: JobOwner::UiInteractive(0),
        cancel: None,
    };
    segment_clicks_ex(&req, clicks).map(|(seg, _)| seg)
}

fn srgb_u8_to_lin(v: u8) -> f32 {
    let x = f32::from(v) / 255.0;
    if x <= 0.04045 { x / 12.92 } else { ((x + 0.055) / 1.055).powf(2.4) }
}

fn rgb_to_oklab(r: u8, g: u8, b: u8) -> [f32; 3] {
    let (lr, lg, lb) = (srgb_u8_to_lin(r), srgb_u8_to_lin(g), srgb_u8_to_lin(b));
    let l = (0.41222147 * lr + 0.53633255 * lg + 0.051445995 * lb).max(0.0).cbrt();
    let m = (0.2119035 * lr + 0.6806995 * lg + 0.10739696 * lb).max(0.0).cbrt();
    let s = (0.08830246 * lr + 0.28171885 * lg + 0.6299787 * lb).max(0.0).cbrt();
    [
        0.21045426 * l + 0.7936178 * m - 0.004072047 * s,
        1.9779985 * l - 2.4285922 * m + 0.4505937 * s,
        0.025904037 * l + 0.78277177 * m - 0.80867577 * s,
    ]
}

fn subtract_excluded(logits: &mut [f32], excluded: Option<&[f32]>) {
    let Some(excl) = excluded else { return };
    for (dst, &ex) in logits.iter_mut().zip(excl) {
        if ex > 0.0 {
            *dst = dst.min(-ex);
        }
    }
}

struct RgbSlice<'a> {
    data: &'a [u8],
    w: usize,
    h: usize,
}

fn complete_skin_in_person(
    logits: &mut [f32],
    excluded: Option<&[f32]>,
    img: RgbSlice<'_>,
    sem: Option<&SceneSemantics>,
    gate_face: bool,
    rect: [f64; 4],
) {
    let RgbSlice { data: rgb, w, h } = img;
    let Some(sem) = sem else { return };
    let Some(person_plane) = sem.plane(SemanticKind::Person).or_else(|| sem.plane(SemanticKind::Subject)) else {
        return;
    };
    let side = MASK_SIDE;
    if logits.len() < side * side || w == 0 || h == 0 || rgb.len() < w * h * 3 || sem.width == 0 || sem.height == 0 {
        return;
    }
    let rw = rect[2] - rect[0];
    let rh = rect[3] - rect[1];
    let mut lab_grid = vec![[0.0f32; 3]; side * side];
    let mut person_grid = vec![0.0f32; side * side];
    let (mut sum_l, mut sum_a, mut sum_b, mut count) = (0.0f64, 0.0f64, 0.0f64, 0usize);
    for y in 0..side {
        let fy = (y as f64 + 0.5) / side as f64;
        let py = ((fy * h as f64).floor() as usize).min(h - 1);
        let nv = (rect[1] + fy * rh) as f32;
        for x in 0..side {
            let fx = (x as f64 + 0.5) / side as f64;
            let px = ((fx * w as f64).floor() as usize).min(w - 1);
            let nu = (rect[0] + fx * rw) as f32;
            let idx = y * side + x;
            let off = (py * w + px) * 3;
            let lab = rgb_to_oklab(rgb[off], rgb[off + 1], rgb[off + 2]);
            let p = SceneSemantics::sample_plane(person_plane, sem.width, sem.height, nu, nv);
            lab_grid[idx] = lab;
            person_grid[idx] = p;
            let not_excl = excluded.is_none_or(|e| e[idx] < -0.5);
            if logits[idx] > 2.2 && p >= 0.60 && not_excl && lab[1] > 0.015 && lab[1].hypot(lab[2]) >= 0.025 {
                sum_l += f64::from(lab[0]);
                sum_a += f64::from(lab[1]);
                sum_b += f64::from(lab[2]);
                count += 1;
            }
        }
    }
    if count < 40 {
        return;
    }
    let ml = (sum_l / count as f64) as f32;
    let ma = (sum_a / count as f64) as f32;
    let mb = (sum_b / count as f64) as f32;
    let (mut vl, mut va, mut vb) = (0.0f64, 0.0f64, 0.0f64);
    for i in 0..side * side {
        let not_excl = excluded.is_none_or(|e| e[i] < -0.5);
        let lab = lab_grid[i];
        if logits[i] > 2.2 && person_grid[i] >= 0.60 && not_excl && lab[1] > 0.015 && lab[1].hypot(lab[2]) >= 0.025 {
            vl += f64::from((lab[0] - ml).powi(2));
            va += f64::from((lab[1] - ma).powi(2));
            vb += f64::from((lab[2] - mb).powi(2));
        }
    }
    let sl = (vl / count as f64).sqrt().clamp(0.06, 0.16) as f32;
    let sa = (va / count as f64).sqrt().clamp(0.018, 0.045) as f32;
    let sb = (vb / count as f64).sqrt().clamp(0.018, 0.050) as f32;
    let l_lo = (ml - (2.6 * sl).max(0.24)).max(0.12);
    let l_hi = (ml + (2.0 * sl).max(0.14)).min(0.98);

    let in_face_zone = |u: f32, v: f32| -> bool {
        if !gate_face || sem.faces.is_empty() {
            return true;
        }
        sem.faces.iter().any(|f| {
            let [bx, by, bw, bh] = f.box_norm;
            let cx = bx + 0.5 * bw;
            let cy = by + 0.62 * bh;
            ((u - cx) / (bw * 0.90).max(0.02)).hypot((v - cy) / (bh * 1.05).max(0.02)) <= 1.0
        })
    };
    let in_neck_seed = |u: f32, v: f32| -> bool {
        sem.faces.iter().any(|f| {
            let [bx, by, bw, bh] = f.box_norm;
            u >= bx + 0.05 * bw && u <= bx + 0.95 * bw && v >= by + 0.72 * bh && v <= by + 1.55 * bh
        })
    };

    let skin_dist = |i: usize| -> Option<f32> {
        if person_grid[i] < 0.55 {
            return None;
        }
        if excluded.is_some_and(|e| e[i] > -0.2) {
            return None;
        }
        let [l, a, b] = lab_grid[i];
        if l < l_lo || l > l_hi || a < 0.012 || a.hypot(b) < 0.024 {
            return None;
        }
        let d = ((a - ma) / sa).hypot((b - mb) / sb);
        (d <= 2.35).then_some(d)
    };

    let mut visited = vec![false; side * side];
    let mut queue: VecDeque<usize> = VecDeque::new();
    for y in 0..side {
        let nv = (rect[1] + ((y as f64 + 0.5) / side as f64) * rh) as f32;
        for x in 0..side {
            let nu = (rect[0] + ((x as f64 + 0.5) / side as f64) * rw) as f32;
            let idx = y * side + x;
            if !in_face_zone(nu, nv) {
                continue;
            }
            if logits[idx] > 1.2 && person_grid[idx] >= 0.55 && excluded.is_none_or(|e| e[idx] < -0.2) {
                visited[idx] = true;
                queue.push_back(idx);
            } else if in_neck_seed(nu, nv)
                && let Some(d) = skin_dist(idx)
                && d <= 2.1
            {
                visited[idx] = true;
                queue.push_back(idx);
            }
        }
    }
    while let Some(idx) = queue.pop_front() {
        let x = idx % side;
        let y = idx / side;
        if let Some(d) = skin_dist(idx) {
            let t = ((d - 1.55) / 0.80).clamp(0.0, 1.0);
            let boost = 5.5 * (1.0 - t * t * (3.0 - 2.0 * t));
            if boost > logits[idx] {
                logits[idx] = boost;
            }
        }
        let neighbors = [
            (x > 0).then(|| idx - 1),
            (x + 1 < side).then(|| idx + 1),
            (y > 0).then(|| idx - side),
            (y + 1 < side).then(|| idx + side),
        ];
        for n in neighbors.into_iter().flatten() {
            if visited[n] {
                continue;
            }
            let nx = n % side;
            let ny = n / side;
            let nu = (rect[0] + ((nx as f64 + 0.5) / side as f64) * rw) as f32;
            let nv = (rect[1] + ((ny as f64 + 0.5) / side as f64) * rh) as f32;
            if in_face_zone(nu, nv) && skin_dist(n).is_some() {
                visited[n] = true;
                queue.push_back(n);
            }
        }
    }
}

pub struct TextSegmentation {
    pub seg: SegMask,
    pub details: Vec<SegMask>,
    pub logits: Vec<f32>,
    pub boxes: Vec<[f32; 4]>,
}

pub struct TextQueryOptions<'a> {
    pub threshold: f32,
    pub refine_with_tracker: bool,
    pub exclude: Option<&'a str>,
    pub skin_complete: bool,
    pub gate_person: bool,
    pub gate_face: bool,
}

impl Default for TextQueryOptions<'_> {
    fn default() -> Self {
        TextQueryOptions {
            threshold: 0.45,
            refine_with_tracker: true,
            exclude: None,
            skin_complete: false,
            gate_person: false,
            gate_face: false,
        }
    }
}

fn segment_text_internal(
    req: &SegmentRequest<'_>,
    text: &str,
    opts: &TextQueryOptions<'_>,
    source: &RgbSource<'_>,
) -> Result<Option<TextSegmentation>, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("describe what to select".into());
    }
    if !available() {
        return Err(missing_model_message());
    }
    let mut rendered_rgb: Option<(Vec<u8>, usize, usize)> = None;
    let (logits, excluded, boxes) = if synthetic_mode() {
        (synthetic_text_logits(text), None, Vec::new())
    } else {
        match send_operation_response(
            req.photo_key,
            Priority::InteractiveSam3,
            req.owner,
            false,
            req.cancel,
            || {
                let buf = source_rgb(req, source)?;
                if opts.skin_complete {
                    rendered_rgb = Some(buf.clone());
                }
                Ok(buf)
            },
            Operation::TextInstances {
                text: text.to_string(),
                threshold: opts.threshold,
                refine_with_tracker: opts.refine_with_tracker,
                exclude: opts.exclude.map(str::to_string),
            },
        )? {
            Response::Instances { merged, excluded, boxes, .. } => (merged, excluded, boxes),
            Response::Mask(m) => (m, None, Vec::new()),
            Response::Multi { best, mut masks } => (
                if best < masks.len() { Some(masks.swap_remove(best)) } else { masks.into_iter().next() },
                None,
                Vec::new(),
            ),
        }
    };
    let Some(mut logits) = logits else { return Ok(None) };
    if opts.skin_complete && !synthetic_mode() {
        let rgb_buf = match rendered_rgb {
            Some(buf) => Ok(buf),
            None => source_rgb(req, source),
        };
        if let Ok((rgb, w, h)) = rgb_buf {
            complete_skin_in_person(&mut logits, excluded.as_deref(), RgbSlice { data: &rgb, w, h }, req.semantics, opts.gate_face, [0.0, 0.0, 1.0, 1.0]);
        }
    }
    subtract_excluded(&mut logits, excluded.as_deref());
    if opts.gate_person || opts.gate_face {
        gate_logits_with_target(&mut logits, req.semantics, opts.gate_person, opts.gate_face, [0.0, 0.0, 1.0, 1.0]);
    }
    if !logits.iter().any(|&v| v > 0.0) {
        return Ok(None);
    }
    let seg = SegMask::from_logits(MASK_SIDE, &logits);
    Ok(Some(TextSegmentation { seg, details: Vec::new(), logits, boxes }))
}

pub fn segment_text_ex(req: &SegmentRequest<'_>, text: &str) -> Result<Option<TextSegmentation>, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("describe what to select".into());
    }
    if !available() {
        return Err(missing_model_message());
    }
    let file_key = cache::key(req.path);
    let norm = format!("tr:{}", text.to_lowercase());
    if !synthetic_mode()
        && let Some(cached) = cache_get(file_key, req.look_hash, &norm)
    {
        return Ok(cached.coarse.and_then(|seg| {
            let logits = seg.logits()?;
            Some(TextSegmentation { seg, details: cached.details, logits, boxes: cached.boxes })
        }));
    }
    let start_epoch = cache::epoch();
    let mut res = segment_text_internal(req, text, &TextQueryOptions::default(), &RgbSource::Render)?;
    if let Some(found) = res.as_mut() {
        attach_auto_details(req, text, found);
    }
    if !synthetic_mode() {
        let entry = match &res {
            Some(r) => Sam3Cached { coarse: Some(r.seg.clone()), details: r.details.clone(), boxes: r.boxes.clone() },
            None => Sam3Cached { coarse: None, details: Vec::new(), boxes: Vec::new() },
        };
        cache_put(file_key, req.look_hash, &norm, entry, start_epoch);
    }
    Ok(res)
}

pub fn segment_text(
    photo_key: &str,
    path: &Path,
    facts: &str,
    defaults: &DevelopSettings,
    decoded: Option<Decoded>,
    text: &str,
) -> Result<Option<SegMask>, String> {
    let (settings, look_hash) = sam3_render_settings(defaults, None);
    let req = SegmentRequest {
        photo_key,
        path,
        facts,
        settings: &settings,
        look_hash,
        decoded,
        semantics: None,
        owner: JobOwner::UiInteractive(0),
        cancel: None,
    };
    Ok(segment_text_ex(&req, text)?.map(|r| r.seg))
}

fn target_cache_id(target: &MaskTarget) -> String {
    format!("target:{}:{}", target.key, target.prompt)
}

pub fn segment_target(req: &SegmentRequest<'_>, target: MaskTarget) -> Result<Option<TextSegmentation>, String> {
    if let Some(found) = face_parts_from_parse(req, &target) {
        return Ok(Some(found));
    }
    let start_epoch = cache::epoch();
    let Some(mut found) = segment_target_coarse(req, target, &RgbSource::Render)? else {
        return Ok(None);
    };
    if found.details.is_empty() && attach_auto_details(req, target.key, &mut found) {
        let cached = Sam3Cached { coarse: Some(found.seg.clone()), details: found.details.clone(), boxes: found.boxes.clone() };
        cache_put(cache::key(req.path), req.look_hash, &target_cache_id(&target), cached, start_epoch);
    }
    Ok(Some(found))
}

pub fn segment_target_coarse(req: &SegmentRequest<'_>, target: MaskTarget, source: &RgbSource<'_>) -> Result<Option<TextSegmentation>, String> {
    if !available() {
        return Err(missing_model_message());
    }
    let file_key = cache::key(req.path);
    let cache_id = target_cache_id(&target);
    if !synthetic_mode()
        && let Some(cached) = cache_get(file_key, req.look_hash, &cache_id)
    {
        return Ok(cached.coarse.and_then(|seg| {
            let logits = seg.logits()?;
            Some(TextSegmentation { seg, details: cached.details, logits, boxes: cached.boxes })
        }));
    }
    let start_epoch = cache::epoch();
    let opts = TextQueryOptions {
        threshold: target.threshold,
        refine_with_tracker: target.refine_with_tracker,
        exclude: target.exclude_prompt,
        skin_complete: target.skin_complete,
        gate_person: target.gate_by_person,
        gate_face: target.gate_by_face,
    };
    let mut found = segment_text_internal(req, target.prompt, &opts, source)?;
    if found.is_none()
        && let Some(fb) = target.fallback_prompt
    {
        found = segment_text_internal(req, fb, &opts, source)?;
    }
    let Some(mut result) = found else {
        if !synthetic_mode() {
            cache_put(
                file_key,
                req.look_hash,
                &cache_id,
                Sam3Cached { coarse: None, details: Vec::new(), boxes: Vec::new() },
                start_epoch,
            );
        }
        return Ok(None);
    };
    if (target.gate_by_face || target.key == "skin")
        && let Some(sem) = req.semantics
        && !sem.faces.is_empty()
    {
        let mut face_boxes: Vec<[f32; 4]> = sem
            .faces
            .iter()
            .map(|f| [f.box_norm[0], f.box_norm[1], (f.box_norm[0] + f.box_norm[2]).min(1.0), (f.box_norm[1] + f.box_norm[3]).min(1.0)])
            .collect();
        face_boxes.extend(result.boxes);
        result.boxes = face_boxes;
    }
    if !synthetic_mode() {
        cache_put(
            file_key,
            req.look_hash,
            &cache_id,
            Sam3Cached { coarse: Some(result.seg.clone()), details: result.details.clone(), boxes: result.boxes.clone() },
            start_epoch,
        );
    }
    Ok(Some(result))
}

fn face_parts_from_parse(req: &SegmentRequest<'_>, target: &MaskTarget) -> Option<TextSegmentation> {
    let spec = segment::face_parts_for_key(target.key)?;
    let sem = req.semantics.filter(|sem| !sem.faces.is_empty())?;
    if synthetic_mode() || !face_parse::available() {
        return None;
    }
    let _zone = crate::profile::zone!("face parts");
    let shared = request_frame(req).ok()?;
    let boxes: Vec<[f32; 4]> = sem.faces.iter().map(|f| f.box_norm).collect();
    let faces = segment::parse_faces(shared.key, &shared.rgb, shared.width, shared.height, &boxes).ok()?;
    let mut logits = segment::empty_grid();
    let details = segment::refine_with_faces(&mut logits, &faces, spec, None);
    if !logits.iter().any(|&l| l > 0.0) {
        return None;
    }
    let boxes = boxes.iter().map(|b| [b[0], b[1], (b[0] + b[2]).min(1.0), (b[1] + b[3]).min(1.0)]).collect();
    Some(TextSegmentation { seg: SegMask::from_logits(MASK_SIDE, &logits), details, logits, boxes })
}

fn attach_auto_details(req: &SegmentRequest<'_>, label: &str, found: &mut TextSegmentation) -> bool {
    if synthetic_mode() {
        return false;
    }
    let faces = segment::face_refine_for_key(label)
        .filter(|_| face_parse::available())
        .zip(req.semantics.filter(|sem| !sem.faces.is_empty()));
    let band = segment::matte_band_for_prompt(label).filter(|_| matting::available());
    if faces.is_none() && band.is_none() {
        return false;
    }
    let Ok(shared) = request_frame(req) else {
        return false;
    };
    let (rgb, w, h) = (&shared.rgb, shared.width, shared.height);
    let details = match (faces, band) {
        (Some((spec, sem)), _) => {
            let boxes: Vec<[f32; 4]> = sem.faces.iter().map(|f| f.box_norm).collect();
            let parsed = segment::parse_faces(shared.key, rgb, w, h, &boxes).unwrap_or_default();
            segment::refine_with_faces(&mut found.logits, &parsed, spec, None)
        }
        (None, Some(band)) => segment::vitmatte_tiles(rgb, w, h, &found.logits, MASK_SIDE, band).unwrap_or_default(),
        (None, None) => Vec::new(),
    };
    if details.is_empty() {
        return false;
    }
    found.seg = SegMask::from_logits(MASK_SIDE, &found.logits);
    found.details = details;
    true
}

fn matte_detail(
    req: &SegmentRequest<'_>,
    coarse_logits: &[f32],
    rect: [f64; 4],
    band: matting::TrimapBand,
) -> Result<Option<SegMask>, String> {
    let Crop { rgb, width: w, height: h, rect: actual_rect } = detail_crop(req, rect)?;
    let mut local = segment::resample_logits(coarse_logits, MASK_SIDE, segment::WHOLE, MATTE_DETAIL_SIDE, actual_rect);
    let tiles = segment::vitmatte_tiles(&rgb, w, h, &local, MATTE_DETAIL_SIDE, band)?;
    if tiles.is_empty() {
        return Ok(None);
    }
    for tile in &tiles {
        if let (Some(logits), Some(bounds)) = (tile.logits(), tile.bounds()) {
            segment::paste_patch(&mut local, MATTE_DETAIL_SIDE, segment::WHOLE, &logits, tile.side as usize, bounds, segment::Paste::Replace);
        }
    }
    Ok(Some(SegMask::from_logits_in(MATTE_DETAIL_SIDE, &local, actual_rect)))
}

pub struct TextDetailSpec<'a> {
    pub text: &'a str,
    pub exclude: Option<&'a str>,
    pub threshold: f32,
    pub gate_person: bool,
    pub gate_face: bool,
    pub refine_with_tracker: bool,
    pub skin_complete: bool,
}

pub fn segment_text_detail(
    req: &SegmentRequest<'_>,
    spec: &TextDetailSpec<'_>,
    coarse_logits: &[f32],
    rect: [f64; 4],
    priority: Priority,
) -> Result<Option<SegMask>, String> {
    if !available() || synthetic_mode() {
        return Ok(None);
    }
    if let Some(band) = detail_matte_band(Some(spec.text), coarse_logits) {
        return matte_detail(req, coarse_logits, rect, band);
    }
    if !detail_has_boundary(coarse_logits, rect) {
        return Ok(None);
    }
    let Crop { rgb, width: w, height: h, rect: actual_rect } = detail_crop(req, rect)?;
    let rgb_for_skin = spec.skin_complete.then(|| rgb.clone());
    let resp = send_operation_response(
        req.photo_key,
        priority,
        req.owner,
        true,
        req.cancel,
        || Ok((rgb, w, h)),
        Operation::TextInstances {
            text: spec.text.to_string(),
            threshold: spec.threshold,
            refine_with_tracker: spec.refine_with_tracker,
            exclude: spec.exclude.map(str::to_string),
        },
    )?;
    let (fine, excluded) = match resp {
        Response::Instances { merged, excluded, .. } => (merged, excluded),
        Response::Mask(m) => (m, None),
        Response::Multi { best, mut masks } => (
            if best < masks.len() { Some(masks.swap_remove(best)) } else { masks.into_iter().next() },
            None,
        ),
    };
    let Some(mut fine_logits) = fine else { return Ok(None) };
    if let Some(ref skin_rgb) = rgb_for_skin {
        complete_skin_in_person(&mut fine_logits, excluded.as_deref(), RgbSlice { data: skin_rgb, w, h }, req.semantics, spec.gate_face, actual_rect);
    }
    subtract_excluded(&mut fine_logits, excluded.as_deref());
    if spec.gate_person || spec.gate_face {
        gate_logits_with_target(&mut fine_logits, req.semantics, spec.gate_person, spec.gate_face, actual_rect);
    }
    clamp_detail_to_coarse(coarse_logits, &mut fine_logits, actual_rect);
    let (iou, recall) = patch_iou_and_recall(coarse_logits, &fine_logits, actual_rect);
    if iou < 0.48 || recall < 0.72 {
        return Ok(None);
    }
    Ok(Some(SegMask::from_logits_in(MASK_SIDE, &fine_logits, actual_rect)))
}

pub fn segment_prompt_detail(
    req: &SegmentRequest<'_>,
    clicks: &[[f32; 3]],
    box_rect: Option<[f32; 4]>,
    coarse_logits: &[f32],
    rect: [f64; 4],
    priority: Priority,
) -> Result<Option<SegMask>, String> {
    if !available() || synthetic_mode() || !detail_has_boundary(coarse_logits, rect) {
        return Ok(None);
    }
    if let Some(band) = detail_matte_band(None, coarse_logits) {
        return matte_detail(req, coarse_logits, rect, band);
    }
    let Crop { rgb, width: w, height: h, rect: actual_rect } = detail_crop(req, rect)?;
    let rw = (actual_rect[2] - actual_rect[0]).max(1e-6) as f32;
    let rh = (actual_rect[3] - actual_rect[1]).max(1e-6) as f32;
    let mapped_clicks: Vec<[f32; 3]> = clicks
        .iter()
        .filter_map(|&[x, y, pos]| {
            let u = (x - actual_rect[0] as f32) / rw;
            let v = (y - actual_rect[1] as f32) / rh;
            ((0.0..=1.0).contains(&u) && (0.0..=1.0).contains(&v)).then_some([u, v, pos])
        })
        .collect();
    let mapped_box = box_rect.and_then(|[x0, y0, x1, y1]| {
        let u0 = ((x0.min(x1) - actual_rect[0] as f32) / rw).clamp(0.0, 1.0);
        let v0 = ((y0.min(y1) - actual_rect[1] as f32) / rh).clamp(0.0, 1.0);
        let u1 = ((x0.max(x1) - actual_rect[0] as f32) / rw).clamp(0.0, 1.0);
        let v1 = ((y0.max(y1) - actual_rect[1] as f32) / rh).clamp(0.0, 1.0);
        (u1 - u0 > 0.02 && v1 - v0 > 0.02).then_some([u0, v0, u1, v1])
    });
    if mapped_box.is_none() && !mapped_clicks.iter().any(|c| c[2] > 0.5) {
        return Ok(None);
    }
    let op = match mapped_box {
        Some(b) => Operation::Prompt { clicks: mapped_clicks.clone(), box_rect: Some(b) },
        None => Operation::Clicks(mapped_clicks.clone()),
    };
    let fine = send_operation(req.photo_key, priority, req.owner, true, req.cancel, || Ok((rgb, w, h)), op)?;
    let Some(fine_logits) = fine else { return Ok(None) };
    let side = MASK_SIDE;
    let clicks_ok = mapped_clicks.iter().all(|&[u, v, pos]| {
        let ix = ((u * side as f32).floor() as usize).min(side - 1);
        let iy = ((v * side as f32).floor() as usize).min(side - 1);
        let l = fine_logits[iy * side + ix];
        if pos > 0.5 { l > -0.5 } else { l < 0.5 }
    });
    if !clicks_ok || patch_iou(coarse_logits, &fine_logits, actual_rect) < 0.42 {
        return Ok(None);
    }
    Ok(Some(SegMask::from_logits_in(MASK_SIDE, &fine_logits, actual_rect)))
}

pub fn missing_model_message() -> String {
    let dir = default_install_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "~/Library/Application Support/Filmlab/Models/sam3".into());
    format!("SAM 3 weights not installed. Run `HF_TOKEN=hf_... scripts/install-sam3.sh` (installs to {dir}).")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_worker_is_retired_near_its_idle_exit_or_recycled_at_a_new_photo_after_its_encode_budget() {
        let mut wear = Wear::new();
        wear.encodes = 19;
        assert_eq!(wear.due(true, 20), None);
        wear.encodes = 20;
        assert_eq!(wear.due(false, 20), None);
        assert_eq!(wear.due(true, 20), Some(Retire::Recycle));
        wear.used = Instant::now() - (worker_idle() - IDLE_MARGIN);
        assert_eq!(wear.due(false, usize::MAX), Some(Retire::Idle));
        wear.used = Instant::now() - (worker_idle() - IDLE_MARGIN * 2);
        assert_eq!(wear.due(false, usize::MAX), None);
    }

    #[test]
    fn detail_passes_need_a_coarse_boundary_in_their_rect() {
        let side = MASK_SIDE;
        let mut coarse = vec![-8.0f32; side * side];
        assert!(!detail_has_boundary(&coarse, [0.0, 0.0, 1.0, 1.0]));
        for y in side / 4..side / 2 {
            for x in side / 4..side / 2 {
                coarse[y * side + x] = 8.0;
            }
        }
        assert!(detail_has_boundary(&coarse, [0.2, 0.2, 0.6, 0.6]));
        assert!(!detail_has_boundary(&coarse, [0.3, 0.3, 0.45, 0.45]));
        assert!(!detail_has_boundary(&coarse, [0.6, 0.6, 1.0, 1.0]));
        assert!(plan_detail_regions(&coarse, &[], 4).iter().all(|r| detail_has_boundary(&coarse, *r)));
    }

    #[test]
    fn only_a_worker_that_left_cleanly_is_retried() {
        use std::os::unix::process::ExitStatusExt;
        let closed = Failure::Closed("connection reset".into());
        let clean = Some(ExitStatus::from_raw(0));
        let killed = Some(ExitStatus::from_raw(libc::SIGKILL));
        assert!(left_idle(&closed, clean, false));
        assert!(!left_idle(&closed, clean, true));
        assert!(!left_idle(&closed, killed, false));
        assert!(!left_idle(&closed, None, false));
        assert!(!left_idle(&Failure::Refused("SAM model unavailable".into()), clean, false));
    }

    #[test]
    fn synthetic_clicks_and_text_build_valid_segmasks_and_planes() {
        let logits = synthetic_click_logits(&[[0.5, 0.5, 1.0], [0.5, 0.5, 0.0]]);
        let seg = SegMask::from_logits(MASK_SIDE, &logits);
        assert_eq!(seg.side as usize, MASK_SIDE);
        assert!(logits[(MASK_SIDE / 2) * MASK_SIDE + (MASK_SIDE / 2)] < 0.0);

        let sky = synthetic_text_logits("sky").expect("sky logits");
        let plane = logits_to_plane(SemanticKind::Sky, &sky, 64, 48).expect("sky plane");
        assert_eq!(plane.kind, SemanticKind::Sky);
        assert_eq!(plane.tier, TIER_SAM3);
        assert!(plane.alpha[0] > 200);
        assert!(plane.alpha[64 * 47] < 20);
    }

    #[test]
    fn auto_gate_skips_indoor_and_accepts_landscapes() {
        let indoor = SceneSemantics::new(
            32,
            32,
            Vec::new(),
            Vec::new(),
            vec![("indoor".into(), 0.92), ("bedroom".into(), 0.78)],
            0,
        );
        let outdoor = SceneSemantics::new(
            32,
            32,
            Vec::new(),
            Vec::new(),
            vec![("outdoor".into(), 0.95), ("blue_sky".into(), 0.82)],
            0,
        );
        assert!(!should_auto_refine(&indoor));
        assert!(should_auto_refine(&outdoor));
    }

    #[test]
    fn detail_regions_cover_small_objects_horizons_and_multi_instances() {
        let small = synthetic_click_logits(&[[0.5, 0.5, 1.0]]);
        let rect = plan_detail_region(&small).expect("small object gets detail rect");
        assert!(rect[2] - rect[0] < 0.84);

        let full = vec![4.0f32; MASK_SIDE * MASK_SIDE];
        assert!(plan_detail_regions(&full, &[], 4).is_empty());

        let sky = synthetic_text_logits("sky").expect("sky");
        let sky_tiles = plan_detail_regions(&sky, &[], 4);
        assert_eq!(sky_tiles.len(), 2, "horizon band should produce 2 overlapping high-res horizon tiles");
        assert!(sky_tiles[0][3] - sky_tiles[0][1] < 0.60);

        let two_boxes = [[0.10f32, 0.20, 0.35, 0.65], [0.62, 0.22, 0.88, 0.70]];
        let inst_tiles = plan_detail_regions(&sky, &two_boxes, 4);
        assert_eq!(inst_tiles.len(), 2, "two distinct instances should get 2 dedicated crops");
    }

    #[test]
    fn suggest_targets_adapts_to_portrait_and_landscape() {
        let portrait = SceneSemantics::new(
            32,
            32,
            vec![SemanticPlane { kind: SemanticKind::Person, tier: 1, reliability: 0.9, alpha: vec![255; 32 * 32] }],
            Vec::new(),
            vec![("indoor".into(), 0.9)],
            1,
        );
        let p_keys: Vec<&str> = suggest_targets(Some(&portrait)).into_iter().map(|t| t.key).collect();
        assert!(p_keys.contains(&"person"));
        assert!(p_keys.contains(&"background"));
        assert!(!portrait_targets(Some(&portrait)).is_empty());

        let landscape = SceneSemantics::new(
            32,
            32,
            Vec::new(),
            Vec::new(),
            vec![("outdoor".into(), 0.95), ("blue_sky".into(), 0.88), ("forest".into(), 0.72), ("ocean".into(), 0.65)],
            1,
        );
        let l_keys: Vec<&str> = suggest_targets(Some(&landscape)).into_iter().map(|t| t.key).collect();
        assert!(l_keys.contains(&"sky"));
        assert!(l_keys.contains(&"foliage"));
        assert!(l_keys.contains(&"water"));
    }

    fn connected_pair() -> (Client, std::net::TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let client = Client::connect(&listener.local_addr().expect("address").to_string()).expect("connect");
        let (server, _) = listener.accept().expect("accept");
        (client, server)
    }

    fn active_with(pid: u32, canceller: Canceller) -> ActiveChild {
        ActiveChild {
            pid,
            inflight: Some((Priority::AutoSam3, JobOwner::UiAuto(1), "photo".into())),
            canceller: Some(canceller),
            active_leases: 1,
            last_encoded_key: Some("photo".into()),
        }
    }

    #[test]
    fn an_interrupted_request_is_cancelled_and_the_worker_stays_warm() {
        use std::io::Read;
        let (client, mut server) = connected_pair();
        let mut worker = Command::new("/bin/sleep").arg("5").spawn().expect("spawn sleep");
        let mut active = active_with(worker.id(), client.canceller().expect("canceller"));
        assert_eq!(active.stop_inflight(), None);
        assert!(active.inflight.is_none());
        assert!(active.request_was_stopped());
        assert_eq!(active.pid, worker.id());
        assert_eq!(active.last_encoded_key.as_deref(), Some("photo"));
        let mut frame = [9u8; 4];
        server.read_exact(&mut frame).expect("cancel frame");
        assert_eq!(frame, [0; 4]);
        assert!(matches!(worker.try_wait(), Ok(None)));
        let _ = worker.kill();
        let _ = worker.wait();
    }

    #[test]
    fn a_worker_that_cannot_hear_the_cancel_is_killed() {
        let (client, _server) = connected_pair();
        let canceller = client.canceller().expect("canceller");
        canceller.hang_up().expect("hang up");
        let mut active = active_with(4242, canceller);
        assert_eq!(active.stop_inflight(), Some(4242));
        assert_eq!(active.pid, 0);
        assert!(active.last_encoded_key.is_none());
    }

    fn disc_photo(cx: f32, cy: f32) -> (Vec<u8>, usize, usize) {
        let (w, h) = (INPUT, INPUT * 2 / 3);
        let mut rgb = Vec::with_capacity(w * h * 3);
        for y in 0..h {
            for x in 0..w {
                let inside = (x as f32 / w as f32 - cx).hypot(y as f32 / h as f32 - cy) < 0.15;
                rgb.extend(if inside { [220, 40, 30] } else { [70, 90 + (y * 60 / h) as u8, 120] });
            }
        }
        (rgb, w, h)
    }

    fn click(photo_key: &str, at: [f32; 2], rgb: impl FnOnce() -> Result<(Vec<u8>, usize, usize), String>) -> Vec<f32> {
        let op = Operation::Clicks(vec![[at[0], at[1], 1.0]]);
        send_operation(photo_key, Priority::InteractiveSam3, JobOwner::UiInteractive(0), false, None, rgb, op)
            .expect("click")
            .expect("mask")
    }

    fn connect_when_listening(addr: SocketAddr) -> Client {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match Client::connect(&addr.to_string()) {
                Ok(client) => return client,
                Err(why) if Instant::now() > deadline => panic!("SAM 3 worker never listened: {why}"),
                Err(_) => thread::sleep(Duration::from_millis(20)),
            }
        }
    }

    fn agreement(a: &[f32], b: &[f32]) -> f64 {
        let (both, either) = a.iter().zip(b).fold((0usize, 0usize), |(both, either), (a, b)| {
            (both + usize::from(*a > 0.0 && *b > 0.0), either + usize::from(*a > 0.0 || *b > 0.0))
        });
        both as f64 / either.max(1) as f64
    }

    #[test]
    fn a_revisited_photo_is_answered_by_key_and_hovers_like_a_click() {
        let Some(dir) = model_dir() else { return };
        let addr = free_loopback_addr().expect("address");
        thread::spawn(move || lightcraft_segment::remote::serve(addr, &dir, best_device(), WORKER_IDLE));
        let child = Command::new("/bin/sleep").arg("120").spawn().expect("spawn sleep");
        *WORKER.lock().unwrap_or_else(|e| e.into_inner()) = Some(WorkerSession { child, client: connect_when_listening(addr), photo: None, wear: Wear::new() });
        let (a, b) = ("00000000000000aa:0000000000000001", "00000000000000bb:0000000000000001");
        let first = click(a, [0.3, 0.5], || Ok(disc_photo(0.3, 0.5)));
        click(b, [0.7, 0.4], || Ok(disc_photo(0.7, 0.4)));
        assert!(!is_encoded_for(a));
        let started = Instant::now();
        let revisit = click(a, [0.3, 0.5], || Err("a revisit rendered the photo again".into()));
        let revisit_took = started.elapsed();
        assert!(is_encoded_for(a));
        let started = Instant::now();
        let Ok(Hover::Mask(hovered)) = hover(a, [0.3, 0.5], JobOwner::UiInteractive(0)) else { panic!("hover answered without a mask") };
        let hover_took = started.elapsed();
        eprintln!("revisit {revisit_took:?}, hover {hover_took:?}");
        assert!(agreement(&first, &revisit) > 0.98);
        assert!(agreement(&revisit, &hover_logits(&hovered)) > 0.9);
        assert_eq!(hover(b, [0.7, 0.4], JobOwner::UiInteractive(0)), Ok(Hover::Cold));
        shutdown_worker();
    }

    #[test]
    fn shutting_down_hangs_up_and_kills_a_worker_that_lingers() {
        use std::io::Read;
        let (client, mut server) = connected_pair();
        let child = Command::new("/bin/sleep").arg("5").spawn().expect("spawn sleep");
        let mut session = WorkerSession { child, client, photo: None, wear: Wear::new() };
        let started = Instant::now();
        session.shutdown();
        assert!(started.elapsed() < HANG_UP_WAIT + Duration::from_millis(500));
        let mut rest = [0u8; 1];
        assert_eq!(server.read(&mut rest).expect("hung up"), 0);
        assert!(session.child.try_wait().expect("reaped").is_some_and(|s| !s.success()));
    }
}
