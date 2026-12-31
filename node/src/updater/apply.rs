use super::*;
use std::{
    fs::File,
    io::{BufRead, BufReader, Write},
    process::{Child, Command, Stdio},
    time::Instant,
};

const NODE: &str = if cfg!(windows) {
    "quota-node.exe"
} else {
    "quota-node"
};
const GUI: &str = if cfg!(windows) {
    "quota-gpui.exe"
} else {
    "quota-gpui"
};

pub(super) fn lock(root: &Path) -> Result<File> {
    let f = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(root.join("update.lock"))?;
    f.try_lock().map_err(|_| "update_locked")?;
    Ok(f)
}
fn detached(exe: &Path) -> Command {
    let mut c = Command::new(exe);
    c.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::{CREATE_NO_WINDOW, DETACHED_PROCESS};
        c.creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        c.process_group(0);
    }
    c
}
#[cfg(windows)]
pub(crate) fn powershell(script: &str, exe: &Path) -> Result<String> {
    let shell = PathBuf::from(std::env::var_os("SystemRoot").ok_or("missing SystemRoot")?)
        .join("System32/WindowsPowerShell/v1.0/powershell.exe");
    let output = detached(&shell)
        .env("QUOTA_EXE", exe)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            &format!("$ErrorActionPreference='Stop'; {script}"),
        ])
        .stdout(Stdio::piped())
        .output()?;
    if !output.status.success() {
        return Err("Windows operation failed".into());
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().into())
}
#[derive(Serialize, Deserialize)]
struct Plan {
    root: PathBuf,
    install: PathBuf,
    version: String,
    signature: Vec<u8>,
    endpoint: String,
    args: Vec<String>,
    pid: u32,
    visible: bool,
}
impl Plan {
    fn stage(&self) -> PathBuf {
        self.root.join("staging").join(&self.version)
    }
    fn verify(&self) -> Result<ReleaseManifest> {
        version(&self.version)?;
        let dir = self.stage();
        if fs::read(dir.join(SIG))? != self.signature {
            return Err("staged_signature_changed".into());
        }
        let m = verify_with_keys(
            &fs::read(dir.join(MANIFEST))?,
            &self.signature,
            &decode_keys(OFFICIAL_RELEASE_PUBKEYS_B64)?,
        )?;
        if m.version != self.version
            || eligibility(
                &m,
                CURRENT,
                &UpdaterConfig {
                    channel: UpdateChannel::Beta,
                    ..Default::default()
                },
            )? != "available"
        {
            return Err("staged_version_mismatch".into());
        }
        let a = m.assets.get(&target()).ok_or("unsupported_target")?;
        archive::verify_files(&dir.join("files"), a)?;
        Ok(m)
    }
    fn record(&self, status: &str, error: Option<String>) -> Result<()> {
        let result = ApplyResultRecord {
            status: status.into(),
            version: if status == "succeeded" {
                self.version.clone()
            } else {
                CURRENT.into()
            },
            error,
        };
        let tmp = self
            .root
            .join(format!("last-apply-{}.tmp", rand::random::<u64>()));
        let mut file = File::create_new(&tmp)?;
        file.write_all(&serde_json::to_vec(&result)?)?;
        file.sync_all()?;
        drop(file);
        fs::rename(tmp, self.root.join("last-apply.json"))?;
        Ok(())
    }
    fn start_node(&self) -> Result<Option<Child>> {
        let path = self.install.join(NODE);
        #[cfg(windows)]
        {
            const START_TASK: &str = r#"
$t = Get-ScheduledTask -TaskPath '\' -TaskName LOS-QuotaNode -ErrorAction SilentlyContinue
if ($t -and $t.State -ne 'Disabled' -and $t.Actions.Count -eq 1 -and
    $t.Actions[0].Execute -eq $env:QUOTA_EXE) {
    Start-ScheduledTask -InputObject $t
    'started'
}"#;
            if powershell(START_TASK, &path).is_ok_and(|v| v == "started") {
                return Ok(None);
            }
        }
        Ok(Some(detached(&path).args(&self.args).spawn()?))
    }
    fn gui(&self) -> Result<()> {
        let path = self.install.join(GUI);
        if path.exists() {
            let mut command = detached(&path);
            if !self.visible {
                command.arg("--hidden");
            }
            command.spawn()?;
        }
        Ok(())
    }
    async fn health(&self) -> bool {
        let request = crate::local_cli::Request {
            method: "GET",
            path: "/api/node/update/status",
            endpoint: Some(self.endpoint.clone()),
            ..Default::default()
        };
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let ready = match crate::local_cli::send(&request).await {
                    Ok(v) => v["current_version"] == self.version && v["target"] == target(),
                    Err(_) => false,
                };
                if ready {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        })
        .await
        .is_ok()
    }
}
pub(super) fn launch(service: &Service, dir: PathBuf, c: &Candidate, visible: bool) -> Result<()> {
    let exe = std::env::current_exe()?;
    if exe.file_name() != Some(NODE.as_ref()) {
        return Err("unexpected_executable_name".into());
    }
    let plan = Plan {
        root: service.root.clone(),
        install: exe.parent().ok_or("no_install_dir")?.into(),
        version: c.manifest.version.clone(),
        signature: c.sig.clone(),
        endpoint: service.endpoint.clone(),
        args: std::env::args().skip(1).collect(),
        pid: std::process::id(),
        visible,
    };
    let _lock = lock(&service.root)?;
    plan.verify()?;
    if fs::read(dir.join(MANIFEST))? != c.raw {
        return Err("staged_manifest_changed".into());
    }
    let helper = service.root.join(if cfg!(windows) {
        "apply-helper.exe"
    } else {
        "apply-helper"
    });
    let tmp = service
        .root
        .join(format!("helper-{}", rand::random::<u64>()));
    fs::copy(&exe, &tmp)?;
    fs::rename(tmp, &helper)?;
    let mut child = detached(&helper)
        .args(["update", "--run-apply-helper"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    drop(_lock);
    serde_json::to_writer(child.stdin.take().ok_or("helper_stdin")?, &plan)?;
    let mut response = String::new();
    BufReader::new(child.stdout.take().ok_or("helper_stdout")?).read_line(&mut response)?;
    if response.trim() != "ready" {
        return Err("helper_preflight_failed".into());
    }
    std::thread::sleep(Duration::from_millis(300));
    service.shutdown.notify_one();
    Ok(())
}

// Keep the recovery list in mutation order. Never consume a pre-existing backup.
struct Swap {
    pairs: Vec<(PathBuf, PathBuf, PathBuf)>,
    expected: Vec<ReleaseFileDigest>,
    changed: usize,
}
impl Swap {
    fn prepare(plan: &Plan, a: &ReleaseAsset) -> Result<Self> {
        let mut tx = Self {
            pairs: vec![],
            expected: vec![],
            changed: 0,
        };
        for name in [NODE, GUI] {
            let live = plan.install.join(name);
            if name == GUI && !live.try_exists()? {
                continue;
            }
            if !fs::symlink_metadata(&live)?.is_file() {
                return Err("invalid_live_file".into());
            }
            let expected = a.files.get(name).ok_or("missing_binary")?;
            let old = plan.install.join(format!("{name}.old"));
            if old.try_exists()? {
                return Err("pending_backup".into());
            }
            let new = plan
                .install
                .join(format!("{name}.{}.new", rand::random::<u64>()));
            let mut file = File::create_new(&new)?;
            tx.pairs.push((live, old, new.clone()));
            let input = File::open(plan.stage().join("files").join(name))?;
            std::io::copy(
                &mut std::io::Read::take(input, expected.size + 1),
                &mut file,
            )?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                file.set_permissions(fs::Permissions::from_mode(0o755))?;
            }
            file.sync_all()?;
            drop(file);
            tx.expected.push(ReleaseFileDigest {
                size: expected.size,
                sha256: expected.sha256.clone(),
            });
            if archive::digest(&new)? != *expected {
                return Err("replacement_digest_mismatch".into());
            }
        }
        Ok(tx)
    }
    fn replace(&mut self) -> Result<()> {
        for ((live, old, new), expected) in self.pairs.iter().zip(&self.expected) {
            if archive::digest(new)? != *expected {
                return Err("replacement_digest_mismatch".into());
            }
            #[cfg(windows)]
            fs::rename(live, old)?;
            #[cfg(unix)]
            {
                fs::hard_link(live, old)?;
                if let Err(e) = fs::rename(new, live) {
                    fs::remove_file(old)?;
                    return Err(e.into());
                }
            }
            self.changed += 1;
            #[cfg(windows)]
            fs::rename(new, live)?;
        }
        Ok(())
    }
    fn rollback(&mut self) -> Result<()> {
        let mut failed = false;
        for (live, old, _) in self.pairs[..self.changed].iter().rev() {
            failed |= fs::rename(old, live).is_err();
        }
        if failed {
            return Err("backup_restore_failed".into());
        }
        self.changed = 0;
        Ok(())
    }
    fn commit(&self) {
        for (_, old, _) in &self.pairs {
            let _ = fs::remove_file(old);
        }
    }
}
impl Drop for Swap {
    fn drop(&mut self) {
        for (_, _, new) in &self.pairs {
            let _ = fs::remove_file(new);
        }
    }
}
#[cfg(windows)]
fn wait_unlocked(tx: &Swap) -> Result<()> {
    let start = Instant::now();
    while tx
        .pairs
        .iter()
        .any(|(p, _, _)| p.exists() && fs::OpenOptions::new().write(true).open(p).is_err())
    {
        if start.elapsed() > Duration::from_secs(5) {
            return Err("binary_locked".into());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}
fn wait_parent(pid: u32) -> Result<()> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::{
            Foundation::CloseHandle,
            System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE},
        };
        // SAFETY: only wait on a handle we own and close it exactly once.
        unsafe {
            let handle = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
            if handle.is_null() {
                return Err("missing_parent".into());
            }
            println!("ready");
            let code = WaitForSingleObject(handle, 10000);
            CloseHandle(handle);
            if code != 0 {
                return Err("node_exit_timeout".into());
            }
        }
    }
    #[cfg(unix)]
    {
        println!("ready");
        let start = Instant::now();
        while detached(Path::new("/bin/kill"))
            .args(["-0", &pid.to_string()])
            .status()?
            .success()
        {
            if start.elapsed() > Duration::from_secs(10) {
                return Err("node_exit_timeout".into());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    Ok(())
}
pub async fn helper() -> Result<()> {
    let plan: Plan = serde_json::from_reader(std::io::stdin().lock())?;
    let _lock = lock(&plan.root)?;
    let logs = quota_observe::paths::diag_dir(None).join("logs");
    fs::create_dir_all(&logs)?;
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(logs.join("updater.log"))?;
    let mut log = |msg: &str| {
        let _ = writeln!(file, "{} {msg}", chrono::Utc::now());
    };
    log("preflight: signature, hashes, install write, copy and sync");
    let tx = match plan
        .verify()
        .and_then(|manifest| Swap::prepare(&plan, &manifest.assets[&target()]))
    {
        Ok(tx) => tx,
        Err(e) => {
            log(&format!("preflight failed: {e}"));
            plan.record("failed", Some(e.to_string()))?;
            return Err(e);
        }
    };
    #[cfg(windows)]
    {
        log("close matching GPUI");
        powershell(
            r#"Get-Process -Name quota-gpui -ErrorAction SilentlyContinue | Where-Object { $_.Path -eq $env:QUOTA_EXE } | ForEach-Object { [void]$_.CloseMainWindow(); if (!$_.WaitForExit(5000)) { $_.Kill(); $_.WaitForExit() } }; exit 0"#,
            &plan.install.join(GUI),
        )?;
    }
    log("request WAL flush and wait for node");
    if let Err(e) = wait_parent(plan.pid) {
        log(&format!("shutdown failed: {e}"));
        let _ = plan.gui();
        plan.record("failed", Some(e.to_string()))?;
        return Err(e);
    }
    let terminate = |child: Option<Child>| {
        if let Some(mut c) = child {
            let _ = c.kill();
            let _ = c.wait();
        } else {
            #[cfg(windows)]
            {
                const STOP_TASK_NODE: &str = r#"
Get-Process -Name quota-node -ErrorAction SilentlyContinue |
    Where-Object { $_.Path -eq $env:QUOTA_EXE } |
    ForEach-Object { $_.Kill(); $_.WaitForExit() }
"#;
                let _ = powershell(STOP_TASK_NODE, &plan.install.join(NODE));
            }
        }
    };
    execute(
        &plan,
        tx,
        || plan.start_node(),
        plan.health(),
        || plan.gui(),
        terminate,
        log,
    )
    .await
}

// Test the same commit/rollback path without touching real processes.
async fn execute<T>(
    plan: &Plan,
    mut tx: Swap,
    start: impl Fn() -> Result<T>,
    health: impl std::future::Future<Output = bool>,
    gui: impl Fn() -> Result<()>,
    stop: impl FnOnce(T),
    mut log: impl FnMut(&str),
) -> Result<()> {
    let mut child = None;
    let result: Result<()> = async {
        log("lock check");
        #[cfg(windows)]
        wait_unlocked(&tx)?;
        log("backup and swap");
        tx.replace()?;
        log("restart and IPC health check");
        child = Some(start()?);
        if !health.await {
            return Err("health_check_timeout".into());
        }
        gui()?;
        Ok(())
    }
    .await;
    if let Err(e) = result {
        log(&format!("rollback: {e}"));
        if let Some(process) = child {
            stop(process);
        }
        #[cfg(windows)]
        let _ = wait_unlocked(&tx);
        let restored = tx.rollback().and_then(|_| start()).and_then(|_| gui());
        if let Err(failure) = restored {
            log(&format!("rollback failed: {failure}"));
            plan.record("rollback_failed", Some(format!("{e}: {failure}")))?;
            return Err(failure);
        }
        plan.record("rolled_back", Some(e.to_string()))?;
        return Err(e);
    }
    log("commit");
    tx.commit();
    let _ = fs::remove_dir_all(plan.stage());
    plan.record("succeeded", None)
}
#[tokio::test]
async fn dual_swap_commit_health_failure_and_interrupted_swap() {
    for mode in ["success", "unhealthy", "swap_error"] {
        let tmp = crate::regression::TestDir::new();
        let plan = Plan {
            root: tmp.0.clone(),
            install: tmp.0.clone(),
            version: "1.0.0".into(),
            signature: vec![],
            endpoint: String::new(),
            args: vec![],
            pid: 0,
            visible: false,
        };
        let files = plan.stage().join("files");
        fs::create_dir_all(&files).unwrap();
        let mut a = ReleaseAsset {
            filename: "x.tar.zst".into(),
            size: 1,
            sha256: String::new(),
            files: Default::default(),
        };
        for name in [NODE, GUI] {
            fs::write(tmp.0.join(name), format!("old {name}")).unwrap();
            fs::write(files.join(name), format!("new {name}")).unwrap();
            a.files
                .insert(name.into(), archive::digest(&files.join(name)).unwrap());
        }
        let tx = Swap::prepare(&plan, &a).unwrap();
        if mode == "swap_error" {
            fs::remove_file(&tx.pairs[1].2).unwrap();
        }
        let starts = std::cell::Cell::new(0);
        let stopped = std::cell::Cell::new(false);
        let result = execute(
            &plan,
            tx,
            || {
                starts.set(starts.get() + 1);
                Ok(())
            },
            async { mode != "unhealthy" },
            || Ok(()),
            |_| stopped.set(true),
            |_| {},
        )
        .await;
        assert_eq!(result.is_ok(), mode == "success");
        assert_eq!(starts.get(), if mode == "unhealthy" { 2 } else { 1 });
        assert_eq!(stopped.get(), mode == "unhealthy");
        let record: ApplyResultRecord =
            serde_json::from_slice(&fs::read(tmp.0.join("last-apply.json")).unwrap()).unwrap();
        assert_eq!(
            record.status,
            if mode == "success" {
                "succeeded"
            } else {
                "rolled_back"
            }
        );
        for name in [NODE, GUI] {
            assert_eq!(
                fs::read_to_string(tmp.0.join(name)).unwrap(),
                format!("{} {name}", if mode == "success" { "new" } else { "old" })
            );
            assert!(!tmp.0.join(format!("{name}.old")).exists());
        }
    }
}
