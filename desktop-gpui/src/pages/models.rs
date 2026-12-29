use super::*;
use ipc::{ModelFit, Storage};

pub(super) fn pct(v: Option<f64>) -> String {
    fixed(v, 2, "%")
}
fn weighted_error(models: &[ModelFit]) -> Option<f64> {
    let (mut total, mut weight) = (0., 0.);
    for m in models {
        if let Some(mae) = m.mae_bp {
            total += mae * m.residual_samples as f64;
            weight += m.residual_samples as f64;
        }
    }
    (weight > 0.).then(|| total / weight)
}
fn ratio(s: &Storage) -> Option<f64> {
    s.archive_compression_ratio.filter(|v| *v > 0.).or_else(|| {
        s.archive_total_raw_est_bytes
            .filter(|_| s.archive_total_compressed_bytes > 0)
            .map(|raw| raw as f64 / s.archive_total_compressed_bytes as f64)
    })
}
fn summary(t: &Telemetry) -> Div {
    let (s, f, p) = (&t.storage, &t.fitting, &t.probe);
    let cr = t.credits_ratio.as_ref();
    let compression = ratio(s);
    row()
        .gap(px(12.))
        .child(hero(
            "归档压缩率",
            fixed(compression, 1, ""),
            if compression.is_some() { "×" } else { "" },
            GREEN,
            foot(
                bytes(s.archive_total_compressed_bytes),
                format!("{} 块", s.archive_blocks.len()),
            ),
            None,
        ))
        .child(hero(
            "WAL 写入速率",
            fixed(s.wal_kb_per_hr, 1, ""),
            "KB/h",
            FAINT,
            foot(
                bytes(s.wal_size_bytes),
                format!("{} 零轮询", count(p.kernel_fs_events)),
            ),
            None,
        ))
        .child(hero(
            "自动拟合模型",
            f.models.len().to_string(),
            "CRDT",
            FAINT,
            foot(
                format!("共识更新 {}", count(f.consensus_updates)),
                format!("脏窗拒绝 {}", count(f.dirty_windows_rejected)),
            ),
            None,
        ))
        .child(hero(
            "加权平均误差",
            fixed(weighted_error(&f.models), 2, ""),
            "bp",
            FAINT,
            foot(
                format!("锚点租约 {}", count(p.official_probes_run)),
                format!("跳过 {}", count(p.official_probes_skipped_by_lease)),
            ),
            None,
        ))
        .child(
            panel()
                .flex_1()
                .h(px(114.))
                .p(px(12.))
                .justify_between()
                .text_size(px(11.))
                .text_color(rgb(SUB))
                .child("Codex cr ↔ % 实测换算")
                .child(
                    row()
                        .gap(px(5.))
                        .child(badge(
                            cr.map_or("—", |v| v.status.as_str()).to_owned(),
                            ACCENT,
                        ))
                        .child(
                            div()
                                .font_family(MONO)
                                .text_color(rgb(TEXT))
                                .text_size(px(13.))
                                .child(format!("{} cr / 1%", num(cr.and_then(|v| v.cr_per_1pct)))),
                        ),
                )
                .child(format!(
                    "{} cr / 1M",
                    num(cr.and_then(|v| v.cr_per_1m_equiv_out))
                ))
                .child(format!(
                    "离散 {} · 干净窗 {}",
                    pct(cr.and_then(|v| v.dispersion_pct)),
                    count(cr.and_then(|v| v.clean_windows))
                )),
        )
}
fn validation(t: &Telemetry) -> Div {
    let map = &t.fitting.anchor_validation;
    panel()
        .flex_none()
        .child(heading("锚点交叉验证"))
        .child(table_head(&[
            "池",
            "校准窗",
            "OOS MAE",
            "锚点偏差",
            "相对误差",
            "解释覆盖",
            "拒绝 / 总下降窗",
        ]))
        .children(
            ["codex", "gemini", "claude"]
                .into_iter()
                .enumerate()
                .map(|(i, pool)| {
                    let blank = ipc::PoolValidation::default();
                    let v = map
                        .get(pool)
                        .or_else(|| if i == 2 { map.get("claude_agy") } else { None })
                        .unwrap_or(&blank);
                    let bias = fixed(v.bias_pct, 3, "%");
                    table_row(false)
                        .child(
                            cell(pool.to_uppercase())
                                .text_left()
                                .text_color(rgb(COLORS[i])),
                        )
                        .child(cell(count(v.windows)))
                        .child(
                            cell(fixed(v.oos_mae_pct.or(v.mae_pct), 3, "%")).text_color(rgb(TEXT)),
                        )
                        .child(cell(if v.bias_pct.unwrap_or_default() > 0. {
                            format!("+{bias}")
                        } else {
                            bias
                        }))
                        .child(cell(fixed(v.rel_err_pct, 1, "%")))
                        .child(cell(fixed(v.explained_coverage_pct, 1, "%")).text_color(rgb(GREEN)))
                        .child(cell(v.total_drop_windows.map_or("—".into(), |n| {
                            format!("{} / {n}", v.rejected_windows.unwrap_or_default())
                        })))
                }),
        )
}
fn histogram(hist: &[u64]) -> Div {
    let max = hist
        .iter()
        .take(6)
        .copied()
        .max()
        .unwrap_or_default()
        .max(1) as f32;
    panel().flex_1().child(heading("预测残差分布")).child(
        col()
            .p(px(14.))
            .flex_1()
            .justify_between()
            .child(
                row().gap(px(8.)).children(
                    ["≤0.02", "0.05", "0.10", "0.25", "0.50", ">0.50"]
                        .into_iter()
                        .enumerate()
                        .map(|(i, label)| {
                            let n = hist.get(i).copied().unwrap_or_default();
                            let color = match i {
                                0..=2 => GREEN,
                                3..=4 => ACCENT,
                                _ => COLORS[2],
                            };
                            col()
                                .flex_1()
                                .gap(px(6.))
                                .font_family(MONO)
                                .text_size(px(10.5))
                                .text_center()
                                .text_color(rgb(SUB))
                                .child(n.to_string())
                                .child(
                                    div()
                                        .h(px(108.))
                                        .rounded(px(4.))
                                        .bg(rgb(CANVAS))
                                        .p(px(2.))
                                        .flex()
                                        .items_end()
                                        .child(
                                            div()
                                                .w_full()
                                                .h(relative((n as f32 / max).max(0.04)))
                                                .rounded(px(3.))
                                                .bg(rgb(color))
                                                .opacity(0.85),
                                        ),
                                )
                                .child(label)
                        }),
                ),
            )
            .child(
                foot("定点同步", "Q-UBP · 10⁻⁵%")
                    .pt(px(12.))
                    .border_t_1()
                    .border_color(rgb(LINE)),
            ),
    )
}
fn fit_row(m: &ModelFit) -> Div {
    let (label, color) = match m.status.as_str() {
        "verified" => ("已验证", GREEN),
        "calibrating" => ("校准中", ACCENT),
        "mixed" => ("混合", 0x75bdeb),
        "drifted" => ("已漂移", RED),
        "locked" => ("锁定", SUB),
        "prior" => ("先验", SUB),
        _ => ("—", SUB),
    };
    let pool = ipc::pool_index(&m.pool).map_or(SUB, |i| COLORS[i]);
    let short = !m.short_name.is_empty() && m.short_name != m.model;
    table_row(false)
        .child(
            row()
                .flex_1()
                .min_w_0()
                .gap(px(6.))
                .child(div().flex_none().size(px(7.)).rounded_full().bg(rgb(pool)))
                .child(
                    col()
                        .flex_1()
                        .gap_0()
                        .when(short, |d| {
                            d.child(
                                div()
                                    .truncate()
                                    .text_color(rgb(TEXT))
                                    .child(m.short_name.clone()),
                            )
                        })
                        .child(
                            div()
                                .whitespace_normal()
                                .text_color(rgb(if short { SUB } else { TEXT }))
                                .child(m.model.clone()),
                        ),
                ),
        )
        .child(
            div()
                .w(px(56.))
                .flex_none()
                .flex()
                .child(badge(label, color)),
        )
        .child(
            col()
                .w(px(70.))
                .flex_none()
                .gap_0()
                .text_right()
                .child(fixed(m.oos_mae_pct, 3, "%"))
                .child(
                    div()
                        .text_color(rgb(SUB))
                        .child(fixed(m.oos_rel_err_pct, 1, "%")),
                ),
        )
        .child(
            field(
                74.,
                format!(
                    "{} / {}",
                    count(m.clean_solo_windows),
                    count(m.mixed_windows)
                ),
            )
            .text_right(),
        )
        .child(field(58., fixed(m.prefill_bp, 3, "")).text_right())
        .child(field(60., fixed(m.decode_bps, 4, "")).text_right())
        .child(
            field(76., fixed(m.kappa_bp_per_ktok, 3, ""))
                .text_right()
                .text_color(rgb(ACCENT)),
        )
        .child(
            field(
                60.,
                fixed(m.mae_bp.filter(|_| m.residual_samples > 0), 3, ""),
            )
            .text_right()
            .text_color(rgb(SUB)),
        )
        .child(
            field(50., count(m.step_count))
                .text_right()
                .text_color(rgb(FAINT)),
        )
}
impl QuotaGpuiApp {
    pub(super) fn models(&self, t: &Telemetry, cx: &Context<Self>) -> Div {
        let s = &t.storage;
        let models = t
            .fitting
            .models
            .iter()
            .filter(|m| self.pool == 3 || ipc::pool_index(&m.pool) == Some(self.pool))
            .collect::<Vec<_>>();
        let fits = panel()
            .flex_1()
            .flex_grow(2.)
            .child(
                heading("单步消耗曲线")
                    .child(
                        row().gap(px(3.)).children(
                            ["全部", "龙娘", "哈基米", "大小姐"]
                                .into_iter()
                                .enumerate()
                                .map(|(idx, label)| {
                                    let i = (idx + 3) % 4;
                                    self.button(50 + i, label, self.pool == i, Choice::Pool(i), cx)
                                }),
                        ),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(rgb(FAINT))
                            .child(format!("{} 样本", count(s.total_debits_in_ram))),
                    ),
            )
            .child(
                div().id("fit-columns").overflow_x_scroll().child(
                    col()
                        .gap_0()
                        .min_w(px(740.))
                        .child(
                            table_row(true)
                                .child(cell("模型").text_left())
                                .child(field(56., "状态"))
                                .child(
                                    col()
                                        .w(px(70.))
                                        .gap_0()
                                        .text_right()
                                        .child("OOS MAE")
                                        .child("相对误差"),
                                )
                                .children(
                                    [
                                        (74., "独享 / 混合"),
                                        (58., "Prefill"),
                                        (60., "Decode"),
                                        (76., "κ (bp/ktok)"),
                                        (60., "MAE (bp)"),
                                        (50., "步数"),
                                    ]
                                    .map(|(w, l)| field(w, l).font_family(UI).text_right()),
                                ),
                        )
                        .when(models.is_empty(), |d| d.child(empty("暂无拟合记录")))
                        .children(models.into_iter().map(fit_row)),
                ),
            );
        let archives = panel()
            .flex_none()
            .child(heading("Zstd 列式归档").child(control(
                "compact",
                if self.compacting {
                    "压缩中…"
                } else {
                    "立即压缩归档"
                },
                self.compacting,
                cx,
                |a, _, _| {
                    if !a.compacting {
                        a.compacting = a.control.send(Command::CompactArchive).is_ok();
                    }
                },
            )))
            .child(table_head(&[
                "归档块",
                "记录数",
                "原始估算",
                "Zstd 体积",
                "压缩率",
            ]))
            .when(s.archive_blocks.is_empty(), |d| {
                d.child(empty("暂无归档块"))
            })
            .children(s.archive_blocks.iter().map(|b| {
                table_row(false)
                    .child(cell(b.file_name.clone()).text_left().text_color(rgb(TEXT)))
                    .child(cell(b.records.to_string()))
                    .child(cell(bytes(b.raw_json_est_bytes)))
                    .child(cell(bytes(b.compressed_bytes)).text_color(rgb(GREEN)))
                    .child(cell(format!("{:.1}×", b.ratio)))
            }));
        col()
            .gap(px(16.))
            .pb(px(12.))
            .child(summary(t))
            .child(validation(t))
            .child(
                row()
                    .items_stretch()
                    .gap(px(12.))
                    .child(fits)
                    .child(histogram(&t.codec.residual_hist)),
            )
            .child(archives)
    }
}
#[cfg(test)]
mod tests {
    use super::{ModelFit, Storage, pct, ratio, weighted_error};
    #[test]
    fn percentages() {
        assert_eq!(pct(None), "—");
        assert_eq!(pct(Some(11.7)), "11.70%");
    }
    #[test]
    fn weighted_mean() {
        let model = |n, v| ModelFit {
            residual_samples: n,
            mae_bp: Some(v),
            ..Default::default()
        };
        assert_eq!(weighted_error(&[model(0, 10.)]), None);
        assert_eq!(
            weighted_error(&[model(1, 1.), model(3, 3.), model(0, 100.)]),
            Some(2.5)
        );
    }
    #[test]
    fn archive_ratio() {
        let mut s = Storage {
            archive_total_raw_est_bytes: Some(90),
            ..Default::default()
        };
        assert_eq!(ratio(&s), None);
        s.archive_total_compressed_bytes = 20;
        assert_eq!(ratio(&s), Some(4.5));
        s.archive_compression_ratio = Some(0.);
        assert_eq!(ratio(&s), Some(4.5));
        s.archive_compression_ratio = Some(5.);
        assert_eq!(ratio(&s), Some(5.));
    }
}
