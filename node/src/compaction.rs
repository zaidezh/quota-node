//! One archive transaction shared by scheduled and on-demand requests.
use crate::{now_unix, state::NodeState};
use axum::Json;
use serde_json::{json, Value};
use std::{sync::Arc, time::Duration};
use tokio::{sync::RwLock, time::Instant};

fn due(rows: usize, bytes: u64, last: Option<Instant>, now: Instant) -> bool {
    (rows >= 10_000 || bytes >= 8 * 1024 * 1024)
        && last.is_none_or(|t| now.duration_since(t) >= Duration::from_secs(900))
}

pub async fn run(state: Arc<RwLock<NodeState>>) {
    loop {
        tokio::time::sleep(Duration::from_secs(300)).await;
        let Json(result) = compact(&state, true).await;
        if let Some(err) = result["error"].as_str() {
            eprintln!("[quota-node] auto-compaction: {err}");
        }
    }
}

pub async fn compact(state: &RwLock<NodeState>, automatic: bool) -> Json<Value> {
    let day_tag = chrono::Utc::now().format("%Y-%m-%d").to_string();
    let gate = state.read().await.compactions.wal_gate.clone();
    // Step 1: Flush WAL and snapshot uncompacted debits under a brief lock.
    let (recs, archive_dir, guard) = {
        let _permit = gate.lock().await;
        let mut g = state.write().await;
        if g.shutting_down {
            return Json(json!({"ok":false,"error":"shutting down"}));
        }
        let now = Instant::now();
        if g.compactions.is_active() {
            return Json(json!({"ok":false,"error":"compaction in progress"}));
        }
        if automatic
            && !due(
                g.uncompacted_debits.len(),
                g.store.metrics.wal_size_bytes,
                g.last_compaction_attempt,
                now,
            )
        {
            return Json(json!({"ok":true,"skipped":true}));
        }
        // Count failed and no-op attempts too, including manual requests.
        g.last_compaction_attempt = Some(now);
        if let Err(e) = g.store.flush_wal() {
            return Json(json!({ "ok": false, "error": format!("wal flush failed: {e}") }));
        }
        if g.uncompacted_debits.is_empty() {
            let anchors = g.compacted_anchors(now_unix());
            // Compaction retains admitted readings verbatim in arrival order.
            if anchors.len() != g.persisted_anchors.len() {
                let interner = g.interner.clone();
                if let Err(e) = g.store.compact_anchors_only(&interner, &anchors) {
                    return Json(
                        json!({"ok": false, "error": format!("anchor compaction failed: {e}")}),
                    );
                }
                g.replace_persisted_anchors(anchors);
                g.event(
                    "compaction",
                    None,
                    "storage",
                    "Compacted anchors",
                    json!({}),
                );
            }
            return Json(json!({
                "ok": true,
                "block": null,
                "storage": g.store.metrics,
            }));
        }
        (
            g.uncompacted_debits.clone(),
            g.store.archive_dir.clone(),
            g.compactions.start(),
        )
    };

    // Step 2: Run CPU-heavy Zstd columnar compression OFF the async lock (P1-29).
    let prepared = match tokio::task::spawn_blocking(move || {
        crate::process_telemetry::background_work(|| {
            guard.stage_archive_blocks(&day_tag, &recs, &archive_dir)
        })
    })
    .await
    {
        Ok(Ok(p)) => p,
        Ok(Err(e)) => {
            let storage = state.read().await.store.metrics.clone();
            return Json(json!({
                "ok": false,
                "error": format!("archive staging failed: {e}"),
                "storage": storage,
            }));
        }
        Err(e) => {
            let storage = state.read().await.store.metrics.clone();
            return Json(json!({
                "ok": false,
                "error": format!("archive worker failed: {e}"),
                "storage": storage,
            }));
        }
    };

    // Step 3: Re-acquire write lock briefly to commit block & rewrite WAL preserving any newly arrived debits!
    let _permit = gate.lock().await;
    let mut g = state.write().await;
    if g.shutting_down {
        return Json(json!({"ok":false,"error":"shutting down"}));
    }
    if g.uncompacted_debits.first().map(|d| d.event_ordinal) != Some(prepared.0.first_ord) {
        return Json(json!({"ok":false,"error":"compaction snapshot superseded"}));
    }
    let max_ord = prepared.0.max_archived_ord;
    let remaining_debits: Vec<_> = g
        .uncompacted_debits
        .iter()
        .filter(|r| r.event_ordinal > max_ord)
        .cloned()
        .collect();
    let interner_snap = g.interner.clone();
    let anchors_snap = g.compacted_anchors(now_unix());
    match g.store.commit_prepared_block(
        prepared.0,
        &interner_snap,
        &anchors_snap,
        &remaining_debits,
    ) {
        Ok(info) => {
            g.uncompacted_debits = remaining_debits;
            g.replace_persisted_anchors(anchors_snap);
            g.event(
                "compaction",
                None,
                "storage",
                "Committed archive blocks",
                json!({"blocks":info.len()}),
            );
            Json(json!({
                "ok": true,
                "block": info.last(), "blocks":info,
                "storage": g.store.metrics,
            }))
        }
        Err(e) => Json(json!({
            "ok": false,
            "error": format!("archive commit failed: {e}"),
            "storage": g.store.metrics,
        })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::regression::TestDir;

    #[tokio::test]
    async fn automatic_transaction_archives_and_recovers_threshold_batch() {
        use crate::{codec::PoolCode, regression::synthetic_debit};
        let dir = TestDir::new();
        let mut node = dir.boot();
        for i in 0..10_000 {
            let debit = synthetic_debit(1000. + i as f64 / 10., PoolCode::Codex, 95);
            node.record_debit("local", "gpt-5", debit).unwrap();
        }
        let state = RwLock::new(node);
        let Json(result) = compact(&state, true).await;
        assert_eq!(result["ok"], true, "{result}");
        let node = state.into_inner();
        assert_eq!(
            node.events.query(None, 1, Some("compaction"), None)["count"],
            1
        );
        node.compactions.wait_idle().await;
        assert!(node.uncompacted_debits.is_empty());
        assert!(!node.store.metrics.archive_blocks.is_empty());
        let expected = node.fitter.clone();
        drop(node);
        let cold = dir.boot();
        assert_eq!(cold.fitter, expected);
        assert!(cold.uncompacted_debits.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn thresholds_cooldown_and_shutdown() {
        let now = Instant::now();
        assert!(!due(9999, 8_388_607, None, now));
        assert!(due(10000, 0, None, now));
        assert!(due(0, 8_388_608, None, now));
        assert!(!due(10000, 0, Some(now), now + Duration::from_secs(899)));
        assert!(due(10000, 0, Some(now), now + Duration::from_secs(900)));
        let dir = TestDir::new();
        let state = RwLock::new(dir.boot());
        let tracker = state.read().await.compactions.clone();
        let guard = tracker.start();
        assert_eq!(compact(&state, true).await.0["ok"], false);
        drop(guard);
        assert_eq!(compact(&state, false).await.0["ok"], true);
        state.write().await.store.metrics.wal_size_bytes = 8_388_608;
        assert_eq!(compact(&state, true).await.0["skipped"], true);
        state.write().await.shutting_down = true;
        tracker.cancel();
        tokio::time::advance(Duration::from_secs(901)).await;
        assert_eq!(compact(&state, true).await.0["error"], "shutting down");
        tracker.wait_idle().await;
    }
}
