pub mod coreml;

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsFd, AsRawFd, RawFd};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use filmlab_engine::core::{Decoded, DevelopSettings};
use filmlab_engine::darkroom::DepthMap;
use serde::{Deserialize, Serialize};

use crate::cache;
use crate::model_queue::Priority;

const WORKER_ENV: &str = "FILMLAB_DEPTH_WORKER";
const AVAILABLE_TTL: Duration = Duration::from_secs(15);
const WORKER_TIMEOUT: Duration = Duration::from_secs(60);
const WORKER_IDLE: Duration = Duration::from_secs(60);
const IDLE_MARGIN: Duration = Duration::from_secs(5);
const POLL_STEP: Duration = Duration::from_millis(25);
const RENDER_SIDE: usize = 1536;
const HEADER_LIMIT: usize = 1 << 20;
const FRAME_LIMIT: usize = 64 << 20;

static AVAILABLE_CACHE: Mutex<Option<(Instant, bool)>> = Mutex::new(None);
static ABANDONED: AtomicU64 = AtomicU64::new(0);
static WORKER: Mutex<Option<DepthWorker>> = Mutex::new(None);

pub fn cancel_active() {
    ABANDONED.fetch_add(1, Ordering::AcqRel);
}

fn stop_signal(cancel: Option<&AtomicBool>) -> impl Fn() -> bool + '_ {
    let epoch = ABANDONED.load(Ordering::Acquire);
    move || cancel.is_some_and(|c| c.load(Ordering::Relaxed)) || ABANDONED.load(Ordering::Acquire) != epoch
}

pub fn shutdown_worker() {
    if let Some(mut worker) = WORKER.lock().unwrap_or_else(|e| e.into_inner()).take() {
        worker.stop();
    }
}

pub fn shutdown_worker_if_idle() {
    if let Ok(mut slot) = WORKER.try_lock()
        && let Some(mut worker) = slot.take()
    {
        worker.stop();
    }
}

#[derive(Serialize, Deserialize)]
struct WorkerJob {
    path: String,
    facts: String,
    defaults: DevelopSettings,
    #[serde(default)]
    frame: Option<FrameShape>,
    #[serde(default)]
    focal_35mm: Option<f32>,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
struct FrameShape {
    width: usize,
    height: usize,
}

#[derive(Serialize, Deserialize, Debug, PartialEq)]
struct WorkerReply {
    error: Option<String>,
}

struct RenderedFrame {
    shape: FrameShape,
    rgba: Vec<u8>,
    focal_35mm: Option<f32>,
}

struct DepthWorker {
    child: Child,
    input: ChildStdin,
    output: ChildStdout,
    used: Instant,
    owed_replies: usize,
}

impl DepthWorker {
    fn spawn() -> Result<DepthWorker, String> {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let mut child = Command::new(exe)
            .env(WORKER_ENV, "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|e| format!("failed to launch depth worker: {e}"))?;
        let (Some(input), Some(output)) = (child.stdin.take(), child.stdout.take()) else {
            let _ = child.kill();
            let _ = child.wait();
            return Err("depth worker pipes missing".into());
        };
        Ok(DepthWorker { child, input, output, used: Instant::now(), owed_replies: 0 })
    }

    fn worn(&mut self) -> bool {
        self.used.elapsed() + IDLE_MARGIN >= WORKER_IDLE || !matches!(self.child.try_wait(), Ok(None))
    }

    fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    fn settle(&mut self, stopped: &dyn Fn() -> bool) -> Result<(), JobFailure> {
        while self.owed_replies > 0 {
            read_reply(&mut self.output, stopped, Instant::now() + WORKER_TIMEOUT)?;
            self.owed_replies -= 1;
            self.used = Instant::now();
        }
        Ok(())
    }

    fn run(&mut self, job: &WorkerJob, frame: &[u8], stopped: &dyn Fn() -> bool) -> Result<WorkerReply, JobFailure> {
        let header = serde_json::to_vec(job).map_err(|e| JobFailure::Worker(e.to_string()))?;
        self.settle(stopped)?;
        write_frame(&mut self.input, &header)
            .and_then(|()| write_frame(&mut self.input, frame))
            .and_then(|()| self.input.flush())
            .map_err(|e| JobFailure::Lost(e.to_string()))?;
        self.owed_replies += 1;
        self.used = Instant::now();
        let reply = read_reply(&mut self.output, stopped, Instant::now() + WORKER_TIMEOUT)?;
        self.owed_replies -= 1;
        self.used = Instant::now();
        Ok(reply)
    }
}

#[derive(Debug)]
enum JobFailure {
    Cancelled,
    TimedOut,
    Lost(String),
    Worker(String),
}

impl JobFailure {
    fn message(self) -> String {
        match self {
            JobFailure::Cancelled => "depth estimation cancelled".into(),
            JobFailure::TimedOut => "depth worker timed out".into(),
            JobFailure::Lost(why) => format!("depth worker stopped: {why}"),
            JobFailure::Worker(why) => why,
        }
    }
}

fn write_frame(out: &mut impl Write, data: &[u8]) -> std::io::Result<()> {
    let size = u32::try_from(data.len()).map_err(std::io::Error::other)?;
    out.write_all(&size.to_be_bytes())?;
    out.write_all(data)
}

fn read_frame(input: &mut impl Read, limit: usize) -> std::io::Result<Vec<u8>> {
    let mut size = [0u8; 4];
    input.read_exact(&mut size)?;
    let size = u32::from_be_bytes(size) as usize;
    if size > limit {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "depth frame exceeds limit"));
    }
    let mut data = vec![0u8; size];
    input.read_exact(&mut data)?;
    Ok(data)
}

fn complete_frame(buf: &[u8]) -> Option<&[u8]> {
    let size = u32::from_be_bytes(buf.get(..4)?.try_into().ok()?) as usize;
    buf.get(4..4 + size)
}

fn readable_within(fd: RawFd, wait: Duration) -> bool {
    let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
    let ms = wait.as_millis().min(i32::MAX as u128) as i32;
    unsafe { libc::poll(&mut pfd, 1, ms) != 0 }
}

fn read_reply(output: &mut ChildStdout, stopped: &dyn Fn() -> bool, deadline: Instant) -> Result<WorkerReply, JobFailure> {
    let fd = output.as_raw_fd();
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        if buf.is_empty() && stopped() {
            return Err(JobFailure::Cancelled);
        }
        if Instant::now() >= deadline {
            return Err(JobFailure::TimedOut);
        }
        if !readable_within(fd, POLL_STEP) {
            continue;
        }
        let n = output.read(&mut chunk).map_err(|e| JobFailure::Lost(e.to_string()))?;
        if n == 0 {
            return Err(JobFailure::Lost("worker exited".into()));
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.len() > HEADER_LIMIT {
            return Err(JobFailure::Lost("oversized reply".into()));
        }
        if let Some(frame) = complete_frame(&buf) {
            return serde_json::from_slice(frame).map_err(|e| JobFailure::Lost(e.to_string()));
        }
    }
}

pub trait DepthProvider: Send + Sync {
    fn available(&self) -> bool;
    fn estimate(&self, rgba: &[u8], w: usize, h: usize, focal_35mm: Option<f32>) -> Result<DepthMap, String>;
}

struct SyntheticDepthProvider;

impl DepthProvider for SyntheticDepthProvider {
    fn available(&self) -> bool {
        true
    }

    fn estimate(&self, _rgba: &[u8], w: usize, h: usize, _focal_35mm: Option<f32>) -> Result<DepthMap, String> {
        let (dw, dh) = if w >= h {
            (512usize, ((512 * h.max(1)) / w.max(1)).max(64))
        } else {
            (((512 * w.max(1)) / h.max(1)).max(64), 512usize)
        };
        Ok(DepthMap::synthetic(dw, dh))
    }
}

pub fn provider() -> Box<dyn DepthProvider> {
    if synthetic() {
        Box::new(SyntheticDepthProvider)
    } else {
        Box::new(coreml::CoreMlDepthProvider::default_location())
    }
}

fn synthetic() -> bool {
    std::env::var("FILMLAB_DEPTH").is_ok_and(|v| v == "synthetic")
}

/// Whether the Neural Engine's quick relative depth model is installed.
pub fn fast_available() -> bool {
    !synthetic() && coreml::FastDepthProvider::default_location().available()
}

pub fn can_estimate() -> bool {
    available() || fast_available()
}

pub fn available() -> bool {
    if synthetic() {
        return true;
    }
    if let Ok(cache) = AVAILABLE_CACHE.lock()
        && let Some((at, ok)) = *cache
        && at.elapsed() < AVAILABLE_TTL
    {
        return ok;
    }
    let ok = provider().available();
    if let Ok(mut cache) = AVAILABLE_CACHE.lock() {
        *cache = Some((Instant::now(), ok));
    }
    ok
}

pub fn f32_to_f16(v: f32) -> u16 {
    let bits = v.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let exp = ((bits >> 23) & 0xff) as i32;
    let frac = bits & 0x007f_ffff;
    if exp == 255 {
        return sign | 0x7c00 | u16::from(frac != 0);
    }
    let e = exp - 127 + 15;
    if e >= 31 {
        return sign | 0x7bff;
    }
    if e <= 0 {
        if e < -10 {
            return sign;
        }
        let m = (frac | 0x0080_0000) >> (14 - e);
        return sign | ((m + 1) >> 1) as u16;
    }
    let round = frac + 0x0fff + ((frac >> 13) & 1);
    if (round & 0x0080_0000) != 0 {
        let next_e = e + 1;
        if next_e >= 31 {
            return sign | 0x7bff;
        }
        return sign | ((next_e as u16) << 10);
    }
    sign | ((e as u16) << 10) | ((round >> 13) as u16)
}

pub fn f16_to_f32(h: u16) -> f32 {
    let sign = u32::from(h & 0x8000) << 16;
    let exp = u32::from((h >> 10) & 0x1f);
    let frac = u32::from(h & 0x03ff);
    let bits = if exp == 0 {
        if frac == 0 {
            sign
        } else {
            let mut m = frac;
            let mut e = -14i32;
            while (m & 0x0400) == 0 {
                m <<= 1;
                e -= 1;
            }
            m &= 0x03ff;
            sign | (((e + 127) as u32) << 23) | (m << 13)
        }
    } else if exp == 31 {
        sign | 0x7f80_0000 | (frac << 13)
    } else {
        sign | ((exp + 112) << 23) | (frac << 13)
    };
    f32::from_bits(bits)
}

pub fn estimate_for_file(path: &Path, facts: &str, defaults: &DevelopSettings, decoded: Option<Decoded>) -> Result<DepthMap, String> {
    estimate_for_file_cancellable(path, facts, defaults, decoded, None)
}

pub fn estimate_for_file_cancellable(
    path: &Path,
    facts: &str,
    defaults: &DevelopSettings,
    decoded: Option<Decoded>,
    cancel: Option<&AtomicBool>,
) -> Result<DepthMap, String> {
    let _zone = crate::profile::zone!("depth estimate");
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err("depth estimation cancelled".into());
    }
    let key = cache::key(path);
    if let Some(cached) = key.as_ref().and_then(cache::depth) {
        return Ok(cached);
    }
    if synthetic() {
        return estimate_in_process(path, facts, defaults, decoded);
    }
    if !available() {
        if !fast_available() {
            return Err("depth model is not installed".into());
        }
        if let Some(cached) = key.as_ref().and_then(cache::fast_depth) {
            return Ok(cached);
        }
        let rendered = render_for_depth(path, facts, defaults, decoded)?;
        return fast_depth(key.as_ref(), &rendered, cancel);
    }
    if std::env::var_os(WORKER_ENV).is_none()
        && let Some(k) = &key
    {
        return estimate_via_worker(path, facts, defaults, decoded, k, cancel);
    }
    estimate_in_process(path, facts, defaults, decoded)
}

/// Depth for `path` in two steps when the Neural Engine model is installed: its relative depth goes to `preview` in tens
/// of milliseconds, then Depth Pro's metric depth is returned. Without Depth Pro the quick depth is the answer, and
/// without the quick model this is `estimate_for_file_cancellable`.
pub fn estimate_progressive(
    path: &Path,
    facts: &str,
    defaults: &DevelopSettings,
    decoded: Option<Decoded>,
    cancel: Option<&AtomicBool>,
    preview: &mut dyn FnMut(&DepthMap),
) -> Result<DepthMap, String> {
    let key = cache::key(path);
    if let Some(cached) = key.as_ref().and_then(cache::depth) {
        return Ok(cached);
    }
    if !available() || !fast_available() {
        return estimate_for_file_cancellable(path, facts, defaults, decoded, cancel);
    }
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err("depth estimation cancelled".into());
    }
    let rendered = render_for_depth(path, facts, defaults, decoded)?;
    match fast_depth(key.as_ref(), &rendered, cancel) {
        Ok(quick) => preview(&quick),
        Err(why) => eprintln!("depth: quick estimate skipped: {why}"),
    }
    match &key {
        Some(k) if std::env::var_os(WORKER_ENV).is_none() => measure_in_worker(path, facts, defaults, k, cancel, &rendered),
        _ => estimate_rendered(path, &rendered.rgba, rendered.shape, rendered.focal_35mm),
    }
}

/// Estimates and caches the quick depth of `path` while the Neural Engine sits idle and the Mac is cool; returns
/// whether it is cached now. Gives way, without estimating, the moment anything else asks for a model.
pub fn prefetch_fast_depth(path: &Path, facts: &str, defaults: &DevelopSettings) -> Result<bool, String> {
    let Some(key) = cache::key(path) else { return Ok(false) };
    if cache::fast_depth(&key).is_some() || cache::depth(&key).is_some() {
        return Ok(true);
    }
    if !fast_available() || !crate::model_queue::thermal_nominal() {
        return Ok(false);
    }
    let rendered = render_for_depth(path, facts, defaults, None)?;
    let Some(lane) = crate::model_queue::lock_for_opportunistic().filter(|lane| !lane.preempted()) else { return Ok(false) };
    let quick = coreml::FastDepthProvider::default_location().estimate(&rendered.rgba, rendered.shape.width, rendered.shape.height, rendered.focal_35mm)?;
    drop(lane);
    cache::store_fast_depth(&key, &quick);
    Ok(true)
}

fn fast_depth(key: Option<&cache::Key>, rendered: &RenderedFrame, cancel: Option<&AtomicBool>) -> Result<DepthMap, String> {
    if let Some(cached) = key.and_then(cache::fast_depth) {
        return Ok(cached);
    }
    let _lane = crate::model_queue::lock_for_neural_engine(Priority::ActiveDepth, cancel).ok_or_else(|| "depth estimation cancelled".to_string())?;
    let quick = coreml::FastDepthProvider::default_location().estimate(&rendered.rgba, rendered.shape.width, rendered.shape.height, rendered.focal_35mm)?;
    if let Some(key) = key {
        cache::store_fast_depth(key, &quick);
    }
    Ok(quick)
}

fn render_for_depth(path: &Path, facts: &str, defaults: &DevelopSettings, decoded: Option<Decoded>) -> Result<RenderedFrame, String> {
    let focal_35mm = crate::semantics::header::focal_length_35mm(path)?;
    let frame = crate::perf::background(|| crate::ml::frame::frame(path, facts, defaults, decoded))?;
    let (rgba, width, height) = frame.rgba_within(RENDER_SIDE);
    Ok(RenderedFrame { shape: FrameShape { width, height }, rgba, focal_35mm })
}

fn estimate_in_process(path: &Path, facts: &str, defaults: &DevelopSettings, decoded: Option<Decoded>) -> Result<DepthMap, String> {
    let key = cache::key(path);
    if let Some(cached) = key.as_ref().and_then(cache::depth) {
        return Ok(cached);
    }
    if !provider().available() {
        return Err("depth model is not installed".into());
    }
    let rendered = render_for_depth(path, facts, defaults, decoded)?;
    estimate_rendered(path, &rendered.rgba, rendered.shape, rendered.focal_35mm)
}

fn estimate_rendered(path: &Path, rgba: &[u8], shape: FrameShape, focal_35mm: Option<f32>) -> Result<DepthMap, String> {
    if shape.width == 0 || shape.height == 0 || rgba.len() != shape.width * shape.height * 4 {
        return Err(format!("depth frame {}x{} holds {} bytes", shape.width, shape.height, rgba.len()));
    }
    let map = provider().estimate(rgba, shape.width, shape.height, focal_35mm)?;
    if let Some(k) = cache::key(path) {
        cache::store_depth(&k, &map);
    }
    Ok(map)
}

// why: Core ML holds ~4.9 GiB of Metal memory and can throw foreign ObjC/C++ exceptions under GPU contention;
// running inference in a worker isolates crashes, and the worker exits after WORKER_IDLE to return GPU memory to macOS
fn estimate_via_worker(
    path: &Path,
    facts: &str,
    defaults: &DevelopSettings,
    decoded: Option<Decoded>,
    key: &cache::Key,
    cancel: Option<&AtomicBool>,
) -> Result<DepthMap, String> {
    if let Some(cached) = cache::depth(key) {
        return Ok(cached);
    }
    let rendered = render_for_depth(path, facts, defaults, decoded)?;
    measure_in_worker(path, facts, defaults, key, cancel, &rendered)
}

fn measure_in_worker(
    path: &Path,
    facts: &str,
    defaults: &DevelopSettings,
    key: &cache::Key,
    cancel: Option<&AtomicBool>,
    rendered: &RenderedFrame,
) -> Result<DepthMap, String> {
    let _guard = crate::model_queue::lock_for_depth(cancel).ok_or_else(|| "depth estimation cancelled".to_string())?;
    if let Some(cached) = cache::depth(key) {
        return Ok(cached);
    }
    let job = WorkerJob {
        path: path.to_string_lossy().into_owned(),
        facts: facts.to_string(),
        defaults: defaults.clone(),
        frame: Some(rendered.shape),
        focal_35mm: rendered.focal_35mm,
    };
    let frame = rendered.rgba.as_slice();
    let mut slot = WORKER.lock().unwrap_or_else(|e| e.into_inner());
    let stopped = stop_signal(cancel);
    let mut retried = false;
    loop {
        if stopped() {
            return Err("depth estimation cancelled".into());
        }
        if slot.as_mut().is_some_and(DepthWorker::worn)
            && let Some(mut worn) = slot.take()
        {
            worn.stop();
        }
        let reused = slot.is_some();
        let worker = match slot.as_mut() {
            Some(w) => w,
            None => slot.insert(DepthWorker::spawn()?),
        };
        let failure = match worker.run(&job, frame, &stopped) {
            Ok(WorkerReply { error: None }) => {
                return cache::depth(key).ok_or_else(|| "depth worker did not write cached depth map".into());
            }
            Ok(WorkerReply { error: Some(why) }) => JobFailure::Worker(why),
            Err(failure) => failure,
        };
        let worker_stays_warm = matches!(failure, JobFailure::Worker(_) | JobFailure::Cancelled);
        if !worker_stays_warm && let Some(mut dead) = slot.take() {
            dead.stop();
        }
        let crashed = matches!(failure, JobFailure::Lost(_) | JobFailure::Worker(_));
        let left_idle = reused && matches!(failure, JobFailure::Lost(_));
        let sam3_held_memory = crate::semantics::sam3::worker_running();
        if retried || !crashed || !(left_idle || sam3_held_memory) {
            return Err(failure.message());
        }
        if sam3_held_memory {
            crate::semantics::sam3::shutdown_worker();
        }
        eprintln!("depth: retrying after {}", failure.message());
        retried = true;
    }
}

fn run_job(job: &WorkerJob, frame: Vec<u8>) -> Result<(), String> {
    let path = Path::new(&job.path);
    match job.frame {
        Some(shape) => estimate_rendered(path, &frame, shape, job.focal_35mm).map(drop),
        None => estimate_in_process(path, &job.facts, &job.defaults, None).map(drop),
    }
}

pub fn run_worker() -> i32 {
    let mut input = match std::io::stdin().as_fd().try_clone_to_owned() {
        Ok(fd) => File::from(fd),
        Err(e) => {
            eprintln!("depth worker stdin: {e}");
            return 1;
        }
    };
    let mut output = match std::io::stdout().as_fd().try_clone_to_owned() {
        Ok(fd) => File::from(fd),
        Err(e) => {
            eprintln!("depth worker stdout: {e}");
            return 1;
        }
    };
    unsafe {
        libc::dup2(libc::STDERR_FILENO, libc::STDOUT_FILENO);
    }
    loop {
        if !readable_within(input.as_raw_fd(), WORKER_IDLE) {
            return 0;
        }
        let header = match read_frame(&mut input, HEADER_LIMIT) {
            Ok(h) => h,
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return 0,
            Err(e) => {
                eprintln!("depth worker stdin: {e}");
                return 1;
            }
        };
        let frame = match read_frame(&mut input, FRAME_LIMIT) {
            Ok(f) => f,
            Err(e) => {
                eprintln!("depth worker stdin: {e}");
                return 1;
            }
        };
        let outcome = serde_json::from_slice::<WorkerJob>(&header).map_err(|e| e.to_string()).and_then(|job| run_job(&job, frame));
        let reply = WorkerReply { error: outcome.err() };
        let sent = serde_json::to_vec(&reply)
            .map_err(std::io::Error::other)
            .and_then(|bytes| write_frame(&mut output, &bytes))
            .and_then(|()| output.flush());
        if let Err(e) = sent {
            eprintln!("depth worker stdout: {e}");
            return 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip_and_partial_reads_wait_for_the_rest() {
        let mut wire = Vec::new();
        let reply = WorkerReply { error: Some("no model".into()) };
        write_frame(&mut wire, &serde_json::to_vec(&reply).unwrap()).unwrap();
        assert!(complete_frame(&wire[..wire.len() - 1]).is_none());
        assert!(complete_frame(&wire[..3]).is_none());
        let body = complete_frame(&wire).expect("whole frame");
        assert_eq!(serde_json::from_slice::<WorkerReply>(body).unwrap(), reply);
        let mut cursor = std::io::Cursor::new(wire);
        assert!(read_frame(&mut cursor, 4).is_err());
    }

    fn scripted_worker(script: &str) -> DepthWorker {
        let mut child = Command::new("/bin/sh")
            .arg("-c")
            .arg(script)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn scripted worker");
        let (input, output) = (child.stdin.take().expect("stdin"), child.stdout.take().expect("stdout"));
        DepthWorker { child, input, output, used: Instant::now(), owed_replies: 0 }
    }

    fn job() -> WorkerJob {
        WorkerJob { path: "/tmp/a.dng".into(), facts: "{}".into(), defaults: DevelopSettings::default(), frame: None, focal_35mm: None }
    }

    #[test]
    fn an_abandoned_job_keeps_the_worker_warm_and_its_late_reply_is_skipped() {
        let mut worker = scripted_worker(r#"sleep 0.4; printf '\000\000\000\021{"error":"stale"}'; sleep 0.1; printf '\000\000\000\016{"error":null}'; sleep 5"#);
        let started = Instant::now();
        let abandoned = worker.run(&job(), &[], &|| started.elapsed() > Duration::from_millis(100));
        assert!(matches!(abandoned, Err(JobFailure::Cancelled)), "{abandoned:?}");
        assert_eq!(worker.owed_replies, 1);
        assert!(!worker.worn());
        let next = worker.run(&job(), &[], &|| false).expect("the next job's own reply");
        assert_eq!(next, WorkerReply { error: None });
        assert_eq!(worker.owed_replies, 0);
        worker.stop();
    }

    #[test]
    fn a_worker_that_exits_while_owing_a_reply_is_lost() {
        let mut worker = scripted_worker("exit 0");
        worker.owed_replies = 1;
        assert!(matches!(worker.run(&job(), &[], &|| false), Err(JobFailure::Lost(_))));
        worker.stop();
    }

    #[test]
    fn cancelling_stops_the_jobs_already_running_but_not_later_ones() {
        let running = stop_signal(None);
        assert!(!running());
        cancel_active();
        assert!(running());
        assert!(!stop_signal(None)());
    }
}
