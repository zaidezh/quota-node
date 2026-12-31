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
        (
            g.uncompacted_debits.clone(),
            g.store.archive_dir.clone(),
            g.compactions.start(),
        )
    };

    // Step 2: Run CPU-heavy Zstd columnar compression OFF the async lock (P1-29).
    let anchors_only = recs.is_empty();
    let prepared = match tokio::task::spawn_blocking(move || {
        crate::process_telemetry::background_work(|| {
            if anchors_only {
                Ok((crate::storage::StagedArchive::default(), guard))
            } else {
                guard.stage_archive_blocks(&day_tag, &recs, &archive_dir)
            }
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

    // Serialize, validate and sync a private WAL image off the state lock.
    // Keep the append gate across staging, but let readers and admissions run.
    let _permit = gate.lock().await;
    let suffix = |g: &NodeState, max_ord| {
        g.uncompacted_debits
            .iter()
            .filter(|r| r.event_ordinal > max_ord)
            .cloned()
            .collect::<Vec<_>>()
    };
    let mut prepared = prepared;
    let mut retried = false;
    loop {
        let (rewrite, interner, anchors, remaining, mut filtered) = {
            let g = state.read().await;
            if g.shutting_down {
                return Json(json!({"ok":false,"error":"shutting down"}));
            }
            if !anchors_only
                && g.uncompacted_debits.first().map(|d| d.event_ordinal)
                    != Some(prepared.0.first_ord)
            {
                return Json(json!({"ok":false,"error":"compaction snapshot superseded"}));
            }
            let anchors = g.compacted_anchors(now_unix());
            let filtered = anchors.len() != g.persisted_anchors.len();
            if anchors_only && !filtered {
                return Json(json!({"ok":true,"block":null,"storage":g.store.metrics}));
            }
            (
                g.store.wal_rewrite(),
                g.interner.clone(),
                anchors,
                suffix(&g, prepared.0.max_archived_ord),
                filtered,
            )
        };
        // Move the archive and tracker guard with the worker on cancellation.
        let staged = match tokio::task::spawn_blocking(move || {
            let result = rewrite.stage(&interner, &anchors, &remaining);
            (result, anchors, remaining, prepared)
        })
        .await
        {
            Ok((Ok(wal), anchors, remaining, prepared)) => (wal, anchors, remaining, prepared),
            Ok((Err(e), ..)) => {
                return Json(
                    json!({"ok":false,"error":format!("archive commit failed: {e}"),"storage":state.read().await.store.metrics}),
                )
            }
            Err(e) => return Json(json!({"ok":false,"error":format!("WAL worker stopped: {e}")})),
        };
        let mut g = state.write().await;
        if g.shutting_down {
            return Json(json!({"ok":false,"error":"shutting down"}));
        }
        // Keep staged files ahead of the guard in tuple drop order until
        // the last await, including when shutdown cancels this request.
        let (mut wal, mut anchors_snap, mut remaining_debits, prepared_archive) = staged;
        if !filtered && !wal.matches(&g.store) {
            if let Err(e) = wal.append_admissions(&g.store) {
                return Json(
                    json!({"ok":false,"error":format!("archive commit failed: {e}"),"storage":g.store.metrics}),
                );
            }
            if wal.matches(&g.store) {
                remaining_debits = suffix(&g, prepared_archive.0.max_archived_ord);
            }
        }
        if !wal.matches(&g.store) && !retried {
            // One admission during a long rewrite is common. Retry off-lock
            // once, bounding work even on a continuously busy node.
            drop(g);
            prepared = prepared_archive;
            retried = true;
            continue;
        }
        let (archive, _guard) = prepared_archive;
        let result = if wal.matches(&g.store) {
            g.store.publish_compaction(archive, wal)
        } else {
            // A concurrent writer changed the input. Rebuild from current state
            // under the original transaction lock rather than lose a suffix.
            drop(wal);
            remaining_debits = suffix(&g, archive.max_archived_ord);
            anchors_snap = g.compacted_anchors(now_unix());
            filtered = anchors_snap.len() != g.persisted_anchors.len();
            let interner = g.interner.clone();
            g.store
                .commit_prepared_block(archive, &interner, &anchors_snap, &remaining_debits)
        };
        return match result {
            Ok(info) => {
                g.uncompacted_debits = remaining_debits;
                // Compaction only filters anchors in arrival order. When none
                // were removed, keep the existing index and warm official steps.
                if filtered {
                    g.replace_persisted_anchors(anchors_snap);
                }
                if anchors_only {
                    g.event(
                        "compaction",
                        None,
                        "storage",
                        "Compacted anchors",
                        json!({}),
                    );
                    return Json(json!({"ok":true,"block":null,"storage":g.store.metrics}));
                }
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
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::regression::TestDir;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "release benchmark for reader stalls during automatic WAL replacement"]
    async fn profile_compaction_readers() {
        use crate::{
            codec::PoolCode,
            regression::{reading, synthetic_debit},
        };
        let dir = TestDir::new();
        let mut node = dir.boot();
        for i in 0..192_000 {
            let mut a = reading(PoolCode::Codex, 1000. + i as f64, 90.);
            a.event_ordinal = node.store.alloc_ordinal();
            node.store.stage_anchor(&a);
            node.persisted_anchors.push(a);
        }
        for i in 0..84 {
            node.record_debit(
                "local",
                "fixture",
                synthetic_debit(200000. + i as f64, PoolCode::Codex, 95),
            )
            .unwrap();
        }
        node.store.flush_wal().unwrap();
        let size = node.store.metrics.wal_size_bytes;
        let state = Arc::new(RwLock::new(node));
        let other = state.clone();
        let start = Instant::now();
        let worker = tokio::spawn(async move { compact(&other, true).await });
        let mut worst = Duration::ZERO;
        let busy = std::env::var_os("QUOTA_BENCH_BUSY").is_some();
        let mut injected = 0;
        while !worker.is_finished() {
            tokio::time::sleep(Duration::from_millis(1)).await;
            let wait = Instant::now();
            drop(state.read().await);
            worst = worst.max(wait.elapsed());
            if busy && injected < 4 && start.elapsed().as_millis() > 100 + injected * 250 {
                let mut g = state.write().await;
                g.record_debit(
                    "local",
                    "arriving",
                    synthetic_debit(201000. + injected as f64, PoolCode::Codex, 99),
                )
                .unwrap();
                injected += 1;
            }
        }
        let result = worker.await.unwrap().0;
        assert_eq!(result["ok"], true, "{result}");
        assert_eq!(
            state.read().await.uncompacted_debits.len(),
            injected as usize
        );
        eprintln!(
            "wal={size} max_read_wait={worst:?} total={:?}",
            start.elapsed()
        );
    }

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

    #[tokio::test]
    async fn wal_staging_allows_readers_and_preserves_concurrent_admissions() {
        use crate::{codec::PoolCode, regression::synthetic_debit};
        let dir = TestDir::new();
        let mut node = dir.boot();
        node.record_debit(
            "local",
            "first",
            synthetic_debit(1000., PoolCode::Codex, 95),
        )
        .unwrap();
        let tracker = node.compactions.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        *tracker.wal_pause.lock().unwrap() = Some(rx);
        let state = Arc::new(RwLock::new(node));
        let other = state.clone();
        let worker = tokio::spawn(async move { compact(&other, false).await });
        tokio::time::timeout(Duration::from_secs(10), tracker.wal_staged.notified())
            .await
            .unwrap();
        {
            let mut g = state
                .try_write()
                .expect("WAL staging must not hold the state lock");
            assert!(g.store.metrics.archive_blocks.is_empty());
            g.record_anchor(
                crate::regression::reading(PoolCode::Codex, 1000.5, 80.),
                true,
                true,
            );
            g.record_debit(
                "new-source",
                "second",
                synthetic_debit(1001., PoolCode::Claude, 97),
            )
            .unwrap();
        }
        tx.send(()).unwrap();
        let result = worker.await.unwrap().0;
        assert_eq!(result["ok"], true, "{result}");
        let suffix = state.read().await.uncompacted_debits.clone();
        assert_eq!(suffix.len(), 1);
        assert_eq!(suffix[0].actual_ubp, 97);
        drop(state);
        tracker.wait_idle().await;
        tracker.check_cleanup().unwrap();
        let cold = dir.boot();
        assert_eq!(cold.persisted_anchors.len(), 1);
        assert_eq!(cold.persisted_anchors[0].ts_sec, 1000.5);
        assert_eq!(cold.uncompacted_debits, suffix);
        assert_eq!(cold.debits.len(), 2);
        assert_eq!(cold.debits.back().unwrap().model, "second");
        assert_eq!(cold.store.metrics.archive_blocks.len(), 1);
    }

    #[tokio::test]
    async fn cancelled_wal_staging_leaves_old_log_recoverable() {
        use crate::{codec::PoolCode, regression::synthetic_debit};
        let dir = TestDir::new();
        let mut node = dir.boot();
        node.record_debit(
            "local",
            "fixture",
            synthetic_debit(1000., PoolCode::Codex, 95),
        )
        .unwrap();
        let tracker = node.compactions.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        *tracker.wal_pause.lock().unwrap() = Some(rx);
        let state = Arc::new(RwLock::new(node));
        let other = state.clone();
        let worker = tokio::spawn(async move { compact(&other, false).await });
        tokio::time::timeout(Duration::from_secs(10), tracker.wal_staged.notified())
            .await
            .unwrap();
        worker.abort();
        assert!(worker.await.unwrap_err().is_cancelled());
        assert!(tracker.is_active());
        tx.send(()).unwrap();
        tracker.wait_idle().await;
        tracker.check_cleanup().unwrap();
        drop(state);
        let cold = dir.boot();
        assert_eq!(cold.uncompacted_debits.len(), 1);
        assert!(cold.store.metrics.archive_blocks.is_empty());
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
