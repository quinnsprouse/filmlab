use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};

const ROOMY_MEMORY: u64 = 16 << 30;
const WARM_MEMORY: u64 = 24 << 30;
const PRESSURE_NORMAL: i32 = 1;
const MEMORY_ENV: &str = "FILMLAB_MODEL_MEMORY_GB";

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Priority {
    Opportunistic = 0,
    AutoSam3 = 1,
    DetailSam3 = 2,
    PrepareSam3 = 3,
    ActiveDepth = 4,
    InteractiveSam3 = 5,
    SceneVision = 6,
    EdgeMatte = 7,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Lane {
    Gpu = 0,
    NeuralEngine = 1,
}

const LANES: usize = 2;

impl Priority {
    pub fn lane(self) -> Lane {
        match self {
            Priority::AutoSam3 | Priority::DetailSam3 | Priority::PrepareSam3 | Priority::ActiveDepth | Priority::InteractiveSam3 => Lane::Gpu,
            Priority::Opportunistic | Priority::SceneVision | Priority::EdgeMatte => Lane::NeuralEngine,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Ticket {
    priority: Priority,
    lane: Lane,
    seq: u64,
}

#[derive(Default)]
struct State {
    busy: [bool; LANES],
    seq: u64,
    waiters: Vec<Ticket>,
}

impl State {
    fn first_in_lane(&self, lane: Lane) -> Option<Ticket> {
        self.waiters
            .iter()
            .copied()
            .filter(|t| t.lane == lane)
            .max_by(|a, b| a.priority.cmp(&b.priority).then_with(|| b.seq.cmp(&a.seq)))
    }
}

struct Queue {
    state: Mutex<State>,
    changed: Condvar,
    asked: AtomicU64,
}

impl Queue {
    fn new() -> Queue {
        Queue { state: Mutex::new(State::default()), changed: Condvar::new(), asked: AtomicU64::new(0) }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn acquire(&'static self, priority: Priority, lane: Lane, cancel: Option<&AtomicBool>) -> Option<ModelGuard> {
        if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
            return None;
        }
        let mut s = self.lock();
        s.seq += 1;
        let ticket = Ticket { priority, lane, seq: s.seq };
        s.waiters.push(ticket);
        self.asked.fetch_add(1, Ordering::AcqRel);
        loop {
            if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
                s.waiters.retain(|&t| t != ticket);
                self.changed.notify_all();
                return None;
            }
            if !s.busy[lane as usize] && s.first_in_lane(lane) == Some(ticket) {
                s.waiters.retain(|&t| t != ticket);
                s.busy[lane as usize] = true;
                return Some(ModelGuard { lane, queue: self });
            }
            s = self.changed.wait(s).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn acquire_idle(&'static self) -> Option<OpportunisticGuard> {
        let mut s = self.lock();
        if s.busy.iter().any(|&busy| busy) || !s.waiters.is_empty() {
            return None;
        }
        s.busy[Lane::NeuralEngine as usize] = true;
        let asked = self.asked.load(Ordering::Acquire);
        Some(OpportunisticGuard { guard: ModelGuard { lane: Lane::NeuralEngine, queue: self }, asked })
    }
}

fn queue() -> &'static Queue {
    static Q: OnceLock<Queue> = OnceLock::new();
    Q.get_or_init(Queue::new)
}

pub struct ModelGuard {
    lane: Lane,
    queue: &'static Queue,
}

/// The Neural Engine lane, held for work nobody asked for; it is to be dropped as soon as `preempted` says so.
pub struct OpportunisticGuard {
    guard: ModelGuard,
    asked: u64,
}

impl OpportunisticGuard {
    pub fn lane(&self) -> Lane {
        self.guard.lane()
    }

    /// Whether anyone has asked for a model since this was taken, or the Mac has warmed up.
    pub fn preempted(&self) -> bool {
        self.asked_since() || !thermal_nominal()
    }

    fn asked_since(&self) -> bool {
        self.guard.queue.asked.load(Ordering::Acquire) != self.asked
    }
}

impl ModelGuard {
    pub fn lane(&self) -> Lane {
        self.lane
    }
}

impl Drop for ModelGuard {
    fn drop(&mut self) {
        self.queue.lock().busy[self.lane as usize] = false;
        self.queue.changed.notify_all();
    }
}

pub fn wake_all() {
    let q = queue();
    let _s = q.state.lock().unwrap_or_else(|e| e.into_inner());
    q.changed.notify_all();
}

fn acquire(priority: Priority, cancel: Option<&AtomicBool>) -> Option<ModelGuard> {
    queue().acquire(priority, priority.lane(), cancel)
}

pub fn physical_memory() -> u64 {
    static MEMORY: OnceLock<u64> = OnceLock::new();
    *MEMORY.get_or_init(|| {
        let from_env = std::env::var(MEMORY_ENV).ok().and_then(|v| v.trim().parse::<u64>().ok()).map(|gb| gb << 30);
        from_env.unwrap_or_else(crate::perf::memory_bytes)
    })
}

pub fn models_share_memory() -> bool {
    room_for_both(physical_memory())
}

fn room_for_both(memory: u64) -> bool {
    memory >= ROOMY_MEMORY
}

pub fn roomy_for_warm_models() -> bool {
    physical_memory() >= WARM_MEMORY
}

pub fn keep_models_warm() -> bool {
    stays_warm(physical_memory(), pressure_level())
}

fn stays_warm(memory: u64, pressure: i32) -> bool {
    memory >= WARM_MEMORY && pressure <= PRESSURE_NORMAL
}

fn pressure_level() -> i32 {
    let mut level: i32 = 0;
    let mut size = std::mem::size_of::<i32>();
    let read = unsafe {
        libc::sysctlbyname(c"kern.memorystatus_vm_pressure_level".as_ptr(), (&raw mut level).cast(), &mut size, std::ptr::null_mut(), 0)
    };
    if read == 0 { level } else { PRESSURE_NORMAL + 1 }
}

pub fn lock_for_depth(cancel: Option<&AtomicBool>) -> Option<ModelGuard> {
    let guard = acquire(Priority::ActiveDepth, cancel)?;
    if !models_share_memory() {
        crate::semantics::sam3::shutdown_worker();
    }
    Some(guard)
}

pub fn lock_for_sam3(priority: Priority, cancel: Option<&AtomicBool>, target_key: Option<&str>) -> Option<ModelGuard> {
    if priority == Priority::InteractiveSam3 {
        crate::semantics::sam3::preempt_for_interactive(target_key);
    }
    let guard = acquire(priority, cancel)?;
    if !models_share_memory() {
        crate::depth::shutdown_worker_if_idle();
    }
    Some(guard)
}

pub fn lock_for_neural_engine(priority: Priority, cancel: Option<&AtomicBool>) -> Option<ModelGuard> {
    queue().acquire(priority, Lane::NeuralEngine, cancel)
}

/// The Neural Engine lane for idle pre-analysis, only while no model is running or asked for and the Mac is cool;
/// never waits.
pub fn lock_for_opportunistic() -> Option<OpportunisticGuard> {
    if !thermal_nominal() {
        return None;
    }
    queue().acquire_idle()
}

pub fn thermal_nominal() -> bool {
    use objc2_foundation::{NSProcessInfo, NSProcessInfoThermalState};
    NSProcessInfo::processInfo().thermalState() == NSProcessInfoThermalState::Nominal
}

#[cfg(test)]
mod tests {
    use super::*;

    fn private_queue() -> &'static Queue {
        Box::leak(Box::new(Queue::new()))
    }

    #[test]
    fn lanes_run_side_by_side_but_each_runs_one_job() {
        let q = private_queue();
        let gpu = q.acquire(Priority::ActiveDepth, Lane::Gpu, None).expect("gpu lane");
        let ane = q.acquire(Priority::DetailSam3, Lane::NeuralEngine, None).expect("ane lane");
        assert_eq!(gpu.lane(), Lane::Gpu);
        assert_eq!(ane.lane(), Lane::NeuralEngine);
        let cancelled = AtomicBool::new(true);
        assert!(q.acquire(Priority::InteractiveSam3, Lane::Gpu, Some(&cancelled)).is_none());
        drop(gpu);
        drop(ane);
        assert!(q.acquire(Priority::InteractiveSam3, Lane::Gpu, None).is_some());
    }

    #[test]
    fn idle_work_takes_only_an_idle_queue_and_yields_to_the_first_real_request() {
        let q = private_queue();
        let busy = q.acquire(Priority::AutoSam3, Lane::Gpu, None).expect("gpu lane");
        assert!(q.acquire_idle().is_none());
        drop(busy);
        let idle = q.acquire_idle().expect("an idle queue");
        assert_eq!(idle.lane(), Lane::NeuralEngine);
        assert!(!idle.asked_since());
        let asking = std::thread::spawn(move || q.acquire(Priority::SceneVision, Lane::NeuralEngine, None).map(|g| g.lane()));
        while !idle.asked_since() {
            std::thread::yield_now();
        }
        assert!(q.acquire_idle().is_none());
        drop(idle);
        assert_eq!(asking.join().unwrap(), Some(Lane::NeuralEngine));
        assert!(Priority::Opportunistic < Priority::AutoSam3);
    }

    #[test]
    fn models_stay_warm_only_on_roomy_macs_without_memory_pressure() {
        assert!(stays_warm(24 << 30, PRESSURE_NORMAL));
        assert!(!stays_warm(16 << 30, PRESSURE_NORMAL));
        assert!(!stays_warm(32 << 30, 2));
        assert!((1..=4).contains(&pressure_level()));
    }
}
