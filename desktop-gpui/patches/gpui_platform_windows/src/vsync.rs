// GPUI 0.3.0, Copyright 2022 - 2025 Zed Industries, Inc. (Apache-2.0).
// Modified for quota-node. See the adjacent crate LICENSE-APACHE.
use std::{
    cell::Cell,
    sync::LazyLock,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use gpui::FrameRequestSource;
use gpui_util::ResultExt;
use windows::Win32::{
    Foundation::{HANDLE, HWND, WAIT_OBJECT_0},
    Graphics::Dwm::{DWM_TIMING_INFO, DwmFlush, DwmGetCompositionTimingInfo},
    System::{
        LibraryLoader::{GetProcAddress, LoadLibraryW},
        Performance::QueryPerformanceFrequency,
    },
};
use windows::core::{s, w};

type CompositorClockFn = unsafe extern "system" fn(u32, *const HANDLE, u32) -> u32;

fn load_compositor_clock() -> Option<CompositorClockFn> {
    if std::env::var_os("QUOTA_GPUI_USE_DWM_FLUSH").is_some() {
        return None;
    }
    // SAFETY: Loading system dcomp.dll and resolving documented Win11 compositor clock API.
    // Module handle remains loaded for process lifetime.
    unsafe {
        let module = LoadLibraryW(w!("dcomp.dll")).ok()?;
        let proc = GetProcAddress(module, s!("DCompositionWaitForCompositorClock"))?;
        Some(std::mem::transmute::<_, CompositorClockFn>(proc))
    }
}

static QPC_TICKS_PER_SECOND: LazyLock<u64> = LazyLock::new(|| {
    let mut frequency = 0;
    // On systems that run Windows XP or later, the function will always succeed and
    // will thus never return zero.
    unsafe { QueryPerformanceFrequency(&mut frequency).unwrap() };
    frequency as u64
});

const VSYNC_INTERVAL_THRESHOLD: Duration = Duration::from_micros(500);
const DEFAULT_VSYNC_INTERVAL: Duration = Duration::from_micros(16_666); // ~60Hz

pub(crate) struct VSyncProvider {
    interval: Duration,
    fast_returns: Cell<u8>,
    f: Box<dyn Fn() -> bool>,
}

impl VSyncProvider {
    pub(crate) fn new() -> Self {
        let interval = get_dwm_interval()
            .context("Failed to get DWM interval")
            .log_err()
            .unwrap_or(DEFAULT_VSYNC_INTERVAL);
        let f: Box<dyn Fn() -> bool> = if let Some(wait_clock) = load_compositor_clock() {
            Box::new(move || {
                // SAFETY: count=0, handles=null waits for the next DWM compositor clock tick
                // at native high-refresh cadence (e.g. 200Hz/240Hz) on Windows 11+.
                let res = unsafe { wait_clock(0, std::ptr::null(), 100) };
                if res == WAIT_OBJECT_0.0 {
                    true
                } else {
                    unsafe { DwmFlush().is_ok() }
                }
            })
        } else {
            Box::new(|| unsafe { DwmFlush().is_ok() })
        };
        Self {
            interval,
            fast_returns: Cell::new(0),
            f,
        }
    }

    pub(crate) fn wait_for_vsync(&self) -> FrameRequestSource {
        let vsync_start = Instant::now();
        let wait_succeeded = (self.f)();
        let elapsed = vsync_start.elapsed();
        if !wait_succeeded {
            self.fast_returns.set(0);
            std::thread::sleep(self.interval);
            return FrameRequestSource::LocalSchedule;
        }
        // On high-refresh monitors (200Hz+), a single legitimate vblank wait after
        // a heavy frame can legitimately be < 1ms. Only treat consecutive sub-0.5ms
        // returns as display sleep / occluded compositor fast-return.
        if elapsed < VSYNC_INTERVAL_THRESHOLD {
            let streak = self.fast_returns.get().saturating_add(1);
            self.fast_returns.set(streak);
            if streak >= 3 {
                log::trace!("VSyncProvider::wait_for_vsync() consecutive early returns");
                std::thread::sleep(self.interval);
                return FrameRequestSource::LocalSchedule;
            }
        } else {
            self.fast_returns.set(0);
        }
        FrameRequestSource::NativeCallback
    }
}

fn get_dwm_interval() -> Result<Duration> {
    let mut timing_info = DWM_TIMING_INFO {
        cbSize: std::mem::size_of::<DWM_TIMING_INFO>() as u32,
        ..Default::default()
    };
    unsafe { DwmGetCompositionTimingInfo(HWND::default(), &mut timing_info) }?;
    let interval = retrieve_duration(timing_info.qpcRefreshPeriod, *QPC_TICKS_PER_SECOND);
    // Check for interval values that are impossibly low. A 29 microsecond
    // interval was seen (from a qpcRefreshPeriod of 60).
    if interval < VSYNC_INTERVAL_THRESHOLD {
        Ok(retrieve_duration(
            timing_info.rateRefresh.uiDenominator as u64,
            timing_info.rateRefresh.uiNumerator as u64,
        ))
    } else {
        Ok(interval)
    }
}

#[inline]
fn retrieve_duration(counts: u64, ticks_per_second: u64) -> Duration {
    let ticks_per_microsecond = ticks_per_second / 1_000_000;
    Duration::from_micros(counts / ticks_per_microsecond)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn successful_compositor_wait_reports_native_callback() {
        let provider = VSyncProvider {
            interval: Duration::ZERO,
            fast_returns: Cell::new(0),
            f: Box::new(|| {
                std::thread::sleep(VSYNC_INTERVAL_THRESHOLD * 2);
                true
            }),
        };

        assert_eq!(
            provider.wait_for_vsync(),
            FrameRequestSource::NativeCallback
        );
    }

    #[test]
    fn failed_compositor_wait_reports_local_schedule_even_after_threshold() {
        let provider = VSyncProvider {
            interval: Duration::ZERO,
            fast_returns: Cell::new(0),
            f: Box::new(|| {
                std::thread::sleep(VSYNC_INTERVAL_THRESHOLD * 2);
                false
            }),
        };

        assert_eq!(provider.wait_for_vsync(), FrameRequestSource::LocalSchedule);
    }
}
