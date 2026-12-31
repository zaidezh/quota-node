use crate::{paths, redact::Redactor};
use serde_json::{json, Value};
use std::path::Path;
fn write(root: &Path, process: &str, version: &str, session: &str, mut report: Value) {
    if !matches!(process, "node" | "gpui") || paths::prepare(root).is_err() {
        return;
    }
    report["process"] = process.into();
    report["version"] = version.into();
    report["session"] = session.into();
    report["ts"] = crate::timestamp().into();
    report["thread"] = std::thread::current().name().unwrap_or("unknown").into();
    report["flight"] = crate::flight::emergency_summary();
    Redactor::default().sanitize(&mut report);
    let data = report.to_string();
    if data.len() > 65536 {
        return;
    }
    crate::counts::add(root, "crashes", process, 1);
    let dir = root.join("crashes");
    let _ = paths::atomic(&dir.join(format!("{process}-last.json")), data.as_bytes());
    let _ = paths::atomic(
        &dir.join(format!(
            "{}-{process}-{}.json",
            chrono::Utc::now().format("%Y%m%d-%H%M%S"),
            crate::id()
        )),
        data.as_bytes(),
    );
    let files: Vec<_> = paths::entries(&dir)
        .into_iter()
        .filter(|p| {
            !p.ends_with("node-last.json")
                && !p.ends_with("gpui-last.json")
                && p.extension().is_some_and(|e| e == "json")
        })
        .collect();
    paths::retain(&files, 8);
    let _ = paths::cleanup(root);
}
pub fn install_panic_hook(
    process: &'static str,
    version: &str,
    session: &str,
    diag_dir: &Path,
    stage_fn: impl Fn() -> &'static str + Send + Sync + 'static,
) {
    let (version, session, root) = (version.to_owned(), session.to_owned(), diag_dir.to_owned());
    std::panic::set_hook(Box::new(move |info| {
        let mut v = json!({"kind":"panic","stage":stage_fn()});
        let mut source = None;
        if let Some(loc) = info.location() {
            v["line"] = loc.line().into();
            v["column"] = loc.column().into();
            source = loc.file().rsplit(['/', '\\']).next().filter(|s| {
                matches!(
                    *s,
                    "main.rs"
                        | "lib.rs"
                        | "api.rs"
                        | "storage.rs"
                        | "mesh.rs"
                        | "state.rs"
                        | "probe.rs"
                        | "config.rs"
                        | "diagnostics.rs"
                        | "mod.rs"
                )
            });
        }
        if let Some(file) = source {
            v["file"] = file.into()
        }
        write(&root, process, &version, &session, v)
    }))
}
pub fn record_fatal_exit(
    process: &str,
    version: &str,
    session: &str,
    diag_dir: &Path,
    code: i32,
    reason: &str,
) {
    write(
        diag_dir,
        process,
        version,
        session,
        json!({"kind":"fatal_exit","code":code,"reason":reason}),
    )
}
#[test]
fn no_payload() {
    let root = std::env::temp_dir().join(crate::id());
    let old = std::panic::take_hook();
    install_panic_hook("node", "1.0.0", &crate::id(), &root, || "startup");
    let _ = std::panic::catch_unwind(|| panic!("private-sentinel"));
    std::panic::set_hook(old);
    let data = std::fs::read_to_string(root.join("crashes/node-last.json")).unwrap();
    assert!(!data.contains("private-sentinel") && data.contains("startup"));
    std::fs::remove_dir_all(root).unwrap()
}
