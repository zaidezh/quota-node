use super::{floating::Floating, layout::*, render::*, *};
use std::{
    cell::Cell,
    mem::size_of,
    ptr::{null, null_mut},
};
use windows_sys::{
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        System::{
            LibraryLoader::GetModuleHandleW, Power::*, Registry::*, RemoteDesktop::*, Threading::*,
        },
        UI::{HiDpi::GetDpiForWindow, Shell::*, WindowsAndMessaging::*},
    },
    w,
};

const CHANGED: u32 = WM_APP + 1;
const WM_APP_CLOSE: u32 = WM_APP + 2;
const REFIT: u32 = WM_APP + 3;
const PAUSE: u32 = WM_APP + 4;
const APPBAR: u32 = WM_APP + 5;
pub(super) const TRAY_EVENT: u32 = WM_APP + 6;
const CAPTURE_LOST: u32 = WM_APP + 7;
const OCCUPANCY: u32 = WM_APP + 9;
const RESTART: u32 = WM_APP + 8;
const CLASS: *const u16 = w!("QuotaNode.Layered.09");
const POPUP: u32 = WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
thread_local! {
 static CONTROL:Cell<HWND>=const{Cell::new(null_mut())};
 static CREATED:Cell<u32>=const{Cell::new(0)};
}
pub(super) fn post(hwnd: usize, close: bool) -> bool {
    unsafe {
        PostMessageW(
            hwnd as HWND,
            if close { WM_APP_CLOSE } else { CHANGED },
            0,
            0,
        ) != 0
    }
}
// Never retain Rust borrows across reentrant window procedures. Relay synchronous
// broadcasts as scalar messages, copying power data before returning to user32.
unsafe extern "system" fn proc(hwnd: HWND, msg: u32, w: usize, l: isize) -> isize {
    unsafe {
        let control = CONTROL.get();
        let relay = |m, a, b| {
            if !control.is_null() {
                PostMessageW(control, m, a, b);
            }
        };
        match msg {
            // Shell callbacks may arrive synchronously instead of via GetMessage.
            TRAY_EVENT | APPBAR if InSendMessageEx(null_mut()) != 0 => {
                relay(msg, w, l);
                return 0;
            }
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                BeginPaint(hwnd, &mut ps);
                EndPaint(hwnd, &ps);
                return 0;
            }
            WM_MOUSEACTIVATE => return MA_NOACTIVATE as isize,
            WM_DPICHANGED | WM_DISPLAYCHANGE | WM_SETTINGCHANGE => relay(REFIT, msg as usize, 0),
            WM_CAPTURECHANGED => relay(CAPTURE_LOST, 0, 0),
            WM_WTSSESSION_CHANGE if matches!(w as u32, WTS_SESSION_LOCK | WTS_SESSION_UNLOCK) => {
                relay(PAUSE, 1, (w as u32 == WTS_SESSION_LOCK) as isize)
            }
            WM_POWERBROADCAST => {
                match w as u32 {
                    PBT_APMSUSPEND => relay(PAUSE, 2, 1),
                    PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND => relay(PAUSE, 2, 0),
                    PBT_POWERSETTINGCHANGE if l != 0 && GetSystemMetrics(SM_REMOTESESSION) == 0 => {
                        let setting = &*(l as *const POWERBROADCAST_SETTING);
                        if setting.DataLength >= 4 {
                            relay(PAUSE, 4, (setting.Data[0] == 0) as isize)
                        }
                    }
                    _ => {}
                }
                return 1;
            }
            WM_CLOSE if hwnd == control => {
                relay(WM_APP_CLOSE, 0, 0);
                return 0;
            }
            _ if msg != 0 && msg == CREATED.get() && hwnd == control => relay(RESTART, 0, 0),
            _ => {}
        }
        DefWindowProcW(hwnd, msg, w, l)
    }
}

pub(super) struct LayeredSurface {
    pub dc: HDC,
    bitmap: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u8,
    byte_len: usize,
    pub w: i32,
    pub h: i32,
}
impl LayeredSurface {
    pub fn new(w: i32, h: i32) -> Option<Self> {
        unsafe {
            let byte_len = bgra_len(w, h)?;
            let dc = CreateCompatibleDC(null_mut());
            if dc.is_null() {
                return None;
            }
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as _,
                    biWidth: w,
                    biHeight: -h,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits = null_mut();
            let bitmap = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
            if bitmap.is_null() || bits.is_null() {
                if !bitmap.is_null() {
                    DeleteObject(bitmap);
                }
                DeleteDC(dc);
                return None;
            }
            let old = SelectObject(dc, bitmap);
            if old.is_null() {
                DeleteObject(bitmap);
                DeleteDC(dc);
                return None;
            }
            let mut dib = Self {
                dc,
                bitmap,
                old,
                bits: bits.cast(),
                byte_len,
                w,
                h,
            };
            dib.bytes_mut().fill(0);
            Some(dib)
        }
    }
    pub fn with_unselected_bitmap<T>(&mut self, f: impl FnOnce(HBITMAP) -> T) -> Option<T> {
        struct Reselect<'a>(&'a mut LayeredSurface);
        impl Drop for Reselect<'_> {
            fn drop(&mut self) {
                unsafe { SelectObject(self.0.dc, self.0.bitmap) };
            }
        }
        if unsafe { SelectObject(self.dc, self.old) }.is_null() {
            return None;
        }
        let guard = Reselect(self);
        Some(f(guard.0.bitmap))
    }

    pub fn bytes(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.bits, self.byte_len) }
    }
    pub fn bytes_mut(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.bits, self.byte_len) }
    }
}
#[cfg(test)]
mod surface_tests {
    use super::LayeredSurface;
    use windows_sys::Win32::Graphics::Gdi::{GetCurrentObject, OBJ_BITMAP};

    #[test]
    fn reject_overflowing_dib_sizes() {
        assert!(LayeredSurface::new(i32::MAX, 1).is_none());
        assert!(LayeredSurface::new(65536, 65536).is_none());
    }

    #[test]
    fn bitmap_reselected_after_return_and_unwind() {
        let mut surface = LayeredSurface::new(4, 4).unwrap();
        let dc = surface.dc;
        let selected = || unsafe { GetCurrentObject(dc, OBJ_BITMAP as u32) };
        let bitmap = selected();
        let old = surface.old;
        assert_eq!(
            surface.with_unselected_bitmap(|handle| {
                assert_eq!(selected(), old);
                handle
            }),
            Some(bitmap)
        );
        assert_eq!(selected(), bitmap);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            surface.with_unselected_bitmap(|_| panic!("simulated icon failure"));
        }));
        assert!(result.is_err());
        assert_eq!(selected(), bitmap);
    }
}

impl Drop for LayeredSurface {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.old);
            DeleteObject(self.bitmap);
            DeleteDC(self.dc);
        }
    }
}

fn flag(key: HKEY, path: *const u16, name: *const u16, default: bool) -> bool {
    unsafe {
        let mut value = default as u32;
        if RegGetValueW(
            key,
            path,
            name,
            RRF_RT_REG_DWORD,
            null_mut(),
            (&raw mut value).cast(),
            &mut 4,
        ) == 0
        {
            value != 0
        } else {
            default
        }
    }
}
pub(super) fn light(config: TaskbarConfig) -> bool {
    config.dark_override.map_or_else(
        || {
            flag(
                HKEY_CURRENT_USER,
                w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
                w!("SystemUsesLightTheme"),
                false,
            )
        },
        |d| !d,
    )
}
fn web_experience() -> bool {
    std::env::var_os("LOCALAPPDATA")
        .and_then(|p| std::fs::read_dir(std::path::PathBuf::from(p).join("Packages")).ok())
        .is_some_and(|mut entries| {
            entries.any(|e| {
                e.is_ok_and(|f| {
                    f.file_name()
                        .to_string_lossy()
                        .starts_with("MicrosoftWindows.Client.WebExperience")
                })
            })
        })
}

const ADVANCED: *const u16 = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\Advanced");
// Explorer can change alignment without a broadcast. Arm an asynchronous
// notification and sample its auto-reset event on the existing health tick.
struct ExplorerWatch {
    key: HKEY,
    event: HANDLE,
}
impl ExplorerWatch {
    fn new() -> Option<Self> {
        unsafe {
            let mut key = null_mut();
            if RegOpenKeyExW(HKEY_CURRENT_USER, ADVANCED, 0, KEY_NOTIFY, &mut key) != 0 {
                return None;
            }
            let event = CreateEventW(null(), 0, 0, null());
            let watch = Self { key, event };
            (!event.is_null() && watch.arm()).then_some(watch)
        }
    }
    fn arm(&self) -> bool {
        unsafe {
            RegNotifyChangeKeyValue(self.key, 0, REG_NOTIFY_CHANGE_LAST_SET, self.event, 1) == 0
        }
    }
    fn changed(&self) -> bool {
        unsafe { WaitForSingleObject(self.event, 0) == WAIT_OBJECT_0 }
    }
}
impl Drop for ExplorerWatch {
    fn drop(&mut self) {
        unsafe {
            RegCloseKey(self.key);
            if !self.event.is_null() {
                CloseHandle(self.event);
            }
        }
    }
}
#[derive(Default)]
struct ExplorerLayout {
    watch: Option<ExplorerWatch>,
    centered: bool,
    widgets: bool,
    initialized: bool,
}
impl ExplorerLayout {
    fn refresh(&mut self, web: bool) {
        if !self.initialized {
            self.watch = ExplorerWatch::new();
            self.initialized = true
        } else if let Some(watch) = &self.watch {
            if !watch.changed() {
                return;
            }
            if !watch.arm() {
                self.watch = None
            }
        }
        self.centered = flag(HKEY_CURRENT_USER, ADVANCED, w!("TaskbarAl"), true);
        self.widgets = web
            && flag(HKEY_CURRENT_USER, ADVANCED, w!("TaskbarDa"), true)
            && flag(
                HKEY_LOCAL_MACHINE,
                w!("SOFTWARE\\Policies\\Microsoft\\Dsh"),
                w!("AllowNewsAndInterests"),
                true,
            );
    }
}
pub(super) fn rect(r: RECT) -> Rect {
    Rect::new(r.left, r.top, r.right - r.left, r.bottom - r.top)
}
pub(super) fn bounds(hwnd: HWND) -> Rect {
    unsafe {
        let mut r = RECT::default();
        GetWindowRect(hwnd, &mut r);
        rect(r)
    }
}
pub(super) fn monitor(m: HMONITOR) -> MONITORINFO {
    unsafe {
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as _,
            ..Default::default()
        };
        GetMonitorInfoW(m, &mut info);
        info
    }
}
pub(super) fn transparent(hwnd: HWND, on: bool) {
    unsafe {
        let old = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        let new = if on {
            old | WS_EX_TRANSPARENT
        } else {
            old & !WS_EX_TRANSPARENT
        };
        if old != new {
            SetWindowLongW(hwnd, GWL_EXSTYLE, new as i32);
        }
    }
}
fn fullscreen(hwnd: HWND) -> bool {
    unsafe {
        let fg = GetForegroundWindow();
        if fg.is_null() || fg == hwnd {
            return false;
        }
        let mut class = [0; 128];
        let n = GetClassNameW(fg, class.as_mut_ptr(), 128);
        if matches!(
            String::from_utf16_lossy(&class[..n as usize]).as_str(),
            "Progman"
                | "WorkerW"
                | "Shell_TrayWnd"
                | "Shell_SecondaryTrayWnd"
                | "QuotaNode.Layered.09"
        ) {
            return false;
        }
        let m = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        if m != MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST) {
            return false;
        }
        let r = bounds(fg);
        let screen = monitor(m).rcMonitor;
        r.x <= screen.left
            && r.y <= screen.top
            && r.x + r.w >= screen.right
            && r.y + r.h >= screen.bottom
    }
}
fn create(ex: u32, style: u32, owner: HWND) -> HWND {
    unsafe {
        CreateWindowExW(
            ex,
            CLASS,
            w!(""),
            style,
            0,
            0,
            1,
            1,
            owner,
            null_mut(),
            GetModuleHandleW(null()),
            null(),
        )
    }
}
fn display_device(hwnd: HWND) -> Option<[u16; 32]> {
    unsafe {
        if hwnd.is_null() {
            return None;
        }
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        // cbSize requests the full extended struct, including szDevice.
        (GetMonitorInfoW(monitor, (&raw mut info).cast()) != 0).then_some(info.szDevice)
    }
}
// Explorer moves the primary HWND on a display role change. Follow the
// original device when possible, retaining its identity during disconnection.
fn host_window(target: &mut Option<[u16; 32]>) -> HWND {
    unsafe {
        let primary = FindWindowW(w!("Shell_TrayWnd"), null());
        if let Some(device) = display_device(primary)
            && *target.get_or_insert(device) == device
        {
            return primary;
        }
        let mut after = null_mut();
        loop {
            let next = FindWindowExW(null_mut(), after, w!("Shell_SecondaryTrayWnd"), null());
            if next.is_null() || next == after {
                break;
            }
            if primary.is_null() || display_device(next) == *target {
                return next;
            }
            after = next;
        }
        primary
    }
}

fn window_band(hwnd: HWND) -> Option<u32> {
    type Query = unsafe extern "system" fn(HWND, *mut u32) -> i32;
    static QUERY: std::sync::OnceLock<Option<Query>> = std::sync::OnceLock::new();
    unsafe {
        let query = (*QUERY.get_or_init(|| {
            let module = GetModuleHandleW(w!("user32.dll"));
            let address = windows_sys::Win32::System::LibraryLoader::GetProcAddress(
                module,
                c"GetWindowBand".as_ptr().cast(),
            )?;
            Some(std::mem::transmute::<
                unsafe extern "system" fn() -> isize,
                Query,
            >(address))
        }))?;
        let mut band = 0;
        (query(hwnd, &mut band) != 0).then_some(band)
    }
}
fn child(host: HWND, class: *const u16) -> Option<Rect> {
    unsafe {
        let hwnd = FindWindowExW(host, null_mut(), class, null());
        (!hwnd.is_null() && IsWindowVisible(hwnd) != 0)
            .then(|| bounds(hwnd))
            .filter(|r| r.w > 0 && r.h > 0)
    }
}
// UIA providers may send synchronous messages to our own layered child.
// Keep all COM objects and subscriptions on a windowless MTA, never in tick.
pub(crate) use occupancy::shutdown as shutdown_occupancy;

mod occupancy {
    use super::*;
    use std::{
        mem::ManuallyDrop,
        sync::mpsc::{self, Receiver, SyncSender, sync_channel},
    };
    use windows::Win32::{
        Foundation::HWND as Window,
        System::{Com::*, Variant::VARIANT},
        UI::Accessibility::*,
    };
    use windows_core::{HRESULT, Interface, Ref, Result};

    const QUIET: Duration = Duration::from_millis(65);
    const MAX_WAIT: Duration = Duration::from_millis(225);
    const VERIFY_LIMIT: Duration = Duration::from_secs(2);
    const SIDE_CONFIRM: Duration = Duration::from_millis(250);

    #[derive(Default)]
    struct Placement {
        slot: Slot,
        on_right: bool,
        crossing_since: Option<Instant>,
    }
    impl Placement {
        // Count independent measurements, never HWND ticks or cached redraws.
        fn observe(&mut self, key: &Key, items: &Occupancy, now: Instant) {
            let next = key.solve(Some(items));
            if !next.4 {
                *self = Self::default();
                return;
            }
            if key.placement.needs_start(key.bar) {
                let Some(start) = items.valid_start(key.bar) else {
                    return;
                };
                let right = key.bar.x + next.0 >= start.x + start.w;
                if right != self.on_right {
                    let since = *self.crossing_since.get_or_insert(now);
                    if now.duration_since(since) < SIDE_CONFIRM {
                        return;
                    }
                    self.on_right = right;
                }
            }
            self.crossing_since = None;
            self.slot = next;
        }
    }

    #[derive(Default)]
    struct State {
        control: usize,
        suspended: bool,
        retry_at: Option<Instant>,
        pending_generation: u64,
        published_generation: u64,
        pending_since: Option<Instant>,
        items: Option<Occupancy>,
        key: Option<Key>,
        placement: Placement,
    }
    impl State {
        fn request(&mut self, now: Instant) {
            self.pending_generation = self.pending_generation.wrapping_add(1);
            self.pending_since.get_or_insert(now);
        }

        fn revoke(&mut self) {
            self.published_generation = self.published_generation.wrapping_add(1);
            self.items = None;
            self.placement = Placement::default();
        }

        // Also checked by the HWND health tick while a provider is blocked.
        fn expire(&mut self, now: Instant) -> bool {
            if self.items.is_some()
                && self
                    .pending_since
                    .is_some_and(|t| now.duration_since(t) >= VERIFY_LIMIT)
            {
                self.revoke();
                return true;
            }
            false
        }

        fn failed(&mut self, now: Instant) -> bool {
            self.placement.crossing_since = None;
            self.pending_since.get_or_insert(now);
            let changed = self.expire(now);
            self.retry_at = Some(now + self.failure_delay());
            changed
        }

        fn failure_delay(&self) -> Duration {
            if self.items.is_some() {
                Duration::from_millis(250)
            } else {
                VERIFY_LIMIT
            }
        }

        fn retry_delay(&self) -> Option<Duration> {
            if self.retry_at.is_some() {
                Some(self.failure_delay())
            } else {
                self.placement.crossing_since.map(|_| SIDE_CONFIRM)
            }
        }

        // Return true only when the window thread needs to reconsider its slot.
        fn publish(&mut self, next: Occupancy, request: u64, now: Instant) -> bool {
            if self.key.as_ref().is_some_and(|key| !key.accepts(&next)) {
                return self.failed(now);
            }
            // A new event during measurement already queued a follow-up. Keep
            // this verified result usable even under a continuous event stream.
            self.pending_since = (self.pending_generation != request).then_some(now);
            self.retry_at = None;
            // Identical samples may confirm a crossing, including after resume.
            // Once configured, compare solved slots rather than raw controls.
            let changed = if let Some(key) = &self.key {
                let previous = self.placement.slot;
                self.placement.observe(key, &next, now);
                previous != self.placement.slot
            } else {
                self.items.as_ref() != Some(&next)
            };
            self.items = Some(next);
            if changed {
                self.published_generation = self.published_generation.wrapping_add(1);
            }
            changed
        }

        fn notify(&self) {
            if self.control != 0 {
                unsafe {
                    PostMessageW(self.control as HWND, OCCUPANCY, 0, 0);
                }
            }
        }
    }

    #[derive(Clone)]
    struct Signal {
        state: Arc<Mutex<State>>,
        tx: SyncSender<()>,
    }
    impl Signal {
        fn retire(&self) {
            let mut state = self.state.lock().unwrap();
            if state.control != 0 {
                state.control = 0;
                state.revoke();
                let _ = self.tx.try_send(());
            }
        }

        fn refresh(&self) {
            self.refresh_at(Instant::now());
        }
        fn refresh_at(&self, now: Instant) {
            let mut s = self.state.lock().unwrap();
            // Coalesce provider noise into the already scheduled retry. HWND
            // geometry and user configuration changes bypass this throttle.
            if s.control == 0 || s.suspended || s.retry_at.is_some_and(|t| now < t) {
                return;
            }
            s.request(now);
            let _ = self.tx.try_send(());
        }
    }

    // windows 0.62.2's generated property thunk drops its by-value VARIANT
    // after calling the Rust method, even though UIA owns the [in] payload.
    // Keep the native IID and ABI, but suppress Drop at the ABI boundary.
    #[windows_core::interface("40cd37d4-c756-4b0c-8c6f-bddfeeb13b50")]
    unsafe trait BorrowedPropertyHandler: windows_core::IUnknown {
        fn changed_property(
            &self,
            sender: Ref<'_, IUIAutomationElement>,
            property: UIA_PROPERTY_ID,
            value: ManuallyDrop<VARIANT>,
        ) -> HRESULT;
    }

    #[windows_core::implement(IUIAutomationStructureChangedEventHandler, BorrowedPropertyHandler)]
    struct Events(Signal);
    impl Events {
        fn changed(&self, sender: Ref<IUIAutomationElement>) -> Result<()> {
            // Only read data already supplied by UIA on the callback thread.
            let pid = sender
                .as_ref()
                .and_then(|e| unsafe { e.CachedProcessId().ok() });
            self.sender_changed(pid);
            Ok(())
        }
        fn sender_changed(&self, pid: Option<i32>) {
            if pid != Some(std::process::id() as i32) {
                self.0.refresh();
            }
        }
    }
    impl IUIAutomationStructureChangedEventHandler_Impl for Events_Impl {
        fn HandleStructureChangedEvent(
            &self,
            sender: Ref<IUIAutomationElement>,
            _: StructureChangeType,
            _: *const SAFEARRAY,
        ) -> Result<()> {
            self.changed(sender)
        }
    }
    impl BorrowedPropertyHandler_Impl for Events_Impl {
        unsafe fn changed_property(
            &self,
            sender: Ref<'_, IUIAutomationElement>,
            _: UIA_PROPERTY_ID,
            _: ManuallyDrop<VARIANT>,
        ) -> HRESULT {
            self.changed(sender).into()
        }
    }

    fn property_handler(signal: &Signal) -> Result<IUIAutomationPropertyChangedEventHandler> {
        let handler: BorrowedPropertyHandler = Events(signal.clone()).into();
        handler.cast()
    }

    #[test]
    fn property_callback_preserves_caller_owned_variant() {
        let (tx, rx) = sync_channel(1);
        let signal = Signal {
            state: Arc::new(Mutex::new(State {
                control: 1,
                ..Default::default()
            })),
            tx,
        };
        let handler = property_handler(&signal).unwrap();
        // A VT_UNKNOWN gives us an observable Release without touching freed
        // memory. Only clear the caller's copy if the callback left it alive.
        let probe = Signal {
            state: Arc::default(),
            tx: signal.tx.clone(),
        };
        let alive = Arc::downgrade(&probe.state);
        let object: IUIAutomationStructureChangedEventHandler = Events(probe).into();
        let payload = object.cast::<windows_core::IUnknown>().unwrap();
        let value = ManuallyDrop::new(VARIANT::from(payload));
        drop(object);
        unsafe {
            handler
                .HandlePropertyChangedEvent(None, UIA_ValueValuePropertyId, &value)
                .unwrap();
        }
        assert_eq!(alive.strong_count(), 1, "UIA still owns the payload");
        drop(ManuallyDrop::into_inner(value));
        assert_eq!(alive.strong_count(), 0);
        assert!(rx.try_recv().is_ok());
    }

    struct Apartment;
    impl Drop for Apartment {
        fn drop(&mut self) {
            unsafe { CoUninitialize() }
        }
    }
    struct Subscription {
        api: IUIAutomation2,
        root: IUIAutomationElement,
        structure: IUIAutomationStructureChangedEventHandler,
        property: IUIAutomationPropertyChangedEventHandler,
    }
    impl Drop for Subscription {
        fn drop(&mut self) {
            unsafe {
                let _ = self
                    .api
                    .RemovePropertyChangedEventHandler(&self.root, &self.property);
                let _ = self
                    .api
                    .RemoveStructureChangedEventHandler(&self.root, &self.structure);
            }
        }
    }
    impl Subscription {
        fn new(host: HWND, signal: &Signal) -> Result<Self> {
            unsafe {
                let api: IUIAutomation2 =
                    CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)?;
                api.SetConnectionTimeout(1000)?;
                api.SetTransactionTimeout(1500)?;
                let root = api.ElementFromHandle(Window(host))?;
                let cache = api.CreateCacheRequest()?;
                cache.AddProperty(UIA_ProcessIdPropertyId)?;
                let sub = Self {
                    api,
                    root,
                    structure: Events(signal.clone()).into(),
                    property: property_handler(signal)?,
                };
                sub.api.AddStructureChangedEventHandler(
                    &sub.root,
                    TreeScope_Subtree,
                    &cache,
                    &sub.structure,
                )?;
                sub.api.AddPropertyChangedEventHandlerNativeArray(
                    &sub.root,
                    TreeScope_Subtree,
                    &cache,
                    &sub.property,
                    &[UIA_BoundingRectanglePropertyId, UIA_IsOffscreenPropertyId],
                )?;
                Ok(sub)
            }
        }

        fn measure(&self, host: HWND) -> Result<Option<Occupancy>> {
            unsafe {
                let bar = bounds(host);
                if bar.w <= 0 || bar.h <= 0 {
                    return Ok(None);
                }
                let mut items = Occupancy {
                    start: child(host, w!("Start")),
                    tray: child(host, w!("TrayNotifyWnd"))
                        .or_else(|| child(host, w!("ClockButton"))),
                    ..Default::default()
                };
                for class in [
                    w!("Widgets"),
                    w!("TaskbarWidgets"),
                    w!("TrayShowDesktopButtonWClass"),
                    w!("SearchButton"),
                ] {
                    items.controls.extend(child(host, class));
                }
                // ReBar and task-list HWNDs describe containers. Their unused
                // client area is not evidence of individual button positions.
                let rebar = FindWindowExW(host, null_mut(), w!("ReBarWindow32"), null());
                let parent = if rebar.is_null() { host } else { rebar };
                let switcher = FindWindowExW(parent, null_mut(), w!("MSTaskSwWClass"), null());
                let list = if switcher.is_null() { parent } else { switcher };
                let classic = child(list, w!("MSTaskListWClass"))
                    .or_else(|| child(parent, w!("MSTaskListWClass")))
                    .or_else(|| child(parent, w!("MSTaskSwWClass")));
                let request = self.api.CreateCacheRequest()?;
                request.SetAutomationElementMode(AutomationElementMode_None)?;
                for id in [
                    UIA_ProcessIdPropertyId,
                    UIA_ControlTypePropertyId,
                    UIA_BoundingRectanglePropertyId,
                    UIA_ClassNamePropertyId,
                    UIA_AutomationIdPropertyId,
                    UIA_IsOffscreenPropertyId,
                ] {
                    request.AddProperty(id)?;
                }
                let all = self.root.FindAllBuildCache(
                    TreeScope_Descendants,
                    &self.api.RawViewCondition()?,
                    &request,
                )?;
                let mut task = false;
                for i in 0..all.Length()? {
                    let e = all.GetElement(i)?;
                    if e.CachedProcessId()? == std::process::id() as i32
                        || e.CachedIsOffscreen()?.as_bool()
                    {
                        continue;
                    }
                    let kind = e.CachedControlType()?;
                    let class = e.CachedClassName()?.to_string();
                    let id = e.CachedAutomationId()?.to_string();
                    let app = class.contains("TaskListButton") || id.starts_with("Appid:");
                    let start = id == "StartButton" || class == "Start";
                    let tray = class == "TrayNotifyWnd";
                    if !app
                        && !start
                        && !tray
                        && !class.contains("Widgets")
                        && ![
                            UIA_ButtonControlTypeId,
                            UIA_SplitButtonControlTypeId,
                            UIA_ListItemControlTypeId,
                            UIA_TabItemControlTypeId,
                            UIA_CheckBoxControlTypeId,
                            UIA_EditControlTypeId,
                            UIA_MenuItemControlTypeId,
                            UIA_HyperlinkControlTypeId,
                            UIA_RadioButtonControlTypeId,
                            UIA_ScrollBarControlTypeId,
                            UIA_ThumbControlTypeId,
                        ]
                        .contains(&kind)
                    {
                        continue;
                    }
                    let r = e.CachedBoundingRectangle()?;
                    if r.right <= r.left || r.bottom <= r.top {
                        if app {
                            return Ok(None);
                        }
                        continue;
                    }
                    if r.right <= bar.x
                        || r.bottom <= bar.y
                        || r.left >= bar.x + bar.w
                        || r.top >= bar.y + bar.h
                    {
                        continue;
                    }
                    let rect = Rect::new(r.left, r.top, r.right - r.left, r.bottom - r.top);
                    if start {
                        items.start.get_or_insert(rect);
                    }
                    if tray {
                        items.tray.get_or_insert(rect);
                    }
                    // Classic/MSAA buttons can have no automation ID. Only
                    // accept button evidence inside a real ReBar task band.
                    let classic_button = !rebar.is_null()
                        && (kind == UIA_ButtonControlTypeId || kind == UIA_ListItemControlTypeId)
                        && classic.is_some_and(|band| {
                            rect.x >= band.x
                                && rect.y >= band.y
                                && r.right <= band.x + band.w
                                && r.bottom <= band.y + band.h
                        });
                    task |= app || classic_button;
                    items.controls.push(rect);
                }
                if !task {
                    // On classic Explorer reserve the entire task-list band if
                    // its provider exposes no identifiable task buttons.
                    if let Some(r) = classic.filter(|_| !rebar.is_null()) {
                        items.controls.push(r);
                    } else {
                        return Ok(None);
                    }
                }
                Ok((bounds(host) == bar).then_some(items))
            }
        }
    }

    #[test]
    #[ignore = "requires an interactive Explorer taskbar"]
    fn explorer_occupancy_read_only() -> Result<()> {
        let host = unsafe { FindWindowW(w!("Shell_TrayWnd"), null()) };
        assert!(!host.is_null());
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok()? };
        let _apartment = Apartment;
        let (tx, _rx) = sync_channel(1);
        // No control HWND, so callbacks cannot post messages.
        let signal = Signal {
            state: Arc::default(),
            tx,
        };
        for _ in 0..8 {
            let sub = Subscription::new(host, &signal)?;
            let _ = sub.measure(host)?;
            std::thread::sleep(Duration::from_millis(150));
        }
        Ok(())
    }

    // One process-wide queue, including across bar disable/enable cycles. A
    // retired target wakes its receiver, then the MTA drops both handlers
    // before dequeuing another target. No COM call runs under a shared lock.
    struct Target {
        host: usize,
        signal: Signal,
        rx: Receiver<()>,
    }
    struct Worker {
        queue: Option<mpsc::Sender<Target>>,
        current: Option<Signal>,
        closed: bool,
    }
    static WORKER: Mutex<Worker> = Mutex::new(Worker {
        queue: None,
        current: None,
        closed: false,
    });

    pub(crate) fn shutdown() {
        let mut worker = WORKER.lock().unwrap();
        worker.closed = true;
        if let Some(signal) = worker.current.take() {
            signal.retire();
        }
        // Disconnect the queue. Subscription and apartment guards unwind
        // on their owning thread without waiting on a UIA provider here.
        worker.queue.take();
    }

    fn enqueue(mut target: Target) -> Option<()> {
        let mut worker = WORKER.lock().unwrap();
        if worker.closed {
            return None;
        }
        if let Some(old) = worker.current.replace(target.signal.clone()) {
            old.retire();
        }
        if let Some(tx) = worker.queue.as_ref() {
            match tx.send(target) {
                Ok(()) => return Some(()),
                Err(err) => target = err.0,
            }
        }
        let (tx, jobs) = mpsc::channel();
        std::thread::Builder::new()
            .name("taskbar-occupancy".into())
            .spawn(move || {
                crate::observe::taskbar_thread();
                unsafe {
                    windows_sys::Win32::UI::HiDpi::SetThreadDpiAwarenessContext(
                        windows_sys::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
                    );
                }
                let mut apartment = None;
                serve(jobs, |host, signal| {
                    if apartment.is_none() {
                        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok()? };
                        apartment = Some(Apartment);
                    }
                    Subscription::new(host, signal)
                });
            })
            .ok()?;
        tx.send(target).ok()?;
        worker.queue = Some(tx);
        Some(())
    }

    trait Provider {
        fn sample(&self, host: HWND) -> Result<Option<Occupancy>>;
    }
    impl Provider for Subscription {
        fn sample(&self, host: HWND) -> Result<Option<Occupancy>> {
            self.measure(host)
        }
    }

    fn serve<P: Provider>(
        jobs: Receiver<Target>,
        mut connect: impl FnMut(HWND, &Signal) -> Result<P>,
    ) {
        for Target { host, signal, rx } in jobs {
            if signal.state.lock().unwrap().control == 0 {
                continue;
            }
            let host = host as HWND;
            let mut subscription = None;
            let mut retry = None;
            let mut backoff = Duration::from_millis(125);
            signal.refresh();
            loop {
                if let Some(delay) = retry {
                    let _ = rx.recv_timeout(delay);
                } else if rx.recv().is_err() {
                    break;
                }
                let start = Instant::now();
                while let Some(wait) = debounce_wait(start.elapsed()) {
                    if signal.state.lock().unwrap().control == 0 || rx.recv_timeout(wait).is_err() {
                        break;
                    }
                }
                let (request, published) = {
                    let mut s = signal.state.lock().unwrap();
                    if s.control == 0 {
                        break;
                    }
                    if s.suspended {
                        retry = None;
                        continue;
                    }
                    // A timed confirmation can block just like an event-driven probe.
                    s.pending_since.get_or_insert_with(Instant::now);
                    (s.pending_generation, s.published_generation)
                };
                let started = Instant::now();
                let result = match &subscription {
                    Some(sub) => P::sample(sub, host),
                    None => connect(host, &signal).and_then(|sub| {
                        let result = sub.sample(host);
                        subscription = Some(sub);
                        result
                    }),
                };
                let now = Instant::now();
                crate::observe::shell(crate::observe::ShellEvent::Probe, now - started, None);
                if let Err(error) = result {
                    // A stale root can outlive a provider even if the HWND
                    // never changes. Unsubscribe outside State, even on expiry.
                    crate::observe::shell(
                        crate::observe::ShellEvent::UiaError,
                        now - started,
                        Some(error.code().0),
                    );
                    drop(subscription.take());
                    let mut s = signal.state.lock().unwrap();
                    if s.control == 0 {
                        break;
                    }
                    if published == s.published_generation && s.failed(now) {
                        s.notify();
                    }
                    drop(s);
                    // A noisy failing provider must not bypass the backoff.
                    // Drop wakes this wait immediately on a retarget.
                    let until = Instant::now() + backoff;
                    backoff = (backoff * 2).min(VERIFY_LIMIT);
                    while signal.state.lock().unwrap().control != 0 {
                        let Some(left) = until.checked_duration_since(Instant::now()) else {
                            break;
                        };
                        if rx.recv_timeout(left).is_err() {
                            break;
                        }
                    }
                    retry = Some(Duration::ZERO);
                    continue;
                }
                backoff = Duration::from_millis(125);
                let mut s = signal.state.lock().unwrap();
                if s.control == 0 {
                    break;
                }
                if published != s.published_generation {
                    retry = Some(Duration::ZERO);
                    continue;
                }
                let changed = if let Ok(Some(items)) = result {
                    s.publish(items, request, now)
                } else {
                    s.failed(now)
                };
                retry = s.retry_delay();
                if changed {
                    s.notify();
                }
            }
        }
    }

    fn debounce_wait(elapsed: Duration) -> Option<Duration> {
        (elapsed < MAX_WAIT).then(|| QUIET.min(MAX_WAIT - elapsed))
    }

    type Slot = (i32, i32, i32, i32, bool);
    type HostGeometry = (Rect, Option<Rect>, Option<Rect>, u32);
    #[derive(PartialEq, Eq)]
    struct Key {
        bar: Rect,
        dpi: u32,
        desired: i32,
        centered: bool,
        widgets: bool,
        placement: TaskbarPlacement,
        style: TaskbarStyle,
    }
    impl Key {
        fn accepts(&self, items: &Occupancy) -> bool {
            !self.placement.needs_start(self.bar) || items.valid_start(self.bar).is_some()
        }
        fn solve(&self, items: Option<&Occupancy>) -> Slot {
            solve_slot(
                self.bar,
                items,
                (self.centered, self.widgets),
                self.dpi as f32 / 96.,
                self.desired,
                self.placement,
                self.style,
            )
        }
    }
    pub(super) struct Watch {
        frame_generation: Option<u64>,
        signal: Signal,
        geometry: HostGeometry,
    }
    impl Watch {
        pub(super) fn new(host: HWND, dpi: u32) -> Option<Self> {
            let (tx, rx) = sync_channel(1);
            let state = State {
                control: CONTROL.get() as usize,
                ..Default::default()
            };
            let signal = Signal {
                state: Arc::new(Mutex::new(state)),
                tx,
            };
            enqueue(Target {
                host: host as usize,
                signal: signal.clone(),
                rx,
            })?;
            Some(Self {
                signal,
                geometry: Self::geometry(host, dpi),
                frame_generation: None,
            })
        }
        fn geometry(host: HWND, dpi: u32) -> HostGeometry {
            (
                bounds(host),
                child(host, w!("Start")),
                child(host, w!("TrayNotifyWnd")).or_else(|| child(host, w!("ClockButton"))),
                dpi,
            )
        }
        pub(super) fn refresh(&self) {
            self.signal.refresh();
        }
        pub(super) fn suspend(&self, suspended: bool) {
            let mut s = self.signal.state.lock().unwrap();
            if s.suspended == suspended {
                return;
            }
            s.suspended = suspended;
            s.placement.crossing_since = None;
            s.retry_at = None;
            s.pending_since = None;
            s.published_generation = s.published_generation.wrapping_add(1);
            if !suspended {
                s.request(Instant::now());
            }
            let _ = self.signal.tx.try_send(());
        }
        pub(super) fn slot(
            &mut self,
            host: HWND,
            dpi: u32,
            explorer: &ExplorerLayout,
            desired: i32,
            cfg: TaskbarConfig,
        ) -> Slot {
            self.slot_for(
                Self::geometry(host, dpi),
                explorer,
                desired,
                cfg,
                Instant::now(),
            )
        }
        fn slot_for(
            &mut self,
            geometry: HostGeometry,
            explorer: &ExplorerLayout,
            desired: i32,
            cfg: TaskbarConfig,
            now: Instant,
        ) -> Slot {
            let mut s = self.signal.state.lock().unwrap();
            if s.control == 0 {
                return (0, 0, 0, 0, false);
            }
            if self.geometry != geometry {
                // Native anchors also disappear during Explorer relayout. Only
                // a new coordinate system invalidates a left slot immediately.
                if self.geometry.0 != geometry.0
                    || self.geometry.3 != geometry.3
                    || !cfg.placement.needs_start(geometry.0)
                {
                    s.revoke();
                    s.pending_since = None;
                }
                self.geometry = geometry;
                s.request(now);
                let _ = self.signal.tx.try_send(());
            }
            s.expire(now);
            let key = Key {
                bar: geometry.0,
                dpi: geometry.3,
                desired,
                centered: explorer.centered,
                widgets: explorer.widgets,
                placement: cfg.placement,
                style: cfg.style,
            };
            if s.key.as_ref() != Some(&key) {
                let alignment_changed = s
                    .key
                    .as_ref()
                    .is_some_and(|old| old.centered != key.centered);
                let reset = s.key.as_ref().is_some_and(|old| {
                    old.placement != key.placement || old.widgets != key.widgets
                });
                if reset {
                    s.placement = Placement::default();
                }
                let incompatible = s.items.as_ref().is_some_and(|items| !key.accepts(items));
                if incompatible || alignment_changed {
                    s.revoke();
                    s.pending_since = None;
                }
                let state = &mut *s;
                if let Some(items) = &state.items {
                    // Recalculating the width cannot advance a pending crossing.
                    let sample_time = state.placement.crossing_since.unwrap_or(now);
                    state.placement.observe(&key, items, sample_time);
                }
                if reset
                    || incompatible
                    || alignment_changed
                    || s.placement.crossing_since.is_some()
                {
                    s.request(now);
                    let _ = self.signal.tx.try_send(());
                }
                s.key = Some(key);
            }
            self.frame_generation = s.items.as_ref().map(|_| s.published_generation);
            s.placement.slot
        }
        pub(super) fn current(&self) -> bool {
            let s = self.signal.state.lock().unwrap();
            self.frame_generation == Some(s.published_generation) && s.items.is_some()
        }
        pub(super) fn has_visible_slot(&self) -> bool {
            let s = self.signal.state.lock().unwrap();
            s.placement.slot.4
        }
    }
    #[cfg(test)]
    mod tests {
        use super::*;

        fn fixture() -> (Watch, Receiver<()>) {
            let (tx, rx) = sync_channel(1);
            let signal = Signal {
                state: Arc::new(Mutex::new(State {
                    control: 1,
                    ..Default::default()
                })),
                tx,
            };
            let geometry = (Rect::new(0, 0, 1200, 48), None, None, 96);
            (
                Watch {
                    signal,
                    geometry,
                    frame_generation: None,
                },
                rx,
            )
        }

        struct Fake {
            host: usize,
            fail: bool,
            events: mpsc::Sender<(usize, &'static str, std::thread::ThreadId)>,
        }
        impl Fake {
            fn record(&self, action: &'static str) {
                self.events
                    .send((self.host, action, std::thread::current().id()))
                    .unwrap();
            }
        }
        impl Provider for Fake {
            fn sample(&self, _: HWND) -> Result<Option<Occupancy>> {
                self.record("measure");
                if self.fail {
                    Err(windows_core::Error::from_hresult(HRESULT(
                        0x80040201u32 as i32,
                    )))
                } else {
                    Ok(Some(snapshot()))
                }
            }
        }
        impl Drop for Fake {
            fn drop(&mut self) {
                self.record("remove");
            }
        }

        fn lifecycle(replace_root: bool) {
            let (tx, jobs) = mpsc::channel();
            let (events, log) = mpsc::channel();
            let worker = std::thread::spawn(move || {
                let mut fail = replace_root;
                serve(jobs, |host, _| {
                    let sub = Fake {
                        host: host as usize,
                        fail: std::mem::take(&mut fail),
                        events: events.clone(),
                    };
                    sub.record("install");
                    Ok(sub)
                });
            });
            let expect = |host, action| {
                assert_eq!(
                    log.recv_timeout(Duration::from_secs(4)).unwrap(),
                    (host, action, worker.thread().id())
                );
            };
            let start = |host| {
                let (watch, rx) = fixture();
                // Preseed equal data so the worker never posts to a real HWND.
                publish(&watch, snapshot(), Instant::now());
                tx.send(Target {
                    host,
                    signal: watch.signal.clone(),
                    rx,
                })
                .unwrap();
                watch
            };
            let first = start(10);
            expect(10, "install");
            expect(10, "measure");
            let next = if replace_root {
                first
            } else {
                let next = start(11);
                drop(first);
                next
            };
            let host = if replace_root { 10 } else { 11 };
            expect(10, "remove");
            expect(host, "install");
            expect(host, "measure");
            // Fake reports "measure" before serve publishes the result.
            // Until publication, refresh may still coalesce with the failed
            // sample's retry. Wait for completion before testing reuse.
            let deadline = Instant::now() + Duration::from_secs(4);
            while next.signal.state.lock().unwrap().pending_since.is_some() {
                assert!(Instant::now() < deadline, "replacement was not published");
                std::thread::sleep(Duration::from_millis(1));
            }
            // A subsequent request must reuse the replacement.
            next.refresh();
            expect(host, "measure");
            // The recovered subscription kept the verified generation stable.
            {
                let state = next.signal.state.lock().unwrap();
                assert_eq!(state.published_generation, 1);
                assert!(state.items.is_some());
            }
            drop(next);
            expect(host, "remove");
            drop(tx);
            worker.join().unwrap();
        }

        #[test]
        fn stale_root_reconnects_on_same_hwnd() {
            lifecycle(true);
        }

        #[test]
        fn retarget_removes_before_install_on_same_thread() {
            lifecycle(false);
        }

        fn snapshot() -> Occupancy {
            Occupancy {
                start: Some(Rect::new(0, 0, 48, 48)),
                tray: Some(Rect::new(1100, 0, 100, 48)),
                controls: vec![Rect::new(48, 0, 50, 48), Rect::new(98, 0, 50, 48)],
            }
        }

        fn publish(watch: &Watch, items: Occupancy, now: Instant) -> bool {
            let mut s = watch.signal.state.lock().unwrap();
            let request = s.pending_generation;
            s.publish(items, request, now)
        }

        fn slot(watch: &mut Watch, geometry: HostGeometry, now: Instant) -> Slot {
            watch.slot_for(
                geometry,
                &ExplorerLayout::default(),
                410,
                (&TaskbarTray::default()).into(),
                now,
            )
        }

        fn centered(crowded: bool) -> Occupancy {
            let mut items = Occupancy {
                start: Some(Rect::new(500, 0, 48, 48)),
                tray: Some(Rect::new(1100, 0, 100, 48)),
                controls: vec![Rect::new(548, 0, 100, 48)],
            };
            if crowded {
                items.controls.push(Rect::new(0, 0, 450, 48));
            }
            items
        }

        fn partial() -> Occupancy {
            Occupancy {
                start: None,
                ..centered(false)
            }
        }

        fn positioned(watch: &mut Watch, placement: TaskbarPlacement, now: Instant) -> Slot {
            let cfg = TaskbarConfig {
                placement,
                ..(&TaskbarTray::default()).into()
            };
            watch.slot_for(
                watch.geometry,
                &ExplorerLayout {
                    centered: true,
                    ..Default::default()
                },
                410,
                cfg,
                now,
            )
        }

        fn left(watch: &mut Watch, now: Instant) -> Slot {
            positioned(watch, TaskbarPlacement::LeftStart, now)
        }

        fn retry(watch: &Watch) -> Option<Duration> {
            watch.signal.state.lock().unwrap().retry_delay()
        }

        #[test]
        fn alternating_incomplete_anchors_never_move_or_notify() {
            let (mut watch, _rx) = fixture();
            let t = Instant::now();
            publish(&watch, centered(false), t);
            let initial = left(&mut watch, t);
            assert_eq!(initial, (86, 3, 410, 42, true));
            for (i, start) in [
                None,
                Some(Rect::new(500, 0, 0, 48)),
                Some(Rect::new(500, 0, 48, 0)),
                Some(Rect::new(-48, 0, 48, 48)),
                Some(Rect::new(500, 48, 48, 48)),
            ]
            .into_iter()
            .cycle()
            .take(20)
            .enumerate()
            {
                let now = t + Duration::from_secs(i as u64);
                watch.signal.refresh_at(now);
                assert!(!publish(
                    &watch,
                    Occupancy {
                        start,
                        ..centered(false)
                    },
                    now
                ));
                assert!(watch.current());
                assert_eq!(retry(&watch), Some(Duration::from_millis(250)));
                assert_eq!(left(&mut watch, now), initial);
                assert!(!publish(&watch, centered(false), now + SIDE_CONFIRM));
                assert_eq!(retry(&watch), None);
                assert_eq!(left(&mut watch, now + SIDE_CONFIRM), initial);
            }
        }

        #[test]
        fn missing_anchor_expires_once_then_recovers_on_left() {
            let (mut watch, _rx) = fixture();
            let t = Instant::now();
            publish(&watch, centered(false), t);
            let initial = left(&mut watch, t);
            for ms in [0, 250, 1000, 1999] {
                let now = t + Duration::from_millis(ms);
                watch.signal.refresh_at(now);
                assert!(!publish(&watch, partial(), now));
                assert_eq!(left(&mut watch, now), initial);
            }
            let end = t + VERIFY_LIMIT;
            assert!(publish(&watch, partial(), end));
            assert!(!watch.current());
            assert!(!left(&mut watch, end).4);
            assert!(!publish(&watch, partial(), end + VERIFY_LIMIT));
            assert_eq!(retry(&watch), Some(VERIFY_LIMIT));
            assert!(publish(&watch, centered(false), end + VERIFY_LIMIT));
            assert_eq!(left(&mut watch, end + VERIFY_LIMIT), initial);
            assert_eq!(retry(&watch), None);
        }

        #[test]
        fn no_first_flash_even_if_provider_wins_startup_race() {
            use TaskbarPlacement::*;
            for placement in [LeftStart, LeftEdge] {
                for early in [true, false] {
                    let (mut watch, _rx) = fixture();
                    let t = Instant::now();
                    if early {
                        publish(&watch, partial(), t);
                    }
                    assert!(!positioned(&mut watch, placement, t).4);
                    assert!(!publish(&watch, partial(), t));
                    assert!(!positioned(&mut watch, placement, t).4);
                    assert_eq!(retry(&watch), Some(VERIFY_LIMIT));
                    assert!(publish(&watch, centered(false), t + QUIET));
                    assert_eq!(
                        positioned(&mut watch, placement, t + QUIET).0,
                        if placement == LeftStart { 86 } else { 4 }
                    );
                }
            }
        }

        #[test]
        fn crossing_requires_independent_stable_samples_in_both_directions() {
            let (mut watch, _rx) = fixture();
            let t = Instant::now();
            publish(&watch, centered(false), t);
            let initial = left(&mut watch, t);
            assert!(!publish(&watch, centered(true), t));
            assert_eq!(retry(&watch), Some(SIDE_CONFIRM));
            assert_eq!(left(&mut watch, t + SIDE_CONFIRM), initial);
            assert!(!publish(&watch, centered(false), t + SIDE_CONFIRM));
            assert_eq!(retry(&watch), None);
            let now = t + SIDE_CONFIRM * 2;
            assert!(!publish(&watch, centered(true), now));
            assert!(!publish(&watch, centered(true), now + QUIET));
            assert_eq!(left(&mut watch, now + QUIET), initial);
            assert!(publish(&watch, centered(true), now + SIDE_CONFIRM));
            let right = left(&mut watch, now + SIDE_CONFIRM);
            assert_eq!(right, (686, 3, 410, 42, true));
            let now = now + SIDE_CONFIRM * 2;
            assert!(!publish(&watch, centered(false), now));
            assert_eq!(left(&mut watch, now), right);
            assert!(!publish(&watch, centered(true), now + QUIET));
            assert!(!publish(&watch, centered(false), now + SIDE_CONFIRM));
            assert_eq!(left(&mut watch, now + SIDE_CONFIRM), right);
            assert!(publish(&watch, centered(false), now + SIDE_CONFIRM * 2));
            assert_eq!(left(&mut watch, now + SIDE_CONFIRM * 2), initial);
            assert_eq!(retry(&watch), None);
        }

        #[test]
        fn incomplete_probe_breaks_confirmation_even_for_identical_next_sample() {
            let (mut watch, _rx) = fixture();
            let t = Instant::now();
            assert!(!left(&mut watch, t).4);
            assert!(!publish(&watch, centered(true), t));
            assert!(!publish(&watch, partial(), t + QUIET));
            assert!(!publish(&watch, centered(true), t + SIDE_CONFIRM));
            assert!(!left(&mut watch, t + SIDE_CONFIRM).4);
            assert!(publish(&watch, centered(true), t + SIDE_CONFIRM * 2));
            assert_eq!(left(&mut watch, t + SIDE_CONFIRM * 2).0, 686);
        }

        #[test]
        fn explicit_placement_changes_bypass_old_confirmation() {
            use TaskbarPlacement::*;
            let (mut watch, _rx) = fixture();
            let t = Instant::now();
            publish(&watch, centered(false), t);
            assert_eq!(left(&mut watch, t).0, 86);
            assert!(!publish(&watch, centered(true), t));
            assert_eq!(positioned(&mut watch, Right, t).0, 686);
            assert!(!publish(&watch, partial(), t));
            assert_eq!(positioned(&mut watch, Right, t).0, 686);
            assert!(!left(&mut watch, t).4);
            assert!(publish(&watch, centered(false), t));
            assert_eq!(left(&mut watch, t).0, 86);
            assert_eq!(positioned(&mut watch, LeftEdge, t).0, 4);
        }

        #[test]
        fn minimum_width_fluctuations_do_not_cross_sides() {
            let (mut watch, _rx) = fixture();
            let t = Instant::now();
            let compressed = || {
                let mut items = centered(false);
                items.controls.push(Rect::new(0, 0, 448, 48));
                items
            };
            publish(&watch, compressed(), t);
            let initial = left(&mut watch, t);
            assert_eq!(initial, (452, 3, 44, 42, true));
            for i in 1..=10 {
                let now = t + SIDE_CONFIRM * i;
                let mut items = compressed();
                items.controls[1].w += i as i32 % 2;
                assert!(!publish(&watch, items, now));
                assert_eq!(left(&mut watch, now), initial);
            }
        }

        #[test]
        fn alignment_changes_require_fresh_measurements() {
            let (mut watch, rx) = fixture();
            let t = Instant::now();
            let cfg = TaskbarConfig {
                placement: TaskbarPlacement::LeftStart,
                ..(&TaskbarTray::default()).into()
            };
            let geometry = watch.geometry;
            let aligned = ExplorerLayout::default();
            publish(&watch, centered(false), t);
            assert!(left(&mut watch, t).4);
            assert!(!publish(&watch, centered(true), t));
            let now = t + SIDE_CONFIRM;
            assert!(!watch.slot_for(geometry, &aligned, 410, cfg, now).4);
            rx.try_recv().unwrap();
            assert!(!publish(&watch, snapshot(), now));
            assert!(publish(&watch, snapshot(), now + SIDE_CONFIRM));
            assert_eq!(
                watch
                    .slot_for(geometry, &aligned, 410, cfg, now + SIDE_CONFIRM)
                    .0,
                686
            );
            assert!(!left(&mut watch, now + SIDE_CONFIRM).4);
            rx.try_recv().unwrap();
            assert!(publish(&watch, centered(false), now + SIDE_CONFIRM));
            assert_eq!(left(&mut watch, now + SIDE_CONFIRM).0, 86);
        }

        #[test]
        fn retry_throttles_noisy_events_and_pauses_until_resume() {
            let (mut watch, rx) = fixture();
            let t = Instant::now();
            assert!(!left(&mut watch, t).4);
            assert!(!publish(&watch, partial(), t));
            for i in 1..20 {
                watch.signal.refresh_at(t + Duration::from_millis(i * 100));
                assert!(rx.try_recv().is_err());
            }
            watch.suspend(true);
            rx.try_recv().unwrap();
            assert_eq!(retry(&watch), None);
            watch.signal.refresh_at(t + VERIFY_LIMIT * 2);
            assert!(rx.try_recv().is_err());
            watch.suspend(false);
            rx.try_recv().unwrap();
            assert!(publish(&watch, centered(false), t + VERIFY_LIMIT * 2));
            assert_eq!(left(&mut watch, t + VERIFY_LIMIT * 2).0, 86);
        }

        #[test]
        fn geometry_change_discards_unconfirmed_side_and_old_coordinates() {
            let (mut watch, rx) = fixture();
            let t = Instant::now();
            publish(&watch, centered(false), t);
            assert!(left(&mut watch, t).4);
            let mut geometry = watch.geometry;
            let cfg = TaskbarConfig {
                placement: TaskbarPlacement::LeftStart,
                ..(&TaskbarTray::default()).into()
            };
            let explorer = ExplorerLayout {
                centered: true,
                ..Default::default()
            };
            for (i, (width, dpi)) in [(1400, 96), (1400, 144)].into_iter().enumerate() {
                let now = t + Duration::from_secs(i as u64);
                assert!(!publish(&watch, centered(true), now));
                geometry.0.w = width;
                geometry.3 = dpi;
                let now = now + SIDE_CONFIRM;
                assert!(!watch.slot_for(geometry, &explorer, 410, cfg, now).4);
                rx.try_recv().unwrap();
                assert!(!publish(&watch, centered(true), now));
                assert!(!left(&mut watch, now).4);
                assert!(publish(&watch, centered(false), now + QUIET));
                assert_eq!(
                    left(&mut watch, now + QUIET).0,
                    if dpi == 96 { 86 } else { 84 }
                );
            }
        }

        #[test]
        fn native_start_disappearance_keeps_position_and_requests_probe() {
            let (mut watch, rx) = fixture();
            let t = Instant::now();
            watch.geometry.1 = centered(false).start;
            publish(&watch, centered(false), t);
            let initial = left(&mut watch, t);
            let mut geometry = watch.geometry;
            geometry.1 = None;
            let cfg = TaskbarConfig {
                placement: TaskbarPlacement::LeftStart,
                ..(&TaskbarTray::default()).into()
            };
            let explorer = ExplorerLayout {
                centered: true,
                ..Default::default()
            };
            assert_eq!(watch.slot_for(geometry, &explorer, 410, cfg, t), initial);
            rx.try_recv().unwrap();
            assert!(!publish(&watch, partial(), t + QUIET));
            assert_eq!(left(&mut watch, t + QUIET), initial);
        }

        #[test]
        fn one_hz_external_events_do_not_hide_or_notify() {
            let (mut watch, rx) = fixture();
            let geometry = watch.geometry;
            let start = Instant::now();
            assert!(!slot(&mut watch, geometry, start).4);
            assert!(publish(&watch, snapshot(), start));
            let initial = slot(&mut watch, geometry, start);
            assert!(initial.4);
            for second in 1..=30 {
                let now = start + Duration::from_secs(second);
                watch.signal.refresh_at(now);
                assert!(rx.try_recv().is_ok());
                assert!(watch.current()); // already rasterizing
                assert_eq!(slot(&mut watch, geometry, now), initial);
                let mut next = snapshot();
                next.controls.reverse();
                next.controls.push(next.controls[0]);
                assert!(!publish(&watch, next, now + QUIET));
                assert!(watch.current());
                assert_eq!(slot(&mut watch, geometry, now + QUIET), initial);
            }
        }

        #[test]
        fn unrelated_changes_keep_slot_but_update_future_layout() {
            let (mut watch, _rx) = fixture();
            let geometry = watch.geometry;
            let now = Instant::now();
            assert!(publish(&watch, snapshot(), now));
            let initial = slot(&mut watch, geometry, now);
            assert!(initial.4);
            let mut next = snapshot();
            next.controls.push(Rect::new(300, 0, 40, 48));
            assert!(!publish(&watch, next, now));
            assert!(watch.current());
            assert_eq!(slot(&mut watch, geometry, now), initial);
            assert_eq!(
                watch
                    .signal
                    .state
                    .lock()
                    .unwrap()
                    .items
                    .as_ref()
                    .unwrap()
                    .controls
                    .len(),
                3
            );
        }

        #[test]
        fn continuous_events_bound_debounce_and_allow_publication() {
            let mut elapsed = Duration::ZERO;
            while let Some(wait) = debounce_wait(elapsed) {
                elapsed += wait.min(Duration::from_millis(10));
                assert!(elapsed <= MAX_WAIT);
            }
            assert_eq!(elapsed, MAX_WAIT);
            let (mut watch, rx) = fixture();
            let geometry = watch.geometry;
            let now = Instant::now();
            watch.refresh();
            rx.try_recv().unwrap();
            let started = watch.signal.state.lock().unwrap().pending_generation;
            watch.refresh(); // arrives while the provider is busy
            assert!(
                watch
                    .signal
                    .state
                    .lock()
                    .unwrap()
                    .publish(snapshot(), started, now)
            );
            assert!(slot(&mut watch, geometry, now).4);
            assert!(rx.try_recv().is_ok()); // follow-up still queued
        }

        #[test]
        fn transient_failure_recovers_but_repeated_requests_cannot_extend_expiry() {
            let (mut watch, _rx) = fixture();
            let geometry = watch.geometry;
            let now = Instant::now();
            assert!(publish(&watch, snapshot(), now));
            let initial = slot(&mut watch, geometry, now);
            assert!(initial.4);
            watch.signal.state.lock().unwrap().request(now);
            let retry = now + Duration::from_millis(350);
            assert_eq!(slot(&mut watch, geometry, retry), initial);
            assert!(!publish(&watch, snapshot(), retry));
            let later = now + VERIFY_LIMIT;
            assert_eq!(slot(&mut watch, geometry, later), initial);
            let mut s = watch.signal.state.lock().unwrap();
            s.request(later);
            s.request(later + VERIFY_LIMIT / 2);
            drop(s);
            assert!(!slot(&mut watch, geometry, later + VERIFY_LIMIT).4);
            assert!(!watch.current());
            assert!(publish(&watch, snapshot(), later + VERIFY_LIMIT));
            assert_eq!(slot(&mut watch, geometry, later + VERIFY_LIMIT), initial);
        }

        #[test]
        fn verified_crowding_revokes_frame_immediately() {
            let (mut watch, _rx) = fixture();
            let geometry = watch.geometry;
            let now = Instant::now();
            assert!(publish(&watch, snapshot(), now));
            assert!(slot(&mut watch, geometry, now).4);
            let mut crowded = snapshot();
            crowded.controls.push(geometry.0);
            assert!(publish(&watch, crowded, now));
            assert!(!watch.current());
            assert!(!slot(&mut watch, geometry, now).4);
        }

        #[test]
        fn host_geometry_and_dpi_revoke_before_remeasurement() {
            let (mut watch, rx) = fixture();
            let mut geometry = watch.geometry;
            let now = Instant::now();
            for dpi in [96, 144] {
                assert!(publish(&watch, snapshot(), now));
                assert!(slot(&mut watch, geometry, now).4);
                let published = watch.signal.state.lock().unwrap().published_generation;
                if dpi == 96 {
                    geometry.0.w += 100;
                }
                geometry.3 = dpi;
                assert!(!slot(&mut watch, geometry, now).4);
                assert!(!watch.current());
                assert_ne!(
                    watch.signal.state.lock().unwrap().published_generation,
                    published
                );
                assert!(rx.try_recv().is_ok());
            }
            let old = watch.signal.clone();
            drop(watch); // host replacement detaches the old watch
            assert_eq!(old.state.lock().unwrap().control, 0);
            let (mut replacement, _rx) = fixture();
            assert!(!slot(&mut replacement, geometry, now).4);
        }

        #[test]
        fn own_events_are_ignored_and_unknown_senders_refresh() {
            let (watch, rx) = fixture();
            let events = Events(watch.signal.clone());
            events.sender_changed(Some(std::process::id() as i32));
            assert!(rx.try_recv().is_err());
            events.sender_changed(None);
            assert!(rx.try_recv().is_ok());
        }
    }

    #[test]
    fn refresh_coalesces_and_shutdown_revokes_wakeups() {
        let (tx, rx) = sync_channel(1);
        let state = Arc::new(Mutex::new(State {
            control: 1,
            ..Default::default()
        }));
        let signal = Signal {
            state: state.clone(),
            tx,
        };
        // No snapshot is published, so this exercises only the channel.
        signal.refresh();
        signal.refresh();
        assert_eq!(state.lock().unwrap().pending_generation, 2);
        assert!(rx.try_recv().is_ok());
        assert!(rx.try_recv().is_err());
        drop(Watch {
            signal: signal.clone(),
            geometry: (Rect::default(), None, None, 96),
            frame_generation: None,
        });
        assert!(rx.try_recv().is_ok());
        signal.refresh();
        assert!(rx.try_recv().is_err());
        assert_eq!(state.lock().unwrap().control, 0);
    }
    impl Drop for Watch {
        fn drop(&mut self) {
            // Do not join on the HWND thread: a pending UIA call can be
            // waiting for this very message pump. Revoke the wakeup first.
            self.signal.retire();
        }
    }
}

#[derive(Default)]
struct Widget {
    occupancy: Option<occupancy::Watch>,
    ready: Arc<AtomicBool>,
    target: Option<[u16; 32]>,
    attempted_lift: bool,
    explorer: ExplorerLayout,
    width_sample: Option<(u64, i32)>,
    limit: Option<CompressionTier>,
    hwnd: HWND,
    host: HWND,
    overlay: bool,
    surface: Option<LayeredSurface>,
    cache: RenderCache,
    position: Option<Rect>,
    sticky: StickyWidth,
    floating: Floating,
    topmost: Option<bool>,
}
impl Widget {
    fn hide(&mut self) {
        self.ready.store(false, Ordering::Release);
        self.position = None;
        if !self.hwnd.is_null() && unsafe { IsWindowVisible(self.hwnd) } != 0 {
            unsafe {
                ShowWindow(self.hwnd, SW_HIDE);
            }
        }
        self.surface = None;
    }
    fn detach(&mut self) {
        self.occupancy = None;
        self.ready.store(false, Ordering::Release);
        unsafe {
            if !self.hwnd.is_null()
                && GetWindowThreadProcessId(self.hwnd, null_mut()) == GetCurrentThreadId()
            {
                DestroyWindow(self.hwnd);
            }
            self.hwnd = null_mut();
            self.host = null_mut();
            self.surface = None;
            self.position = None;
            self.topmost = None;
        }
    }
    fn attach(&mut self, float: bool) -> bool {
        unsafe {
            let host = if float {
                null_mut()
            } else {
                host_window(&mut self.target)
            };
            if self.host == host
                && !self.hwnd.is_null()
                && GetWindowThreadProcessId(self.hwnd, null_mut()) == GetCurrentThreadId()
            {
                if !self.overlay || window_band(host) != Some(6) {
                    self.attempted_lift = false;
                    return true;
                }
                if self.attempted_lift || window_band(self.hwnd) != Some(1) {
                    return true;
                }
                // Recreate the owned popup once per shell band transition.
                self.attempted_lift = true;
            }
            self.detach();
            self.host = host;
            self.overlay = false;
            if float {
                self.hwnd = create(POPUP | WS_EX_LAYERED, WS_POPUP, null_mut());
            } else if !host.is_null() {
                let tid = GetWindowThreadProcessId(host, null_mut());
                let ours = GetCurrentThreadId();
                self.hwnd = create(
                    WS_EX_LAYERED | WS_EX_NOPARENTNOTIFY,
                    WS_CHILD | WS_CLIPSIBLINGS,
                    host,
                );
                if !self.hwnd.is_null() {
                    if tid != 0 && tid != ours {
                        AttachThreadInput(ours, tid, 0);
                    }
                } else {
                    self.overlay = true;
                    self.hwnd = create(POPUP | WS_EX_LAYERED | WS_EX_TOPMOST, WS_POPUP, host);
                }
            }
            !self.hwnd.is_null()
        }
    }
    fn present(&mut self, r: Rect, changed: bool) {
        unsafe {
            let resize = self
                .surface
                .as_ref()
                .is_none_or(|d| (d.w, d.h) != (r.w, r.h));
            if resize {
                self.surface = LayeredSurface::new(r.w, r.h)
            }
            let Some(dib) = &mut self.surface else {
                self.hide();
                return;
            };
            if changed || resize || self.position.is_none() {
                dib.bytes_mut().copy_from_slice(&self.cache.pixels);
                let blend = BLENDFUNCTION {
                    BlendOp: AC_SRC_OVER as u8,
                    BlendFlags: 0,
                    SourceConstantAlpha: 255,
                    AlphaFormat: AC_SRC_ALPHA as u8,
                };
                if UpdateLayeredWindow(
                    self.hwnd,
                    null_mut(),
                    &POINT { x: r.x, y: r.y },
                    &SIZE { cx: r.w, cy: r.h },
                    dib.dc,
                    &POINT::default(),
                    0,
                    &blend,
                    ULW_ALPHA,
                ) == 0
                {
                    self.hide();
                    return;
                }
                if self.position.is_none()
                    && SetWindowPos(
                        self.hwnd,
                        HWND_TOP,
                        0,
                        0,
                        0,
                        0,
                        SWP_SHOWWINDOW | SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
                    ) == 0
                {
                    return;
                }
            } else if self.position != Some(r)
                && SetWindowPos(
                    self.hwnd,
                    null_mut(),
                    r.x,
                    r.y,
                    0,
                    0,
                    SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOSIZE,
                ) == 0
            {
                self.position = None;
                return;
            }
            self.position = Some(r);
        }
    }
    fn tick(&mut self, m: &Model, float: bool, now: Duration, web: bool, full: bool) {
        unsafe {
            if !self.attach(float) {
                return;
            }
            let cfg = m.config;
            let host = if float { self.hwnd } else { self.host };
            if (float || self.overlay) && (full || fullscreen(host)) {
                self.hide();
                return;
            }
            let dpi = GetDpiForWindow(host).max(96);
            let scale = dpi as f32 / 96.;
            let px = |v: i32| (v as f32 * scale).round() as i32;
            let template = preferred_width(cfg.style, cfg.compression_tier);
            if self.limit != Some(cfg.compression_tier) {
                self.sticky = StickyWidth::default();
                self.limit = Some(cfg.compression_tier);
            }
            let longest = match self.width_sample {
                _ if cfg.style == TaskbarStyle::ClassicCard
                    || matches!(
                        cfg.compression_tier,
                        CompressionTier::Minimal | CompressionTier::Mini | CompressionTier::Narrow
                    ) =>
                {
                    0
                }
                Some((rev, len)) if rev == m.revision => len,
                _ => {
                    let len = m
                        .snapshot
                        .pools
                        .iter()
                        .map(|p| value(p).chars().count().saturating_sub(4) as i32)
                        .max()
                        .unwrap_or(0);
                    self.width_sample = Some((m.revision, len));
                    len
                }
            };
            let desired = self.sticky.update(
                now,
                cfg.style,
                dpi,
                px(template),
                px(template + 24 * longest),
            );
            let r = if float {
                if self.topmost != Some(cfg.floating_topmost) {
                    if SetWindowPos(
                        self.hwnd,
                        if cfg.floating_topmost {
                            HWND_TOPMOST
                        } else {
                            HWND_NOTOPMOST
                        },
                        0,
                        0,
                        0,
                        0,
                        SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
                    ) == 0
                    {
                        self.position = None;
                        self.topmost = None;
                        return;
                    }
                    self.topmost = Some(cfg.floating_topmost);
                }
                self.floating
                    .place(desired, px(if template >= 464 { 44 } else { 42 }))
            } else {
                let bar = bounds(host);
                let screen = monitor(MonitorFromWindow(host, MONITOR_DEFAULTTONEAREST)).rcMonitor;
                let tucked = bar.y < screen.top
                    || bar.x < screen.left
                    || bar.x + bar.w > screen.right
                    || bar.y + bar.h > screen.bottom;
                transparent(self.hwnd, tucked);
                if tucked && self.overlay {
                    self.hide();
                    return;
                }
                self.explorer.refresh(web);
                if self.occupancy.is_none() {
                    self.occupancy = occupancy::Watch::new(host, dpi);
                }
                let Some(watch) = &mut self.occupancy else {
                    self.hide();
                    return;
                };
                let (mut x, mut y, w, h, visible) =
                    watch.slot(host, dpi, &self.explorer, desired, cfg);
                if !visible {
                    self.hide();
                    return;
                }
                if self.overlay {
                    x += bar.x;
                    y += bar.y
                }
                Rect::new(x, y, w, h)
            };
            let effective_width = if r.h > r.w {
                r.w * 3
                    + if cfg.style == TaskbarStyle::ClassicCard {
                        12
                    } else {
                        0
                    }
            } else {
                r.w
            };
            let tier = resolve(effective_width, scale, cfg.style, cfg.compression_tier);
            if tier == ResolvedTier::Hidden {
                self.hide();
                return;
            }
            let geo = Geometry {
                width: r.w,
                height: r.h,
                dpi,
                light: light(cfg),
                style: cfg.style,
                tier,
            };
            let outcome = self.cache.render_frame(&m.snapshot, m.revision, geo);
            if outcome == RenderOutcome::InvalidSize {
                self.hide();
                return;
            }
            // Only a published slot change can supersede this frame. If a
            // replacement fits, upload the next frame without hiding first.
            if let Some(watch) = &self.occupancy
                && !watch.current()
            {
                if watch.has_visible_slot() {
                    self.surface = None;
                } else {
                    self.hide();
                }
                return;
            }
            self.present(r, outcome == RenderOutcome::Changed);
            if self.overlay && self.position.is_some() {
                let above = GetWindow(host, GW_HWNDPREV);
                if above != self.hwnd
                    && !above.is_null()
                    && GetWindow(self.hwnd, GW_HWNDPREV) != above
                    && SetWindowPos(
                        self.hwnd,
                        above,
                        0,
                        0,
                        0,
                        0,
                        SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOOWNERZORDER,
                    ) == 0
                {
                    self.position = None;
                }
            }
            if float {
                self.floating.unlock(self.hwnd, cfg.floating_click_through)
            }
        }
    }
}
impl Drop for Widget {
    fn drop(&mut self) {
        self.detach()
    }
}

#[derive(Default)]
struct Hover {
    point: Option<POINT>,
    card: Option<Widget>,
    last: Option<(u64, bool, u32)>,
}
impl Hover {
    fn dismiss(&mut self, control: HWND) {
        unsafe {
            KillTimer(control, 3);
        }
        self.point = None;
        self.last = None;
        if let Some(card) = &mut self.card {
            card.hide()
        }
    }
    fn show(&mut self, control: HWND, model: &Model) {
        unsafe {
            KillTimer(control, 3);
            let Some(point) = self.point else { return };
            let mut anchor = tray::anchor(control, point);
            let center = POINT {
                x: (anchor.left + anchor.right) / 2,
                y: (anchor.top + anchor.bottom) / 2,
            };
            let root = GetAncestor(WindowFromPoint(center), GA_ROOT);
            let work = monitor(MonitorFromPoint(center, MONITOR_DEFAULTTONEAREST)).rcWork;
            let mut name = [0u16; 96];
            let len = GetClassNameW(root, name.as_mut_ptr(), 96);
            if String::from_utf16_lossy(&name[..len as usize]).contains("Overflow") {
                GetWindowRect(root, &mut anchor);
            }
            let dpi = GetDpiForWindow(root).max(96);
            let light = light(model.config);
            let card = self.card.get_or_insert_with(Widget::default);
            if card.hwnd.is_null() {
                card.hwnd = create(
                    POPUP | WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST,
                    WS_POPUP,
                    null_mut(),
                );
                if card.hwnd.is_null() {
                    return;
                }
            }
            let key = (model.revision, light, dpi);
            if self.last == Some(key) && card.position.is_some() {
                return;
            }
            let tip = tray::tooltip(&model.snapshot);
            let end = tip.iter().position(|&v| v == 0).unwrap_or(tip.len());
            let (w, h) = card.cache.hover(&tip[..end], dpi, light);
            let gap = (10 * dpi / 96) as i32;
            let x = (center.x - w / 2).min(work.right - w).max(work.left);
            let above = anchor.top - gap - h;
            let y = if above >= work.top {
                above
            } else {
                anchor.bottom + gap
            };
            let r = Rect::new(x, y.min(work.bottom - h).max(work.top), w, h);
            card.present(r, true);
            self.last = Some(key);
        }
    }
}

fn menu(control: HWND, model: &Model, events: &Events, mut point: POINT) {
    unsafe {
        use TaskbarCommand::*;
        let menu = CreatePopupMenu();
        if menu.is_null() {
            return;
        }
        let mut items = Vec::new();
        let mut add = |parent: HMENU, label: &str, event: TaskbarCommand| {
            let checked = match event {
                SwitchStyle(s) => model.config.style == s,
                SwitchEngine(e) => model.config.engine == e,
                SwitchTier(t) => model.config.compression_tier == t,
                SwitchPlacement(p) => model.config.placement == p,
                SwitchTrayStyle(t) => model.config.tray_style == t,
                ToggleFloating => model.config.floating_bar,
                _ => false,
            };
            items.push(event);
            let text: Vec<_> = label.encode_utf16().chain([0]).collect();
            AppendMenuW(
                parent,
                MF_STRING | if checked { MF_CHECKED } else { 0 },
                items.len(),
                text.as_ptr(),
            );
        };
        add(menu, "原版液态卡片", SwitchStyle(TaskbarStyle::ClassicCard));
        add(
            menu,
            "纯文字 Eco T3",
            SwitchStyle(TaskbarStyle::PureTextEco),
        );
        let mut submenu = |label: &str, entries: &[(&str, TaskbarCommand)]| {
            let child = CreatePopupMenu();
            if child.is_null() {
                return;
            }
            for &(name, event) in entries {
                add(child, name, event);
            }
            let text: Vec<_> = label.encode_utf16().chain([0]).collect();
            if AppendMenuW(menu, MF_POPUP, child as usize, text.as_ptr()) == 0 {
                DestroyMenu(child);
            }
        };
        submenu(
            "压缩档位",
            &[
                ("自动", SwitchTier(CompressionTier::Auto)),
                ("详细 3行", SwitchTier(CompressionTier::Wide)),
                ("紧凑 2行", SwitchTier(CompressionTier::Medium)),
                ("堆叠 3条", SwitchTier(CompressionTier::Narrow)),
                ("迷你", SwitchTier(CompressionTier::Mini)),
                ("仅图标", SwitchTier(CompressionTier::Minimal)),
            ],
        );
        submenu(
            "任务栏位置",
            &[
                ("右侧托盘旁", SwitchPlacement(TaskbarPlacement::Right)),
                ("开始左侧", SwitchPlacement(TaskbarPlacement::LeftStart)),
                ("最左侧", SwitchPlacement(TaskbarPlacement::LeftEdge)),
            ],
        );
        submenu(
            "托盘样式",
            &[
                ("图标", SwitchTrayStyle(TrayStyle::Icon)),
                ("数字%", SwitchTrayStyle(TrayStyle::Percent)),
                ("迷你条", SwitchTrayStyle(TrayStyle::MiniBars)),
                ("状态点", SwitchTrayStyle(TrayStyle::StatusDot)),
            ],
        );
        add(
            menu,
            "原生任务栏",
            SwitchEngine(TaskbarEngine::NativeLayered),
        );
        add(
            menu,
            "DeskBand 兼容",
            SwitchEngine(TaskbarEngine::LegacyDeskBand),
        );
        add(menu, "仅托盘", SwitchEngine(TaskbarEngine::TrayOnly));
        add(menu, "桌面浮条", ToggleFloating);
        AppendMenuW(menu, MF_SEPARATOR, 0, null());
        if model.snapshot.unread_total > 0 {
            add(menu, "标记预告已读", AckResetRadar);
        }
        add(menu, "刷新", ForceRefresh);
        add(menu, "设置", ShowSettings);
        add(menu, "退出", Quit);
        if point.x == -1 && point.y == -1 {
            GetCursorPos(&mut point);
        }
        let work = monitor(MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST)).rcWork;
        point.x = point.x.max(work.left).min(work.right - 1);
        point.y = point.y.max(work.top).min(work.bottom - 1);
        SetForegroundWindow(control);
        let choice = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
            point.x,
            point.y,
            0,
            control,
            null(),
        );
        DestroyMenu(menu);
        PostMessageW(control, WM_NULL, 0, 0);
        if let Some(event) = items.get((choice - 1) as usize) {
            let _ = events.try_send(*event);
        }
    }
}
pub(super) fn run(kind: Kind, shared: &Arc<Mailbox>, ready: Arc<AtomicBool>) {
    crate::observe::taskbar_thread();
    unsafe {
        if kind == Kind::Bar {
            windows_sys::Win32::UI::HiDpi::SetThreadDpiAwarenessContext(
                windows_sys::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
            );
        }
        let float = kind == Kind::Floating;
        let tray = kind == Kind::Tray;
        let class = WNDCLASSW {
            lpfnWndProc: Some(proc),
            hInstance: GetModuleHandleW(null()),
            lpszClassName: CLASS,
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            ..Default::default()
        };
        RegisterClassW(&class);
        let control = create(POPUP, WS_POPUP, null_mut());
        if control.is_null() {
            return;
        }
        CONTROL.set(control);
        let created = RegisterWindowMessageW(w!("TaskbarCreated"));
        CREATED.set(created);
        for m in [created, WM_SETTINGCHANGE, WM_DISPLAYCHANGE] {
            if m != 0 {
                ChangeWindowMessageFilterEx(control, m, MSGFLT_ALLOW, null_mut());
            }
        }
        WTSRegisterSessionNotification(control, NOTIFY_FOR_THIS_SESSION);
        let power = RegisterPowerSettingNotification(
            control,
            &windows_sys::core::GUID::from_u128(0x6fe69556_704a_47a0_8f24_c28d936fda47),
            DEVICE_NOTIFY_WINDOW_HANDLE,
        );
        let mut appbar = APPBARDATA {
            cbSize: size_of::<APPBARDATA>() as _,
            hWnd: control,
            uCallbackMessage: APPBAR,
            ..Default::default()
        };
        if !tray {
            SHAppBarMessage(ABM_NEW, &mut appbar);
        }
        let mut io = tray.then(|| tray::Tray::new(control, ready.clone()));
        let mut hover = Hover::default();
        let mut widget = (!tray).then(|| {
            let mut widget = Widget::default();
            widget.ready = ready.clone();
            widget
        });
        let start = Instant::now();
        let mut web = kind == Kind::Bar && web_experience();
        let mut pause = 0;
        let mut full = false;
        let mut unlock = false;
        let mut last_click = None;
        let mut model = {
            let mut state = shared.state.lock().unwrap();
            state.control = control as usize;
            state.post_change(|hwnd| post(hwnd, false));
            state.model.clone()
        };
        SetTimer(control, 1, if tray { 2000 } else { 500 }, None);
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            let m = msg.message;
            let w = msg.wParam;
            let l = msg.lParam;
            let mut click = false;
            let mut context = None;
            let mut update = false;
            match m {
                WM_APP_CLOSE => {
                    PostQuitMessage(0);
                    continue;
                }
                CHANGED | OCCUPANCY => update = true,
                RESTART => {
                    crate::observe::shell(crate::observe::ShellEvent::ExplorerRestart, Duration::ZERO, None);
                    hover.dismiss(control);
                    if let Some(io) = &mut io {
                        io.restart()
                    }
                    if let Some(widget) = &mut widget {
                        widget.detach();
                        SHAppBarMessage(ABM_NEW, &mut appbar);
                    }
                    full = false;
                    update = true;
                }
                REFIT => {
                    if let Some(watch) = widget.as_ref().and_then(|w| w.occupancy.as_ref()) {
                        watch.refresh();
                    }
                    if w == WM_DISPLAYCHANGE as usize && kind == Kind::Bar {
                        widget.as_mut().unwrap().detach()
                    }
                    if kind == Kind::Bar && w == WM_SETTINGCHANGE as usize {
                        widget.as_mut().unwrap().explorer = ExplorerLayout::default();
                        web = web_experience()
                    }
                    update = true
                }
                APPBAR if w == ABN_FULLSCREENAPP as usize => {
                    full = l != 0;
                    update = true
                }
                PAUSE => {
                    if l != 0 {
                        pause |= w
                    } else {
                        pause &= !w
                    }
                    if let Some(watch) = widget.as_ref().and_then(|w| w.occupancy.as_ref()) {
                        watch.suspend(pause != 0);
                    }
                    if pause != 0 {
                        hover.dismiss(control);
                        KillTimer(control, 1);
                        KillTimer(control, 2);
                        unlock = false;
                    } else {
                        SetTimer(control, 1, if tray { 2000 } else { 500 }, None);
                        update = true;
                    }
                }
                WM_TIMER if w == 2 => {
                    if pause == 0 && unlock {
                        let widget = widget.as_mut().unwrap();
                        widget.floating.unlock(widget.hwnd, true);
                    }
                }
                WM_TIMER if w == 1 => update = true,
                WM_TIMER if tray && w == 3 && pause == 0 => hover.show(control, &model),
                TRAY_EVENT if tray => {
                    let code = (l & 0xffff) as u32;
                    if code == NIN_POPUPOPEN && model.config.tray_hover_card && pause == 0 {
                        hover.point = Some(POINT {
                            x: w as i16 as i32,
                            y: (w >> 16) as i16 as i32,
                        });
                        SetTimer(control, 3, 400, None);
                    } else if matches!(
                        code,
                        NIN_POPUPCLOSE
                            | WM_LBUTTONDOWN
                            | WM_RBUTTONDOWN
                            | WM_CONTEXTMENU
                            | NIN_SELECT
                    ) {
                        hover.dismiss(control);
                    }
                    if matches!(code, WM_LBUTTONUP | NIN_SELECT) || code == NIN_SELECT + 1 {
                        click = true
                    }
                    if matches!(code, WM_CONTEXTMENU | WM_RBUTTONUP) {
                        let mut p = POINT {
                            x: w as i16 as i32,
                            y: (w >> 16) as i16 as i32,
                        };
                        if code == WM_RBUTTONUP {
                            GetCursorPos(&mut p);
                        }
                        context = Some(p);
                    }
                }
                WM_RBUTTONUP => {
                    let mut point = POINT::default();
                    GetCursorPos(&mut point);
                    context = Some(point)
                }
                WM_LBUTTONDOWN | WM_MOUSEMOVE | WM_LBUTTONUP | CAPTURE_LOST if float => {
                    let widget = widget.as_mut().unwrap();
                    click = widget.floating.mouse(widget.hwnd, m, &mut widget.position);
                }
                WM_LBUTTONUP => click = true,
                _ => {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            if shared.state.lock().unwrap().closed {
                break;
            }
            if click
                && last_click.is_none_or(|t: Instant| t.elapsed() >= Duration::from_millis(250))
            {
                last_click = Some(Instant::now());
                let _ = shared.events.try_send(ShellEvent::ToggleMainWindow);
            }
            if let Some(p) = context {
                menu(control, &model, &shared.events, p);
                // TrackPopupMenu runs a nested pump which can consume our wakeup.
                update = true;
            }
            if update {
                // All workers, including floating, poll on timer 1 even if a wakeup was lost.
                shared.state.lock().unwrap().drain_into(&mut model);
            }
            if update && pause == 0 {
                if let Some(io) = &mut io {
                    if !model.config.tray_hover_card {
                        hover.dismiss(control)
                    } else if hover.last.is_some() {
                        hover.show(control, &model)
                    }
                    io.submit(&model);
                }
                if let Some(widget) = &mut widget {
                    widget.tick(&model, float, start.elapsed(), web, full);
                    ready.store(
                        widget.position.is_some() && IsWindowVisible(widget.hwnd) != 0,
                        Ordering::Release,
                    );
                    let poll = float && model.config.floating_click_through;
                    if poll != unlock {
                        if poll {
                            SetTimer(control, 2, 100, None);
                        } else {
                            KillTimer(control, 2);
                        }
                        unlock = poll;
                    }
                }
            }
        }
        shared.state.lock().unwrap().control = 0;
        drop(hover);
        drop(widget);
        drop(io);
        if !tray {
            SHAppBarMessage(ABM_REMOVE, &mut appbar);
        }
        UnregisterPowerSettingNotification(power);
        WTSUnRegisterSessionNotification(control);
        CONTROL.set(null_mut());
        DestroyWindow(control);
    }
}
