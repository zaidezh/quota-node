use std::{
    env, fs, io,
    path::{Path, PathBuf},
};
pub const LIMIT: u64 = 16 * 1024 * 1024;
pub fn diag_dir(explicit: Option<&Path>) -> PathBuf {
    if let Some(p) = explicit {
        return p.into();
    }
    let var = |k| env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    if let Some(p) = var("QUOTA_OBSERVE_DIR") {
        return p;
    }
    #[cfg(windows)]
    return var("LOCALAPPDATA")
        .unwrap_or_else(env::temp_dir)
        .join("QuotaNode/Diagnostics");
    #[cfg(not(windows))]
    var("XDG_STATE_HOME")
        .or_else(|| var("HOME").map(|p| p.join(".local/state")))
        .unwrap_or_else(env::temp_dir)
        .join("quota-node/diagnostics")
}
pub fn prepare(root: &Path) -> io::Result<()> {
    for sub in ["logs", "recording", "incidents", "crashes"] {
        let p = root.join(sub);
        fs::create_dir_all(&p)?;
        if p.is_symlink() {
            return Err(io::Error::other("invalid diagnostics directory"));
        }
    }
    Ok(())
}
pub(crate) fn entries(dir: &Path) -> Vec<PathBuf> {
    if dir.is_symlink() {
        return vec![];
    }
    let mut files: Vec<_> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let m = fs::symlink_metadata(e.path()).ok()?;
            (!m.is_symlink()).then(|| (m.modified().ok(), e.path()))
        })
        .collect();
    files.sort();
    files.into_iter().map(|(_, p)| p).collect()
}
fn size(p: &Path) -> u64 {
    if p.is_dir() {
        entries(p).iter().map(|p| size(p)).sum()
    } else {
        p.metadata().map_or(0, |m| m.len())
    }
}
fn remove(p: &Path) -> io::Result<()> {
    if p.is_dir() {
        fs::remove_dir_all(p)
    } else {
        fs::remove_file(p)
    }
}
pub(crate) fn retain(files: &[PathBuf], n: usize) {
    for p in files.iter().take(files.len().saturating_sub(n)) {
        let _ = remove(p);
    }
}
pub fn cleanup(root: &Path) -> io::Result<()> {
    let mut candidates = vec![];
    let mut total = 0;
    for (rank, dir) in ["recording", "incidents", "logs", "crashes"]
        .iter()
        .enumerate()
    {
        for p in entries(&root.join(dir)) {
            let len = size(&p);
            total += len;
            let name = p.file_name().unwrap().to_string_lossy();
            let priority = match rank {
                2 if matches!(&*name, "node.jsonl" | "gpui.jsonl") => 5,
                3 if name.ends_with("-last.json") => 6,
                _ => rank,
            };
            candidates.push((priority, p, len))
        }
    }
    candidates.sort_by_key(|v| v.0);
    for (_, p, len) in candidates {
        if total <= LIMIT {
            break;
        }
        if remove(&p).is_ok() {
            total -= len
        }
    }
    if total > LIMIT {
        return Err(io::Error::other("diagnostic quota exceeded"));
    }
    Ok(())
}
pub(crate) fn atomic(path: &Path, data: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension(format!("{}.tmp", crate::id()));
    fs::write(&tmp, data)?;
    let result = fs::rename(&tmp, path);
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}
#[test]
fn quota() {
    let root = env::temp_dir().join(crate::id());
    prepare(&root).unwrap();
    let rec = root.join("recording/debug");
    fs::File::create(&rec).unwrap().set_len(LIMIT).unwrap();
    let log = root.join("logs/node.1.jsonl");
    fs::write(&log, b"keep").unwrap();
    cleanup(&root).unwrap();
    assert!(!rec.exists() && log.exists());
    fs::remove_dir_all(root).unwrap();
}
