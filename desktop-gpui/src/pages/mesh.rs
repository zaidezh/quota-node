use super::*;
use ipc::{ClusterEdge, MeshLink};
use std::borrow::Cow;

#[derive(Default)]
pub(crate) struct Network {
    focus: Option<String>,
    selecting: bool,
    adding: bool,
    saving: bool,
    transport: usize,
    profile: usize,
    excluded: [bool; 4],
    no_relay: bool,
}
const TRANSPORTS: [&str; 4] = ["ssh_stdio", "lan_udp", "wss", "tcp_e2ee"];
const PROFILES: [&str; 3] = ["low_bw", "turbo", "eco"];
const TOPICS: [&str; 4] = ["flights", "debits", "anchors", "curves"];
fn transport(s: &str) -> &str {
    match s {
        "ssh_stdio" | "sshstdio" => "SSH",
        "lan_udp" | "lanudp" => "LAN UDP",
        "wss" => "WSS",
        "tcp_e2ee" | "tcpe2ee" => "TCP",
        _ => s,
    }
}
fn profile(s: &str) -> &str {
    match s {
        "low_bw" | "lowbw" => "低流量",
        "turbo" => "极速",
        "eco" => "超省流",
        "remote" => "中继",
        _ => s,
    }
}
fn cap(n: f64) -> String {
    if n > 0. {
        format!("{} MB", (n * 100.).round() / 100.)
    } else {
        "∞".into()
    }
}
fn edges(t: &Telemetry) -> Cow<'_, [ClusterEdge]> {
    if !t.cluster_edges.is_empty() {
        return Cow::Borrowed(&t.cluster_edges);
    }
    Cow::Owned(
        t.links
            .iter()
            .cloned()
            .map(|mut l| {
                l.is_local = true;
                l.src_node = t.node.display_name.clone();
                l.dst_node.clone_from(&l.peer_name);
                let hdr = (l.tx_packets.unwrap_or_default() as f64
                    + l.rx_packets.unwrap_or_default() as f64)
                    * 52.;
                let total = hdr
                    + l.tx_wire_bytes.unwrap_or_default() as f64
                    + l.rx_wire_bytes.unwrap_or_default() as f64;
                l.header_pct
                    .get_or_insert((1000. * hdr / total.max(1.)).round() / 10.);
                l
            })
            .collect(),
    )
}
fn deletable(e: &ClusterEdge) -> bool {
    e.is_local
        && e.deletable != Some(false)
        && !e.id.is_empty()
        && !e.id.starts_with("ws-in-")
        && !e.id.starts_with("stdio-in-")
}
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum Tier {
    Normal,
    Coalesce,
    Throttled,
    HardCap,
}
impl Tier {
    fn resolve(l: &MeshLink) -> Self {
        let limit = l.monthly_cap_mb.unwrap_or_default();
        if limit <= 0. {
            return Self::Normal;
        }
        let pressure = l
            .monthly_actual_mb
            .unwrap_or_default()
            .max(l.monthly_est_mb.unwrap_or_default())
            / limit;
        match l.budget_tier.as_str() {
            "normal" => Self::Normal,
            "coalesce" => Self::Coalesce,
            "throttled" => Self::Throttled,
            "hard_cap" => Self::HardCap,
            _ if pressure >= 1. => Self::HardCap,
            _ if pressure >= 0.85 => Self::Throttled,
            _ if pressure >= 0.6 => Self::Coalesce,
            _ => Self::Normal,
        }
    }
    fn tag(self) -> Option<Div> {
        Some(match self {
            Self::Normal => return None,
            Self::Coalesce => badge("合批", 0x75bdeb),
            Self::Throttled => badge("降频", ACCENT),
            Self::HardCap => badge("硬封顶", RED),
        })
    }
}
fn metrics(t: &Telemetry, nodes: usize) -> Div {
    let c = &t.codec;
    let ratio = c.payload_compression_ratio.or(c.compression_ratio);
    let packets = c
        .packets_tx
        .unwrap_or_default()
        .saturating_add(c.packets_rx.unwrap_or_default());
    let frames = c
        .frames_tx
        .unwrap_or_default()
        .saturating_add(c.frames_rx.unwrap_or_default());
    let capped = t
        .links
        .iter()
        .filter(|l| l.monthly_cap_mb.unwrap_or_default() > 0.);
    let limit = capped.clone().filter_map(|l| l.monthly_cap_mb).sum::<f64>();
    let actual = capped
        .clone()
        .map(|l| l.monthly_actual_mb)
        .sum::<Option<f64>>();
    let estimate = capped.clone().filter_map(|l| l.monthly_est_mb).sum::<f64>();
    let tier = capped.map(Tier::resolve).max().unwrap_or(Tier::Normal);
    row()
        .gap(px(12.))
        .child(hero(
            "载荷压缩率",
            fixed(ratio, 1, ""),
            if ratio.is_some() { "×" } else { "" },
            ACCENT,
            foot(
                fixed(c.avg_plain_bytes.or(c.avg_frame_bytes), 1, " B/frame"),
                format!(
                    "含包头 {}",
                    fixed(c.total_wire_ratio.or(c.compression_ratio), 1, "×")
                ),
            ),
            None,
        ))
        .child(hero(
            "网格拓扑",
            t.links
                .iter()
                .filter(|l| l.online == Some(true))
                .count()
                .to_string(),
            format!("/ {}", t.links.len()),
            FAINT,
            foot("ChaCha20-Poly1305", format!("{nodes} 节点")),
            None,
        ))
        .child(if limit > 0. {
            hero(
                "月度流量预算",
                fixed(actual, 1, " MB"),
                "本月实测",
                SUB,
                foot("月预估", format!("{estimate:.1} MB / {}", cap(limit))),
                tier.tag(),
            )
        } else {
            panel()
                .flex_1()
                .h(px(114.))
                .p(px(14.))
                .gap(px(18.))
                .text_color(rgb(SUB))
                .child("月度流量预算")
                .child("暂无限额链路")
        })
        .child(hero(
            "合批包数",
            if packets == 0 { frames } else { packets }.to_string(),
            format!("/ {frames} f"),
            FAINT,
            foot(
                format!("词典 {}", count(c.dict_models_count)),
                format!(
                    "中继 {} · 去重 {}",
                    count(c.relayed_frames),
                    count(c.dedup_dropped)
                ),
            ),
            None,
        ))
}
fn proxy(t: &Telemetry) -> &str {
    if t.node.default_proxy.is_empty() {
        "system"
    } else {
        &t.node.default_proxy
    }
}
fn lease(t: &Telemetry) -> String {
    format!("{:.0}", t.node.anchor_lease_sec.unwrap_or(120.))
}
fn ping_status(t: &Telemetry) -> (String, u32) {
    let ping = &t.probe.claude_cycle_ping;
    if t.node.claude_auto_start_cycle != Some(true) {
        return ("关".into(), SUB);
    }
    let mut color = SUB;
    let label = match ping.state.as_str() {
        "pending" => "等待中",
        "running" => "运行中",
        "disabled" => "关",
        "attempted" => match ping.last_outcome.as_deref() {
            Some(s) if s.starts_with("err:") => {
                color = RED;
                "失败"
            }
            Some("interrupted") => "中断",
            _ => "已尝试",
        },
        _ => "待命",
    };
    if ping.state == "attempted"
        && let Some(model) = ping.last_model.as_ref().filter(|s| !s.is_empty())
    {
        return (format!("{label} · {model}"), color);
    }
    (label.into(), color)
}
impl QuotaGpuiApp {
    pub(super) fn save_config_field(&mut self, f: Field) {
        let Some(t) = &self.telemetry else { return };
        let cmd = if f == Field::Proxy {
            Command::UpdateNodeProxy(self.inputs.value(f, proxy(t)).trim().into())
        } else {
            Command::UpdateAnchorLease(
                self.inputs
                    .value(f, &lease(t))
                    .parse::<u64>()
                    .unwrap_or(120)
                    .clamp(15, 900),
            )
        };
        let _ = self.control.send(cmd);
    }
    fn config(&self, t: &Telemetry, cx: &Context<Self>) -> Div {
        let n = &t.node;
        let enabled = n.claude_auto_start_cycle == Some(true);
        let (status, tone) = ping_status(t);
        let entry =
            |f, label: &'static str, value: &str, id: &'static str, button: &'static str| {
                col().gap(px(4.)).child(label).child(
                    row()
                        .gap(px(6.))
                        .child(self.input(f, value, "system", cx).flex_1())
                        .child(control(id, button, false, cx, move |a, w, c| {
                            a.commit_input(f, w, c)
                        })),
                )
            };
        panel().flex_1().child(heading("本机节点配置")).child(
            col()
                .p(px(13.))
                .gap(px(10.))
                .text_size(px(11.))
                .text_color(rgb(SUB))
                .child(
                    col().gap(px(5.)).child("节点角色").child(
                        row().gap(px(6.)).children(
                            [
                                ("probe", "探针"),
                                ("ui", "界面"),
                                ("backup", "备份"),
                                ("relay", "中继"),
                            ]
                            .into_iter()
                            .map(|(key, label)| {
                                let on = n.roles.iter().any(|r| r == key);
                                control(key, label, on, cx, move |a, _, _| {
                                    if let Some(t) = &a.telemetry {
                                        let mut roles = t.node.roles.clone();
                                        if on {
                                            roles.retain(|r| r != key)
                                        } else {
                                            roles.push(key.into())
                                        }
                                        if !roles.is_empty() {
                                            let _ = a.control.send(Command::UpdateNodeRoles(roles));
                                        }
                                    }
                                })
                            }),
                        ),
                    ),
                )
                .child(entry(Field::Proxy, "默认代理", proxy(t), "proxy", "应用"))
                .child(entry(
                    Field::Lease,
                    "锚点租约 (s)",
                    &lease(t),
                    "lease",
                    "设置",
                ))
                .child(
                    row()
                        .gap(px(5.))
                        .child("Claude 自动启动周期")
                        .child(
                            div()
                                .flex_1()
                                .truncate()
                                .text_right()
                                .text_color(rgb(tone))
                                .bg(rgb(0x1d2129))
                                .px(px(5.))
                                .py(px(3.))
                                .rounded(px(3.))
                                .child(status),
                        )
                        .child(control(
                            "claude-cycle",
                            flag(n.claude_auto_start_cycle),
                            enabled,
                            cx,
                            |a, w, c| {
                                if a.telemetry
                                    .as_ref()
                                    .and_then(|t| t.node.claude_auto_start_cycle)
                                    .is_some()
                                {
                                    a.choose(Choice::Claude, w, c)
                                }
                            },
                        )),
                )
                .child(
                    foot("IPC · 零端口", format!("{}/{}", n.os, n.arch))
                        .pt(px(8.))
                        .border_t_1()
                        .border_color(rgb(LINE)),
                ),
        )
    }
    pub(super) fn save_link(&mut self) {
        if self.network.saving {
            return;
        }
        let value = |f, default: &str| self.inputs.value(f, default).trim().to_owned();
        let peer = value(Field::Peer, "");
        let endpoint = value(Field::Endpoint, "");
        if peer.is_empty() || endpoint.is_empty() {
            self.notice = "请填写对端名称和地址";
            return;
        }
        let proxy = value(Field::LinkProxy, "default");
        let remote = value(Field::Remote, "");
        let raw_cap = value(Field::Cap, "50");
        let Ok(cap) = if raw_cap.is_empty() { "0" } else { &raw_cap }.parse::<f64>() else {
            self.notice = "请输入有效的月度上限";
            return;
        };
        if !cap.is_finite() {
            self.notice = "请输入有效的月度上限";
            return;
        }
        let net = &self.network;
        let topics: Vec<_> = TOPICS
            .into_iter()
            .enumerate()
            .filter_map(|(i, t)| (!net.excluded[i]).then_some(t))
            .collect();
        let id = format!(
            "link-{:x}-{:x}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        let body = json!({
            "id": id,
            "peer_name": peer,
            "endpoint": endpoint,
            "enabled": true,
            "transport": TRANSPORTS[net.transport],
            "profile": PROFILES[net.profile],
            "remote_cmd": (!remote.is_empty()).then_some(remote),
            "proxy": if proxy.is_empty() { "default" } else { &proxy },
            "monthly_cap_mb": cap.max(0.),
            "coalesce_ms": ([300,0,800][net.profile]),
            "relay_forward": !net.no_relay,
            "send_topics": topics,
            "recv_topics": topics,
        });
        self.network.saving = self.control.send(Command::UpsertLink(body)).is_ok();
    }
    pub(crate) fn finish_link(&mut self, ok: bool) {
        self.network.saving = false;
        if ok {
            self.network.adding = false;
            for f in [Field::Peer, Field::Endpoint, Field::Remote] {
                self.inputs.reset(f)
            }
        }
    }
    fn link_form(&self, cx: &Context<Self>) -> Div {
        let net = &self.network;
        col()
            .p(px(14.))
            .bg(rgb(0x11141a))
            .flex_none()
            .child(
                row()
                    .child(self.input(Field::Peer, "", "对端名称", cx).flex_1())
                    .child(
                        control(
                            "transport",
                            format!("{}  ▾", transport(TRANSPORTS[net.transport])),
                            false,
                            cx,
                            |a, _, _| a.network.transport = (a.network.transport + 1) % 4,
                        )
                        .w(px(120.)),
                    )
                    .child(
                        self.input(Field::Endpoint, "", "地址 / URL / SSH 别名", cx)
                            .flex_1(),
                    )
                    .child(self.input(Field::LinkProxy, "default", "代理", cx).flex_1()),
            )
            .child(
                row()
                    .child(
                        control(
                            "profile",
                            format!("{}  ▾", profile(PROFILES[net.profile])),
                            false,
                            cx,
                            |a, _, _| a.network.profile = (a.network.profile + 1) % 3,
                        )
                        .w(px(120.)),
                    )
                    .child("月上限 MB")
                    .child(self.input(Field::Cap, "50", "0 无限额", cx).w(px(92.)))
                    .child(
                        self.input(Field::Remote, "", "SSH 远程命令（可选）", cx)
                            .flex_1(),
                    ),
            )
            .child(
                row()
                    .children(
                        ["在途", "扣减", "锚点", "曲线"]
                            .into_iter()
                            .enumerate()
                            .map(|(i, label)| {
                                control(TOPICS[i], label, !net.excluded[i], cx, move |a, _, _| {
                                    a.network.excluded[i] ^= true
                                })
                            }),
                    )
                    .child(control(
                        "forward",
                        "允许中继转发",
                        !net.no_relay,
                        cx,
                        |a, _, _| a.network.no_relay ^= true,
                    ))
                    .child(div().flex_1())
                    .child(
                        control(
                            "save-link",
                            if net.saving { "保存中…" } else { "保存" },
                            false,
                            cx,
                            |a, w, c| a.commit_input(Field::Peer, w, c),
                        )
                        .bg(rgb(ACCENT))
                        .text_color(rgb(CANVAS)),
                    ),
            )
    }
}

// Lay out in canvas pixels. Keep the focused node between two balanced columns.
fn layout(n: usize, w: f32, h: f32) -> Vec<(f32, f32)> {
    let mut pts = vec![(w / 2., h / 2.)];
    if n == 2 {
        return vec![(140., h / 2.), (w - 130., h / 2.)];
    }
    let left = n / 2;
    for (x, rows) in [(112., left), (w - 112., n - 1 - left)] {
        for i in 0..rows {
            let y = if rows < 3 {
                (i + 1) as f32 * h / (rows + 1) as f32
            } else {
                (i as f32 + 0.5) * h / rows as f32
            };
            pts.push((x, y));
        }
    }
    pts
}
struct Vertex {
    name: String,
    detail: String,
    local: bool,
    online: bool,
}
struct Connection {
    from: usize,
    to: usize,
    online: bool,
    turbo: bool,
    kind: String,
    rtt: String,
}
fn caption(
    p: &mut Painter,
    x: f32,
    y: f32,
    text: &str,
    color: u32,
    size: f32,
    width: f32,
    center: bool,
) {
    let mut label = text.chars().take(32).collect::<String>();
    let mut line = p.styled(label.clone(), color, size, 500., 1.);
    while f32::from(line.width) > width && label.pop().is_some() {
        line = p.styled(format!("{label}…"), color, size, 500., 1.);
    }
    p.paint_line(
        if center {
            x - f32::from(line.width) / 2.
        } else {
            x
        },
        y - 8.5,
        &line,
    );
}
fn paint_graph(
    p: &mut Painter,
    b: Rect,
    nodes: &[Vertex],
    edges: &[Connection],
) -> Vec<(Rect, String)> {
    p.rect(b, 0., 0x101318);
    p.rect_alpha(
        Rect::new(b.x + 24., b.y + b.h / 2., b.w - 48., 1.),
        0.,
        0xffffff,
        0.035,
    );
    p.rect_alpha(
        Rect::new(b.x + b.w / 2., b.y + 18., 1., b.h - 36.),
        0.,
        0xffffff,
        0.035,
    );
    if b.w <= 0. || b.h <= 0. {
        return vec![];
    }
    let h = 250_f32.max((nodes.len() / 2) as f32 * 80.);
    let scale = (b.w / 760.).min(b.h / h).min(1.);
    let pts = layout(nodes.len(), b.w / scale, b.h / scale)
        .into_iter()
        .map(|(x, y)| (b.x + x * scale, b.y + y * scale))
        .collect::<Vec<_>>();
    let cards = nodes
        .iter()
        .zip(&pts)
        .map(|(v, &(x, y))| {
            let w = if v.local { 168. } else { 162. } * scale;
            (
                Rect::new(x - w / 2., y - 32. * scale, w, 64. * scale),
                v.name.clone(),
            )
        })
        .collect::<Vec<_>>();
    let mut pills: Vec<(f32, f32, u32, &Connection)> = Vec::new();
    for e in edges {
        let (x, y) = pts[e.from];
        let (u, v) = pts[e.to];
        let color = if !e.online {
            0x3e4452
        } else if e.turbo {
            GREEN
        } else {
            ACCENT
        };
        let grid = p.grid();
        let width = grid.thickness(if e.online { 1.8 } else { 1.2 });
        let segment = [(x, y), (u, v)];
        let mut path = PathBuilder::stroke(px(width));
        path.move_to(grid.stroke_point(&segment, 0, width));
        path.line_to(grid.stroke_point(&segment, 1, width));
        if let Ok(line) = path.build() {
            p.window
                .paint_path(line, rgba((color << 8) | if e.online { 166 } else { 72 }))
        }
        let mx = (x + u) / 2.;
        let my = (y + v) / 2.
            - if (x - u).abs() > (y - v).abs() * 1.4 {
                26. * scale
            } else {
                0.
            };
        let mut pos = (mx, my);
        for (dx, dy) in [
            (0., 0.),
            (0., 42.),
            (0., -42.),
            (0., 84.),
            (0., -84.),
            (136., 0.),
            (-136., 0.),
        ] {
            let (x, y) = (mx + dx * scale, my + dy * scale);
            if y < b.y + 18. * scale
                || y > b.y + b.h - 18. * scale
                || x < b.x + 46. * scale
                || x > b.x + b.w - 46. * scale
            {
                continue;
            }
            if pts
                .iter()
                .any(|(a, b)| (x - a).abs() < 131. * scale && (y - b).abs() < 51. * scale)
            {
                continue;
            }
            if pills
                .iter()
                .any(|&(a, b, _, _)| (x - a).abs() < 94. * scale && (y - b).abs() < 38. * scale)
            {
                continue;
            }
            pos = (x, y);
            break;
        }
        pills.push((pos.0, pos.1, color, e));
    }
    for (x, y, color, e) in pills {
        let r = Rect::new(x - 46. * scale, y - 18. * scale, 92. * scale, 36. * scale);
        p.rect(r, 5., SURFACE);
        p.frame(r, 5., if e.online { LINE_STRONG } else { LINE });
        caption(
            p,
            x,
            y - 7. * scale,
            &e.kind,
            0xc6cedd,
            10.8 * scale,
            88. * scale,
            true,
        );
        caption(
            p,
            x,
            y + 7. * scale,
            &e.rtt,
            if e.online { color } else { FAINT },
            11.5 * scale,
            88. * scale,
            true,
        );
    }
    for (v, (r, _)) in nodes.iter().zip(&cards) {
        let dot = if v.local {
            ACCENT
        } else if v.online {
            GREEN
        } else {
            0x555e70
        };
        p.rect(*r, 6., if v.local { 0x191d26 } else { SURFACE });
        p.frame(
            *r,
            6.,
            if v.local {
                ACCENT
            } else if v.online {
                0x3e4452
            } else {
                LINE
            },
        );
        p.dot_alpha(r.x + 16. * scale, r.y + 22. * scale, 4. * scale, dot, 1.);
        caption(
            p,
            r.x + 28. * scale,
            r.y + 22. * scale,
            &v.name,
            TEXT,
            12.5 * scale,
            r.w - 34. * scale,
            false,
        );
        caption(
            p,
            r.x + 16. * scale,
            r.y + 43. * scale,
            &v.detail,
            if v.local { ACCENT } else { SUB },
            11. * scale,
            r.w - 22. * scale,
            false,
        );
    }
    cards
}
impl QuotaGpuiApp {
    fn topology(
        &self,
        t: &Telemetry,
        names: &[String],
        edges: &[ClusterEdge],
        cx: &Context<Self>,
    ) -> Div {
        let local = &t.node.display_name;
        let focus = self
            .network
            .focus
            .as_ref()
            .filter(|n| names.len() > 3 && names.contains(n))
            .or_else(|| (names.len() > 6).then_some(local));
        let mut nodes = vec![focus.unwrap_or(local).clone()];
        let mut lines = Vec::new();
        for e in edges {
            if focus.is_some_and(|f| f != &e.src_node && f != &e.dst_node) {
                continue;
            }
            let mut index = |name: &String| {
                nodes.iter().position(|n| n == name).unwrap_or_else(|| {
                    nodes.push(name.clone());
                    nodes.len() - 1
                })
            };
            let online = e.online == Some(true);
            lines.push(Connection {
                from: index(&e.src_node),
                to: index(&e.dst_node),
                online,
                turbo: e.profile == "turbo",
                kind: transport(&e.transport).into(),
                rtt: e.rtt_ms.map_or_else(
                    || if online { "在线" } else { "离线" }.into(),
                    |v| format!("{v:.1} ms"),
                ),
            });
        }
        let vertices = nodes
            .into_iter()
            .map(|name| {
                let link = t.links.iter().find(|l| l.peer_name == name);
                let is_self = &name == local;
                let detail = if is_self {
                    format!(
                        "本机 · v{}",
                        if t.node.version.is_empty() {
                            env!("CARGO_PKG_VERSION")
                        } else {
                            t.node.version.trim_start_matches('v')
                        }
                    )
                } else if let Some(l) = link {
                    let cap = l.monthly_cap_mb.unwrap_or_default();
                    format!(
                        "{:.1} / {} MB",
                        l.monthly_est_mb.unwrap_or_default(),
                        if cap > 0. {
                            cap.to_string()
                        } else {
                            "∞".into()
                        }
                    )
                } else {
                    "中继".into()
                };
                let online = link.and_then(|l| l.online).unwrap_or_else(|| {
                    edges.iter().any(|e| {
                        (e.src_node == name || e.dst_node == name) && e.online == Some(true)
                    })
                });
                Vertex {
                    name,
                    local: is_self,
                    online,
                    detail,
                }
            })
            .collect::<Vec<_>>();
        let more = names.len() > 3;
        let selecting = more && self.network.selecting;
        let hits = Rc::new(RefCell::new(Vec::new()));
        let rects = hits.clone();
        panel()
            .relative()
            .flex_1()
            .flex_grow(2.)
            .bg(rgb(0x101318))
            .child(
                heading("网格拓扑").bg(rgb(SURFACE)).child(
                    row()
                        .text_color(rgb(FAINT))
                        .text_size(px(11.))
                        .when(more, |r| {
                            r.child(control(
                                "focus-node",
                                focus.map_or_else(
                                    || "全部节点  ▾".into(),
                                    |n| format!("聚焦 · {n}  ▾"),
                                ),
                                false,
                                cx,
                                |a, _, _| a.network.selecting ^= true,
                            ))
                        })
                        .child(format!("{} 条链路", lines.len())),
                ),
            )
            .child(
                div().flex_1().flex().items_center().child(
                    div()
                        .id("topology")
                        .w_full()
                        .h(px(250.))
                        .relative()
                        .child(
                            canvas(
                                |_, _, _| (),
                                move |bounds, _, window, cx| {
                                    *rects.borrow_mut() = paint_graph(
                                        &mut Painter { window, cx },
                                        bounds.into(),
                                        &vertices,
                                        &lines,
                                    );
                                },
                            )
                            .size_full(),
                        )
                        .when(more, |d| {
                            d.cursor_pointer().on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |a, e: &MouseDownEvent, _, c| {
                                    if let Some((_, name)) =
                                        hits.borrow().iter().find(|(r, _)| r.contains(e.position))
                                    {
                                        a.network.focus = (a.network.focus.as_ref() != Some(name))
                                            .then(|| name.clone());
                                        c.notify();
                                    }
                                }),
                            )
                        }),
                ),
            )
            .when(selecting, |d| {
                let all = (names.len() <= 6).then_some(None);
                let options = all.into_iter().chain(names.iter().map(Some));
                d.child(div().absolute().inset_0().occlude().on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|a, _, _, c| {
                        a.network.selecting = false;
                        c.stop_propagation();
                        c.notify();
                    }),
                ))
                .child(
                    div()
                        .absolute()
                        .top(px(40.))
                        .right(px(70.))
                        .w(px(195.))
                        .max_h(px(220.))
                        .occlude()
                        .id("focus-options")
                        .overflow_y_scroll()
                        .p(px(5.))
                        .bg(rgb(SURFACE))
                        .rounded(px(5.))
                        .border_1()
                        .border_color(rgb(LINE_STRONG))
                        .child(
                            col()
                                .gap(px(3.))
                                .children(options.enumerate().map(|(i, name)| {
                                    let selected = name == focus;
                                    let target = name.cloned();
                                    control(
                                        ("focus-option", i),
                                        name.map_or("全部节点", String::as_str).to_owned(),
                                        selected,
                                        cx,
                                        move |a, _, _| {
                                            a.network.focus = target.clone();
                                            a.network.selecting = false;
                                        },
                                    )
                                    .justify_start()
                                    .overflow_hidden()
                                })),
                        ),
                )
            })
    }
    fn transfers(&self, edges: &[ClusterEdge], cx: &Context<Self>) -> Div {
        let adding = self.network.adding;
        let budget = |e: &ClusterEdge| {
            let limit = e.monthly_cap_mb.unwrap_or_default();
            let estimate = e.monthly_est_mb.unwrap_or_default();
            let tier = Tier::resolve(e);
            let color = match tier {
                Tier::HardCap => RED,
                Tier::Throttled => ACCENT,
                _ => COLORS[0],
            };
            col()
                .w(px(255.))
                .flex_none()
                .gap(px(4.))
                .text_size(px(11.))
                .child(
                    row()
                        .justify_between()
                        .child("本月实测")
                        .children(tier.tag())
                        .child(fixed(e.monthly_actual_mb, 1, " MB")),
                )
                .child(foot("月预估", format!("{estimate:.1} MB / {}", cap(limit))))
                .when(limit > 0., |d| {
                    d.child(meter(estimate / limit, color).bg(rgb(CANVAS)))
                })
        };
        let columns = col()
            .gap_0()
            .min_w(px(1020.))
            .child(
                table_row(true)
                    .gap(px(14.))
                    .child(cell("节点路径").text_left())
                    .children(
                        [
                            (130., "传输 · 配置"),
                            (78., "RTT"),
                            (170., "TX / RX"),
                            (70., "包头占比"),
                            (255., "本月实测 · 月预估 / 上限"),
                            (52., "操作"),
                        ]
                        .map(|(w, s)| {
                            field(w, s)
                                .font_family(UI)
                                .when(w != 130. && w != 255., |d| d.text_right())
                        }),
                    ),
            )
            .when(edges.is_empty(), |d| d.child(empty("暂无链路")))
            .children(edges.iter().enumerate().map(|(i, e)| {
                let id = e.id.clone();
                table_row(false)
                    .gap(px(14.))
                    .child(
                        row()
                            .gap(px(6.))
                            .flex_1()
                            .min_w_0()
                            .child(div().flex_none().size(px(8.)).rounded_full().bg(rgb(
                                if e.online == Some(true) {
                                    GREEN
                                } else {
                                    0x4e5668
                                },
                            )))
                            .child(
                                div()
                                    .truncate()
                                    .text_color(rgb(TEXT))
                                    .child(format!("{} ↔ {}", e.src_node, e.dst_node)),
                            )
                            .when(!e.is_local, |d| d.child(badge("中继", SUB))),
                    )
                    .child(field(
                        130.,
                        format!("{} · {}", transport(&e.transport), profile(&e.profile)),
                    ))
                    .child(field(78., fixed(e.rtt_ms, 1, " ms")).text_right())
                    .child(
                        field(
                            170.,
                            format!(
                                "{} / {}",
                                bytes(e.tx_wire_bytes.unwrap_or_default()),
                                bytes(e.rx_wire_bytes.unwrap_or_default())
                            ),
                        )
                        .text_right(),
                    )
                    .child(field(70., fixed(e.header_pct, 0, "%")).text_right())
                    .child(budget(e))
                    .child(div().w(px(52.)).flex_none().flex().justify_end().when(
                        deletable(e),
                        |d| {
                            d.child(
                                control(("delete-link", i), "删除", false, cx, move |a, _, _| {
                                    let _ = a.control.send(Command::DeleteLink(id.clone()));
                                })
                                .text_color(rgb(COLORS[2])),
                            )
                        },
                    ))
            }));
        panel()
            .flex_none()
            .child(heading("节点间传输矩阵").child(control(
                "add-link",
                "+ 添加链路",
                adding,
                cx,
                |a, _, _| {
                    a.network.adding ^= true;
                    a.inputs.active = None;
                    a.composition.clear();
                },
            )))
            .when(adding, |d| d.child(self.link_form(cx)))
            .child(
                div()
                    .id("transfer-columns")
                    .overflow_x_scroll()
                    .child(columns),
            )
    }
    pub(super) fn mesh(&self, t: &Telemetry, cx: &Context<Self>) -> Div {
        let edges = edges(t);
        let mut names = vec![t.node.display_name.clone()];
        for e in edges.iter() {
            for n in [&e.src_node, &e.dst_node] {
                if !names.contains(n) {
                    names.push(n.clone())
                }
            }
        }
        col()
            .gap(px(16.))
            .pb(px(12.))
            .child(metrics(t, names.len()))
            .child(
                row()
                    .items_stretch()
                    .gap(px(12.))
                    .child(self.topology(t, &names, &edges, cx))
                    .child(self.config(t, cx)),
            )
            .child(self.transfers(&edges, cx))
    }
}
#[cfg(test)]
mod tests {
    use super::{MeshLink, Telemetry, Tier, deletable, edges, layout};
    #[test]
    fn pressure() {
        let mut l = MeshLink {
            monthly_cap_mb: Some(100.),
            ..Default::default()
        };
        for (n, tier) in [
            (59., Tier::Normal),
            (60., Tier::Coalesce),
            (85., Tier::Throttled),
            (100., Tier::HardCap),
        ] {
            l.monthly_est_mb = Some(n);
            assert_eq!(Tier::resolve(&l), tier);
        }
        l.monthly_actual_mb = Some(120.);
        l.monthly_est_mb = None;
        assert_eq!(Tier::resolve(&l), Tier::HardCap);
        l.budget_tier = "coalesce".into();
        assert_eq!(Tier::resolve(&l), Tier::Coalesce);
        l.monthly_cap_mb = None;
        assert_eq!(Tier::resolve(&l), Tier::Normal);
    }
    #[test]
    fn topology_cards_do_not_overlap() {
        for n in [1, 2, 3, 5, 7] {
            let pts = layout(n, 760., 250.);
            assert_eq!(pts.len(), n);
            for (i, &(x, y)) in pts.iter().enumerate() {
                assert!((84.0..=676.).contains(&x) && (32.0..=218.).contains(&y));
                for &(u, v) in &pts[..i] {
                    assert!((x - u).abs() >= 168. || (y - v).abs() >= 64.);
                }
            }
        }
    }
    #[test]
    fn fallback_and_deletion() {
        let mut t = Telemetry::default();
        t.links.push(MeshLink {
            id: "a".into(),
            tx_packets: Some(1),
            tx_wire_bytes: Some(52),
            ..Default::default()
        });
        assert_eq!(edges(&t)[0].header_pct, Some(50.));
        assert!(deletable(&edges(&t)[0]));
        t.cluster_edges.push(MeshLink {
            id: "remote".into(),
            ..Default::default()
        });
        assert!(!deletable(&edges(&t)[0]));
        t.cluster_edges[0].is_local = true;
        t.cluster_edges[0].deletable = Some(false);
        assert!(!deletable(&edges(&t)[0]));
        t.cluster_edges[0].deletable = Some(true);
        t.cluster_edges[0].id = "ws-in-peer".into();
        assert!(!deletable(&edges(&t)[0]));
    }
}
