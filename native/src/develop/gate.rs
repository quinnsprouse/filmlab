use std::sync::{Condvar, Mutex, OnceLock};

#[derive(Default)]
struct Lanes {
    urgent: bool,
    urgent_waiting: usize,
    background: bool,
}

impl Lanes {
    fn background_blocked(&self) -> bool {
        self.background || self.urgent || self.urgent_waiting > 0
    }
}

#[derive(Default)]
pub struct DecodeGate {
    lanes: Mutex<Lanes>,
    changed: Condvar,
}

pub struct DecodePermit<'a> {
    gate: &'a DecodeGate,
    urgent: bool,
}

impl DecodeGate {
    pub fn take(&self, urgent: bool) -> Option<DecodePermit<'_>> {
        let mut lanes = self.lanes.lock().ok()?;
        if urgent {
            lanes.urgent_waiting += 1;
            lanes = self.changed.wait_while(lanes, |l| l.urgent).ok()?;
            lanes.urgent_waiting -= 1;
            lanes.urgent = true;
        } else {
            lanes = self.changed.wait_while(lanes, |l| l.background_blocked()).ok()?;
            lanes.background = true;
        }
        Some(DecodePermit { gate: self, urgent })
    }
}

impl Drop for DecodePermit<'_> {
    fn drop(&mut self) {
        if let Ok(mut lanes) = self.gate.lanes.lock() {
            if self.urgent {
                lanes.urgent = false;
            } else {
                lanes.background = false;
            }
        }
        self.gate.changed.notify_all();
    }
}

pub fn decode_gate() -> &'static DecodeGate {
    static GATE: OnceLock<DecodeGate> = OnceLock::new();
    GATE.get_or_init(DecodeGate::default)
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use super::DecodeGate;

    const BLOCKED: Duration = Duration::from_millis(80);
    const PROMPT: Duration = Duration::from_secs(2);

    #[test]
    fn an_urgent_decode_starts_while_a_prefetch_runs() {
        let gate = &DecodeGate::default();
        let _prefetch = gate.take(false).expect("prefetch lane");
        std::thread::scope(|s| {
            let (sent, taken) = mpsc::channel();
            s.spawn(move || {
                let permit = gate.take(true);
                sent.send(permit.is_some()).expect("send");
            });
            assert_eq!(taken.recv_timeout(PROMPT), Ok(true));
        });
    }

    #[test]
    fn a_prefetch_waits_for_the_urgent_lane_to_empty() {
        let gate = &DecodeGate::default();
        let urgent = gate.take(true).expect("urgent lane");
        std::thread::scope(|s| {
            let (sent, taken) = mpsc::channel();
            s.spawn(move || {
                let permit = gate.take(false);
                sent.send(permit.is_some()).expect("send");
            });
            assert!(taken.recv_timeout(BLOCKED).is_err());
            drop(urgent);
            assert_eq!(taken.recv_timeout(PROMPT), Ok(true));
        });
    }

    #[test]
    fn urgent_decodes_run_one_at_a_time() {
        let gate = &DecodeGate::default();
        let first = gate.take(true).expect("urgent lane");
        std::thread::scope(|s| {
            let (sent, taken) = mpsc::channel();
            s.spawn(move || {
                let permit = gate.take(true);
                sent.send(permit.is_some()).expect("send");
            });
            assert!(taken.recv_timeout(BLOCKED).is_err());
            drop(first);
            assert_eq!(taken.recv_timeout(PROMPT), Ok(true));
        });
    }

    #[test]
    fn a_waiting_urgent_decode_goes_before_a_waiting_prefetch() {
        let gate = &DecodeGate::default();
        let first = gate.take(true).expect("urgent lane");
        std::thread::scope(|s| {
            let (urgent_sent, urgent_taken) = mpsc::channel();
            let (release, released) = mpsc::channel::<()>();
            s.spawn(move || {
                let permit = gate.take(true);
                urgent_sent.send(permit.is_some()).expect("send");
                released.recv().expect("release");
            });
            while gate.lanes.lock().expect("lanes").urgent_waiting == 0 {
                std::thread::yield_now();
            }
            let (prefetch_sent, prefetch_taken) = mpsc::channel();
            s.spawn(move || {
                let permit = gate.take(false);
                prefetch_sent.send(permit.is_some()).expect("send");
            });
            drop(first);
            assert_eq!(urgent_taken.recv_timeout(PROMPT), Ok(true));
            assert!(prefetch_taken.recv_timeout(BLOCKED).is_err());
            release.send(()).expect("release");
            assert_eq!(prefetch_taken.recv_timeout(PROMPT), Ok(true));
        });
    }
}
