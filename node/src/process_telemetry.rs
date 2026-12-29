//! Self-only OS counters and bounded request timing.
use serde::Serialize;
use serde_json::{json, Value};
use std::{
    collections::VecDeque,
    sync::Mutex,
    time::{Duration, Instant},
};

#[derive(Default, Serialize)]
pub struct ProcessSnapshot {
    pub pid: u32,
    pub rss_bytes: Option<u64>,
    pub private_bytes: Option<u64>,
    pub commit_bytes: Option<u64>,
    pub cpu_pct_1core: Option<f64>,
    pub cpu_pct_total: Option<f64>,
    pub logical_cpus: usize,
    pub handles: Option<u32>,
    pub eco_qos_active: bool,
}

#[derive(Default)]
struct Readings {
    baseline: Option<(Instant, u64)>,
    cpu: Option<f64>,
    eco: bool,
}

#[derive(Default)]
pub struct ProcessMonitor(Mutex<Readings>);

impl ProcessMonitor {
    pub fn set_eco(&self, enabled: bool) -> Result<(), String> {
        let mut r = self.0.lock().unwrap_or_else(|e| e.into_inner());
        r.eco = apply_eco_qos(enabled)?;
        Ok(())
    }

    pub fn sample(&self) -> ProcessSnapshot {
        let mut r = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let mut s = ProcessSnapshot {
            pid: std::process::id(),
            logical_cpus: std::thread::available_parallelism().map_or(1, usize::from),
            eco_qos_active: r.eco,
            ..Default::default()
        };
        if let Some(cpu) = counters(&mut s) {
            let now = Instant::now();
            match r.baseline {
                None => r.baseline = Some((now, cpu)),
                Some((wall, prev)) if now.duration_since(wall) >= Duration::from_millis(200) => {
                    r.cpu = cpu.checked_sub(prev).map(|delta| {
                        delta as f64 / 100_000. / now.duration_since(wall).as_secs_f64()
                    });
                    r.baseline = Some((now, cpu));
                }
                _ => {}
            }
        }
        let round = |v: f64| (v * 10.).round() / 10.;
        s.cpu_pct_1core = r.cpu.map(round);
        s.cpu_pct_total = r.cpu.map(|c| round(c / s.logical_cpus as f64));
        s
    }
}

#[cfg(windows)]
use windows_sys::Win32::System::Threading::*;

#[cfg(windows)]
fn counters(s: &mut ProcessSnapshot) -> Option<u64> {
    use windows_sys::Win32::{Foundation::FILETIME, System::ProcessStatus::*};
    let size = size_of::<PROCESS_MEMORY_COUNTERS_EX2>() as u32;
    let mut ex2 = PROCESS_MEMORY_COUNTERS_EX2 {
        cb: size,
        PrivateWorkingSetSize: usize::MAX,
        ..Default::default()
    };
    // The pseudo-handle is borrowed. Each buffer and byte count refer to the same live struct.
    unsafe {
        let p = GetCurrentProcess();
        if GetProcessMemoryInfo(p, (&raw mut ex2).cast(), size) != 0
            && ex2.cb >= size
            && ex2.PrivateWorkingSetSize != usize::MAX
        {
            s.rss_bytes = Some(ex2.WorkingSetSize as u64);
            s.private_bytes = Some(ex2.PrivateWorkingSetSize as u64);
            s.commit_bytes = Some(ex2.PrivateUsage as u64);
        } else {
            let mut ex = PROCESS_MEMORY_COUNTERS_EX::default();
            let size = size_of_val(&ex) as u32;
            ex.cb = size;
            if GetProcessMemoryInfo(p, (&raw mut ex).cast(), size) != 0 {
                s.rss_bytes = Some(ex.WorkingSetSize as u64);
                s.private_bytes = Some(ex.PrivateUsage as u64);
                s.commit_bytes = s.private_bytes;
            }
        }
        let mut handles = 0;
        if GetProcessHandleCount(p, &mut handles) != 0 {
            s.handles = Some(handles);
        }
        let [mut created, mut exit, mut kernel, mut user] = [FILETIME::default(); 4];
        let ticks = |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
        (GetProcessTimes(p, &mut created, &mut exit, &mut kernel, &mut user) != 0)
            .then(|| ticks(kernel).saturating_add(ticks(user)))
    }
}

#[cfg(target_os = "linux")]
fn counters(s: &mut ProcessSnapshot) -> Option<u64> {
    use std::{fs, sync::OnceLock};
    static TICKS: OnceLock<u64> = OnceLock::new();
    let hz = *TICKS.get_or_init(|| {
        // AT_CLKTCK in the native-word auxiliary vector.
        let word = size_of::<usize>();
        fs::read("/proc/self/auxv")
            .ok()
            .and_then(|data| {
                data.chunks_exact(2 * word).find_map(|pair| {
                    let key = usize::from_ne_bytes(pair[..word].try_into().ok()?);
                    let value = usize::from_ne_bytes(pair[word..].try_into().ok()?);
                    (key == 17 && value > 0).then_some(value as u64)
                })
            })
            .unwrap_or(100)
    });
    if let Ok(status) = fs::read_to_string("/proc/self/status") {
        let bytes = |key: &str| {
            status
                .lines()
                .find_map(|l| l.strip_prefix(key))?
                .split_whitespace()
                .next()?
                .parse::<u64>()
                .ok()?
                .checked_mul(1024)
        };
        s.rss_bytes = bytes("VmRSS:");
        s.private_bytes = bytes("RssAnon:");
        s.commit_bytes = bytes("VmSize:");
    }
    s.handles = fs::read_dir("/proc/self/fd")
        .ok()
        .and_then(|it| it.count().saturating_sub(1).try_into().ok());
    let stat = fs::read_to_string("/proc/self/stat").ok()?;
    linux_cpu_ticks(&stat, hz)
}

#[cfg(any(test, target_os = "linux"))]
fn linux_cpu_ticks(stat: &str, hz: u64) -> Option<u64> {
    // The executable name is parenthesized and may itself contain ") ".
    let mut fields = stat.rsplit_once(") ")?.1.split_whitespace();
    let user = fields.nth(11)?.parse::<u64>().ok()?;
    let system = fields.next()?.parse::<u64>().ok()?;
    ((user as u128 + system as u128) * 10_000_000 / hz as u128)
        .try_into()
        .ok()
}

#[cfg(not(any(windows, target_os = "linux")))]
fn counters(_: &mut ProcessSnapshot) -> Option<u64> {
    None
}

#[cfg(windows)]
pub fn apply_eco_qos(enabled: bool) -> Result<bool, String> {
    let mask = if enabled {
        PROCESS_POWER_THROTTLING_EXECUTION_SPEED
    } else {
        0
    };
    let state = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: mask,
        StateMask: mask,
    };
    // Both masks must be cleared to return scheduling policy to Windows.
    if unsafe {
        SetProcessInformation(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            (&raw const state).cast(),
            size_of_val(&state) as u32,
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error().to_string());
    }
    Ok(enabled)
}

#[cfg(not(windows))]
pub fn apply_eco_qos(_: bool) -> Result<bool, String> {
    Ok(false)
}

pub fn demote_current_thread_priority() {
    #[cfg(windows)]
    unsafe {
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
}

// Tokio reuses blocking threads for unrelated work.
pub fn background_work<T>(work: impl FnOnce() -> T) -> T {
    #[cfg(windows)]
    let _restore = {
        struct Restore(i32);
        impl Drop for Restore {
            fn drop(&mut self) {
                unsafe {
                    SetThreadPriority(GetCurrentThread(), self.0);
                }
            }
        }
        let priority = unsafe { GetThreadPriority(GetCurrentThread()) };
        if priority == i32::MAX || priority <= THREAD_PRIORITY_BELOW_NORMAL {
            return work();
        }
        Restore(priority)
    };
    demote_current_thread_priority();
    work()
}

#[derive(Clone, Copy)]
pub enum Route {
    Live,
    History,
    Telemetry,
}

#[derive(Default)]
pub struct RouteLatencyTracker([Mutex<VecDeque<u32>>; 3]);

impl RouteLatencyTracker {
    pub fn record(&self, route: Route, duration: Duration) {
        let mut q = self.0[route as usize]
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if q.len() == 128 {
            q.pop_front();
        }
        q.push_back(duration.as_micros().min(u32::MAX as u128) as u32);
    }

    pub fn snapshot(&self) -> Value {
        let stats = |route: Route| {
            let mut sorted: Vec<_> = self.0[route as usize]
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .copied()
                .collect();
            let ms = |v: &u32| f64::from(*v) / 1000.;
            let last = sorted.last().map(ms);
            sorted.sort_unstable();
            let n = sorted.len();
            let percentile = |p: usize| (n > 0).then(|| ms(&sorted[(n * p).div_ceil(100) - 1]));
            json!({"count":n,"last_ms":last,"p50_ms":percentile(50),"p95_ms":percentile(95),"max_ms":sorted.last().map(ms)})
        };
        json!({"live":stats(Route::Live),"history":stats(Route::History),"telemetry":stats(Route::Telemetry)})
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn linux_stat_name_may_contain_parentheses() {
        let stat = "123 (a) name) R 1 2 3 4 5 6 7 8 9 10 200 50 30 40";
        assert_eq!(linux_cpu_ticks(stat, 100), Some(25_000_000));
        assert_eq!(linux_cpu_ticks("123 (truncated) R", 100), None);
    }

    #[test]
    fn self_only_and_cached_cpu() {
        let monitor = ProcessMonitor::default();
        let s = monitor.sample();
        assert_eq!(s.pid, std::process::id());
        assert!(s.pid > 0 && s.logical_cpus >= 1);
        #[cfg(any(windows, target_os = "linux"))]
        {
            assert!(s.rss_bytes.unwrap() > 0 && s.handles.is_some());
            std::thread::sleep(Duration::from_millis(210));
            let cpu = monitor.sample().cpu_pct_1core;
            assert!(cpu.is_some());
            assert_eq!(cpu, monitor.sample().cpu_pct_1core);
        }
    }
    #[test]
    fn eco_roundtrip() {
        let enabled = apply_eco_qos(true);
        assert!(!apply_eco_qos(false).unwrap());
        assert_eq!(enabled.unwrap(), cfg!(windows));
    }
    #[test]
    fn bounded_nearest_rank() {
        let t = RouteLatencyTracker::default();
        assert!(t.snapshot()["live"]["max_ms"].is_null());
        for i in (1..=150).rev() {
            t.record(Route::Live, Duration::from_micros(i * 1000));
        }
        assert_eq!(
            t.snapshot()["live"],
            json!({"count":128,"last_ms":1.0,"p50_ms":64.0,"p95_ms":122.0,"max_ms":128.0})
        );
    }
}
