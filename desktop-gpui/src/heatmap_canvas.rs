use crate::{
    ipc::{Event, History, pool_index},
    paint::*,
};
use chrono::{Days, Local, NaiveDate, TimeZone, Timelike};
use gpui_kit::*;

pub const ALL: usize = 3;
type Week = Vec<[f64; 24]>;
pub struct Heatmap {
    first: NaiveDate,
    weeks: [Week; 4],
}

impl Heatmap {
    pub fn aggregate(events: &[Event], today: NaiveDate, days: usize) -> Self {
        let first = today - Days::new(days as u64 - 1);
        let mut weeks: [Week; 4] = std::array::from_fn(|_| vec![[0.; 24]; days]);
        for event in events {
            let pool = pool_index(&event.pool);
            if pool.is_none() && !event.cloud() {
                continue;
            }
            let Some(dt) = Local.timestamp_opt(event.t.floor() as i64, 0).single() else {
                continue;
            };
            let day = (dt.date_naive() - first).num_days();
            if !(0..days as i64).contains(&day) || event.bp <= 0. {
                continue;
            }
            for i in pool.into_iter().chain([ALL]) {
                weeks[i][day as usize][dt.hour() as usize] += event.bp;
            }
        }
        Self { first, weeks }
    }

    pub fn cell(&self, area: Rect, point: Point<Pixels>) -> Option<usize> {
        let g = grid(area);
        if !g.contains(point) {
            return None;
        }
        let col = ((f32::from(point.x) - g.x) * 24. / g.w) as usize;
        let row = ((f32::from(point.y) - g.y) * self.weeks[ALL].len() as f32 / g.h) as usize;
        Some(row.min(self.weeks[ALL].len() - 1) * 24 + col.min(23))
    }
    fn timestamp(&self, i: usize) -> f64 {
        let dt = (self.first + Days::new((i / 24) as u64))
            .and_hms_opt((i % 24) as u32, 0, 0)
            .unwrap();
        Local
            .from_local_datetime(&dt)
            .earliest()
            .map_or(0., |t| t.timestamp() as f64)
    }
    pub fn span(&self, a: usize, b: usize) -> (f64, f64) {
        (self.timestamp(a.min(b)), self.timestamp(a.max(b) + 1))
    }
}
fn grid(area: Rect) -> Rect {
    Rect::new(
        area.x + 65.,
        area.y + 33.,
        (area.w - 85.).max(1.),
        (area.h - 76.).max(1.),
    )
}
#[derive(Default)]
pub struct Labels {
    lines: std::collections::HashMap<String, ShapedLine>,
}
impl Labels {
    fn draw(&mut self, p: &mut Painter, x: f32, y: f32, text: String) {
        let line = self
            .lines
            .entry(text.clone())
            .or_insert_with(|| p.shape(text, MUTED));
        p.paint_line(x, y, line);
    }
}
impl Heatmap {
    pub fn paint(
        &self,
        p: &mut Painter,
        b: Bounds<Pixels>,
        pool: usize,
        mouse: Option<Point<Pixels>>,
        drag: Option<(usize, usize)>,
        cache: &mut Labels,
    ) {
        let area = b.into();
        let g = grid(area);
        let week = &self.weeks[pool];
        let days = week.len();
        let w = g.w / 24.;
        let h = g.h / days as f32;
        let peak = week.iter().flatten().copied().fold(0., f64::max);
        let tone = COLORS.get(pool).copied().unwrap_or(TEXT);
        let hover = mouse.and_then(|m| self.cell(area, m));
        for i in 0..24 {
            cache.draw(
                p,
                g.x + (i as f32 + 0.5) * w - 7.,
                g.y - 24.,
                format!("{i:02}"),
            );
        }
        for (row, day) in week.iter().enumerate() {
            let date = self.first + Days::new(row as u64);
            let y = g.y + h * row as f32;
            if row % (17. / h).ceil() as usize == 0 {
                cache.draw(
                    p,
                    g.x - 50.,
                    y + h / 2. - 9.,
                    date.format("%m/%d").to_string(),
                );
            }
            for (hour, &bp) in day.iter().enumerate() {
                let i = row * 24 + hour;
                let x = g.x + hour as f32 * w;
                let selected = drag.is_some_and(|(a, b)| (a.min(b)..=a.max(b)).contains(&i))
                    || hover == Some(i);
                if selected {
                    p.rect(Rect::new(x, y, w, h), 2., TEXT);
                }
                let pad = (h * 0.18).min(1.5);
                p.rect(
                    Rect::new(x + pad, y + pad, w - 2. * pad, h - 2. * pad),
                    pad * 2.,
                    ramp(tone, (bp / peak.max(0.001)).sqrt()),
                );
            }
        }
        let y = g.y + g.h + 12.;
        let right = g.x + g.w;
        let title = if let Some(i) = hover {
            let date = self.first + Days::new((i / 24) as u64);
            let bp = week[i / 24][i % 24];
            format!(
                "{}  {:02}:00   {bp:.2} bp   /   {:.2}%",
                date.format("%m/%d"),
                i % 24,
                bp / 100.
            )
        } else {
            format!(
                "{days} 天累计   {:.2} bp   ·   拖选查看走势",
                week.iter().flatten().sum::<f64>()
            )
        };
        cache.draw(p, g.x, y, title);
        cache.draw(p, right - 224., y, "0".into());
        for i in 0..8 {
            p.rect(
                Rect::new(right - 207. + i as f32 * 16., y + 2., 13., 13.),
                3.,
                ramp(tone, i as f64 / 7.),
            );
        }
        cache.draw(p, right - 75., y, format!("{peak:.1} bp"));
    }
}
pub fn anomalies(h: &History, days: usize) -> Vec<(f64, String)> {
    let mut items = Vec::new();
    let mut hours = std::collections::BTreeMap::new();
    for e in &h.bucket_events {
        *hours.entry((e.t / 3600.).floor() as i64).or_insert(0.) += e.bp;
        if e.cloud() {
            items.push((e.t, format!("未关联云端   {:.1} bp", e.bp)));
        }
    }
    let mean = hours.values().sum::<f64>() / (days * 24) as f64;
    let mut burns: Vec<_> = hours
        .into_iter()
        .filter(|(_, bp)| *bp > mean * 2. || *bp >= 150.)
        .collect();
    burns.sort_by(|a, b| b.1.total_cmp(&a.1));
    let mut last = [None; 3];
    let mut cr = false;
    for s in &h.series {
        for (i, v) in s.values().into_iter().enumerate() {
            if let Some(n) = v {
                let name = ["Codex", "Gemini", "Claude"][i];
                if last[i].is_some_and(|prev: f64| n - prev > 35.) {
                    items.push((s.t, format!("{name}  额度重置")));
                }
                if n <= 0. && last[i].is_none_or(|prev| prev > 0.) {
                    items.push((s.t, format!("{name}  额度耗尽")));
                }
                last[i] = Some(n);
            }
        }
        if let Some(n) = s.codex_credits {
            if !cr && last[0].is_some_and(|x| x <= 0.) {
                items.push((s.t, format!("积分模式   {n:.1} cr")));
            }
            cr = last[0].is_some_and(|x| x <= 0.);
        }
    }
    if h.codex_credits_mode == Some(true) && !cr {
        items.push((h.end(), "积分模式".into()));
    }
    items.sort_by(|a, b| b.0.total_cmp(&a.0));
    items.truncate(30 - burns.len().min(10));
    items.extend(
        burns
            .into_iter()
            .take(30 - items.len())
            .map(|(t, bp)| (t as f64 * 3600. + 1800., format!("高消耗   {bp:.1} bp"))),
    );
    items.sort_by(|a, b| b.0.total_cmp(&a.0));
    items
}
fn ramp(tone: u32, t: f64) -> u32 {
    let f = if t == 0. { 0. } else { 0.16 + 0.84 * t };
    [0, 8, 16].into_iter().fold(0, |out, shift| {
        let channel = |c: u32| ((c >> shift) & 255u32) as f64;
        out | (((channel(CONTROL) * (1. - f) + channel(tone) * f).round() as u32) << shift)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[core::prelude::v1::test]
    fn month_and_anomalies() {
        let today = Local::now().date_naive();
        let mut h:History=serde_json::from_str(r#"{"series":[{"t":4,"codex_server_pct":0},{"t":6,"codex_server_pct":80}],"bucket_events":[{"model":"__unlinked__","pool":"codex","bp":160}]}"#).unwrap();
        h.bucket_events[0].t = Local::now().timestamp() as f64;
        let m = Heatmap::aggregate(&h.bucket_events, today, 30);
        assert_eq!(m.weeks[ALL].iter().flatten().count(), 720);
        assert_eq!(m.weeks[ALL].iter().flatten().sum::<f64>(), 160.);
        assert_eq!(anomalies(&h, 30).len(), 4);
    }
    #[core::prelude::v1::test]
    fn seven_local_days_and_pool_totals() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 28).unwrap();
        let event = |ago, hour, pool: &str, bp| Event {
            t: Local
                .from_local_datetime(&(today - Days::new(ago)).and_hms_opt(hour, 15, 0).unwrap())
                .earliest()
                .unwrap()
                .timestamp() as f64,
            pool: pool.to_owned(),
            bp,
            ..Default::default()
        };
        let map = Heatmap::aggregate(
            &[
                event(7, 23, "codex", 100.),
                event(6, 0, "codex", 1.),
                event(0, 23, "claude", 2.),
                event(0, 23, "gemini", 3.),
                event(0, 23, "claude_agy", 4.),
                event(0, 23, "unknown", 9.),
            ],
            today,
            7,
        );
        assert_eq!(map.weeks[0][0][0], 1.);
        assert_eq!(map.weeks[2][6][23], 6.);
        assert_eq!(map.weeks[ALL][6][23], 9.);
        assert_eq!(map.weeks[ALL].iter().flatten().count(), 168);
        assert_eq!(map.weeks[ALL].iter().flatten().sum::<f64>(), 10.);
    }
}
