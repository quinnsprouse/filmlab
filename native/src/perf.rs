use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use libc::qos_class_t;

/// How long every pool stays quiet before the GPU's scratch buffers and the pools' freed memory are handed back.
const SETTLE_AFTER: Duration = Duration::from_millis(2500);

fn cores(level: u32) -> usize {
    let name = std::ffi::CString::new(format!("hw.perflevel{level}.physicalcpu")).unwrap_or_default();
    let mut value: i32 = 0;
    let mut size = std::mem::size_of::<i32>();
    let ok = unsafe { libc::sysctlbyname(name.as_ptr(), (&raw mut value).cast(), &raw mut size, std::ptr::null_mut(), 0) } == 0;
    if ok { value.max(0) as usize } else { 0 }
}

fn pool(name: &'static str, threads: usize, class: qos_class_t) -> rayon::ThreadPool {
    rayon::ThreadPoolBuilder::new()
        .num_threads(threads.max(1))
        .thread_name(move |i| format!("filmlab-{name}-{i}"))
        .start_handler(move |_| unsafe {
            libc::pthread_set_qos_class_self_np(class, 0);
        })
        .build()
        .unwrap_or_else(|_| rayon::ThreadPoolBuilder::new().build().expect("a rayon pool"))
}

/// The Mac's physical memory in bytes.
pub fn memory_bytes() -> u64 {
    let name = std::ffi::CString::new("hw.memsize").unwrap_or_default();
    let mut value: u64 = 0;
    let mut size = std::mem::size_of::<u64>();
    let ok = unsafe { libc::sysctlbyname(name.as_ptr(), (&raw mut value).cast(), &raw mut size, std::ptr::null_mut(), 0) } == 0;
    if ok { value } else { 0 }
}

/// The process's physical footprint in bytes, what Activity Monitor shows as its memory.
pub fn footprint() -> u64 {
    let mut info: libc::rusage_info_v4 = unsafe { std::mem::zeroed() };
    let ok = unsafe { libc::proc_pid_rusage(libc::getpid(), libc::RUSAGE_INFO_V4, (&raw mut info).cast()) } == 0;
    if ok { info.ri_phys_footprint } else { 0 }
}

fn all_cores() -> usize {
    let total = cores(0) + cores(1);
    if total > 0 { total } else { std::thread::available_parallelism().map_or(8, |n| n.get()) }
}

fn interactive_cores() -> usize {
    let perf = cores(0);
    if perf > 0 { perf.max(4) } else { all_cores().min(8) }
}

fn initiated_cores() -> usize {
    let perf = cores(0);
    if perf > 0 { (perf + cores(1)).clamp(4, 14) } else { all_cores().min(14) }
}

fn decode_cores() -> usize {
    let perf = cores(0);
    if perf > 0 { (perf + cores(1) / 2).clamp(4, 10) } else { all_cores().clamp(4, 10) }
}

// why: Apple silicon schedules by QoS: the loupe's renders run user-interactive on performance cores so slow E-cores
// never create straggler spin-waits, while thumbnails run at utility QoS on efficiency cores and yield to edits
static INTERACTIVE: OnceLock<rayon::ThreadPool> = OnceLock::new();
static DECODE: OnceLock<rayon::ThreadPool> = OnceLock::new();
static INITIATED: OnceLock<rayon::ThreadPool> = OnceLock::new();
static BACKGROUND: OnceLock<rayon::ThreadPool> = OnceLock::new();

pub fn interactive<R: Send>(work: impl FnOnce() -> R + Send) -> R {
    let _job = Job::start();
    INTERACTIVE.get_or_init(|| pool("render", interactive_cores(), qos_class_t::QOS_CLASS_USER_INTERACTIVE)).install(work)
}

pub fn decode<R: Send>(work: impl FnOnce() -> R + Send) -> R {
    let _job = Job::start();
    DECODE.get_or_init(|| pool("decode", decode_cores(), qos_class_t::QOS_CLASS_USER_INTERACTIVE)).install(work)
}

/// The calling thread runs work someone waits on to see: the loupe's renders (`interactive`) or the UI.
pub fn urgent() -> bool {
    let mut class = qos_class_t::QOS_CLASS_UNSPECIFIED;
    let read = unsafe { libc::pthread_get_qos_class_np(libc::pthread_self(), &raw mut class, std::ptr::null_mut()) } == 0;
    read && matches!(class, qos_class_t::QOS_CLASS_USER_INTERACTIVE)
}

pub fn initiated<R: Send>(work: impl FnOnce() -> R + Send) -> R {
    let _job = Job::start();
    INITIATED.get_or_init(|| pool("export", initiated_cores(), qos_class_t::QOS_CLASS_USER_INITIATED)).install(work)
}

pub fn background<R: Send>(work: impl FnOnce() -> R + Send) -> R {
    let _job = Job::start();
    BACKGROUND.get_or_init(|| pool("index", (cores(1) / 2).clamp(2, 4), qos_class_t::QOS_CLASS_UTILITY)).install(work)
}

struct Activity {
    running: usize,
    ended: Option<Instant>,
    screen_poll: bool,
}

static ACTIVITY: Mutex<Activity> = Mutex::new(Activity { running: 0, ended: None, screen_poll: false });
static CHANGED: Condvar = Condvar::new();
static SETTLER: OnceLock<()> = OnceLock::new();

pub fn init() {
    SETTLER.get_or_init(|| {
        let _ = rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .thread_name(|i| format!("filmlab-global-{i}"))
            .start_handler(|_| unsafe {
                libc::pthread_set_qos_class_self_np(qos_class_t::QOS_CLASS_UTILITY, 0);
            })
            .build_global();
        let _ = std::thread::Builder::new().name("filmlab-settle".into()).spawn(settle);
    });
}

/// No pool has had work for `quiet`, or the work since it last had any has been settled.
pub fn quiet_for(quiet: Duration) -> bool {
    ACTIVITY.lock().is_ok_and(|a| a.running == 0 && a.ended.is_none_or(|t| t.elapsed() >= quiet))
}

/// One piece of work in a pool, from the start of `interactive`, `initiated` or `background` to its end.
struct Job;

impl Job {
    fn start() -> Job {
        init();
        if let Ok(mut a) = ACTIVITY.lock() {
            a.running += 1;
        }
        Job
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        if let Ok(mut a) = ACTIVITY.lock() {
            a.running = a.running.saturating_sub(1);
            a.ended = Some(Instant::now());
        }
        CHANGED.notify_all();
    }
}

pub fn poll_screen_soon() {
    init();
    if let Ok(mut a) = ACTIVITY.lock() {
        a.screen_poll = true;
    }
    CHANGED.notify_all();
}

pub fn settle_soon() {
    init();
    if let Ok(mut a) = ACTIVITY.lock()
        && a.running == 0
    {
        a.ended = Some(Instant::now());
    }
    CHANGED.notify_all();
}

// why: renders, decodes, exports and thumbnails (Develop's, agents' and the library's alike) grow the GPU's scratch
// buffers to the largest frame they drew and leave freed pages with the pool threads; once every pool has been quiet
// for a moment both go back, whichever work it was, so memory settles without each caller arranging it
fn settle() {
    loop {
        let Ok(mut a) = ACTIVITY.lock() else { return };
        let do_settle = loop {
            if std::mem::take(&mut a.screen_poll) {
                break false;
            }
            let quiet = a.ended.map(|t| t.elapsed()).filter(|_| a.running == 0);
            match quiet {
                Some(quiet) if quiet >= SETTLE_AFTER => break true,
                Some(quiet) => a = CHANGED.wait_timeout(a, SETTLE_AFTER - quiet).unwrap_or_else(|e| e.into_inner()).0,
                None => a = CHANGED.wait(a).unwrap_or_else(|e| e.into_inner()),
            }
        };
        if do_settle {
            a.ended = None;
        }
        drop(a);
        if !do_settle {
            crate::gpu::poll_screen();
            continue;
        }
        crate::gpu::trim_scratch_now();
        crate::gpu::poll_screen();
        collect_pools();
    }
}

// why: mimalloc keeps a thread's freed pages, and the freed frame buffers in its arenas, until that thread
// allocates again, which an idle pool never does; once work settles each pool thread and the arenas hand the
// memory back to macOS
fn collect_pools() {
    for pool in [&INTERACTIVE, &DECODE, &INITIATED, &BACKGROUND].into_iter().filter_map(OnceLock::get) {
        pool.broadcast(|_| unsafe { libmimalloc_sys::mi_collect(true) });
    }
    rayon::broadcast(|_| unsafe { libmimalloc_sys::mi_collect(true) });
    unsafe { libmimalloc_sys::mi_collect(true) };
}

pub fn collect_current_thread() {
    unsafe { libmimalloc_sys::mi_collect(true) };
}

pub fn give_back() {
    settle_soon();
}

pub fn watch_memory_pressure(on_pressure: impl Fn(bool) + Send + Sync + 'static) {
    use std::ffi::c_void;

    const WARN: libc::uintptr_t = 2;
    const CRITICAL: libc::uintptr_t = 4;

    unsafe extern "C" {
        static _dispatch_source_type_memorypressure: c_void;
        fn dispatch_get_global_queue(identifier: libc::intptr_t, flags: libc::uintptr_t) -> *mut c_void;
        fn dispatch_source_create(kind: *const c_void, handle: libc::uintptr_t, mask: libc::uintptr_t, queue: *mut c_void) -> *mut c_void;
        fn dispatch_set_context(object: *mut c_void, context: *mut c_void);
        fn dispatch_source_set_event_handler_f(source: *mut c_void, handler: extern "C" fn(*mut c_void));
        fn dispatch_source_get_data(source: *mut c_void) -> libc::uintptr_t;
        fn dispatch_resume(object: *mut c_void);
    }

    struct Ctx {
        source: *mut c_void,
        callback: Box<dyn Fn(bool) + Send + Sync>,
    }

    extern "C" fn handle(raw: *mut c_void) {
        let ctx = unsafe { &*(raw as *const Ctx) };
        let flags = unsafe { dispatch_source_get_data(ctx.source) };
        (ctx.callback)((flags & CRITICAL) != 0);
    }

    // why: the memory-pressure source lives for the lifetime of the app process
    unsafe {
        let queue = dispatch_get_global_queue(0, 0);
        let source = dispatch_source_create(&_dispatch_source_type_memorypressure, 0, WARN | CRITICAL, queue);
        if source.is_null() {
            return;
        }
        let ctx = Box::into_raw(Box::new(Ctx { source, callback: Box::new(on_pressure) }));
        dispatch_set_context(source, ctx.cast());
        dispatch_source_set_event_handler_f(source, handle);
        dispatch_resume(source);
    }
}
