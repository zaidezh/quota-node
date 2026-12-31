use std::{
    collections::VecDeque,
    sync::{
        Mutex, Once,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    thread,
    time::Duration,
};
#[cfg(all(windows, not(test)))]
fn awake_ms() -> u64 {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn QueryUnbiasedInterruptTime(ticks: *mut u64) -> i32;
    }
    let mut ticks = 0;
    // SAFETY: the output pointer is aligned and valid for the duration of the call.
    unsafe {
        QueryUnbiasedInterruptTime(&mut ticks);
    }
    ticks / 10_000
}
#[cfg(any(test, not(windows)))]
fn awake_ms() -> u64 {
    use std::{sync::OnceLock, time::Instant};
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}
#[repr(u8)]
#[derive(Clone, Copy)]
pub enum Stage {
    Frame = 1,
    Paint,
    IpcApply,
    Layout,
    Taskbar,
}
#[derive(Clone, Debug)]
pub struct StallRecord {
    pub ts_unix: i64,
    pub stage_name: &'static str,
    pub duration_ms: u64,
}
pub struct StallSummary {
    pub total_stalls: u64,
    pub max_stall_ms: u64,
    pub threshold_ms: u64,
    pub recent: Vec<StallRecord>,
}
struct History {
    total: u64,
    max: u64,
    ongoing: u64,
    recent: VecDeque<StallRecord>,
}
struct Watch {
    active: AtomicU64,
    threshold: AtomicU64,
    history: Mutex<History>,
}
impl Watch {
    const fn new() -> Self {
        Self {
            active: AtomicU64::new(0),
            threshold: AtomicU64::new(2000),
            history: Mutex::new(History {
                total: 0,
                max: 0,
                ongoing: 0,
                recent: VecDeque::new(),
            }),
        }
    }
    fn begin(&self, stage: Stage, now: u64) -> StageGuard<'_> {
        let packed = (now << 8) | stage as u64;
        let previous = self.active.swap(packed, Relaxed);
        StageGuard {
            previous,
            stage: crate::observe::stage(stage as u8),
            watch: self,
            packed,
        }
    }
    #[cold]
    fn record(&self, packed: u64, elapsed: u64, finished: bool) {
        let mut h = self.history.lock().unwrap();
        if !finished && self.active.load(Relaxed) != packed {
            return;
        }
        h.max = h.max.max(elapsed);
        if h.ongoing == packed {
            let last = h.recent.back_mut().unwrap();
            last.duration_ms = last.duration_ms.max(elapsed);
        } else {
            h.total += 1;
            if h.recent.len() == 32 {
                h.recent.pop_front();
            }
            h.recent.push_back(StallRecord {
                ts_unix: chrono::Utc::now().timestamp(),
                stage_name: match packed as u8 {
                    1 => "Frame",
                    2 => "Paint",
                    3 => "IpcApply",
                    4 => "Layout",
                    5 => "Taskbar",
                    _ => "Idle",
                },
                duration_ms: elapsed,
            });
        }
        h.ongoing = if finished { 0 } else { packed };
    }
    fn sample(&self, packed: u64, now: u64, finished: bool) {
        let elapsed = now.saturating_sub(packed >> 8);
        if elapsed >= self.threshold.load(Relaxed) {
            self.record(packed, elapsed, finished);
        }
    }
}
static WATCH: Watch = Watch::new();
static FINISHED: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

fn report(last: &mut (u64, u64), packed: u64, now: u64, finished: bool) {
    let elapsed = now.saturating_sub(packed >> 8);
    if elapsed > 100 && (last.0 != packed || (last.1 <= 500 && elapsed > 500)) {
        crate::observe::stall(packed as u8, elapsed, last.0 != packed);
        *last = (packed, elapsed);
    }
    WATCH.sample(packed, now, finished);
}
pub struct StageGuard<'a> {
    previous: u64,
    stage: u8,
    watch: &'a Watch,
    packed: u64,
}
impl Drop for StageGuard<'_> {
    fn drop(&mut self) {
        self.watch.active.store(self.previous, Relaxed);
        crate::observe::stage(self.stage);
        let now = awake_ms();
        if std::ptr::eq(self.watch, &WATCH) {
            let elapsed = now.saturating_sub(self.packed >> 8);
            if elapsed > 100 {
                // At most one completed stall per stage per watchdog tick.
                FINISHED[self.packed as u8 as usize]
                    .store((self.packed >> 8 << 24) | elapsed.min(0xffffff), Relaxed);
            }
        } else {
            self.watch.sample(self.packed, now, true);
        }
    }
}
#[inline]
pub fn enter(stage: Stage) -> StageGuard<'static> {
    WATCH.begin(stage, awake_ms())
}
pub fn configure(ms: u64) {
    WATCH.threshold.store(ms.clamp(500, 5000), Relaxed);
    static START: Once = Once::new();
    START.call_once(|| {
        thread::spawn(|| {
            #[cfg(windows)]
            {
                use windows_sys::Win32::System::Threading::{
                    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
                };
                // SAFETY: the pseudo handle always identifies this observer thread.
                unsafe {
                    SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
                }
            }
            let mut worker = crate::observe::FrameWorker::default();
            let mut last = [(0, 0); 6];
            loop {
                thread::sleep(Duration::from_millis(50));
                worker.drain();
                for (stage, slot) in FINISHED.iter().enumerate() {
                    let done = slot.swap(0, Relaxed);
                    if done != 0 {
                        let start = done >> 24;
                        report(
                            &mut last[stage],
                            (start << 8) | stage as u64,
                            start + (done & 0xffffff),
                            true,
                        );
                    }
                }
                let packed = WATCH.active.load(Relaxed);
                if packed != 0 {
                    report(&mut last[packed as u8 as usize], packed, awake_ms(), false);
                }
            }
        });
    });
}
pub fn summary() -> StallSummary {
    let h = WATCH.history.lock().unwrap();
    StallSummary {
        total_stalls: h.total,
        max_stall_ms: h.max,
        threshold_ms: WATCH.threshold.load(Relaxed),
        recent: h.recent.iter().cloned().collect(),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fast_frames() {
        let w = Watch::new();
        for _ in 0..100 {
            let _guard = w.begin(Stage::Frame, awake_ms());
            assert_eq!(w.active.load(Relaxed) as u8, 1);
        }
        assert_eq!(w.active.load(Relaxed), 0);
        assert_eq!(w.history.lock().unwrap().total, 0);
    }
    #[test]
    fn drop_finishes_observed_stall_once() {
        let w = Watch::new();
        w.threshold.store(1, Relaxed);
        {
            let guard = w.begin(Stage::IpcApply, awake_ms());
            thread::sleep(Duration::from_millis(4));
            w.sample(guard.packed, awake_ms(), false);
        }
        let h = w.history.lock().unwrap();
        assert_eq!(h.total, 1);
        assert_eq!(h.ongoing, 0);
        assert_eq!(h.recent[0].stage_name, "IpcApply");
    }
    #[test]
    fn overdue() {
        let w = Watch::new();
        for i in 1..=40 {
            let g = w.begin(Stage::Paint, i);
            w.sample(g.packed, i + 2000, false);
            w.sample(g.packed, i + 3000, false);
            w.sample(g.packed, i + 4000, true);
        }
        let h = w.history.lock().unwrap();
        assert_eq!(h.total, 40);
        assert_eq!(h.recent.len(), 32);
        assert_eq!(h.max, 4000);
        assert_eq!(h.ongoing, 0);
    }
}
