use std::{
    ffi::{OsStr, OsString},
    io,
};

use crate::settings_store::{AppSettings, SettingsStore, StartupShortcuts};

trait RunKeyBackend {
    fn is_enabled(&self) -> bool;
    fn set(&mut self, command: Option<&OsStr>) -> io::Result<()>;
}
fn command(exe: &OsStr, hidden: bool) -> OsString {
    let mut value = OsString::from("\"");
    value.push(exe);
    value.push(if hidden { "\" --hidden" } else { "\"" });
    value
}
fn configure(
    backend: &mut impl RunKeyBackend,
    exe: &OsStr,
    enabled: bool,
    hidden: bool,
) -> io::Result<()> {
    backend.set(enabled.then(|| command(exe, hidden)).as_deref())
}

fn reconcile(
    backend: &impl RunKeyBackend,
    store: &SettingsStore,
    mut prefs: AppSettings,
) -> AppSettings {
    let enabled = backend.is_enabled();
    if prefs.startup_shortcuts.autostart != enabled {
        prefs.startup_shortcuts.autostart = enabled;
        // Keep the UI accurate even when the settings file is read-only.
        return store
            .update(|s| s.startup_shortcuts.autostart = enabled)
            .unwrap_or(prefs);
    }
    prefs
}

pub fn needs_apply(id: &str, old: &StartupShortcuts, new: &StartupShortcuts) -> bool {
    id == "autostart"
        || old.autostart != new.autostart
        || (new.autostart && old.start_hidden != new.start_hidden)
}

#[cfg(not(test))]
pub fn reconcile_startup(store: &SettingsStore, prefs: AppSettings) -> AppSettings {
    reconcile(&WindowsRunKey, store, prefs)
}

#[cfg(not(test))]
struct WindowsRunKey;
#[cfg(not(test))]
impl WindowsRunKey {
    const PATH: *const u16 =
        windows_sys::core::w!(r"Software\Microsoft\Windows\CurrentVersion\Run");
    const NAME: *const u16 = windows_sys::core::w!("QuotaNodeGPUI");
}
#[cfg(not(test))]
impl RunKeyBackend for WindowsRunKey {
    fn is_enabled(&self) -> bool {
        use std::ptr::null_mut;
        use windows_sys::Win32::System::Registry::*;
        unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                Self::PATH,
                Self::NAME,
                RRF_RT_ANY,
                null_mut(),
                null_mut(),
                null_mut(),
            ) == 0
        }
    }

    fn set(&mut self, command: Option<&OsStr>) -> io::Result<()> {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::{Foundation::ERROR_FILE_NOT_FOUND, System::Registry::*};
        let path = Self::PATH;
        let name = Self::NAME;
        // RegSetKeyValueW includes the terminating NUL in the byte count.
        let status = if let Some(cmd) = command {
            let data: Vec<u16> = cmd.encode_wide().chain([0]).collect();
            unsafe {
                RegSetKeyValueW(
                    HKEY_CURRENT_USER,
                    path,
                    name,
                    REG_SZ,
                    data.as_ptr().cast(),
                    (data.len() * 2) as u32,
                )
            }
        } else {
            unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, path, name) }
        };
        if status == 0 || (command.is_none() && status == ERROR_FILE_NOT_FOUND) {
            Ok(())
        } else {
            Err(io::Error::from_raw_os_error(status as i32))
        }
    }
}
#[cfg(not(test))]
pub fn apply(enabled: bool, hidden: bool) -> Result<(), String> {
    std::env::current_exe()
        .and_then(|path| configure(&mut WindowsRunKey, path.as_os_str(), enabled, hidden))
        .map_err(|e| format!("自启动设置失败 · {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[derive(Default)]
    struct Mock(Option<OsString>);
    impl RunKeyBackend for Mock {
        fn is_enabled(&self) -> bool {
            self.0.is_some()
        }
        fn set(&mut self, cmd: Option<&OsStr>) -> io::Result<()> {
            self.0 = cmd.map(OsStr::to_owned);
            Ok(())
        }
    }
    #[test]
    fn installer_and_explicit_off() {
        let path = std::env::temp_dir().join(format!(
            "quota-run-{}-{}.json",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        ));
        let store = SettingsStore::load_from(path.clone());
        let exe = OsStr::new("quota.exe");
        let mut key = Mock(Some(command(exe, true)));
        let cached = store.current();
        assert!(!cached.startup_shortcuts.autostart);
        assert!(
            reconcile(&key, &store, cached.clone())
                .startup_shortcuts
                .autostart
        );
        assert!(store.current().startup_shortcuts.autostart);
        let off = &cached.startup_shortcuts;
        if needs_apply("autostart", off, off) {
            configure(&mut key, exe, off.autostart, off.start_hidden).unwrap();
        }
        assert!(!key.is_enabled());
        drop(store);
        assert!(
            SettingsStore::load_from(path.clone())
                .current()
                .startup_shortcuts
                .autostart
        );
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn quoted_commands() {
        let exe = OsStr::new(r"C:\Quota Node\应用.exe");
        assert_eq!(command(exe, false), r#""C:\Quota Node\应用.exe""#);
        assert_eq!(command(exe, true), r#""C:\Quota Node\应用.exe" --hidden"#);
    }
    #[test]
    fn mock_run_key_round_trip() {
        let mut key = Mock::default();
        let exe = OsStr::new("quota.exe");
        configure(&mut key, exe, true, true).unwrap();
        assert_eq!(key.0, Some(command(exe, true)));
        configure(&mut key, exe, false, false).unwrap();
        assert_eq!(key.0, None);
    }
}
