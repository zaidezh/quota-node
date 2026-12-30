//! Deterministic Fixed-Point CRDT Fitting & Zero-Maintenance Model Calibration Engine
//!
//! Two mutually reinforcing online fitting engines:
//! 1. Intra-step Prefill+Decode curve learner (micro-bp integer fixed-point, CRDT additive sufficient stats)
//!    -> drives 0ms startup-latency live rate prediction AND predictive residual wire compression!
//! 2. Multi-machine Causal-Complete Window Kappa calibrator (non-negative Kaczmarz/RLS + Huber dirty-window gate)
//!    -> separates true unlinked cloud burn from linked peer burn AND auto-calibrates brand-new unknown models!

use crate::codec::ColumnarDebitRecord;
use crate::codec::PoolCode;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, VecDeque};

/// 1 bp = 0.01% = 1000 ubp (micro-basis-points), so 100.00% = 10_000_000 ubp.
pub const UBP_PER_BP: i64 = 1000;
pub const UBP_PER_PCT: i64 = 100_000;
pub const MIN_KAPPA_UBP_PER_KTOK: i64 = 15;
pub const MAX_KAPPA_UBP_PER_KTOK: i64 = 20_000;
pub const MAX_KAPPA_WEIGHT: u64 = (1u64 << 62) - 1;
// Legacy wire and WAL weights may contain a correction flag.
const CURVE_CORRECTION: u64 = 1 << 63;
const MIN_REANCHOR_KTOK: f64 = 0.25;
const MAX_SOLO_GAP_DS: i64 = 6 * 3600 * 10;

/// Per-origin grow-only sufficient stats (lexicographic maximum = true associative/commutative/idempotent CRDT!)
#[derive(Clone, Debug, Serialize, Deserialize, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct OriginFitStats {
    // A cumulative curve covers all prior sender envelopes, including prior boots.
    #[serde(default)]
    pub debit_seq_frontier: (u32, u64),
    pub step_count: u64,
    pub sum_prefill_ubp: i64,
    pub sum_decode_ubp_per_s: i64,
    pub sum_dt_ds: u64,
    #[serde(default)]
    pub kappa_weight: u64,
    #[serde(default)]
    pub calibrated_until_ts_ds: i64,
    #[serde(default)]
    pub calibration_provisional: bool,
    #[serde(default)]
    pub calibration_version: (u32, u64),
    #[serde(default)]
    pub kappa_ubp_per_ktok: i64,
}

pub(crate) fn normalize_curve_kappa(weight: &mut u64, kappa: &mut i64) {
    *weight = (*weight & !CURVE_CORRECTION).min(MAX_KAPPA_WEIGHT);
    if *weight == 0 {
        *kappa = 0;
    }
}

impl OriginFitStats {
    pub fn normalize_kappa_weight(&mut self) {
        normalize_curve_kappa(&mut self.kappa_weight, &mut self.kappa_ubp_per_ktok);
    }

    pub fn valid_kappa(&self) -> bool {
        (self.kappa_weight == 0 && self.kappa_ubp_per_ktok == 0)
            || (MIN_KAPPA_UBP_PER_KTOK..=MAX_KAPPA_UBP_PER_KTOK).contains(&self.kappa_ubp_per_ktok)
    }

    // Authority is more important than weight at the same frontier.
    fn calibration(&self) -> (i64, bool, u64, i64) {
        (
            self.calibrated_until_ts_ds,
            !self.calibration_provisional,
            self.kappa_weight,
            self.kappa_ubp_per_ktok,
        )
    }

    fn join(&mut self, other: Self) -> bool {
        // Only compare versions within one origin. A later emission may
        // retract a calibration or restore an earlier window.
        let revision = |s: &Self| (s.calibration_version, s.calibration());
        let current = revision(self);
        let best = current.max(revision(&other));
        let snapshot = |s: &Self| {
            (
                s.debit_seq_frontier,
                s.step_count,
                s.sum_prefill_ubp,
                s.sum_decode_ubp_per_s,
                s.sum_dt_ds,
            )
        };
        if snapshot(&other) > snapshot(self) {
            *self = other;
        } else if current == best {
            return false;
        }
        let (version, (until, authoritative, weight, kappa)) = best;
        self.calibrated_until_ts_ds = until;
        self.calibration_provisional = !authoritative;
        self.kappa_weight = weight;
        self.kappa_ubp_per_ktok = kappa;
        self.calibration_version = version;
        true
    }

    fn accumulate(&mut self, other: &Self) {
        self.step_count = self.step_count.saturating_add(other.step_count);
        self.sum_prefill_ubp = self.sum_prefill_ubp.saturating_add(other.sum_prefill_ubp);
        self.sum_decode_ubp_per_s = self
            .sum_decode_ubp_per_s
            .saturating_add(other.sum_decode_ubp_per_s);
        self.sum_dt_ds = self.sum_dt_ds.saturating_add(other.sum_dt_ds);
    }

    fn add_step(&mut self, actual: i64, elapsed: u32, share: i64) {
        let dt = u64::from(elapsed).clamp(15, 900);
        let pre = (i128::from(actual) * i128::from(share.clamp(150, 920)) / 1000) as i64;
        let dec = (i128::from(actual.saturating_sub(pre).max(0)) * 10 / i128::from(dt)) as i64;
        self.step_count = self.step_count.saturating_add(1);
        self.sum_prefill_ubp = self.sum_prefill_ubp.saturating_add(pre);
        self.sum_decode_ubp_per_s = self.sum_decode_ubp_per_s.saturating_add(dec);
        self.sum_dt_ds = self.sum_dt_ds.saturating_add(dt);
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
struct OriginHistory {
    snapshot: OriginFitStats,
    suffix: BTreeMap<u32, IncarnationSteps>,
}

// Only the 128-sequence receive window can still be split by a delayed
// snapshot. Fold older samples into one fixed-size subtotal per sender boot.
#[derive(Clone, Debug, Default, PartialEq)]
struct IncarnationSteps {
    older: OriginFitStats,
    recent: BTreeMap<u64, (i64, u32, i64)>,
}

impl IncarnationSteps {
    fn push(&mut self, seq: u64, sample: (i64, u32, i64)) -> bool {
        if self.recent.contains_key(&seq) {
            return false;
        }
        self.recent.insert(seq, sample);
        let high = *self.recent.last_key_value().unwrap().0;
        while self
            .recent
            .first_key_value()
            .is_some_and(|(&s, _)| high - s >= 128)
        {
            if let Some((_, (actual, elapsed, share))) = self.recent.pop_first() {
                self.older.add_step(actual, elapsed, share);
            }
        }
        true
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct AnchorValidationStats {
    pub total_drop_windows: u64,
    pub rejected_windows: u64,
    pub total_server_drop_ubp: u64,
    pub explained_server_drop_ubp: u64,
    pub windows: u64,
    pub abs_err_sum_ubp: u64,
    pub signed_err_sum_ubp: i128,
    pub server_drop_sum_ubp: u64,
    pub recent_rel_err_permille: VecDeque<u32>,
}

fn push_error(recent: &mut VecDeque<u32>, error: u32, cap: usize) {
    recent.push_back(error);
    if recent.len() > cap {
        recent.pop_front();
    }
}

impl AnchorValidationStats {
    fn record(&mut self, error: i64, drop: u64, permille: u32) {
        self.windows = self.windows.saturating_add(1);
        self.abs_err_sum_ubp = self.abs_err_sum_ubp.saturating_add(error.unsigned_abs());
        self.signed_err_sum_ubp = self.signed_err_sum_ubp.saturating_add(i128::from(error));
        self.server_drop_sum_ubp = self.server_drop_sum_ubp.saturating_add(drop);
        push_error(&mut self.recent_rel_err_permille, permille, 12);
    }

    pub fn relative_error(&self) -> Option<f64> {
        if self.windows == 0 {
            return None;
        }
        let recent = &self.recent_rel_err_permille;
        if recent.is_empty() {
            return Some(self.abs_err_sum_ubp as f64 / self.server_drop_sum_ubp.max(1) as f64);
        }
        Some(recent.iter().map(|&v| f64::from(v)).sum::<f64>() / recent.len() as f64 / 1000.0)
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
struct SoloEvidence {
    recent_rejected_solo_kappa: VecDeque<i64>,
    last_solo_direction: i8,
    last_tick: i64,
}

/// CRDT-mergeable per-model profile (fixed-point integer arithmetic for bit-exact cross-OS determinism!)
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ModelFitProfile {
    pub model: String,
    pub short_name: String,
    pub pool: PoolCode,
    /// Prior weight & prior values kept strictly separate from observed_samples (P2-12)
    pub prior_weight: u64,
    pub prior_prefill_ubp: i64,
    pub prior_decode_ubp_per_s: i64,
    pub prior_dt_ds: u64,
    /// Origin-indexed G-Counter sufficient statistics (guarantees associativity, commutativity, idempotence!)
    #[serde(skip)]
    histories: HashMap<String, OriginHistory>,
    pub by_origin: HashMap<String, OriginFitStats>,
    /// Observed step count across all origins (excludes prior_weight)
    pub step_count: u64,
    pub sum_prefill_ubp: i64,
    pub sum_decode_ubp_per_s: i64,
    pub sum_dt_ds: u64,
    /// Active fixed-point curve parameters
    pub prefill_ubp: i64,
    pub decode_ubp_per_s: i64,
    pub mean_dt_ds: u64,
    /// Single-price kappa: milli-bp per 1,000 equiv_out_tokens
    pub kappa_ubp_per_ktok: i64,
    pub kappa_weight: u64,
    #[serde(default)]
    pub calibrated_until_ts_ds: i64,
    #[serde(default)]
    pub calibration_provisional: bool,
    // Official-window evidence is local. QWIRE carries only the fitted curve.
    #[serde(default)]
    pub clean_solo_windows: u64,
    #[serde(default)]
    pub mixed_windows: u64,
    #[serde(default)]
    pub oos_windows: u64,
    #[serde(default)]
    pub oos_abs_err_sum_ubp: u64,
    #[serde(default)]
    pub oos_server_sum_ubp: u64,
    #[serde(default)]
    pub oos_recent_rel_err_permille: VecDeque<u32>,
    #[serde(skip)]
    solo: SoloEvidence,
    pub status: String,
    pub abs_residual_sum_ubp: u64,
    pub residual_samples: u64,
}

impl ModelFitProfile {
    fn prior(model: &str, pool: PoolCode) -> (f64, f64, f64, f64) {
        let low = model.to_lowercase();
        let (prefill_bp, decode_bps, mean_dt, kappa_bp_per_ktok) =
            if pool == PoolCode::Claude || low.contains("claude") {
                if low.contains("opus") {
                    (8.0, 0.45, 60.0, 3.50)
                } else if low.contains("haiku") {
                    (0.40, 0.02, 10.0, 0.25)
                } else {
                    (2.0, 0.10, 25.0, 0.85)
                }
            } else if low.contains("flash")
                || low
                    .split(|c: char| !c.is_ascii_alphanumeric())
                    .any(|part| part == "mini")
                || low.contains("haiku")
            {
                (0.150, 0.0053, 10.0, 0.045)
            } else if low.contains("opus") || low.contains("ultra") {
                (1.100, 0.0180, 20.0, 0.175)
            } else if low.contains("sonnet") {
                (0.750, 0.0140, 16.0, 0.145)
            } else if low.contains("pro") || low.contains("high") || low.contains("o3") {
                (0.550, 0.0110, 16.5, 0.115)
            } else {
                // Unknown brand-new model: clean global median prior, zero manual maintenance!
                (0.450, 0.0090, 15.0, 0.095)
            };

        (prefill_bp, decode_bps, mean_dt, kappa_bp_per_ktok)
    }
    pub(crate) fn prior_price(model: &str, pool: PoolCode) -> i64 {
        (Self::prior(model, pool).3 * UBP_PER_BP as f64).round() as i64
    }
    pub fn from_prior(model: &str, pool: PoolCode) -> Self {
        let (prefill_bp, decode_bps, mean_dt, kappa_bp_per_ktok) = Self::prior(model, pool);
        let pre_u = (prefill_bp * UBP_PER_BP as f64).round() as i64;
        let dec_u = (decode_bps * UBP_PER_BP as f64).round() as i64;
        let dt_ds = (mean_dt * 10.0_f64).round() as u64;
        let kap_u = (kappa_bp_per_ktok * UBP_PER_BP as f64).round() as i64;

        Self {
            model: model.to_string(),
            short_name: auto_short_model_name(model),
            pool,
            prior_weight: 2,
            prior_prefill_ubp: pre_u,
            prior_decode_ubp_per_s: dec_u,
            prior_dt_ds: dt_ds,
            histories: HashMap::new(),
            by_origin: HashMap::new(),
            step_count: 0,
            sum_prefill_ubp: 0,
            sum_decode_ubp_per_s: 0,
            sum_dt_ds: 0,
            prefill_ubp: pre_u,
            decode_ubp_per_s: dec_u,
            mean_dt_ds: dt_ds,
            kappa_ubp_per_ktok: kap_u,
            calibrated_until_ts_ds: 0,
            calibration_provisional: false,
            kappa_weight: 1,
            clean_solo_windows: 0,
            mixed_windows: 0,
            oos_windows: 0,
            oos_abs_err_sum_ubp: 0,
            oos_server_sum_ubp: 0,
            oos_recent_rel_err_permille: VecDeque::new(),
            solo: SoloEvidence::default(),
            status: "prior".to_owned(),
            abs_residual_sum_ubp: 0,
            residual_samples: 0,
        }
    }

    fn recompute_status(&mut self) {
        let recent = &self.oos_recent_rel_err_permille;
        let enough = self.clean_solo_windows >= 3 && recent.len() >= 3;
        let sum: u64 = recent.iter().rev().take(3).map(|&v| u64::from(v)).sum();
        let status =
            if self.kappa_weight <= 1 && self.clean_solo_windows == 0 && self.mixed_windows == 0 {
                "prior"
            } else if enough && sum > 3 * 350 {
                "drifted"
            } else if enough && sum <= 3 * 250 {
                "verified"
            } else if self.mixed_windows >= 2 && self.clean_solo_windows < 3 {
                "mixed"
            } else {
                "calibrating"
            };
        status.clone_into(&mut self.status);
    }

    /// Bit-exact fixed-point prediction of total step cost (in ubp) given elapsed deciseconds
    #[inline]
    pub fn predict_step_ubp(&self, elapsed_ds: u32) -> i64 {
        let decode_part = self.decode_ubp_per_s.saturating_mul(i64::from(elapsed_ds)) / 10;
        self.prefill_ubp.saturating_add(decode_part).max(1)
    }

    /// Estimate bp from token counts using current online-calibrated kappa
    #[inline]
    pub fn estimate_ubp_from_tokens(&self, equiv_out_tokens: u64) -> i64 {
        Self::estimate_with_kappa(self.kappa_ubp_per_ktok, equiv_out_tokens)
    }

    pub(crate) fn estimate_with_kappa(kappa: i64, equiv_out_tokens: u64) -> i64 {
        ((kappa as i128 * equiv_out_tokens as i128) / 1000)
            .clamp(i64::MIN as i128, i64::MAX as i128) as i64
    }

    /// Evaluate instantaneous in-flight burn rate (in %/hour) at age `age_sec` since step start
    pub fn eval_inflight_rate_pct_per_hr(&self, age_sec: f64) -> f64 {
        if age_sec < 0.0 {
            return 0.0;
        }
        let pre_bp = self.prefill_ubp as f64 / UBP_PER_BP as f64;
        let dec_bps = self.decode_ubp_per_s as f64 / UBP_PER_BP as f64;
        // Prefill gaussian-like burst over first ~2.5s + steady decode slope
        let prefill_rate_bps = if age_sec <= 3.0 {
            (pre_bp / 2.5) * (-0.35 * age_sec).exp()
        } else {
            0.0
        };
        // Flight liveness is checked by the caller. Continuous decoding does not expire by age.
        let decode_rate_bps = dec_bps;
        // 1 bp/s = 0.01 %/s = 36.0 %/h
        (prefill_rate_bps + decode_rate_bps) * 36.0
    }

    #[cfg(test)]
    fn observe_step_for_origin(&mut self, origin: &str, actual: i64, elapsed: u32, share: i64) {
        self.by_origin
            .entry(origin.to_owned())
            .or_default()
            .add_step(actual, elapsed, share);
        self.recompute_means();
    }

    fn observe_debit(&mut self, origin: &str, d: &ColumnarDebitRecord) {
        let sample = (
            d.actual_ubp,
            d.elapsed_ds,
            i64::from(d.prefill_share_permille),
        );
        let err = d.actual_ubp.abs_diff(d.pred_ubp);
        self.abs_residual_sum_ubp = self.abs_residual_sum_ubp.saturating_add(err);
        self.residual_samples = self.residual_samples.saturating_add(1);
        if let Some(version) = d.source_version {
            let history = self.histories.entry(origin.to_owned()).or_default();
            if version <= history.snapshot.debit_seq_frontier
                || !history
                    .suffix
                    .entry(version.0)
                    .or_default()
                    .push(version.1, sample)
            {
                return;
            }
        }
        self.by_origin
            .entry(origin.to_owned())
            .or_default()
            .add_step(sample.0, sample.1, sample.2);
        self.recompute_means();
    }

    // Compare snapshots against snapshots only. Reapply any later debits already
    // received out of order, without touching balances or residual telemetry.
    pub fn merge_origin_crdt(&mut self, origin: &str, remote: OriginFitStats) -> bool {
        if remote.kappa_weight > MAX_KAPPA_WEIGHT || !remote.valid_kappa() {
            return false;
        }
        let history = self.histories.entry(origin.to_owned()).or_default();
        if !history.snapshot.join(remote) {
            return false;
        }
        let mut combined = history.snapshot.clone();
        let (inc, seq) = combined.debit_seq_frontier;
        history.suffix.retain(|&boot, steps| {
            if boot < inc {
                return false;
            }
            if boot == inc {
                steps.older = OriginFitStats::default();
                steps.recent.retain(|&s, _| s > seq);
            }
            combined.accumulate(&steps.older);
            for &(actual, elapsed, share) in steps.recent.values() {
                combined.add_step(actual, elapsed, share);
            }
            !steps.recent.is_empty()
        });
        self.by_origin.insert(origin.to_owned(), combined);
        self.solo = SoloEvidence::default();
        self.select_calibration();
        self.recompute_means();
        true
    }

    fn select_calibration(&mut self) {
        // The local derivation is also a by_origin entry. Compare all origins
        // by the same key, with origin ID as the final deterministic tie break.
        if let Some((_, best)) = self
            .by_origin
            .iter()
            .filter(|(_, s)| s.kappa_weight > 0)
            .max_by_key(|(origin, s)| (s.calibration(), *origin))
        {
            self.calibrated_until_ts_ds = best.calibrated_until_ts_ds;
            self.calibration_provisional = best.calibration_provisional;
            self.kappa_weight = best.kappa_weight;
            self.kappa_ubp_per_ktok = best.kappa_ubp_per_ktok;
        } else if !self.by_origin.is_empty() {
            // A retraction retains a zero-weight step snapshot. An empty map
            // instead leaves the exact pre-window price restored by rollback.
            let prior = Self::from_prior(&self.model, self.pool);
            self.kappa_ubp_per_ktok = prior.kappa_ubp_per_ktok;
            self.kappa_weight = prior.kappa_weight;
            self.calibrated_until_ts_ds = prior.calibrated_until_ts_ds;
            self.calibration_provisional = prior.calibration_provisional;
        }
        self.recompute_status();
    }

    #[cfg(test)]
    pub fn merge_profile_crdt(&mut self, other: &ModelFitProfile) {
        for (orig, st) in &other.by_origin {
            self.merge_origin_crdt(orig, st.clone());
        }
    }

    fn recompute_means(&mut self) {
        let mut obs_n = 0u64;
        let mut obs_pre = 0i128;
        let mut obs_dec = 0i128;
        let mut obs_dt = 0u128;
        for st in self.by_origin.values() {
            obs_n = obs_n.saturating_add(st.step_count);
            obs_pre += st.sum_prefill_ubp as i128;
            obs_dec += st.sum_decode_ubp_per_s as i128;
            obs_dt += st.sum_dt_ds as u128;
        }
        self.step_count = obs_n;
        self.sum_prefill_ubp = obs_pre.clamp(i64::MIN as i128, i64::MAX as i128) as i64;
        self.sum_decode_ubp_per_s = obs_dec.clamp(i64::MIN as i128, i64::MAX as i128) as i64;
        self.sum_dt_ds = obs_dt.min(u64::MAX as u128) as u64;

        let tot_n = obs_n.saturating_add(self.prior_weight).max(1) as i128;
        let tot_pre = obs_pre + (self.prior_prefill_ubp as i128 * self.prior_weight as i128);
        let tot_dec = obs_dec + (self.prior_decode_ubp_per_s as i128 * self.prior_weight as i128);
        let tot_dt = obs_dt + (self.prior_dt_ds as u128 * self.prior_weight as u128);

        self.prefill_ubp = (tot_pre / tot_n).clamp(10, 50_000) as i64;
        self.decode_ubp_per_s = (tot_dec / tot_n).clamp(1, 5_000) as i64;
        self.mean_dt_ds = (tot_dt / tot_n as u128).clamp(15, 900) as u64;
    }
}

/// Zero-hardcode rule-based compact short-name generator for any present or future model!
pub fn auto_short_model_name(raw: &str) -> String {
    let low = raw.to_lowercase();
    if low.contains("opus") {
        return "Opus".to_string();
    }
    if low.contains("sonnet") {
        return "Son".to_string();
    }
    if low.contains("haiku") {
        return "Haik".to_string();
    }
    if low.contains("flash") {
        return "Flsh".to_string();
    }
    // Generic zero-maintenance rule: extract version token (e.g. "7.0") + core word stem
    let parts: Vec<&str> = raw
        .split(['-', '_', '/', ':'])
        .filter(|s| !s.is_empty())
        .collect();
    let ver = parts
        .iter()
        .find(|p| {
            p.chars()
                .next()
                .map(|c| c.is_ascii_digit())
                .unwrap_or(false)
        })
        .copied();
    let skip = [
        "gpt", "gemini", "claude", "high", "medium", "low", "xhigh", "pro", "preview", "latest",
    ];
    let stem = parts
        .iter()
        .find(|p| {
            let pl = p.to_lowercase();
            !skip.contains(&pl.as_str())
                && !p
                    .chars()
                    .next()
                    .map(|c| c.is_ascii_digit())
                    .unwrap_or(false)
        })
        .copied()
        .or_else(|| parts.last().copied())
        .unwrap_or(raw);

    match ver {
        Some(v) if v.len() <= 4 => {
            let initial = stem.chars().next().unwrap_or('X').to_ascii_uppercase();
            format!("{v}{initial}")
        }
        _ => {
            let mut cs = stem.chars();
            let mut out = String::new();
            if let Some(first) = cs.next() {
                out.push(first.to_ascii_uppercase());
            }
            for c in cs.take(3) {
                out.push(c.to_ascii_lowercase());
            }
            out
        }
    }
}

// Only fields written by a calibration window. Step evidence, residuals and
// peer snapshots can all advance between two readings of the same tick.
#[derive(Clone)]
struct ModelCalibration {
    kappa_ubp_per_ktok: i64,
    kappa_weight: u64,
    calibrated_until_ts_ds: i64,
    calibration_provisional: bool,
    clean_solo_windows: u64,
    mixed_windows: u64,
    oos_windows: u64,
    oos_abs_err_sum_ubp: u64,
    oos_server_sum_ubp: u64,
    oos_recent_rel_err_permille: VecDeque<u32>,
    status: String,
    local: Option<(i64, bool, u64, i64)>,
}

impl ModelCalibration {
    fn capture(p: &ModelFitProfile, origin: &str) -> Self {
        Self {
            kappa_ubp_per_ktok: p.kappa_ubp_per_ktok,
            kappa_weight: p.kappa_weight,
            calibrated_until_ts_ds: p.calibrated_until_ts_ds,
            calibration_provisional: p.calibration_provisional,
            clean_solo_windows: p.clean_solo_windows,
            mixed_windows: p.mixed_windows,
            oos_windows: p.oos_windows,
            oos_abs_err_sum_ubp: p.oos_abs_err_sum_ubp,
            oos_server_sum_ubp: p.oos_server_sum_ubp,
            oos_recent_rel_err_permille: p.oos_recent_rel_err_permille.clone(),
            status: p.status.clone(),
            local: p.by_origin.get(origin).map(OriginFitStats::calibration),
        }
    }

    fn restore(self, p: &mut ModelFitProfile, origin: &str, tick: i64) {
        let Some(local) = p.by_origin.get_mut(origin) else {
            return;
        };
        // Another pool may already have trained this model at a later tick.
        if local.calibrated_until_ts_ds != tick {
            return;
        }
        let (until, authoritative, weight, kappa) = self.local.unwrap_or((0, true, 0, 0));
        local.calibrated_until_ts_ds = until;
        local.calibration_provisional = !authoritative;
        local.kappa_weight = weight;
        local.kappa_ubp_per_ktok = kappa;
        if self.local.is_none() && *local == OriginFitStats::default() {
            p.by_origin.remove(origin);
        }
        p.kappa_ubp_per_ktok = self.kappa_ubp_per_ktok;
        p.kappa_weight = self.kappa_weight;
        p.calibrated_until_ts_ds = self.calibrated_until_ts_ds;
        p.calibration_provisional = self.calibration_provisional;
        p.clean_solo_windows = self.clean_solo_windows;
        p.mixed_windows = self.mixed_windows;
        p.oos_windows = self.oos_windows;
        p.oos_abs_err_sum_ubp = self.oos_abs_err_sum_ubp;
        p.oos_server_sum_ubp = self.oos_server_sum_ubp;
        p.oos_recent_rel_err_permille = self.oos_recent_rel_err_permille;
        p.status = self.status;
        // Honor any peer curve that arrived after the superseded reading.
        p.select_calibration();
    }
}

#[derive(Clone, Default)]
pub(crate) struct WindowRollback {
    robust: Option<Box<crate::robust_fit::RobustFit>>,
    models: Vec<(String, ModelCalibration)>,
    validation: Option<AnchorValidationStats>,
    rejected: bool,
    // Evidence can change even when this window trains no models.
    evidence: HashMap<String, SoloEvidence>,
}

impl WindowRollback {
    pub fn forget_evidence(&mut self, model: &str) {
        self.evidence.remove(model);
    }

    fn clear_evidence(&mut self, p: &mut ModelFitProfile) {
        if p.solo != SoloEvidence::default() {
            self.evidence
                .insert(p.model.clone(), std::mem::take(&mut p.solo));
        }
    }

    pub fn calibrated_models(&self) -> impl Iterator<Item = &str> {
        self.models.iter().map(|(name, _)| name.as_str())
    }

    pub fn restore(self, fitter: &mut ConsensusFitter, pool: PoolCode, origin: &str, tick: i64) {
        if let Some(previous) = self.robust {
            fitter.robust[pool as usize] = *previous;
        }
        if let Some(previous) = self.validation {
            fitter.anchor_validation[pool as usize] = previous;
        }
        for (name, previous) in self.evidence {
            if let Some(p) = fitter.profiles.get_mut(&name) {
                p.solo = previous;
            }
        }
        fitter.dirty_windows_rejected -= u64::from(self.rejected);
        fitter.consensus_updates -= u64::from(!self.models.is_empty());
        for (name, previous) in self.models {
            if let Some(p) = fitter.profiles.get_mut(&name) {
                previous.restore(p, origin, tick);
            }
        }
    }
}

/// Multi-machine Causal-Complete Window Consensus Fitter
#[derive(Clone, Debug, PartialEq)]
pub struct ConsensusFitter {
    pub(crate) robust: [crate::robust_fit::RobustFit; 3],
    pub profiles: HashMap<String, ModelFitProfile>,
    pub anchor_validation: [AnchorValidationStats; 3],
    /// Residual histogram buckets (absolute residual in bp: [<0.02, 0.02-0.05, 0.05-0.1, 0.1-0.25, 0.25-0.5, >0.5])
    pub residual_hist: [u64; 6],
    /// Count of dirty windows rejected by Huber gate (unlinked cloud burn!)
    pub dirty_windows_rejected: u64,
    /// Count of successful consensus calibration updates
    pub consensus_updates: u64,
}

impl Default for ConsensusFitter {
    fn default() -> Self {
        let mut profiles = HashMap::new();
        for (m, p) in [
            ("gpt-5", PoolCode::Codex),
            ("gemini-2.5-pro", PoolCode::Gemini),
            ("gemini-2.5-flash", PoolCode::Gemini),
            ("claude-opus-4", PoolCode::Claude),
            ("claude-sonnet-4", PoolCode::Claude),
        ] {
            profiles.insert(m.to_string(), ModelFitProfile::from_prior(m, p));
        }
        Self {
            profiles,
            robust: Default::default(),
            anchor_validation: Default::default(),
            residual_hist: [0; 6],
            dirty_windows_rejected: 0,
            consensus_updates: 0,
        }
    }
}

impl ConsensusFitter {
    pub fn get_or_create(&mut self, model: &str, pool: PoolCode) -> &mut ModelFitProfile {
        self.profiles
            .entry(model.to_string())
            .or_insert_with(|| ModelFitProfile::from_prior(model, pool))
    }

    pub fn predict_step_ubp(&self, model: &str, pool: PoolCode, elapsed_ds: u32) -> i64 {
        if let Some(p) = self.profiles.get(model) {
            p.predict_step_ubp(elapsed_ds)
        } else {
            ModelFitProfile::from_prior(model, pool).predict_step_ubp(elapsed_ds)
        }
    }

    pub fn observe_step_and_record_residual(
        &mut self,
        origin: &str,
        model: &str,
        d: &ColumnarDebitRecord,
    ) {
        let b = {
            let prof = self.get_or_create(model, d.pool);
            let residual = d.actual_ubp.saturating_sub(d.pred_ubp);
            let abs_bp = residual.unsigned_abs() as f64 / UBP_PER_BP as f64;
            let b = if abs_bp < 0.02 {
                0
            } else if abs_bp < 0.05 {
                1
            } else if abs_bp < 0.10 {
                2
            } else if abs_bp < 0.25 {
                3
            } else if abs_bp < 0.50 {
                4
            } else {
                5
            };
            prof.observe_debit(origin, d);
            b
        };
        self.residual_hist[b] = self.residual_hist[b].saturating_add(1);
    }

    pub fn reset_solo_evidence(&mut self, pool: PoolCode) -> WindowRollback {
        let mut rollback = WindowRollback::default();
        for p in self.profiles.values_mut().filter(|p| p.pool == pool) {
            rollback.clear_evidence(p);
        }
        rollback
    }

    /// Reconcile a causal-complete multi-machine anchor interval `[t1, t2)`.
    /// - Input `model_ktok`: summed equiv_out_tokens / 1000 across all linked nodes in the interval
    /// - Input `delta_server_ubp`: official server quota drop in ubp (`>= 0`)
    ///
    /// Returns cloud usage and the changes made by this window.
    /// - Uses Huber dirty-window gate to separate unlinked cloud burn from local+peer calibration!
    /// - Supports both 1D single-model clean windows AND multi-model concurrent Kaczmarz/RLS updates!
    pub fn reconcile_causal_window(
        &mut self,
        pool: PoolCode,
        model_ktok: &HashMap<String, f64>,
        delta_server_ubp: i64,
        anchor_ts_ds: i64,
        local_origin: &str,
        provisional: bool,
    ) -> (i64, WindowRollback) {
        let mut rollback = WindowRollback::default();
        if delta_server_ubp <= 0 {
            return (0, rollback);
        }
        const TRAINING_CUTOFF_KTOK: f64 = 0.01;
        let mut pred_total_ubp = 0.0f64;
        let mut norm_sq = 0.0f64;
        let mut total_ktok = 0.0;
        let mut has_prior = false;
        let mut has_calibrating = false;
        let mut models: Vec<_> = model_ktok.iter().collect();
        models.sort_by_key(|(name, _)| *name);
        let mut pending = Vec::new();
        let mut contaminated_for_oos = false;
        for &(m, &ktok) in &models {
            if !ktok.is_finite() || ktok <= 0.0 {
                continue;
            }
            let prof = self.get_or_create(m, pool);
            total_ktok += ktok;
            if ktok > TRAINING_CUTOFF_KTOK {
                has_prior |= prof.status == "prior";
                has_calibrating |= prof.status == "calibrating";
            }
            pred_total_ubp += (prof.kappa_ubp_per_ktok as f64) * ktok;
            norm_sq += ktok * ktok;
            // Every prediction term can leak the target, even below the training cutoff.
            if prof.calibrated_until_ts_ds >= anchor_ts_ds {
                contaminated_for_oos = true;
            } else if ktok > TRAINING_CUTOFF_KTOK {
                pending.push((m, ktok));
            }
        }

        let pure_cloud = total_ktok <= TRAINING_CUTOFF_KTOK;
        if pure_cloud {
            rollback = self.reset_solo_evidence(pool);
        }
        if !pure_cloud && pending.is_empty() {
            return (0, rollback);
        }
        let oos_err = pred_total_ubp - delta_server_ubp as f64;
        let err_ubp = -oos_err;
        // A cold contributor must not relax the gate for a calibrating model.
        let (excess, ratio) = if has_calibrating {
            (50_000.0, 2.5)
        } else if has_prior {
            (100_000.0, 4.0)
        } else {
            (35_000.0, 1.85)
        };
        let dirty =
            !pure_cloud && err_ubp > excess && delta_server_ubp as f64 > pred_total_ubp * ratio;
        let solo = |ktok: f64| !contaminated_for_oos && ktok * 100.0 >= total_ktok * 95.0 - 1e-9;
        let mut reanchor = None;
        for &(name, ktok) in &pending {
            let prof = self.get_or_create(name, pool);
            if !solo(ktok) {
                rollback.clear_evidence(prof);
                continue;
            }
            rollback.evidence.insert(name.clone(), prof.solo.clone());
            if anchor_ts_ds.saturating_sub(prof.solo.last_tick) > MAX_SOLO_GAP_DS {
                prof.solo = SoloEvidence::default();
            }
            prof.solo.last_tick = anchor_ts_ds;
            if dirty {
                let raw_implied = delta_server_ubp as f64 / ktok;
                let recent = &mut prof.solo.recent_rejected_solo_kappa;
                if ktok < MIN_REANCHOR_KTOK
                    || !raw_implied.is_finite()
                    || !(MIN_KAPPA_UBP_PER_KTOK as f64..=MAX_KAPPA_UBP_PER_KTOK as f64)
                        .contains(&raw_implied)
                {
                    recent.clear();
                    continue;
                }
                let implied = raw_implied.round() as i64;
                if recent.len() == 3 {
                    recent.pop_front();
                }
                recent.push_back(implied);
                let min = *recent.iter().min().unwrap();
                let max = *recent.iter().max().unwrap();
                if recent.len() == 3
                    && max <= (min as f64 * 1.6).round() as i64
                    && (min > prof.kappa_ubp_per_ktok || max < prof.kappa_ubp_per_ktok)
                {
                    reanchor = Some(implied);
                }
            }
        }
        if reanchor.is_some() {
            pending.retain(|(_, k)| solo(*k));
        }
        let dirty = dirty && reanchor.is_none();
        let drop = delta_server_ubp as u64;
        // Coverage also includes unlinked and rejected drops (excluding already-calibrated
        // contaminated windows consistently across both accepted and dirty paths).
        if pure_cloud || !contaminated_for_oos {
            let stats = &mut self.anchor_validation[pool as usize];
            rollback.validation = Some(stats.clone());
            stats.total_drop_windows = stats.total_drop_windows.saturating_add(1);
            stats.total_server_drop_ubp = stats.total_server_drop_ubp.saturating_add(drop);
            if dirty {
                stats.rejected_windows = stats.rejected_windows.saturating_add(1);
            }
        }
        if pure_cloud {
            return (delta_server_ubp, rollback);
        }
        if dirty {
            self.dirty_windows_rejected += 1;
            rollback.rejected = true;
            return (err_ubp.round() as i64, rollback);
        }

        // Only settled, linked windows passing the cloud gate train the local
        // estimator. Roll it back with the matching raw calibration on a tie.
        if pool != PoolCode::Codex && !contaminated_for_oos {
            let trusted = models
                .into_iter()
                .filter(|(_, x)| x.is_finite() && **x > 0.)
                .filter_map(|(m, x)| {
                    let p = self.profiles.get(m)?;
                    Some(self.price(p, local_origin).kappa as f64 * x)
                })
                .sum::<f64>();
            let fit = &mut self.robust[pool as usize];
            rollback.robust = Some(Box::new(fit.clone()));
            let err = trusted - delta_server_ubp as f64;
            fit.validation.record(
                err.round() as i64,
                drop,
                (err.abs() * 1000. / drop as f64).round() as u32,
            );
            fit.observe(pool, model_ktok, delta_server_ubp, &self.profiles);
        }
        // Score the frozen prediction against the official drop before any projection.
        let error = oos_err.round() as i64;
        let permille = (oos_err.abs() * 1000.0 / delta_server_ubp as f64).round() as u32;
        if !contaminated_for_oos {
            let stats = &mut self.anchor_validation[pool as usize];
            let explained = (pred_total_ubp.max(0.0).round() as u64).min(drop);
            stats.explained_server_drop_ubp =
                stats.explained_server_drop_ubp.saturating_add(explained);
            stats.record(error, drop, permille);
        }
        // Report the full residual, but protect every curve with calibration history.
        const CLOUD_THRESHOLD: f64 = 15_000.0;
        let cloud_residual = err_ubp.max(0.0);
        let cloud_out = if reanchor.is_none() && cloud_residual > CLOUD_THRESHOLD {
            cloud_residual.round() as i64
        } else {
            0
        };
        let damping = 0.35f64;
        let reg = 0.5f64;
        for (m, ktok) in pending {
            let prof = self.get_or_create(m, pool);
            rollback
                .models
                .push((m.clone(), ModelCalibration::capture(prof, local_origin)));
            let direction = error.signum() as i8;
            let established = prof.clean_solo_windows >= 3
                || prof.kappa_weight >= 5
                || !matches!(prof.status.as_str(), "prior" | "calibrating");
            let recovering = prof.status == "drifted"
                && solo(ktok)
                && direction == prof.solo.last_solo_direction
                && cloud_out == 0;
            if !contaminated_for_oos {
                if solo(ktok) {
                    prof.solo.recent_rejected_solo_kappa.clear();
                    if cloud_out == 0 {
                        prof.solo.last_solo_direction = direction;
                    }
                    prof.clean_solo_windows = prof.clean_solo_windows.saturating_add(1);
                    prof.oos_windows = prof.oos_windows.saturating_add(1);
                    prof.oos_abs_err_sum_ubp = prof
                        .oos_abs_err_sum_ubp
                        .saturating_add(error.unsigned_abs());
                    prof.oos_server_sum_ubp = prof.oos_server_sum_ubp.saturating_add(drop);
                    push_error(&mut prof.oos_recent_rel_err_permille, permille, 8);
                } else {
                    prof.mixed_windows = prof.mixed_windows.saturating_add(1);
                }
            }
            prof.calibrated_until_ts_ds = anchor_ts_ds;
            prof.calibration_provisional = provisional;
            let model_err_ubp = if prof.status != "prior" && cloud_out > 0 {
                err_ubp.min(CLOUD_THRESHOLD)
            } else {
                err_ubp
            };
            let step = damping * model_err_ubp * ktok / (norm_sq + reg);
            let kappa = prof.kappa_ubp_per_ktok as f64;
            let clipped_step = if let Some(implied) = reanchor {
                0.5 * (implied as f64 - kappa)
            } else if !established {
                step
            } else {
                // An integer price rounded up must still respect the cap.
                let max_step = (kappa * if recovering { 0.35 } else { 0.10 })
                    .floor()
                    .max(1.0);
                step.clamp(-max_step, max_step)
            };
            let next_k = (kappa + clipped_step)
                .clamp(MIN_KAPPA_UBP_PER_KTOK as f64, MAX_KAPPA_UBP_PER_KTOK as f64);
            prof.kappa_ubp_per_ktok = next_k.round() as i64;
            prof.kappa_weight = prof.kappa_weight.saturating_add(1).min(MAX_KAPPA_WEIGHT);
            let local = prof.by_origin.entry(local_origin.to_owned()).or_default();
            local.kappa_ubp_per_ktok = prof.kappa_ubp_per_ktok;
            local.kappa_weight = prof.kappa_weight;
            local.calibrated_until_ts_ds = anchor_ts_ds;
            local.calibration_provisional = provisional;
            prof.recompute_status();
        }
        self.consensus_updates += 1;
        (cloud_out, rollback)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_auto_short_name_zero_maintenance() {
        assert_eq!(auto_short_model_name("gpt-7.0-nova-high"), "7.0N");
        assert_eq!(auto_short_model_name("gemini-5-photon-ultra"), "5P");
        assert_eq!(auto_short_model_name("claude-opus-4"), "Opus");
        assert_eq!(auto_short_model_name("deepseek-r3-turbo"), "Deep");
    }

    #[test]
    fn test_crdt_associativity_commutativity_idempotence_and_calibration() {
        let mut a = ModelFitProfile::from_prior("gpt-7.0-nova", PoolCode::Codex);
        let mut b = ModelFitProfile::from_prior("gpt-7.0-nova", PoolCode::Codex);
        let mut c = ModelFitProfile::from_prior("gpt-7.0-nova", PoolCode::Codex);
        for _ in 0..80 {
            a.observe_step_for_origin("node-a", 1000, 150, 750);
            b.observe_step_for_origin("node-b", 3000, 150, 750);
            c.observe_step_for_origin("node-c", 5000, 150, 750);
        }

        // Associativity: (A merge B) merge C == A merge (B merge C) even with >64 steps per node!
        let mut ab_c = a.clone();
        ab_c.merge_profile_crdt(&b);
        ab_c.merge_profile_crdt(&c);

        let mut bc = b.clone();
        bc.merge_profile_crdt(&c);
        let mut a_bc = a.clone();
        a_bc.merge_profile_crdt(&bc);

        assert_eq!(ab_c.prefill_ubp, a_bc.prefill_ubp);
        assert_eq!(ab_c.decode_ubp_per_s, a_bc.decode_ubp_per_s);
        assert_eq!(ab_c.step_count, a_bc.step_count);

        // Idempotence: merging A into ab_c again changes NOTHING!
        let before = (ab_c.prefill_ubp, ab_c.decode_ubp_per_s, ab_c.step_count);
        ab_c.merge_profile_crdt(&a);
        assert_eq!(
            (ab_c.prefill_ubp, ab_c.decode_ubp_per_s, ab_c.step_count),
            before
        );

        // Multi-machine concurrent calibration converges new model kappa
        let mut fitter = ConsensusFitter::default();
        let mut map = HashMap::new();
        map.insert("gpt-7.0-nova".to_string(), 100.0);
        for ts in 1..=8 {
            fitter.reconcile_causal_window(PoolCode::Codex, &map, 20_000, ts, "local", false);
        }
        let k = fitter.profiles["gpt-7.0-nova"].kappa_ubp_per_ktok;
        assert!((k - 200).abs() <= 15, "Expected kappa ~200, got {}", k);
        assert_eq!(fitter.profiles["gpt-7.0-nova"].status, "verified");
    }

    #[test]
    fn five_calibrated_tokens_block_oos_but_allow_pending_training() {
        let mut f = ConsensusFitter::default();
        let pool = PoolCode::Codex;
        f.get_or_create("peer", pool).calibrated_until_ts_ds = 10_600;
        let usage = HashMap::from([("peer".into(), 0.005), ("gpt-5".into(), 100.0)]);
        f.reconcile_causal_window(pool, &usage, 20_000, 10_600, "local", false);
        let p = &f.profiles["gpt-5"];
        assert_eq!((p.kappa_weight, p.calibrated_until_ts_ds), (2, 10_600));
        assert_eq!(
            (p.oos_windows, p.clean_solo_windows, p.mixed_windows),
            (0, 0, 0)
        );
        assert_eq!(f.anchor_validation[0], AnchorValidationStats::default());
    }

    #[test]
    fn official_errors_use_frozen_kappa_and_exclude_dirty_or_repeated_windows() {
        let mut f = ConsensusFitter::default();
        let pool = PoolCode::Codex;
        let tokens = HashMap::from([("gpt-5".to_owned(), 100.0)]);
        assert_eq!(f.profiles["gpt-5"].status, "prior");
        let run = |f: &mut ConsensusFitter, ts, drop| {
            f.reconcile_causal_window(pool, &tokens, drop, ts, "local", false)
        };
        assert_eq!(run(&mut f, 1, 110_000).0, 100_500);
        assert_eq!(f.anchor_validation[0].windows, 0);
        assert_eq!(f.profiles["gpt-5"].kappa_ubp_per_ktok, 95);
        run(&mut f, 2, 20_000);
        run(&mut f, 2, 20_000);
        let p = &f.profiles["gpt-5"];
        assert_eq!(p.status, "calibrating");
        assert_eq!(p.kappa_ubp_per_ktok, 132);
        assert_eq!(
            (p.oos_windows, p.oos_abs_err_sum_ubp, p.oos_server_sum_ubp),
            (1, 10_500, 20_000)
        );
        let stats = &f.anchor_validation[0];
        assert_eq!((stats.windows, stats.signed_err_sum_ubp), (1, -10_500));
        assert_eq!(stats.relative_error(), Some(0.525));
        run(&mut f, 3, 10_000);
        assert_eq!(f.anchor_validation[0].signed_err_sum_ubp, -7300);
        assert_eq!(f.anchor_validation[0].abs_err_sum_ubp, 13700);
        for ts in 4..=18 {
            run(&mut f, ts, 12_100);
        }
        let p = &f.profiles["gpt-5"];
        assert_eq!(p.status, "verified");
        assert_eq!(p.oos_recent_rel_err_permille.len(), 8);
        assert_eq!(f.anchor_validation[0].recent_rel_err_permille.len(), 12);
        assert_eq!(f.anchor_validation[0].relative_error(), Some(0.0));
        assert_eq!(run(&mut f, 19, 50_000).0, 37_900);
        assert_eq!(f.dirty_windows_rejected, 2);
        assert_eq!(f.anchor_validation[0].windows, 17);
        assert_eq!(f.profiles["gpt-5"].oos_windows, 17);
    }

    #[test]
    fn mixed_model_errors_can_cancel_without_verifying_either_model() {
        let mut f = ConsensusFitter::default();
        let pool = PoolCode::Codex;
        let usage = HashMap::from([("alpha".into(), 80.0), ("beta".into(), 20.0)]);
        // Actual prices 75 and 175 produce the same total as two 95 priors.
        for tick in 1..=8 {
            f.reconcile_causal_window(pool, &usage, 80 * 75 + 20 * 175, tick, "local", false);
            for model in ["alpha", "beta"] {
                let p = &f.profiles[model];
                assert_eq!(
                    (p.mixed_windows, p.clean_solo_windows, p.oos_windows),
                    (tick as u64, 0, 0)
                );
                assert_ne!(p.status, "verified");
                if tick >= 2 {
                    assert_eq!(p.status, "mixed");
                }
            }
        }
        assert_eq!(f.anchor_validation[0].abs_err_sum_ubp, 0);
    }

    #[test]
    fn calibrating_codex_rejects_hidden_burn_and_caps_smaller_residuals() {
        let mut f = ConsensusFitter::default();
        let pool = PoolCode::Codex;
        f.get_or_create("gpt-5", pool).kappa_ubp_per_ktok = 100;
        let usage = HashMap::from([("gpt-5".into(), 300.0)]);
        f.reconcile_causal_window(pool, &usage, 30_000, 1, "local", false);
        let mut before = f.profiles["gpt-5"].clone();
        assert_eq!(before.status, "calibrating");

        // A 1% drop contains only 0.30% linked usage.
        let (cloud, fit) = f.reconcile_causal_window(pool, &usage, 100_000, 2, "local", false);
        assert_eq!(cloud, 70_000);
        assert!(fit.rejected);
        assert_eq!(f.dirty_windows_rejected, 1);
        before.solo.last_tick = 2;
        before.solo.recent_rejected_solo_kappa.push_back(333);
        assert_eq!(f.profiles["gpt-5"], before);

        let tiny = HashMap::from([("gpt-5".into(), 0.01)]);
        let (cloud, fit) = f.reconcile_causal_window(pool, &tiny, 100_000, 3, "local", false);
        assert_eq!(cloud, 100_000);
        assert!(fit.models.is_empty());
        before.solo = SoloEvidence::default();
        assert_eq!(f.profiles["gpt-5"], before);

        // Report 0.30% cloud, but project at most 0.15% onto the curve.
        let (cloud, _) = f.reconcile_causal_window(pool, &usage, 60_000, 4, "local", false);
        assert_eq!(cloud, 30_000);
        assert_eq!(f.profiles["gpt-5"].kappa_ubp_per_ktok, 117);
    }

    #[test]
    fn sub_cutoff_models_cannot_relax_verified_gate_and_rejection_rolls_back() {
        let pool = PoolCode::Codex;
        let mut f = ConsensusFitter::default();
        for (name, windows) in [("cold", 0), ("learning", 1), ("settled", 3)] {
            f.get_or_create(name, pool).kappa_ubp_per_ktok = 100;
            let usage = HashMap::from([(name.to_owned(), 100.0)]);
            for tick in 1..=windows {
                f.reconcile_causal_window(pool, &usage, 10_000, tick, "local", false);
            }
        }
        assert_eq!(f.profiles["cold"].status, "prior");
        assert_eq!(f.profiles["learning"].status, "calibrating");
        assert_eq!(f.profiles["settled"].status, "verified");
        let before = f.clone();
        let usage = HashMap::from([
            ("cold".into(), 0.01),
            ("learning".into(), 0.009),
            ("settled".into(), 100.0),
        ]);
        // Both tiny terms count in the prediction. Only the verified gate rejects this drop.
        let (cloud, rollback) = f.reconcile_causal_window(pool, &usage, 50_000, 4, "local", false);
        assert_eq!(cloud, 39_998);
        assert!(rollback.rejected);
        assert_eq!(f.dirty_windows_rejected, 1);
        assert_eq!(f.anchor_validation[pool as usize].rejected_windows, 1);
        let mut expected = before.profiles.clone();
        expected.get_mut("settled").unwrap().solo.last_tick = 4;
        expected
            .get_mut("settled")
            .unwrap()
            .solo
            .recent_rejected_solo_kappa
            .push_back(500);
        assert_eq!(f.profiles, expected);
        rollback.restore(&mut f, pool, "local", 4);
        assert_eq!(f, before);
    }

    #[test]
    fn gemini_brand_is_not_the_mini_model_tier() {
        for (model, k) in [
            ("gemini-4-neon-high", 115),
            ("gemini-2.5-pro", 115),
            ("gemini-2.5-flash", 45),
            ("gemini-mini", 45),
        ] {
            assert_eq!(ModelFitProfile::prior_price(model, PoolCode::Gemini), k);
        }
    }

    #[test]
    fn claude_priors_are_pool_or_name_specific() {
        for (name, pool, expected) in [
            ("opus", PoolCode::Claude, (8000, 450, 600, 3500)),
            ("claude-haiku", PoolCode::Gemini, (400, 20, 100, 250)),
            ("sonnet", PoolCode::Claude, (2000, 100, 250, 850)),
            ("other", PoolCode::Claude, (2000, 100, 250, 850)),
            ("ultra", PoolCode::Gemini, (1100, 18, 200, 175)),
            ("gpt-5", PoolCode::Codex, (450, 9, 150, 95)),
        ] {
            let p = ModelFitProfile::from_prior(name, pool);
            assert_eq!(
                (
                    p.prefill_ubp,
                    p.decode_ubp_per_s,
                    p.mean_dt_ds,
                    p.kappa_ubp_per_ktok
                ),
                expected
            );
        }
    }

    #[test]
    fn drifted_step_relaxes_only_for_consistent_clean_solo_errors() {
        let pool = PoolCode::Claude;
        for (direction, ktok, expected) in [
            (-1, 4., 1350),  // sustained underpricing, 35% cap
            (1, 4., 1100),   // sign reversal, 10% cap
            (-1, 10., 1100), // possible cloud residual, 10% cap
        ] {
            let mut f = ConsensusFitter::default();
            let p = f.get_or_create("opus", pool);
            p.status = "drifted".into();
            p.kappa_ubp_per_ktok = 1000;
            p.solo.last_solo_direction = direction;
            let usage = HashMap::from([("opus".to_string(), ktok)]);
            let drop = (ktok * 3000.) as i64;
            let (_, rollback) = f.reconcile_causal_window(pool, &usage, drop, 1, "local", false);
            assert!(!rollback.rejected);
            assert_eq!(f.profiles["opus"].kappa_ubp_per_ktok, expected);
        }
    }

    fn verified_opus() -> ConsensusFitter {
        let mut f = ConsensusFitter::default();
        let usage = HashMap::from([("claude-opus".into(), 40.)]);
        for tick in 1..=3 {
            f.reconcile_causal_window(PoolCode::Claude, &usage, 140_000, tick, "local", false);
        }
        assert_eq!(f.profiles["claude-opus"].status, "verified");
        f
    }

    #[test]
    fn tiny_cloud_bursts_cannot_saturate_into_consistent_reanchor_evidence() {
        let mut f = verified_opus();
        let usage = HashMap::from([("claude-opus".into(), 0.02)]);
        for (tick, drop) in [(4, 80_000), (5, 400_000), (6, 120_000)] {
            let (_, fit) =
                f.reconcile_causal_window(PoolCode::Claude, &usage, drop, tick, "local", false);
            assert!(fit.rejected);
            let p = &f.profiles["claude-opus"];
            assert_eq!(p.kappa_ubp_per_ktok, 3500);
            assert!(p.solo.recent_rejected_solo_kappa.is_empty());
        }
        assert_eq!(f.dirty_windows_rejected, 3);
    }

    #[test]
    fn established_opus_retains_step_cap_during_calibrating_dip() {
        let mut f = verified_opus();
        let usage = HashMap::from([("claude-opus".into(), 1.)]);
        let mut previous = 3500;
        for tick in [4, 5] {
            let (cloud, _) =
                f.reconcile_causal_window(PoolCode::Claude, &usage, 30_000, tick, "local", false);
            let p = &f.profiles["claude-opus"];
            assert!(cloud > 0);
            if tick == 4 {
                assert_eq!(p.status, "calibrating");
            }
            assert_eq!(p.solo.last_solo_direction, 0);
            assert!(p.kappa_ubp_per_ktok * 10 <= previous * 11);
            previous = p.kappa_ubp_per_ktok;
        }
    }

    #[test]
    fn solo_evidence_is_scoped_to_consecutive_windows_and_rolls_back() {
        let mut f = verified_opus();
        let name = "claude-opus";
        let pool = PoolCode::Claude;
        let usage = HashMap::from([(name.into(), 40.)]);
        for tick in [4, 5] {
            f.reconcile_causal_window(pool, &usage, 300_000, tick, "local", false);
        }
        f.profiles.get_mut(name).unwrap().solo.last_solo_direction = -1;
        let before = f.clone();
        for mixed in [
            HashMap::new(),
            HashMap::from([(name.into(), 40.), ("claude-opus-4".into(), 40.)]),
        ] {
            let (_, rollback) = f.reconcile_causal_window(pool, &mixed, 280_000, 6, "local", false);
            assert_eq!(f.profiles[name].solo, SoloEvidence::default());
            rollback.restore(&mut f, pool, "local", 6);
            assert_eq!(f, before);
        }
        let reset = f.reset_solo_evidence(pool);
        assert_eq!(f.profiles[name].solo, SoloEvidence::default());
        reset.restore(&mut f, pool, "local", 6);
        assert_eq!(f, before);
        let (_, gap) =
            f.reconcile_causal_window(pool, &usage, 300_000, 6 + MAX_SOLO_GAP_DS, "local", false);
        assert!(gap.rejected);
        assert_eq!(f.profiles[name].solo.last_solo_direction, 0);
        assert_eq!(f.profiles[name].solo.recent_rejected_solo_kappa.len(), 1);
        let p = f.profiles.get_mut(name).unwrap();
        assert!(p.merge_origin_crdt(
            "peer",
            OriginFitStats {
                step_count: 1,
                ..Default::default()
            }
        ));
        assert_eq!(p.solo, SoloEvidence::default());
    }

    #[test]
    fn noisy_solo_bursts_do_not_reprice_a_verified_model() {
        let pool = PoolCode::Claude;
        let mut f = ConsensusFitter::default();
        let name = "claude-opus";
        let usage = HashMap::from([(name.into(), 40.)]);
        for tick in 1..=3 {
            f.reconcile_causal_window(pool, &usage, 140_000, tick, "local", false);
        }
        assert_eq!(f.profiles[name].status, "verified");
        for (tick, drop) in [(4, 300_000), (5, 700_000), (6, 310_000), (7, 320_000)] {
            let (_, rollback) = f.reconcile_causal_window(pool, &usage, drop, tick, "local", false);
            assert!(rollback.rejected);
            let p = &f.profiles[name];
            assert_eq!(p.oos_windows, 3);
            assert_eq!(p.kappa_ubp_per_ktok, 3500);
            assert!(p.solo.recent_rejected_solo_kappa.len() <= 3);
        }
        f.reconcile_causal_window(pool, &usage, 140_000, 8, "local", false);
        assert!(f.profiles[name].solo.recent_rejected_solo_kappa.is_empty());
        let (_, rollback) = f.reconcile_causal_window(pool, &usage, 310_000, 9, "local", false);
        assert!(rollback.rejected);
    }

    #[test]
    fn repeated_opus_mismatch_reanchors_and_rolls_back_exactly() {
        let pool = PoolCode::Claude;
        let name = "claude-opus";
        for initial in [175, 1940] {
            let mut f = ConsensusFitter::default();
            let p = f.get_or_create(name, pool);
            p.kappa_ubp_per_ktok = initial;
            if initial == 1940 {
                p.status = "drifted".into();
                p.clean_solo_windows = 3;
                p.oos_recent_rel_err_permille = VecDeque::from([515; 3]);
            }
            let usage = HashMap::from([(name.into(), 40.)]);
            let run = |f: &mut ConsensusFitter, tick| {
                f.reconcile_causal_window(pool, &usage, 160_000, tick, "local", false)
            };
            for tick in 1..=3 {
                let before = f.clone();
                let (_, rollback) = run(&mut f, tick);
                assert_eq!(rollback.rejected, tick < 3);
                rollback.restore(&mut f, pool, "local", tick);
                assert_eq!(f, before);
                run(&mut f, tick);
            }
            let p = &f.profiles[name];
            assert_eq!(p.kappa_ubp_per_ktok, (initial + 4001) / 2);
            assert!(p.solo.recent_rejected_solo_kappa.is_empty());
            assert_eq!(p.oos_windows, 1);
            assert_eq!(f.dirty_windows_rejected, 2);
            for tick in 4..=35 {
                run(&mut f, tick);
            }
            let p = &f.profiles[name];
            assert!((p.kappa_ubp_per_ktok - 4000).abs() <= 5, "{p:?}");
            assert_eq!(p.status, "verified");
        }
    }

    #[test]
    fn calibrated_projection_limits_cloud_residual_and_each_price_step() {
        let pool = PoolCode::Codex;
        for (ktok, drop, expected_cloud, expected_kappa) in [
            (350.0, 65_000, 30_000, 110),  // 0.35% linked + 0.30% cloud
            (750.0, 105_000, 30_000, 107), // residual cap alone limits the step
            (350.0, 10_000, 0, 90),
        ] {
            let mut f = ConsensusFitter::default();
            f.get_or_create("gpt-5", pool).kappa_ubp_per_ktok = 100;
            let usage = HashMap::from([("gpt-5".into(), ktok)]);
            let predicted = (100.0 * ktok) as i64;
            for tick in 1..=3 {
                f.reconcile_causal_window(pool, &usage, predicted, tick, "local", false);
            }
            assert_eq!(f.profiles["gpt-5"].status, "verified");
            let (cloud, _) = f.reconcile_causal_window(pool, &usage, drop, 4, "local", false);
            assert_eq!(cloud, expected_cloud);
            assert_eq!(f.profiles["gpt-5"].kappa_ubp_per_ktok, expected_kappa);
            assert_eq!(
                f.anchor_validation[0].explained_server_drop_ubp,
                (3 * predicted + predicted.min(drop)) as u64
            );
        }
    }

    #[test]
    fn dominance_and_recent_error_thresholds_distinguish_all_states() {
        let mut f = ConsensusFitter::default();
        let pool = PoolCode::Gemini;
        let window = |f: &mut ConsensusFitter, ts, share| {
            let usage = HashMap::from([("alpha".into(), share), ("beta".into(), 100.0 - share)]);
            f.reconcile_causal_window(pool, &usage, 9500, ts, "local", false);
        };
        for ts in 1..=5 {
            window(&mut f, ts, 50.0);
        }
        let p = &f.profiles["alpha"];
        assert_eq!((p.mixed_windows, p.oos_windows), (5, 0));
        assert_eq!(p.status, "mixed");
        // A snapshot with no calibration cannot turn a heavy local mixed fit into verification.
        f.profiles.get_mut("alpha").unwrap().merge_origin_crdt(
            "peer",
            OriginFitStats {
                step_count: 1,
                ..Default::default()
            },
        );
        assert_eq!(f.profiles["alpha"].status, "mixed");
        for ts in 6..=8 {
            window(&mut f, ts, 95.0);
        }
        assert_eq!(f.anchor_validation[1].windows, 8);
        assert_eq!(f.profiles["beta"].mixed_windows, 8);
        assert_eq!(f.profiles["beta"].oos_windows, 0);
        let p = f.profiles.get_mut("alpha").unwrap();
        assert_eq!((p.clean_solo_windows, p.oos_windows), (3, 3));
        assert_eq!(p.status, "verified");
        for (error, expected) in [
            (250, "verified"),
            (251, "calibrating"),
            (350, "calibrating"),
            (351, "drifted"),
        ] {
            p.oos_recent_rel_err_permille = VecDeque::from([0, 0, error, error, error]);
            p.recompute_status();
            assert_eq!(p.status, expected);
        }
        let remote = OriginFitStats {
            kappa_weight: 4,
            calibrated_until_ts_ds: 100,
            kappa_ubp_per_ktok: 99,
            ..Default::default()
        };
        p.merge_origin_crdt("peer", remote.clone());
        assert_eq!(p.status, "drifted");
        let mut fresh = ModelFitProfile::from_prior("alpha", pool);
        fresh.merge_origin_crdt("peer", remote);
        assert_eq!(fresh.status, "calibrating");
        assert_eq!(fresh.oos_windows, 0);
    }

    #[test]
    fn equal_count_same_origin_is_a_total_order() {
        let stats = |pre, dec| OriginFitStats {
            step_count: 2,
            sum_prefill_ubp: pre,
            sum_decode_ubp_per_s: dec,
            sum_dt_ds: 90,
            ..Default::default()
        };
        let mut a = ModelFitProfile::from_prior("model", PoolCode::Codex);
        let mut b = a.clone();
        let mut c = a.clone();
        a.merge_origin_crdt("origin", stats(10, 3));
        b.merge_origin_crdt("origin", stats(11, 1));
        c.merge_origin_crdt("origin", stats(11, 2));
        let mut left = a.clone();
        left.merge_profile_crdt(&b);
        b.merge_profile_crdt(&a);
        assert_eq!(left, b);
        left.merge_profile_crdt(&c);
        c.merge_profile_crdt(&b);
        a.merge_profile_crdt(&c);
        a.merge_profile_crdt(&c);
        assert_eq!(left, a);
        assert_eq!(a.by_origin["origin"], stats(11, 2));
    }
}
