use super::{
    layout::{value, worst},
    render::semantic,
    win32_bar::{LayeredSurface, TRAY_EVENT, light},
    *,
};
use std::{
    mem::size_of,
    ptr::{null, null_mut},
    thread,
};
use windows_sys::{
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        System::Threading::*,
        UI::{Shell::*, WindowsAndMessaging::*},
    },
    core::GUID,
};

fn identity(path: &str) -> u128 {
    let clean = path
        .trim_start_matches(r"\\?\")
        .replace('/', "\\")
        .to_lowercase();
    let mut hash = 0x6c62272e07bb014262b821756295c58du128;
    for b in b"quota-node-gpui\0".iter().chain(clean.as_bytes()) {
        hash = (hash ^ (*b as u128)).wrapping_mul(0x1000000000000000000013b);
    }
    (hash & !(0xf << 76 | 3 << 62)) | 8 << 76 | 2 << 62
}
pub(super) fn tooltip(s: &TaskbarSnapshot) -> [u16; 128] {
    let mut lines = vec![];
    for p in &s.pools {
        let label: String = p
            .label
            .chars()
            .filter(|c| !c.is_control())
            .take(9)
            .collect();
        lines.push(format!("{label} {}", value(p)));
    }
    if !s.online {
        lines.push("离线".into())
    }
    if s.unread_total > 0 {
        lines.push(
            s.top_notice_summary
                .as_deref()
                .unwrap_or("⚡ 重置预告")
                .to_owned(),
        )
    }
    let mut tip = [0; 128];
    let mut n = 0;
    for c in lines.join("\n").chars().filter(|&c| c != '\0') {
        if n + c.len_utf16() > 127 {
            break;
        }
        n += c.encode_utf16(&mut tip[n..]).len();
    }
    tip
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct VisualKey {
    style: TrayStyle,
    light: bool,
    size: i32,
    online: bool,
    unread: bool,
    values: [Option<u8>; 3],
}
impl VisualKey {
    fn new(s: &TaskbarSnapshot, style: TrayStyle, light: bool, size: i32) -> Self {
        let mut values = s
            .pools
            .each_ref()
            .map(|p| p.rem_pct.map(|v| v.round().clamp(0., 100.) as u8));
        if style != TrayStyle::MiniBars {
            let v = values[worst(s)];
            values = [
                match style {
                    TrayStyle::Icon => None,
                    TrayStyle::StatusDot => v.map(|v| match v {
                        0..=15 => 15,
                        16..=40 => 40,
                        41..=70 => 70,
                        _ => 100,
                    }),
                    _ => v,
                },
                None,
                None,
            ];
        }
        Self {
            style,
            light,
            size,
            online: s.online,
            unread: s.unread_total != 0,
            values,
        }
    }
    fn paint(self, bytes: &mut [u8]) {
        let n = self.size;
        let ink = if self.light { 0x182335 } else { 0xf5f8ff };
        let color = |v| {
            if self.online {
                semantic(v, self.light)
            } else {
                0x888888
            }
        };
        let v = self.values[0];
        let digits = v.map(|v| v.to_string()).unwrap_or_else(|| "-".into());
        let rows = [
            0x7b6f, 0x2492, 0x73e7, 0x73cf, 0x5bc9, 0x79cf, 0x79ef, 0x7249, 0x7bef, 0x7bcf, 0x01c0,
        ];
        bytes.fill(0);
        for y in 0..n {
            for x in 0..n {
                let u = x * 16 / n;
                let t = y * 16 / n;
                let d = (2 * x + 1 - n).pow(2) + (2 * y + 1 - n).pow(2);
                let mut pixel = None;
                match self.style {
                    TrayStyle::Icon => {
                        if (d >= n * n / 4 && d <= n * n * 4 / 5)
                            || (u >= 9 && u <= 14 && (u - t).abs() <= 1)
                        {
                            pixel = Some(if self.online { ink } else { 0x888888 })
                        }
                    }
                    TrayStyle::StatusDot => {
                        if d <= n * n * 3 / 5 {
                            pixel = Some(color(v))
                        }
                    }
                    TrayStyle::MiniBars => {
                        let i = (u / 5).min(2) as usize;
                        let p = self.values[i];
                        if (1..=3).contains(&(u % 5))
                            && t < 15
                            && t >= 14 - i32::from(p.unwrap_or(0)) * 13 / 100
                        {
                            pixel = Some(color(p))
                        }
                    }
                    TrayStyle::Percent => {
                        let step = if digits.len() > 2 { 1 } else { 2 };
                        let col = u - (16 - (digits.len() as i32 * 4 - 1) * step) / 2;
                        if col >= 0 && (1..11).contains(&t) && col / step % 4 < 3 {
                            if let Some(&b) = digits.as_bytes().get((col / step / 4) as usize) {
                                let bits = rows[if b == b'-' { 10 } else { (b - b'0') as usize }];
                                if bits & (1 << (14 - ((t - 1) / 2 * 3 + col / step % 4))) != 0 {
                                    pixel = Some(ink)
                                }
                            }
                        }
                        if t >= 13 && x * 100 < n * i32::from(v.unwrap_or(0)) {
                            pixel = Some(color(v))
                        }
                    }
                }
                if self.unread && (u - 13).pow(2) + (t - 2).pow(2) <= 6 {
                    pixel = Some(0xffab21)
                }
                if let Some(c) = pixel {
                    let i = ((y * n + x) * 4) as usize;
                    bytes[i..i + 4].copy_from_slice(&(0xff000000u32 | c).to_le_bytes())
                }
            }
        }
    }
    fn icon(self, dib: &mut LayeredSurface) -> HICON {
        unsafe {
            let n = self.size;
            self.paint(dib.bytes_mut());
            let mask = CreateBitmap(n, n, 1, 1, null());
            if mask.is_null() {
                return null_mut();
            }
            let icon = dib
                .with_unselected_bitmap(|bitmap| {
                    CreateIconIndirect(&ICONINFO {
                        fIcon: 1,
                        hbmMask: mask,
                        hbmColor: bitmap,
                        ..Default::default()
                    })
                })
                .unwrap_or(null_mut());
            DeleteObject(mask);
            icon
        }
    }
}
#[derive(Default)]
struct Queue {
    latest: Option<(Model, bool)>,
    restart: bool,
    closed: bool,
}
type Slot = Arc<(Mutex<Queue>, Condvar)>;
pub(super) struct Tray {
    slot: Slot,
    ready: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}
impl Tray {
    pub fn new(control: HWND, ready: Arc<AtomicBool>) -> Self {
        let slot = Slot::default();
        let queue = slot.clone();
        let registration = Registration(ready.clone());
        let hwnd = control as usize;
        let worker = thread::Builder::new()
            .name("quota-tray".into())
            .spawn(move || serve(queue, hwnd as HWND, registration))
            .ok();
        Self {
            slot,
            ready,
            worker,
        }
    }
    pub fn restart(&self) {
        let mut queue = self.slot.0.lock().unwrap();
        queue.restart = true;
        self.ready.store(false, Ordering::Release);
    }
    pub fn submit(&self, model: &Model) {
        let light = light(model.config);
        self.slot.0.lock().unwrap().latest = Some((model.clone(), light));
        self.slot.1.notify_one();
    }
}
impl Drop for Tray {
    fn drop(&mut self) {
        self.slot.0.lock().unwrap().closed = true;
        self.ready.store(false, Ordering::Release);
        self.slot.1.notify_one();
        // Only the disposable callback thread joins. GPUI observes the shared deadline.
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
fn path_id() -> GUID {
    static GUID_ITEM: std::sync::OnceLock<GUID> = std::sync::OnceLock::new();
    *GUID_ITEM.get_or_init(|| {
        let path = std::env::current_exe().unwrap_or_else(|_| "quota-gpui.exe".into());
        let path = path.canonicalize().unwrap_or(path);
        GUID::from_u128(identity(&path.to_string_lossy()))
    })
}
pub(super) fn anchor(hwnd: HWND, point: POINT) -> RECT {
    unsafe {
        let id = NOTIFYICONIDENTIFIER {
            cbSize: size_of::<NOTIFYICONIDENTIFIER>() as _,
            hWnd: hwnd,
            uID: 1,
            guidItem: path_id(),
        };
        let mut r = RECT::default();
        if Shell_NotifyIconGetRect(&id, &mut r) < 0 {
            r = RECT {
                left: point.x,
                top: point.y,
                right: point.x + 1,
                bottom: point.y + 1,
            };
        }
        r
    }
}
struct Registration(Arc<AtomicBool>);
impl Registration {
    fn record_result(&self, slot: &Slot, added: bool, ok: bool) {
        if added && ok {
            return;
        }
        // Explorer may have restarted while the shell call was in flight.
        let queue = slot.0.lock().unwrap();
        self.0.store(ok && !queue.restart && !queue.closed, Ordering::Release);
    }
}
impl Drop for Registration {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}
fn serve(slot: Slot, hwnd: HWND, registration: Registration) {
    crate::observe::taskbar_thread();
    unsafe {
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
        let mut data = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as _,
            hWnd: hwnd,
            uID: 1,
            guidItem: path_id(),
            uCallbackMessage: TRAY_EVENT,
            ..Default::default()
        };
        let mut scratch: Option<LayeredSurface> = None;
        let mut key = None;
        let mut custom = false;
        let mut last_input = None;
        let mut added = false;
        loop {
            let (model, light, restart) = {
                let mut q = slot
                    .1
                    .wait_while(slot.0.lock().unwrap(), |q| !q.closed && q.latest.is_none())
                    .unwrap();
                if q.closed {
                    break;
                }
                let (m, l) = q.latest.take().unwrap();
                (m, l, std::mem::take(&mut q.restart))
            };
            if restart {
                added = false
            }
            let size = GetSystemMetrics(SM_CXSMICON).max(16);
            let input = (model.revision, light, size);
            if added && last_input == Some(input) {
                continue;
            }
            let next = VisualKey::new(&model.snapshot, model.config.tray_style, light, size);
            let tip = tooltip(&model.snapshot);
            if added
                && custom == model.config.tray_hover_card
                && key == Some(next)
                && tip == data.szTip
            {
                last_input = Some(input);
                continue;
            }
            let previous = data.hIcon;
            if key != Some(next) {
                if scratch.as_ref().is_none_or(|s| s.w != size) {
                    scratch = LayeredSurface::new(size, size)
                }
                let Some(dib) = &mut scratch else { continue };
                let icon = next.icon(dib);
                if icon.is_null() {
                    continue;
                }
                data.hIcon = icon;
            }
            data.szTip = tip;
            custom = model.config.tray_hover_card;
            data.uFlags =
                NIF_ICON | NIF_MESSAGE | NIF_TIP | NIF_GUID | if custom { 0 } else { NIF_SHOWTIP };
            let ok = Shell_NotifyIconW(if added { NIM_MODIFY } else { NIM_ADD }, &data) != 0;
            if previous != data.hIcon && !previous.is_null() {
                DestroyIcon(previous);
            }
            key = Some(next);
            if !ok {
                crate::observe::shell(
                    crate::observe::ShellEvent::TrayFailure,
                    std::time::Duration::ZERO,
                    None,
                );
            }
            registration.record_result(&slot, added, ok);
            if ok && !added {
                data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
                Shell_NotifyIconW(NIM_SETVERSION, &data);
            }
            added = ok;
            last_input = Some(input);
        }
        drop(registration);
        if added {
            Shell_NotifyIconW(NIM_DELETE, &data);
        }
        if !data.hIcon.is_null() {
            DestroyIcon(data.hIcon);
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn tray_readiness_tracks_registration_without_shell_calls() {
        let ready = Arc::new(AtomicBool::new(false));
        let registration = Registration(ready.clone());
        let tray = Tray {
            slot: Slot::default(),
            ready: ready.clone(),
            worker: None,
        };
        registration.record_result(&tray.slot, false, false);
        assert!(!ready.load(Ordering::Acquire));
        registration.record_result(&tray.slot, false, true);
        assert!(ready.load(Ordering::Acquire));
        registration.record_result(&tray.slot, true, false); // NIM_MODIFY failed
        assert!(!ready.load(Ordering::Acquire));
        registration.record_result(&tray.slot, false, true);
        assert!(ready.load(Ordering::Acquire));
        tray.restart();
        assert!(!ready.load(Ordering::Acquire));
        registration.record_result(&tray.slot, false, true);
        assert!(!ready.load(Ordering::Acquire));
        tray.slot.0.lock().unwrap().restart = false;
        registration.record_result(&tray.slot, false, true);
        assert!(ready.load(Ordering::Acquire));
        drop(registration);
        assert!(!ready.load(Ordering::Acquire));
    }

    #[test]
    fn distinct_rasters_without_shell_handles() {
        let mut s = TaskbarSnapshot {
            online: true,
            ..Default::default()
        };
        for (i, p) in s.pools.iter_mut().enumerate() {
            p.rem_pct = Some([100., 75., 30.][i]);
        }
        for size in [16, 20, 24, 32] {
            let mut rasters = std::collections::HashSet::new();
            for style in [
                TrayStyle::Icon,
                TrayStyle::Percent,
                TrayStyle::MiniBars,
                TrayStyle::StatusDot,
            ] {
                let key = VisualKey::new(&s, style, true, size);
                let mut pixels = vec![0; (size * size * 4) as usize];
                key.paint(&mut pixels);
                assert!(pixels.chunks_exact(4).any(|p| p[3] == 255));
                assert!(rasters.insert(pixels));
            }
        }
    }
    #[test]
    fn guid() {
        let a = identity(r"\\?\C:\Test\Quota.exe");
        assert_eq!(a, identity("c:/test/quota.exe"));
        assert_ne!(a, identity("c:/dev/quota.exe"));
        assert_eq!((a >> 76) & 15, 8);
        assert_eq!((a >> 62) & 3, 2);
    }
    #[test]
    fn visual_skip() {
        let mut s = TaskbarSnapshot::default();
        s.pools[0].rem_pct = Some(99.1);
        let key = |s: &TaskbarSnapshot| VisualKey::new(s, TrayStyle::Percent, false, 16);
        let prior = key(&s);
        s.pools[0].rem_pct = Some(99.4);
        assert_eq!(prior, key(&s));
        s.unread_total = 1;
        assert_ne!(prior, key(&s));
    }
    #[test]
    fn rich_tip() {
        let mut s = TaskbarSnapshot::default();
        for (p, l) in s.pools.iter_mut().zip(["龙", "哈", "大"]) {
            p.label = l.into();
            p.rem_pct = Some(70.);
        }
        s.pools[1].credits_mode = true;
        s.pools[1].credits = Some(42.);
        s.unread_total = 1;
        s.top_notice_summary = Some(format!("预告{}", "🎁".repeat(100)));
        let tip = tooltip(&s);
        let n = tip.iter().position(|&v| v == 0).unwrap();
        let text = String::from_utf16(&tip[..n]).unwrap();
        assert!(
            n <= 127
                && text.contains("龙 70%")
                && text.contains("哈 42cr")
                && text.contains("大 70%")
                && text.contains("预告")
        );
    }
}
