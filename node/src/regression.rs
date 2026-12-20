//! Exercises production recovery, HTTP/IPC compaction and mesh state transitions.
use crate::api::{post_compact_archive, ApiCtx};
use crate::codec::{MeshEnvelope, PoolCode, WirePayload};
use crate::config::NodeConfig;
use crate::state::NodeState;
use crate::storage::{AnchorRecord, AppendOnlyStore};
use axum::extract::State;
use std::{fs, path::PathBuf, sync::Arc};
use tokio::sync::{broadcast, mpsc, RwLock};

pub struct TestDir(pub PathBuf);
impl TestDir {
    pub fn new() -> Self {
        let p = std::env::temp_dir().join(format!("quota-test-{}", rand::random::<u64>()));
        fs::create_dir(&p).unwrap();
        Self(p)
    }
    pub fn boot(&self) -> NodeState {
        let config = NodeConfig {
            node_id: "local".into(),
            display_name: "local".into(),
            ..Default::default()
        };
        let mut node = NodeState::new(
            config,
            AppendOnlyStore::open(&self.0, 1000.0, true).unwrap(),
            1000.0,
        );
        node.recover().unwrap();
        node
    }
}
impl Drop for TestDir {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn reading(pool: PoolCode, ts_sec: f64, rem_pct: f64) -> AnchorRecord {
    AnchorRecord {
        event_ordinal: 0,
        ts_sec,
        pool,
        rem_pct,
        server_rem_int: Some(rem_pct.round()),
        window_5h_pct: Some(56.123456789),
        reset_time: None,
        reset_ts_sec: 0,
        credits: Some(0.123456789),
        origin_node: "local".into(),
    }
}

async fn compact(state: NodeState) -> serde_json::Value {
    let ctx = ApiCtx {
        state: Arc::new(RwLock::new(state)),
        config_path: PathBuf::new(),
        force_tx: mpsc::channel(1).0,
        relay_tx: broadcast::channel(1).0,
    };
    let result = post_compact_archive(State(ctx)).await.0;
    assert_eq!(result["ok"], true, "{result}");
    result
}

#[tokio::test]
async fn identical_anchor_compact_restart_preserves_exact_balance_and_fitter() {
    let dir = TestDir::new();
    let mut st = dir.boot();
    let pool = PoolCode::Codex;
    st.record_anchor(reading(pool, 1000.001, 80.0), true, true);
    st.record_local_debit(1010.039, pool, "dynamic-model", 21053, 12.055, 720);
    assert_eq!(st.pools[0].rem_pct, Some(79.98));
    st.record_anchor(reading(pool, 1025.001, 80.0), true, true);
    assert_eq!(st.pools[0].rem_pct, Some(80.0));
    let fitter = st.fitter.clone();
    let anchors = st.persisted_anchors.clone();
    assert_eq!(anchors.len(), 2);
    assert_eq!(compact(st).await["block"]["records"], 1);
    let restored = dir.boot();
    assert_eq!(restored.pools[0].rem_pct, Some(80.0));
    assert_eq!(restored.fitter, fitter);
    assert_eq!(restored.persisted_anchors, anchors);
    assert!(restored.uncompacted_debits.is_empty());
    assert!(compact(restored).await["block"].is_null());
}

#[tokio::test]
async fn quiet_anchor_survives_busy_pool_and_two_compactions() {
    let dir = TestDir::new();
    let mut st = dir.boot();
    st.record_anchor(reading(PoolCode::Claude, 1000.0, 88.0), false, true);
    for i in 0..530 {
        st.record_anchor(
            reading(PoolCode::Codex, 1001.0 + i as f64, 80.0),
            false,
            true,
        );
    }
    st.record_local_debit(1600.0, PoolCode::Codex, "gpt-5", 100, 12.0, 700);
    compact(st).await;
    let mut st = dir.boot();
    assert_eq!(st.persisted_anchors.len(), 531);
    assert!(st.uncompacted_debits.is_empty());
    st.record_local_debit(1700.0, PoolCode::Codex, "gpt-5", 120, 12.0, 700);
    assert_eq!(compact(st).await["block"]["records"], 1);
    let st = dir.boot();
    assert_eq!(st.pools[2].rem_pct, Some(88.0));
    assert_eq!(st.persisted_anchors.len(), 531);
    assert_eq!(st.debits.len(), 2);
    assert_eq!(st.store.metrics.archive_blocks.len(), 2);
}

#[tokio::test]
async fn unchanged_polls_do_not_starve_calibration_or_allow_regression() {
    let dir = TestDir::new();
    let mut st = dir.boot();
    let pool = PoolCode::Codex;
    st.record_anchor(reading(pool, 1000.01, 80.0), true, true);
    st.record_local_debit(1012.0, pool, "gpt-5", 100000, 10.0, 720);
    st.record_anchor(reading(pool, 1025.01, 80.0), true, true);
    st.record_anchor(reading(pool, 1025.0, 50.0), true, true);
    assert_eq!(st.pools[0].rem_pct, Some(80.0));
    st.record_anchor(reading(pool, 1050.01, 79.9), true, true);
    assert_eq!(st.fitter.consensus_updates, 1);
    assert!(st
        .outbound_queue
        .iter()
        .any(|e| matches!(e.payload, WirePayload::CurveCrdt { step_count: 1, .. })));
    let fitter = st.fitter.clone();
    compact(st).await;
    assert_eq!(dir.boot().fitter, fitter);
}

#[test]
fn rolling_window_scans_past_old_arrivals() {
    let dir = TestDir::new();
    let mut st = dir.boot();
    let now = 100000.0;
    for age in [20.0, 90000.0, 40.0] {
        st.apply_debit_to_ram(
            now - age,
            "local",
            true,
            PoolCode::Codex,
            "gpt-5",
            120000,
            0,
            120000,
            0,
            1.0,
        );
    }
    let json = st.build_live_json(now);
    let pool = &json["codex"];
    assert_eq!(pool["calls_1h"], 2);
    assert_eq!(pool["calls_6h"], 2);
    assert_eq!(pool["rate_24h"], 0.1);
}

#[test]
fn delayed_incarnation_preserves_current_and_old_windows() {
    let mut d = crate::state::OriginDedupState::default();
    assert!(d.check_and_mark(4, 300));
    assert!(d.check_and_mark(2, 10));
    assert!(d.check_and_mark(4, 299));
    assert!(!d.check_and_mark(2, 10));
    assert!(!d.check_and_mark(4, 300));
    assert!(!d.check_and_mark(4, 172));
}

pub fn envelope(seq: u64, payload: WirePayload) -> MeshEnvelope {
    MeshEnvelope {
        origin_id: 1,
        origin_name: "remote".into(),
        incarnation: 3,
        seq,
        ttl: 3,
        ts_ds: 10000,
        payload,
    }
}

#[tokio::test]
async fn native_snapshot_and_heartbeats_keep_models_and_rates_alive() {
    let dir = TestDir::new();
    let state = Arc::new(RwLock::new(dir.boot()));
    let tx = broadcast::channel(8).0;
    for i in 0..=8 {
        let payload = if i == 0 {
            WirePayload::FlightDelta {
                flights: vec![(PoolCode::Codex, 1, "gpt-5".into(), 10000, true)],
            }
        } else {
            WirePayload::Heartbeat {
                active_flights: if i == 8 { 0 } else { 1 },
                mode_code: 0,
                echo_seq: 0,
            }
        };
        let now = 1000.0 + i as f64 * 20.0;
        crate::mesh::handle_inbound_envelope(
            &state,
            &tx,
            "test",
            &envelope(i + 1, payload),
            1,
            1,
            1,
            true,
            now,
        )
        .await;
        let guard = state.read().await;
        let live = guard.build_live_json(now);
        if i < 8 {
            assert_eq!(guard.link_stats["test"].models, "gpt-5");
            assert_eq!(live["active_flights"].as_array().unwrap().len(), 1);
            assert!(live["codex"]["rate_peer"].as_f64().unwrap() > 0.0);
        } else {
            assert!(guard.link_stats["test"].models.is_empty());
            assert_eq!(live["codex"]["peer_in_flight"], false);
        }
    }
}

#[tokio::test]
async fn received_curve_survives_compaction_and_restart() {
    let dir = TestDir::new();
    let mut st = dir.boot();
    let curve = WirePayload::CurveCrdt {
        model_id: 9,
        model_name: "remote-model".into(),
        pool: PoolCode::Codex,
        step_count: 12,
        sum_prefill_ubp: 1200,
        sum_decode_ubp_per_s: 200,
        sum_dt_ds: 1000,
        kappa_ubp_per_ktok: 95,
        kappa_weight: 1,
    };
    st.ingest_remote_envelope(&envelope(1, curve), 1000.0);
    st.record_local_debit(1001.0, PoolCode::Codex, "remote-model", 1800, 10.9, 700);
    let fitter = st.fitter.clone();
    compact(st).await;
    assert_eq!(dir.boot().fitter, fitter);
}
