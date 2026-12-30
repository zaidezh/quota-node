//! Local AGY pricing only. No derived coefficient enters the curve CRDT.
use crate::codec::PoolCode;
use crate::fitting::{
    ConsensusFitter, ModelFitProfile, MAX_KAPPA_UBP_PER_KTOK, MIN_KAPPA_UBP_PER_KTOK,
};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Arc;

#[derive(Debug, PartialEq)]
struct Sample {
    x: BTreeMap<String, f64>,
    drop: f64,
}

#[derive(Clone, Default, Debug, PartialEq)]
pub(crate) struct RobustFit {
    rows: VecDeque<Arc<Sample>>,
    prices: BTreeMap<String, i64>,
    pub validation: crate::fitting::AnchorValidationStats,
}

pub(crate) struct Price {
    pub kappa: i64,
    pub source: &'static str,
    pub confidence: &'static str,
    pub quarantined: bool,
}

impl ConsensusFitter {
    pub(crate) fn price(&self, p: &ModelFitProfile, local: &str) -> Price {
        let raw = p.kappa_ubp_per_ktok;
        let legacy = Price {
            kappa: raw,
            source: "consensus",
            confidence: if p.clean_solo_windows >= 3 {
                "high"
            } else {
                "low"
            },
            quarantined: false,
        };
        if p.pool == PoolCode::Codex {
            return legacy;
        }
        let fit = &self.robust[p.pool as usize];
        let prior = ModelFitProfile::prior_price(&p.model, p.pool);
        let estimate = fit.prices.get(&p.model).copied();
        let baseline = estimate.unwrap_or(prior);
        let remote = p.calibration_provisional
            && !p.by_origin.get(local).is_some_and(|s| {
                s.calibrated_until_ts_ds == p.calibrated_until_ts_ds
                    && s.kappa_ubp_per_ktok == raw
                    && s.kappa_weight > 0
            });
        // Keep the quarantine visible after a local raw step has inherited
        // the bad curve. A single solo update does not erase peer provenance.
        let quarantined = p.by_origin.iter().any(|(origin, s)| {
            origin != local
                && s.calibration_provisional
                && s.kappa_weight > 0
                && (s.kappa_ubp_per_ktok > 2 * baseline || s.kappa_ubp_per_ktok * 2 < baseline)
        }) || (remote && (raw > 2 * baseline || raw * 2 < baseline));
        if let Some(kappa) = estimate {
            return Price {
                kappa,
                source: "huber_ridge",
                confidence: if p.clean_solo_windows >= 3 && fit.rows.len() >= 12 {
                    "high"
                } else {
                    "medium"
                },
                quarantined,
            };
        }
        // A new remote snapshot must never set the cold-start baseline. Keep
        // bounded locally settled prices until enough rows identify this model.
        if remote
            || (quarantined && (raw > 2 * prior || raw * 2 < prior))
            || (p.kappa_weight > 1 && p.clean_solo_windows == 0 && raw > 2 * prior)
        {
            return Price {
                kappa: prior,
                source: "prior",
                confidence: "low",
                quarantined,
            };
        }
        legacy
    }
}

impl RobustFit {
    // Only settled, same-cycle AGY intervals reach this point. Keep sparse
    // columns so the cost depends on active models, not the global dictionary.
    pub(crate) fn observe(
        &mut self,
        pool: PoolCode,
        x: &HashMap<String, f64>,
        drop: i64,
        profiles: &HashMap<String, ModelFitProfile>,
    ) {
        if drop <= 0
            || x.is_empty()
            || x.len() > 64
            || x.values().any(|v| !v.is_finite() || *v < 0.)
        {
            return;
        }
        let x: BTreeMap<_, _> = x
            .iter()
            .filter(|(_, v)| **v > 0.)
            .map(|(k, v)| (k.clone(), *v))
            .collect();
        let total = x.values().sum::<f64>();
        if total < 0.25 || drop as f64 / total > MAX_KAPPA_UBP_PER_KTOK as f64 {
            return;
        }
        if self.rows.len() == 48 {
            self.rows.pop_front();
        }
        self.rows.push_back(Arc::new(Sample {
            x,
            drop: drop as f64,
        }));
        let mut columns: BTreeMap<&str, Vec<(usize, f64)>> = BTreeMap::new();
        for (i, row) in self.rows.iter().enumerate() {
            for (name, x) in &row.x {
                columns.entry(name).or_default().push((i, *x));
            }
        }
        let mut residual: Vec<_> = self.rows.iter().map(|r| r.drop).collect();
        let mut params = Vec::new();
        for (name, entries) in columns {
            let prior = ModelFitProfile::prior_price(name, pool) as f64;
            for &(i, x) in &entries {
                residual[i] -= prior * x;
            }
            let solo = profiles.get(name).map_or(0, |p| p.clean_solo_windows);
            let lambda = match solo {
                0 => 40_000.,
                1..=2 => 10_000.,
                _ => 1_000.,
            };
            params.push((name, entries, prior, lambda, prior));
        }
        // Huber IRLS (0.10 percentage point), nonnegative ridge coordinate
        // descent. Rebuild from the prior to make eviction/replay deterministic.
        for _ in 0..6 {
            let weights: Vec<_> = residual
                .iter()
                .map(|e| 10_000. / e.abs().max(10_000.))
                .collect();
            for _ in 0..6 {
                for (_, entries, prior, lambda, k) in &mut params {
                    let mut numerator = *lambda * *prior;
                    let mut denominator = *lambda;
                    for &(i, x) in entries.iter() {
                        numerator += weights[i] * x * (residual[i] + x * *k);
                        denominator += weights[i] * x * x;
                    }
                    let next = (numerator / denominator)
                        .clamp(MIN_KAPPA_UBP_PER_KTOK as f64, MAX_KAPPA_UBP_PER_KTOK as f64);
                    for &(i, x) in entries.iter() {
                        residual[i] += x * (*k - next);
                    }
                    *k = next;
                }
            }
        }
        self.prices = params
            .into_iter()
            .filter(|(_, entries, ..)| entries.len() >= 3)
            .map(|(name, _, _, _, k)| (name.to_owned(), k.round() as i64))
            .collect();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const MODEL: &str = "gemini-4-neon-high";
    fn fit(solo: u64, target: i64, outlier: bool) -> i64 {
        let mut p = ModelFitProfile::from_prior(MODEL, PoolCode::Gemini);
        p.clean_solo_windows = solo;
        let profiles = HashMap::from([(MODEL.to_owned(), p)]);
        let mut f = RobustFit::default();
        let x = HashMap::from([(MODEL.to_owned(), 100.)]);
        for _ in 0..12 {
            f.observe(PoolCode::Gemini, &x, target, &profiles);
        }
        if outlier {
            f.observe(PoolCode::Gemini, &x, 1_000_000, &profiles);
        }
        f.prices[MODEL]
    }
    #[test]
    fn huber_limits_large_residuals() {
        let normal = fit(5, 8000, false);
        assert!((normal - 80).abs() <= 1);
        assert!((fit(5, 8000, true) - normal).abs() <= 10);
    }
    #[test]
    fn no_solo_shrinks_to_prior_and_lower_bound_is_positive() {
        assert!(fit(0, 5000, false) > fit(5, 5000, false));
        assert_eq!(fit(5, 1, false), MIN_KAPPA_UBP_PER_KTOK);
    }
    #[test]
    fn dirty_cloud_burn_does_not_train_local_fit() {
        let mut f = ConsensusFitter::default();
        let x = HashMap::from([(MODEL.to_owned(), 100.)]);
        for i in 1..=2 {
            f.reconcile_causal_window(PoolCode::Gemini, &x, 200_000, i, "local", false);
        }
        assert!(f.robust[1].rows.is_empty());
        assert_eq!(f.dirty_windows_rejected, 2);
    }

    #[test]
    fn replacement_undo_restores_independent_training_history() {
        let mut f = ConsensusFitter::default();
        let x = HashMap::from([(MODEL.to_owned(), 100.)]);
        for i in 1..=3 {
            let old = f.robust[1].clone();
            let (_, rollback) =
                f.reconcile_causal_window(PoolCode::Gemini, &x, 8000, i, "local", false);
            assert_ne!(old, f.robust[1]);
            rollback.restore(&mut f, PoolCode::Gemini, "local", i);
            assert_eq!(old, f.robust[1]);
            f.reconcile_causal_window(PoolCode::Gemini, &x, 8000, i, "local", false);
        }
        assert_eq!(f.price(&f.profiles[MODEL], "local").source, "huber_ridge");
    }
}
