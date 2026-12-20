//! Decentralized Multi-Transport Mesh Router, Proxy Connector & Monthly Traffic Budget Governor
//!
//! Transports:
//! - `LanUdp`: direct E2EE binary `qwire` frames over UDP (1-5ms LAN latency)
//! - `Wss` / `TcpE2ee`: TLS 1.3 WebSocket with native `system` / manual `socks5://` / `http://` / `direct` proxy
//! - `SshStdio`: zero-open-port encrypted bidirectional stream over OpenSSH (native `qwire` E2EE)
//!
//! Features:
//! - Loop-free topic-based relay forwarding (`ttl` + `VersionVector`)
//! - Real L3/L4 header-inclusive monthly traffic accounting & automatic budget governor (<50MB/mo guard)

use crate::codec::{
    E2eeCipher, LinkDigestEntry, MeshEnvelope, PoolCode, WireDeltaState, WirePayload,
};
use crate::config::{LinkConfig, LinkTransport, SyncProfile, SyncTopic};
use crate::fitting::UBP_PER_BP;
use crate::state::{ActiveFlight, LinkLiveStats, NodeState};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use std::collections::HashMap;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpStream, UdpSocket};
use tokio::sync::{broadcast, RwLock};
use tokio_tungstenite::tungstenite::Message;

const L3_L4_OVERHEAD_UDP: u64 = 64;
const L3_L4_OVERHEAD_TCP: u64 = 52;
const SECONDS_PER_MONTH: f64 = 30.0 * 86400.0;

fn now_unix() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn envelope_topic(p: &WirePayload) -> Option<SyncTopic> {
    match p {
        WirePayload::FlightDelta { .. } => Some(SyncTopic::Flights),
        WirePayload::DebitResidual { .. } => Some(SyncTopic::Debits),
        WirePayload::AnchorResidual { .. } => Some(SyncTopic::Anchors),
        WirePayload::CurveCrdt { .. } => Some(SyncTopic::Curves),
        WirePayload::DictDefine { .. }
        | WirePayload::Heartbeat { .. }
        | WirePayload::LinkDigest { .. } => None, // Control plane always passes
    }
}

fn transport_to_code(s: &str) -> u8 {
    match s {
        "lan_udp" | "lanudp" => 0,
        "ssh_stdio" | "sshstdio" => 1,
        "wss" => 2,
        "tcp_e2ee" | "tcpe2ee" => 3,
        _ => 4,
    }
}

pub fn topic_allowed(topics: &[SyncTopic], payload: &WirePayload) -> bool {
    match envelope_topic(payload) {
        None => true,
        Some(t) => topics.iter().any(|x| *x == t),
    }
}

pub fn estimate_json_equiv_bytes(payload: &WirePayload) -> u64 {
    match payload {
        WirePayload::DictDefine { name, .. } => 48 + name.len() as u64,
        WirePayload::FlightDelta { flights } => 64 + (flights.len() as u64) * 58,
        WirePayload::DebitResidual { .. } => 148,
        WirePayload::AnchorResidual { .. } => 136,
        WirePayload::CurveCrdt { .. } => 164,
        WirePayload::Heartbeat { .. } => 56,
        WirePayload::LinkDigest { edges } => 44 + (edges.len() as u64) * 96,
    }
}

fn update_monthly_budget(ls: &mut LinkLiveStats, boot_unix: f64, now_u: f64, overhead_per_pkt: u64) {
    let elapsed = (now_u - boot_unix).max(60.0);
    let total_bytes = ls.tx_wire_bytes
        + ls.rx_wire_bytes
        + (ls.tx_packets + ls.rx_packets) * overhead_per_pkt;
    let est_mb = (total_bytes as f64 / (1024.0 * 1024.0)) * (SECONDS_PER_MONTH / elapsed);
    ls.monthly_est_mb = est_mb;
    ls.budget_throttled = ls.monthly_cap_mb > 0.0 && est_mb >= ls.monthly_cap_mb * 0.85;
}

/// Core Mesh Supervisor: drains `state.outbound_queue` into broadcast bus, runs UDP listeners & link workers
pub async fn run_mesh_supervisor(
    state: Arc<RwLock<NodeState>>,
    relay_tx: broadcast::Sender<(String, MeshEnvelope)>,
) {
    // 1. Event-driven outbound queue drainer using tokio::sync::Notify (ZERO 20ms idle polling! P1-20)
    {
        let st = state.clone();
        let tx = relay_tx.clone();
        let notify = state.read().await.outbound_notify.clone();
        tokio::spawn(async move {
            loop {
                notify.notified().await;
                let mut batch = Vec::new();
                {
                    let mut guard = st.write().await;
                    while let Some(env) = guard.outbound_queue.pop_front() {
                        batch.push(env);
                    }
                }
                for env in batch {
                    let _ = tx.send(("__local__".to_string(), env));
                }
            }
        });
    }

    // 1B. Periodic LinkDigest cluster gossip (every 30s -> enables full Node A <-> Node B transfer matrix!)
    {
        let st = state.clone();
        let tx = relay_tx.clone();
        tokio::spawn(async move {
            let mut iv = tokio::time::interval(Duration::from_secs(30));
            iv.tick().await;
            loop {
                iv.tick().await;
                let digest_env = {
                    let mut g = st.write().await;
                    let now_u = now_unix();
                    let self_id = g.config.node_id.clone();
                    let (oid, _) = g.interner.intern_node(&self_id);
                    let mut edges = Vec::new();
                    for lk in &g.config.links {
                        let st_opt = g.link_stats.get(&lk.id);
                        let age = st_opt
                            .map(|s| if s.last_seen_unix > 0.0 { (now_u - s.last_seen_unix).max(0.0) } else { 9999.0 })
                            .unwrap_or(9999.0);
                        edges.push(LinkDigestEntry {
                            peer_name: lk.peer_name.clone(),
                            transport_code: transport_to_code(&format!("{:?}", lk.transport).to_lowercase()),
                            online: st_opt.map(|s| s.online && age < 120.0).unwrap_or(false),
                            rtt_x10_ms: st_opt
                                .and_then(|s| s.rtt_ms)
                                .map(|r| (r * 10.0).round().max(0.0) as u32)
                                .unwrap_or(0),
                            tx_bytes: st_opt.map(|s| s.tx_wire_bytes).unwrap_or(0),
                            rx_bytes: st_opt.map(|s| s.rx_wire_bytes).unwrap_or(0),
                            tx_packets: st_opt.map(|s| s.tx_packets).unwrap_or(0),
                            rx_packets: st_opt.map(|s| s.rx_packets).unwrap_or(0),
                            monthly_est_x100_mb: st_opt
                                .map(|s| (s.monthly_est_mb * 100.0).round().max(0.0) as u64)
                                .unwrap_or(0),
                            monthly_cap_x10_mb: (lk.monthly_cap_mb * 10.0).round().max(0.0) as u64,
                        });
                    }
                    if edges.is_empty() {
                        None
                    } else {
                        let seq = g.next_seq();
                        let inc = g.incarnation;
                        Some(MeshEnvelope {
                            origin_id: oid,
                            origin_name: self_id,
                            incarnation: inc,
                            seq,
                            ttl: 3,
                            ts_ds: (now_u * 10.0).round() as i64,
                            payload: WirePayload::LinkDigest { edges },
                        })
                    }
                };
                if let Some(env) = digest_env {
                    let _ = tx.send(("__local__".to_string(), env));
                }
            }
        });
    }

    // 2. Native E2EE Binary UDP Listener (STRICTLY ON-DEMAND: only binds when udp_bind is set or a lan_udp link exists!)
    {
        let st = state.clone();
        let tx = relay_tx.clone();
        tokio::spawn(async move {
            let bind_addr = {
                let g = st.read().await;
                if !g.config.udp_bind.is_empty() {
                    g.config.udp_bind.clone()
                } else if g
                    .config
                    .links
                    .iter()
                    .any(|l| l.enabled && l.transport == LinkTransport::LanUdp)
                {
                    "0.0.0.0:31750".to_string()
                } else {
                    String::new()
                }
            };
            if bind_addr.is_empty() {
                return;
            }
            let Ok(sock) = UdpSocket::bind(&bind_addr).await else {
                eprintln!("[quota-node] UDP mesh bind warning on {bind_addr}");
                return;
            };
            let sock = Arc::new(sock);
            let mut rx_states: HashMap<String, WireDeltaState> = HashMap::new();
            let mut buf = [0u8; 4096];
            loop {
                let Ok((n, addr)) = sock.recv_from(&mut buf).await else {
                    continue;
                };
                let pkt = &buf[..n];
                let (psk, now_u) = {
                    let g = st.read().await;
                    (g.config.cluster_psk.clone(), now_unix())
                };
                let cipher = E2eeCipher::from_psk(&psk);
                let Some(plains) = cipher.open_any(pkt) else {
                    continue;
                };
                let addr_key = addr.to_string();
                let delta = rx_states.entry(addr_key.clone()).or_default();
                // P1-04: Reset UDP delta baseline per datagram so packet loss never corrupts subsequent timestamps/seqs!
                delta.last_ts_ds = 0;
                delta.last_seq = 0;
                let mut last_ts_ds = 0i64;
                let mut last_hb_seq = 0u64;
                let mut need_ack = false;
                for (idx, plain) in plains.iter().enumerate() {
                    if let Some(env) = delta.decode_envelope(plain) {
                        if matches!(env.payload, WirePayload::Heartbeat { .. }) {
                            last_ts_ds = env.ts_ds;
                            last_hb_seq = env.seq;
                            need_ack = true;
                        }
                        let wire_share = if idx == 0 { n as u64 } else { 0 };
                        let hdr_share = if idx == 0 { L3_L4_OVERHEAD_UDP } else { 0 };
                        handle_inbound_envelope(&st, &tx, &addr_key, &env, plain.len() as u64, wire_share, hdr_share, idx == 0, now_u).await;
                    }
                }
                if need_ack {
                    // P1-17: Acknowledge ONLY Heartbeats with matching echo_seq so RTT never reads stale data ACKs!
                    let ack_env = {
                        let mut g = st.write().await;
                        let self_id = g.config.node_id.clone();
                        let (oid, _) = g.interner.intern_node(&self_id);
                        let seq = g.next_seq();
                        let inc = g.incarnation;
                        MeshEnvelope {
                            origin_id: oid,
                            origin_name: g.config.node_id.clone(),
                            incarnation: inc,
                            seq,
                            ttl: 1,
                            ts_ds: last_ts_ds,
                            payload: WirePayload::Heartbeat {
                                active_flights: g.local_flights.len() as u16,
                                mode_code: 1,
                                echo_seq: last_hb_seq,
                            },
                        }
                    };
                    let mut ack_delta = WireDeltaState::default();
                    let ack_wire = cipher.seal(&ack_delta.encode_envelope(&ack_env));
                    let _ = sock.send_to(&ack_wire, addr).await;
                }
            }
        });
    }

    // 3. Legacy JSON UDP 3175 listener (100% backwards compatibility with existing quota_peer_agent.exe!)
    {
        let st = state.clone();
        tokio::spawn(async move {
            let bind_addr = st.read().await.config.legacy_udp_bind.clone();
            if bind_addr.is_empty() {
                return;
            }
            let Ok(sock) = UdpSocket::bind(&bind_addr).await else {
                return;
            };
            let mut buf = [0u8; 4096];
            loop {
                let Ok((n, addr)) = sock.recv_from(&mut buf).await else {
                    continue;
                };
                if let Ok(text) = std::str::from_utf8(&buf[..n]) {
                    let mode = ingest_legacy_json_frame(&st, text, &addr.to_string()).await;
                    let ack = format!("{{\"ok\":1,\"m\":\"{mode}\"}}");
                    let _ = sock.send_to(ack.as_bytes(), addr).await;
                }
            }
        });
    }

    // 4. Dynamic Link Worker Supervisor (reconciles enabled links in config every 2s!)
    let mut running_links: HashMap<String, tokio::task::JoinHandle<()>> = HashMap::new();
    let mut running_fingerprints: HashMap<String, String> = HashMap::new();

    loop {
        let links = { state.read().await.config.links.clone() };
        let mut active_ids = std::collections::HashSet::new();

        for lk in links {
            if !lk.enabled {
                continue;
            }
            active_ids.insert(lk.id.clone());
            let fp = serde_json::to_string(&lk).unwrap_or_default();
            let need_spawn = match running_fingerprints.get(&lk.id) {
                Some(old) => old != &fp,
                None => true,
            };
            if need_spawn {
                if let Some(h) = running_links.remove(&lk.id) {
                    h.abort();
                }
                running_fingerprints.insert(lk.id.clone(), fp);
                let st_c = state.clone();
                let rtx = relay_tx.clone();
                let rrx = relay_tx.subscribe();
                let lk_c = lk.clone();
                let handle = tokio::spawn(async move {
                    run_single_link_worker(st_c, lk_c, rtx, rrx).await;
                });
                running_links.insert(lk.id.clone(), handle);
            }
        }

        // Stop deleted or disabled links
        let stale: Vec<String> = running_links
            .keys()
            .filter(|id| !active_ids.contains(*id))
            .cloned()
            .collect();
        for id in stale {
            if let Some(h) = running_links.remove(&id) {
                h.abort();
            }
            running_fingerprints.remove(&id);
        }

        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

pub async fn handle_inbound_envelope(
    state: &Arc<RwLock<NodeState>>,
    relay_tx: &broadcast::Sender<(String, MeshEnvelope)>,
    source_link_id: &str,
    env: &MeshEnvelope,
    plain_bytes: u64,
    wire_bytes: u64,
    header_overhead: u64,
    count_packet: bool,
    now_u: f64,
) {
    let mut should_relay = false;
    {
        let mut g = state.write().await;
        g.codec_stats.frames_rx += 1;
        g.codec_stats.plain_bytes_rx += plain_bytes;
        if count_packet {
            g.codec_stats.packets_rx += 1;
        }
        g.codec_stats.wire_bytes_rx += wire_bytes;
        g.codec_stats.header_est_bytes_rx += header_overhead;
        g.codec_stats.json_equiv_bytes_rx += estimate_json_equiv_bytes(&env.payload);

        // Check topic filter if this came from a configured link
        let allowed = g
            .config
            .links
            .iter()
            .find(|l| l.id == source_link_id)
            .map(|l| topic_allowed(&l.recv_topics, &env.payload))
            .unwrap_or(true);

        if allowed {
            let fresh = g.ingest_remote_envelope(env, now_u);
            let relay_enabled = g
                .config
                .links
                .iter()
                .find(|l| l.id == source_link_id)
                .map(|l| l.relay_forward)
                .unwrap_or(true);
            if fresh && env.ttl > 1 && relay_enabled {
                g.codec_stats.relayed_frames += 1;
                should_relay = true;
            }
        }

        let boot_u = g.boot_unix;
        let ls = g
            .link_stats
            .entry(source_link_id.to_string())
            .or_insert_with(|| LinkLiveStats {
                link_id: source_link_id.to_string(),
                peer_name: env.origin_name.clone(),
                transport: "inbound".to_string(),
                endpoint: source_link_id.to_string(),
                enabled: true,
                ..Default::default()
            });
        ls.online = true;
        ls.last_seen_unix = now_u;
        if count_packet {
            ls.rx_packets += 1;
        }
        ls.rx_wire_bytes += wire_bytes;
        if let WirePayload::FlightDelta { ref flights } = env.payload {
            ls.active_flights = flights.len();
        }
        update_monthly_budget(ls, boot_u, now_u, header_overhead);
    }

    if should_relay {
        let mut fwd = env.clone();
        fwd.ttl = fwd.ttl.saturating_sub(1);
        let _ = relay_tx.send((source_link_id.to_string(), fwd));
    }
}

/// Ingest legacy JSON frame from existing `quota_peer_agent.exe` (`{"v":1,"id":"...","fl":[...],"d":[...]}`)
pub async fn ingest_legacy_json_frame(
    state: &Arc<RwLock<NodeState>>,
    raw_json: &str,
    addr: &str,
) -> String {
    let now_u = now_unix();
    let Ok(val) = serde_json::from_str::<Value>(raw_json) else {
        return "low_bw".to_string();
    };
    let peer_id = val
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or("legacy-peer")
        .to_string();
    let mode = val
        .get("m")
        .and_then(|v| v.as_str())
        .unwrap_or("low_bw")
        .to_string();

    let mut g = state.write().await;
    let mut fl_list = Vec::new();
    let mut model_names = Vec::new();
    if let Some(arr) = val.get("fl").and_then(|v| v.as_array()) {
        for (i, item) in arr.iter().enumerate() {
            if let Some(tup) = item.as_array() {
                let ch = tup.first().and_then(|v| v.as_str()).unwrap_or("c");
                let model = tup
                    .get(1)
                    .and_then(|v| v.as_str())
                    .unwrap_or("gpt-5");
                let started = tup.get(2).and_then(|v| v.as_f64()).unwrap_or(now_u);
                let inf = tup.get(3).and_then(|v| v.as_i64()).unwrap_or(1) != 0;
                let pool = PoolCode::from_channel_and_model(ch, model);
                model_names.push(model.to_string());
                fl_list.push(ActiveFlight {
                    flight_id: format!("peer:{}:{}:{}", peer_id, pool.as_str(), i),
                    origin_node: peer_id.clone(),
                    is_local: false,
                    pool,
                    channel: if pool == PoolCode::Codex {
                        "codex".to_string()
                    } else {
                        "agy".to_string()
                    },
                    model: model.to_string(),
                    started_at: started,
                    last_seen: now_u,
                    inferring: inf,
                });
            }
        }
    }
    let fl_cnt = fl_list.len();
    g.remote_flights.insert(peer_id.clone(), fl_list);

    if let Some(d_arr) = val.get("d").and_then(|v| v.as_array()) {
        for item in d_arr {
            if let Some(tup) = item.as_array() {
                let t = tup.first().and_then(|v| v.as_f64()).unwrap_or(now_u);
                let ch = tup.get(1).and_then(|v| v.as_str()).unwrap_or("c");
                let model = tup
                    .get(2)
                    .and_then(|v| v.as_str())
                    .unwrap_or("gpt-5");
                let bp = tup.get(3).and_then(|v| v.as_f64()).unwrap_or(0.0);
                let elapsed = tup.get(4).and_then(|v| v.as_f64()).unwrap_or(12.0);
                let pool = PoolCode::from_channel_and_model(ch, model);
                let ubp = (bp * UBP_PER_BP as f64).round() as i64;
                let el_ds = (elapsed * 10.0).round().clamp(15.0, 900.0) as u32;
                let pred = g.fitter.predict_step_ubp(model, pool, el_ds);
                let res = g
                    .fitter
                    .observe_step_and_record_residual(&peer_id, model, pool, ubp, el_ds, 720);
                g.apply_debit_to_ram(t, &peer_id, false, pool, model, ubp, pred, res, 0, elapsed);
            }
        }
    }

    let boot_u = g.boot_unix;
    let ls = g
        .link_stats
        .entry(peer_id.clone())
        .or_insert_with(|| LinkLiveStats {
            link_id: peer_id.clone(),
            peer_name: peer_id.clone(),
            transport: "legacy_json".to_string(),
            endpoint: addr.to_string(),
            proxy: "direct".to_string(),
            profile: mode,
            enabled: true,
            ..Default::default()
        });
    ls.online = true;
    ls.last_seen_unix = now_u;
    ls.rx_packets += 1;
    ls.rx_wire_bytes += raw_json.len() as u64;
    ls.active_flights = fl_cnt;
    ls.models = model_names.join(",");
    update_monthly_budget(ls, boot_u, now_u, L3_L4_OVERHEAD_TCP);

    g.config.peer_sync_mode.clone()
}

/// Outbound per-link worker dispatching by configured transport (`LanUdp` | `SshStdio` | `Wss` | `TcpE2ee`)
async fn run_single_link_worker(
    state: Arc<RwLock<NodeState>>,
    link: LinkConfig,
    relay_tx: broadcast::Sender<(String, MeshEnvelope)>,
    mut relay_rx: broadcast::Receiver<(String, MeshEnvelope)>,
) {
    match link.transport {
        LinkTransport::LanUdp => run_udp_link(state, link, &mut relay_rx).await,
        LinkTransport::SshStdio => run_ssh_stdio_link(state, link, relay_tx, &mut relay_rx).await,
        LinkTransport::Wss | LinkTransport::TcpE2ee => {
            run_wss_link(state, link, relay_tx, &mut relay_rx).await
        }
    }
}

fn heartbeat_interval(profile: &SyncProfile, throttled: bool, idle: bool) -> Duration {
    let base_sec = match profile {
        SyncProfile::Turbo => 2,
        SyncProfile::LowBw => if idle { 60 } else { 30 },
        SyncProfile::Eco => 90,
    };
    Duration::from_secs(if throttled { base_sec.max(90) } else { base_sec })
}

fn effective_coalesce_ms(link: &LinkConfig) -> u64 {
    if link.coalesce_ms > 0 {
        return link.coalesce_ms;
    }
    match link.profile {
        SyncProfile::Turbo => 0,
        SyncProfile::LowBw => 300,
        SyncProfile::Eco => 800,
    }
}

async fn build_dict_handshake_envs(state: &Arc<RwLock<NodeState>>) -> Vec<MeshEnvelope> {
    let mut g = state.write().await;
    let self_id = g.config.node_id.clone();
    let (oid, _) = g.interner.intern_node(&self_id);
    let inc = g.incarnation;
    let ts_ds = (now_unix() * 10.0).round() as i64;
    let mut out = Vec::new();
    let seq0 = g.next_seq();
    out.push(MeshEnvelope {
        origin_id: oid,
        origin_name: self_id.clone(),
        incarnation: inc,
        seq: seq0,
        ttl: 2,
        ts_ds,
        payload: WirePayload::DictDefine {
            is_node: true,
            id: oid,
            name: self_id.clone(),
        },
    });
    // Also announce all dynamic models (>8) so peer resolves them accurately across restarts!
    let dyn_models: Vec<(u16, String)> = g
        .interner
        .all_models()
        .into_iter()
        .filter(|(id, _)| *id > 8)
        .collect();
    for (mid, mname) in dyn_models {
        let seq = g.next_seq();
        out.push(MeshEnvelope {
            origin_id: oid,
            origin_name: self_id.clone(),
            incarnation: inc,
            seq,
            ttl: 2,
            ts_ds,
            payload: WirePayload::DictDefine {
                is_node: false,
                id: mid,
                name: mname,
            },
        });
    }
    out
}

async fn run_udp_link(
    state: Arc<RwLock<NodeState>>,
    link: LinkConfig,
    relay_rx: &mut broadcast::Receiver<(String, MeshEnvelope)>,
) {
    let Ok(sock) = UdpSocket::bind("0.0.0.0:0").await else {
        return;
    };
    let mut hb_iv = heartbeat_interval(&link.profile, false, true);
    let mut hb_timer = tokio::time::interval(hb_iv);
    let mut ack_buf = [0u8; 512];
    for hs_env in build_dict_handshake_envs(&state).await {
        send_udp_envelope(&state, &sock, &link, &hs_env).await;
    }

    loop {
        tokio::select! {
            res = relay_rx.recv() => {
                if let Ok((src_id, env)) = res {
                    if src_id == link.id || !topic_allowed(&link.send_topics, &env.payload) {
                        continue;
                    }
                    send_udp_envelope(&state, &sock, &link, &env).await;
                }
            }
            _ = hb_timer.tick() => {
                let (env, throttled) = build_heartbeat_env(&state, &link.id, 0).await;
                let expected_seq = env.seq;
                let t0 = Instant::now();
                send_udp_envelope(&state, &sock, &link, &env).await;
                // Drain until matching echo_seq or 600ms timeout (P1-17)
                let deadline = Instant::now() + Duration::from_millis(600);
                let psk = state.read().await.config.cluster_psk.clone();
                let cipher = E2eeCipher::from_psk(&psk);
                while let Some(rem) = deadline.checked_duration_since(Instant::now()) {
                    let Ok(Ok((n, _))) = tokio::time::timeout(rem, sock.recv_from(&mut ack_buf)).await else {
                        break;
                    };
                    if let Some(plains) = cipher.open_any(&ack_buf[..n]) {
                        let mut d = WireDeltaState::default();
                        if let Some(ack) = plains.first().and_then(|p| d.decode_envelope(p)) {
                            if let WirePayload::Heartbeat { echo_seq, .. } = ack.payload {
                                if echo_seq == expected_seq {
                                    let rtt = t0.elapsed().as_secs_f64() * 1000.0;
                                    let mut g = state.write().await;
                                    let now_u = now_unix();
                                    let boot_u = g.boot_unix;
                                    if let Some(ls) = g.link_stats.get_mut(&link.id) {
                                        ls.online = true;
                                        ls.rtt_ms = Some((rtt * 10.0).round() / 10.0);
                                        ls.last_seen_unix = now_u;
                                        ls.rx_packets += 1;
                                        ls.rx_wire_bytes += n as u64;
                                        ls.last_error = None;
                                        update_monthly_budget(ls, boot_u, now_u, L3_L4_OVERHEAD_UDP);
                                    }
                                    break;
                                }
                            }
                        }
                    }
                }
                let idle = state.read().await.local_flights.is_empty();
                let next_iv = heartbeat_interval(&link.profile, throttled, idle);
                if next_iv != hb_iv {
                    hb_iv = next_iv;
                    hb_timer = tokio::time::interval(hb_iv);
                }
            }
        }
    }
}

async fn send_udp_envelope(
    state: &Arc<RwLock<NodeState>>,
    sock: &UdpSocket,
    link: &LinkConfig,
    env: &MeshEnvelope,
) {
    let psk = state.read().await.config.cluster_psk.clone();
    let cipher = E2eeCipher::from_psk(&psk);
    // P1-04: Self-contained UDP datagram (independent of previous dropped UDP packets!)
    let mut fresh_delta = WireDeltaState::default();
    let plain = fresh_delta.encode_envelope(env);
    let sealed = cipher.seal(&plain);
    if sock.send_to(&sealed, &link.endpoint).await.is_ok() {
        let mut g = state.write().await;
        let now_u = now_unix();
        let boot_u = g.boot_unix;
        g.codec_stats.frames_tx += 1;
        g.codec_stats.packets_tx += 1;
        g.codec_stats.plain_bytes_tx += plain.len() as u64;
        g.codec_stats.wire_bytes_tx += sealed.len() as u64;
        g.codec_stats.header_est_bytes_tx += L3_L4_OVERHEAD_UDP;
        g.codec_stats.json_equiv_bytes_tx += estimate_json_equiv_bytes(&env.payload);
        if let Some(ls) = g.link_stats.get_mut(&link.id) {
            ls.tx_packets += 1;
            ls.tx_wire_bytes += sealed.len() as u64;
            update_monthly_budget(ls, boot_u, now_u, L3_L4_OVERHEAD_UDP);
        }
    }
}

/// Zero-open-port encrypted OpenSSH stdio bidirectional link (works with BOTH `quota-node --stdio-peer` and legacy JSON!)
async fn run_ssh_stdio_link(
    state: Arc<RwLock<NodeState>>,
    link: LinkConfig,
    relay_tx: broadcast::Sender<(String, MeshEnvelope)>,
    relay_rx: &mut broadcast::Receiver<(String, MeshEnvelope)>,
) {
    loop {
        let remote_cmd = link
            .remote_cmd
            .clone()
            .unwrap_or_else(|| "/usr/local/bin/quota-node --stdio-peer".to_string());
        let mut cmd = tokio::process::Command::new("ssh");
        cmd.args([
            "-o",
            "BatchMode=yes",
            "-o",
            "ServerAliveInterval=25",
            "-o",
            "ServerAliveCountMax=3",
            &link.endpoint,
            &remote_cmd,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
        #[cfg(target_os = "windows")]
        {
            cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
        }

        let Ok(mut child) = cmd.spawn() else {
            mark_link_error(&state, &link.id, "failed to spawn ssh").await;
            tokio::time::sleep(Duration::from_secs(6)).await;
            continue;
        };

        let Some(mut stdin) = child.stdin.take() else {
            tokio::time::sleep(Duration::from_secs(5)).await;
            continue;
        };
        let Some(stdout) = child.stdout.take() else {
            tokio::time::sleep(Duration::from_secs(5)).await;
            continue;
        };

        let mut reader = BufReader::new(stdout).lines();
        let mut tx_delta = WireDeltaState::default();
        let mut rx_delta = WireDeltaState::default();
        let mut hb_iv = heartbeat_interval(&link.profile, false, true);
        let mut hb_timer = tokio::time::interval(hb_iv);
        let mut last_hb_sent = Instant::now();
        let coal_ms = effective_coalesce_ms(&link);
        let mut flush_iv = tokio::time::interval(Duration::from_millis(coal_ms.max(50)));
        let mut pending_batch: Vec<MeshEnvelope> = Vec::new();

        // Send full DictDefine handshake (self node + dynamic models) immediately!
        let hs_envs = build_dict_handshake_envs(&state).await;
        if write_ssh_qwire_batch(&state, &mut stdin, &link.id, &mut tx_delta, &hs_envs).await.is_err() {
            let _ = child.kill().await;
            continue;
        }
        let mut last_hb_seq = 0u64;

        loop {
            tokio::select! {
                line_res = reader.next_line() => {
                    match line_res {
                        Ok(Some(line)) => {
                            let s = line.trim();
                            if s.is_empty() { continue; }
                            let now_u = now_unix();
                            if s.starts_with('{') {
                                let mode = ingest_legacy_json_frame(&state, s, &link.endpoint).await;
                                let ack = format!("{{\"ok\":1,\"m\":\"{mode}\"}}\n");
                                if stdin.write_all(ack.as_bytes()).await.is_err() { break; }
                                let _ = stdin.flush().await;
                                let mut g = state.write().await;
                                if let Some(ls) = g.link_stats.get_mut(&link.id) {
                                    ls.online = true;
                                    ls.last_seen_unix = now_u;
                                    ls.rx_packets += 1;
                                    ls.rx_wire_bytes += s.len() as u64;
                                    ls.last_error = None;
                                }
                            } else if let Some(b64_part) = s.strip_prefix("QW1:") {
                                if let Ok(pkt) = B64.decode(b64_part) {
                                    let psk = state.read().await.config.cluster_psk.clone();
                                    let cipher = E2eeCipher::from_psk(&psk);
                                    if let Some(plains) = cipher.open_any(&pkt) {
                                        for (idx, plain) in plains.iter().enumerate() {
                                            if let Some(env) = rx_delta.decode_envelope(plain) {
                                                if let WirePayload::Heartbeat { echo_seq, .. } = env.payload {
                                                    if echo_seq == 0 || echo_seq == last_hb_seq {
                                                        let rtt = last_hb_sent.elapsed().as_secs_f64() * 1000.0;
                                                        if rtt < 10000.0 {
                                                            let mut g = state.write().await;
                                                            if let Some(ls) = g.link_stats.get_mut(&link.id) {
                                                                ls.rtt_ms = Some((rtt * 10.0).round() / 10.0);
                                                            }
                                                        }
                                                    }
                                                }
                                                let wire_share = if idx == 0 { s.len() as u64 + 1 } else { 0 };
                                                let hdr_share = if idx == 0 { L3_L4_OVERHEAD_TCP } else { 0 };
                                                handle_inbound_envelope(&state, &relay_tx, &link.id, &env, plain.len() as u64, wire_share, hdr_share, idx == 0, now_u).await;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        _ => break,
                    }
                }
                res = relay_rx.recv() => {
                    if let Ok((src_id, env)) = res {
                        if src_id == link.id || !topic_allowed(&link.send_topics, &env.payload) {
                            continue;
                        }
                        if coal_ms == 0 {
                            if write_ssh_qwire_batch(&state, &mut stdin, &link.id, &mut tx_delta, &[env]).await.is_err() {
                                break;
                            }
                        } else {
                            if matches!(env.payload, WirePayload::FlightDelta { .. }) {
                                pending_batch.retain(|e| !matches!(e.payload, WirePayload::FlightDelta { .. }) || e.origin_name != env.origin_name);
                            }
                            pending_batch.push(env);
                            if pending_batch.len() >= 16 {
                                let batch = std::mem::take(&mut pending_batch);
                                if write_ssh_qwire_batch(&state, &mut stdin, &link.id, &mut tx_delta, &batch).await.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                }
                _ = flush_iv.tick(), if !pending_batch.is_empty() => {
                    let batch = std::mem::take(&mut pending_batch);
                    if write_ssh_qwire_batch(&state, &mut stdin, &link.id, &mut tx_delta, &batch).await.is_err() {
                        break;
                    }
                }
                _ = hb_timer.tick() => {
                    let (env, throttled) = build_heartbeat_env(&state, &link.id, 0).await;
                    last_hb_seq = env.seq;
                    let idle = state.read().await.local_flights.is_empty();
                    last_hb_sent = Instant::now();
                    let mut batch = std::mem::take(&mut pending_batch);
                    batch.push(env);
                    if write_ssh_qwire_batch(&state, &mut stdin, &link.id, &mut tx_delta, &batch).await.is_err() {
                        break;
                    }
                    let next_iv = heartbeat_interval(&link.profile, throttled, idle);
                    if next_iv != hb_iv {
                        hb_iv = next_iv;
                        hb_timer = tokio::time::interval(hb_iv);
                    }
                }
            }
        }

        let _ = child.kill().await;
        mark_link_error(&state, &link.id, "ssh reconnecting").await;
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

async fn write_ssh_qwire_batch(
    state: &Arc<RwLock<NodeState>>,
    stdin: &mut tokio::process::ChildStdin,
    link_id: &str,
    tx_delta: &mut WireDeltaState,
    envs: &[MeshEnvelope],
) -> std::io::Result<()> {
    if envs.is_empty() {
        return Ok(());
    }
    let psk = state.read().await.config.cluster_psk.clone();
    let cipher = E2eeCipher::from_psk(&psk);
    let mut plains = Vec::with_capacity(envs.len());
    let mut plain_total = 0u64;
    let mut json_total = 0u64;
    for env in envs {
        let p = tx_delta.encode_envelope(env);
        plain_total += p.len() as u64;
        json_total += estimate_json_equiv_bytes(&env.payload);
        plains.push(p);
    }
    let sealed = cipher.seal_batch(&plains);
    let line = format!("QW1:{}\n", B64.encode(&sealed));
    stdin.write_all(line.as_bytes()).await?;
    stdin.flush().await?;
    let mut g = state.write().await;
    let now_u = now_unix();
    let boot_u = g.boot_unix;
    g.codec_stats.frames_tx += envs.len() as u64;
    g.codec_stats.packets_tx += 1;
    g.codec_stats.plain_bytes_tx += plain_total;
    // Count actual serialized SSH line bytes (including Base64 expansion — P1-18!)
    let wire_line_bytes = line.len() as u64;
    g.codec_stats.wire_bytes_tx += wire_line_bytes;
    g.codec_stats.header_est_bytes_tx += L3_L4_OVERHEAD_TCP;
    g.codec_stats.json_equiv_bytes_tx += json_total;
    if let Some(ls) = g.link_stats.get_mut(link_id) {
        ls.tx_packets += 1;
        ls.tx_wire_bytes += wire_line_bytes;
        update_monthly_budget(ls, boot_u, now_u, L3_L4_OVERHEAD_TCP);
    }
    Ok(())
}

/// Outbound WSS link with transparent `direct` / `system` / manual `http://` / manual `socks5://` proxy connector!
async fn run_wss_link(
    state: Arc<RwLock<NodeState>>,
    link: LinkConfig,
    relay_tx: broadcast::Sender<(String, MeshEnvelope)>,
    relay_rx: &mut broadcast::Receiver<(String, MeshEnvelope)>,
) {
    loop {
        let eff_proxy = state.read().await.config.effective_proxy(&link.proxy);
        let url_str = if link.endpoint.starts_with("ws://") || link.endpoint.starts_with("wss://") {
            link.endpoint.clone()
        } else {
            format!("ws://{}/mesh/ws", link.endpoint)
        };
        let Some((target_host, target_port)) = parse_ws_host_port(&url_str) else {
            mark_link_error(&state, &link.id, "invalid ws endpoint").await;
            tokio::time::sleep(Duration::from_secs(10)).await;
            continue;
        };

        let tcp_res = connect_tcp_with_proxy(&target_host, target_port, &eff_proxy).await;
        let Ok(tcp) = tcp_res else {
            mark_link_error(&state, &link.id, "connect/proxy failed").await;
            tokio::time::sleep(Duration::from_secs(5)).await;
            continue;
        };
        let _ = tcp.set_nodelay(true);

        let ws_res = tokio_tungstenite::client_async_tls(&url_str, tcp).await;
        let Ok((ws_stream, _)) = ws_res else {
            mark_link_error(&state, &link.id, "ws handshake failed").await;
            tokio::time::sleep(Duration::from_secs(5)).await;
            continue;
        };

        let (mut ws_tx, mut ws_rx) = ws_stream.split();
        let mut tx_delta = WireDeltaState::default();
        let mut rx_delta = WireDeltaState::default();
        let mut hb_iv = heartbeat_interval(&link.profile, false, true);
        let mut hb_timer = tokio::time::interval(hb_iv);
        let mut last_hb_sent = Instant::now();
        let mut last_hb_seq = 0u64;
        {
            let psk = state.read().await.config.cluster_psk.clone();
            let cipher = E2eeCipher::from_psk(&psk);
            let hs_plains: Vec<Vec<u8>> = build_dict_handshake_envs(&state)
                .await
                .iter()
                .map(|e| tx_delta.encode_envelope(e))
                .collect();
            let sealed = cipher.seal_batch(&hs_plains);
            let _ = ws_tx.send(Message::Binary(sealed.into())).await;
        }

        loop {
            tokio::select! {
                msg = ws_rx.next() => {
                    match msg {
                        Some(Ok(Message::Binary(pkt))) => {
                            let now_u = now_unix();
                            let psk = state.read().await.config.cluster_psk.clone();
                            let cipher = E2eeCipher::from_psk(&psk);
                            if let Some(plains) = cipher.open_any(&pkt) {
                                for (idx, plain) in plains.iter().enumerate() {
                                    if let Some(env) = rx_delta.decode_envelope(plain) {
                                        if let WirePayload::Heartbeat { echo_seq, .. } = env.payload {
                                            if echo_seq == 0 || echo_seq == last_hb_seq {
                                                let rtt = last_hb_sent.elapsed().as_secs_f64() * 1000.0;
                                                if rtt < 10000.0 {
                                                    let mut g = state.write().await;
                                                    if let Some(ls) = g.link_stats.get_mut(&link.id) {
                                                        ls.rtt_ms = Some((rtt * 10.0).round() / 10.0);
                                                    }
                                                }
                                            }
                                        }
                                        let wire_share = if idx == 0 { pkt.len() as u64 } else { 0 };
                                        let hdr_share = if idx == 0 { L3_L4_OVERHEAD_TCP } else { 0 };
                                        handle_inbound_envelope(&state, &relay_tx, &link.id, &env, plain.len() as u64, wire_share, hdr_share, idx == 0, now_u).await;
                                    }
                                }
                            }
                        }
                        Some(Ok(Message::Ping(p))) => {
                            let _ = ws_tx.send(Message::Pong(p)).await;
                        }
                        Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                        _ => {}
                    }
                }
                res = relay_rx.recv() => {
                    if let Ok((src_id, env)) = res {
                        if src_id == link.id || !topic_allowed(&link.send_topics, &env.payload) {
                            continue;
                        }
                        let psk = state.read().await.config.cluster_psk.clone();
                        let plain = tx_delta.encode_envelope(&env);
                        let sealed = E2eeCipher::from_psk(&psk).seal(&plain);
                        if ws_tx.send(Message::Binary(sealed.clone().into())).await.is_err() {
                            break;
                        }
                        let mut g = state.write().await;
                        let now_u = now_unix();
                        let boot_u = g.boot_unix;
                        g.codec_stats.frames_tx += 1;
                        g.codec_stats.packets_tx += 1;
                        g.codec_stats.plain_bytes_tx += plain.len() as u64;
                        g.codec_stats.wire_bytes_tx += sealed.len() as u64;
                        g.codec_stats.header_est_bytes_tx += L3_L4_OVERHEAD_TCP;
                        g.codec_stats.json_equiv_bytes_tx += estimate_json_equiv_bytes(&env.payload);
                        if let Some(ls) = g.link_stats.get_mut(&link.id) {
                            ls.tx_packets += 1;
                            ls.tx_wire_bytes += sealed.len() as u64;
                            update_monthly_budget(ls, boot_u, now_u, L3_L4_OVERHEAD_TCP);
                        }
                    }
                }
                _ = hb_timer.tick() => {
                    let (env, throttled) = build_heartbeat_env(&state, &link.id, 0).await;
                    last_hb_seq = env.seq;
                    let idle = state.read().await.local_flights.is_empty();
                    last_hb_sent = Instant::now();
                    let psk = state.read().await.config.cluster_psk.clone();
                    let plain = tx_delta.encode_envelope(&env);
                    let sealed = E2eeCipher::from_psk(&psk).seal(&plain);
                    if ws_tx.send(Message::Binary(sealed.clone().into())).await.is_err() {
                        break;
                    }
                    let mut g = state.write().await;
                    let now_u = now_unix();
                    let boot_u = g.boot_unix;
                    g.codec_stats.frames_tx += 1;
                    g.codec_stats.packets_tx += 1;
                    g.codec_stats.plain_bytes_tx += plain.len() as u64;
                    g.codec_stats.wire_bytes_tx += sealed.len() as u64;
                    g.codec_stats.header_est_bytes_tx += L3_L4_OVERHEAD_TCP;
                    g.codec_stats.json_equiv_bytes_tx += estimate_json_equiv_bytes(&env.payload);
                    if let Some(ls) = g.link_stats.get_mut(&link.id) {
                        ls.tx_packets += 1;
                        ls.tx_wire_bytes += sealed.len() as u64;
                        update_monthly_budget(ls, boot_u, now_u, L3_L4_OVERHEAD_TCP);
                    }
                    let next_iv = heartbeat_interval(&link.profile, throttled, idle);
                    if next_iv != hb_iv {
                        hb_iv = next_iv;
                        hb_timer = tokio::time::interval(hb_iv);
                    }
                }
            }
        }
        mark_link_error(&state, &link.id, "ws reconnecting").await;
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

/// Pure-Rust TCP connector supporting `"direct"`, `"system"` (env vars), manual `"http://host:port"` CONNECT, and `"socks5://host:port"`!
async fn connect_tcp_with_proxy(
    target_host: &str,
    target_port: u16,
    proxy_spec: &str,
) -> std::io::Result<TcpStream> {
    let resolved = if proxy_spec.eq_ignore_ascii_case("system") {
        std::env::var("ALL_PROXY")
            .or_else(|_| std::env::var("HTTPS_PROXY"))
            .or_else(|_| std::env::var("https_proxy"))
            .or_else(|_| std::env::var("HTTP_PROXY"))
            .or_else(|_| std::env::var("http_proxy"))
            .unwrap_or_else(|_| "direct".to_string())
    } else {
        proxy_spec.to_string()
    };

    let low = resolved.trim().to_lowercase();
    if low.is_empty() || low == "direct" || low == "none" {
        return TcpStream::connect((target_host, target_port)).await;
    }

    if let Some(rest) = low.strip_prefix("socks5://").or_else(|| low.strip_prefix("socks5h://")) {
        let proxy_addr = rest.trim_end_matches('/');
        let mut s = TcpStream::connect(proxy_addr).await?;
        // SOCKS5 greeting: version=5, 1 auth method (0=no auth)
        s.write_all(&[0x05, 0x01, 0x00]).await?;
        let mut rep = [0u8; 2];
        s.read_exact(&mut rep).await?;
        if rep[0] != 0x05 || rep[1] != 0x00 {
            return Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "socks5 auth failed"));
        }
        // CONNECT domain request
        let hb = target_host.as_bytes();
        let mut req = Vec::with_capacity(7 + hb.len());
        req.extend_from_slice(&[0x05, 0x01, 0x00, 0x03, hb.len() as u8]);
        req.extend_from_slice(hb);
        req.extend_from_slice(&target_port.to_be_bytes());
        s.write_all(&req).await?;
        let mut head = [0u8; 4];
        s.read_exact(&mut head).await?;
        if head[1] != 0x00 {
            return Err(std::io::Error::new(std::io::ErrorKind::ConnectionRefused, "socks5 connect failed"));
        }
        // Drain bound addr
        match head[3] {
            0x01 => { let mut b = [0u8; 6]; s.read_exact(&mut b).await?; }
            0x03 => {
                let mut l = [0u8; 1]; s.read_exact(&mut l).await?;
                let mut b = vec![0u8; l[0] as usize + 2]; s.read_exact(&mut b).await?;
            }
            0x04 => { let mut b = [0u8; 18]; s.read_exact(&mut b).await?; }
            _ => {}
        }
        return Ok(s);
    }

    if let Some(rest) = low.strip_prefix("http://").or_else(|| low.strip_prefix("https://")) {
        let proxy_addr = rest.trim_end_matches('/');
        let mut s = TcpStream::connect(proxy_addr).await?;
        let req = format!(
            "CONNECT {target_host}:{target_port} HTTP/1.1\r\nHost: {target_host}:{target_port}\r\nProxy-Connection: Keep-Alive\r\n\r\n"
        );
        s.write_all(req.as_bytes()).await?;
        let mut buf = [0u8; 512];
        let n = s.read(&mut buf).await?;
        let resp = String::from_utf8_lossy(&buf[..n]);
        if !resp.contains(" 200") {
            return Err(std::io::Error::new(std::io::ErrorKind::ConnectionRefused, "http proxy CONNECT rejected"));
        }
        return Ok(s);
    }

    TcpStream::connect((target_host, target_port)).await
}

fn parse_ws_host_port(url: &str) -> Option<(String, u16)> {
    let (default_port, rest) = if let Some(r) = url.strip_prefix("wss://") {
        (443u16, r)
    } else if let Some(r) = url.strip_prefix("ws://") {
        (80u16, r)
    } else {
        return None;
    };
    let authority = rest.split('/').next()?;
    if let Some((h, p)) = authority.rsplit_once(':') {
        Some((h.to_string(), p.parse().ok()?))
    } else {
        Some((authority.to_string(), default_port))
    }
}

async fn build_heartbeat_env(
    state: &Arc<RwLock<NodeState>>,
    link_id: &str,
    echo_seq: u64,
) -> (MeshEnvelope, bool) {
    let mut g = state.write().await;
    let self_id = g.config.node_id.clone();
    let (oid, _) = g.interner.intern_node(&self_id);
    let seq = g.next_seq();
    let inc = g.incarnation;
    let throttled = g
        .link_stats
        .get(link_id)
        .map(|l| l.budget_throttled)
        .unwrap_or(false);
    let mode_code = match g.config.peer_sync_mode.as_str() {
        "turbo" | "realtime" => 1,
        "eco" => 2,
        _ => 0,
    };
    let env = MeshEnvelope {
        origin_id: oid,
        origin_name: g.config.node_id.clone(),
        incarnation: inc,
        seq,
        ttl: 1,
        ts_ds: (now_unix() * 10.0).round() as i64,
        payload: WirePayload::Heartbeat {
            active_flights: g.local_flights.len() as u16,
            mode_code,
            echo_seq,
        },
    };
    (env, throttled)
}

async fn mark_link_error(state: &Arc<RwLock<NodeState>>, link_id: &str, err: &str) {
    let mut g = state.write().await;
    if let Some(ls) = g.link_stats.get_mut(link_id) {
        ls.online = false;
        ls.last_error = Some(err.to_string());
    }
}

/// Headless `--stdio-peer` server mode (run over SSH on VPS or remote laptop with ZERO open ports!)
pub async fn run_stdio_peer_loop(
    state: Arc<RwLock<NodeState>>,
    relay_tx: broadcast::Sender<(String, MeshEnvelope)>,
) {
    let mut relay_rx = relay_tx.subscribe();
    let mut stdin_lines = BufReader::new(tokio::io::stdin()).lines();
    let mut stdout = tokio::io::stdout();
    let mut tx_delta = WireDeltaState::default();
    let mut rx_delta = WireDeltaState::default();

    // Send full node + dynamic model dictionary handshake so upstream registers our exact node_id!
    {
        let psk = state.read().await.config.cluster_psk.clone();
        let cipher = E2eeCipher::from_psk(&psk);
        let hs_plains: Vec<Vec<u8>> = build_dict_handshake_envs(&state)
            .await
            .iter()
            .map(|e| tx_delta.encode_envelope(e))
            .collect();
        let sealed = cipher.seal_batch(&hs_plains);
        let out_line = format!("QW1:{}\n", B64.encode(&sealed));
        let _ = stdout.write_all(out_line.as_bytes()).await;
        let _ = stdout.flush().await;
    }

    loop {
        tokio::select! {
            line_res = stdin_lines.next_line() => {
                match line_res {
                    Ok(Some(line)) => {
                        let s = line.trim();
                        if let Some(b64_part) = s.strip_prefix("QW1:") {
                            if let Ok(pkt) = B64.decode(b64_part) {
                                let psk = state.read().await.config.cluster_psk.clone();
                                let cipher = E2eeCipher::from_psk(&psk);
                                if let Some(plains) = cipher.open_any(&pkt) {
                                    let now_u = now_unix();
                                    let mut ack_hb_seq: Option<u64> = None;
                                    for (idx, plain) in plains.iter().enumerate() {
                                        if let Some(env) = rx_delta.decode_envelope(plain) {
                                            if matches!(env.payload, WirePayload::Heartbeat { .. }) {
                                                ack_hb_seq = Some(env.seq);
                                            }
                                            let wire_share = if idx == 0 { s.len() as u64 + 1 } else { 0 };
                                            let hdr_share = if idx == 0 { L3_L4_OVERHEAD_TCP } else { 0 };
                                            handle_inbound_envelope(&state, &relay_tx, "stdio-upstream", &env, plain.len() as u64, wire_share, hdr_share, idx == 0, now_u).await;
                                        }
                                    }
                                    if let Some(echo) = ack_hb_seq {
                                        let (ack_env, _) = build_heartbeat_env(&state, "stdio-upstream", echo).await;
                                        let sealed = cipher.seal(&tx_delta.encode_envelope(&ack_env));
                                        let out_line = format!("QW1:{}\n", B64.encode(&sealed));
                                        if stdout.write_all(out_line.as_bytes()).await.is_err() { break; }
                                        let _ = stdout.flush().await;
                                    }
                                }
                            }
                        }
                    }
                    _ => break,
                }
            }
            res = relay_rx.recv() => {
                if let Ok((src_id, env)) = res {
                    if src_id == "stdio-upstream" {
                        continue;
                    }
                    let psk = state.read().await.config.cluster_psk.clone();
                    let sealed = E2eeCipher::from_psk(&psk).seal(&tx_delta.encode_envelope(&env));
                    let out_line = format!("QW1:{}\n", B64.encode(&sealed));
                    if stdout.write_all(out_line.as_bytes()).await.is_err() { break; }
                    let _ = stdout.flush().await;
                }
            }
        }
    }
}
