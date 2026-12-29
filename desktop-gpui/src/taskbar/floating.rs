use super::{
    layout::Rect,
    win32_bar::{bounds, monitor, rect, transparent},
};
use std::ptr::null_mut;
use windows_sys::Win32::{
    Foundation::*,
    Graphics::Gdi::*,
    UI::{Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
};

fn fit(saved: Rect, work: Rect, w: i32, h: i32, connected: bool) -> Rect {
    let right = connected && saved.x + saved.w / 2 >= work.x + work.w / 2;
    let x = if right {
        saved.x + saved.w - w
    } else {
        saved.x
    };
    Rect::new(
        x.clamp(work.x, work.x + (work.w - w).max(0)),
        saved.y.clamp(work.y, work.y + (work.h - h).max(0)),
        w,
        h,
    )
}
#[derive(Default)]
pub(super) struct Floating {
    saved: Option<Rect>,
    capture: Option<(POINT, Rect)>,
    moved: bool,
}
impl Floating {
    pub fn place(&mut self, w: i32, h: i32) -> Rect {
        unsafe {
            let origin = self
                .saved
                .map_or(POINT::default(), |p| POINT { x: p.x, y: p.y });
            let connected = !MonitorFromPoint(origin, MONITOR_DEFAULTTONULL).is_null();
            let work = rect(monitor(MonitorFromPoint(origin, MONITOR_DEFAULTTONEAREST)).rcWork);
            let saved =
                *self
                    .saved
                    .get_or_insert(Rect::new(work.x + work.w - w - 16, work.y + 16, w, h));
            fit(saved, work, w.min(work.w), h.min(work.h), connected)
        }
    }
    pub fn mouse(&mut self, hwnd: HWND, msg: u32, position: &mut Option<Rect>) -> bool {
        unsafe {
            let mut p = POINT::default();
            GetCursorPos(&mut p);
            match msg {
                WM_LBUTTONDOWN => {
                    self.capture = Some((p, bounds(hwnd)));
                    self.moved = false;
                    SetCapture(hwnd);
                }
                WM_MOUSEMOVE => {
                    if let Some((from, r)) = self.capture {
                        let dx = p.x - from.x;
                        let dy = p.y - from.y;
                        self.moved |= dx.abs() >= GetSystemMetrics(SM_CXDRAG)
                            || dy.abs() >= GetSystemMetrics(SM_CYDRAG);
                        if self.moved {
                            let work =
                                rect(monitor(MonitorFromPoint(p, MONITOR_DEFAULTTONEAREST)).rcWork);
                            let temp = Rect::new(r.x + dx, r.y + dy, r.w, r.h);
                            let pos = fit(temp, work, r.w, r.h, true);
                            // Keep the requested anchor for the next tick, separate from actual position.
                            self.saved = Some(pos);
                            *position = if SetWindowPos(
                                hwnd,
                                null_mut(),
                                pos.x,
                                pos.y,
                                0,
                                0,
                                SWP_NOACTIVATE | SWP_NOSIZE | SWP_NOZORDER,
                            ) != 0
                            {
                                Some(bounds(hwnd))
                            } else {
                                None
                            };
                        }
                    }
                }
                WM_LBUTTONUP => {
                    let click = self.capture.take().is_some() && !self.moved;
                    ReleaseCapture();
                    return click;
                }
                _ => self.capture = None,
            }
            false
        }
    }
    pub fn unlock(&self, hwnd: HWND, enabled: bool) {
        unsafe {
            let mut p = POINT::default();
            let inside = enabled
                && GetAsyncKeyState(VK_CONTROL as i32) < 0
                && GetCursorPos(&mut p) != 0
                && {
                    let r = bounds(hwnd);
                    p.x >= r.x && p.x < r.x + r.w && p.y >= r.y && p.y < r.y + r.h
                };
            transparent(hwnd, enabled && !inside && self.capture.is_none())
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn anchor() {
        let work = Rect::new(-1000, 0, 1000, 760);
        assert_eq!(
            fit(Rect::new(-250, 50, 200, 40), work, 300, 40, true).x,
            -350
        );
        assert_eq!(
            fit(Rect::new(-950, 50, 200, 40), work, 300, 40, true).x,
            -950
        );
    }
    #[test]
    fn disconnect() {
        let saved = Rect::new(2100, 900, 300, 40);
        let work = Rect::new(0, 0, 1024, 720);
        assert_eq!(
            fit(saved, work, 300, 40, false),
            Rect::new(724, 680, 300, 40)
        );
        assert_eq!(
            fit(saved, Rect::new(1920, 0, 1920, 1080), 300, 40, true),
            saved
        );
    }
}
