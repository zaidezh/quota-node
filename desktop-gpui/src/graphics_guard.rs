use std::{
    fs::{self, OpenOptions},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};
const MARKER: &str = concat!("graphics-start-", env!("CARGO_PKG_VERSION"), ".pending");
pub struct GraphicsGuard {
    marker: PathBuf,
    owned: AtomicBool,
    software: std::cell::Cell<Option<bool>>,
    pub fallback_active: bool,
}
impl GraphicsGuard {
    pub fn begin(dir: impl AsRef<Path>, hw_accel_enabled: bool) -> Self {
        let marker = dir.as_ref().join(MARKER);
        let mut guard = Self {
            marker,
            owned: AtomicBool::new(false),
            software: std::cell::Cell::new(None),
            fallback_active: false,
        };
        if hw_accel_enabled {
            let _ = fs::create_dir_all(dir);
            match fs::symlink_metadata(&guard.marker) {
                Ok(meta) if meta.is_file() && meta.len() == 0 => {
                    guard.fallback_active = fs::remove_file(&guard.marker).is_ok();
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    guard.owned = AtomicBool::new(
                        OpenOptions::new()
                            .create_new(true)
                            .write(true)
                            .open(&guard.marker)
                            .is_ok(),
                    );
                }
                _ => {}
            }
        }
        guard
    }
    pub fn disarm(&self) {
        if self.owned.swap(false, Ordering::Relaxed)
            && fs::symlink_metadata(&self.marker).is_ok_and(|m| m.is_file() && m.len() == 0)
        {
            let _ = fs::remove_file(&self.marker);
        }
    }
    pub fn report_adapter(&self, software: bool) {
        self.software.set(Some(software));
    }
    pub fn status_label(&self) -> &'static str {
        if self.fallback_active && self.software.get() == Some(false) {
            "WARP 不可用"
        } else if self.fallback_active {
            "已安全降级 (WARP)"
        } else if self.software.get() == Some(true) {
            "软件渲染 (WARP)"
        } else {
            "硬件加速正常"
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn dir(id: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "quota-graphics-{id}-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        ))
    }
    #[test]
    fn clean() {
        let d = dir("clean");
        let g = GraphicsGuard::begin(&d, true);
        assert!(!g.fallback_active);
        assert_eq!(fs::metadata(&g.marker).unwrap().len(), 0);
        g.disarm();
        assert!(!g.marker.exists());
        fs::remove_dir(d).unwrap();
    }
    #[test]
    fn hidden_quit_vs_crash() {
        let d = dir("hidden");
        let guard = GraphicsGuard::begin(&d, true);
        guard.disarm();
        assert!(!guard.marker.exists());
        let next = GraphicsGuard::begin(&d, true);
        assert!(!next.fallback_active);
        drop(next);
        assert!(GraphicsGuard::begin(&d, true).fallback_active);
        fs::remove_dir(d).unwrap();
    }
    #[test]
    fn leftover() {
        let d = dir("pending");
        let first = GraphicsGuard::begin(&d, true);
        assert!(!GraphicsGuard::begin(&d, false).fallback_active);
        let next = GraphicsGuard::begin(&d, true);
        assert!(next.fallback_active);
        assert!(!first.marker.exists());
        let clean = GraphicsGuard::begin(&d, true);
        assert!(!clean.fallback_active);
        next.disarm();
        assert!(clean.marker.exists());
        clean.disarm();
        fs::remove_dir(d).unwrap();
    }
    #[test]
    fn nonzero() {
        let d = dir("other");
        fs::create_dir(&d).unwrap();
        let p = d.join(MARKER);
        fs::write(&p, "keep").unwrap();
        let g = GraphicsGuard::begin(&d, true);
        assert!(!g.fallback_active);
        g.disarm();
        assert_eq!(fs::read(&p).unwrap(), b"keep");
        fs::remove_file(p).unwrap();
        fs::remove_dir(d).unwrap();
    }
}
