//! Minute buckets survive log and report rotation. Only diagnostic workers and
//! fatal paths update these files. No lock is shared with application code.
use crate::paths;
use std::{collections::BTreeMap, path::Path};

fn load(file: &Path, now: i64) -> BTreeMap<i64, u64> {
    let mut data: BTreeMap<i64, u64> =
        if !file.is_symlink() && file.metadata().is_ok_and(|m| m.len() < 65536) {
            std::fs::read(file)
                .ok()
                .and_then(|b| serde_json::from_slice(&b).ok())
                .unwrap_or_default()
        } else {
            BTreeMap::new()
        };
    data.retain(|&k, _| k > now - 1440 && k <= now);
    data
}
pub fn add(root: &Path, kind: &str, process: &str, n: u64) {
    let file = root.join("logs").join(format!("{process}-{kind}.counts"));
    let now = chrono::Utc::now().timestamp() / 60;
    let mut data = load(&file, now);
    let bucket = data.entry(now).or_default();
    *bucket = bucket.saturating_add(n);
    if let Ok(bytes) = serde_json::to_vec(&data) {
        let _ = paths::atomic(&file, &bytes);
    }
}
pub fn total(root: &Path, kind: &str) -> u64 {
    let dir = root.join("logs");
    if dir.is_symlink() {
        return 0;
    }
    let now = chrono::Utc::now().timestamp() / 60;
    ["node", "gpui"]
        .into_iter()
        .flat_map(|p| load(&dir.join(format!("{p}-{kind}.counts")), now).into_values())
        .fold(0, u64::saturating_add)
}
#[test]
fn expire_old_minutes() {
    let root = std::env::temp_dir().join(crate::id());
    paths::prepare(&root).unwrap();
    let file = root.join("logs/node-errors.counts");
    std::fs::write(&file, br#"{"1":12}"#).unwrap();
    add(&root, "errors", "node", 4);
    add(&root, "errors", "gpui", 7);
    assert_eq!(total(&root, "errors"), 11);
    std::fs::remove_dir_all(root).unwrap();
}
