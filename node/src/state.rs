//! Hot In-Memory Telemetry State, Version-Vector Dedup, Anchor Lease & Live View Synthesizer
//!
//! Live telemetry stays in memory. History also reads overlapping archive blocks.

use crate::codec::{ColumnarDebitRecord, MeshEnvelope, PoolCode, StringInterner, WirePayload};
use crate::config::NodeConfig;
use crate::fitting::{ConsensusFitter, OriginFitStats, WindowRollback, UBP_PER_BP, UBP_PER_PCT};
use crate::storage::{AnchorRecord, AppendOnlyStore, ArchiveBlockInfo, CurveRecord, WalEvent};
use chrono::{DateTime, Datelike, Months, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::Arc;
use tokio::sync::Notify;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ActiveFlight {
    pub flight_id: String,
    #[serde(default)]
    pub incarnation: u32,
    pub origin_node: String,
    pub is_local: bool,
    pub pool: PoolCode,
    pub channel: String,
    pub model: String,
    pub started_at: f64,
    pub last_seen: f64,
    pub inferring: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PoolGauge {
    pub rem_pct: Option<f64>,
    pub server_rem_int: Option<f64>,
    pub window_5h_pct: Option<f64>,
    pub reset_time: Option<String>,
    pub reset_ts_sec: i64,
    pub credits: Option<f64>,
    pub last_anchor_ts: f64,
    pub last_anchor_origin: String,
    pub last_anchor_rem_pct: Option<f64>,
    // A suppressed Codex bounce still competes at its raw wire balance.
    #[serde(skip)]
    last_rank_rem_pct: Option<f64>,
}

type AnchorRank<'a> = (i64, i64, Reverse<i64>, &'a str);

impl AnchorRecord {
    fn rank(&self) -> AnchorRank<'_> {
        (
            deciseconds(self.ts_sec),
            self.reset_ts_sec,
            Reverse((self.rem_pct * UBP_PER_PCT as f64).round() as i64),
            &self.origin_node,
        )
    }
}

impl PoolGauge {
    fn rank(&self) -> Option<AnchorRank<'_>> {
        Some((
            deciseconds(self.last_anchor_ts),
            self.reset_ts_sec,
            Reverse((self.last_rank_rem_pct? * UBP_PER_PCT as f64).round() as i64),
            &self.last_anchor_origin,
        ))
    }
}

impl Default for PoolGauge {
    fn default() -> Self {
        Self {
            rem_pct: None,
            server_rem_int: None,
            window_5h_pct: None,
            reset_time: None,
            reset_ts_sec: 0,
            credits: None,
            last_anchor_ts: 0.0,
            last_anchor_origin: String::new(),
            last_anchor_rem_pct: None,
            last_rank_rem_pct: None,
        }
    }
}

fn deciseconds(ts_sec: f64) -> i64 {
    (ts_sec * 10.0).round() as i64
}

// Compare against the first known reset in the cycle so poll jitter cannot accumulate.
pub(crate) const RESET_ADVANCE_TOLERANCE_SEC: i64 = 300;

pub(crate) fn is_reset_advance(prev_reset: i64, next_reset: i64) -> bool {
    prev_reset > 0 && next_reset > prev_reset.saturating_add(RESET_ADVANCE_TOLERANCE_SEC)
}

fn live_cycle_reset(reset_ts_sec: i64, ts_ds: i64) -> i64 {
    if reset_ts_sec > 0
        && reset_ts_sec.saturating_mul(10) > ts_ds.saturating_sub(RESET_ADVANCE_TOLERANCE_SEC * 10)
    {
        reset_ts_sec
    } else {
        0
    }
}

fn is_quota_reset(prev: f64, cur: f64) -> bool {
    (cur * 10_000.0).round() - (prev * 10_000.0).round() >= 50_000.0
}

fn cycle_transition(prev_reset: i64, prev_rem: f64, anchor: &AnchorRecord) -> (i64, bool) {
    let next_reset = live_cycle_reset(anchor.reset_ts_sec, deciseconds(anchor.ts_sec));
    let is_reset =
        is_reset_advance(prev_reset, next_reset) || is_quota_reset(prev_rem, anchor.rem_pct);
    let base = if is_reset || prev_reset == 0 {
        next_reset
    } else {
        prev_reset
    };
    (base, is_reset)
}

const CODEX_PLATEAU_CAP_UBP: i128 = 99_000;

#[derive(Clone, Copy)]
struct CodexFloor {
    cycle_base: i64,
    rem_pct: f64,
    start_ds: i64,
    latest_ds: i64,
    confirmed_ds: i64,
}

impl CodexFloor {
    // Called once per ranked tick in both live and historical order.
    fn advance(previous: Option<Self>, tick: i64, anchor: &AnchorRecord) -> Self {
        let raw = anchor.rem_pct;
        let reset = live_cycle_reset(anchor.reset_ts_sec, tick);
        let mut cycle_base = reset;
        if let Some(prev) = previous {
            let new_cycle = is_reset_advance(prev.cycle_base, reset)
                || is_quota_reset(prev.rem_pct, raw)
                || (raw >= 99.5 && raw > prev.rem_pct + 1.5);
            if !new_cycle {
                if prev.cycle_base != 0 {
                    cycle_base = prev.cycle_base;
                }
                if raw >= prev.rem_pct - 1e-6 {
                    return Self {
                        cycle_base,
                        latest_ds: prev.latest_ds.max(tick),
                        confirmed_ds: if raw <= prev.rem_pct + 1e-6 {
                            tick
                        } else {
                            prev.confirmed_ds
                        },
                        ..prev
                    };
                }
            }
        }
        Self {
            cycle_base,
            rem_pct: raw,
            start_ds: tick,
            latest_ds: tick,
            confirmed_ds: tick,
        }
    }

    fn effective_pending(self, before_confirmed: i128, unconfirmed: i128) -> i128 {
        // A provisional step may still hold the previous plateau for rollback.
        let confirmed = if self.start_ds == self.confirmed_ds {
            0
        } else {
            before_confirmed
        };
        confirmed.min(CODEX_PLATEAU_CAP_UBP) + unconfirmed
    }
}

fn remaining_pct(base: f64, pending: i128) -> f64 {
    let base = (base * UBP_PER_PCT as f64).round() / UBP_PER_PCT as f64;
    (base - pending as f64 / UBP_PER_PCT as f64).clamp(0.0, 100.0)
}

#[derive(Default)]
struct PendingBalance {
    by_time: BTreeMap<i64, i128>,
    total: i128,
    codex_floor: Option<CodexFloor>,
    prev_codex_floor: Option<CodexFloor>,
    // Sum of retained ticks strictly before the last genuine floor confirmation.
    before_confirmed: i128,
}

impl PendingBalance {
    fn debit(&mut self, gauge: &mut PoolGauge, ts_ds: i64, amount: i64) {
        // A delayed debit can belong to a plateau reopened by a same-tick winner.
        let anchor_ds = deciseconds(gauge.last_anchor_ts);
        let retain_from = self.prev_codex_floor.map_or(anchor_ds, |f| f.start_ds);
        if gauge.last_anchor_rem_pct.is_some() && ts_ds < retain_from {
            return;
        }
        *self.by_time.entry(ts_ds).or_default() += i128::from(amount);
        self.total += i128::from(amount);
        if self.codex_floor.is_some_and(|f| ts_ds < f.confirmed_ds) {
            self.before_confirmed += i128::from(amount);
        }
        if let Some(base) = gauge.last_anchor_rem_pct {
            gauge.rem_pct = Some(remaining_pct(base, self.effective_pending()));
        }
    }

    fn prune_before(&mut self, tick: i64) {
        while self
            .by_time
            .first_key_value()
            .is_some_and(|(&ts, _)| ts < tick)
        {
            self.total -= self.by_time.pop_first().unwrap().1;
        }
    }

    fn anchor(&mut self, anchor: &AnchorRecord, tick: i64) -> f64 {
        if anchor.pool != PoolCode::Codex {
            self.prune_before(tick);
            return anchor.rem_pct;
        }
        // Commit only the preceding tick. Until then a higher-ranked winner
        // can undo a drop and needs all debits from the previous plateau.
        if let Some(prev) = self.codex_floor {
            if tick > prev.latest_ds {
                self.prev_codex_floor = Some(prev);
                if prev.start_ds == prev.latest_ds {
                    self.prune_before(prev.start_ds);
                    self.before_confirmed = 0;
                }
            }
        } else {
            self.prune_before(tick);
        }
        let floor = CodexFloor::advance(self.prev_codex_floor, tick, anchor);
        // A same-tick replacement can retract a provisional confirmation.
        if let Some(prev) = self.codex_floor {
            let from = prev.confirmed_ds;
            let to = floor.confirmed_ds;
            if to > from {
                self.before_confirmed += self.by_time.range(from..to).map(|(_, v)| v).sum::<i128>();
            } else if to < from {
                self.before_confirmed -= self.by_time.range(to..from).map(|(_, v)| v).sum::<i128>();
            }
        }
        self.codex_floor = Some(floor);
        floor.rem_pct
    }

    fn effective_pending(&self) -> i128 {
        self.codex_floor.map_or(self.total, |floor| {
            floor.effective_pending(self.before_confirmed, self.total - self.before_confirmed)
        })
    }

    fn opening_pending(&self, start: i64) -> i128 {
        let Some(floor) = self.codex_floor.filter(|f| f.start_ds < start) else {
            return 0;
        };
        // Use the same confirmation boundary as the reconstructed trajectory.
        // A debit exactly at the opening belongs to the new window.
        let split = floor.confirmed_ds.min(start);
        let sum = |from, to| self.by_time.range(from..to).map(|(_, v)| v).sum::<i128>();
        floor.effective_pending(sum(floor.start_ds, split), sum(split, start))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DebitRow {
    #[serde(default)]
    pub event_ordinal: u64,
    pub ts: String,
    pub t: f64,
    pub origin_node: String,
    pub is_local: bool,
    pub pool: PoolCode,
    pub channel: String,
    pub model: String,
    pub delta_bp: f64,
    pub pred_bp: f64,
    pub residual_bp: f64,
    pub equiv_out_tokens: u64,
    pub elapsed_sec: f64,
}

impl DebitRow {
    fn from_record(d: &ColumnarDebitRecord, origin: &str, model: &str, is_local: bool) -> Self {
        let t = d.ts_ds as f64 / 10.0;
        Self {
            event_ordinal: d.event_ordinal,
            ts: DateTime::from_timestamp(t as i64, 0)
                .map(|v| v.to_rfc3339())
                .unwrap_or_default(),
            t,
            origin_node: origin.to_owned(),
            is_local,
            pool: d.pool,
            channel: if d.pool == PoolCode::Codex {
                "codex"
            } else {
                "agy"
            }
            .to_owned(),
            model: model.to_owned(),
            delta_bp: d.actual_ubp as f64 / UBP_PER_BP as f64,
            pred_bp: d.pred_ubp as f64 / UBP_PER_BP as f64,
            residual_bp: d.actual_ubp.saturating_sub(d.pred_ubp) as f64 / UBP_PER_BP as f64,
            equiv_out_tokens: d.equiv_out_tokens,
            elapsed_sec: d.elapsed_ds as f64 / 10.0,
        }
    }
}

pub(crate) const MIN_CLOUD_UBP: i64 = 25_000;
const MAX_CLOUD_BURSTS: usize = 64;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct CloudBurst {
    // The displayed duration is clamped, so it cannot recover the window start.
    #[serde(skip)]
    pub(crate) window_start_ts: f64,
    pub t: f64,
    pub pool: PoolCode,
    pub delta_pct: f64,
    pub duration_sec: f64,
}

impl CloudBurst {
    fn apply_delayed_debit(&mut self, ts: i64, amount: i64) -> bool {
        if ts < deciseconds(self.window_start_ts) || ts >= deciseconds(self.t) {
            return true;
        }
        let unexplained = (self.delta_pct * UBP_PER_PCT as f64).round() as i64;
        let remaining = unexplained.saturating_sub(amount);
        self.delta_pct = remaining as f64 / UBP_PER_PCT as f64;
        remaining >= MIN_CLOUD_UBP
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct CodecTelemetry {
    pub frames_tx: u64,
    pub frames_rx: u64,
    pub packets_tx: u64,
    pub packets_rx: u64,
    pub plain_bytes_tx: u64,
    pub plain_bytes_rx: u64,
    pub wire_bytes_tx: u64,
    pub wire_bytes_rx: u64,
    pub json_equiv_bytes_tx: u64,
    pub json_equiv_bytes_rx: u64,
    pub header_est_bytes_tx: u64,
    pub header_est_bytes_rx: u64,
    pub dedup_dropped: u64,
    pub relayed_frames: u64,
    pub anchor_leases_saved: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RemoteEdgeReport {
    pub src_node: String,
    pub dst_node: String,
    pub transport: String,
    pub online: bool,
    pub rtt_ms: Option<f64>,
    pub tx_bytes: u64,
    pub rx_bytes: u64,
    pub tx_packets: u64,
    pub rx_packets: u64,
    pub monthly_est_mb: f64,
    pub monthly_cap_mb: f64,
    pub updated_unix: f64,
}

pub(crate) const MB: f64 = 1_048_576.0;
const RATE_WINDOW: f64 = 6.0 * 3600.0;
const BURST: f64 = 8192.0;
const SECONDS_PER_MONTH: f64 = 30.0 * 86400.0;

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum BudgetTier {
    #[default]
    Normal,
    Coalesce,
    Throttled,
    HardCap,
}

impl BudgetTier {
    pub fn for_usage(actual: f64, projected: f64, cap: f64) -> Self {
        if cap <= 0.0 {
            return Self::Normal;
        }
        let pressure = actual.max(projected) / cap;
        if pressure >= 1.0 {
            Self::HardCap
        } else if pressure >= 0.85 {
            Self::Throttled
        } else if pressure >= 0.60 {
            Self::Coalesce
        } else {
            Self::Normal
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct MonthlyTraffic {
    tx_wire_bytes: u64,
    rx_wire_bytes: u64,
    tx_header_bytes: u64,
    rx_header_bytes: u64,
    first_seen_unix: f64,
    last_seen_unix: f64,
    ema_bps: f64,
    bucket: Option<ByteBucket>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
struct ByteBucket {
    tokens: f64,
    updated: f64,
}

impl MonthlyTraffic {
    fn total(&self) -> f64 {
        self.tx_wire_bytes as f64
            + self.rx_wire_bytes as f64
            + self.tx_header_bytes as f64
            + self.rx_header_bytes as f64
    }

    // Continuous-time EMA: each packet contributes bytes / tau, decaying
    // exponentially even during idle periods and across daemon restarts.
    fn rate(&self, now: f64) -> f64 {
        self.ema_bps * (-(now - self.last_seen_unix).max(0.0) / RATE_WINDOW).exp()
    }

    fn add(&mut self, now: f64, tx: bool, wire: u64, headers: u64) {
        if self.total() == 0.0 {
            self.first_seen_unix = now;
        }
        self.ema_bps = self.rate(now) + (wire as f64 + headers as f64) / RATE_WINDOW;
        self.last_seen_unix = now;
        let (bytes, overhead) = if tx {
            (&mut self.tx_wire_bytes, &mut self.tx_header_bytes)
        } else {
            (&mut self.rx_wire_bytes, &mut self.rx_header_bytes)
        };
        *bytes = bytes.saturating_add(wire);
        *overhead = overhead.saturating_add(headers);
    }

    fn update(self, stats: &mut LinkLiveStats, now: f64, end: f64) {
        let total = self.total();
        // Weight the MTD mean 3:1 over recent traffic. Six hours of
        // minimum exposure keeps a handshake or a busy half hour bounded.
        let mean = total / (now - self.first_seen_unix).max(RATE_WINDOW);
        let bps = 0.75 * mean + 0.25 * self.rate(now);
        stats.monthly_actual_mb = total / MB;
        stats.monthly_est_mb = (total + bps * (end - now).max(0.0)) / MB;
        stats.budget_tier = BudgetTier::for_usage(
            stats.monthly_actual_mb,
            stats.monthly_est_mb,
            stats.monthly_cap_mb,
        );
        stats.budget_throttled = stats.budget_tier >= BudgetTier::Throttled;
    }

    fn balance(&self, now: f64, cap: f64) -> f64 {
        self.bucket.map_or(BURST, |b| {
            (b.tokens + (now - b.updated).max(0.0) * cap / SECONDS_PER_MONTH).min(BURST)
        })
    }
}

#[derive(Default, Serialize, Deserialize)]
struct TrafficLedger {
    month: String,
    links: HashMap<String, MonthlyTraffic>,
    #[serde(skip)]
    start: f64,
    #[serde(skip)]
    end: f64,
    #[serde(skip)]
    dirty: bool,
}

impl TrafficLedger {
    fn roll(&mut self, now: f64) -> bool {
        if now >= self.start && now < self.end {
            return false;
        }
        let date = DateTime::<Utc>::from_timestamp(now as i64, 0)
            .unwrap_or_default()
            .date_naive();
        let mut first = date.with_day(1).unwrap();
        let month = first.format("%Y-%m").to_string();
        if month < self.month {
            if self.end != 0.0 {
                return false;
            }
            // Recovery with a clock behind the persisted ledger.
            let Ok(saved) =
                chrono::NaiveDate::parse_from_str(&format!("{}-01", self.month), "%Y-%m-%d")
            else {
                return false;
            };
            first = saved;
        }
        self.start = first.and_hms_opt(0, 0, 0).unwrap().and_utc().timestamp() as f64;
        self.end = (first + Months::new(1))
            .and_hms_opt(0, 0, 0)
            .unwrap()
            .and_utc()
            .timestamp() as f64;
        if month > self.month {
            self.dirty |= !self.links.is_empty();
            self.links.clear();
            self.month = month;
            return true;
        }
        false
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct LinkLiveStats {
    pub link_id: String,
    pub peer_name: String,
    pub transport: String,
    pub endpoint: String,
    pub proxy: String,
    pub profile: String,
    pub enabled: bool,
    pub online: bool,
    pub rtt_ms: Option<f64>,
    pub last_seen_unix: f64,
    pub tx_packets: u64,
    pub rx_packets: u64,
    pub tx_wire_bytes: u64,
    pub rx_wire_bytes: u64,
    pub tx_header_bytes: u64,
    pub rx_header_bytes: u64,
    pub monthly_est_mb: f64,
    pub monthly_cap_mb: f64,
    pub monthly_actual_mb: f64,
    pub budget_tier: BudgetTier,
    pub budget_throttled: bool,
    // Inbound session IDs are transient and must never accumulate on disk.
    #[serde(skip)]
    pub(crate) session_traffic: MonthlyTraffic,
    pub active_flights: usize,
    pub models: String,
    #[serde(skip)]
    pub flight_source: Option<(String, u32)>,
    pub last_error: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct ProbeMetrics {
    pub mode: String,
    pub watched_dirs: Vec<String>,
    pub kernel_fs_events: u64,
    pub bytes_tailed: u64,
    pub oversized_lines_dropped: u64,
    pub official_probes_run: u64,
    pub official_probes_skipped_by_lease: u64,
}

#[derive(Clone, Debug, Default)]
pub struct OriginDedupState {
    windows: VecDeque<(u32, SeqWindow)>,
    // Unlike debits, an unseen but older anchor must never replace a newer reading.
    anchor_versions: [Option<(u32, u64)>; 3],
}

#[derive(Clone, Debug, Default)]
struct SeqWindow {
    pub max_seq: u64,
    pub seen_mask: u128, // bit 0 = max_seq, bit k = max_seq - k
}

impl OriginDedupState {
    fn stale_anchor(
        &self,
        pool: PoolCode,
        version: (u32, u64),
        wins_tie: bool,
        late_codex: bool,
    ) -> bool {
        // Reordering within an incarnation may fill a missing Codex tick.
        // Neither this nor a winning tie lowers the version high-water mark.
        self.anchor_versions[pool as usize].is_some_and(|last| {
            version == last || (version < last && !wins_tie && !(late_codex && version.0 == last.0))
        })
    }

    /// Returns true if `(incarnation, seq)` is fresh (restart-safe + tolerant to 128-packet reordering!)
    pub fn check_and_mark(&mut self, incarnation: u32, seq: u64) -> bool {
        if seq == 0 {
            return true;
        }
        if let Some((_, window)) = self.windows.iter_mut().find(|(id, _)| *id == incarnation) {
            return window.mark(seq);
        }
        if self.windows.len() == 4 {
            let (idx, &(oldest, _)) = self
                .windows
                .iter()
                .enumerate()
                .min_by_key(|(_, (id, _))| *id)
                .unwrap();
            if incarnation < oldest {
                return false;
            }
            self.windows.remove(idx);
        }
        let mut window = SeqWindow::default();
        window.mark(seq);
        self.windows.push_back((incarnation, window));
        true
    }
}
impl SeqWindow {
    fn mark(&mut self, seq: u64) -> bool {
        if seq > self.max_seq {
            let shift = seq - self.max_seq;
            self.seen_mask = if shift >= 128 {
                1u128
            } else {
                (self.seen_mask << shift) | 1u128
            };
            self.max_seq = seq;
            return true;
        }
        let delta = self.max_seq - seq;
        if delta >= 128 {
            return false;
        }
        let bit = 1u128 << delta;
        if (self.seen_mask & bit) != 0 {
            return false;
        }
        self.seen_mask |= bit;
        true
    }
}

#[derive(Default)]
struct DebitTotals {
    calls: u64,
    local: i128,
    peer: i128,
}

impl DebitTotals {
    fn add(&mut self, local: bool, actual: i64) {
        self.calls = self.calls.saturating_add(1);
        let amount = if local {
            &mut self.local
        } else {
            &mut self.peer
        };
        *amount = amount.saturating_add(i128::from(actual));
    }
    fn combine(&mut self, other: &Self) {
        self.calls = self.calls.saturating_add(other.calls);
        self.local = self.local.saturating_add(other.local);
        self.peer = self.peer.saturating_add(other.peer);
    }
    fn rate(&self, hours: f64) -> f64 {
        self.local.saturating_add(self.peer) as f64 / (hours * UBP_PER_PCT as f64)
    }
}

const MINUTE_DS: i64 = 600;
const CALIBRATION_LIMIT_SEC: f64 = 7200.0;
const AGY_HOLD_CONFIRM_DS: i64 = 1_200;
const AGY_STALE_HOLD_UBP: i64 = 20_000;
const AGY_FRESH_DROP_UBP: i64 = 15_000;
const AGY_REBOUND_EPS_UBP: i64 = 1_000;
const AGY_HOLD_MAX_DEFER_DS: i64 = 18_000;

#[derive(Default)]
struct PoolBucket {
    total: DebitTotals,
    // Only the boundary minutes and the seven-second checkout tail require
    // decisecond precision. Entire interior minutes use one subtotal each.
    times: BTreeMap<i64, DebitTotals>,
}

// Rate retention and calibration have different lifetimes. Keep wire precision
// until the closing tick is known, then retain just one subtotal per model.
#[derive(Default)]
struct CalibrationTokens(BTreeMap<(i64, u16), u128>);

impl CalibrationTokens {
    fn add(&mut self, tick: i64, model: u16, amount: u128) {
        *self.0.entry((tick, model)).or_default() += amount;
    }

    fn prune(&mut self, cutoff_min: i64, opening: Option<i64>) {
        // A delayed anchor can open another valid window arbitrarily far
        // beyond the current one. Only close() may consume protected ticks.
        let keep_from = opening
            .map(|ts| cutoff_min.min(ts.div_euclid(MINUTE_DS)))
            .unwrap_or(cutoff_min)
            .saturating_mul(MINUTE_DS);
        while self
            .0
            .first_key_value()
            .is_some_and(|(&(ts, _), _)| ts < keep_from)
        {
            self.0.pop_first();
        }
    }

    fn close(&mut self, start: i64, end: i64) -> HashMap<u16, u128> {
        let mut totals = HashMap::new();
        while self
            .0
            .first_key_value()
            .is_some_and(|(&(ts, _), _)| ts < end)
        {
            let ((ts, model), amount) = self.0.pop_first().unwrap();
            if ts >= start {
                *totals.entry(model).or_default() += amount;
            }
        }
        totals
    }
}

#[test]
fn calibration_retention_is_inclusive_and_advancing_consumes_only_earlier_ticks() {
    let mut tokens = CalibrationTokens::default();
    let start = 10_000_i64;
    let opening_min = start.div_euclid(MINUTE_DS) * MINUTE_DS;
    let limit = start + (CALIBRATION_LIMIT_SEC * 10.0) as i64;
    for ts in [
        opening_min - 1,
        opening_min,
        start,
        limit - 1,
        limit,
        limit + 1,
        200_000,
    ] {
        tokens.add(ts, 1, 10);
    }
    tokens.prune(300, Some(start));
    assert_eq!(tokens.0.keys().next(), Some(&(opening_min, 1)));
    assert_eq!(tokens.close(start, limit), HashMap::from([(1, 20)]));
    assert_eq!(
        tokens.0,
        BTreeMap::from([((limit, 1), 10), ((limit + 1, 1), 10), ((200_000, 1), 10)])
    );
    tokens.prune(300, Some(200_000));
    assert_eq!(tokens.0, BTreeMap::from([((200_000, 1), 10)]));
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PendingAgyDrop {
    first_seen_ds: i64,
    last_rem_ubp: i64,
}

impl PendingAgyDrop {
    // A ready drop may still be a temporary hold. Compare adjacent polls so
    // gradual burn can accumulate throughout the confirmation interval.
    fn observe(previous: Option<Self>, tick: i64, cur_rem_ubp: i64, dt_ds: i64) -> Option<Self> {
        let fresh = Self {
            first_seen_ds: tick,
            last_rem_ubp: cur_rem_ubp,
        };
        let Some(pend) = previous else {
            return Some(fresh);
        };
        let rebounded = cur_rem_ubp > pend.last_rem_ubp + AGY_REBOUND_EPS_UBP;
        let fresh_steep_drop =
            pend.last_rem_ubp - cur_rem_ubp >= AGY_FRESH_DROP_UBP && dt_ds < AGY_HOLD_MAX_DEFER_DS;
        let dwelled = tick - pend.first_seen_ds >= AGY_HOLD_CONFIRM_DS;
        if rebounded || fresh_steep_drop {
            return Some(fresh);
        }
        if dwelled {
            return None;
        }
        Some(Self {
            last_rem_ubp: cur_rem_ubp,
            ..pend
        })
    }
}

struct SameTickCalRollback {
    superseded: HashSet<String>,
    anchor_ts_ds: i64,
    previous: Option<(f64, f64, i64)>,
    prev_pending_agy_drop: Option<PendingAgyDrop>,
    // Keep exact totals for reopening an unsettled window, separate from the
    // immutable inputs used for every calibration at this tick.
    reopen_tokens: HashMap<u16, u128>,
    window_model_ktok: HashMap<String, f64>,
    post_anchor_debit_ubp: i64,
    fit: WindowRollback,
    evicted_burst: Option<CloudBurst>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub(crate) struct ClaudePingState {
    pub armed: bool,
    pub attempted_at: f64,
    pub last_model: Option<String>,
    pub last_outcome: Option<String>,
    pub last_seen_active_reset_ts: i64,
}

impl Default for ClaudePingState {
    fn default() -> Self {
        Self {
            armed: true,
            attempted_at: 0.0,
            last_model: None,
            last_outcome: None,
            last_seen_active_reset_ts: 0,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum PingPhase {
    #[default]
    Idle,
    Pending,
    Running,
}

pub struct NodeState {
    pub shutting_down: bool,
    pub compactions: Arc<crate::storage::CompactionTracker>,
    pub config_generation: u64,
    // All config edits invalidate a pending ping, without restarting file watchers.
    pub(crate) config_revision: u64,
    pub(crate) claude_ping: ClaudePingState,
    pub(crate) ping_phase: PingPhase,
    pub(crate) ping_request_id: u64,
    pub(crate) ping_task: Option<(u64, tokio::task::AbortHandle)>,
    pub(crate) claude_activity_rev: u64,
    pub local_id: u16,
    last_flight_state_version: HashMap<String, (u32, u64)>,
    rolling: [BTreeMap<i64, PoolBucket>; 3],
    // Keep unacknowledged amounts independent of history and rate retention.
    pending_balance: [PendingBalance; 3],
    pub(crate) ws_anchors: [Option<MeshEnvelope>; 3],
    pub config: NodeConfig,
    pub interner: StringInterner,
    pub fitter: ConsensusFitter,
    pub store: AppendOnlyStore,
    pub incarnation: u32,
    pub seq_counter: u64,
    /// Restart-safe & reorder-tolerant dedup table: `origin_node -> OriginDedupState`
    pub dedup_table: HashMap<String, OriginDedupState>,
    /// Last event timestamp seen per peer node
    pub node_watermarks: HashMap<String, f64>,
    pub pools: [PoolGauge; 3],
    // Opening time, low-water remaining percentage and scheduled reset time.
    calibration: [Option<(f64, f64, i64)>; 3],
    pending_agy_drop: [Option<PendingAgyDrop>; 3],
    calibration_tokens: [CalibrationTokens; 3],
    last_same_tick_cal: [Option<SameTickCalRollback>; 3],
    // Rebuilt in ordinal order, including debits that have already been archived.
    anchor_boundaries: HashSet<u64>,
    pub local_flights: Vec<ActiveFlight>,
    last_flight_snapshot: f64,
    pub remote_flights: HashMap<String, Vec<ActiveFlight>>,
    pub debits: VecDeque<DebitRow>,
    /// Full uncompacted debit records for transactional compaction
    pub uncompacted_debits: Vec<ColumnarDebitRecord>,
    /// Persisted anchors retained for atomic WAL rewrite during compaction
    pub persisted_anchors: Vec<AnchorRecord>,
    pub series: VecDeque<Value>,
    pub cloud_bursts: [VecDeque<CloudBurst>; 3],
    pub codec_stats: CodecTelemetry,
    traffic: TrafficLedger,
    pub link_stats: HashMap<String, LinkLiveStats>,
    pub remote_edges: HashMap<(String, String), RemoteEdgeReport>,
    pub probe_metrics: ProbeMetrics,
    pub boot_unix: f64,
    /// Outbound broadcast channel triggers + event-driven Notify (zero 20ms idle polling!)
    pub outbound_queue: VecDeque<MeshEnvelope>,
    pub outbound_notify: Arc<Notify>,
}

impl NodeState {
    pub fn new(config: NodeConfig, store: AppendOnlyStore, now_unix: f64) -> Self {
        let mut interner = StringInterner::new();
        let (local_id, _) = interner
            .intern_node(&config.node_id)
            .expect("empty node dictionary");
        let mut link_stats = HashMap::new();
        for lk in &config.links {
            link_stats.insert(
                lk.id.clone(),
                LinkLiveStats {
                    link_id: lk.id.clone(),
                    peer_name: lk.peer_name.clone(),
                    transport: format!("{:?}", lk.transport).to_lowercase(),
                    endpoint: lk.endpoint.clone(),
                    proxy: config.effective_proxy(&lk.proxy),
                    profile: format!("{:?}", lk.profile).to_lowercase(),
                    enabled: lk.enabled,
                    monthly_cap_mb: lk.monthly_cap_mb,
                    ..Default::default()
                },
            );
        }
        Self {
            config,
            interner,
            fitter: ConsensusFitter::default(),
            compactions: store.compactions.clone(),
            store,
            shutting_down: false,
            config_generation: 1,
            config_revision: 0,
            claude_ping: ClaudePingState::default(),
            ping_phase: PingPhase::Idle,
            ping_request_id: 0,
            ping_task: None,
            claude_activity_rev: 0,
            local_id,
            last_flight_state_version: HashMap::new(),
            rolling: Default::default(),
            pending_balance: Default::default(),
            ws_anchors: Default::default(),
            incarnation: 0,
            seq_counter: 0,
            dedup_table: HashMap::new(),
            node_watermarks: HashMap::new(),
            calibration: [None; 3],
            pending_agy_drop: [None; 3],
            calibration_tokens: Default::default(),
            last_same_tick_cal: Default::default(),
            anchor_boundaries: HashSet::new(),
            pools: [
                PoolGauge::default(),
                PoolGauge::default(),
                PoolGauge::default(),
            ],
            local_flights: Vec::new(),
            last_flight_snapshot: 0.0,
            remote_flights: HashMap::new(),
            debits: VecDeque::with_capacity(8192),
            uncompacted_debits: Vec::with_capacity(1024),
            persisted_anchors: Vec::with_capacity(256),
            series: VecDeque::with_capacity(8192),
            cloud_bursts: Default::default(),
            codec_stats: CodecTelemetry::default(),
            traffic: TrafficLedger::default(),
            link_stats,
            remote_edges: HashMap::new(),
            probe_metrics: ProbeMetrics {
                mode: "OS Kernel FS Watcher".to_string(),
                ..Default::default()
            },
            boot_unix: now_unix,
            outbound_queue: VecDeque::with_capacity(256),
            outbound_notify: Arc::new(Notify::new()),
        }
    }

    pub(crate) fn replace_config(&mut self, config: NodeConfig) {
        if !config.claude_auto_start_cycle
            || self.config.has_role(crate::config::NodeRole::Probe)
                != config.has_role(crate::config::NodeRole::Probe)
        {
            self.cancel_ping();
        }
        self.config = config;
        self.config_revision = self.config_revision.wrapping_add(1);
    }

    pub(crate) fn note_claude_activity(&mut self) {
        self.claude_activity_rev = self.claude_activity_rev.saturating_add(1);
    }

    pub(crate) fn has_pending_claude_debit(&self) -> bool {
        self.pending_balance[PoolCode::Claude as usize].total != 0
    }

    pub(crate) fn clear_ping(&mut self, request_id: u64) -> bool {
        if self.ping_request_id != request_id {
            return false;
        }
        self.ping_phase = PingPhase::Idle;
        self.ping_task = None;
        true
    }

    pub(crate) fn cancel_ping(&mut self) {
        if let Some((id, task)) = self.ping_task.take() {
            task.abort();
            if id != self.ping_request_id {
                return;
            }
        }
        if self.ping_phase == PingPhase::Running {
            self.claude_ping.last_outcome = Some("interrupted".into());
        }
        self.clear_ping(self.ping_request_id);
    }

    fn ping_path(&self) -> std::path::PathBuf {
        self.store
            .archive_dir
            .with_file_name("claude_ping_state.json")
    }

    pub(crate) fn save_ping(&mut self, next: ClaudePingState) -> std::io::Result<()> {
        use std::io::Write;
        let path = self.ping_path();
        let tmp = path.with_extension("json.tmp");
        {
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(&serde_json::to_vec(&next)?)?;
            f.sync_data()?;
        }
        std::fs::rename(tmp, &path)?;
        #[cfg(unix)]
        std::fs::File::open(path.parent().unwrap())?.sync_all()?;
        self.claude_ping = next;
        Ok(())
    }

    pub(crate) fn rearm_ping(&mut self) -> std::io::Result<()> {
        self.save_ping(ClaudePingState {
            last_seen_active_reset_ts: self.claude_ping.last_seen_active_reset_ts,
            ..Default::default()
        })
    }

    fn observe_claude_cycle(&mut self, reset: i64, now: f64) {
        if reset <= 0 || reset as f64 <= now - 60.0 {
            return;
        }
        let mut next = self.claude_ping.clone();
        next.last_seen_active_reset_ts = next.last_seen_active_reset_ts.max(reset);
        if !next.armed && next.attempted_at > 0. && reset > next.attempted_at as i64 {
            next.armed = true;
        }
        if next != self.claude_ping && self.save_ping(next).is_err() {
            eprintln!("Could not persist Claude cycle observation");
        }
    }

    fn ping_status(&self) -> Value {
        let enabled = self.config.claude_auto_start_cycle;
        let ping = &self.claude_ping;
        let state = match self.ping_phase {
            _ if !enabled => "disabled",
            PingPhase::Pending => "pending",
            PingPhase::Running => "running",
            PingPhase::Idle if ping.armed => "armed",
            PingPhase::Idle => "attempted",
        };
        json!({
            "enabled": enabled, "state": state,
            "last_attempt_ts": (ping.attempted_at > 0.).then_some(ping.attempted_at),
            "last_model": ping.last_model, "last_outcome": ping.last_outcome,
            "last_seen_active_reset_ts": ping.last_seen_active_reset_ts,
        })
    }

    fn ledger_path(&self) -> std::path::PathBuf {
        self.store.archive_dir.with_file_name("traffic_ledger.json")
    }

    pub fn flush_traffic(&mut self) -> std::io::Result<()> {
        if !self.traffic.dirty {
            return Ok(());
        }
        let path = self.ledger_path();
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec(&self.traffic)?)?;
        std::fs::rename(tmp, path)?;
        self.traffic.dirty = false;
        Ok(())
    }

    pub fn refresh_budgets(&mut self, now: f64) {
        if now < self.traffic.start {
            return;
        }
        let rollover = self.traffic.roll(now);
        let now = now.max(self.traffic.start);
        for (id, stats) in &mut self.link_stats {
            if rollover {
                stats.session_traffic = MonthlyTraffic::default();
            }
            if let Some(link) = self.config.links.iter().find(|l| l.id == *id) {
                stats.monthly_cap_mb = link.monthly_cap_mb;
            }
            self.traffic
                .links
                .get(id)
                .copied()
                .unwrap_or(stats.session_traffic)
                .update(stats, now, self.traffic.end);
        }
    }

    pub(crate) fn record_traffic(&mut self, id: &str, now: f64, tx: bool, wire: u64, headers: u64) {
        if (wire == 0 && headers == 0) || now < self.traffic.start {
            return;
        }
        if now >= self.traffic.end {
            self.refresh_budgets(now);
        }
        let Some(stats) = self.link_stats.get_mut(id) else {
            return;
        };
        if self.config.links.iter().any(|l| l.id == id) {
            let row = self.traffic.links.entry(id.to_owned()).or_default();
            row.add(now, tx, wire, headers);
            row.update(stats, now, self.traffic.end);
            self.traffic.dirty = true;
        } else {
            stats.session_traffic.add(now, tx, wire, headers);
            stats.session_traffic.update(stats, now, self.traffic.end);
        }
    }

    pub(crate) fn available_tx(&self, id: &str, now: f64) -> f64 {
        let Some(stats) = self.link_stats.get(id) else {
            return f64::INFINITY;
        };
        let cap = stats.monthly_cap_mb * MB;
        if cap <= 0.0 {
            return f64::INFINITY;
        }
        let remaining = (cap - stats.monthly_actual_mb * MB).max(0.0);
        if stats.budget_tier != BudgetTier::HardCap {
            return remaining;
        }
        let balance = self
            .traffic
            .links
            .get(id)
            .map_or(BURST, |row| row.balance(now, cap));
        remaining.min(balance)
    }

    // One bucket per configured link, shared across reconnects and saved
    // alongside the counters so restarting cannot mint another 8 KiB.
    pub(crate) fn allow_tx(&mut self, id: &str, now: f64, bytes: u64) -> bool {
        if now < self.traffic.start || now >= self.traffic.end {
            self.refresh_budgets(now);
        }
        let available = self.available_tx(id, now);
        if available < bytes as f64 {
            return false;
        }
        if self
            .link_stats
            .get(id)
            .is_some_and(|s| s.budget_tier == BudgetTier::HardCap)
        {
            let row = self.traffic.links.entry(id.to_owned()).or_default();
            row.bucket = Some(ByteBucket {
                tokens: available - bytes as f64,
                updated: row.bucket.map_or(now, |b| b.updated.max(now)),
            });
            self.traffic.dirty = true;
        }
        true
    }

    fn restore_remote_version(&mut self, origin: String, (inc, seq): (u32, u64)) {
        self.observe_remote_incarnation(&origin, inc);
        if seq > 0 {
            self.dedup_table
                .entry(origin)
                .or_default()
                .check_and_mark(inc, seq);
        }
    }

    fn merge_curve(
        &mut self,
        model: &str,
        pool: PoolCode,
        origin: &str,
        stats: OriginFitStats,
    ) -> bool {
        if !self
            .fitter
            .get_or_create(model, pool)
            .merge_origin_crdt(origin, stats)
        {
            return false;
        }
        // A late replacement must not resurrect evidence from before a peer update.
        for last in self.last_same_tick_cal.iter_mut().flatten() {
            last.fit.forget_evidence(model);
        }
        true
    }

    pub fn recover(&mut self) -> std::io::Result<()> {
        match std::fs::read(self.ping_path()) {
            Ok(data) => {
                self.claude_ping = match serde_json::from_slice::<ClaudePingState>(&data) {
                    Ok(mut ping)
                        if ping.attempted_at >= 0. && ping.last_seen_active_reset_ts >= 0 =>
                    {
                        if ping.last_outcome.as_deref() == Some("starting") {
                            ping.last_outcome = Some("interrupted".into());
                        }
                        ping.last_model = ping
                            .last_model
                            .filter(|id| crate::probe::valid_claude_model(id));
                        ping
                    }
                    _ => {
                        eprintln!("Ignoring corrupt Claude ping state. Auto-start is disarmed.");
                        ClaudePingState {
                            armed: false,
                            last_outcome: self
                                .config
                                .claude_auto_start_cycle
                                .then(|| "err: corrupt ping state".into()),
                            ..Default::default()
                        }
                    }
                };
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        match std::fs::read(self.ledger_path()) {
            Ok(data) => self.traffic = serde_json::from_slice(&data)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        self.refresh_budgets(self.boot_unix);
        let ordered_events = self.store.replay_all_ordered(&mut self.interner)?.events;
        self.incarnation = self.store.next_incarnation()?;
        let (id, new) = self.interner.intern_node(&self.config.node_id)?;
        self.local_id = id;
        if new {
            self.store.stage_dict_define(true, id, &self.config.node_id);
        }
        for ev in ordered_events {
            let archived = matches!(ev, WalEvent::Archived(_));
            match ev {
                WalEvent::Curve(c) => {
                    if !c.stats.valid_kappa() {
                        continue;
                    }
                    self.restore_remote_version(c.origin.clone(), c.stats.debit_seq_frontier);
                    self.merge_curve(&c.model, c.pool, &c.origin, c.stats);
                }
                WalEvent::Anchor(a) => {
                    if let Some(version) = a
                        .source_version
                        .filter(|_| a.origin_node != self.config.node_id)
                    {
                        self.restore_remote_version(a.origin_node.clone(), version);
                    }
                    self.record_anchor(a, false, false);
                }
                WalEvent::Debit(d) | WalEvent::Archived(d) => {
                    if let Some(version) = d.source_version {
                        if let Some(origin) =
                            self.interner.node_name(d.origin_id).map(str::to_owned)
                        {
                            self.restore_remote_version(origin, version);
                        }
                    }
                    self.observe_debit(&d);
                    if !archived {
                        self.uncompacted_debits.push(d);
                    }
                }
            }
        }
        self.prune_rates(self.boot_unix);
        Ok(())
    }

    pub fn prune_rates(&mut self, now: f64) {
        let cutoff = ((now - 25.0 * 3600.0) / 60.0).floor() as i64;
        for (idx, buckets) in self.rolling.iter_mut().enumerate() {
            while buckets.first_key_value().is_some_and(|(&t, _)| t < cutoff) {
                buckets.pop_first();
            }
            self.calibration_tokens[idx]
                .prune(cutoff, self.calibration[idx].map(|(t, ..)| deciseconds(t)));
        }
    }

    pub fn push_outbound(&mut self, env: MeshEnvelope) {
        self.outbound_queue.push_back(env);
        self.outbound_notify.notify_one();
    }

    pub fn next_seq(&mut self) -> u64 {
        self.seq_counter = self.seq_counter.saturating_add(1);
        self.seq_counter
    }

    /// Returns true if we should skip a redundant official CLI probe because a fresh peer anchor is within lease!
    pub fn has_fresh_anchor_lease(&self, pool: PoolCode, now_u: f64) -> bool {
        let g = &self.pools[pool as usize];
        g.last_anchor_ts > 0.0
            && (now_u - g.last_anchor_ts) < self.config.anchor_lease_sec
            && g.last_anchor_origin != self.config.node_id
            && !g.last_anchor_origin.is_empty()
    }

    // Live observations and recovery must train and display the same persisted values.
    fn observe_debit(&mut self, d: &ColumnarDebitRecord) {
        let Some(model) = self.interner.model_name(d.model_id).map(str::to_owned) else {
            return;
        };
        let Some(origin) = self.interner.node_name(d.origin_id).map(str::to_owned) else {
            return;
        };
        self.fitter
            .observe_step_and_record_residual(&origin, &model, d);
        self.apply_debit_to_ram(d, &origin, &model);
    }

    pub fn record_debit(
        &mut self,
        origin: &str,
        model: &str,
        mut rec: ColumnarDebitRecord,
    ) -> Option<(u16, u16)> {
        if self.shutting_down || !self.store.writable() {
            return None;
        }
        let (oid, new_origin) = self
            .interner
            .intern_node(origin)
            .map_err(|e| self.store.fail(&e))
            .ok()?;
        let (mid, new_model) = self
            .interner
            .intern_model(model)
            .map_err(|e| self.store.fail(&e))
            .ok()?;
        if new_origin {
            self.store.stage_dict_define(true, oid, origin);
        }
        if new_model {
            self.store.stage_dict_define(false, mid, model);
        }
        rec.origin_id = oid;
        rec.model_id = mid;
        rec.event_ordinal = self.store.alloc_ordinal();
        self.store.stage_debit(&rec);
        if !self.store.writable() {
            return None;
        }
        self.observe_debit(&rec);
        self.uncompacted_debits.push(rec);
        Some((oid, mid))
    }

    /// Ingest a local debit, fit curve, compute predictive residual, stage to WAL & enqueue mesh broadcast!
    pub fn record_local_debit(
        &mut self,
        now_u: f64,
        pool: PoolCode,
        model: &str,
        equiv_out_tokens: u64,
        elapsed_sec: f64,
        prefill_share_permille: i64,
    ) {
        if self.shutting_down || !self.store.writable() {
            return;
        }
        let max_ds = if pool == PoolCode::Codex {
            900.0
        } else {
            1200.0
        };
        let elapsed_ds = (elapsed_sec * 10.0).round().clamp(15.0, max_ds) as u32;
        let actual_ubp = {
            let prof = self.fitter.get_or_create(model, pool);
            prof.estimate_ubp_from_tokens(equiv_out_tokens).max(1)
        };
        let pred_ubp = self.fitter.predict_step_ubp(model, pool, elapsed_ds);
        let self_node = self.config.node_id.clone();
        let pf_u16 = prefill_share_permille.clamp(150, 920) as u16;
        let ts_ds = deciseconds(now_u);
        let Some((oid, mid)) = self.record_debit(
            &self_node,
            model,
            ColumnarDebitRecord {
                source_version: None,
                event_ordinal: 0,
                ts_ds,
                origin_id: 0,
                pool,
                model_id: 0,
                elapsed_ds,
                actual_ubp,
                pred_ubp,
                prefill_share_permille: pf_u16,
                equiv_out_tokens,
            },
        ) else {
            return;
        };
        let seq = self.next_seq();
        let inc = self.incarnation;
        self.push_outbound(MeshEnvelope {
            origin_id: oid,
            origin_name: self_node,
            incarnation: inc,
            seq,
            ttl: 4,
            ts_ds,
            payload: WirePayload::DebitResidual {
                pool,
                model_id: mid,
                model_name: model.to_string(),
                elapsed_ds,
                actual_ubp,
                pred_ubp,
                prefill_share_permille: pf_u16,
                equiv_out_tokens,
            },
        });
    }

    pub fn apply_debit_to_ram(&mut self, debit: &ColumnarDebitRecord, origin: &str, model: &str) {
        let ts = debit.ts_ds;
        let t = ts as f64 / 10.0;
        let pool = debit.pool;
        let actual_ubp = debit.actual_ubp;
        let is_local = origin == self.config.node_id;
        let idx = pool as usize;
        let bucket = self.rolling[idx]
            .entry(ts.div_euclid(MINUTE_DS))
            .or_default();
        bucket.total.add(is_local, actual_ubp);
        bucket
            .times
            .entry(ts)
            .or_default()
            .add(is_local, actual_ubp);
        if debit.equiv_out_tokens > 0 {
            let amount = u128::from(debit.equiv_out_tokens);
            if self.calibration[idx].is_none_or(|(t, ..)| ts >= deciseconds(t)) {
                self.calibration_tokens[idx].add(ts, debit.model_id, amount);
            } else if let Some(last) = &mut self.last_same_tick_cal[idx] {
                // A replacement that reopens the window must return this debit too.
                if last.previous.is_some_and(|(t, ..)| ts >= deciseconds(t)) {
                    *last.reopen_tokens.entry(debit.model_id).or_default() += amount;
                }
            }
        }
        if pool == PoolCode::Claude {
            self.note_claude_activity();
        }
        self.pending_balance[idx].debit(&mut self.pools[idx], ts, actual_ubp);
        if debit.equiv_out_tokens > 0 {
            self.apply_delayed_cloud_debit(idx, ts, actual_ubp);
        }
        // Keep the newest timestamps. Ordered appends and stale backfills are O(1).
        if self.debits.len() < 6000 || t >= self.debits[0].t {
            if self.debits.len() == 6000 {
                self.debits.pop_front();
            }
            let row = DebitRow::from_record(debit, origin, model, is_local);
            if self.debits.back().is_none_or(|last| last.t <= t) {
                self.debits.push_back(row);
            } else {
                let i = self.debits.partition_point(|d| d.t <= t);
                self.debits.insert(i, row);
            }
        }
        self.push_series_point(
            t,
            if pool == PoolCode::Codex {
                "codex_debit"
            } else {
                "agy_debit"
            },
        );
        self.store.metrics.total_debits_in_ram = self.debits.len();
    }

    fn apply_delayed_cloud_debit(&mut self, idx: usize, ts: i64, amount: i64) {
        let Some(last) = &mut self.last_same_tick_cal[idx] else {
            return;
        };
        if ts >= last.anchor_ts_ds {
            return;
        }
        // Even a reading below the burst threshold may be superseded.
        if last.previous.is_some_and(|(t, ..)| ts >= deciseconds(t)) {
            last.post_anchor_debit_ubp = last.post_anchor_debit_ubp.saturating_add(amount);
        }
        let bursts = &mut self.cloud_bursts[idx];
        bursts.retain_mut(|burst| burst.apply_delayed_debit(ts, amount));
        // Keep the displaced burst current until the tick commits. If the
        // debit freed a slot, it already fits in the visible history again.
        if let Some(mut old) = last.evicted_burst.take() {
            if !old.apply_delayed_debit(ts, amount) {
                return;
            }
            if bursts.len() < MAX_CLOUD_BURSTS {
                bursts.push_front(old);
            } else {
                last.evicted_burst = Some(old);
            }
        }
    }

    /// Every accepted reading advances the lease and is durable, even after a debit at the same balance.
    /// Returns `true` if the anchor was accepted and applied.
    pub fn record_anchor(
        &mut self,
        mut anchor: AnchorRecord,
        broadcast: bool,
        persist: bool,
    ) -> bool {
        if self.shutting_down || (persist && !self.store.writable()) {
            return false;
        }
        let idx = anchor.pool as usize;
        if !anchor.ts_sec.is_finite()
            || !anchor.rem_pct.is_finite()
            || anchor.credits.is_some_and(|c| !c.is_finite())
            || anchor.window_5h_pct.is_some_and(|p| !p.is_finite())
        {
            return false;
        }
        let rank = anchor.rank();
        let anchor_ds = rank.0;
        let current = self.pools[idx].rank();
        let wins_tie = current.is_some_and(|last| anchor_ds == last.0 && rank > last);
        let loses = anchor.floor_only || current.is_some_and(|last| rank <= last);
        let late_codex = anchor.pool == PoolCode::Codex
            && !anchor.floor_only
            && current.is_some_and(|last| anchor_ds < last.0);
        let late_loser = late_codex
            && self.persisted_anchors.iter().rev().any(|a| {
                a.pool == anchor.pool
                    && ((!a.floor_only && deciseconds(a.ts_sec) == anchor_ds && a.rank() >= rank)
                        || (anchor.source_version.is_some()
                            && a.origin_node == anchor.origin_node
                            && a.source_version == anchor.source_version))
            });
        let late_winner = late_codex && !late_loser;
        if !persist && !late_loser {
            self.persisted_anchors.push(anchor.clone());
            self.store.metrics.total_anchors_in_ram = self.persisted_anchors.len();
        }
        // Rebuild and enforce the per-pool version floor before timestamp checks so
        // timestamp-stale anchors cannot bypass dedup or trigger repeated relaying.
        if let Some(version) = anchor
            .source_version
            .filter(|_| anchor.origin_node != self.config.node_id)
        {
            let origin = self
                .dedup_table
                .entry(anchor.origin_node.clone())
                .or_default();
            if origin.stale_anchor(anchor.pool, version, wins_tie, late_winner) {
                return false;
            }
            origin.anchor_versions[idx] = origin.anchor_versions[idx].max(Some(version));
            if persist && loses && !late_winner {
                anchor.floor_only = true;
                self.persist_anchor(&mut anchor);
            }
        }
        if late_winner {
            if persist {
                self.persist_anchor(&mut anchor);
            }
            // Only the floor changes. The latest raw reading still owns the
            // lease, reconnect envelope, calibration boundary and metadata.
            return self.rebuild_codex_floor(&anchor);
        }
        if anchor.pool == PoolCode::Claude
            && (anchor.rem_pct < 99.99
                || anchor.window_5h_pct.is_some_and(|p| p < 99.99)
                || anchor.reset_ts_sec != 0
                || anchor.reset_time.as_deref().is_some_and(|t| !t.is_empty()))
        {
            self.note_claude_activity();
        }
        if loses {
            return false;
        }
        if persist && anchor.pool == PoolCode::Claude {
            self.observe_claude_cycle(anchor.reset_ts_sec, crate::now_unix());
        }
        let calibration_boundary = self.calibrate_anchor(&anchor, anchor_ds, persist);

        let pending = &mut self.pending_balance[idx];
        // Retained plateau debits must not pin every idle poll in compaction.
        let since = pending.codex_floor.map_or(i64::MIN, |f| f.latest_ds);
        let covers_debits = pending.by_time.range(since..=anchor_ds).next().is_some();
        let base = pending.anchor(&anchor, anchor_ds);
        // Apply the entire winning sample, including absent fields. A loser
        // arriving first must not supply metadata to the winner.
        self.pools[idx] = PoolGauge {
            rem_pct: Some(remaining_pct(base, pending.effective_pending())),
            server_rem_int: if anchor.pool == PoolCode::Codex {
                Some(base.round())
            } else {
                anchor.server_rem_int
            },
            window_5h_pct: anchor.window_5h_pct,
            reset_time: anchor.reset_time.clone(),
            reset_ts_sec: anchor.reset_ts_sec,
            credits: anchor.credits,
            last_anchor_ts: anchor.ts_sec,
            last_anchor_origin: anchor.origin_node.clone(),
            last_anchor_rem_pct: Some(base),
            last_rank_rem_pct: Some(anchor.rem_pct),
        };

        let local = anchor.origin_node == self.config.node_id;
        if broadcast && local {
            anchor.source_version = Some((self.incarnation, self.next_seq()));
        }
        if persist {
            self.persist_anchor(&mut anchor);
        }
        if calibration_boundary || covers_debits {
            self.anchor_boundaries.insert(anchor.event_ordinal);
        }
        self.push_series_point(
            anchor.ts_sec,
            if anchor.pool == PoolCode::Codex {
                "server_step"
            } else {
                "agy_poll"
            },
        );

        // Never manufacture a local version for a remote or legacy reading.
        self.ws_anchors[idx] = None;
        // A legacy remote reading without a recorded hop budget is display-only.
        let ttl = if local {
            4
        } else {
            anchor.relay_ttl.unwrap_or(0)
        };
        if let Some((inc, seq)) = anchor.source_version.filter(|_| ttl > 0) {
            let env = MeshEnvelope {
                // Numeric IDs are link-local. encode_link resolves the original name.
                origin_id: if local { self.local_id } else { 0 },
                origin_name: anchor.origin_node,
                incarnation: inc,
                seq,
                ttl,
                ts_ds: deciseconds(anchor.ts_sec),
                payload: WirePayload::AnchorResidual {
                    pool: anchor.pool,
                    server_rem_ubp: (anchor.rem_pct * UBP_PER_PCT as f64).round() as i64,
                    window_5h_ubp: anchor
                        .window_5h_pct
                        .map(|v| (v * UBP_PER_PCT as f64).round() as i64)
                        .unwrap_or(-1),
                    reset_ts_sec: anchor.reset_ts_sec,
                    credits_x100: anchor
                        .credits
                        .map(|v| (v * 100.0).round() as i64)
                        .unwrap_or(-1),
                },
            };
            self.ws_anchors[idx] = Some(env.clone());
            if broadcast && local {
                self.push_outbound(env);
            }
        }
        true
    }

    fn rebuild_codex_floor(&mut self, late: &AnchorRecord) -> bool {
        let idx = PoolCode::Codex as usize;
        let anchors = self
            .persisted_anchors
            .iter()
            .filter(|a| a.pool == PoolCode::Codex);
        let mut previous = None;
        let mut current = None;
        for ((tick, _), a) in history_winners(anchors) {
            previous = current;
            current = Some(CodexFloor::advance(previous, tick, a));
        }
        let floor = current.expect("late Codex anchor has a ranked successor");
        let pending = &mut self.pending_balance[idx];
        let old = pending.codex_floor.expect("ranked Codex gauge has a floor");
        let retained = pending.prev_codex_floor.unwrap_or(old).start_ds;
        let needed = previous.unwrap_or(floor).start_ds;
        if needed < retained {
            // A late first step or a replacement can reopen already pruned
            // ticks. During replay, later ordinals will be observed normally.
            let mut restored = BTreeMap::<i64, i128>::new();
            let mut restore = |d: &ColumnarDebitRecord| {
                if d.pool == PoolCode::Codex
                    && d.event_ordinal < late.event_ordinal
                    && (needed..retained).contains(&d.ts_ds)
                {
                    *restored.entry(d.ts_ds).or_default() += i128::from(d.actual_ubp);
                }
            };
            if let Err(err) = AppendOnlyStore::read_archived_debits_in_range(
                &self.store.archive_dir,
                &self.store.metrics.archive_blocks,
                needed..=retained - 1,
                |d| {
                    restore(d);
                    Ok(())
                },
            ) {
                self.store.fail(&std::io::Error::other(err));
                return false;
            }
            self.uncompacted_debits.iter().for_each(restore);
            pending.by_time.append(&mut restored);
        }
        pending.prune_before(needed);
        pending.total = pending.by_time.values().sum();
        pending.before_confirmed = pending
            .by_time
            .range(..floor.confirmed_ds)
            .map(|(_, v)| v)
            .sum();
        pending.prev_codex_floor = previous;
        pending.codex_floor = Some(floor);
        let gauge = &mut self.pools[idx];
        gauge.last_anchor_rem_pct = Some(floor.rem_pct);
        gauge.server_rem_int = Some(floor.rem_pct.round());
        gauge.rem_pct = Some(remaining_pct(floor.rem_pct, pending.effective_pending()));
        // A historical reading behind a subsequent reset need not be relayed.
        floor.start_ds <= deciseconds(late.ts_sec) || floor.start_ds != old.start_ds
    }

    // A newer tick commits the previous window. Only a strictly winning
    // replacement at the same tick reuses its original prediction inputs.
    fn begin_calibration(&mut self, pool: PoolCode, tick: i64) -> SameTickCalRollback {
        let idx = pool as usize;
        if let Some(mut last) = self.last_same_tick_cal[idx]
            .take()
            .filter(|last| last.anchor_ts_ds == tick)
        {
            self.pending_agy_drop[idx] = last.prev_pending_agy_drop;
            last.superseded
                .extend(last.fit.calibrated_models().map(str::to_owned));
            std::mem::take(&mut last.fit).restore(
                &mut self.fitter,
                pool,
                &self.config.node_id,
                tick,
            );
            let bursts = &mut self.cloud_bursts[idx];
            if bursts.back().is_some_and(|b| deciseconds(b.t) == tick) {
                bursts.pop_back();
            }
            if let Some(old) = last.evicted_burst.take() {
                bursts.push_front(old);
            }
            // An unsettled poll left the interval open. Collect its exact totals
            // again without changing this tick's frozen prediction.
            if let Some((t, ..)) = self.calibration[idx].filter(|(t, ..)| deciseconds(*t) < tick) {
                last.reopen_tokens = self.calibration_tokens[idx].close(deciseconds(t), tick);
            }
            return last;
        }

        let previous = self.calibration[idx];
        let start = previous.map_or(tick, |(t, ..)| deciseconds(t));
        let tokens = self.calibration_tokens[idx].close(start, tick);
        let window_model_ktok = tokens
            .iter()
            .filter_map(|(&id, &amount)| {
                let name = self.interner.model_name(id)?;
                Some((name.to_owned(), amount as f64 / 1000.0))
            })
            .collect();
        SameTickCalRollback {
            superseded: HashSet::new(),
            anchor_ts_ds: tick,
            previous,
            prev_pending_agy_drop: self.pending_agy_drop[idx],
            reopen_tokens: tokens,
            window_model_ktok,
            post_anchor_debit_ubp: 0,
            fit: WindowRollback::default(),
            evicted_burst: None,
        }
    }

    fn calibrate_anchor(&mut self, anchor: &AnchorRecord, tick: i64, persist: bool) -> bool {
        let idx = anchor.pool as usize;
        let mut last = self.begin_calibration(anchor.pool, tick);
        let advanced = self.apply_calibration(anchor, tick, &mut last);
        // An identical poll can start the dwell when the time gate opens.
        // Preserve that tick through compaction, but not subsequent idle polls.
        let pending_changed = self.pending_agy_drop[idx] != last.prev_pending_agy_drop;
        if persist {
            if !last.superseded.is_empty() {
                self.outbound_queue.retain(|env| {
                    !(env.origin_name == self.config.node_id
                        && env.ts_ds == tick
                        && matches!(&env.payload, WirePayload::CurveCrdt { model_name, .. }
                            if last.superseded.contains(model_name)))
                });
            }
            // A curve may already have left the queue. Publish a revision even
            // if the winner rejects the window, resets it, or leaves it open.
            let mut models: Vec<_> = last
                .fit
                .calibrated_models()
                .chain(last.superseded.iter().map(String::as_str))
                .collect();
            models.sort_unstable();
            models.dedup();
            for model in models {
                self.broadcast_curve(model, tick);
            }
        }
        self.last_same_tick_cal[idx] = Some(last);
        advanced || pending_changed
    }

    fn apply_calibration(
        &mut self,
        anchor: &AnchorRecord,
        tick: i64,
        last: &mut SameTickCalRollback,
    ) -> bool {
        let idx = anchor.pool as usize;
        let (_, prev_rem, prev_reset) = last.previous.unwrap_or((anchor.ts_sec, anchor.rem_pct, 0));
        let (cycle_reset, is_reset) = cycle_transition(prev_reset, prev_rem, anchor);
        self.calibration[idx] = Some((anchor.ts_sec, anchor.rem_pct, cycle_reset));
        let Some((prev_t, prev_rem, _)) = last.previous.filter(|_| !is_reset) else {
            self.pending_agy_drop[idx] = None;
            if is_reset {
                last.fit = self.fitter.reset_solo_evidence(anchor.pool);
            }
            return true;
        };
        let dt_ds = tick - deciseconds(prev_t);
        let cur_rem_ubp = (anchor.rem_pct * UBP_PER_PCT as f64).round() as i64;
        let (dt, drop_ubp) = if anchor.pool == PoolCode::Codex {
            (
                anchor.ts_sec - prev_t,
                ((prev_rem - anchor.rem_pct) * UBP_PER_PCT as f64).round() as i64,
            )
        } else {
            (
                dt_ds as f64 / 10.,
                (prev_rem * UBP_PER_PCT as f64).round() as i64 - cur_rem_ubp,
            )
        };
        let ready = match anchor.pool {
            PoolCode::Codex => dt >= 45.0 && drop_ubp > 8_000,
            // Expiring linked tokens must not change the gate during a stale hold.
            PoolCode::Gemini | PoolCode::Claude if dt >= CALIBRATION_LIMIT_SEC => {
                drop_ubp >= AGY_STALE_HOLD_UBP
            }
            PoolCode::Gemini | PoolCode::Claude if last.window_model_ktok.is_empty() => {
                dt >= 45.0 && drop_ubp >= 25_000
            }
            PoolCode::Gemini | PoolCode::Claude => {
                (dt >= 300.0 && drop_ubp >= 20_000) || (dt >= 60.0 && drop_ubp >= 80_000)
            }
        };
        let mut defer = drop_ubp <= 0 || !ready;
        if anchor.pool != PoolCode::Codex {
            self.pending_agy_drop[idx] = if defer {
                None
            } else {
                PendingAgyDrop::observe(self.pending_agy_drop[idx], tick, cur_rem_ubp, dt_ds)
            };
            defer |= self.pending_agy_drop[idx].is_some();
        }
        if defer && dt < CALIBRATION_LIMIT_SEC {
            // Unsettled drops and refunds keep the same low water and all linked
            // tokens, including when a same-tick replacement reopens the window.
            self.calibration[idx] = Some((prev_t, prev_rem, cycle_reset));
            for (model, amount) in last.reopen_tokens.drain() {
                self.calibration_tokens[idx].add(deciseconds(prev_t), model, amount);
            }
            return false;
        }
        if dt < CALIBRATION_LIMIT_SEC && drop_ubp > 0 {
            let (cloud_ubp, fit) = self.fitter.reconcile_causal_window(
                anchor.pool,
                &last.window_model_ktok,
                drop_ubp,
                tick,
                &self.config.node_id,
                anchor.origin_node != self.config.node_id,
            );
            last.fit = fit;
            let remaining = cloud_ubp.saturating_sub(last.post_anchor_debit_ubp);
            if cloud_ubp >= MIN_CLOUD_UBP && remaining >= MIN_CLOUD_UBP {
                let bursts = &mut self.cloud_bursts[idx];
                if bursts.len() == MAX_CLOUD_BURSTS {
                    last.evicted_burst = bursts.pop_front();
                }
                bursts.push_back(CloudBurst {
                    window_start_ts: prev_t,
                    t: anchor.ts_sec,
                    pool: anchor.pool,
                    delta_pct: remaining as f64 / UBP_PER_PCT as f64,
                    duration_sec: dt.clamp(120.0, 1200.0),
                });
            }
        } else {
            if dt > 6. * 3600. {
                last.fit = self.fitter.reset_solo_evidence(anchor.pool);
            }
            // Expire the training inputs, but keep the original baseline and
            // age until a ready hold settles. Never train on a stale interval.
            if self.pending_agy_drop[idx].is_some() {
                self.calibration[idx] = Some((prev_t, prev_rem, cycle_reset));
            }
        }
        true
    }

    fn persist_anchor(&mut self, anchor: &mut AnchorRecord) {
        if anchor.event_ordinal == 0 {
            anchor.event_ordinal = self.store.alloc_ordinal();
        }
        self.store.stage_anchor(anchor);
        self.persisted_anchors.push(anchor.clone());
        self.store.metrics.total_anchors_in_ram = self.persisted_anchors.len();
    }

    fn broadcast_curve(&mut self, model: &str, tick: i64) {
        let origin_name = self.config.node_id.clone();
        let Some(profile) = self.fitter.profiles.get(model) else {
            return;
        };
        // A rollback with no local price retracts our calibration at this tick.
        // Never attribute the selected peer's price to this origin.
        let empty = OriginFitStats::default();
        let stats = profile.by_origin.get(&origin_name).unwrap_or(&empty);
        if !(0..=tick).contains(&stats.calibrated_until_ts_ds) {
            return;
        }
        let Ok((model_id, _)) = self
            .interner
            .intern_model(model)
            .map_err(|e| self.store.fail(&e))
        else {
            return;
        };
        let payload = WirePayload::CurveCrdt {
            model_id,
            model_name: model.to_owned(),
            pool: profile.pool,
            step_count: stats.step_count,
            sum_prefill_ubp: stats.sum_prefill_ubp,
            sum_decode_ubp_per_s: stats.sum_decode_ubp_per_s,
            sum_dt_ds: stats.sum_dt_ds,
            kappa_ubp_per_ktok: stats.kappa_ubp_per_ktok,
            kappa_weight: stats.kappa_weight,
            calibration_provisional: stats.calibration_provisional,
        };
        // A rollback advances the envelope sequence, but restores the
        // original calibration time (or zero if there was no local price).
        let ts_ds = stats.calibrated_until_ts_ds;
        let seq = self.next_seq();
        let origin_id = self.local_id;
        self.push_outbound(MeshEnvelope {
            origin_id,
            origin_name,
            incarnation: self.incarnation,
            seq,
            ttl: 4,
            ts_ds,
            payload,
        });
    }

    pub fn update_local_flights(&mut self, now_u: f64, flights: Vec<ActiveFlight>) {
        if self.shutting_down || !self.store.writable() {
            return;
        }
        let changed = self.local_flights.len() != flights.len()
            || self.local_flights.iter().zip(flights.iter()).any(|(a, b)| {
                a.flight_id != b.flight_id
                    || a.pool != b.pool
                    || a.model != b.model
                    || a.inferring != b.inferring
            });
        if flights.iter().any(|f| {
            f.pool == PoolCode::Claude
                && !self.local_flights.iter().any(|old| {
                    old.pool == f.pool
                        && old.flight_id == f.flight_id
                        && old.started_at == f.started_at
                })
        }) {
            self.note_claude_activity();
        }
        self.local_flights = flights;

        if changed || (!self.local_flights.is_empty() && now_u - self.last_flight_snapshot >= 20.0)
        {
            self.last_flight_snapshot = now_u;
            let self_id = self.config.node_id.clone();
            let oid = self.local_id;
            let inc = self.incarnation;
            let flights_snap = self.local_flights.clone();
            let mut packed = Vec::with_capacity(flights_snap.len());
            for f in flights_snap.iter().take(crate::codec::MAX_WIRE_FLIGHTS) {
                let Ok((mid, is_new)) = self
                    .interner
                    .intern_model(&f.model)
                    .map_err(|e| self.store.fail(&e))
                else {
                    return;
                };
                if is_new {
                    self.store.stage_dict_define(false, mid, &f.model);
                    let dseq = self.next_seq();
                    self.push_outbound(MeshEnvelope {
                        origin_id: oid,
                        origin_name: self_id.clone(),
                        incarnation: inc,
                        seq: dseq,
                        ttl: 4,
                        ts_ds: (now_u * 10.0).round() as i64,
                        payload: WirePayload::DictDefine {
                            is_node: false,
                            id: mid,
                            name: f.model.clone(),
                        },
                    });
                }
                packed.push((
                    f.pool,
                    mid,
                    f.model.clone(),
                    (f.started_at * 10.0).round() as i64,
                    f.inferring,
                ));
            }
            let seq = self.next_seq();
            self.push_outbound(MeshEnvelope {
                origin_id: oid,
                origin_name: self_id,
                incarnation: inc,
                seq,
                ttl: 4,
                ts_ds: (now_u * 10.0).round() as i64,
                payload: WirePayload::FlightDelta { flights: packed },
            });
        }
    }

    // Durable records establish an incarnation floor, not a flight sequence.
    fn observe_remote_incarnation(&mut self, origin: &str, incarnation: u32) {
        if self
            .last_flight_state_version
            .get(origin)
            .is_some_and(|&(inc, _)| inc >= incarnation)
        {
            return;
        }
        self.remote_flights.remove(origin);
        for link in self.link_stats.values_mut() {
            if link
                .flight_source
                .as_ref()
                .is_some_and(|(source, inc)| source == origin && *inc < incarnation)
            {
                link.models.clear();
                link.active_flights = 0;
                link.flight_source = None;
            }
        }
        self.last_flight_state_version
            .insert(origin.to_owned(), (incarnation, 0));
    }

    /// Ingest an incoming mesh envelope (loop-free, restart-safe via incarnation+128-seq sliding window,
    /// using per-peer resolved origin_name & model_name so fresh nodes NEVER collide on id=1 or dynamic model IDs!).
    pub fn ingest_remote_envelope(&mut self, env: &MeshEnvelope, now_u: f64) -> bool {
        self.ingest_remote_with_relay(env, now_u, true)
    }

    pub fn ingest_remote_with_relay(
        &mut self,
        env: &MeshEnvelope,
        now_u: f64,
        relay_enabled: bool,
    ) -> bool {
        if self.shutting_down
            || !self.store.writable()
            || (env.seq == 0 && !matches!(env.payload, WirePayload::DictDefine { .. }))
        {
            return false;
        }
        if env.origin_name == self.config.node_id
            || env.origin_name.starts_with("unknown-peer-node-")
        {
            self.codec_stats.dedup_dropped = self.codec_stats.dedup_dropped.saturating_add(1);
            return false;
        }
        let flight_update = matches!(
            env.payload,
            WirePayload::FlightDelta { .. } | WirePayload::Heartbeat { .. }
        );
        let version = (env.incarnation, env.seq);
        let previous = self
            .last_flight_state_version
            .get(&env.origin_name)
            .copied();
        if flight_update && previous.is_some_and(|last| version <= last) {
            self.codec_stats.dedup_dropped = self.codec_stats.dedup_dropped.saturating_add(1);
            return false;
        }
        let origin = self.dedup_table.entry(env.origin_name.clone()).or_default();
        let accepted = match env.payload {
            WirePayload::AnchorResidual {
                pool,
                server_rem_ubp,
                reset_ts_sec,
                ..
            } => {
                // Keep per-pool floors independent of the shared 128-sequence window.
                let rank = (
                    env.ts_ds,
                    reset_ts_sec,
                    Reverse(server_rem_ubp),
                    env.origin_name.as_str(),
                );
                let current = self.pools[pool as usize].rank();
                let wins_tie = current.is_some_and(|last| env.ts_ds == last.0 && rank > last);
                let late_codex =
                    pool == PoolCode::Codex && current.is_some_and(|last| env.ts_ds < last.0);
                if env.seq != 0 && origin.stale_anchor(pool, version, wins_tie, late_codex) {
                    false
                } else {
                    let _ = origin.check_and_mark(env.incarnation, env.seq);
                    true
                }
            }
            _ => origin.check_and_mark(env.incarnation, env.seq),
        };
        if !accepted {
            self.codec_stats.dedup_dropped = self.codec_stats.dedup_dropped.saturating_add(1);
            return false;
        }
        self.observe_remote_incarnation(&env.origin_name, env.incarnation);
        if flight_update {
            self.last_flight_state_version
                .insert(env.origin_name.clone(), version);
        }
        self.node_watermarks
            .insert(env.origin_name.clone(), env.ts_ds as f64 / 10.0);

        match &env.payload {
            WirePayload::DictDefine { is_node, name, .. } => {
                // Re-intern into OUR OWN canonical local IDs (never overwrite our ID table with peer's local ID!)
                if *is_node {
                    let Ok((lid, is_new)) = self
                        .interner
                        .intern_node(name)
                        .map_err(|e| self.store.fail(&e))
                    else {
                        return false;
                    };
                    if is_new {
                        self.store.stage_dict_define(true, lid, name);
                    }
                } else {
                    let Ok((lid, is_new)) = self
                        .interner
                        .intern_model(name)
                        .map_err(|e| self.store.fail(&e))
                    else {
                        return false;
                    };
                    if is_new {
                        self.store.stage_dict_define(false, lid, name);
                    }
                }
            }
            WirePayload::FlightDelta { flights } => {
                let mut list = Vec::with_capacity(flights.len());
                for (i, (pool, _mid, model_name, start_ds, inf)) in flights.iter().enumerate() {
                    list.push(ActiveFlight {
                        flight_id: format!("peer:{}:{}:{}", env.origin_name, pool.as_str(), i),
                        origin_node: env.origin_name.clone(),
                        incarnation: env.incarnation,
                        is_local: false,
                        pool: *pool,
                        channel: if *pool == PoolCode::Codex {
                            "codex".to_string()
                        } else {
                            "agy".to_string()
                        },
                        model: model_name.clone(),
                        started_at: *start_ds as f64 / 10.0,
                        last_seen: now_u,
                        inferring: *inf,
                    });
                }
                if list.iter().any(|f| f.pool == PoolCode::Claude) {
                    self.note_claude_activity();
                }
                self.remote_flights.insert(env.origin_name.clone(), list);
            }
            WirePayload::DebitResidual {
                pool,
                model_name,
                elapsed_ds,
                actual_ubp,
                pred_ubp,
                prefill_share_permille,
                equiv_out_tokens,
                ..
            } => {
                if self
                    .record_debit(
                        &env.origin_name,
                        model_name,
                        ColumnarDebitRecord {
                            source_version: Some((env.incarnation, env.seq)),
                            event_ordinal: 0,
                            ts_ds: env.ts_ds,
                            origin_id: 0,
                            pool: *pool,
                            model_id: 0,
                            elapsed_ds: *elapsed_ds,
                            actual_ubp: *actual_ubp,
                            pred_ubp: *pred_ubp,
                            prefill_share_permille: *prefill_share_permille,
                            equiv_out_tokens: *equiv_out_tokens,
                        },
                    )
                    .is_none()
                {
                    return false;
                }
            }
            WirePayload::AnchorResidual {
                pool,
                server_rem_ubp,
                window_5h_ubp,
                reset_ts_sec,
                credits_x100,
            } => {
                let reset_time = if *reset_ts_sec > 0 {
                    chrono::DateTime::from_timestamp(*reset_ts_sec, 0).map(|d| d.to_rfc3339())
                } else {
                    None
                };
                if !self.record_anchor(
                    AnchorRecord {
                        relay_ttl: Some(if relay_enabled {
                            env.ttl.saturating_sub(1)
                        } else {
                            0
                        }),
                        floor_only: false,
                        source_version: Some(version),
                        event_ordinal: 0,
                        ts_sec: env.ts_ds as f64 / 10.0,
                        pool: *pool,
                        rem_pct: *server_rem_ubp as f64 / UBP_PER_PCT as f64,
                        server_rem_int: Some((*server_rem_ubp as f64 / UBP_PER_PCT as f64).round()),
                        window_5h_pct: if *window_5h_ubp >= 0 {
                            Some(*window_5h_ubp as f64 / UBP_PER_PCT as f64)
                        } else {
                            None
                        },
                        reset_time,
                        reset_ts_sec: *reset_ts_sec,
                        credits: if *credits_x100 >= 0 {
                            Some(*credits_x100 as f64 / 100.0)
                        } else {
                            None
                        },
                        origin_node: env.origin_name.clone(),
                    },
                    false,
                    true,
                ) {
                    return false;
                }
            }
            WirePayload::CurveCrdt {
                model_name,
                pool,
                step_count,
                sum_prefill_ubp,
                sum_decode_ubp_per_s,
                sum_dt_ds,
                kappa_weight,
                calibration_provisional,
                kappa_ubp_per_ktok,
                ..
            } => {
                let mut stats = OriginFitStats {
                    debit_seq_frontier: (env.incarnation, env.seq),
                    calibration_version: (env.incarnation, env.seq),
                    calibrated_until_ts_ds: env.ts_ds,
                    kappa_weight: *kappa_weight,
                    calibration_provisional: *calibration_provisional,
                    kappa_ubp_per_ktok: *kappa_ubp_per_ktok,
                    step_count: *step_count,
                    sum_prefill_ubp: *sum_prefill_ubp,
                    sum_decode_ubp_per_s: *sum_decode_ubp_per_s,
                    sum_dt_ds: *sum_dt_ds,
                };
                stats.normalize_kappa_weight();
                if !stats.valid_kappa() {
                    return false;
                }
                if self.merge_curve(model_name, *pool, &env.origin_name, stats.clone()) {
                    let event_ordinal = self.store.alloc_ordinal();
                    self.store.stage_curve(CurveRecord {
                        event_ordinal,
                        origin: env.origin_name.clone(),
                        model: model_name.clone(),
                        pool: *pool,
                        stats,
                    });
                }
            }
            WirePayload::LinkDigest { edges } => {
                for e in edges {
                    let transport = match e.transport_code {
                        0 => "lan_udp",
                        1 => "ssh_stdio",
                        2 => "wss",
                        3 => "tcp_e2ee",
                        _ => "mesh",
                    }
                    .to_string();
                    self.remote_edges.insert(
                        (env.origin_name.clone(), e.peer_name.clone()),
                        RemoteEdgeReport {
                            src_node: env.origin_name.clone(),
                            dst_node: e.peer_name.clone(),
                            transport,
                            online: e.online,
                            rtt_ms: if e.rtt_x10_ms > 0 {
                                Some(e.rtt_x10_ms as f64 / 10.0)
                            } else {
                                None
                            },
                            tx_bytes: e.tx_bytes,
                            rx_bytes: e.rx_bytes,
                            tx_packets: e.tx_packets,
                            rx_packets: e.rx_packets,
                            monthly_est_mb: e.monthly_est_x100_mb as f64 / 100.0,
                            monthly_cap_mb: e.monthly_cap_x10_mb as f64 / 10.0,
                            updated_unix: now_u,
                        },
                    );
                }
            }
            WirePayload::Heartbeat { active_flights, .. } => {
                if *active_flights == 0 {
                    self.remote_flights.remove(&env.origin_name);
                } else if let Some(list) = self.remote_flights.get_mut(&env.origin_name) {
                    let mut claude_active = false;
                    for f in list.iter_mut().filter(|f| f.incarnation == env.incarnation) {
                        claude_active |= f.pool == PoolCode::Claude;
                        f.last_seen = now_u;
                    }
                    if claude_active {
                        self.note_claude_activity();
                    }
                }
            }
        }
        self.store.writable()
    }

    fn push_series_point(&mut self, t: f64, kind: &str) {
        let c = &self.pools[PoolCode::Codex as usize];
        let g = &self.pools[PoolCode::Gemini as usize];
        let cl = &self.pools[PoolCode::Claude as usize];
        // Suppress stale AGY points >15m past real agy_poll to prevent 90-degree square-wave artifacts!
        let gem_fresh = g.last_anchor_ts > 0.0 && (t - g.last_anchor_ts) <= 900.0;
        let cl_fresh = cl.last_anchor_ts > 0.0 && (t - cl.last_anchor_ts) <= 900.0;
        // Use authoritative official anchor readings for high-precision 2-decimal pools
        // (Gemini / Claude) in historical trajectory series so speculative local debit dips
        // never create upward sawtooth spikes when the real server poll reconciles.
        let gem_series_val = g.last_anchor_rem_pct.or(g.rem_pct);
        let cl_series_val = cl.last_anchor_rem_pct.or(cl.rem_pct);
        self.series.push_back(json!({
            "t": (t * 10.0).round() / 10.0,
            "kind": kind,
            "codex_smooth_pct": c.rem_pct.map(|v| (v * 10000.0).round() / 10000.0),
            "codex_server_pct": c.server_rem_int,
            "gemini_weekly_pct": if gem_fresh || kind == "agy_poll" { gem_series_val.map(|v| (v * 10000.0).round() / 10000.0) } else { None },
            "gemini_5h_pct": if gem_fresh || kind == "agy_poll" { g.window_5h_pct } else { None },
            "claude_weekly_pct": if cl_fresh || kind == "agy_poll" { cl_series_val.map(|v| (v * 10000.0).round() / 10000.0) } else { None },
        }));
        while self.series.len() > 6000 {
            self.series.pop_front();
        }
    }

    /// Net drop and hourly rate, when readings cover enough of the window.
    fn official_window_burn_rate(
        &self,
        pool: PoolCode,
        hours: f64,
        now_u: f64,
        include_pending: bool,
    ) -> Option<(f64, f64)> {
        let span = hours * 3600.0;
        let window_start = now_u - span;
        // The active cycle can predate even the earliest eligible opening.
        // Recovery can supply anchors out of time order, including losing ties.
        let mut anchors: Vec<_> = self
            .persisted_anchors
            .iter()
            .filter(|a| a.pool == pool && !a.floor_only && a.ts_sec <= now_u + 2.0)
            .collect();
        anchors.sort_by(|a, b| b.rank().cmp(&a.rank()));
        anchors.dedup_by_key(|a| deciseconds(a.ts_sec));
        anchors.reverse();

        let inside = anchors.partition_point(|a| a.ts_sec <= window_start);
        let start = inside
            .checked_sub(1)
            .filter(|&i| window_start - anchors[i].ts_sec <= 1800.0)
            .unwrap_or(inside);
        let open = anchors.get(start)?;
        if open.ts_sec > window_start + 900.0 {
            return None;
        }
        let latest_anchor = anchors.last()?;
        let latest = latest_anchor.ts_sec;
        let recent = now_u - latest <= 900.0;
        let effective_start = open.ts_sec.max(window_start);
        let end = if recent { now_u } else { latest };
        if end - effective_start < (span * 0.5).max(900.0) {
            return None;
        }

        // Codex can open the window on a stale bounce. Carry its cycle floor
        // through the prefix, but count only steps inside the window.
        let mut codex_floor = None;
        let mut low_water = anchors[0].rem_pct;
        let mut prev_reset = 0;
        let mut drop_pct = 0.0;
        for (i, a) in anchors.iter().enumerate() {
            if pool == PoolCode::Codex {
                let tick = deciseconds(a.ts_sec);
                let floor = CodexFloor::advance(codex_floor, tick, a);
                if i > start && !is_reset_advance(prev_reset, floor.cycle_base) {
                    drop_pct += (low_water - floor.rem_pct).max(0.0);
                }
                prev_reset = floor.cycle_base;
                low_water = floor.rem_pct;
                codex_floor = Some(floor);
                continue;
            }
            let (base, is_reset) = cycle_transition(prev_reset, low_water, a);
            prev_reset = base;
            if is_reset || i == start {
                low_water = a.rem_pct;
            } else if a.rem_pct < low_water {
                if i > start {
                    drop_pct += low_water - a.rem_pct;
                }
                low_water = a.rem_pct;
            }
        }
        if recent && include_pending {
            let balance = &self.pending_balance[pool as usize];
            let opening = if pool == PoolCode::Codex {
                balance.opening_pending(deciseconds(window_start))
            } else {
                0
            };
            let pending =
                (balance.effective_pending() - opening).max(0) as f64 / UBP_PER_PCT as f64;
            let projected = codex_floor.map_or(latest_anchor.rem_pct, |f| f.rem_pct) - pending;
            if projected < low_water {
                drop_pct += low_water - projected;
            }
        }
        let covered_hours = if open.ts_sec <= window_start {
            hours
        } else {
            ((now_u - open.ts_sec) / 3600.0).max(hours * 0.5)
        };
        let drop_pct = drop_pct.min(100.0);
        Some((drop_pct, drop_pct / covered_hours))
    }

    /// Evaluate live Predict-Update rate for a pool (local vs linked peer vs unlinked cloud)
    fn compute_pool_rates(
        &self,
        pool: PoolCode,
        now_u: f64,
    ) -> (f64, f64, f64, f64, f64, f64, u64, u64, u64, bool, bool) {
        let mut local_inflight = false;
        let mut peer_inflight = false;
        let mut local_pred_rate = 0.0f64;
        let mut peer_pred_rate = 0.0f64;

        let predicted_rate = |flight: &ActiveFlight| {
            let age = (now_u - flight.started_at).max(0.0);
            self.fitter
                .profiles
                .get(&flight.model)
                .map(|profile| profile.eval_inflight_rate_pct_per_hr(age))
                .unwrap_or_else(|| {
                    crate::fitting::ModelFitProfile::from_prior(&flight.model, pool)
                        .eval_inflight_rate_pct_per_hr(age)
                })
        };
        for f in &self.local_flights {
            if f.pool == pool {
                local_inflight = true;
                if f.inferring {
                    local_pred_rate += predicted_rate(f);
                }
            }
        }
        for flist in self.remote_flights.values() {
            for f in flist {
                if f.pool == pool && (now_u - f.last_seen) <= 45.0 {
                    peer_inflight = true;
                    if f.inferring {
                        peer_pred_rate += predicted_rate(f);
                    }
                }
            }
        }

        let mut local_checkout_rate = 0.0;
        let mut peer_checkout_rate = 0.0;
        let mut totals: [DebitTotals; 3] = Default::default();
        let starts = [3600.0, 21600.0, 86400.0].map(|age| ((now_u - age) * 10.0).ceil() as i64);
        let end = ((now_u + 2.0) * 10.0).floor() as i64;
        let tail = ((now_u - 7.0) * 10.0).ceil() as i64;
        let minutes = starts[2].div_euclid(MINUTE_DS)..=end.div_euclid(MINUTE_DS);
        for (&minute, bucket) in self.rolling[pool as usize].range(minutes) {
            let first = minute.saturating_mul(MINUTE_DS);
            let last = first.saturating_add(MINUTE_DS - 1);
            for (total, start) in totals.iter_mut().zip(starts) {
                if last < start {
                    continue;
                }
                if first >= start && last <= end {
                    total.combine(&bucket.total);
                } else {
                    for (_, part) in bucket.times.range(start..=end) {
                        total.combine(part);
                    }
                }
            }
            if last >= tail {
                for (&ts, part) in bucket.times.range(tail..=end) {
                    let age = now_u - ts as f64 / 10.0;
                    if age >= 0.0 {
                        let factor = (-age / 3.0).exp() * 1200.0 / UBP_PER_PCT as f64;
                        local_checkout_rate += part.local as f64 * factor;
                        peer_checkout_rate += part.peer as f64 * factor;
                    }
                }
            }
        }
        // Cloud bursts (unlinked remote/web burn)
        let mut cloud_rate = 0.0f64;
        for cb in self.cloud_bursts[pool as usize].iter().rev() {
            let age = now_u - cb.t;
            if age >= 0.0 && age <= 120.0 {
                cloud_rate +=
                    (cb.delta_pct / cb.duration_sec.max(15.0)) * 3600.0 * (-age / 45.0).exp();
            }
        }

        let rate_live = if local_inflight {
            local_pred_rate.max(local_checkout_rate)
        } else if local_checkout_rate >= 0.01 {
            local_checkout_rate
        } else {
            0.0
        };
        let rate_peer = if peer_inflight {
            peer_pred_rate.max(peer_checkout_rate)
        } else if peer_checkout_rate >= 0.01 {
            peer_checkout_rate
        } else {
            0.0
        };

        let rate = |i: usize, h| {
            self.official_window_burn_rate(pool, h, now_u, true)
                .map(|(_, hourly)| hourly)
                .unwrap_or_else(|| totals[i].rate(h))
        };
        let r1 = if pool == PoolCode::Codex {
            // A single integer boundary can hide fractional token usage. Require a
            // confirmed step with negligible tokens or a full step of excess burn.
            let r1_tok = totals[0].rate(1.0);
            self.official_window_burn_rate(pool, 1.0, now_u, false)
                .filter(|&(drop_pct, hourly)| {
                    (r1_tok < 0.05 && drop_pct >= 0.99) || hourly - r1_tok >= 1.0
                })
                .map(|(_, hourly)| hourly)
                .unwrap_or(r1_tok)
        } else {
            rate(0, 1.0)
        };
        (
            rate_live,
            rate_peer,
            cloud_rate,
            r1,
            rate(1, 6.0),
            rate(2, 24.0),
            totals[0].calls,
            totals[1].calls,
            totals[2].calls,
            local_inflight,
            peer_inflight,
        )
    }

    /// Live JSON snapshot consumed by the desktop taskbar & dashboard UI over IPC
    pub fn build_live_json(&self, now_u: f64) -> Value {
        let mut all_flights = Vec::new();
        for f in &self.local_flights {
            let age = (now_u - f.started_at).max(0.0);
            all_flights.push(json!({
                "flight_id": f.flight_id,
                "channel": f.channel,
                "model": f.model,
                "age_sec": age,
                "elapsed_sec": age,
                "peer_id": "",
            }));
        }
        for flist in self.remote_flights.values() {
            for f in flist {
                if (now_u - f.last_seen) <= 90.0 {
                    let age = (now_u - f.started_at).max(0.0);
                    all_flights.push(json!({
                        "flight_id": f.flight_id,
                        "channel": f.channel,
                        "model": f.model,
                        "age_sec": age,
                        "elapsed_sec": age,
                        "peer_id": f.origin_node,
                    }));
                }
            }
        }

        let build_pool_obj = |pool: PoolCode| -> Value {
            let g = &self.pools[pool as usize];
            let (r_live, r_peer, r_cloud, r1, r6, r24, c1, c6, c24, loc_inf, peer_inf) =
                self.compute_pool_rates(pool, now_u);
            let h_reset = if g.reset_ts_sec > 0 {
                let diff = (g.reset_ts_sec as f64 - now_u) / 3600.0;
                if diff > 0.0 {
                    Some(diff)
                } else {
                    None
                }
            } else {
                None
            };
            let rem = g.rem_pct;
            let uncertainty = g.last_anchor_rem_pct.and_then(|_| {
                let relative = self.fitter.anchor_validation[pool as usize].relative_error()?;
                let pending = (self.pending_balance[pool as usize].effective_pending() as f64
                    / UBP_PER_PCT as f64)
                    .abs();
                Some((pending * relative.clamp(0.05, 1.0) * 1000.0).round() / 1000.0)
            });
            // Prefer the six-hour pace so short spikes don't dominate weekly ETA.
            let sustained_r = if r6 >= 0.05 { r6 } else { r1 };
            let eta = match rem {
                Some(v) if sustained_r >= 0.05 => Some(v / sustained_r),
                _ => None,
            };
            let pace = match (rem, h_reset) {
                (Some(v), Some(hr)) if hr > 0.25 && v > 0.1 => Some(sustained_r / (v / hr)),
                _ => None,
            };
            json!({
                "rem_pct": rem,
                "last_anchor_ts": g.last_anchor_ts,
                "last_anchor_rem_pct": g.last_anchor_rem_pct,
                "est_uncertainty_pct": uncertainty,
                "server_rem_int": g.server_rem_int,
                "window_5h_pct": g.window_5h_pct,
                "in_flight": loc_inf,
                "peer_in_flight": peer_inf,
                "rate_live": (r_live * 100.0).round() / 100.0,
                "rate_peer": (r_peer * 100.0).round() / 100.0,
                "rate_cloud": (r_cloud * 100.0).round() / 100.0,
                "rate_remote": ((r_peer + r_cloud) * 100.0).round() / 100.0,
                "rate_1h": r1,
                "rate_6h": r6,
                "rate_24h": r24,
                "calls_1h": c1,
                "calls_6h": c6,
                "calls_24h":c24,
                "credits": g.credits,
                "pace_ratio": pace,
                "eta_exhaust_hours": eta,
                "hours_until_reset": h_reset,
                "reset_time": g.reset_time,
                "bp_to_next_step": rem.map(|v| (v - v.floor()) * 100.0),
            })
        };

        let peers_json: Vec<Value> = self
            .link_stats
            .values()
            .map(|ls| {
                let age = if ls.last_seen_unix > 0.0 {
                    (now_u - ls.last_seen_unix).max(0.0)
                } else {
                    9999.0
                };
                json!({
                    "peer_id": ls.peer_name,
                    "addr": ls.endpoint,
                    "online": ls.online && age < 150.0,
                    "age_sec": (age * 10.0).round() / 10.0,
                    "mode": ls.profile,
                    "rx_packets": ls.rx_packets,
                    "rx_bytes": ls.rx_wire_bytes,
                    "active_flights": ls.active_flights,
                    "models": ls.models.split(',').map(str::trim).filter(|s| !s.trim().is_empty()).collect::<Vec<_>>(),
                })
            })
            .collect();

        json!({
            "t": now_u,
            "updated_at": chrono::Utc::now().to_rfc3339(),
            "engine": "quota-node-rust",
            "node_id": self.config.node_id,
            "peer_sync_mode": self.config.peer_sync_mode,
            "codex": build_pool_obj(PoolCode::Codex),
            "gemini": build_pool_obj(PoolCode::Gemini),
            "claude_agy": build_pool_obj(PoolCode::Claude),
            "active_flights": all_flights,
            "peers": peers_json,
        })
    }

    pub fn compacted_anchors(&self) -> Vec<AnchorRecord> {
        let anchors = &self.persisted_anchors;
        let latest = anchors.iter().map(|a| a.ts_sec).fold(0.0, f64::max);
        let cutoff = latest - 14.0 * 86400.0;
        // A same-tick winner and its sender's maximum sequence can be distinct.
        let mut floors = HashMap::new();
        let mut readings = HashMap::new();
        let mut hours = HashMap::new();
        let mut keep = HashSet::new();
        let mut order = Vec::with_capacity(anchors.len());
        for (i, a) in anchors.iter().enumerate() {
            let source = (a.origin_node.as_str(), a.pool);
            if let Some(version) = a.source_version {
                let floor = floors.entry(source).or_insert((version, i));
                *floor = (*floor).max((version, i));
            }
            if a.floor_only {
                // These are version evidence, never a baseline for a real reading.
                keep.insert(i);
                continue;
            }
            let rank = (a.rank(), i);
            let winner = readings.entry(source).or_insert(rank);
            *winner = (*winner).max(rank);
            if a.ts_sec < cutoff {
                let hour = (a.ts_sec / 3600.0).floor() as i64;
                let sample = hours.entry((a.pool, hour)).or_insert(rank);
                *sample = (*sample).max(rank);
            }
            if self.anchor_boundaries.contains(&a.event_ordinal) {
                keep.insert(i);
            }
            order.push(i);
        }
        let is_boundary = |p: &AnchorRecord, a: &AnchorRecord| {
            let tick = deciseconds(a.ts_sec);
            let prev_tick = deciseconds(p.ts_sec);
            let deadline = p.reset_ts_sec.saturating_mul(10);
            tick <= prev_tick
                // Keep both sides of AGY hour boundaries. Thinning within
                // an hour cannot create a gap above the 4500s cycle limit.
                || (a.pool != PoolCode::Codex
                    && (a.ts_sec / 3600.0).floor() != (p.ts_sec / 3600.0).floor())
                || a.rem_pct != p.rem_pct
                || a.server_rem_int != p.server_rem_int
                || a.reset_ts_sec != p.reset_ts_sec
                // Identical polls can straddle the deadline or lose a stale reset.
                || live_cycle_reset(a.reset_ts_sec, tick) != live_cycle_reset(p.reset_ts_sec, prev_tick)
                || (p.reset_ts_sec > 0 && prev_tick < deadline && tick >= deadline)
                || a.reset_time != p.reset_time
                || a.window_5h_pct != p.window_5h_pct
                || a.credits != p.credits
        };
        let mut keep_boundaries = |order: &[usize]| {
            let mut previous: [Option<usize>; 3] = [None; 3];
            for &i in order {
                let a = &anchors[i];
                if let Some(j) = previous[a.pool as usize].replace(i) {
                    if is_boundary(&anchors[j], a) {
                        keep.extend([j, i]);
                    }
                } else {
                    keep.insert(i);
                }
            }
            keep.extend(previous.into_iter().flatten());
        };
        // Replay needs arrival order to recognize late drops and time order to recover resets.
        keep_boundaries(&order);
        order.sort_unstable_by_key(|&i| (deciseconds(anchors[i].ts_sec), anchors[i].event_ordinal));
        keep_boundaries(&order);
        keep.extend(floors.values().map(|v| v.1));
        keep.extend(readings.values().chain(hours.values()).map(|v| v.1));
        anchors
            .iter()
            .enumerate()
            .filter(|(i, a)| a.ts_sec >= cutoff || keep.contains(i))
            .map(|(_, a)| a.clone())
            .collect()
    }

    pub fn history_snapshot(&self, hours: f64, now_u: f64) -> HistorySnapshot {
        let cutoff = if hours > 0.0 {
            now_u - hours * 3600.0
        } else {
            0.0
        };
        // Compare the actual serialized instants too. Multiplication by ten
        // can round a value just outside the range onto an integer tick.
        let first = deciseconds(cutoff);
        let end = deciseconds(now_u);
        let first = first.saturating_add(i64::from(first as f64 / 10. < cutoff));
        let end = end.saturating_sub(i64::from(end as f64 / 10. > now_u));
        let visible = first..=end;
        // Keep two hours of cycle context for AGY holds and glitches, plus
        // one older baseline per pool. Only visible ticks reach the chart.
        let context_start = first.saturating_sub(72_000);
        let mut first_pool_tick = [i64::MAX; 3];
        let mut baseline: [Option<&AnchorRecord>; 3] = [None; 3];
        let mut persisted_anchors = Vec::new();
        for a in self.persisted_anchors.iter().filter(|a| !a.floor_only) {
            let tick = deciseconds(a.ts_sec);
            if (context_start..=end).contains(&tick) {
                let start = &mut first_pool_tick[a.pool as usize];
                *start = (*start).min(tick);
                persisted_anchors.push(a.clone());
            } else if (context_start.saturating_sub(864_000)..context_start).contains(&tick) {
                let prev = &mut baseline[a.pool as usize];
                if prev.is_none_or(|p| a.rank() > p.rank()) {
                    *prev = Some(a);
                }
            }
        }
        for a in baseline.into_iter().flatten() {
            first_pool_tick[a.pool as usize] = deciseconds(a.ts_sec);
            persisted_anchors.push(a.clone());
        }
        // Keep the opening of the active Codex plateau even when the baseline
        // itself is a repeated poll or a stale higher reading.
        let mut initial_cycles = [None; 3];
        let mut initial_codex_floor = None;
        let prefix = self.persisted_anchors.iter().filter(|a| {
            let start = first_pool_tick[a.pool as usize];
            let tick = deciseconds(a.ts_sec);
            if a.pool == PoolCode::Codex {
                tick < start.min(context_start)
            } else {
                start != i64::MAX && tick < start
            }
        });
        for ((tick, idx), a) in history_winners(prefix) {
            if a.pool == PoolCode::Codex {
                initial_codex_floor = Some(CodexFloor::advance(initial_codex_floor, tick, a));
            }
            initial_cycles[idx] = Some(HistoryCycle::start(
                initial_cycles[idx],
                a.pool == PoolCode::Codex,
                history_sample(tick, a),
            ));
        }
        let mut first_tick = first_pool_tick.into_iter().fold(first, i64::min);
        // A baseline step closes the older plateau. Avoid reading an extra
        // day's archive for a plateau that cannot reach the viewport.
        let context_floor = baseline[PoolCode::Codex as usize]
            .map(|a| CodexFloor::advance(initial_codex_floor, deciseconds(a.ts_sec), a))
            .or(initial_codex_floor);
        if let Some(floor) = context_floor {
            first_tick = first_tick.min(floor.start_ds.max(context_start.saturating_sub(864_000)));
        }
        let ticks = first_tick..=*visible.end();
        let (uncompacted_debits, wal_truncated) =
            snapshot_wal_debits(&self.uncompacted_debits, &ticks);
        HistorySnapshot {
            hours,
            now_u,
            node_id: self.config.node_id.clone(),
            archive_dir: self.store.archive_dir.clone(),
            blocks: self
                .store
                .metrics
                .archive_blocks
                .iter()
                .filter(|b| b.max_ts_ds >= *ticks.start() && b.min_ts_ds <= *ticks.end())
                .cloned()
                .collect(),
            interner: self.interner.clone(),
            kappa_ubp_per_ktok: self
                .fitter
                .profiles
                .iter()
                .map(|(model, p)| (model.clone(), p.kappa_ubp_per_ktok))
                .collect(),
            debits: self
                .debits
                .iter()
                .filter(|d| ticks.contains(&deciseconds(d.t)))
                .cloned()
                .collect(),
            uncompacted_debits,
            wal_truncated,
            series: self
                .series
                .iter()
                .filter(|p| {
                    p["t"]
                        .as_f64()
                        .is_some_and(|t| visible.contains(&deciseconds(t)))
                })
                .cloned()
                .collect(),
            persisted_anchors,
            initial_cycles,
            initial_codex_floor,
            ticks: visible,
            attribution_ticks: ticks,
        }
    }
}

const HISTORY_EVENT_LIMIT: usize = 120_000;

// An all-time query can also hit a large uncompacted WAL. Select in linear
// batches of references so only the newest matching records need to be cloned.
// This does not require ordered arrival. Sorting and merging run in the worker.
fn snapshot_wal_debits(
    wal: &[ColumnarDebitRecord],
    ticks: &std::ops::RangeInclusive<i64>,
) -> (Vec<ColumnarDebitRecord>, bool) {
    let mut candidates = Vec::with_capacity(wal.len().min(HISTORY_EVENT_LIMIT * 2));
    let mut truncated = false;
    let mut retain_newest = |rows: &mut Vec<&ColumnarDebitRecord>| {
        if rows.len() > HISTORY_EVENT_LIMIT {
            truncated = true;
            rows.select_nth_unstable_by_key(HISTORY_EVENT_LIMIT, |d| {
                Reverse((d.ts_ds, d.event_ordinal))
            });
            rows.truncate(HISTORY_EVENT_LIMIT);
        }
    };
    for d in wal.iter().filter(|d| ticks.contains(&d.ts_ds)) {
        candidates.push(d);
        if candidates.len() == HISTORY_EVENT_LIMIT * 2 {
            retain_newest(&mut candidates);
        }
    }
    retain_newest(&mut candidates);
    (candidates.into_iter().cloned().collect(), truncated)
}

pub struct HistorySnapshot {
    attribution_ticks: std::ops::RangeInclusive<i64>,
    hours: f64,
    now_u: f64,
    node_id: String,
    archive_dir: std::path::PathBuf,
    blocks: Vec<ArchiveBlockInfo>,
    interner: StringInterner,
    kappa_ubp_per_ktok: HashMap<String, i64>,
    debits: Vec<DebitRow>,
    uncompacted_debits: Vec<ColumnarDebitRecord>,
    wal_truncated: bool,
    series: Vec<Value>,
    persisted_anchors: Vec<AnchorRecord>,
    initial_cycles: [Option<HistoryCycle>; 3],
    initial_codex_floor: Option<CodexFloor>,
    ticks: std::ops::RangeInclusive<i64>,
}

struct DropInterval {
    prev: i64,
    cur: i64,
    drop_bp: f64,
    local_bp: f64,
    surplus: f64,
    deficit: f64,
}

const SETTLEMENT_DS: i64 = 1800;
const FLUSH_DS: i64 = 4200;

fn reconcile_agy(intervals: &mut [DropInterval], credits: &[(i64, f64)]) {
    // Settle earlier spare credit first. Both pointers only move forward.
    let mut first = 0;
    for i in 0..intervals.len() {
        let (earlier, rest) = intervals.split_at_mut(i);
        let current = &mut rest[0];
        while current.deficit > 0.0 && first < i {
            let source = &mut earlier[first];
            if source.cur.saturating_add(SETTLEMENT_DS) < current.cur || source.surplus <= 0.0 {
                first += 1;
                continue;
            }
            let take = current.deficit.min(source.surplus);
            source.surplus -= take;
            current.deficit -= take;
        }
    }

    // Spend the earliest eligible debits first. The remaining surplus caps
    // transfers, implicitly reserving later debits for this interval's own
    // drop and settlements above. Each debit is visited only once.
    let mut target = 0;
    for i in 0..intervals.len() {
        let (earlier, rest) = intervals.split_at_mut(i);
        let source = &mut rest[0];
        if source.surplus <= 0.0 {
            continue;
        }
        let start = credits.partition_point(|&(t, _)| t < source.prev);
        for &(ts, bp) in credits[start..]
            .iter()
            .take_while(|&&(t, _)| t < source.cur)
        {
            if source.surplus <= 0.0 || target == i {
                break;
            }
            let mut available = bp.min(source.surplus);
            while available > 0.0 && target < i {
                let dest = &mut earlier[target];
                if dest.cur.saturating_add(FLUSH_DS) < ts || dest.deficit <= 0.0 {
                    target += 1;
                    continue;
                }
                let take = available.min(dest.deficit);
                available -= take;
                source.surplus -= take;
                dest.deficit -= take;
            }
        }
    }
}

fn history_winners<'a>(
    anchors: impl Iterator<Item = &'a AnchorRecord>,
) -> BTreeMap<(i64, usize), &'a AnchorRecord> {
    let mut winners = BTreeMap::new();
    for a in anchors.filter(|a| !a.floor_only) {
        let key = (deciseconds(a.ts_sec), a.pool as usize);
        let winner = winners.entry(key).or_insert(a);
        if a.rank() > winner.rank() {
            *winner = a;
        }
    }
    winners
}

type HistorySample = (i64, f64, i64);

fn history_sample(tick: i64, a: &AnchorRecord) -> HistorySample {
    let value = if a.pool == PoolCode::Codex {
        a.server_rem_int.unwrap_or(a.rem_pct)
    } else {
        a.rem_pct
    };
    (tick, value, a.reset_ts_sec)
}

#[derive(Clone, Copy)]
struct HistoryCycle {
    base: i64,
    deadline: i64,
    tick: i64,
    rem: f64,
}

impl HistoryCycle {
    fn start(previous: Option<Self>, codex: bool, sample: HistorySample) -> Self {
        if let Some(mut cycle) = previous {
            if cycle.extend(codex, sample) {
                return cycle;
            }
        }
        let (tick, rem, reset) = sample;
        let base = live_cycle_reset(reset, tick);
        Self {
            base,
            deadline: base,
            tick,
            rem,
        }
    }

    fn extend(&mut self, codex: bool, (tick, rem, reset): HistorySample) -> bool {
        let reset = live_cycle_reset(reset, tick);
        let advanced = is_reset_advance(self.base, reset);
        if advanced
            // A rise with the first known reset also signals a new cycle.
            || (self.deadline == 0 && reset > 0 && rem > self.rem + 0.01)
            || is_quota_reset(self.rem, rem)
            || (codex && rem >= 99.5 && rem > self.rem + 1.5)
            || (!codex && tick.saturating_sub(self.tick) > 45_000)
        {
            // A cycle-ending poll can tighten the old deadline, never extend it.
            if reset > 0 && !advanced && (self.deadline == 0 || reset < self.deadline) {
                self.deadline = reset;
            }
            return false;
        }
        // Correct a known deadline before testing this tick. The first
        // reported deadline can cap credit but cannot split its own poll.
        let had_deadline = self.deadline > 0;
        if reset > 0 {
            if !had_deadline {
                self.base = reset;
            }
            self.deadline = reset;
        }
        if had_deadline && tick >= self.deadline.saturating_mul(10) {
            return false;
        }
        self.tick = tick;
        self.rem = rem;
        true
    }
}

// A held reservation is not a confirmation. Debit attribution spans the
// entire half-open interval between changes in the unheld level.
fn unlinked_events(
    pool: PoolCode,
    samples: &[HistorySample],
    mut initial_cycle: Option<HistoryCycle>,
    initial_codex_floor: Option<CodexFloor>,
    rows: &BTreeMap<(i64, u64), DebitRow>,
    kappa_ubp_per_ktok: &HashMap<String, i64>,
    truncated: bool,
    ticks: &std::ops::RangeInclusive<i64>,
    events: &mut Vec<Value>,
) {
    const EPS: f64 = 1e-6;
    let codex = pool == PoolCode::Codex;
    let mut remaining = samples;
    while let Some(&first) = remaining.first() {
        // A new opening poll cannot revive a cycle that expired before the window.
        let previous = initial_cycle
            .take()
            .filter(|c| c.deadline == 0 || first.0 < c.deadline.saturating_mul(10));
        let continued = previous.and_then(|mut cycle| cycle.extend(codex, first).then_some(cycle));
        let mut state = continued.unwrap_or_else(|| HistoryCycle::start(None, codex, first));
        let mut len = 1;
        for &sample in &remaining[1..] {
            if !state.extend(codex, sample) {
                break;
            }
            len += 1;
        }
        let cycle_deadline = state.deadline;
        let (cycle, rest) = remaining.split_at(len);
        remaining = rest;
        let mut knots = Vec::with_capacity(cycle.len());
        if codex {
            // Concurrent rollouts can report an older integer after a drop.
            let mut floor = continued
                .and(initial_codex_floor)
                .map_or(f64::INFINITY, |f| f.rem_pct.round());
            for &(ts, raw, _) in cycle {
                floor = floor.min(raw);
                knots.push((ts, floor));
            }
        } else {
            let mut suffix = f64::NEG_INFINITY;
            for (i, &(ts, raw, _)) in cycle.iter().enumerate().rev() {
                let clean = if i == 0 || i + 1 == cycle.len() {
                    raw
                } else {
                    raw.min(cycle[i - 1].1.max(cycle[i + 1].1))
                };
                suffix = suffix.max(clean);
                if clean >= suffix - EPS {
                    knots.push((ts, suffix));
                }
            }
            knots.reverse();
        }
        // Keep the first poll of each plateau.
        knots.dedup_by(|a, b| (a.1 - b.1).abs() <= EPS);
        if knots.len() < 2 {
            continue;
        }
        if !codex && !truncated {
            let &(last, level) = knots.last().unwrap();
            // The next poll can lag the reset. Exclude the reset tick itself
            // even if the next cycle has not been observed yet.
            let mut end = last
                .saturating_add(FLUSH_DS + 1)
                .min(remaining.first().map_or(i64::MAX, |next| next.0));
            if cycle_deadline > 0 {
                end = end.min(cycle_deadline.saturating_mul(10));
            }
            if end > last {
                knots.push((end, level));
            }
        }

        let mut credits = Vec::new();
        let mut intervals = Vec::with_capacity(knots.len() - 1);
        for pair in knots.windows(2) {
            let (prev, before) = pair[0];
            let (cur, after) = pair[1];
            // Missing history can neither lend nor borrow. Keep complete
            // context intervals even when their endpoints precede the chart.
            if truncated && rows.first_key_value().is_none_or(|((t, _), _)| prev <= *t) {
                continue;
            }
            let drop_bp = (before - after) * 100.0;
            let mut local_bp = 0.0;
            for (&(ts, _), d) in rows
                .range((prev, 0)..(cur, 0))
                .filter(|(_, d)| d.pool == pool)
            {
                // Use the current fit only for attribution, preserving the displayed debit.
                let kappa = kappa_ubp_per_ktok.get(&d.model).copied().unwrap_or(0);
                let fitted_bp =
                    (d.equiv_out_tokens as f64 / 1000.0) * (kappa as f64 / UBP_PER_BP as f64);
                let bp = d.delta_bp.max(fitted_bp);
                local_bp += bp;
                if !codex {
                    credits.push((ts, bp));
                }
            }
            intervals.push(DropInterval {
                prev,
                cur,
                drop_bp,
                local_bp,
                surplus: (local_bp - drop_bp).max(0.0),
                deficit: (drop_bp - local_bp).max(0.0),
            });
        }
        if !codex {
            reconcile_agy(&mut intervals, &credits);
        }
        for DropInterval {
            prev,
            cur,
            drop_bp,
            local_bp,
            deficit,
            ..
        } in intervals
        {
            let emit = if codex {
                (deficit >= 50.0 && local_bp < drop_bp * 0.55)
                    || (drop_bp >= 150.0 && deficit >= 80.0)
            } else {
                deficit + 1e-9 >= 15.0 && deficit > drop_bp * 0.35 + 1e-9
            };
            if emit && ticks.contains(&cur) {
                events.push(json!({
                    "t": cur as f64 / 10.0, "pool": pool.as_str(), "model": "__unlinked__",
                    "bp": (deficit * 100.0).round() / 100.0,
                    "dur": ((cur - prev) as f64 / 10.0).clamp(60.0, 3600.0), "unlinked": true,
                }));
            }
        }
    }
}

fn history_point(tick: i64, kind: &str) -> Value {
    json!({
        "t": tick as f64 / 10.0, "kind": kind,
        "codex_smooth_pct": null, "codex_server_pct": null,
        "gemini_weekly_pct": null, "gemini_5h_pct": null, "claude_weekly_pct": null,
    })
}

fn rebuild_codex_series(
    series: &mut BTreeMap<i64, Value>,
    floors: &[CodexFloor],
    rows: &BTreeMap<(i64, u64), DebitRow>,
    visible: &std::ops::RangeInclusive<i64>,
) {
    // Always replace arrival-order balances, including those on AGY samples.
    series.retain(|_, point| {
        point["codex_smooth_pct"] = Value::Null;
        point["codex_server_pct"] = Value::Null;
        if point["kind"] == "server_step" {
            if point["gemini_weekly_pct"].is_null()
                && point["gemini_5h_pct"].is_null()
                && point["claude_weekly_pct"].is_null()
            {
                return false;
            }
            point["kind"] = json!("agy_poll");
        }
        true
    });
    for (i, &floor) in floors.iter().enumerate() {
        let start = floor.start_ds;
        let end = floors
            .get(i + 1)
            .map_or(*visible.end(), |next| next.start_ds - 1);
        let left = start.max(*visible.start());
        if left > end {
            continue;
        }
        // Group simultaneous debits before sampling. A stale higher poll
        // extends the visible plateau without confirming any new debits.
        let mut samples = BTreeMap::<i64, i128>::new();
        for (&(tick, _), row) in rows.range((start, 0)..=(end, u64::MAX)) {
            if row.pool == PoolCode::Codex {
                *samples.entry(tick).or_default() +=
                    (row.delta_bp * UBP_PER_BP as f64).round() as i128;
            }
        }
        let first_debit = samples.range(left..).next().map(|(&t, _)| t);
        let last_debit = samples.last_key_value().map(|(&t, _)| t);
        if floor.latest_ds >= left || samples.range(..left).next().is_some() {
            samples.entry(left).or_default();
        }
        for (&tick, _) in series.range(left..=end) {
            samples.entry(tick).or_default();
        }
        let (mut confirmed, mut unconfirmed) = (0, 0);
        let mut last_emitted = None;
        for (tick, amount) in samples {
            if tick < floor.confirmed_ds {
                confirmed += amount;
            } else {
                unconfirmed += amount;
            }
            if tick < left {
                continue;
            }
            let pending = floor.effective_pending(confirmed, unconfirmed);
            let smooth = remaining_pct(floor.rem_pct, pending);
            if Some(tick) != first_debit
                && Some(tick) != last_debit
                && !series.contains_key(&tick)
                // Keep the first sample after a gap that breaks the chart line.
                && last_emitted.is_some_and(|(t, v): (i64, f64)| {
                    tick.saturating_sub(t) <= 45_000 && (v - smooth).abs() < 0.01 - 1e-9
                })
            {
                continue;
            }
            let point = series
                .entry(tick)
                .or_insert_with(|| history_point(tick, "codex_debit"));
            if tick == start {
                point["kind"] = json!("server_step");
            }
            point["codex_server_pct"] = json!(floor.rem_pct.round());
            point["codex_smooth_pct"] =
                json!((smooth * UBP_PER_PCT as f64).round() / UBP_PER_PCT as f64);
            last_emitted = Some((tick, smooth));
        }
    }
}

impl HistorySnapshot {
    pub fn build_history_json(self) -> Result<Value, String> {
        let mut series = BTreeMap::new();
        for mut point in self.series {
            if let Some(tick) = point["t"]
                .as_f64()
                .map(deciseconds)
                .filter(|t| self.ticks.contains(t))
            {
                point["t"] = json!(tick as f64 / 10.);
                series.insert(tick, point);
            }
        }
        // Restore official points evicted by debit traffic. Combine simultaneous
        // pools into one chart sample, keeping the winning reading for each.
        let mut official: [Vec<HistorySample>; 3] = Default::default();
        let mut floors: Vec<_> = self.initial_codex_floor.into_iter().collect();
        for ((ts, idx), a) in history_winners(self.persisted_anchors.iter()) {
            official[idx].push(history_sample(ts, a));
            if a.pool == PoolCode::Codex {
                // Attribution uses official integers. The gauge and trajectory
                // both start from the raw winning balance before rounding.
                let floor = CodexFloor::advance(floors.last().copied(), ts, a);
                if let Some(last) = floors
                    .last_mut()
                    .filter(|prev| prev.start_ds == floor.start_ds)
                {
                    *last = floor;
                } else {
                    floors.push(floor);
                }
                continue;
            }
            if !self.ticks.contains(&ts) {
                continue;
            }
            let point = series
                .entry(ts)
                .or_insert_with(|| history_point(ts, "agy_poll"));
            let rem = json!((a.rem_pct * 10000.0).round() / 10000.0);
            if a.pool == PoolCode::Gemini {
                point["gemini_weekly_pct"] = rem;
                point["gemini_5h_pct"] = json!(a.window_5h_pct);
            } else {
                point["claude_weekly_pct"] = rem;
            }
        }

        drop(self.persisted_anchors);

        // WAL/archive overlap is identical by ordinal (checked during replay).
        // Keep only the newest keys while streaming blocks in arbitrary order.
        let mut truncated = self.wal_truncated;
        let mut rows = BTreeMap::new();
        for row in self.debits {
            rows.insert((deciseconds(row.t), row.event_ordinal), row);
        }
        let mut merge = |d: &ColumnarDebitRecord| -> Result<(), String> {
            let origin = self
                .interner
                .node_name(d.origin_id)
                .ok_or_else(|| format!("unresolved history node ID {}", d.origin_id))?;
            let model = self
                .interner
                .model_name(d.model_id)
                .ok_or_else(|| format!("unresolved history model ID {}", d.model_id))?;
            let key = (d.ts_ds, d.event_ordinal);
            if rows.len() == HISTORY_EVENT_LIMIT
                && rows.first_key_value().is_some_and(|(k, _)| key < *k)
            {
                truncated = true;
                return Ok(());
            }
            rows.entry(key)
                .or_insert_with(|| DebitRow::from_record(d, origin, model, origin == self.node_id));
            if rows.len() > HISTORY_EVENT_LIMIT {
                truncated = true;
                rows.pop_first();
            }
            Ok(())
        };
        for d in self.uncompacted_debits {
            merge(&d)?;
        }
        AppendOnlyStore::read_archived_debits_in_range(
            &self.archive_dir,
            &self.blocks,
            self.attribution_ticks,
            merge,
        )?;
        rebuild_codex_series(&mut series, &floors, &rows, &self.ticks);
        let mut bucket_events = Vec::new();
        for pool in [PoolCode::Codex, PoolCode::Gemini, PoolCode::Claude] {
            unlinked_events(
                pool,
                &official[pool as usize],
                self.initial_cycles[pool as usize],
                self.initial_codex_floor,
                &rows,
                &self.kappa_ubp_per_ktok,
                truncated,
                &self.ticks,
                &mut bucket_events,
            );
        }
        let has_unlinked = !bucket_events.is_empty();
        let rows = rows.split_off(&(*self.ticks.start(), 0));
        let recent_debits: Vec<Value> = rows
            .values()
            .rev()
            .take(80)
            .map(|d| {
                json!({
                    "ts": d.ts,
                    "t": d.t,
                    "origin_node": d.origin_node,
                    "channel": d.channel,
                    "model": d.model,
                    "delta_bp": (d.delta_bp * 1000.0).round() / 1000.0,
                    "equiv_out_tokens": d.equiv_out_tokens,
                    "elapsed_sec": (d.elapsed_sec * 10.0).round() / 10.0,
                })
            })
            .collect();
        bucket_events.extend(rows.into_values().map(|d| {
            json!({
                "t": d.t,
                "pool": d.pool.as_str(),
                "model": d.model,
                "bp": (d.delta_bp * 100.0).round() / 100.0,
                "dur": (d.elapsed_sec * 10.0).round() / 10.0,
            })
        }));
        if has_unlinked {
            bucket_events.sort_by(|a, b| a["t"].as_f64().partial_cmp(&b["t"].as_f64()).unwrap());
        }
        let mut history = json!({
            "t": self.now_u, "hours": self.hours,
            "truncated": truncated, "event_limit": HISTORY_EVENT_LIMIT,
        });
        history["series"] = Value::Array(series.into_values().collect());
        history["recent_debits"] = Value::Array(recent_debits);
        history["bucket_events"] = Value::Array(bucket_events);
        Ok(history)
    }
}

impl NodeState {
    /// Rich telemetry payload for the Geometric Geek Multi-Tab Dashboard UI!
    pub fn build_node_telemetry_json(&self, now_u: f64) -> Value {
        let uptime_sec = (now_u - self.boot_unix).max(1.0);
        let wal_kb_per_hr =
            (self.store.metrics.wal_bytes_written_session as f64 / 1024.0) * (3600.0 / uptime_sec);
        let total_plain = u128::from(self.codec_stats.plain_bytes_tx)
            + u128::from(self.codec_stats.plain_bytes_rx);
        let total_wire =
            u128::from(self.codec_stats.wire_bytes_tx) + u128::from(self.codec_stats.wire_bytes_rx);
        let total_hdr = u128::from(self.codec_stats.header_est_bytes_tx)
            + u128::from(self.codec_stats.header_est_bytes_rx);
        let total_json = u128::from(self.codec_stats.json_equiv_bytes_tx)
            + u128::from(self.codec_stats.json_equiv_bytes_rx);
        let total_frames =
            u128::from(self.codec_stats.frames_tx) + u128::from(self.codec_stats.frames_rx);
        // Honest nullable measurements when zero samples exist (P1-26: never emit fabricated 11.8x defaults!)
        let payload_ratio: Option<f64> = if total_plain > 0 {
            Some(((total_json as f64 / total_plain as f64) * 100.0).round() / 100.0)
        } else {
            None
        };
        let wire_ratio: Option<f64> = if total_wire > 0 {
            Some(((total_json as f64 / total_wire as f64) * 100.0).round() / 100.0)
        } else {
            None
        };
        let total_ratio: Option<f64> = if total_wire + total_hdr > 0 {
            Some(((total_json as f64 / (total_wire + total_hdr) as f64) * 100.0).round() / 100.0)
        } else {
            None
        };
        let avg_plain_bytes: Option<f64> = if total_frames > 0 && total_plain > 0 {
            Some(((total_plain as f64 / total_frames as f64) * 10.0).round() / 10.0)
        } else {
            None
        };
        let avg_frame_bytes: Option<f64> = if total_frames > 0 {
            Some(((total_wire as f64 / total_frames as f64) * 10.0).round() / 10.0)
        } else {
            None
        };
        let archive_ratio: Option<f64> = if self.store.metrics.archive_total_compressed_bytes > 0 {
            Some(
                ((self.store.metrics.archive_total_raw_est_bytes as f64
                    / self.store.metrics.archive_total_compressed_bytes as f64)
                    * 100.0)
                    .round()
                    / 100.0,
            )
        } else {
            None
        };

        let mean_pct =
            |sum: f64, count: u64| (count > 0).then(|| sum / count as f64 / UBP_PER_PCT as f64);
        let relative_pct =
            |error: u64, server: u64| (server > 0).then(|| 100.0 * error as f64 / server as f64);
        let mut validation = serde_json::Map::new();
        for pool in [PoolCode::Codex, PoolCode::Gemini, PoolCode::Claude] {
            let v = &self.fitter.anchor_validation[pool as usize];
            validation.insert(
                pool.as_str().to_owned(),
                json!({
                    "windows": v.windows,
                    "total_drop_windows": v.total_drop_windows,
                    "rejected_windows": v.rejected_windows,
                    "explained_coverage_pct": relative_pct(v.explained_server_drop_ubp, v.total_server_drop_ubp)
                        .map(|pct| (pct * 10.0).round() / 10.0),
                    "mae_pct": mean_pct(v.abs_err_sum_ubp as f64, v.windows),
                    "bias_pct": mean_pct(v.signed_err_sum_ubp as f64, v.windows),
                    "rel_err_pct": relative_pct(v.abs_err_sum_ubp, v.server_drop_sum_ubp),
                }),
            );
        }

        let mut models_vec: Vec<Value> = self
            .fitter
            .profiles
            .values()
            .map(|p| {
                let mae_bp = if p.residual_samples > 0 {
                    (p.abs_residual_sum_ubp as f64 / p.residual_samples as f64) / UBP_PER_BP as f64
                } else {
                    0.0
                };
                json!({
                    "model": p.model,
                    "short_name": p.short_name,
                    "pool": p.pool.as_str(),
                    "status": p.status,
                    "step_count": p.step_count,
                    "prefill_bp": (p.prefill_ubp as f64 / UBP_PER_BP as f64 * 1000.0).round() / 1000.0,
                    "decode_bps": (p.decode_ubp_per_s as f64 / UBP_PER_BP as f64 * 10000.0).round() / 10000.0,
                    "mean_dt_sec": (p.mean_dt_ds as f64 / 10.0 * 10.0).round() / 10.0,
                    "kappa_bp_per_ktok": (p.kappa_ubp_per_ktok as f64 / UBP_PER_BP as f64 * 1000.0).round() / 1000.0,
                    "kappa_weight": p.kappa_weight,
                    "mae_bp": (mae_bp * 1000.0).round() / 1000.0,
                    "residual_samples": p.residual_samples,
                    "clean_solo_windows": p.clean_solo_windows,
                    "mixed_windows": p.mixed_windows,
                    "oos_windows": p.oos_windows,
                    "oos_mae_pct": mean_pct(p.oos_abs_err_sum_ubp as f64, p.oos_windows),
                    "oos_rel_err_pct": relative_pct(p.oos_abs_err_sum_ubp, p.oos_server_sum_ubp),
                })
            })
            .collect();
        models_vec.sort_by(|a, b| {
            b.get("step_count")
                .and_then(|v| v.as_u64())
                .cmp(&a.get("step_count").and_then(|v| v.as_u64()))
        });

        let links_vec: Vec<Value> = self
            .config
            .links
            .iter()
            .map(|lk| {
                let st = self.link_stats.get(&lk.id);
                let age = st
                    .map(|s| {
                        if s.last_seen_unix > 0.0 {
                            (now_u - s.last_seen_unix).max(0.0)
                        } else {
                            9999.0
                        }
                    })
                    .unwrap_or(9999.0);
                json!({
                    "id": lk.id,
                    "peer_name": lk.peer_name,
                    "transport": lk.transport,
                    "endpoint": lk.endpoint,
                    "remote_cmd": lk.remote_cmd,
                    "proxy": lk.proxy,
                    "effective_proxy": self.config.effective_proxy(&lk.proxy),
                    "profile": lk.profile,
                    "enabled": lk.enabled,
                    "send_topics": lk.send_topics,
                    "recv_topics": lk.recv_topics,
                    "relay_forward": lk.relay_forward,
                    "monthly_cap_mb": lk.monthly_cap_mb,
                    "coalesce_ms": lk.coalesce_ms,
                    "online": st.map(|s| s.online && age < 150.0).unwrap_or(false),
                    "rtt_ms": st.and_then(|s| s.rtt_ms),
                    "age_sec": (age * 10.0).round() / 10.0,
                    "tx_packets": st.map(|s| s.tx_packets).unwrap_or(0),
                    "rx_packets": st.map(|s| s.rx_packets).unwrap_or(0),
                    "tx_wire_bytes": st.map(|s| s.tx_wire_bytes).unwrap_or(0),
                    "rx_wire_bytes": st.map(|s| s.rx_wire_bytes).unwrap_or(0),
                    "monthly_actual_mb": st.map(|s| s.monthly_actual_mb).unwrap_or_default(),
                    "budget_tier": st.map(|s| s.budget_tier).unwrap_or_default(),
                    "effective_coalesce_ms": crate::mesh::effective_coalesce_ms(lk, st.map(|s| s.budget_tier).unwrap_or_default()),
                    "monthly_est_mb": st.map(|s| (s.monthly_est_mb * 100.0).round() / 100.0).unwrap_or(0.0),
                    "budget_throttled": st.map(|s| s.budget_throttled).unwrap_or(false),
                    "active_flights": st.map(|s| s.active_flights).unwrap_or(0),
                    "models": st.map(|s| s.models.clone()).unwrap_or_default(),
                    "last_error": st.and_then(|s| s.last_error.clone()),
                })
            })
            .collect();

        // Full-mesh cluster edges: combine local links + fresh peer-reported LinkDigest edges (Node A <-> Node B)
        let mut cluster_edges: Vec<Value> = Vec::new();
        for lk in &self.config.links {
            let st = self.link_stats.get(&lk.id);
            let age = st
                .map(|s| {
                    if s.last_seen_unix > 0.0 {
                        (now_u - s.last_seen_unix).max(0.0)
                    } else {
                        9999.0
                    }
                })
                .unwrap_or(9999.0);
            let tx_b = st.map(|s| s.tx_wire_bytes).unwrap_or(0);
            let rx_b = st.map(|s| s.rx_wire_bytes).unwrap_or(0);
            let tx_p = st.map(|s| s.tx_packets).unwrap_or(0);
            let rx_p = st.map(|s| s.rx_packets).unwrap_or(0);
            let hdr_est = (u128::from(tx_p) + u128::from(rx_p)) * 52;
            let total_b = u128::from(tx_b) + u128::from(rx_b) + hdr_est;
            let hdr_pct = if total_b > 0 {
                (hdr_est as f64 / total_b as f64) * 100.0
            } else {
                0.0
            };
            cluster_edges.push(json!({
                "src_node": self.config.display_name,
                "dst_node": lk.peer_name,
                "link_id": lk.id,
                "is_local": true,
                "deletable": true,
                "transport": lk.transport,
                "profile": lk.profile,
                "online": st.map(|s| s.online && age < 150.0).unwrap_or(false),
                "rtt_ms": st.and_then(|s| s.rtt_ms),
                "tx_bytes": tx_b,
                "rx_bytes": rx_b,
                "tx_packets": tx_p,
                "rx_packets": rx_p,
                "header_pct": (hdr_pct * 10.0).round() / 10.0,
                "monthly_actual_mb": st.map(|s| s.monthly_actual_mb).unwrap_or_default(),
                "budget_tier": st.map(|s| s.budget_tier).unwrap_or_default(),
                "effective_coalesce_ms": crate::mesh::effective_coalesce_ms(lk, st.map(|s| s.budget_tier).unwrap_or_default()),
                "monthly_est_mb": st.map(|s| (s.monthly_est_mb * 100.0).round() / 100.0).unwrap_or(0.0),
                "monthly_cap_mb": lk.monthly_cap_mb,
                "relay_forward": lk.relay_forward,
            }));
        }
        // Also surface active inbound peer sessions (e.g. LAN direct WS clients connected to mesh_ws_bind)
        for (lid, st) in &self.link_stats {
            if self.config.links.iter().any(|lk| lk.id == *lid) {
                continue;
            }
            if st.peer_name.is_empty() || st.peer_name == self.config.node_id {
                continue;
            }
            let age = if st.last_seen_unix > 0.0 {
                (now_u - st.last_seen_unix).max(0.0)
            } else {
                9999.0
            };
            if age >= 150.0 {
                continue;
            }
            let hdr_est = (u128::from(st.tx_packets) + u128::from(st.rx_packets)) * 52;
            let total_b = u128::from(st.tx_wire_bytes) + u128::from(st.rx_wire_bytes) + hdr_est;
            let hdr_pct = if total_b > 0 {
                (hdr_est as f64 / total_b as f64) * 100.0
            } else {
                0.0
            };
            cluster_edges.push(json!({
                "src_node": st.peer_name,
                "dst_node": self.config.display_name,
                "link_id": lid,
                "is_local": true,
                "deletable": false,
                "transport": if st.transport.is_empty() { "tcp_e2ee" } else { st.transport.as_str() },
                "profile": if st.profile.is_empty() { "turbo" } else { st.profile.as_str() },
                "online": st.online && age < 150.0,
                "rtt_ms": st.rtt_ms,
                "tx_bytes": st.tx_wire_bytes,
                "rx_bytes": st.rx_wire_bytes,
                "tx_packets": st.tx_packets,
                "rx_packets": st.rx_packets,
                "header_pct": (hdr_pct * 10.0).round() / 10.0,
                "monthly_actual_mb": st.monthly_actual_mb,
                "budget_tier": st.budget_tier,
                "effective_coalesce_ms": 0,
                "monthly_est_mb": (st.monthly_est_mb * 100.0).round() / 100.0,
                "monthly_cap_mb": st.monthly_cap_mb,
                "relay_forward": false,
            }));
        }
        for edge in self.remote_edges.values() {
            if (now_u - edge.updated_unix) > 180.0 {
                continue;
            }
            // Avoid duplicating an edge whose reverse is already our own direct link unless it connects two remote peers
            if edge.src_node == self.config.node_id || edge.dst_node == self.config.node_id {
                continue;
            }
            let hdr_est = (u128::from(edge.tx_packets) + u128::from(edge.rx_packets)) * 52;
            let total_b = u128::from(edge.tx_bytes) + u128::from(edge.rx_bytes) + hdr_est;
            let hdr_pct = if total_b > 0 {
                (hdr_est as f64 / total_b as f64) * 100.0
            } else {
                0.0
            };
            cluster_edges.push(json!({
                "src_node": edge.src_node,
                "dst_node": edge.dst_node,
                "link_id": format!("remote:{}:{}", edge.src_node, edge.dst_node),
                "is_local": false,
                "deletable": false,
                "transport": edge.transport,
                "profile": "remote",
                "online": edge.online,
                "rtt_ms": edge.rtt_ms,
                "tx_bytes": edge.tx_bytes,
                "rx_bytes": edge.rx_bytes,
                "tx_packets": edge.tx_packets,
                "rx_packets": edge.rx_packets,
                "header_pct": (hdr_pct * 10.0).round() / 10.0,
                // QWIRE v2 only carries projected usage and cap for remote edges.
                "monthly_actual_mb": null,
                "budget_tier": BudgetTier::for_usage(0.0, edge.monthly_est_mb, edge.monthly_cap_mb),
                "effective_coalesce_ms": null,
                "monthly_est_mb": (edge.monthly_est_mb * 100.0).round() / 100.0,
                "monthly_cap_mb": edge.monthly_cap_mb,
                "relay_forward": true,
            }));
        }

        let mut cloud_bursts: Vec<_> = self.cloud_bursts.iter().flatten().collect();
        cloud_bursts.sort_by(|a, b| a.t.total_cmp(&b.t));
        let mut probe = json!(self.probe_metrics);
        probe["claude_cycle_ping"] = self.ping_status();
        json!({
            "t": now_u,
            "uptime_sec": uptime_sec.round(),
            "node": {
                "node_id": self.config.node_id,
                "display_name": self.config.display_name,
                "roles": self.config.roles,
                "ipc_endpoint": self.config.ipc_endpoint,
                "api_bind": self.config.api_bind,
                "udp_bind": self.config.udp_bind,
                "mesh_ws_bind": self.config.mesh_ws_bind,
                "default_proxy": self.config.default_proxy,
                "anchor_lease_sec": self.config.anchor_lease_sec,
                "claude_auto_start_cycle": self.config.claude_auto_start_cycle,
                "version": env!("CARGO_PKG_VERSION"),
                "os": std::env::consts::OS,
                "arch": std::env::consts::ARCH,
                "e2ee_cipher": "ChaCha20-Poly1305 / BLAKE3",
            },
            "links": links_vec,
            "cluster_edges": cluster_edges,
            "codec": {
                "wire_version": crate::codec::WIRE_VERSION,
                "frames_tx": self.codec_stats.frames_tx,
                "frames_rx": self.codec_stats.frames_rx,
                "packets_tx": self.codec_stats.packets_tx,
                "packets_rx": self.codec_stats.packets_rx,
                "plain_bytes_tx": self.codec_stats.plain_bytes_tx,
                "plain_bytes_rx": self.codec_stats.plain_bytes_rx,
                "wire_bytes_tx": self.codec_stats.wire_bytes_tx,
                "wire_bytes_rx": self.codec_stats.wire_bytes_rx,
                "json_equiv_bytes": u64::try_from(total_json).unwrap_or(u64::MAX),
                "header_est_bytes": u64::try_from(total_hdr).unwrap_or(u64::MAX),
                "payload_compression_ratio": payload_ratio,
                "compression_ratio": wire_ratio,
                "total_wire_ratio": total_ratio,
                "avg_plain_bytes": avg_plain_bytes,
                "avg_frame_bytes": avg_frame_bytes,
                "dict_models_count": self.interner.all_models().len(),
                "dedup_dropped": self.codec_stats.dedup_dropped,
                "relayed_frames": self.codec_stats.relayed_frames,
                "anchor_leases_saved": self.codec_stats.anchor_leases_saved,
                "residual_hist": self.fitter.residual_hist,
            },
            "fitting": {
                "models": models_vec,
                "anchor_validation": validation,
                "consensus_updates": self.fitter.consensus_updates,
                "dirty_windows_rejected": self.fitter.dirty_windows_rejected,
                "watermarks": self.node_watermarks,
                "cloud_bursts": cloud_bursts,
            },
            "storage": {
                "wal_path": self.store.metrics.wal_path,
                "wal_size_bytes": self.store.metrics.wal_size_bytes,
                "wal_bytes_written_session": self.store.metrics.wal_bytes_written_session,
                "wal_writes_session": self.store.metrics.wal_writes_session,
                "wal_kb_per_hr": (wal_kb_per_hr * 100.0).round() / 100.0,
                "wal_records_buffered": self.store.metrics.wal_records_buffered,
                "wal_repaired_tail_bytes": self.store.metrics.wal_repaired_tail_bytes,
                "last_io_error": self.store.metrics.last_io_error,
                "corrupt_archive_files": self.store.metrics.corrupt_archive_files,
                "total_debits_in_ram": self.store.metrics.total_debits_in_ram,
                "total_anchors_in_ram": self.store.metrics.total_anchors_in_ram,
                "archive_blocks": self.store.metrics.archive_blocks,
                "archive_total_compressed_bytes": self.store.metrics.archive_total_compressed_bytes,
                "archive_total_raw_est_bytes": self.store.metrics.archive_total_raw_est_bytes,
                "archive_compression_ratio": archive_ratio,
            },
            "probe": probe,
        })
    }
}

#[cfg(test)]
mod attribution_tests {
    use super::*;
    use crate::regression::{compact, reading, TestDir};

    fn poll(st: &mut NodeState, pool: PoolCode, t: f64, rem: f64, reset_ts_sec: i64) {
        let anchor = AnchorRecord {
            reset_ts_sec,
            ..reading(pool, t, rem)
        };
        assert!(st.record_anchor(anchor, false, true));
    }

    #[tokio::test]
    async fn reset_jitter_keeps_plateau_debits_and_solo_evidence_across_compaction() {
        for pool in [PoolCode::Codex, PoolCode::Gemini, PoolCode::Claude] {
            let dir = TestDir::new();
            let mut st = dir.boot();
            let idx = pool as usize;
            let tokens = if pool == PoolCode::Claude {
                110_000
            } else {
                1_000_000
            };
            poll(&mut st, pool, 1000., 80., 10_000);
            st.record_local_debit(1100., pool, "test", tokens, 10., 700);
            if pool != PoolCode::Codex {
                poll(&mut st, pool, 1480., 79., 10_003);
            }
            poll(&mut st, pool, 1600., 79., 10_003);

            // Most of the second drop's tokens precede the jittering plateau.
            st.record_local_debit(1700., pool, "test", tokens * 9 / 10, 10., 700);
            let before = st.fitter.clone();
            for (t, reset) in [
                (1800., 9997),
                (1900., 10_003),
                (2000., 0),
                (2100., 9700),
                (2200., 10_300),
            ] {
                poll(&mut st, pool, t, 79., reset);
                assert_eq!(st.calibration[idx], Some((1600., 79., 10_000)));
                assert_eq!(st.fitter, before);
            }
            st.record_local_debit(2300., pool, "test", tokens / 10, 10., 700);
            if pool != PoolCode::Codex {
                poll(&mut st, pool, 4480., 78., 10_300);
            }
            poll(&mut st, pool, 4600., 78., 10_300);

            let check = |s: &NodeState| {
                let last = s.last_same_tick_cal[idx].as_ref().unwrap();
                assert_eq!(last.window_model_ktok["test"], tokens as f64 / 1000.);
                assert_eq!(s.fitter.profiles["test"].clean_solo_windows, 2);
                assert_eq!(s.fitter.dirty_windows_rejected, 0);
                assert!(s.cloud_bursts[idx].is_empty());
                assert_eq!(
                    s.official_window_burn_rate(pool, 1., 4600., false),
                    Some((2., 2.))
                );
                let h = s.history_snapshot(1., 4600.).build_history_json().unwrap();
                let events = h["bucket_events"].as_array().unwrap();
                assert_eq!(events.len(), 3);
                assert!(events.iter().all(|e| e["unlinked"] != true));
            };
            check(&st);
            let fit = st.fitter.clone();
            compact(st).await;
            let replay = dir.boot();
            check(&replay);
            assert_eq!(replay.fitter, fit);
        }
    }

    #[tokio::test]
    async fn reset_advance_uses_first_positive_poll_despite_creep_and_missing_metadata() {
        for pool in [PoolCode::Codex, PoolCode::Gemini, PoolCode::Claude] {
            let dir = TestDir::new();
            let mut st = dir.boot();
            for (t, rem, reset) in [
                (1000., 90., 0),
                (1100., 90., 10_000), // Learn the baseline while calibration is open.
                (1600., 89., 10_200),
                (2200., 88., 0),
                (2800., 87., 10_400), // Two 200s advances cross the threshold.
                (3400., 86., 10_401),
                (4000., 85., 10_701), // 301s beyond the new baseline.
                (4600., 84., 10_701),
            ] {
                poll(&mut st, pool, t, rem, reset);
                if pool != PoolCode::Codex && t >= 1600. {
                    poll(&mut st, pool, t + 120., rem, reset);
                }
            }
            let check = |s: &NodeState| {
                // With no debits, all three paths must count exactly the same drops.
                let expected = [1600., 2200., 3400., 4600.];
                let bursts: Vec<_> = s.cloud_bursts[pool as usize].iter().map(|b| b.t).collect();
                let dwell = if pool == PoolCode::Codex { 0. } else { 120. };
                assert_eq!(bursts, expected.map(|t| t + dwell));
                assert_eq!(
                    s.official_window_burn_rate(pool, 1., 4600., false),
                    Some((4., 4.))
                );
                let h = s.history_snapshot(1., 4600.).build_history_json().unwrap();
                let drops: Vec<_> = h["bucket_events"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|e| e["unlinked"] == true)
                    .map(|e| e["t"].as_f64().unwrap())
                    .collect();
                assert_eq!(drops, expected);
            };
            check(&st);
            compact(st).await;
            check(&dir.boot());
        }
    }

    #[test]
    fn expired_rollout_reset_does_not_discard_plateau_debits() {
        for pool in [PoolCode::Codex, PoolCode::Gemini, PoolCode::Claude] {
            let dir = TestDir::new();
            let mut st = dir.boot();
            let idx = pool as usize;
            poll(&mut st, pool, 1000., 80., 0);
            st.record_local_debit(1010., pool, "test", 10_000, 10., 700);
            poll(&mut st, pool, 1060., 80., 600);
            assert_eq!(st.calibration[idx], Some((1000., 80., 0)));
            poll(&mut st, pool, 1120., 79., 605_400);
            let confirmed = if pool == PoolCode::Codex {
                1120.
            } else {
                assert_eq!(st.calibration[idx], Some((1000., 80., 605_400)));
                poll(&mut st, pool, 1240., 79., 605_400);
                1240.
            };
            assert_eq!(st.calibration[idx], Some((confirmed, 79., 605_400)));
            assert_eq!(
                st.fitter.anchor_validation[idx].total_server_drop_ubp,
                100_000
            );
            let history = st.history_snapshot(0., 1120.).build_history_json().unwrap();
            assert!(history["bucket_events"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["unlinked"] == true && e["t"] == 1120.));

            // Extend coverage so the same transition also feeds the hourly rate.
            poll(&mut st, pool, 4600., 79., 605_400);
            assert_eq!(
                st.official_window_burn_rate(pool, 1., 4600., false),
                Some((1., 1.))
            );
        }
    }

    #[test]
    fn shifted_rate_window_recovers_the_cycle_baseline_before_opening() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        let pool = PoolCode::Gemini;
        for (t, rem, reset) in [
            (1000., 80., 10_000),
            (1100., 80., 10_200),
            (1200., 79., 10_400),
            (4700., 78., 10_400),
        ] {
            poll(&mut st, pool, t, rem, reset);
        }
        assert_eq!(
            st.official_window_burn_rate(pool, 1., 4700., false),
            Some((1., 1.))
        );
    }

    #[test]
    fn same_tick_reset_replacement_uses_the_original_open_window() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        let pool = PoolCode::Codex;
        poll(&mut st, pool, 1000., 80., 0);
        st.record_local_debit(1010., pool, "test", 1_000_000, 10., 700);
        poll(&mut st, pool, 1060., 80., 10_000);
        assert_eq!(st.calibration[0], Some((1000., 80., 10_000)));
        poll(&mut st, pool, 1060., 79., 10_400);
        assert_eq!(st.calibration[0], Some((1060., 79., 10_400)));
        assert_eq!(st.fitter.profiles["test"].clean_solo_windows, 1);
        poll(&mut st, pool, 1120., 90., 0);
        assert_eq!(st.calibration[0], Some((1120., 90., 0)));
    }

    #[test]
    fn scheduled_reset_separates_falling_samples_and_excludes_late_credit() {
        let dir = crate::regression::TestDir::new();
        let mut st = dir.boot();
        for pool in [PoolCode::Gemini, PoolCode::Claude, PoolCode::Codex] {
            st.record_local_debit(190., pool, "test", 1000, 1., 0);
            let mut d = st.debits.back().unwrap().clone();
            d.delta_bp = 100.;
            let rows = BTreeMap::from([((1900, d.event_ordinal), d)]);
            for samples in [
                vec![(1000, 90., 180), (1600, 89.5, 180), (2000, 89., 0)],
                vec![(1000, 90., 180), (1600, 89.5, 0), (1800, 89., 0)],
                vec![(1000, 90., 0), (1600, 89.5, 160)],
            ] {
                let mut events = Vec::new();
                unlinked_events(
                    pool,
                    &samples,
                    None,
                    None,
                    &rows,
                    &HashMap::new(),
                    false,
                    &(0..=2500),
                    &mut events,
                );
                assert_eq!(events.len(), 1, "{pool:?} {samples:?}");
                assert_eq!(events[0]["t"], 160.);
                assert_eq!(events[0]["bp"], 50.);
            }
        }
    }

    #[test]
    fn missing_reset_does_not_hide_a_later_cycle_advance() {
        let dir = crate::regression::TestDir::new();
        let mut st = dir.boot();
        let pool = PoolCode::Claude;
        st.record_local_debit(175., pool, "opus", 1000, 1., 0);
        let mut debit = st.debits.back().unwrap().clone();
        debit.delta_bp = 50.;
        let mut events = Vec::new();
        unlinked_events(
            pool,
            &[(1000, 90., 180), (1600, 89.5, 0), (1700, 89.5, 481)],
            None,
            None,
            &BTreeMap::from([((1750, debit.event_ordinal), debit)]),
            &HashMap::new(),
            false,
            &(0..=2000),
            &mut events,
        );
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["t"], 160.);
        assert_eq!(events[0]["bp"], 50.);
    }

    #[test]
    fn truncated_history_excludes_partial_interval_credit_and_trailing_debits() {
        let dir = crate::regression::TestDir::new();
        let mut st = dir.boot();
        let pool = PoolCode::Claude;
        let mut rows = BTreeMap::new();
        for t in [150., 220.] {
            st.record_local_debit(t, pool, "opus", 1000, 1., 0);
            let mut d = st.debits.back().unwrap().clone();
            d.delta_bp = 100.;
            rows.insert((deciseconds(t), d.event_ordinal), d);
        }
        let mut events = Vec::new();
        unlinked_events(
            pool,
            &[(1000, 90., 0), (1600, 89.5, 0), (2100, 89., 0)],
            None,
            None,
            &rows,
            &HashMap::new(),
            true,
            &(0..=2500),
            &mut events,
        );
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["t"], 210.);
        assert_eq!(events[0]["bp"], 50.);
    }
}

#[cfg(test)]
mod budget_tests {
    use super::*;
    use crate::config::LinkConfig;
    use crate::regression::TestDir;
    use chrono::TimeZone;

    fn boot(dir: &TestDir, now: f64, cap: f64) -> NodeState {
        let cfg = NodeConfig {
            links: vec![
                LinkConfig {
                    id: "a".into(),
                    monthly_cap_mb: cap,
                    ..Default::default()
                },
                LinkConfig {
                    id: "b".into(),
                    monthly_cap_mb: 0.0,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let store = AppendOnlyStore::open(&dir.0, now, true).unwrap();
        let mut st = NodeState::new(cfg, store, now);
        st.recover().unwrap();
        st
    }

    #[test]
    fn only_configured_cluster_edges_are_deletable() {
        let dir = TestDir::new();
        let mut st = boot(&dir, 1000.0, 50.0);
        for id in ["ws-in-1", "stdio-in-1"] {
            st.link_stats.insert(
                id.into(),
                LinkLiveStats {
                    peer_name: "peer".into(),
                    last_seen_unix: 1000.0,
                    ..Default::default()
                },
            );
        }
        let data = st.build_node_telemetry_json(1000.0);
        let edges = data["cluster_edges"].as_array().unwrap();
        assert_eq!(edges.len(), 4);
        for edge in edges {
            assert_eq!(edge["is_local"], true);
            assert_eq!(
                edge["deletable"],
                matches!(edge["link_id"].as_str(), Some("a" | "b"))
            );
        }
    }

    #[test]
    fn late_previous_month_packet_cannot_reset_or_inflate_new_month() {
        let dir = TestDir::new();
        let midnight = Utc
            .with_ymd_and_hms(2025, 1, 1, 0, 0, 0)
            .unwrap()
            .timestamp() as f64;
        let mut st = boot(&dir, midnight - 1.0, 50.0);
        st.record_traffic("a", midnight - 1.0, true, 100, 52);
        st.record_traffic("a", midnight, true, 200, 52);
        st.record_traffic("b", midnight + 1.0, false, 300, 64);
        let estimate = st.link_stats["b"].monthly_est_mb;
        st.record_traffic("a", midnight - 0.1, false, 999, 64);
        st.refresh_budgets(midnight - 1.0);
        assert_eq!(st.traffic.month, "2025-01");
        assert_eq!(st.traffic.start, midnight);
        assert_eq!(st.link_stats["a"].monthly_actual_mb * MB, 252.0);
        assert_eq!(st.link_stats["b"].monthly_actual_mb * MB, 364.0);
        assert_eq!(st.link_stats["b"].monthly_est_mb, estimate);
        st.flush_traffic().unwrap();
        drop(st);
        let mut restored = boot(&dir, midnight - 1.0, 50.0);
        restored.record_traffic("a", midnight - 1.0, false, 999, 64);
        restored.record_traffic("a", midnight + 2.0, false, 10, 52);
        assert_eq!(restored.link_stats["a"].monthly_actual_mb * MB, 314.0);
    }

    #[test]
    fn p5_ledger_conserves_bytes_across_restart_and_utc_leap_month() {
        let dir = TestDir::new();
        let now = Utc
            .with_ymd_and_hms(2024, 2, 29, 23, 59, 0)
            .unwrap()
            .timestamp() as f64;
        let mut st = boot(&dir, now, 50.0);
        let path = dir.0.join("traffic_ledger.json");
        st.flush_traffic().unwrap();
        assert!(!path.exists());
        st.record_traffic("a", now, true, 120, 52);
        st.record_traffic("a", now, false, 320, 64);
        st.record_traffic("b", now, true, 300, 52);
        assert!(!path.exists());
        let before = st.link_stats["a"].monthly_est_mb;
        st.flush_traffic().unwrap();
        assert!(!st.traffic.dirty);
        drop(st);
        let mut st = boot(&dir, now, 50.0);
        assert_eq!(st.traffic.month, "2024-02");
        let row = &st.traffic.links["a"];
        assert_eq!(
            (
                row.tx_wire_bytes,
                row.rx_wire_bytes,
                row.tx_header_bytes,
                row.rx_header_bytes
            ),
            (120, 320, 52, 64)
        );
        assert_eq!(row.first_seen_unix, now);
        assert_eq!(st.link_stats["a"].monthly_est_mb, before);
        assert_eq!(st.link_stats["b"].monthly_actual_mb * MB, 352.0);
        st.record_traffic("a", now + 1.0, false, 100, 52);
        assert_eq!(st.link_stats["a"].monthly_actual_mb * MB, 708.0);
        st.refresh_budgets(now + 60.0);
        assert_eq!(st.traffic.month, "2024-03");
        assert!(st.traffic.links.is_empty());
        assert_eq!(st.link_stats["a"].monthly_est_mb, 0.0);
        assert_eq!(st.link_stats["b"].monthly_actual_mb, 0.0);
        st.record_traffic("b", now + 61.0, false, 10, 64);
        st.flush_traffic().unwrap();
        drop(st);
        let st = boot(&dir, now + 62.0, 50.0);
        assert_eq!(st.link_stats["a"].monthly_actual_mb, 0.0);
        assert_eq!(st.link_stats["b"].monthly_actual_mb * MB, 74.0);
    }

    #[tokio::test]
    async fn clean_shutdown_flushes_dirty_ledger_without_waiting_for_timer() {
        let dir = TestDir::new();
        let mut st = boot(&dir, 1000.0, 50.0);
        st.record_traffic("a", 1000.0, true, 512, 52);
        let state = tokio::sync::RwLock::new(st);
        let (stop, _rx) = tokio::sync::watch::channel(false);
        crate::shutdown_and_flush(&state, stop, tokio::task::JoinSet::new())
            .await
            .unwrap();
        drop(state);
        let st = boot(&dir, 1001.0, 50.0);
        assert_eq!(st.link_stats["a"].monthly_actual_mb * MB, 564.0);
    }

    #[test]
    fn p4_unlimited_never_throttles_and_cold_start_decays_while_idle() {
        let dir = TestDir::new();
        let mut st = boot(&dir, 1000.0, 50.0);
        st.record_traffic("b", 1000.0, true, u64::MAX, u64::MAX);
        st.record_traffic("b", 1000.0, false, u64::MAX, u64::MAX);
        assert!(st.link_stats["b"].monthly_est_mb.is_finite());
        assert_eq!(st.link_stats["b"].budget_tier, BudgetTier::Normal);
        assert!(!st.link_stats["b"].budget_throttled);
        assert!(st.allow_tx("b", 1000.0, u64::MAX));
        st.record_traffic("a", 1000.0, true, 2048, 52);
        st.refresh_budgets(1060.0);
        assert!(st.link_stats["a"].monthly_est_mb < 1.0);
        st.record_traffic("a", 2800.0, false, 90_000, 52);
        let peak = st.link_stats["a"].monthly_est_mb;
        assert!(peak < 30.0);
        st.flush_traffic().unwrap();
        st.refresh_budgets(86400.0);
        let idle = &st.link_stats["a"];
        assert!(idle.monthly_actual_mb < idle.monthly_est_mb && idle.monthly_est_mb < peak);
        assert!(!st.traffic.dirty);
    }

    #[test]
    fn hard_cap_spends_only_burst_plus_refill_even_after_restart() {
        let dir = TestDir::new();
        let mut st = boot(&dir, 1000.0, 50.0);
        st.record_traffic("a", 1000.0, false, MB as u64, 0);
        let data = st.build_node_telemetry_json(1000.0);
        for field in ["links", "cluster_edges"] {
            let link = &data[field][0];
            assert_eq!(link["monthly_actual_mb"], 1.0);
            assert_eq!(link["budget_tier"], "hard_cap");
            assert_eq!(link["effective_coalesce_ms"], 10000);
        }
        assert_eq!(data["links"][0]["budget_throttled"], true);
        assert!(!st.allow_tx("a", 1000.0, 8193));
        assert!(st.allow_tx("a", 1000.0, 8192));
        st.record_traffic("a", 1000.0, true, 8140, 52);
        assert!(!st.allow_tx("a", 1000.0, 1));
        st.flush_traffic().unwrap();
        drop(st);
        let mut st = boot(&dir, 1001.0, 50.0);
        assert!(!st.allow_tx("a", 1001.0, 21));
        assert!(st.allow_tx("a", 1001.0, 20));
        assert!(!st.allow_tx("a", 1001.0, 1));
        assert!(st.allow_tx("a", 2000.0, 8192));
        assert!(!st.allow_tx("a", 2000.0, 1));
        st.record_traffic("a", 2000.0, false, 49 * MB as u64, 0);
        assert!(!st.allow_tx("a", 3000.0, 1));
    }
}
