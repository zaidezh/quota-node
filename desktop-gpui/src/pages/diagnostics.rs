use super::*;
fn display(v: &Value) -> String {
    match v {
        Value::Null => "—".into(),
        Value::String(s) => s.clone(),
        _ => v.to_string(),
    }
}
impl QuotaGpuiApp {
    fn support_controls(&self, cx: &Context<Self>) -> Div {
        let panel = &self.diagnostics;
        let seconds = crate::observe::remaining();
        let record = if panel.recording_pending {
            "正在同步录制状态…".into()
        } else if seconds > 0 {
            format!("停止录制 (剩余 {seconds}s)")
        } else {
            "录制 5 分钟排障信息".into()
        };
        let status = panel.status.as_ref().map_or_else(|| "正在读取诊断状态…".into(), |s| {
            let state = s.error.unwrap_or("节点在线");
            let source = if s.error.is_some() { "本地" } else { "" };
            format!("{state}   ·   {source}近 24 小时    严重卡顿 {}    事故 {}    错误 {}    异常退出 {}",
                s.stalls, s.incidents, s.errors, s.crashes)
        });
        card("问题排查与性能诊断")
            .flex_none()
            .p(px(10.))
            .gap(px(6.))
            .child(
                div()
                    .whitespace_normal()
                    .text_color(rgb(MUTED))
                    .child(status),
            )
            .child(
                row()
                    .flex_wrap()
                    .gap(px(6.))
                    .child(self.button(
                        433,
                        if panel.exporting {
                            "正在导出…"
                        } else {
                            "导出脱敏诊断包 (.zip)"
                        },
                        true,
                        Choice::ExportZip,
                        cx,
                    ))
                    .child(self.button(434, record, seconds > 0, Choice::RecordDiagnostics, cx))
                    .child(self.button(435, "打开日志目录", false, Choice::OpenLogs, cx)),
            )
            .when_some(panel.file.as_ref(), |d, file| {
                let name = file.path.file_name().unwrap_or_default().to_string_lossy();
                let source = if file.offline {
                    "离线导出"
                } else {
                    "已导出"
                };
                d.child(
                    row()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .child(format!("{source} · {name}")),
                        )
                        .child(format!("{:.1} KiB", file.size_bytes as f64 / 1024.))
                        .child(self.button(436, "打开所在目录", false, Choice::OpenZip, cx)),
                )
            })
            .when(!panel.message.is_empty(), |d| {
                d.child(panel.message.clone())
            })
    }

    pub(super) fn diagnostics(&self, t: &Telemetry, cx: &Context<Self>) -> Div {
        let blank = ipc::ProcessTelemetry::default();
        let p = t.process.as_ref().unwrap_or(&blank);
        let mb = |n: Option<u64>| num(n.map(|v| v as f64 / 1048576.));
        let stalls = crate::ui_stall::summary();
        let guard = card("运行守护")
            .p(px(9.))
            .gap(px(6.))
            .whitespace_normal()
            .child(format!(
                "UI 卡顿看门狗   {} 次 · {} ms",
                stalls.total_stalls, stalls.threshold_ms
            ))
            .when_some(stalls.recent.last(), |d, r| {
                d.child(format!(
                    "最长 {} ms · {} {} ms",
                    stalls.max_stall_ms, r.stage_name, r.duration_ms
                ))
                .child(stamp(r.ts_unix as f64))
            })
            .child(format!("图形启动自救   {}", self.graphics.status_label()))
            .child(format!("设置存储   {}", self.settings_store.status_label()));
        let process = card("后端进程")
            .p(px(9.))
            .gap(px(6.))
            .whitespace_normal()
            .child(format!(
                "PID {}    Handles {}",
                count(p.pid),
                count(p.handles)
            ))
            .child(format!(
                "RSS {}  /  Private {} MiB",
                mb(p.rss_bytes),
                mb(p.private_bytes)
            ))
            .child(format!(
                "CPU {}   单核 {}",
                models::pct(p.cpu_pct_total),
                models::pct(p.cpu_pct_1core)
            ))
            .child(format!("EcoQoS  {}", flag(p.eco_qos_active)));
        let latency = ipc::IpcLatency::default();
        let l = t.ipc_latency.as_ref().unwrap_or(&latency);
        let routes = card("IPC 延迟  /  ms")
            .p(px(9.))
            .gap(px(6.))
            .whitespace_normal()
            .overflow_hidden()
            .font_family(MONO)
            .child("路由     P50   P95   Max")
            .children(
                [
                    ("live", &l.live),
                    ("history", &l.history),
                    ("telemetry", &l.telemetry),
                ]
                .map(|(name, r)| {
                    format!(
                        "{name:<9}{:>5} {:>5} {:>5}",
                        num(r.p50_ms),
                        num(r.p95_ms),
                        num(r.max_ms)
                    )
                }),
            );
        let lab = card("图表实验室")
            .p(px(9.))
            .gap(px(6.))
            .whitespace_normal()
            .child(
                row()
                    .flex_wrap()
                    .gap(px(3.))
                    .child(self.button(410, "鼠标探针", self.show_probe, Choice::Probe, cx))
                    .child(self.button(411, "滑动演示", false, Choice::Replay, cx))
                    .child(self.button(412, "持续测帧", self.bench_loop, Choice::BenchLoop, cx)),
            )
            .child(row().child(self.button(413, "右侧 FPS HUD", self.dev_hud, Choice::Hud, cx)))
            .child(row().flex_wrap().gap(px(2.)).children(
                WandStyle::ALL.into_iter().enumerate().map(|(i, w)| {
                    self.button(
                        420 + i,
                        i.to_string(),
                        self.wand_style == w,
                        Choice::WandStyle(w),
                        cx,
                    )
                    .px(px(4.))
                }),
            ));
        let events = card("实时事件   /   序号 · 时间 · 类型 · 池 · 摘要")
            .child(row().child(self.button(
                430,
                if self.paused { "继续" } else { "暂停" },
                self.paused,
                Choice::Pause,
                cx,
            )))
            .child(
                div()
                    .id("event-ring")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .when(self.events_error, |d| d.child("需要 v0.9 后端支持"))
                    .when(self.events.is_empty() && !self.events_error, |d| {
                        let hint="暂无实时事件 · 若连接旧版 v0.8.1 后台，升级至 v0.9 节点后自动显示事件流";
                        d.child(div().whitespace_normal().text_color(rgb(MUTED)).child(hint))
                    })
                    .children(self.events.iter().rev().map(|e| {
                        let time = e["t"]
                            .as_f64()
                            .or_else(|| e["ts"].as_f64())
                            .map_or_else(|| display(&e["ts"]), stamp);
                        col()
                            .py(px(6.))
                            .border_b_1()
                            .border_color(rgb(LINE))
                            .child(format!(
                                "#{}   {}   {}   {}",
                                display(&e["seq"]),
                                time,
                                display(&e["kind"]),
                                display(&e["pool"])
                            ))
                            .child(
                                div()
                                    .whitespace_normal()
                                    .text_color(rgb(MUTED))
                                    .child(display(&e["summary"])),
                            )
                    })),
            );
        let bundle = card("高级 · 脱敏 JSON")
            .child(
                row()
                    .child(self.button(431, "抓取脱敏 JSON", false, Choice::Fetch, cx))
                    .child(self.button(432, "复制到剪贴板", false, Choice::Copy, cx)),
            )
            .child(
                div()
                    .id("bundle")
                    .flex_1()
                    .min_h_0()
                    .overflow_scroll()
                    .font_family(MONO)
                    .child(self.bundle.clone()),
            );
        let body = col()
            .min_h(px(590.))
            .h_full()
            .text_size(px(11.))
            .child(self.support_controls(cx))
            .flex_1()
            .child(
                row()
                    .text_size(px(10.5))
                    .items_stretch()
                    .flex_wrap()
                    .child(process.min_w(px(156.)))
                    .child(routes.min_w(px(185.)))
                    .child(guard.min_w(px(156.)))
                    .child(lab.min_w(px(182.))),
            )
            .child(
                div()
                    .flex()
                    .flex_1()
                    .gap(px(10.))
                    .min_h(px(155.))
                    .child(events)
                    .child(bundle),
            );
        div().flex_1().min_h_0().child(
            div()
                .id("diagnostics-scroll")
                .size_full()
                .overflow_y_scroll()
                .child(body),
        )
    }
}
