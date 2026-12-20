//! Deterministic Fixed-Point CRDT Fitting & Zero-Maintenance Model Calibration Engine
//!
//! Two mutually reinforcing online fitting engines:
//! 1. Intra-step Prefill+Decode curve learner (micro-bp integer fixed-point, CRDT additive sufficient stats)
//!    -> drives 0ms startup-latency live rate prediction AND predictive residual wire compression!
//! 2. Multi-machine Causal-Complete Window Kappa calibrator (non-negative Kaczmarz/RLS + Huber dirty-window gate)
//!    -> separates true unlinked cloud burn from linked peer burn AND auto-calibrates brand-new unknown models!

use crate::codec::PoolCode;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// 1 bp = 0.01% = 1000 ubp (micro-basis-points), so 100.00% = 10_000_000 ubp.
pub const UBP_PER_BP: i64 = 1000;
pub const UBP_PER_PCT: i64 = 100_000;

/// Per-origin grow-only sufficient stats (lexicographic maximum = true associative/commutative/idempotent CRDT!)
#[derive(Clone, Debug, Serialize, Deserialize, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct OriginFitStats {
    pub step_count: u64,
    pub sum_prefill_ubp: i64,
    pub sum_decode_ubp_per_s: i64,
    pub sum_dt_ds: u64,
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
    /// "calibrating" | "locked"
    pub status: String,
    pub abs_residual_sum_ubp: u64,
    pub residual_samples: u64,
}

impl ModelFitProfile {
    pub fn from_prior(model: &str, pool: PoolCode) -> Self {
        let low = model.to_lowercase();
        let (prefill_bp, decode_bps, mean_dt, kappa_bp_per_ktok, seeded) =
            if low.contains("flash") || low.contains("mini") || low.contains("haiku") {
                (0.150, 0.0053, 10.0, 0.045, false)
            } else if low.contains("opus") || low.contains("ultra") {
                (1.100, 0.0180, 20.0, 0.175, false)
            } else if low.contains("sonnet") || low.contains("claude") {
                (0.750, 0.0140, 16.0, 0.145, false)
            } else if low.contains("pro") || low.contains("high") || low.contains("o3") {
                (0.550, 0.0110, 16.5, 0.115, false)
            } else {
                // Unknown brand-new model: clean global median prior, zero manual maintenance!
                (0.450, 0.0090, 15.0, 0.095, false)
            };

        let pre_u = (prefill_bp * UBP_PER_BP as f64).round() as i64;
        let dec_u = (decode_bps * UBP_PER_BP as f64).round() as i64;
        let dt_ds = (mean_dt * 10.0_f64).round() as u64;
        let kap_u = (kappa_bp_per_ktok * UBP_PER_BP as f64).round() as i64;
        let init_n = if seeded { 4u64 } else { 2u64 };

        Self {
            model: model.to_string(),
            short_name: auto_short_model_name(model),
            pool,
            prior_weight: init_n,
            prior_prefill_ubp: pre_u,
            prior_decode_ubp_per_s: dec_u,
            prior_dt_ds: dt_ds,
            by_origin: HashMap::new(),
            step_count: 0,
            sum_prefill_ubp: 0,
            sum_decode_ubp_per_s: 0,
            sum_dt_ds: 0,
            prefill_ubp: pre_u,
            decode_ubp_per_s: dec_u,
            mean_dt_ds: dt_ds,
            kappa_ubp_per_ktok: kap_u,
            kappa_weight: if seeded { 4 } else { 1 },
            status: if seeded {
                "locked".to_string()
            } else {
                "calibrating".to_string()
            },
            abs_residual_sum_ubp: 0,
            residual_samples: 0,
        }
    }

    /// Bit-exact fixed-point prediction of total step cost (in ubp) given elapsed deciseconds
    #[inline]
    pub fn predict_step_ubp(&self, elapsed_ds: u32) -> i64 {
        let decode_part = (self.decode_ubp_per_s * (elapsed_ds as i64)) / 10;
        (self.prefill_ubp + decode_part).max(1)
    }

    /// Estimate bp from token counts using current online-calibrated kappa
    #[inline]
    pub fn estimate_ubp_from_tokens(&self, equiv_out_tokens: u64) -> i64 {
        ((self.kappa_ubp_per_ktok as i128 * equiv_out_tokens as i128) / 1000) as i64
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

    /// Deterministic fixed-point online observation update keyed by origin (P1-06 + P2-12)
    pub fn observe_step_for_origin(
        &mut self,
        origin: &str,
        actual_ubp: i64,
        elapsed_ds: u32,
        prefill_share_permille: i64,
    ) {
        let pred = self.predict_step_ubp(elapsed_ds);
        let err = (actual_ubp - pred).unsigned_abs();
        self.abs_residual_sum_ubp = self.abs_residual_sum_ubp.saturating_add(err);
        self.residual_samples = self.residual_samples.saturating_add(1);

        let dt_ds = (elapsed_ds as u64).clamp(15, 900);
        let share = prefill_share_permille.clamp(150, 920);
        let pre_obs = (actual_ubp * share) / 1000;
        let dec_obs_total = (actual_ubp - pre_obs).max(0);
        let dec_obs_per_s = (dec_obs_total * 10) / (dt_ds as i64).max(1);

        let entry = self.by_origin.entry(origin.to_string()).or_default();
        entry.step_count = entry.step_count.saturating_add(1);
        entry.sum_prefill_ubp = entry.sum_prefill_ubp.saturating_add(pre_obs);
        entry.sum_decode_ubp_per_s = entry.sum_decode_ubp_per_s.saturating_add(dec_obs_per_s);
        entry.sum_dt_ds = entry.sum_dt_ds.saturating_add(dt_ds);
        self.recompute_means();
    }

    /// True join-semilattice CRDT merge (commutative, associative, AND idempotent!)
    pub fn merge_origin_crdt(&mut self, origin: &str, remote: OriginFitStats) {
        let entry = self.by_origin.entry(origin.to_string()).or_default();
        if remote > *entry {
            *entry = remote;
        }
        self.recompute_means();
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

        self.prefill_ubp = ((tot_pre / tot_n) as i64).clamp(10, 50_000);
        self.decode_ubp_per_s = ((tot_dec / tot_n) as i64).clamp(1, 5_000);
        self.mean_dt_ds = ((tot_dt / tot_n as u128) as u64).clamp(15, 900);
        if self.step_count >= 5 && self.status == "calibrating" && self.kappa_weight >= 3 {
            self.status = "locked".to_string();
        }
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
        .split(|c: char| c == '-' || c == '_' || c == '/' || c == ':')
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

/// Multi-machine Causal-Complete Window Consensus Fitter
#[derive(Clone, Debug, PartialEq)]
pub struct ConsensusFitter {
    pub profiles: HashMap<String, ModelFitProfile>,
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
        pool: PoolCode,
        actual_ubp: i64,
        elapsed_ds: u32,
        prefill_share_permille: i64,
    ) -> i64 {
        let (residual, b) = {
            let prof = self.get_or_create(model, pool);
            let pred = prof.predict_step_ubp(elapsed_ds);
            let residual = actual_ubp - pred;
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
            prof.observe_step_for_origin(origin, actual_ubp, elapsed_ds, prefill_share_permille);
            (residual, b)
        };
        self.residual_hist[b] += 1;
        residual
    }

    /// Reconcile a causal-complete multi-machine anchor interval `[t1, t2]`:
    /// - Input `model_ktok`: summed equiv_out_tokens / 1000 across ALL linked nodes in `[t1, t2]`
    /// - Input `delta_server_ubp`: official server quota drop in ubp (`>= 0`)
    /// Returns `(cloud_delta_ubp, calibrated_clean)`:
    /// - Uses Huber dirty-window gate to separate unlinked cloud burn from local+peer calibration!
    /// - Supports both 1D single-model clean windows AND multi-model concurrent Kaczmarz/RLS updates!
    pub fn reconcile_causal_window(
        &mut self,
        pool: PoolCode,
        model_ktok: &HashMap<String, f64>,
        delta_server_ubp: i64,
    ) -> (i64, bool) {
        if delta_server_ubp <= 0 {
            return (0, false);
        }
        let mut pred_total_ubp = 0.0f64;
        let mut norm_sq = 0.0f64;
        let mut models: Vec<_> = model_ktok.iter().collect();
        models.sort_by_key(|(name, _)| *name);
        for (m, &ktok) in models {
            if ktok <= 0.0 {
                continue;
            }
            let prof = self.get_or_create(m, pool);
            pred_total_ubp += (prof.kappa_ubp_per_ktok as f64) * ktok;
            norm_sq += ktok * ktok;
        }

        // Pure cloud activity (zero linked node tokens)
        if norm_sq < 1e-6 {
            return (delta_server_ubp, false);
        }

        let err_ubp = delta_server_ubp as f64 - pred_total_ubp;
        // Huber dirty-window gate: if server dropped > 1.8x predicted AND excess > 0.35% (35_000 ubp),
        // an unlinked cloud/web device burned quota during this interval -> isolate cloud delta & do NOT corrupt kappa!
        let has_calibrating = model_ktok.keys().any(|m| {
            self.profiles
                .get(m)
                .map(|p| p.status == "calibrating")
                .unwrap_or(true)
        });

        if !has_calibrating
            && err_ubp > 35_000.0
            && (delta_server_ubp as f64) > pred_total_ubp * 1.85
        {
            self.dirty_windows_rejected += 1;
            return (err_ubp.round() as i64, false);
        }

        // Clean window (or new calibrating model): damped Kaczmarz / RLS projection update!
        // Works seamlessly whether 1 model OR multiple concurrent models ran across N machines!
        let damping = 0.35f64;
        let reg = 0.5f64;
        for (m, &ktok) in model_ktok {
            if ktok <= 0.01 {
                continue;
            }
            let prof = self.get_or_create(m, pool);
            let step = damping * err_ubp * ktok / (norm_sq + reg);
            let next_k = (prof.kappa_ubp_per_ktok as f64 + step).clamp(15.0, 2500.0);
            prof.kappa_ubp_per_ktok = next_k.round() as i64;
            prof.kappa_weight = (prof.kappa_weight + 1).min(64);
            if prof.kappa_weight >= 2 {
                prof.status = "locked".to_string();
            }
        }
        self.consensus_updates += 1;
        let cloud_residual = (delta_server_ubp as f64 - pred_total_ubp).max(0.0);
        // Minor calibration residual is not flagged as cloud burn unless significant (> 0.15%)
        let cloud_out = if cloud_residual > 15_000.0 {
            cloud_residual.round() as i64
        } else {
            0
        };
        (cloud_out, true)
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
        for _ in 0..8 {
            fitter.reconcile_causal_window(PoolCode::Codex, &map, 20_000);
        }
        let k = fitter.profiles["gpt-7.0-nova"].kappa_ubp_per_ktok;
        assert!((k - 200).abs() <= 15, "Expected kappa ~200, got {}", k);
        assert_eq!(fitter.profiles["gpt-7.0-nova"].status, "locked");
    }

    #[test]
    fn equal_count_same_origin_is_a_total_order() {
        let stats = |pre, dec| OriginFitStats {
            step_count: 2,
            sum_prefill_ubp: pre,
            sum_decode_ubp_per_s: dec,
            sum_dt_ds: 90,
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
