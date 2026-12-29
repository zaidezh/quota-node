//! Bounded device recovery. The caller chooses the wait and logging policy.
use std::cell::Cell;

use gpui::{DevicePixels, Size};

pub(crate) fn dimensions(size: Size<DevicePixels>) -> (u32, u32) {
    (size.width.0.max(1) as u32, size.height.0.max(1) as u32)
}

pub(crate) fn recovery_size(
    current: (u32, u32),
    pending: &Cell<Option<Size<DevicePixels>>>,
) -> (u32, u32) {
    pending.take().map_or(current, dimensions)
}

pub(crate) fn retry_five<T, E>(
    mut attempt: impl FnMut() -> Result<T, E>,
    mut failed: impl FnMut(u64, &E),
) -> Result<T, E> {
    for number in 1..5 {
        match attempt() {
            Ok(value) => return Ok(value),
            Err(error) => failed(number, &error),
        }
    }
    attempt()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suspended_resize_replaces_oversized_target_before_rebuild() {
        let pixels = |w, h| gpui::size(DevicePixels(w), DevicePixels(h));
        let allocate = |(w, h)| {
            if w > 16_384 || h > 16_384 {
                Err("oversized")
            } else {
                Ok((w, h))
            }
        };
        let mut target = dimensions(pixels(20_000, 1080));
        let mut suspended = allocate(target).is_err();
        assert!(suspended);
        let pending = Cell::new(Some(pixels(18_000, 1080)));
        pending.set(Some(pixels(1280, 720)));
        let mut retries = 0;
        let result = retry_five(
            || {
                target = recovery_size(target, &pending);
                allocate(target)
            },
            |_, _| retries += 1,
        );
        suspended = result.is_err();
        assert!(!suspended);
        assert_eq!(retries, 0);
        assert_eq!(result, Ok((1280, 720)));
        assert!(pending.get().is_none());
        assert_eq!(recovery_size(target, &pending), (1280, 720));
    }

    #[test]
    fn recovery_stops_on_each_possible_success_or_returns_last_error() {
        for success in 1..=6 {
            let mut calls = 0;
            let mut waits = Vec::new();
            let result = retry_five(
                || {
                    calls += 1;
                    if calls == success {
                        Ok(calls)
                    } else {
                        Err(calls)
                    }
                },
                |number, &error| {
                    assert_eq!(error, number);
                    waits.push(number);
                },
            );
            assert_eq!(calls, success.min(5));
            assert_eq!(waits, (1..calls).collect::<Vec<_>>());
            assert_eq!(result, if success <= 5 { Ok(success) } else { Err(5) });
        }
    }
}
