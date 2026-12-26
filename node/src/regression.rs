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
        self.boot_as("local")
    }
    pub(crate) fn boot_as(&self, id: &str) -> NodeState {
        let config = NodeConfig {
            node_id: id.into(),
            display_name: id.into(),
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

pub(crate) fn reading(pool: PoolCode, ts_sec: f64, rem_pct: f64) -> AnchorRecord {
    AnchorRecord {
        relay_ttl: None,
        floor_only: false,
        source_version: None,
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

pub(crate) fn test_api(state: NodeState) -> ApiCtx {
    let (_stop, shutdown) = tokio::sync::watch::channel(false);
    ApiCtx {
        history_workers: Arc::new(tokio::sync::Semaphore::new(2)),
        shutdown,
        state: Arc::new(RwLock::new(state)),
        config_path: PathBuf::new(),
        config_generation: tokio::sync::watch::channel(1).0,
        probe_ready: tokio::sync::watch::channel(1).1,
        force_tx: mpsc::channel(1).0,
        relay_tx: broadcast::channel(1).0,
    }
}

pub(crate) async fn compact(state: NodeState) -> serde_json::Value {
    let result = post_compact_archive(State(test_api(state))).await.0;
    assert_eq!(result["ok"], true, "{result}");
    result
}

// Independent of arrival order, the fitter, and the incremental balance accumulator.
// Linked drops in these scenarios exactly match one debit at the initial price.
struct ReferencePool {
    rem_pct: f64,
    last_anchor_ts: f64,
    last_anchor_rem_pct: f64,
    cloud_bursts: Vec<crate::state::CloudBurst>,
}

impl ReferencePool {
    fn from_events(anchors: &[AnchorRecord], debits: &[crate::codec::ColumnarDebitRecord]) -> Self {
        use crate::fitting::UBP_PER_PCT;
        use crate::state::{CloudBurst, MIN_CLOUD_UBP};
        use std::cmp::Reverse;

        let tick = |a: &AnchorRecord| (a.ts_sec * 10.0).round() as i64;
        let balance = |a: &AnchorRecord| (a.rem_pct * UBP_PER_PCT as f64).round() as i64;
        let mut winners: Vec<_> = anchors.iter().collect();
        winners.sort_by_key(|a| {
            (
                tick(a),
                Reverse(a.reset_ts_sec),
                balance(a),
                Reverse(a.origin_node.as_str()),
            )
        });
        winners.dedup_by_key(|a| tick(a));
        let last = winners.last().unwrap();
        let pending: i64 = debits
            .iter()
            .filter(|d| d.ts_ds >= tick(last))
            .map(|d| d.actual_ubp)
            .sum();
        let mut cloud_bursts = Vec::new();
        for pair in winners.windows(2) {
            let (a, b) = (pair[0], pair[1]);
            let window = tick(a)..tick(b);
            let drop = balance(a) - balance(b);
            if drop >= MIN_CLOUD_UBP && !debits.iter().any(|d| window.contains(&d.ts_ds)) {
                cloud_bursts.push(CloudBurst {
                    window_start_ts: a.ts_sec,
                    t: b.ts_sec,
                    pool: b.pool,
                    delta_pct: drop as f64 / UBP_PER_PCT as f64,
                    duration_sec: (b.ts_sec - a.ts_sec).clamp(120.0, 1200.0),
                });
            }
        }
        Self {
            rem_pct: (balance(last) as f64 / UBP_PER_PCT as f64
                - pending as f64 / UBP_PER_PCT as f64)
                .clamp(0.0, 100.0),
            last_anchor_ts: last.ts_sec,
            last_anchor_rem_pct: last.rem_pct,
            cloud_bursts,
        }
    }

    fn check(&self, st: &NodeState, seed: u64) {
        let gauge = &st.pools[0];
        assert_eq!(gauge.rem_pct, Some(self.rem_pct), "seed {seed}");
        assert_eq!(gauge.last_anchor_ts, self.last_anchor_ts, "seed {seed}");
        assert_eq!(
            gauge.last_anchor_rem_pct,
            Some(self.last_anchor_rem_pct),
            "seed {seed}"
        );
        assert_eq!(st.cloud_bursts[0], self.cloud_bursts, "seed {seed}");
    }
}

#[tokio::test]
async fn seeded_pool_events_match_stateless_reference_before_and_after_compaction() {
    use rand::{rngs::StdRng, seq::SliceRandom, Rng, SeedableRng};

    enum Event<'a> {
        Anchor(&'a AnchorRecord),
        Debit(&'a crate::codec::ColumnarDebitRecord),
    }
    let pool = PoolCode::Codex;
    for seed in 0..256 {
        let mut rng = StdRng::seed_from_u64(seed);
        let mut anchors = Vec::new();
        let mut debits = Vec::new();
        let (mut tick, mut rem, mut cycle_idx) = (10_000_i64, 6_000_000, 1);
        let reset_only = seed % 8 == 0;
        let count = rng.gen_range(4..=12);
        for i in 0..=count {
            let mut a = reading(pool, tick as f64 / 10.0, rem as f64 / 100_000.0);
            a.reset_ts_sec = cycle_idx * 18_000;
            anchors.push(a.clone());
            if i == count || rng.gen_bool(0.5) {
                a.ts_sec += 0.03;
                a.origin_node = "alternate".into();
                match rng.gen_range(0..3) {
                    0 => a.rem_pct += 0.1,
                    1 => {
                        a.reset_ts_sec -= 1;
                        a.rem_pct -= 0.1;
                    }
                    _ => {}
                }
                anchors.push(a);
            }
            let span = rng.gen_range(500..=1800);
            if i == count || rng.gen_bool(0.5) {
                let offset = *[0, 1, span - 1, span / 2].choose(&mut rng).unwrap();
                let ktok = rng.gen_range(100..=500);
                let mut d = synthetic_debit((tick + offset) as f64 / 10.0, pool, ktok * 95);
                d.equiv_out_tokens = ktok as u64 * 1000;
                if i == count {
                    // Include multiple pending debits, including exact ties at the final tick.
                    for _ in 0..rng.gen_range(0..=3) {
                        let mut pending = d.clone();
                        pending.ts_ds = tick;
                        debits.push(pending);
                    }
                }
                debits.push(d);
                rem -= ktok * 95;
            } else {
                rem -= [24_999, 25_000, 30_000, 55_000].choose(&mut rng).unwrap();
            }
            if reset_only || rng.gen_bool(0.2) {
                cycle_idx += 1;
                rem = 6_000_000 + cycle_idx * 200_000;
            }
            tick += span;
        }

        let expected = ReferencePool::from_events(&anchors, &debits);
        for shuffled in [false, true] {
            let dir = TestDir::new();
            let mut st = dir.boot();
            // Older ticks cannot reopen committed calibration windows. Keep the
            // winning boundaries causal, freely delaying debits and losing ties.
            // Reset-only streams also allow completely shuffled winning ticks.
            let mut order: Vec<_> = anchors
                .iter()
                .map(|a| {
                    let tick = (a.ts_sec * 10.0).round() as i64;
                    let delay = if shuffled && a.origin_node == "alternate" {
                        *[-1, 1, 3000].choose(&mut rng).unwrap()
                    } else {
                        0
                    };
                    (tick + delay, Event::Anchor(a))
                })
                .collect();
            order.extend(debits.iter().map(|d| {
                let delivery = if shuffled {
                    rng.gen_range(9000..=tick + 3000)
                } else {
                    d.ts_ds
                };
                (delivery, Event::Debit(d))
            }));
            if shuffled && reset_only {
                order.shuffle(&mut rng);
            } else {
                order.sort_by_key(|e| e.0);
            }
            for (_, event) in order {
                match event {
                    Event::Anchor(a) => {
                        st.record_anchor(a.clone(), false, true);
                    }
                    Event::Debit(d) => {
                        st.record_debit("local", "gpt-5", d.clone()).unwrap();
                    }
                }
            }
            expected.check(&st, seed);
            if shuffled && seed % 13 == 0 {
                compact(st).await;
                let cold = dir.boot();
                assert!(cold.uncompacted_debits.is_empty());
                expected.check(&cold, seed);
            }
        }
    }
}

#[tokio::test]
async fn same_decisecond_balance_converges_regardless_of_arrival_order_and_compaction() {
    let pool = PoolCode::Codex;
    for ts in [1000.039, 1000.061] {
        for anchor_first in [true, false] {
            let dir = TestDir::new();
            let mut st = dir.boot();
            let anchor = |st: &mut NodeState| st.record_anchor(reading(pool, ts, 80.0), true, true);
            let debit =
                |st: &mut NodeState| st.record_local_debit(ts, pool, "gpt-5", 100_000, 10.0, 700);
            if anchor_first {
                anchor(&mut st);
                debit(&mut st);
            } else {
                debit(&mut st);
                anchor(&mut st);
            }
            let check = |st: &NodeState| {
                assert_eq!(st.pools[0].last_anchor_ts, ts);
                assert_eq!(st.pools[0].rem_pct, Some(79.905));
                let history = st
                    .history_snapshot(0.0, 1001.0)
                    .build_history_json()
                    .unwrap();
                let point = &history["series"][0];
                assert_eq!(point["codex_server_pct"], 80.0);
                assert_eq!(point["codex_smooth_pct"], 79.905);
            };
            check(&st);
            compact(st).await;
            check(&dir.boot());
        }
    }
}

fn wire_anchor(origin: &str, seq: u64, ts_ds: i64, server_rem_ubp: i64) -> MeshEnvelope {
    let mut a = envelope(
        seq,
        WirePayload::AnchorResidual {
            pool: PoolCode::Codex,
            server_rem_ubp,
            window_5h_ubp: -1,
            reset_ts_sec: 0,
            credits_x100: -1,
        },
    );
    a.origin_name = origin.to_owned();
    a.ts_ds = ts_ds;
    a
}

#[tokio::test]
async fn every_wire_arrival_permutation_converges_before_and_after_compaction() {
    let mut earlier = remote_debit(1);
    earlier.ts_ds -= 1;
    let mut later = remote_debit(3);
    later.ts_ds += 1;
    let events = [
        wire_anchor("first", 1, 9_998, 6_000_000),
        wire_anchor("first", 2, 10_000, 8_000_000),
        wire_anchor("second", 1, 10_000, 9_000_000),
        earlier,
        remote_debit(2),
        later,
    ];
    // Factoradic enumeration covers all 6! orders without a random seed.
    for permutation in 0..720 {
        let dir = TestDir::new();
        let peer = format!("peer-{permutation}");
        let mut st = dir.boot_as(&peer);
        let mut indices = [0, 1, 2, 3, 4, 5];
        let mut n = permutation;
        for i in (1..indices.len()).rev() {
            indices.swap(i, n % (i + 1));
            n /= i + 1;
        }
        for i in indices {
            st.ingest_remote_envelope(&events[i], 1001.0);
        }
        let check = |s: &NodeState| {
            assert_eq!(
                s.pools[0].rem_pct.unwrap().to_bits(),
                79.98_f64.to_bits(),
                "{indices:?}"
            );
            assert_eq!(s.debits.len(), 3);
        };
        check(&st);
        compact(st).await;
        check(&dir.boot_as(&peer));
    }
}

#[tokio::test]
async fn reset_and_equal_balance_permutations_choose_the_entire_winning_sample() {
    for reset in [false, true] {
        let sample = |origin: &str, rem, cycle, window, credits| {
            let mut env = wire_anchor(origin, 1, 10_000, rem);
            env.payload = WirePayload::AnchorResidual {
                pool: PoolCode::Codex,
                server_rem_ubp: rem,
                reset_ts_sec: cycle,
                window_5h_ubp: window,
                credits_x100: credits,
            };
            env
        };
        let winner = if reset { "alpha" } else { "zulu" };
        let loser = if reset { "zulu" } else { "alpha" };
        let events = [
            sample(
                loser,
                if reset { 1_000_000 } else { 10_000_000 },
                if reset { 1000 } else { 2000 },
                2_000_000,
                500,
            ),
            sample(winner, 10_000_000, 2000, 8_250_000, 125),
        ];
        for order in [[0, 1], [1, 0]] {
            let dir = TestDir::new();
            let mut st = dir.boot();
            for i in order {
                st.ingest_remote_envelope(&events[i], 1000.0);
            }
            let duplicate = sample(winner, 10_000_000, 2000, -1, -1);
            assert!(!st.ingest_remote_envelope(
                &MeshEnvelope {
                    seq: 2,
                    ..duplicate
                },
                1001.0
            ));
            let check = |s: &NodeState| {
                let g = &s.pools[0];
                assert_eq!(g.rem_pct, Some(100.0));
                assert_eq!(g.last_anchor_origin, winner);
                assert_eq!((g.reset_ts_sec, g.server_rem_int), (2000, Some(100.0)));
                assert_eq!((g.credits, g.window_5h_pct), (Some(1.25), Some(82.5)));
                assert!(s.has_fresh_anchor_lease(PoolCode::Codex, 1001.0));
                let h = s
                    .history_snapshot(0.0, 1001.0)
                    .build_history_json()
                    .unwrap();
                assert_eq!(h["series"][0]["codex_server_pct"], 100.0);
            };
            check(&st);
            compact(st).await;
            check(&dir.boot());
        }
    }
}

#[tokio::test]
async fn stale_higher_version_survives_pruning_without_replacing_reconnect_anchor() {
    let dir = TestDir::new();
    let mut st = dir.boot();
    let mut winner = wire_anchor("peer", 4, 10_000, 8_000_000);
    winner.ttl = 6;
    assert!(st.ingest_remote_envelope(&winner, 1000.0));
    assert!(!st.ingest_remote_envelope(&wire_anchor("peer", 9, 9_990, 5_000_000), 1001.0));
    // Force an anchor-only rewrite with both peer records outside the retention window.
    for t in [1000., 1010., 1020., 1030., 1_500_000.] {
        st.record_anchor(reading(PoolCode::Gemini, t, 50.0), true, true);
    }
    let check = |s: &NodeState| {
        assert_eq!(s.pools[0].rem_pct, Some(80.0));
        let cached = s.ws_anchors[0].as_ref().unwrap();
        assert_eq!(cached.origin_name, "peer");
        assert_eq!(
            (cached.incarnation, cached.seq, cached.ttl, cached.ts_ds),
            (3, 4, 5, 10_000)
        );
        assert!(s.outbound_queue.iter().all(|e| e.origin_name == "local"));
    };
    check(&st);
    let before = st.persisted_anchors.len();
    compact(st).await;
    let mut st = dir.boot();
    assert!(st.persisted_anchors.len() < before);
    check(&st);
    for seq in [8, 9] {
        assert!(!st.ingest_remote_envelope(&wire_anchor("peer", seq, 10_200, 1_000_000), 1020.0));
    }
    check(&st);
}

#[test]
fn codex_late_loser_preserves_remote_version_floor_across_restart() {
    let dir = TestDir::new();
    let mut st = dir.boot();
    assert!(st.record_anchor(reading(PoolCode::Codex, 1010., 80.), false, true));
    assert!(st.record_anchor(reading(PoolCode::Codex, 1020., 82.), false, true));
    assert!(!st.ingest_remote_envelope(&wire_anchor("peer", 9, 10_100, 8_100_000), 1021.));
    let stale = wire_anchor("peer", 8, 10_300, 7_000_000);
    let check = |st: &mut NodeState| {
        assert!(!st.ingest_remote_envelope(&stale, 1030.));
        assert_eq!(st.pools[0].last_anchor_ts, 1020.);
        assert_eq!(st.pools[0].rem_pct, Some(80.));
        let floor = st.persisted_anchors.last().unwrap();
        assert!(floor.floor_only);
        assert_eq!(floor.source_version, Some((3, 9)));
    };
    check(&mut st);
    st.store.flush_wal().unwrap();
    drop(st);
    check(&mut dir.boot());
}

#[tokio::test]
async fn same_origin_reordered_tie_keeps_winner_and_highest_version() {
    for order in [[0, 1], [1, 0]] {
        let dir = TestDir::new();
        let mut st = dir.boot();
        let events = [
            wire_anchor("source", 1, 10_000, 7_000_000),
            wire_anchor("source", 2, 10_000, 8_000_000),
        ];
        for i in order {
            st.ingest_remote_envelope(&events[i], 1001.0);
        }
        st.record_local_debit(1000.0, PoolCode::Codex, "gpt-5", 100_000, 10.0, 700);
        assert_eq!(st.pools[0].rem_pct, Some(69.905));
        compact(st).await;
        let mut st = dir.boot();
        assert_eq!(st.pools[0].rem_pct, Some(69.905));
        assert!(!st.ingest_remote_envelope(&events[1], 1001.0));
    }
}

#[tokio::test]
async fn reconnect_anchor_with_new_sequence_preserves_same_decisecond_debit() {
    let source = TestDir::new();
    let receiver = TestDir::new();
    let mut sender = source.boot();
    let mut peer = receiver.boot_as("peer");
    let pool = PoolCode::Codex;
    sender.record_anchor(reading(pool, 1000.039, 80.0), true, true);
    sender.record_local_debit(1000.039, pool, "gpt-5", 100_000, 10.0, 700);
    let original = sender.outbound_queue.front().unwrap().clone();
    for env in &sender.outbound_queue {
        assert!(peer.ingest_remote_envelope(env, 1000.1));
    }
    assert_eq!(peer.pools[0].rem_pct, Some(79.905));
    compact(sender).await;
    let restored = source.boot();
    let mut replay = restored.ws_anchors[0].clone().unwrap();
    assert_eq!(
        (
            &replay.origin_name,
            replay.incarnation,
            replay.seq,
            replay.ts_ds
        ),
        (
            &original.origin_name,
            original.incarnation,
            original.seq,
            original.ts_ds
        )
    );
    assert!(!peer.ingest_remote_envelope(&replay, 1001.0));
    // Older WS servers could reissue the same reading under a fresh sequence.
    replay.seq += 100;
    assert!(!peer.ingest_remote_envelope(&replay, 1001.0));
    assert_eq!(peer.pools[0].rem_pct, Some(79.905));
    compact(peer).await;
    assert_eq!(receiver.boot_as("peer").pools[0].rem_pct, Some(79.905));
}

#[tokio::test]
async fn remote_anchor_versions_protect_same_decisecond_debit_across_restart() {
    let anchor = |pool, seq, server_rem_ubp| {
        envelope(
            seq,
            WirePayload::AnchorResidual {
                pool,
                server_rem_ubp,
                window_5h_ubp: -1,
                reset_ts_sec: 0,
                credits_x100: -1,
            },
        )
    };
    let pool = PoolCode::Codex;
    let original = anchor(pool, 10, 8_000_000);
    let older = anchor(pool, 5, 8_200_000);
    for compact_first in [false, true] {
        let dir = TestDir::new();
        let mut st = dir.boot();
        assert!(st.ingest_remote_envelope(&original, 1000.0));
        st.record_local_debit(1000.0, pool, "gpt-5", 100_000, 10.0, 700);
        assert_eq!(st.pools[0].rem_pct, Some(79.905));
        if compact_first {
            compact(st).await;
        } else {
            st.store.flush_wal().unwrap();
            drop(st);
        }
        let mut st = dir.boot();
        assert_eq!(st.pools[0].rem_pct, Some(79.905));
        let mut prior_incarnation = anchor(pool, 100, 8_200_000);
        prior_incarnation.incarnation -= 1;
        for replay in [&older, &original, &prior_incarnation] {
            assert!(!st.ingest_remote_envelope(replay, 1001.0));
            assert_eq!(st.pools[0].rem_pct, Some(79.905));
        }
        assert_eq!(st.persisted_anchors.len(), 1);
        assert_eq!(st.persisted_anchors[0].source_version, Some((3, 10)));
        assert!(!st.ingest_remote_envelope(&remote_debit(10), 1001.0));
        assert!(st.ingest_remote_envelope(&anchor(PoolCode::Gemini, 6, 7_000_000), 1001.0));
        // An intervening origin must neither inherit nor replace the first origin's floor.
        let mut other = anchor(pool, 1, 8_000_000);
        other.origin_name = "other".into();
        assert!(!st.ingest_remote_envelope(&other, 1001.0));
        assert!(!st.ingest_remote_envelope(&older, 1001.0));
        assert_eq!(st.pools[0].rem_pct, Some(79.905));
        assert!(st.ingest_remote_envelope(&anchor(pool, 11, 7_900_000), 1001.0));
        assert_eq!(st.pools[0].rem_pct, Some(78.905));
        let mut restarted = anchor(pool, 1, 7_800_000);
        restarted.incarnation += 1;
        assert!(st.ingest_remote_envelope(&restarted, 1001.0));
        assert_eq!(st.pools[0].rem_pct, Some(77.905));
    }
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
    assert_eq!(st.pools[0].rem_pct, Some(79.98));
    let fitter = st.fitter.clone();
    let anchors = st.persisted_anchors.clone();
    assert_eq!(anchors.len(), 2);
    assert_eq!(compact(st).await["block"]["records"], 1);
    let restored = dir.boot();
    assert_eq!(restored.pools[0].rem_pct, Some(79.98));
    assert_eq!(restored.fitter, fitter);
    assert_eq!(restored.persisted_anchors, anchors);
    assert!(restored.uncompacted_debits.is_empty());
    assert!(compact(restored).await["block"].is_null());
}

fn codex_debit(st: &mut NodeState, t: f64, ubp: i64) {
    st.record_debit("local", "model", synthetic_debit(t, PoolCode::Codex, ubp))
        .unwrap();
}

fn codex_series(st: &NodeState, hours: f64, now: f64) -> Vec<(f64, f64, f64, bool)> {
    let h = st
        .history_snapshot(hours, now)
        .build_history_json()
        .unwrap();
    h["series"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| {
            (
                p["t"].as_f64().unwrap(),
                p["codex_server_pct"].as_f64().unwrap(),
                p["codex_smooth_pct"].as_f64().unwrap(),
                p["kind"] == "server_step",
            )
        })
        .collect()
}

#[tokio::test]
async fn codex_stale_rollouts_never_raise_the_gauge_or_history() {
    let dir = TestDir::new();
    let mut st = dir.boot();
    for (t, raw, floor) in [
        (1000., 80., 80.),
        (1010., 82., 80.),
        (1020., 80., 80.),
        (1030., 78., 78.),
        (1040., 79., 78.),
        (1050., 78., 78.),
    ] {
        assert!(st.record_anchor(reading(PoolCode::Codex, t, raw), false, true));
        let gauge = &st.pools[0];
        assert_eq!(gauge.rem_pct, Some(floor));
        assert_eq!(gauge.last_anchor_rem_pct, Some(floor));
        assert_eq!(gauge.server_rem_int, Some(floor));
        assert_eq!(gauge.last_anchor_ts, t);
        assert_eq!(codex_series(&st, 0., t).last().unwrap().2, floor);
    }
    let expected = [(1000., 80., 80., true), (1030., 78., 78., true)];
    assert_eq!(codex_series(&st, 0., 1060.), expected);
    compact(st).await;
    let st = dir.boot();
    assert_eq!(st.pools[0].rem_pct, Some(78.));
    assert_eq!(st.pools[0].server_rem_int, Some(78.));
    assert_eq!(codex_series(&st, 0., 1060.), expected);
}

#[tokio::test]
async fn codex_late_floor_converges_across_peers_and_restart() {
    for source in ["peer1", "peer2"] {
        let lower = wire_anchor(source, 1, 10_100, 8_000_000);
        let mut latest = wire_anchor("peer1", 2, 10_200, 8_200_000);
        latest.payload = WirePayload::AnchorResidual {
            pool: PoolCode::Codex,
            server_rem_ubp: 8_200_000,
            reset_ts_sec: 5000,
            window_5h_ubp: 5_500_000,
            credits_x100: 125,
        };
        for order in [[&lower, &latest], [&latest, &lower]] {
            let dir = TestDir::new();
            let mut st = dir.boot();
            st.record_anchor(reading(PoolCode::Codex, 1000., 82.), false, true);
            for event in order {
                assert!(st.ingest_remote_envelope(event, 1021.));
            }
            let check = |st: &mut NodeState| {
                assert!(!st.ingest_remote_envelope(&lower, 1022.));
                assert!(!st.ingest_remote_envelope(&latest, 1022.));
                assert_eq!(st.persisted_anchors.len(), 3);
                assert!(st.persisted_anchors.iter().all(|a| !a.floor_only));
                let g = &st.pools[0];
                assert_eq!(g.last_anchor_ts, 1020.);
                assert_eq!(g.last_anchor_origin, "peer1");
                assert_eq!(g.reset_ts_sec, 5000);
                assert_eq!((g.credits, g.window_5h_pct), (Some(1.25), Some(55.)));
                assert_eq!(g.server_rem_int, Some(80.));
                assert_eq!(g.last_anchor_rem_pct, Some(80.));
                assert_eq!(g.rem_pct, Some(80.));
                assert_eq!(
                    codex_series(st, 0., 1022.),
                    [(1000., 82., 82., true), (1010., 80., 80., true)]
                );
            };
            check(&mut st);
            compact(st).await;
            let mut st = dir.boot();
            check(&mut st);
            codex_debit(&mut st, 1015., 150_000);
            assert_eq!(st.pools[0].rem_pct, Some(78.5));
            let mut replacement = latest.clone();
            replacement.origin_name = "peer3".into();
            if let WirePayload::AnchorResidual { server_rem_ubp, .. } = &mut replacement.payload {
                *server_rem_ubp = 8_100_000;
            }
            assert!(st.ingest_remote_envelope(&replacement, 1023.));
            assert_eq!(st.pools[0].last_anchor_origin, "peer3");
        }
    }
}

#[tokio::test]
async fn codex_late_reset_survives_age_pruning_and_restart() {
    let dir = TestDir::new();
    let mut st = dir.boot();
    for t in [1000., 1010., 1020.] {
        assert!(st.record_anchor(reading(PoolCode::Codex, t, 80.), false, true));
    }
    assert!(st.record_anchor(reading(PoolCode::Codex, 1005., 74.), false, true));
    codex_debit(&mut st, 1015., 150_000);
    assert_eq!(st.pools[0].rem_pct, Some(79.01));
    assert!(st.record_anchor(reading(PoolCode::Gemini, 1_500_000., 80.), false, true));
    compact(st).await;
    assert_eq!(dir.boot().pools[0].rem_pct, Some(79.01));
}

#[tokio::test]
async fn codex_late_drop_does_not_create_cloud_burn_after_age_pruning_and_restart() {
    let dir = TestDir::new();
    let mut st = dir.boot();
    for (t, rem) in [
        (1000., 80.),
        (1200., 80.),
        (1100., 74.),
        (1150., 80.),
        (1300., 80.),
    ] {
        assert!(st.record_anchor(reading(PoolCode::Codex, t, rem), false, true));
    }
    assert!(st.record_anchor(reading(PoolCode::Gemini, 1_500_000., 80.), false, true));
    assert!(st.cloud_bursts[0].is_empty());
    let bursts = st.cloud_bursts.clone();
    let fitter = st.fitter.clone();
    let rem_pct = st.pools[0].rem_pct;
    compact(st).await;
    let replay = dir.boot();
    assert_eq!(replay.cloud_bursts, bursts);
    assert_eq!(replay.fitter, fitter);
    assert_eq!(replay.pools[0].rem_pct, rem_pct);
}

#[tokio::test]
async fn codex_late_opening_recovers_only_its_own_plateau_debits() {
    let dir = TestDir::new();
    let mut st = dir.boot();
    codex_debit(&mut st, 1005., 20_000);
    codex_debit(&mut st, 1015., 150_000);
    st.record_anchor(reading(PoolCode::Codex, 1020., 82.), false, true);
    compact(st).await;
    let mut st = dir.boot();
    codex_debit(&mut st, 1018., 10_000);
    assert!(st.record_anchor(reading(PoolCode::Codex, 1010., 80.), false, true));
    let check = |st: &NodeState| {
        assert_eq!(st.pools[0].rem_pct, Some(78.4));
        assert_eq!(
            codex_series(st, 10. / 3600., 1020.),
            [
                (1010., 80., 80., true),
                (1015., 80., 78.5, false),
                (1018., 80., 78.4, false),
            ]
        );
    };
    check(&st);
    compact(st).await;
    let mut st = dir.boot();
    st.series.clear();
    st.debits.clear();
    check(&st);
    st.record_anchor(reading(PoolCode::Codex, 1030., 80.), false, true);
    assert_eq!(st.pools[0].rem_pct, Some(79.01));
}

#[tokio::test]
async fn codex_plateau_glides_to_the_cap_and_survives_archive_only_history() {
    let dir = TestDir::new();
    let mut st = dir.boot();
    let pool = PoolCode::Codex;
    st.record_anchor(reading(pool, 1000., 80.), false, true);
    let mut expected = vec![(1000., 80., 80., true)];
    for (i, balance) in [79.85, 79.70, 79.55, 79.40, 79.25, 79.10, 79.01, 79.01]
        .into_iter()
        .enumerate()
    {
        let t = 1010. + i as f64 * 10.;
        codex_debit(&mut st, t - 1., 15_000);
        st.record_anchor(reading(pool, t, 80.), false, true);
        assert_eq!(st.pools[0].rem_pct, Some(balance));
        assert_eq!(st.pools[0].server_rem_int, Some(80.));
        expected.push((t - 1., 80., balance, false));
    }
    assert_eq!(codex_series(&st, 0., 1080.), expected);
    st.record_anchor(reading(pool, 1100., 79.), false, true);
    expected.push((1100., 79., 79., true));
    let check = |st: &NodeState| {
        assert_eq!(st.pools[0].rem_pct, Some(79.));
        assert_eq!(codex_series(st, 0., 1100.), expected);
    };
    check(&st);
    compact(st).await;
    let mut st = dir.boot();
    check(&st);
    st.series.clear();
    st.debits.clear();
    assert!(st.uncompacted_debits.is_empty());
    check(&st);
}

#[test]
fn codex_offline_and_same_tick_burn_is_uncapped_until_confirmed() {
    let dir = TestDir::new();
    let mut st = dir.boot();
    let pool = PoolCode::Codex;
    st.record_anchor(reading(pool, 1000., 80.), false, true);
    codex_debit(&mut st, 1010., 150_000);
    assert_eq!(st.pools[0].rem_pct, Some(78.5));
    st.record_anchor(reading(pool, 1020., 82.), false, true);
    assert_eq!(st.pools[0].rem_pct, Some(78.5));
    assert_eq!(codex_series(&st, 0., 1020.).last().unwrap().2, 78.5);
    st.record_anchor(reading(pool, 1020., 80.), false, true);
    assert_eq!(st.pools[0].rem_pct, Some(79.01));
    codex_debit(&mut st, 1020., 20_000);
    codex_debit(&mut st, 1030., 140_000);
    assert_eq!(st.pools[0].rem_pct, Some(77.41));
    assert_eq!(
        codex_series(&st, 0., 1030.),
        [
            (1000., 80., 80., true),
            (1010., 80., 79.01, false),
            (1020., 80., 78.81, false),
            (1030., 80., 77.41, false),
        ]
    );
}

#[test]
fn codex_rates_and_uncertainty_use_only_effective_plateau_burn() {
    let dir = TestDir::new();
    let mut st = dir.boot();
    let pool = PoolCode::Codex;
    let now = 30_000.;
    st.record_anchor(reading(pool, now - 21_600., 80.), false, true);
    codex_debit(&mut st, now - 20., 180_000);
    st.record_anchor(reading(pool, now - 10., 80.), false, true);
    codex_debit(&mut st, now - 5., 5000);
    let stats = &mut st.fitter.anchor_validation[pool as usize];
    stats.windows = 1;
    stats.recent_rel_err_permille.push_back(500);
    let live = &st.build_live_json(now)["codex"];
    assert_eq!(live["rem_pct"], 78.96);
    assert_eq!(live["est_uncertainty_pct"], 0.52);
    assert!((live["rate_6h"].as_f64().unwrap() - 1.04 / 6.).abs() < 1e-9);
}

#[test]
fn codex_six_hour_rate_excludes_opening_plateau_burn() {
    let dir = TestDir::new();
    let mut st = dir.boot();
    let now = 30_000.;
    let start = now - 21_600.;
    let poll =
        |st: &mut NodeState, t| st.record_anchor(reading(PoolCode::Codex, t, 80.), false, true);
    poll(&mut st, start - 300.);
    codex_debit(&mut st, start - 200., 150_000);
    for t in [start - 100., start + 60., now - 10.] {
        poll(&mut st, t);
    }
    assert_eq!(st.pools[0].rem_pct, Some(79.01));
    assert_eq!(st.build_live_json(now)["codex"]["rate_6h"], 0.);
    codex_debit(&mut st, now - 5., 30_000);
    let rate = st.build_live_json(now)["codex"]["rate_6h"]
        .as_f64()
        .unwrap();
    assert!((rate - 0.05).abs() < 1e-9);
}

#[test]
fn agy_unchanged_polls_reconcile_debits_and_refunds_can_raise_balances() {
    let dir = TestDir::new();
    let mut st = dir.boot();
    for pool in [PoolCode::Gemini, PoolCode::Claude] {
        let i = pool as usize;
        st.record_anchor(reading(pool, 1000., 80.25), false, true);
        st.record_debit("local", "model", synthetic_debit(1001., pool, 50_000))
            .unwrap();
        assert_eq!(st.pools[i].rem_pct, Some(79.75));
        st.record_anchor(reading(pool, 1010., 80.25), false, true);
        assert_eq!(st.pools[i].rem_pct, Some(80.25));
        st.record_anchor(reading(pool, 1020., 81.75), false, true);
        assert_eq!(st.pools[i].rem_pct, Some(81.75));
    }
    let h = st.history_snapshot(0., 1020.).build_history_json().unwrap();
    let last = h["series"].as_array().unwrap().last().unwrap();
    assert_eq!(last["gemini_weekly_pct"], 81.75);
    assert_eq!(last["claude_weekly_pct"], 81.75);
}

#[test]
fn codex_steps_restart_on_reset_advance_quota_jump_and_near_full() {
    let dir = TestDir::new();
    let mut st = dir.boot();
    let mut expected = Vec::new();
    for (t, rem, reset) in [
        (1000., 90., 5000),
        (1020., 92., 5301),
        (1040., 97., 5301),
        (1060., 99.5, 5301),
        (1080., 99.5, 5602),
    ] {
        st.record_anchor(
            AnchorRecord {
                reset_ts_sec: reset,
                ..reading(PoolCode::Codex, t, rem)
            },
            false,
            true,
        );
        assert_eq!(st.pools[0].rem_pct, Some(rem));
        assert_eq!(st.pools[0].server_rem_int, Some(rem.round()));
        expected.push((t, rem.round(), rem, true));
        codex_debit(&mut st, t + 1., 10_000);
        expected.push((t + 1., rem.round(), rem - 0.1, false));
    }
    assert_eq!(codex_series(&st, 0., 1100.), expected);
}

#[tokio::test]
async fn codex_same_tick_winners_restore_the_plateau_in_every_debit_order() {
    for (losing, winning, reset) in [(79., 80., 5001), (82., 81., 5000), (82., 79., 5000)] {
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
            let sample = |t, rem, reset, origin: &str| AnchorRecord {
                reset_ts_sec: reset,
                origin_node: origin.into(),
                ..reading(PoolCode::Codex, t, rem)
            };
            st.record_anchor(sample(1000., 80., 5000, "local"), false, true);
            codex_debit(&mut st, 1002., 10_000);
            for event in order {
                match event {
                    0 => {
                        st.record_anchor(sample(1010., losing, 5000, "z"), false, true);
                    }
                    1 => {
                        st.record_anchor(sample(1010., winning, reset, "a"), false, true);
                    }
                    _ => codex_debit(&mut st, 1005., 20_000),
                }
            }
            let check = |st: &NodeState| {
                let gauge = &st.pools[0];
                assert_eq!(gauge.last_anchor_origin, "a");
                let mut expected = vec![
                    (1000., 80., 80., true),
                    (1002., 80., 79.9, false),
                    (1005., 80., 79.7, false),
                ];
                if winning == 79. {
                    expected.push((1010., 79., 79., true));
                }
                assert_eq!(gauge.rem_pct, Some(expected.last().unwrap().2));
                assert_eq!(codex_series(st, 0., 1020.), expected);
            };
            check(&st);
            compact(st).await;
            check(&dir.boot());
        }
    }
}

#[tokio::test]
async fn codex_window_inherits_pre_context_floor_and_earlier_debits() {
    let dir = TestDir::new();
    let mut st = dir.boot();
    let pool = PoolCode::Codex;
    let left = 20_000.;
    st.record_anchor(reading(pool, left - 10_800., 80.), false, true);
    codex_debit(&mut st, left - 10_000., 25_000);
    st.record_anchor(reading(pool, left - 8000., 82.), false, true);
    codex_debit(&mut st, left - 50., 15_000);
    st.record_anchor(reading(pool, left + 10., 81.), false, true);
    st.record_anchor(reading(PoolCode::Gemini, left + 20., 64.25), false, true);
    codex_debit(&mut st, left + 30., 5000);
    let check = |st: &NodeState| {
        assert_eq!(
            codex_series(st, 1., left + 3600.),
            [
                (left, 80., 79.6, false),
                (left + 20., 80., 79.6, false),
                (left + 30., 80., 79.55, false),
            ]
        );
    };
    check(&st);
    compact(st).await;
    let mut st = dir.boot();
    st.series.clear();
    st.debits.clear();
    check(&st);
}

#[test]
fn codex_pre_context_floor_suppresses_phantom_cloud_drop() {
    let dir = TestDir::new();
    let mut st = dir.boot();
    let left = 20_000.;
    for (t, raw) in [
        (left - 10_800., 80.),
        (left - 8000., 82.),
        (left + 10., 81.),
    ] {
        st.record_anchor(reading(PoolCode::Codex, t, raw), false, true);
    }
    let h = st
        .history_snapshot(1., left + 3600.)
        .build_history_json()
        .unwrap();
    assert_eq!(h["series"][0]["codex_server_pct"], 80.);
    assert!(h["bucket_events"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn pruning_idle_polls_preserves_exact_calibration_validation_and_gauge() {
    for early_drop in [false, true] {
        let dir = TestDir::new();
        let mut st = dir.boot();
        let pool = PoolCode::Codex;
        st.record_anchor(reading(pool, 1000.0, 80.0), true, true);
        st.record_local_debit(1010.0, pool, "gpt-5", 100_000, 10.0, 700);
        if early_drop {
            // The unchanged 1060 poll is the first eligible calibration boundary.
            st.record_anchor(reading(pool, 1020.0, 79.8), true, true);
        }
        for t in [1060., 1070., 1080., 1090., 1100.] {
            st.record_anchor(reading(pool, t, 79.8), true, true);
        }
        for day in 1..=16 {
            st.record_anchor(
                reading(pool, 1100.0 + day as f64 * 86400.0, 79.8),
                true,
                true,
            );
        }
        let fitter = st.fitter.clone();
        assert_eq!(fitter.profiles["gpt-5"].kappa_ubp_per_ktok, 132);
        assert_eq!(fitter.profiles["gpt-5"].status, "calibrating");
        assert_eq!(fitter.anchor_validation[0].windows, 1);
        let gauge = serde_json::to_value(&st.pools[0]).unwrap();
        let count = st.persisted_anchors.len();
        compact(st).await;
        let restored = dir.boot();
        assert!(restored.persisted_anchors.len() < count);
        assert!(restored
            .persisted_anchors
            .iter()
            .any(|a| a.ts_sec == 1060.0));
        assert!(!restored
            .persisted_anchors
            .iter()
            .any(|a| a.ts_sec == 1080.0));
        assert_eq!(restored.fitter, fitter);
        assert_eq!(serde_json::to_value(&restored.pools[0]).unwrap(), gauge);
    }
}

#[tokio::test]
async fn old_poll_changes_and_debit_acknowledgements_survive_repeated_pruning() {
    let dir = TestDir::new();
    let mut st = dir.boot();
    let pool = PoolCode::Codex;
    let mut a = reading(pool, 1000.0, 80.0);
    for i in 0..12 {
        a.ts_sec = 1000.0 + i as f64 * 10.0;
        match i {
            2 => a.window_5h_pct = None,
            4 => a.credits = Some(5.0),
            6 => a.reset_ts_sec = 12345,
            8 => st.record_local_debit(1075.0, pool, "gpt-5", 1000, 10., 700),
            _ => {}
        }
        st.record_anchor(a.clone(), true, true);
    }
    st.record_anchor(reading(PoolCode::Gemini, 1_500_000.0, 45.0), true, true);
    for _ in 0..2 {
        compact(st).await;
        st = dir.boot();
        let times: Vec<_> = st
            .persisted_anchors
            .iter()
            .map(|a| a.ts_sec as i64)
            .collect();
        for t in [1020, 1040, 1060, 1080] {
            assert!(times.contains(&t), "{times:?}");
        }
        assert!(!times.contains(&1090));
        assert_eq!(st.pools[0].window_5h_pct, None);
        assert_eq!(st.pools[0].credits, Some(5.0));
        assert_eq!(st.pools[0].reset_ts_sec, 12345);
    }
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
async fn validation_includes_all_opening_tick_tokens_even_after_display_eviction() {
    let dir = TestDir::new();
    let mut st = dir.boot();
    let pool = PoolCode::Codex;
    st.record_anchor(reading(pool, 1000.039, 80.0), true, true);
    for _ in 0..6501 {
        st.record_local_debit(1000.0, pool, "gpt-5", 1000, 10.0, 700);
    }
    st.record_local_debit(1060.0, pool, "other", 100_000, 10.0, 700);
    st.record_anchor(reading(pool, 1060.039, 73.82405), true, true);
    let check = |s: &NodeState| {
        let stats = &s.fitter.anchor_validation[0];
        assert_eq!(stats.windows, 1);
        assert_eq!(stats.server_drop_sum_ubp, 617595);
        assert_eq!(stats.abs_err_sum_ubp, 0);
        assert_eq!(s.fitter.profiles["other"].status, "prior");
        assert_eq!(s.fitter.profiles["gpt-5"].clean_solo_windows, 1);
    };
    check(&st);
    compact(st).await;
    check(&dir.boot());
}

#[tokio::test]
async fn live_uncertainty_and_validation_telemetry_survive_replay() {
    let dir = TestDir::new();
    let mut st = dir.boot();
    let pool = PoolCode::Codex;
    let live = |s: &NodeState| s.build_live_json(1100.0)["codex"].clone();
    assert!(live(&st)["last_anchor_rem_pct"].is_null());
    assert!(live(&st)["est_uncertainty_pct"].is_null());
    st.record_anchor(reading(pool, 1000.0, 80.0), false, true);
    st.record_local_debit(1010.0, pool, "gpt-5", 100_000, 10.0, 700);
    assert!(live(&st)["est_uncertainty_pct"].is_null());
    st.record_anchor(reading(pool, 1060.0, 79.8), false, true);
    assert_eq!(live(&st)["est_uncertainty_pct"], 0.0);
    st.record_local_debit(1070.0, pool, "gpt-5", 100_000, 10.0, 700);
    let check = |s: &NodeState| {
        let c = live(s);
        assert_eq!(c["last_anchor_rem_pct"], 79.8);
        assert_eq!(c["last_anchor_ts"], 1060.0);
        assert_eq!(c["est_uncertainty_pct"], 0.069);
        let data = s.build_node_telemetry_json(1100.0);
        let fitting = &data["fitting"];
        let stats = &fitting["anchor_validation"];
        for k in ["gemini", "claude"] {
            assert_eq!(stats[k]["windows"], 0);
            for field in ["mae_pct", "bias_pct", "rel_err_pct"] {
                assert!(stats[k][field].is_null());
            }
        }
        assert_eq!(stats["codex"]["windows"], 1);
        assert_eq!(stats["codex"]["mae_pct"], 0.105);
        assert_eq!(stats["codex"]["bias_pct"], -0.105);
        assert_eq!(stats["codex"]["rel_err_pct"], 52.5);
        let p = &fitting["models"][0];
        assert_eq!(p["status"], "calibrating");
        assert_eq!(p["clean_solo_windows"], 1);
        assert_eq!(p["mixed_windows"], 0);
        assert_eq!(p["oos_windows"], 1);
        assert_eq!(p["oos_mae_pct"], 0.105);
        assert_eq!(p["oos_rel_err_pct"], 52.5);
        assert!(p["mae_bp"].is_number());
        assert_eq!(p["residual_samples"], 2);
        assert!(fitting["models"][1]["oos_mae_pct"].is_null());
    };
    check(&st);
    compact(st).await;
    let mut st = dir.boot();
    check(&st);
    st.fitter.anchor_validation[0].recent_rel_err_permille = [0].into();
    assert_eq!(live(&st)["est_uncertainty_pct"], 0.007);
    st.fitter.anchor_validation[0].recent_rel_err_permille = [2000].into();
    assert_eq!(live(&st)["est_uncertainty_pct"], 0.132);
}

#[tokio::test]
async fn unchanged_polls_do_not_starve_calibration_or_allow_regression() {
    let dir = TestDir::new();
    let mut st = dir.boot();
    let pool = PoolCode::Codex;
    st.record_anchor(reading(pool, 1000.01, 80.0), true, true);
    st.record_local_debit(1012.0, pool, "gpt-5", 100000, 10.0, 720);
    st.record_anchor(reading(pool, 1025.01, 80.0), true, true);
    assert_eq!(st.pools[0].rem_pct, Some(79.905));
    // Inserting the earlier 50 makes 80 a quota reset. It clears the old
    // pending debit without reopening the causal training window.
    st.record_anchor(reading(pool, 1024.9, 50.0), true, true);
    assert_eq!(st.pools[0].last_anchor_ts, 1025.01);
    assert_eq!(st.pools[0].rem_pct, Some(80.));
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

#[tokio::test]
async fn agy_refunds_train_only_the_net_low_water_drop_across_compaction() {
    let dir = TestDir::new();
    let mut st = dir.boot();
    let pool = PoolCode::Gemini;
    st.record_anchor(reading(pool, 1000.0, 80.0), false, true);
    for (t, rem, tokens, trained) in [
        (1300.0, 79.3, 700_000, 70_000),
        (1600.0, 80.0, 100_000, 70_000),
        (1900.0, 79.3, 100_000, 70_000),
        (2200.0, 79.0, 100_000, 100_000),
    ] {
        st.record_local_debit(t - 10.0, pool, "gemini", tokens, 10.0, 700);
        assert!(st.record_anchor(reading(pool, t, rem), false, true));
        assert!(st.record_anchor(reading(pool, t + 120.0, rem), false, true));
        let stats = &st.fitter.anchor_validation[pool as usize];
        assert_eq!(stats.server_drop_sum_ubp, trained);
        assert_eq!(stats.total_server_drop_ubp, trained);
    }
    assert_eq!(st.fitter.profiles["gemini"].oos_windows, 2);
    let fit = st.fitter.clone();
    let bursts = st.cloud_bursts.clone();
    compact(st).await;
    let replay = dir.boot();
    assert_eq!(replay.fitter, fit);
    assert_eq!(replay.cloud_bursts, bursts);
}

fn assert_no_agy_window(st: &NodeState, pool: PoolCode) {
    let idx = pool as usize;
    assert_eq!(st.fitter.anchor_validation[idx].total_drop_windows, 0);
    assert_eq!(st.fitter.consensus_updates, 0);
    assert!(st.cloud_bursts[idx].is_empty());
}

fn assert_one_agy_window(st: &NodeState, pool: PoolCode, drop: u64, prediction: i128) {
    let stats = &st.fitter.anchor_validation[pool as usize];
    assert_eq!((stats.total_drop_windows, stats.windows), (1, 1));
    assert_eq!(stats.total_server_drop_ubp, drop);
    assert_eq!(stats.server_drop_sum_ubp, drop);
    assert_eq!(stats.signed_err_sum_ubp, prediction - i128::from(drop));
    assert_eq!(st.fitter.consensus_updates, 1);
    assert!(st.cloud_bursts[pool as usize].is_empty());
}

#[test]
fn agy_refund_after_109_seconds_leaves_price_and_window_intact() {
    let dir = TestDir::new();
    let mut st = dir.boot();
    let pool = PoolCode::Gemini;
    let model = "gemini-4-neon-xhigh";
    st.record_anchor(reading(pool, 1000., 27.138), false, true);
    st.record_local_debit(1010., pool, model, 200_000, 10., 700);
    let before = st.fitter.clone();
    for (t, rem) in [(1060., 26.138), (1169., 27.108), (1300., 27.108)] {
        assert!(st.record_anchor(reading(pool, t, rem), false, true));
        assert_eq!(st.fitter, before);
        assert_no_agy_window(&st, pool);
    }

    // A later settled drop must still include the pre-hold debit.
    st.record_local_debit(1310., pool, model, 450_000, 10., 700);
    for t in [1320., 1440.] {
        st.record_anchor(reading(pool, t, 26.838), false, true);
    }
    assert_one_agy_window(
        &st,
        pool,
        30_000,
        650 * i128::from(before.profiles[model].kappa_ubp_per_ktok),
    );
}

#[tokio::test]
async fn agy_oscillating_holds_train_once_on_all_tokens_across_compaction() {
    let dir = TestDir::new();
    let mut st = dir.boot();
    let pool = PoolCode::Gemini;
    st.record_anchor(reading(pool, 1000., 93.983), false, true);
    for (t, rem) in [
        (1300., 93.524),
        (1408., 93.972),
        (1433., 93.524),
        (1458., 93.965),
        (1483., 93.763),
    ] {
        st.record_local_debit(t - 10., pool, "model", 50_000, 10., 700);
        assert!(st.record_anchor(reading(pool, t, rem), false, true));
        assert_no_agy_window(&st, pool);
    }
    st.record_local_debit(1530., pool, "model", 50_000, 10., 700);
    assert!(st.record_anchor(reading(pool, 1603., 93.667), false, true));
    assert_one_agy_window(&st, pool, 31_600, 300 * 95);
    st.record_anchor(reading(PoolCode::Claude, 1_500_000., 80.), false, true);
    let fit = st.fitter.clone();
    compact(st).await;
    let replay = dir.boot();
    assert_eq!(replay.fitter, fit);
    assert_one_agy_window(&replay, pool, 31_600, 300 * 95);
}

#[test]
fn agy_partial_refund_requires_a_full_new_dwell() {
    let dir = TestDir::new();
    let mut st = dir.boot();
    let pool = PoolCode::Claude;
    st.record_anchor(reading(pool, 1000., 90.), false, true);
    st.record_local_debit(1010., pool, "claude", 60_000, 10., 700);
    for (t, rem) in [(1300., 88.), (1400., 89.5), (1519., 89.5)] {
        assert!(st.record_anchor(reading(pool, t, rem), false, true));
        assert_no_agy_window(&st, pool);
    }
    assert!(st.record_anchor(reading(pool, 1520., 89.5), false, true));
    assert_one_agy_window(&st, pool, 50_000, 60 * 850);
}

#[test]
fn agy_fresh_hold_on_confirmation_tick_defers_until_refund_settles() {
    let dir = TestDir::new();
    let mut st = dir.boot();
    let pool = PoolCode::Gemini;
    st.record_anchor(reading(pool, 1000., 93.98), false, true);
    st.record_local_debit(1010., pool, "model", 350_000, 10., 700);
    for (t, rem) in [
        (1300., 93.76),
        (1420., 93.52),
        (1470., 93.64),
        (1589., 93.64),
    ] {
        assert!(st.record_anchor(reading(pool, t, rem), false, true));
        assert_no_agy_window(&st, pool);
    }
    assert!(st.record_anchor(reading(pool, 1590., 93.64), false, true));
    assert_one_agy_window(&st, pool, 34_000, 350 * 95);
}

#[test]
fn agy_exact_fifteen_bp_drop_restarts_dwell() {
    let dir = TestDir::new();
    let mut st = dir.boot();
    let pool = PoolCode::Gemini;
    st.record_anchor(reading(pool, 1000., 80.), false, true);
    st.record_local_debit(1010., pool, "model", 1_100_000, 10., 700);
    for (t, rem) in [(1300., 79.10), (1420., 78.95), (1539.9, 78.95)] {
        st.record_anchor(reading(pool, t, rem), false, true);
        assert_no_agy_window(&st, pool);
    }
    st.record_anchor(reading(pool, 1540., 78.95), false, true);
    assert_one_agy_window(&st, pool, 105_000, 1100 * 95);
}

#[test]
fn agy_dwell_uses_wire_deciseconds() {
    for (start, end) in [(1060.04, 1179.96), (1060., 1180.)] {
        let dir = TestDir::new();
        let mut st = dir.boot();
        let pool = PoolCode::Gemini;
        st.record_anchor(reading(pool, 1000., 80.), false, true);
        st.record_local_debit(1010., pool, "model", 900_000, 10., 700);
        st.record_anchor(reading(pool, start, 79.1), false, true);
        assert_no_agy_window(&st, pool);
        st.record_anchor(reading(pool, end, 79.1), false, true);
        assert_one_agy_window(&st, pool, 90_000, 900 * 95);
    }
}

#[test]
fn agy_gradual_burn_confirms_despite_cumulative_fifteen_bp_drop() {
    let dir = TestDir::new();
    let mut st = dir.boot();
    let pool = PoolCode::Gemini;
    st.record_anchor(reading(pool, 1000., 90.), false, true);
    // First eligible at 1300s. The following five steps span 125 seconds.
    for i in 1..=17 {
        let t = 1000. + 25. * i as f64;
        st.record_local_debit(t - 10., pool, "model", 30_000, 10., 700);
        assert!(st.record_anchor(reading(pool, t, 90. - 0.03 * i as f64), false, true));
        if i < 17 {
            assert_no_agy_window(&st, pool);
        }
    }
    assert_one_agy_window(&st, pool, 51_000, 17 * 30 * 95);
}

#[test]
fn agy_steep_drops_stop_restarting_dwell_after_thirty_minutes() {
    let dir = TestDir::new();
    let mut st = dir.boot();
    let pool = PoolCode::Claude;
    st.record_anchor(reading(pool, 1000., 90.), false, true);
    st.record_local_debit(1010., pool, "claude", 450_000, 10., 700);
    for i in 1..=15 {
        let t = 1000. + 120. * i as f64;
        let rem = 89. - 0.2 * (i - 1) as f64;
        assert!(st.record_anchor(reading(pool, t, rem), false, true));
        if i < 15 {
            assert_no_agy_window(&st, pool);
        }
    }
    assert_one_agy_window(&st, pool, 380_000, 450 * 850);
}

#[tokio::test]
async fn agy_same_tick_winner_reuses_dwell_before_and_after_compaction() {
    let pool = PoolCode::Gemini;
    let mut expected = None;
    // A loser can either confirm the pending drop or restart its timer.
    for loser in [79.1, 79.18] {
        for [first, second] in [[loser, 79.0], [79.0, loser]] {
            let dir = TestDir::new();
            let mut st = dir.boot();
            st.record_anchor(reading(pool, 1000., 80.), false, true);
            st.record_local_debit(1010., pool, "model", 900_000, 10., 700);
            st.record_anchor(reading(pool, 1060., 79.1), false, true);
            st.record_local_debit(1100., pool, "model", 100_000, 10., 700);
            assert!(st.record_anchor(reading(pool, 1180., first), false, true));
            assert_eq!(
                st.record_anchor(reading(pool, 1180., second), false, true),
                second < first
            );
            assert_one_agy_window(&st, pool, 100_000, 1000 * 95);
            assert_eq!(
                &st.fitter,
                expected.get_or_insert_with(|| st.fitter.clone())
            );
            st.record_anchor(reading(PoolCode::Claude, 1_500_000., 80.), false, true);
            compact(st).await;
            let replay = dir.boot();
            assert_eq!(&replay.fitter, expected.as_ref().unwrap());
            assert_one_agy_window(&replay, pool, 100_000, 1000 * 95);
        }
    }
}

#[tokio::test]
async fn agy_pruning_preserves_first_ready_identical_poll_but_thins_idle_polls() {
    let dir = TestDir::new();
    let mut st = dir.boot();
    let pool = PoolCode::Gemini;
    st.record_anchor(reading(pool, 1000., 80.), false, true);
    st.record_local_debit(1010., pool, "model", 800_000, 10., 700);
    // The debit is covered at 1020. Only the time gate changes at 1060.
    for t in [1020., 1040., 1060., 1100., 1150.] {
        assert!(st.record_anchor(reading(pool, t, 79.2), false, true));
    }
    st.record_anchor(reading(PoolCode::Claude, 1_500_000., 80.), false, true);
    // Restart while the dwell is still pending, after the old polls were thinned.
    compact(st).await;
    let mut st = dir.boot();
    assert_no_agy_window(&st, pool);
    assert!(st.record_anchor(reading(pool, 1180., 79.2), false, true));
    assert_one_agy_window(&st, pool, 80_000, 800 * 95);
    assert!(st.record_anchor(reading(pool, 1200., 79.2), false, true));
    let fit = st.fitter.clone();
    for _ in 0..2 {
        compact(st).await;
        st = dir.boot();
        let times: Vec<_> = st
            .persisted_anchors
            .iter()
            .filter(|a| a.pool == pool)
            .map(|a| a.ts_sec)
            .collect();
        assert_eq!(times, [1000., 1020., 1060., 1180., 1200.]);
        assert_eq!(st.fitter, fit);
    }
}

#[test]
fn calibration_starts_a_fresh_cycle_on_reset_advance_or_five_point_jump() {
    let pool = PoolCode::Claude;
    for (reset, start, rem) in [
        (20_000, 80.0, 79.0),
        (10_000, 80.0, 85.0),
        (10_000, 0.52_f64 * 100.0, 0.57_f64 * 100.0),
    ] {
        let dir = TestDir::new();
        let mut st = dir.boot();
        let mut open = reading(pool, 1000.0, start);
        open.reset_ts_sec = 10_000;
        st.record_anchor(open, false, true);
        st.record_local_debit(1050.0, pool, "old", 100_000, 10.0, 700);
        let mut hold = reading(pool, 1100.0, start - 1.0);
        hold.reset_ts_sec = 10_000;
        st.record_anchor(hold, false, true);
        let mut next = reading(pool, 1300.0, rem);
        next.reset_ts_sec = reset;
        st.record_anchor(next.clone(), false, true);
        assert_eq!(
            st.fitter.anchor_validation[pool as usize].total_drop_windows,
            0
        );
        st.record_local_debit(1350.0, pool, "new", 300_000, 10.0, 700);
        next.ts_sec = 1600.0;
        next.rem_pct -= 0.3;
        st.record_anchor(next.clone(), false, true);
        assert_eq!(
            st.fitter.anchor_validation[pool as usize].total_drop_windows,
            0
        );
        next.ts_sec += 120.0;
        st.record_anchor(next, false, true);
        assert_eq!(st.fitter.profiles["old"].kappa_weight, 1);
        assert_eq!(st.fitter.profiles["new"].oos_server_sum_ubp, 30_000);
    }
}

#[test]
fn agy_settlement_gates_distinguish_linked_tokens_from_cloud_burn() {
    for pool in [PoolCode::Gemini, PoolCode::Claude] {
        for (seconds, rem, tokens, drop) in [
            (300.0, 79.8, 200_000, 20_000),
            (60.0, 79.2, 800_000, 80_000),
            (45.0, 79.75, 0, 25_000),
        ] {
            let dir = TestDir::new();
            let mut st = dir.boot();
            st.record_anchor(reading(pool, 1000.0, 80.0), false, true);
            if tokens > 0 {
                st.record_local_debit(1020.0, pool, "model", tokens, 10.0, 700);
            }
            let end = 1000.0 + seconds;
            let idx = pool as usize;
            for (t, pct) in [(end - 1.0, rem), (end, rem + 0.01)] {
                assert!(st.record_anchor(reading(pool, t, pct), false, true));
                assert_eq!(st.fitter.anchor_validation[idx].total_drop_windows, 0);
            }
            // A winning replacement at the same tick must reuse the original tokens.
            assert!(st.record_anchor(reading(pool, end, rem), false, true));
            assert!(st.record_anchor(reading(pool, end + 119.0, rem), false, true));
            assert_eq!(st.fitter.anchor_validation[idx].total_drop_windows, 0);
            assert!(st.cloud_bursts[idx].is_empty());
            assert!(st.record_anchor(reading(pool, end + 120.0, rem), false, true));
            let stats = &st.fitter.anchor_validation[idx];
            assert_eq!(stats.total_server_drop_ubp, drop);
            if tokens == 0 {
                assert_eq!(stats.windows, 0);
                assert_eq!(st.cloud_bursts[idx][0].delta_pct, 0.25);
            } else {
                assert_eq!(stats.windows, 1);
                let prior = if pool == PoolCode::Claude { 850 } else { 95 };
                let predicted = i128::from(tokens) * prior / 1000;
                assert_eq!(stats.signed_err_sum_ubp, predicted - i128::from(drop));
            }
        }
    }
}

#[test]
fn agy_stale_cutoff_discards_tokens_without_accepting_a_hold() {
    let dir = TestDir::new();
    let mut st = dir.boot();
    let pool = PoolCode::Gemini;
    st.record_anchor(reading(pool, 1000., 80.), false, true);
    st.record_local_debit(1010., pool, "old", 900_000, 10., 700);
    for (t, rem) in [(8150., 79.), (8200., 79.), (8250., 80.), (8600., 79.5)] {
        st.record_anchor(reading(pool, t, rem), false, true);
        assert_no_agy_window(&st, pool);
    }
    st.record_anchor(reading(pool, 8720., 79.5), false, true);
    assert_eq!(st.fitter.consensus_updates, 0);
    assert_eq!(st.cloud_bursts[pool as usize].len(), 1);
    assert_eq!(st.cloud_bursts[pool as usize][0].delta_pct, 0.5);
}

#[test]
fn agy_stale_hold_survives_token_expiry_until_refund() {
    let dir = TestDir::new();
    let mut st = dir.boot();
    let pool = PoolCode::Gemini;
    assert!(st.record_anchor(reading(pool, 1000., 80.), false, true));
    st.record_local_debit(1010., pool, "old", 200_000, 10., 700);
    for (t, rem) in [(8200., 79.80), (8201., 79.80), (8202., 80.), (8600., 79.5)] {
        assert!(st.record_anchor(reading(pool, t, rem), false, true));
        assert_no_agy_window(&st, pool);
    }
    assert!(st.record_anchor(reading(pool, 8720., 79.5), false, true));
    assert_eq!(st.fitter.consensus_updates, 0);
    let bursts = &st.cloud_bursts[pool as usize];
    assert_eq!(bursts.len(), 1);
    assert_eq!(
        (bursts[0].window_start_ts, bursts[0].delta_pct),
        (8202., 0.5)
    );
}

#[test]
fn stale_positive_drop_advances_even_below_the_gate_without_training() {
    let dir = TestDir::new();
    let mut st = dir.boot();
    let pool = PoolCode::Gemini;
    st.record_anchor(reading(pool, 1000.0, 80.0), false, true);
    st.record_local_debit(1010.0, pool, "old", 200_000, 10.0, 700);
    st.record_anchor(reading(pool, 8100.0, 79.65), false, true);
    st.record_anchor(reading(pool, 8200.0, 79.9), false, true);
    st.record_anchor(reading(pool, 8245.0, 79.65), false, true);
    assert!(st.cloud_bursts[pool as usize].is_empty());
    st.record_anchor(reading(pool, 8365.0, 79.65), false, true);
    assert_eq!(st.fitter.consensus_updates, 0);
    assert_eq!(st.cloud_bursts[pool as usize][0].delta_pct, 0.25);
}

fn synthetic_debit(t: f64, pool: PoolCode, actual_ubp: i64) -> crate::codec::ColumnarDebitRecord {
    crate::codec::ColumnarDebitRecord {
        source_version: None,
        event_ordinal: 0,
        ts_ds: (t * 10.0).round() as i64,
        origin_id: 0,
        model_id: 0,
        pool,
        elapsed_ds: 10,
        actual_ubp,
        pred_ubp: 0,
        prefill_share_permille: 700,
        equiv_out_tokens: 1_000,
    }
}

#[test]
fn official_rates_count_net_cloud_and_linked_drops_across_resets_and_use_six_hour_pace() {
    let now = 100_000.0;
    for (pool, key) in [
        (PoolCode::Gemini, "gemini"),
        (PoolCode::Claude, "claude_agy"),
        (PoolCode::Codex, "codex"),
    ] {
        let dir = TestDir::new();
        let mut st = dir.boot();
        for (age, rem) in [
            (86400.0, 96.0),
            (21600.0, 90.0),
            (3600.0, 87.0),
            (3400.0, 86.0),
            (3350.0, 87.0), // refunded hold
            (3300.0, 86.0),
            (3000.0, 85.0), // scheduled reset advances, even though remaining fell
            (2800.0, 84.0),
            (2200.0, 89.0), // inferred reset
            (2000.0, 88.0),
            (60.0, 87.0),
        ] {
            if age == 60.0 {
                // Inflated kappa prices this covered debit at 20%, versus 1% official.
                st.fitter.get_or_create("model", pool).kappa_ubp_per_ktok = 20_000;
                st.record_local_debit(now - 1200.0, pool, "model", 100_000, 10.0, 700);
            }
            let mut a = reading(pool, now - age, rem);
            a.reset_ts_sec = if age > 3000.0 { 100_000 } else { 136_000 };
            assert!(st.record_anchor(a, false, true));
        }
        st.apply_debit_to_ram(&synthetic_debit(now - 10.0, pool, 50_000), "local", "model");
        let live = &st.build_live_json(now)[key];
        let one_hour = if pool == PoolCode::Codex { 20.5 } else { 4.5 };
        assert_eq!(live["rate_1h"], one_hour);
        assert_eq!(live["rate_6h"], 7.5 / 6.0);
        assert_eq!(live["rate_24h"], 13.5 / 24.0);
        assert_eq!(live["calls_1h"], 2);
        assert_eq!(live["eta_exhaust_hours"], 86.5 / 1.25);
        assert_eq!(live["pace_ratio"], 1.25 / (86.5 / 10.0));
    }
}

#[test]
fn codex_hourly_rate_uses_official_steps_only_for_excess_burn() {
    let now = 10_000.0;
    let pool = PoolCode::Codex;
    for (local_ubp, middle, end, expected) in [
        (0, 60.0, 59.0, 2.0),       // Cloud or ephemeral usage with no local debit.
        (42_000, 61.0, 61.0, 0.42), // No official step yet.
        (4_000, 61.0, 60.0, 1.0),   // Negligible token usage with a confirmed step.
        (5_000, 61.0, 60.0, 0.05),
        (30_000, 61.0, 60.0, 0.30),
        (74_000, 61.0, 60.0, 0.74),
        (75_000, 61.0, 60.0, 0.75),
        (30_000, 60.0, 59.0, 2.0),  // Mixed local and unlinked usage.
        (100_000, 60.0, 59.0, 2.0), // Exactly one step above the token rate.
    ] {
        let dir = TestDir::new();
        let mut st = dir.boot();
        st.record_anchor(reading(pool, now - 3600.0, 61.0), false, true);
        if local_ubp > 0 {
            let debit = synthetic_debit(now - 2400.0, pool, local_ubp);
            st.apply_debit_to_ram(&debit, "local", "model");
        }
        st.record_anchor(reading(pool, now - 1800.0, middle), false, true);
        st.record_anchor(reading(pool, now - 60.0, end), false, true);
        assert_eq!(
            st.build_live_json(now)["codex"]["rate_1h"],
            expected,
            "local_ubp={local_ubp}, end={end}"
        );
    }
}

#[test]
fn codex_hourly_rate_excludes_pending_debits_from_partial_official_coverage() {
    let now = 10_000.0;
    let pool = PoolCode::Codex;
    for end in [61.0, 60.0] {
        let dir = TestDir::new();
        let mut st = dir.boot();
        st.record_anchor(reading(pool, now - 2700.0, 61.0), false, true);
        st.record_anchor(reading(pool, now - 60.0, end), false, true);
        // Pending usage would inflate the 45-minute official rate by 1.20%/h.
        st.apply_debit_to_ram(&synthetic_debit(now - 10.0, pool, 90_000), "local", "model");
        assert_eq!(
            st.build_live_json(now)["codex"]["rate_1h"],
            0.90,
            "end={end}"
        );
    }
}

#[test]
fn eta_uses_the_inclusive_six_hour_threshold_and_falls_back_to_one_hour() {
    let pool = PoolCode::Codex;
    for (amount, sustained) in [(30_000, 0.05), (24_000, 0.24)] {
        let dir = TestDir::new();
        let mut st = dir.boot();
        let mut a = reading(pool, 1000.0, 60.0);
        a.reset_ts_sec = 37_100;
        st.record_anchor(a, false, true);
        st.apply_debit_to_ram(&synthetic_debit(1050.0, pool, amount), "local", "model");
        let live = &st.build_live_json(1100.0)["codex"];
        let rem = live["rem_pct"].as_f64().unwrap();
        assert_eq!(live["eta_exhaust_hours"], rem / sustained);
        assert_eq!(live["pace_ratio"], sustained / (rem / 10.0));
    }
}

#[test]
fn short_official_history_falls_back_to_rolling_rates_for_each_window() {
    let pool = PoolCode::Gemini;
    let now = 100_000.0;
    for hours in [1.0, 6.0, 24.0] {
        let dir = TestDir::new();
        let mut st = dir.boot();
        let start = now - 3600.0 * hours;
        st.record_anchor(reading(pool, start, 80.0), false, true);
        st.record_anchor(
            reading(pool, start + 1800.0 * hours - 1.0, 75.0),
            false,
            true,
        );
        st.apply_debit_to_ram(&synthetic_debit(now - 10.0, pool, 60_000), "local", "model");
        let rate = format!("rate_{hours}h");
        assert_eq!(
            st.build_live_json(now)["gemini"][&rate],
            60_000.0 / (100_000.0 * hours)
        );
        // At half coverage the stale anchor qualifies, but excludes pending debits.
        st.record_anchor(reading(pool, start + 1800.0 * hours, 74.0), false, true);
        assert_eq!(st.build_live_json(now)["gemini"][&rate], 6.0 / hours);
    }
}

#[test]
fn official_window_selects_ranked_readings_and_normalizes_late_openings() {
    let dir = TestDir::new();
    let mut st = dir.boot();
    let pool = PoolCode::Claude;
    let now = 10_000.0;
    let start = now - 3600.0;
    let rate = |s: &NodeState| s.build_live_json(now)["claude_agy"]["rate_1h"].clone();
    // Unsorted history with a losing tie, a floor, and a future reading.
    let mut floor = reading(pool, now - 300.0, 1.0);
    floor.floor_only = true;
    st.persisted_anchors = vec![
        reading(pool, now - 900.0, 77.0),
        reading(pool, start + 900.0, 80.0),
        reading(pool, start + 899.99, 83.0),
        reading(pool, start - 1801.0, 90.0),
        reading(pool, now + 2.1, 2.0),
        floor,
    ];
    assert_eq!(rate(&st), 3.0 / 0.75);
    st.persisted_anchors
        .push(reading(pool, start - 1800.0, 82.0));
    assert_eq!(rate(&st), 5.0);
    st.apply_debit_to_ram(&synthetic_debit(now, pool, 10_000_000), "local", "model");
    assert_eq!(rate(&st), 100.0);
}

#[test]
fn rolling_window_scans_past_old_arrivals() {
    let dir = TestDir::new();
    let mut st = dir.boot();
    let now = 100000.0;
    for age in [20.0, 90000.0, 40.0] {
        st.apply_debit_to_ram(
            &synthetic_debit(now - age, PoolCode::Codex, 120000),
            "local",
            "gpt-5",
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
        calibration_provisional: false,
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
            calibration_provisional: false,
        },
    )
}

#[tokio::test]
async fn curve_first_excludes_the_entire_target_from_oos_but_trains_pending_models() {
    for curve_first in [true, false] {
        let dir = TestDir::new();
        let mut st = dir.boot();
        let pool = PoolCode::Codex;
        st.record_anchor(reading(pool, 1000.0, 80.0), false, true);
        st.record_local_debit(1010.0, pool, "gpt-5", 5_000, 10.0, 700);
        st.record_local_debit(1020.0, pool, "other", 95_000, 10.0, 700);
        let mut curve = remote_curve(1, 1, 300, 5);
        curve.ts_ds = 10_600;
        let anchor = wire_anchor("remote", 2, 10_600, 7_980_000);
        for e in if curve_first {
            [&curve, &anchor]
        } else {
            [&anchor, &curve]
        } {
            assert!(st.ingest_remote_envelope(e, 1060.0));
        }
        let verify = |st: &NodeState| {
            let stats = &st.fitter.anchor_validation[0];
            let p = &st.fitter.profiles["other"];
            assert_eq!((p.calibrated_until_ts_ds, p.kappa_weight), (10_600, 2));
            assert_eq!(st.fitter.profiles["gpt-5"].status, "calibrating");
            if curve_first {
                assert_eq!(stats, &Default::default());
                assert_eq!(
                    (p.clean_solo_windows, p.mixed_windows, p.oos_windows),
                    (0, 0, 0)
                );
                assert_eq!((p.oos_abs_err_sum_ubp, p.oos_server_sum_ubp), (0, 0));
                assert!(p.oos_recent_rel_err_permille.is_empty());
            } else {
                assert_eq!((stats.windows, stats.signed_err_sum_ubp), (1, -10_500));
                assert_eq!((p.oos_windows, p.oos_abs_err_sum_ubp), (1, 10_500));
            }
        };
        verify(&st);
        compact(st).await;
        verify(&dir.boot());
    }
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
async fn history_merges_out_of_order_wal_ram_and_archives_and_restores_anchor_series() {
    let dir = TestDir::new();
    let now = 800_000.0;
    let mut st = dir.boot();
    let pool = PoolCode::Codex;
    for age in [604800.0, 172800.0, 86400.0, 10.0] {
        st.record_anchor(reading(pool, now - age, 80.0), false, true);
    }
    st.record_anchor(reading(PoolCode::Gemini, now - 10.0, 62.5), false, true);
    for (age, count) in [
        (3600.0, 6501),
        (3600.1, 300),
        (86400.0, 600),
        (172800.0, 6600),
    ] {
        for _ in 0..count {
            st.record_local_debit(now - age, pool, "gpt-5", 1000, 10.0, 700);
        }
    }
    let check = |st: &NodeState, extra: usize| {
        assert_eq!(st.debits.len(), 6000);
        assert!(st.debits.iter().all(|d| d.t >= now - 3600.0));
        for (hours, expected) in [(24.0, 7401), (168.0, 14001)] {
            let h = st
                .history_snapshot(hours, now)
                .build_history_json()
                .unwrap();
            assert_eq!(h["truncated"], false);
            assert_eq!(h["event_limit"], 120_000);
            let events = h["bucket_events"].as_array().unwrap();
            let recent = h["recent_debits"].as_array().unwrap();
            assert_eq!(events.len(), expected + extra);
            assert_eq!(recent.len(), 80);
            assert!(events
                .iter()
                .rev()
                .zip(recent.iter())
                .all(|(a, b)| a["t"] == b["t"]));
            assert_eq!(
                events.iter().filter(|d| d["t"] == now - 3600.0).count(),
                6501
            );
            assert_eq!(
                events.iter().filter(|d| d["t"] == now - 86400.0).count(),
                600
            );
            let series = h["series"].as_array().unwrap();
            assert!(series
                .windows(2)
                .all(|w| w[0]["t"].as_f64() < w[1]["t"].as_f64()));
            for age in [604800.0, 172800.0, 86400.0, 10.0] {
                let point = series.iter().find(|p| p["t"] == now - age);
                assert_eq!(point.is_some(), age <= hours * 3600.0);
                if let Some(p) = point {
                    assert_eq!(p["codex_server_pct"], 80.0);
                    if age == 10.0 {
                        assert_eq!(p["gemini_weekly_pct"], 62.5);
                    }
                }
            }
        }
    };
    check(&st, 0);
    compact(st).await;
    let mut st = dir.boot();
    assert!(st.uncompacted_debits.is_empty());
    check(&st, 0);
    for (ticks, expected) in [(6_272_000..=6_272_000, 6600), (8_000_000..=8_000_100, 0)] {
        let mut count = 0;
        AppendOnlyStore::read_archived_debits_in_range(
            &st.store.archive_dir,
            &st.store.metrics.archive_blocks,
            ticks,
            |_| {
                count += 1;
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(count, expected);
    }
    st.record_local_debit(now, pool, "gpt-5", 1000, 10.0, 700);
    st.record_local_debit(now + 0.1, pool, "gpt-5", 1000, 10.0, 700);
    check(&st, 1);
    compact(st).await;
    let st = dir.boot();
    assert!(st.store.metrics.archive_blocks.len() >= 2);
    check(&st, 1);
}

#[test]
fn history_attributes_only_unexplained_official_drops_at_confirmation() {
    let dir = TestDir::new();
    let mut st = dir.boot();
    let pool = PoolCode::Codex;
    // The first interval crosses the cutoff (10,000). A newer version floor
    // is not a reading, and the official integer wins over a smooth estimate.
    // The last official baseline predates the two-hour cycle context.
    let mut first = reading(pool, 2000.0, 89.6);
    first.server_rem_int = Some(90.0);
    let mut floor = reading(pool, 9000.0, 20.0);
    floor.floor_only = true;
    st.persisted_anchors = vec![
        reading(pool, 10000.0, 88.0),
        floor,
        first,
        reading(pool, 1000.0, 92.0),
        reading(pool, 10000.01, 89.0),
        reading(pool, 10100.0, 100.0),
        reading(pool, 10110.0, 99.0),
        reading(pool, 10180.0, 96.0),
    ];
    st.fitter.get_or_create("test", pool).kappa_ubp_per_ktok = 1000;
    st.record_local_debit(10110., pool, "test", 60_000, 5., 500);
    st.record_local_debit(10120., pool, "test", 200_000, 5., 500);
    let h = st
        .history_snapshot(1., 13600.)
        .build_history_json()
        .unwrap();
    let events = h["bucket_events"].as_array().unwrap();
    assert_eq!(events.len(), 4);
    assert_eq!(
        events[0],
        serde_json::json!({
            "t": 10000.0, "pool":"codex", "model":"__unlinked__", "unlinked":true,
            "bp":200.0, "dur":3600.0
        })
    );
    // The 10110 debit belongs to the next interval, not the drop ending here.
    assert_eq!(events[1]["unlinked"], true);
    assert_eq!(events[1]["bp"], 100.0);
    assert_eq!(events[1]["t"], 10110.0);
    assert_eq!(h["recent_debits"].as_array().unwrap().len(), 2);
    assert_eq!(h["series"][0]["t"], 10000.);
    st.record_local_debit(9500., pool, "test", 200_000, 5., 500);
    let h = st
        .history_snapshot(1., 13600.)
        .build_history_json()
        .unwrap();
    assert_eq!(h["bucket_events"].as_array().unwrap().len(), 3);
    assert_eq!(h["recent_debits"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn history_debit_boundaries_survive_arrival_order_and_archive_recovery() {
    let pool = PoolCode::Codex;
    for ts in [100., 160.] {
        for before in [true, false] {
            let dir = TestDir::new();
            let mut st = dir.boot();
            let debit = |s: &mut NodeState| {
                s.record_debit("local", "gpt-5", synthetic_debit(ts, pool, 100_000))
                    .unwrap();
            };
            if before {
                debit(&mut st);
            }
            for (t, v) in [(100., 90.), (160., 89.)] {
                assert!(st.record_anchor(reading(pool, t, v), false, true));
            }
            if !before {
                debit(&mut st);
            }
            let verify = |s: &NodeState| {
                let h = s.history_snapshot(0., 200.).build_history_json().unwrap();
                let events = h["bucket_events"].as_array().unwrap();
                assert_eq!(events.len(), if ts == 100. { 1 } else { 2 });
                let cloud = events.iter().find(|e| e["unlinked"] == true);
                assert_eq!(
                    cloud.map(|e| e["bp"].as_f64().unwrap()),
                    (ts == 160.).then_some(100.)
                );
            };
            verify(&st);
            compact(st).await;
            let restored = dir.boot();
            assert!(restored.uncompacted_debits.is_empty());
            verify(&restored);
        }
    }
}

#[test]
fn history_attribution_counts_local_debits_across_a_codex_plateau() {
    let dir = TestDir::new();
    let mut st = dir.boot();
    let pool = PoolCode::Codex;
    for t in [100., 200., 300., 400., 550.] {
        st.record_anchor(reading(pool, t, 49.), false, true);
    }
    st.record_anchor(reading(pool, 560., 48.), false, true);
    for i in 0..50 {
        let t = 120. + 380. * i as f64 / 49.;
        st.record_debit("local", "gpt-5", synthetic_debit(t, pool, 2_000))
            .unwrap();
    }
    st.record_debit("local", "gpt-5", synthetic_debit(555., pool, 500))
        .unwrap();

    let h = st.history_snapshot(0., 560.).build_history_json().unwrap();
    let events = h["bucket_events"].as_array().unwrap();
    assert!(events.iter().all(|e| e["unlinked"] != true));
    assert_eq!(events.len(), 51);
}

#[test]
fn history_attribution_keeps_pure_cloud_drop_at_codex_plateau_end() {
    let dir = TestDir::new();
    let mut st = dir.boot();
    let pool = PoolCode::Codex;
    for t in [100., 200., 300., 400.] {
        st.record_anchor(reading(pool, t, 63.), false, true);
    }
    st.record_anchor(reading(pool, 500., 62.), false, true);

    let h = st.history_snapshot(0., 500.).build_history_json().unwrap();
    let events = h["bucket_events"].as_array().unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["unlinked"], true);
    assert_eq!(events[0]["t"], 500.);
    assert_eq!(events[0]["bp"], 100.);
    assert_eq!(events[0]["dur"], 400.);
}

fn cloud_drops(pool: PoolCode, readings: &[(f64, f64)], debits: &[(f64, i64)]) -> Vec<(f64, f64)> {
    let anchors = readings.iter().map(|&(t, v)| reading(pool, t, v)).collect();
    cloud_drops_with_anchors(pool, anchors, debits)
}

fn cloud_drops_with_anchors(
    pool: PoolCode,
    anchors: Vec<AnchorRecord>,
    debits: &[(f64, i64)],
) -> Vec<(f64, f64)> {
    let dir = TestDir::new();
    let mut st = dir.boot();
    st.persisted_anchors = anchors;
    for &(t, ubp) in debits {
        st.record_debit("local", "linked", synthetic_debit(t, pool, ubp))
            .unwrap();
    }
    let h = st
        .history_snapshot(0., 100_000.)
        .build_history_json()
        .unwrap();
    h["bucket_events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["unlinked"] == true)
        .map(|e| (e["t"].as_f64().unwrap(), e["bp"].as_f64().unwrap()))
        .collect()
}

#[test]
fn reset_expiry_uses_the_same_decisecond_for_calibration_rates_and_history() {
    for (pool, key) in [
        (PoolCode::Gemini, "gemini"),
        (PoolCode::Claude, "claude_agy"),
        (PoolCode::Codex, "codex"),
    ] {
        let dir = TestDir::new();
        let mut st = dir.boot();
        for (t, v, reset_ts_sec) in [
            (1000., 80., 0),
            (1059.96, 80., 760), // Rounds to 1060.0, exactly 300s after reset.
            (1120., 79., 10_000),
            (4600., 79., 10_000), // Complete the official one-hour window.
        ] {
            let anchor = AnchorRecord {
                reset_ts_sec,
                ..reading(pool, t, v)
            };
            assert!(st.record_anchor(anchor, false, true));
        }
        let history = st.history_snapshot(1., 4600.).build_history_json().unwrap();
        let events = history["bucket_events"].as_array().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["unlinked"], true);
        assert_eq!(events[0]["t"], 1120.);
        assert_eq!(events[0]["bp"], 100.);
        assert_eq!(st.build_live_json(4600.)[key]["rate_1h"], 1.);
        let bursts = &st.cloud_bursts[pool as usize];
        assert_eq!(bursts.len(), 1);
        let confirmed = if pool == PoolCode::Codex {
            1120.
        } else {
            4600.
        };
        assert_eq!((bursts[0].t, bursts[0].delta_pct), (confirmed, 1.));
    }
}

#[test]
fn agy_history_inherits_the_active_reset_before_its_context() {
    for pool in [PoolCode::Gemini, PoolCode::Claude] {
        let dir = TestDir::new();
        let mut st = dir.boot();
        for (t, v, reset_ts_sec) in [
            (1000., 80., 20_000),
            (1600., 80., 20_200),
            (5000., 80., 20_200),
            (9000., 80., 20_200),
            (9400., 60., 20_400),
            (12600., 60., 20_400),
        ] {
            let anchor = AnchorRecord {
                reset_ts_sec,
                ..reading(pool, t, v)
            };
            assert!(st.record_anchor(anchor, false, true));
        }
        let history = |hours| {
            st.history_snapshot(hours, 12600.)
                .build_history_json()
                .unwrap()
        };
        let full = history(0.);
        assert!(full["bucket_events"].as_array().unwrap().is_empty());
        assert_eq!(history(1.)["bucket_events"], full["bucket_events"]);
    }
}

#[tokio::test]
async fn agy_post_expiry_plateau_survives_compaction_and_restart() {
    for pool in [PoolCode::Gemini, PoolCode::Claude] {
        let dir = TestDir::new();
        let mut st = dir.boot();
        for t in [100., 500., 600.] {
            let anchor = AnchorRecord {
                reset_ts_sec: 180,
                ..reading(pool, t, 80.)
            };
            assert!(st.record_anchor(anchor, false, true));
        }
        st.record_debit("local", "linked", synthetic_debit(550., pool, 100_000))
            .unwrap();
        assert!(st.record_anchor(reading(pool, 700., 79.), false, true));
        assert!(st.record_anchor(reading(PoolCode::Codex, 1_500_000., 80.), false, true));
        let verify = |s: &NodeState| {
            let h = s
                .history_snapshot(0., 1_500_000.)
                .build_history_json()
                .unwrap();
            let events = h["bucket_events"].as_array().unwrap();
            assert_eq!(events.len(), 1, "{events:?}");
            assert_eq!(events[0]["t"], 550.);
            assert_eq!(events[0]["bp"], 100.);
        };
        verify(&st);
        compact(st).await;
        verify(&dir.boot());
    }
}

#[test]
fn scheduled_reset_jitter_uses_the_latest_deadline_for_falling_samples() {
    for pool in [PoolCode::Codex, PoolCode::Gemini, PoolCode::Claude] {
        let anchor = |t, v, reset_ts_sec| AnchorRecord {
            reset_ts_sec,
            ..reading(pool, t, v)
        };
        for middle in [None, Some(anchor(160., 80., 183))] {
            let mut anchors = vec![anchor(100., 80., 180)];
            anchors.extend(middle);
            anchors.push(anchor(181., 79., 183));
            assert_eq!(cloud_drops_with_anchors(pool, anchors, &[]), [(181., 100.)]);
        }
        for (first, last) in [(183, 180), (180, 0)] {
            let anchors = vec![anchor(100., 80., first), anchor(181., 79., last)];
            assert!(cloud_drops_with_anchors(pool, anchors, &[]).is_empty());
        }
    }
}

#[test]
fn agy_trailing_credit_follows_each_deadline_correction() {
    for pool in [PoolCode::Gemini, PoolCode::Claude] {
        for (first, corrected) in [(180, 183), (183, 180)] {
            let anchors: Vec<_> = [(100., 80., first), (160., 79., corrected), (170., 79., 0)]
                .into_iter()
                .map(|(t, v, reset_ts_sec)| AnchorRecord {
                    reset_ts_sec,
                    ..reading(pool, t, v)
                })
                .collect();
            let cutoff = corrected as f64;
            assert!(
                cloud_drops_with_anchors(pool, anchors.clone(), &[(cutoff - 0.1, 100_000)])
                    .is_empty()
            );
            assert_eq!(
                cloud_drops_with_anchors(pool, anchors, &[(cutoff, 100_000)]),
                [(160., 100.)]
            );
        }
    }
}

#[test]
fn agy_quota_rise_tightens_the_previous_cycle_deadline() {
    for pool in [PoolCode::Gemini, PoolCode::Claude] {
        let anchors = [(100., 80., 183), (160., 79., 183), (181., 100., 180)]
            .into_iter()
            .map(|(t, v, reset_ts_sec)| AnchorRecord {
                reset_ts_sec,
                ..reading(pool, t, v)
            })
            .collect();
        assert_eq!(
            cloud_drops_with_anchors(pool, anchors, &[(180., 100_000)]),
            [(160., 100.)]
        );
    }
}

#[test]
fn agy_scheduled_reset_blocks_credit_before_the_first_new_poll() {
    for pool in [PoolCode::Claude, PoolCode::Gemini] {
        let anchor = |t, v, reset_ts_sec| AnchorRecord {
            reset_ts_sec,
            ..reading(pool, t, v)
        };
        let before = vec![anchor(100., 90., 180), anchor(160., 89.5, 180)];
        for after in [None, Some(anchor(200., 100., 481))] {
            let mut anchors = before.clone();
            anchors.extend(after);
            for t in [180., 190.] {
                assert_eq!(
                    cloud_drops_with_anchors(pool, anchors.clone(), &[(t, 50_000)]),
                    [(160., 50.)]
                );
            }
            assert!(cloud_drops_with_anchors(pool, anchors, &[(179.9, 50_000)]).is_empty());
        }
        let mut advanced = before;
        advanced.push(anchor(170., 89.5, 481));
        assert_eq!(
            cloud_drops_with_anchors(pool, advanced, &[(175., 50_000)]),
            [(160., 50.)]
        );
    }
}

#[test]
fn codex_near_full_reset_starts_a_new_cycle_without_a_reset_time_change() {
    let pool = PoolCode::Codex;
    for reset_ts_sec in [0, 1000] {
        let anchors = [(100., 98.), (150., 97.), (200., 100.), (250., 99.)]
            .into_iter()
            .map(|(t, v)| AnchorRecord {
                reset_ts_sec,
                ..reading(pool, t, v)
            })
            .collect();
        assert_eq!(
            cloud_drops_with_anchors(pool, anchors, &[]),
            [(150., 100.), (250., 100.)]
        );
    }
}

#[test]
fn agy_early_debit_in_a_long_interval_can_cover_only_one_eligible_drop() {
    for pool in [PoolCode::Claude, PoolCode::Gemini] {
        let samples = [(100., 90.), (160., 89.5), (700., 89.)];
        assert!(cloud_drops(pool, &samples, &[(170., 50_000), (690., 50_000)]).is_empty());
        assert_eq!(
            cloud_drops(pool, &samples, &[(170., 20_000), (690., 100_000)]),
            [(160., 30.)]
        );
        let two = [(100., 90.), (130., 89.5), (160., 89.), (700., 88.5)];
        assert_eq!(
            cloud_drops(pool, &two, &[(170., 50_000), (690., 100_000)]),
            [(160., 50.)]
        );
    }
}

#[test]
fn codex_concurrent_rollouts_keep_first_drop_and_ignore_stale_bounce() {
    let pool = PoolCode::Codex;
    let samples = [(100., 20.), (200., 19.), (205., 20.), (214., 19.)];
    assert!(cloud_drops(pool, &samples, &[(150., 100_000), (210., 500)]).is_empty());
    assert_eq!(cloud_drops(pool, &samples, &[]), [(200., 100.)]);
    // Idle gaps do not split Codex cycles. A five-point rise does.
    assert_eq!(
        cloud_drops(
            pool,
            &[
                (100., 63.),
                (200., 62.),
                (9000., 61.),
                (9100., 66.),
                (9200., 65.)
            ],
            &[]
        ),
        [(200., 100.), (9000., 100.), (9200., 100.)]
    );

    let dir = TestDir::new();
    let mut st = dir.boot();
    st.persisted_anchors = samples
        .iter()
        .map(|&(t, v)| {
            let mut a = reading(pool, t, v);
            if t >= 205. {
                a.reset_ts_sec = 1000;
            }
            a
        })
        .collect();
    let h = st.history_snapshot(0., 250.).build_history_json().unwrap();
    assert_eq!(h["bucket_events"][1]["t"], 214.);
    assert_eq!(h["bucket_events"][1]["bp"], 100.);
}

#[test]
fn agy_settlement_credit_is_bounded_and_spent_once() {
    for pool in [PoolCode::Gemini, PoolCode::Claude] {
        let samples = [(100., 90.), (160., 89.5), (185., 89.), (210., 88.5)];
        assert!(cloud_drops(pool, &samples[..3], &[(159., 100_000)]).is_empty());
        assert_eq!(
            cloud_drops(pool, &samples, &[(159., 100_000)]),
            [(210., 50.)]
        );
        for (end, expected) in [(340., vec![]), (340.1, vec![(340.1, 50.)])] {
            assert_eq!(
                cloud_drops(
                    pool,
                    &[(100., 90.), (160., 89.5), (end, 89.)],
                    &[(159., 100_000)]
                ),
                expected
            );
        }
    }
}

#[test]
fn agy_late_flush_reserves_own_drop_and_only_spends_spare_credit_once() {
    for pool in [PoolCode::Gemini, PoolCode::Claude] {
        let samples = [(100., 90.), (160., 89.5), (200., 89.), (375., 88.5)];
        assert_eq!(
            cloud_drops(pool, &samples, &[(340., 50_000)]),
            [(160., 50.), (200., 50.)]
        );
        assert_eq!(
            cloud_drops(pool, &samples, &[(340., 100_000)]),
            [(200., 50.)]
        );
        assert_eq!(
            cloud_drops(pool, &samples, &[(340., 120_000)]),
            [(200., 30.)]
        );
        // A later settlement takes precedence over borrowing from that interval.
        assert_eq!(
            cloud_drops(pool, &samples, &[(190., 100_000)]),
            [(160., 50.)]
        );
    }
}

#[test]
fn agy_pre_cutoff_settlement_counts_but_future_tail_does_not() {
    let dir = TestDir::new();
    let mut st = dir.boot();
    let pool = PoolCode::Claude;
    for (t, v) in [(100., 90.), (150., 89.5), (175., 89.), (200., 88.5)] {
        st.record_anchor(reading(pool, t, v), false, true);
    }
    for (t, ubp) in [(149., 100_000), (220., 50_000)] {
        st.record_debit("local", "linked", synthetic_debit(t, pool, ubp))
            .unwrap();
    }
    let h = st
        .history_snapshot(50. / 3600., 210.)
        .build_history_json()
        .unwrap();
    assert!(h["recent_debits"].as_array().unwrap().is_empty());
    let events = h["bucket_events"].as_array().unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["t"], 200.);
    assert_eq!(events[0]["bp"], 50.);
}

#[test]
fn agy_final_flush_obeys_each_drop_deadline_and_next_cycle() {
    for pool in [PoolCode::Gemini, PoolCode::Claude] {
        let samples = [(100., 90.), (160., 89.5), (700., 89.5)];
        for t in [160., 340., 520., 580.] {
            assert!(cloud_drops(pool, &samples, &[(t, 50_000)]).is_empty());
        }
        assert_eq!(
            cloud_drops(pool, &samples, &[(580.1, 50_000)]),
            [(160., 50.)]
        );
        assert_eq!(
            cloud_drops(
                pool,
                &[(100., 90.), (160., 89.5), (200., 89.)],
                &[(590., 100_000)]
            ),
            [(160., 50.)]
        );
        assert_eq!(
            cloud_drops(
                pool,
                &[(100., 90.), (160., 89.5), (200., 100.)],
                &[(200., 50_000)]
            ),
            [(160., 50.)]
        );
        assert_eq!(
            cloud_drops(
                pool,
                &[(100., 90.), (160., 89.5), (700., 89.)],
                &[(590., 100_000)]
            ),
            [(160., 50.)]
        );
    }
}

#[test]
fn history_attribution_counts_agy_debit_before_unchanged_settlement_poll() {
    for pool in [PoolCode::Claude, PoolCode::Gemini] {
        let dir = TestDir::new();
        let mut st = dir.boot();
        st.record_anchor(reading(pool, 100., 6.15), false, true);
        st.record_debit("local", "linked", synthetic_debit(130., pool, 120_000))
            .unwrap();
        st.record_anchor(reading(pool, 140., 6.15), false, true);
        st.record_anchor(reading(pool, 160., 4.95), false, true);

        let h = st.history_snapshot(0., 160.).build_history_json().unwrap();
        let events = h["bucket_events"].as_array().unwrap();
        assert!(events.iter().all(|e| e["unlinked"] != true), "{pool:?}");
        assert_eq!(events.len(), 1);
    }
}

#[test]
fn history_attribution_uses_current_kappa_without_repricing_displayed_debits() {
    let dir = TestDir::new();
    let mut st = dir.boot();
    let pool = PoolCode::Claude;
    let model = "claude-opus";
    st.record_anchor(reading(pool, 100., 6.15), false, true);
    let mut debit = synthetic_debit(130., pool, 58_000);
    debit.equiv_out_tokens = 30_000;
    st.record_debit("local", model, debit).unwrap();
    st.record_anchor(reading(pool, 160., 4.95), false, true);
    st.fitter.get_or_create(model, pool).kappa_ubp_per_ktok = 4_000;

    let h = st.history_snapshot(0., 160.).build_history_json().unwrap();
    let events = h["bucket_events"].as_array().unwrap();
    assert_eq!(events.len(), 1);
    assert_ne!(events[0]["unlinked"], true);
    assert_eq!(events[0]["bp"], 58.);
    assert_eq!(h["recent_debits"][0]["delta_bp"], 58.);
}

#[test]
fn agy_confirmation_knots_ignore_reservations_and_single_poll_glitches() {
    for pool in [PoolCode::Gemini, PoolCode::Claude] {
        for (values, debit, reset, expected) in [
            ([90., 87., 89.], true, 0, None),
            ([90., 91., 90.], false, 0, None),
            ([96., 95., 100.], false, 0, Some(160.)),
            ([53., 0.52 * 100., 0.57 * 100.], false, 0, Some(160.)),
            ([96., 95., 97.], false, 1000, Some(160.)),
        ] {
            let dir = TestDir::new();
            let mut st = dir.boot();
            for (t, v) in [100., 160., 220.].into_iter().zip(values) {
                let mut a = reading(pool, t, v);
                if t == 220. {
                    a.reset_ts_sec = reset;
                }
                st.record_anchor(a, false, true);
            }
            if debit {
                st.record_debit("local", "linked", synthetic_debit(190., pool, 100_000))
                    .unwrap();
            }
            let h = st.history_snapshot(0., 230.).build_history_json().unwrap();
            let cloud: Vec<_> = h["bucket_events"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|e| e["unlinked"] == true)
                .map(|e| {
                    assert_eq!(e["bp"], 100.);
                    e["t"].as_f64().unwrap()
                })
                .collect();
            assert_eq!(
                cloud,
                expected.into_iter().collect::<Vec<_>>(),
                "{values:?}"
            );
        }
    }
}

#[test]
fn agy_history_keeps_pre_cutoff_glitches_and_holds_out_of_visible_events() {
    for pool in [PoolCode::Gemini, PoolCode::Claude] {
        for (middle, end, linked, expected_bp) in [
            (91., 90., false, None),
            (87., 89., true, None),
            (87., 89., false, Some(100.)),
        ] {
            let dir = TestDir::new();
            let mut st = dir.boot();
            // Cutoff is 10_000. Both the initial reading and the hold are outside.
            for (t, v) in [(3000., 90.), (7200., middle), (10010., end)] {
                st.record_anchor(reading(pool, t, v), false, true);
            }
            if linked {
                st.record_debit("local", "linked", synthetic_debit(4000., pool, 100_000))
                    .unwrap();
            }
            st.series.clear();
            let h = st
                .history_snapshot(1., 13600.)
                .build_history_json()
                .unwrap();
            assert_eq!(h["series"].as_array().unwrap().len(), 1);
            assert_eq!(h["series"][0]["t"], 10010.);
            assert!(h["recent_debits"].as_array().unwrap().is_empty());
            let events = h["bucket_events"].as_array().unwrap();
            assert_eq!(events.len(), usize::from(expected_bp.is_some()), "{h}");
            if let Some(bp) = expected_bp {
                assert_eq!(events[0]["t"], 10010.);
                assert_eq!(events[0]["bp"], bp);
                assert_eq!(events[0]["unlinked"], true);
            }
        }
    }
}

#[test]
fn history_uses_visible_ticks_for_restored_points_and_synthetic_drops() {
    let dir = TestDir::new();
    let mut st = dir.boot();
    for (t, v) in [(10., 95.), (100.04, 94.), (101., 93.), (200.06, 92.)] {
        st.record_anchor(reading(PoolCode::Codex, t, v), false, true);
    }
    st.series.clear();
    let h = st
        .history_snapshot((200.07 - 100.03) / 3600., 200.07)
        .build_history_json()
        .unwrap();
    for key in ["series", "bucket_events"] {
        assert_eq!(h[key].as_array().unwrap().len(), 1, "{h}");
        assert_eq!(h[key][0]["t"], 101.);
    }
}

#[test]
fn agy_history_lifts_holds_before_measuring_drops_within_each_cycle() {
    let dir = TestDir::new();
    for pool in [PoolCode::Gemini, PoolCode::Claude] {
        let mut st = dir.boot();
        for (t, v) in [
            (1., 90.),
            (61., 87.),
            (121., 90.),
            (181., 89.85),
            (241., 100.),
            (301., 99.9),
            (5000., 85.),
            (5060., 84.),
        ] {
            st.record_anchor(reading(pool, t, v), false, true);
        }
        let h = st.history_snapshot(0., 5100.).build_history_json().unwrap();
        let events = h["bucket_events"].as_array().unwrap();
        assert_eq!(events.len(), 2);
        // The isolated rebound at 121 is capped by its 89.85% neighbor.
        assert_eq!(events[0]["t"], 121.);
        assert_eq!(events[0]["bp"], 15.);
        assert_eq!(events[1]["t"], 5060.);
        assert_eq!(events[1]["bp"], 100.);
        assert!(h["recent_debits"].as_array().unwrap().is_empty());
    }
}

#[test]
fn all_time_history_keeps_newest_events_even_for_unsorted_input() {
    let dir = TestDir::new();
    let mut st = dir.boot();
    st.record_local_debit(10., PoolCode::Codex, "gpt-5", 1000, 10., 700);
    let template = st.uncompacted_debits[0].clone();
    for n in (2..=240_003).rev() {
        st.uncompacted_debits
            .push(crate::codec::ColumnarDebitRecord {
                event_ordinal: template.event_ordinal + n,
                ts_ds: template.ts_ds + n as i64,
                ..template.clone()
            });
    }
    let small = st.history_snapshot(0.0, 11.0).build_history_json().unwrap();
    assert_eq!(small["truncated"], false);
    assert_eq!(small["event_limit"], 120_000);
    // Isolate the WAL flag from the merge, then check both sides of the
    // cap with a RAM row and exactly 120,000 matching WAL rows.
    // The first retained tick can be incomplete. Even a large drop
    // beginning exactly there cannot be safely attributed to cloud.
    st.persisted_anchors = vec![
        reading(PoolCode::Codex, 12010.4, 99.),
        reading(PoolCode::Codex, 12011., 90.),
    ];
    let ram = std::mem::take(&mut st.debits);
    let h = st
        .history_snapshot(0.0, 30_000.)
        .build_history_json()
        .unwrap();
    let bucket = h["bucket_events"].as_array().unwrap();
    let recent = h["recent_debits"].as_array().unwrap();
    assert_eq!(h["truncated"], true);
    assert_eq!(h["event_limit"], 120_000);
    assert_eq!(bucket.len(), 120_000);
    assert_eq!(bucket.first().unwrap()["t"], 12010.4);
    assert_eq!(recent.len(), 80);
    assert_eq!(recent[0]["t"], 24010.3);
    assert_eq!(bucket.last().unwrap()["t"], recent[0]["t"]);
    drop(h);

    st.persisted_anchors.clear();
    st.debits = ram;
    st.uncompacted_debits.truncate(120_000);
    // A duplicate of the oldest retained row arrives after reaching the limit.
    st.uncompacted_debits.rotate_left(1);
    let truncated = |s: &NodeState| {
        s.history_snapshot(0.0, 30_000.)
            .build_history_json()
            .unwrap()["truncated"]
            .as_bool()
            .unwrap()
    };
    assert!(!truncated(&st));
    // Replace that duplicate with a distinct event that evicts the RAM row.
    st.uncompacted_debits.last_mut().unwrap().event_ordinal = template.event_ordinal + 1;
    assert!(truncated(&st));
}

#[tokio::test]
async fn age_pruning_keeps_agy_plateau_credit_across_hourly_buckets() {
    for pool in [PoolCode::Gemini, PoolCode::Claude] {
        let dir = TestDir::new();
        let mut st = dir.boot();
        st.record_anchor(reading(pool, 100., 80.), false, true);
        st.record_debit("local", "linked", synthetic_debit(150., pool, 100_000))
            .unwrap();
        // Hourly winners alone would leave a 6300s gap from 200 to 6500.
        for t in [200., 3600., 3700., 5200., 6500.] {
            st.record_anchor(reading(pool, t, 80.), false, true);
        }
        st.record_anchor(reading(pool, 6600., 79.), false, true);
        st.record_anchor(reading(PoolCode::Codex, 1_500_000., 80.), false, true);
        let check = |s: &NodeState| {
            let h = s.history_snapshot(0., 6600.).build_history_json().unwrap();
            let events = h["bucket_events"].as_array().unwrap();
            assert_eq!(events.len(), 1, "{events:?}");
            assert_eq!(events[0]["t"], 150.);
        };
        check(&st);
        let before = st.persisted_anchors.len();
        compact(st).await;
        let replay = dir.boot();
        assert!(replay.persisted_anchors.len() < before);
        check(&replay);
    }
}

#[tokio::test]
async fn compaction_retains_two_weeks_hourly_samples_and_quiet_origin_floors() {
    for with_debit in [true, false] {
        let dir = TestDir::new();
        let mut st = dir.boot();
        let pool = PoolCode::Codex;
        for i in 1..=100 {
            assert!(st.ingest_remote_envelope(
                &wire_anchor("quiet", i, i as i64 * 250, 8_000_000),
                3000.0
            ));
        }
        let floor = wire_anchor("quiet", 100, 25000, 8_000_000);
        for i in 101..=288 {
            st.record_anchor(reading(pool, i as f64 * 25.0, 80.0), true, true);
        }
        let cutoff = 90_000.0;
        for offset in [0.0, 25.0, 50.0, 14.0 * 86400.0] {
            st.record_anchor(reading(pool, cutoff + offset, 79.0), true, true);
        }
        if with_debit {
            st.record_local_debit(3000.0, pool, "gpt-5", 1000, 10.0, 700);
        }
        let result = compact(st).await;
        // Keep the initial reading and metadata transition as well as hourly samples.
        assert_eq!(result["storage"]["total_anchors_in_ram"], 10);
        let mut st = dir.boot();
        assert_eq!(st.persisted_anchors.len(), 10);
        assert_eq!(
            st.persisted_anchors
                .iter()
                .filter(|a| a.ts_sec >= cutoff)
                .count(),
            4
        );
        assert!(st
            .persisted_anchors
            .iter()
            .any(|a| a.origin_node == "quiet" && a.source_version == Some((3, 100))));
        assert_eq!(st.pools[0].rem_pct, Some(79.0));
        let mut replay = floor;
        replay.ts_ds = 20_000_000;
        assert!(!st.ingest_remote_envelope(&replay, 2_000_000.0));
        assert_eq!(st.pools[0].rem_pct, Some(79.0));
    }
}

#[tokio::test]
async fn simultaneous_inbound_websockets_relay_both_ways_and_cleanup() {
    use crate::codec::{E2eeCipher, WireDeltaState};
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::{connect_async, tungstenite::Message};
    let dir = TestDir::new();
    let mut node = dir.boot();
    // Pool order would put Gemini outside the receiver's 128-sequence window.
    node.seq_counter = 99;
    node.record_anchor(reading(PoolCode::Gemini, 999.0, 70.0), true, true);
    node.seq_counter = 499;
    node.record_anchor(reading(PoolCode::Codex, 1000.0, 80.0), true, true);
    let originals = std::mem::take(&mut node.outbound_queue);
    let cipher = E2eeCipher::from_psk(&node.config.cluster_psk);
    let state = Arc::new(RwLock::new(node));
    let (_stop, shutdown) = tokio::sync::watch::channel(false);
    let ctx = ApiCtx {
        history_workers: Arc::new(tokio::sync::Semaphore::new(2)),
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
        let mut received = std::collections::HashMap::new();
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
            received.insert(name, bytes.len() as u64);
            for frame in cipher.open_any(&bytes).unwrap() {
                rx.decode_envelope(&frame).unwrap();
            }
            let bytes = ws.next().await.unwrap().unwrap().into_data();
            *received.get_mut(name).unwrap() += bytes.len() as u64;
            let frames = cipher.open_any(&bytes).unwrap();
            let receiver_dir = TestDir::new();
            let mut receiver = receiver_dir.boot_as(name);
            assert_eq!(frames.len(), 2);
            for (frame, original) in frames.iter().zip(&originals) {
                let anchor = rx.decode_envelope(frame).unwrap();
                assert!(receiver.ingest_remote_envelope(&anchor, 1000.0));
                assert_eq!(anchor.origin_name, original.origin_name);
                assert_eq!(anchor.incarnation, original.incarnation);
                assert_eq!(anchor.seq, original.seq);
                assert_eq!(anchor.ts_ds, original.ts_ds);
            }
            assert_eq!(
                receiver.pools[PoolCode::Gemini as usize].rem_pct,
                Some(70.0)
            );
            assert_eq!(receiver.pools[PoolCode::Codex as usize].rem_pct, Some(80.0));

            // Even if a receiver only persisted Codex seq=500 and restarted (restoring
            // the shared 128-sequence window at 500), an unseen Gemini seq=100 must still
            // be accepted while duplicate Codex seq=500 and stale Gemini <=100 are dropped.
            let partial_dir = TestDir::new();
            let mut partial = partial_dir.boot_as(name);
            assert!(partial.ingest_remote_envelope(&originals[1], 1000.0));
            partial.store.flush_wal().unwrap();
            drop(partial);
            let mut restored = partial_dir.boot_as(name);
            assert!(!restored.ingest_remote_envelope(&originals[1], 1001.0));
            assert!(restored.ingest_remote_envelope(&originals[0], 1001.0));
            assert!(!restored.ingest_remote_envelope(&originals[0], 1002.0));
            assert_eq!(
                restored.pools[PoolCode::Gemini as usize].rem_pct,
                Some(70.0)
            );
            assert_eq!(restored.pools[PoolCode::Codex as usize].rem_pct, Some(80.0));
            // A timestamp-stale anchor from another origin or newer seq must return false
            // (never re-relayed) and record its version so duplicates are also dropped.
            let mut ts_stale = originals[0].clone();
            ts_stale.seq = 101;
            ts_stale.ts_ds = 9000; // older than Gemini last_anchor_ts (999.0)
            assert!(!restored.ingest_remote_envelope(&ts_stale, 1003.0));
            assert!(!restored.ingest_remote_envelope(&ts_stale, 1004.0));
            assert_eq!(
                restored.pools[PoolCode::Gemini as usize].rem_pct,
                Some(70.0)
            );

            let mut hb = envelope(
                1,
                WirePayload::Heartbeat {
                    active_flights: 0,
                    mode_code: 0,
                    echo_seq: 0,
                },
            );
            hb.origin_name = name.into();
            let packet = cipher.seal_batch(&tx.encode_link(&[hb]));
            ws.send(Message::Binary(packet.into())).await.unwrap();
            let bytes = ws.next().await.unwrap().unwrap().into_data();
            *received.get_mut(name).unwrap() += bytes.len() as u64;
            let frames = cipher.open_any(&bytes).unwrap();
            let ack = rx.decode_envelope(&frames[0]).unwrap();
            assert!(matches!(
                ack.payload,
                WirePayload::Heartbeat { echo_seq: 1, .. }
            ));
        }
        for forward in [true, false] {
            let (src, dst, rx, name) = if forward {
                (&mut a, &mut b, &mut rx_b, "a")
            } else {
                (&mut b, &mut a, &mut rx_a, "b")
            };
            let mut env = remote_debit(2);
            env.origin_name = name.into();
            let tx = if forward { &mut tx_a } else { &mut tx_b };
            let bytes = cipher.seal_batch(&tx.encode_link(&[env]));
            src.send(Message::Binary(bytes.into())).await.unwrap();
            let bytes = dst.next().await.unwrap().unwrap().into_data();
            *received.get_mut(if forward { "b" } else { "a" }).unwrap() += bytes.len() as u64;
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
        // A client can receive the packet before the server acquires the stats lock.
        while state.read().await.codec_stats.packets_tx < 8 {
            tokio::task::yield_now().await;
        }
        {
            let g = state.read().await;
            assert_eq!(g.link_stats.len(), 2);
            assert_eq!(g.codec_stats.packets_tx, 8);
            assert_eq!(g.codec_stats.wire_bytes_tx, received.values().sum::<u64>());
            for (id, link) in &g.link_stats {
                assert!(id.starts_with("ws-in-"));
                assert_eq!(link.tx_packets, 4);
                assert_eq!(link.tx_header_bytes, 4 * crate::mesh::L3_L4_OVERHEAD_TCP);
                assert_eq!(link.tx_wire_bytes, received[link.peer_name.as_str()]);
                assert_eq!(link.rx_packets, 3);
                assert_eq!(
                    link.monthly_actual_mb * crate::state::MB,
                    (link.tx_wire_bytes
                        + link.rx_wire_bytes
                        + link.tx_header_bytes
                        + link.rx_header_bytes) as f64
                );
            }
        }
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
fn newer_same_origin_snapshot_supersedes_higher_weight_in_either_order() {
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
        (16, 125, 4)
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

const DCA_ORDERS: [[usize; 3]; 6] = [
    [0, 1, 2],
    [0, 2, 1],
    [1, 0, 2],
    [1, 2, 0],
    [2, 0, 1],
    [2, 1, 0],
];

#[test]
fn delayed_cloud_adjustments_respect_pool_window_and_threshold() {
    let dir = TestDir::new();
    let mut st = dir.boot();
    let pool = PoolCode::Codex;
    st.record_anchor(reading(pool, 1000.0, 80.0), false, true);
    st.record_anchor(reading(pool, 1060.0, 79.7), false, true);
    for (ts, source) in [
        (999.9, pool),
        (1060.0, pool),
        (1060.1, pool),
        (1030.0, PoolCode::Gemini),
    ] {
        st.apply_debit_to_ram(&synthetic_debit(ts, source, 5000), "remote", "model");
    }
    assert_eq!(st.cloud_bursts[0][0].delta_pct, 0.30);
    st.apply_debit_to_ram(&synthetic_debit(1000.0, pool, 5000), "remote", "model");
    assert_eq!(st.cloud_bursts[0][0].delta_pct, 0.25);
    st.apply_debit_to_ram(&synthetic_debit(1000.1, pool, 1), "remote", "model");
    assert!(st.cloud_bursts.iter().all(|q| q.is_empty()));
}

#[test]
fn closing_tick_debit_preserves_cloud_burst_in_both_arrival_orders() {
    let run = |anchor_first| {
        let dir = TestDir::new();
        let mut st = dir.boot();
        let pool = PoolCode::Codex;
        st.record_anchor(reading(pool, 1000.0, 80.0), false, true);
        let close = reading(pool, 1060.0, 79.7);
        if anchor_first {
            st.record_anchor(close.clone(), false, true);
        }
        st.record_local_debit(1060.0, pool, "gpt-5", 100_000, 10.0, 700);
        if !anchor_first {
            st.record_anchor(close, false, true);
        }
        let rate = st.build_live_json(1060.0)["codex"]["rate_cloud"].clone();
        assert_eq!(st.pools[0].rem_pct, Some(79.7 - 0.095));
        assert_eq!(st.cloud_bursts[0][0].delta_pct, 0.30);
        assert_eq!(rate, 9.0);
        (st.pools[0].rem_pct, st.cloud_bursts, rate)
    };
    assert_eq!(run(true), run(false));
}

fn window_messages(tokens: u64, amount: i64, kappa: i64, server_rem_ubp: i64) -> [MeshEnvelope; 3] {
    let mut debit = remote_debit(1);
    debit.ts_ds = 10_100;
    if let WirePayload::DebitResidual {
        actual_ubp,
        equiv_out_tokens,
        ..
    } = &mut debit.payload
    {
        *actual_ubp = amount;
        *equiv_out_tokens = tokens;
    }
    // Leave sequence 2 for a delayed snapshot preceding this calibration.
    let mut curve = remote_curve(3, 1, kappa, 2);
    curve.ts_ds = 10_600;
    let mut anchor = envelope(
        4,
        WirePayload::AnchorResidual {
            pool: PoolCode::Codex,
            server_rem_ubp,
            window_5h_ubp: -1,
            reset_ts_sec: 0,
            credits_x100: -1,
        },
    );
    anchor.ts_ds = 10_600;
    [debit, curve, anchor]
}

#[tokio::test]
async fn delayed_linked_debit_clears_provisional_cloud_rate_in_every_order() {
    let pool = PoolCode::Codex;
    let messages = window_messages(300_000, 28_500, 95, 7_970_000);
    for order in DCA_ORDERS {
        let dir = TestDir::new();
        let mut st = dir.boot();
        st.record_anchor(reading(pool, 1000.0, 80.0), false, true);
        for i in order {
            assert!(st.ingest_remote_envelope(&messages[i], 1060.0));
            if i == 2 && st.debits.is_empty() {
                assert_eq!(st.build_live_json(1060.0)["codex"]["rate_cloud"], 9.0);
            }
        }
        let check = |st: &NodeState| {
            assert!(st.cloud_bursts.iter().all(|q| q.is_empty()), "{order:?}");
            assert_eq!(
                st.build_live_json(1060.0)["codex"]["rate_cloud"],
                0.0,
                "{order:?}"
            );
        };
        check(&st);
        compact(st).await;
        check(&dir.boot());
    }
}

#[tokio::test]
async fn anchor_curve_and_debit_permutations_train_once_across_compaction() {
    let pool = PoolCode::Codex;
    let messages = window_messages(100_000, 1000, 132, 7_980_000);
    let profile = |s: &NodeState| {
        let p = &s.fitter.profiles["gpt-5"];
        (
            p.kappa_ubp_per_ktok,
            p.kappa_weight,
            p.calibrated_until_ts_ds,
            p.calibration_provisional,
        )
    };
    for prior in [None, Some((132, 2)), Some((150, 8))] {
        for order in DCA_ORDERS {
            let dir = TestDir::new();
            let mut st = dir.boot();
            assert_eq!(profile(&st), (95, 1, 0, false));
            if let Some((kappa, weight)) = prior {
                let mut previous = remote_curve(1, 1, kappa, weight);
                previous.origin_name = "prior".into();
                assert!(st.ingest_remote_envelope(&previous, 1000.0));
                assert_eq!(profile(&st), (kappa, weight, 10000, false));
            }
            st.record_anchor(reading(pool, 1000.0, 80.0), false, true);
            for i in order {
                assert!(st.ingest_remote_envelope(&messages[i], 1060.0));
                if prior == Some((132, 2)) && order == [0, 2, 1] && i == 2 {
                    assert_eq!(profile(&st), (156, 3, 10600, true));
                }
            }
            let verify = |st: &NodeState| {
                assert_eq!(profile(st), (132, 2, 10600, false), "{prior:?} {order:?}");
                assert_eq!(st.pools[0].rem_pct, Some(79.8), "{prior:?} {order:?}");
                assert_eq!(st.debits.len(), 1);
                assert_eq!(st.fitter.profiles["gpt-5"].residual_samples, 1);
            };
            verify(&st);
            compact(st).await;
            let mut st = dir.boot();
            verify(&st);
            let mut old = remote_curve(2, 1, 200, 9);
            old.ts_ds = 10500;
            assert!(st.ingest_remote_envelope(&old, 1070.0));
            verify(&st);
            let mut next = remote_curve(5, 3, 120, 1);
            next.ts_ds = 11000;
            assert!(st.ingest_remote_envelope(&next, 1100.0));
            assert_eq!(profile(&st), (120, 1, 11000, false));
        }
    }
}

#[tokio::test]
async fn provisional_calibration_survives_wire_and_replay_until_authority_arrives() {
    use crate::codec::WireDeltaState;
    let dir = TestDir::new();
    let mut st = dir.boot();
    let pool = PoolCode::Codex;
    st.record_anchor(reading(pool, 1000.0, 80.0), false, true);
    st.record_local_debit(1010.0, pool, "gpt-5", 100_000, 10.0, 700);
    let mut anchor = reading(pool, 1060.0, 79.8);
    anchor.origin_node = "remote".into();
    st.record_anchor(anchor.clone(), false, true);
    let curve = st.outbound_queue.back().unwrap();
    let mut rx = WireDeltaState::default();
    let mut decoded = WireDeltaState::default()
        .encode_link(std::slice::from_ref(curve))
        .iter()
        .map(|frame| rx.decode_envelope(frame).unwrap())
        .last()
        .unwrap();
    assert!(matches!(
        decoded.payload,
        WirePayload::CurveCrdt {
            calibration_provisional: true,
            ..
        }
    ));
    decoded.origin_name = "other".into();
    assert!(st.ingest_remote_envelope(&decoded, 1060.0));
    compact(st).await;
    let mut st = dir.boot();
    let p = &st.fitter.profiles["gpt-5"];
    assert!(p.calibration_provisional && p.by_origin["other"].calibration_provisional);
    assert_eq!(
        (
            p.kappa_ubp_per_ktok,
            p.kappa_weight,
            p.calibrated_until_ts_ds
        ),
        (132, 2, 10600)
    );
    let mut curve = remote_curve(2, 1, 100, 1);
    curve.ts_ds = 10600;
    assert!(st.ingest_remote_envelope(&curve, 1060.0));
    let p = &st.fitter.profiles["gpt-5"];
    assert_eq!(
        (
            p.kappa_ubp_per_ktok,
            p.kappa_weight,
            p.calibration_provisional
        ),
        (100, 1, false)
    );
    st.record_local_debit(1070.0, pool, "gpt-5", 100_000, 10.0, 700);
    anchor.ts_sec = 1120.0;
    anchor.rem_pct = 79.6;
    st.record_anchor(anchor, false, true);
    let p = &st.fitter.profiles["gpt-5"];
    assert_eq!(
        (p.calibrated_until_ts_ds, p.calibration_provisional),
        (11200, true)
    );
    let before = st.fitter.clone();
    compact(st).await;
    assert_eq!(dir.boot().fitter, before);
}

#[tokio::test]
async fn two_calibrated_peers_exchange_authoritative_curves_and_anchors() {
    let a = TestDir::new();
    let b = TestDir::new();
    let prepare = |dir: &TestDir, id: &str, weight| {
        let mut st = dir.boot_as(id);
        let pool = PoolCode::Codex;
        let mut base = reading(pool, 1000.0, 80.0);
        base.origin_node = id.into();
        st.record_anchor(base.clone(), false, true);
        assert!(st.ingest_remote_envelope(&remote_curve(1, 1, 132, weight), 1000.0));
        st.record_local_debit(1010.0, pool, "gpt-5", 100_000, 10.0, 700);
        base.ts_sec = 1060.0;
        base.rem_pct = 79.8;
        st.record_anchor(base, true, true);
        st
    };
    let mut left = prepare(&a, "left", 2);
    let mut right = prepare(&b, "right", 6);
    for e in &right.outbound_queue {
        assert!(left.ingest_remote_envelope(e, 1060.0));
    }
    for e in left.outbound_queue.iter().rev() {
        let won = right.ingest_remote_envelope(e, 1060.0);
        assert_eq!(
            won,
            !matches!(e.payload, WirePayload::AnchorResidual { .. })
        );
    }
    let verify = |st: &NodeState| {
        let p = &st.fitter.profiles["gpt-5"];
        assert_eq!(
            (
                p.kappa_ubp_per_ktok,
                p.kappa_weight,
                p.calibrated_until_ts_ds,
                p.calibration_provisional
            ),
            // The weight-six peer is established, so 132 advances by at most 10%.
            (145, 7, 10600, false)
        );
        assert_eq!(st.pools[0].rem_pct, Some(79.8));
        assert_eq!(st.debits.len(), 2);
    };
    verify(&left);
    verify(&right);
    compact(left).await;
    compact(right).await;
    verify(&a.boot_as("left"));
    verify(&b.boot_as("right"));
}

#[test]
fn equal_frontier_authorities_choose_weight_then_kappa_across_origins() {
    for order in [[0, 1, 2], [2, 1, 0]] {
        let dir = TestDir::new();
        let mut st = dir.boot();
        for i in order {
            let (origin, kappa, weight) =
                [("first", 155, 3), ("second", 152, 3), ("third", 175, 2)][i];
            let mut e = remote_curve(1, 1, kappa, weight);
            e.origin_name = origin.into();
            assert!(st.ingest_remote_envelope(&e, 1000.0));
        }
        let p = &st.fitter.profiles["gpt-5"];
        assert_eq!((p.kappa_ubp_per_ktok, p.kappa_weight), (155, 3));
    }
}

#[tokio::test]
async fn later_debits_survive_delayed_anchor_and_history_eviction() {
    let dir = TestDir::new();
    let mut st = dir.boot();
    let pool = PoolCode::Codex;
    let mut later = remote_debit(1);
    later.ts_ds = 10700;
    assert!(st.ingest_remote_envelope(&later, 1070.0));
    for seq in 2..=6002 {
        assert!(st.ingest_remote_envelope(&remote_debit(seq), 1070.0));
    }
    st.prune_rates(100_000.0);
    st.record_anchor(reading(pool, 1060.0, 80.0), false, true);
    assert_eq!(st.pools[0].rem_pct, Some(79.99));
    compact(st).await;
    let mut st = dir.boot();
    assert_eq!(st.pools[0].rem_pct, Some(79.99));
    st.record_anchor(reading(pool, 1070.0, 79.0), false, true);
    assert_eq!(st.pools[0].rem_pct, Some(78.99));
    st.record_anchor(reading(pool, 1070.1, 79.0), false, true);
    assert_eq!(st.pools[0].rem_pct, Some(78.99));
}

#[tokio::test]
async fn replay_restores_incarnation_floor_from_debits_and_curves() {
    for curve in [false, true] {
        let dir = TestDir::new();
        let mut st = dir.boot();
        let mut durable = if curve {
            remote_curve(10, 1, 132, 2)
        } else {
            remote_debit(10)
        };
        durable.incarnation = 11;
        assert!(st.ingest_remote_envelope(&durable, 1000.0));
        let mut older = remote_debit(11);
        older.incarnation = 9;
        assert!(st.ingest_remote_envelope(&older, 1000.0));
        compact(st).await;
        let mut st = dir.boot();
        let mut snapshot = active_snapshot();
        assert!(!st.ingest_remote_envelope(&snapshot, 1001.0));
        snapshot.incarnation = 11;
        assert!(st.ingest_remote_envelope(&snapshot, 1001.0));
        assert_eq!(st.remote_flights["remote"][0].incarnation, 11);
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
async fn shutdown_waits_for_archive_cleanup_even_after_request_cancellation() {
    for detach in [false, true] {
        let dir = TestDir::new();
        let mut st = dir.boot();
        assert!(st.ingest_remote_envelope(&remote_debit(1), 1000.0));
        let tracker = st.compactions.clone();
        let (started, release) = tracker
            .before_readback
            .get_or_init(|| (tokio::sync::Notify::new(), std::sync::Barrier::new(2)));
        let state = Arc::new(RwLock::new(st));
        let (stop, shutdown) = tokio::sync::watch::channel(false);
        let ctx = ApiCtx {
            history_workers: Arc::new(tokio::sync::Semaphore::new(2)),
            state: state.clone(),
            shutdown,
            config_path: PathBuf::new(),
            config_generation: tokio::sync::watch::channel(1).0,
            probe_ready: tokio::sync::watch::channel(1).1,
            force_tx: mpsc::channel(1).0,
            relay_tx: broadcast::channel(1).0,
        };
        let mut request = tokio::spawn(post_compact_archive(State(ctx)));
        started.notified().await;
        if detach {
            request.abort();
            assert!((&mut request).await.unwrap_err().is_cancelled());
        }
        // Buffer a write after the snapshot so final flush is observable.
        let mut g = state.write().await;
        let archive = g.store.archive_dir.clone();
        let accepted = g.ingest_remote_envelope(&remote_debit(2), 1001.0);
        drop(g);
        {
            let shutdown = crate::shutdown_and_flush(&state, stop, tokio::task::JoinSet::new());
            tokio::pin!(shutdown);
            let waiting = futures_util::poll!(&mut shutdown).is_pending();
            let buffered = state.read().await.store.metrics.wal_records_buffered;
            let staged = fs::read_dir(&archive).unwrap().count();
            release.wait();
            assert!(waiting && accepted && buffered > 0);
            assert_eq!(staged, 1);
            shutdown.await.unwrap();
        }
        assert_eq!(fs::read_dir(&archive).unwrap().count(), 0);
        assert_eq!(state.read().await.store.metrics.wal_records_buffered, 0);
        if !detach {
            let result = request.await.unwrap().0;
            assert!(result["error"]
                .as_str()
                .unwrap()
                .contains("archive staging cancelled"));
        }
        // No archive was published and both admitted records are durable.
        drop(state);
        assert_eq!(dir.boot().uncompacted_debits.len(), 2);
    }
}

#[tokio::test]
async fn shutdown_drains_active_http_and_persists_every_admitted_debit() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let dir = TestDir::new();
    let state = Arc::new(RwLock::new(dir.boot()));
    let (stop, shutdown) = tokio::sync::watch::channel(false);
    let ctx = ApiCtx {
        history_workers: Arc::new(tokio::sync::Semaphore::new(2)),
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

#[tokio::test]
async fn legacy_versioned_remote_anchor_recovers_without_a_relay_budget() {
    let dir = TestDir::new();
    let mut st = dir.boot();
    let mut anchor = reading(PoolCode::Codex, 1000.0, 80.0);
    anchor.origin_node = "peer".into();
    anchor.source_version = Some((3, 10));
    assert!(st.record_anchor(anchor, false, true));
    assert!(st.ws_anchors[0].is_none());
    compact(st).await;
    let mut recovered = dir.boot();
    assert_eq!(recovered.pools[0].rem_pct, Some(80.0));
    assert!(recovered.ws_anchors[0].is_none());
    assert!(!recovered.ingest_remote_envelope(&wire_anchor("peer", 9, 10_100, 7_900_000), 1010.0));
}

#[test]
fn delayed_anchors_can_open_a_window_beyond_the_original_calibration_limit() {
    let dir = TestDir::new();
    let pool = PoolCode::Codex;
    let mut st = dir.boot();
    assert!(st.record_anchor(reading(pool, 1000.0, 80.0), false, true));
    st.record_local_debit(8230.0, pool, "gpt-5", 100_000, 10.0, 700);
    st.prune_rates(30.0 * 3600.0);
    assert!(st.record_anchor(reading(pool, 8100.0, 79.8), false, true));
    assert!(st.record_anchor(reading(pool, 8300.0, 79.6), false, true));
    st.store.flush_wal().unwrap();
    let live = st.fitter.clone();
    drop(st);
    let replay = dir.boot();
    let p = &replay.fitter.profiles["gpt-5"];
    assert_eq!((p.kappa_ubp_per_ktok, p.oos_windows), (132, 1));
    assert_eq!(
        replay.fitter.anchor_validation[0].signed_err_sum_ubp,
        -10_500
    );
    assert_eq!(live, replay.fitter);
}

#[test]
fn delayed_calibration_after_thirty_hours_matches_wal_recovery() {
    let dir = TestDir::new();
    let pool = PoolCode::Codex;
    let mut st = dir.boot();
    st.record_anchor(reading(pool, 1000.0, 80.0), false, true);
    for ts in [1000.0, 1010.0, 8100.0, 8199.9] {
        st.record_local_debit(ts, pool, "gpt-5", 25_000, 10.0, 700);
    }
    st.prune_rates(1000.0 + 30.0 * 3600.0);
    st.record_anchor(reading(pool, 8199.9, 79.8), false, true);
    st.store.flush_wal().unwrap();
    let live = st.fitter.clone();
    drop(st);
    let recovered = dir.boot();
    assert_eq!(
        recovered.fitter.anchor_validation[0].signed_err_sum_ubp,
        -12_875
    );
    assert_eq!(recovered.fitter.profiles["gpt-5"].oos_windows, 1);
    assert_eq!(live, recovered.fitter);
}

#[tokio::test]
async fn same_tick_rollback_preserves_newer_peer_calibration_across_restart() {
    let pool = PoolCode::Codex;
    let model = "gpt-5";
    let prepare = |dir: &TestDir, id: &str, end: f64, remaining| {
        let mut st = dir.boot_as(id);
        let poll = |t, rem| AnchorRecord {
            origin_node: id.into(),
            ..reading(pool, t, rem)
        };
        assert!(st.record_anchor(poll(end - 60., 80.), false, true));
        st.record_local_debit(end - 10., pool, model, 100_000, 10., 700);
        assert!(st.record_anchor(poll(end, remaining), false, true));
        st
    };
    let selected = |st: &NodeState| {
        let p = &st.fitter.profiles[model];
        (p.calibrated_until_ts_ds, p.kappa_ubp_per_ktok)
    };
    for rollback_first in [false, true] {
        let a = TestDir::new();
        let b = TestDir::new();
        let mut left = prepare(&a, "local", 100., 79.8);
        let mut right = prepare(&b, "peer", 150., 79.9);
        let earlier = selected(&left);
        let expected = selected(&right);
        assert_eq!((earlier.0, expected.0), (1000, 1500));
        assert_ne!(earlier.1, expected.1);
        assert!(right.ingest_remote_envelope(left.outbound_queue.back().unwrap(), 150.));
        assert!(left.ingest_remote_envelope(right.outbound_queue.back().unwrap(), 150.));
        assert_eq!(selected(&left), expected);
        assert_eq!(selected(&right), expected);

        left.record_local_debit(160., pool, model, 100_000, 10., 700);
        assert!(left.record_anchor(reading(pool, 200., 79.6), false, true));
        let tentative = left.outbound_queue.back().unwrap().clone();
        assert_eq!(tentative.ts_ds, 2000);
        if !rollback_first {
            assert!(right.ingest_remote_envelope(&tentative, 200.));
            assert_eq!(selected(&right), selected(&left));
            assert_eq!(selected(&right).0, 2000);
        }
        // The larger same-tick drop fails the dirty-window check on A.
        assert!(left.record_anchor(reading(pool, 200., 77.), false, true));
        let rollback = left.outbound_queue.back().unwrap();
        assert!(rollback.seq > tentative.seq);
        assert!(right.ingest_remote_envelope(rollback, 200.));
        if rollback_first {
            assert!(right.ingest_remote_envelope(&tentative, 200.));
        }
        let verify = |st: &NodeState| {
            assert_eq!(selected(st), expected);
            let local = &st.fitter.profiles[model].by_origin["local"];
            assert_eq!(
                (local.calibrated_until_ts_ds, local.kappa_ubp_per_ktok),
                earlier
            );
        };
        verify(&left);
        verify(&right);
        assert_eq!(rollback.ts_ds, earlier.0);
        assert!(matches!(
            rollback.payload,
            WirePayload::CurveCrdt {
                kappa_weight: 2,
                ..
            }
        ));
        compact(left).await;
        compact(right).await;
        verify(&a.boot());
        verify(&b.boot_as("peer"));
    }
}

#[tokio::test]
async fn published_third_window_reanchor_is_retracted_on_both_peers_after_restart() {
    use crate::codec::WireDeltaState;
    let a = TestDir::new();
    let b = TestDir::new();
    let mut sender = a.boot();
    let mut receiver = b.boot_as("receiver");
    let pool = PoolCode::Claude;
    let model = "claude-opus-4";
    let price = |s: &NodeState| s.fitter.profiles[model].kappa_ubp_per_ktok;
    let transmit = |env: &MeshEnvelope, st: &mut NodeState| {
        let mut rx = WireDeltaState::default();
        let wire = WireDeltaState::default().encode_link(std::slice::from_ref(env));
        let curve = wire
            .iter()
            .map(|frame| rx.decode_envelope(frame).unwrap())
            .last()
            .unwrap();
        assert!(st.ingest_remote_envelope(&curve, 2080.));
    };
    sender.record_anchor(reading(pool, 1000., 90.), false, true);
    for i in 1..=6 {
        let t = 1000. + i as f64 * 180.;
        sender.record_local_debit(t - 130., pool, model, 40_000, 5., 500);
        let remaining = 90. - 1.4 * i.min(3) as f64 - 3. * (i - 3).max(0) as f64;
        sender.record_anchor(reading(pool, t - 120., remaining), false, true);
        sender.record_anchor(reading(pool, t, remaining), false, true);
    }
    assert_eq!(sender.fitter.dirty_windows_rejected, 2);
    assert_eq!(price(&sender), 5500);
    let stale = sender.outbound_queue.back().unwrap().clone();
    assert!(matches!(stale.payload, WirePayload::CurveCrdt { .. }));
    transmit(&stale, &mut receiver);
    assert_eq!(price(&receiver), 5500);
    assert!(sender.record_anchor(reading(pool, 2080., 68.), false, true));
    assert!(!sender.outbound_queue.iter().any(|e| e.seq == stale.seq));
    let correction = sender.outbound_queue.back().unwrap();
    assert_eq!(correction.ts_ds, 15_400); // Last accepted window ended at 1540s.
    transmit(correction, &mut receiver);
    let c = TestDir::new();
    let mut reversed = c.boot_as("reversed");
    transmit(correction, &mut reversed);
    transmit(&stale, &mut reversed);
    assert_eq!(price(&reversed), 3500);
    for (st, dir, id) in [(sender, &a, "local"), (receiver, &b, "receiver")] {
        assert_eq!(price(&st), 3500);
        assert_eq!(st.fitter.profiles[model].kappa_weight, 4);
        compact(st).await;
        let restored = dir.boot_as(id);
        assert_eq!(price(&restored), 3500);
        assert_eq!(restored.fitter.profiles[model].kappa_weight, 4);
    }
}

#[test]
fn same_tick_rollback_does_not_republish_a_stale_peer_price() {
    let a = TestDir::new();
    let b = TestDir::new();
    let mut left = a.boot();
    let mut right = b.boot_as("peer");
    let pool = PoolCode::Codex;
    let model = "gpt-5";
    let peer_poll = |t, v| AnchorRecord {
        origin_node: "peer".into(),
        ..reading(pool, t, v)
    };
    right.record_anchor(peer_poll(880., 80.), false, true);
    right.record_local_debit(900., pool, model, 100_000, 10., 700);
    right.record_anchor(peer_poll(940., 79.8), false, true);
    assert!(left.ingest_remote_envelope(right.outbound_queue.back().unwrap(), 940.));
    // Only the peer sees its second update until after the rollback.
    right.record_local_debit(950., pool, model, 100_000, 10., 700);
    right.record_anchor(peer_poll(1000., 79.7), false, true);
    let latest = right.outbound_queue.back().unwrap().clone();
    let price = |s: &NodeState| {
        let p = &s.fitter.profiles[model];
        (
            p.kappa_ubp_per_ktok,
            p.kappa_weight,
            p.calibrated_until_ts_ds,
        )
    };
    let expected = price(&right);
    assert_ne!(price(&left).0, expected.0);

    left.record_anchor(reading(pool, 1000., 79.7), false, true);
    left.record_local_debit(1010., pool, model, 100_000, 10., 700);
    left.record_anchor(reading(pool, 1060., 79.5), false, true);
    assert!(right.ingest_remote_envelope(left.outbound_queue.back().unwrap(), 1060.));
    assert_ne!(price(&right), expected);
    assert!(left.record_anchor(reading(pool, 1060., 77.), false, true));
    let rollback = left.outbound_queue.back().unwrap();
    assert_eq!(rollback.ts_ds, 0);
    assert!(matches!(
        rollback.payload,
        WirePayload::CurveCrdt {
            kappa_weight: 0,
            ..
        }
    ));
    assert!(right.ingest_remote_envelope(rollback, 1060.));
    assert!(left.ingest_remote_envelope(&latest, 1061.));
    for st in [&left, &right] {
        let local = &st.fitter.profiles[model].by_origin["local"];
        assert_eq!(
            (
                local.step_count,
                local.kappa_weight,
                local.kappa_ubp_per_ktok
            ),
            (1, 0, 0)
        );
        assert_eq!(price(st), expected);
    }
}

#[test]
fn retracting_the_only_calibrated_origin_restores_the_prior() {
    let dir = TestDir::new();
    let mut st = dir.boot();
    assert!(st.ingest_remote_envelope(&remote_curve(1, 2, 300, 5), 1000.));
    assert!(st.ingest_remote_envelope(&remote_curve(2, 2, 0, 1 << 63), 1000.));
    let p = &st.fitter.profiles["gpt-5"];
    assert_eq!((p.kappa_ubp_per_ktok, p.kappa_weight), (95, 1));
    assert_eq!(p.calibrated_until_ts_ds, 0);
    assert!(!p.calibration_provisional);
    assert_eq!(p.status, "prior");
    assert_eq!(p.step_count, 2);
}

#[test]
fn wal_and_wire_curve_weights_are_normalized_before_selection() {
    use crate::fitting::OriginFitStats;
    let flag = 1u64 << 63;
    let cap = (1u64 << 62) - 1;
    for (raw, weight) in [(flag | 3, 3), (flag, 0), (flag - 1, cap), (u64::MAX, cap)] {
        let dir = TestDir::new();
        let mut st = dir.boot();
        let event_ordinal = st.store.alloc_ordinal();
        st.store.stage_curve(crate::storage::CurveRecord {
            event_ordinal,
            origin: "remote".into(),
            model: "gpt-5".into(),
            pool: PoolCode::Codex,
            stats: OriginFitStats {
                debit_seq_frontier: (3, 1),
                calibration_version: (3, 1),
                calibrated_until_ts_ds: 10000,
                kappa_weight: raw,
                kappa_ubp_per_ktok: 300,
                ..Default::default()
            },
        });
        st.store.flush_wal().unwrap();
        drop(st);
        let replayed = dir.boot();
        let peer = TestDir::new();
        let mut live = peer.boot();
        assert!(live.ingest_remote_envelope(&remote_curve(1, 0, 300, raw), 1000.));
        for st in [&replayed, &live] {
            let p = &st.fitter.profiles["gpt-5"];
            let stats = &p.by_origin["remote"];
            assert_eq!(stats.kappa_weight, weight);
            assert_eq!(stats.kappa_ubp_per_ktok, if weight == 0 { 0 } else { 300 });
            assert_eq!(p.kappa_weight, weight.max(1));
            assert_eq!(p.kappa_ubp_per_ktok, if weight == 0 { 95 } else { 300 });
            let json = st.build_node_telemetry_json(1000.);
            let model = json["fitting"]["models"]
                .as_array()
                .unwrap()
                .iter()
                .find(|m| m["model"] == "gpt-5")
                .unwrap();
            assert_eq!(model["kappa_weight"], weight.max(1));
        }
    }
}

#[test]
fn calibration_weight_saturates_without_marking_a_correction() {
    let dir = TestDir::new();
    let mut st = dir.boot();
    let cap = (1u64 << 62) - 1;
    let pool = PoolCode::Codex;
    assert!(st.ingest_remote_envelope(&remote_curve(1, 1, 100, cap), 1000.));
    st.record_anchor(reading(pool, 1000., 80.), false, true);
    st.record_local_debit(1010., pool, "gpt-5", 100_000, 10., 700);
    st.record_anchor(reading(pool, 1060., 79.9), false, true);
    let p = &st.fitter.profiles["gpt-5"];
    assert_eq!(p.kappa_weight, cap);
    assert_eq!(p.by_origin["local"].kappa_weight, cap);
    assert!(matches!(st.outbound_queue.back().unwrap().payload,
        WirePayload::CurveCrdt { kappa_weight, .. } if kappa_weight == cap));
}

#[tokio::test]
async fn invalid_peer_prices_never_reach_the_curve_log() {
    let dir = TestDir::new();
    let mut st = dir.boot();
    for (i, k) in [-1, 0, 14, 20_001].into_iter().enumerate() {
        assert!(!st.ingest_remote_envelope(&remote_curve(i as u64 + 1, 1, k, 2), 1000.));
    }
    assert!(st.fitter.profiles["gpt-5"].by_origin.is_empty());
    assert!(st.ingest_remote_envelope(&remote_curve(5, 1, 0, 0), 1000.));
    compact(st).await;
    assert_eq!(dir.boot().fitter.profiles["gpt-5"].kappa_ubp_per_ktok, 95);
}

#[tokio::test]
async fn same_tick_calibration_converges_before_and_after_compaction() {
    let pool = PoolCode::Codex;
    for intervening in [true, false] {
        let mut expected = None;
        for [first, second] in [[79.8, 79.6], [79.6, 79.8]] {
            let dir = TestDir::new();
            let mut st = dir.boot();
            assert!(st.record_anchor(reading(pool, 1000.0, 80.0), false, true));
            let mut debit = synthetic_debit(1010.0, pool, 1000);
            debit.equiv_out_tokens = 100_000;
            if intervening {
                assert!(st.record_anchor(reading(pool, 1060.0, first), false, true));
            }
            st.record_debit("local", "gpt-5", debit).unwrap();
            if !intervening {
                assert!(st.record_anchor(reading(pool, 1060.0, first), false, true));
            }
            assert_eq!(
                st.record_anchor(reading(pool, 1060.0, second), false, true),
                second < first
            );
            let check = |s: &NodeState| {
                let p = &s.fitter.profiles["gpt-5"];
                let (kappa, status, windows, cloud) = if intervening {
                    (95, "prior", 0, 0.390_f64)
                } else {
                    (202, "calibrating", 1, 0.305_f64)
                };
                assert_eq!(s.pools[0].rem_pct.unwrap().to_bits(), 79.6_f64.to_bits());
                assert_eq!(
                    (p.kappa_ubp_per_ktok, p.status.as_str(), p.oos_windows),
                    (kappa, status, windows)
                );
                assert_eq!(s.fitter.consensus_updates, windows);
                assert_eq!(s.fitter.anchor_validation[0].windows, windows);
                assert_eq!(
                    s.fitter.anchor_validation[0].server_drop_sum_ubp,
                    40_000 * windows
                );
                assert_eq!(s.cloud_bursts[0].len(), 1);
                assert_eq!(s.cloud_bursts[0][0].delta_pct.to_bits(), cloud.to_bits());
                (s.fitter.clone(), s.cloud_bursts.clone())
            };
            let live = check(&st);
            assert_eq!(&live, expected.get_or_insert_with(|| live.clone()));
            compact(st).await;
            assert_eq!(live, check(&dir.boot()));
        }
    }
}

#[test]
fn same_tick_flat_poll_preserves_frozen_input_and_can_reopen_for_a_later_tick() {
    let dir = TestDir::new();
    let mut st = dir.boot();
    let pool = PoolCode::Codex;
    assert!(st.record_anchor(reading(pool, 1000.0, 80.0), false, true));
    assert!(st.record_anchor(reading(pool, 1060.0, 80.0), false, true));
    st.record_local_debit(1010.0, pool, "gpt-5", 50_000, 10.0, 700);
    assert!(st.record_anchor(reading(pool, 1060.0, 79.6), false, true));
    assert_eq!(st.fitter.consensus_updates, 0);
    assert_eq!(st.cloud_bursts[0][0].delta_pct, 0.3525);
    st.record_local_debit(1020.0, pool, "gpt-5", 50_000, 10.0, 700);
    let mut flat = reading(pool, 1060.0, 80.0);
    flat.reset_ts_sec = 9000;
    assert!(st.record_anchor(flat, false, true));
    assert!(st.cloud_bursts[0].is_empty());
    assert!(st.record_anchor(reading(pool, 1120.0, 79.8), false, true));
    assert_eq!(st.fitter.anchor_validation[0].signed_err_sum_ubp, -10_500);
    assert_eq!(st.fitter.profiles["gpt-5"].kappa_ubp_per_ktok, 132);
}

#[test]
fn same_tick_replacements_carry_delayed_debits_across_the_burst_threshold() {
    let dir = TestDir::new();
    let mut st = dir.boot();
    let pool = PoolCode::Codex;
    assert!(st.record_anchor(reading(pool, 1000.0, 80.0), false, true));
    assert!(st.record_anchor(reading(pool, 1060.0, 79.7), false, true));
    // Opening-tick debits count even across replacements. Closing-tick debits do not.
    for (ts, source, amount) in [
        (1000.0, pool, 5000),
        (1040.0, PoolCode::Gemini, 5000),
        (1010.0, pool, 1000),
    ] {
        st.record_debit("remote", "gpt-5", synthetic_debit(ts, source, amount))
            .unwrap();
    }
    assert!(st.cloud_bursts[0].is_empty());
    assert!(st.record_anchor(reading(pool, 1060.0, 79.69), false, true));
    assert_eq!(
        st.cloud_bursts[0][0].delta_pct.to_bits(),
        0.25_f64.to_bits()
    );
    st.record_debit("remote", "gpt-5", synthetic_debit(1060.0, pool, 1000))
        .unwrap();
    assert_eq!(st.cloud_bursts[0][0].delta_pct, 0.25);
    st.record_debit("remote", "gpt-5", synthetic_debit(1059.9, pool, 1000))
        .unwrap();
    assert!(st.cloud_bursts[0].is_empty());
    assert!(st.record_anchor(reading(pool, 1060.0, 79.6), false, true));
    assert_eq!(st.cloud_bursts[0].len(), 1);
    assert_eq!(
        st.cloud_bursts[0][0].delta_pct.to_bits(),
        0.33_f64.to_bits()
    );
}

#[test]
fn same_tick_rollback_restores_evicted_burst_and_isolates_full_pool_queues() {
    let dir = TestDir::new();
    let mut st = dir.boot();
    let pool = PoolCode::Codex;
    let other = PoolCode::Gemini;
    for i in 0..=65 {
        let t = 1030.0 + 180.0 * i as f64;
        let rem = 80.0 - 0.5 * i as f64;
        assert!(st.record_anchor(reading(other, t, rem), false, true));
        assert!(st.record_anchor(reading(other, t + 120.0, rem), false, true));
    }
    let untouched = st.cloud_bursts[1].clone();
    assert_eq!(untouched.len(), 64);
    for i in 0..=64 {
        let t = 1000.0 + 60.0 * i as f64;
        assert!(st.record_anchor(reading(pool, t, 80.0 - 0.5 * i as f64), false, true));
    }
    let before = st.cloud_bursts[0].clone();
    assert_eq!(before.len(), 64);
    let tick = 4900.0;
    assert!(st.record_anchor(reading(pool, tick, 47.5), false, true));
    assert_eq!(st.cloud_bursts[0].len(), 64);
    assert_eq!(st.cloud_bursts[0][0], before[1]);
    assert_eq!(st.cloud_bursts[1], untouched);
    // A later reset wins the tick without producing a replacement burst.
    let mut winner = reading(pool, tick, 99.0);
    winner.reset_ts_sec = 9000;
    assert!(st.record_anchor(winner, false, true));
    assert_eq!(st.cloud_bursts[0], before);
    assert_eq!(st.cloud_bursts[1], untouched);
    let telemetry = st.build_node_telemetry_json(tick);
    let bursts = telemetry["fitting"]["cloud_bursts"].as_array().unwrap();
    assert_eq!(bursts.len(), 128);
    assert!(bursts
        .windows(2)
        .all(|w| w[0]["t"].as_f64().unwrap() < w[1]["t"].as_f64().unwrap()));
}

#[tokio::test]
async fn same_tick_replacement_preserves_later_steps_and_other_pools() {
    let dir = TestDir::new();
    let mut st = dir.boot();
    let pool = PoolCode::Codex;
    let other = PoolCode::Gemini;
    for (p, model, start) in [(pool, "gpt-5", 1000.0), (other, "other", 880.0)] {
        st.record_anchor(reading(p, start, 80.0), false, true);
        st.record_local_debit(start + 10.0, p, model, 100_000, 10.0, 700);
    }
    st.record_anchor(reading(other, 940.0, 79.2), false, true);
    // Both pools produce a burst at the same wire tick. Only one is replaced.
    st.record_anchor(reading(pool, 1060.01, 79.6), false, true);
    st.record_anchor(reading(other, 1060.0, 79.2), false, true);
    st.record_local_debit(1070.0, pool, "gpt-5", 20_000, 10.0, 700);
    let before = st.fitter.clone();
    let other_burst = st.cloud_bursts[1].clone();
    assert_eq!(other_burst.len(), 1);
    compact(st).await;
    let mut st = dir.boot();
    assert!(st.record_anchor(reading(pool, 1060.04, 79.5), false, true));
    let p = &st.fitter.profiles["gpt-5"];
    let old = &before.profiles["gpt-5"];
    assert_eq!((p.step_count, p.residual_samples), (2, 2));
    assert_eq!(p.by_origin["local"].step_count, 2);
    assert_eq!(p.abs_residual_sum_ubp, old.abs_residual_sum_ubp);
    assert_eq!(st.fitter.residual_hist, before.residual_hist);
    assert_eq!(st.fitter.consensus_updates, 2);
    assert_eq!(st.fitter.profiles["other"], before.profiles["other"]);
    assert_eq!(st.fitter.anchor_validation[1], before.anchor_validation[1]);
    assert_eq!(
        (p.kappa_weight, p.oos_windows, p.oos_server_sum_ubp),
        (2, 1, 50_000)
    );
    assert_eq!(st.cloud_bursts[1], other_burst);
    assert_eq!(st.cloud_bursts[0].len(), 1);
    assert_eq!(st.cloud_bursts[0][0].delta_pct, 0.405);
    let fit = st.fitter.clone();
    let bursts = st.cloud_bursts.clone();
    compact(st).await;
    let st = dir.boot();
    assert_eq!(st.fitter, fit);
    assert_eq!(st.cloud_bursts, bursts);
}

#[test]
fn same_tick_winner_replaces_coverage_and_rejection_totals() {
    let dir = TestDir::new();
    let mut st = dir.boot();
    let pool = PoolCode::Codex;
    let stats = |s: &NodeState| {
        s.build_node_telemetry_json(1120.0)["fitting"]["anchor_validation"]["codex"].clone()
    };
    assert_eq!(
        stats(&st).get("explained_coverage_pct"),
        Some(&serde_json::Value::Null)
    );
    st.record_anchor(reading(pool, 1000.0, 80.0), false, true);
    // Leave the opening reset unknown so later tie-breaks stay in this cycle.
    st.record_anchor(reading(pool, 1060.0, 79.8), false, true);
    assert!(st.record_anchor(reading(pool, 1060.0, 79.7), false, true));
    let baseline = st.fitter.anchor_validation[0].clone();
    assert_eq!(
        (baseline.total_drop_windows, baseline.total_server_drop_ubp),
        (1, 30_000)
    );
    assert_eq!(stats(&st)["explained_coverage_pct"], 0.0);

    st.record_local_debit(1070.0, pool, "gpt-5", 100_000, 10.0, 700);
    for (reset, rem, rejected, coverage, total) in [
        (1, 79.5, 0, 19.0, 50_000),
        (1, 77.7, 1, 0.0, 230_000),
        (2, 79.4, 0, 15.8, 60_000),
    ] {
        let mut anchor = reading(pool, 1120.0, rem);
        anchor.reset_ts_sec = reset;
        assert!(st.record_anchor(anchor, false, true));
        let v = stats(&st);
        assert_eq!(v["total_drop_windows"], 2);
        assert_eq!(v["rejected_windows"], rejected);
        assert_eq!(v["explained_coverage_pct"], coverage);
        assert_eq!(st.fitter.anchor_validation[0].total_server_drop_ubp, total);
    }
    let mut reset = reading(pool, 1120.0, 100.0);
    reset.reset_ts_sec = 3;
    assert!(st.record_anchor(reset, false, true));
    assert_eq!(st.fitter.anchor_validation[0], baseline);
}

#[test]
fn same_tick_replacement_rechecks_peer_curve_and_dirty_gate() {
    let dir = TestDir::new();
    let mut st = dir.boot();
    let pool = PoolCode::Codex;
    st.record_anchor(reading(pool, 1000.0, 80.0), false, true);
    st.record_local_debit(1010.0, pool, "gpt-5", 100_000, 10.0, 700);
    st.record_anchor(reading(pool, 1060.0, 79.8), false, true);
    for balance in [78.0, 77.0] {
        assert!(st.record_anchor(reading(pool, 1060.0, balance), false, true));
        assert_eq!(st.fitter.dirty_windows_rejected, 1);
        assert_eq!(st.fitter.consensus_updates, 0);
        assert_eq!(st.cloud_bursts[0].len(), 1);
    }
    let mut curve = remote_curve(1, 2, 300, 5);
    curve.ts_ds = 10_600;
    assert!(st.ingest_remote_envelope(&curve, 1060.0));
    assert!(st.record_anchor(reading(pool, 1060.0, 76.0), false, true));
    assert_eq!(st.fitter.dirty_windows_rejected, 0);
    assert_eq!(st.fitter.anchor_validation[0], Default::default());
    assert!(st.cloud_bursts.iter().all(|q| q.is_empty()));
    let p = &st.fitter.profiles["gpt-5"];
    assert_eq!(
        (p.kappa_ubp_per_ktok, p.kappa_weight, p.oos_windows),
        (300, 5, 0)
    );
}

#[test]
fn same_tick_replacement_keeps_an_intervening_authoritative_curve() {
    let dir = TestDir::new();
    let mut st = dir.boot();
    let pool = PoolCode::Codex;
    st.record_anchor(reading(pool, 1000.0, 80.0), false, true);
    let mut debit = remote_debit(1);
    debit.ts_ds = 10_100;
    assert!(st.ingest_remote_envelope(&debit, 1010.0));
    assert!(st.record_anchor(reading(pool, 1060.0, 79.8), false, true));
    assert_eq!(st.fitter.consensus_updates, 1);
    let mut curve = remote_curve(2, 1, 300, 5);
    curve.ts_ds = 10_600;
    assert!(st.ingest_remote_envelope(&curve, 1060.0));
    assert!(st.record_anchor(reading(pool, 1060.0, 79.6), false, true));
    let p = &st.fitter.profiles["gpt-5"];
    assert_eq!((p.kappa_ubp_per_ktok, p.kappa_weight), (300, 5));
    assert!(!p.by_origin.contains_key("local"));
    assert_eq!((p.step_count, p.residual_samples), (1, 1));
    assert_eq!((p.oos_windows, st.fitter.consensus_updates), (0, 0));
    assert_eq!(st.fitter.anchor_validation[0], Default::default());
}
