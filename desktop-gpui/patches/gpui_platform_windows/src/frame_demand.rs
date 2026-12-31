//! Per-HWND demand shared by GPUI's UI thread and the compositor waiter.
use std::{
    sync::{Mutex, OnceLock},
    thread::Thread,
    time::{Duration, Instant},
};

#[derive(Default)]
pub(crate) struct FrameDemand {
    pub(crate) waiter: OnceLock<Thread>,
    due: Mutex<Option<Instant>>,
}

impl FrameDemand {
    pub(crate) fn request(&self) {
        self.schedule(Instant::now());
    }

    pub(crate) fn schedule(&self, at: Instant) {
        let mut due = self.due.lock().unwrap();
        if due.is_none_or(|old| at < old) {
            *due = Some(at);
            drop(due);
            // unpark retains a token even when the waiter is between its
            // last demand check and park_timeout.
            if let Some(thread) = self.waiter.get() {
                thread.unpark();
            }
        }
    }

    pub(crate) fn delay(&self, now: Instant) -> Option<Duration> {
        self.due
            .lock()
            .unwrap()
            .map(|at| at.saturating_duration_since(now))
    }

    pub(crate) fn take_due(&self, now: Instant) -> bool {
        self.due.lock().unwrap().take_if(|at| *at <= now).is_some()
    }
}

// Keep the retained scene pending until DXGI accepts it. Limit fast retries
// to two vblanks, then probe at 10 Hz. New input always preempts that delay.
#[derive(Default)]
pub(crate) struct Presentation {
    busy: std::cell::Cell<u8>,
}

impl Presentation {
    pub(crate) fn pending(&self) -> bool {
        self.busy.get() != 0
    }

    pub(crate) fn finish(&self, submitted: Option<bool>, demand: &FrameDemand) -> bool {
        if submitted != Some(false) {
            self.busy.set(0);
            return false;
        }
        let count = self.busy.get().saturating_add(1);
        self.busy.set(count);
        if count == 3 {
            log::warn!("Present busy, backing off for 100 ms");
        }
        let slow = count > 2;
        let delay = if slow {
            Duration::from_millis(100)
        } else {
            Duration::ZERO
        };
        demand.schedule(Instant::now() + delay);
        slow
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_and_mid_frame_rearm() {
        let demand = FrameDemand::default();
        demand.waiter.set(std::thread::current()).unwrap();
        assert_eq!(demand.delay(Instant::now()), None);
        demand.request();
        demand.request();
        assert!(demand.take_due(Instant::now()));
        assert!(!demand.take_due(Instant::now()));
        demand.request();
        assert!(demand.take_due(Instant::now()));
        assert!(demand.delay(Instant::now()).is_none());
    }

    #[test]
    fn native_scene_survives_backpressure_and_input_preempts_delay() {
        let demand = FrameDemand::default();
        let scene = Presentation::default();
        for _ in 0..2 {
            assert!(!scene.finish(Some(false), &demand));
            assert!(scene.pending());
            assert!(demand.take_due(Instant::now()));
        }
        let before = Instant::now();
        assert!(scene.finish(Some(false), &demand));
        assert!(!demand.take_due(before));
        assert!(scene.pending());
        demand.request();
        assert!(demand.take_due(Instant::now()));
        scene.finish(Some(true), &demand);
        assert!(!scene.pending());
        assert!(demand.delay(Instant::now()).is_none());
    }
}
