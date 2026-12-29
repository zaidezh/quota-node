use super::{Event, pool_index};
use std::collections::HashMap;

// Sorted time and cumulative consumption let viewport updates query a range
// with two binary searches per series, independent of the number of debits.
#[derive(Default)]
pub struct Totals(Vec<(f64, f64)>);
impl Totals {
    fn finish(&mut self) {
        self.0.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
        let mut sum = 0.;
        for (_, bp) in &mut self.0 {
            sum += *bp;
            *bp = sum;
        }
    }
    pub fn range(&self, a: f64, b: f64, inclusive: bool) -> (usize, f64) {
        let lo = self.0.partition_point(|s| s.0 < a);
        let hi = self
            .0
            .partition_point(|s| s.0 < b || (inclusive && s.0 == b));
        let total = |i: usize| if i == 0 { 0. } else { self.0[i - 1].1 };
        (hi.saturating_sub(lo), (total(hi) - total(lo)).max(0.))
    }
}
pub fn model_to_family(model: &str) -> String {
    let m = model.to_ascii_lowercase();
    if m.contains("6.3") && m.contains("astra") {
        return "6.3-Astra".into();
    }
    if m.contains("6.2") && m.contains("astra") {
        return "6.2-Astra".into();
    }
    if m.contains("6.2") && m.contains("sol") {
        return "6.2-Sol".into();
    }
    if m.contains("6.1") && m.contains("terra") {
        return "6.1-Terra".into();
    }
    if m.contains("6.1") && m.contains("sol") {
        return "6.1-Sol".into();
    }
    if m.contains("neon") {
        return "G4-Neon".into();
    }
    if m.contains("carbon") {
        return "G4-Carbon".into();
    }
    if m.contains("hydrogen") {
        return "G4-Hydrogen".into();
    }
    if m.contains("orchestrator") {
        return "Orchestrator".into();
    }
    if m.contains("2.5-pro") {
        return "G-2.5-Pro".into();
    }
    if m.contains("flash") {
        return "Flash".into();
    }
    if m.contains("opus") {
        return "Opus".into();
    }
    if m.contains("sonnet") {
        return "Sonnet".into();
    }
    if m.contains("haiku") {
        return "Haiku".into();
    }
    if m == "gpt-5" || m.starts_with("gpt-5-") {
        return "GPT-5".into();
    }
    if m == "gpt-4.1" || m.starts_with("gpt-4.1-") {
        return "GPT-4.1".into();
    }
    if m == "codex" {
        return "Codex".into();
    }
    if m == "gemini" {
        return "Gemini".into();
    }

    let mut name = model
        .strip_prefix("gemini-")
        .map_or_else(|| model.to_owned(), |tail| format!("G-{tail}"));
    if let Some((base, suffix)) = name.rsplit_once('-')
        && matches!(
            suffix.to_ascii_lowercase().as_str(),
            "high" | "medium" | "low" | "xhigh" | "preview" | "latest"
        )
    {
        name.truncate(base.len())
    }
    if name.to_ascii_lowercase().starts_with("gpt-") {
        let tail = &name[4..];
        name = if tail.starts_with(|c: char| c.is_ascii_digit()) && !tail.contains('-') {
            format!("GPT-{tail}")
        } else {
            tail.into()
        };
    }
    if name.is_empty() {
        "Other".into()
    } else {
        name.chars().take(13).collect()
    }
}
pub fn family_color(name: &str) -> u32 {
    match name {
        "6.3-Astra" => 0x3b82f6,
        "6.2-Astra" => 0x60a5fa,
        "6.2-Sol" => 0x06b6d4,
        "6.1-Terra" => 0x818cf8,
        "6.1-Sol" => 0x38bdf8,
        "GPT-5" => 0x22d3ee,
        "GPT-4.1" => 0x60a5fa,
        "G4-Neon" => 0x10b981,
        "G4-Carbon" => 0xa855f7,
        "G4-Hydrogen" => 0x14b8a6,
        "G-2.5-Pro" => 0x34d399,
        "Orchestrator" => 0xf59e0b,
        "Flash" => 0x2dd4bf,
        "Opus" => 0xf97316,
        "Sonnet" => 0xfb923c,
        "Haiku" => 0xfbbf24,

        _ => {
            let h = name
                .encode_utf16()
                .fold(0u32, |h, c| h.wrapping_mul(31).wrapping_add(c as u32));
            [
                0x38bdf8, 0x34d399, 0xa78bfa, 0xfb923c, 0xf472b6, 0x2dd4bf, 0xfacc15, 0x818cf8,
            ][h as usize % 8]
        }
    }
}
#[derive(Default)]
pub struct EventIndex {
    pub models: HashMap<(usize, String), Totals>,
    // Seconds and bp use separate prefix sums. Zero-cost calls still count.
    pub seconds: [HashMap<String, Totals>; 3],
    pub known: [Totals; 3],
    pub unlinked: [Totals; 3],
}
// Preserve JSON declaration order for conflicting exact matches and equal-length substrings.
#[derive(Default)]
pub(super) struct Aliases(Vec<(String, String)>);
impl<'de> serde::Deserialize<'de> for Aliases {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Ordered;
        impl<'de> serde::de::Visitor<'de> for Ordered {
            type Value = Aliases;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("model aliases")
            }
            fn visit_map<M: serde::de::MapAccess<'de>>(
                self,
                mut m: M,
            ) -> Result<Aliases, M::Error> {
                let mut aliases = Aliases::default();
                while let Some((key, value)) = m.next_entry::<String, String>()? {
                    if !key.trim().is_empty() && !value.trim().is_empty() {
                        aliases
                            .0
                            .push((key.trim().to_lowercase(), value.trim().to_owned()));
                    }
                }
                Ok(aliases)
            }
        }
        d.deserialize_map(Ordered)
    }
}
impl Aliases {
    fn resolve(&self, raw: &str, short: &str) -> String {
        let family = model_to_family(raw);
        if self.0.is_empty() {
            return family;
        }
        let fields = [raw, short, &family].map(|s| s.trim().to_lowercase());
        let mut best = None;
        let mut length = 0;
        for (key, name) in &self.0 {
            if fields.contains(key) {
                return name.clone();
            }
            let n = key.encode_utf16().count();
            if n > length && fields.iter().any(|s| s.contains(key)) {
                length = n;
                best = Some(name)
            }
        }
        best.cloned().unwrap_or(family)
    }
}
impl EventIndex {
    pub fn new(events: &[Event]) -> Self {
        Self::with_aliases(events, &Aliases::default())
    }
    pub(super) fn with_aliases(events: &[Event], aliases: &Aliases) -> Self {
        let mut index = Self::default();
        let mut families = HashMap::new();
        for e in events.iter().filter(|e| e.t.is_finite()) {
            let pool = pool_index(&e.pool);
            if e.bp > 0. {
                let key = if e.cloud() { "__unlinked__" } else { &e.model };
                index
                    .models
                    .entry((pool.unwrap_or(3), key.to_owned()))
                    .or_default()
                    .0
                    .push((e.t, e.bp));
            }
            let Some(i) = pool else { continue };
            if e.cloud() {
                index.unlinked[i].0.push((e.t, e.bp.max(0.)));
                continue;
            }
            let fam = families
                .entry((&e.model, &e.short_name))
                .or_insert_with(|| {
                    aliases.resolve(&e.model, e.short_name.as_deref().unwrap_or(&e.model))
                });
            let dur = if e.dur == 0. { 6. } else { e.dur.max(1.) };
            index.known[i].0.push((e.t, e.bp.max(0.)));
            index.seconds[i]
                .entry(fam.clone())
                .or_default()
                .0
                .push((e.t, dur));
        }
        for t in index
            .models
            .values_mut()
            .chain(&mut index.known)
            .chain(&mut index.unlinked)
            .chain(index.seconds.iter_mut().flat_map(|m| m.values_mut()))
        {
            t.finish()
        }
        index
    }
}
#[test]
fn original_family_names_and_colors() {
    for (m, f, c) in [
        ("gpt-6.3-astra", "6.3-Astra", 0x3b82f6),
        ("gemini-4-neon-high", "G4-Neon", 0x10b981),
        ("Claude-Opus", "Opus", 0xf97316),
        ("gpt-5-mini", "GPT-5", 0x22d3ee),
    ] {
        assert_eq!(model_to_family(m), f);
        assert_eq!(family_color(f), c);
    }
    assert_eq!(model_to_family("gemini-z-preview"), "G-z");
    assert_eq!(model_to_family("gpt-7-high"), "GPT-7");
}
#[test]
fn adjacent_buckets_share_no_debits() {
    let mut t = Totals(vec![(5., 8.), (0., 1.), (5., 2.), (10., 1.)]);
    t.finish();
    assert_eq!(t.range(0., 5., false), (1, 1.));
    assert_eq!(t.range(5., 10., true), (3, 11.));
}

#[test]
fn exact_then_longest_alias() {
    let a: Aliases =
        serde_json::from_str(r#"{" b ":"First","test":"Second","ne":"short","Neon":"long"}"#)
            .unwrap();
    assert_eq!(a.resolve("test", "B"), "First");
    assert_eq!(a.resolve("gemini-4-neon", ""), "long");
}
