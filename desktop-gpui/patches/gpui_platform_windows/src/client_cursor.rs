// Local quota-node extension for the Zed Industries GPUI Windows platform (Apache-2.0).
// Modified for quota-node to coordinate native cursor fallback with presentation.
//! Opt-in, UI-thread only. The OS owns the pointer until an overlay frame
//! actually reaches Present. Never read arbitrary GWLP_USERDATA from a caller.
use crate::{WindowsWindowInner, WindowsWindowState, load_cursor};
use gpui::CursorStyle;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::{Rc, Weak},
};
use windows::Win32::{
    Foundation::*,
    UI::{Controls::WM_MOUSELEAVE, Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
};

thread_local! {
    static WINDOWS: RefCell<HashMap<isize, Weak<WindowsWindowInner>>> = RefCell::default();
}
pub(crate) fn register(hwnd: HWND, window: &Rc<WindowsWindowInner>) {
    WINDOWS.with_borrow_mut(|map| map.insert(hwnd.0 as isize, Rc::downgrade(window)));
}
pub(crate) fn unregister(hwnd: HWND) {
    WINDOWS.with_borrow_mut(|map| map.remove(&(hwnd.0 as isize)));
}

#[derive(Clone, Default)]
pub struct ClientCursor(Weak<WindowsWindowInner>);

impl ClientCursor {
    pub fn for_window(window: &gpui::Window) -> Self {
        if let Ok(handle) = HasWindowHandle::window_handle(window)
            && let RawWindowHandle::Win32(raw) = handle.as_raw()
        {
            return WINDOWS
                .with_borrow(|map| Self(map.get(&raw.hwnd.get()).cloned().unwrap_or_default()));
        }
        Self::default()
    }

    /// Re-entering the client during a drag need not send another button-down.
    pub fn left_captured(&self) -> bool {
        self.0.upgrade().is_some_and(|inner| unsafe {
            GetCapture() == inner.state.hwnd && GetKeyState(VK_LBUTTON.0 as i32) < 0
        })
    }

    /// Call from the final overlay paint. Some(style) obligates the caller
    /// to draw a visible cursor in this scene.
    pub fn prepare(&self, enabled: bool) -> Option<CursorStyle> {
        let inner = self.0.upgrade()?;
        let state = &inner.state;
        let prev = &state.client_cursor;
        prev.enabled.set(enabled);
        let ready = enabled && !state.suspended.get() && prev.eligible(state.hwnd);
        prev.ready.set(ready);
        if !ready {
            prev.restore(state);
            return None;
        }
        #[cfg(debug_assertions)]
        prev.latency.borrow_mut().paint();
        Some(prev.style.get())
    }

    #[cfg(debug_assertions)]
    pub fn latency_us(&self) -> [[u64; 3]; 2] {
        self.0
            .upgrade()
            .map(|inner| inner.state.client_cursor.latency.borrow().percentiles())
            .unwrap_or_default()
    }
}

#[derive(Default)]
pub(crate) struct CursorState {
    enabled: Cell<bool>,
    client: Cell<bool>,
    modal: Cell<u32>,
    ready: Cell<bool>,
    hidden: Cell<bool>,
    pub(crate) style: Cell<CursorStyle>,
    #[cfg(debug_assertions)]
    latency: RefCell<Latency>,
}

impl CursorState {
    pub(crate) fn in_client(&self) -> bool {
        self.client.get()
    }
    pub(crate) fn hidden(&self) -> bool {
        self.hidden.get()
    }
    fn eligible(&self, hwnd: HWND) -> bool {
        self.enabled.get()
            && self.client.get()
            && self.modal.get() == 0
            && unsafe {
                GetActiveWindow() == hwnd && GetFocus() == hwnd && IsWindowEnabled(hwnd).as_bool()
            }
    }

    fn restore(&self, state: &WindowsWindowState) {
        if self.hidden.replace(false) && unsafe { GetCursor().is_invalid() } {
            unsafe {
                SetCursor(
                    state
                        .current_cursor
                        .get()
                        .or_else(|| load_cursor(CursorStyle::Arrow)),
                )
            };
        }
        #[cfg(debug_assertions)]
        {
            self.latency.borrow_mut().pending = None;
        }
    }

    pub(crate) fn client(&self, state: &WindowsWindowState, inside: bool) {
        if self.client.replace(inside) != inside && self.enabled.get() {
            // Includes a stationary cursor crossing into a native menu/NC area.
            state.force_render_pending.set(true);
            state.demand.request();
        }
        if !inside {
            self.ready.set(false);
            self.restore(state);
        }
    }

    pub(crate) fn message(&self, state: &WindowsWindowState, msg: u32, wp: WPARAM) {
        match msg {
            WM_ENTERMENULOOP | WM_ENTERSIZEMOVE => self.modal.set(self.modal.get() + 1),
            WM_EXITMENULOOP | WM_EXITSIZEMOVE => self.modal.set(self.modal.get().saturating_sub(1)),
            WM_ACTIVATE if wp.0 & 0xffff == 0 => (),
            WM_SHOWWINDOW if wp.0 == 0 => (),
            WM_KILLFOCUS
            | WM_MOUSELEAVE
            | WM_NCMOUSELEAVE
            | WM_NCMOUSEMOVE
            | WM_CAPTURECHANGED
            | WM_CANCELMODE
            | WM_NCDESTROY
            | crate::WM_GPUI_GPU_DEVICE_LOST => (),
            _ => return,
        }
        self.client(state, false);
    }

    pub(crate) fn set_cursor(&self, state: &WindowsWindowState, client: bool) -> bool {
        self.client(state, client);
        if self.hidden.get() && self.eligible(state.hwnd) {
            unsafe { SetCursor(None) };
            return true;
        }
        self.restore(state);
        false
    }

    pub(crate) fn finish(
        &self,
        state: &WindowsWindowState,
        hwnd: HWND,
        submitted: Option<bool>,
        stalled: bool,
    ) {
        match submitted {
            Some(true) if self.ready.get() && self.eligible(hwnd) => {
                #[cfg(debug_assertions)]
                self.latency.borrow_mut().present();
                if !self.hidden.replace(true) {
                    unsafe { SetCursor(None) };
                }
            }
            Some(false) if !stalled => {}
            None => self.client(state, false),
            _ => self.restore(state),
        }
    }

    pub(crate) fn input(&self) {
        #[cfg(debug_assertions)]
        if self.enabled.get() {
            self.latency.borrow_mut().pending = Some((std::time::Instant::now(), None));
        }
    }
}

#[cfg(debug_assertions)]
#[derive(Default)]
struct Latency {
    pending: Option<(std::time::Instant, Option<u64>)>,
    samples: std::collections::VecDeque<[u64; 2]>,
}
#[cfg(debug_assertions)]
impl Latency {
    fn paint(&mut self) {
        if let Some((start, paint)) = &mut self.pending {
            *paint = Some(start.elapsed().as_micros() as u64);
        }
    }
    fn present(&mut self) {
        if let Some((start, Some(paint))) = self.pending.take() {
            if self.samples.len() == 256 {
                self.samples.pop_front();
            }
            self.samples
                .push_back([paint, start.elapsed().as_micros() as u64]);
        }
    }
    fn percentiles(&self) -> [[u64; 3]; 2] {
        if self.samples.is_empty() {
            return Default::default();
        }
        std::array::from_fn(|i| {
            let mut values: Vec<_> = self.samples.iter().map(|s| s[i]).collect();
            values.sort_unstable();
            [50, 95, 99].map(|p| values[(p * values.len()).div_ceil(100) - 1])
        })
    }
}
