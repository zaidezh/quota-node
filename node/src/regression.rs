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
    let (_stop, shutdown) = tokio::sync::watch::channel(false);
    let ctx = ApiCtx {
        shutdown,
        state: Arc::new(RwLock::new(state)),
        config_path: PathBuf::new(),
        config_generation: tokio::sync::watch::channel(1).0,
        probe_ready: tokio::sync::watch::channel(1).1,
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

fn remote_debit(seq: u64) -> MeshEnvelope {
    envelope(
        seq,
        WirePayload::DebitResidual {
            pool: PoolCode::Codex,
            model_id: 1,
            model_name: "gpt-5".into(),
            elapsed_ds: 100,
            actual_ubp: 1000,
            pred_ubp: 900,
            prefill_share_permille: 700,
            equiv_out_tokens: 500,
        },
    )
}

fn remote_curve(seq: u64, n: u64, kappa: i64, weight: u64) -> MeshEnvelope {
    envelope(
        seq,
        WirePayload::CurveCrdt {
            pool: PoolCode::Codex,
            model_id: 1,
            model_name: "gpt-5".into(),
            step_count: n,
            sum_prefill_ubp: n as i64 * 700,
            sum_decode_ubp_per_s: n as i64 * 30,
            sum_dt_ds: n * 100,
            kappa_ubp_per_ktok: kappa,
            kappa_weight: weight,
        },
    )
}

#[tokio::test]
async fn cumulative_curves_and_reordered_debits_converge_across_restarts() {
    let mut expected = None;
    for order in [
        vec![11, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 12, 13],
        vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13],
        vec![13, 1, 3, 5, 7, 9, 11, 2, 4, 6, 8, 10, 12],
    ] {
        let dir = TestDir::new();
        let mut st = dir.boot();
        for seq in order {
            let e = if seq == 11 {
                remote_curve(seq, 10, 140, 3)
            } else {
                remote_debit(seq)
            };
            assert!(st.ingest_remote_envelope(&e, 1000.0));
            assert!(!st.ingest_remote_envelope(&e, 1000.0));
        }
        let prof = &st.fitter.profiles["gpt-5"];
        assert_eq!(
            (
                prof.step_count,
                prof.sum_prefill_ubp,
                prof.sum_decode_ubp_per_s,
                prof.sum_dt_ds
            ),
            (12, 8400, 360, 1200)
        );
        assert_eq!((prof.kappa_ubp_per_ktok, prof.kappa_weight), (140, 3));
        assert_eq!(st.debits.len(), 12);
        assert_eq!(
            &st.fitter,
            expected.get_or_insert_with(|| st.fitter.clone())
        );
        compact(st).await;
        let mut st = dir.boot();
        assert_eq!(&st.fitter, expected.as_ref().unwrap());
        assert!(!st.ingest_remote_envelope(&remote_debit(13), 1000.0));
        st.ingest_remote_envelope(&remote_curve(14, 12, 120, 4), 1000.0);
        st.ingest_remote_envelope(&remote_curve(15, 12, 80, 4), 1000.0);
        st.store.flush_wal().unwrap();
        drop(st);
        let st = dir.boot();
        let p = &st.fitter.profiles["gpt-5"];
        assert_eq!(
            (p.step_count, p.kappa_ubp_per_ktok, p.kappa_weight),
            (12, 80, 4)
        );
    }
}

#[tokio::test]
async fn stale_flights_and_heartbeats_cannot_roll_back_link_state() {
    let dir = TestDir::new();
    let state = Arc::new(RwLock::new(dir.boot()));
    let tx = broadcast::channel(16).0;
    let hb = |active_flights| WirePayload::Heartbeat {
        active_flights,
        mode_code: 0,
        echo_seq: 0,
    };
    let active = WirePayload::FlightDelta {
        flights: vec![(PoolCode::Codex, 1, "gpt-5".into(), 9990, true)],
    };
    for (seq, payload) in [
        (101, active.clone()),
        (100, WirePayload::FlightDelta { flights: vec![] }),
        (99, hb(0)),
        (98, hb(5)),
        (104, hb(0)),
        (103, hb(1)),
        (102, active),
        (97, remote_debit(97).payload),
    ] {
        crate::mesh::handle_inbound_envelope(
            &state,
            &tx,
            "in",
            &envelope(seq, payload),
            1,
            1,
            1,
            true,
            seq as f64,
        )
        .await;
        let st = state.read().await;
        let ls = &st.link_stats["in"];
        if (98..=101).contains(&seq) {
            assert_eq!((ls.active_flights, ls.models.as_str()), (1, "gpt-5"));
            assert_eq!(st.remote_flights["remote"][0].last_seen, 101.0);
        } else {
            assert!(st.remote_flights.get("remote").is_none());
            assert_eq!((ls.active_flights, ls.models.as_str()), (0, ""));
        }
    }
    let st = state.read().await;
    assert_eq!(st.debits.len(), 1);
    assert_eq!(st.link_stats["in"].rx_packets, 8);
}

#[test]
fn rolling_rates_are_exact_after_more_than_a_display_window_of_delayed_debits() {
    let dir = TestDir::new();
    let mut st = dir.boot();
    let now = 100_000.0;
    for (age, n) in [
        (3600.0, 6501),
        (3600.1, 300),
        (86400.0, 600),
        (90001.0, 6600),
    ] {
        for _ in 0..n {
            st.record_local_debit(now - age, PoolCode::Codex, "gpt-5", 1000, 10.0, 700);
        }
    }
    st.store.flush_wal().unwrap();
    let check = |st: &NodeState| {
        let json = st.build_live_json(now);
        let c = &json["codex"];
        assert_eq!(c["calls_1h"], 6501);
        assert_eq!(c["calls_6h"], 6801);
        assert_eq!(c["calls_24h"], 7401);
        assert_eq!(c["rate_1h"], 6501.0 * 95.0 / 100000.0);
        assert_eq!(c["rate_24h"], 7401.0 * 95.0 / 2400000.0);
    };
    st.prune_rates(now);
    check(&st);
    drop(st);
    check(&dir.boot());
}

#[tokio::test]
async fn simultaneous_inbound_websockets_relay_both_ways_and_cleanup() {
    use crate::codec::{E2eeCipher, WireDeltaState};
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::{connect_async, tungstenite::Message};
    let dir = TestDir::new();
    let node = dir.boot();
    let cipher = E2eeCipher::from_psk(&node.config.cluster_psk);
    let state = Arc::new(RwLock::new(node));
    let (_stop, shutdown) = tokio::sync::watch::channel(false);
    let ctx = ApiCtx {
        shutdown,
        state: state.clone(),
        config_path: PathBuf::new(),
        force_tx: mpsc::channel(1).0,
        config_generation: tokio::sync::watch::channel(1).0,
        probe_ready: tokio::sync::watch::channel(1).1,
        relay_tx: broadcast::channel(16).0,
    };
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let url = format!("ws://{}/mesh/ws", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, crate::api::build_router(ctx))
            .await
            .unwrap();
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let ((mut a, _), (mut b, _)) =
            tokio::try_join!(connect_async(url.as_str()), connect_async(url.as_str())).unwrap();
        let mut rx_a = WireDeltaState::default();
        let mut rx_b = WireDeltaState::default();
        let mut tx_a = WireDeltaState::default();
        let mut tx_b = WireDeltaState::default();
        for (ws, rx, tx, name) in [
            (&mut a, &mut rx_a, &mut tx_a, "a"),
            (&mut b, &mut rx_b, &mut tx_b, "b"),
        ] {
            let mut hello = envelope(
                0,
                WirePayload::DictDefine {
                    is_node: true,
                    id: 1,
                    name: name.into(),
                },
            );
            hello.origin_name = name.into();
            let packet = cipher.seal_batch(&tx.encode_link(&[hello]));
            ws.send(Message::Binary(packet.into())).await.unwrap();
            let bytes = ws.next().await.unwrap().unwrap().into_data();
            for frame in cipher.open_any(&bytes).unwrap() {
                rx.decode_envelope(&frame).unwrap();
            }
        }
        for forward in [true, false] {
            let (src, dst, rx, name) = if forward {
                (&mut a, &mut b, &mut rx_b, "a")
            } else {
                (&mut b, &mut a, &mut rx_a, "b")
            };
            let mut env = remote_debit(1);
            env.origin_name = name.into();
            let tx = if forward { &mut tx_a } else { &mut tx_b };
            let bytes = cipher.seal_batch(&tx.encode_link(&[env]));
            src.send(Message::Binary(bytes.into())).await.unwrap();
            let bytes = dst.next().await.unwrap().unwrap().into_data();
            let relayed = cipher
                .open_any(&bytes)
                .unwrap()
                .iter()
                .map(|f| rx.decode_envelope(f).unwrap())
                .last()
                .unwrap();
            assert_eq!(relayed.origin_name, name);
            assert!(matches!(relayed.payload, WirePayload::DebitResidual { .. }));
        }
        assert_eq!(
            state
                .read()
                .await
                .link_stats
                .keys()
                .filter(|k| k.starts_with("ws-in-"))
                .count(),
            2
        );
        a.close(None).await.unwrap();
        b.close(None).await.unwrap();
        while !state.read().await.link_stats.is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    server.abort();
    let _ = server.await;
}

#[test]
fn stronger_calibration_and_newer_snapshot_join_independently() {
    let a = TestDir::new();
    let b = TestDir::new();
    let mut left = a.boot();
    let mut right = b.boot();
    let older = remote_curve(21, 15, 175, 9);
    let newer = remote_curve(22, 16, 125, 4);
    for e in [&older, &newer] {
        left.ingest_remote_envelope(e, 1000.0);
    }
    for e in [&newer, &older] {
        right.ingest_remote_envelope(e, 1000.0);
    }
    assert_eq!(left.fitter, right.fitter);
    let p = &left.fitter.profiles["gpt-5"];
    assert_eq!(
        (p.step_count, p.kappa_ubp_per_ktok, p.kappa_weight),
        (16, 175, 9)
    );
}

#[test]
fn delayed_curve_retains_only_later_debit_samples_after_window_rollover() {
    let dir = TestDir::new();
    let mut st = dir.boot();
    for seq in (1..=600).filter(|&n| n != 500) {
        assert!(st.ingest_remote_envelope(&remote_debit(seq), 1000.0));
    }
    assert!(st.ingest_remote_envelope(&remote_curve(500, 499, 125, 3), 1000.0));
    assert_eq!(st.fitter.profiles["gpt-5"].step_count, 599);
}

#[test]
fn extreme_debits_remain_replayable_and_do_not_overflow_fitting() {
    let dir = TestDir::new();
    let mut st = dir.boot();
    for (seq, actual, pred) in [(1, i64::MAX, i64::MIN), (2, i64::MIN, i64::MAX)] {
        let mut e = remote_debit(seq);
        if let WirePayload::DebitResidual {
            actual_ubp,
            pred_ubp,
            elapsed_ds,
            equiv_out_tokens,
            ..
        } = &mut e.payload
        {
            *actual_ubp = actual;
            *pred_ubp = pred;
            *elapsed_ds = u32::MAX;
            *equiv_out_tokens = u64::MAX;
        }
        assert!(st.ingest_remote_envelope(&e, 1000.0));
    }
    st.store.flush_wal().unwrap();
    let fitter = st.fitter.clone();
    assert_eq!(fitter.profiles["gpt-5"].abs_residual_sum_ubp, u64::MAX);
    drop(st);
    assert_eq!(dir.boot().fitter, fitter);
}

#[tokio::test]
async fn anchor_curve_and_debit_permutations_train_once_across_compaction() {
    let pool = PoolCode::Codex;
    let mut debit = remote_debit(1);
    if let WirePayload::DebitResidual {
        equiv_out_tokens, ..
    } = &mut debit.payload
    {
        *equiv_out_tokens = 100_000;
    }
    debit.ts_ds = 10_100;
    let mut curve = remote_curve(2, 1, 132, 2);
    curve.ts_ds = 10_600;
    let mut anchor = envelope(
        3,
        WirePayload::AnchorResidual {
            pool,
            server_rem_ubp: 7_980_000,
            window_5h_ubp: -1,
            reset_ts_sec: 0,
            credits_x100: -1,
        },
    );
    anchor.ts_ds = 10_600;
    let messages = [debit, curve, anchor];
    for order in [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ] {
        let dir = TestDir::new();
        let mut st = dir.boot();
        let profile = |s: &NodeState| {
            let p = &s.fitter.profiles["gpt-5"];
            (
                p.kappa_ubp_per_ktok,
                p.kappa_weight,
                p.calibrated_until_ts_ds,
            )
        };
        assert_eq!(profile(&st), (95, 1, 0));
        st.record_anchor(reading(pool, 1000.0, 80.0), false, true);
        for i in order {
            assert!(st.ingest_remote_envelope(&messages[i], 1060.0));
        }
        assert_eq!(profile(&st), (132, 2, 10600), "{order:?}");
        assert_eq!(st.debits.len(), 1);
        compact(st).await;
        let mut st = dir.boot();
        assert_eq!(profile(&st), (132, 2, 10600));
        let mut old = remote_curve(4, 2, 200, 9);
        old.ts_ds = 10500;
        assert!(st.ingest_remote_envelope(&old, 1070.0));
        assert_eq!(profile(&st), (132, 2, 10600));
        let mut next = remote_curve(5, 3, 120, 1);
        next.ts_ds = 11000;
        assert!(st.ingest_remote_envelope(&next, 1100.0));
        assert_eq!(profile(&st), (120, 1, 11000));
    }
}

fn active_snapshot() -> MeshEnvelope {
    let mut e = envelope(
        2,
        WirePayload::FlightDelta {
            flights: vec![(PoolCode::Codex, 1, "gpt-5".into(), 9990, true)],
        },
    );
    e.incarnation = 10;
    e
}

#[tokio::test]
async fn positive_heartbeat_after_restart_cannot_refresh_old_flights_or_models() {
    let dir = TestDir::new();
    let state = Arc::new(RwLock::new(dir.boot()));
    let tx = broadcast::channel(8).0;
    let mut hb = envelope(
        1,
        WirePayload::Heartbeat {
            active_flights: 1,
            mode_code: 0,
            echo_seq: 0,
        },
    );
    hb.incarnation = 11;
    for env in [active_snapshot(), hb] {
        crate::mesh::handle_inbound_envelope(&state, &tx, "in", &env, 1, 1, 1, true, 1000.0).await;
        let st = state.read().await;
        let ls = &st.link_stats["in"];
        assert_eq!(ls.flight_source.as_ref().unwrap().1, env.incarnation);
        if env.incarnation == 10 {
            assert_eq!(st.remote_flights["remote"][0].incarnation, 10);
            assert_eq!(ls.models, "gpt-5");
        } else {
            assert!(!st.remote_flights.contains_key("remote"));
            assert!(ls.models.is_empty());
        }
    }
}

#[test]
fn stale_snapshots_cannot_evict_current_debit_window() {
    let dir = TestDir::new();
    let mut st = dir.boot();
    st.record_anchor(reading(PoolCode::Codex, 999.0, 80.0), false, true);
    let mut debit = remote_debit(1);
    debit.incarnation = 10;
    assert!(st.ingest_remote_envelope(&debit, 1000.0));
    let mut flight = active_snapshot();
    assert!(st.ingest_remote_envelope(&flight, 1000.0));
    for i in 6..10 {
        flight.incarnation = i;
        assert!(!st.ingest_remote_envelope(&flight, 1000.0));
    }
    assert!(!st.ingest_remote_envelope(&debit, 1000.0));
    assert_eq!(st.debits.len(), 1);
    assert_eq!(st.pools[0].rem_pct, Some(79.99));
    let d = st.dedup_table.get_mut("remote").unwrap();
    for i in 6..10 {
        assert!(d.check_and_mark(i, 2));
    }
    assert!(!d.check_and_mark(6, 3));
    assert!(!d.check_and_mark(10, 1));
}

#[tokio::test]
async fn shutdown_drains_active_http_and_persists_every_admitted_debit() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let dir = TestDir::new();
    let state = Arc::new(RwLock::new(dir.boot()));
    let (stop, shutdown) = tokio::sync::watch::channel(false);
    let ctx = ApiCtx {
        shutdown: shutdown.clone(),
        state: state.clone(),
        config_path: PathBuf::new(),
        config_generation: tokio::sync::watch::channel(1).0,
        probe_ready: tokio::sync::watch::channel(1).1,
        force_tx: mpsc::channel(1).0,
        relay_tx: broadcast::channel(8).0,
    };
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let mut workers = tokio::task::JoinSet::new();
    workers.spawn(crate::serve_http(
        listener,
        crate::api::build_router(ctx),
        shutdown.clone(),
    ));
    let mut http = tokio::net::TcpStream::connect(addr).await.unwrap();
    let body = serde_json::json!({"id":"late","d":[[1000,"c","gpt-5",1,15]]}).to_string();
    http.write_all(format!("POST /peer/push HTTP/1.1\r\nHost: {addr}\r\nContent-Length: {}\r\nExpect: 100-continue\r\nConnection: close\r\n\r\n",body.len()).as_bytes()).await.unwrap();
    let mut ack = [0; 25];
    tokio::time::timeout(std::time::Duration::from_secs(2), http.read_exact(&mut ack))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&ack, b"HTTP/1.1 100 Continue\r\n\r\n");

    let producer = state.clone();
    let (started, ready) = tokio::sync::oneshot::channel();
    workers.spawn(async move {
        let mut seq = 1;
        let mut started = Some(started);
        loop {
            let mut g = producer.write().await;
            if !g.ingest_remote_envelope(&remote_debit(seq), 1000.0) {
                assert!(g.shutting_down);
                break;
            }
            if let Some(sender) = started.take() {
                sender.send(()).unwrap();
            }
            seq += 1;
            drop(g);
            tokio::task::yield_now().await;
        }
    });
    ready.await.unwrap();
    let mut gate = shutdown.clone();
    let finish = async {
        gate.wait_for(|&closed| closed).await.unwrap();
        http.write_all(body.as_bytes()).await.unwrap();
        let mut response = String::new();
        http.read_to_string(&mut response).await.unwrap();
        assert!(response.contains("\"ok\":false"), "{response}");
    };
    let (result, ()) = tokio::join!(crate::shutdown_and_flush(&state, stop, workers), finish);
    result.unwrap();
    let mut g = state.write().await;
    let accepted = g.uncompacted_debits.clone();
    assert!(!accepted.is_empty());
    assert!(g.debits.iter().all(|d| d.origin_node == "remote"));
    g.record_local_debit(1001.0, PoolCode::Codex, "gpt-5", 10, 1.0, 500);
    g.record_anchor(reading(PoolCode::Codex, 1001.0, 80.0), true, true);
    assert!(!g.ingest_remote_envelope(&remote_curve(500, 1, 150, 4), 1001.0));
    assert_eq!(g.store.metrics.wal_records_buffered, 0);
    assert!(g.persisted_anchors.is_empty());
    drop(g);
    drop(state);
    assert_eq!(dir.boot().uncompacted_debits, accepted);
}

#[tokio::test]
async fn sender_stamps_anchor_time_on_curve_and_restores_local_frontier() {
    let dir = TestDir::new();
    let mut st = dir.boot();
    let pool = PoolCode::Codex;
    st.record_anchor(reading(pool, 1000.0, 80.0), true, true);
    st.record_local_debit(1010.0, pool, "gpt-5", 100_000, 10.0, 700);
    st.record_anchor(reading(pool, 1060.0, 79.8), true, true);
    let curve = st
        .outbound_queue
        .iter()
        .find(|e| matches!(e.payload, WirePayload::CurveCrdt { .. }))
        .unwrap();
    assert_eq!(curve.ts_ds, 10600);
    assert!(matches!(
        curve.payload,
        WirePayload::CurveCrdt {
            kappa_weight: 2,
            kappa_ubp_per_ktok: 132,
            ..
        }
    ));
    compact(st).await;
    let st = dir.boot();
    let p = &st.fitter.profiles["gpt-5"];
    assert_eq!(
        (
            p.calibrated_until_ts_ds,
            p.kappa_weight,
            p.kappa_ubp_per_ktok
        ),
        (10600, 2, 132)
    );
    assert_eq!(p.by_origin["local"].calibrated_until_ts_ds, 10600);
}
