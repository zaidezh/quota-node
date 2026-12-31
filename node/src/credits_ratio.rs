//! Empirical Codex pricing. Only the winning anchor timeline and durable
//! debits are evidence. Never persist a derived rate or train the fitter here.
use crate::codec::{ColumnarDebitRecord, PoolCode};
use crate::fitting::{ConsensusFitter, ModelFitProfile, UBP_PER_PCT};
use crate::state::{
    credits_x100, skew_end_ds, CalibrationRebuild, CodexCreditsFloor, NodeState,
    ProjectedCalibration,
};
use crate::storage::{AnchorRecord, AppendOnlyStore};
use serde::Serialize;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};

const HISTORY: usize = 64;
const LEDGER: usize = 24;

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub(crate) struct CreditsRatioState {
    pub status: &'static str,
    pub cr_per_1pct: Option<f64>,
    pub cr_per_1m_equiv_out: Option<f64>,
    pub equivalent_pct_remaining: Option<f64>,
    dispersion_pct: Option<f64>,
    clean_windows: usize,
    rejected_windows: usize,
    total_clean_cr: f64,
    total_clean_equiv_out_tokens: u64,
    recent_windows: VecDeque<Window>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
struct Window {
    start_ts: f64,
    end_ts: f64,
    delta_cr: f64,
    est_pct: f64,
    accepted: bool,
    start_ds: i64,
    end_ds: i64,
    delta_cr_x100: i64,
    equiv_out_tokens: u64,
    est_ubp: i64,
    implied_cr_per_1pct: Option<f64>,
    implied_cr_per_1m_equiv_out: Option<f64>,
    reject_reason: Option<&'static str>,
}

fn same_credit_cycle(base_reset: i64, curr_reset: i64) -> bool {
    base_reset == curr_reset
        || (base_reset > 0 && curr_reset > 0 && base_reset.abs_diff(curr_reset) <= 60)
}

fn cents(x: f64) -> f64 {
    (x * 100.).round() / 100.
}

impl Window {
    fn opening(start: i64, end: i64, prev: &AnchorRecord, curr: &AnchorRecord, drop: i64) -> Self {
        let reject_reason = if prev.rem_pct > 0.05
            || curr.rem_pct > 0.05
            || !same_credit_cycle(prev.reset_ts_sec, curr.reset_ts_sec)
        {
            Some("rollover_overlap")
        } else if end <= start || end.saturating_sub(start) > 216_000 {
            Some("invalid_span")
        } else if drop < 500 {
            Some("tiny_drop")
        } else if !prev.credits.is_some_and(|c| c.is_finite() && c >= 0.) {
            // The floor can span a missing poll, but the token interval cannot.
            Some("missing_balance")
        } else {
            None
        };
        Self {
            start_ds: start,
            end_ds: end,
            delta_cr_x100: drop,
            reject_reason,
            ..Self::default()
        }
    }

    fn add(&mut self, d: &ColumnarDebitRecord, kappa: Option<i64>) {
        // Reprice every row with one projected fit. actual_ubp may encode a
        // different sender's or arrival-time fit. Keep the fitter's per-row
        // integer truncation, including across archive block boundaries.
        let cost = kappa.map_or_else(
            || d.actual_ubp.max(0),
            |k| ModelFitProfile::estimate_with_kappa(k, d.equiv_out_tokens),
        );
        self.est_ubp = self.est_ubp.saturating_add(cost.max(0));
        self.equiv_out_tokens = self.equiv_out_tokens.saturating_add(d.equiv_out_tokens);
    }

    fn qualify(&mut self) -> Option<Sample> {
        self.start_ts = self.start_ds as f64 / 10.;
        self.end_ts = self.end_ds as f64 / 10.;
        self.delta_cr = self.delta_cr_x100 as f64 / 100.;
        self.est_pct = (self.est_ubp as f64 * 10_000. / UBP_PER_PCT as f64).round() / 10_000.;
        if self.reject_reason.is_some() {
            return None;
        }
        let cr = self.delta_cr;
        self.reject_reason = if self.equiv_out_tokens == 0 {
            Some("unlinked_only")
        } else if self.equiv_out_tokens < 5000 || self.est_ubp < 1000 {
            Some("tiny_tokens")
        } else {
            let token = cr / (self.equiv_out_tokens as f64 / 1_000_000.);
            let quota = cr / (self.est_ubp as f64 / UBP_PER_PCT as f64);
            self.implied_cr_per_1pct = Some(cents(quota));
            self.implied_cr_per_1m_equiv_out = Some(cents(token));
            if (5.0..=50_000.).contains(&token) && (10.0..=50_000.).contains(&quota) {
                self.accepted = true;
                return Some(Sample {
                    quota,
                    token,
                    weight: self.delta_cr_x100 as u128,
                    tokens: self.equiv_out_tokens,
                });
            }
            Some("implausible_ratio")
        };
        None
    }
}

struct Sample {
    quota: f64,
    token: f64,
    weight: u128,
    tokens: u64,
}

// Exact half-weight ties use the midpoint of the median interval.
fn median(values: &mut [(f64, u128)]) -> f64 {
    values.sort_by(|a, b| a.0.total_cmp(&b.0));
    let total: u128 = values.iter().map(|v| v.1).sum();
    let mut sum = 0;
    for (i, &(x, w)) in values.iter().enumerate() {
        sum += w;
        if 2 * sum == total {
            return (x + values[i + 1].0) / 2.;
        }
        if 2 * sum > total {
            return x;
        }
    }
    unreachable!("nonempty positive weights")
}

fn robust(samples: &VecDeque<Sample>, rate: impl Fn(&Sample) -> f64) -> (f64, f64) {
    let mut values: Vec<_> = samples.iter().map(|s| (rate(s), s.weight)).collect();
    let center = median(&mut values);
    let mut residuals: Vec<_> = values
        .iter()
        .map(|&(x, w)| ((x - center).abs(), w))
        .collect();
    let mad = median(&mut residuals);
    // A hidden charge increases its own weight. A single majority-weight
    // spike can even give zero MAD. Require support by count as well when
    // three or more observations exist.
    let middle = values.len() / 2;
    let typical = (values[middle].0 + values[(values.len() - 1) / 2].0) / 2.;
    let radius = (3. * mad).clamp(0.05 * center, 0.35 * center);
    let mut sum = 0.;
    let mut weight = 0.;
    for &(x, w) in &values {
        if (x - center).abs() <= radius
            && (values.len() < 3 || (x - typical).abs() <= 0.4 * typical)
        {
            sum += x * w as f64;
            weight += w as f64;
        }
    }
    let estimate = if weight > 0. { sum / weight } else { typical };
    // The count guard can move the estimate away from a hijacked center.
    // Measure both kinds of support at the rate we actually publish.
    for (r, &(x, w)) in residuals.iter_mut().zip(&values) {
        *r = ((x - estimate).abs(), w);
    }
    let weighted = median(&mut residuals);
    let unweighted = (residuals[middle].0 + residuals[(values.len() - 1) / 2].0) / 2.;
    (estimate, 100. * weighted.max(unweighted) / estimate)
}

impl CreditsRatioState {
    fn summarize(windows: impl IntoIterator<Item = Window>) -> Self {
        let mut result = Self {
            status: "unobserved",
            ..Self::default()
        };
        let mut clean = VecDeque::new();
        for mut w in windows {
            if let Some(s) = w.qualify() {
                if clean.len() == HISTORY {
                    clean.pop_front();
                }
                clean.push_back(s);
            } else {
                result.rejected_windows += 1;
            }
            if result.recent_windows.len() == LEDGER {
                result.recent_windows.pop_front();
            }
            result.recent_windows.push_back(w);
        }
        if clean.is_empty() {
            return result;
        }
        let (quota, q_disp) = robust(&clean, |s| s.quota);
        let (token, t_disp) = robust(&clean, |s| s.token);
        let dispersion = q_disp.max(t_disp);
        let total: u128 = clean.iter().map(|s| s.weight).sum();
        result.clean_windows = clean.len();
        result.total_clean_cr = total as f64 / 100.;
        result.total_clean_equiv_out_tokens =
            clean.iter().fold(0u64, |n, s| n.saturating_add(s.tokens));
        result.cr_per_1pct = Some(cents(quota));
        result.cr_per_1m_equiv_out = Some(cents(token));
        result.dispersion_pct = Some((dispersion * 10.).round() / 10.);
        result.status = if clean.len() < 3 || total < 5000 {
            "calibrating"
        } else if dispersion <= 20. {
            "verified"
        } else {
            "noisy"
        };
        result
    }
}

// This cache belongs to the credit accumulator. Recovery and late-winner
// replay reconstruct it through the same anchor path. Unlike rolling rates,
// its last drop survives 24h pruning. Only materialize on a visible read.
#[derive(Default)]
pub(crate) struct RatioCache {
    last_drop: Option<i64>,
    prior_drop: Option<i64>,
    cached: Mutex<Option<Box<Snapshot>>>,
    // Each replay gets a distinct identity, even at the same last_drop.
    revision: Arc<()>,
    rebuilding: Arc<tokio::sync::Mutex<()>>,
}

struct Snapshot {
    through: Option<i64>,
    next_drop: Option<i64>,
    kappas: HashMap<u16, Option<i64>>,
    state: CreditsRatioState,
}

fn profile<'a>(node: &NodeState, fit: &'a ConsensusFitter, id: u16) -> Option<&'a ModelFitProfile> {
    fit.profiles.get(node.interner.model_name(id)?)
}

impl RatioCache {
    // RatioInputs reads winners only through the last drop. A later vote
    // cannot change that prefix. Existing debit, projection and fit checks
    // still apply to both published and in-flight snapshots.
    pub(crate) fn reuse_prefix(&mut self, previous: &mut Self, corrected: i64) {
        if self.last_drop.is_some_and(|t| t < corrected)
            && self.last_drop == previous.last_drop
            && self.prior_drop == previous.prior_drop
        {
            std::mem::swap(self, previous);
        }
    }

    pub fn checkpoint(&self) -> Self {
        Self {
            last_drop: self.last_drop,
            prior_drop: self.prior_drop,
            ..Self::default()
        }
    }

    pub fn drop_at(&mut self, tick: i64) {
        Arc::make_mut(&mut self.revision);
        self.prior_drop = self.last_drop.replace(tick);
        *self.cached.get_mut().unwrap() = None;
    }

    pub fn replace_tick(&mut self, tick: i64) {
        if self.last_drop == Some(tick) {
            Arc::make_mut(&mut self.revision);
            self.last_drop = self.prior_drop;
            *self.cached.get_mut().unwrap() = None;
        }
    }

    pub fn observe_debit(&mut self, d: &ColumnarDebitRecord) {
        if d.pool == PoolCode::Codex && self.last_drop.is_some_and(|end| d.ts_ds < end) {
            Arc::make_mut(&mut self.revision);
        }
        let slot = self.cached.get_mut().unwrap();
        if d.pool == PoolCode::Codex
            && slot
                .as_ref()
                .and_then(|s| s.through)
                .is_some_and(|end| d.ts_ds < end)
        {
            *slot = None;
        }
    }

    pub(crate) fn cached_summary(&self) -> serde_json::Value {
        // A telemetry reader may be rebuilding from archives. Never queue behind it.
        let cache = self.cached.try_lock().ok();
        let mut empty = CreditsRatioState::summarize([]);
        if self.last_drop.is_some() {
            empty.status = "uncached";
        }
        let s = cache
            .as_deref()
            .and_then(Option::as_ref)
            .map_or(&empty, |c| &c.state);
        serde_json::json!({
            "status": s.status, "cr_per_1pct": s.cr_per_1pct,
            "dispersion_pct": s.dispersion_pct, "clean_windows": s.clean_windows,
            "rejected_windows": s.rejected_windows
        })
    }

    fn current(
        &self,
        node: &NodeState,
        fit: &ConsensusFitter,
        now: f64,
    ) -> Option<CreditsRatioState> {
        let Some(last) = self.last_drop else {
            return Some(CreditsRatioState::summarize([]));
        };
        if node.needs_projection(now) {
            return None;
        }
        let end = last.min(skew_end_ds(now));
        let cache = self.cached.lock().unwrap();
        cache
            .as_ref()
            .filter(|s| s.matches(node, fit, end))
            .map(|s| s.state.clone())
    }

    pub(crate) fn has_drop(&self) -> bool {
        self.last_drop.is_some()
    }

    pub(crate) fn capture(
        &self,
        node: &NodeState,
        fit: &ConsensusFitter,
        now: f64,
    ) -> Option<Rebuild> {
        let guard = self.rebuilding.clone().try_lock_owned().ok()?;
        let deferred = node.needs_projection(now);
        if !deferred && self.current(node, fit, now).is_some() {
            return None;
        }
        Some(Rebuild {
            revision: self.revision.clone(),
            guard,
            archive_dir: node.store.archive_dir.clone(),
            calibration: deferred.then(|| CalibrationRebuild::capture(node, fit, now)),
            ratio: self
                .last_drop
                .map(|last| RatioInputs::capture(node, fit, last.min(skew_end_ds(now)), last)),
        })
    }

    pub(crate) fn publish(
        &self,
        node: &NodeState,
        fit: &ConsensusFitter,
        now: f64,
        output: Rebuilt,
    ) {
        if let Some(snapshot) = output.snapshot {
            if Arc::ptr_eq(&self.revision, &output.revision)
                && !node.needs_projection(now)
                && snapshot.matches(node, fit, skew_end_ds(now))
            {
                *self.cached.lock().unwrap() = Some(Box::new(snapshot));
            }
        }
    }

    pub fn snapshot(
        &self,
        node: &NodeState,
        fit: &ConsensusFitter,
        now: f64,
        balance: Option<f64>,
    ) -> CreditsRatioState {
        let Some(mut result) = self.current(node, fit, now) else {
            return CreditsRatioState {
                status: "uncached",
                ..Default::default()
            };
        };
        result.equivalent_pct_remaining = balance
            .filter(|c| c.is_finite() && *c >= 0.)
            .zip(result.cr_per_1pct)
            .map(|(c, r)| cents(c / r))
            .filter(|x| x.is_finite());
        result
    }
}

// A flat poll may move the opening only until the first settlement.
// Keep the last matching poll separately for the next burst after idle.
struct Segment {
    reset_ts_sec: i64,
    start: i64,
    balance: i64,
    last_drop: Option<(i64, i64)>,
}

impl Segment {
    fn flush(self, windows: &mut Vec<Window>, minimum: i64) {
        if let Some((end, balance)) = self.last_drop {
            let drop = self.balance - balance;
            if drop >= minimum && end > self.start {
                windows.push(Window {
                    start_ds: self.start,
                    end_ds: end,
                    delta_cr_x100: drop,
                    reject_reason: (drop < 500).then_some("tiny_drop"),
                    ..Window::default()
                });
            }
        }
    }
}

fn coalesce<'a>(winners: impl Iterator<Item = (i64, &'a AnchorRecord)>) -> Vec<Window> {
    let mut floor: Option<CodexCreditsFloor> = None;
    let mut previous: Option<(i64, &AnchorRecord)> = None;
    let mut matching = None;
    let mut open: Option<Segment> = None;
    let mut windows = Vec::new();
    for (tick, a) in winners {
        let before = floor.map(|f| f.balance_x100);
        let drop = CodexCreditsFloor::observe(&mut floor, tick, a.credits);
        let balance = floor.map(|f| f.balance_x100);
        let raw = credits_x100(a.credits);
        let valid = a.rem_pct <= 0.05 && raw.is_some();
        let top_up = balance > before;
        let prev = previous.replace((tick, a));
        let rollover = prev.is_some_and(|(_, p)| {
            p.rem_pct > 0.05
                || a.rem_pct > 0.05
                || !same_credit_cycle(
                    open.as_ref().map_or(p.reset_ts_sec, |s| s.reset_ts_sec),
                    a.reset_ts_sec,
                )
        });
        let gap = prev.is_some_and(|(t, _)| tick.saturating_sub(t) > 216_000);
        let idle = open
            .as_ref()
            .and_then(|s| s.last_drop)
            .is_some_and(|(t, _)| tick.saturating_sub(t) > 1800);
        let broken = !valid || rollover || gap || top_up;
        if broken || idle {
            if let Some(s) = open.take() {
                s.flush(&mut windows, if idle { 1 } else { 1500 });
            }
            if !broken {
                open = matching.take();
            } else {
                matching = None;
            }
        }
        if drop > 0 {
            if let Some(s) = &mut open {
                let low = balance.unwrap();
                s.last_drop = Some((tick, low));
                let span = tick.saturating_sub(s.start);
                let accumulated = s.balance - low;
                if (span >= 1800 && accumulated >= 5000) || (span >= 600 && accumulated >= 25_000) {
                    open.take().unwrap().flush(&mut windows, 1);
                }
            } else if let Some((start, p)) = prev {
                let mut w = Window::opening(start, tick, p, a, drop);
                if rollover {
                    w.reject_reason = Some("rollover_overlap");
                } else {
                    w.reject_reason.get_or_insert("missing_balance");
                }
                windows.push(w);
            }
        }
        if valid && (raw == balance || top_up) {
            let fresh = || Segment {
                reset_ts_sec: a.reset_ts_sec,
                start: tick,
                balance: balance.unwrap(),
                last_drop: None,
            };
            matching = Some(fresh());
            match &mut open {
                None => open = Some(fresh()),
                // Advance the token interval on a plateau, retaining the cycle baseline.
                Some(s) if s.last_drop.is_none() => {
                    s.start = tick;
                    s.balance = balance.unwrap();
                }
                _ => {}
            }
        }
    }
    if let Some(s) = open {
        s.flush(&mut windows, 1);
    }
    windows
}

impl Snapshot {
    fn matches(&self, node: &NodeState, fit: &ConsensusFitter, end: i64) -> bool {
        self.through.is_none_or(|t| t <= end)
            && self.next_drop.is_none_or(|t| end < t)
            && self
                .kappas
                .iter()
                .all(|(&id, &k)| profile(node, fit, id).map(|p| p.kappa_ubp_per_ktok) == k)
    }
}

pub(crate) struct Rebuilt {
    revision: Arc<()>,
    snapshot: Option<Snapshot>,
    pub(crate) calibration: Option<Box<ProjectedCalibration>>,
    _guard: tokio::sync::OwnedMutexGuard<()>,
}

pub(crate) struct Rebuild {
    revision: Arc<()>,
    guard: tokio::sync::OwnedMutexGuard<()>,
    calibration: Option<CalibrationRebuild>,
    ratio: Option<RatioInputs>,
    archive_dir: std::path::PathBuf,
}

struct RatioInputs {
    windows: Vec<Window>,
    through: Option<i64>,
    next_drop: Option<i64>,
    rates: HashMap<u16, i64>,
    wal: Vec<ColumnarDebitRecord>,
    blocks: Vec<crate::storage::ArchiveBlockInfo>,
}

impl Rebuild {
    pub(crate) fn run(mut self) -> Result<Rebuilt, String> {
        let calibration = if let Some(job) = self.calibration {
            let (view, interner) = job.run(&self.archive_dir)?;
            if let Some(ratio) = &mut self.ratio {
                ratio.rates = view.rates(&interner);
            }
            Some(view)
        } else {
            None
        };
        Ok(Rebuilt {
            revision: self.revision,
            _guard: self.guard,
            calibration,
            snapshot: self
                .ratio
                .map(|ratio| ratio.run(&self.archive_dir))
                .transpose()?,
        })
    }
}

impl RatioInputs {
    fn capture(node: &NodeState, fit: &ConsensusFitter, end: i64, last: i64) -> Self {
        let winners = node.credit_winners(last);
        // A non-dropping future poll must neither change the price nor
        // invalidate a trailing burst. Bound both passes by actual drops.
        let (windows, through, next_drop) = if end >= last {
            (coalesce(winners), Some(last), None)
        } else {
            let mut floor = None;
            let mut through = None;
            let mut next = None;
            let mut visible = Vec::new();
            for (tick, a) in winners {
                if CodexCreditsFloor::observe(&mut floor, tick, a.credits) > 0 {
                    if tick > end {
                        next = Some(tick);
                        break;
                    }
                    through = Some(tick);
                }
                if tick <= end {
                    visible.push((tick, a));
                }
            }
            let prefix = visible.into_iter().take_while(|(t, _)| Some(*t) <= through);
            (coalesce(prefix), through, next)
        };
        let rates = node
            .interner
            .all_models()
            .into_iter()
            .filter_map(|(id, name)| fit.profiles.get(&name).map(|p| (id, p.kappa_ubp_per_ktok)))
            .collect();
        let start = windows.first().map_or(end, |w| w.start_ds);
        let wal = node
            .uncompacted_debits
            .iter()
            .filter(|d| d.pool == PoolCode::Codex && (start..end).contains(&d.ts_ds))
            .cloned()
            .collect();
        let blocks = node
            .store
            .metrics
            .archive_blocks
            .iter()
            .filter(|b| b.max_ts_ds >= start && b.min_ts_ds < end)
            .cloned()
            .collect();
        Self {
            windows,
            through,
            next_drop,
            rates,
            wal,
            blocks,
        }
    }

    fn run(self, archive_dir: &std::path::Path) -> Result<Snapshot, String> {
        let mut windows = self.windows;
        let mut kappas = HashMap::new();
        let spans: Vec<_> = windows
            .iter()
            .filter(|w| w.reject_reason.is_none())
            .map(|w| w.start_ds..w.end_ds)
            .collect();
        if let (Some(first), Some(last)) = (spans.first(), spans.last()) {
            let start = first.start;
            let end = last.end;
            let mut seen = HashSet::new();
            let mut visit = |d: &ColumnarDebitRecord| {
                if d.pool != PoolCode::Codex || !(start..end).contains(&d.ts_ds) {
                    return Ok(());
                }
                let i = windows.partition_point(|w| w.end_ds <= d.ts_ds);
                let w = &mut windows[i];
                if w.start_ds <= d.ts_ds
                    && w.reject_reason.is_none()
                    && seen.insert(d.event_ordinal)
                {
                    let p = self.rates.get(&d.model_id).copied();
                    kappas.insert(d.model_id, p);
                    w.add(d, p);
                }
                Ok(())
            };
            self.wal.iter().try_for_each(&mut visit)?;
            // Avoid reading intervening days of normal quota use. Each
            // overlapping block is decompressed at most once per rebuild.
            for block in &self.blocks {
                let i = spans.partition_point(|s| s.end <= block.min_ts_ds);
                if spans.get(i).is_some_and(|s| s.start <= block.max_ts_ds) {
                    AppendOnlyStore::read_archived_debits_in_range(
                        archive_dir,
                        std::slice::from_ref(block),
                        start..=end - 1,
                        &mut visit,
                    )?;
                }
            }
        }
        Ok(Snapshot {
            through: self.through,
            next_drop: self.next_drop,
            kappas,
            state: CreditsRatioState::summarize(windows),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::regression::reading;

    fn sample(drop: i64, tokens: u64, burn: i64) -> Window {
        Window {
            delta_cr_x100: drop,
            equiv_out_tokens: tokens,
            est_ubp: burn,
            ..Window::default()
        }
    }

    #[test]
    fn thresholds_and_nulls() {
        let empty = CreditsRatioState::summarize([]);
        assert_eq!(empty.status, "unobserved");
        assert_eq!(
            (
                empty.cr_per_1pct,
                empty.cr_per_1m_equiv_out,
                empty.dispersion_pct,
                empty.equivalent_pct_remaining
            ),
            (None, None, None, None)
        );
        let w = sample(5450, 100_000, 9909);
        for n in 1..=3 {
            let s = CreditsRatioState::summarize(vec![w.clone(); n]);
            assert_eq!(s.status, if n < 3 { "calibrating" } else { "verified" });
            assert_eq!(s.cr_per_1pct, Some(550.01));
            assert_eq!(s.cr_per_1m_equiv_out, Some(545.));
            assert_eq!(s.dispersion_pct, Some(0.));
        }
        let small = sample(500, 5000, 1000);
        assert_eq!(
            CreditsRatioState::summarize(vec![small.clone(); 9]).status,
            "calibrating"
        );
        assert_eq!(
            CreditsRatioState::summarize(vec![small; 10]).status,
            "verified"
        );
    }

    #[test]
    fn rejects_dirty_windows_before_estimation() {
        let a = reading(PoolCode::Codex, 1000., 0.05);
        let mut b = a.clone();
        for (end, drop, reason) in [
            (10, 500, "invalid_span"),
            (216_011, 500, "invalid_span"),
            (20, 499, "tiny_drop"),
        ] {
            assert_eq!(
                Window::opening(10, end, &a, &b, drop).reject_reason,
                Some(reason)
            );
        }
        assert_eq!(
            Window::opening(10, 216_010, &a, &b, 500).reject_reason,
            None
        );
        b.reset_ts_sec = 4000;
        assert_eq!(
            Window::opening(10, 20, &a, &b, 500).reject_reason,
            Some("rollover_overlap")
        );
        b.reset_ts_sec = 0;
        b.rem_pct = 0.051;
        assert_eq!(
            Window::opening(10, 20, &b, &a, 7583).reject_reason,
            Some("rollover_overlap")
        );
        let s = CreditsRatioState::summarize([
            sample(500, 0, 0),
            sample(500, 4999, 1000),
            sample(500, 5000, 999),
            sample(500, 2_000_000, 1000),
            sample(500, 5000, 100_000),
            sample(50_001, 5000, 1000),
            sample(50_001, 100_000, 1000),
        ]);
        assert_eq!(s.status, "unobserved");
        assert_eq!(s.rejected_windows, 7);
        assert_eq!(
            s.recent_windows
                .iter()
                .map(|w| w.reject_reason.unwrap())
                .collect::<Vec<_>>(),
            [
                "unlinked_only",
                "tiny_tokens",
                "tiny_tokens",
                "implausible_ratio",
                "implausible_ratio",
                "implausible_ratio",
                "implausible_ratio"
            ]
        );
    }

    #[test]
    fn spike_cannot_buy_a_majority_and_sustained_noise_is_visible() {
        let s =
            CreditsRatioState::summarize([5000, 5000, 15000].map(|cr| sample(cr, 100_000, 10_000)));
        assert_eq!(s.cr_per_1pct, Some(500.));
        assert_eq!(s.cr_per_1m_equiv_out, Some(500.));
        assert_eq!(s.dispersion_pct, Some(200.));
        assert_eq!(s.status, "noisy");
        let s = CreditsRatioState::summarize(
            [10000, 10000, 10000, 25000].map(|cr| sample(cr, 200_000, 20_000)),
        );
        assert_eq!(s.cr_per_1pct, Some(500.));
        assert_eq!(s.dispersion_pct, Some(0.));
        let s = CreditsRatioState::summarize(
            [50_000, 100_000, 200_000].map(|n| sample(5000, n, n as i64 / 10)),
        );
        assert_eq!(s.status, "noisy");
        assert_eq!(s.dispersion_pct, Some(50.));
    }

    #[test]
    fn dispersion_uses_both_kinds_of_support_at_the_published_rate() {
        for (weight, expected) in [(5000, 0.), (40000, 200.)] {
            let rates = [500., 500., 500., 1500.];
            let samples = rates
                .into_iter()
                .zip([10000, 10000, 10000, weight])
                .map(|(quota, weight)| Sample {
                    quota,
                    token: quota,
                    weight,
                    tokens: 0,
                })
                .collect();
            assert_eq!(robust(&samples, |s| s.quota), (500., expected));
        }
    }

    fn intervals(polls: &[(i64, f64)]) -> Vec<Window> {
        let anchors: Vec<_> = polls
            .iter()
            .map(|&(t, c)| {
                let mut a = reading(PoolCode::Codex, t as f64 / 10., 0.);
                a.credits = Some(c);
                (t, a)
            })
            .collect();
        coalesce(anchors.iter().map(|(t, a)| (*t, a)))
    }

    #[test]
    fn jitter_coalesces_and_idle_ends_at_last_drop() {
        let polls: Vec<_> = (0..=467).map(|i| (i * 40, 3000. - i as f64 * 6.)).collect();
        let windows = intervals(&polls);
        assert_eq!(windows.len(), 12);
        assert_eq!(windows[0].end_ds, 1680);
        assert_eq!(
            windows.iter().map(|w| w.delta_cr_x100).sum::<i64>(),
            280_200
        );
        let w = intervals(&[
            (0, 500.),
            (4000, 500.),
            (4100, 530.),
            (4200, 499.),
            (4900, 440.),
            (5000, 440.),
            (6801, 439.),
            (7000, 439.),
        ]);
        assert_eq!(w.len(), 2);
        assert_eq!(
            (w[0].start_ds, w[0].end_ds, w[0].delta_cr_x100),
            (4000, 4900, 6000)
        );
        assert_eq!(
            (w[1].start_ds, w[1].end_ds, w[1].reject_reason),
            (5000, 6801, Some("tiny_drop"))
        );
        let slow = intervals(&[(0, 500.), (1799, 450.), (1800, 449.), (1801, 440.)]);
        assert_eq!(slow[0].end_ds, 1800);
        assert_eq!(slow[1].start_ds, 1800);
        let fast = intervals(&[(0, 500.), (599, 250.), (600, 249.), (601, 245.)]);
        assert_eq!(fast[0].end_ds, 600);
        assert_eq!(fast[1].start_ds, 600);
    }

    #[test]
    fn diagnostics_never_waits_for_archive_rebuild() {
        let mut ratio = RatioCache::default();
        ratio.drop_at(100);
        let _rebuilding = ratio.cached.lock().unwrap();
        assert_eq!(ratio.cached_summary()["status"], "uncached");
    }

    #[test]
    fn credit_reset_jitter_uses_opening_baseline() {
        let windows = |resets: &[i64]| {
            let polls: Vec<_> = resets
                .iter()
                .enumerate()
                .map(|(i, &reset)| {
                    let mut a = reading(PoolCode::Codex, i as f64, 0.);
                    a.credits = Some(500. - i as f64 * 20.);
                    a.reset_ts_sec = reset;
                    (i as i64 * 10, a)
                })
                .collect();
            coalesce(polls.iter().map(|(t, a)| (*t, a)))
        };
        let mut w = windows(&[1000, 1060, 940, 1000]);
        assert_eq!(w.len(), 1);
        assert_eq!(w[0].delta_cr_x100, 6000);
        w[0].equiv_out_tokens = 100_000;
        w[0].est_ubp = UBP_PER_PCT;
        assert!(w[0].qualify().is_some());
        for resets in [
            &[1000, 1061][..],
            &[1000, 939],
            &[1000, 1030, 1060, 1090],
            &[0, 1],
            &[1, 0],
        ] {
            let w = windows(resets);
            assert_eq!(w.last().unwrap().reject_reason, Some("rollover_overlap"));
        }
    }

    #[test]
    fn breaks_flush_to_the_last_drop_and_isolate_spills() {
        let mut polls = Vec::new();
        for (tick, reset, balance) in [
            (0, 1, Some(500.)),
            (100, 1, Some(485.)),
            (110, 1, Some(485.)),
            (120, 62, Some(480.)),
            (140, 62, Some(460.)),
            (150, 62, None),
            (160, 62, Some(450.)),
            (216_161, 62, Some(440.)),
            (216_200, 62, Some(439.)),
        ] {
            let mut a = reading(PoolCode::Codex, tick as f64 / 10., 0.);
            a.credits = balance;
            a.reset_ts_sec = reset;
            polls.push((tick, a));
        }
        let w = coalesce(polls.iter().map(|(t, a)| (*t, a)));
        assert_eq!(w.len(), 6);
        assert_eq!((w[0].end_ds, w[0].delta_cr_x100), (100, 1500));
        assert_eq!(w[1].reject_reason, Some("rollover_overlap"));
        assert_eq!((w[2].start_ds, w[2].end_ds), (120, 140));
        assert_eq!(w[3].reject_reason, Some("missing_balance"));
        assert_eq!(w[4].reject_reason, Some("invalid_span"));
        assert_eq!(w[5].reject_reason, Some("tiny_drop"));
    }

    #[tokio::test]
    async fn future_drop_does_not_reopen_archives_between_visibility_changes() {
        use crate::regression::{compact, TestDir};
        let dir = TestDir::new();
        let mut node = dir.boot();
        for (t, c) in [(1000., 500.), (1010., 450.), (1100., 400.)] {
            let mut a = reading(PoolCode::Codex, t, 0.);
            a.credits = Some(c);
            a.origin_node = "peer".into();
            node.record_anchor(a, false, true);
        }
        let mut debit = crate::regression::synthetic_debit(1002., PoolCode::Codex, 1);
        debit.equiv_out_tokens = 100_000;
        node.record_debit("local", "gpt-5", debit).unwrap();
        compact(node).await;
        let mut node = dir.boot();
        let mut cache = RatioCache::default();
        cache.drop_at(11000);
        let refresh = |cache: &RatioCache, node: &NodeState, now| {
            if let Some(job) = cache.capture(node, &node.fitter, now) {
                cache.publish(node, &node.fitter, now, job.run().unwrap());
            }
        };
        refresh(&cache, &node, 1010.);
        let first = cache.snapshot(&node, &node.fitter, 1010., None);
        assert_eq!(first.clean_windows, 1);
        let path = node.store.archive_dir.clone();
        node.store.archive_dir.push("unavailable");
        cache.observe_debit(&crate::regression::synthetic_debit(
            1011.,
            PoolCode::Codex,
            1,
        ));
        for now in [1010.1, 1011., 1050., 1097.9] {
            refresh(&cache, &node, now);
            assert_eq!(cache.snapshot(&node, &node.fitter, now, None), first);
        }
        node.store.archive_dir = path;
        refresh(&cache, &node, 1098.);
        assert_eq!(
            cache
                .snapshot(&node, &node.fitter, 1098., None)
                .total_clean_cr,
            100.
        );
        refresh(&cache, &node, 1010.);
        assert_eq!(cache.snapshot(&node, &node.fitter, 1010., None), first);
    }

    #[test]
    fn bounds_history_and_ledger_independently() {
        let s = CreditsRatioState::summarize((0..100).map(|i| Window {
            end_ds: i,
            ..sample(5000, if i < 90 { 100_000 } else { 0 }, 10_000)
        }));
        assert_eq!(
            (s.clean_windows, s.rejected_windows, s.recent_windows.len()),
            (64, 10, 24)
        );
        assert_eq!(s.total_clean_cr, 3200.);
        assert_eq!(s.total_clean_equiv_out_tokens, 6_400_000);
        assert_eq!(s.recent_windows.front().unwrap().end_ds, 76);
    }

    #[test]
    fn absent_profile_uses_nonnegative_recorded_cost() {
        let mut w = Window::default();
        let mut d = ColumnarDebitRecord {
            source_version: None,
            relay_ttl: None,
            event_ordinal: 1,
            ts_ds: 1,
            origin_id: 0,
            pool: PoolCode::Codex,
            model_id: 0,
            elapsed_ds: 0,
            actual_ubp: 1234,
            pred_ubp: 0,
            prefill_share_permille: 0,
            equiv_out_tokens: 10_001,
        };
        w.add(&d, None);
        d.actual_ubp = -1;
        w.add(&d, None);
        assert_eq!(w.est_ubp, 1234);
        w.add(
            &d,
            ConsensusFitter::default()
                .profiles
                .get("gpt-5")
                .map(|p| p.kappa_ubp_per_ktok),
        );
        assert_eq!(w.est_ubp, 1234 + 950);
    }
}
