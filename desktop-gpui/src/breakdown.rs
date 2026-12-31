use super::*;
fn short_model(s: &str) -> String {
    s.replacen("gemini-4-", "g4-", 1)
        .replacen("gemini-", "g-", 1)
        .replacen("gpt-", "", 1)
}
fn debit_time(e: &ipc::RecentDebit) -> String {
    e.t.filter(|t| *t > 0.)
        .and_then(|t| chrono::DateTime::from_timestamp(t as i64, 0))
        .or_else(|| {
            chrono::DateTime::parse_from_rfc3339(e.ts.as_str()?)
                .ok()
                .map(|d| d.to_utc())
        })
        .map_or_else(
            || "--:--:--".into(),
            |d| d.with_timezone(&Local).format("%H:%M:%S").to_string(),
        )
}
fn aggregate(h: &History, domains: [(f64, f64); 3]) -> Vec<((usize, &str), (usize, f64))> {
    let mut rows: Vec<_> = h
        .totals()
        .models
        .iter()
        .filter_map(|((pool, key), totals)| {
            let (a, b) = domains[(*pool).min(2)];
            let values = totals.range(a, b, true);
            let model = match key.as_str() {
                "__unlinked__" => "未关联云端消耗",
                "" => "未知模型",
                s => s,
            };
            (values.0 > 0).then_some(((*pool, model), values))
        })
        .collect();
    rows.sort_by(|a, b| b.1.1.total_cmp(&a.1.1).then(a.0.cmp(&b.0)));
    rows
}
pub(super) fn panel(app: &QuotaGpuiApp, cx: &Context<QuotaGpuiApp>) -> Div {
    let v = app.viewport;
    let h = &app.history;
    let (title, (a, b)) = if let Some((a, b)) = v.selection {
        (
            "选区明细",
            v.exact_selection
                .unwrap_or_else(|| (v.time(h, a), v.time(h, b))),
        )
    } else if let Some(f) = v.pinned_frac {
        let t = v.time(h, f);
        ("时刻明细 (±15m)", (t - 900., t + 900.))
    } else {
        ("当前视窗明细", v.range(h))
    };
    let flights = &app.live.active_flights;
    let tabs = div()
        .flex()
        .flex_none()
        .items_center()
        .gap(px(4.))
        .h(px(26.))
        .children(
            [
                "消耗分布".into(),
                format!("在途线程 ({})", flights.len()),
                "扣减流水".into(),
            ]
            .into_iter()
            .enumerate()
            .map(|(i, t)| app.button(130 + i, t, i == app.detail, Choice::Detail(i), cx)),
        )
        .child(div().flex_1())
        .child(
            app.button(136, "× 关闭", false, Choice::Drawer, cx)
                .text_color(rgb(ACCENT)),
        );
    let panel = div()
        .flex()
        .flex_col()
        .rounded(px(7.))
        .bg(rgb(PANEL))
        .px(px(12.))
        .py(px(5.));
    let row = || {
        div()
            .flex()
            .items_center()
            .gap(px(6.))
            .font_family(MONO)
            .h(px(24.))
    };
    if app.detail == 1 {
        return panel.child(tabs).child(
            div()
                .id("flights")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .when(flights.is_empty(), |d| d.child("暂无在途线程"))
                .children(flights.iter().map(|f| {
                    row()
                        .child(div().size(px(6.)).rounded_full().bg(rgb(ACCENT)))
                        .child(div().text_color(rgb(TEXT)).child(short_model(&f.model)))
                        .when(!f.peer_id.is_empty(), |d| {
                            d.child(
                                div()
                                    .text_color(rgb(0xa896f5))
                                    .bg(rgb(CONTROL))
                                    .px(px(5.))
                                    .rounded(px(3.))
                                    .child(f.peer_id.clone()),
                            )
                        })
                        .child(div().flex_1())
                        .child(format!("{}s", f.elapsed_sec.round()))
                })),
        );
    }
    if app.detail == 2 {
        let ledger = |cells: [String; 6], header: bool| {
            row().children(cells.into_iter().enumerate().map(|(i, v)| {
                div()
                    .when(i == 2, |d| d.flex_1().min_w_0().truncate())
                    .when(i != 2, |d| d.w(px(68.)).truncate())
                    .when(i > 2, |d| d.text_right())
                    .text_color(rgb(if header {
                        MUTED
                    } else {
                        [MUTED, 0x9aa3b2, TEXT, ACCENT, 0xc6cedd, MUTED][i]
                    }))
                    .child(v)
            }))
        };
        return panel
            .child(tabs)
            .child(
                ledger(
                    ["时间", "池", "模型", "扣减", "等效Token", "耗时"].map(str::to_owned),
                    true,
                )
                .flex_none()
                .text_size(px(11.))
                .bg(rgb(0x12151b)),
            )
            .child(
                div()
                    .id("debits")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .when(h.recent_debits.is_empty(), |d| d.child("暂无扣减记录"))
                    .children(h.recent_debits.iter().take(24).map(|e| {
                        ledger(
                            [
                                debit_time(e),
                                e.channel.clone(),
                                short_model(&e.model),
                                format!("-{:.3}%", e.delta_bp.unwrap_or_default() / 100.),
                                e.equiv_out_tokens
                                    .filter(|v| *v > 0.)
                                    .map_or_else(|| "—".into(), |n| format!("{:.1}k", n / 1000.)),
                                format!("{:.1}s", e.elapsed_sec.unwrap_or_default()),
                            ],
                            false,
                        )
                    })),
            );
    }
    let domains = v.domains(h).map(|(from, _)| {
        let shift = from - v.range(h).0;
        (a + shift, b + shift)
    });
    let rows = aggregate(h, domains);
    let sum = rows.iter().map(|r| r.1.1).sum::<f64>();
    panel
        .child(
            tabs.child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_color(rgb(ACCENT))
                    .child(format!(
                        "{title}     {}     ·    {:.2} bp",
                        if !v.axis.is_reset() {
                            format!("{} – {}", pages::stamp(a), pages::stamp(b))
                        } else {
                            "各池重置周期".into()
                        },
                        sum
                    )),
            ),
        )
        .child(
            div()
                .id("breakdown")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .when(rows.is_empty(), |d| d.child("暂无消耗记录"))
                .children(rows.into_iter().map(|((i, name), (count, bp))| {
                    let color = COLORS.get(i).copied().unwrap_or(ACCENT);
                    div()
                        .flex()
                        .items_center()
                        .h(px(24.))
                        .gap(px(12.))
                        .font_family(MONO)
                        .child(
                            div()
                                .w(px(68.))
                                .truncate()
                                .text_color(rgb(color))
                                .child(format!(
                                    "● {}",
                                    app.names.get(i).map_or("—", String::as_str)
                                )),
                        )
                        .child(div().flex_1().min_w_0().truncate().child(name.to_owned()))
                        .child(format!("{count} 次   {bp:>9.2} bp   ({:>6.2}%)", bp / 100.))
                        .child(pages::meter(bp / sum, color).w(relative(0.2)))
                })),
        )
}
#[core::prelude::v1::test]
fn range_groups() {
    let h:History=serde_json::from_str(r#"{"bucket_events":[{"pool":"codex","model":"a","t":1,"bp":1},{"pool":"codex","model":"a","t":2,"bp":2},{"pool":"codex","model":"a","t":3,"bp":8},{"model":"__unlinked__","t":2,"bp":1}]}"#).unwrap();
    let rows = aggregate(&h, [(1., 2.); 3]);
    assert_eq!(rows[0], ((0, "a"), (2, 3.)));
    assert_eq!(rows[1].0.1, "未关联云端消耗");
}
