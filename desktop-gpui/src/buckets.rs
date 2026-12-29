use crate::ipc::{History, family_color};
#[derive(Default, Clone, Copy, PartialEq, Eq)]
pub enum Density {
    #[default]
    Ultra,
    Fine,
    Standard,
}
#[derive(Default, Clone, Copy, PartialEq, Eq)]
pub struct Options {
    pub density: Density,
    pub show_5h: bool,
    pub auto_zoom: bool,
}
pub fn fmt_bucket_label(sec: f64) -> String {
    if sec < 60. {
        format!("{sec}s")
    } else if sec < 3600. {
        format!("{}m", (sec / 60.).round())
    } else if sec < 86400. {
        if sec % 3600. == 0. {
            format!("{}h", sec / 3600.)
        } else {
            format!("{:.1}h", sec / 3600.)
        }
    } else {
        format!("{}d", (sec / 86400.).round())
    }
}
pub fn choose_bucket_sec(span: f64, density: Density) -> f64 {
    let max = match density {
        Density::Ultra => 210.,
        Density::Fine => 135.,
        Density::Standard => 72.,
    };
    [
        30., 60., 120., 180., 300., 600., 900., 1200., 1800., 3600., 7200., 14400., 21600., 43200.,
    ]
    .into_iter()
    .find(|&c| (c >= 60. || density == Density::Ultra) && span / c <= max)
    .unwrap_or(86400.)
}
#[derive(Default)]
pub(super) struct Bucket {
    pub calls: usize,
    pub known_bp: f64,
    pub unlinked_bp: f64,
    concurrency: f64,
    pub counts: Vec<(usize, usize)>,
}
impl Bucket {
    pub fn unlinked_fraction(&self) -> f64 {
        if self.unlinked_bp <= 0. {
            0.
        } else if self.calls == 0 {
            1.
        } else {
            (self.unlinked_bp / (self.known_bp + self.unlinked_bp)).clamp(0.15, 0.85)
        }
    }
    pub fn partitions(&self) -> impl Iterator<Item = (usize, f64)> + '_ {
        let known = 1. - self.unlinked_fraction();
        self.counts
            .iter()
            .map(move |&(id, n)| (id, known * n as f64 / self.calls as f64))
    }
}
#[derive(Default)]
pub(super) struct Lane {
    pub start: f64,
    pub families: Vec<(String, u32)>,
    pub calls: usize,
    pub unlinked: bool,
    pub bars: Vec<Bucket>,
}
#[derive(Default)]
pub(super) struct Buckets {
    pub step: f64,
    pub lanes: [Lane; 3],
    max_conc: f64,
}
impl Buckets {
    pub fn aggregate(h: &History, domains: [(f64, f64); 3], density: Density) -> Self {
        let step = choose_bucket_sec((domains[0].1 - domains[0].0).max(300.), density);
        let idx = h.totals();
        let mut max_conc = 1f64;
        let lanes = std::array::from_fn(|i| {
            let (a, b) = domains[i];
            let start = (a / step).floor() * step;
            let len = ((b - start) / step).ceil().max(1.) as usize;

            let mut ranked: Vec<_> = idx.seconds[i]
                .iter()
                .filter_map(|(name, t)| {
                    let n = t.range(a, b, true).0;
                    (n > 0).then_some((std::cmp::Reverse(n), name, t))
                })
                .collect();
            ranked.sort_unstable_by_key(|&(n, name, _)| (n, name));
            let mut lane = Lane {
                start,
                families: ranked
                    .iter()
                    .map(|(_, name, _)| ((*name).clone(), family_color(name)))
                    .collect(),
                bars: Vec::with_capacity(len),
                ..Default::default()
            };
            for k in 0..len {
                let t = start + k as f64 * step;
                let (lo, hi, last) = (t.max(a), (t + step).min(b), k + 1 == len);
                let (calls, known_bp) = idx.known[i].range(lo, hi, last);
                let unlinked_bp = idx.unlinked[i].range(lo, hi, last).1;
                let mut bar = Bucket {
                    calls,
                    known_bp,
                    unlinked_bp,
                    ..Default::default()
                };
                if calls > 0 {
                    for (id, (_, _, totals)) in ranked.iter().enumerate() {
                        let (count, seconds) = totals.range(lo, hi, last);
                        if count > 0 {
                            bar.counts.push((id, count));
                            bar.concurrency += seconds / step;
                        }
                    }
                }
                max_conc = max_conc.max(bar.concurrency);
                lane.calls += calls;
                lane.unlinked |= unlinked_bp > 0.;
                lane.bars.push(bar);
            }
            lane
        });
        Self {
            step,
            lanes,
            max_conc,
        }
    }
    pub fn index(&self, i: usize, t: f64) -> usize {
        (((t - self.lanes[i].start) / self.step).floor() as usize).min(self.lanes[i].bars.len() - 1)
    }
    // Uniform, epoch-aligned buckets give constant-time midpoint lookup, including idle gaps.
    pub fn segment_color(&self, lane: usize, t0: f64, t1: f64, base: u32) -> u32 {
        let bar = &self.lanes[lane].bars[self.index(lane, (t0 + t1) * 0.5)];
        heat(bar.concurrency / self.max_conc, base)
    }
}
fn heat(n: f64, base: u32) -> u32 {
    if n <= 0.08 {
        base
    } else if n < 0.35 {
        0x38bdf8
    } else if n < 0.62 {
        0xe6b84c
    } else if n < 0.85 {
        0xf97316
    } else {
        0xef4444
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn density_candidates() {
        assert_eq!(
            [Density::Ultra, Density::Fine, Density::Standard]
                .map(|d| choose_bucket_sec(21600., d)),
            [120., 180., 300.]
        );
        assert_eq!(choose_bucket_sec(6300., Density::Ultra), 30.);
        assert_eq!(choose_bucket_sec(8100., Density::default()), 60.);
        assert_eq!(choose_bucket_sec(8101., Density::Fine), 120.);
        assert_eq!(choose_bucket_sec(1e9, Density::Ultra), 86400.);
    }
    #[test]
    fn unlinked_fraction_and_partitions() {
        let mut bk = Bucket {
            known_bp: 99.,
            unlinked_bp: 1.,
            calls: 4,
            counts: vec![(0, 3), (1, 1)],
            ..Default::default()
        };
        assert_eq!(bk.unlinked_fraction(), 0.15);
        assert!(
            (bk.partitions().map(|(_, f)| f).sum::<f64>() + bk.unlinked_fraction() - 1.).abs()
                < 1e-9
        );
        bk.known_bp = 0.;
        assert_eq!(bk.unlinked_fraction(), 0.85);
        bk.calls = 0;
        assert_eq!(bk.unlinked_fraction(), 1.);
        assert_eq!(Bucket::default().unlinked_fraction(), 0.);
    }
    #[test]
    fn shared_concurrency_and_right_edge() {
        let h:History=serde_json::from_str(r#"{"bucket_events":[{"t":1,"pool":"codex","model":"gpt-5","dur":120},{"t":60,"pool":"gemini","model":"neon","dur":60},{"t":120,"pool":"gemini","unlinked":true,"bp":8}]}"#).unwrap();
        let b = Buckets::aggregate(&h, [(0., 120.); 3], Density::Fine);
        assert_eq!(b.lanes[1].bars[1].unlinked_bp, 8.);
        assert_eq!(b.lanes[0].calls, 1);
        assert_eq!(b.segment_color(0, 0., 110., 1), 0xef4444);
        assert_eq!(b.segment_color(0, 55., 65., 1), 1);
        assert_eq!(b.segment_color(1, 55., 65., 1), 0xe6b84c);
        assert_eq!(
            [0.08, 0.09, 0.35, 0.62, 0.85].map(|n| heat(n, 1)),
            [1, 0x38bdf8, 0xe6b84c, 0xf97316, 0xef4444]
        );
    }
}

#[test]
fn default_steps() {
    assert!(Density::default() == Density::Ultra);
    assert_eq!(
        [86400., 604800.].map(|span| fmt_bucket_label(choose_bucket_sec(span, Density::default()))),
        ["10m", "1h"]
    );
}

#[test]
fn independent_cycle_boundaries() {
    let h:History=serde_json::from_str(r#"{"bucket_events":[{"pool":"codex","t":1},{"pool":"codex","t":300},{"pool":"gemini","t":80},{"pool":"gemini","t":301},{"pool":"claude","unlinked":true,"bp":1,"t":600}]}"#).unwrap();
    let b = Buckets::aggregate(&h, [(0., 300.), (300., 600.), (600., 900.)], Density::Ultra);
    assert_eq!(b.lanes.each_ref().map(|l| l.calls), [2, 1, 0]);
    assert!(b.lanes[2].unlinked);
    assert_eq!(b.index(1, 301.), 0);
    assert_eq!(b.index(2, 600.), 0);
}
