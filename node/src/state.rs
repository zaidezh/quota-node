//! Hot In-Memory Telemetry State, Version-Vector Dedup, Anchor Lease & Live View Synthesizer
//!
//! Live telemetry stays in memory. History also reads overlapping archive blocks.

use crate::codec::{
    valid_anchor_wire_bounds, ColumnarDebitRecord, MeshEnvelope, PoolCode, StringInterner,
    WirePayload,
};
use crate::config::{NodeConfig, MAX_PACE_WINDOW_SEC, MIN_PACE_WINDOW_SEC};
use crate::fitting::{ConsensusFitter, OriginFitStats, WindowRollback, UBP_PER_BP, UBP_PER_PCT};
use crate::pace;
use crate::probe::MAX_FUTURE_SKEW_SEC;
use crate::storage::{AnchorRecord, AppendOnlyStore, ArchiveBlockInfo, CurveRecord, WalEvent};
use chrono::{DateTime, Datelike, Months, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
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
    #[serde(skip)]
    last_source_version: Option<(u32, u64)>,
}

pub(crate) fn credits_x100(raw: Option<f64>) -> Option<i64> {
    raw.filter(|v| v.is_finite() && *v >= 0.0)
        .map(|v| (v * 100.).round() as i64)
}

// Field order defines the comparison for live admission, mesh and replay.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct AnchorRank<'a> {
    tick: i64,
    reset: i64,
    rem: Reverse<i64>,
    origin: &'a str,
    incarnation: Option<u32>,
    credits: Option<Reverse<i64>>,
    seq: Option<u64>,
}

impl AnchorRank<'_> {
    fn undated_zero(self) -> bool {
        self.reset == 0 && is_codex_ubp_exhausted(self.rem.0)
    }

    pub(crate) fn same_codex_eligibility(self, other: Self) -> bool {
        self.reset == other.reset && self.undated_zero() == other.undated_zero()
    }

    fn contender(self, last: Self) -> bool {
        self.tick == last.tick
            && (self.origin != last.origin
                || (last.reset > 0 && self.reset != last.reset)
                || last.undated_zero())
    }

    // Compare incarnations only within a single sender.
    fn replaces(self, winner: Self) -> bool {
        if self.tick == winner.tick && self.origin == winner.origin {
            (self.incarnation, self) > (winner.incarnation, winner)
        } else {
            self > winner
        }
    }
}

impl MeshEnvelope {
    fn from_debit(d: &ColumnarDebitRecord, origin: &str, model: &str, ttl: u8) -> Option<Self> {
        let (incarnation, seq) = d.source_version?;
        Some(Self {
            origin_id: d.origin_id,
            origin_name: origin.to_owned(),
            incarnation,
            seq,
            ttl,
            ts_ds: d.ts_ds,
            payload: WirePayload::DebitResidual {
                pool: d.pool,
                model_id: d.model_id,
                model_name: model.to_owned(),
                elapsed_ds: d.elapsed_ds,
                actual_ubp: d.actual_ubp,
                pred_ubp: d.pred_ubp,
                prefill_share_permille: d.prefill_share_permille,
                equiv_out_tokens: d.equiv_out_tokens,
            },
        })
    }

    pub(crate) fn anchor_rank(&self) -> Option<AnchorRank<'_>> {
        let WirePayload::AnchorResidual {
            server_rem_ubp,
            reset_ts_sec,
            credits_x100,
            ..
        } = self.payload
        else {
            return None;
        };
        Some(AnchorRank {
            tick: self.ts_ds,
            reset: reset_ts_sec.max(0),
            rem: Reverse(server_rem_ubp),
            origin: &self.origin_name,
            incarnation: Some(self.incarnation),
            credits: (credits_x100 >= 0).then_some(Reverse(credits_x100)),
            seq: Some(self.seq),
        })
    }
}

impl AnchorRecord {
    fn version_key(&self) -> Option<(String, PoolCode, u32, u64)> {
        let (inc, seq) = self.source_version?;
        Some((self.origin_node.clone(), self.pool, inc, seq))
    }

    // WAL identity survives even when a legacy reading cannot be replayed.
    fn eligible(&self) -> bool {
        !self.floor_only
            && !self.deferred
            && self.ts_sec.is_finite()
            && self.wire_values().is_some()
    }

    fn is_codex_vote(&self) -> bool {
        self.pool == PoolCode::Codex && self.eligible()
    }

    fn wire_values(&self) -> Option<(i64, i64, i64)> {
        // Validate present fields before rounding. A negative 5h reading
        // must never turn into the -1 sentinel for an absent window.
        if !(0.0..=100.0).contains(&self.rem_pct)
            || self
                .window_5h_pct
                .is_some_and(|p| !(0.0..=100.0).contains(&p))
            || self.credits.is_some_and(|c| !c.is_finite() || c < 0.)
        {
            return None;
        }
        let ubp = |pct: f64| (pct * UBP_PER_PCT as f64).round() as i64;
        let rem = ubp(self.rem_pct);
        let window = self.window_5h_pct.map(ubp).unwrap_or(-1);
        let credits = credits_x100(self.credits).unwrap_or(-1);
        valid_anchor_wire_bounds(rem, window, credits).then_some((rem, window, credits))
    }

    fn rank(&self) -> AnchorRank<'_> {
        AnchorRank {
            tick: deciseconds(self.ts_sec),
            reset: self.reset_ts_sec.max(0),
            rem: Reverse((self.rem_pct * UBP_PER_PCT as f64).round() as i64),
            origin: &self.origin_node,
            incarnation: self.source_version.map(|v| v.0),
            credits: credits_x100(self.credits).map(Reverse),
            seq: self.source_version.map(|v| v.1),
        }
    }
}

impl PoolGauge {
    fn from_anchor(anchor: &AnchorRecord, base: f64, pending: i128) -> Self {
        Self {
            rem_pct: Some(remaining_pct(base, pending)),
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
            last_source_version: anchor.source_version,
        }
    }

    fn rank(&self) -> Option<AnchorRank<'_>> {
        Some(AnchorRank {
            tick: deciseconds(self.last_anchor_ts),
            reset: self.reset_ts_sec.max(0),
            rem: Reverse((self.last_rank_rem_pct? * UBP_PER_PCT as f64).round() as i64),
            origin: &self.last_anchor_origin,
            incarnation: self.last_source_version.map(|v| v.0),
            credits: credits_x100(self.credits).map(Reverse),
            seq: self.last_source_version.map(|v| v.1),
        })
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
            last_source_version: None,
        }
    }
}

fn deciseconds(ts_sec: f64) -> i64 {
    (ts_sec * 10.0).round() as i64
}

pub(crate) fn skew_end_ds(now: f64) -> i64 {
    ((now + MAX_FUTURE_SKEW_SEC) * 10.0).floor() as i64
}

pub(crate) fn codex_wire_pct(pct: f64) -> f64 {
    // Preserve invalid legacy values for deduplication and outbound filtering,
    // even when they are less than half a wire unit beyond the boundary.
    if !(0.0..=100.0).contains(&pct) {
        return pct;
    }
    (pct * UBP_PER_PCT as f64).round() as i64 as f64 / UBP_PER_PCT as f64
}

// Compare against the first known reset in the cycle so poll jitter cannot accumulate.
pub(crate) const RESET_ADVANCE_TOLERANCE_SEC: i64 = 300;

pub(crate) fn is_reset_advance(prev_reset: i64, next_reset: i64) -> bool {
    prev_reset > 0 && next_reset > prev_reset.saturating_add(RESET_ADVANCE_TOLERANCE_SEC)
}

pub(crate) fn is_stale_codex_cycle(active_reset: i64, candidate_reset: i64) -> bool {
    active_reset > 0
        && candidate_reset > 0
        && candidate_reset.saturating_add(RESET_ADVANCE_TOLERANCE_SEC) < active_reset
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

fn quota_rollover(codex: bool, prev: f64, cur: f64) -> bool {
    is_quota_reset(prev, cur) || (codex && cur >= 99.5 && cur > prev + 1.5)
}

fn needs_rollover_deadline(base: i64, reset: i64, tick: i64) -> bool {
    // An undated recovery while the weekly deadline is still ahead
    // must continue accepting polls bearing that same deadline.
    let cutoff = tick
        .div_euclid(10)
        .saturating_add(RESET_ADVANCE_TOLERANCE_SEC);
    (base == 0 || base <= cutoff)
        && (reset == 0 || reset <= cutoff || is_stale_codex_cycle(base, reset))
}

#[derive(Clone, Copy, Debug)]
struct CycleTransition {
    base: i64,
    new_cycle: bool,
    awaiting_reset: bool,
}

fn cycle_transition(
    base: i64,
    prev_rem: f64,
    awaiting_reset: bool,
    anchor: &AnchorRecord,
) -> CycleTransition {
    let tick = deciseconds(anchor.ts_sec);
    let reset = live_cycle_reset(anchor.reset_ts_sec, tick);
    cycle_transition_at(
        base,
        prev_rem,
        awaiting_reset,
        anchor.pool == PoolCode::Codex,
        tick,
        reset,
        anchor.rem_pct,
    )
}

fn cycle_transition_at(
    base: i64,
    prev_rem: f64,
    awaiting_reset: bool,
    codex: bool,
    tick: i64,
    reset: i64,
    rem_pct: f64,
) -> CycleTransition {
    // A rollover can precede its deadline. Keep the old watermark until
    // the first genuinely newer deadline identifies the already open cycle.
    let rollover = quota_rollover(codex, prev_rem, rem_pct);
    let advanced = is_reset_advance(base, reset);
    // A delayed binding is measured from the opening, not the later poll.
    let bind = awaiting_reset && advanced && !rollover;
    let new_cycle = !bind && (advanced || rollover);
    let awaiting_reset = if new_cycle {
        codex && rollover && needs_rollover_deadline(base, reset, tick)
    } else {
        awaiting_reset && !bind
    };
    let base = if new_cycle || bind || (base == 0 && !awaiting_reset) {
        if codex && awaiting_reset {
            // A missing opening deadline still expires shards at the rollover.
            base.max(tick.div_euclid(10))
        } else if codex && base > 0 && !advanced {
            // Recovering from an undated zero within the same weekly cycle.
            base
        } else if codex {
            base.max(reset)
        } else {
            reset
        }
    } else {
        base
    };
    CycleTransition {
        base,
        new_cycle,
        awaiting_reset,
    }
}

const CODEX_PLATEAU_CAP_UBP: i128 = 99_000;

#[derive(Clone, Copy)]
struct CodexFloor {
    cycle_base: i64,
    new_cycle: bool,
    // While unbound, cycle_base is the expired cutoff, not a new deadline.
    bind_next_reset: bool,
    rem_pct: f64,
    start_ds: i64,
    latest_ds: i64,
    confirmed_ds: i64,
}

impl CodexFloor {
    fn rejects(self, anchor: &AnchorRecord) -> bool {
        let reset = anchor.reset_ts_sec;
        let ts_ds = deciseconds(anchor.ts_sec);
        // An abrupt undated zero can belong to the expired shard while
        // awaiting a new deadline or well before a confirmed one.
        if reset == 0
            && self.rem_pct >= 5.0
            && codex_exhausted(anchor.rem_pct, 0)
            && (self.bind_next_reset
                || self.cycle_base.saturating_mul(10)
                    > ts_ds.saturating_add(RESET_ADVANCE_TOLERANCE_SEC * 10))
        {
            return true;
        }
        if self.bind_next_reset {
            reset > 0 && reset <= self.cycle_base.saturating_add(RESET_ADVANCE_TOLERANCE_SEC)
        } else {
            is_stale_codex_cycle(self.cycle_base, reset)
        }
    }

    // Called once per ranked tick in both live and historical order.
    fn advance(previous: Option<Self>, tick: i64, anchor: &AnchorRecord) -> Self {
        let raw = anchor.rem_pct;
        let mut cycle_base = live_cycle_reset(anchor.reset_ts_sec, tick);
        let mut new_cycle = true;
        let mut bind_next_reset = false;
        if let Some(prev) = previous {
            if prev.rejects(anchor) {
                return prev;
            }
            let transition =
                cycle_transition(prev.cycle_base, prev.rem_pct, prev.bind_next_reset, anchor);
            cycle_base = transition.base;
            new_cycle = transition.new_cycle;
            bind_next_reset = transition.awaiting_reset;
            if !new_cycle && raw >= prev.rem_pct - 1e-6 {
                return Self {
                    cycle_base,
                    new_cycle,
                    bind_next_reset,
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
        Self {
            cycle_base,
            new_cycle,
            bind_next_reset,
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

// At tick T the running maximum includes exactly those incarnations that
// have already appeared at or before T. Process the whole tie before picking
// a winner so neither arrival order nor origin name affects that cutoff.
fn resolve_codex_timeline<'a>(
    anchors: impl Iterator<Item = &'a AnchorRecord>,
) -> Vec<(CodexFloor, &'a AnchorRecord)> {
    resolve_codex_with_origins(anchors, &mut HashMap::new())
}

fn resolve_codex_with_origins<'a>(
    anchors: impl Iterator<Item = &'a AnchorRecord>,
    incarnations: &mut HashMap<String, Option<u32>>,
) -> Vec<(CodexFloor, &'a AnchorRecord)> {
    let mut ordered: Vec<_> = anchors.filter(|a| a.is_codex_vote()).collect();
    ordered.sort_by_key(|a| (deciseconds(a.ts_sec), a.origin_node.as_str()));
    resolve_ordered_codex(&ordered, None, incarnations)
}

fn resolve_ordered_codex<'a>(
    ordered: &[&'a AnchorRecord],
    mut floor: Option<CodexFloor>,
    incarnations: &mut HashMap<String, Option<u32>>,
) -> Vec<(CodexFloor, &'a AnchorRecord)> {
    let mut timeline = Vec::with_capacity(ordered.len());
    for group in ordered.chunk_by(|a, b| deciseconds(a.ts_sec) == deciseconds(b.ts_sec)) {
        let tick = deciseconds(group[0].ts_sec);
        let winner = group
            .chunk_by(|a, b| a.origin_node == b.origin_node)
            .filter_map(|origin| {
                let name = &origin[0].origin_node;
                let highest = match incarnations.get_mut(name) {
                    Some(highest) => highest,
                    None => incarnations.entry(name.clone()).or_default(),
                };
                for a in origin {
                    *highest = (*highest).max(a.source_version.map(|v| v.0));
                }
                // Different deadlines within one incarnation can straddle
                // the eligibility boundary. Rank only surviving variants.
                origin
                    .iter()
                    .copied()
                    .filter(|a| a.source_version.map(|v| v.0) == *highest)
                    .filter(|a| !floor.is_some_and(|f: CodexFloor| f.rejects(a)))
                    .max_by_key(|a| a.rank())
            })
            .max_by_key(|a| a.rank());
        if let Some(a) = winner {
            let next = CodexFloor::advance(floor, tick, a);
            timeline.push((next, a));
            floor = Some(next);
        }
    }
    timeline
}

// WAL order freezes calibration inputs. Sorting the entire WAL by event
// time would let late debits train earlier fits. Instead seal the prefix
// strictly before every outstanding vote, keeping ties in the mutable tail.
#[derive(Default)]
struct RecoveryIndex {
    sealed_before: Option<i64>,
    scanned: usize,
    tail: Vec<usize>,
    incarnations: HashMap<String, Option<u32>>,
    floor: Option<CodexFloor>,
    credits: CodexCredits,
    debits: BTreeMap<(i64, u64), ColumnarDebitRecord>,
}

impl RecoveryIndex {
    fn seal_before(&mut self, anchors: &[AnchorRecord], limit: i64) {
        debug_assert!(self.sealed_before.is_none_or(|t| t <= limit));
        self.sealed_before = Some(limit);
        let mut sealed = Vec::new();
        self.tail
            .extend((self.scanned..anchors.len()).filter(|&i| anchors[i].is_codex_vote()));
        self.scanned = anchors.len();
        self.tail.retain(|&i| {
            let a = &anchors[i];
            if deciseconds(a.ts_sec) >= limit {
                return true;
            }
            sealed.push(a);
            false
        });
        sealed.sort_by_key(|a| (deciseconds(a.ts_sec), a.origin_node.as_str()));
        for (f, a) in resolve_ordered_codex(&sealed, self.floor, &mut self.incarnations) {
            self.floor = Some(f);
            self.credits.anchor(f.latest_ds, a);
        }
    }
}

fn resolve_replay<'a>(
    recovery: Option<&RecoveryIndex>,
    anchors: &'a [AnchorRecord],
    end: i64,
) -> Vec<(CodexFloor, &'a AnchorRecord)> {
    let Some(index) = recovery else {
        return resolve_codex_timeline(anchors.iter().filter(|a| deciseconds(a.ts_sec) <= end));
    };
    resolve_tail(index, anchors, end, &mut index.incarnations.clone())
}

fn resolve_tail<'a>(
    index: &RecoveryIndex,
    anchors: &'a [AnchorRecord],
    end: i64,
    incarnations: &mut HashMap<String, Option<u32>>,
) -> Vec<(CodexFloor, &'a AnchorRecord)> {
    let mut ordered: Vec<_> = index
        .tail
        .iter()
        .map(|&i| &anchors[i])
        .chain(
            anchors[index.scanned..]
                .iter()
                .filter(|a| a.is_codex_vote()),
        )
        .filter(|a| deciseconds(a.ts_sec) <= end)
        .collect();
    ordered.sort_by_key(|a| (deciseconds(a.ts_sec), a.origin_node.as_str()));
    resolve_ordered_codex(&ordered, index.floor, incarnations)
}

#[derive(Clone, Copy)]
pub(crate) struct CodexCreditsFloor {
    pub(crate) balance_x100: i64,
    low_ts_ds: i64,
    // Minimum rebound and first observation.
    high_candidate: Option<(i64, i64)>,
}

impl CodexCreditsFloor {
    pub(crate) fn observe(state: &mut Option<Self>, tick: i64, raw: Option<f64>) -> i64 {
        let Some(raw) = credits_x100(raw) else {
            return 0;
        };
        let floor = state.get_or_insert(Self {
            balance_x100: raw,
            low_ts_ds: tick,
            high_candidate: None,
        });
        let drop = (floor.balance_x100 - raw).max(0);
        if raw <= floor.balance_x100 {
            floor.balance_x100 = raw;
        } else {
            // Even a large increase can be a concurrent stale balance.
            let (minimum, first) = floor.high_candidate.get_or_insert((raw, tick));
            *minimum = (*minimum).min(raw);
            if tick.saturating_sub(*first) < 600 {
                return 0;
            }
            floor.balance_x100 = *minimum;
        }
        floor.low_ts_ds = tick;
        floor.high_candidate = None;
        drop
    }

    fn rounded(self) -> f64 {
        self.balance_x100 as f64 / 100.0
    }
}

// Retain one provisional tick so a higher-ranked replacement can retract a
// drop or a top-up. Late winners rebuild the same accumulator chronologically.
#[derive(Default)]
struct CodexCredits {
    ratio: crate::credits_ratio::RatioCache,
    floor: Option<CodexCreditsFloor>,
    previous: Option<CodexCreditsFloor>,
    first: Option<f64>,
    latest_tick: Option<i64>,
    drops: VecDeque<(i64, i64)>,
}

impl CodexCredits {
    fn checkpoint(&self) -> Self {
        Self {
            ratio: self.ratio.checkpoint(),
            floor: self.floor,
            previous: self.previous,
            first: self.first,
            latest_tick: self.latest_tick,
            drops: self.drops.clone(),
        }
    }

    fn anchor(&mut self, tick: i64, a: &AnchorRecord) {
        self.observe_balance(tick, a.credits);
    }

    fn observe_balance(&mut self, tick: i64, credits: Option<f64>) {
        if self.latest_tick == Some(tick) {
            self.floor = self.previous;
            if self.floor.is_none() {
                self.first = None;
            }
            if self.drops.back().is_some_and(|&(t, _)| t == tick) {
                self.drops.pop_back();
            }
            self.ratio.replace_tick(tick);
        } else {
            self.previous = self.floor;
            self.latest_tick = Some(tick);
        }
        let drop = CodexCreditsFloor::observe(&mut self.floor, tick, credits);
        if self.floor.is_some() {
            self.first.get_or_insert(tick as f64 / 10.);
        }
        if drop > 0 {
            self.ratio.drop_at(tick);
            self.drops.push_back((tick, drop));
        }
    }

    fn prune_drops(&mut self, now: f64) {
        while self
            .drops
            .front()
            .is_some_and(|&(tick, _)| tick as f64 / 10. <= now - 86400.)
        {
            self.drops.pop_front();
        }
    }

    fn rates(&self, now: f64, pace_window_sec: u64) -> CreditRates {
        let w_sec = pace_window_sec.clamp(MIN_PACE_WINDOW_SEC, MAX_PACE_WINDOW_SEC) as f64;
        let w_h = w_sec / 3600.0;
        let mut live = 0.0;
        let mut live_win = 0.0;
        let mut sums = [0_i128; 3];
        let mut sum_win = 0_i128;
        let mut first_drop_win = None;
        for &(tick, amount) in self.drops.iter().rev() {
            let t = tick as f64 / 10.;
            if t > now + MAX_FUTURE_SKEW_SEC {
                continue;
            }
            let drop = i128::from(amount);
            if t <= now - 86400.0 {
                break;
            }
            sums[2] += drop;
            if t > now - w_sec {
                sum_win += drop;
                first_drop_win = Some(t);
            }
            if t > now - 21600.0 {
                sums[1] += drop;
            }
            if t > now - 3600.0 {
                sums[0] += drop;
            }
            if t >= now - 120.0 {
                let age = (now - t).max(0.);
                let weighted = drop as f64 / 100. * 120.0 * (-age / 30.0).exp();
                live += weighted;
                if t > now - w_sec {
                    live_win += weighted;
                }
            }
        }
        let round = |v: f64| (v * 10.0).round() / 10.0;
        let live = round(live / (1.0 - (-4.0_f64).exp()));
        // The legacy live tail includes age 120 exactly. At a configured
        // width of 120 that tick is the exclusive opening of the pace window.
        let live_win = if w_sec > 120.0 {
            live
        } else {
            round(live_win / (1.0 - (-w_sec / 30.0).exp()))
        };
        let covered = (now - self.first.unwrap_or(now)) / 3600.0;
        let hourly = |sum: f64, h: f64| round(sum / covered.clamp(h * 0.5, h));
        let sums = sums.map(|amount| amount as f64 / 100.);
        let r1 = hourly(sums[0], 1.0);
        let min_span_h = (w_h * 0.25).min(0.25);
        let span = (now - first_drop_win.unwrap_or(now)) / 3600.0;
        let sum_win_cr = sum_win as f64 / 100.0;
        let sustained = if sum_win == 0 {
            if w_sec >= 3600.0 {
                r1
            } else {
                0.0
            }
        } else if span >= min_span_h {
            sum_win_cr / span.clamp(min_span_h, w_h)
        } else if live_win >= 0.1 {
            live_win
        } else {
            sum_win_cr / w_h
        };
        CreditRates {
            live,
            r1,
            r6: hourly(sums[1], 6.0),
            r24: hourly(sums[2], 24.0),
            sustained,
        }
    }
}

#[derive(Clone, Copy)]
struct CreditRates {
    live: f64,
    r1: f64,
    r6: f64,
    r24: f64,
    sustained: f64,
}

fn credits_active(
    base: Option<f64>,
    pending: i128,
    credits: Option<f64>,
    rates: CreditRates,
) -> bool {
    base.is_some_and(|base| codex_exhausted(base, pending))
        && credits.is_some_and(|c| c > 0.0 || rates.live >= 0.1 || rates.r1 >= 0.1)
}

struct CodexLiveState {
    visible_override: Option<(PoolGauge, PendingBalance)>,
    credits_mode: bool,
    credits: Option<f64>,
    rates: CreditRates,
}

fn remaining_pct(base: f64, pending: i128) -> f64 {
    remaining_ubp(base, pending) as f64 / UBP_PER_PCT as f64
}

fn remaining_ubp(base: f64, pending: i128) -> i128 {
    let anchor = (base * UBP_PER_PCT as f64).round() as i128;
    anchor
        .saturating_sub(pending)
        .clamp(0, 100 * i128::from(UBP_PER_PCT))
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

fn rfc3339_ds(tick: i64) -> String {
    DateTime::from_timestamp(
        tick.div_euclid(10),
        tick.rem_euclid(10) as u32 * 100_000_000,
    )
    .map(|v| v.to_rfc3339())
    .unwrap_or_default()
}

fn debit_channel(pool: PoolCode) -> &'static str {
    if pool == PoolCode::Codex {
        "codex"
    } else {
        "agy"
    }
}

impl DebitRow {
    fn from_record(d: &ColumnarDebitRecord, origin: &str, model: &str, is_local: bool) -> Self {
        let t = d.ts_ds as f64 / 10.0;
        Self {
            event_ordinal: d.event_ordinal,
            ts: rfc3339_ds(d.ts_ds),
            t,
            origin_node: origin.to_owned(),
            is_local,
            pool: d.pool,
            channel: debit_channel(d.pool).to_owned(),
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
const MAX_FUTURE_CLOUD_BURSTS: usize = 512;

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

fn insert_burst(bursts: &mut VecDeque<CloudBurst>, burst: CloudBurst) {
    let i = bursts.partition_point(|b| b.t < burst.t);
    bursts.insert(i, burst);
}

fn visible_burst_range(bursts: &VecDeque<CloudBurst>, now: f64) -> std::ops::Range<usize> {
    let end = bursts.partition_point(|b| b.t <= now + MAX_FUTURE_SKEW_SEC);
    end.saturating_sub(MAX_CLOUD_BURSTS)..end
}

fn trim_visible_bursts(bursts: &mut VecDeque<CloudBurst>, now: f64) -> usize {
    let visible = visible_burst_range(bursts, now);
    bursts.drain(..visible.start);
    visible.len()
}

fn retain_burst(
    bursts: &mut VecDeque<CloudBurst>,
    burst: CloudBurst,
    now: f64,
) -> Option<CloudBurst> {
    let end = now + MAX_FUTURE_SKEW_SEC;
    // As the clock advances, previously future windows join the visible budget.
    let visible = trim_visible_bursts(bursts, now);
    let t = burst.t;
    insert_burst(bursts, burst);
    if t <= end {
        return (visible == MAX_CLOUD_BURSTS).then(|| bursts.pop_front().unwrap());
    }
    // Preserve the windows that will become visible first. A rejected
    // insertion must not be restored on a same-tick replacement.
    if bursts.len() - visible > MAX_FUTURE_CLOUD_BURSTS {
        return bursts.pop_back().filter(|old| old.t != t);
    }
    None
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
pub(crate) const BURST: f64 = 8192.0;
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
            let rate = cap / SECONDS_PER_MONTH;
            if !rate.is_finite() || rate <= 0.0 || !b.updated.is_finite() || !b.tokens.is_finite() {
                return 0.0;
            }
            (b.tokens + (now - b.updated).max(0.0) * rate).clamp(0.0, BURST)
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

type AnchorVersionIndex = HashMap<(String, PoolCode, u32, u64), usize>;

enum Relay {
    Disabled,
    Queue,
    Mesh,
}

#[derive(Clone, Debug, Default)]
pub struct OriginDedupState {
    windows: VecDeque<(u32, SeqWindow)>,
    // Exact (incarnation, sequence) -> (ordinal, remaining hops), including
    // zero-hop debits and gaps older than the shared receive window.
    debit_relay_ttl: HashMap<(u32, u64), (u64, u8)>,
    // Sender version and event time can advance independently.
    anchor_versions: [Option<(u32, u64)>; 3],
    // Earliest durable observation of each Codex incarnation, regardless of
    // whether its quota ever wins a tick.
    codex_starts: BTreeMap<u32, i64>,
}

#[derive(Clone, Debug, Default)]
struct SeqWindow {
    pub max_seq: u64,
    pub seen_mask: u128, // bit 0 = max_seq, bit k = max_seq - k
}

impl OriginDedupState {
    fn accept_debit(&mut self, inc: u32, seq: u64) -> bool {
        if self.debit_relay_ttl.contains_key(&(inc, seq)) {
            return false;
        }
        self.check_and_mark(inc, seq)
            || self
                .windows
                .iter()
                .find(|(id, _)| *id == inc)
                .is_none_or(|(_, w)| w.max_seq.saturating_sub(seq) >= 128)
    }

    fn codex_dominated(&self, inc: u32, tick: i64) -> bool {
        use std::ops::Bound::{Excluded, Unbounded};
        self.codex_starts
            .range((Excluded(inc), Unbounded))
            .any(|(_, &first)| first <= tick)
    }

    fn stale_anchor(
        &self,
        pool: PoolCode,
        version: (u32, u64),
        rank: AnchorRank<'_>,
        incumbent: Option<AnchorRank<'_>>,
        retained: &AnchorVersionIndex,
        masked: bool,
    ) -> bool {
        // Invalid legacy records also reserve exactly their original identity.
        if retained.contains_key(&(rank.origin.to_owned(), pool, version.0, version.1)) {
            return true;
        }
        // A future sequence is not a watermark for an earlier observation.
        if pool == PoolCode::Codex || masked {
            return false;
        }
        let Some(last) = self.anchor_versions[pool as usize] else {
            return false;
        };
        if version >= last {
            return version == last;
        }
        let wins_tie = incumbent.is_some_and(|a| rank.tick == a.tick && rank.replaces(a));
        !wins_tie || version.0 < last.0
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
const CODEX_CORRECTION_HORIZON_DS: i64 = 14 * 86400 * 10;
const MAX_CODEX_ROLLBACKS: usize = 512;
const AGY_HOLD_CONFIRM_DS: i64 = 1_200;
const AGY_STALE_HOLD_UBP: i64 = 20_000;
const AGY_FRESH_DROP_UBP: i64 = 15_000;
const AGY_REBOUND_EPS_UBP: i64 = 1_000;
const AGY_HOLD_MAX_DEFER_DS: i64 = 18_000;

#[derive(Default)]
struct PoolBucket {
    // Exact AGY tail inputs; released by the existing 24h bucket eviction.
    token_rows: Vec<(i64, u16, u64, i64)>,
    total: DebitTotals,
    // Only the boundary minutes and the seven-second checkout tail require
    // decisecond precision. Entire interior minutes use one subtotal each.
    times: BTreeMap<i64, DebitTotals>,
}

// Rate retention and calibration have different lifetimes. Keep wire precision
// until the closing tick is known, then retain just one subtotal per model.
#[derive(Clone, Copy, Default, Debug, PartialEq)]
struct LinkedUsage {
    tokens: u128,
    actual_ubp: i64,
}

impl LinkedUsage {
    fn add(&mut self, other: Self) {
        self.tokens += other.tokens;
        self.actual_ubp = self.actual_ubp.saturating_add(other.actual_ubp);
    }
}

impl From<&ColumnarDebitRecord> for LinkedUsage {
    fn from(d: &ColumnarDebitRecord) -> Self {
        Self {
            tokens: d.equiv_out_tokens.into(),
            actual_ubp: d.actual_ubp,
        }
    }
}

#[derive(Default)]
struct CalibrationTokens(BTreeMap<(i64, u16), LinkedUsage>);

impl CalibrationTokens {
    fn add(&mut self, tick: i64, model: u16, amount: LinkedUsage) {
        self.0.entry((tick, model)).or_default().add(amount);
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

    fn close(&mut self, start: i64, end: i64) -> HashMap<u16, LinkedUsage> {
        let mut totals = HashMap::<u16, LinkedUsage>::new();
        while self
            .0
            .first_key_value()
            .is_some_and(|(&(ts, _), _)| ts < end)
        {
            let ((ts, model), amount) = self.0.pop_first().unwrap();
            if ts >= start {
                totals.entry(model).or_default().add(amount);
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
    let usage = |tokens| LinkedUsage {
        tokens,
        actual_ubp: tokens as i64 * 3,
    };
    for ts in [
        opening_min - 1,
        opening_min,
        start,
        limit - 1,
        limit,
        limit + 1,
        200_000,
    ] {
        tokens.add(ts, 1, usage(10));
    }
    tokens.prune(300, Some(start));
    assert_eq!(tokens.0.keys().next(), Some(&(opening_min, 1)));
    assert_eq!(tokens.close(start, limit), HashMap::from([(1, usage(20))]));
    assert_eq!(
        tokens.0,
        BTreeMap::from([
            ((limit, 1), usage(10)),
            ((limit + 1, 1), usage(10)),
            ((200_000, 1), usage(10))
        ])
    );
    tokens.prune(300, Some(200_000));
    assert_eq!(tokens.0, BTreeMap::from([((200_000, 1), usage(10))]));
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
        let dwelled = tick.saturating_sub(pend.first_seen_ds) >= AGY_HOLD_CONFIRM_DS;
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

// Preserve the opening as well as the delta. A replacement at a closing
// tick needs the preceding window, even when the reset watermark changed.
struct CodexRollback {
    tick: i64,
    previous: Option<(f64, f64, i64)>,
    awaiting_reset: bool,
    fit: WindowRollback,
}

struct SameTickCalRollback {
    superseded: HashSet<String>,
    anchor_ts_ds: i64,
    previous: Option<(f64, f64, i64)>,
    prev_awaiting_reset: bool,
    prev_pending_agy_drop: Option<PendingAgyDrop>,
    // Keep exact totals for reopening an unsettled window, separate from the
    // immutable inputs used for every calibration at this tick.
    reopen_tokens: HashMap<u16, LinkedUsage>,
    window_model_ktok: HashMap<String, f64>,
    window_linked_actual_ubp: i64,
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

#[derive(Clone, Copy)]
struct CachedOfficialStep {
    // Index, not an address: appends may reallocate; replacement clears the cache.
    source: usize,
    ts_sec: f64,
    rem_pct: f64,
    reset_ts_sec: i64,
    cycle_base: i64,
    floor: Option<CodexFloor>,
}

// All winners borrow elements of the same contiguous input slice.
fn anchor_index(anchors: &[AnchorRecord], anchor: &AnchorRecord) -> usize {
    let source =
        (std::ptr::from_ref(anchor).addr() - anchors.as_ptr().addr()) / size_of::<AnchorRecord>();
    debug_assert!(std::ptr::eq(&anchors[source], anchor));
    source
}

struct CachedOfficialSteps {
    pace: pace::Series,
    incarnations: HashMap<String, Option<u32>>,
    low_water: f64,
    agy_tip: Option<AnchorRecord>,
    steps: Arc<Vec<CachedOfficialStep>>,
    // Bound the input set, including ties and rejected votes. Check both
    // endpoints with the pool's original skew predicate even on clock rollback.
    last_included_ts: Option<f64>,
    next_future_ts: Option<f64>,
}

impl CachedOfficialSteps {
    fn matches(&self, pool: PoolCode, now: f64) -> bool {
        let visible = |ts: f64| {
            if pool == PoolCode::Codex {
                deciseconds(ts) <= skew_end_ds(now)
            } else {
                ts <= now + MAX_FUTURE_SKEW_SEC
            }
        };
        self.last_included_ts.is_none_or(visible) && !self.next_future_ts.is_some_and(visible)
    }

    fn repair_codex_tail(&mut self, index: &RecoveryIndex, anchors: &[AnchorRecord]) -> bool {
        let Some(limit) = index.sealed_before else {
            return false;
        };
        if self.next_future_ts.is_some() {
            return false;
        }
        let Some(steps) = Arc::get_mut(&mut self.steps) else {
            return false;
        };
        let prefix = steps.partition_point(|s| s.floor.unwrap().latest_ds < limit);
        steps.truncate(prefix);
        self.incarnations.clone_from(&index.incarnations);
        for (floor, anchor) in resolve_tail(index, anchors, i64::MAX, &mut self.incarnations) {
            steps.push(CachedOfficialStep {
                source: anchor_index(anchors, anchor),
                ts_sec: floor.latest_ds as f64 / 10.,
                rem_pct: floor.rem_pct,
                reset_ts_sec: anchor.reset_ts_sec,
                cycle_base: floor.cycle_base,
                floor: Some(floor),
            });
        }
        let ts = anchors.last().unwrap().ts_sec;
        self.last_included_ts = Some(self.last_included_ts.map_or(ts, |last| last.max(ts)));
        true
    }

    // Strictly later ticks cannot change a prior winner. Keep the incarnation
    // cutoff even for rejected votes. Ties, clock skew and shared snapshots
    // fall back to full resolution with the original visibility predicate.
    fn try_append(&mut self, anchor: &AnchorRecord, source: usize) -> bool {
        let tick = deciseconds(anchor.ts_sec);
        if self.next_future_ts.is_some()
            || self
                .last_included_ts
                .is_some_and(|last| deciseconds(last) >= tick)
        {
            return false;
        }
        let Some(steps) = Arc::get_mut(&mut self.steps) else {
            return false;
        };
        self.last_included_ts = Some(anchor.ts_sec);
        let (cycle_base, floor) = if anchor.pool == PoolCode::Codex {
            let prev = steps.last().and_then(|s| s.floor);
            let Some((floor, _)) =
                resolve_ordered_codex(&[anchor], prev, &mut self.incarnations).pop()
            else {
                return true;
            };
            (floor.cycle_base, Some(floor))
        } else {
            if steps.is_empty() {
                self.low_water = anchor.rem_pct;
            }
            let transition = cycle_transition(
                steps.last().map_or(0, |s| s.cycle_base),
                self.low_water,
                false,
                anchor,
            );
            self.pace.extend(std::iter::once(pace::Reading {
                t: anchor.ts_sec,
                week: anchor.rem_pct,
                short: anchor
                    .window_5h_pct
                    .filter(|_| anchor.pool == PoolCode::Gemini),
                reset: transition.new_cycle,
            }));
            if transition.new_cycle || anchor.rem_pct < self.low_water {
                self.low_water = anchor.rem_pct;
            }
            self.agy_tip = Some(anchor.clone());
            (transition.base, None)
        };
        steps.push(CachedOfficialStep {
            source,
            ts_sec: floor.map_or(anchor.ts_sec, |f| f.latest_ds as f64 / 10.),
            rem_pct: floor.map_or(anchor.rem_pct, |f| f.rem_pct),
            reset_ts_sec: anchor.reset_ts_sec,
            cycle_base,
            floor,
        });
        true
    }
}

// Random process seed plus a monotonic counter. Stay exactly representable
// through the desktop's JavaScript bridge, including on rapid restarts.
fn next_daemon_gen() -> u64 {
    use std::sync::{
        atomic::{AtomicU64, Ordering},
        OnceLock,
    };
    static NEXT: OnceLock<AtomicU64> = OnceLock::new();
    let next = NEXT.get_or_init(|| AtomicU64::new(rand::random::<u64>() >> 11));
    1 + next.fetch_add(1, Ordering::Relaxed) % ((1 << 53) - 1)
}

pub struct NodeState {
    pub(crate) events: crate::diagnostics::EventRing,
    live_events_enabled: bool,
    pub daemon_gen: u64,
    pub shutting_down: bool,
    pub last_compaction_attempt: Option<tokio::time::Instant>,
    pub compactions: Arc<crate::storage::CompactionTracker>,
    pub probe_generation: u64,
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
    codex_credits: CodexCredits,
    // Count admitted inputs, even when a correction moves the visible tip back.
    pub codex_state_rev: u64,
    pub(crate) ws_anchors: [Option<MeshEnvelope>; 3],
    pub(crate) published_curves: BTreeMap<String, MeshEnvelope>,
    pub(crate) published_flights: Option<MeshEnvelope>,
    pub reset_radar: Arc<crate::reset_radar::ResetRadarService>,
    pub config: NodeConfig,
    pub interner: StringInterner,
    pub fitter: ConsensusFitter,
    calibration_revision: u64,
    projected: Mutex<Option<Box<ProjectedCalibration>>>,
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
    codex_calibration_awaiting_reset: bool,
    // Arrival ordinal when each resolved tick first entered calibration.
    // Reconstructed in WAL order, including withdrawals and promotions.
    codex_cal_cutoff: HashMap<i64, u64>,
    pending_agy_drop: [Option<PendingAgyDrop>; 3],
    // Future AGY polls stay durable without consuming the open dwell or
    // training the current price. Replay this suffix in observation order.
    agy_deferred_from: [Option<f64>; 3],
    calibration_tokens: [CalibrationTokens; 3],
    last_same_tick_cal: [Option<SameTickCalRollback>; 3],
    // Bound reversible changes by count so peer clocks cannot retire local evidence.
    codex_cycle_fits: VecDeque<CodexRollback>,
    codex_retired_through: Option<i64>,
    // Earliest winner skipped at capacity. Its debit cutoff is frozen in
    // codex_cal_cutoff even while the rollback deque must remain untouched.
    codex_skipped_from: Option<i64>,
    // Rebuilt in ordinal order, including debits that have already been archived.
    anchor_boundaries: HashSet<u64>,
    pub local_flights: Vec<ActiveFlight>,
    last_flight_snapshot: f64,
    pub remote_flights: HashMap<String, Vec<ActiveFlight>>,
    pub debits: VecDeque<DebitRow>,
    /// Full uncompacted debit records for transactional compaction
    pub uncompacted_debits: Vec<ColumnarDebitRecord>,
    /// Persisted anchors retained for atomic WAL rewrite during compaction
    pub(crate) persisted_anchors: Vec<AnchorRecord>,
    official_steps_cache: [Mutex<Option<Arc<CachedOfficialSteps>>>; 3],
    anchor_version_index: AnchorVersionIndex,
    // Includes dormant votes beyond the live tip. Compaction retains every vote.
    max_codex_vote_ds: Option<i64>,
    // The live checkpoint retains vote indices only. Debit recovery always
    // uses the current archive and WAL, never the startup debit index.
    live_replay: Arc<RecoveryIndex>,
    // Skip WAL and archive scans on ordinary live broadcasts.
    max_debit_ds: Option<i64>,
    pub series: VecDeque<Arc<Value>>,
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
            events: Default::default(),
            live_events_enabled: false,
            reset_radar: Arc::new(crate::reset_radar::ResetRadarService::new(&config)),
            config,
            interner,
            fitter: ConsensusFitter::default(),
            calibration_revision: 0,
            projected: Mutex::default(),
            compactions: store.compactions.clone(),
            store,
            shutting_down: false,
            probe_generation: 1,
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
            codex_credits: CodexCredits::default(),
            daemon_gen: next_daemon_gen(),
            codex_state_rev: 0,
            ws_anchors: Default::default(),
            published_curves: BTreeMap::new(),
            published_flights: None,
            incarnation: 0,
            seq_counter: 0,
            dedup_table: HashMap::new(),
            node_watermarks: HashMap::new(),
            calibration: [None; 3],
            codex_calibration_awaiting_reset: false,
            codex_cal_cutoff: HashMap::new(),
            pending_agy_drop: [None; 3],
            agy_deferred_from: [None; 3],
            calibration_tokens: Default::default(),
            last_same_tick_cal: Default::default(),
            codex_cycle_fits: VecDeque::new(),
            codex_retired_through: None,
            codex_skipped_from: None,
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
            last_compaction_attempt: None,
            uncompacted_debits: Vec::with_capacity(1024),
            persisted_anchors: Vec::with_capacity(256),
            official_steps_cache: Default::default(),
            anchor_version_index: HashMap::new(),
            max_codex_vote_ds: None,
            live_replay: Default::default(),
            max_debit_ds: None,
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
        let cap_bytes = stats.monthly_cap_mb * MB;
        if cap_bytes == 0.0 {
            return f64::INFINITY;
        }
        let used = stats.monthly_actual_mb * MB;
        if !cap_bytes.is_finite()
            || cap_bytes < 0.0
            || !used.is_finite()
            || used < 0.0
            || !now.is_finite()
        {
            return 0.0;
        }
        let remaining = (cap_bytes - used).max(0.0);
        if stats.budget_tier != BudgetTier::HardCap {
            return remaining;
        }
        let balance = self
            .traffic
            .links
            .get(id)
            .map_or(BURST, |row| row.balance(now, cap_bytes));
        remaining.min(balance)
    }

    // A transient token shortage can be retried. An exhausted monthly
    // allowance cannot be replenished by waiting for the bucket.
    pub(crate) fn tx_retry_delay(
        &self,
        id: &str,
        now: f64,
        bytes: u64,
    ) -> Option<std::time::Duration> {
        use std::time::Duration;
        let stats = self.link_stats.get(id)?;
        let cap_bytes = stats.monthly_cap_mb * MB;
        let used = stats.monthly_actual_mb * MB;
        let rate = cap_bytes / SECONDS_PER_MONTH;
        if !cap_bytes.is_finite()
            || rate <= 0.0
            || !used.is_finite()
            || used < 0.0
            || !now.is_finite()
        {
            return Some(Duration::from_secs(30));
        }
        if bytes as f64 > BURST || cap_bytes - used < bytes as f64 {
            return None;
        }
        let missing = bytes as f64 - self.available_tx(id, now);
        let seconds = missing / rate;
        if !seconds.is_finite() || seconds <= 0.0 {
            return Some(Duration::from_secs(30));
        }
        Some(Duration::from_secs_f64(seconds.clamp(0.001, 30.0)))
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
        self.calibration_revision = self.calibration_revision.wrapping_add(1);
        // A late replacement must not resurrect evidence from before a peer update.
        for last in self.last_same_tick_cal.iter_mut().flatten() {
            last.fit.forget_evidence(model);
        }
        for entry in &mut self.codex_cycle_fits {
            entry.fit.forget_evidence(model);
        }
        true
    }

    pub(crate) fn event(
        &self,
        kind: &'static str,
        pool: Option<&'static str>,
        origin: &str,
        summary: &str,
        detail: Value,
    ) {
        if self.live_events_enabled {
            self.events.push(kind, pool, origin, summary, detail);
        }
    }

    pub(crate) fn ratio_rebuild(&self, now: f64) -> Option<crate::credits_ratio::Rebuild> {
        let ratio = &self.codex_credits.ratio;
        if !ratio.has_drop() && !self.has_deferred_calibration(now) {
            return None;
        }
        ratio.capture(self, &self.projected_calibration(now).0, now)
    }

    pub(crate) fn publish_ratio(&self, now: f64, mut output: crate::credits_ratio::Rebuilt) {
        if let Some(view) = output.calibration.take() {
            if !view.matches(self, now) {
                return;
            }
            *self.projected.lock().unwrap() = Some(view);
        }
        self.codex_credits
            .ratio
            .publish(self, &self.projected_calibration(now).0, now, output);
    }

    pub(crate) fn cached_credit_summary(&self) -> Value {
        self.codex_credits.ratio.cached_summary()
    }

    pub fn recover(&mut self) -> std::io::Result<()> {
        self.live_events_enabled = false;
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
        // A formerly future winner may already be eligible at restart. Defer
        // it if an earlier, non-tombstoned observation follows it in the WAL.
        let mut earliest = [f64::INFINITY; 3];
        let mut inversion = [None; 3];
        let mut index = RecoveryIndex::default();
        let mut earliest_vote = i64::MAX;
        let mut limits = Vec::new();
        for ev in ordered_events.iter().rev() {
            if let WalEvent::Anchor(a) = ev {
                if a.is_codex_vote() {
                    earliest_vote = earliest_vote.min(deciseconds(a.ts_sec));
                    limits.push(earliest_vote);
                } else if a.pool != PoolCode::Codex && a.eligible() {
                    let idx = a.pool as usize;
                    if a.ts_sec > earliest[idx] {
                        inversion[idx] = Some(a.event_ordinal);
                    }
                    earliest[idx] = earliest[idx].min(a.ts_sec);
                }
            }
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
                WalEvent::Anchor(mut a) => {
                    a.floor_only |= a.deferred;
                    // Remember each legacy version for exact deduplication
                    // without announcing a restart or casting a vote.
                    if !a.ts_sec.is_finite() || a.wire_values().is_none() {
                        self.retain_anchor(&a);
                        continue;
                    }
                    if a.pool == PoolCode::Codex && !a.is_codex_vote() {
                        a.reset_ts_sec = a.reset_ts_sec.max(0);
                        if let Some(version) = a.source_version {
                            let origin = self.dedup_table.entry(a.origin_node.clone()).or_default();
                            let floor = &mut origin.anchor_versions[a.pool as usize];
                            *floor = (*floor).max(Some(version));
                        }
                        self.retain_anchor(&a);
                        continue;
                    }
                    if let Some(version) = a
                        .source_version
                        .filter(|_| a.origin_node != self.config.node_id)
                    {
                        self.restore_remote_version(a.origin_node.clone(), version);
                    }
                    let idx = a.pool as usize;
                    if inversion[idx] == Some(a.event_ordinal) {
                        self.defer_agy(&a);
                    }
                    let now = if a.origin_node == self.config.node_id {
                        crate::now_unix()
                    } else {
                        self.boot_unix
                    };
                    if a.pool == PoolCode::Codex {
                        let tick = deciseconds(a.ts_sec);
                        let limit = limits.pop().expect("indexed Codex vote");
                        if self.max_codex_vote_ds.is_some_and(|t| tick <= t) {
                            // Keep the provisional calibration and the current tip
                            // replayable even if all later votes were dormant.
                            let tip = self.pending_balance[idx]
                                .codex_floor
                                .map_or(tick, |f| f.latest_ds);
                            let cal = self.last_same_tick_cal[idx]
                                .as_ref()
                                .map_or(tick, |l| l.anchor_ts_ds);
                            index.seal_before(&self.persisted_anchors, limit.min(tip).min(cal));
                        }
                        self.record_anchor_indexed(a, false, false, now, Some(&index));
                    } else {
                        self.record_anchor_at(a, false, false, now);
                    }
                }
                WalEvent::Debit(d) | WalEvent::Archived(d) => {
                    if let Some(version) = d.source_version {
                        if let Some(origin) = self
                            .interner
                            .node_name(d.origin_id)
                            .filter(|&name| name != self.config.node_id)
                            .map(str::to_owned)
                        {
                            self.restore_remote_version(origin, version);
                        }
                    }
                    self.observe_debit(&d);
                    // replay_all_ordered already deduplicated archive/WAL overlap.
                    // Index only admitted rows, never the future WAL suffix.
                    if d.pool == PoolCode::Codex {
                        index.debits.insert((d.ts_ds, d.event_ordinal), d.clone());
                    }
                    if !archived {
                        self.uncompacted_debits.push(d);
                    }
                }
            }
        }
        index.debits.clear();
        self.live_replay = Arc::new(index);
        self.prune_rates(self.boot_unix);
        self.live_events_enabled = true;
        Ok(())
    }

    pub fn prune_rates(&mut self, now: f64) {
        self.reconcile_deferred(now);
        for bursts in &mut self.cloud_bursts {
            trim_visible_bursts(bursts, now);
        }
        self.codex_credits.prune_drops(now);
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
        // Replay the latest local publications with their original versions.
        if env.origin_name == self.config.node_id {
            match &env.payload {
                WirePayload::CurveCrdt { model_name, .. } => {
                    self.published_curves
                        .insert(model_name.clone(), env.clone());
                }
                WirePayload::FlightDelta { .. } => self.published_flights = Some(env.clone()),
                _ => {}
            }
        }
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
        self.calibration_revision = self.calibration_revision.wrapping_add(1);
        self.codex_credits.ratio.observe_debit(d);
        self.max_debit_ds = self.max_debit_ds.max(Some(d.ts_ds));
        let Some(model) = self.interner.model_name(d.model_id).map(str::to_owned) else {
            return;
        };
        let Some(origin) = self.interner.node_name(d.origin_id).map(str::to_owned) else {
            return;
        };
        if let Some(version) = d.source_version.filter(|_| origin != self.config.node_id) {
            self.dedup_table
                .entry(origin.clone())
                .or_default()
                .debit_relay_ttl
                .insert(version, (d.event_ordinal, d.relay_ttl.unwrap_or(0)));
        }
        self.fitter
            .observe_step_and_record_residual(&origin, &model, d);
        self.apply_debit_to_ram(d, &origin, &model);
    }

    pub fn record_debit(
        &mut self,
        origin: &str,
        model: &str,
        mut rec: ColumnarDebitRecord,
    ) -> Option<&ColumnarDebitRecord> {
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
        self.uncompacted_debits.last()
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
        self.reconcile_deferred(now_u);
        let max_ds = if pool == PoolCode::Codex {
            900.0
        } else {
            1200.0
        };
        let elapsed_ds = (elapsed_sec * 10.0).round().clamp(15.0, max_ds) as u32;
        let (actual_ubp, pred_ubp) = {
            self.fitter.get_or_create(model, pool);
            let fitter = self.effective_fitter_at(now_u);
            let prof = &fitter.profiles[model];
            (
                if pool == PoolCode::Codex {
                    prof.estimate_ubp_from_tokens(equiv_out_tokens)
                } else {
                    crate::fitting::ModelFitProfile::estimate_with_kappa(
                        fitter.price(prof, &self.config.node_id).kappa,
                        equiv_out_tokens,
                    )
                }
                .max(1),
                fitter.predict_step_ubp(model, pool, elapsed_ds),
            )
        };
        let self_node = self.config.node_id.clone();
        let pf_u16 = prefill_share_permille.clamp(150, 920) as u16;
        let ts_ds = deciseconds(now_u);
        let seq = self.next_seq();
        let inc = self.incarnation;
        let Some(debit) = self.record_debit(
            &self_node,
            model,
            ColumnarDebitRecord {
                relay_ttl: None,
                source_version: Some((inc, seq)),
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
        let env =
            MeshEnvelope::from_debit(debit, &self_node, model, 4).expect("versioned local debit");
        self.push_outbound(env);
    }

    pub fn apply_debit_to_ram(&mut self, debit: &ColumnarDebitRecord, origin: &str, model: &str) {
        let ts = debit.ts_ds;
        let t = ts as f64 / 10.0;
        let pool = debit.pool;
        let actual_ubp = debit.actual_ubp;
        let is_local = origin == self.config.node_id;
        if self.live_events_enabled {
            self.event(
                "debit",
                Some(pool.as_str()),
                if is_local { "local" } else { "peer" },
                "Recorded debit",
                json!({"actual_ubp": actual_ubp}),
            );
        }
        let idx = pool as usize;
        let bucket = self.rolling[idx]
            .entry(ts.div_euclid(MINUTE_DS))
            .or_default();
        if pool != PoolCode::Codex {
            bucket
                .token_rows
                .push((ts, debit.model_id, debit.equiv_out_tokens, actual_ubp));
        }
        bucket.total.add(is_local, actual_ubp);
        bucket
            .times
            .entry(ts)
            .or_default()
            .add(is_local, actual_ubp);
        self.calibration_run().observe_calibration_tokens(debit);
        if pool == PoolCode::Codex {
            self.codex_state_rev = self.codex_state_rev.saturating_add(1);
        }
        if pool == PoolCode::Claude {
            self.note_claude_activity();
        }
        self.pending_balance[idx].debit(&mut self.pools[idx], ts, actual_ubp);
        self.calibration_run()
            .apply_delayed_cloud_debit(idx, ts, actual_ubp);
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

    /// Every accepted reading advances the lease and is durable, even after a debit at the same balance.
    /// Returns `true` if the anchor was accepted and applied.
    pub fn record_anchor(&mut self, anchor: AnchorRecord, broadcast: bool, persist: bool) -> bool {
        // Local probes are timestamped at collection, before any lock wait.
        let now = if broadcast
            && anchor.pool != PoolCode::Codex
            && anchor.origin_node == self.config.node_id
        {
            anchor.ts_sec
        } else {
            crate::now_unix()
        };
        self.record_anchor_at(anchor, broadcast, persist, now)
    }

    // Seal only ticks strictly older than the correction, current tip and
    // provisional calibration. The ten-second margin amortizes short bursts
    // of out-of-order polls. It is not an admission or retention cutoff.
    fn live_vote_index(&mut self, tick: i64) -> Option<Arc<RecoveryIndex>> {
        let max = self.max_codex_vote_ds?;
        let late = tick <= max;
        if !late && self.persisted_anchors.len() - self.live_replay.scanned < 256 {
            return None;
        }
        let idx = PoolCode::Codex as usize;
        let tip = self.pending_balance[idx].codex_floor?.latest_ds;
        let cal = self.last_same_tick_cal[idx]
            .as_ref()
            .map_or(tip, |c| c.anchor_ts_ds);
        let required = tick.min(tip).min(cal);
        if self.live_replay.sealed_before.is_some_and(|t| t > required) {
            // An older correction needs the original unsealed input.
            self.live_replay = Default::default();
        }
        let index = Arc::get_mut(&mut self.live_replay)?;
        let limit = required.min(max.saturating_sub(100));
        if index.sealed_before.is_none_or(|t| t < limit) {
            index.seal_before(&self.persisted_anchors, limit);
        }
        late.then(|| Arc::clone(&self.live_replay))
    }

    fn record_anchor_at(
        &mut self,
        anchor: AnchorRecord,
        broadcast: bool,
        persist: bool,
        now_u: f64,
    ) -> bool {
        let pool = anchor.pool;
        let source = if anchor.origin_node == self.config.node_id {
            "local"
        } else {
            "peer"
        };
        let before = self.codex_credits.floor;
        let rem = anchor.rem_pct;
        let ts = if pool == PoolCode::Codex {
            deciseconds(anchor.ts_sec) as f64 / 10.
        } else {
            anchor.ts_sec
        };
        let prior = &self.pools[pool as usize];
        let previous = (
            prior.last_anchor_ts,
            prior.last_rank_rem_pct,
            prior.reset_ts_sec,
        );
        let replay = if persist && pool == PoolCode::Codex {
            self.live_vote_index(deciseconds(anchor.ts_sec))
        } else {
            None
        };
        let accepted =
            self.record_anchor_indexed(anchor, broadcast, persist, now_u, replay.as_deref());
        if accepted && self.live_events_enabled {
            // Replayed, deferred and losing peer votes must never verify a forecast.
            let current = &self.pools[pool as usize];
            if persist
                && ts > previous.0
                && ts == current.last_anchor_ts
                && ts <= now_u + MAX_FUTURE_SKEW_SEC
                && previous
                    .1
                    .zip(current.last_rank_rem_pct)
                    .is_some_and(|(old, new)| {
                        new - old >= 5.0
                            || (previous.2 > 0
                                && current.reset_ts_sec.saturating_sub(previous.2) >= 1800)
                    })
            {
                self.reset_radar
                    .on_pool_reset_observed(pool.as_str(), ts as i64);
            }
            self.event(
                "anchor",
                Some(pool.as_str()),
                source,
                "Accepted quota anchor",
                json!({"remaining_pct": rem}),
            );
            if let Some(burst) = self.cloud_bursts[pool as usize]
                .back()
                .filter(|b| b.t == ts)
            {
                self.event(
                    "cloud_burst",
                    Some(pool.as_str()),
                    source,
                    "Detected unlinked usage",
                    json!({"delta_pct":burst.delta_pct}),
                );
            }
            if pool == PoolCode::Codex {
                if let (Some(old), Some(new)) = (before, self.codex_credits.floor) {
                    if new.balance_x100 < old.balance_x100 {
                        self.event(
                            "credits_drop",
                            Some(pool.as_str()),
                            source,
                            "Codex credits decreased",
                            json!({"drop_x100":old.balance_x100 - new.balance_x100}),
                        );
                    }
                }
            }
        }
        accepted
    }

    fn record_anchor_indexed(
        &mut self,
        mut anchor: AnchorRecord,
        broadcast: bool,
        persist: bool,
        now_u: f64,
        recovery: Option<&RecoveryIndex>,
    ) -> bool {
        self.calibration_revision = self.calibration_revision.wrapping_add(1);
        if anchor.reset_ts_sec < 0 {
            anchor.reset_time = None;
        }
        anchor.reset_ts_sec = anchor.reset_ts_sec.max(0);
        if self.shutting_down || (persist && !self.store.writable()) {
            return false;
        }
        let idx = anchor.pool as usize;
        // Normalize optional credits only on new observations. Persisted
        // legacy values must keep their original identity and stay inert.
        if persist && anchor.pool == PoolCode::Codex {
            anchor.credits = anchor.credits.filter(|c| c.is_finite() && *c >= 0.);
        }
        if !anchor.ts_sec.is_finite() || anchor.wire_values().is_none() {
            return false;
        }
        if anchor.pool == PoolCode::Codex {
            if persist {
                self.reconcile_deferred(now_u);
            }
            if !anchor.is_codex_vote() {
                return false;
            }
            anchor.rem_pct = codex_wire_pct(anchor.rem_pct);
            anchor.window_5h_pct = anchor.window_5h_pct.map(codex_wire_pct);
            anchor.server_rem_int = Some(anchor.rem_pct.round());
        }
        let local_poll = broadcast && anchor.origin_node == self.config.node_id;
        if local_poll {
            // Reserve no sequence for duplicate polls. Zero ranks below every
            // assigned version within this incarnation.
            anchor.source_version = Some((self.incarnation, 0));
        }
        // Even an identical old poll can bracket a later correction.
        let anchor_ds = deciseconds(anchor.ts_sec);
        let rank = anchor.rank();
        let codex = anchor.pool == PoolCode::Codex;
        if !codex && persist && self.agy_deferred_from[idx].is_some() {
            self.reconcile_agy(anchor.pool, now_u);
        }
        let masked = !codex
            && (self.pools[idx].last_anchor_ts > now_u + MAX_FUTURE_SKEW_SEC
                || (!persist && self.agy_deferred_from[idx].is_some()))
            && anchor.ts_sec < self.pools[idx].last_anchor_ts;
        // Two future samples can arrive in reverse order. Compare the earlier
        // one with its own prefix, never with a later future sequence.
        let visible = (masked && persist).then(|| {
            self.cached_steps(anchor.pool, now_u.max(anchor.ts_sec - MAX_FUTURE_SKEW_SEC))
        });
        let current = match &visible {
            Some(cache) => cache.agy_tip.as_ref().map(AnchorRecord::rank),
            None => self.pools[idx].rank(),
        };
        let dominated = codex
            && anchor.source_version.is_some_and(|(inc, _)| {
                self.dedup_table
                    .get(&anchor.origin_node)
                    .is_some_and(|origin| origin.codex_dominated(inc, anchor_ds))
            });
        let mut previous_floor = self.pending_balance[idx].codex_floor;
        let mut incumbent = current;
        // For an append the live floor already represents the whole prefix.
        // For a correction, recover both the prefix and the old winner.
        if codex && !dominated && current.is_some_and(|a| anchor_ds <= a.tick) {
            let timeline = resolve_replay(recovery, &self.persisted_anchors, anchor_ds);
            previous_floor = timeline
                .iter()
                .rev()
                .find(|(f, _)| f.latest_ds < anchor_ds)
                .map(|(f, _)| *f)
                .or_else(|| recovery.and_then(|r| r.floor));
            incumbent = timeline
                .last()
                .filter(|(f, _)| f.latest_ds == anchor_ds)
                .map(|(_, a)| a.rank());
        }
        let stale_cycle = codex && previous_floor.is_some_and(|f| f.rejects(&anchor));
        let contender = !anchor.floor_only
            && !stale_cycle
            && incumbent.is_some_and(|last| {
                if codex {
                    rank.contender(last)
                } else {
                    last.tick == rank.tick
                        && last.origin != rank.origin
                        && last.incarnation.is_some()
                }
            });
        let remote_version = anchor
            .source_version
            .filter(|_| !local_poll && anchor.origin_node != self.config.node_id);
        if let Some(version) = remote_version {
            let origin = self
                .dedup_table
                .entry(anchor.origin_node.clone())
                .or_default();
            if persist
                && origin.stale_anchor(
                    anchor.pool,
                    version,
                    rank,
                    incumbent,
                    &self.anchor_version_index,
                    masked,
                )
            {
                return false;
            }
            origin.anchor_versions[idx] = origin.anchor_versions[idx].max(Some(version));
        }
        if dominated {
            // The newer incarnation may have exhausted its hops here. Keep
            // this vote available to peers without touching local estimates.
            if !persist {
                self.retain_anchor(&anchor);
            } else if remote_version.is_some() {
                self.persist_anchor(&mut anchor);
            }
            return false;
        }

        let wins_tie = !stale_cycle
            && incumbent.is_some_and(|last| anchor_ds == last.tick && rank.replaces(last));
        let loses =
            stale_cycle || anchor.floor_only || incumbent.is_some_and(|last| !rank.replaces(last));
        let dormant = loses && !anchor.floor_only && (stale_cycle || contender);
        // A newer incarnation can withdraw a winning vote even when another
        // origin then wins. Resolve the tie again with all retained votes.
        let restart = incumbent.is_some_and(|last| {
            last.tick == anchor_ds
                && last.origin == rank.origin
                && last.incarnation < rank.incarnation
        });
        // Even a poll beyond the visible tip can change the eligibility of
        // a dormant suffix without changing the cycle deadline.
        let rebuild = codex
            && (restart
                || self
                    .max_codex_vote_ds
                    .is_some_and(|max_ds| max_ds > anchor_ds));
        let replacement = if !codex && restart && wins_tie {
            history_winners(self.persisted_anchors.iter().filter(|a| {
                a.pool == anchor.pool
                    && deciseconds(a.ts_sec) == anchor_ds
                    && a.origin_node != rank.origin
            }))
            .into_iter()
            .find(|w| w.anchor.rank() > rank)
            .map(|w| w.anchor.clone())
        } else {
            None
        };
        let reissued = !rebuild
            && wins_tie
            && !local_poll
            && anchor.source_version.is_some()
            && current.is_some_and(|mut last| {
                last.incarnation = rank.incarnation;
                last.seq = rank.seq;
                last == rank
                    && self.pools[idx].window_5h_pct == anchor.window_5h_pct
                    && self.pools[idx].reset_time == anchor.reset_time
                    && self.pools[idx].server_rem_int == anchor.server_rem_int
            });
        if anchor.pool == PoolCode::Claude
            && (anchor.rem_pct < 99.99
                || anchor.window_5h_pct.is_some_and(|p| p < 99.99)
                || anchor.reset_ts_sec != 0
                || anchor.reset_time.as_deref().is_some_and(|t| !t.is_empty()))
        {
            self.note_claude_activity();
        }
        // Keep the internal future winner intact. Visible reads resolve this
        // prefix, including ties, until the future sample becomes eligible.
        if masked && persist && (!loses || dormant) {
            if local_poll {
                anchor.source_version = Some((self.incarnation, self.next_seq()));
            }
            self.persist_anchor(&mut anchor);
            self.anchor_boundaries.insert(anchor.event_ordinal);
            if anchor.ts_sec > now_u + MAX_FUTURE_SKEW_SEC {
                self.defer_agy(&anchor);
            } else if !loses {
                // The future suffix has never consumed the visible opening.
                // Settle current polls normally without displacing the raw tip.
                let winner = replacement.as_ref().unwrap_or(&anchor);
                self.calibrate_anchor(winner, anchor_ds, None, true, now_u);
            }
            if local_poll {
                if let Some(env) = self.anchor_envelope(anchor) {
                    self.push_outbound(env);
                }
            }
            return !loses;
        }
        if masked && !persist {
            self.retain_anchor(&anchor);
            self.anchor_boundaries.insert(anchor.event_ordinal);
            if anchor.eligible() {
                self.defer_agy(&anchor);
            }
            return false;
        }
        if !persist {
            // Replay the stored eligibility flags. A different arrival prefix
            // during compaction must never turn a contender into a tombstone.
            self.retain_anchor(&anchor);
        } else if rebuild || loses || replacement.is_some() {
            if !dormant && loses && !rebuild {
                if remote_version.is_some() {
                    // Even a losing Codex poll is replayable incarnation evidence.
                    anchor.floor_only = !codex;
                    self.persist_anchor(&mut anchor);
                }
                return false;
            }
            if local_poll {
                anchor.source_version = Some((self.incarnation, self.next_seq()));
            }
            self.persist_anchor(&mut anchor);
        }
        if rebuild || loses {
            let changed = rebuild && self.rebuild_codex_floor(&anchor, persist, now_u, recovery);
            // A peer may never see our winner. Publish each admitted local
            // vote once, independently of the resolved gauge and its cache.
            if persist && local_poll && codex {
                if let Some(env) = self.anchor_envelope(anchor) {
                    self.push_outbound(env);
                }
            }
            return changed;
        }
        let promoted = replacement.is_some();
        if let Some(winner) = replacement {
            anchor = winner;
        }
        if reissued {
            self.pools[idx].last_source_version = anchor.source_version;
            if persist {
                self.persist_anchor(&mut anchor);
            }
            self.cache_anchor(anchor, false);
            return false;
        }
        if persist && anchor.pool == PoolCode::Claude {
            self.observe_claude_cycle(anchor.reset_ts_sec, crate::now_unix());
        }
        let calibration_boundary = if !codex
            && (anchor.ts_sec > now_u + MAX_FUTURE_SKEW_SEC
                || self.agy_deferred_from[idx].is_some())
        {
            self.defer_agy(&anchor);
            true
        } else {
            self.calibrate_anchor(&anchor, anchor_ds, previous_floor, persist, now_u)
        };
        if anchor.pool == PoolCode::Codex {
            self.codex_credits.anchor(anchor_ds, &anchor);
            self.codex_credits
                .prune_drops(now_u.min(anchor_ds as f64 / 10.));
        }

        if local_poll && !promoted {
            anchor.source_version = Some((self.incarnation, self.next_seq()));
        }
        let pending = &mut self.pending_balance[idx];
        // Retained plateau debits must not pin every idle poll in compaction.
        let since = pending.codex_floor.map_or(i64::MIN, |f| f.latest_ds);
        let covers_debits = pending.by_time.range(since..=anchor_ds).next().is_some();
        let base = pending.anchor(&anchor, anchor_ds);
        // Apply the entire winning sample, including absent fields. A loser
        // arriving first must not supply metadata to the winner.
        self.pools[idx] = PoolGauge::from_anchor(&anchor, base, pending.effective_pending());

        if persist && !promoted {
            self.persist_anchor(&mut anchor);
        }
        if codex {
            // persist_anchor assigns the ordinal for new incremental polls.
            self.codex_cal_cutoff
                .entry(anchor_ds)
                .or_insert(anchor.event_ordinal);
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

        self.cache_anchor(anchor, broadcast && !promoted);
        true
    }

    fn cache_anchor(&mut self, anchor: AnchorRecord, broadcast: bool) {
        let idx = anchor.pool as usize;
        let send = broadcast && anchor.origin_node == self.config.node_id;
        self.ws_anchors[idx] = self.anchor_envelope(anchor);
        if send {
            if let Some(env) = self.ws_anchors[idx].clone() {
                self.push_outbound(env);
            }
        }
    }

    pub(crate) fn reconnect_debits(&self, now_u: f64) -> Vec<MeshEnvelope> {
        // A future poll may already have displaced the internal gauge.
        let end = skew_end_ds(now_u);
        let watermark = self
            .visible_codex_anchors(end)
            .next_back()
            .map_or_else(|| deciseconds(now_u), |(f, _)| f.latest_ds);
        let cutoff = watermark.saturating_sub(CODEX_CORRECTION_HORIZON_DS);
        // An anchor arriving after reconnect can reopen any past Codex plateau.
        self.replay_debits(i64::MIN..=end, |d| {
            d.pool == PoolCode::Codex || d.ts_ds >= cutoff
        })
    }

    fn replay_debits(
        &self,
        ticks: std::ops::RangeInclusive<i64>,
        mut include: impl FnMut(&ColumnarDebitRecord) -> bool,
    ) -> Vec<MeshEnvelope> {
        let mut replay = Vec::new();
        let mut seen = HashSet::new();
        let mut collect = |d: &ColumnarDebitRecord| {
            if !ticks.contains(&d.ts_ds) || d.source_version.is_none() {
                return None;
            }
            let origin = self.interner.node_name(d.origin_id)?;
            let ttl = if origin == self.config.node_id {
                4
            } else {
                let &(ord, ttl) = self
                    .dedup_table
                    .get(origin)?
                    .debit_relay_ttl
                    .get(&d.source_version?)?;
                if ttl == 0 || ord != d.event_ordinal {
                    return None;
                }
                ttl
            };
            let model = self.interner.model_name(d.model_id)?;
            if include(d) && seen.insert(d.event_ordinal) {
                replay.extend(MeshEnvelope::from_debit(d, origin, model, ttl));
            }
            Some(())
        };
        if let Err(err) = AppendOnlyStore::read_archived_debits_in_range(
            &self.store.archive_dir,
            &self.store.metrics.archive_blocks,
            ticks.clone(),
            |d| {
                collect(d);
                Ok(())
            },
        ) {
            eprintln!("cannot replay archived debits: {err}");
        }
        for d in &self.uncompacted_debits {
            collect(d);
        }
        replay.sort_unstable_by_key(|e| (e.origin_id, e.incarnation, e.seq));
        replay
    }

    pub(crate) fn reconnect_anchors(&self, now_u: f64) -> Vec<MeshEnvelope> {
        let mut snapshots: Vec<_> = self
            .ws_anchors
            .iter()
            .enumerate()
            .filter(|(idx, _)| *idx != PoolCode::Codex as usize)
            .filter_map(|(_, e)| e.clone())
            .collect();
        // A reconnecting peer needs the visible reading as well as any
        // queued future winner. Cache hits never traverse the anchor log.
        for pool in [PoolCode::Gemini, PoolCode::Claude] {
            if self.pools[pool as usize].last_anchor_ts > now_u + MAX_FUTURE_SKEW_SEC {
                // Relay budgets can change without invalidating the gauge.
                let cache = self.cached_steps(pool, now_u);
                if let Some(&index) = cache
                    .agy_tip
                    .as_ref()
                    .and_then(AnchorRecord::version_key)
                    .and_then(|key| self.anchor_version_index.get(&key))
                {
                    snapshots.extend(self.anchor_envelope(self.persisted_anchors[index].clone()));
                }
            }
        }
        snapshots.sort_unstable_by(|a, b| {
            (&a.origin_name, a.incarnation, a.seq).cmp(&(&b.origin_name, b.incarnation, b.seq))
        });
        snapshots.extend(self.codex_reconnect_envelopes(now_u));
        snapshots
    }

    fn codex_reconnect_envelopes(&self, now_u: f64) -> Vec<MeshEnvelope> {
        let end = skew_end_ds(now_u);
        self.replay_codex_votes(|a| deciseconds(a.ts_sec) <= end)
    }

    fn replay_codex_votes(
        &self,
        mut include: impl FnMut(&AnchorRecord) -> bool,
    ) -> Vec<MeshEnvelope> {
        let mut ordered: Vec<_> = self
            .persisted_anchors
            .iter()
            .filter(|a| {
                a.is_codex_vote()
                    && a.source_version.is_some()
                    && (a.origin_node == self.config.node_id || a.relay_ttl.unwrap_or(0) > 0)
                    && include(a)
            })
            .collect();
        ordered.sort_by_key(|a| {
            (
                deciseconds(a.ts_sec),
                a.origin_node.as_str(),
                a.source_version,
            )
        });

        // A peer may have a correction anywhere in this timeline, even
        // between two identical quota-only polls in an earlier cycle.
        let mut seen = HashSet::new();
        let mut selected = Vec::new();
        for a in ordered {
            if !seen.insert((a.origin_node.as_str(), a.source_version)) {
                continue;
            }
            selected.extend(self.anchor_envelope(a.clone()));
        }
        selected
    }

    pub(crate) fn next_future_eligible_ds(&self, after_ds: i64) -> Option<i64> {
        self.future_replay(after_ds, after_ds).1
    }

    pub(crate) fn deferred_future_envelopes(
        &self,
        after_ds: i64,
        now_u: f64,
    ) -> (Vec<MeshEnvelope>, Option<i64>) {
        let end = skew_end_ds(now_u);
        // A backward clock step leaves the delivery interval empty, but
        // newly admitted records before the old watermark still need a timer.
        self.future_replay(after_ds.min(end), end)
    }

    // Discover the next deadline in the same pass, after checking versions
    // and remaining hops. Only materialize envelopes that are due now.
    fn future_replay(&self, after_ds: i64, end: i64) -> (Vec<MeshEnvelope>, Option<i64>) {
        let mut next: Option<i64> = None;
        let mut due = |tick: i64| {
            if tick <= after_ds {
                return false;
            }
            if tick > end {
                next = Some(next.map_or(tick, |old| old.min(tick)));
                return false;
            }
            true
        };
        let mut envs = Vec::new();
        if self.max_codex_vote_ds > Some(after_ds) {
            envs = self.replay_codex_votes(|a| {
                let tick = deciseconds(a.ts_sec);
                // Validate before scheduling a future wakeup. Due records
                // are checked when constructing their outbound envelope.
                (tick <= end || a.wire_values().is_some()) && due(tick)
            });
        }
        if self.max_debit_ds > Some(after_ds) {
            envs.extend(self.replay_debits(after_ds + 1..=i64::MAX, |d| due(d.ts_ds)));
        }
        (envs, next)
    }

    fn anchor_envelope(&self, anchor: AnchorRecord) -> Option<MeshEnvelope> {
        let local = anchor.origin_node == self.config.node_id;
        // Never manufacture a local version for a remote or legacy reading.
        // A legacy remote reading without a recorded hop budget is display-only.
        let ttl = if local {
            4
        } else {
            anchor.relay_ttl.unwrap_or(0)
        };
        if ttl == 0 {
            return None;
        }
        let (inc, seq) = anchor.source_version?;
        let (server_rem_ubp, window_5h_ubp, credits_x100) = anchor.wire_values()?;
        Some(MeshEnvelope {
            // Numeric IDs are link-local. encode_link resolves the original name.
            origin_id: if local { self.local_id } else { 0 },
            origin_name: anchor.origin_node,
            incarnation: inc,
            seq,
            ttl,
            ts_ds: deciseconds(anchor.ts_sec),
            payload: WirePayload::AnchorResidual {
                pool: anchor.pool,
                server_rem_ubp,
                window_5h_ubp,
                reset_ts_sec: anchor.reset_ts_sec.max(0),
                credits_x100,
            },
        })
    }

    // A correction can change every later winner, including the latest
    // snapshot. Replay calibration only from the first affected tick.
    fn rebuild_codex_floor(
        &mut self,
        late: &AnchorRecord,
        persist: bool,
        now_u: f64,
        recovery: Option<&RecoveryIndex>,
    ) -> bool {
        let idx = PoolCode::Codex as usize;
        let late_ds = deciseconds(late.ts_sec);
        // Rebuilding also undoes the provisional calibration. When an append
        // opens a dormant suffix, replay the preceding tip along with it.
        let replay_from = self.last_same_tick_cal[idx]
            .as_ref()
            .map_or(late_ds, |last| late_ds.min(last.anchor_ts_ds));
        let replay_from = self
            .codex_retired_through
            .map_or(replay_from, |t| replay_from.max(t.saturating_add(1)));
        // The triggering record was just appended. Compare winners by durable
        // identity, independent of relay cache retention and quota rank.
        let prior = &self.persisted_anchors[..self.persisted_anchors.len() - 1];
        let mut old_winners: HashMap<_, _> = resolve_replay(recovery, prior, i64::MAX)
            .into_iter()
            .map(|(f, a)| (f.latest_ds, a.event_ordinal))
            .collect();
        let mut stale_ticks: HashSet<_> = old_winners.keys().copied().collect();
        let mut credits = CodexCredits::default();
        let mut suffix = Vec::new();
        let timeline = resolve_replay(recovery, &self.persisted_anchors, i64::MAX);
        let Some(&(floor, latest)) = timeline.last() else {
            // A restart can withdraw the entire tail. In that rare case
            // the new gauge and its predecessor are in the sealed prefix.
            if recovery.is_some_and(|r| r.floor.is_some()) {
                return self.rebuild_codex_floor(late, persist, now_u, None);
            }
            // Clear derived state if no eligible reading remains.
            self.codex_cal_cutoff.clear();
            self.codex_skipped_from = None;
            self.undo_codex_fits(0, i64::MIN);
            self.series.retain(|p| p["kind"] != "server_step");
            self.pools[idx] = PoolGauge::default();
            self.codex_credits = credits;
            self.pending_balance[idx].codex_floor = None;
            self.pending_balance[idx].prev_codex_floor = None;
            self.ws_anchors[idx] = None;
            self.calibration[idx] = None;
            self.codex_calibration_awaiting_reset = false;
            return false;
        };
        let latest = latest.clone();
        let mut before = recovery.and_then(|r| r.floor);
        let previous = timeline.iter().rev().nth(1).map(|(f, _)| *f).or(before);
        if let Some(index) = recovery {
            credits = index.credits.checkpoint();
        }
        let mut changed = false;
        for (next, a) in timeline {
            let tick = next.latest_ds;
            let promoted = old_winners.remove(&tick) != Some(a.event_ordinal);
            if promoted {
                changed = true;
            } else {
                stale_ticks.remove(&tick);
            }
            if tick >= replay_from {
                suffix.push((a.clone(), before));
            }
            before = Some(next);
            credits.anchor(tick, a);
        }
        if !changed && stale_ticks.is_empty() {
            return false;
        }
        let superseded = latest.rank() != self.pools[idx].rank().unwrap();
        let pending = &mut self.pending_balance[idx];
        let old = pending.codex_floor.expect("ranked Codex gauge has a floor");
        let retained = pending.prev_codex_floor.unwrap_or(old).start_ds;
        let needed = previous.unwrap_or(floor).start_ds;

        let split = self
            .codex_cycle_fits
            .partition_point(|e| e.tick < replay_from);
        let last = self.last_same_tick_cal[idx]
            .as_ref()
            .expect("Codex calibration");
        let (mut opening, mut awaiting_reset) = self
            .codex_cycle_fits
            .get(split)
            .map_or((last.previous, last.prev_awaiting_reset), |e| {
                (e.previous, e.awaiting_reset)
            });
        if suffix.is_empty() {
            // An older rollover invalidated every retained window. Keep the
            // retired fits frozen and establish a fresh opening at the winner.
            self.codex_retired_through = previous.map(|f| f.latest_ds);
            suffix.push((latest.clone(), previous));
            opening = None;
            awaiting_reset = false;
        }
        let start =
            opening.map_or_else(|| deciseconds(suffix[0].0.ts_sec), |(t, ..)| deciseconds(t));
        let mut debits = Vec::new();
        let mut restored = BTreeMap::<i64, i128>::new();
        let mut seen = HashSet::new();
        let recovery_debits = recovery.filter(|_| !persist);
        let mut restore = |d: &ColumnarDebitRecord| {
            if d.pool != PoolCode::Codex
                || d.event_ordinal >= late.event_ordinal
                || (recovery_debits.is_none() && !seen.insert(d.event_ordinal))
            {
                return;
            }
            if (needed..retained).contains(&d.ts_ds) {
                *restored.entry(d.ts_ds).or_default() += i128::from(d.actual_ubp);
            }
            if d.ts_ds >= start {
                debits.push(d.clone());
            }
        };
        let from = if needed < retained {
            needed.min(start)
        } else {
            start
        };
        if let Some(index) = recovery_debits {
            for (_, d) in index.debits.range((from, 0)..) {
                restore(d);
            }
        } else {
            if let Err(err) = AppendOnlyStore::read_archived_debits_in_range(
                &self.store.archive_dir,
                &self.store.metrics.archive_blocks,
                from..=i64::MAX,
                |d| {
                    restore(d);
                    Ok(())
                },
            ) {
                self.store.fail(&std::io::Error::other(err));
                return false;
            }
            self.uncompacted_debits.iter().for_each(restore);
        }
        // Late polls on the same plateau usually leave both bounds intact.
        if needed != retained || floor.confirmed_ds != old.confirmed_ds {
            pending.by_time.append(&mut restored);
            pending.prune_before(needed);
            pending.total = pending.by_time.values().sum();
            pending.before_confirmed = pending
                .by_time
                .range(..floor.confirmed_ds)
                .map(|(_, v)| v)
                .sum();
        }
        pending.prev_codex_floor = previous;
        pending.codex_floor = Some(floor);
        // Replaying old corrections must not resurrect expired rate entries.
        // Future peer ticks cannot advance the local retention window.
        credits.prune_drops(now_u.min(floor.latest_ds as f64 / 10.));
        credits
            .ratio
            .reuse_prefix(&mut self.codex_credits.ratio, late_ds);
        self.codex_credits = credits;
        self.pools[idx] =
            PoolGauge::from_anchor(&latest, floor.rem_pct, pending.effective_pending());

        // Undo in reverse order, including any solo evidence cleared by
        // intervening resets. Training resumes from the original opening.
        let mut models = self.undo_codex_fits(split, replay_from);
        self.calibration[idx] = opening;
        self.codex_calibration_awaiting_reset = awaiting_reset;
        // Only withdrawn ticks remain in old_winners. A replacement keeps the
        // original cutoff, but a newly active tick freezes at this trigger.
        for tick in old_winners.keys().filter(|&&tick| tick >= replay_from) {
            self.codex_cal_cutoff.remove(tick);
        }
        for (a, _) in &suffix {
            self.codex_cal_cutoff
                .entry(deciseconds(a.ts_sec))
                .or_insert(late.event_ordinal);
        }
        self.codex_skipped_from = None;
        self.calibration_run()
            .replay_calibration(&suffix, &mut debits, &mut models, now_u);
        // Only derived curves are retractable. Peers resolve votes themselves.
        self.outbound_queue.retain(|env| match &env.payload {
            WirePayload::CurveCrdt {
                pool: PoolCode::Codex,
                model_name,
                ..
            } if env.origin_name == self.config.node_id => {
                !stale_ticks.contains(&env.ts_ds) && !models.contains(model_name)
            }
            _ => true,
        });
        if persist {
            for model in models {
                self.broadcast_curve(&model, deciseconds(latest.ts_sec).max(old.latest_ds));
            }
        }
        if !stale_ticks.is_empty() {
            self.series.retain(|point| {
                point["kind"] != "server_step"
                    || !point["t"]
                        .as_f64()
                        .is_some_and(|t| stale_ticks.contains(&deciseconds(t)))
            });
        }
        if superseded {
            self.push_series_point(latest.ts_sec, "server_step");
        }
        self.ws_anchors[idx] = None;
        self.cache_anchor(latest, false);
        // The trigger can withdraw a later winner without winning its own tick.
        true
    }

    fn undo_codex_fits(&mut self, split: usize, replay_from: i64) -> BTreeSet<String> {
        let idx = PoolCode::Codex as usize;
        let mut models = BTreeSet::new();
        self.cloud_bursts[idx].retain(|b| deciseconds(b.t) < replay_from);
        if let Some(last) = self.last_same_tick_cal[idx].take() {
            models.extend(last.fit.calibrated_models().map(str::to_owned));
            last.fit.restore(
                &mut self.fitter,
                PoolCode::Codex,
                &self.config.node_id,
                last.anchor_ts_ds,
            );
            if let Some(old) = last
                .evicted_burst
                .filter(|b| deciseconds(b.t) < replay_from)
            {
                insert_burst(&mut self.cloud_bursts[idx], old);
            }
        }
        for entry in self.codex_cycle_fits.drain(split..).rev() {
            models.extend(entry.fit.calibrated_models().map(str::to_owned));
            entry.fit.restore(
                &mut self.fitter,
                PoolCode::Codex,
                &self.config.node_id,
                entry.tick,
            );
        }
        models
    }

    fn deferred_batch(&self, now: f64) -> Result<Option<DeferredBatch>, String> {
        let Some(from) = self.codex_skipped_from.filter(|&t| t <= skew_end_ds(now)) else {
            return Ok(None);
        };
        DeferredBatch::load(
            from,
            self.calibration[PoolCode::Codex as usize],
            now,
            &self.persisted_anchors,
            &self.uncompacted_debits,
            &self.store.archive_dir,
            &self.store.metrics.archive_blocks,
        )
        .map(Some)
    }

    fn defer_agy(&mut self, a: &AnchorRecord) {
        let from = &mut self.agy_deferred_from[a.pool as usize];
        *from = Some(from.map_or(a.ts_sec, |t| t.min(a.ts_sec)));
    }

    fn agy_batch(
        &self,
        pool: PoolCode,
        now: f64,
    ) -> Result<Option<(DeferredBatch, Option<f64>)>, String> {
        CalibrationSource {
            anchors: &self.persisted_anchors,
            wal: &self.uncompacted_debits,
            archive_dir: &self.store.archive_dir,
            blocks: &self.store.metrics.archive_blocks,
        }
        .agy_batch(
            pool,
            now,
            self.agy_deferred_from[pool as usize],
            self.calibration[pool as usize],
        )
    }
}

struct CalibrationSource<'a> {
    anchors: &'a [AnchorRecord],
    wal: &'a [ColumnarDebitRecord],
    archive_dir: &'a std::path::Path,
    blocks: &'a [ArchiveBlockInfo],
}

impl CalibrationSource<'_> {
    fn agy_batch(
        &self,
        pool: PoolCode,
        now: f64,
        from: Option<f64>,
        opening: Option<(f64, f64, i64)>,
    ) -> Result<Option<(DeferredBatch, Option<f64>)>, String> {
        let end = now + MAX_FUTURE_SKEW_SEC;
        let Some(from) = from.filter(|&t| t <= end) else {
            return Ok(None);
        };
        let mut next = None::<f64>;
        let mut cutoffs = HashMap::<i64, u64>::new();
        let winners = history_winners(self.anchors.iter().filter(|a| {
            if a.pool != pool || !a.eligible() || a.ts_sec < from {
                return false;
            }
            if a.ts_sec > end {
                next = Some(next.map_or(a.ts_sec, |t| t.min(a.ts_sec)));
                return false;
            }
            let first = cutoffs
                .entry(deciseconds(a.ts_sec))
                .or_insert(a.event_ordinal);
            *first = (*first).min(a.event_ordinal);
            true
        }));
        let anchors = winners
            .into_iter()
            .map(|w| {
                let mut a = w.anchor.clone();
                // A same-tick replacement keeps the original arrival cutoff.
                a.event_ordinal = cutoffs[&deciseconds(a.ts_sec)];
                (a, None)
            })
            .collect();
        let mut batch = DeferredBatch {
            anchors,
            debits: Vec::new(),
            next: None,
        };
        let start = opening.map_or(deciseconds(from), |(t, ..)| deciseconds(t));
        batch.load_debits(pool, start, self.wal, self.archive_dir, self.blocks)?;
        Ok(Some((batch, next)))
    }
}

impl NodeState {
    fn reconcile_agy(&mut self, pool: PoolCode, now: f64) {
        if self.agy_deferred_from[pool as usize].is_none_or(|t| t > now + MAX_FUTURE_SKEW_SEC) {
            return;
        }
        let (mut batch, next) = match self.agy_batch(pool, now) {
            Ok(Some(batch)) => batch,
            Ok(None) => return,
            Err(err) => {
                self.store.fail(&std::io::Error::other(err));
                return;
            }
        };
        self.calibration_revision = self.calibration_revision.wrapping_add(1);
        let mut models = BTreeSet::new();
        self.calibration_run().replay_calibration(
            &batch.anchors,
            &mut batch.debits,
            &mut models,
            now,
        );
        self.agy_deferred_from[pool as usize] = next;
        if let Some((last, _)) = batch.anchors.last() {
            for model in models {
                self.broadcast_curve(&model, deciseconds(last.ts_sec));
            }
        }
    }

    fn reconcile_deferred(&mut self, now: f64) {
        if !self.has_deferred_calibration(now) {
            return;
        }
        for pool in [PoolCode::Gemini, PoolCode::Claude] {
            self.reconcile_agy(pool, now);
        }
        let mut batch = match self.deferred_batch(now) {
            Ok(Some(batch)) => batch,
            Ok(None) => return,
            Err(err) => {
                self.store.fail(&std::io::Error::other(err));
                return;
            }
        };
        self.calibration_revision = self.calibration_revision.wrapping_add(1);
        self.codex_skipped_from = None;
        let mut models = BTreeSet::new();
        self.calibration_run().replay_calibration(
            &batch.anchors,
            &mut batch.debits,
            &mut models,
            now,
        );
        self.codex_skipped_from = batch.next;
        if let Some((last, _)) = batch.anchors.last() {
            for model in models {
                self.broadcast_curve(&model, deciseconds(last.ts_sec));
            }
        }
    }

    fn has_deferred_calibration(&self, now: f64) -> bool {
        self.codex_skipped_from
            .is_some_and(|t| t <= skew_end_ds(now))
            || self
                .agy_deferred_from
                .iter()
                .flatten()
                .any(|&t| t <= now + MAX_FUTURE_SKEW_SEC)
    }

    pub(crate) fn needs_projection(&self, now: f64) -> bool {
        self.has_deferred_calibration(now)
            && !self
                .projected
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|p| p.matches(self, now))
    }

    fn projected_calibration(
        &self,
        now: f64,
    ) -> (Cow<'_, ConsensusFitter>, Cow<'_, [VecDeque<CloudBurst>; 3]>) {
        // Reads never replay archives. Until a matching worker publishes, use
        // the committed calibration with any future Codex fits rolled back.
        if self.has_deferred_calibration(now) {
            let cache = self.projected.lock().unwrap();
            if let Some(p) = cache.as_ref().filter(|p| p.matches(self, now)) {
                return (
                    Cow::Owned(p.view.fitter.clone()),
                    Cow::Owned(p.view.cloud_bursts.clone()),
                );
            }
        }
        (
            self.effective_fitter_at(now),
            Cow::Borrowed(&self.cloud_bursts),
        )
    }

    fn calibration_run(&mut self) -> CalibrationRun<'_> {
        CalibrationRun {
            node_id: &self.config.node_id,
            interner: &self.interner,
            codex_cal_cutoff: &self.codex_cal_cutoff,
            fitter: &mut self.fitter,
            cloud_bursts: &mut self.cloud_bursts,
            calibration: &mut self.calibration,
            codex_calibration_awaiting_reset: &mut self.codex_calibration_awaiting_reset,
            calibration_tokens: &mut self.calibration_tokens,
            pending_agy_drop: &mut self.pending_agy_drop,
            last_same_tick_cal: &mut self.last_same_tick_cal,
            codex_cycle_fits: &mut self.codex_cycle_fits,
            codex_retired_through: &mut self.codex_retired_through,
            codex_skipped_from: &mut self.codex_skipped_from,
            anchor_boundaries: &mut self.anchor_boundaries,
        }
    }

    fn calibrate_anchor(
        &mut self,
        anchor: &AnchorRecord,
        tick: i64,
        previous_floor: Option<CodexFloor>,
        persist: bool,
        now_u: f64,
    ) -> bool {
        let advanced = self
            .calibration_run()
            .calibrate_anchor(anchor, tick, previous_floor, now_u);
        let Some(last) = self.last_same_tick_cal[anchor.pool as usize]
            .as_ref()
            .filter(|l| l.anchor_ts_ds == tick)
        else {
            return false;
        };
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
            let mut models: Vec<String> = last
                .fit
                .calibrated_models()
                .chain(last.superseded.iter().map(String::as_str))
                .map(str::to_owned)
                .collect();
            models.sort_unstable();
            models.dedup();
            for model in models {
                self.broadcast_curve(&model, tick);
            }
        }
        advanced
    }
}

struct DeferredBatch {
    anchors: Vec<(AnchorRecord, Option<CodexFloor>)>,
    debits: Vec<ColumnarDebitRecord>,
    next: Option<i64>,
}

impl DeferredBatch {
    fn load(
        from: i64,
        opening: Option<(f64, f64, i64)>,
        now: f64,
        anchors: &[AnchorRecord],
        wal: &[ColumnarDebitRecord],
        archive_dir: &std::path::Path,
        blocks: &[ArchiveBlockInfo],
    ) -> Result<Self, String> {
        let end = skew_end_ds(now);
        let mut previous = None;
        let mut batch = Self {
            anchors: Vec::new(),
            debits: Vec::new(),
            next: None,
        };
        for (floor, anchor) in resolve_codex_timeline(anchors.iter()) {
            if floor.latest_ds > end {
                batch.next = Some(floor.latest_ds);
                break;
            }
            if floor.latest_ds >= from {
                batch.anchors.push((anchor.clone(), previous));
            }
            previous = Some(floor);
        }
        let start = opening.map_or(from, |(t, ..)| deciseconds(t));
        batch.load_debits(PoolCode::Codex, start, wal, archive_dir, blocks)?;
        Ok(batch)
    }

    fn load_debits(
        &mut self,
        pool: PoolCode,
        start: i64,
        wal: &[ColumnarDebitRecord],
        archive_dir: &std::path::Path,
        blocks: &[ArchiveBlockInfo],
    ) -> Result<(), String> {
        let mut seen = HashSet::new();
        let mut add = |d: &ColumnarDebitRecord| {
            if d.pool == pool && d.ts_ds >= start && seen.insert(d.event_ordinal) {
                self.debits.push(d.clone());
            }
        };
        wal.iter().for_each(&mut add);
        AppendOnlyStore::read_archived_debits_in_range(
            archive_dir,
            blocks,
            start..=i64::MAX,
            |d| {
                add(d);
                Ok(())
            },
        )?;
        Ok(())
    }
}

// Only the visible suffix advances on a private copy. No earlier rollback
// entries are needed because its first tick follows the provisional window.
struct CalibrationProjection {
    fitter: ConsensusFitter,
    cloud_bursts: [VecDeque<CloudBurst>; 3],
    calibration: [Option<(f64, f64, i64)>; 3],
    awaiting_reset: bool,
    pending_agy_drop: [Option<PendingAgyDrop>; 3],
}

impl CalibrationProjection {
    fn capture(st: &NodeState, fitter: ConsensusFitter) -> Self {
        Self {
            fitter,
            cloud_bursts: st.cloud_bursts.clone(),
            calibration: st.calibration,
            awaiting_reset: st.codex_calibration_awaiting_reset,
            pending_agy_drop: st.pending_agy_drop,
        }
    }

    fn replay(
        &mut self,
        batch: &mut DeferredBatch,
        node_id: &str,
        interner: &StringInterner,
        codex_cal_cutoff: &HashMap<i64, u64>,
        now: f64,
    ) {
        CalibrationRun {
            node_id,
            interner,
            codex_cal_cutoff,
            fitter: &mut self.fitter,
            cloud_bursts: &mut self.cloud_bursts,
            calibration: &mut self.calibration,
            codex_calibration_awaiting_reset: &mut self.awaiting_reset,
            calibration_tokens: &mut Default::default(),
            pending_agy_drop: &mut self.pending_agy_drop,
            last_same_tick_cal: &mut Default::default(),
            codex_cycle_fits: &mut VecDeque::new(),
            codex_retired_through: &mut None,
            codex_skipped_from: &mut None,
            anchor_boundaries: &mut HashSet::new(),
        }
        .replay_calibration(&batch.anchors, &mut batch.debits, &mut BTreeSet::new(), now);
    }
}

// The live writer and a read-only projection run the same calibration code.
// Neither replay path owns a WAL, allocates sequence numbers or emits curves.
struct CalibrationRun<'a> {
    node_id: &'a str,
    interner: &'a StringInterner,
    codex_cal_cutoff: &'a HashMap<i64, u64>,
    fitter: &'a mut ConsensusFitter,
    cloud_bursts: &'a mut [VecDeque<CloudBurst>; 3],
    calibration: &'a mut [Option<(f64, f64, i64)>; 3],
    codex_calibration_awaiting_reset: &'a mut bool,
    calibration_tokens: &'a mut [CalibrationTokens; 3],
    pending_agy_drop: &'a mut [Option<PendingAgyDrop>; 3],
    last_same_tick_cal: &'a mut [Option<SameTickCalRollback>; 3],
    codex_cycle_fits: &'a mut VecDeque<CodexRollback>,
    codex_retired_through: &'a mut Option<i64>,
    codex_skipped_from: &'a mut Option<i64>,
    anchor_boundaries: &'a mut HashSet<u64>,
}

impl CalibrationRun<'_> {
    fn observe_calibration_tokens(&mut self, debit: &ColumnarDebitRecord) {
        let idx = debit.pool as usize;
        let ts = debit.ts_ds;
        let amount = LinkedUsage::from(debit);
        if self.calibration[idx].is_none_or(|(t, ..)| ts >= deciseconds(t)) {
            self.calibration_tokens[idx].add(ts, debit.model_id, amount);
        } else if let Some(last) = &mut self.last_same_tick_cal[idx] {
            // A replacement that reopens the window must return this debit too.
            if last.previous.is_some_and(|(t, ..)| ts >= deciseconds(t)) {
                last.reopen_tokens
                    .entry(debit.model_id)
                    .or_default()
                    .add(amount);
            }
        }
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
                insert_burst(bursts, old);
            } else {
                last.evicted_burst = Some(old);
            }
        }
    }

    fn replay_calibration(
        &mut self,
        anchors: &[(AnchorRecord, Option<CodexFloor>)],
        debits: &mut [ColumnarDebitRecord],
        models: &mut BTreeSet<String>,
        now_u: f64,
    ) {
        let Some((first, _)) = anchors.first() else {
            return;
        };
        let idx = first.pool as usize;
        let codex = first.pool == PoolCode::Codex;
        trim_visible_bursts(&mut self.cloud_bursts[idx], now_u);
        debits.sort_unstable_by_key(|d| d.ts_ds);
        let mut remaining = &debits[..];
        let latest = anchors
            .last()
            .map_or(i64::MIN, |(a, _)| deciseconds(a.ts_sec));
        for (a, previous_floor) in anchors {
            let tick = deciseconds(a.ts_sec);
            let end = remaining.partition_point(|d| d.ts_ds < tick);
            // A raw rebound can still close a deferred drop. Use the same
            // resolved balance as apply_calibration when loading its debits.
            let needs_tokens = !codex
                || tick == latest
                || self.calibration[idx].is_some_and(|(_, rem, _)| {
                    CodexFloor::advance(*previous_floor, tick, a).rem_pct < rem
                });
            let window = if needs_tokens { &remaining[..end] } else { &[] };
            // Event time selects the interval. Arrival order freezes the
            // inputs independently at each closing poll, even on WAL replay.
            self.calibration_tokens[idx] = CalibrationTokens::default();
            let cutoff = if codex {
                self.codex_cal_cutoff[&tick]
            } else {
                a.event_ordinal
            };
            for d in window.iter().filter(|d| d.event_ordinal < cutoff) {
                self.calibration_tokens[idx].add(d.ts_ds, d.model_id, d.into());
            }
            let advanced = self.calibrate_anchor(a, tick, *previous_floor, now_u);
            if codex && self.codex_skipped_from.is_some() {
                // Rebuild the whole open interval from durable debits when due.
                return;
            }
            if advanced {
                self.anchor_boundaries.insert(a.event_ordinal);
            }
            // Starting a dwell is a compaction boundary but leaves the
            // opening and all its linked debits in the next interval.
            if self.calibration[idx].is_some_and(|(t, ..)| deciseconds(t) == tick) {
                remaining = &remaining[end..];
            }
            if let Some(last) = &self.last_same_tick_cal[idx] {
                models.extend(last.fit.calibrated_models().map(str::to_owned));
            }
            for d in window.iter().filter(|d| d.event_ordinal > cutoff) {
                self.observe_calibration_tokens(d);
                self.apply_delayed_cloud_debit(idx, d.ts_ds, d.actual_ubp);
            }
        }
        // Current and future ticks still belong to the open interval. If
        // the final poll deferred, its earlier tokens were already reopened.
        for d in remaining.iter().filter(|d| d.ts_ds >= latest) {
            self.observe_calibration_tokens(d);
        }
    }

    // Return false when admitting the next calibration would make a
    // visible fit irreversible. The quota observation is still durable.
    fn commit_codex_fit(&mut self, tick: i64, now_u: f64) -> bool {
        let idx = PoolCode::Codex as usize;
        let Some(last) = self.last_same_tick_cal[idx]
            .as_mut()
            .filter(|l| l.anchor_ts_ds < tick)
        else {
            return true;
        };
        if last.previous == self.calibration[idx]
            && last.prev_awaiting_reset == *self.codex_calibration_awaiting_reset
        {
            return true;
        }
        if self.codex_cycle_fits.len() == MAX_CODEX_ROLLBACKS {
            let end = skew_end_ds(now_u);
            if tick > end || last.anchor_ts_ds > end {
                self.codex_skipped_from.get_or_insert(tick);
                // Leave the provisional rollback intact too. Dropping either
                // end of a full deque would lose a reversible window.
                return false;
            }
            *self.codex_retired_through = self.codex_cycle_fits.pop_front().map(|e| e.tick);
        }
        self.codex_cycle_fits.push_back(CodexRollback {
            tick: last.anchor_ts_ds,
            previous: last.previous,
            awaiting_reset: last.prev_awaiting_reset,
            fit: std::mem::take(&mut last.fit),
        });
        true
    }

    // Only a strictly winning replacement at the same tick reuses its
    // original prediction inputs.
    fn begin_calibration(&mut self, pool: PoolCode, tick: i64) -> SameTickCalRollback {
        let idx = pool as usize;
        if let Some(mut last) = self.last_same_tick_cal[idx]
            .take()
            .filter(|last| last.anchor_ts_ds == tick)
        {
            self.pending_agy_drop[idx] = last.prev_pending_agy_drop;
            last.superseded
                .extend(last.fit.calibrated_models().map(str::to_owned));
            std::mem::take(&mut last.fit).restore(self.fitter, pool, self.node_id, tick);
            let bursts = &mut self.cloud_bursts[idx];
            if bursts.back().is_some_and(|b| deciseconds(b.t) == tick) {
                bursts.pop_back();
            }
            if let Some(old) = last.evicted_burst.take() {
                insert_burst(bursts, old);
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
        let window_linked_actual_ubp = tokens
            .values()
            .fold(0_i64, |sum, u| sum.saturating_add(u.actual_ubp));
        let window_model_ktok = tokens
            .iter()
            // Legacy peers may supply a price without a token count.
            .filter(|(_, amount)| amount.tokens > 0)
            .filter_map(|(&id, &amount)| {
                let name = self.interner.model_name(id)?;
                Some((name.to_owned(), amount.tokens as f64 / 1000.0))
            })
            .collect();
        SameTickCalRollback {
            superseded: HashSet::new(),
            anchor_ts_ds: tick,
            previous,
            prev_awaiting_reset: pool == PoolCode::Codex && *self.codex_calibration_awaiting_reset,
            prev_pending_agy_drop: self.pending_agy_drop[idx],
            reopen_tokens: tokens,
            window_model_ktok,
            window_linked_actual_ubp,
            post_anchor_debit_ubp: 0,
            fit: WindowRollback::default(),
            evicted_burst: None,
        }
    }

    fn calibrate_anchor(
        &mut self,
        anchor: &AnchorRecord,
        tick: i64,
        previous_floor: Option<CodexFloor>,
        now_u: f64,
    ) -> bool {
        let idx = anchor.pool as usize;
        if anchor.pool == PoolCode::Codex && !self.commit_codex_fit(tick, now_u) {
            return false;
        }
        let mut last = self.begin_calibration(anchor.pool, tick);
        let advanced = self.apply_calibration(anchor, tick, previous_floor, &mut last, now_u);
        // An identical poll can start the dwell when the time gate opens.
        // Preserve that tick through compaction, but not subsequent idle polls.
        let pending_changed = self.pending_agy_drop[idx] != last.prev_pending_agy_drop;
        self.last_same_tick_cal[idx] = Some(last);
        advanced || pending_changed
    }

    fn apply_calibration(
        &mut self,
        anchor: &AnchorRecord,
        tick: i64,
        previous_floor: Option<CodexFloor>,
        last: &mut SameTickCalRollback,
        now_u: f64,
    ) -> bool {
        let idx = anchor.pool as usize;
        // Use the same clock as qwire for both ends of a Codex window.
        let timestamp = if anchor.pool == PoolCode::Codex {
            tick as f64 / 10.
        } else {
            anchor.ts_sec
        };
        let (opening, prev_rem, prev_reset) =
            last.previous.unwrap_or((timestamp, anchor.rem_pct, 0));
        if anchor.pool == PoolCode::Codex
            && previous_floor.map_or_else(
                || is_stale_codex_cycle(prev_reset, anchor.reset_ts_sec),
                |f| f.rejects(anchor),
            )
        {
            self.calibration[idx] = last.previous;
            for (model, amount) in last.reopen_tokens.drain() {
                self.calibration_tokens[idx].add(deciseconds(opening), model, amount);
            }
            return false;
        }
        // Fast drops can be deferred for training but still establish a rollover.
        // Keep the original opening balance for the actual window delta below.
        let observed = previous_floor.map_or(prev_rem, |f| prev_rem.min(f.rem_pct));
        let transition = cycle_transition(prev_reset, observed, last.prev_awaiting_reset, anchor);
        let cycle_reset = transition.base;
        let is_reset = transition.new_cycle;
        if anchor.pool == PoolCode::Codex {
            *self.codex_calibration_awaiting_reset = transition.awaiting_reset;
        }
        // Close and reopen at the same resolved balance. A rebound after
        // a deferred drop must neither erase that drop nor create another.
        let boundary_rem = if anchor.pool == PoolCode::Codex {
            CodexFloor::advance(previous_floor, tick, anchor).rem_pct
        } else {
            anchor.rem_pct
        };
        self.calibration[idx] = Some((timestamp, boundary_rem, cycle_reset));
        let Some((prev_t, prev_rem, _)) = last.previous.filter(|_| !is_reset) else {
            self.pending_agy_drop[idx] = None;
            if is_reset {
                last.fit = self.fitter.reset_solo_evidence(anchor.pool);
            }
            return true;
        };
        let dt_ds = tick.saturating_sub(deciseconds(prev_t));
        let dt = dt_ds as f64 / 10.;
        // Bound both AGY readings, including legacy WAL values that bypass
        // wire validation. The current balance also feeds the hold comparison.
        let cur_rem_ubp = remaining_ubp(boundary_rem, 0) as i64;
        let drop_ubp = if anchor.pool == PoolCode::Codex {
            ((prev_rem - boundary_rem) * UBP_PER_PCT as f64).round() as i64
        } else {
            (remaining_ubp(prev_rem, 0) as i64).saturating_sub(cur_rem_ubp)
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
            let (_, fit) = self.fitter.reconcile_causal_window(
                anchor.pool,
                &last.window_model_ktok,
                drop_ubp,
                tick,
                self.node_id,
                anchor.origin_node != self.node_id,
            );
            last.fit = fit;
            // Validation uses the receiver's prediction. Pace already counts
            // each linked debit at its persisted price, including late arrivals.
            let remaining = drop_ubp
                .saturating_sub(last.window_linked_actual_ubp)
                .saturating_sub(last.post_anchor_debit_ubp);
            if remaining >= MIN_CLOUD_UBP {
                let burst = CloudBurst {
                    window_start_ts: prev_t,
                    t: timestamp,
                    pool: anchor.pool,
                    delta_pct: remaining as f64 / UBP_PER_PCT as f64,
                    duration_sec: dt.clamp(120.0, 1200.0),
                };
                last.evicted_burst = retain_burst(&mut self.cloud_bursts[idx], burst, now_u);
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
}

impl NodeState {
    fn persist_anchor(&mut self, anchor: &mut AnchorRecord) {
        if anchor.event_ordinal == 0 {
            anchor.event_ordinal = self.store.alloc_ordinal();
        }
        self.store.stage_anchor(anchor);
        self.retain_anchor(anchor);
    }

    pub(crate) fn replace_persisted_anchors(&mut self, anchors: Vec<AnchorRecord>) {
        self.calibration_revision = self.calibration_revision.wrapping_add(1);
        self.anchor_version_index = anchors
            .iter()
            .enumerate()
            .filter_map(|(i, a)| Some((a.version_key()?, i)))
            .collect();
        self.store.metrics.total_anchors_in_ram = anchors.len();
        self.persisted_anchors = anchors;
        self.live_replay = Default::default();
        self.official_steps_cache = Default::default();
    }

    fn retain_anchor(&mut self, anchor: &AnchorRecord) {
        if let Some(key) = anchor.version_key() {
            self.anchor_version_index
                .insert(key, self.persisted_anchors.len());
        }
        if anchor.is_codex_vote() {
            // Shared by live admission and WAL replay. A withdrawal and its
            // floor rebuild are one mutation, regardless of the suffix length.
            self.codex_state_rev = self.codex_state_rev.saturating_add(1);
            let tick = deciseconds(anchor.ts_sec);
            if self
                .live_replay
                .sealed_before
                .is_some_and(|limit| tick < limit)
            {
                self.live_replay = Default::default();
            }
            self.max_codex_vote_ds = self.max_codex_vote_ds.max(Some(tick));
            if let Some((inc, _)) = anchor.source_version {
                let origin = self
                    .dedup_table
                    .entry(anchor.origin_node.clone())
                    .or_default();
                origin
                    .codex_starts
                    .entry(inc)
                    .and_modify(|t| *t = (*t).min(tick))
                    .or_insert(tick);
            }
        }
        self.persisted_anchors.push(anchor.clone());
        let slot = self.official_steps_cache[anchor.pool as usize]
            .get_mut()
            .unwrap();
        if anchor.eligible()
            && !slot.as_mut().and_then(Arc::get_mut).is_some_and(|cache| {
                cache.try_append(anchor, self.persisted_anchors.len() - 1)
                    || (anchor.pool == PoolCode::Codex
                        && cache.repair_codex_tail(&self.live_replay, &self.persisted_anchors))
            })
        {
            *slot = None;
        }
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

    // The mesh sends fresh frames directly with the incoming link excluded.
    pub(crate) fn ingest_for_mesh(
        &mut self,
        env: &MeshEnvelope,
        now_u: f64,
        relay_enabled: bool,
    ) -> bool {
        self.ingest_remote(
            env,
            now_u,
            if relay_enabled {
                Relay::Mesh
            } else {
                Relay::Disabled
            },
        )
    }

    fn queue_relay(&mut self, forward: MeshEnvelope) {
        self.push_outbound(forward);
        self.codec_stats.relayed_frames = self.codec_stats.relayed_frames.saturating_add(1);
    }

    // A duplicate can grant more hops without advancing any state frontier.
    // Forward each strict increase once so downstream peers can also extend
    // their routes, including for debits already in immutable blocks.
    fn upgrade_relay(&mut self, env: &MeshEnvelope, ttl: u8) -> Option<MeshEnvelope> {
        let version = (env.incarnation, env.seq);
        match env.payload {
            WirePayload::DebitResidual { .. } => {
                let (ord, hops) = self
                    .dedup_table
                    .get_mut(&env.origin_name)?
                    .debit_relay_ttl
                    .get_mut(&version)?;
                if ttl <= *hops {
                    return None;
                }
                *hops = ttl;
                self.store.stage_relay_upgrade(*ord, ttl, true);
                if let Ok(i) = self
                    .uncompacted_debits
                    .binary_search_by_key(ord, |d| d.event_ordinal)
                {
                    self.uncompacted_debits[i].relay_ttl = Some(ttl);
                }
                Some(MeshEnvelope { ttl, ..env.clone() })
            }
            WirePayload::AnchorResidual { pool, .. } => {
                let key = (env.origin_name.clone(), pool, env.incarnation, env.seq);
                let i = *self.anchor_version_index.get(&key)?;
                let a = &mut self.persisted_anchors[i];
                let old = a.relay_ttl.unwrap_or(0);
                if ttl <= old {
                    return None;
                }
                a.relay_ttl = Some(ttl);
                self.store.stage_relay_upgrade(a.event_ordinal, ttl, false);
                if a.floor_only {
                    return None;
                }
                let anchor = a.clone();
                let updated = self.anchor_envelope(anchor);
                let gauge = &self.pools[pool as usize];
                if gauge.last_anchor_origin == env.origin_name
                    && gauge.last_source_version == Some(version)
                {
                    self.ws_anchors[pool as usize] = updated.clone();
                }
                updated
            }
            _ => None,
        }
    }

    pub fn ingest_remote_with_relay(
        &mut self,
        env: &MeshEnvelope,
        now_u: f64,
        relay_enabled: bool,
    ) -> bool {
        self.ingest_remote(
            env,
            now_u,
            if relay_enabled {
                Relay::Queue
            } else {
                Relay::Disabled
            },
        )
    }

    fn ingest_remote(&mut self, env: &MeshEnvelope, now_u: f64, relay: Relay) -> bool {
        let relay_enabled = !matches!(relay, Relay::Disabled);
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
        if let WirePayload::AnchorResidual {
            server_rem_ubp,
            window_5h_ubp,
            credits_x100,
            ..
        } = env.payload
        {
            if !valid_anchor_wire_bounds(server_rem_ubp, window_5h_ubp, credits_x100) {
                return false;
            }
        }
        self.reconcile_deferred(now_u);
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
            WirePayload::DebitResidual { .. } => origin.accept_debit(env.incarnation, env.seq),
            WirePayload::AnchorResidual { pool, .. } => {
                // Keep per-pool floors independent of the shared 128-sequence window.
                let rank = env.anchor_rank().unwrap();
                let current = self.pools[pool as usize].rank();
                let masked = pool != PoolCode::Codex
                    && self.pools[pool as usize].last_anchor_ts > now_u + MAX_FUTURE_SKEW_SEC
                    && env.ts_ds < deciseconds(self.pools[pool as usize].last_anchor_ts);
                !origin.stale_anchor(
                    pool,
                    version,
                    rank,
                    current,
                    &self.anchor_version_index,
                    masked,
                ) && (origin.check_and_mark(env.incarnation, env.seq)
                    || masked
                    || pool == PoolCode::Codex
                    || origin.windows.iter().any(|(inc, window)| {
                        *inc == env.incarnation && window.max_seq.saturating_sub(env.seq) >= 128
                    }))
            }
            _ => origin.check_and_mark(env.incarnation, env.seq),
        };
        let relay_ttl = if relay_enabled {
            env.ttl.saturating_sub(1)
        } else {
            0
        };
        if !accepted {
            if relay_ttl > 0 {
                if let Some(forward) = self.upgrade_relay(env, relay_ttl) {
                    self.queue_relay(forward);
                    return false;
                }
            }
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
                let Some(_) = self.record_debit(
                    &env.origin_name,
                    model_name,
                    ColumnarDebitRecord {
                        source_version: Some((env.incarnation, env.seq)),
                        relay_ttl: Some(relay_ttl),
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
                ) else {
                    return false;
                };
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
                let before = self.persisted_anchors.len();
                let changed = self.record_anchor_at(
                    AnchorRecord {
                        relay_ttl: Some(relay_ttl),
                        floor_only: false,
                        deferred: false,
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
                    relay_enabled,
                    true,
                    now_u,
                );
                // Admission, including a losing tie or a dormant vote, is
                // independent of whether this node's resolved gauge changed.
                if !self.store.writable() {
                    return false;
                }
                if *pool == PoolCode::Codex
                    && relay_ttl > 0
                    && self.persisted_anchors.len() > before
                {
                    match relay {
                        Relay::Mesh => return true,
                        Relay::Queue => self.queue_relay(MeshEnvelope {
                            ttl: relay_ttl,
                            ..env.clone()
                        }),
                        Relay::Disabled => unreachable!(),
                    }
                }
                return changed;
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
        let fresh = |ts: f64| ts > 0.0 && (0.0..=900.0).contains(&(t - ts));
        let tick = deciseconds(t);
        let anchor_ds = deciseconds(c.last_anchor_ts);
        // Out-of-order samples get their historical balances during rebuild.
        let codex =
            (anchor_ds <= tick && (c.rem_pct.is_some() || c.server_rem_int.is_some())).then_some(c);
        let credits = self.codex_credits.floor.filter(|f| f.low_ts_ds <= tick);
        let gem_fresh = fresh(g.last_anchor_ts);
        let cl_fresh = fresh(cl.last_anchor_ts);
        // Use authoritative official anchor readings for high-precision 2-decimal pools
        // (Gemini / Claude) in historical trajectory series so speculative local debit dips
        // never create upward sawtooth spikes when the real server poll reconciles.
        let gem_series_val = g.last_anchor_rem_pct.or(g.rem_pct);
        let cl_series_val = cl.last_anchor_rem_pct.or(cl.rem_pct);
        self.series.push_back(Arc::new(json!({
            "t": tick as f64 / 10.0,
            "kind": kind,
            "codex_smooth_pct": codex.and_then(|c| c.rem_pct).map(codex_series_pct),
            "codex_server_pct": codex.and_then(|c| c.server_rem_int),
            "codex_anchor_ts": codex.map(|_| anchor_ds as f64 / 10.),
            "codex_credits": credits.map(CodexCreditsFloor::rounded),
            "codex_credits_ts": credits.map(|f| f.low_ts_ds as f64 / 10.),
            "gemini_weekly_pct": if gem_fresh { gem_series_val.map(|v| (v * 10000.0).round() / 10000.0) } else { None },
            "gemini_5h_pct": if gem_fresh { g.window_5h_pct } else { None },
            "claude_weekly_pct": if cl_fresh { cl_series_val.map(|v| (v * 10000.0).round() / 10000.0) } else { None },
        })));
        while self.series.len() > 6000 {
            self.series.pop_front();
        }
    }

    fn official_steps(&self, pool: PoolCode, now: f64) -> Arc<Vec<CachedOfficialStep>> {
        Arc::clone(&self.cached_steps(pool, now).steps)
    }

    fn cached_steps(&self, pool: PoolCode, now: f64) -> Arc<CachedOfficialSteps> {
        let skew_end = skew_end_ds(now);
        let visible = |ts: f64| {
            if pool == PoolCode::Codex {
                deciseconds(ts) <= skew_end
            } else {
                ts <= now + MAX_FUTURE_SKEW_SEC
            }
        };
        let mut slot = self.official_steps_cache[pool as usize].lock().unwrap();
        if let Some(entry) = slot.as_ref() {
            if entry.matches(pool, now) {
                return Arc::clone(entry);
            }
        }

        let mut last_included_ts = None;
        let mut next_future_ts = None;
        let mut incarnations = HashMap::new();
        let winners = history_winners_with_origins(
            self.persisted_anchors.iter().filter(|a| {
                if a.pool != pool || !a.eligible() {
                    return false;
                }
                let ts = a.ts_sec;
                if visible(ts) {
                    last_included_ts = Some(last_included_ts.map_or(ts, |last: f64| last.max(ts)));
                    true
                } else {
                    next_future_ts = Some(next_future_ts.map_or(ts, |next: f64| next.min(ts)));
                    false
                }
            }),
            &mut incarnations,
        );
        let agy_tip = winners
            .last()
            .filter(|w| w.floor.is_none())
            .map(|w| w.anchor.clone());
        let mut readings = Vec::new();
        // Leave room for the next polls without reallocating on first admission.
        let mut steps = Vec::with_capacity(winners.len() + 64);
        let mut cycle_base = 0;
        let mut low_water = winners.first().map_or(0., |w| w.anchor.rem_pct);
        for ResolvedAnchor { anchor, floor } in winners {
            if let Some(f) = floor {
                cycle_base = f.cycle_base;
            } else {
                // Reset jitter is measured from the original cycle deadline.
                // Resolve that prefix once, before any window resets low_water.
                let transition = cycle_transition(cycle_base, low_water, false, anchor);
                readings.push(pace::Reading {
                    t: anchor.ts_sec,
                    week: anchor.rem_pct,
                    short: anchor.window_5h_pct.filter(|_| pool == PoolCode::Gemini),
                    reset: transition.new_cycle,
                });
                cycle_base = transition.base;
                if transition.new_cycle || anchor.rem_pct < low_water {
                    low_water = anchor.rem_pct;
                }
            }
            let source = anchor_index(&self.persisted_anchors, anchor);
            steps.push(CachedOfficialStep {
                source,
                ts_sec: floor.map_or(anchor.ts_sec, |f| f.latest_ds as f64 / 10.),
                rem_pct: floor.map_or(anchor.rem_pct, |f| f.rem_pct),
                reset_ts_sec: anchor.reset_ts_sec,
                cycle_base,
                floor,
            });
        }
        let entry = Arc::new(CachedOfficialSteps {
            pace: pace::Series::build(readings.into_iter()),
            incarnations,
            low_water,
            agy_tip,
            steps: Arc::new(steps),
            last_included_ts,
            next_future_ts,
        });
        *slot = Some(Arc::clone(&entry));
        entry
    }

    /// Net drop and hourly rate, when readings cover enough of the window.
    fn official_window_burn_rate(
        anchors: &[CachedOfficialStep],
        hours: f64,
        now_u: f64,
        pending: Option<&PendingBalance>,
    ) -> Option<(f64, f64)> {
        let span = hours * 3600.0;
        let window_start = now_u - span;
        let inside = anchors.partition_point(|w| w.ts_sec <= window_start);
        let start = inside
            .checked_sub(1)
            .filter(|&i| window_start - anchors[i].ts_sec <= 1800.0)
            .unwrap_or(inside);
        let opening = anchors.get(start)?;
        let open = opening.ts_sec;
        if open > window_start + 900.0 {
            return None;
        }
        let latest_anchor = anchors.last()?;
        let latest = latest_anchor.ts_sec;
        let recent = now_u - latest <= 900.0;
        let effective_start = open.max(window_start);
        let end = if recent { now_u } else { latest };
        if end - effective_start < (span * 0.5).max(900.0) {
            return None;
        }

        // At the opening Codex keeps its resolved floor (including stale
        // bounces). AGY restarts at the raw reading but keeps the cycle base.
        let mut codex_floor = opening.floor;
        let mut low_water = opening.rem_pct;
        let mut prev_reset = opening.cycle_base;
        let mut drop_pct = 0.0;
        for step in &anchors[start + 1..] {
            if let Some(floor) = step.floor {
                if codex_floor.is_some_and(|f| f.bind_next_reset)
                    || !is_reset_advance(prev_reset, floor.cycle_base)
                {
                    drop_pct += (low_water - floor.rem_pct).max(0.0);
                }
                prev_reset = floor.cycle_base;
                low_water = floor.rem_pct;
                codex_floor = Some(floor);
                continue;
            }
            let tick = deciseconds(step.ts_sec);
            let transition = cycle_transition_at(
                prev_reset,
                low_water,
                false,
                false,
                tick,
                live_cycle_reset(step.reset_ts_sec, tick),
                step.rem_pct,
            );
            prev_reset = transition.base;
            if transition.new_cycle {
                low_water = step.rem_pct;
            } else if step.rem_pct < low_water {
                drop_pct += low_water - step.rem_pct;
                low_water = step.rem_pct;
            }
        }
        if let Some(balance) = pending.filter(|_| recent) {
            let opening = if codex_floor.is_some() {
                balance.opening_pending(deciseconds(window_start))
            } else {
                0
            };
            let pending =
                (balance.effective_pending() - opening).max(0) as f64 / UBP_PER_PCT as f64;
            let projected = latest_anchor.rem_pct - pending;
            if projected < low_water {
                drop_pct += low_water - projected;
            }
        }
        let covered_hours = if open <= window_start {
            hours
        } else {
            ((now_u - open) / 3600.0).max(hours * 0.5)
        };
        let drop_pct = drop_pct.min(100.0);
        Some((drop_pct, drop_pct / covered_hours))
    }

    fn agy_tail(&self, pool: PoolCode, from: f64, now: f64, fitter: &ConsensusFitter) -> f64 {
        let start = deciseconds(from);
        let end = skew_end_ds(now);
        if start > end {
            return 0.;
        }
        let mut total = 0_i128;
        let mut prices = HashMap::new();
        for bucket in self.rolling[pool as usize]
            .range(start.div_euclid(MINUTE_DS)..=end.div_euclid(MINUTE_DS))
            .map(|(_, b)| b)
        {
            for &(ts, id, tokens, amount) in &bucket.token_rows {
                if !(start..=end).contains(&ts) {
                    continue;
                }
                let k = prices.entry(id).or_insert_with(|| {
                    self.interner
                        .model_name(id)
                        .and_then(|name| fitter.profiles.get(name))
                        .map(|p| fitter.price(p, &self.config.node_id).kappa)
                });
                // Pre-token peers can only supply a persisted price.
                let debit = k.filter(|_| tokens > 0).map_or(amount, |price| {
                    crate::fitting::ModelFitProfile::estimate_with_kappa(price, tokens).max(1)
                });
                total = total.saturating_add(debit.max(0) as i128);
            }
        }
        total as f64 / UBP_PER_PCT as f64
    }

    /// Evaluate live Predict-Update rate for a pool (local vs linked peer vs unlinked cloud)
    fn compute_pool_rates(
        &self,
        pool: PoolCode,
        now_u: f64,
        balance: &PendingBalance,
        fitter: &ConsensusFitter,
        bursts: &VecDeque<CloudBurst>,
    ) -> (f64, f64, f64, f64, f64, f64, f64, u64, u64, u64, bool, bool) {
        let mut local_inflight = false;
        let mut peer_inflight = false;
        let mut local_pred_rate = 0.0f64;
        let mut peer_pred_rate = 0.0f64;

        let predicted_rate = |flight: &ActiveFlight| {
            let age = (now_u - flight.started_at).max(0.0);
            fitter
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
        let w_sec = self.config.effective_pace_window_sec() as f64;
        let w_h = w_sec / 3600.0;
        // The pace window fits inside the same 24-hour bucket scan.
        let mut totals: [DebitTotals; 4] = Default::default();
        let starts =
            [3600.0, 21600.0, 86400.0, w_sec].map(|age| ((now_u - age) * 10.0).ceil() as i64);
        let end = skew_end_ds(now_u);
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
        let [total_1h, total_6h, total_24h, total_pace] = totals;
        let mut pace_ubp = total_pace.local.saturating_add(total_pace.peer);
        for cb in bursts.range(visible_burst_range(bursts, now_u)).rev() {
            if cb.t > now_u - w_sec {
                pace_ubp =
                    pace_ubp.saturating_add((cb.delta_pct * UBP_PER_PCT as f64).round() as i128);
            }
            let age = (now_u - cb.t).max(0.);
            if age <= 120.0 {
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

        let steps = self.official_steps(pool, now_u);
        let rate = |tokens: f64, h| {
            Self::official_window_burn_rate(&steps, h, now_u, Some(balance))
                .map(|(_, hourly)| hourly)
                .unwrap_or(tokens)
        };
        let codex_rate = |tokens: f64, h| {
            // A single integer boundary can hide fractional token usage. Require a
            // confirmed step with negligible tokens or a full step of excess burn.
            Self::official_window_burn_rate(&steps, h, now_u, None)
                .filter(|&(drop_pct, hourly)| {
                    (tokens < 0.05 && drop_pct >= 0.99) || hourly - tokens >= 1.0
                })
                .map(|(_, hourly)| hourly)
                .unwrap_or(tokens)
        };
        let r1 = if pool == PoolCode::Codex {
            codex_rate(total_1h.rate(1.0), 1.0)
        } else {
            rate(total_1h.rate(1.0), 1.0)
        };
        // Divide once so exact thresholds (e.g. 30,000 UBP in six hours)
        // remain inclusive regardless of the split between linked and cloud.
        let r_tok_w = pace_ubp as f64 * 3600.0 / (w_sec * UBP_PER_PCT as f64);
        let live_total = rate_live + rate_peer + cloud_rate;
        // The AGY window uses the sanitized series in build_live_json.
        let rate_sustained = if pool != PoolCode::Codex {
            0.
        } else if w_sec >= 21600. {
            rate(r_tok_w, w_h)
        } else if w_sec >= 3600. {
            codex_rate(r_tok_w, w_h)
        } else if r_tok_w < 0.05 && (local_inflight || peer_inflight) && live_total >= 0.05 {
            live_total
        } else {
            r_tok_w
        };
        (
            rate_live,
            rate_peer,
            cloud_rate,
            r1,
            rate(total_6h.rate(6.0), 6.0),
            rate(total_24h.rate(24.0), 24.0),
            rate_sustained,
            total_1h.calls,
            total_6h.calls,
            total_24h.calls,
            local_inflight,
            peer_inflight,
        )
    }

    pub(crate) fn latest_non_future_anchor_ts(&self, pool: PoolCode, now: f64) -> f64 {
        let end = now + MAX_FUTURE_SKEW_SEC;
        let current = self.pools[pool as usize].last_anchor_ts;
        if pool == PoolCode::Codex {
            let skew_end = skew_end_ds(now);
            if deciseconds(current) <= skew_end {
                return current;
            }
            return self
                .visible_codex_anchors(skew_end)
                .last()
                .map_or(0., |(_, a)| a.ts_sec);
        }
        if current <= end {
            return current;
        }
        self.cached_steps(pool, now)
            .agy_tip
            .as_ref()
            .map_or(0., |a| a.ts_sec)
    }

    fn agy_visible_override(
        &self,
        pool: PoolCode,
        now: f64,
    ) -> Option<(PoolGauge, PendingBalance)> {
        let idx = pool as usize;
        let end = skew_end_ds(now);
        let raw = &self.pending_balance[idx];
        let future = self.pools[idx].last_anchor_ts > now + MAX_FUTURE_SKEW_SEC;
        if !future
            && raw
                .by_time
                .last_key_value()
                .is_none_or(|(&tick, _)| tick <= end)
        {
            return None;
        }
        let steps = self.cached_steps(pool, now);
        let Some(anchor) = &steps.agy_tip else {
            return Some((PoolGauge::default(), PendingBalance::default()));
        };
        let start = deciseconds(anchor.ts_sec);
        let total = if start > end {
            0
        } else if future {
            projected_spend(
                pool,
                start..=end,
                None,
                &self.uncompacted_debits,
                &self.store.archive_dir,
                &self.store.metrics.archive_blocks,
            )
            .unwrap_or_else(|err| {
                eprintln!("Cannot restore archived AGY balance: {err}");
                0
            })
        } else {
            raw.by_time.range(start..=end).map(|(_, v)| v).sum()
        };
        Some((
            PoolGauge::from_anchor(anchor, anchor.rem_pct, total),
            PendingBalance {
                total,
                ..Default::default()
            },
        ))
    }

    fn visible_codex_anchors(
        &self,
        end: i64,
    ) -> impl DoubleEndedIterator<Item = (CodexFloor, &AnchorRecord)> {
        // Codex resolution is causal. Later ticks cannot change the winners
        // through end, including when a ratio rebuild stops at an older drop.
        if let Ok(slot) = self.official_steps_cache[PoolCode::Codex as usize].try_lock() {
            if let Some(cache) = slot
                .as_ref()
                .filter(|c| c.next_future_ts.is_none_or(|ts| deciseconds(ts) > end))
            {
                let n = cache
                    .steps
                    .partition_point(|s| s.floor.unwrap().latest_ds <= end);
                return cache.steps[..n]
                    .iter()
                    .map(|s| (s.floor.unwrap(), &self.persisted_anchors[s.source]))
                    .collect::<Vec<_>>()
                    .into_iter();
            }
        }
        resolve_codex_timeline(
            self.persisted_anchors
                .iter()
                .filter(|a| deciseconds(a.ts_sec) <= end),
        )
        .into_iter()
    }

    pub(crate) fn credit_winners(&self, end: i64) -> impl Iterator<Item = (i64, &AnchorRecord)> {
        self.visible_codex_anchors(end)
            .map(|(f, a)| (f.latest_ds, a))
    }

    // When a future poll has displaced the gauge, replay both balances
    // and their metadata from the same visible winners.
    fn codex_view_before(&self, now: f64) -> (PoolGauge, CodexCredits, PendingBalance) {
        let mut credits = CodexCredits::default();
        let end = skew_end_ds(now);
        let latest = self
            .visible_codex_anchors(end)
            .inspect(|(floor, a)| credits.anchor(floor.latest_ds, a))
            .last();
        let Some((floor, anchor)) = latest else {
            return (PoolGauge::default(), credits, PendingBalance::default());
        };
        // Rolling rates expire independently of the plateau. Read only the
        // missing prefix from durable events if future steps pruned it.
        let balance = &self.pending_balance[PoolCode::Codex as usize];
        let retained = balance
            .prev_codex_floor
            .or(balance.codex_floor)
            .map_or(floor.start_ds, |f| f.start_ds);
        let mut view = PendingBalance {
            codex_floor: Some(floor),
            ..Default::default()
        };
        let mut add = |tick, amount: i128| {
            *view.by_time.entry(tick).or_default() += amount;
            view.total += amount;
            if tick < floor.confirmed_ds {
                view.before_confirmed += amount;
            }
        };
        let start = floor.start_ds.max(retained);
        if start <= end {
            for (&tick, &amount) in balance.by_time.range(start..=end) {
                add(tick, amount);
            }
        }
        if floor.start_ds < retained && floor.start_ds <= end {
            let missing = floor.start_ds..=end.min(retained.saturating_sub(1));
            let mut seen = HashSet::new();
            let mut restore = |d: &ColumnarDebitRecord| {
                if d.pool == PoolCode::Codex
                    && missing.contains(&d.ts_ds)
                    && seen.insert(d.event_ordinal)
                {
                    add(d.ts_ds, i128::from(d.actual_ubp));
                }
            };
            self.uncompacted_debits.iter().for_each(&mut restore);
            if let Err(err) = AppendOnlyStore::read_archived_debits_in_range(
                &self.store.archive_dir,
                &self.store.metrics.archive_blocks,
                missing.clone(),
                |d| {
                    restore(d);
                    Ok(())
                },
            ) {
                eprintln!("Cannot restore archived Codex balance: {err}");
            }
        }
        (
            PoolGauge::from_anchor(anchor, floor.rem_pct, view.effective_pending()),
            credits,
            view,
        )
    }

    // WindowRollback holds deltas, not full fitter snapshots. Undo the
    // provisional tick and all committed future windows in reverse order
    // on a private view, preserving unrelated models and peer updates.
    fn effective_fitter_at(&self, now: f64) -> Cow<'_, ConsensusFitter> {
        // AGY future polls are deferred before training. Codex keeps a
        // reversible suffix, even when the latest visible poll is unchanged.
        let end = skew_end_ds(now);
        if deciseconds(self.pools[PoolCode::Codex as usize].last_anchor_ts) <= end {
            return Cow::Borrowed(&self.fitter);
        }
        let mut fitter = self.fitter.clone();
        let mut undo = |tick: i64, fit: &WindowRollback| {
            if tick > end {
                fit.clone()
                    .restore(&mut fitter, PoolCode::Codex, &self.config.node_id, tick);
            }
        };
        if let Some(last) = &self.last_same_tick_cal[PoolCode::Codex as usize] {
            undo(last.anchor_ts_ds, &last.fit);
        }
        for entry in self
            .codex_cycle_fits
            .iter()
            .rev()
            .take_while(|e| e.tick > end)
        {
            undo(entry.tick, &entry.fit);
        }
        Cow::Owned(fitter)
    }

    // History needs the same endpoint as live even if the drop that activates
    // credits mode is outside the chart or a future poll displaced the gauge.
    fn codex_live_state(&self, now_u: f64) -> CodexLiveState {
        let end = skew_end_ds(now_u);
        let idx = PoolCode::Codex as usize;
        let future_anchor = deciseconds(self.pools[idx].last_anchor_ts) > end;
        let future_debit = self.pending_balance[idx]
            .by_time
            .last_key_value()
            .is_some_and(|(&tick, _)| tick > end);
        let historical = (future_anchor || future_debit).then(|| self.codex_view_before(now_u));
        let (gauge, accumulator, pending) = match &historical {
            Some((g, c, p)) => (g, c, p),
            None => (
                &self.pools[idx],
                &self.codex_credits,
                &self.pending_balance[idx],
            ),
        };
        let credits = accumulator.floor.map(CodexCreditsFloor::rounded);
        let rates = accumulator.rates(now_u, self.config.effective_pace_window_sec());
        let credits_mode = credits_active(
            gauge.last_anchor_rem_pct,
            pending.effective_pending(),
            credits,
            rates,
        );
        CodexLiveState {
            visible_override: historical.map(|(g, _, p)| (g, p)),
            credits_mode,
            credits,
            rates,
        }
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

        let endpoint = self.codex_live_state(now_u);
        let (fitter, bursts) = self.projected_calibration(now_u);
        let build_pool_obj = |pool: PoolCode| -> Value {
            let agy;
            let projected = if pool == PoolCode::Codex {
                endpoint.visible_override.as_ref()
            } else {
                agy = self.agy_visible_override(pool, now_u);
                agy.as_ref()
            };
            let (g, balance) = projected.map_or(
                (
                    &self.pools[pool as usize],
                    &self.pending_balance[pool as usize],
                ),
                |(g, p)| (g, p),
            );
            let (r_live, r_peer, r_cloud, r1, r6, r24, legacy, c1, c6, c24, loc_inf, peer_inf) =
                self.compute_pool_rates(pool, now_u, balance, &fitter, &bursts[pool as usize]);
            let width = self.config.effective_pace_window_sec() as f64;
            let cache = self.cached_steps(pool, now_u);
            let codex = pool == PoolCode::Codex;
            let agy_window = |span| {
                cache.pace.window(now_u, span, |from| {
                    self.agy_tail(pool, from, now_u, &fitter)
                })
            };
            let window = if codex {
                let steps = &cache.steps;
                let begin = steps
                    .partition_point(|s| s.ts_sec <= now_u - width)
                    .saturating_sub(1);
                pace::Window {
                    age: steps.last().map(|s| (now_u - s.ts_sec).max(0.)),
                    count: if steps.last().is_some_and(|s| s.ts_sec < now_u - width) {
                        0
                    } else {
                        steps.len() - begin
                    },
                    covered: steps.get(begin).zip(steps.last()).map_or(0., |(a, b)| {
                        (b.ts_sec.min(now_u) - a.ts_sec.max(now_u - width)).max(0.)
                    }),
                    burn: legacy * width / 3600.,
                    ..Default::default()
                }
            } else {
                agy_window(width)
            };
            let sustained_r = pace::report(if codex {
                legacy
            } else {
                window.burn * 3600. / width
            });
            let fixed = |span, legacy| {
                if codex {
                    return legacy;
                }
                let w = agy_window(span);
                if w.covered == 0.
                    || (w.age.is_some_and(|a| a <= 120.)
                        && (w.count >= 3 || w.covered >= 0.8 * span))
                {
                    w.burn * 3600. / span
                } else {
                    legacy
                }
            };
            let (r1, r6, r24) = (fixed(3600., r1), fixed(21600., r6), fixed(86400., r24));
            let available = |r: f64, calls: u64, h: f64| {
                (r > 0.
                    || calls > 0
                    || cache
                        .steps
                        .first()
                        .is_some_and(|a| a.ts_sec <= now_u - h * 1800.))
                .then_some(r)
            };
            let (trend, method) = pace::trend(
                pool == PoolCode::Gemini,
                [
                    available(r1, c1, 1.),
                    available(r6, c6, 6.),
                    available(r24, c24, 24.),
                ],
            );
            let (credits_mode, eff_credits, cr) = if pool == PoolCode::Codex {
                (
                    endpoint.credits_mode,
                    endpoint.credits,
                    Some(endpoint.rates),
                )
            } else {
                (false, None, None)
            };
            let reset = g.reset_ts_sec;
            let h_reset = if reset > 0 {
                let diff = (reset as f64 - now_u) / 3600.0;
                if diff > 0.0 {
                    Some(diff)
                } else {
                    None
                }
            } else {
                None
            };
            let rem = g.rem_pct;
            let burning = eff_credits
                .zip(cr)
                .filter(|(c, rates)| *c > 0.0 && rates.sustained >= 0.1);
            let credits_eta = burning.map(|(c, rates)| c / rates.sustained);
            let credits_pace = burning
                .zip(h_reset.filter(|&hr| hr > 0.25))
                .map(|((c, rates), hr)| rates.sustained / (c / hr));
            let uncertainty = g.last_anchor_rem_pct.and_then(|_| {
                let relative = fitter.anchor_validation[pool as usize].relative_error()?;
                let pending = (balance.effective_pending() as f64 / UBP_PER_PCT as f64).abs();
                Some((pending * relative.clamp(0.05, 1.0) * 1000.0).round() / 1000.0)
            });
            let eta = pace::eta(rem, sustained_r);
            let pace = pace::ratio(rem, sustained_r, h_reset);
            let trend_eta = pace::eta(rem, trend);
            let credit_window = cr.filter(|r| r.sustained >= 0.1).map(|r| r.sustained);
            let credit_basis = cr.and_then(|r| {
                [(r.r1, "1h"), (r.r6, "6h"), (r.r24, "24h")]
                    .into_iter()
                    .find(|(v, _)| *v >= 0.1)
            });
            let credit_trend = credit_basis.map(|(rate, _)| rate);
            let method = if credits_mode {
                credit_basis.map_or("unavailable", |(_, method)| method)
            } else {
                method
            };
            let credit_trend_eta = credit_trend.and_then(|r| pace::eta(eff_credits, r));
            let credit_trend_pace = credit_trend
                .zip(eff_credits.filter(|v| *v > 0.))
                .zip(h_reset.filter(|h| *h > 0.25))
                .map(|((r, c), h)| r / (c / h))
                .filter(|v| v.is_finite());
            let confidence = window.confidence(width);
            let source = if credits_mode {
                "credits"
            } else if codex {
                "legacy_codex"
            } else {
                window.source()
            };
            let forecast = json!({
                "unit":if credits_mode {"credits_per_hour"} else {"pct_per_hour"},
                "window":{
                    "window_sec":self.config.effective_pace_window_sec(),
                    "covered_sec":window.covered,
                    "burn_pct":window.burn,
                    "source":source,
                    "confidence":confidence,
                    "anchor_count":window.count,
                    "anchor_age_sec":window.age,
                    "pending_pct":window.pending,
                    "exhausts_before_reset":pace::before(if credits_mode {credits_eta}else{eta},h_reset),
                },
                "trend":{
                    "method":method,
                    "confidence":if method=="unavailable" {"unavailable"} else if cache.steps.first().is_some_and(|a|a.ts_sec<=now_u-3600.) && window.age.is_some_and(|a|a<=120.) {"high"} else {"low"},
                    "exhausts_before_reset":pace::before(if credits_mode {credit_trend_eta}else{trend_eta},h_reset),
                },
                "gemini_conversion":(pool==PoolCode::Gemini).then(||window.conversion())
            });
            let last_anchor_ts = if pool == PoolCode::Codex && g.last_anchor_ts > 0. {
                deciseconds(g.last_anchor_ts) as f64 / 10.
            } else {
                g.last_anchor_ts
            };
            let mut obj = json!({
                "rem_pct": rem,
                "last_anchor_ts": last_anchor_ts,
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
                "rate_sustained": sustained_r,
                "rate_1h": r1,
                "rate_6h": r6,
                "rate_24h": r24,
                "calls_1h": c1,
                "calls_6h": c6,
                "calls_24h":c24,
                "credits": eff_credits,
                "credits_mode": credits_mode,
                "credits_rate_live": cr.map(|r| r.live),
                "credits_rate_sustained":credit_window,
                "credits_rate_1h": cr.map(|r| r.r1),
                "credits_rate_6h": cr.map(|r| r.r6),
                "credits_rate_24h": cr.map(|r| r.r24),
                "credits_eta_hours": credits_eta,
                "credits_pace_ratio": credits_pace,
                "pace_ratio": pace,
                "eta_exhaust_hours": eta,
                "hours_until_reset": h_reset,
                "reset_time": g.reset_time,
                "bp_to_next_step": rem.map(|v| (v - v.floor()) * 100.0),
            });
            let Value::Object(extra) = json!({
                "rate_window":sustained_r,
                "eta_window_hours":eta,
                "pace_window_ratio":pace,
                "rate_trend":trend,
                "eta_trend_hours":trend_eta,
                "pace_trend_ratio":pace::ratio(rem,trend,h_reset),
                "forecast":forecast,
                "credits_rate_window":credit_window,
                "credits_eta_window_hours":credits_eta,
                "credits_pace_window_ratio":credits_pace,
                "credits_rate_trend":credit_trend,
                "credits_eta_trend_hours":credit_trend_eta,
                "credits_pace_trend_ratio":credit_trend_pace,
            }) else {
                unreachable!()
            };
            obj.as_object_mut().unwrap().extend(extra);
            obj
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

        let mut codex = build_pool_obj(PoolCode::Codex);
        let ratio = self
            .codex_credits
            .ratio
            .snapshot(self, &fitter, now_u, endpoint.credits);
        codex["credits_per_1pct"] = json!(ratio.cr_per_1pct);
        codex["credits_per_1m_equiv_out"] = json!(ratio.cr_per_1m_equiv_out);
        codex["credits_equiv_pct"] = json!(ratio.equivalent_pct_remaining);
        codex["credits_ratio_status"] = json!(ratio.status);
        codex["state_rev"] = json!(self.codex_state_rev);
        json!({
            "t": now_u,
            "updated_at": chrono::Utc::now().to_rfc3339(),
            "forecast_schema_version":1,
            "engine": "quota-node-rust",
            "daemon_gen": self.daemon_gen,
            "pace_window_sec": self.config.effective_pace_window_sec(),
            "node_id": self.config.node_id,
            "peer_sync_mode": self.config.peer_sync_mode,
            "codex": codex,
            "gemini": build_pool_obj(PoolCode::Gemini),
            "claude_agy": build_pool_obj(PoolCode::Claude),
            "active_flights": all_flights,
            "peers": peers_json,
        })
    }

    pub fn compacted_anchors(&self, now_u: f64) -> Vec<AnchorRecord> {
        let anchors = &self.persisted_anchors;
        // Thin only old idle AGY runs. A later correction can make any
        // Codex vote decisive for a rollover or credit confirmation.
        let now_ds = deciseconds(now_u);
        let mut latest = [0_i64; 3];
        for a in anchors.iter().filter(|a| {
            a.pool != PoolCode::Codex && a.eligible() && deciseconds(a.ts_sec) <= now_ds
        }) {
            let t = &mut latest[a.pool as usize];
            *t = (*t).max(deciseconds(a.ts_sec));
        }
        let cutoff = latest.map(|t| t.saturating_sub(CODEX_CORRECTION_HORIZON_DS));
        // AGY needs the highest version even when it is a legacy tombstone.
        let mut floors = HashMap::new();
        let mut readings = HashMap::new();
        let mut hours = HashMap::new();
        let mut keep = HashSet::new();
        let mut order = Vec::new();
        for (i, a) in anchors.iter().enumerate() {
            if a.pool == PoolCode::Codex {
                continue;
            }
            if !a.ts_sec.is_finite() || a.wire_values().is_none() {
                keep.insert(i);
                continue;
            }
            let source = (a.origin_node.as_str(), a.pool);
            if let Some(version) = a.source_version {
                let floor = floors.entry(source).or_insert((version, i));
                *floor = (*floor).max((version, i));
            }
            if a.floor_only {
                continue;
            }
            // Boundary retention below keeps every contender at tied ticks.
            // These indexes only select the latest tick for each sample.
            let sample_tick = (deciseconds(a.ts_sec), i);
            let winner = readings.entry(source).or_insert(sample_tick);
            *winner = (*winner).max(sample_tick);
            if sample_tick.0 < cutoff[a.pool as usize] {
                let hour = sample_tick.0.div_euclid(36_000);
                let sample = hours.entry((a.pool, hour)).or_insert(sample_tick);
                *sample = (*sample).max(sample_tick);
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
                || tick.div_euclid(36_000) != prev_tick.div_euclid(36_000)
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
        // Codex deduplicates exact versions. Preserve every vote and legacy
        // tombstone in arrival order, even below the highest version.
        anchors
            .iter()
            .enumerate()
            .filter(|(i, a)| {
                a.pool == PoolCode::Codex
                    || keep.contains(i)
                    || (!a.floor_only && deciseconds(a.ts_sec) >= cutoff[a.pool as usize])
            })
            .map(|(_, a)| a.clone())
            .collect()
    }

    // Copy only the numeric chart inputs. Do not pin the live Arcs across
    // worker execution: that would force the next append to invalidate them.
    fn warm_history(&self, now: f64) -> Option<Vec<HistoryReading>> {
        let mut pools = Vec::with_capacity(3);
        for pool in [PoolCode::Codex, PoolCode::Gemini, PoolCode::Claude] {
            let slot = self.official_steps_cache[pool as usize].try_lock().ok()?;
            let cache = slot.as_ref()?;
            if !cache.matches(pool, now) {
                return None;
            }
            pools.push(cache.steps.clone());
        }
        let mut readings = Vec::with_capacity(pools.iter().map(|s| s.len()).sum());
        for steps in pools {
            readings.extend(
                steps.iter().map(|step| {
                    HistoryReading::new(&self.persisted_anchors[step.source], step.floor)
                }),
            );
        }
        Some(readings)
    }

    pub fn history_snapshot(&self, hours: f64, now_u: f64) -> HistorySnapshot {
        let fitter = self.effective_fitter_at(now_u);
        let end = skew_end_ds(now_u);
        let idx = PoolCode::Codex as usize;
        let balance = &self.pending_balance[idx];
        let visible = deciseconds(self.pools[idx].last_anchor_ts) <= end
            && balance
                .by_time
                .last_key_value()
                .is_none_or(|(&tick, _)| tick <= end);
        let deferred = self
            .has_deferred_calibration(now_u)
            .then(|| DeferredHistory::capture(self, &fitter, now_u));
        let anchors = if deferred.is_none() {
            self.warm_history(now_u)
        } else {
            None
        };
        let anchors = anchors
            .map(HistoryAnchors::Resolved)
            .unwrap_or_else(|| HistoryAnchors::Raw(self.persisted_anchors.clone()));
        HistorySnapshot {
            daemon_gen: self.daemon_gen,
            pace_window_sec: self.config.effective_pace_window_sec(),
            codex_state_rev: self.codex_state_rev,
            pending: visible.then(|| balance.effective_pending()),
            deferred,
            hours,
            now_u,
            node_id: self.config.node_id.clone(),
            archive_dir: self.store.archive_dir.clone(),
            blocks: self.store.metrics.archive_blocks.clone(),
            interner: self.interner.clone(),
            kappa_ubp_per_ktok: fitter
                .profiles
                .iter()
                .map(|(model, p)| (model.clone(), p.kappa_ubp_per_ktok))
                .collect(),
            debits: self.debits.clone(),
            uncompacted_debits: self.uncompacted_debits.clone(),
            series: self.series.clone(),
            anchors,
        }
    }
}

impl HistorySnapshot {
    fn prepare(self) -> Result<PreparedHistory, String> {
        let (hours, now_u) = (self.hours, self.now_u);
        let mut kappa = self.kappa_ubp_per_ktok;
        if let (Some(deferred), HistoryAnchors::Raw(raw)) = (self.deferred, &self.anchors) {
            let view = deferred.resolve(
                CalibrationSource {
                    anchors: raw,
                    wal: &self.uncompacted_debits,
                    archive_dir: &self.archive_dir,
                    blocks: &self.blocks,
                },
                &self.node_id,
                &self.interner,
                now_u,
            )?;
            kappa = view
                .fitter
                .profiles
                .into_iter()
                .map(|(model, p)| (model, p.kappa_ubp_per_ktok))
                .collect();
        }
        let cutoff = if hours > 0.0 {
            now_u - hours * 3600.0
        } else {
            0.0
        };
        // Compare the actual serialized instants too. Multiplication by ten
        // can round a value just outside the range onto an integer tick.
        let first = deciseconds(cutoff);
        let viewport_end = deciseconds(now_u);
        let first = first.saturating_add(i64::from(first as f64 / 10. < cutoff));
        let viewport_end =
            viewport_end.saturating_sub(i64::from(viewport_end as f64 / 10. > now_u));
        // A sub-tick viewport may contain no legal output timestamp.
        let skew_end = if first <= viewport_end {
            skew_end_ds(now_u)
        } else {
            viewport_end
        };
        let visible = first..=skew_end;
        // Keep two hours of cycle context for AGY holds and glitches, plus
        // one older baseline per pool. Only visible ticks reach the chart.
        let context_start = first.saturating_sub(72_000);
        let mut first_pool_tick = [i64::MAX; 3];
        // Both paths preserve order within each pool. AGY also needs the
        // rounded-tick upper bound in addition to its raw-time live predicate.
        let live_end = skew_end_ds(now_u);
        let mut winners = match self.anchors {
            HistoryAnchors::Resolved(readings) => readings,
            HistoryAnchors::Raw(raw) => history_winners(raw.iter().filter(|a| {
                deciseconds(a.ts_sec) <= live_end
                    && (a.pool == PoolCode::Codex || a.ts_sec <= now_u + MAX_FUTURE_SKEW_SEC)
            }))
            .into_iter()
            .map(|w| HistoryReading::new(w.anchor, w.floor))
            .collect(),
        };
        let mut credits = CodexCredits::default();
        let mut tip = None;
        for w in &winners {
            if let Some(floor) = w.floor {
                credits.observe_balance(floor.latest_ds, w.auxiliary);
                tip = Some(floor);
            }
        }
        winners.retain(|w| w.tick <= skew_end);
        let pending = match (self.pending, tip) {
            (Some(amount), _) => amount,
            (None, Some(floor)) => projected_spend(
                PoolCode::Codex,
                floor.start_ds..=live_end,
                Some(floor),
                &self.uncompacted_debits,
                &self.archive_dir,
                &self.blocks,
            )?,
            _ => 0,
        };
        let codex_credits = credits.floor.map(CodexCreditsFloor::rounded);
        let codex_credits_mode = credits_active(
            tip.map(|f| f.rem_pct),
            pending,
            codex_credits,
            credits.rates(now_u, self.pace_window_sec),
        );
        let plateau_open = winners
            .iter()
            .rev()
            .filter_map(|w| w.floor)
            .find(|f| f.latest_ds <= first)
            .map(|f| f.start_ds);
        let mut baseline = [None; 3];
        for w in &winners {
            let idx = w.pool as usize;
            if w.tick >= context_start {
                first_pool_tick[idx] = first_pool_tick[idx].min(w.tick);
            } else if w.tick >= context_start.saturating_sub(864_000) {
                baseline[idx] = Some(w.tick);
            }
        }
        for (first, base) in first_pool_tick.iter_mut().zip(baseline) {
            if let Some(tick) = base {
                *first = tick;
            }
        }
        // Keep the opening of the active Codex plateau even when the baseline
        // itself is a repeated poll or a stale higher reading.
        let mut initial_cycles = [None; 3];
        let mut initial_codex_floor = None;
        let mut initial_codex_credits = None;
        winners.retain(|a| {
            let (tick, idx, floor) = (a.tick, a.pool as usize, a.floor);
            let start = first_pool_tick[idx];
            if tick >= start {
                return true;
            }
            if start == i64::MAX && a.pool != PoolCode::Codex {
                return false;
            }
            let sample = history_sample(a, initial_codex_floor);
            if a.pool == PoolCode::Codex {
                initial_codex_floor = floor;
                CodexCreditsFloor::observe(&mut initial_codex_credits, tick, a.auxiliary);
            }
            initial_cycles[idx] = Some(HistoryCycle::start(initial_cycles[idx], sample));
            false
        });
        let persisted_anchors = winners;
        let mut first_tick = first_pool_tick.into_iter().fold(first, i64::min);
        // Only the plateau reaching the viewport can need older debits.
        // Repeated confirmations preserve its original opening tick.
        if let Some(open) = plateau_open {
            first_tick = first_tick.min(open);
        }
        let ticks = first_tick..=skew_end;
        let mut discarded = DiscardedCodex::default();
        // The synthetic left edge samples the balance just like a real
        // poll. Include debits at that tick in its opening balance.
        discarded.boundaries.push(first);
        discarded
            .boundaries
            .extend(persisted_anchors.iter().map(|a| a.tick));
        // A delayed debit in any pool can leave a chart sample between
        // two older Codex debits that have fallen outside the event limit.
        discarded
            .boundaries
            .extend(self.debits.iter().map(|d| deciseconds(d.t)));
        discarded.boundaries.extend(
            self.series
                .iter()
                .filter_map(|p| p["t"].as_f64().map(deciseconds)),
        );
        discarded.boundaries.sort_unstable();
        discarded.boundaries.dedup();
        let mut floors: Vec<_> = initial_codex_floor.into_iter().collect();
        for floor in persisted_anchors.iter().filter_map(|a| a.floor) {
            if let Some(last) = floors.last_mut().filter(|f| f.start_ds == floor.start_ds) {
                *last = floor;
            } else {
                floors.push(floor);
            }
        }
        // The worker owns the raw WAL copy. Partition it in place and
        // account for discarded Codex rows before merging the archive.
        let mut uncompacted_debits = self.uncompacted_debits;
        uncompacted_debits.retain(|d| ticks.contains(&d.ts_ds));
        let wal_truncated = uncompacted_debits.len() > HISTORY_EVENT_LIMIT;
        if wal_truncated {
            uncompacted_debits.select_nth_unstable_by_key(HISTORY_EVENT_LIMIT, |d| {
                Reverse((d.ts_ds, d.event_ordinal))
            });
            for d in uncompacted_debits.drain(HISTORY_EVENT_LIMIT..) {
                if d.pool == PoolCode::Codex {
                    discarded.add(&floors, d.ts_ds, d.event_ordinal, d.actual_ubp);
                }
            }
        }
        Ok(PreparedHistory {
            daemon_gen: self.daemon_gen,
            codex_state_rev: self.codex_state_rev,
            codex_credits_mode,
            codex_credits,
            floors,
            discarded,
            viewport_end,
            hours,
            now_u,
            archive_dir: self.archive_dir,
            blocks: self.blocks,
            interner: self.interner,
            kappa_ubp_per_ktok: kappa,
            debits: self
                .debits
                .into_iter()
                .filter(|d| ticks.contains(&deciseconds(d.t)))
                .collect(),
            uncompacted_debits,
            wal_truncated,
            series: self
                .series
                .into_iter()
                .filter(|p| {
                    p["t"]
                        .as_f64()
                        .is_some_and(|t| visible.contains(&deciseconds(t)))
                })
                .collect(),
            persisted_anchors,
            initial_cycles,
            initial_codex_floor,
            initial_codex_credits,
            ticks: visible,
            attribution_ticks: ticks,
        })
    }
}

// Future anchors may have pruned live pending debits. Reconstruct just
// the visible interval and count WAL/archive overlap once.
fn projected_spend(
    pool: PoolCode,
    ticks: std::ops::RangeInclusive<i64>,
    floor: Option<CodexFloor>,
    wal: &[ColumnarDebitRecord],
    archive_dir: &std::path::Path,
    blocks: &[ArchiveBlockInfo],
) -> Result<i128, String> {
    let mut seen = HashSet::new();
    let (mut before, mut after) = (0, 0);
    let mut add = |d: &ColumnarDebitRecord| {
        if d.pool == pool && ticks.contains(&d.ts_ds) && seen.insert(d.event_ordinal) {
            if floor.is_some_and(|f| d.ts_ds < f.confirmed_ds) {
                before += i128::from(d.actual_ubp);
            } else {
                after += i128::from(d.actual_ubp);
            }
        }
    };
    wal.iter().for_each(&mut add);
    AppendOnlyStore::read_archived_debits_in_range(archive_dir, blocks, ticks.clone(), |d| {
        add(d);
        Ok(())
    })?;
    Ok(floor.map_or(after, |f| f.effective_pending(before, after)))
}

const HISTORY_EVENT_LIMIT: usize = 120_000;

struct DiscardedInterval {
    sum_ubp: i128,
    through: i64,
}

#[derive(Default)]
struct DiscardedCodex {
    ordinals: HashSet<u64>,
    boundaries: Vec<i64>,
    // Plateau opening, next sample index (or tail), and which side
    // of the confirmation cap the debit belongs to.
    intervals: BTreeMap<(i64, usize, bool), DiscardedInterval>,
}

impl DiscardedCodex {
    fn add(&mut self, floors: &[CodexFloor], tick: i64, ordinal: u64, amount: i64) {
        let i = floors.partition_point(|f| f.start_ds <= tick);
        if i == 0 || !self.ordinals.insert(ordinal) {
            return;
        }
        let floor = floors[i - 1];
        let next = self.boundaries.partition_point(|&t| t < tick);
        let interval = self
            .intervals
            .entry((floor.start_ds, next, tick >= floor.confirmed_ds))
            .or_insert(DiscardedInterval {
                sum_ubp: 0,
                through: tick,
            });
        interval.through = interval.through.max(tick);
        interval.sum_ubp += i128::from(amount);
    }
}

pub(crate) struct ProjectedCalibration {
    revision: u64,
    sampled_at: f64,
    next: f64,
    view: CalibrationProjection,
}

impl ProjectedCalibration {
    fn matches(&self, node: &NodeState, now: f64) -> bool {
        self.revision == node.calibration_revision
            && self.sampled_at <= now
            && now + MAX_FUTURE_SKEW_SEC < self.next
    }

    pub(crate) fn rates(&self, interner: &StringInterner) -> HashMap<u16, i64> {
        interner
            .all_models()
            .into_iter()
            .filter_map(|(id, name)| {
                self.view
                    .fitter
                    .profiles
                    .get(&name)
                    .map(|p| (id, p.kappa_ubp_per_ktok))
            })
            .collect()
    }
}

pub(crate) struct CalibrationRebuild {
    revision: u64,
    now: f64,
    node_id: String,
    interner: StringInterner,
    deferred: DeferredHistory,
    anchors: Vec<AnchorRecord>,
    wal: Vec<ColumnarDebitRecord>,
    blocks: Vec<ArchiveBlockInfo>,
}

impl CalibrationRebuild {
    pub(crate) fn capture(node: &NodeState, fit: &ConsensusFitter, now: f64) -> Self {
        let deferred = DeferredHistory::capture(node, fit, now);
        let mut starts = [None; 3];
        for pool in [PoolCode::Codex, PoolCode::Gemini, PoolCode::Claude] {
            let i = pool as usize;
            let from = if pool == PoolCode::Codex {
                deferred.codex_from
            } else {
                deferred.agy_from[i]
                    .filter(|&t| t <= now + MAX_FUTURE_SKEW_SEC)
                    .map(deciseconds)
            };
            starts[i] =
                from.map(|t| node.calibration[i].map_or(t, |(opening, ..)| deciseconds(opening)));
        }
        let first = starts.iter().flatten().min().copied().unwrap_or(i64::MAX);
        Self {
            revision: node.calibration_revision,
            now,
            node_id: node.config.node_id.clone(),
            interner: node.interner.clone(),
            // Codex resolution needs the preceding floor. AGY only needs its deferred suffix.
            anchors: node
                .persisted_anchors
                .iter()
                .filter(|a| {
                    if a.pool == PoolCode::Codex {
                        deferred.codex_from.is_some() || deciseconds(a.ts_sec) > skew_end_ds(now)
                    } else {
                        deferred.agy_from[a.pool as usize].is_some_and(|from| a.ts_sec >= from)
                    }
                })
                .cloned()
                .collect(),
            deferred,
            wal: node
                .uncompacted_debits
                .iter()
                .filter(|d| starts[d.pool as usize].is_some_and(|start| d.ts_ds >= start))
                .cloned()
                .collect(),
            blocks: node
                .store
                .metrics
                .archive_blocks
                .iter()
                .filter(|b| b.max_ts_ds >= first)
                .cloned()
                .collect(),
        }
    }

    pub(crate) fn run(
        self,
        archive_dir: &std::path::Path,
    ) -> Result<(Box<ProjectedCalibration>, StringInterner), String> {
        let next = self
            .anchors
            .iter()
            .map(|a| {
                if a.pool == PoolCode::Codex {
                    deciseconds(a.ts_sec) as f64 / 10.
                } else {
                    a.ts_sec
                }
            })
            .filter(|&t| t > self.now + MAX_FUTURE_SKEW_SEC)
            .fold(f64::INFINITY, f64::min);
        let view = self.deferred.resolve(
            CalibrationSource {
                anchors: &self.anchors,
                wal: &self.wal,
                archive_dir,
                blocks: &self.blocks,
            },
            &self.node_id,
            &self.interner,
            self.now,
        )?;
        Ok((
            Box::new(ProjectedCalibration {
                revision: self.revision,
                sampled_at: self.now,
                next,
                view,
            }),
            self.interner,
        ))
    }
}

impl DeferredHistory {
    fn capture(node: &NodeState, fitter: &ConsensusFitter, now: f64) -> Self {
        Self {
            codex_from: node.codex_skipped_from.filter(|&t| t <= skew_end_ds(now)),
            agy_from: node.agy_deferred_from,
            view: CalibrationProjection::capture(node, fitter.clone()),
            cutoff: node.codex_cal_cutoff.clone(),
        }
    }

    fn resolve(
        self,
        source: CalibrationSource<'_>,
        node_id: &str,
        interner: &StringInterner,
        now: f64,
    ) -> Result<CalibrationProjection, String> {
        let Self {
            codex_from,
            agy_from,
            mut view,
            cutoff,
        } = self;
        if let Some(from) = codex_from {
            let mut batch = DeferredBatch::load(
                from,
                view.calibration[PoolCode::Codex as usize],
                now,
                source.anchors,
                source.wal,
                source.archive_dir,
                source.blocks,
            )?;
            view.replay(&mut batch, node_id, interner, &cutoff, now);
        }
        for pool in [PoolCode::Gemini, PoolCode::Claude] {
            let idx = pool as usize;
            if let Some((mut batch, _)) =
                source.agy_batch(pool, now, agy_from[idx], view.calibration[idx])?
            {
                view.replay(&mut batch, node_id, interner, &cutoff, now);
            }
        }
        Ok(view)
    }
}

struct DeferredHistory {
    codex_from: Option<i64>,
    agy_from: [Option<f64>; 3],
    view: CalibrationProjection,
    cutoff: HashMap<i64, u64>,
}

// Captured while holding the state read lock. Immutable series points are
// shared; all filtering, resolution, archive reads and JSON edits run off-lock.
pub struct HistorySnapshot {
    daemon_gen: u64,
    pace_window_sec: u64,
    codex_state_rev: u64,
    pending: Option<i128>,
    deferred: Option<DeferredHistory>,
    hours: f64,
    now_u: f64,
    node_id: String,
    archive_dir: std::path::PathBuf,
    blocks: Vec<ArchiveBlockInfo>,
    interner: StringInterner,
    kappa_ubp_per_ktok: HashMap<String, i64>,
    debits: VecDeque<DebitRow>,
    uncompacted_debits: Vec<ColumnarDebitRecord>,
    series: VecDeque<Arc<Value>>,
    anchors: HistoryAnchors,
}

enum HistoryAnchors {
    Raw(Vec<AnchorRecord>),
    Resolved(Vec<HistoryReading>),
}

struct HistoryReading {
    tick: i64,
    pool: PoolCode,
    rem_pct: f64,
    reset_ts_sec: i64,
    // Only Gemini needs the short window, only Codex uses a credit balance.
    auxiliary: Option<f64>,
    floor: Option<CodexFloor>,
}
impl HistoryReading {
    fn new(a: &AnchorRecord, floor: Option<CodexFloor>) -> Self {
        Self {
            tick: deciseconds(a.ts_sec),
            pool: a.pool,
            rem_pct: a.rem_pct,
            reset_ts_sec: a.reset_ts_sec,
            auxiliary: if floor.is_some() {
                a.credits
            } else {
                a.window_5h_pct
            },
            floor,
        }
    }
}

struct PreparedHistory {
    daemon_gen: u64,
    codex_state_rev: u64,
    codex_credits_mode: bool,
    codex_credits: Option<f64>,
    floors: Vec<CodexFloor>,
    discarded: DiscardedCodex,
    viewport_end: i64,
    attribution_ticks: std::ops::RangeInclusive<i64>,
    hours: f64,
    now_u: f64,
    archive_dir: std::path::PathBuf,
    blocks: Vec<ArchiveBlockInfo>,
    interner: StringInterner,
    kappa_ubp_per_ktok: HashMap<String, i64>,
    debits: Vec<DebitRow>,
    uncompacted_debits: Vec<ColumnarDebitRecord>,
    wal_truncated: bool,
    series: Vec<Arc<Value>>,
    persisted_anchors: Vec<HistoryReading>,
    initial_cycles: [Option<HistoryCycle>; 3],
    initial_codex_floor: Option<CodexFloor>,
    initial_codex_credits: Option<CodexCreditsFloor>,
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

#[derive(Clone, Copy)]
struct ResolvedAnchor<'a> {
    anchor: &'a AnchorRecord,
    floor: Option<CodexFloor>,
}

fn history_winners<'a>(anchors: impl Iterator<Item = &'a AnchorRecord>) -> Vec<ResolvedAnchor<'a>> {
    history_winners_with_origins(anchors, &mut HashMap::new())
}

fn history_winners_with_origins<'a>(
    anchors: impl Iterator<Item = &'a AnchorRecord>,
    incarnations: &mut HashMap<String, Option<u32>>,
) -> Vec<ResolvedAnchor<'a>> {
    let (codex, mut others): (Vec<_>, Vec<_>) = anchors
        .filter(|a| a.eligible())
        .partition(|a| a.pool == PoolCode::Codex);
    let mut winners: Vec<_> = resolve_codex_with_origins(codex.into_iter(), incarnations)
        .into_iter()
        .map(|(floor, anchor)| ResolvedAnchor {
            anchor,
            floor: Some(floor),
        })
        .collect();
    if others.is_empty() {
        return winners;
    }
    // Other pools have no Codex cycle or incarnation cutoff.
    let key = |a: &AnchorRecord| (deciseconds(a.ts_sec), a.pool as usize);
    others.sort_by_key(|a| (key(a), a.origin_node.as_str()));
    others.dedup_by(|next, current| {
        if key(next) != key(current) || next.origin_node != current.origin_node {
            return false;
        }
        if next.rank().replaces(current.rank()) {
            *current = *next;
        }
        true
    });
    winners.extend(others.chunk_by(|a, b| key(a) == key(b)).map(|tick| {
        let anchor = tick.iter().copied().max_by_key(|a| a.rank()).unwrap();
        ResolvedAnchor {
            anchor,
            floor: None,
        }
    }));
    winners.sort_by_key(|w| key(w.anchor));
    winners
}

#[derive(Clone, Copy, Debug)]
struct HistorySample {
    tick: i64,
    rem: f64,
    reset: i64,
    codex: Option<CycleTransition>,
    first_dated_rise: bool,
}

fn history_sample(a: &HistoryReading, previous: Option<CodexFloor>) -> HistorySample {
    let (tick, floor) = (a.tick, a.floor);
    // A first dated rise splits attribution, but both intervals use the
    // resolved floor until a genuine rollover changes it.
    let first_dated_rise = previous.zip(floor).is_some_and(|(prev, cur)| {
        prev.cycle_base == 0 && cur.cycle_base > 0 && a.rem_pct > cur.rem_pct + 0.01
    });
    HistorySample {
        tick,
        rem: floor.map_or(a.rem_pct, |f| f.rem_pct),
        // An absent reset leaves the most recent deadline correction intact.
        reset: a.reset_ts_sec,
        codex: floor.map(|f| CycleTransition {
            base: f.cycle_base,
            new_cycle: f.new_cycle,
            awaiting_reset: f.bind_next_reset,
        }),
        first_dated_rise,
    }
}

#[derive(Clone, Copy)]
struct HistoryCycle {
    base: i64,
    awaiting_reset: bool,
    deadline: i64,
    tick: i64,
    rem: f64,
}

impl HistoryCycle {
    fn start(previous: Option<Self>, sample: HistorySample) -> Self {
        if let Some(mut cycle) = previous {
            if cycle.extend(sample) {
                return cycle;
            }
        }
        Self::open(sample)
    }

    fn open(sample: HistorySample) -> Self {
        let deadline = live_cycle_reset(sample.reset, sample.tick);
        let awaiting_reset = sample.codex.is_some_and(|c| c.awaiting_reset);
        Self {
            base: sample.codex.map_or(deadline, |c| c.base),
            awaiting_reset,
            deadline: if awaiting_reset { 0 } else { deadline },
            tick: sample.tick,
            rem: sample.rem,
        }
    }

    fn extend(&mut self, sample: HistorySample) -> bool {
        let tick = sample.tick;
        let reset = live_cycle_reset(sample.reset, tick);
        let advanced = is_reset_advance(self.base, reset);
        let split = match sample.codex {
            Some(c) => c.new_cycle || sample.first_dated_rise,
            None => {
                advanced
                    || (self.deadline == 0 && reset > 0 && sample.rem > self.rem + 0.01)
                    || quota_rollover(false, self.rem, sample.rem)
                    || tick.saturating_sub(self.tick) > 45_000
            }
        };
        if split {
            // A cycle-ending poll can tighten the old deadline, never extend it.
            if reset > 0 && !advanced && (self.deadline == 0 || reset < self.deadline) {
                self.deadline = reset;
            }
            return false;
        }
        // Correct a known deadline before testing this tick. The first
        // reported deadline can cap credit but cannot split its own poll.
        let had_deadline = self.deadline > 0;
        if let Some(c) = sample.codex {
            self.base = c.base;
            self.awaiting_reset = c.awaiting_reset;
        } else if !had_deadline && reset > 0 {
            self.base = reset;
        }
        if reset > 0 && !self.awaiting_reset {
            self.deadline = reset;
        }
        if had_deadline && tick >= self.deadline.saturating_mul(10) {
            return false;
        }
        self.tick = tick;
        self.rem = sample.rem;
        true
    }
}

// Borrow names from the snapshot while merging. Only the recent 80 rows
// need formatted timestamps. RAM rows retain their original display fields.
struct HistoryDebit<'a> {
    t: f64,
    ts: Option<&'a str>,
    origin_node: &'a str,
    channel: &'a str,
    model: &'a str,
    pool: PoolCode,
    delta_bp: f64,
    equiv_out_tokens: u64,
    elapsed_sec: f64,
}

impl<'a> From<&'a DebitRow> for HistoryDebit<'a> {
    fn from(d: &'a DebitRow) -> Self {
        Self {
            t: d.t,
            ts: Some(&d.ts),
            origin_node: &d.origin_node,
            channel: &d.channel,
            model: &d.model,
            pool: d.pool,
            delta_bp: d.delta_bp,
            equiv_out_tokens: d.equiv_out_tokens,
            elapsed_sec: d.elapsed_sec,
        }
    }
}

type HistoryRow<'a> = ((i64, u64), HistoryDebit<'a>);

// Stable ordering keeps RAM display fields ahead of matching WAL/archive
// records. Compact in bounded batches, independent of archive block order.
fn compact_history_rows(
    rows: &mut Vec<HistoryRow<'_>>,
    floors: &[CodexFloor],
    discarded: &mut DiscardedCodex,
) -> bool {
    rows.sort_by_key(|r| r.0);
    rows.dedup_by_key(|r| r.0);
    let excess = rows.len().saturating_sub(HISTORY_EVENT_LIMIT);
    for ((tick, ordinal), row) in rows.drain(..excess) {
        if row.pool == PoolCode::Codex {
            discarded.add(
                floors,
                tick,
                ordinal,
                (row.delta_bp * UBP_PER_BP as f64).round() as i64,
            );
        }
    }
    excess != 0
}

fn serialize_model<S: serde::Serializer>(model: &str, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(model)
}

// Preserve the original sorted JSON keys and omit unlinked on actual debits.
#[derive(Serialize)]
struct BucketEvent {
    bp: f64,
    dur: f64,
    #[serde(serialize_with = "serialize_model")]
    model: Arc<str>,
    pool: &'static str,
    t: f64,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    unlinked: bool,
}

// A held reservation is not a confirmation. Debit attribution spans the
// entire half-open interval between changes in the unheld level.
#[expect(clippy::too_many_arguments)]
fn unlinked_events(
    pool: PoolCode,
    samples: &[HistorySample],
    mut initial_cycle: Option<HistoryCycle>,
    initial_codex_floor: Option<CodexFloor>,
    rows: &[HistoryRow<'_>],
    kappa_ubp_per_ktok: &HashMap<String, i64>,
    truncated: bool,
    ticks: &std::ops::RangeInclusive<i64>,
    events: &mut Vec<BucketEvent>,
) {
    const EPS: f64 = 1e-6;
    let codex = pool == PoolCode::Codex;
    let mut remaining = samples;
    while let Some(&first) = remaining.first() {
        // A new opening poll cannot revive a cycle that expired before the window.
        let previous = initial_cycle
            .take()
            .filter(|c| c.deadline == 0 || first.tick < c.deadline.saturating_mul(10));
        let continued = previous.and_then(|mut cycle| cycle.extend(first).then_some(cycle));
        let mut state = continued.unwrap_or_else(|| HistoryCycle::open(first));
        let mut len = 1;
        for &sample in &remaining[1..] {
            if !state.extend(sample) {
                break;
            }
            len += 1;
        }
        let cycle_deadline = state.deadline;
        let (cycle, rest) = remaining.split_at(len);
        remaining = rest;
        let mut knots = Vec::with_capacity(cycle.len());
        if codex {
            // Quantize official levels only after resolving fractional
            // rollovers and deadline corrections for the entire interval.
            let mut floor = continued
                .and(initial_codex_floor)
                .map_or(f64::INFINITY, |f| f.rem_pct.round());
            for sample in cycle {
                floor = floor.min(sample.rem.round());
                knots.push((sample.tick, floor));
            }
        } else {
            let mut suffix = f64::NEG_INFINITY;
            for (i, sample) in cycle.iter().enumerate().rev() {
                let raw = sample.rem;
                let clean = if i == 0 || i + 1 == cycle.len() {
                    raw
                } else {
                    raw.min(cycle[i - 1].rem.max(cycle[i + 1].rem))
                };
                suffix = suffix.max(clean);
                if clean >= suffix - EPS {
                    knots.push((sample.tick, suffix));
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
                .min(remaining.first().map_or(i64::MAX, |next| next.tick));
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
            if prev >= cur || (truncated && rows.first().is_none_or(|((t, _), _)| prev <= *t)) {
                continue;
            }
            let drop_bp = (before - after) * 100.0;
            let mut local_bp = 0.0;
            for ((ts, _), d) in rows[rows.partition_point(|((tick, _), _)| *tick < prev)
                ..rows.partition_point(|((tick, _), _)| *tick < cur)]
                .iter()
                .filter(|(_, d)| d.pool == pool)
            {
                // Use the current fit only for attribution, preserving the displayed debit.
                let kappa = kappa_ubp_per_ktok.get(d.model).copied().unwrap_or(0);
                let fitted_bp =
                    (d.equiv_out_tokens as f64 / 1000.0) * (kappa as f64 / UBP_PER_BP as f64);
                let bp = d.delta_bp.max(fitted_bp);
                local_bp += bp;
                if !codex {
                    credits.push((*ts, bp));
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
                events.push(BucketEvent {
                    t: cur as f64 / 10.0,
                    pool: pool.as_str(),
                    model: "__unlinked__".into(),
                    bp: (deficit * 100.0).round() / 100.0,
                    dur: (cur.saturating_sub(prev) as f64 / 10.0).clamp(60.0, 3600.0),
                    unlinked: true,
                });
            }
        }
    }
}

// Match the sorted JSON keys of the original Value response. Keep the
// dense chart numeric until serialization instead of allocating a map per tick.
#[derive(Default, Serialize)]
struct HistoryPoint {
    claude_weekly_pct: Option<f64>,
    codex_anchor_ts: Option<f64>,
    codex_credits: Option<f64>,
    codex_credits_ts: Option<f64>,
    codex_server_pct: Option<f64>,
    codex_smooth_pct: Option<f64>,
    gemini_5h_pct: Option<f64>,
    gemini_weekly_pct: Option<f64>,
    kind: Cow<'static, str>,
    t: f64,
}

impl HistoryPoint {
    fn fold(&mut self, later: Self) {
        self.kind = later.kind;
        self.claude_weekly_pct = later.claude_weekly_pct.or(self.claude_weekly_pct);
        self.codex_anchor_ts = later.codex_anchor_ts.or(self.codex_anchor_ts);
        self.codex_credits = later.codex_credits.or(self.codex_credits);
        self.codex_credits_ts = later.codex_credits_ts.or(self.codex_credits_ts);
        self.codex_server_pct = later.codex_server_pct.or(self.codex_server_pct);
        self.codex_smooth_pct = later.codex_smooth_pct.or(self.codex_smooth_pct);
        self.gemini_5h_pct = later.gemini_5h_pct.or(self.gemini_5h_pct);
        self.gemini_weekly_pct = later.gemini_weekly_pct.or(self.gemini_weekly_pct);
    }
}

fn history_point(tick: i64, kind: &'static str) -> HistoryPoint {
    HistoryPoint {
        t: tick as f64 / 10.,
        kind: Cow::Borrowed(kind),
        ..Default::default()
    }
}

#[derive(Serialize)]
struct HistoryOutput {
    bucket_events: Vec<BucketEvent>,
    codex_credits: Option<f64>,
    codex_credits_mode: bool,
    codex_state_rev: u64,
    daemon_gen: u64,
    event_limit: usize,
    has_unlinked: bool,
    hours: f64,
    recent_debits: Vec<Value>,
    series: Vec<HistoryPoint>,
    t: f64,
    truncated: bool,
}
impl HistoryOutput {
    fn ipc_bytes(self) -> Result<Vec<u8>, String> {
        #[derive(Serialize)]
        struct Reply {
            data: HistoryOutput,
            ok: bool,
        }
        let mut bytes =
            Vec::with_capacity(self.series.len() * 260 + self.bucket_events.len() * 96 + 8192);
        serde_json::to_writer(
            &mut bytes,
            &Reply {
                data: self,
                ok: true,
            },
        )
        .map_err(|e| e.to_string())?;
        Ok(bytes)
    }
}

fn codex_series_pct(rem: f64) -> f64 {
    ((remaining_ubp(rem, 0) + 5) / 10) as f64 / 10_000.
}

pub(crate) fn is_codex_ubp_exhausted(rem_ubp: i64) -> bool {
    // 504 UBP is the last value that rounds half-up to 0.0050%.
    rem_ubp <= 504
}

fn codex_exhausted(base: f64, pending: i128) -> bool {
    is_codex_ubp_exhausted(remaining_ubp(base, pending) as i64)
}

// Include each discarded interval at its last debit. The partition boundaries
// guarantee the same balance at every retained poll as individual replay.
fn codex_history_debits<'a>(
    rows: &'a [HistoryRow<'_>],
    discarded: &'a DiscardedCodex,
    start: i64,
    end: i64,
) -> impl Iterator<Item = (i64, i128)> + 'a {
    rows[rows.partition_point(|((tick, _), _)| *tick < start)
        ..rows.partition_point(|((tick, _), _)| *tick <= end)]
        .iter()
        .filter(|(_, row)| row.pool == PoolCode::Codex)
        .map(|((tick, _), row)| (*tick, (row.delta_bp * UBP_PER_BP as f64).round() as i128))
        .chain(
            discarded
                .intervals
                .range((start, 0, false)..=(start, usize::MAX, true))
                .filter(move |(_, interval)| interval.through <= end)
                .map(|(_, interval)| (interval.through, interval.sum_ubp)),
        )
}

#[expect(clippy::too_many_arguments)]
fn rebuild_codex_series(
    series: &mut BTreeMap<i64, HistoryPoint>,
    floors: &[CodexFloor],
    anchor_ticks: impl Iterator<Item = i64>,
    credit_levels: BTreeMap<i64, f64>,
    discarded: &DiscardedCodex,
    rows: &[HistoryRow<'_>],
    visible: &std::ops::RangeInclusive<i64>,
    viewport_end: i64,
) {
    if visible.is_empty() {
        return;
    }
    // Arrival-order Codex fields were discarded when importing RAM points.
    series.retain(|_, point| {
        if point.kind == "server_step" {
            if point.gemini_weekly_pct.is_none()
                && point.gemini_5h_pct.is_none()
                && point.claude_weekly_pct.is_none()
            {
                return false;
            }
            point.kind = Cow::Borrowed("agy_poll");
        }
        true
    });
    // Confirmations use true ticks. Fold them in order before clipping so
    // interpolation and the outage threshold both use the plotted distances.
    let mut display_credit_levels = BTreeMap::new();
    for (orig_ts, value) in credit_levels {
        display_credit_levels.insert(orig_ts.min(viewport_end), (value, orig_ts));
    }
    let from = *visible.start();
    let edge_credit = display_credit_levels
        .range(..from)
        .next_back()
        .zip(display_credit_levels.range(from..).next())
        .and_then(
            |((&prior, &(balance, prior_orig_ts)), (&next, &(value, _)))| {
                let span = next.saturating_sub(prior);
                let delta = value - balance;
                (next > from && span <= 45_000 && (delta * 100.).round() < 5000.).then(|| {
                    (
                        balance + delta * from.saturating_sub(prior) as f64 / span as f64,
                        prior_orig_ts,
                    )
                })
            },
        );
    if let Some(edge) = edge_credit {
        display_credit_levels.insert(from, edge);
    }
    for (&tick, &(value, orig_ts)) in display_credit_levels.range(from..) {
        let point = series
            .entry(tick)
            .or_insert_with(|| history_point(tick, "server_step"));
        point.codex_credits = Some(value);
        point.codex_credits_ts = Some(orig_ts as f64 / 10.);
        if orig_ts > viewport_end {
            // Sample the quota at the true observation before folding it too.
            series
                .entry(orig_ts)
                .or_insert_with(|| history_point(orig_ts, "server_step"));
        }
    }
    // Repeated official polls can advance the observation time without
    // opening a new plateau. Walk the resolved winners alongside the samples.
    let mut anchor_ticks = anchor_ticks.peekable();
    let mut anchor_ds = None;
    for (i, &floor) in floors.iter().enumerate() {
        let start = floor.start_ds;
        let end = floors
            .get(i + 1)
            .map_or(*visible.end(), |next| next.start_ds.saturating_sub(1));
        let left = start.max(*visible.start());
        if left > end {
            continue;
        }
        // Group simultaneous debits before sampling. A stale higher poll
        // extends the visible plateau without confirming any new debits.
        let mut samples = BTreeMap::<i64, i128>::new();
        for (tick, amount) in codex_history_debits(rows, discarded, start, end) {
            *samples.entry(tick).or_default() += amount;
        }
        let first_debit = samples.range(left..).next().map(|(&t, _)| t);
        let last_debit = samples.last_key_value().map(|(&t, _)| t);
        if floor.latest_ds >= left || samples.range(..left).next().is_some() {
            samples.entry(left).or_default();
        }
        if (left..=end).contains(&floor.latest_ds) {
            samples.entry(floor.latest_ds).or_default();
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
            let rem = remaining_ubp(floor.rem_pct, pending) as i64;
            if Some(tick) != first_debit
                && Some(tick) != last_debit
                && tick != floor.latest_ds
                && !series.contains_key(&tick)
                // Keep the first sample after a gap that breaks the chart line.
                && last_emitted.is_some_and(|(t, prev): (i64, i64)| {
                    tick.saturating_sub(t) <= 45_000
                        && (prev - rem).abs() < UBP_PER_BP
                        && is_codex_ubp_exhausted(prev) == is_codex_ubp_exhausted(rem)
                })
            {
                continue;
            }
            let point = series
                .entry(tick)
                .or_insert_with(|| history_point(tick, "codex_debit"));
            if tick == start {
                point.kind = Cow::Borrowed("server_step");
            }
            while let Some(t) = anchor_ticks.next_if(|&t| t <= tick) {
                anchor_ds = Some(t);
            }
            point.codex_anchor_ts = Some(anchor_ds.unwrap_or(start) as f64 / 10.);
            point.codex_server_pct = Some(floor.rem_pct.round());
            point.codex_smooth_pct = Some(codex_series_pct(rem as f64 / UBP_PER_PCT as f64));
            // The folded right edge must show the confirmed balance when
            // spending in the skew window exhausts the remaining quota.
            if tick > viewport_end && Some(tick) == last_debit && is_codex_ubp_exhausted(rem) {
                if let Some((_, &(balance, orig_ts))) = display_credit_levels.last_key_value() {
                    if orig_ts <= tick {
                        point.codex_credits = Some(balance);
                        point.codex_credits_ts = Some(orig_ts as f64 / 10.);
                    }
                }
            }
            last_emitted = Some((tick, rem));
        }
    }
}

impl HistorySnapshot {
    #[cfg(test)]
    pub(crate) fn history_ipc_bytes(self, sparkline_only: bool) -> Result<Vec<u8>, String> {
        self.timed_history_ipc_bytes(sparkline_only, &mut Default::default(), || false)
    }

    pub(crate) fn timed_history_ipc_bytes(
        self,
        sparkline_only: bool,
        timing: &mut crate::observe::HistoryTiming,
        cancelled: impl Fn() -> bool,
    ) -> Result<Vec<u8>, String> {
        let check = || {
            if cancelled() {
                Err("history client disconnected".to_owned())
            } else {
                Ok(())
            }
        };
        check()?;
        let output = self.prepare()?.build_timed(sparkline_only, timing, check)?;
        check()?;
        let encode = std::time::Instant::now();
        let bytes = output.ipc_bytes();
        timing.encode_us = encode.elapsed().as_micros() as u64;
        bytes
    }

    pub fn build_history_json(self) -> Result<Value, String> {
        self.build_history_json_opts(false)
    }

    pub fn build_history_json_opts(self, sparkline_only: bool) -> Result<Value, String> {
        self.prepare()?.build_history_json_opts(sparkline_only)
    }
}

impl PreparedHistory {
    fn build_history_json_opts(self, sparkline_only: bool) -> Result<Value, String> {
        serde_json::to_value(self.build(sparkline_only)?).map_err(|e| e.to_string())
    }

    fn build(self, sparkline_only: bool) -> Result<HistoryOutput, String> {
        self.build_timed(sparkline_only, &mut Default::default(), || Ok(()))
    }

    fn build_timed(
        self,
        sparkline_only: bool,
        timing: &mut crate::observe::HistoryTiming,
        check: impl Fn() -> Result<(), String>,
    ) -> Result<HistoryOutput, String> {
        check()?;
        let mut series = BTreeMap::new();
        for point in self.series {
            if let Some(tick) = point["t"]
                .as_f64()
                .map(deciseconds)
                .filter(|t| self.ticks.contains(t))
            {
                series.insert(
                    tick,
                    HistoryPoint {
                        kind: Cow::Owned(point["kind"].as_str().unwrap_or_default().to_owned()),
                        t: tick as f64 / 10.,
                        gemini_weekly_pct: point["gemini_weekly_pct"].as_f64(),
                        gemini_5h_pct: point["gemini_5h_pct"].as_f64(),
                        claude_weekly_pct: point["claude_weekly_pct"].as_f64(),
                        ..Default::default()
                    },
                );
            }
        }
        // Restore official points evicted by debit traffic. Combine simultaneous
        // pools into one chart sample, keeping the winning reading for each.
        let mut official: [Vec<HistorySample>; 3] = Default::default();
        let floors = self.floors;
        let mut credits = self.initial_codex_credits;
        let mut credit_levels = BTreeMap::new();
        if let Some(c) = credits {
            credit_levels.insert(c.low_ts_ds, c.rounded());
        }
        let mut first_credit = None;
        let mut last_credit: Option<(i64, f64)> = None;
        let mut show_credit_span = false;
        let mut credit_endpoints = BTreeMap::new();
        // The snapshot already excluded stale cycles across the prefix,
        // baseline and visible ticks, including the attribution samples.
        let mut previous_floor = self.initial_codex_floor;
        for a in &self.persisted_anchors {
            let (ts, floor) = (a.tick, a.floor);
            let idx = a.pool as usize;
            if !sparkline_only || floor.is_some() {
                official[idx].push(history_sample(a, previous_floor));
            }
            if let Some(floor) = floor {
                previous_floor = Some(floor);
                let before = credits;
                CodexCreditsFloor::observe(&mut credits, ts, a.auxiliary);
                if let (Some(prev), Some(cur)) = (before, credits) {
                    if prev.balance_x100 != cur.balance_x100 {
                        credit_levels.insert(prev.low_ts_ds, prev.rounded());
                    }
                }
                // Only confirmed balances advance low_ts_ds. A pending
                // rebound must not become a knot, even at a viewport edge.
                if let Some(value) = credits
                    .filter(|c| c.low_ts_ds == ts)
                    .map(CodexCreditsFloor::rounded)
                {
                    let changed = before.map(CodexCreditsFloor::rounded) != Some(value);
                    let elapsed = credit_levels
                        .last_key_value()
                        .map_or(0, |(&tick, _)| ts.saturating_sub(tick));
                    // Keep a quiet plateau connected, and place a drop next
                    // to the actual preceding poll without bridging outages.
                    let keep_alive = elapsed >= 27_000;
                    if let Some((prev, level)) = last_credit {
                        // Close the previous segment before an outage.
                        if ts.saturating_sub(prev) > 45_000 || elapsed > 45_000 {
                            credit_levels.insert(prev, level);
                        }
                    }
                    if changed || ts == floor.start_ds || ts < *self.ticks.start() || keep_alive {
                        credit_levels.insert(ts, value);
                    }
                    if self.ticks.contains(&ts) {
                        first_credit.get_or_insert((ts, value));
                        last_credit = Some((ts, value));
                        // Keep quiet weekly plateaus sparse. During paid usage
                        // the endpoints matter even at an unchanged balance.
                        show_credit_span |= changed && before.is_some();
                        credit_endpoints
                            .entry(floor.start_ds)
                            .or_insert(((ts, value), (ts, value)))
                            .1 = (ts, value);
                    }
                }
                continue;
            }
            if !self.ticks.contains(&ts) {
                continue;
            }
            let point = series
                .entry(ts)
                .or_insert_with(|| history_point(ts, "agy_poll"));
            let rem = Some((a.rem_pct * 10000.0).round() / 10000.0);
            if a.pool == PoolCode::Gemini {
                point.gemini_weekly_pct = rem;
                point.gemini_5h_pct = a.auxiliary;
            } else {
                point.claude_weekly_pct = rem;
            }
        }

        drop(self.persisted_anchors);

        // WAL/archive overlap is identical by ordinal (checked during replay).
        // Keep only the newest keys while streaming blocks in arbitrary order.
        let mut truncated = self.wal_truncated;
        let mut discarded = self.discarded;
        const BATCH: usize = HISTORY_EVENT_LIMIT + HISTORY_EVENT_LIMIT / 2;
        let estimate = self
            .blocks
            .iter()
            .filter(|b| {
                b.max_ts_ds >= *self.attribution_ticks.start()
                    && b.min_ts_ds <= *self.attribution_ticks.end()
            })
            .fold(self.debits.len() + self.uncompacted_debits.len(), |n, b| {
                n.saturating_add(b.records)
            });
        let mut rows = Vec::with_capacity(estimate.min(BATCH));
        rows.extend(self.debits.iter().rev().map(|row| {
            (
                (deciseconds(row.t), row.event_ordinal),
                HistoryDebit::from(row),
            )
        }));
        let mut cutoff = None;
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
            if rows.len() == BATCH {
                truncated |= compact_history_rows(&mut rows, &floors, &mut discarded);
                if rows.len() == HISTORY_EVENT_LIMIT {
                    cutoff = Some(rows[0].0);
                }
            }
            if cutoff.is_some_and(|first| key < first) {
                truncated = true;
                if d.pool == PoolCode::Codex {
                    discarded.add(&floors, d.ts_ds, d.event_ordinal, d.actual_ubp);
                }
                return Ok(());
            }
            rows.push((
                key,
                HistoryDebit {
                    t: d.ts_ds as f64 / 10.0,
                    ts: None,
                    origin_node: origin,
                    channel: debit_channel(d.pool),
                    model,
                    pool: d.pool,
                    delta_bp: d.actual_ubp as f64 / UBP_PER_BP as f64,
                    equiv_out_tokens: d.equiv_out_tokens,
                    elapsed_sec: d.elapsed_ds as f64 / 10.0,
                },
            ));
            Ok(())
        };
        for d in self.uncompacted_debits {
            merge(&d)?;
        }
        let archive = std::time::Instant::now();
        // A blocking task outlives its async caller. Stop between blocks
        // without interrupting validation of a block already being decoded.
        let result = self.blocks.iter().try_for_each(|block| {
            check()?;
            AppendOnlyStore::read_archived_debits_in_range(
                &self.archive_dir,
                std::slice::from_ref(block),
                self.attribution_ticks.clone(),
                &mut merge,
            )
        });
        if result.is_ok() {
            truncated |= compact_history_rows(&mut rows, &floors, &mut discarded);
        }
        timing.archive_merge_us = archive.elapsed().as_micros() as u64;
        result?;
        check()?;
        // Within one plateau effective spending is monotonic under the final
        // confirmation cap. Check its last visible tick after merging
        // the WAL and archive, including any debits before the viewport.
        let mut exhausted_ticks = HashSet::new();
        for (i, floor) in floors.iter().enumerate() {
            let Some(&((first, _), (last, _))) = credit_endpoints.get(&floor.start_ds) else {
                continue;
            };
            let end = floors
                .get(i + 1)
                .map_or(*self.ticks.end(), |next| next.start_ds.saturating_sub(1));
            let (mut confirmed, mut unconfirmed) = (0, 0);
            for (tick, amount) in codex_history_debits(&rows, &discarded, floor.start_ds, end) {
                if tick < floor.confirmed_ds {
                    confirmed += amount;
                } else {
                    unconfirmed += amount;
                }
            }
            if codex_exhausted(
                floor.rem_pct,
                floor.effective_pending(confirmed, unconfirmed),
            ) {
                exhausted_ticks.extend([first, last]);
            }
        }
        for (first, last) in credit_endpoints.into_values() {
            credit_levels.extend(
                [first, last]
                    .into_iter()
                    .filter(|(t, _)| exhausted_ticks.contains(t)),
            );
        }
        if show_credit_span {
            credit_levels.extend(first_credit);
            credit_levels.extend(last_credit);
        }
        rebuild_codex_series(
            &mut series,
            &floors,
            self.initial_codex_floor
                .into_iter()
                .map(|f| f.latest_ds)
                .chain(official[PoolCode::Codex as usize].iter().map(|s| s.tick)),
            credit_levels,
            &discarded,
            &rows,
            &self.ticks,
            self.viewport_end,
        );
        // Keep true ticks through winner selection and confirmation.
        // At the display edge, later samples replace only the fields they carry.
        let viewport_end = self.viewport_end;
        let end_sec = viewport_end as f64 / 10.;
        if series
            .last_key_value()
            .is_some_and(|(&t, _)| t > viewport_end)
        {
            let tail = series.split_off(&(viewport_end + 1));
            let edge = series
                .entry(viewport_end)
                .or_insert_with(|| history_point(viewport_end, "server_step"));
            for point in tail.into_values() {
                edge.fold(point);
            }
        }
        let mut history = HistoryOutput {
            t: self.now_u,
            hours: self.hours,
            daemon_gen: self.daemon_gen,
            codex_state_rev: self.codex_state_rev,
            codex_credits_mode: self.codex_credits_mode,
            codex_credits: self.codex_credits,
            has_unlinked: false,
            truncated,
            event_limit: HISTORY_EVENT_LIMIT,
            recent_debits: Vec::new(),
            bucket_events: Vec::new(),
            series: series.into_values().collect(),
        };
        if sparkline_only {
            return Ok(history);
        }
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
        let rows = &rows[rows.partition_point(|((tick, _), _)| *tick < *self.ticks.start())..];
        let end_ts = rfc3339_ds(viewport_end);
        let recent_debits: Vec<Value> = rows
            .iter()
            .rev()
            .take(80)
            .map(|((tick, _), d)| {
                let ts = if d.t > end_sec {
                    Cow::Borrowed(end_ts.as_str())
                } else {
                    d.ts.map(Cow::Borrowed)
                        .unwrap_or_else(|| Cow::Owned(rfc3339_ds(*tick)))
                };
                json!({
                    "ts": ts,
                    "t": d.t.min(end_sec),
                    "origin_node": d.origin_node,
                    "channel": d.channel,
                    "model": d.model,
                    "delta_bp": (d.delta_bp * 1000.0).round() / 1000.0,
                    "equiv_out_tokens": d.equiv_out_tokens,
                    "elapsed_sec": (d.elapsed_sec * 10.0).round() / 10.0,
                })
            })
            .collect();
        bucket_events.reserve_exact(rows.len());
        let mut models = HashMap::<&str, Arc<str>>::new();
        bucket_events.extend(rows.iter().map(|(_, d)| {
            BucketEvent {
                t: d.t.min(end_sec),
                pool: d.pool.as_str(),
                model: models
                    .entry(d.model)
                    .or_insert_with(|| Arc::from(d.model))
                    .clone(),
                bp: (d.delta_bp * 100.0).round() / 100.0,
                dur: (d.elapsed_sec * 10.0).round() / 10.0,
                unlinked: false,
            }
        }));
        if has_unlinked {
            bucket_events.sort_by(|a, b| a.t.partial_cmp(&b.t).unwrap());
        }
        for event in bucket_events.iter_mut().rev() {
            if event.t <= end_sec {
                break;
            }
            event.t = end_sec;
        }
        history.has_unlinked = has_unlinked;
        history.recent_debits = recent_debits;
        history.bucket_events = bucket_events;
        Ok(history)
    }
}

impl NodeState {
    /// Rich telemetry payload for the Geometric Geek Multi-Tab Dashboard UI!
    pub(crate) fn validation_summary(fitter: &ConsensusFitter) -> Value {
        let mean_pct =
            |sum: f64, count: u64| (count > 0).then(|| sum / count as f64 / UBP_PER_PCT as f64);
        let relative_pct =
            |error: u64, server: u64| (server > 0).then(|| 100.0 * error as f64 / server as f64);
        let mut validation = serde_json::Map::new();
        for pool in [PoolCode::Codex, PoolCode::Gemini, PoolCode::Claude] {
            let v = &fitter.anchor_validation[pool as usize];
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
                    "overprediction_pct": (v.server_drop_sum_ubp>0).then(||50.*(v.abs_err_sum_ubp as f64+v.signed_err_sum_ubp as f64)/v.server_drop_sum_ubp as f64),
                    "prediction_to_actual_ratio": (v.server_drop_sum_ubp>0).then(||1.+v.signed_err_sum_ubp as f64/v.server_drop_sum_ubp as f64),
                }),
            );
        }

        Value::Object(validation)
    }

    pub fn build_node_telemetry_json(&self, now_u: f64) -> Value {
        let (fitter, bursts) = self.projected_calibration(now_u);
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
        let mut validation = Self::validation_summary(&fitter);
        for pool in [PoolCode::Gemini, PoolCode::Claude] {
            let cache = self.cached_steps(pool, now_u);
            let stats = &mut validation[pool.as_str()];
            stats["rebound_rejected_windows"] = json!(cache.pace.rejected);
            stats["dual_pool_consistency_pct"] = json!(cache.pace.consistency());
            stats["cross_cycle_rejected_windows"] = json!(cache.pace.resets);
            // Compare the trusted, pre-update token prediction to settled
            // official intervals. These are independent of the user's width.
            let v = &fitter.robust[pool as usize].validation;
            stats["window_estimation_windows"] = json!(v.windows);
            stats["window_estimation_mae_pct"] =
                json!(mean_pct(v.abs_err_sum_ubp as f64, v.windows));
            stats["window_estimation_bias_pct"] =
                json!(mean_pct(v.signed_err_sum_ubp as f64, v.windows));
            stats["window_estimation_rel_err_pct"] =
                json!(relative_pct(v.abs_err_sum_ubp, v.server_drop_sum_ubp));
            let width = self.config.effective_pace_window_sec() as f64;
            let w = cache.pace.window(now_u, width, |from| {
                self.agy_tail(pool, from, now_u, &fitter)
            });
            stats["official_coverage_pct"] = json!(100. * w.covered / width);
            stats["token_tail_coverage_pct"] = json!(if w.pending > 0. {
                100. * w.age.unwrap_or(width).min(width) / width
            } else {
                0.
            });
        }
        let mut models_vec: Vec<Value> = fitter
            .profiles
            .values()
            .map(|p| {
                let price = fitter.price(p, &self.config.node_id);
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
                    "raw_kappa_bp_per_ktok":p.kappa_ubp_per_ktok as f64/UBP_PER_BP as f64,
                    "trusted_kappa_bp_per_ktok":price.kappa as f64/UBP_PER_BP as f64,
                    "kappa_source":price.source,
                    "kappa_confidence":price.confidence,
                    "provisional_curve_quarantined":price.quarantined,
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

        let mut cloud_bursts: Vec<_> = bursts
            .iter()
            .flat_map(|q| q.range(visible_burst_range(q, now_u)))
            .collect();
        cloud_bursts.sort_by(|a, b| a.t.total_cmp(&b.t));
        let mut probe = json!(self.probe_metrics);
        probe["claude_cycle_ping"] = self.ping_status();
        // Future credit observations need only the visible anchor prefix.
        // Avoid restoring archived pending quota just to read the balance.
        let end = skew_end_ds(now_u);
        let mut floor = self.codex_credits.floor;
        if floor.is_some_and(|f| f.low_ts_ds > end) {
            floor = None;
            for (tick, a) in self.credit_winners(end) {
                CodexCreditsFloor::observe(&mut floor, tick, a.credits);
            }
        }
        let ratio = self.codex_credits.ratio.snapshot(
            self,
            &fitter,
            now_u,
            floor.map(CodexCreditsFloor::rounded),
        );
        json!({
            "credits_ratio": ratio,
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
                "pace_window_sec": self.config.effective_pace_window_sec(),
                "claude_auto_start_cycle": self.config.claude_auto_start_cycle,
                "eco_qos": self.config.eco_qos,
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
                "residual_hist": fitter.residual_hist,
            },
            "fitting": {
                "models": models_vec,
                "anchor_validation": validation,
                "consensus_updates": fitter.consensus_updates,
                "dirty_windows_rejected": fitter.dirty_windows_rejected,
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

    const OLD_RESET: i64 = 1_798_843_781;
    const NEW_RESET: i64 = 1_798_928_623;

    // Direct builder tests use the same capture / publish sequence as the API.
    async fn refresh_projection(s: &NodeState, now: f64) {
        if let Some(job) = s.ratio_rebuild(now) {
            let output = tokio::task::spawn_blocking(move || job.run())
                .await
                .unwrap()
                .unwrap();
            s.publish_ratio(now, output);
        }
        assert!(!s.needs_projection(now));
    }

    fn r31_agy_wire(pool: PoolCode, seq: u64, t: i64, pct: i64) -> MeshEnvelope {
        MeshEnvelope {
            ts_ds: t * 10,
            ..crate::regression::envelope(
                seq,
                WirePayload::AnchorResidual {
                    pool,
                    server_rem_ubp: pct * UBP_PER_PCT,
                    reset_ts_sec: 10_000,
                    window_5h_ubp: -1,
                    credits_x100: -1,
                },
            )
        }
    }

    #[tokio::test]
    async fn r31_06_future_agy_winner_preserves_eligible_dwell_and_fit() {
        for (pool, key) in [
            (PoolCode::Gemini, "gemini"),
            (PoolCode::Claude, "claude_agy"),
        ] {
            for linked in [false, true] {
                let mut expected = None;
                for early_future in [false, true] {
                    let dir = TestDir::new();
                    let mut st = dir.boot_at("local", 1180.);
                    st.config.pace_window_sec = 300;
                    let future = r31_agy_wire(pool, 4, 2000, 20);
                    assert!(st.ingest_remote_envelope(&r31_agy_wire(pool, 1, 1000, 80), 1180.));
                    if early_future {
                        assert!(st.ingest_remote_envelope(&future, 1180.));
                    }
                    if linked {
                        st.record_local_debit(1030., pool, "test", 50_000, 5., 700);
                    }
                    for (seq, t) in [(2, 1060), (3, 1180)] {
                        assert!(st.ingest_remote_envelope(&r31_agy_wire(pool, seq, t, 79), 1180.));
                    }
                    if !early_future {
                        assert!(st.ingest_remote_envelope(&future, 1180.));
                    }
                    let check = |s: &NodeState, now: f64| {
                        let live = s.build_live_json(now)[key].clone();
                        let telemetry = s.build_node_telemetry_json(now);
                        let bursts = telemetry["fitting"]["cloud_bursts"].as_array().unwrap();
                        assert_eq!(
                            bursts.len(),
                            1,
                            "{key} {now} linked={linked} early={early_future}"
                        );
                        assert_eq!(bursts[0]["t"], 1180.);
                        if !linked {
                            assert_eq!(bursts[0]["delta_pct"], 1.);
                        }
                        assert_eq!(live["rem_pct"], if now == 2000. { 20. } else { 79. });
                        if now == 1180. {
                            assert_eq!(live["rate_sustained"], 12.);
                            assert_eq!(live["eta_exhaust_hours"], 79. / 12.);
                        }
                        let (fit, _) = s.projected_calibration(now);
                        assert_eq!(fit.anchor_validation[pool as usize].total_drop_windows, 1);
                        assert_eq!(fit.consensus_updates, u64::from(linked));
                        (live, bursts.clone(), fit.into_owned())
                    };
                    let times = [1180., 1500., 2000.];
                    let result = times.map(|now| check(&st, now));
                    assert_eq!(&result, expected.get_or_insert_with(|| result.clone()));
                    compact(st).await;
                    for (now, want) in times.into_iter().zip(result) {
                        let mut cold = dir.boot_at("local", now);
                        cold.config.pace_window_sec = 300;
                        assert_eq!(check(&cold, now), want);
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn r31_06_reverse_future_agy_polls_each_become_visible() {
        for (pool, key) in [
            (PoolCode::Gemini, "gemini"),
            (PoolCode::Claude, "claude_agy"),
        ] {
            let dir = TestDir::new();
            let mut st = dir.boot_at("local", 1100.);
            for (seq, t, pct) in [(1, 1000, 80), (200, 2000, 20), (2, 1500, 50)] {
                assert!(st.ingest_remote_envelope(&r31_agy_wire(pool, seq, t, pct), 1100.));
            }
            assert!(st.persisted_anchors.iter().all(AnchorRecord::eligible));
            let times = [(1100., 80.), (1500., 50.), (2000., 20.)];
            let expected = times.map(|(now, rem)| {
                let live = st.build_live_json(now)[key].clone();
                assert_eq!(live["rem_pct"], rem);
                live
            });
            compact(st).await;
            for ((now, _), want) in times.into_iter().zip(expected) {
                let cold = dir.boot_at("local", now);
                assert_eq!(cold.build_live_json(now)[key], want);
            }
        }
    }

    #[tokio::test]
    async fn r31_06_future_dwell_prices_debits_and_history_only_after_confirmation() {
        for pool in [PoolCode::Gemini, PoolCode::Claude] {
            let dir = TestDir::new();
            let mut st = dir.boot_at("local", 1100.);
            assert!(st.ingest_remote_envelope(&r31_agy_wire(pool, 1, 1000, 80), 1100.));
            st.record_local_debit(1030., pool, "test", 50_000, 5., 700);
            let prior = st.fitter.profiles["test"].kappa_ubp_per_ktok;
            for (seq, t) in [(3, 1180), (2, 1060)] {
                assert!(st.ingest_remote_envelope(&r31_agy_wire(pool, seq, t, 79), 1100.));
            }
            async fn check(s: &NodeState, prior: i64) {
                for now in [1100., 1180.] {
                    refresh_projection(s, now).await;
                    let (fit, _) = s.projected_calibration(now);
                    let price = fit.profiles["test"].kappa_ubp_per_ktok;
                    assert_eq!(price == prior, now == 1100.);
                    let history = s.history_snapshot(1., now).prepare().unwrap();
                    assert_eq!(history.kappa_ubp_per_ktok["test"], price);
                }
            }
            check(&st, prior).await;
            compact(st).await;
            let mut cold = dir.boot_at("local", 1100.);
            assert!(!cold.store.metrics.archive_blocks.is_empty());
            let job = cold.ratio_rebuild(1180.).unwrap();
            // Until publication, read-only builders must retain the committed price.
            assert_eq!(
                cold.projected_calibration(1180.).0.profiles["test"].kappa_ubp_per_ktok,
                prior
            );
            let output = tokio::task::spawn_blocking(move || job.run())
                .await
                .unwrap()
                .unwrap();
            cold.record_local_debit(1101., pool, "test", 1, 0., 1);
            cold.publish_ratio(1180., output);
            assert!(cold.needs_projection(1180.));
            check(&cold, prior).await;
            let projected = cold.projected_calibration(1180.).0.into_owned();
            cold.record_local_debit(1180., pool, "test", 50_000, 5., 700);
            let d = cold.uncompacted_debits.last().unwrap();
            assert_eq!(
                d.actual_ubp,
                projected.profiles["test"].estimate_ubp_from_tokens(50_000)
            );
        }
    }

    #[test]
    fn r31_07_short_credit_windows_exclude_old_drops_and_reach_the_span_gate() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        st.config.pace_window_sec = 30;
        for (t, credits) in [(990., 101.), (1000., 100.)] {
            assert!(st.record_anchor(codex(t, 0., 10_000, credits), false, true));
        }
        for now in [1030., 1060.] {
            let live = &st.build_live_json(now)["codex"];
            assert!(live["credits_rate_live"].as_f64().unwrap() > 0.);
            assert!(live["credits_rate_sustained"].is_null());
            assert!(live["credits_eta_hours"].is_null());
        }
        let live = &st.build_live_json(1015.)["codex"];
        assert_eq!(live["credits_rate_sustained"], 240.);
        assert_eq!(live["credits_eta_hours"], 100. / 240.);
        // The first deduction is still in the fixed live tail, outside the
        // configured short kernel. Only the new deduction may contribute.
        for (t, credits) in [(1100., 99.), (1110., 98.)] {
            assert!(st.record_anchor(codex(t, 0., 10_000, credits), false, true));
        }
        let bounded = st.codex_credits.rates(1100., 30);
        let round = |v: f64| (v * 10.).round() / 10.;
        assert_eq!(bounded.sustained, round(120. / (1. - (-1.0_f64).exp())));
        let mut rates = CodexCredits::default();
        rates.drops.extend([(11_000, 100), (11_100, 100)]);
        let expected = round(120. * (1. + (-10.0_f64 / 30.).exp()) / (1. - (-4.0_f64).exp()));
        for w in [300, 21600] {
            let r = rates.rates(1110., w);
            assert_eq!((r.sustained, r.live), (expected, expected));
        }
        assert_eq!(rates.rates(2010., 21600).sustained, 2. / (910. / 3600.));
        for width in [30, 60, 120] {
            let mut edge = CodexCredits::default();
            edge.drops.push_back((11_100, 100));
            let current = edge.rates(1110., width).sustained;
            edge.drops.push_front((11_100 - width as i64 * 10, 500));
            assert_eq!(edge.rates(1110., width).sustained, current);
        }
    }

    #[tokio::test]
    async fn r31_03_pace_links_the_persisted_peer_price_in_both_orders() {
        for (tokens, actual, residual) in [
            (100_000, 100_000, None),
            (100_000, 40_000, Some(0.6)),
            (0, 40_000, Some(0.6)),
        ] {
            let mut expected = None;
            for late in [false, true] {
                let dir = TestDir::new();
                let mut st = dir.boot();
                st.config.pace_window_sec = 300;
                assert_eq!(st.fitter.profiles["gpt-5"].kappa_ubp_per_ktok, 95);
                poll(&mut st, PoolCode::Codex, 1000., 80., 10_000);
                let debit = MeshEnvelope {
                    ts_ds: 10_300,
                    ..crate::regression::envelope(
                        1,
                        WirePayload::DebitResidual {
                            pool: PoolCode::Codex,
                            model_id: 1,
                            model_name: "gpt-5".into(),
                            elapsed_ds: 50,
                            actual_ubp: actual,
                            pred_ubp: 9_500,
                            prefill_share_permille: 700,
                            equiv_out_tokens: tokens,
                        },
                    )
                };
                if !late {
                    assert!(st.ingest_remote_envelope(&debit, 1030.));
                }
                poll(&mut st, PoolCode::Codex, 1060., 79., 10_000);
                if late {
                    assert!(st.ingest_remote_envelope(&debit, 1060.));
                }
                let check = |s: &NodeState| {
                    let live = &s.build_live_json(1060.)["codex"];
                    let bursts = &s.cloud_bursts[0];
                    assert_eq!(bursts.len(), usize::from(residual.is_some()));
                    assert_eq!(bursts.front().map(|b| b.delta_pct), residual);
                    assert_eq!(live["rate_sustained"], 12.);
                    assert_eq!(live["eta_exhaust_hours"], 79. / 12.);
                    (
                        bursts.clone(),
                        live["rate_sustained"].clone(),
                        live["eta_exhaust_hours"].clone(),
                    )
                };
                let result = check(&st);
                assert_eq!(&result, expected.get_or_insert_with(|| result.clone()));
                let fit = st.fitter.clone();
                compact(st).await;
                let mut cold = dir.boot_at("local", 1060.);
                cold.config.pace_window_sec = 300;
                assert_eq!(check(&cold), result);
                assert_eq!(cold.fitter, fit);
            }
        }
    }

    #[test]
    fn r31_04_future_training_does_not_price_a_present_wal_debit() {
        let mut expected = None;
        for future in [false, true] {
            let dir = TestDir::new();
            let mut st = dir.boot();
            poll(&mut st, PoolCode::Codex, 1000., 80., 10_000);
            st.record_local_debit(1010., PoolCode::Codex, "gpt-5", 100_000, 5., 700);
            if future {
                let a = crate::regression::codex_wire("p", 1, 1, 1060, 79, 10_000, 500);
                assert!(st.ingest_remote_envelope(&a, 1020.));
                assert_ne!(st.fitter.profiles["gpt-5"].kappa_ubp_per_ktok, 95);
            }
            st.record_local_debit(1021., PoolCode::Codex, "gpt-5", 100_000, 5., 700);
            st.store.flush_wal().unwrap();
            drop(st);
            let cold = dir.boot_at("local", 1021.);
            let d = cold.uncompacted_debits.last().unwrap();
            assert_eq!((d.ts_ds, d.actual_ubp), (10_210, 9_500));
            assert_eq!(d.pred_ubp, *expected.get_or_insert(d.pred_ubp));
        }
    }

    #[test]
    fn r31_04_future_training_does_not_reprice_historical_unlinked_burn() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        poll(&mut st, PoolCode::Codex, 940., 81., 10_000);
        poll(&mut st, PoolCode::Codex, 1000., 80., 10_000);
        // A late debit in the earlier closed interval participates in history
        // without training the initial price.
        for t in [970., 1010.] {
            st.record_local_debit(t, PoolCode::Codex, "gpt-5", 100_000, 5., 700);
        }
        let events = |s: &NodeState| {
            let h = s.history_snapshot(1., 1020.).build_history_json().unwrap();
            assert_eq!(h["has_unlinked"], true);
            let rows = h["bucket_events"].as_array().unwrap();
            assert_eq!(
                rows.iter().find(|e| e["unlinked"] == true).unwrap()["bp"],
                90.5
            );
            rows.clone()
        };
        let before = events(&st);
        let a = crate::regression::codex_wire("p", 1, 1, 1060, 79, 10_000, 500);
        assert!(st.ingest_remote_envelope(&a, 1020.));
        assert_ne!(st.fitter.profiles["gpt-5"].kappa_ubp_per_ktok, 95);
        assert_eq!(events(&st), before);
    }

    #[tokio::test]
    async fn r31_05_clock_advance_trims_visible_bursts_without_an_insertion() {
        let dir = TestDir::new();
        let time = |i: i32| 1000. + 45. * f64::from(i);
        let admitted = time(511);
        let now = time(513);
        let mut st = dir.boot_at("local", admitted);
        st.config.pace_window_sec = 3300;
        let mut tenths = 1000;
        for i in 0..=513 {
            if i > 0 {
                tenths -= if (448..=512).contains(&i) { 5 } else { 1 };
            }
            let mut a = codex(time(i), f64::from(tenths) / 10., 100_000, 500.);
            a.origin_node = "peer".into();
            a.source_version = Some((1, i as u64 + 1));
            assert!(st.record_anchor_at(a, false, true, admitted));
        }
        let check = |s: &NodeState| {
            let telemetry = s.build_node_telemetry_json(now);
            let bursts = telemetry["fitting"]["cloud_bursts"].as_array().unwrap();
            assert_eq!(bursts.len(), 64);
            assert_eq!(bursts[0]["t"], time(449));
            assert_eq!(bursts[63]["t"], time(512));
            let live = &s.build_live_json(now)["codex"];
            assert_eq!(live["rate_sustained"], 32. * 3600. / 3300.);
            assert!(live["eta_exhaust_hours"].is_number());
            (bursts.clone(), live.clone())
        };
        assert_eq!(st.cloud_bursts[0].len(), 65);
        let expected = check(&st);
        compact(st).await;
        for boot in [admitted, now] {
            let mut cold = dir.boot_at("local", boot);
            cold.config.pace_window_sec = 3300;
            assert_eq!(check(&cold), expected);
            cold.prune_rates(now);
            assert_eq!(cold.cloud_bursts[0].len(), 64);
            assert_eq!(check(&cold), expected);
        }
    }

    #[tokio::test]
    async fn r29_01_invalid_legacy_rollover_cannot_vote_or_withdraw_the_real_one() {
        for (rem, window, credits) in [
            (0., 100.00001, 500.),
            (100.00001, 50., 500.),
            (0., 50., -1.),
        ] {
            let dir = TestDir::new();
            let mut sender = dir.boot();
            for (inc, seq, t, pct, reset, short, balance) in [
                (1, 1, 1000., 0., 1100, 50., 500.),
                (
                    if window > 100. { 1 } else { 2 },
                    2,
                    1100.,
                    rem,
                    605900,
                    window,
                    credits,
                ),
                (1, 3, 1110., 99., 604900, 50., 500.),
            ] {
                let a = AnchorRecord {
                    event_ordinal: sender.store.alloc_ordinal(),
                    origin_node: "source".into(),
                    source_version: Some((inc, seq)),
                    relay_ttl: Some(3),
                    window_5h_pct: Some(short),
                    reset_time: chrono::DateTime::from_timestamp(reset, 0).map(|d| d.to_rfc3339()),
                    ..codex(t, pct, reset, balance)
                };
                sender.store.stage_anchor(&a);
            }
            sender.store.flush_wal().unwrap();
            drop(sender);
            let sender = dir.boot_at("local", 1110.);
            let other = TestDir::new();
            let mut peer = other.boot_as("peer");
            for env in sender.reconnect_anchors(1110.) {
                assert!(peer.ingest_remote_envelope(&env, 1110.));
            }
            let expected = peer.build_live_json(1110.)["codex"].clone();
            assert_eq!(expected["rem_pct"], 99.);
            assert_eq!(expected["credits"], 500.);
            let check = |s: &NodeState| {
                assert_eq!(s.build_live_json(1110.)["codex"], expected);
                assert_eq!(s.official_steps(PoolCode::Codex, 1110.).len(), 2);
                assert_eq!(
                    s.history_snapshot(0., 1110.).build_history_json().unwrap()["series"]
                        .as_array()
                        .unwrap()
                        .last()
                        .unwrap()["codex_smooth_pct"],
                    99.
                );
            };
            check(&sender);
            compact(sender).await;
            let mut cold = dir.boot_at("local", 1110.);
            assert_eq!(cold.persisted_anchors.len(), 3);
            let inc = cold.persisted_anchors[1].source_version.unwrap().0;
            assert!(!cold.ingest_remote_envelope(
                &crate::regression::codex_wire("source", inc, 2, 1100, 0, 605900, 20),
                1110.
            ));
            check(&cold);
            compact(peer).await;
            check(&other.boot_at("peer", 1110.));
        }
    }

    #[tokio::test]
    async fn invalid_agy_versions_are_deduplicated_without_setting_a_sequence_floor() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        let pool = PoolCode::Gemini;
        for seq in [10, 20] {
            let bad = AnchorRecord {
                event_ordinal: st.store.alloc_ordinal(),
                origin_node: "remote".into(),
                source_version: Some((3, seq)),
                credits: Some(-1.),
                ..reading(pool, 1000., 0.)
            };
            st.store.stage_anchor(&bad);
        }
        st.store.flush_wal().unwrap();
        drop(st);
        let mut st = dir.boot();
        let wire = |seq| {
            crate::regression::envelope(
                seq,
                WirePayload::AnchorResidual {
                    pool,
                    server_rem_ubp: 80 * UBP_PER_PCT,
                    window_5h_ubp: -1,
                    reset_ts_sec: 0,
                    credits_x100: -1,
                },
            )
        };
        assert!(st.official_steps(pool, 1000.).is_empty());
        assert!(st.ingest_remote_envelope(&wire(1), 1000.));
        compact(st).await;
        let mut cold = dir.boot();
        assert_eq!(cold.persisted_anchors.len(), 3);
        for seq in [10, 20] {
            assert!(!cold.ingest_remote_envelope(&wire(seq), 1000.));
        }
        assert_eq!(cold.build_live_json(1000.)["gemini"]["rem_pct"], 80.);
        assert_eq!(cold.official_steps(pool, 1000.).len(), 1);
    }

    #[tokio::test]
    async fn r30_01_future_agy_winner_does_not_mask_current_probes_or_spend() {
        for (pool, key) in [
            (PoolCode::Gemini, "gemini"),
            (PoolCode::Claude, "claude_agy"),
        ] {
            let dir = TestDir::new();
            let mut st = dir.boot();
            let wire = |seq, ts_ds, rem| MeshEnvelope {
                ts_ds,
                ..crate::regression::envelope(
                    seq,
                    WirePayload::AnchorResidual {
                        pool,
                        server_rem_ubp: rem * UBP_PER_PCT,
                        reset_ts_sec: 3000,
                        window_5h_ubp: -1,
                        credits_x100: -1,
                    },
                )
            };
            assert!(st.record_anchor(reading(pool, 1000., 80.), true, true));
            assert!(st.ingest_remote_envelope(&wire(200, 20000, 20), 1100.));
            assert_eq!(st.build_live_json(1100.)[key]["rem_pct"], 80.);
            assert_eq!(st.latest_non_future_anchor_ts(pool, 1100.), 1000.);
            let mut local = reading(pool, 1110., 75.);
            local.reset_ts_sec = 2500;
            local.reset_time = Some("current".into());
            assert!(st.record_anchor(local, true, true));
            let live = st.build_live_json(1110.);
            assert_eq!(live[key]["rem_pct"], 75.);
            assert_eq!(live[key]["reset_time"], "current");
            assert_eq!(live[key]["last_anchor_ts"], 1110.);
            assert!(st.ingest_remote_envelope(&wire(1, 11200, 70), 1120.));
            let cached = st.official_steps(pool, 1120.);
            let mut upgrade = wire(1, 11200, 70);
            upgrade.ttl = 5;
            assert!(!st.ingest_remote_envelope(&upgrade, 1120.));
            assert!(Arc::ptr_eq(&cached, &st.official_steps(pool, 1120.)));
            assert!(st
                .reconnect_anchors(1120.)
                .iter()
                .any(|env| env.ts_ds == 11200 && env.ttl == 4));
            st.record_local_debit(1130., pool, "test", 100_000, 5., 700);
            let amount = st.uncompacted_debits[0].actual_ubp;
            let check = |s: &NodeState| {
                let current = s.build_live_json(1130.);
                assert_eq!(current[key]["last_anchor_ts"], 1120.);
                assert_eq!(current[key]["rem_pct"], remaining_pct(70., amount.into()));
                assert_eq!(s.build_live_json(1997.9)[key]["last_anchor_ts"], 1120.);
                let future = s.build_live_json(1998.);
                assert_eq!(future[key]["last_anchor_ts"], 2000.);
                assert_eq!(future[key]["rem_pct"], 20.);
                assert_eq!(s.build_live_json(1130.)[key], current[key]);
            };
            check(&st);
            compact(st).await;
            check(&dir.boot_at("local", 1130.));
            check(&dir.boot_at("local", 2000.));
        }
    }

    #[test]
    fn boot_generation_is_unique_and_shared_by_live_and_both_histories() {
        let dir = TestDir::new();
        let mut seen = HashSet::new();
        for _ in 0..4 {
            let st = dir.boot();
            let gen = st.build_live_json(1000.)["daemon_gen"].as_u64().unwrap();
            assert!((1..(1 << 53)).contains(&gen) && seen.insert(gen));
            for sparkline in [true, false] {
                let history = st
                    .history_snapshot(6., 1000.)
                    .build_history_json_opts(sparkline)
                    .unwrap();
                assert_eq!(history["daemon_gen"], gen);
            }
        }
    }

    #[test]
    #[ignore = "release profile of late Codex polls and the following live request"]
    fn profile_late_codex_live() {
        use std::time::Instant;
        let dir = TestDir::new();
        let mut st = dir.boot();
        let now = 1_000_000.;
        let poll = |t: f64| {
            let mut a = reading(PoolCode::Codex, t, 41.);
            a.credits = Some(if t < now - 1000. { 2500. } else { 2400. });
            a
        };
        for i in 0..143_000 {
            st.record_anchor(poll(now - 143_000. + i as f64), true, true);
        }
        for pool in [PoolCode::Gemini, PoolCode::Claude] {
            for i in 0..25_000 {
                st.retain_anchor(&reading(pool, now - 25_000. + i as f64, 60.));
            }
        }
        assert_eq!(st.persisted_anchors.len(), 193_000);
        st.daemon_gen = 1;
        let live = |st: &NodeState, t| {
            let start = Instant::now();
            let job = st.ratio_rebuild(t);
            let rebuilt = job.is_some();
            if let Some(job) = job {
                st.publish_ratio(t, job.run().unwrap());
            }
            let ratio = start.elapsed();
            let mut value = st.build_live_json(t);
            let elapsed = start.elapsed();
            value["updated_at"] = Value::Null;
            let hash = blake3::hash(&serde_json::to_vec(&value).unwrap());
            eprintln!("ratio={ratio:?} rebuilt={rebuilt} live={elapsed:?} hash={hash}");
        };
        live(&st, now);
        for (i, offsets) in [
            vec![-0.4],
            vec![-0.2],
            vec![-0.4, -0.3],
            vec![-0.1, -0.1],
            vec![0.],
        ]
        .iter()
        .enumerate()
        {
            let t = now + i as f64 * 30.;
            st.record_anchor(poll(t), true, true);
            let start = Instant::now();
            for offset in offsets {
                st.record_anchor(poll(t + offset), true, true);
            }
            eprintln!("offsets={offsets:?} ingest={:?}", start.elapsed());
            live(&st, t + 1.);
        }
    }

    #[test]
    fn late_codex_tail_matches_unindexed_replay_and_preserves_prior_ratio() {
        let dirs = [TestDir::new(), TestDir::new()];
        let mut fast = dirs[0].boot();
        let mut full = dirs[1].boot();
        full.daemon_gen = fast.daemon_gen;
        full.incarnation = fast.incarnation;
        let now = 2000.;
        let poll = |t, credits| {
            let mut a = reading(PoolCode::Codex, t, 41.);
            a.credits = Some(credits);
            a
        };
        let render = |s: &NodeState| {
            if let Some(job) = s.ratio_rebuild(now) {
                s.publish_ratio(now, job.run().unwrap());
            }
            let mut live = s.build_live_json(now);
            live["updated_at"] = Value::Null;
            live
        };
        for s in [&mut fast, &mut full] {
            for i in 0..600 {
                s.record_anchor_at(
                    poll(1000. + i as f64, if i < 200 { 2500. } else { 2400. }),
                    true,
                    true,
                    now,
                );
            }
            s.record_local_debit(1598.7, PoolCode::Codex, "fixture", 1234, 1., 0);
            assert!(s.ratio_rebuild(now).is_some());
            render(s);
        }
        for (i, (t, credits)) in [
            (1598.9, 2400.),
            (1598.9, 2400.),
            (1598.6, 2400.),
            (1599., 2400.),
            (1600., 2399.),
            (1599.9, 2398.),
            (1100.2, 2499.),
            (1600.2, 2397.),
        ]
        .into_iter()
        .enumerate()
        {
            let a = poll(t, credits);
            let got = fast.record_anchor_at(a.clone(), true, true, now);
            let expected = full.record_anchor_indexed(a, true, true, now, None);
            assert_eq!(got, expected, "{i}");
            if i == 0 {
                assert!(fast.live_replay.tail.len() < 20);
                assert!(fast.official_steps_cache[PoolCode::Codex as usize]
                    .get_mut()
                    .unwrap()
                    .is_some());
                assert!(fast.ratio_rebuild(now).is_none());
            }
            if i == 4 || i == 6 {
                assert!(fast.ratio_rebuild(now).is_some());
            }
            full.official_steps_cache = Default::default();
            assert_eq!(fast.fitter, full.fitter, "{i}");
            assert_eq!(render(&fast), render(&full), "{i}");
            assert_eq!(
                fast.history_snapshot(1., now)
                    .history_ipc_bytes(false)
                    .unwrap(),
                full.history_snapshot(1., now)
                    .history_ipc_bytes(false)
                    .unwrap(),
                "{i}"
            );
        }
    }

    #[test]
    fn ordered_live_updates_match_full_replay_including_rejected_votes() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        let pools = [PoolCode::Codex, PoolCode::Gemini, PoolCode::Claude];
        st.build_live_json(1000.);
        for i in 0..40 {
            let t = 1000. + i as f64 * 30.;
            for pool in pools {
                let mut a = reading(pool, t, 90. - (i % 13) as f64 * 0.25);
                a.window_5h_pct = Some(95. - (i % 11) as f64);
                a.reset_ts_sec = if i < 20 { 1600 } else { 3000 };
                a.source_version = Some((if i % 4 == 2 { 1 } else { 2 }, i));
                st.retain_anchor(&a);
                assert!(st.official_steps_cache[pool as usize]
                    .get_mut()
                    .unwrap()
                    .is_some());
            }
            let mut incremental = st.build_live_json(t);
            st.official_steps_cache = Default::default();
            let fresh = st.build_live_json(t);
            incremental["updated_at"] = fresh["updated_at"].clone();
            assert_eq!(incremental, fresh);
        }
        for pool in pools {
            st.retain_anchor(&reading(pool, 2170., 50.));
            assert!(st.official_steps_cache[pool as usize]
                .get_mut()
                .unwrap()
                .is_none());
            st.cached_steps(pool, 2200.);
            st.retain_anchor(&reading(pool, 1100., 50.));
            assert!(st.official_steps_cache[pool as usize]
                .get_mut()
                .unwrap()
                .is_none());
        }
    }

    #[test]
    fn history_warm_and_raw_match_across_corrections_skew_and_replacement() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        let pools = [PoolCode::Codex, PoolCode::Gemini, PoolCode::Claude];
        for i in 0..80 {
            for pool in pools {
                let mut a = reading(pool, 1000. + i as f64 * 15., 90. - (i % 30) as f64);
                a.source_version = Some((if i % 5 == 3 { 1 } else { 2 }, i));
                a.credits = Some(400. - i as f64);
                st.retain_anchor(&a);
            }
        }
        st.record_local_debit(2100., PoolCode::Codex, "fixture", 500, 3., 100);
        let check = |st: &mut NodeState, now: f64| {
            st.build_live_json(now);
            for (hours, small) in [(0., false), (168., true), (0.05, false), (0.000001, false)] {
                let warm = st.history_snapshot(hours, now);
                assert!(matches!(warm.anchors, HistoryAnchors::Resolved(_)));
                let mut raw = st.history_snapshot(hours, now);
                raw.anchors = HistoryAnchors::Raw(st.persisted_anchors.clone());
                let expected = raw.build_history_json_opts(small).unwrap();
                let bytes = warm.history_ipc_bytes(small).unwrap();
                assert_eq!(
                    bytes,
                    serde_json::to_vec(&json!({"data":expected,"ok":true})).unwrap()
                );
            }
            for end in [9999, 10000, 15000, skew_end_ds(now), i64::MAX] {
                let expected = resolve_codex_timeline(
                    st.persisted_anchors
                        .iter()
                        .filter(|a| deciseconds(a.ts_sec) <= end),
                );
                let actual = st.visible_codex_anchors(end).collect::<Vec<_>>();
                assert_eq!(actual.len(), expected.len());
                for ((floor, a), (other, b)) in actual.into_iter().zip(expected) {
                    assert!(std::ptr::eq(a, b));
                    assert_eq!(floor.latest_ds, other.latest_ds);
                    assert_eq!(floor.rem_pct, other.rem_pct);
                }
            }
        };
        check(&mut st, 2200.04);
        let saved = st.history_snapshot(168., 2200.04);
        let original = st
            .history_snapshot(168., 2200.04)
            .history_ipc_bytes(false)
            .unwrap();
        for pool in pools {
            st.retain_anchor(&reading(pool, 2200. + MAX_FUTURE_SKEW_SEC + 0.04, 15.));
        }
        assert!(matches!(
            st.history_snapshot(168., 2199.).anchors,
            HistoryAnchors::Raw(_)
        ));
        check(&mut st, 2199.);
        check(&mut st, 2200.);
        check(&mut st, 2200.05);
        st.retain_anchor(&reading(PoolCode::Gemini, 1105., 25.));
        assert!(matches!(
            st.history_snapshot(168., 2200.05).anchors,
            HistoryAnchors::Raw(_)
        ));
        check(&mut st, 2200.05);
        let mut replacement = st.persisted_anchors.clone();
        replacement.reverse();
        st.replace_persisted_anchors(replacement);
        assert!(st.warm_history(2200.).is_none());
        check(&mut st, 2200.);
        assert_eq!(saved.history_ipc_bytes(false).unwrap(), original);
    }

    #[test]
    fn history_debit_bytes_match_across_ram_wal_and_archive() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        for i in 0..85 {
            let pool = [PoolCode::Gemini, PoolCode::Codex, PoolCode::Claude][i % 3];
            st.record_local_debit(
                1000.1 + i as f64,
                pool,
                "mixed-\u{6a21}\u{578b}",
                1234,
                1.2,
                0,
            );
        }
        let render = |s: &NodeState| {
            s.history_snapshot(1., 1100.)
                .history_ipc_bytes(false)
                .unwrap()
        };
        let expected = render(&st);
        let reply: Value = serde_json::from_slice(&expected).unwrap();
        let data = &reply["data"];
        assert_eq!(data["recent_debits"].as_array().unwrap().len(), 80);
        let events = data["bucket_events"].as_array().unwrap();
        assert_eq!(events.len(), 85);
        assert!(events.iter().all(|v| v.get("unlinked").is_none()));
        assert_eq!(events[0]["model"], "mixed-\u{6a21}\u{578b}");
        assert_eq!(data["recent_debits"][79]["ts"], rfc3339_ds(10051));
        st.debits.clear();
        assert_eq!(render(&st), expected);
        st.store
            .compact_debits_transactionally("block", &st.uncompacted_debits, &st.interner, &[])
            .unwrap();
        assert_eq!(render(&st), expected);
        st.uncompacted_debits.clear();
        assert_eq!(render(&st), expected);
        let path = st
            .store
            .archive_dir
            .join(&st.store.metrics.archive_blocks[0].file_name);
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[0] ^= 0xff;
        std::fs::write(path, bytes).unwrap();
        assert!(st
            .history_snapshot(1., 1100.)
            .history_ipc_bytes(false)
            .is_err());
    }

    #[test]
    #[ignore = "run alone in release mode to measure history IPC time and peak process commit"]
    fn profile_history_ipc() {
        use crate::process_telemetry::ProcessMonitor;
        use std::time::Instant;
        let dir = TestDir::new();
        let mut st = dir.boot();
        st.daemon_gen = 1234567890123456;
        let now = 1_000_000.;
        for i in 0..60_000 {
            let t = now - (60_000 - i) as f64 * 10.;
            for pool in [PoolCode::Codex, PoolCode::Gemini, PoolCode::Claude] {
                st.retain_anchor(&reading(pool, t, 90. - (i % 500) as f64 * 0.01));
            }
        }
        st.record_local_debit(now, PoolCode::Codex, "fixture-model", 1000, 1., 0);
        let mut d = st.uncompacted_debits.pop().unwrap();
        st.debits.clear();
        for block in 0..231 {
            let mut records = Vec::new();
            for i in block * 855..(block + 1) * 855 {
                d.ts_ds = 4_000_000 + i * 30;
                d.event_ordinal = i as u64 + 1;
                d.pool = [PoolCode::Codex, PoolCode::Claude, PoolCode::Gemini][i as usize % 3];
                d.actual_ubp = i * 7919 % 100_000;
                d.equiv_out_tokens = (i * 104729 % 30000) as u64;
                records.push(d.clone());
            }
            let bytes = crate::codec::compress_columnar_debits(&records, 3).unwrap();
            let file_name = format!("bench-{block}.zst");
            std::fs::write(st.store.archive_dir.join(&file_name), &bytes).unwrap();
            st.store.metrics.archive_blocks.push(ArchiveBlockInfo {
                file_name,
                day_tag: String::new(),
                records: records.len(),
                min_ts_ds: records[0].ts_ds,
                max_ts_ds: d.ts_ds,
                compressed_bytes: bytes.len() as u64,
                raw_json_est_bytes: 0,
                ratio: 0.,
            });
        }
        st.build_live_json(now);
        let monitor = ProcessMonitor::default();
        let commit = || monitor.sample().commit_bytes.unwrap_or_default();
        let baseline = commit();
        let mut digest = None;
        for _ in 0..5 {
            let (done, stop) = std::sync::mpsc::channel();
            let peak = std::thread::scope(|scope| {
                let sampler = scope.spawn(move || {
                    let mut peak = commit();
                    while matches!(
                        stop.recv_timeout(std::time::Duration::from_millis(2)),
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                    ) {
                        peak = peak.max(commit());
                    }
                    peak
                });
                let start = Instant::now();
                let snap = st.history_snapshot(168., now);
                let capture = start.elapsed();
                let prepared = snap.prepare().unwrap();
                let prepare = start.elapsed() - capture;
                let output = prepared.build(false).unwrap();
                assert_eq!(output.bucket_events.len(), HISTORY_EVENT_LIMIT);
                let build = start.elapsed() - capture - prepare;
                let bytes = output.ipc_bytes().unwrap();
                let encode_drop = start.elapsed() - capture - prepare - build;
                let elapsed = start.elapsed();
                let hash = blake3::hash(&bytes);
                assert_eq!(*digest.get_or_insert(hash), hash);
                eprintln!("capture={capture:?} prepare={prepare:?} build={build:?} encode_drop={encode_drop:?} total={elapsed:?} bytes={} digest={hash}",bytes.len());
                done.send(()).unwrap();
                sampler.join().unwrap()
            });
            eprintln!(
                "peak_delta_mib={:.2}",
                peak.saturating_sub(baseline) as f64 / 1048576.
            );
        }
        // Simulate a client leaving after the first ten of 231 blocks.
        for _ in 0..5 {
            let start = Instant::now();
            let checks = std::cell::Cell::new(0);
            let mut timing = crate::observe::HistoryTiming::default();
            let error = st
                .history_snapshot(168., now)
                .timed_history_ipc_bytes(false, &mut timing, || {
                    checks.set(checks.get() + 1);
                    checks.get() == 13
                })
                .unwrap_err();
            assert_eq!(error, "history client disconnected");
            assert_eq!(timing.encode_us, 0);
            eprintln!("cancelled={:?}", start.elapsed());
        }
        for _ in 0..5 {
            let start = Instant::now();
            let mut count = 0;
            AppendOnlyStore::read_archived_debits_in_range(
                &st.store.archive_dir,
                &st.store.metrics.archive_blocks,
                0..=deciseconds(now),
                |_| {
                    count += 1;
                    Ok(())
                },
            )
            .unwrap();
            assert_eq!(count, 231 * 855);
            eprintln!("archive_only={:?}", start.elapsed());
        }
    }

    #[test]
    #[ignore = "manual release benchmark with synthetic anchors"]
    fn profile_anchor_snapshots() {
        use std::time::Instant;
        let dir = TestDir::new();
        let mut st = dir.boot();
        let pools = [PoolCode::Codex, PoolCode::Gemini, PoolCode::Claude];
        let now = 1_000_000.;
        for i in 0..60_000 {
            for pool in pools {
                st.retain_anchor(&reading(pool, now - (60_000 - i) as f64 * 5., 70.));
            }
        }
        eprintln!(
            "anchor={} step={} floor={} debit={} wal_debit={}",
            size_of::<AnchorRecord>(),
            size_of::<CachedOfficialStep>(),
            size_of::<CodexFloor>(),
            size_of::<DebitRow>(),
            size_of::<ColumnarDebitRecord>()
        );
        for i in 0..5 {
            let t = now + i as f64 * 5.;
            st.official_steps_cache = Default::default();
            let start = Instant::now();
            assert!(st.ratio_rebuild(t).is_none());
            let cold = st.build_live_json(t);
            let miss = start.elapsed();
            let start = Instant::now();
            let _ = st.build_live_json(t);
            let hit = start.elapsed();
            let start = Instant::now();
            for pool in pools {
                st.retain_anchor(&reading(pool, t, 70.));
            }
            let mut live = st.build_live_json(t);
            let append = start.elapsed();
            st.official_steps_cache = Default::default();
            let fresh = st.build_live_json(t);
            live["updated_at"] = fresh["updated_at"].clone();
            assert_eq!(live, fresh);
            drop(cold);
            eprintln!("cold={miss:?} hit={hit:?} append+live={append:?}");
        }
        for hours in [6., 24., 168.] {
            let start = Instant::now();
            let snap = st.history_snapshot(hours, now);
            let capture = start.elapsed();
            let start = Instant::now();
            let prepared = snap.prepare().unwrap();
            let prepare = start.elapsed();
            let start = Instant::now();
            let result = prepared.build_history_json_opts(false).unwrap();
            eprintln!(
                "{hours}h capture={capture:?} prepare={prepare:?} json={:?}",
                start.elapsed()
            );
            drop(result);
        }
    }

    #[test]
    fn live_steps_reuse_per_pool_and_follow_skew_in_both_directions() {
        const POOLS: [PoolCode; 3] = [PoolCode::Codex, PoolCode::Gemini, PoolCode::Claude];
        let dir = TestDir::new();
        let mut st = dir.boot();
        let now = 300_000.;
        for i in (0..1800).rev() {
            for pool in POOLS {
                let t = now - i as f64 * 120.;
                let rem = 85. + (i % 120) as f64 * 0.05;
                st.retain_anchor(&reading(pool, t, rem));
            }
        }
        // Rounded Codex tick becomes visible 40 ms before the raw AGY time.
        for pool in POOLS {
            st.retain_anchor(&reading(pool, now + MAX_FUTURE_SKEW_SEC + 0.04, 80.));
        }
        let check = |st: &mut NodeState, t: f64, lengths: [usize; 3]| {
            let mut live = st.build_live_json(t);
            let steps = POOLS.map(|p| st.official_steps(p, t));
            assert_eq!(steps.each_ref().map(|s| s.len()), lengths);
            let hit = st.build_live_json(t);
            for (pool, before) in POOLS.into_iter().zip(&steps) {
                assert!(Arc::ptr_eq(before, &st.official_steps(pool, t)));
            }
            st.official_steps_cache = Default::default();
            let fresh = st.build_live_json(t);
            // Only updated_at uses the wall clock instead of the supplied time.
            live["updated_at"] = fresh["updated_at"].clone();
            let mut hit = hit;
            hit["updated_at"] = fresh["updated_at"].clone();
            assert_eq!(
                serde_json::to_vec(&live).unwrap(),
                serde_json::to_vec(&fresh).unwrap()
            );
            assert_eq!(
                serde_json::to_vec(&hit).unwrap(),
                serde_json::to_vec(&fresh).unwrap()
            );
        };
        check(&mut st, now - 1., [1800; 3]);
        let before = POOLS.map(|p| st.official_steps(p, now - 1.));
        for (pool, old) in POOLS.into_iter().zip(&before) {
            assert!(Arc::ptr_eq(old, &st.official_steps(pool, now - 0.01)));
        }
        check(&mut st, now, [1801, 1800, 1800]);
        check(&mut st, now + 0.05, [1801; 3]);
        check(&mut st, now, [1801, 1800, 1800]);
        check(&mut st, now - 1., [1800; 3]);
        let before = POOLS.map(|p| st.official_steps(p, now));
        st.retain_anchor(&reading(PoolCode::Gemini, now + 1., 75.));
        for (pool, old) in POOLS.into_iter().zip(&before) {
            assert_eq!(
                Arc::ptr_eq(old, &st.official_steps(pool, now)),
                pool != PoolCode::Gemini
            );
        }
        check(&mut st, now, [1801, 1801, 1800]);
        st.replace_persisted_anchors(Vec::new());
        check(&mut st, now, [0; 3]);
    }

    #[test]
    fn rate_window_inherits_reset_jitter_but_reopens_agy_low_water() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        for pool in [PoolCode::Gemini, PoolCode::Claude] {
            for (t, rem, reset_ts_sec) in [
                (800., 80., 10000),
                (1000., 82., 10200),
                (2000., 81., 10200),
                (3000., 75., 10400),
                (4600., 74., 10400),
            ] {
                st.retain_anchor(&AnchorRecord {
                    reset_ts_sec,
                    ..reading(pool, t, rem)
                });
            }
            // The window opens on 82, but 10400 advances from 10000, not 10200.
            let steps = st.official_steps(pool, 4600.);
            assert_eq!(
                NodeState::official_window_burn_rate(&steps, 1., 4600., None),
                Some((2., 2.))
            );
        }
    }

    fn history_samples(pool: PoolCode, polls: &[(i64, f64, i64)]) -> Vec<HistorySample> {
        let anchors: Vec<_> = polls
            .iter()
            .map(|&(tick, rem, reset_ts_sec)| AnchorRecord {
                reset_ts_sec,
                ..reading(pool, tick as f64 / 10., rem)
            })
            .collect();
        let mut previous = None;
        history_winners(anchors.iter())
            .into_iter()
            .map(|w| {
                let sample = history_sample(&HistoryReading::new(w.anchor, w.floor), previous);
                previous = w.floor;
                sample
            })
            .collect()
    }

    #[test]
    fn r28_01_history_uses_live_credits_even_when_the_opening_is_outside_the_chart() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        for (t, rem, credits) in [
            (800., 4., 500.),
            (900., 0., 500.),
            (1010., 0., 0.),
            (4520., 0., 0.),
        ] {
            assert!(st.record_anchor(codex(t, rem, 10000, credits), false, true));
        }
        for (now, mode) in [(4520., true), (4620., false)] {
            let live = &st.build_live_json(now)["codex"];
            assert_eq!(live["credits_mode"], mode);
            assert_eq!(live["credits"], 0.);
            for hours in [1., 0.1] {
                let history = st
                    .history_snapshot(hours, now)
                    .build_history_json()
                    .unwrap();
                assert_eq!(history["codex_credits_mode"], live["credits_mode"]);
                assert_eq!(history["codex_credits"], live["credits"]);
            }
        }
    }

    #[test]
    fn r25_01_local_rollover_reaches_connected_peer_in_both_tie_orders() {
        use crate::regression::codex_wire;

        let mut b = codex_wire("q", 1, 1, 1000, 99, 10000, 500);
        b.ttl = 1;
        let local = |t, rem, reset| AnchorRecord {
            origin_node: "p".into(),
            ..codex(t, rem, reset, 500.)
        };
        for remote_first in [false, true] {
            let dir = TestDir::new();
            let peer_dir = TestDir::new();
            let mut producer = dir.boot_as("p");
            let mut peer = peer_dir.boot_as("downstream");
            assert!(producer.record_anchor(local(900., 0., 5000), true, true));
            let p = producer.outbound_queue.pop_front().unwrap();
            assert!(peer.ingest_remote_envelope(&p, 1000.));
            assert_eq!(peer.pools[0].rem_pct, Some(0.));

            if remote_first {
                assert!(producer.ingest_remote_envelope(&b, 1000.));
                assert!(producer.outbound_queue.is_empty());
            }
            assert_eq!(
                producer.record_anchor(local(1000., 99., 10000), true, true),
                !remote_first
            );
            let a = producer.outbound_queue.pop_front().unwrap();
            assert_eq!((a.origin_name.as_str(), a.ttl, a.ts_ds), ("p", 4, 10000));
            assert_eq!(a.incarnation, p.incarnation);
            assert!(a.seq > p.seq);
            assert!(peer.ingest_remote_envelope(&a, 1000.));
            assert_eq!(peer.build_live_json(1000.)["codex"]["rem_pct"], 99.);
            if !remote_first {
                assert!(producer.ingest_remote_envelope(&b, 1000.));
            }
            assert_eq!(producer.pools[0].last_anchor_origin, "q");
            assert!(producer.ws_anchors[0].is_none());
            assert!(producer.outbound_queue.is_empty());
            assert_eq!(producer.codex_state_rev, 3);
        }
    }

    #[test]
    fn r25_02_first_dated_rebound_does_not_create_unlinked_burn() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        for (t, rem, reset) in [(1000., 80., 0), (1100., 81., 10000), (1200., 81., 10000)] {
            poll(&mut st, PoolCode::Codex, t, rem, reset);
            assert_eq!(st.pending_balance[0].codex_floor.unwrap().rem_pct, 80.);
        }
        let h = st.history_snapshot(0., 1200.).build_history_json().unwrap();
        assert_eq!(h["bucket_events"], json!([]));
        assert_eq!(h["has_unlinked"], false);
    }

    #[test]
    fn r26_04_rebound_closes_deferred_drop_at_the_resolved_floor() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        let idx = PoolCode::Codex as usize;
        for (t, rem) in [(1000., 80.), (1010., 78.)] {
            poll(&mut st, PoolCode::Codex, t, rem, 10000);
        }
        assert_eq!(st.calibration[idx], Some((1000., 80., 10000)));
        assert!(st.cloud_bursts[idx].is_empty());
        for (t, rem) in [(1060., 79.), (1120., 78.)] {
            poll(&mut st, PoolCode::Codex, t, rem, 10000);
            assert_eq!(st.calibration[idx], Some((1060., 78., 10000)));
            assert_eq!(st.cloud_bursts[idx].len(), 1);
            let burst = &st.cloud_bursts[idx][0];
            assert_eq!((burst.window_start_ts, burst.t), (1000., 1060.));
            assert_eq!(burst.delta_pct * UBP_PER_PCT as f64, 200_000.);
        }
    }

    #[tokio::test]
    async fn r28_03_dormant_same_tick_vote_does_not_freeze_calibration_cutoff() {
        use crate::regression::codex_wire;
        let mut expected = None;
        for late_c in [false, true] {
            let dir = TestDir::new();
            let mut st = dir.boot();
            let a = codex_wire("p", 1, 1, 1000, 80, 10000, 500);
            let b = codex_wire("q", 1, 1, 1060, 79, 9000, 500);
            let c = codex_wire("p", 1, 2, 1010, 80, 10000, 500);
            let e = codex_wire("p", 1, 3, 1060, 78, 10000, 500);
            assert!(st.ingest_remote_envelope(&a, 1060.));
            st.ingest_remote_envelope(&b, 1060.);
            assert!(!st.codex_cal_cutoff.contains_key(&10600));
            st.record_local_debit(1005., PoolCode::Codex, "gpt-5", 2_000_000, 5., 700);
            for poll in if late_c { [&e, &c] } else { [&c, &e] } {
                assert!(st.ingest_remote_envelope(poll, 1060.));
            }
            let cutoff = st
                .persisted_anchors
                .iter()
                .find(|a| {
                    a.origin_node == e.origin_name
                        && a.source_version == Some((e.incarnation, e.seq))
                })
                .unwrap()
                .event_ordinal;
            let mut check = |s: &NodeState| {
                assert_eq!(s.codex_cal_cutoff[&10600], cutoff);
                assert_r28_linked_drop(s);
                assert_eq!(&s.fitter, expected.get_or_insert_with(|| s.fitter.clone()));
            };
            check(&st);
            compact(st).await;
            check(&dir.boot());
        }
    }

    fn assert_r28_linked_drop(st: &NodeState) {
        let profile = &st.fitter.profiles["gpt-5"];
        assert_eq!(profile.kappa_ubp_per_ktok, 97);
        assert_eq!(profile.clean_solo_windows, 1);
        assert_eq!(
            st.fitter.anchor_validation[0].explained_server_drop_ubp,
            190_000
        );
        assert!(st.cloud_bursts[0].is_empty());
    }

    #[tokio::test]
    async fn r28_03_promoted_dormant_vote_freezes_at_promotion_ordinal() {
        use crate::regression::codex_wire;
        let mut expected = None;
        for dormant in [true, false] {
            let dir = TestDir::new();
            let mut st = dir.boot();
            let a = codex_wire("p", 1, 1, 1000, 80, 10000, 500);
            let b = codex_wire("q", 1, 1, 1060, 78, 9000, 500);
            let x = codex_wire("p", 2, 1, 1000, 80, 9000, 500);
            let c = codex_wire("p", 2, 2, 1010, 80, 9000, 500);
            assert!(st.ingest_remote_envelope(&a, 1060.));
            st.ingest_remote_envelope(if dormant { &b } else { &x }, 1060.);
            assert!(!st.codex_cal_cutoff.contains_key(&10600));
            st.record_local_debit(1005., PoolCode::Codex, "gpt-5", 2_000_000, 5., 700);
            assert!(st.ingest_remote_envelope(if dormant { &x } else { &b }, 1060.));
            let cutoff = st.persisted_anchors.last().unwrap().event_ordinal;
            assert!(cutoff > st.uncompacted_debits[0].event_ordinal);
            let mut check = |s: &NodeState| {
                assert_eq!(s.codex_cal_cutoff[&10600], cutoff);
                assert_r28_linked_drop(s);
                assert_eq!(&s.fitter, expected.get_or_insert_with(|| s.fitter.clone()));
            };
            check(&st);
            assert!(st.ingest_remote_envelope(&c, 1060.));
            check(&st);
            compact(st).await;
            check(&dir.boot());
        }
    }

    #[tokio::test]
    async fn r28_03_withdrawal_releases_cutoff_but_replacement_preserves_it() {
        use crate::regression::codex_wire;
        for withdraw in [true, false] {
            let dir = TestDir::new();
            let mut st = dir.boot();
            let reset = if withdraw { 10000 } else { 9000 };
            for a in [
                codex_wire("p", 1, 1, 1000, 80, 9000, 500),
                codex_wire("q", 1, 1, 1060, 79, 9000, 500),
            ] {
                assert!(st.ingest_remote_envelope(&a, 1060.));
            }
            let first = st.codex_cal_cutoff[&10600];
            if withdraw {
                let x = codex_wire("p", 2, 1, 1000, 80, reset, 500);
                assert!(st.ingest_remote_envelope(&x, 1060.));
                assert!(!st.codex_cal_cutoff.contains_key(&10600));
            }
            st.record_local_debit(1005., PoolCode::Codex, "gpt-5", 2_000_000, 5., 700);
            let e = codex_wire("q", 1, 2, 1060, 78, reset, 500);
            assert!(st.ingest_remote_envelope(&e, 1060.));
            let last = st.persisted_anchors.last().unwrap().event_ordinal;
            let check = |s: &NodeState| {
                if withdraw {
                    assert_eq!(s.codex_cal_cutoff[&10600], last);
                    assert_r28_linked_drop(s);
                } else {
                    assert_eq!(s.codex_cal_cutoff[&10600], first);
                    assert_eq!(s.fitter.profiles["gpt-5"].clean_solo_windows, 0);
                    assert_eq!(s.fitter.anchor_validation[0].explained_server_drop_ubp, 0);
                }
            };
            check(&st);
            let c = codex_wire("q", 1, 3, 1010, 80, reset, 500);
            assert!(st.ingest_remote_envelope(&c, 1060.));
            check(&st);
            compact(st).await;
            check(&dir.boot());
        }
    }

    #[tokio::test]
    async fn r27_04_deferred_rebound_replays_linked_tokens_at_the_resolved_floor() {
        let pool = PoolCode::Codex;
        let mut expected = None;
        for order in [
            [(1010., 78.), (1060., 80.), (1120., 78.)],
            [(1060., 80.), (1120., 78.), (1010., 78.)],
        ] {
            let dir = TestDir::new();
            let mut st = dir.boot();
            poll(&mut st, pool, 1000., 80., 10_000);
            st.record_local_debit(1005., pool, "gpt-5", 2_000_000, 5., 700);
            for (t, rem) in order {
                poll(&mut st, pool, t, rem, 10_000);
            }
            let mut check = |s: &NodeState| {
                assert_eq!(s.calibration[0], Some((1060., 78., 10_000)));
                assert!(s.cloud_bursts[0].is_empty());
                assert_eq!(s.build_live_json(1120.)["codex"]["rate_cloud"], 0.);
                let stats = &s.fitter.anchor_validation[0];
                assert_eq!(stats.windows, 1);
                assert_eq!(stats.total_server_drop_ubp, 200_000);
                assert_eq!(stats.explained_server_drop_ubp, 190_000);
                let profile = &s.fitter.profiles["gpt-5"];
                assert_eq!(profile.kappa_ubp_per_ktok, 97);
                assert_eq!(profile.clean_solo_windows, 1);
                assert_eq!(&s.fitter, expected.get_or_insert_with(|| s.fitter.clone()));
            };
            check(&st);
            compact(st).await;
            check(&dir.boot());
        }
    }

    #[tokio::test]
    async fn r27_04_rebound_keeps_delayed_and_closing_tick_debits_separate() {
        let pool = PoolCode::Codex;
        let mut expected = None;
        for late in [false, true] {
            let dir = TestDir::new();
            let mut st = dir.boot();
            poll(&mut st, pool, 1000., 80., 10_000);
            if !late {
                poll(&mut st, pool, 1010., 78., 10_000);
            }
            poll(&mut st, pool, 1030., 80., 10_000);
            // The closing tick belongs to the next window even if seen first.
            st.record_local_debit(1060., pool, "gpt-5", 1_000_000, 5., 700);
            poll(&mut st, pool, 1060., 80., 10_000);
            // This late debit offsets cloud burn without training at 1060.
            st.record_local_debit(1005., pool, "gpt-5", 1_000_000, 5., 700);
            poll(&mut st, pool, 1120., 77., 10_000);
            if late {
                compact(st).await;
                st = dir.boot();
                poll(&mut st, pool, 1010., 78., 10_000);
            }
            let check = |s: &NodeState| {
                assert_eq!(s.cloud_bursts[0].len(), 1);
                let burst = &s.cloud_bursts[0][0];
                assert_eq!((burst.t, burst.delta_pct), (1060., 1.05));
                let stats = &s.fitter.anchor_validation[0];
                assert_eq!(stats.windows, 1);
                assert_eq!(stats.explained_server_drop_ubp, 95_000);
                assert_eq!(s.fitter.profiles["gpt-5"].calibrated_until_ts_ds, 11_200);
                s.fitter.clone()
            };
            let result = check(&st);
            assert_eq!(&result, expected.get_or_insert_with(|| result.clone()));
            compact(st).await;
            assert_eq!(check(&dir.boot()), result);
        }
    }

    #[test]
    fn r27_06_extreme_agy_balances_stay_bounded_through_confirmation() {
        for pool in [PoolCode::Gemini, PoolCode::Claude] {
            let dir = TestDir::new();
            let mut st = dir.boot();
            let idx = pool as usize;
            for (t, rem) in [(1000., i64::MAX), (1060., i64::MIN), (1180., i64::MIN)] {
                let anchor = reading(pool, t, rem as f64 / UBP_PER_PCT as f64);
                st.calibrate_anchor(&anchor, deciseconds(t), None, false, t);
            }
            assert_eq!(st.pending_agy_drop[idx], None);
            assert_eq!(st.cloud_bursts[idx].len(), 1);
            assert_eq!(st.cloud_bursts[idx][0].delta_pct, 100.);
        }
    }

    #[test]
    fn r25_03_expired_calibration_opens_at_the_resolved_floor() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        let idx = PoolCode::Codex as usize;
        for (t, rem) in [(1000., 80.), (8200., 81.), (8300., 80.)] {
            poll(&mut st, PoolCode::Codex, t, rem, 10000);
            assert_eq!(st.pending_balance[idx].codex_floor.unwrap().rem_pct, 80.);
            assert_eq!(st.calibration[idx].unwrap().1, 80.);
        }
        assert_eq!(st.calibration[idx].unwrap().0, 8200.);
        assert!(st.cloud_bursts[idx].is_empty());
        assert_eq!(st.build_live_json(8300.)["codex"]["rate_cloud"], 0.);
    }

    #[tokio::test]
    async fn r26_05_deferred_replay_preserves_versions_and_hops_across_compaction() {
        let dir = TestDir::new();
        let relay = crate::regression::r26_future_relay(&dir);
        let check = |relay: &NodeState| {
            let downstream = TestDir::new();
            let mut peer = downstream.boot_as("downstream");
            let initial = relay.reconnect_anchors(1000.);
            assert_eq!(initial.len(), 1);
            assert!(peer.ingest_remote_envelope(&initial[0], 1000.));
            assert_eq!(peer.pools[0].rem_pct, Some(0.));
            assert!(relay.reconnect_debits(1000.).is_empty());
            let after = skew_end_ds(1000.);
            assert_eq!(relay.next_future_eligible_ds(after), Some(10_030));
            let (rewound, next) = relay.deferred_future_envelopes(10_040, 1000.);
            assert!(rewound.is_empty());
            assert_eq!(next, Some(10_030));
            for now in [1000., 1000.99] {
                let (batch, next) = relay.deferred_future_envelopes(after, now);
                assert!(batch.is_empty());
                assert_eq!(next, Some(10_030));
            }
            let (batch, next) = relay.deferred_future_envelopes(after, 1001.);
            assert_eq!(next, None);
            assert_eq!(batch.len(), 2);
            for (e, (seq, ttl)) in batch.iter().zip([(2, 3), (3, 2)]) {
                assert_eq!(
                    (e.origin_name.as_str(), e.incarnation, e.seq, e.ttl, e.ts_ds),
                    ("source", 7, seq, ttl, 10_030)
                );
                assert!(peer.ingest_remote_envelope(e, 1001.));
                assert_eq!(peer.pools[0].last_anchor_rem_pct, Some(99.));
            }
            assert_eq!(peer.uncompacted_debits[0].actual_ubp, 50_000);
            assert_eq!(peer.pools[0].rem_pct, Some(98.5));
            assert_eq!(relay.next_future_eligible_ds(10_030), None);
            assert!(relay.deferred_future_envelopes(10_030, 1010.).0.is_empty());
        };
        check(&relay);
        let duplicate = relay.uncompacted_debits[0].clone();
        compact(relay).await;
        let mut cold = dir.boot_as("relay");
        assert!(cold.uncompacted_debits.is_empty());
        check(&cold);
        cold.uncompacted_debits.push(duplicate);
        check(&cold);
    }

    #[test]
    fn r26_05_deadlines_skip_exhausted_hops_and_include_local_debits() {
        use crate::regression::codex_wire;
        let dir = TestDir::new();
        let mut st = dir.boot();
        let mut anchor = codex_wire("remote", 3, 1, 1003, 99, 605800, 500);
        anchor.ttl = 1;
        assert!(st.ingest_for_mesh(&anchor, 1000., true));
        st.record_local_debit(1005., PoolCode::Codex, "gpt-5", 526_316, 10., 720);
        let local = st.outbound_queue.pop_back().unwrap();
        let mut debit = local.clone();
        debit.origin_name = "remote".into();
        debit.incarnation = 3;
        debit.seq = 2;
        debit.ts_ds = 10_040;
        debit.ttl = 1;
        assert!(st.ingest_for_mesh(&debit, 1000., true));
        assert_eq!(st.next_future_eligible_ds(10_020), Some(10_050));
        let (batch, next) = st.deferred_future_envelopes(10_020, 1003.);
        assert_eq!(next, None);
        assert_eq!(batch.len(), 1);
        assert_eq!(
            (
                batch[0].origin_name.as_str(),
                batch[0].incarnation,
                batch[0].seq,
                batch[0].ttl
            ),
            ("local", local.incarnation, local.seq, 4)
        );
    }

    #[tokio::test]
    async fn r25_04_revision_advances_when_an_incarnation_withdraws_the_tip() {
        use crate::regression::{check_codex_recovery, codex_wire};

        let dir = TestDir::new();
        let mut st = dir.boot();
        let now = 1020.;
        assert_eq!(st.codex_state_rev, 0);
        for env in [
            codex_wire("q", 1, 1, 1000, 99, 10000, 500),
            codex_wire("p", 1, 1, 1010, 0, 10000, 450),
        ] {
            assert!(st.ingest_remote_envelope(&env, now));
        }
        let before = st.build_live_json(now);
        let old = st.history_snapshot(1., now);
        assert_eq!(before["codex"]["last_anchor_ts"], 1010.);
        assert_eq!(before["codex"]["state_rev"], 2);
        let withdrawal = codex_wire("p", 2, 1, 1000, 100, 10000, 500);
        assert!(st.ingest_remote_envelope(&withdrawal, now));
        assert!(!st.ingest_remote_envelope(&withdrawal, now));
        assert_eq!(old.build_history_json().unwrap()["codex_state_rev"], 2);
        check_codex_recovery(&dir, st, |s| {
            let live = s.build_live_json(now);
            let history = s.history_snapshot(1., now).build_history_json().unwrap();
            assert_eq!(live["codex"]["last_anchor_ts"], 1000.);
            assert_eq!(live["codex"]["state_rev"], 3);
            assert_eq!(history["codex_state_rev"], live["codex"]["state_rev"]);
        })
        .await;
    }

    #[test]
    fn r23_04_unlinked_burn_uses_the_resolved_codex_floor() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        for (t, rem) in [(1000., 98.4), (1100., 99.6), (1200., 98.4)] {
            poll(&mut st, PoolCode::Codex, t, rem, 10_000);
            assert_eq!(st.pending_balance[0].codex_floor.unwrap().rem_pct, 98.4);
        }
        let h = st.history_snapshot(0., 1200.).build_history_json().unwrap();
        assert_eq!(h["bucket_events"], json!([]));
        assert_eq!(h["has_unlinked"], false);

        // Put the bounce before the snapshot baseline and keep a genuine
        // visible drop. The prefix and visible samples use the same floor.
        poll(&mut st, PoolCode::Codex, 9500., 80., 10_000);
        poll(&mut st, PoolCode::Codex, 9600., 78., 10_000);
        let snapshot = st.history_snapshot(50. / 3600., 9600.).prepare().unwrap();
        assert_eq!(snapshot.initial_cycles[0].unwrap().rem, 98.4);
        let h = snapshot.build_history_json_opts(false).unwrap();
        assert_eq!(h["has_unlinked"], true);
        let events = h["bucket_events"].as_array().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["t"], 9600.);
        assert_eq!(events[0]["bp"], 200.);
    }

    #[tokio::test]
    async fn r23_05_anchor_version_index_tracks_replay_upgrades_and_compaction() {
        use crate::regression::{codex_wire, test_api};
        let check = |s: &NodeState| {
            let mut expected = HashMap::new();
            for (i, a) in s.persisted_anchors.iter().enumerate() {
                if let Some((inc, seq)) = a.source_version {
                    let key = (a.origin_node.clone(), a.pool, inc, seq);
                    assert_eq!(expected.insert(key, i), None);
                }
            }
            assert_eq!(s.anchor_version_index, expected);
        };
        for archive in [false, true] {
            let dir = TestDir::new();
            let mut st = dir.boot();
            // Compaction removes interior AGY polls, shifting both Codex slots.
            for t in [1000., 1010., 1020., 1030., 1_500_000.] {
                st.record_anchor(reading(PoolCode::Gemini, t, 50.), true, true);
                check(&st);
            }
            let mut a = codex_wire("p", 2, 1, 1000, 99, 10000, 500);
            let mut b = codex_wire("p", 3, 1, 1000, 99, 10000, 500);
            b.ttl = 3;
            a.ttl = 1;
            assert!(st.ingest_remote_envelope(&b, 1000.));
            assert!(!st.ingest_remote_envelope(&a, 1000.));
            assert_eq!(st.dedup_table["p"].anchor_versions[0], Some((3, 1)));
            check(&st);
            let before = st.persisted_anchors.len();
            if archive {
                st.record_local_debit(1000., PoolCode::Claude, "test", 1000, 1., 0);
            }
            let ctx = test_api(st);
            let result = crate::api::post_compact_archive(axum::extract::State(ctx.clone()))
                .await
                .0;
            assert_eq!(result["ok"], true);
            let mut st = ctx.state.write().await;
            assert!(st.persisted_anchors.len() < before);
            check(&st);
            st.outbound_queue.clear();
            for (mut env, old, new) in [(a, 0, 3), (b, 2, 4)] {
                let key = (
                    env.origin_name.clone(),
                    PoolCode::Codex,
                    env.incarnation,
                    env.seq,
                );
                let i = st.anchor_version_index[&key];
                assert_eq!(st.persisted_anchors[i].relay_ttl, Some(old));
                env.ttl = new + 1;
                let cached = st.official_steps(PoolCode::Codex, 1000.);
                assert!(!st.ingest_for_mesh(&env, 1000., true));
                assert!(Arc::ptr_eq(
                    &cached,
                    &st.official_steps(PoolCode::Codex, 1000.)
                ));
                assert_eq!(st.persisted_anchors[i].relay_ttl, Some(new));
                assert_eq!(st.outbound_queue.pop_front().unwrap().ttl, new);
                check(&st);
            }
            let votes = st.persisted_anchors.clone();
            st.store.flush_wal().unwrap();
            drop(st);
            drop(ctx);
            let mut cold = dir.boot();
            assert_eq!(cold.persisted_anchors, votes);
            check(&cold);
            let replay = cold.codex_reconnect_envelopes(1000.);
            assert_eq!(replay.len(), 2);
            for e in replay {
                assert!(!cold.ingest_for_mesh(&e, 1000., true));
            }
            assert_eq!(cold.persisted_anchors, votes);
            assert!(cold.outbound_queue.is_empty());
            check(&cold);
            cold.replace_persisted_anchors(Vec::new());
            check(&cold);
        }
    }

    #[tokio::test]
    async fn r16_01_compaction_keeps_the_only_surviving_deadline_binding() {
        use crate::regression::{check_codex_recovery, codex_wire};
        let dir = TestDir::new();
        let mut st = dir.boot();
        let now = 1_300_000.;
        for poll in [
            codex_wire("q", 1, 1, 900, 0, 0, 500),
            codex_wire("p", 1, 1, 1010, 99, 10000, 500),
            codex_wire("q", 1, 2, 1020, 99, 10000, 500),
            codex_wire("p", 1, 2, 1030, 99, 10000, 500),
            codex_wire("q", 1, 3, 1050, 99, 0, 500),
            codex_wire("p", 2, 1, 1000, 99, 0, 500),
            codex_wire("q", 1, 4, 1_300_000, 0, 0, 500),
        ] {
            st.ingest_remote_envelope(&poll, now);
        }
        check_codex_recovery(&dir, st, |s| {
            assert!(s
                .persisted_anchors
                .iter()
                .any(|a| a.ts_sec == 1020. && a.is_codex_vote()));
            let live = &s.build_live_json(now)["codex"];
            assert_eq!(live["rem_pct"], 0.);
            assert_eq!(live["credits_mode"], true);
        })
        .await;
    }

    #[tokio::test]
    async fn r16_02_reconnect_replays_debit_from_plateau_crossing_cutoff() {
        check_reopened_plateau(90_500, false).await;
    }

    #[tokio::test]
    async fn r17_01_reconnect_preserves_debit_before_exact_cutoff_replacement() {
        check_reopened_plateau(90_400, false).await;
    }

    #[tokio::test]
    async fn r18_01_preloaded_receiver_recovers_pre_cutoff_plateau() {
        check_reopened_plateau(90_400, true).await;
    }

    #[tokio::test]
    async fn r22_01_reconnect_preserves_debits_for_pre_cutoff_replacements() {
        check_reopened_plateau(90_399, true).await;
        check_reopened_plateau(90_399, false).await;
    }

    #[tokio::test]
    async fn r22_01_early_opening_after_reconnect_recovers_old_debit() {
        use crate::regression::{codex_wire, replay_reconnect};
        let now = 1_300_000.;
        for archive in [false, true] {
            let (src, dst) = (TestDir::new(), TestDir::new());
            let mut sender = src.boot();
            sender.record_local_debit(1000., PoolCode::Codex, "gpt-5", 526_316, 10., 720);
            assert!(sender.record_anchor(codex(now, 80., 0, 500.), true, true));
            if archive {
                compact(sender).await;
                sender = src.boot();
                assert!(sender.uncompacted_debits.is_empty());
            }
            let mut peer = dst.boot_as("receiver");
            assert_eq!(replay_reconnect(&sender, &mut peer, now), [13_000_000]);
            let replay = sender.reconnect_debits(now);
            assert_eq!(replay.len(), 1);
            assert_eq!(replay[0].ts_ds, 10_000);
            assert!(peer.ingest_remote_envelope(&replay[0], now));
            let opening = codex_wire("p", 1, 1, 900, 80, 0, 500);
            for node in [&mut sender, &mut peer] {
                assert_eq!(node.pools[0].rem_pct, Some(80.));
                node.ingest_remote_envelope(&opening, now);
                assert_eq!(node.pending_balance[0].codex_floor.unwrap().start_ds, 9000);
                assert_eq!(node.pools[0].rem_pct, Some(79.5));
            }
        }
    }

    #[test]
    fn r18_01_reconnect_admits_interior_pre_cutoff_corrections() {
        use crate::regression::codex_wire;
        let dir = TestDir::new();
        let mut st = dir.boot();
        let now = 1_300_000.;
        for (seq, t) in [(4, 1_300_000), (1, 90_000), (3, 90_399)] {
            assert!(st.ingest_remote_envelope(&codex_wire("p", 1, seq, t, 0, 0, 500), now));
        }
        let late = codex_wire("p", 1, 2, 90_100, 0, 0, 450);
        assert!(st.ingest_remote_envelope(&late, now));
        assert!(!st.ingest_remote_envelope(&late, now));
        assert!(st
            .reconnect_anchors(now)
            .iter()
            .any(|e| e.ts_ds == late.ts_ds));
        assert_eq!(st.build_live_json(now)["codex"]["credits"], 500.);
    }

    async fn check_reopened_plateau(replaced: i64, preload: bool) {
        use crate::regression::{codex_wire, replay_reconnect};
        let now = 1_300_000.;
        for archive in [false, true] {
            let (dir, dst) = (TestDir::new(), TestDir::new());
            let mut st = dir.boot();
            assert!(st.record_anchor(codex(90_000., 0.5, 0, 500.), true, true));
            st.record_local_debit(90_100., PoolCode::Codex, "gpt-5", 526_316, 10., 720);
            assert!(st.record_anchor(codex(replaced as f64, 0., 0, 500.), true, true));
            assert!(st.record_anchor(codex(now, 0.5, 0, 500.), true, true));
            if archive {
                compact(st).await;
                st = dir.boot();
                assert!(st.uncompacted_debits.is_empty());
            }
            let mut peer = dst.boot_as("receiver");
            if preload {
                let latest = st.reconnect_anchors(now).pop().unwrap();
                assert_eq!(latest.ts_ds, 13_000_000);
                assert!(peer.ingest_remote_envelope(&latest, now));
            }
            replay_reconnect(&st, &mut peer, now);
            let replay = st.reconnect_debits(now);
            assert_eq!(replay.len(), 1);
            assert_eq!(replay[0].ts_ds, 901_000);
            assert!(matches!(
                replay[0].payload,
                WirePayload::DebitResidual {
                    actual_ubp: 50_000,
                    ..
                }
            ));
            assert!(peer.ingest_remote_envelope(&replay[0], now));
            let mut replacement = codex_wire("p", 1, 1, replaced, 0, 100_000, 500);
            if let WirePayload::AnchorResidual { server_rem_ubp, .. } = &mut replacement.payload {
                *server_rem_ubp = 50_000;
            }
            for node in [&mut st, &mut peer] {
                assert_eq!(
                    node.pending_balance[0].codex_floor.unwrap().start_ds,
                    replaced * 10
                );
                node.ingest_remote_envelope(&replacement, now);
                assert_eq!(
                    node.pending_balance[0].codex_floor.unwrap().start_ds,
                    900_000
                );
                let live = &node.build_live_json(now)["codex"];
                assert_eq!(live["rem_pct"], 0.);
                assert_eq!(live["credits_mode"], true);
            }
        }
    }

    #[tokio::test]
    async fn r17_02_reconnect_fills_missing_credit_baseline_before_cutoff() {
        use crate::regression::{check_codex_recovery, codex_wire, replay_reconnect};
        let (src, dst) = (TestDir::new(), TestDir::new());
        let mut sender = src.boot_as("sender");
        let mut peer = dst.boot();
        let now = 1_300_000.;
        let latest = codex_wire("p", 1, 2, 1_300_000, 0, 0, -1);
        assert!(sender.ingest_remote_envelope(&codex_wire("p", 1, 1, 90_399, 0, 0, 450), now));
        assert!(sender.ingest_remote_envelope(&latest, now));
        assert!(peer.ingest_remote_envelope(&latest, now));
        assert!(peer.codex_credits.floor.is_none());
        assert_eq!(
            replay_reconnect(&sender, &mut peer, now),
            [903_990, 13_000_000]
        );
        check_codex_recovery(&dst, peer, |s| {
            let live = &s.build_live_json(now)["codex"];
            assert_eq!(live["credits"], 450.);
            assert_eq!(live["credits_mode"], true);
        })
        .await;
    }

    #[tokio::test]
    async fn r18_02_carried_credits_converge_in_every_arrival_order() {
        use crate::regression::{check_codex_recovery, codex_wire, THREE_POLL_ORDERS};
        let now = 1_300_000.;
        let polls = [
            codex_wire("p", 1, 1, 90_000, 0, 0, 500),
            codex_wire("p", 1, 2, 90_399, 0, 0, 450),
            codex_wire("p", 1, 3, 1_300_000, 0, 0, -1),
        ];
        for order in THREE_POLL_ORDERS {
            let dir = TestDir::new();
            let mut st = dir.boot();
            for i in order {
                assert!(st.ingest_remote_envelope(&polls[i], now), "{order:?}");
            }
            check_codex_recovery(&dir, st, |s| {
                assert_eq!(
                    s.build_live_json(now)["codex"]["credits"],
                    450.,
                    "{order:?}"
                );
            })
            .await;
        }
    }

    #[tokio::test]
    async fn r19_01_missing_pre_cutoff_credits_converge_in_every_arrival_order() {
        use crate::regression::{check_codex_recovery, codex_wire, THREE_POLL_ORDERS};
        let now = 1_300_000.;
        let polls = [
            codex_wire("p", 1, 1, 90_000, 0, 0, 450),
            codex_wire("p", 1, 2, 90_399, 0, 0, -1),
            codex_wire("p", 1, 3, 1_300_000, 0, 0, 500),
        ];
        for order in THREE_POLL_ORDERS {
            let dir = TestDir::new();
            let mut st = dir.boot();
            for i in order {
                st.ingest_remote_envelope(&polls[i], now);
            }
            check_codex_recovery(&dir, st, |s| {
                assert_eq!(
                    s.build_live_json(now)["codex"]["credits"],
                    450.,
                    "{order:?}"
                );
            })
            .await;
        }
    }

    #[tokio::test]
    async fn r19_01_pre_cutoff_plateau_includes_debit_in_every_arrival_order() {
        use crate::regression::{check_codex_recovery, codex_debit, codex_wire, THREE_POLL_ORDERS};
        let now = 1_300_000.;
        let polls = [(1, 90_000), (2, 90_399), (3, 1_300_000)].map(|(seq, t)| {
            let mut poll = codex_wire("p", 1, seq, t, 0, 0, 500);
            if let WirePayload::AnchorResidual { server_rem_ubp, .. } = &mut poll.payload {
                *server_rem_ubp = 50_000;
            }
            poll
        });
        for order in THREE_POLL_ORDERS {
            let dir = TestDir::new();
            let mut st = dir.boot();
            for i in order {
                st.ingest_remote_envelope(&polls[i], now);
            }
            codex_debit(&mut st, 90_100., 50_000);
            check_codex_recovery(&dir, st, |s| {
                assert_eq!(
                    s.pending_balance[0].codex_floor.unwrap().start_ds,
                    900_000,
                    "{order:?}"
                );
                let live = &s.build_live_json(now)["codex"];
                assert_eq!(live["rem_pct"], 0., "{order:?}");
                assert_eq!(live["credits_mode"], true, "{order:?}");
            })
            .await;
        }
    }

    #[test]
    fn r20_01_earlier_opening_can_change_quota_or_cycle() {
        for (rem, reset) in [
            (0.50001, OLD_RESET),
            (0.5, NEW_RESET),
            (0.5, OLD_RESET - 301),
            (0.5, OLD_RESET - 300),
            (0.5, 0),
        ] {
            let dir = TestDir::new();
            let mut st = dir.boot();
            for t in [90_399., 1_300_000.] {
                assert!(st.record_anchor(codex(t, 0.5, OLD_RESET, 500.), false, true));
            }
            let earlier = codex(90_000., rem, reset, 500.);
            assert!(st.record_anchor(earlier, true, true));
            assert!(st
                .compacted_anchors(1_300_000.)
                .iter()
                .any(|a| a.is_codex_vote() && a.ts_sec == 90_000.));
        }
    }

    #[test]
    fn r20_01_remote_interior_admission_is_independent_of_pre_cutoff_structure() {
        use crate::regression::codex_wire;
        let now = 1_300_000.;
        for (origin, inc, t, reset) in [
            ("p", 1, 90_200, 0),
            ("p", 2, 90_200, 0),
            ("q", 1, 90_200, 0),
            ("q", 1, 90_200, OLD_RESET),
            ("q", 1, 90_399, 0),
        ] {
            let dir = TestDir::new();
            let mut st = dir.boot();
            for (seq, t) in [(1, 90_000), (2, 90_399), (3, 1_300_000)] {
                assert!(st.ingest_remote_envelope(&codex_wire("p", 1, seq, t, 0, 0, 500), now));
            }
            let candidate = codex_wire(origin, inc, 4, t, 0, reset, 450);
            st.ingest_remote_envelope(&candidate, now);
            assert!(st.compacted_anchors(now).iter().any(|a| a.is_codex_vote()
                && a.origin_node == origin
                && a.source_version == Some((inc, 4))));
            assert!(!st.ingest_remote_envelope(&candidate, now));
        }
    }

    async fn check_pre_cutoff_rollover(polls: &[MeshEnvelope], order: &[usize]) {
        let now = 1_300_000.;
        let dir = TestDir::new();
        let mut st = dir.boot();
        for &i in order {
            st.ingest_remote_envelope(&polls[i], now);
        }
        crate::regression::check_codex_recovery(&dir, st, |s| {
            let live = &s.build_live_json(now)["codex"];
            assert_eq!(live["rem_pct"], 99., "{order:?}");
            assert_eq!(live["credits"], 500., "{order:?}");
            assert_eq!(live["credits_mode"], false, "{order:?}");
        })
        .await;
    }

    #[tokio::test]
    async fn r20_01_earlier_rollover_predecessor_converges_in_all_six_orders() {
        use crate::regression::{codex_wire, THREE_POLL_ORDERS};
        let polls = [
            codex_wire("p", 1, 1, 90_000, 0, 0, 500),
            codex_wire("p", 1, 2, 90_399, 99, 0, 500),
            codex_wire("p", 1, 3, 1_300_000, 0, 0, 500),
        ];
        for order in THREE_POLL_ORDERS {
            check_pre_cutoff_rollover(&polls, &order).await;
        }
    }

    #[tokio::test]
    async fn r20_01_interior_rollover_predecessor_converges_in_all_24_orders() {
        use crate::regression::{codex_wire, THREE_POLL_ORDERS};
        let polls = [
            codex_wire("p", 1, 1, 90_000, 99, 0, 500),
            codex_wire("p", 1, 2, 90_200, 0, 0, 500),
            codex_wire("p", 1, 3, 90_399, 99, 0, 500),
            codex_wire("p", 1, 4, 1_300_000, 0, 0, 500),
        ];
        for prefix in THREE_POLL_ORDERS {
            for pos in 0..=3 {
                let mut order = prefix.to_vec();
                order.insert(pos, 3);
                check_pre_cutoff_rollover(&polls, &order).await;
            }
        }
    }

    fn r21_01_polls(credits: i64) -> [MeshEnvelope; 6] {
        use crate::regression::codex_wire;
        [
            codex_wire("p", 1, 1, 90_000, 99, 0, credits),
            codex_wire("p", 1, 2, 90_050, 0, 0, credits),
            codex_wire("p", 1, 3, 90_100, 99, 0, credits),
            codex_wire("p", 1, 4, 90_399, 99, 0, credits),
            codex_wire("p", 1, 5, 90_450, 0, 90_600, credits),
            codex_wire("p", 1, 6, 1_300_000, 0, 0, credits),
        ]
    }

    async fn check_old_votes<const N: usize>(polls: [MeshEnvelope; N], expected: f64) {
        use crate::regression::{check_codex_recovery, poll_orders};
        let now = 1_300_000.;
        for order in poll_orders::<N>() {
            let dir = TestDir::new();
            let mut st = dir.boot();
            for i in order {
                st.ingest_remote_envelope(&polls[i], now);
            }
            let votes = st.persisted_anchors.clone();
            assert_eq!(votes.len(), N, "{order:?}");
            assert!(votes.iter().all(|a| a.is_codex_vote() && !a.deferred));
            check_codex_recovery(&dir, st, |s| {
                assert_eq!(s.persisted_anchors, votes, "{order:?}");
                let live = &s.build_live_json(now)["codex"];
                assert_eq!(live["rem_pct"], 0., "{order:?}");
                assert_eq!(live["credits"], expected, "{order:?}");
                assert_eq!(live["credits_mode"], true, "{order:?}");
            })
            .await;
        }
    }

    #[tokio::test]
    async fn r21_01_identical_polls_converge_in_all_720_orders() {
        check_old_votes(r21_01_polls(500), 500.).await;
    }

    #[tokio::test]
    async fn r21_01_compact_and_reconnect_before_b_preserves_c_even_without_credits() {
        use crate::regression::{check_codex_recovery, replay_reconnect};
        let now = 1_300_000.;
        for credits in [500, -1] {
            let polls = r21_01_polls(credits);
            for order in [[0, 2, 3, 4, 5], [0, 3, 4, 5, 2]] {
                let dir = TestDir::new();
                let mut st = dir.boot();
                for i in order {
                    st.ingest_remote_envelope(&polls[i], now);
                }
                compact(st).await;
                let mut cold = dir.boot();
                let dst = TestDir::new();
                let mut peer = dst.boot_as("receiver");
                assert_eq!(
                    replay_reconnect(&cold, &mut peer, now),
                    [900_000, 901_000, 903_990, 904_500, 13_000_000]
                );
                for s in [&mut cold, &mut peer] {
                    assert!(s.ingest_remote_envelope(&polls[1], now));
                    let live = &s.build_live_json(now)["codex"];
                    assert_eq!(live["rem_pct"], 0.);
                    assert_eq!(live["credits_mode"], credits > 0);
                }
                check_codex_recovery(&dir, cold, |s| {
                    assert_eq!(s.build_live_json(now)["codex"]["rem_pct"], 0.);
                })
                .await;
            }
        }
    }

    #[tokio::test]
    async fn r21_02_interior_top_up_converges_in_all_24_orders() {
        use crate::regression::codex_wire;
        check_old_votes(
            [
                codex_wire("p", 1, 1, 90_000, 0, 0, 500),
                codex_wire("p", 1, 2, 90_200, 0, 0, 510),
                codex_wire("p", 1, 3, 90_399, 0, 0, 520),
                codex_wire("p", 1, 4, 1_300_000, 0, 0, 520),
            ],
            510.,
        )
        .await;
    }

    #[test]
    fn r20_03_live_anchor_matches_canonical_history_tick() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        assert!(st.record_anchor(codex(1000.08, 80., 0, 500.), true, true));
        let history = st.history_snapshot(0., 1001.).build_history_json().unwrap();
        assert_eq!(history["series"][0]["t"], 1000.1);
        assert_eq!(st.build_live_json(1001.)["codex"]["last_anchor_ts"], 1000.1);
        // The raw timestamp fits, but its canonical tick is beyond the boundary.
        assert_eq!(st.build_live_json(998.09)["codex"]["last_anchor_ts"], 0.);
        assert_eq!(st.build_live_json(998.1)["codex"]["last_anchor_ts"], 1000.1);
    }

    #[test]
    fn r21_03_plateau_samples_track_the_latest_official_tick_not_the_sample_time() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        assert!(st.record_anchor(codex(1000., 80., 0, 500.), true, true));
        poll(&mut st, PoolCode::Gemini, 1100., 75., 0);
        let cached = st.series.back().unwrap();
        assert_eq!(cached["codex_anchor_ts"], 1000.);
        assert_eq!(cached["codex_credits_ts"], 1000.);
        crate::regression::codex_debit(&mut st, 1110., 50_000);
        assert!(st.record_anchor(codex(1120.08, 80., 0, 500.), true, true));
        poll(&mut st, PoolCode::Claude, 1130., 65., 0);
        let h = st.history_snapshot(0., 1130.).build_history_json().unwrap();
        for (tick, anchor) in [
            (1000., 1000.),
            (1100., 1000.),
            (1110., 1000.),
            (1130., 1120.1),
        ] {
            let p = h["series"]
                .as_array()
                .unwrap()
                .iter()
                .find(|p| p["t"] == tick)
                .unwrap();
            assert!(p["codex_smooth_pct"].is_number() && p["codex_server_pct"].is_number());
            assert_eq!(p["codex_anchor_ts"], anchor, "{p}");
            assert_eq!(
                p["codex_credits_ts"].is_number(),
                p["codex_credits"].is_number()
            );
        }
        assert_eq!(h["series"][0]["codex_credits_ts"], 1000.);
    }

    #[tokio::test]
    async fn r22_03_history_keeps_the_final_confirmation_and_its_true_observation_time() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        assert!(st.record_anchor(codex(1000., 80., 0, 500.), true, true));
        crate::regression::codex_debit(&mut st, 1040., 200_000);
        assert_eq!(st.pools[0].rem_pct, Some(78.));
        assert!(st.record_anchor(codex(1100., 80., 0, 500.), true, true));
        crate::regression::check_codex_recovery(&dir, st, |s| {
            for end in [1100., 1098.] {
                let h = s.history_snapshot(0., end).build_history_json().unwrap();
                let points = h["series"].as_array().unwrap();
                assert_eq!(points.len(), 3, "{points:?}");
                for (point, (t, smooth, anchor)) in points.iter().zip([
                    (1000., 80., 1000.),
                    (1040., 79.01, 1000.),
                    (end, 79.01, 1100.),
                ]) {
                    assert_eq!(point["t"], t);
                    assert_eq!(point["codex_smooth_pct"], smooth);
                    assert_eq!(point["codex_server_pct"], 80.);
                    assert_eq!(point["codex_anchor_ts"], anchor);
                }
            }
        })
        .await;
    }

    #[test]
    fn r21_05_skew_fold_and_clipping_share_the_display_credit_timeline() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        for (t, cr) in [(1098., 500.), (1101., 470.)] {
            assert!(st.record_anchor(codex(t, 0., 0, cr), true, true));
        }
        let full = history_credit_levels(&st, 0., 1100.);
        let clipped = history_credit_levels(&st, 1. / 3600., 1100.);
        assert_eq!(full, [(1098., 500.), (1100., 470.)]);
        assert_eq!(clipped, [(1099., 485.), (1100., 470.)]);
        assert_eq!((full[0].1 + full[1].1) / 2., clipped[0].1);
        for hours in [0., 1. / 3600.] {
            let h = st
                .history_snapshot(hours, 1100.)
                .build_history_json()
                .unwrap();
            for (i, observed) in [1098., 1101.].into_iter().enumerate() {
                assert_eq!(h["series"][i]["codex_anchor_ts"], observed);
                assert_eq!(h["series"][i]["codex_credits_ts"], observed);
            }
        }
    }

    #[test]
    fn r21_05_credit_outage_limit_uses_the_folded_span() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        for (t, cr) in [(1000., 500.), (5501., 470.)] {
            assert!(st.record_anchor(codex(t, 0., 0, cr), true, true));
        }
        let hours = 2250. / 3600.;
        assert_eq!(
            history_credit_levels(&st, hours, 5500.),
            [(3250., 485.), (5500., 470.)]
        );
        assert_eq!(history_credit_levels(&st, hours, 5500.1), [(5500.1, 470.)]);
    }

    #[test]
    fn r21_06_official_burn_uses_canonical_local_and_wire_ticks_with_skew() {
        let now = 4600.09;
        let (src, dst) = (TestDir::new(), TestDir::new());
        let (mut local, mut wire) = (src.boot(), dst.boot_as("receiver"));
        for (t, rem) in [(1100.08, 80.), (4600.08, 70.), (4602.1, 60.)] {
            assert!(local.record_anchor(codex(t, rem, 0, 500.), true, true));
            let env = local.outbound_queue.pop_front().unwrap();
            assert!(wire.ingest_remote_envelope(&env, now));
        }
        let rate = |st: &NodeState| {
            let steps = st.official_steps(PoolCode::Codex, now);
            assert_eq!(steps.len(), 2);
            assert_eq!(steps[1].floor.unwrap().latest_ds, 46_001);
            NodeState::official_window_burn_rate(&steps, 1., now, None).unwrap()
        };
        assert_eq!(rate(&local), rate(&wire));
        assert_eq!(rate(&local), (10., 10. / ((now - 1100.1) / 3600.)));
    }

    #[test]
    fn r21_07_recent_debit_clamps_to_the_last_whole_decisecond() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        crate::regression::codex_debit(&mut st, 1101.2, 50_000);
        let h = st
            .history_snapshot(0., 1100.19)
            .build_history_json()
            .unwrap();
        let recent = &h["recent_debits"][0];
        let ts = DateTime::parse_from_rfc3339(recent["ts"].as_str().unwrap()).unwrap();
        assert_eq!(recent["t"], 1100.1);
        assert_eq!(ts.timestamp_millis(), 1_100_100);
        assert_eq!(h["bucket_events"][0]["t"], 1100.1);
    }

    #[tokio::test]
    async fn r20_05_r21_07_skewed_debits_and_anchors_match_live_and_reconnect() {
        let now = 1100.;
        for (debit, anchor) in [(true, false), (false, true), (false, false)] {
            let dir = TestDir::new();
            let mut st = dir.boot();
            assert!(st.record_anchor(codex(1000., 0.5, OLD_RESET, 500.), true, true));
            if debit {
                st.record_local_debit(1101., PoolCode::Codex, "gpt-5", 526_316, 10., 720);
            }
            if anchor {
                assert!(st.record_anchor(codex(1101., 0., OLD_RESET, 495.), true, true));
            }
            let check = |s: &NodeState| {
                let live = &s.build_live_json(now)["codex"];
                let rem = if debit || anchor { 0. } else { 0.5 };
                let balance = if anchor { 495. } else { 500. };
                assert_eq!(live["last_anchor_ts"], if anchor { 1101. } else { 1000. });
                assert_eq!(live["rem_pct"], rem);
                assert_eq!(live["credits_mode"], debit || anchor);
                assert_eq!(live["credits"], balance);
                assert!(s.reconnect_anchors(now).iter().all(|a| a.ts_ds <= 11020));
                let replay = s.reconnect_debits(now);
                assert_eq!(replay.len(), usize::from(debit));
                if debit {
                    assert_eq!(replay[0].ts_ds, 11010);
                    assert!(matches!(
                        replay[0].payload,
                        WirePayload::DebitResidual {
                            actual_ubp: 50_000,
                            ..
                        }
                    ));
                }
                let h = s
                    .history_snapshot(100. / 3600., now)
                    .build_history_json()
                    .unwrap();
                for field in ["series", "recent_debits", "bucket_events"] {
                    for point in h[field].as_array().unwrap() {
                        assert!(
                            (1000. ..=now).contains(&point["t"].as_f64().unwrap()),
                            "{h}"
                        );
                    }
                }
                let last = h["series"].as_array().unwrap().last().unwrap();
                assert_eq!(last["t"], if debit || anchor { now } else { 1000. });
                assert_eq!(last["codex_smooth_pct"], rem);
                assert_eq!(last["codex_credits"], balance);
                assert_eq!(last["codex_anchor_ts"], if anchor { 1101. } else { 1000. });
                assert_eq!(last["codex_credits_ts"], if anchor { 1101. } else { 1000. });
                assert_eq!(
                    h["recent_debits"].as_array().unwrap().len(),
                    usize::from(debit)
                );
                assert_eq!(
                    h["bucket_events"].as_array().unwrap().len(),
                    usize::from(debit || anchor)
                );
                if debit {
                    let recent = &h["recent_debits"][0];
                    assert_eq!(recent["t"], now);
                    let ts = DateTime::parse_from_rfc3339(recent["ts"].as_str().unwrap()).unwrap();
                    assert_eq!(ts.timestamp_millis() as f64 / 1000., now);
                    assert_eq!(h["bucket_events"][0]["t"], now);
                    assert!(h["bucket_events"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .all(|e| e["t"].as_f64().unwrap() <= now));
                }
            };
            check(&st);
            st.record_local_debit(1103., PoolCode::Codex, "gpt-5", 526_316, 10., 720);
            check(&st);
            assert!(st.record_anchor(codex(1103., 0., OLD_RESET, 400.), true, true));
            crate::regression::check_codex_recovery(&dir, st, check).await;
        }
    }

    #[test]
    fn r20_05_fold_preserves_pool_fields_and_true_debit_order() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        assert!(st.record_anchor(codex(1000., 1., OLD_RESET, 500.), true, true));
        poll(&mut st, PoolCode::Gemini, 1100., 75., 0);
        st.record_local_debit(1101., PoolCode::Codex, "gpt-5", 526_316, 10., 720);
        poll(&mut st, PoolCode::Claude, 1101.5, 65., 0);
        assert!(st.record_anchor(codex(1102., 0.5, OLD_RESET, 495.), true, true));
        st.series.clear();
        let h = st.history_snapshot(0., 1100.).build_history_json().unwrap();
        let points = h["series"].as_array().unwrap();
        assert_eq!(points.len(), 2, "{h}");
        let edge = &points[1];
        assert_eq!(edge["t"], 1100.);
        assert_eq!(edge["gemini_weekly_pct"], 75.);
        assert_eq!(edge["claude_weekly_pct"], 65.);
        // The earlier debit is already covered by the new floor at 1102.
        assert_eq!(edge["codex_smooth_pct"], 0.5);
        assert_eq!(edge["codex_credits"], 495.);
    }

    fn history_credit_levels(st: &NodeState, hours: f64, now: f64) -> Vec<(f64, f64)> {
        let h = st
            .history_snapshot(hours, now)
            .build_history_json()
            .unwrap();
        h["series"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|p| Some((p["t"].as_f64()?, p["codex_credits"].as_f64()?)))
            .collect()
    }

    #[tokio::test]
    async fn r20_04_small_confirmed_top_up_preserves_interpolation_across_clipping() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        for (t, cr) in [(100., 500.), (2500., 500.), (2530., 510.), (2600., 510.)] {
            assert!(st.record_anchor(codex(t, 0., OLD_RESET, cr), false, true));
        }
        crate::regression::check_codex_recovery(&dir, st, |s| {
            let full = history_credit_levels(s, 0., 2600.);
            let clipped = history_credit_levels(s, 90. / 3600., 2600.);
            assert_eq!(full, [(100., 500.), (2500., 500.), (2600., 510.)]);
            assert_eq!(clipped, [(2510., 501.), (2600., 510.)]);
            for points in [&full[1..], &clipped[..]] {
                let (start, low) = points[0];
                let (end, high) = points[1];
                for (t, expected) in [(2510., 501.), (2540., 504.)] {
                    assert_eq!(low + (high - low) * (t - start) / (end - start), expected);
                }
            }
        })
        .await;
    }

    #[tokio::test]
    async fn r19_02_clipping_ignores_unconfirmed_credit_rebounds() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        for (t, cr) in [(100., 500.), (2500., 500.), (2530., 510.), (2570., 480.)] {
            assert!(st.record_anchor(codex(t, 0., OLD_RESET, cr), false, true));
        }
        crate::regression::check_codex_recovery(&dir, st, |s| {
            let levels = |hours| history_credit_levels(s, hours, 2570.);
            assert_eq!(levels(0.), [(100., 500.), (2500., 500.), (2570., 480.)]);
            let clipped = levels(60. / 3600.);
            assert_eq!(clipped.len(), 2, "{clipped:?}");
            assert_eq!(clipped[0].0, 2510.);
            assert_eq!(clipped[1], (2570., 480.));
            let edge = clipped[0].1;
            let midpoint = (edge + clipped[1].1) / 2.;
            assert!((edge - (500. - 20. * 10. / 70.)).abs() < 1e-9);
            assert!((midpoint - (500. - 20. * 40. / 70.)).abs() < 1e-9);
            // Clipping after the rebound must also ignore it as a prior poll.
            assert!((levels(30. / 3600.)[0].1 - midpoint).abs() < 1e-9);
        })
        .await;
    }

    #[tokio::test]
    async fn r19_03_interpolated_edge_between_quota_floors_has_both_balances() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        assert!(st.record_anchor(codex(1000., 0.005, 10000, 500.), false, true));
        assert!(st.record_anchor(codex(1600., 0., 10000, 480.), false, true));
        crate::regression::check_codex_recovery(&dir, st, |s| {
            let h = s
                .history_snapshot(500. / 3600., 1600.)
                .build_history_json()
                .unwrap();
            let points = h["series"].as_array().unwrap();
            assert_eq!(points.len(), 2);
            assert_eq!(points[0]["t"], 1100.);
            assert_eq!(points[0]["codex_smooth_pct"], 0.005);
            assert!(
                (points[0]["codex_credits"].as_f64().unwrap() - (500. - 20. / 6.)).abs() < 1e-9
            );
            assert_eq!(points[1]["t"], 1600.);
            assert_eq!(points[1]["codex_smooth_pct"], 0.);
            assert_eq!(points[1]["codex_credits"], 480.);
        })
        .await;
    }

    #[tokio::test]
    async fn r18_04_credit_drop_keeps_last_flat_poll_before_unconfirmed_rebound() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        for (t, cr) in [(100., 500.), (2500., 500.), (2530., 510.), (2570., 480.)] {
            assert!(st.record_anchor(codex(t, 0., OLD_RESET, cr), false, true));
        }
        crate::regression::check_codex_recovery(&dir, st, |s| {
            let h = s.history_snapshot(0., 2570.).build_history_json().unwrap();
            let levels: Vec<_> = h["series"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|p| Some((p["t"].as_f64()?, p["codex_credits"].as_f64()?)))
                .collect();
            assert_eq!(levels, [(100., 500.), (2500., 500.), (2570., 480.)]);
        })
        .await;
    }

    #[test]
    fn r18_05_credit_interpolation_preserves_shared_viewport_edge() {
        for pool in [None, Some(PoolCode::Gemini), Some(PoolCode::Claude)] {
            let dir = TestDir::new();
            let mut st = dir.boot();
            assert!(st.record_anchor(codex(1000., 0., OLD_RESET, 500.), false, true));
            if let Some(pool) = pool {
                poll(&mut st, pool, 1100., 90., 0);
            }
            assert!(st.record_anchor(codex(1600., 0., OLD_RESET, 480.), false, true));
            let h = st
                .history_snapshot(500. / 3600., 1600.)
                .build_history_json()
                .unwrap();
            let edge = &h["series"][0];
            assert_eq!(edge["t"], 1100.);
            let from = edge["codex_credits"].as_f64().unwrap();
            assert!((from - (500. - 20. / 6.)).abs() < 1e-9);
            assert!((from + (480. - from) * 200. / 500. - 490.).abs() < 1e-9);
            if let Some(pool) = pool {
                let field = if pool == PoolCode::Gemini {
                    "gemini_weekly_pct"
                } else {
                    "claude_weekly_pct"
                };
                assert_eq!(edge[field], 90.);
            }
        }
    }

    #[test]
    fn r18_05_credit_edge_breaks_at_a_fifty_credit_top_up() {
        // The poll at 1200 is still pending. Interpolate from 1000 to
        // confirmation at 1260 only when the increase is below 50 credits.
        for (balance, expected) in [(549.99, Some(500. + 49.99 * 230. / 260.)), (550., None)] {
            let dir = TestDir::new();
            let mut st = dir.boot();
            for (t, cr) in [(1000., 500.), (1200., balance), (1260., balance)] {
                assert!(st.record_anchor(codex(t, 0., OLD_RESET, cr), false, true));
            }
            let h = st
                .history_snapshot(30. / 3600., 1260.)
                .build_history_json()
                .unwrap();
            assert_eq!(h["series"][0]["t"], 1230.);
            assert_eq!(h["series"][0]["codex_credits"].as_f64(), expected);
        }
    }

    #[tokio::test]
    async fn r17_04_history_keeps_sub_threshold_exhaustion_crossing() {
        use crate::regression::{check_codex_recovery, codex_debit};
        let dir = TestDir::new();
        let mut st = dir.boot();
        assert!(st.record_anchor(codex(1000., 0.5, 0, 500.), false, true));
        for (t, amount) in [(1010., 49_400), (1100., 100), (1500., 100)] {
            codex_debit(&mut st, t, amount);
        }
        assert!(st.record_anchor(codex(1600., 0.5, 0, 480.), false, true));
        check_codex_recovery(&dir, st, |s| {
            // Rebuild after the recent series has aged out of the RAM cache.
            let mut snapshot = s.history_snapshot(0., 1600.);
            snapshot.series.clear();
            let h = snapshot.build_history_json().unwrap();
            let points = h["series"].as_array().unwrap();
            for (t, rem) in [(1010., 0.006), (1100., 0.005), (1500., 0.004)] {
                assert!(
                    points
                        .iter()
                        .any(|p| p["t"] == t && p["codex_smooth_pct"] == rem),
                    "{points:?}"
                );
            }
        })
        .await;
    }

    #[tokio::test]
    async fn r17_05_compaction_keeps_resolved_flat_poll_before_credit_drop() {
        use crate::regression::{check_codex_recovery, codex_wire};
        let dir = TestDir::new();
        let mut st = dir.boot();
        for poll in [
            codex_wire("q", 1, 1, 100, 0, 0, 500),
            codex_wire("q", 1, 2, 2500, 0, 0, 500),
            codex_wire("p", 1, 1, 2530, 0, 0, 500),
            codex_wire("q", 1, 3, 2570, 0, 0, 480),
            codex_wire("p", 2, 1, 100, 0, 0, 500),
            codex_wire("q", 1, 4, 1_300_000, 0, 0, 480),
        ] {
            st.ingest_remote_envelope(&poll, 1_300_000.);
        }
        check_codex_recovery(&dir, st, |s| {
            let h = s.history_snapshot(0., 2570.).build_history_json().unwrap();
            let levels: Vec<_> = h["series"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|p| Some((p["t"].as_f64()?, p["codex_credits"].as_f64()?)))
                .collect();
            assert_eq!(levels, [(100., 500.), (2500., 500.), (2570., 480.)]);
        })
        .await;
    }

    #[test]
    fn r15_01_pending_rollover_rejects_only_abrupt_undated_exhaustion() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        assert!(st.record_anchor(codex(1000., 0., 1100, 500.), true, true));
        for (t, rem, reset, credits) in [
            (1100., 99., 0, 500.),
            (1110., 0., 0, 450.),
            (1120., 99., 0, 500.),
            (1130., 0., 0, 450.),
            (1140., 99., 605900, 500.),
        ] {
            assert_eq!(
                st.record_anchor(codex(t, rem, reset, credits), true, true),
                rem > 0.
            );
            assert_eq!(
                st.pending_balance[0].codex_floor.unwrap().bind_next_reset,
                reset == 0
            );
            assert_eq!(st.pools[0].rem_pct, Some(99.));
            assert_eq!(st.build_live_json(t)["codex"]["credits"], 500.);
            assert!(st.codex_credits.drops.is_empty());
        }

        let gradual = TestDir::new();
        let mut st = gradual.boot();
        for (t, rem, reset) in [(1000., 0., 1100), (1100., 99., 0), (1110., 4., 0)] {
            assert!(st.record_anchor(codex(t, rem, reset, 500.), true, true));
        }
        assert!(st.pending_balance[0].codex_floor.unwrap().bind_next_reset);
        assert!(st.record_anchor(codex(1120., 0., 0, 450.), true, true));
        assert_eq!(st.build_live_json(1120.)["codex"]["credits"], 450.);
    }

    #[test]
    fn r15_02_local_and_wire_corrections_share_the_inclusive_cutoff() {
        use crate::regression::codex_wire;
        let now = 1_300_001.;
        let local_dir = TestDir::new();
        let peer_dir = TestDir::new();
        let mut local = local_dir.boot();
        let mut peer = peer_dir.boot_as("peer");
        assert!(local.record_anchor_at(codex(1_300_000.04, 0., 0, 500.), true, true, now));
        let wire = local.outbound_queue.pop_front().unwrap();
        assert_eq!(wire.ts_ds, 13_000_000);
        assert!(peer.ingest_remote_envelope(&wire, now));
        for st in [&mut local, &mut peer] {
            assert_eq!(
                st.official_steps(PoolCode::Codex, now)[0]
                    .floor
                    .unwrap()
                    .latest_ds,
                13_000_000
            );
            assert!(st.ingest_remote_envelope(&codex_wire("b", 1, 1, 90_400, 0, 0, 450), now));
            assert_eq!(st.build_live_json(now)["codex"]["credits"], 450.);
            assert!(st
                .compacted_anchors(now)
                .iter()
                .any(|a| a.is_codex_vote() && a.ts_sec == 90_400.));
        }
    }

    #[tokio::test]
    async fn r15_03_resolved_credit_gap_stays_connected_across_compaction_cutoff() {
        use crate::regression::{check_codex_recovery, codex_wire};
        let dir = TestDir::new();
        let mut st = dir.boot();
        let now = 1_300_000.;
        for (inc, seq, t) in [
            (1, 1, 90_300),
            (2, 1, 90_000),
            (2, 2, 90_200),
            (2, 3, 94_600),
            (2, 4, 1_300_000),
        ] {
            st.ingest_remote_envelope(&codex_wire("p", inc, seq, t, 0, 0, 500), now);
        }
        check_codex_recovery(&dir, st, |s| {
            let ticks: Vec<_> = resolve_codex_timeline(s.persisted_anchors.iter())
                .into_iter()
                .filter(|(_, a)| a.credits == Some(500.))
                .map(|(f, _)| f.latest_ds)
                .collect();
            assert_eq!(ticks, [900_000, 902_000, 946_000, 13_000_000]);
            assert_eq!(ticks[2] - ticks[1], 44_000);
        })
        .await;
    }

    #[tokio::test]
    async fn r12_01_compaction_preserves_resolved_confirmation_after_withdrawal() {
        use crate::regression::{codex_debit, codex_wire};
        let dir = TestDir::new();
        let mut st = dir.boot();
        let now = 1_300_000.;
        for poll in [
            codex_wire("z", 1, 1, 1000, 1, 0, 500),
            codex_wire("z", 1, 2, 1020, 1, 0, 500),
            codex_wire("b", 1, 1, 1030, 1, 0, 500),
            codex_wire("b", 2, 1, 1000, 1, 0, 500),
            codex_wire("z", 1, 3, 1_300_000, 2, 0, 500),
        ] {
            st.ingest_remote_envelope(&poll, now);
        }
        codex_debit(&mut st, 1010., 150_000);
        let check = |s: &NodeState| {
            let pending = &s.pending_balance[0];
            assert_eq!(pending.codex_floor.unwrap().confirmed_ds, 10_200);
            assert_eq!(pending.effective_pending(), 99_000);
            let live = &s.build_live_json(now)["codex"];
            assert_eq!(live["rem_pct"], 0.01);
            assert_eq!(live["credits_mode"], false);
        };
        check(&st);
        st.store.flush_wal().unwrap();
        drop(st);
        let full = dir.boot();
        check(&full);
        compact(full).await;
        check(&dir.boot());
    }

    #[test]
    fn r12_02_reconnect_keeps_all_4097_polls_for_a_late_credit_drop() {
        use crate::regression::{codex_wire, replay_reconnect};
        let (src, dst) = (TestDir::new(), TestDir::new());
        let (mut sender, mut receiver) = (src.boot(), dst.boot_as("receiver"));
        let now = 4156.;
        for (i, t) in [1, 2, 62].into_iter().chain(63..=4156).enumerate() {
            let cr = if t <= 62 { 500 } else { 470 };
            let poll = codex_wire("p", 1, i as u64 + 1, t, 0, 10000, cr);
            assert!(sender.ingest_remote_envelope(&poll, now));
        }
        let ticks = replay_reconnect(&sender, &mut receiver, now);
        assert_eq!(ticks.len(), 4097);
        assert_eq!(&ticks[..3], &[10, 20, 620]);
        let mut late = codex_wire("p", 1, 4098, 1, 0, 10000, 450);
        late.ts_ds = 15;
        for s in [&mut sender, &mut receiver] {
            assert_eq!(s.persisted_anchors.len(), 4097);
            assert!(s.ingest_remote_envelope(&late, now));
            assert_eq!(
                s.codex_credits.drops.iter().map(|&(_, cr)| cr).sum::<i64>(),
                8000
            );
            let live = &s.build_live_json(now)["codex"];
            assert_eq!(live["credits"], 470.);
            assert_eq!(live["credits_rate_24h"], 6.7);
        }
    }

    #[tokio::test]
    async fn r12_03_causal_watermark_converges_in_all_six_orders() {
        use crate::regression::codex_wire;
        let now = 1_300_000.;
        let polls = [
            codex_wire("p", 1, 1, 1_300_000, 0, 0, 500),
            codex_wire("p", 2, 1, 1_299_999, 0, 0, 500),
            codex_wire("q", 1, 1, 90_399, 0, 0, 450),
        ];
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
            for i in order {
                st.ingest_remote_envelope(&polls[i], now);
            }
            let check = |s: &NodeState| {
                assert_eq!(
                    s.visible_codex_anchors(skew_end_ds(now))
                        .last()
                        .unwrap()
                        .0
                        .latest_ds,
                    12_999_990,
                    "{order:?}"
                );
                assert!(
                    s.compacted_anchors(now)
                        .iter()
                        .any(|a| a.is_codex_vote() && a.ts_sec == 90_399.),
                    "{order:?}"
                );
                assert_eq!(
                    s.build_live_json(now)["codex"]["credits"],
                    450.,
                    "{order:?}"
                );
            };
            check(&st);
            st.store.flush_wal().unwrap();
            drop(st);
            let full = dir.boot();
            check(&full);
            compact(full).await;
            check(&dir.boot());
        }
    }

    #[tokio::test]
    async fn r12_05_history_keeps_exhausted_plateau_endpoints_after_rollover() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        assert!(st.record_anchor(codex(1000., 0.5, 0, 500.), false, true));
        crate::regression::codex_debit(&mut st, 1100., 50_000);
        assert!(st.record_anchor(codex(1700., 0.5, 0, 500.), false, true));
        assert!(st.record_anchor(codex(7000., 99., 0, 500.), false, true));
        let check = |s: &NodeState| {
            let h = s.history_snapshot(0., 7000.).build_history_json().unwrap();
            for t in [1000., 1700., 7000.] {
                let point = h["series"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|p| p["t"] == t)
                    .unwrap();
                assert_eq!(point["codex_credits"], 500., "{point}");
            }
        };
        check(&st);
        compact(st).await;
        check(&dir.boot());
    }

    #[tokio::test]
    async fn r11_03_late_credit_correction_converges_in_all_120_orders() {
        use crate::regression::{codex_wire, poll_orders};
        let now = 1_300_000.;
        let polls = [
            codex_wire("p", 1, 1, 1000, 0, OLD_RESET, 500),
            codex_wire("p", 1, 2, 1020, 0, OLD_RESET, 500),
            codex_wire("p", 1, 3, 1080, 0, OLD_RESET, 500),
            codex_wire("p", 1, 4, 1_300_000, 0, OLD_RESET, 470),
            codex_wire("peer", 1, 5, 1010, 0, OLD_RESET, 450),
        ];
        let check = |s: &NodeState| {
            assert_eq!(s.dedup_table["peer"].anchor_versions[0], Some((1, 5)));
            assert!(s.reconnect_anchors(now).iter().any(|e| e.ts_ds == 10100));
            assert_eq!(s.codex_credits.drops, [(13_000_000, 3000)]);
            let live = &s.build_live_json(now)["codex"];
            assert_eq!(live["credits"], 470.);
            assert_eq!(live["credits_rate_1h"], 30.);
        };
        for order in poll_orders::<5>() {
            let dir = TestDir::new();
            let mut st = dir.boot_at("local", now);
            for i in order {
                assert!(st.ingest_for_mesh(&polls[i], now, true), "{order:?}");
            }
            check(&st);
            compact(st).await;
            let mut cold = dir.boot_at("local", now);
            check(&cold);
            assert!(!cold.ingest_for_mesh(&polls[4], now, true));
        }
        // Original mixed local/remote case, including compaction before the correction.
        for compact_first in [false, true] {
            let dir = TestDir::new();
            let mut st = dir.boot_at("local", now);
            for (t, cr) in [(1000., 500.), (1020., 500.), (1080., 500.), (now, 470.)] {
                assert!(st.record_anchor(codex(t, 0., OLD_RESET, cr), false, true));
            }
            if compact_first {
                compact(st).await;
                st = dir.boot_at("local", now);
            }
            assert!(st.persisted_anchors.iter().any(|a| a.ts_sec == 1020.));
            assert!(st.ingest_for_mesh(&polls[4], now, true));
            check(&st);
            compact(st).await;
            check(&dir.boot_at("local", now));
        }
    }

    #[test]
    fn r10_04_codex_cloud_window_matches_wire_and_wal_at_45_seconds() {
        let dir = TestDir::new();
        let mut sender = dir.boot();
        for (t, rem) in [(1000.04, 80.), (1045.01, 79.)] {
            assert!(sender.record_anchor(codex(t, rem, 10000, 500.), true, true));
        }
        let downstream = TestDir::new();
        let mut peer = downstream.boot_as("receiver");
        assert_eq!(
            crate::regression::replay_reconnect(&sender, &mut peer, 1050.),
            [10000, 10450]
        );
        assert_eq!(peer.calibration[0], Some((1045., 79., 10000)));
        assert_eq!(peer.cloud_bursts[0][0].window_start_ts, 1000.);
        assert_eq!(peer.cloud_bursts[0][0].t, 1045.);
        let check = |s: &NodeState| {
            assert_eq!(s.calibration[0], peer.calibration[0]);
            assert_eq!(s.cloud_bursts[0], peer.cloud_bursts[0]);
            let rate = &s.build_live_json(1050.)["codex"]["rate_cloud"];
            assert_eq!(rate, &peer.build_live_json(1050.)["codex"]["rate_cloud"]);
            assert_eq!(rate, 26.85);
        };
        check(&sender);
        sender.store.flush_wal().unwrap();
        drop(sender);
        check(&dir.boot());
    }

    #[test]
    fn future_burst_overflow_keeps_nearest_windows_in_time_order() {
        let mut bursts = VecDeque::new();
        let burst = |t| CloudBurst {
            window_start_ts: t - 60.,
            t,
            pool: PoolCode::Codex,
            delta_pct: 1.,
            duration_sec: 120.,
        };
        retain_burst(&mut bursts, burst(1060.), 1070.);
        for i in (0..=MAX_FUTURE_CLOUD_BURSTS).rev() {
            retain_burst(&mut bursts, burst(1120. + i as f64 * 60.), 1070.);
        }
        assert!(retain_burst(&mut bursts, burst(1_000_000.), 1070.).is_none());
        assert_eq!(bursts.len(), 1 + MAX_FUTURE_CLOUD_BURSTS);
        for (i, b) in bursts.iter().enumerate() {
            assert_eq!(b.t, 1060. + i as f64 * 60.);
        }
    }

    fn codex(t: f64, rem: f64, reset: i64, credits: f64) -> AnchorRecord {
        AnchorRecord {
            reset_ts_sec: reset,
            reset_time: DateTime::from_timestamp(reset, 0).map(|d| d.to_rfc3339()),
            credits: Some(credits),
            ..reading(PoolCode::Codex, t, rem)
        }
    }

    #[tokio::test]
    async fn reset_jitter_bridge_recovers_dormant_peer_drop_in_either_order() {
        for order in [[0, 1, 2], [1, 2, 0]] {
            let dir = TestDir::new();
            let mut st = dir.boot();
            let samples = [
                codex(1000., 0., 10_000, 500.),
                codex(1010., 0., 10_200, 500.),
                codex(1020., 0., 9800, 450.),
            ];
            for i in order {
                let mut a = samples[i].clone();
                a.origin_node = "peer".into();
                a.source_version = Some((1, i as u64 + 1));
                let applied = st.record_anchor(a, false, true);
                if i == 2 && order[0] == 1 {
                    assert!(!applied);
                    assert!(!st.persisted_anchors.last().unwrap().floor_only);
                    assert_eq!(st.dedup_table["peer"].anchor_versions[0], Some((1, 3)));
                    assert_eq!(st.pools[0].last_anchor_ts, 1010.);
                    assert_eq!(st.calibration[0], Some((1010., 0., 10_200)));
                    assert_eq!(st.build_live_json(1020.)["codex"]["credits"], 500.);
                    compact(st).await;
                    st = dir.boot();
                    assert!(!st.persisted_anchors.last().unwrap().floor_only);
                } else {
                    assert!(applied);
                }
            }
            let check = |s: &NodeState| {
                assert_eq!(s.build_live_json(1020.)["codex"]["credits"], 450.);
                assert_eq!(s.codex_credits.drops, [(10200, 5000)]);
                assert_eq!(s.pools[0].last_anchor_ts, 1020.);
            };
            check(&st);
            compact(st).await;
            check(&dir.boot());
        }
    }

    #[test]
    fn admitted_stale_polls_are_broadcast_without_changing_the_local_gauge() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        assert!(st.record_anchor(codex(1000., 0., 10_000, 500.), true, true));
        for reset in [9699, 9400, 9399] {
            assert!(!st.record_anchor(codex(1010., 0., reset, 450.), true, true));
        }
        assert_eq!(st.persisted_anchors.len(), 4);
        assert!(st.persisted_anchors.iter().all(|a| !a.floor_only));
        assert_eq!(st.outbound_queue.len(), 4);
        assert_eq!(st.pools[0].last_anchor_ts, 1000.);
    }

    #[tokio::test]
    async fn earlier_reset_restores_a_superseded_credit_drop_after_compaction() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        assert!(st.record_anchor(codex(1020., 0., 9800, 450.), false, true));
        assert!(st.record_anchor(codex(1010., 0., 10200, 500.), false, true));
        assert_eq!(st.build_live_json(1020.)["codex"]["credits"], 500.);
        assert_eq!(st.compacted_anchors(1020.), st.persisted_anchors);
        compact(st).await;
        let mut st = dir.boot();
        assert!(st.record_anchor(codex(1000., 0., 10000, 500.), false, true));
        assert_eq!(st.build_live_json(1020.)["codex"]["credits"], 450.);
        assert_eq!(st.pools[0].last_anchor_ts, 1020.);
        assert_eq!(st.codex_credits.drops, [(10200, 5000)]);
    }

    #[tokio::test]
    async fn future_peer_cannot_retire_rollbacks_before_late_rollover_and_restart() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        poll(&mut st, PoolCode::Codex, 1000., 80., 10_000);
        poll(&mut st, PoolCode::Codex, 1060., 79., 10_000);
        assert_eq!(st.cloud_bursts[0][0].t, 1060.);
        // record_anchor and compaction both use the wall clock for admission.
        let future = crate::now_unix().ceil() + 1_500_000.;
        let mut peer = codex(future, 100., future as i64 + 500_000, 500.);
        peer.origin_node = "peer".into();
        peer.source_version = Some((1, 1));
        assert!(st.record_anchor(peer, false, true));
        poll(&mut st, PoolCode::Codex, 1050., 100., 20_000);
        assert_eq!(st.codex_retired_through, None);
        assert_eq!(st.fitter.anchor_validation[0].total_drop_windows, 0);
        assert!(st.cloud_bursts[0].is_empty());
        let live = st.build_live_json(1070.)["codex"].clone();
        assert_eq!(live["last_anchor_ts"], 1050.);
        assert_eq!(live["rate_cloud"], 0.);
        let fitter = st.fitter.clone();
        let bursts = st.cloud_bursts.clone();
        compact(st).await;
        let replay = dir.boot();
        assert_eq!(replay.fitter, fitter);
        assert_eq!(replay.cloud_bursts, bursts);
        assert_eq!(replay.codex_retired_through, None);
        assert_eq!(replay.build_live_json(1070.)["codex"], live);
    }

    #[tokio::test]
    async fn r29_03_skipped_future_fit_becomes_visible_without_another_admission() {
        let dir = TestDir::new();
        let mut st = dir.boot_at("local", 31777.);
        for i in 0..=512 {
            let a = codex(1000. + 60. * i as f64, 100. - 0.1 * i as f64, 100000, 500.);
            assert!(st.record_anchor_at(a, false, true, 31777.));
        }
        let mut future = codex(31780., 47.8, 100000, 500.);
        future.origin_node = "peer".into();
        future.source_version = Some((1, 1));
        assert!(st.record_anchor_at(future, false, true, 31777.));
        let check = |s: &NodeState| {
            let live = s.build_live_json(31780.);
            assert_eq!(live["codex"]["rem_pct"], 47.8);
            assert_eq!(live["codex"]["rate_cloud"], 30.);
            let telemetry = s.build_node_telemetry_json(31780.);
            let fit = &telemetry["fitting"];
            assert_eq!(fit["anchor_validation"]["codex"]["total_drop_windows"], 513);
            assert_eq!(
                fit["cloud_bursts"].as_array().unwrap().last().unwrap()["delta_pct"],
                1.
            );
            let history = s.history_snapshot(1., 31780.).build_history_json().unwrap();
            assert_eq!(
                history["series"].as_array().unwrap().last().unwrap()["codex_smooth_pct"],
                47.8
            );
            live["codex"].clone()
        };
        let before = |s: &NodeState| {
            assert_eq!(s.codex_cycle_fits.len(), MAX_CODEX_ROLLBACKS);
            assert_eq!(s.codex_cycle_fits.front().unwrap().tick, 10000);
            assert_eq!(s.codex_retired_through, None);
            assert_eq!(s.codex_skipped_from, Some(317800));
            assert_eq!(s.fitter.anchor_validation[0].total_drop_windows, 512);
            assert_eq!(s.build_live_json(31777.)["codex"]["rem_pct"], 48.8);
            assert_eq!(s.build_live_json(31777.)["codex"]["rate_cloud"], 0.);
        };
        before(&st);
        refresh_projection(&st, 31780.).await;
        let expected = check(&st);
        before(&st);
        compact(st).await;
        let mut compacted = dir.boot_at("local", 31777.);
        before(&compacted);
        refresh_projection(&compacted, 31780.).await;
        assert_eq!(check(&compacted), expected);
        compacted.prune_rates(31780.);
        assert_eq!(compacted.codex_skipped_from, None);
        assert_eq!(
            compacted.fitter.anchor_validation[0].total_drop_windows,
            513
        );
        assert_eq!(check(&compacted), expected);
        let fitter = compacted.fitter.clone();
        let bursts = compacted.cloud_bursts.clone();
        drop(compacted);
        let restarted = dir.boot_at("local", 31780.);
        assert_eq!(check(&restarted), expected);
        assert_eq!(restarted.fitter, fitter);
        assert_eq!(restarted.cloud_bursts, bursts);
    }

    #[tokio::test]
    async fn r29_03_deferred_windows_replay_in_order_with_frozen_debit_cutoffs() {
        let dir = TestDir::new();
        let mut st = dir.boot_at("local", 31777.);
        for i in 0..=512 {
            let a = codex(1000. + 60. * i as f64, 100. - 0.1 * i as f64, 100000, 500.);
            assert!(st.record_anchor_at(a, false, true, 31777.));
        }
        for (seq, t, rem) in [(1, 31780., 47.8), (2, 31840., 46.8)] {
            let mut a = codex(t, rem, 100000, 500.);
            a.origin_node = "peer".into();
            a.source_version = Some((1, seq));
            assert!(st.record_anchor_at(a, false, true, 31777.));
            // Arrived after the poll. Offset its burst without training it.
            st.record_local_debit(31730., PoolCode::Codex, "gpt-5", 100_000, 5., 700);
        }
        refresh_projection(&st, 31780.).await;
        let first = st.build_live_json(31780.)["codex"].clone();
        refresh_projection(&st, 31840.).await;
        let both = st.build_live_json(31840.)["codex"].clone();
        compact(st).await;
        let mut st = dir.boot_at("local", 31777.);
        // A second deferred tick became visible while the first job ran.
        let job = st.ratio_rebuild(31780.).unwrap();
        let stale = tokio::task::spawn_blocking(move || job.run())
            .await
            .unwrap()
            .unwrap();
        st.publish_ratio(31840., stale);
        assert!(st.needs_projection(31840.));
        refresh_projection(&st, 31780.).await;
        assert_eq!(st.build_live_json(31780.)["codex"], first);
        refresh_projection(&st, 31840.).await;
        assert_eq!(st.build_live_json(31840.)["codex"], both);
        st.prune_rates(31780.);
        assert_eq!(st.codex_skipped_from, Some(318400));
        assert_eq!(st.cloud_bursts[0].back().unwrap().delta_pct, 0.81);
        assert_eq!(st.fitter.anchor_validation[0].total_drop_windows, 513);
        st.prune_rates(31840.);
        assert_eq!(st.fitter.anchor_validation[0].total_drop_windows, 514);
        let expected = st.fitter.clone();
        let bursts = st.cloud_bursts.clone();
        drop(st);
        let cold = dir.boot_at("local", 31840.);
        assert_eq!(cold.fitter, expected);
        assert_eq!(cold.cloud_bursts, bursts);
        assert_eq!(cold.build_live_json(31840.)["codex"], both);
    }

    #[test]
    fn future_trigger_at_capacity_cannot_retire_the_oldest_visible_drop() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        let now = 31780.;
        for i in 0..514 {
            let t = 1000. + 60. * i as f64;
            let reset = 100000 + 301 * (i - 1).max(0);
            let rem = if i == 0 { 80. } else { 79. };
            assert!(st.record_anchor_at(codex(t, rem, reset, 500.), false, true, now));
        }
        assert_eq!(st.fitter.anchor_validation[0].total_drop_windows, 1);
        for future in [false, true] {
            if future {
                assert!(st.record_anchor_at(codex(32780., 78., 300000, 500.), false, true, now));
            }
            assert_eq!(st.codex_cycle_fits.len(), MAX_CODEX_ROLLBACKS);
            assert_eq!(st.codex_cycle_fits.front().unwrap().tick, 10600);
            assert_eq!(st.codex_retired_through, Some(10000));
        }
        assert!(st.record_anchor_at(codex(1050., 100., 400000, 500.), false, true, now));
        assert_eq!(st.fitter.anchor_validation[0].total_drop_windows, 0);
        assert!(st.cloud_bursts[0].is_empty());
    }

    #[test]
    fn future_training_is_invisible_to_live_uncertainty() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        assert!(st.record_anchor(codex(1000., 1., 10000, 500.), false, true));
        st.record_local_debit(1010., PoolCode::Codex, "gpt-5", 100_000, 10., 700);
        let mut before = st.build_live_json(1020.)["codex"].clone();
        assert_eq!(before["rem_pct"], 0.905);
        assert!(before["est_uncertainty_pct"].is_null());
        for (t, rem) in [(1060., 0.8), (1120., 0.6)] {
            assert!(st.record_anchor_at(codex(t, rem, 10000, 500.), false, true, 1020.));
            assert!(st.fitter.anchor_validation[0].relative_error().is_some());
            before["state_rev"] = (before["state_rev"].as_u64().unwrap() + 1).into();
            assert_eq!(st.build_live_json(1020.)["codex"], before);
        }
    }

    #[test]
    fn future_rollback_flood_cannot_retire_a_visible_cloud_window() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        for (t, rem) in [(1000., 80.), (1060., 79.)] {
            poll(&mut st, PoolCode::Codex, t, rem, 10000);
        }
        assert_eq!(st.cloud_bursts[0].len(), 1);
        for i in 0..=MAX_CODEX_ROLLBACKS {
            let env = crate::regression::codex_wire(
                "peer",
                1,
                i as u64 + 1,
                1_500_000 + 60 * i as i64,
                100,
                2_000_000 + 301 * i as i64,
                500,
            );
            assert!(st.ingest_remote_envelope(&env, 1070.));
        }
        assert_eq!(st.codex_cycle_fits.len(), MAX_CODEX_ROLLBACKS);
        assert_eq!(st.codex_cycle_fits[0].tick, 10000);
        assert_eq!(st.codex_cycle_fits[1].tick, 10600);
        assert!(st.record_anchor_at(codex(1050., 100., 20000, 500.), false, true, 1070.));
        assert_eq!(st.build_live_json(1070.)["codex"]["rate_cloud"], 0.);
        assert_eq!(st.fitter.anchor_validation[0].total_drop_windows, 0);
        st.store.flush_wal().unwrap();
        drop(st);
        let cold = dir.boot();
        assert_eq!(cold.build_live_json(1070.)["codex"]["rate_cloud"], 0.);
        assert_eq!(cold.fitter.anchor_validation[0].total_drop_windows, 0);
    }

    #[test]
    fn compacted_credit_plateau_preserves_chart_continuity() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        for t in [1000., 3700., 6400., 9100., 9200., 1_500_000.] {
            let credits = if t >= 9200. { 450. } else { 500. };
            assert!(st.record_anchor(codex(t, 0., OLD_RESET, credits), false, true));
        }
        let kept = st.compacted_anchors(1_500_000.);
        assert_eq!(
            kept.iter().map(|a| a.ts_sec).collect::<Vec<_>>(),
            [1000., 3700., 6400., 9100., 9200., 1_500_000.]
        );
        st.replace_persisted_anchors(kept);
        let history = st.history_snapshot(0., 9200.).build_history_json().unwrap();
        let times: Vec<_> = history["series"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|p| p["codex_credits"].is_number())
            .map(|p| p["t"].as_f64().unwrap())
            .collect();
        assert!(times.contains(&3700.));
        assert!(times.windows(2).all(|w| w[1] - w[0] <= 4500.));
    }

    #[test]
    fn future_anchor_cannot_thin_recent_idle_agy_polls() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        for t in [1000., 1010., 1020., 1030., 1_500_000.] {
            poll(&mut st, PoolCode::Gemini, t, 80., 2_000_000);
        }
        assert_eq!(st.compacted_anchors(1070.), st.persisted_anchors);
        assert!(st.compacted_anchors(1_500_000.).len() < st.persisted_anchors.len());
    }

    #[tokio::test]
    async fn late_flat_poll_preserves_first_same_tick_calibration_cutoff() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        let pool = PoolCode::Codex;
        poll(&mut st, pool, 1000., 80., 0);
        poll(&mut st, pool, 1060., 80., 0);
        st.record_local_debit(1010., pool, "gpt-5", 50_000, 10., 700);
        poll(&mut st, pool, 1060., 79.6, 0);
        assert_eq!(st.fitter.consensus_updates, 0);
        poll(&mut st, pool, 1030., 80., 0);
        let check = |s: &NodeState| {
            assert_eq!(s.fitter.consensus_updates, 0);
            assert_eq!(s.cloud_bursts[0][0].delta_pct, 0.3525);
        };
        check(&st);
        compact(st).await;
        check(&dir.boot());
    }

    #[tokio::test]
    async fn late_cycle_opening_survives_compaction_with_the_original_reset() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        for (t, rem, reset) in [
            (1000., 80., 0),
            (1060., 79., 10_000),
            (1100., 100., 20_000),
            (1050., 100., 20_000),
            (1110., 99., 20_000),
        ] {
            assert!(st.record_anchor(codex(t, rem, reset, 500.), false, true));
        }
        let check = |s: &NodeState| {
            assert_eq!(s.calibration[0], Some((1110., 99., 20_000)));
            assert_eq!(s.cloud_bursts[0].len(), 1);
            let b = &s.cloud_bursts[0][0];
            assert_eq!((b.window_start_ts, b.t, b.delta_pct), (1050., 1110., 1.));
        };
        check(&st);
        let fit = st.fitter.clone();
        // Even outside retention, the original calibration boundary survives.
        poll(&mut st, PoolCode::Gemini, 1_500_000., 80., 0);
        let kept = st.compacted_anchors(1_500_000.);
        assert!(kept.iter().any(|a| a.ts_sec == 1050. && !a.floor_only));
        assert!(kept.iter().any(|a| a.ts_sec == 1060. && !a.floor_only));
        compact(st).await;
        let replay = dir.boot();
        check(&replay);
        assert_eq!(replay.fitter, fit);
    }

    #[tokio::test]
    async fn late_same_tick_winner_replaces_the_entire_calibration_window() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        for (t, rem) in [(1000., 80.), (1060., 79.), (1100., 79.), (1060., 78.)] {
            assert!(st.record_anchor(codex(t, rem, 10_000, 500.), false, true));
        }
        let check = |s: &NodeState| {
            assert_eq!(s.pools[0].rem_pct, Some(78.));
            assert_eq!(s.calibration[0], Some((1060., 78., 10_000)));
            assert_eq!(s.cloud_bursts[0].len(), 1);
            let b = &s.cloud_bursts[0][0];
            assert_eq!((b.window_start_ts, b.t, b.delta_pct), (1000., 1060., 2.));
            assert_eq!(s.fitter.anchor_validation[0].total_drop_windows, 1);
            assert_eq!(s.fitter.anchor_validation[0].total_server_drop_ubp, 200_000);
        };
        check(&st);
        compact(st).await;
        check(&dir.boot());
    }

    #[tokio::test]
    async fn intermediate_rollover_keeps_delayed_debit_out_of_closed_training_window() {
        let mut expected = None;
        for late in [false, true] {
            let dir = TestDir::new();
            let mut st = dir.boot();
            let middle = codex(1050., 100., 20_000, 500.);
            assert!(st.record_anchor(codex(1000., 80., 10_000, 500.), false, true));
            if !late {
                assert!(st.record_anchor(middle.clone(), false, true));
            }
            assert!(st.record_anchor(codex(1100., 100., 30_000, 500.), false, true));
            assert!(st.record_anchor(codex(1160., 99., 30_000, 500.), false, true));
            st.record_local_debit(1110., PoolCode::Codex, "gpt-5", 100_000, 10., 700);
            if late {
                compact(st).await;
                st = dir.boot();
                assert!(st.uncompacted_debits.is_empty());
                assert!(st.record_anchor(middle, false, true));
            }
            let check = |s: &NodeState| {
                assert_eq!(s.fitter.consensus_updates, 0);
                assert_eq!(s.fitter.profiles["gpt-5"].clean_solo_windows, 0);
                assert_eq!(s.cloud_bursts[0].len(), 1);
                let b = &s.cloud_bursts[0][0];
                assert_eq!((b.window_start_ts, b.t, b.delta_pct), (1100., 1160., 0.905));
                (s.fitter.clone(), s.cloud_bursts.clone())
            };
            let result = check(&st);
            assert_eq!(&result, expected.get_or_insert_with(|| result.clone()));
            compact(st).await;
            assert_eq!(check(&dir.boot()), result);
        }
    }

    #[test]
    fn local_late_correction_reaches_peer_without_replacing_newer_reconnect_poll() {
        let dir = TestDir::new();
        let peer_dir = TestDir::new();
        let mut st = dir.boot();
        let mut peer = peer_dir.boot_as("receiver");
        for (t, reset, credits) in [
            (1000., OLD_RESET, 500.),
            (1060., OLD_RESET, 450.),
            (1100., NEW_RESET, 500.),
            (1110., NEW_RESET, 500.),
        ] {
            assert!(st.record_anchor(codex(t, 0., reset, credits), true, true));
            let env = st.outbound_queue.pop_front().unwrap();
            assert!(peer.ingest_remote_envelope(&env, t));
        }
        assert_eq!(peer.build_live_json(1110.)["codex"]["credits"], 450.);
        assert!(st.record_anchor(codex(1050., 0., NEW_RESET, 500.), true, true));
        let env = st.outbound_queue.pop_front().unwrap();
        assert_eq!(env.ts_ds, 10500);
        assert_eq!(
            st.persisted_anchors.last().unwrap().source_version,
            Some((env.incarnation, env.seq))
        );
        assert!(peer.ingest_remote_envelope(&env, 1111.));
        for s in [&st, &peer] {
            assert_eq!(s.ws_anchors[0].as_ref().unwrap().ts_ds, 11100);
            assert_eq!(s.build_live_json(1111.)["codex"]["credits"], 500.);
            assert!(s.codex_credits.drops.is_empty());
        }
    }

    #[tokio::test]
    async fn first_deadline_on_rollover_does_not_mask_the_next_week() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        let mut history = None;
        for (t, rem, reset) in [
            (1000., 0., 0),
            (1100., 100., 605_900),
            (605_840., 99., 605_900),
            (605_960., 90., 1_210_700),
        ] {
            let previous = st.pending_balance[0].codex_floor;
            poll(&mut st, PoolCode::Codex, t, rem, reset);
            history = Some(HistoryCycle::start(
                history,
                history_sample(
                    &HistoryReading::new(
                        st.persisted_anchors.last().unwrap(),
                        st.pending_balance[0].codex_floor,
                    ),
                    previous,
                ),
            ));
            assert!(!history.unwrap().awaiting_reset);
            assert!(!st.pending_balance[0].codex_floor.unwrap().bind_next_reset);
            assert!(!st.codex_calibration_awaiting_reset);
        }
        let check = |s: &NodeState| {
            assert_eq!(s.calibration[0], Some((605_960., 90., 1_210_700)));
            assert!(s.cloud_bursts[0].is_empty());
            assert_eq!(s.fitter.anchor_validation[0].total_server_drop_ubp, 0);
            let h = s
                .history_snapshot(1., 605_960.)
                .build_history_json()
                .unwrap();
            assert!(h["bucket_events"].as_array().unwrap().is_empty());
        };
        check(&st);
        compact(st).await;
        check(&dir.boot());
    }

    #[tokio::test]
    async fn fast_pre_reset_drop_opens_calibration_before_the_deadline_arrives() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        let pool = PoolCode::Codex;
        poll(&mut st, pool, 1000., 100., 1030);
        poll(&mut st, pool, 1010., 97., 1030);
        assert_eq!(st.calibration[0], Some((1000., 100., 1030)));
        poll(&mut st, pool, 1030., 100., 0);
        assert!(st.codex_calibration_awaiting_reset);
        assert_eq!(st.calibration[0], Some((1030., 100., 1030)));
        st.record_local_debit(1040., pool, "gpt-5", 1_000_000, 10., 700);
        poll(&mut st, pool, 1090., 99., 605_830);
        let check = |s: &NodeState| {
            assert!(!s.codex_calibration_awaiting_reset);
            assert_eq!(s.calibration[0], Some((1090., 99., 605_830)));
            assert_eq!(s.fitter.profiles["gpt-5"].clean_solo_windows, 1);
            assert_eq!(
                s.fitter.anchor_validation[0].total_server_drop_ubp,
                UBP_PER_PCT as u64
            );
            assert!(s.cloud_bursts[0].is_empty());
        };
        check(&st);
        // A late opening forces chronological replay of the deferred drop.
        poll(&mut st, pool, 1005., 100., 1030);
        check(&st);
        compact(st).await;
        check(&dir.boot());
    }

    #[tokio::test]
    async fn delayed_deadline_binds_to_open_quota_cycle_without_losing_debits() {
        for reset in [0, 1100] {
            check_delayed_deadline(reset).await;
        }
    }

    async fn check_delayed_deadline(reset: i64) {
        let dir = TestDir::new();
        let mut st = dir.boot();
        let pool = PoolCode::Codex;
        poll(&mut st, pool, 1000., 0., 1100);
        poll(&mut st, pool, 1100., 100., reset);
        let samples = history_samples(
            pool,
            &[
                (10000, 0., 1100),
                (11000, 100., reset),
                (11600, 100., 605_900),
            ],
        );
        let history = HistoryCycle::start(None, samples[0]);
        let mut history = HistoryCycle::start(Some(history), samples[1]);
        assert!(history.awaiting_reset);
        assert!(history.extend(samples[2]));
        assert!(!history.awaiting_reset);
        assert_eq!(history.base, 605_900);
        let floor = st.pending_balance[0].codex_floor.unwrap();
        assert!(floor.bind_next_reset && st.codex_calibration_awaiting_reset);
        assert_eq!(floor.cycle_base, 1100);
        st.record_local_debit(1110., pool, "gpt-5", 100_000, 10., 700);
        poll(&mut st, pool, 1160., 100., 605_900);
        let check = |s: &NodeState| {
            let floor = s.pending_balance[0].codex_floor.unwrap();
            assert!(!floor.bind_next_reset && !s.codex_calibration_awaiting_reset);
            assert_eq!((floor.start_ds, floor.cycle_base), (11000, 605_900));
            assert_eq!(s.pools[0].rem_pct, Some(99.905));
            assert_eq!(s.calibration[0], Some((1100., 100., 605_900)));
            assert_eq!(
                s.calibration_tokens[0]
                    .0
                    .values()
                    .map(|u| u.tokens)
                    .sum::<u128>(),
                100_000
            );
            let h = s.history_snapshot(1., 1160.).build_history_json().unwrap();
            assert_eq!(
                h["series"].as_array().unwrap().last().unwrap()["codex_smooth_pct"],
                99.905
            );
        };
        check(&st);
        compact(st).await;
        let mut st = dir.boot();
        check(&st);
        poll(&mut st, pool, 1220., 99., 605_900);
        assert_eq!(st.fitter.profiles["gpt-5"].clean_solo_windows, 1);
    }

    #[test]
    fn reset_jitter_is_measured_from_the_cycle_opening_in_both_orders() {
        for order in [[0, 1, 2, 3], [0, 1, 3, 2]] {
            let dir = TestDir::new();
            let mut st = dir.boot();
            let samples = [
                codex(1000., 0., 10_000, 500.),
                codex(1010., 0., 10_200, 500.),
                codex(1020., 0., 10_000, 500.),
                codex(1030., 0., 9800, 450.),
            ];
            for i in order {
                assert!(st.record_anchor(samples[i].clone(), false, true));
            }
            assert_eq!(
                st.pending_balance[0].codex_floor.unwrap().cycle_base,
                10_000
            );
            assert_eq!(st.build_live_json(1030.)["codex"]["credits"], 450.);
            assert_eq!(st.codex_credits.drops, [(10300, 5000)]);
        }
    }

    #[test]
    fn restarted_sender_supersedes_lower_quota_at_the_same_tick_in_every_order() {
        let sample = |incarnation, seq, ts_ds, rem: i64| MeshEnvelope {
            origin_name: "peer".into(),
            origin_id: 1,
            incarnation,
            ttl: 4,
            seq,
            ts_ds,
            payload: WirePayload::AnchorResidual {
                pool: PoolCode::Codex,
                reset_ts_sec: 10_000,
                server_rem_ubp: rem * UBP_PER_PCT,
                window_5h_ubp: -1,
                credits_x100: if rem == 0 { 0 } else { 5000 },
            },
        };
        let events = [
            sample(1, 8, 10000, 0),
            sample(2, 1, 10000, 1),
            sample(2, 2, 10100, 1),
            sample(2, 3, 10200, 1),
        ];
        for count in [2, 4] {
            for permutation in 0..if count == 2 { 2 } else { 24 } {
                let mut order = [0, 1, 2, 3];
                let mut n = permutation;
                for i in (1..count).rev() {
                    order.swap(i, n % (i + 1));
                    n /= i + 1;
                }
                let dir = TestDir::new();
                let mut st = dir.boot();
                assert!(st.ingest_remote_envelope(&sample(1, 7, 9000, 2), 900.));
                for &i in &order[..count] {
                    st.ingest_remote_envelope(&events[i], 1020.);
                }
                let check = |s: &NodeState| {
                    let live = &s.build_live_json(1020.)["codex"];
                    assert_eq!(live["rem_pct"], 1., "{order:?}");
                    assert_eq!(live["credits"], 50., "{order:?}");
                    assert!(s.codex_credits.drops.is_empty());
                    let h = s.history_snapshot(1., 1020.).build_history_json().unwrap();
                    assert_eq!(h["series"][0]["codex_server_pct"], 2.);
                    assert_eq!(h["series"][1]["codex_server_pct"], 1.);
                    assert_eq!(h["series"][1]["codex_credits"], 50.);
                };
                check(&st);
                st.store.flush_wal().unwrap();
                drop(st);
                check(&dir.boot());
            }
        }
    }

    #[tokio::test]
    async fn incarnation_filter_precedes_cross_origin_ranking() {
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
            let events = [("peer", 1, 0.), ("peer", 2, 2.), ("other", 1, 1.)];
            for i in order {
                let (name, inc, rem) = events[i];
                let mut a = codex(1000., rem, 10_000, rem * 50.);
                a.origin_node = name.into();
                a.source_version = Some((inc, 1));
                st.record_anchor(a, false, true);
            }
            let check = |s: &NodeState| {
                assert_eq!(s.pools[0].last_anchor_origin, "other", "{order:?}");
                assert_eq!(s.pools[0].rem_pct, Some(1.));
                let h = s.history_snapshot(1., 1000.).build_history_json().unwrap();
                assert_eq!(h["series"][0]["codex_credits"], 50.);
            };
            check(&st);
            compact(st).await;
            check(&dir.boot());
        }
    }

    #[test]
    fn cross_incarnation_credit_ties_converge_in_all_720_arrival_orders() {
        let sample = |incarnation, seq, ts_ds, credits_x100| MeshEnvelope {
            origin_name: "peer".into(),
            origin_id: 1,
            incarnation,
            ttl: 4,
            seq,
            ts_ds,
            payload: WirePayload::AnchorResidual {
                pool: PoolCode::Codex,
                reset_ts_sec: 10_000,
                server_rem_ubp: 0,
                window_5h_ubp: -1,
                credits_x100,
            },
        };
        let events = [
            sample(1, 8, 10000, 4000),
            sample(2, 1, 10000, 5000),
            sample(2, 2, 10100, 5000),
            sample(2, 3, 10200, 5000),
            sample(2, 4, 10300, 5000),
            sample(2, 5, 10400, 5000),
        ];
        for permutation in 0..720 {
            let mut order = [0, 1, 2, 3, 4, 5];
            let mut n = permutation;
            for i in (1..order.len()).rev() {
                order.swap(i, n % (i + 1));
                n /= i + 1;
            }
            let dir = TestDir::new();
            let mut st = dir.boot();
            for i in order {
                st.ingest_remote_envelope(&events[i], 1040.);
            }
            assert_eq!(
                st.build_live_json(1040.)["codex"]["credits"],
                50.,
                "{order:?}"
            );
            assert!(st.codex_credits.drops.is_empty(), "{order:?}");
        }
    }

    #[test]
    fn future_codex_gauge_hides_its_metadata_and_preserves_visible_debits() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        assert!(st.record_anchor(codex(2000., 100., 20_000, 0.), false, true));
        let empty = &st.build_live_json(1010.)["codex"];
        assert_eq!(empty["last_anchor_ts"], 0.);
        for key in [
            "rem_pct",
            "server_rem_int",
            "reset_time",
            "hours_until_reset",
            "window_5h_pct",
            "last_anchor_rem_pct",
            "credits",
        ] {
            assert!(empty[key].is_null(), "{key}");
        }
        assert!(st.record_anchor(codex(1000., 80., 10_000, 500.), false, true));
        st.record_local_debit(1010., PoolCode::Codex, "gpt-5", 100_000, 10., 700);
        let visible = &st.build_live_json(1010.)["codex"];
        assert_eq!(visible["rem_pct"], 79.905);
        assert_eq!(visible["server_rem_int"], 80.);
        assert_eq!(visible["last_anchor_rem_pct"], 80.);
        assert_eq!(visible["credits"], 500.);
        assert_eq!(st.build_live_json(1998.)["codex"]["rem_pct"], 100.);
    }

    #[test]
    fn future_credit_anchor_cannot_mask_the_next_legitimate_poll() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        let prior = codex(1000., 0., 10_000, 500.);
        assert!(st.record_anchor(prior.clone(), false, true));
        let mut future = codex(2000., 100., 20_000, 0.);
        future.window_5h_pct = Some(100.);
        assert!(st.record_anchor(future, false, true));
        let before = &st.build_live_json(1001.)["codex"];
        assert_eq!(before["rem_pct"], 0.);
        assert_eq!(before["server_rem_int"], 0.);
        assert_eq!(before["last_anchor_ts"], 1000.);
        assert_eq!(before["last_anchor_rem_pct"], 0.);
        assert_eq!(before["reset_time"], json!(prior.reset_time));
        assert_eq!(before["hours_until_reset"], (10000. - 1001.) / 3600.);
        assert_eq!(before["window_5h_pct"], 56.12346);
        assert_eq!(before["credits"], 500.);
        assert_eq!(before["credits_mode"], true);
        assert_eq!(before["credits_rate_1h"], 0.);
        assert_eq!(before["credits_eta_hours"], Value::Null);
        assert!(st.record_anchor(codex(1010., 0., 10_000, 480.), false, true));
        let now = &st.build_live_json(1015.)["codex"];
        assert_eq!(now["last_anchor_ts"], 1010.);
        assert_eq!(now["rem_pct"], 0.);
        assert_eq!(now["credits"], 480.);
        assert_eq!(now["credits_mode"], true);
        assert_eq!(now["credits_rate_1h"], 40.);
        let sustained = now["credits_rate_sustained"].as_f64().unwrap();
        assert_eq!(now["credits_eta_hours"], 480. / sustained);
        assert_eq!(
            now["credits_pace_ratio"],
            sustained / (480. / ((10000. - 1015.) / 3600.))
        );
        assert_eq!(st.build_live_json(2000.)["codex"]["credits"], 0.);
    }

    #[test]
    fn codex_pace_window_reacts_to_recent_debits_without_changing_fixed_rates() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        let now = 22600.;
        assert!(st.record_anchor(codex(1000., 80., 58600, 0.), false, true));
        for (age, amount) in [(7200., 1_442_000), (300., 183_000), (45., 25_000)] {
            crate::regression::codex_debit(&mut st, now - age, amount);
        }
        assert_eq!(st.config.pace_window_sec, 300);
        for (window, expected) in [(300, 24.96), (60, 15.), (21600, 2.75)] {
            st.config.pace_window_sec = window;
            let live = st.build_live_json(now);
            assert_eq!(live["pace_window_sec"], window);
            let pool = &live["codex"];
            assert_eq!(pool["rate_1h"], 2.08);
            assert_eq!(pool["rate_6h"], 2.75);
            assert_eq!(pool["rate_24h"], 0.6875);
            let rate = pool["rate_sustained"].as_f64().unwrap();
            assert!((rate - expected).abs() < 1e-9);
            let rem = pool["rem_pct"].as_f64().unwrap();
            assert_eq!(pool["eta_exhaust_hours"], rem / rate);
            assert_eq!(pool["pace_ratio"], rate / (rem / 10.));
        }
    }

    #[test]
    fn pace_window_counts_cloud_bursts_after_start_through_future_skew() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        let now = 1300.;
        let end = now + MAX_FUTURE_SKEW_SEC;
        for t in [now - 300., now - 299.9, end, end + 0.1] {
            st.cloud_bursts[PoolCode::Codex as usize].push_back(CloudBurst {
                window_start_ts: t - 60.,
                t,
                pool: PoolCode::Codex,
                delta_pct: 0.5,
                duration_sec: 60.,
            });
        }
        let live = &st.build_live_json(now)["codex"];
        assert_eq!(live["rate_sustained"], 12.);
        assert_eq!(live["rate_1h"], 0.);
    }

    #[test]
    fn pace_window_exposes_zero_below_the_inclusive_eta_threshold() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        st.config.pace_window_sec = 3600;
        assert!(st.record_anchor(codex(1000., 80., 58600, 0.), false, true));
        crate::regression::codex_debit(&mut st, 1100., 4999);
        let below = &st.build_live_json(1200.)["codex"];
        assert_eq!(below["rate_sustained"], 0.);
        assert_eq!(below["pace_ratio"], 0.);
        assert!(below["eta_exhaust_hours"].is_null());
        crate::regression::codex_debit(&mut st, 1110., 1);
        let at = &st.build_live_json(1200.)["codex"];
        assert_eq!(at["rate_sustained"], 0.05);
        assert_eq!(at["eta_exhaust_hours"], 79.95 / 0.05);
        assert_eq!(at["pace_ratio"], 0.05 / (79.95 / (57400. / 3600.)));
        crate::regression::codex_debit(&mut st, 1120., 1);
        let above = &st.build_live_json(1200.)["codex"];
        let rem = above["rem_pct"].as_f64().unwrap();
        assert_eq!(above["rate_sustained"], 0.05001);
        assert_eq!(above["eta_exhaust_hours"], rem / 0.05001);
        assert_eq!(above["pace_ratio"], 0.05001 / (rem / (57400. / 3600.)));
    }

    #[test]
    fn gemini_incident_remote_prices_and_refunded_holds() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        let pool = PoolCode::Gemini;
        let model = "gemini-4-neon-high";
        for (seq, k) in [(1, 2380), (2, 1733)] {
            assert!(st.merge_curve(
                model,
                pool,
                "peer",
                OriginFitStats {
                    calibration_provisional: true,
                    kappa_weight: 1416 + seq,
                    calibrated_until_ts_ds: 9000 + seq as i64,
                    calibration_version: (1, seq),
                    kappa_ubp_per_ktok: k,
                    ..Default::default()
                }
            ));
            let p = &st.fitter.profiles[model];
            assert_eq!(p.kappa_ubp_per_ktok, k);
            let price = st.fitter.price(p, &st.config.node_id);
            assert!(price.quarantined);
            assert_eq!(price.kappa, 115);
        }
        // Recorded paired readings, relative to the opening poll.
        for (dt, y, x) in [
            (-100., 62.04552, 92.66295),
            (-75., 61.54497, 92.60066),
            (-50., 62.03782, 92.63197),
            (-25., 61.54497, 92.60066),
            (0., 62.01111, 92.52531),
            (25., 62.00479, 92.50003),
            (50., 61.52603, 92.52490),
            (75., 61.97828, 92.39398),
            (100., 61.95971, 92.31970),
            (125., 61.47726, 91.32982),
            (150., 61.82439, 91.21746),
            (175., 61.81884, 91.19524),
            (200., 61.44472, 91.19962),
            (225., 61.44472, 91.19962),
            (250., 61.44472, 91.19962),
            (275., 61.75113, 90.92438),
            (300., 61.73267, 90.85054),
        ] {
            if dt == 25. {
                st.record_local_debit(1010., pool, model, 106_767, 10., 700);
                assert_eq!(st.uncompacted_debits.last().unwrap().actual_ubp, 12278);
            }
            let mut a = reading(pool, 1000. + dt, y);
            a.window_5h_pct = Some(x);
            a.reset_ts_sec = 100_000;
            assert!(st.record_anchor(a, false, true));
        }
        let live = st.build_live_json(1300.);
        let g = &live["gemini"];
        let rate = g["rate_window"].as_f64().unwrap();
        eprintln!(
            "incident burn={} rate={rate} eta={}",
            g["forecast"]["window"]["burn_pct"], g["eta_window_hours"]
        );
        assert!((rate - 3.34128).abs() < 1e-8);
        assert_eq!(g["forecast"]["window"]["source"], "official_confirmed");
        assert_eq!(g["forecast"]["gemini_conversion"]["consistent"], false);
        let telemetry = st.build_node_telemetry_json(1300.);
        let fit = &telemetry["fitting"];
        assert!(
            fit["anchor_validation"]["gemini"]["rebound_rejected_windows"]
                .as_u64()
                .unwrap()
                >= 4
        );
        let p = fit["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["model"] == model)
            .unwrap();
        assert_eq!(p["raw_kappa_bp_per_ktok"], 1.733);
        assert_eq!(p["trusted_kappa_bp_per_ktok"], 0.115);
        assert_eq!(p["provisional_curve_quarantined"], true);
    }

    #[test]
    fn forecast_reprices_peer_tail_without_rewriting_ledger() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        let pool = PoolCode::Gemini;
        let name = "gemini-4-neon-high";
        st.record_anchor(reading(pool, 1000., 80.), false, true);
        let mut debit = crate::regression::synthetic_debit(1010., pool, 238000);
        debit.equiv_out_tokens = 100_000;
        st.record_debit("peer", name, debit).unwrap();
        let v = st.build_live_json(1020.);
        let g = &v["gemini"];
        assert_eq!(g["forecast"]["window"]["pending_pct"], 0.115);
        assert_eq!(g["forecast"]["window"]["source"], "calibrated_tokens");
        assert!((g["rate_window"].as_f64().unwrap() - 1.38).abs() < 1e-10);
        assert_eq!(st.uncompacted_debits.last().unwrap().actual_ubp, 238000);
        st.record_anchor(reading(pool, 1025., 79.9), false, true);
        let v = st.build_live_json(1030.);
        assert_eq!(v["gemini"]["forecast"]["window"]["pending_pct"], 0.);
        assert_eq!(v["gemini"]["forecast"]["window"]["burn_pct"], 0.1);
    }

    #[test]
    fn forecast_rate_floor_survives_floating_point_balance_subtraction() {
        for (rem, rate) in [(79.95001, 0.), (79.95, 0.05)] {
            let dir = TestDir::new();
            let mut st = dir.boot();
            st.config.pace_window_sec = 3600;
            for (t, y) in [(1000., 80.), (4600., rem)] {
                st.record_anchor(reading(PoolCode::Claude, t, y), false, true);
            }
            let v = st.build_live_json(4600.);
            let lane = &v["claude_agy"];
            assert_eq!(lane["rate_window"], rate);
            assert_eq!(lane["eta_window_hours"].is_null(), rate == 0.);
            assert_eq!(lane["rate_trend"], rate);
            assert_eq!(lane["eta_trend_hours"].is_null(), rate == 0.);
        }
    }

    #[test]
    fn forecast_aliases_and_independent_trend() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        for pool in [PoolCode::Gemini, PoolCode::Claude, PoolCode::Codex] {
            for (t, y) in [
                (1000., 90.),
                (19000., 85.),
                (22300., 84.),
                (22420., 83.5),
                (22540., 83.),
                (22600., 82.),
            ] {
                let mut a = reading(pool, t, y);
                a.reset_ts_sec = 50_000;
                a.window_5h_pct = Some(90. - 4. * (90. - y));
                assert!(st.record_anchor(a, false, true));
            }
        }
        let a = st.build_live_json(22600.);
        st.config.pace_window_sec = 60;
        let b = st.build_live_json(22600.);
        assert_eq!(a["forecast_schema_version"], 1);
        assert_ne!(a["gemini"]["rate_window"], b["gemini"]["rate_window"]);
        for key in ["codex", "gemini", "claude_agy"] {
            for field in ["rate_trend", "eta_trend_hours", "pace_trend_ratio"] {
                assert_eq!(a[key][field], b[key][field]);
            }
            for live in [&a[key], &b[key]] {
                assert_eq!(live["rate_sustained"], live["rate_window"]);
                assert_eq!(live["eta_exhaust_hours"], live["eta_window_hours"]);
                assert_eq!(live["pace_ratio"], live["pace_window_ratio"]);
                for (r, e) in [
                    ("rate_window", "eta_window_hours"),
                    ("rate_trend", "eta_trend_hours"),
                ] {
                    let rate = live[r].as_f64().unwrap();
                    assert!(rate.is_finite());
                    if rate >= 0.05 {
                        assert_eq!(live[e], live["rem_pct"].as_f64().unwrap() / rate);
                    }
                }
            }
        }
    }

    #[test]
    fn forecast_credits_keep_original_units_and_thresholds() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        for (t, c) in [(1000., 100.), (1100., 90.), (1200., 88.)] {
            assert!(st.record_anchor(codex(t, 0., 40000, c), false, true));
        }
        let v = st.build_live_json(1250.);
        let c = &v["codex"];
        assert_eq!(c["credits_mode"], true);
        assert_eq!(c["forecast"]["unit"], "credits_per_hour");
        assert_eq!(c["forecast"]["window"]["source"], "credits");
        assert_eq!(c["eta_window_hours"], 0.);
        for (alias, original) in [
            ("credits_rate_window", "credits_rate_sustained"),
            ("credits_eta_window_hours", "credits_eta_hours"),
            ("credits_pace_window_ratio", "credits_pace_ratio"),
        ] {
            assert!(c[alias].is_number());
            assert_eq!(c[alias], c[original]);
        }
        let rate = c["credits_rate_trend"].as_f64().unwrap();
        assert_eq!(c["credits_eta_trend_hours"], 88. / rate);
        assert!(c["credits_pace_trend_ratio"].is_number());
    }

    #[test]
    fn agy_pace_window_tracks_short_term_usage_for_both_pools() {
        for (pool, key) in [
            (PoolCode::Gemini, "gemini"),
            (PoolCode::Claude, "claude_agy"),
        ] {
            let dir = TestDir::new();
            let mut st = dir.boot();
            assert!(st.record_anchor(reading(pool, 1000., 80.), false, true));
            st.fitter.get_or_create("model", pool).kappa_ubp_per_ktok = 1000;
            st.record_local_debit(1120., pool, "model", 75_000, 10., 700);
            st.record_local_debit(1270., pool, "model", 25_000, 10., 700);
            for (window, expected) in [(300, 12.), (60, 15.)] {
                st.config.pace_window_sec = window;
                let live = &st.build_live_json(1300.)[key];
                let rate = live["rate_sustained"].as_f64().unwrap();
                assert!((rate - expected).abs() < 1e-9);
                assert_eq!(live["eta_exhaust_hours"], 79. / rate);
            }
        }
    }

    #[test]
    fn credit_pace_window_uses_time_since_first_visible_drop() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        for (t, balance) in [(1000., 100.), (1200., 91.), (2820., 89.), (2955., 88.)] {
            assert!(st.record_anchor(codex(t, 0., 39000, balance), false, true));
        }
        for (window, expected) in [(60, 80.), (300, 60.), (21600, 24.)] {
            st.config.pace_window_sec = window;
            let live = &st.build_live_json(3000.)["codex"];
            assert_eq!(live["credits_mode"], true);
            assert_eq!(live["credits_rate_sustained"], expected);
            assert_eq!(live["credits_eta_hours"], 88. / expected);
            assert_eq!(live["credits_pace_ratio"], expected / (88. / 10.));
        }
        st.config.pace_window_sec = 60;
        let idle = &st.build_live_json(3200.)["codex"];
        assert!(idle["credits_rate_1h"].as_f64().unwrap() > 0.);
        assert!(idle["credits_rate_sustained"].is_null());
        assert!(idle["credits_eta_hours"].is_null());
        assert!(idle["credits_pace_ratio"].is_null());
    }

    #[test]
    fn small_sustained_credit_rate_matches_eta_and_pace() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        st.config.pace_window_sec = 21600;
        let reset = 4700 + 12 * 3600;
        assert!(st.record_anchor(codex(1000., 0., reset, 1.46), false, true));
        assert!(st.record_anchor(codex(1100., 0., reset, 1.32), false, true));
        let live = &st.build_live_json(4700.)["codex"];
        assert_eq!(live["credits_rate_sustained"], 0.14);
        assert_eq!(live["credits_eta_hours"], 1.32 / 0.14);
        assert_eq!(live["credits_pace_ratio"], 0.14 / (1.32 / 12.));
    }

    #[tokio::test]
    async fn codex_rollbacks_retire_old_weeks_but_preserve_recent_replacements() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        let week = 7 * 86400;
        let mut start = 1000;
        let weeks = MAX_CODEX_ROLLBACKS as u64 / 2 + 2;
        for _ in 0..weeks {
            let reset = start + week;
            for (offset, rem) in [(0, 100.), (60, 99.), (120, 99.)] {
                poll(
                    &mut st,
                    PoolCode::Codex,
                    (start + offset) as f64,
                    rem,
                    reset,
                );
            }
            assert!(st.codex_cycle_fits.len() <= MAX_CODEX_ROLLBACKS);
            start += week;
        }
        let check = |s: &NodeState| {
            assert_eq!(s.codex_cycle_fits.len(), MAX_CODEX_ROLLBACKS);
            assert!(s.codex_retired_through.is_some());
            let stats = &s.fitter.anchor_validation[0];
            assert_eq!(stats.total_drop_windows, weeks);
            assert_eq!(
                stats.total_server_drop_ubp,
                (weeks + 1) * UBP_PER_PCT as u64
            );
        };
        // Replace the prior week's drop after the most recent one settled.
        let t = start - 2 * week + 60;
        poll(&mut st, PoolCode::Codex, t as f64, 98., start - week);
        check(&st);
        let fit = st.fitter.clone();
        compact(st).await;
        let replay = dir.boot();
        check(&replay);
        assert_eq!(replay.fitter, fit);
    }

    #[test]
    fn local_credit_ties_use_the_current_incarnation_before_allocating_a_sequence() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        assert!(st.record_anchor(codex(1000., 0., OLD_RESET, 50.), true, true));
        assert!(st.record_anchor(codex(1000., 0., OLD_RESET, 40.), true, true));
        assert!(!st.record_anchor(codex(1000., 0., OLD_RESET, 50.), true, true));
        assert_eq!(st.build_live_json(1000.)["codex"]["credits"], 40.);
        assert_eq!(st.outbound_queue.len(), 2);
    }

    #[test]
    fn rollover_predating_retired_fits_can_reopen_the_active_calibration() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        for i in 0..=MAX_CODEX_ROLLBACKS + 1 {
            poll(
                &mut st,
                PoolCode::Codex,
                1000. + 60. * i as f64,
                80.,
                100_000 + i as i64 * 301,
            );
        }
        assert_eq!(st.codex_retired_through, Some(10000));
        poll(&mut st, PoolCode::Codex, 950., 100., NEW_RESET);
        assert_eq!(st.calibration[0], Some((950., 100., NEW_RESET)));
        poll(&mut st, PoolCode::Codex, 940., 100., NEW_RESET);
        poll(&mut st, PoolCode::Codex, 1010., 99., NEW_RESET);
        assert_eq!(st.cloud_bursts[0].len(), 1);
        assert_eq!(st.cloud_bursts[0][0].window_start_ts, 940.);
    }

    #[test]
    fn credit_history_accepts_a_window_between_two_ticks() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        assert!(st.record_anchor(codex(1000., 0., OLD_RESET, 500.), false, true));
        let history = st
            .history_snapshot(1e-6, 1000.05)
            .build_history_json()
            .unwrap();
        assert_eq!(history["series"], json!([]));
        assert_eq!(history["bucket_events"], json!([]));
    }

    #[tokio::test]
    async fn late_rollover_retracts_published_fits_even_after_a_new_cycle_poll() {
        for late_t in [1050., 1060.] {
            let dir = TestDir::new();
            let peer_dir = TestDir::new();
            let mut st = dir.boot();
            let mut peer = peer_dir.boot_as("receiver");
            let pool = PoolCode::Codex;
            let model = "gpt-5";
            assert!(st.record_anchor(codex(1000., 80., OLD_RESET, 500.), true, true));
            st.record_local_debit(1010., pool, model, 600_000, 10., 700);
            let before = st.fitter.clone();
            assert!(st.record_anchor(codex(1060., 79., OLD_RESET, 450.), true, true));
            assert_eq!(st.cloud_bursts[0].len(), 1);
            let published = st
                .outbound_queue
                .iter()
                .find(|e| matches!(e.payload, WirePayload::CurveCrdt { .. }))
                .unwrap()
                .clone();
            assert!(peer.ingest_remote_envelope(&published, 1060.));
            assert!(peer.fitter.profiles[model].by_origin["local"].kappa_weight > 0);
            assert!(st.record_anchor(codex(1100., 100., NEW_RESET, 500.), true, true));
            // Commit the new cycle as well as the old drop.
            assert!(st.record_anchor(codex(1110., 100., NEW_RESET, 500.), true, true));
            assert!(st.record_anchor(codex(late_t, 100., NEW_RESET, 500.), true, true));
            assert!(!st.outbound_queue.iter().any(|e| e.seq == published.seq));
            assert!(st.outbound_queue.iter().any(|e| e.ts_ds == 10600
                && matches!(
                    e.payload,
                    WirePayload::AnchorResidual {
                        reset_ts_sec: OLD_RESET,
                        ..
                    }
                )));
            assert_eq!(st.outbound_queue.back().unwrap().ts_ds, deciseconds(late_t));
            let revision = st
                .outbound_queue
                .iter()
                .find(|e| matches!(e.payload, WirePayload::CurveCrdt { .. }))
                .unwrap();
            assert!(revision.seq > published.seq);
            assert!(peer.ingest_remote_envelope(revision, 1110.));
            assert_eq!(
                peer.fitter.profiles[model].by_origin["local"].kappa_weight,
                0
            );
            assert_eq!(peer.fitter.profiles[model].status, "prior");
            let check = |s: &NodeState| {
                assert_eq!(s.fitter, before);
                assert_eq!(s.calibration[0], Some((late_t, 100., NEW_RESET)));
                assert_eq!(s.pools[0].last_anchor_ts, 1110.);
                assert_eq!(s.ws_anchors[0].as_ref().unwrap().ts_ds, 11100);
                assert!(s.cloud_bursts[0].is_empty());
                assert!(s.codex_credits.drops.is_empty());
                assert!(!s
                    .series
                    .iter()
                    .any(|p| p["t"] == 1060. && p["codex_server_pct"] == 79.));
            };
            check(&st);
            st.store.flush_wal().unwrap();
            drop(st);
            let st = dir.boot();
            check(&st);
            assert!(st.outbound_queue.is_empty());
            compact(st).await;
            check(&dir.boot());
        }
    }

    #[tokio::test]
    async fn late_rollover_replays_valid_new_cycle_windows_with_archived_tokens() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        let add = |s: &mut NodeState, t, rem, reset| {
            assert!(s.record_anchor(codex(t, rem, reset, 500.), false, true));
        };
        add(&mut st, 1000., 80., OLD_RESET);
        add(&mut st, 1060., 79., OLD_RESET);
        st.record_local_debit(1070., PoolCode::Codex, "gpt-5", 1_000_000, 10., 700);
        add(&mut st, 1100., 100., NEW_RESET);
        add(&mut st, 1160., 99., NEW_RESET);
        assert_eq!(st.cloud_bursts[0].len(), 2);
        compact(st).await;
        let mut st = dir.boot();
        assert!(st.uncompacted_debits.is_empty());
        add(&mut st, 1050., 100., NEW_RESET);
        let check = |s: &NodeState| {
            assert!(s.cloud_bursts[0].is_empty());
            assert_eq!(s.fitter.anchor_validation[0].total_drop_windows, 1);
            assert_eq!(s.fitter.profiles["gpt-5"].clean_solo_windows, 1);
            assert_eq!(s.calibration[0], Some((1160., 99., NEW_RESET)));
        };
        check(&st);
        let fit = st.fitter.clone();
        compact(st).await;
        let replay = dir.boot();
        check(&replay);
        assert_eq!(replay.fitter, fit);
    }

    #[tokio::test]
    async fn local_late_rollover_updates_mesh_without_backdating_other_pools() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        assert!(st.record_anchor(codex(1000., 10., OLD_RESET, 500.), true, true));
        assert!(st.record_anchor(codex(1060., 9., OLD_RESET, 450.), true, true));
        for pool in [PoolCode::Gemini, PoolCode::Claude] {
            poll(&mut st, pool, 1080., 80., 0);
        }
        assert!(st.record_anchor(codex(1050., 100., NEW_RESET, 500.), true, true));
        let sent = st.outbound_queue.back().unwrap();
        assert_eq!(sent.ts_ds, 10500);
        assert!(matches!(
            sent.payload,
            WirePayload::AnchorResidual {
                reset_ts_sec: NEW_RESET,
                ..
            }
        ));
        let version = (st.incarnation, sent.seq);
        assert_eq!(
            st.persisted_anchors.last().unwrap().source_version,
            Some(version)
        );
        let point = st.series.back().unwrap();
        assert_eq!(point["t"], 1050.);
        for key in ["gemini_weekly_pct", "gemini_5h_pct", "claude_weekly_pct"] {
            assert_eq!(point[key], Value::Null);
        }
        let check_cache = |s: &NodeState| {
            let cached = s.ws_anchors[0].as_ref().unwrap();
            assert_eq!((cached.incarnation, cached.seq), version);
            assert_eq!(cached.ts_ds, 10500);
        };
        check_cache(&st);
        compact(st).await;
        check_cache(&dir.boot());
    }

    #[test]
    fn codex_reset_watermark_survives_jitter_and_missing_deadlines() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        let mut history = None;
        for (t, rem, reset) in [
            (1000., 97., 10_000),
            (1100., 100., 9800),
            (1300., 80., 0),
            (1500., 100., 0),
            (4600., 99., 0),
        ] {
            let a = codex(t, rem, reset, 500.);
            let previous = st.pending_balance[0].codex_floor;
            assert!(st.record_anchor(a.clone(), false, true));
            history = Some(HistoryCycle::start(
                history,
                history_sample(
                    &HistoryReading::new(&a, st.pending_balance[0].codex_floor),
                    previous,
                ),
            ));
            assert_eq!(history.unwrap().base, 10_000);
            assert_eq!(
                st.pending_balance[0].codex_floor.unwrap().cycle_base,
                10_000
            );
        }
        let stale = codex(4601., 0., 9600, 0.);
        assert!(!st.record_anchor(stale.clone(), false, true));
        st.retain_anchor(&stale);
        assert_eq!(
            NodeState::official_window_burn_rate(
                &st.official_steps(PoolCode::Codex, 4600.),
                1.,
                4600.,
                None
            ),
            Some((21., 21.))
        );
        let h = st.history_snapshot(0., 4601.).build_history_json().unwrap();
        assert_eq!(
            h["series"].as_array().unwrap().last().unwrap()["codex_credits"],
            500.
        );
    }

    #[tokio::test]
    async fn pre_rollover_credit_drop_survives_both_arrival_orders() {
        for order in [[0, 1, 2], [0, 2, 1]] {
            let dir = TestDir::new();
            let mut st = dir.boot();
            let readings = [
                codex(1000., 0., OLD_RESET, 500.),
                codex(1050., 0., OLD_RESET, 450.),
                codex(1100., 100., NEW_RESET, 650.),
            ];
            for i in order {
                assert!(st.record_anchor(readings[i].clone(), false, true));
            }
            assert!(st.record_anchor(codex(1120., 100., NEW_RESET, 650.), false, true));
            assert!(!st.record_anchor(codex(1110., 0., OLD_RESET, 0.), false, true));
            let check = |s: &NodeState| {
                assert_eq!(s.build_live_json(1120.)["codex"]["credits"], 450.);
                assert_eq!(s.codex_credits.drops, [(10500, 5000)]);
                let h = s.history_snapshot(1., 1120.).build_history_json().unwrap();
                assert_eq!(h["series"][1]["t"], 1050.);
                assert_eq!(h["series"][1]["codex_credits"], 450.);
            };
            check(&st);
            compact(st).await;
            check(&dir.boot());
        }
    }

    #[tokio::test]
    async fn same_origin_credit_tie_prefers_lower_balance_then_higher_version() {
        for order in [[0, 1], [1, 0]] {
            let dir = TestDir::new();
            let mut st = dir.boot();
            assert!(st.record_anchor(codex(1000., 0., OLD_RESET, 500.), false, true));
            let sample = |seq, credits_x100, window_5h_ubp| MeshEnvelope {
                origin_name: "peer".into(),
                origin_id: 1,
                incarnation: 1,
                ttl: 4,
                seq,
                ts_ds: 11000,
                payload: WirePayload::AnchorResidual {
                    pool: PoolCode::Codex,
                    reset_ts_sec: OLD_RESET,
                    server_rem_ubp: 0,
                    window_5h_ubp,
                    credits_x100,
                },
            };
            let anchors = [sample(2, 49000, 0), sample(1, 47000, 0)];
            for i in order {
                st.ingest_remote_envelope(&anchors[i], 1100.);
            }
            assert_eq!(st.pools[0].credits, Some(470.));
            assert!(st.ingest_remote_envelope(&sample(3, 47000, 100_000), 1100.));
            let check = |s: &NodeState| {
                assert_eq!(s.pools[0].window_5h_pct, Some(1.));
                assert_eq!(s.codex_credits.drops, [(11000, 3000)]);
                assert_eq!(s.build_live_json(1100.)["codex"]["credits"], 470.);
            };
            check(&st);
            compact(st).await;
            check(&dir.boot());
        }
    }

    #[tokio::test]
    async fn reconnect_uses_the_latest_higher_credit_observation_before_a_drop() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        for (t, amount) in [
            (1000., Some(450.)),
            (1010., Some(500.)),
            (1015., None),
            (1020., Some(0.)),
        ] {
            let mut a = codex(t, 0., OLD_RESET, 0.);
            a.credits = amount;
            assert!(st.record_anchor(a, true, true));
        }
        let check = |node: &NodeState| {
            let ticks: Vec<_> = node
                .reconnect_anchors(1020.)
                .iter()
                .map(|e| e.ts_ds)
                .collect();
            assert_eq!(ticks, [10000, 10100, 10150, 10200]);
        };
        check(&st);
        compact(st).await;
        check(&dir.boot());
    }

    #[test]
    fn fixed_point_top_ups_require_a_full_minute_even_for_large_jumps() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        for (t, raw, expected) in [
            (1000., 500., 500.),
            (1010., 290., 290.),
            (1020., 500., 290.),
            (1030., 290., 290.),
            (1080., 500., 290.),
            (1090., 100.034, 100.03),
            (1100., 300.03, 100.03),
            (1159.9, 301., 100.03),
            (1160., 301., 300.03),
            (1170., 300.026, 300.03),
            (1180., 300.019, 300.02),
        ] {
            assert!(st.record_anchor(codex(t, 0., OLD_RESET, raw), true, true));
            assert_eq!(st.build_live_json(t)["codex"]["credits"], expected);
        }
        assert_eq!(
            st.codex_credits.drops,
            [(10100, 21000), (10900, 18997), (11800, 1)]
        );
        let h = st.history_snapshot(1., 1180.).build_history_json().unwrap();
        let points = h["series"].as_array().unwrap();
        for (tick, balance) in [(1030., 290.), (1160., 300.03)] {
            let point = points.iter().find(|p| p["t"] == tick).unwrap();
            assert_eq!(point["codex_credits"], balance);
        }
    }

    #[test]
    fn credit_rates_clamp_probe_skew_and_prune_on_local_time_only() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        for (t, credits) in [(1000., 10.), (1101., 0.), (100_000., 0.)] {
            assert!(st.record_anchor(codex(t, 0., OLD_RESET, credits), false, true));
        }
        st.prune_rates(1100.);
        let live = &st.build_live_json(1100.)["codex"];
        assert_eq!(live["credits_mode"], true);
        assert_eq!(live["credits_rate_1h"], 20.);
        assert_eq!(
            live["credits_rate_live"],
            st.build_live_json(1101.)["codex"]["credits_rate_live"]
        );
        assert_eq!(
            live["credits_rate_live"],
            st.build_live_json(1099.)["codex"]["credits_rate_live"]
        );
        let before_drop = &st.build_live_json(1098.9)["codex"];
        assert_eq!(before_drop["credits"], 10.);
        assert_eq!(before_drop["credits_mode"], true);
        assert_eq!(before_drop["credits_rate_live"], 0.);
        st.prune_rates(1101. + 86400.);
        assert!(st.codex_credits.drops.is_empty());
    }

    #[tokio::test]
    async fn r27_05_compaction_preserves_each_legacy_codex_tombstone() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        for (inc, seq, rem) in [(1, 1, 0.), (2, 1, 99.), (2, 2, 98.)] {
            let anchor = AnchorRecord {
                origin_node: "p".into(),
                source_version: Some((inc, seq)),
                relay_ttl: Some(1),
                floor_only: inc == 2,
                event_ordinal: st.store.alloc_ordinal(),
                window_5h_pct: None,
                ..codex(1000., rem, 10_000, 500.)
            };
            st.store.stage_anchor(&anchor);
        }
        st.store.flush_wal().unwrap();
        drop(st);

        let check = |s: &mut NodeState| {
            assert_eq!(s.pools[0].rem_pct, Some(0.));
            for (seq, rem) in [(1, 99), (2, 98)] {
                let env = crate::regression::codex_wire("p", 2, seq, 1000, rem, 10_000, 500);
                assert!(!s.ingest_remote_envelope(&env, 1000.));
                assert_eq!(s.pools[0].rem_pct, Some(0.));
            }
            assert!(s.outbound_queue.is_empty());
            assert!(!s.dedup_table["p"].codex_starts.contains_key(&2));
            assert_eq!(s.official_steps(PoolCode::Codex, 1000.).len(), 1);
            for batch in [
                s.reconnect_anchors(1000.),
                s.deferred_future_envelopes(9999, 1000.).0,
            ] {
                assert_eq!(batch.len(), 1);
                assert_eq!((batch[0].incarnation, batch[0].seq), (1, 1));
            }
        };
        let mut recovered = dir.boot();
        check(&mut recovered);
        compact(recovered).await;
        check(&mut dir.boot());
    }

    #[tokio::test]
    async fn r22_04_legacy_deferred_wal_records_only_advance_the_dedup_floor() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        assert!(st.record_anchor(codex(1000., 80., 0, 500.), true, true));
        for seq in [1, 2] {
            let mut legacy = AnchorRecord {
                origin_node: "p".into(),
                source_version: Some((2, seq)),
                relay_ttl: Some(3),
                deferred: true,
                floor_only: false,
                ..codex(1000. + seq as f64, 0., 0, 450.)
            };
            assert!(!legacy.is_codex_vote());
            assert!(!st.record_anchor(legacy.clone(), false, true));
            legacy.event_ordinal = st.store.alloc_ordinal();
            st.store.stage_anchor(&legacy);
        }
        st.store.flush_wal().unwrap();
        drop(st);
        let check = |s: &NodeState| {
            assert_eq!(s.dedup_table["p"].anchor_versions[0], Some((2, 2)));
            assert!(s.dedup_table["p"].codex_starts.is_empty());
            assert!(s.persisted_anchors[1..]
                .iter()
                .all(|a| a.floor_only && !a.is_codex_vote()));
            assert_eq!(s.max_codex_vote_ds, Some(10_000));
            assert_eq!(s.pools[0].rem_pct, Some(80.));
            assert_eq!(s.official_steps(PoolCode::Codex, 1010.).len(), 1);
            assert_eq!(s.reconnect_anchors(1010.).len(), 1);
        };
        let recovered = dir.boot();
        assert_eq!(recovered.persisted_anchors.len(), 3);
        check(&recovered);
        compact(recovered).await;
        let cold = dir.boot();
        assert_eq!(cold.persisted_anchors.len(), 3);
        check(&cold);
    }

    #[tokio::test]
    async fn r22_05_max_codex_vote_tracks_dormant_votes_across_rebuild_and_compaction() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        assert_eq!(st.max_codex_vote_ds, None);
        for t in [1000., 1010., 1020.] {
            assert!(st.record_anchor(codex(t, 80., NEW_RESET, 500.), true, true));
            assert_eq!(st.max_codex_vote_ds, Some(deciseconds(t)));
        }
        // A stale-cycle vote is retained even though the gauge stays at 1020.
        assert!(!st.record_anchor(codex(1040.08, 0., OLD_RESET, 0.), true, true));
        assert_eq!(st.pools[0].last_anchor_ts, 1020.);
        assert_eq!(st.max_codex_vote_ds, Some(10_401));
        assert!(st.record_anchor(codex(1015., 79., NEW_RESET, 500.), true, true));
        poll(&mut st, PoolCode::Gemini, 1200., 75., 0);
        crate::regression::codex_debit(&mut st, 1030., 50_000);
        let check = |s: &NodeState| {
            let max_vote = s
                .persisted_anchors
                .iter()
                .filter(|a| a.is_codex_vote())
                .map(|a| deciseconds(a.ts_sec))
                .max();
            assert_eq!(max_vote, Some(10_401));
            assert_eq!(s.max_codex_vote_ds, max_vote);
        };
        check(&st);
        let api = crate::regression::test_api(st);
        let state = api.state.clone();
        let result = crate::api::post_compact_archive(axum::extract::State(api))
            .await
            .0;
        assert_eq!(result["ok"], true, "{result}");
        check(&*state.read().await);
        drop(state);
        let mut cold = dir.boot();
        check(&cold);
        assert!(cold.record_anchor(codex(1050., 78., NEW_RESET, 500.), false, true));
        assert_eq!(cold.max_codex_vote_ds, Some(10_500));
    }

    #[tokio::test]
    async fn legacy_codex_versions_remain_inert_after_compaction() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        let sample = |t, inc, seq, floor_only| AnchorRecord {
            origin_node: "p".into(),
            source_version: Some((inc, seq)),
            floor_only,
            ..codex(
                t,
                if t == 1000. { 99. } else { 0. },
                605800,
                if t == 1000. { 500. } else { 0. },
            )
        };
        assert!(st.record_anchor(sample(1000., 1, 1, false), false, true));
        for mut a in [sample(1010., 2, 1, true), sample(1030., 2, 2, true)] {
            // Both legacy formats must keep their exact version identities.
            a.deferred = a.ts_sec == 1010.;
            a.event_ordinal = st.store.alloc_ordinal();
            st.store.stage_anchor(&a);
        }
        st.store.flush_wal().unwrap();
        drop(st);
        compact(dir.boot()).await;
        let mut s = dir.boot();
        assert_eq!(s.persisted_anchors.len(), 3);
        assert!(s.persisted_anchors[1].deferred);
        assert_eq!(s.dedup_table["p"].anchor_versions[0], Some((2, 2)));
        assert!(!s.dedup_table["p"].codex_starts.contains_key(&2));
        assert!(!s.record_anchor(sample(1010., 2, 1, false), false, true));
        assert!(!s.record_anchor(sample(1030., 2, 2, false), false, true));
        assert_eq!(s.official_steps(PoolCode::Codex, 1040.).len(), 1);
        assert_eq!(s.build_live_json(1040.)["codex"]["credits"], 500.);
        assert!(s.record_anchor(sample(1020., 1, 3, false), false, true));
        assert_eq!(s.pools[0].rem_pct, Some(0.));
    }

    #[tokio::test]
    async fn compaction_keeps_dormant_polls_and_the_max_version_per_sender() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        assert!(st.record_anchor(codex(1000., 100., NEW_RESET, 500.), false, true));
        for origin in ["peer1", "peer2"] {
            for seq in 1..=10 {
                let mut a = codex(1000. + seq as f64, 0., OLD_RESET, 0.);
                a.origin_node = origin.into();
                a.source_version = Some((1, seq));
                assert!(!st.record_anchor(a, false, true));
            }
        }
        let anchors = st.compacted_anchors(1010.);
        assert_eq!(anchors.len(), 21);
        assert!(anchors.iter().all(|a| !a.floor_only));
        compact(st).await;
        let replay = dir.boot();
        assert_eq!(replay.persisted_anchors, anchors);
        assert_eq!(replay.pools[0].last_anchor_ts, 1000.);
        for origin in ["peer1", "peer2"] {
            assert_eq!(replay.dedup_table[origin].anchor_versions[0], Some((1, 10)));
        }
    }

    #[test]
    fn stale_cycle_tolerance_and_floor_are_codex_only() {
        assert!(!is_stale_codex_cycle(1000, 700));
        assert!(is_stale_codex_cycle(1000, 699));
        assert!(!is_stale_codex_cycle(1000, 0));
        assert!(!is_stale_codex_cycle(i64::MAX, i64::MAX - 1));
        let floor = CodexFloor::advance(None, 10000, &codex(1000., 100., NEW_RESET, 42.));
        let stale = codex(1060., 0., OLD_RESET, 0.);
        let held = CodexFloor::advance(Some(floor), 10600, &stale);
        assert_eq!((held.rem_pct, held.cycle_base), (100., NEW_RESET));
        assert_eq!(
            (held.start_ds, held.latest_ds, held.confirmed_ds),
            (10000, 10000, 10000)
        );
        let dir = TestDir::new();
        let mut st = dir.boot();
        poll(&mut st, PoolCode::Codex, 1000., 100., NEW_RESET);
        let cal = st.calibration[0];
        assert!(!st.calibrate_anchor(&stale, 10600, Some(floor), false, 1060.));
        assert_eq!(st.calibration[0], cal);
        assert!(st.cloud_bursts[0].is_empty());
        for pool in [PoolCode::Gemini, PoolCode::Claude] {
            poll(&mut st, pool, 1000., 80., NEW_RESET);
            poll(&mut st, pool, 1060., 80., OLD_RESET);
            assert_eq!(st.pools[pool as usize].reset_ts_sec, OLD_RESET);
        }
    }

    #[tokio::test]
    async fn split_codex_buckets_ignore_stale_polls_in_live_history_and_restart() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        let pool = PoolCode::Codex;
        assert!(st.record_anchor(codex(1000., 0., OLD_RESET, 5331.82), true, true));
        assert!(st.record_anchor(codex(4000., 100., NEW_RESET, 5331.82), true, true));
        let stale = codex(4050., 0., OLD_RESET, 5.);
        for t in [4001., 4050., 4095., 4140.] {
            let before = (st.series.len(), st.calibration[0]);
            let queued = st.outbound_queue.len();
            assert!(!st.record_anchor(
                AnchorRecord {
                    ts_sec: t,
                    ..stale.clone()
                },
                true,
                true
            ));
            assert_eq!(before, (st.series.len(), st.calibration[0]));
            assert_eq!(st.outbound_queue.len(), queued + 1);
            assert_eq!(st.pools[0].rem_pct, Some(100.));
            assert_eq!(st.pools[0].last_anchor_ts, 4000.);
        }
        st.record_local_debit(4150., pool, "gpt-5", 1_052_632, 10., 700);
        assert!(st.record_anchor(codex(4160., 99., NEW_RESET, 5331.82), true, true));
        for t in [
            4205., 4250., 4295., 4340., 4385., 4430., 4475., 4520., 4565.,
        ] {
            assert!(!st.record_anchor(codex(t, 0., OLD_RESET, 0.), true, true));
            assert_eq!(st.build_live_json(t)["codex"]["rem_pct"], 99.);
            assert!(st.record_anchor(codex(t + 1., 99., NEW_RESET, 5331.82), true, true));
        }
        let check = |s: &NodeState| {
            let live = &s.build_live_json(4600.)["codex"];
            assert_eq!(live["rate_cloud"], 0.);
            assert_eq!(live["credits_rate_1h"], 0.);
            assert_eq!(live["credits"], 5331.82);
            assert_eq!(live["rem_pct"], 99.);
            assert!(s.cloud_bursts[0].is_empty());
            assert_eq!(
                NodeState::official_window_burn_rate(
                    &s.official_steps(pool, 4600.),
                    1.,
                    4600.,
                    None
                ),
                Some((1., 1.))
            );
            let h = s.history_snapshot(1., 4600.).build_history_json().unwrap();
            let endpoint = h["series"].as_array().unwrap().last().unwrap();
            assert_eq!(endpoint["t"], 4566.);
            assert_eq!(endpoint["codex_anchor_ts"], 4566.);
            assert!(!h["bucket_events"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["unlinked"] == true));
            for p in h["series"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|p| p["t"].as_f64().unwrap() >= 4000.)
            {
                assert!(p["codex_smooth_pct"].as_f64().unwrap() >= 99.);
                if p["t"] == 4150. || p["t"] == 4566. {
                    assert!(p["codex_credits"].is_null());
                } else {
                    assert_eq!(p["codex_credits"], 5331.82);
                }
            }
            h["series"].clone()
        };
        let expected = check(&st);
        // Legacy histories can already contain both shards as ordinary readings.
        let mut stale = stale;
        stale.event_ordinal = st.store.alloc_ordinal();
        st.retain_anchor(&stale);
        assert_eq!(check(&st), expected);
        assert!(st
            .compacted_anchors(crate::now_unix())
            .iter()
            .any(|a| a.ts_sec == 4050. && !a.floor_only));
        compact(st).await;
        assert_eq!(check(&dir.boot()), expected);
    }

    #[tokio::test]
    async fn late_rollover_restores_lease_dedup_and_calibration_across_wal_and_compaction() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        let mut fresh = codex(1050., 100., NEW_RESET, 5331.82);
        fresh.origin_node = "peer".into();
        fresh.source_version = Some((1, 2));
        fresh.relay_ttl = Some(2);
        fresh.window_5h_pct = Some(99.);
        let mut stale = codex(1060., 0., OLD_RESET, 20.);
        stale.origin_node = "peer".into();
        stale.source_version = Some((1, 3));
        stale.relay_ttl = Some(2);
        assert!(st.record_anchor(codex(1000., 1., OLD_RESET, 5331.82), false, true));
        assert!(st.record_anchor(stale.clone(), false, true));
        assert_eq!(st.cloud_bursts[0].len(), 1);
        let mut repeat = stale.clone();
        repeat.ts_sec = 1070.;
        repeat.source_version = Some((1, 4));
        assert!(st.record_anchor(repeat, false, true));
        assert!(st.record_anchor(fresh.clone(), false, true));
        let mut rejected = stale.clone();
        rejected.ts_sec = 1120.;
        rejected.source_version = Some((1, 5));
        assert!(!st.record_anchor(rejected.clone(), false, true));
        assert!(!st.persisted_anchors.last().unwrap().floor_only);
        let check = |s: &mut NodeState| {
            let g = &s.pools[0];
            assert_eq!(g.reset_ts_sec, NEW_RESET);
            assert_eq!(g.reset_time, fresh.reset_time);
            assert_eq!(g.window_5h_pct, fresh.window_5h_pct);
            assert_eq!(g.credits, fresh.credits);
            assert_eq!(g.last_anchor_ts, 1050.);
            assert_eq!(g.last_anchor_origin, fresh.origin_node);
            assert_eq!(g.last_rank_rem_pct, Some(100.));
            assert_eq!(g.rem_pct, Some(100.));
            assert_eq!(s.ws_anchors[0].as_ref().unwrap().seq, 2);
            assert_eq!(s.calibration[0], Some((1050., 100., NEW_RESET)));
            assert!(s.cloud_bursts[0].is_empty());
            assert_eq!(s.build_live_json(1120.)["codex"]["rate_cloud"], 0.);
            assert_eq!(s.fitter.anchor_validation[0].total_drop_windows, 0);
            assert_eq!(s.dedup_table["peer"].anchor_versions[0], Some((1, 5)));
            assert!(!s.record_anchor(rejected.clone(), false, true));
            let h = s.history_snapshot(1., 1120.).build_history_json().unwrap();
            assert!(h["bucket_events"].as_array().unwrap().is_empty());
            assert_eq!(h["series"].as_array().unwrap().len(), 2);
            assert_eq!(h["series"][1]["codex_credits"], 5331.82);
            assert_eq!(h["series"][1]["codex_smooth_pct"], 100.);
        };
        check(&mut st);
        let fitter = st.fitter.clone();
        st.store.flush_wal().unwrap();
        drop(st);
        let mut st = dir.boot();
        check(&mut st);
        compact(st).await;
        let mut st = dir.boot();
        check(&mut st);
        assert_eq!(st.fitter, fitter);
        assert_eq!(
            st.persisted_anchors
                .iter()
                .filter(|a| a.ts_sec >= 1060.)
                .map(|a| (a.ts_sec, a.floor_only))
                .collect::<Vec<_>>(),
            [(1060., false), (1070., false), (1120., false)]
        );
    }

    #[tokio::test]
    async fn continuous_credit_polls_keep_the_plateau_connected_until_the_drop() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        for t in (1000..=8920).step_by(60) {
            assert!(st.record_anchor(codex(t as f64, 0., OLD_RESET, 500.), false, true));
        }
        assert!(st.record_anchor(codex(8980., 0., OLD_RESET, 490.), false, true));
        let check = |s: &NodeState| {
            let h = s.history_snapshot(0., 8980.).build_history_json().unwrap();
            let points: Vec<_> = h["series"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|p| Some((p["t"].as_f64()?, p["codex_credits"].as_f64()?)))
                .collect();
            assert_eq!(
                points,
                [
                    (1000., 500.),
                    (3700., 500.),
                    (6400., 500.),
                    (8920., 500.),
                    (8980., 490.)
                ]
            );
        };
        check(&st);
        compact(st).await;
        check(&dir.boot());
    }

    #[tokio::test]
    async fn gemini_poll_cannot_bridge_a_codex_credit_outage() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        assert!(st.record_anchor(codex(1000., 0., OLD_RESET, 500.), false, true));
        poll(&mut st, PoolCode::Gemini, 5000., 90., 0);
        assert!(st.record_anchor(codex(9000., 0., OLD_RESET, 480.), false, true));
        let check = |s: &NodeState| {
            for hours in [0., 4000. / 3600.] {
                let h = s
                    .history_snapshot(hours, 9000.)
                    .build_history_json()
                    .unwrap();
                let points = h["series"].as_array().unwrap();
                let agy = points.iter().find(|p| p["t"] == 5000.).unwrap();
                assert_eq!(agy["gemini_weekly_pct"], 90.);
                assert_eq!(agy.get("codex_credits"), Some(&Value::Null));
                assert_eq!(points.last().unwrap()["codex_credits"], 480.);
            }
        };
        check(&st);
        compact(st).await;
        check(&dir.boot());
    }

    #[test]
    fn credit_carry_at_the_viewport_edge_respects_the_full_observation_gap() {
        for (next, expected) in [(5500., Some(500. - 20. * 1000. / 4500.)), (5500.1, None)] {
            let dir = TestDir::new();
            let mut st = dir.boot();
            assert!(st.record_anchor(codex(1000., 0., OLD_RESET, 500.), false, true));
            assert!(st.record_anchor(codex(next, 0., OLD_RESET, 480.), false, true));
            let h = st.history_snapshot(1., 5600.).build_history_json().unwrap();
            assert_eq!(h["series"][0]["t"], 2000.);
            assert_eq!(h["series"][0]["codex_credits"].as_f64(), expected);
        }
    }

    #[tokio::test]
    async fn credit_bounce_top_up_and_burn_rates_survive_restart() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        let add = |s: &mut NodeState, t, c| {
            assert!(s.record_anchor(codex(t, 0., OLD_RESET, c), false, true));
        };
        add(&mut st, 1000., 5331.82);
        let initial = st.build_live_json(1000.);
        assert_eq!(initial["codex"]["credits_mode"], true);
        assert_eq!(initial["codex"]["credits_rate_live"], 0.);
        assert_eq!(initial["codex"]["credits_rate_sustained"], Value::Null);
        assert!(initial["codex"]["credits_eta_hours"].is_null());
        for key in ["gemini", "claude_agy"] {
            assert_eq!(initial[key]["credits_mode"], false);
            for field in [
                "credits",
                "credits_rate_live",
                "credits_rate_sustained",
                "credits_rate_1h",
                "credits_rate_6h",
                "credits_rate_24h",
                "credits_eta_hours",
                "credits_pace_ratio",
            ] {
                assert_eq!(initial[key].get(field), Some(&Value::Null));
            }
        }
        add(&mut st, 1100., 5292.14);
        add(&mut st, 1105., 5320.22);
        assert_eq!(st.build_live_json(1105.)["codex"]["credits"], 5292.14);
        assert_eq!(st.series.back().unwrap()["codex_credits"], 5292.14);
        add(&mut st, 1110., 5277.38);
        let live = &st.build_live_json(1110.)["codex"];
        let expected = (39.68 * (-10.0_f64 / 30.).exp() + 14.76) * 120. / (1. - (-4.0_f64).exp());
        let expected = (expected * 10.).round() / 10.;
        assert_eq!(live["credits_rate_live"], expected);
        assert_eq!(live["credits_rate_sustained"], expected);
        assert_eq!(live["credits_rate_1h"], 108.9);
        assert_eq!(live["credits_rate_6h"], 18.1);
        assert_eq!(live["credits_rate_24h"], 4.5);
        assert_eq!(live["credits_eta_hours"], 5277.38 / expected);
        add(&mut st, 1111., 5777.38);
        add(&mut st, 1112., 5777.38);
        assert_eq!(st.build_live_json(1112.)["codex"]["credits"], 5277.38);
        add(&mut st, 1171., 5777.38);
        let check = |s: &mut NodeState| {
            s.config.pace_window_sec = 21600;
            let live = &s.build_live_json(2900.)["codex"];
            assert_eq!(live["credits"], 5777.38);
            assert_eq!(live["credits_mode"], true);
            assert_eq!(live["credits_rate_live"], 0.);
            assert_eq!(live["credits_rate_1h"], 103.1);
            assert_eq!(live["credits_rate_6h"], 18.1);
            assert_eq!(live["credits_rate_24h"], 4.5);
            let sustained = 54.44 / 0.5;
            assert_eq!(live["credits_rate_sustained"], sustained);
            let hours = (OLD_RESET as f64 - 2900.) / 3600.;
            assert!(
                (live["credits_eta_hours"].as_f64().unwrap() - 5777.38 / sustained).abs() < 1e-9
            );
            assert!(
                (live["credits_pace_ratio"].as_f64().unwrap() - sustained * hours / 5777.38).abs()
                    < 1e-8
            );
            assert_eq!(s.build_live_json(4700.)["codex"]["credits_rate_1h"], 14.8);
            assert_eq!(s.build_live_json(22710.)["codex"]["credits_rate_6h"], 0.);
            assert_eq!(s.build_live_json(87510.)["codex"]["credits_rate_24h"], 0.);
            let h = s.history_snapshot(1., 2900.).build_history_json().unwrap();
            let points: Vec<_> = h["series"]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| {
                    assert_eq!(p["codex_smooth_pct"], 0.);
                    (
                        p["t"].as_f64().unwrap(),
                        p["codex_credits"].as_f64().unwrap(),
                    )
                })
                .collect();
            assert_eq!(
                points,
                [
                    (1000., 5331.82),
                    (1100., 5292.14),
                    (1110., 5277.38),
                    (1171., 5777.38)
                ]
            );
        };
        check(&mut st);
        compact(st).await;
        let mut st = dir.boot();
        check(&mut st);
        assert!(st.record_anchor(codex(2901., 100., NEW_RESET, 5777.38), false, true));
        assert_eq!(st.build_live_json(2901.)["codex"]["credits_mode"], false);
    }

    #[tokio::test]
    async fn credit_floor_carries_candidates_through_history_prefix_and_compaction() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        for (t, c) in [
            (1000., 42.),
            (1010., 102.),
            (1020., 80.),
            (1069.9, 85.),
            (1070., 85.),
            (1080., 85.),
            (1090., 85.),
            (1100., 85.),
            (20010., 79.99),
            (20020., 90.),
            (20030., 79.98),
            (20040., 79.98),
        ] {
            assert!(st.record_anchor(codex(t, 0., NEW_RESET, c), false, true));
            if t == 1069.9 {
                assert_eq!(st.build_live_json(t)["codex"]["credits"], 42.);
            }
            if t == 1070. {
                assert_eq!(st.build_live_json(t)["codex"]["credits"], 80.);
            }
        }
        poll(&mut st, PoolCode::Gemini, 20025., 90., 0);
        poll(&mut st, PoolCode::Gemini, 1_500_000., 90., 0);
        let check = |s: &NodeState| {
            let h = s.history_snapshot(1., 23600.).build_history_json().unwrap();
            let points: Vec<_> = h["series"]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| (p["t"].as_f64().unwrap(), p["codex_credits"].as_f64()))
                .collect();
            assert_eq!(
                points,
                [
                    (20000., None),
                    (20010., Some(79.99)),
                    (20025., None),
                    (20030., Some(79.98)),
                    (20040., Some(79.98))
                ]
            );
            let h = s.history_snapshot(0., 1100.).build_history_json().unwrap();
            assert!(h["series"]
                .as_array()
                .unwrap()
                .iter()
                .any(|p| p["t"] == 1070. && p["codex_credits"] == 80.));
        };
        check(&st);
        compact(st).await;
        let mut st = dir.boot();
        st.series.clear();
        check(&st);
    }

    #[test]
    fn credits_retract_same_tick_losers_and_replay_late_drops() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        for (t, balance) in [(1000., 500.), (1100., 0.), (1050., 490.)] {
            assert!(st.record_anchor(codex(t, 0., OLD_RESET, balance), false, true));
        }
        assert_eq!(st.build_live_json(1100.)["codex"]["credits_mode"], true);
        assert_eq!(st.build_live_json(5000.)["codex"]["credits_mode"], false);
        let mut replacement = codex(1100., 0., OLD_RESET, 495.);
        replacement.origin_node = "peer".into();
        assert!(st.record_anchor(replacement, false, true));
        let mut missing = codex(1110., 0., OLD_RESET, 0.);
        missing.credits = None;
        assert!(st.record_anchor(missing, false, true));
        assert!(st.record_anchor(codex(1111., 0., OLD_RESET, -1.), false, true));
        let live = &st.build_live_json(1170.)["codex"];
        assert_eq!(live["credits"], 490.);
        assert_eq!(live["credits_rate_live"], 22.4);
        assert_eq!(live["credits_rate_1h"], 20.);
        // Just past the live tail, only the surviving 10-credit drop counts.
        for (window, rate) in [(300, 10. / (121. / 3600.)), (21600, 10. / 6.)] {
            st.config.pace_window_sec = window;
            let fallback = &st.build_live_json(1171.)["codex"];
            assert_eq!(fallback["credits_rate_live"], 0.);
            assert_eq!(fallback["credits_rate_sustained"], rate);
            assert_eq!(fallback["credits_eta_hours"], 490. / rate);
        }
    }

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
                    NodeState::official_window_burn_rate(
                        &s.official_steps(pool, 4600.),
                        1.,
                        4600.,
                        None
                    ),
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
                    NodeState::official_window_burn_rate(
                        &s.official_steps(pool, 4600.),
                        1.,
                        4600.,
                        None
                    ),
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
                NodeState::official_window_burn_rate(
                    &st.official_steps(pool, 4600.),
                    1.,
                    4600.,
                    None
                ),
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
            NodeState::official_window_burn_rate(&st.official_steps(pool, 4700.), 1., 4700., None),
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
        assert_eq!(st.calibration[0], Some((1120., 90., 10_400)));
    }

    #[test]
    fn disconnected_history_stops_before_next_archive_open() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        for name in ["outside", "missing"] {
            let tick = if name == "outside" {
                20_000_000
            } else {
                10_000
            };
            st.store.metrics.archive_blocks.push(ArchiveBlockInfo {
                file_name: name.into(),
                day_tag: String::new(),
                records: 1,
                min_ts_ds: tick,
                max_ts_ds: tick,
                compressed_bytes: 1,
                raw_json_est_bytes: 0,
                ratio: 0.,
            });
        }
        let run = |cancel: bool| {
            let checks = std::cell::Cell::new(0);
            st.history_snapshot(1., 1000.)
                .timed_history_ipc_bytes(false, &mut Default::default(), || {
                    checks.set(checks.get() + 1);
                    cancel && checks.get() == 4
                })
                .unwrap_err()
        };
        assert_eq!(run(true), "history client disconnected");
        assert!(run(false).contains("history archive missing"));
    }

    #[test]
    fn history_batches_keep_ram_priority_and_count_discarded_overlap_once() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        st.record_local_debit(100., PoolCode::Codex, "test", 1000, 1., 0);
        let debit = st.debits.back().unwrap();
        let make = |ordinal: u64, ram: bool| {
            let mut d = HistoryDebit::from(debit);
            d.ts = ram.then_some("preferred");
            d.delta_bp = 1.;
            ((1000, ordinal), d)
        };
        let floor = CodexFloor {
            start_ds: 900,
            latest_ds: 1100,
            confirmed_ds: 950,
            rem_pct: 99.,
            cycle_base: 0,
            new_cycle: false,
            bind_next_reset: false,
        };
        let mut discarded = DiscardedCodex::default();
        let limit = HISTORY_EVENT_LIMIT as u64;
        let mut rows = vec![make(limit, true)];
        rows.extend((1..=limit).rev().map(|i| make(i, false)));
        assert!(!compact_history_rows(&mut rows, &[floor], &mut discarded));
        for high in [limit + 1, limit + 2] {
            rows.extend([make(high, false), make(1, false), make(limit, false)]);
            assert!(compact_history_rows(&mut rows, &[floor], &mut discarded));
            assert_eq!(rows.len(), HISTORY_EVENT_LIMIT);
            assert_eq!(rows[0].0, (1000, high - limit + 1));
            assert_eq!(rows.last().unwrap().0, (1000, high));
            assert_eq!(
                rows.iter().find(|r| r.0 == (1000, limit)).unwrap().1.ts,
                Some("preferred")
            );
        }
        assert_eq!(
            discarded.intervals.values().next().unwrap().sum_ubp,
            2 * i128::from(UBP_PER_BP)
        );
    }

    #[test]
    fn scheduled_reset_separates_falling_samples_and_excludes_late_credit() {
        let dir = crate::regression::TestDir::new();
        let mut st = dir.boot();
        for pool in [PoolCode::Gemini, PoolCode::Claude, PoolCode::Codex] {
            st.record_local_debit(190., pool, "test", 1000, 1., 0);
            let mut d = st.debits.back().unwrap().clone();
            d.delta_bp = 100.;
            let rows = Vec::from([((1900, d.event_ordinal), HistoryDebit::from(&d))]);
            // Exercise a visible drop at each pool's official resolution.
            let step = if pool == PoolCode::Codex { 1. } else { 0.5 };
            let mid = 90. - step;
            let end = mid - step;
            for samples in [
                vec![(1000, 90., 180), (1600, mid, 180), (2000, end, 0)],
                vec![(1000, 90., 180), (1600, mid, 0), (1800, end, 0)],
                vec![(1000, 90., 0), (1600, mid, 160)],
            ] {
                let mut events = Vec::new();
                unlinked_events(
                    pool,
                    &history_samples(pool, &samples),
                    None,
                    None,
                    &rows,
                    &HashMap::new(),
                    false,
                    &(0..=2500),
                    &mut events,
                );
                assert_eq!(events.len(), 1, "{pool:?} {samples:?}");
                assert_eq!(events[0].t, 160.);
                assert_eq!(events[0].bp, step * 100.);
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
            &history_samples(
                pool,
                &[(1000, 90., 180), (1600, 89.5, 0), (1700, 89.5, 481)],
            ),
            None,
            None,
            &Vec::from([((1750, debit.event_ordinal), HistoryDebit::from(&debit))]),
            &HashMap::new(),
            false,
            &(0..=2000),
            &mut events,
        );
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].t, 160.);
        assert_eq!(events[0].bp, 50.);
    }

    #[test]
    fn truncated_history_excludes_partial_interval_credit_and_trailing_debits() {
        let dir = crate::regression::TestDir::new();
        let mut st = dir.boot();
        let pool = PoolCode::Claude;
        for t in [150., 220.] {
            st.record_local_debit(t, pool, "opus", 1000, 1., 0);
            st.debits.back_mut().unwrap().delta_bp = 100.;
        }
        let rows = st
            .debits
            .iter()
            .map(|d| ((deciseconds(d.t), d.event_ordinal), HistoryDebit::from(d)))
            .collect::<Vec<_>>();
        let mut events = Vec::new();
        unlinked_events(
            pool,
            &history_samples(pool, &[(1000, 90., 0), (1600, 89.5, 0), (2100, 89., 0)]),
            None,
            None,
            &rows,
            &HashMap::new(),
            true,
            &(0..=2500),
            &mut events,
        );
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].t, 210.);
        assert_eq!(events[0].bp, 50.);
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
    fn r10_01_invalid_runtime_budget_backs_off_without_panicking() {
        let dir = TestDir::new();
        let mut st = boot(&dir, 1000., 10.);
        let fallback = Some(std::time::Duration::from_secs(30));
        for bad in [
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            1e308,
            f64::MAX,
            -1.,
        ] {
            st.link_stats.get_mut("a").unwrap().monthly_cap_mb = bad;
            assert_eq!(st.available_tx("a", 1000.), 0.);
            assert_eq!(st.tx_retry_delay("a", 1000., 52), fallback);
        }
        st.link_stats.get_mut("a").unwrap().monthly_cap_mb = 10.;
        st.link_stats.get_mut("a").unwrap().monthly_actual_mb = f64::NAN;
        assert_eq!(st.tx_retry_delay("a", 1000., 52), fallback);
        assert_eq!(st.tx_retry_delay("b", 1000., 52), fallback);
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
