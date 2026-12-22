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
    SEND_BATCH_FRAMES,
};
use crate::config::{LinkConfig, LinkTransport, SyncProfile, SyncTopic};
use crate::fitting::UBP_PER_BP;
use crate::state::{ActiveFlight, BudgetTier, LinkLiveStats, NodeState};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpStream, UdpSocket};
use tokio::sync::{broadcast, RwLock};
use tokio_tungstenite::tungstenite::Message;

const L3_L4_OVERHEAD_UDP: u64 = 64;
pub(crate) const L3_L4_OVERHEAD_TCP: u64 = 52;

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

fn account_tx(
    state: &mut NodeState,
    link_id: &str,
    frames: &[Vec<u8>],
    wire_bytes: u64,
    header_bytes: u64,
    json_bytes: u64,
) {
    let stats = &mut state.codec_stats;
    let plain_bytes = frames
        .iter()
        .map(|p| p.len() as u64)
        .fold(0u64, u64::saturating_add);
    stats.frames_tx = stats.frames_tx.saturating_add(frames.len() as u64);
    stats.packets_tx = stats.packets_tx.saturating_add(1);
    stats.plain_bytes_tx = stats.plain_bytes_tx.saturating_add(plain_bytes);
    stats.wire_bytes_tx = stats.wire_bytes_tx.saturating_add(wire_bytes);
    stats.header_est_bytes_tx = stats.header_est_bytes_tx.saturating_add(header_bytes);
    stats.json_equiv_bytes_tx = stats.json_equiv_bytes_tx.saturating_add(json_bytes);
    if let Some(link) = state.link_stats.get_mut(link_id) {
        link.tx_packets = link.tx_packets.saturating_add(1);
        link.tx_wire_bytes = link.tx_wire_bytes.saturating_add(wire_bytes);
        link.tx_header_bytes = link.tx_header_bytes.saturating_add(header_bytes);
        state.record_traffic(link_id, now_unix(), true, wire_bytes, header_bytes);
    }
}

/// Core Mesh Supervisor: drains `state.outbound_queue` into broadcast bus, runs UDP listeners & link workers
pub async fn run_mesh_supervisor(
    state: Arc<RwLock<NodeState>>,
    relay_tx: broadcast::Sender<(String, MeshEnvelope)>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) {
    let mut workers = tokio::task::JoinSet::new();
    // 1. Event-driven outbound queue drainer using tokio::sync::Notify (ZERO 20ms idle polling! P1-20)
    {
        let st = state.clone();
        let tx = relay_tx.clone();
        let notify = state.read().await.outbound_notify.clone();
        workers.spawn(async move {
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

    // Sample every 30s. Ignore small RTT jitter and the gossip traffic itself.
    {
        let st = state.clone();
        let tx = relay_tx.clone();
        workers.spawn(async move {
            let mut iv = tokio::time::interval(Duration::from_secs(30));
            let mut previous = Vec::new();
            let mut last_digest = iv.tick().await;
            loop {
                let tick = iv.tick().await;
                let digest_env = {
                    let mut g = st.write().await;
                    let now_u = now_unix();
                    let self_id = g.config.node_id.clone();
                    let oid = g.local_id;
                    let mut edges = Vec::new();
                    for lk in g.config.links.iter().take(crate::codec::MAX_WIRE_DIGESTS) {
                        let st_opt = g.link_stats.get(&lk.id);
                        let age = st_opt
                            .map(|s| {
                                if s.last_seen_unix > 0.0 {
                                    (now_u - s.last_seen_unix).max(0.0)
                                } else {
                                    9999.0
                                }
                            })
                            .unwrap_or(9999.0);
                        edges.push(LinkDigestEntry {
                            peer_name: lk.peer_name.clone(),
                            transport_code: transport_to_code(
                                &format!("{:?}", lk.transport).to_lowercase(),
                            ),
                            online: st_opt.map(|s| s.online && age < 150.0).unwrap_or(false),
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
                    if edges.is_empty() || !digest_due(&previous, &edges, tick - last_digest) {
                        None
                    } else {
                        previous.clone_from(&edges);
                        last_digest = tick;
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

    // 2. Reconcile listener ownership independently of outbound link workers.
    {
        let st = state.clone();
        let tx = relay_tx.clone();
        workers.spawn(async move {
            run_udp_listener(st, tx, format!("{}:31750", std::net::Ipv4Addr::UNSPECIFIED)).await;
        });
    }

    // 3. Legacy JSON UDP 3175 listener (100% backwards compatibility with existing quota_peer_agent.exe!)
    {
        let st = state.clone();
        workers.spawn(async move {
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
    let mut running_links: HashMap<String, tokio::task::AbortHandle> = HashMap::new();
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
                let handle = workers.spawn(async move {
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

        while workers.try_join_next().is_some() {}
        tokio::select! {
            _ = shutdown.wait_for(|&stop| stop) => break,
            _ = tokio::time::sleep(Duration::from_secs(2)) => {}
        }
    }
    workers.shutdown().await;
}

async fn run_udp_listener(
    st: Arc<RwLock<NodeState>>,
    tx: broadcast::Sender<(String, MeshEnvelope)>,
    default_bind: String,
) {
    loop {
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
                default_bind.clone()
            } else {
                String::new()
            }
        };
        if bind_addr.is_empty() {
            tokio::time::sleep(Duration::from_secs(2)).await;
            continue;
        }
        let Ok(sock) = UdpSocket::bind(&bind_addr).await else {
            eprintln!("[quota-node] UDP mesh bind warning on {bind_addr}");
            tokio::time::sleep(Duration::from_secs(2)).await;
            continue;
        };
        let sock = Arc::new(sock);
        let mut rx_states: HashMap<String, WireDeltaState> = HashMap::new();
        let mut buf = vec![0u8; 65536];
        let mut reconcile = tokio::time::interval(Duration::from_secs(2));
        loop {
            let received = tokio::select! {
                res=sock.recv_from(&mut buf)=>res,
                _=reconcile.tick()=>{
                    let g=st.read().await;
                    if g.config.udp_bind.is_empty()
                        && !g.config.links.iter().any(|l| l.enabled && l.transport == LinkTransport::LanUdp) {
                        break;
                    }
                    continue;
                }
            };
            let Ok((n, addr)) = received else {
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
            for (idx, (env, plain_len)) in datagram_frames(delta, &plains).enumerate() {
                if matches!(env.payload, WirePayload::Heartbeat { .. }) {
                    last_ts_ds = env.ts_ds;
                    last_hb_seq = env.seq;
                    need_ack = true;
                }
                let wire_share = if idx == 0 { n as u64 } else { 0 };
                let hdr_share = if idx == 0 { L3_L4_OVERHEAD_UDP } else { 0 };
                handle_inbound_envelope(
                    &st,
                    &tx,
                    &addr_key,
                    &env,
                    plain_len,
                    wire_share,
                    hdr_share,
                    idx == 0,
                    now_u,
                )
                .await;
            }
            if need_ack {
                // P1-17: Acknowledge ONLY Heartbeats with matching echo_seq so RTT never reads stale data ACKs!
                let ack_env = {
                    let mut g = st.write().await;
                    let oid = g.local_id;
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
                let ack_wire = cipher.seal_batch(&ack_delta.encode_link(&[ack_env]));
                let _ = sock.send_to(&ack_wire, addr).await;
            }
        }
    }
}

// A failed delta invalidates the rest of this datagram only.
fn datagram_frames<'a>(
    delta: &'a mut WireDeltaState,
    plains: &'a [Vec<u8>],
) -> impl Iterator<Item = (MeshEnvelope, u64)> + 'a {
    plains
        .iter()
        .map_while(|p| Some((delta.decode_envelope(p)?, p.len() as u64)))
}

// Every caller must disconnect on None. A fresh connection owns a new
// dictionary and delta baseline. Do not apply a partially decoded batch.
pub(crate) fn stream_frames(
    cipher: &E2eeCipher,
    delta: &mut WireDeltaState,
    packet: &[u8],
) -> Option<Vec<(MeshEnvelope, u64)>> {
    let decoded = cipher
        .open_any(packet)
        .filter(|frames| !frames.is_empty())
        .and_then(|frames| {
            frames
                .into_iter()
                .map(|p| Some((delta.decode_envelope(&p)?, p.len() as u64)))
                .collect()
        });
    if decoded.is_none() {
        eprintln!("[quota-node] invalid stream batch, disconnecting");
    }
    decoded
}

async fn ssh_frames(
    state: &RwLock<NodeState>,
    delta: &mut WireDeltaState,
    line: &str,
) -> Option<Vec<(MeshEnvelope, u64)>> {
    let cipher = E2eeCipher::from_psk(&state.read().await.config.cluster_psk);
    stream_frames(&cipher, delta, &line_packet(line)?)
}

fn line_packet(line: &str) -> Option<Vec<u8>> {
    let packet = line
        .trim()
        .strip_prefix("QW1:")
        .and_then(|s| B64.decode(s).ok());
    if packet.is_none() {
        eprintln!("[quota-node] invalid QWIRE line, disconnecting");
    }
    packet
}

// Config files written by older versions may already contain a reserved ID.
// A process-wide counter also keeps simultaneous inbound sessions distinct.
pub(crate) async fn inbound_id(state: &RwLock<NodeState>, prefix: &str) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let g = state.read().await;
    loop {
        let id = format!("{}{}", prefix, NEXT.fetch_add(1, Ordering::Relaxed));
        if !g.link_stats.contains_key(&id) {
            return id;
        }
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
    let mut relay = None;
    {
        let mut g = state.write().await;
        g.codec_stats.frames_rx = g.codec_stats.frames_rx.saturating_add(1);
        g.codec_stats.plain_bytes_rx = g.codec_stats.plain_bytes_rx.saturating_add(plain_bytes);
        if count_packet {
            g.codec_stats.packets_rx = g.codec_stats.packets_rx.saturating_add(1);
        }
        g.codec_stats.wire_bytes_rx = g.codec_stats.wire_bytes_rx.saturating_add(wire_bytes);
        g.codec_stats.header_est_bytes_rx = g
            .codec_stats
            .header_est_bytes_rx
            .saturating_add(header_overhead);
        g.codec_stats.json_equiv_bytes_rx = g
            .codec_stats
            .json_equiv_bytes_rx
            .saturating_add(estimate_json_equiv_bytes(&env.payload));

        // Check topic filter if this came from a configured link
        let source = g.config.links.iter().find(|l| l.id == source_link_id);
        let allowed = source.is_none_or(|l| topic_allowed(&l.recv_topics, &env.payload));
        let relay_enabled = source.is_none_or(|l| l.relay_forward);
        let fresh = allowed && g.ingest_remote_with_relay(env, now_u, relay_enabled);
        if fresh
            && env.ttl > 1
            && relay_enabled
            && !matches!(
                env.payload,
                WirePayload::DictDefine { .. } | WirePayload::Heartbeat { .. }
            )
        {
            g.codec_stats.relayed_frames = g.codec_stats.relayed_frames.saturating_add(1);
            let mut forwarded = env.clone();
            forwarded.ttl -= 1;
            // Ingestion normalizes a copy. Strip legacy weight flags from
            // the forwarded envelope too, without changing its version.
            if let WirePayload::CurveCrdt {
                kappa_weight,
                kappa_ubp_per_ktok,
                ..
            } = &mut forwarded.payload
            {
                crate::fitting::normalize_curve_kappa(kappa_weight, kappa_ubp_per_ktok);
            }
            relay = Some(forwarded);
        }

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
        if ls.peer_name.is_empty() {
            ls.peer_name = env.origin_name.clone();
        }
        if count_packet {
            ls.rx_packets = ls.rx_packets.saturating_add(1);
            ls.rx_header_bytes = ls.rx_header_bytes.saturating_add(header_overhead);
        }
        ls.rx_wire_bytes = ls.rx_wire_bytes.saturating_add(wire_bytes);
        if fresh {
            ls.online = true;
            ls.last_seen_unix = now_u;
            update_link_flights(ls, env);
        }
        g.record_traffic(
            source_link_id,
            now_u,
            false,
            wire_bytes,
            if count_packet { header_overhead } else { 0 },
        );
    }

    if let Some(fwd) = relay {
        let _ = relay_tx.send((source_link_id.to_string(), fwd));
    }
}

fn update_link_flights(ls: &mut LinkLiveStats, env: &MeshEnvelope) {
    if matches!(
        env.payload,
        WirePayload::FlightDelta { .. } | WirePayload::Heartbeat { .. }
    ) {
        let source = (env.origin_name.clone(), env.incarnation);
        if ls.flight_source.as_ref() != Some(&source) {
            ls.models.clear();
            ls.flight_source = Some(source);
        }
    }
    if let WirePayload::FlightDelta { ref flights } = env.payload {
        ls.active_flights = flights.len();
        let mut models: Vec<_> = flights.iter().map(|f| f.2.as_str()).collect();
        models.sort_unstable();
        models.dedup();
        ls.models = models.join(", ");
    } else if let WirePayload::Heartbeat { active_flights, .. } = env.payload {
        ls.active_flights = active_flights as usize;
        if active_flights == 0 {
            ls.models.clear();
        }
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
    if g.shutting_down || !g.store.writable() {
        return "storage_error".to_owned();
    }
    let mut fl_list = Vec::new();
    let mut model_names = Vec::new();
    if let Some(arr) = val.get("fl").and_then(|v| v.as_array()) {
        for (i, item) in arr.iter().enumerate() {
            if let Some(tup) = item.as_array() {
                let ch = tup.first().and_then(|v| v.as_str()).unwrap_or("c");
                let model = tup.get(1).and_then(|v| v.as_str()).unwrap_or("gpt-5");
                let started = tup.get(2).and_then(|v| v.as_f64()).unwrap_or(now_u);
                let inf = tup.get(3).and_then(|v| v.as_i64()).unwrap_or(1) != 0;
                let pool = PoolCode::from_channel_and_model(ch, model);
                model_names.push(model.to_string());
                fl_list.push(ActiveFlight {
                    flight_id: format!("peer:{}:{}:{}", peer_id, pool.as_str(), i),
                    origin_node: peer_id.clone(),
                    is_local: false,
                    incarnation: 0,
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
    if fl_list.iter().any(|f| f.pool == PoolCode::Claude) {
        g.note_claude_activity();
    }
    g.remote_flights.insert(peer_id.clone(), fl_list);

    if let Some(d_arr) = val.get("d").and_then(|v| v.as_array()) {
        for item in d_arr {
            if let Some(tup) = item.as_array() {
                let t = tup.first().and_then(|v| v.as_f64()).unwrap_or(now_u);
                let ch = tup.get(1).and_then(|v| v.as_str()).unwrap_or("c");
                let model = tup.get(2).and_then(|v| v.as_str()).unwrap_or("gpt-5");
                let bp = tup.get(3).and_then(|v| v.as_f64()).unwrap_or(0.0);
                let elapsed = tup.get(4).and_then(|v| v.as_f64()).unwrap_or(12.0);
                let pool = PoolCode::from_channel_and_model(ch, model);
                let ubp = (bp * UBP_PER_BP as f64).round() as i64;
                let el_ds = (elapsed * 10.0).round().clamp(15.0, 900.0) as u32;
                let pred = g.fitter.predict_step_ubp(model, pool, el_ds);
                if g.record_debit(
                    &peer_id,
                    model,
                    crate::codec::ColumnarDebitRecord {
                        source_version: None,
                        event_ordinal: 0,
                        ts_ds: (t * 10.0).round() as i64,
                        origin_id: 0,
                        pool,
                        model_id: 0,
                        elapsed_ds: el_ds,
                        actual_ubp: ubp,
                        pred_ubp: pred,
                        prefill_share_permille: 720,
                        equiv_out_tokens: 0,
                    },
                )
                .is_none()
                {
                    return "storage_error".to_owned();
                }
            }
        }
    }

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
    ls.rx_packets = ls.rx_packets.saturating_add(1);
    ls.rx_wire_bytes = ls.rx_wire_bytes.saturating_add(raw_json.len() as u64);
    ls.rx_header_bytes = ls.rx_header_bytes.saturating_add(L3_L4_OVERHEAD_TCP);
    ls.active_flights = fl_cnt;
    ls.models = model_names.join(",");
    g.record_traffic(
        &peer_id,
        now_u,
        false,
        raw_json.len() as u64,
        L3_L4_OVERHEAD_TCP,
    );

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

fn consume_echo(pending: &mut u64, echo: u64) -> bool {
    if echo == 0 || echo != *pending {
        return false;
    }
    *pending = 0;
    true
}

fn topology_changed(old: &[LinkDigestEntry], new: &[LinkDigestEntry]) -> bool {
    old.len() != new.len()
        || old.iter().zip(new).any(|(a, b)| {
            a.peer_name != b.peer_name
                || a.transport_code != b.transport_code
                || a.online != b.online
        })
}

fn digest_due(old: &[LinkDigestEntry], new: &[LinkDigestEntry], age: Duration) -> bool {
    age >= Duration::from_secs(120)
        || topology_changed(old, new)
        || old.iter().zip(new).any(|(a, b)| {
            a.rtt_x10_ms.abs_diff(b.rtt_x10_ms) >= 100.max(a.rtt_x10_ms / 4)
                || a.tx_bytes
                    .abs_diff(b.tx_bytes)
                    .saturating_add(a.rx_bytes.abs_diff(b.rx_bytes))
                    >= 4096
                || a.monthly_cap_x10_mb != b.monthly_cap_x10_mb
        })
}

fn heartbeat_interval(profile: &SyncProfile, tier: BudgetTier, idle: bool) -> Duration {
    let base = match profile {
        SyncProfile::Turbo => 2,
        SyncProfile::LowBw if idle => 60,
        SyncProfile::Eco if idle => 90,
        _ => 20,
    };
    let floor = match tier {
        BudgetTier::Normal => 0,
        BudgetTier::Coalesce => 45,
        BudgetTier::Throttled if !idle => 60,
        BudgetTier::Throttled | BudgetTier::HardCap => 120,
    };
    Duration::from_secs(base.max(floor))
}

pub(crate) fn effective_coalesce_ms(link: &LinkConfig, tier: BudgetTier) -> u64 {
    let base = if link.coalesce_ms > 0 {
        link.coalesce_ms
    } else {
        match link.profile {
            SyncProfile::Turbo => 0,
            SyncProfile::LowBw => 300,
            SyncProfile::Eco => 800,
        }
    };
    base.max(match tier {
        BudgetTier::Normal => 0,
        BudgetTier::Coalesce => 2500,
        BudgetTier::Throttled | BudgetTier::HardCap => 10000,
    })
}

fn batch_limit(tier: BudgetTier) -> usize {
    match tier {
        BudgetTier::Normal => 16,
        BudgetTier::Coalesce => 32,
        BudgetTier::Throttled | BudgetTier::HardCap => 64,
    }
}

fn critical(payload: &WirePayload) -> bool {
    matches!(
        payload,
        WirePayload::DictDefine { .. }
            | WirePayload::AnchorResidual { .. }
            | WirePayload::Heartbeat { .. }
    )
}

// Remove the superseded snapshot and append its replacement in sequence
// order. Debit events and dictionary definitions are never interchangeable.
fn coalesce_push(batch: &mut Vec<MeshEnvelope>, env: MeshEnvelope) {
    use WirePayload::*;
    let previous = batch
        .iter()
        .position(|old| match (&old.payload, &env.payload) {
            (FlightDelta { .. }, FlightDelta { .. }) | (LinkDigest { .. }, LinkDigest { .. }) => {
                old.origin_name == env.origin_name
            }
            (AnchorResidual { pool: a, .. }, AnchorResidual { pool: b, .. }) => a == b,
            (CurveCrdt { model_name: a, .. }, CurveCrdt { model_name: b, .. }) => {
                old.origin_name == env.origin_name && a == b
            }
            _ => false,
        });
    if let Some(i) = previous {
        let old = &batch[i];
        if matches!(env.payload, CurveCrdt { .. })
            && (old.incarnation, old.seq) >= (env.incarnation, env.seq)
        {
            return;
        }
        batch.remove(i);
    }
    batch.push(env);
}

#[derive(Default)]
struct Outbox {
    batch: Vec<MeshEnvelope>,
    started: Option<Instant>,
    last_hb: Option<Instant>,
    last_hb_seq: u64,
    digests: HashMap<String, (Vec<LinkDigestEntry>, Instant)>,
}

impl Outbox {
    fn filter(&mut self, tier: BudgetTier) {
        self.batch.retain(|env| {
            if tier == BudgetTier::HardCap {
                return critical(&env.payload);
            }
            if let WirePayload::LinkDigest { edges } = &env.payload {
                if let Some((previous, sent)) = self.digests.get(&env.origin_name) {
                    // A suppressed update may be followed by 120s of silence.
                    // Leave 15s for coalescing and delivery before the 180s expiry.
                    if tier == BudgetTier::Throttled
                        && sent.elapsed() < Duration::from_secs(45)
                        && !topology_changed(previous, edges)
                    {
                        return false;
                    }
                }
                self.digests
                    .insert(env.origin_name.clone(), (edges.clone(), Instant::now()));
            }
            true
        });
    }

    // Cancellation-safe when select! services an inbound frame: queued
    // envelopes and the deadline of the first one live outside the future.
    async fn next(
        &mut self,
        state: &RwLock<NodeState>,
        link: &LinkConfig,
        rx: &mut broadcast::Receiver<(String, MeshEnvelope)>,
    ) -> Vec<MeshEnvelope> {
        loop {
            let (tier, idle) = {
                let g = state.read().await;
                let stats = g.link_stats.get(&link.id);
                if link.transport != LinkTransport::LanUdp
                    && stats.is_some_and(|s| {
                        s.monthly_cap_mb > 0.0 && s.monthly_actual_mb >= s.monthly_cap_mb
                    })
                {
                    // Close both directions once the actual allowance is gone.
                    return Vec::new();
                }
                (
                    stats.map(|s| s.budget_tier).unwrap_or_default(),
                    g.local_flights.is_empty(),
                )
            };
            if tier == BudgetTier::HardCap && self.last_hb.is_none() {
                // A reconnect already sends an identity. Don't send another
                // immediate keepalive on every reconnect at the hard cap.
                self.last_hb = Some(Instant::now());
            }
            let interval = heartbeat_interval(&link.profile, tier, idle);
            let hb_wait = self
                .last_hb
                .map(|t| interval.saturating_sub(t.elapsed()))
                .unwrap_or_default();
            let mut wait = hb_wait;
            if let Some(start) = self.started {
                let window = Duration::from_millis(effective_coalesce_ms(link, tier));
                wait = wait.min(window.saturating_sub(start.elapsed()));
            }
            if wait.is_zero() || self.batch.len() >= batch_limit(tier) {
                if hb_wait.is_zero() {
                    let mut g = state.write().await;
                    let hb = build_heartbeat_env(&mut g, 0);
                    self.last_hb = Some(Instant::now());
                    self.last_hb_seq = hb.seq;
                    self.batch.push(hb);
                }
                self.filter(tier);
                self.started = None;
                if !self.batch.is_empty() {
                    return std::mem::take(&mut self.batch);
                }
                continue;
            }
            tokio::select! {
                _ = tokio::time::sleep(wait) => {}
                result = rx.recv() => match result {
                    Ok((src, env)) if src != link.id && topic_allowed(&link.send_topics, &env.payload)
                        && (tier != BudgetTier::HardCap || critical(&env.payload)) => {
                        self.started.get_or_insert_with(Instant::now);
                        // Keep only the final flight snapshot per origin, even
                        // through long throttled windows.
                        coalesce_push(&mut self.batch, env);
                    }
                    Err(broadcast::error::RecvError::Closed) => return Vec::new(),
                    _ => {}
                }
            }
        }
    }

    fn rtt(&mut self, echo: u64) -> Option<f64> {
        if !consume_echo(&mut self.last_hb_seq, echo) {
            return None;
        }
        let rtt = self.last_hb?.elapsed().as_secs_f64() * 1000.0;
        (rtt < 10000.0).then(|| (rtt * 10.0).round() / 10.0)
    }
}

pub async fn build_dict_handshake_envs(state: &Arc<RwLock<NodeState>>) -> Vec<MeshEnvelope> {
    dict_handshake(&*state.read().await, true)
}

fn dict_handshake(g: &NodeState, include_models: bool) -> Vec<MeshEnvelope> {
    let self_id = g.config.node_id.clone();
    let oid = g.local_id;
    let inc = g.incarnation;
    let ts_ds = (now_unix() * 10.0).round() as i64;
    let mut out = Vec::new();
    let seq0 = 0;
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
    if !include_models {
        // encode_link defines dynamic models on first use.
        return out;
    }
    // Also announce all dynamic models (>8) so peer resolves them accurately across restarts!
    let dyn_models: Vec<(u16, String)> = g
        .interner
        .all_models()
        .into_iter()
        .filter(|(id, _)| *id > 8)
        .collect();
    for (mid, mname) in dyn_models {
        let seq = 0;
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

fn stream_packet(cipher: &E2eeCipher, frames: &[Vec<u8>], ssh: bool) -> Vec<u8> {
    let sealed = cipher.seal_batch(frames);
    if ssh {
        format!("QW1:{}\n", B64.encode(sealed)).into_bytes()
    } else {
        sealed
    }
}

// Do not open SSH/TLS connections in a retry loop while a link cannot
// afford even its identity. The writer still reserves the exact cost.
async fn outbound_handshake(
    state: &Arc<RwLock<NodeState>>,
    link: &LinkConfig,
) -> Vec<MeshEnvelope> {
    loop {
        {
            let g = state.read().await;
            let hard = g
                .link_stats
                .get(&link.id)
                .is_some_and(|s| s.budget_tier == BudgetTier::HardCap);
            let envs = dict_handshake(&g, !hard);
            if !hard {
                return envs;
            }
            let frames = WireDeltaState::default().encode_link(&envs);
            let cipher = E2eeCipher::from_psk(&g.config.cluster_psk);
            let identity =
                stream_packet(&cipher, &frames, link.transport == LinkTransport::SshStdio);
            if g.available_tx(&link.id, now_unix())
                >= (identity.len() as u64 + L3_L4_OVERHEAD_TCP) as f64
            {
                return envs;
            }
        }
        mark_link_error(state, &link.id, "waiting for traffic budget").await;
        tokio::time::sleep(Duration::from_secs(30)).await;
    }
}

async fn run_udp_link(
    state: Arc<RwLock<NodeState>>,
    link: LinkConfig,
    relay_rx: &mut broadcast::Receiver<(String, MeshEnvelope)>,
) {
    let Ok(sock) = UdpSocket::bind((std::net::Ipv4Addr::UNSPECIFIED, 0)).await else {
        return;
    };
    let mut outbox = Outbox::default();
    let mut ack_buf = [0u8; 4096];
    let mut tx_delta = WireDeltaState::default();

    loop {
        let batch = outbox.next(&state, &link, relay_rx).await;
        if batch.is_empty() {
            return;
        }
        for env in batch {
            let t0 = Instant::now();
            if !send_udp_envelope(&state, &sock, &link, &mut tx_delta, &env).await
                || !matches!(env.payload, WirePayload::Heartbeat { .. })
            {
                continue;
            }
            let expected_seq = env.seq;
            // Drain until matching echo_seq or 600ms timeout (P1-17)
            let deadline = Instant::now() + Duration::from_millis(600);
            let psk = state.read().await.config.cluster_psk.clone();
            let cipher = E2eeCipher::from_psk(&psk);
            while let Some(rem) = deadline.checked_duration_since(Instant::now()) {
                let Ok(Ok((n, _))) = tokio::time::timeout(rem, sock.recv_from(&mut ack_buf)).await
                else {
                    break;
                };
                if let Some(plains) = cipher.open_any(&ack_buf[..n]) {
                    let mut d = WireDeltaState::default();
                    if let Some((ack, _)) = datagram_frames(&mut d, &plains).last() {
                        if let WirePayload::Heartbeat { echo_seq, .. } = ack.payload {
                            if echo_seq != 0 && echo_seq == expected_seq {
                                let rtt = t0.elapsed().as_secs_f64() * 1000.0;
                                let mut g = state.write().await;
                                let now_u = now_unix();
                                // An authenticated ACK is also a sequenced flight update.
                                if !g.ingest_remote_envelope(&ack, now_u) {
                                    continue;
                                }
                                if let Some(ls) = g.link_stats.get_mut(&link.id) {
                                    ls.online = true;
                                    update_link_flights(ls, &ack);
                                    ls.rtt_ms = Some((rtt * 10.0).round() / 10.0);
                                    ls.last_seen_unix = now_u;
                                    ls.rx_packets = ls.rx_packets.saturating_add(1);
                                    ls.rx_wire_bytes = ls.rx_wire_bytes.saturating_add(n as u64);
                                    ls.rx_header_bytes =
                                        ls.rx_header_bytes.saturating_add(L3_L4_OVERHEAD_UDP);
                                    ls.last_error = None;
                                    g.record_traffic(
                                        &link.id,
                                        now_u,
                                        false,
                                        n as u64,
                                        L3_L4_OVERHEAD_UDP,
                                    );
                                }
                                break;
                            }
                        }
                    }
                }
            }
        }
    }
}

async fn send_udp_envelope(
    state: &Arc<RwLock<NodeState>>,
    sock: &UdpSocket,
    link: &LinkConfig,
    tx_delta: &mut WireDeltaState,
    env: &MeshEnvelope,
) -> bool {
    let psk = state.read().await.config.cluster_psk.clone();
    let cipher = E2eeCipher::from_psk(&psk);
    // P1-04: Self-contained UDP datagram (independent of previous dropped UDP packets!)
    if matches!(env.payload, WirePayload::DictDefine { .. }) {
        return false;
    }
    let frames = tx_delta.encode_datagram(env);
    if frames.is_empty() || frames.len() > 256 {
        return false;
    }
    let sealed = cipher.seal_batch(&frames);
    {
        let mut g = state.write().await;
        let hard = g
            .link_stats
            .get(&link.id)
            .is_some_and(|s| s.budget_tier == BudgetTier::HardCap);
        if (hard && !critical(&env.payload))
            || !g.allow_tx(
                &link.id,
                now_unix(),
                sealed.len() as u64 + L3_L4_OVERHEAD_UDP,
            )
        {
            return false;
        }
    }
    if sock.send_to(&sealed, &link.endpoint).await.is_ok() {
        let mut g = state.write().await;
        account_tx(
            &mut g,
            &link.id,
            &frames,
            sealed.len() as u64,
            L3_L4_OVERHEAD_UDP,
            estimate_json_equiv_bytes(&env.payload),
        );
        true
    } else {
        false
    }
}

/// Native SSH stdio links use authenticated QWIRE frames for both the
/// dictionary handshake and all subsequent traffic.
async fn run_ssh_stdio_link(
    state: Arc<RwLock<NodeState>>,
    link: LinkConfig,
    relay_tx: broadcast::Sender<(String, MeshEnvelope)>,
    relay_rx: &mut broadcast::Receiver<(String, MeshEnvelope)>,
) {
    loop {
        let hs_envs = outbound_handshake(&state, &link).await;
        let remote_cmd = link
            .remote_cmd
            .clone()
            .unwrap_or_else(|| "/usr/local/bin/quota-node --stdio-peer".to_string());
        let mut cmd = tokio::process::Command::new("ssh");
        cmd.args([
            "-o",
            "BatchMode=yes",
            "-o",
            "ServerAliveInterval=120",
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

        cmd.kill_on_drop(true);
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
        let mut outbox = Outbox::default();
        let cipher = E2eeCipher::from_psk(&state.read().await.config.cluster_psk);
        let Some(mut pending) = exchange_handshake(
            write_ssh_qwire_batch(&state, &mut stdin, &link.id, &mut tx_delta, &hs_envs),
            futures_util::stream::poll_fn(|cx| {
                std::pin::Pin::new(&mut reader)
                    .poll_next_line(cx)
                    .map(Result::transpose)
            }),
            |line, delta| has_identity(&cipher, delta, &line_packet(line)?),
            HANDSHAKE_TIMEOUT,
        )
        .await
        else {
            let _ = child.kill().await;
            mark_link_error(&state, &link.id, "dictionary handshake failed").await;
            tokio::time::sleep(Duration::from_secs(5)).await;
            continue;
        };

        loop {
            tokio::select! {
                line_res = buffered_line(&mut pending, &mut reader) => {
                    match line_res {
                        Ok(Some(line)) => {
                            let s = line.trim();
                            if s.is_empty() { continue; }
                            let now_u = now_unix();
                            let Some(frames) = ssh_frames(&state, &mut rx_delta, s).await else {
                                break;
                            };
                            for (idx, (env, plain_len)) in frames.into_iter().enumerate() {
                                if let WirePayload::Heartbeat { echo_seq, .. } = env.payload {
                                    if let Some(rtt) = outbox.rtt(echo_seq) {
                                        if let Some(ls) = state.write().await.link_stats.get_mut(&link.id) {
                                            ls.rtt_ms = Some(rtt);
                                        }
                                    }
                                }
                                let wire_share = if idx == 0 { s.len() as u64 + 1 } else { 0 };
                                let hdr_share = if idx == 0 { L3_L4_OVERHEAD_TCP } else { 0 };
                                handle_inbound_envelope(
                                    &state,
                                    &relay_tx,
                                    &link.id,
                                    &env,
                                    plain_len,
                                    wire_share,
                                    hdr_share,
                                    idx == 0,
                                    now_u,
                                )
                                .await;
                            }
                        }
                        _ => break,
                    }
                }
                batch = outbox.next(&state, &link, relay_rx) => {
                    if batch.is_empty() || write_ssh_qwire_batch(&state, &mut stdin, &link.id, &mut tx_delta, &batch).await.is_err() {
                        break;
                    }
                }
            }
        }

        let _ = child.kill().await;
        mark_link_error(&state, &link.id, "ssh reconnecting").await;
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

pub(crate) const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) fn has_identity(
    cipher: &E2eeCipher,
    delta: &mut WireDeltaState,
    packet: &[u8],
) -> Option<bool> {
    let frames = stream_frames(cipher, delta, packet)?;
    Some(frames.iter().any(|(env, _)| {
        matches!(&env.payload,
            WirePayload::DictDefine { is_node: true, id, name } if *id == env.origin_id && !name.is_empty())
    }))
}

// Keep reading even after identity arrives while the local write is blocked.
// The regular decoder replays the bounded FIFO from a fresh baseline.
pub(crate) async fn exchange_handshake<T, E, R>(
    send: impl std::future::Future<Output = Result<(), E>>,
    mut receive: impl futures_util::Stream<Item = Result<T, R>> + Unpin,
    mut inspect: impl FnMut(&T, &mut WireDeltaState) -> Option<bool>,
    limit: Duration,
) -> Option<VecDeque<T>> {
    let deadline = tokio::time::Instant::now() + limit;
    tokio::time::timeout_at(deadline, async {
        tokio::pin!(send);
        let mut pending = VecDeque::new();
        let mut sent = false;
        let mut identified = false;
        let mut delta = WireDeltaState::default();
        while !(sent && identified) {
            if tokio::time::Instant::now() >= deadline {
                return None;
            }
            tokio::select! {
                result = &mut send, if !sent => {
                    result.ok()?;
                    sent = true;
                }
                msg = receive.next() => {
                    if pending.len() >= 1024 { return None; }
                    let msg = msg?.ok()?;
                    identified |= inspect(&msg, &mut delta)?;
                    pending.push_back(msg);
                }
            }
        }
        // Synchronous inspection or the final send poll can overrun timeout_at.
        if tokio::time::Instant::now() >= deadline {
            return None;
        }
        Some(pending)
    })
    .await
    .ok()
    .flatten()
}

async fn buffered_line<R: tokio::io::AsyncBufRead + Unpin>(
    pending: &mut VecDeque<String>,
    lines: &mut tokio::io::Lines<R>,
) -> std::io::Result<Option<String>> {
    if let Some(line) = pending.pop_front() {
        Ok(Some(line))
    } else {
        lines.next_line().await
    }
}

type WebSocketSink<'a> = dyn futures_util::Sink<Message, Error = tokio_tungstenite::tungstenite::Error>
    + Unpin
    + Send
    + 'a;
type InboundWsSink =
    futures_util::stream::SplitSink<axum::extract::ws::WebSocket, axum::extract::ws::Message>;

enum StreamSink<'a> {
    Ssh(&'a mut (dyn tokio::io::AsyncWrite + Unpin + Send)),
    Ws(&'a mut WebSocketSink<'a>),
    InboundWs(&'a mut InboundWsSink),
}

pub(crate) async fn write_inbound_ws_batch(
    state: &RwLock<NodeState>,
    sink: &mut InboundWsSink,
    link_id: &str,
    tx_delta: &mut WireDeltaState,
    envs: &[MeshEnvelope],
) -> std::io::Result<()> {
    write_stream_batch(state, link_id, tx_delta, envs, StreamSink::InboundWs(sink)).await
}

async fn write_ssh_qwire_batch(
    state: &Arc<RwLock<NodeState>>,
    stdin: &mut (impl tokio::io::AsyncWrite + Unpin + Send),
    link_id: &str,
    tx_delta: &mut WireDeltaState,
    envs: &[MeshEnvelope],
) -> std::io::Result<()> {
    write_stream_batch(state, link_id, tx_delta, envs, StreamSink::Ssh(stdin)).await
}

async fn write_wss_qwire_batch(
    state: &Arc<RwLock<NodeState>>,
    sink: &mut WebSocketSink<'_>,
    link_id: &str,
    tx_delta: &mut WireDeltaState,
    envs: &[MeshEnvelope],
) -> std::io::Result<()> {
    write_stream_batch(state, link_id, tx_delta, envs, StreamSink::Ws(sink)).await
}

// Reserve the full encoded cost before any I/O. A refused batch must not
// advance the dictionary or delta baseline seen by the other end.
async fn write_stream_batch(
    state: &RwLock<NodeState>,
    link_id: &str,
    tx_delta: &mut WireDeltaState,
    envs: &[MeshEnvelope],
    mut sink: StreamSink<'_>,
) -> std::io::Result<()> {
    let ssh = matches!(sink, StreamSink::Ssh(_));
    let (cipher, tier, capped) = {
        let g = state.read().await;
        let stats = g.link_stats.get(link_id);
        (
            E2eeCipher::from_psk(&g.config.cluster_psk),
            stats.map(|s| s.budget_tier).unwrap_or_default(),
            stats.is_some_and(|s| s.monthly_cap_mb > 0.0),
        )
    };
    let critical_only = envs.iter().all(|e| critical(&e.payload));
    if tier == BudgetTier::HardCap && !critical_only {
        return Ok(());
    }
    let mut staged = capped.then(|| tx_delta.clone());
    let frames = staged.as_mut().unwrap_or(tx_delta).encode_link(envs);
    if frames.is_empty() {
        return Ok(());
    }
    // Include implicit dictionary frames in the packet limit. Normal
    // handshakes retain the original v2 chunk size.
    let limit = if tier == BudgetTier::Normal {
        SEND_BATCH_FRAMES
    } else {
        batch_limit(tier)
    };
    let packets: Vec<_> = frames
        .chunks(limit)
        .map(|chunk| stream_packet(&cipher, chunk, ssh))
        .collect();
    if let Some(next) = staged {
        let cost = packets
            .iter()
            .map(|p| p.len() as u64 + L3_L4_OVERHEAD_TCP)
            .sum();
        let mut g = state.write().await;
        if (!critical_only
            && g.link_stats
                .get(link_id)
                .is_some_and(|s| s.budget_tier == BudgetTier::HardCap))
            || !g.allow_tx(link_id, now_unix(), cost)
        {
            return Ok(());
        }
        *tx_delta = next;
    }
    let mut json_total = envs
        .iter()
        .map(|e| estimate_json_equiv_bytes(&e.payload))
        .fold(0u64, u64::saturating_add);
    for (packet, chunk) in packets.into_iter().zip(frames.chunks(limit)) {
        let wire = packet.len() as u64;
        match &mut sink {
            StreamSink::Ssh(writer) => {
                writer.write_all(&packet).await?;
                writer.flush().await?;
            }
            StreamSink::Ws(writer) => writer
                .send(Message::Binary(packet.into()))
                .await
                .map_err(std::io::Error::other)?,
            StreamSink::InboundWs(writer) => writer
                .send(axum::extract::ws::Message::Binary(packet.into()))
                .await
                .map_err(std::io::Error::other)?,
        }
        let mut g = state.write().await;
        if (ssh || matches!(sink, StreamSink::InboundWs(_))) && !g.link_stats.contains_key(link_id)
        {
            g.link_stats.insert(
                link_id.to_owned(),
                LinkLiveStats {
                    link_id: link_id.to_owned(),
                    transport: if ssh { "ssh_stdio" } else { "tcp_e2ee" }.into(),
                    enabled: true,
                    ..Default::default()
                },
            );
        }
        account_tx(
            &mut g,
            link_id,
            chunk,
            wire,
            L3_L4_OVERHEAD_TCP,
            std::mem::take(&mut json_total),
        );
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
    'connect: loop {
        let envs = outbound_handshake(&state, &link).await;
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
        let mut outbox = Outbox::default();
        let psk = state.read().await.config.cluster_psk.clone();
        let cipher = E2eeCipher::from_psk(&psk);
        let Some(pending) = exchange_handshake(
            write_wss_qwire_batch(&state, &mut ws_tx, &link.id, &mut tx_delta, &envs),
            &mut ws_rx,
            |message, delta| match message {
                Message::Binary(p) => has_identity(&cipher, delta, p),
                Message::Ping(_) | Message::Pong(_) => Some(false),
                _ => None,
            },
            HANDSHAKE_TIMEOUT,
        )
        .await
        else {
            drop((ws_tx, ws_rx));
            mark_link_error(&state, &link.id, "dictionary handshake failed").await;
            tokio::time::sleep(Duration::from_secs(5)).await;
            continue 'connect;
        };
        let mut ws_rx = futures_util::stream::iter(pending.into_iter().map(Ok)).chain(ws_rx);
        loop {
            tokio::select! {
                msg = ws_rx.next() => {
                    match msg {
                        Some(Ok(Message::Binary(pkt))) => {
                            let now_u = now_unix();
                            let psk = state.read().await.config.cluster_psk.clone();
                            let cipher = E2eeCipher::from_psk(&psk);
                            let Some(frames) = stream_frames(&cipher, &mut rx_delta, &pkt) else {
                                break;
                            };
                            for (idx, (env, plain_len)) in frames.into_iter().enumerate() {
                                if let WirePayload::Heartbeat { echo_seq, .. } = env.payload {
                                    if let Some(rtt) = outbox.rtt(echo_seq) {
                                        if let Some(ls) = state.write().await.link_stats.get_mut(&link.id) {
                                            ls.rtt_ms = Some(rtt);
                                        }
                                    }
                                }
                                let wire_share = if idx == 0 { pkt.len() as u64 } else { 0 };
                                let hdr_share = if idx == 0 { L3_L4_OVERHEAD_TCP } else { 0 };
                                handle_inbound_envelope(
                                    &state,
                                    &relay_tx,
                                    &link.id,
                                    &env,
                                    plain_len,
                                    wire_share,
                                    hdr_share,
                                    idx == 0,
                                    now_u,
                                )
                                .await;
                            }
                        }
                        Some(Ok(Message::Ping(p))) => {
                            // WebSocket control frames sit outside the QWIRE codec.
                            let bytes = p.len() as u64;
                            {
                                let mut g = state.write().await;
                                g.record_traffic(&link.id, now_unix(), false, bytes, L3_L4_OVERHEAD_TCP);
                                if !g.allow_tx(&link.id, now_unix(), bytes + L3_L4_OVERHEAD_TCP) {
                                    break;
                                }
                            }
                            if ws_tx.send(Message::Pong(p)).await.is_err() {
                                break;
                            }
                            state.write().await.record_traffic(&link.id, now_unix(), true, bytes, L3_L4_OVERHEAD_TCP);
                        }
                        Some(Ok(Message::Pong(p))) => {
                            state.write().await.record_traffic(&link.id, now_unix(), false, p.len() as u64, L3_L4_OVERHEAD_TCP);
                        }
                        Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                        _ => {}
                    }
                }
                batch = outbox.next(&state, &link, relay_rx) => {
                    if batch.is_empty() || write_wss_qwire_batch(&state, &mut ws_tx, &link.id, &mut tx_delta, &batch).await.is_err() {
                        break;
                    }
                }
            }
        }

        drop((ws_tx, ws_rx));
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

    if let Some(rest) = low
        .strip_prefix("socks5://")
        .or_else(|| low.strip_prefix("socks5h://"))
    {
        let proxy_addr = rest.trim_end_matches('/');
        let mut s = TcpStream::connect(proxy_addr).await?;
        // SOCKS5 greeting: version=5, 1 auth method (0=no auth)
        s.write_all(&[0x05, 0x01, 0x00]).await?;
        let mut rep = [0u8; 2];
        s.read_exact(&mut rep).await?;
        if rep[0] != 0x05 || rep[1] != 0x00 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "socks5 auth failed",
            ));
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
            return Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionRefused,
                "socks5 connect failed",
            ));
        }
        // Drain bound addr
        match head[3] {
            0x01 => {
                let mut b = [0u8; 6];
                s.read_exact(&mut b).await?;
            }
            0x03 => {
                let mut l = [0u8; 1];
                s.read_exact(&mut l).await?;
                let mut b = vec![0u8; l[0] as usize + 2];
                s.read_exact(&mut b).await?;
            }
            0x04 => {
                let mut b = [0u8; 18];
                s.read_exact(&mut b).await?;
            }
            _ => {}
        }
        return Ok(s);
    }

    if let Some(rest) = low
        .strip_prefix("http://")
        .or_else(|| low.strip_prefix("https://"))
    {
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
            return Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionRefused,
                "http proxy CONNECT rejected",
            ));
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

fn build_heartbeat_env(g: &mut NodeState, echo_seq: u64) -> MeshEnvelope {
    let oid = g.local_id;
    let seq = g.next_seq();
    let inc = g.incarnation;
    let mode_code = match g.config.peer_sync_mode.as_str() {
        "turbo" | "realtime" => 1,
        "eco" => 2,
        _ => 0,
    };
    MeshEnvelope {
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
    }
}

async fn mark_link_error(state: &Arc<RwLock<NodeState>>, link_id: &str, err: &str) {
    let mut g = state.write().await;
    if let Some(ls) = g.link_stats.get_mut(link_id) {
        ls.online = false;
        ls.last_error = Some(err.to_string());
    }
}

/// SSH only transports encrypted lines. The daemon owns all state and workers.
pub async fn bridge_stdio(endpoint: &str) -> std::io::Result<()> {
    #[cfg(windows)]
    let mut stream = tokio::net::windows::named_pipe::ClientOptions::new().open(endpoint)?;
    #[cfg(unix)]
    let mut stream = tokio::net::UnixStream::connect(endpoint).await?;
    stream.write_all(b"QWIRE-STDIO\n").await?;
    let (mut rd, mut wr) = tokio::io::split(stream);
    let (tx, mut rx) = tokio::sync::mpsc::channel::<String>(32);
    // A blocked read on process stdin cannot be cancelled by the Tokio runtime.
    // The detached thread holds no daemon resources and is never joined.
    std::thread::Builder::new()
        .name("stdio-reader".into())
        .spawn(move || {
            use std::io::BufRead;
            for line in std::io::stdin().lock().lines() {
                let Ok(mut line) = line else { break };
                line.push('\n');
                if tx.blocking_send(line).is_err() {
                    break;
                }
            }
        })?;
    // A full pipe can block a synchronous write forever. Keep it off
    // Tokio's blocking pool, which the runtime waits for during shutdown.
    let (out_tx, mut out_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(32);
    let (done, drained) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("stdio-writer".into())
        .spawn(move || {
            use std::io::Write;
            let mut stdout = std::io::stdout().lock();
            while let Some(chunk) = out_rx.blocking_recv() {
                if stdout
                    .write_all(&chunk)
                    .and_then(|_| stdout.flush())
                    .is_err()
                {
                    break;
                }
            }
            let _ = done.send(());
        })?;
    let result = tokio::select! {
        r = async {
            while let Some(line) = rx.recv().await {
                wr.write_all(line.as_bytes()).await?;
            }
            wr.flush().await
        } => r,
        r = async {
            let mut buf = [0; 16384];
            loop {
                let n = rd.read(&mut buf).await?;
                if n == 0 { break; }
                // A stalled queue also prevents reading daemon EOF. Close the
                // session on sustained backpressure instead of dropping bytes.
                let send = out_tx.send(buf[..n].to_vec());
                if !matches!(tokio::time::timeout(Duration::from_secs(1), send).await, Ok(Ok(()))) {
                    break;
                }
            }
            Ok(())
        } => r,
        _ = out_tx.closed() => Ok(()),
    };
    drop(out_tx);
    let _ = tokio::time::timeout(Duration::from_millis(300), drained).await;
    if let Err(e) = result {
        if !matches!(
            e.kind(),
            std::io::ErrorKind::BrokenPipe
                | std::io::ErrorKind::ConnectionReset
                | std::io::ErrorKind::UnexpectedEof
        ) {
            return Err(e);
        }
    }
    Ok(())
}

pub async fn run_stdio_peer_loop<
    R: tokio::io::AsyncBufRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin + Send,
>(
    state: Arc<RwLock<NodeState>>,
    relay_tx: broadcast::Sender<(String, MeshEnvelope)>,
    mut stdin_lines: tokio::io::Lines<R>,
    mut stdout: W,
) {
    let link_id = inbound_id(&state, "stdio-in-").await;
    let mut relay_rx = relay_tx.subscribe();
    let mut tx_delta = WireDeltaState::default();
    let mut rx_delta = WireDeltaState::default();

    let handshake = build_dict_handshake_envs(&state).await;
    let cipher = E2eeCipher::from_psk(&state.read().await.config.cluster_psk);
    let Some(mut pending) = exchange_handshake(
        write_ssh_qwire_batch(&state, &mut stdout, &link_id, &mut tx_delta, &handshake),
        futures_util::stream::poll_fn(|cx| {
            std::pin::Pin::new(&mut stdin_lines)
                .poll_next_line(cx)
                .map(Result::transpose)
        }),
        |line, delta| has_identity(&cipher, delta, &line_packet(line)?),
        HANDSHAKE_TIMEOUT,
    )
    .await
    else {
        state.write().await.link_stats.remove(&link_id);
        return;
    };

    loop {
        tokio::select! {
            line_res = buffered_line(&mut pending, &mut stdin_lines) => {
                match line_res {
                    Ok(Some(line)) => {
                        let s = line.trim();
                        let Some(frames) = ssh_frames(&state, &mut rx_delta, s).await else {
                            break;
                        };
                        let now_u = now_unix();
                        let mut ack_hb_seq = None;
                        for (idx, (env, plain_len)) in frames.into_iter().enumerate() {
                            if matches!(env.payload, WirePayload::Heartbeat { .. }) {
                                ack_hb_seq = Some(env.seq);
                            }
                            let wire_share = if idx == 0 { s.len() as u64 + 1 } else { 0 };
                            let hdr_share = if idx == 0 { L3_L4_OVERHEAD_TCP } else { 0 };
                            handle_inbound_envelope(
                                &state,
                                &relay_tx,
                                &link_id,
                                &env,
                                plain_len,
                                wire_share,
                                hdr_share,
                                idx == 0,
                                now_u,
                            )
                            .await;
                        }
                        if let Some(echo) = ack_hb_seq {
                            let ack_env = build_heartbeat_env(&mut *state.write().await, echo);
                            if write_ssh_qwire_batch(&state, &mut stdout, &link_id, &mut tx_delta, &[ack_env])
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                    }
                    _ => break,
                }
            }
            res = relay_rx.recv() => {
                if let Ok((src_id, env)) = res {
                    if src_id == link_id {
                        continue;
                    }
                    if write_ssh_qwire_batch(&state, &mut stdout, &link_id, &mut tx_delta, &[env]).await.is_err() { break; }
                }
            }
        }
    }
    state.write().await.link_stats.remove(&link_id);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::regression::{envelope, TestDir};

    fn anchor(pool: PoolCode) -> WirePayload {
        WirePayload::AnchorResidual {
            pool,
            server_rem_ubp: 123,
            window_5h_ubp: -1,
            reset_ts_sec: 0,
            credits_x100: -1,
        }
    }

    fn curve(model: &str) -> WirePayload {
        WirePayload::CurveCrdt {
            model_id: 9,
            model_name: model.into(),
            pool: PoolCode::Codex,
            step_count: 1,
            sum_prefill_ubp: 1,
            sum_decode_ubp_per_s: 2,
            sum_dt_ds: 3,
            kappa_ubp_per_ktok: 4,
            kappa_weight: 5,
            calibration_provisional: false,
        }
    }

    fn debit() -> WirePayload {
        WirePayload::DebitResidual {
            model_id: 9,
            model_name: "model".into(),
            pool: PoolCode::Codex,
            elapsed_ds: 1,
            actual_ubp: 1,
            pred_ubp: 2,
            prefill_share_permille: 3,
            equiv_out_tokens: 4,
        }
    }

    fn digest_entry() -> LinkDigestEntry {
        LinkDigestEntry {
            peer_name: "other".into(),
            transport_code: 1,
            online: true,
            rtt_x10_ms: 200,
            tx_bytes: 0,
            rx_bytes: 0,
            tx_packets: 0,
            rx_packets: 0,
            monthly_est_x100_mb: 0,
            monthly_cap_x10_mb: 500,
        }
    }

    #[test]
    fn coalescing_keeps_newest_curve_per_origin_and_model() {
        let mut batch = Vec::new();
        for (origin, seq) in [("a", 1), ("b", 2), ("a", 3), ("a", 2)] {
            let mut env = envelope(seq, curve("shared"));
            env.origin_name = origin.into();
            coalesce_push(&mut batch, env);
        }
        assert_eq!(
            batch
                .iter()
                .map(|e| (e.origin_name.as_str(), e.seq))
                .collect::<Vec<_>>(),
            [("b", 2), ("a", 3)]
        );
    }

    #[test]
    fn coalesce_push_replaces_snapshots_in_order_and_preserves_debits() {
        let mut batch = Vec::new();
        for seq in [1, 2] {
            for payload in [
                flight("m").payload,
                WirePayload::LinkDigest {
                    edges: vec![digest_entry()],
                },
                anchor(PoolCode::Codex),
                anchor(PoolCode::Gemini),
                curve("a"),
                curve("b"),
                debit(),
                WirePayload::DictDefine {
                    is_node: false,
                    id: 9,
                    name: "m".into(),
                },
            ] {
                coalesce_push(&mut batch, envelope(seq, payload));
            }
        }
        for payload in [
            flight("m").payload,
            WirePayload::LinkDigest { edges: vec![] },
        ] {
            let mut env = envelope(3, payload);
            env.origin_name = "second".into();
            coalesce_push(&mut batch, env);
        }
        assert_eq!(batch.len(), 12);
        assert!(matches!(
            batch[0].payload,
            WirePayload::DebitResidual { .. }
        ));
        assert!(matches!(batch[1].payload, WirePayload::DictDefine { .. }));
        assert!(batch[2..10].iter().all(|e| e.seq == 2));
        assert_eq!(
            batch
                .iter()
                .filter(|e| matches!(e.payload, WirePayload::DebitResidual { .. }))
                .count(),
            2
        );
        let mut out = Outbox {
            batch,
            ..Default::default()
        };
        out.filter(BudgetTier::HardCap);
        assert_eq!(out.batch.len(), 4);
        assert!(out.batch.iter().all(|e| critical(&e.payload)));
    }

    #[test]
    fn tiers_change_active_and_idle_schedules_at_exact_boundaries() {
        use BudgetTier::*;
        let mut link = LinkConfig::default();
        for (usage, tier, ms, limit, active, idle) in [
            (29.99, Normal, 300, 16, 20, 60),
            (30.0, Coalesce, 2500, 32, 45, 60),
            (42.5, Throttled, 10000, 64, 60, 120),
            (50.0, HardCap, 10000, 64, 120, 120),
        ] {
            assert_eq!(BudgetTier::for_usage(0.0, usage, 50.0), tier);
            assert_eq!(BudgetTier::for_usage(usage, 0.0, 50.0), tier);
            assert_eq!(effective_coalesce_ms(&link, tier), ms);
            assert_eq!(batch_limit(tier), limit);
            assert_eq!(
                heartbeat_interval(&link.profile, tier, false).as_secs(),
                active
            );
            assert_eq!(
                heartbeat_interval(&link.profile, tier, true).as_secs(),
                idle
            );
        }
        assert_eq!(BudgetTier::for_usage(100.0, 200.0, -1.0), Normal);
        link.profile = SyncProfile::Turbo;
        assert_eq!(effective_coalesce_ms(&link, Normal), 0);
        assert_eq!(
            heartbeat_interval(&link.profile, Coalesce, false).as_secs(),
            45
        );
        link.profile = SyncProfile::Eco;
        assert_eq!(effective_coalesce_ms(&link, Normal), 800);
        link.coalesce_ms = 12000;
        assert_eq!(effective_coalesce_ms(&link, Throttled), 12000);
    }

    #[test]
    fn throttled_links_refresh_steady_digests_and_report_topology_immediately() {
        let old = [digest_entry()];
        let mut new = old.clone();
        new[0].tx_bytes += 100;
        new[0].rtt_x10_ms += 5;
        assert!(!digest_due(&old, &new, Duration::from_secs(119)));
        assert!(digest_due(&old, &new, Duration::from_secs(120)));
        new[0].rx_bytes += 4096;
        assert!(digest_due(&old, &new, Duration::from_secs(30)));
        let mut out = Outbox::default();
        for (edge, count) in [
            (old[0].clone(), 1),
            (new[0].clone(), 0),
            (
                LinkDigestEntry {
                    online: false,
                    ..digest_entry()
                },
                1,
            ),
        ] {
            out.batch = vec![envelope(1, WirePayload::LinkDigest { edges: vec![edge] })];
            out.filter(BudgetTier::Throttled);
            assert_eq!(out.batch.len(), count);
        }
        let steady = out.batch[0].clone();
        out.filter(BudgetTier::Throttled);
        assert!(out.batch.is_empty());
        out.digests.get_mut(&steady.origin_name).unwrap().1 -= Duration::from_secs(120);
        out.batch.push(steady);
        out.filter(BudgetTier::Throttled);
        assert_eq!(out.batch.len(), 1);
        out.filter(BudgetTier::HardCap);
        assert!(out.batch.is_empty());
    }

    fn budget_link(node: &mut NodeState, cap: f64) {
        node.config.links.push(LinkConfig {
            id: "test".into(),
            monthly_cap_mb: cap,
            ..Default::default()
        });
        node.link_stats
            .insert("test".into(), LinkLiveStats::default());
        node.refresh_budgets(now_unix());
    }

    #[tokio::test]
    async fn outbox_rechecks_pressure_before_flushing_and_closes_exhausted_streams() {
        let dir = TestDir::new();
        let mut node = dir.boot();
        budget_link(&mut node, 1.0);
        let link = LinkConfig {
            id: "test".into(),
            transport: LinkTransport::SshStdio,
            ..Default::default()
        };
        node.link_stats.get_mut("test").unwrap().budget_tier = BudgetTier::HardCap;
        let state = Arc::new(RwLock::new(node));
        let (_tx, mut rx) = broadcast::channel(1);
        let mut out = Outbox {
            batch: vec![
                flight("m"),
                envelope(9, debit()),
                envelope(10, anchor(PoolCode::Codex)),
            ],
            started: Some(Instant::now() - Duration::from_secs(11)),
            ..Default::default()
        };
        let batch = out.next(&state, &link, &mut rx).await;
        assert_eq!(batch.len(), 1);
        assert_eq!(batch[0].seq, 10);
        state
            .write()
            .await
            .record_traffic("test", now_unix(), false, crate::state::MB as u64, 0);
        assert!(out.next(&state, &link, &mut rx).await.is_empty());
        assert!(
            tokio::time::timeout(Duration::from_millis(20), outbound_handshake(&state, &link))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn refused_ssh_packets_cannot_advance_deltas_or_exceed_wire_burst() {
        let dir = TestDir::new();
        let mut node = dir.boot();
        budget_link(&mut node, 1.0);
        node.record_traffic("test", now_unix(), false, 900_000, 52);
        // Force projected pressure even in the final seconds of a month.
        node.link_stats.get_mut("test").unwrap().budget_tier = BudgetTier::HardCap;
        let cipher = E2eeCipher::from_psk(&node.config.cluster_psk);
        let st = Arc::new(RwLock::new(node));
        let mut tx = WireDeltaState::default();
        let mut wire = Vec::new();
        write_ssh_qwire_batch(&st, &mut wire, "test", &mut tx, &[flight("m")])
            .await
            .unwrap();
        assert!(wire.is_empty());
        let mut rejected = envelope(9, anchor(PoolCode::Codex));
        rejected.origin_name = "x".repeat(8500);
        write_ssh_qwire_batch(&st, &mut wire, "test", &mut tx, &[rejected])
            .await
            .unwrap();
        assert_eq!(tx.last_seq, 0);
        assert!(wire.is_empty());
        for seq in 1..=150 {
            let env = envelope(seq, anchor(PoolCode::Codex));
            write_ssh_qwire_batch(&st, &mut wire, "test", &mut tx, &[env])
                .await
                .unwrap();
            st.write()
                .await
                .link_stats
                .get_mut("test")
                .unwrap()
                .budget_tier = BudgetTier::HardCap;
        }
        let mut rx = WireDeltaState::default();
        let mut packets = 0;
        for line in std::str::from_utf8(&wire).unwrap().lines() {
            let frames = stream_frames(&cipher, &mut rx, &line_packet(line).unwrap()).unwrap();
            packets += 1;
            assert_eq!(frames.last().unwrap().0.seq, packets);
        }
        assert!(packets > 1 && packets < 150);
        assert_eq!(tx.last_seq, packets);
        let cost = wire.len() as u64 + packets * L3_L4_OVERHEAD_TCP;
        assert!(cost <= 8192 && cost > 8000);
        let g = st.read().await;
        assert_eq!(
            g.link_stats["test"].monthly_actual_mb * crate::state::MB,
            (900_052 + cost) as f64
        );
    }

    #[tokio::test]
    async fn wss_limits_encoded_frames_including_implicit_dictionary_and_counts_headers() {
        let dir = TestDir::new();
        let mut node = dir.boot();
        budget_link(&mut node, 50.0);
        node.link_stats.get_mut("test").unwrap().budget_tier = BudgetTier::Coalesce;
        let cipher = E2eeCipher::from_psk(&node.config.cluster_psk);
        let state = Arc::new(RwLock::new(node));
        let (mut writer, mut reader) = tokio::io::duplex(16384);
        use tokio_tungstenite::{tungstenite::protocol::Role, WebSocketStream};
        let mut sink = WebSocketStream::from_raw_socket(&mut writer, Role::Client, None).await;
        let mut source = WebSocketStream::from_raw_socket(&mut reader, Role::Server, None).await;
        let mut tx = WireDeltaState::default();
        let envs: Vec<_> = (1..=32).map(|seq| envelope(seq, debit())).collect();
        write_wss_qwire_batch(&state, &mut sink, "test", &mut tx, &envs)
            .await
            .unwrap();
        let mut rx = WireDeltaState::default();
        let mut total = 0;
        for count in [32, 2] {
            let msg = tokio::time::timeout(Duration::from_secs(1), source.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let Message::Binary(packet) = msg else {
                panic!("missing binary packet")
            };
            assert_eq!(
                stream_frames(&cipher, &mut rx, &packet).unwrap().len(),
                count
            );
            total += packet.len() as u64 + L3_L4_OVERHEAD_TCP;
        }
        let g = state.read().await;
        assert_eq!(
            g.link_stats["test"].monthly_actual_mb * crate::state::MB,
            total as f64
        );
        assert_eq!(g.codec_stats.packets_tx, 2);
    }

    #[test]
    fn only_the_pending_nonzero_echo_can_measure_rtt() {
        let mut pending = 5;
        assert!(!consume_echo(&mut pending, 0));
        assert!(!consume_echo(&mut pending, 4));
        assert!(consume_echo(&mut pending, 5));
        assert!(!consume_echo(&mut pending, 5));
        assert!(!consume_echo(&mut pending, 0));
    }

    fn flight(model: &str) -> MeshEnvelope {
        envelope(
            8,
            WirePayload::FlightDelta {
                flights: vec![(PoolCode::Codex, 9, model.into(), 9000, true)],
            },
        )
    }

    #[tokio::test]
    async fn udp_ack_observes_restart_and_rejects_old_flight_state() {
        let dir = TestDir::new();
        let state = Arc::new(RwLock::new(dir.boot()));
        let peer = UdpSocket::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let link = LinkConfig {
            id: "udp".into(),
            endpoint: peer.local_addr().unwrap().to_string(),
            ..Default::default()
        };
        let (tx, mut rx) = broadcast::channel(8);
        handle_inbound_envelope(
            &state,
            &tx,
            &link.id,
            &flight("model"),
            1,
            1,
            1,
            true,
            1000.0,
        )
        .await;
        let cipher = E2eeCipher::from_psk(&state.read().await.config.cluster_psk);
        {
            let mut g = state.write().await;
            assert_eq!(g.link_stats["udp"].models, "model");
            g.codec_stats.packets_tx = u64::MAX;
            g.codec_stats.frames_tx = u64::MAX;
            let stats = g.link_stats.get_mut("udp").unwrap();
            stats.tx_packets = u64::MAX;
            stats.rx_packets = u64::MAX;
        }
        let worker = tokio::spawn({
            let state = state.clone();
            async move { run_udp_link(state, link, &mut rx).await }
        });
        tokio::time::timeout(Duration::from_secs(3), async {
            let mut buf = [0; 4096];
            let (n, addr) = peer.recv_from(&mut buf).await.unwrap();
            let frames = cipher.open_any(&buf[..n]).unwrap();
            let (hb, _) = datagram_frames(&mut WireDeltaState::default(), &frames)
                .last()
                .unwrap();
            let mut ack = envelope(
                4,
                WirePayload::Heartbeat {
                    active_flights: 1,
                    mode_code: 0,
                    echo_seq: hb.seq,
                },
            );
            ack.incarnation = 4;
            let packet = cipher.seal_batch(&WireDeltaState::default().encode_datagram(&ack));
            peer.send_to(&packet, addr).await.unwrap();
            while state.read().await.link_stats["udp"].rtt_ms.is_none() {
                tokio::task::yield_now().await;
            }
            let mut g = state.write().await;
            assert_eq!(g.codec_stats.frames_tx, u64::MAX);
            assert!(g.link_stats["udp"].models.is_empty());
            assert_eq!(g.link_stats["udp"].rx_header_bytes, 1 + L3_L4_OVERHEAD_UDP);
            assert!(!g.remote_flights.contains_key("remote"));
            ack.incarnation = 3;
            ack.seq = 20;
            assert!(!g.ingest_remote_envelope(&ack, 1001.0));
            let mut old = flight("model");
            old.incarnation = 4;
            old.seq = 3;
            assert!(!g.ingest_remote_envelope(&old, 1001.0));
        })
        .await
        .unwrap();
        worker.abort();
        let _ = worker.await;
    }

    #[tokio::test]
    async fn ws_initial_anchors_preserve_relay_origin_and_hop_limit() {
        let dir = TestDir::new();
        let state = Arc::new(RwLock::new(dir.boot()));
        let (tx, _) = broadcast::channel(8);
        let mut env = envelope(42, anchor(PoolCode::Codex));
        handle_inbound_envelope(&state, &tx, "in", &env, 1, 1, 1, true, 1000.0).await;
        {
            let st = state.read().await;
            let cached = st.ws_anchors[0].as_ref().unwrap();
            assert_eq!(cached.origin_name, env.origin_name);
            assert_eq!((cached.incarnation, cached.seq), (env.incarnation, env.seq));
            assert_eq!(cached.ttl, env.ttl - 1);
        }
        env.seq += 1;
        env.ts_ds += 1;
        env.ttl = 1;
        handle_inbound_envelope(&state, &tx, "in", &env, 1, 1, 1, true, 1000.1).await;
        assert!(state.read().await.ws_anchors[0].is_none());
        state.write().await.store.flush_wal().unwrap();
        drop(state);
        assert!(dir.boot().ws_anchors[0].is_none());
    }

    #[tokio::test]
    async fn relay_strips_legacy_curve_flags_without_reissuing_the_snapshot() {
        let dir = TestDir::new();
        let state = Arc::new(RwLock::new(dir.boot()));
        let (tx, mut rx) = broadcast::channel(2);
        for weight in [0, 3] {
            let mut env = envelope(weight + 1, curve("shared"));
            if let WirePayload::CurveCrdt {
                kappa_weight,
                kappa_ubp_per_ktok,
                ..
            } = &mut env.payload
            {
                *kappa_weight = (1 << 63) | weight;
                *kappa_ubp_per_ktok = 132;
            }
            handle_inbound_envelope(&state, &tx, "in", &env, 1, 1, 1, true, 1000.).await;
            let (_, relayed) = rx.try_recv().unwrap();
            assert_eq!(relayed.origin_name, env.origin_name);
            assert_eq!(relayed.incarnation, env.incarnation);
            assert_eq!(relayed.seq, env.seq);
            assert_eq!(relayed.ts_ds, env.ts_ds);
            let WirePayload::CurveCrdt {
                kappa_weight,
                kappa_ubp_per_ktok,
                ..
            } = relayed.payload
            else {
                panic!("expected a relayed curve");
            };
            assert_eq!(kappa_weight, weight);
            assert_eq!(kappa_ubp_per_ktok, if weight == 0 { 0 } else { 132 });
        }
    }

    #[tokio::test]
    async fn relay_reassigns_colliding_ids_and_udp_recovers_without_handshake() {
        let dir = TestDir::new();
        let st = Arc::new(RwLock::new(dir.boot()));
        let (tx, mut rx) = broadcast::channel(8);
        let mut incoming = WireDeltaState::default();
        for frame in WireDeltaState::default().encode_link(&[flight("foreign")]) {
            let env = incoming.decode_envelope(&frame).unwrap();
            handle_inbound_envelope(&st, &tx, "in", &env, 1, 1, 1, true, 1000.0).await;
        }
        let (_, relayed) = rx.try_recv().unwrap();
        assert_eq!(relayed.ttl, 2);
        let mut direct = flight("direct");
        direct.origin_name = "local".into();
        let mut tx = WireDeltaState::default();
        let mut rx = WireDeltaState::default();
        let cipher = E2eeCipher::from_psk(&st.read().await.config.cluster_psk);
        let mut ids = Vec::new();
        for e in [&direct, &relayed, &direct] {
            let packets = cipher.seal_link_batches(&mut tx, std::slice::from_ref(e));
            let mut decoded = None;
            for packet in packets {
                for frame in cipher.open_any(&packet).unwrap() {
                    decoded = rx.decode_envelope(&frame);
                }
            }
            let decoded = decoded.unwrap();
            assert_eq!(decoded.origin_name, e.origin_name);
            let WirePayload::FlightDelta { flights } = decoded.payload else {
                panic!()
            };
            assert_eq!(
                flights[0].2,
                if e.origin_name == "local" {
                    "direct"
                } else {
                    "foreign"
                }
            );
            ids.push((decoded.origin_id, flights[0].1));
        }
        assert_ne!(ids[0].0, ids[1].0);
        assert_ne!(ids[0].1, ids[1].1);
        assert_eq!(ids[0], ids[2]);
        let mut fresh = WireDeltaState::default();
        let mut udp = WireDeltaState::default();
        let _lost = udp.encode_datagram(&relayed);
        let _other = udp.encode_datagram(&direct);
        let decoded = udp
            .encode_datagram(&relayed)
            .iter()
            .filter_map(|p| fresh.decode_envelope(p))
            .last()
            .unwrap();
        assert_eq!(decoded.origin_name, "remote");
        assert_ne!(udp.encode_datagram(&direct), udp.encode_datagram(&relayed));
        assert!(
            matches!(decoded.payload,WirePayload::FlightDelta{flights} if flights[0].2=="foreign")
        );
    }

    #[tokio::test]
    async fn stdio_handshake_chunking_and_base64_accounting() {
        let dir = TestDir::new();
        let mut node = dir.boot();
        for i in 0..300 {
            node.interner.intern_model(&format!("dynamic-{i}")).unwrap();
        }
        let cipher = E2eeCipher::from_psk(&node.config.cluster_psk);
        let st = Arc::new(RwLock::new(node));
        let hs = build_dict_handshake_envs(&st).await;
        let mut wire = Vec::new();
        let mut tx = WireDeltaState::default();
        write_ssh_qwire_batch(&st, &mut wire, "test", &mut tx, &hs)
            .await
            .unwrap();
        let mut rx = WireDeltaState::default();
        let mut counts = Vec::new();
        for line in std::str::from_utf8(&wire).unwrap().lines() {
            let packet = B64.decode(line.strip_prefix("QW1:").unwrap()).unwrap();
            let batch = cipher.open_any(&packet).unwrap();
            counts.push(batch.len());
            for frame in batch {
                assert!(rx.decode_envelope(&frame).is_some());
            }
        }
        assert_eq!(counts, [128, 128, 45]);
        assert_eq!(rx.peer_models.len(), 308);
        let ack = build_heartbeat_env(&mut *st.write().await, 17);
        write_ssh_qwire_batch(&st, &mut wire, "test", &mut tx, &[ack])
            .await
            .unwrap();
        write_ssh_qwire_batch(&st, &mut wire, "test", &mut tx, &[flight("other")])
            .await
            .unwrap();
        let g = st.read().await;
        assert_eq!(g.codec_stats.wire_bytes_tx, wire.len() as u64);
        assert_eq!(g.link_stats["test"].tx_wire_bytes, wire.len() as u64);
        assert_eq!(g.link_stats["test"].tx_packets, 5);
    }

    #[tokio::test]
    async fn listener_binds_when_first_udp_link_is_added() {
        use std::net::Ipv4Addr;
        let dir = TestDir::new();
        let st = Arc::new(RwLock::new(dir.boot()));
        let client = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let probe = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = probe.local_addr().unwrap();
        let listener = tokio::spawn(run_udp_listener(
            st.clone(),
            broadcast::channel(8).0,
            addr.to_string(),
        ));
        tokio::task::yield_now().await;
        assert!(!listener.is_finished());
        drop(probe);
        st.write().await.config.links.push(LinkConfig::default());
        let cipher = E2eeCipher::from_psk(&st.read().await.config.cluster_psk);
        let hb = envelope(
            5,
            WirePayload::Heartbeat {
                active_flights: 0,
                mode_code: 0,
                echo_seq: 0,
            },
        );
        let wire = cipher.seal_batch(&WireDeltaState::default().encode_datagram(&hb));
        let mut buf = [0; 1024];
        tokio::time::timeout(Duration::from_secs(6), async {
            loop {
                client.send_to(&wire, addr).await.unwrap();
                if let Ok(Ok((n, _))) =
                    tokio::time::timeout(Duration::from_millis(100), client.recv_from(&mut buf))
                        .await
                {
                    let mut rx = WireDeltaState::default();
                    let frames = cipher.open_any(&buf[..n]).unwrap();
                    let ack = frames
                        .iter()
                        .filter_map(|f| rx.decode_envelope(f))
                        .last()
                        .unwrap();
                    assert!(matches!(
                        ack.payload,
                        WirePayload::Heartbeat { echo_seq: 5, .. }
                    ));
                    break;
                }
            }
        })
        .await
        .unwrap();
        listener.abort();
        let _ = listener.await;
    }

    #[tokio::test]
    async fn live_stdio_peers_rotate_psk_and_reject_old_key() {
        let left = TestDir::new();
        let right = TestDir::new();
        let a = Arc::new(RwLock::new(left.boot_as("left")));
        let b = Arc::new(RwLock::new(right.boot_as("right")));
        let (client, server) = tokio::io::duplex(4096);
        let start = |state, pipe| {
            let (read, write) = tokio::io::split(pipe);
            let (tx, _) = broadcast::channel(8);
            let task = tokio::spawn(run_stdio_peer_loop(
                state,
                tx.clone(),
                BufReader::new(read).lines(),
                write,
            ));
            (tx, task)
        };
        let old = a.read().await.config.cluster_psk.clone();
        let next = b.read().await.config.cluster_psk.clone();
        b.write().await.config.cluster_psk = old.clone();

        let (tx_a, task_a) = start(a.clone(), client);
        let (tx_b, task_b) = start(b.clone(), server);
        tokio::time::timeout(Duration::from_secs(5), async {
            for state in [&a, &b] {
                while state.read().await.codec_stats.frames_rx == 0 {
                    tokio::task::yield_now().await;
                }
            }
            for state in [&a, &b] {
                state.write().await.config.cluster_psk = next.clone();
            }
            for (state, tx) in [(&a, &tx_a), (&b, &tx_b)] {
                let mut st = state.write().await;
                st.record_local_debit(1010.0, PoolCode::Codex, "gpt-5", 100_000, 10.0, 700);
                tx.send((String::new(), st.outbound_queue.pop_front().unwrap()))
                    .unwrap();
            }
            for (state, origin) in [(&a, "right"), (&b, "left")] {
                while state.read().await.debits.len() < 2 {
                    tokio::task::yield_now().await;
                }
                let st = state.read().await;
                assert!(st
                    .debits
                    .iter()
                    .any(|d| !d.is_local && d.origin_node == origin));
            }
            // Send a fresh, correctly delta-encoded packet under the retired key.
            let received = b.read().await.codec_stats.frames_rx;
            a.write().await.config.cluster_psk = old;
            tx_a.send((String::new(), flight("retired"))).unwrap();
            task_b.await.unwrap();
            task_a.await.unwrap();
            let st = b.read().await;
            assert_eq!(st.codec_stats.frames_rx, received);
            assert!(st.link_stats.is_empty());
        })
        .await
        .expect("live stdio key rotation stalled");
    }

    #[tokio::test]
    async fn simultaneous_large_stdio_handshakes_over_tiny_pipe() {
        exchange_over_tiny_pipe(350, 350).await;
        exchange_over_tiny_pipe(2000, 0).await;
    }

    async fn exchange_over_tiny_pipe(left_count: u64, right_count: u64) {
        let da = TestDir::new();
        let db = TestDir::new();
        let mut a = da.boot();
        let mut b = db.boot();
        b.config.cluster_psk = a.config.cluster_psk.clone();
        b.config.node_id = "other".into();
        for i in 0..left_count {
            a.interner.intern_model(&format!("a-{i}")).unwrap();
        }
        for i in 0..right_count {
            b.interner.intern_model(&format!("b-{i}")).unwrap();
        }
        let a = Arc::new(RwLock::new(a));
        let b = Arc::new(RwLock::new(b));
        let (left, right) = tokio::io::duplex(256);
        let (ar, aw) = tokio::io::split(left);
        let (br, bw) = tokio::io::split(right);
        let ta = tokio::spawn(run_stdio_peer_loop(
            a.clone(),
            broadcast::channel(8).0,
            BufReader::new(ar).lines(),
            aw,
        ));
        let tb = tokio::spawn(run_stdio_peer_loop(
            b.clone(),
            broadcast::channel(8).0,
            BufReader::new(br).lines(),
            bw,
        ));
        tokio::time::timeout(Duration::from_secs(5), async {
            for (st, expected) in [(&a, right_count + 1), (&b, left_count + 1)] {
                while st.read().await.codec_stats.frames_rx < expected {
                    tokio::task::yield_now().await;
                }
                assert_eq!(st.read().await.codec_stats.frames_rx, expected);
            }
            ta.abort();
            let _ = ta.await;
            tb.await.unwrap();
            assert!(b.read().await.link_stats.is_empty());
        })
        .await
        .expect("simultaneous dictionary exchange stalled");
    }

    #[tokio::test]
    async fn synchronous_handshake_completion_after_deadline_is_rejected() {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let mut signal = Some(tx);
        let input =
            futures_util::stream::iter([Ok::<_, ()>(())]).chain(futures_util::stream::pending());
        let result = exchange_handshake(
            async {
                rx.await.unwrap();
                // The last poll itself crosses the deadline.
                std::thread::sleep(Duration::from_millis(50));
                Ok::<_, ()>(())
            },
            input,
            |_, _| {
                signal.take().unwrap().send(()).unwrap();
                Some(true)
            },
            Duration::from_millis(20),
        )
        .await;
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn native_ssh_rejects_legacy_json_and_unauthenticated_lines() {
        let dir = TestDir::new();
        let state = RwLock::new(dir.boot());
        let cipher = E2eeCipher::from_psk(&state.read().await.config.cluster_psk);
        let mut delta = WireDeltaState::default();
        assert!(ssh_frames(&state, &mut delta, r#"{"v":1,"fl":[]}"#)
            .await
            .is_none());
        assert!(ssh_frames(&state, &mut delta, "QW1:e30=").await.is_none());
        let frames = WireDeltaState::default().encode_link(&[flight("model")]);
        let line = format!("QW1:{}", B64.encode(cipher.seal_batch(&frames)));
        assert_eq!(
            ssh_frames(&state, &mut delta, &line).await.unwrap().len(),
            frames.len()
        );
    }

    #[tokio::test]
    async fn silent_and_partial_handshake_expire_under_one_deadline() {
        let cipher = E2eeCipher::from_psk(&crate::config::NodeConfig::default().cluster_psk);
        let model = envelope(
            0,
            WirePayload::DictDefine {
                is_node: false,
                id: 9,
                name: "model".into(),
            },
        );
        let packet = cipher.seal(&WireDeltaState::default().encode_envelope(&model).unwrap());
        for partial in [None, Some(packet)] {
            let input = futures_util::stream::iter(partial.into_iter().map(Ok::<_, ()>))
                .chain(futures_util::stream::pending());
            let limit = Duration::from_millis(50);
            let start = Instant::now();
            let result = exchange_handshake(
                async { Ok::<_, ()>(()) },
                input,
                |p, d| has_identity(&cipher, d, p),
                limit,
            )
            .await;
            assert!(result.is_none());
            assert!(start.elapsed() >= limit);
            assert!(start.elapsed() < Duration::from_secs(1));
        }
    }

    #[tokio::test]
    async fn corrupt_middle_delta_closes_stream_and_discards_datagram_suffix() {
        let dir = TestDir::new();
        let state = Arc::new(RwLock::new(dir.boot()));
        let cipher = E2eeCipher::from_psk(&state.read().await.config.cluster_psk);
        let mut tx = WireDeltaState::default();
        let mut frames = tx.encode_link(
            &(10..=12)
                .map(|seq| envelope(seq, WirePayload::FlightDelta { flights: vec![] }))
                .collect::<Vec<_>>(),
        );
        assert_eq!(frames.len(), 4);
        frames[2].push(0);
        let mut udp = WireDeltaState::default();
        assert_eq!(
            datagram_frames(&mut udp, &frames)
                .map(|(env, _)| env.seq)
                .collect::<Vec<_>>(),
            [0, 10]
        );
        let (mut client, server) = tokio::io::duplex(4096);
        let (rd, wr) = tokio::io::split(server);
        let peer = tokio::spawn(run_stdio_peer_loop(
            state.clone(),
            broadcast::channel(8).0,
            BufReader::new(rd).lines(),
            wr,
        ));
        let line = |batch: &[Vec<u8>]| format!("QW1:{}\n", B64.encode(cipher.seal_batch(batch)));
        client
            .write_all(line(&frames[..2]).as_bytes())
            .await
            .unwrap();
        // Establish the session before injecting the bad delta. Otherwise the
        // handshake itself may reject the entire pending FIFO.
        tokio::time::timeout(Duration::from_secs(2), async {
            while state.read().await.codec_stats.frames_rx < 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        client
            .write_all(line(&frames[2..]).as_bytes())
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), peer)
            .await
            .unwrap()
            .unwrap();
        let mut st = state.write().await;
        assert_eq!(st.codec_stats.frames_rx, 2);
        assert!(st.link_stats.is_empty());
        assert!(st.ingest_remote_envelope(
            &envelope(11, WirePayload::FlightDelta { flights: vec![] }),
            1000.0
        ));
    }

    #[tokio::test]
    async fn monthly_projection_counts_headers_once_per_packet_across_frames() {
        let dir = TestDir::new();
        let state = Arc::new(RwLock::new(dir.boot()));
        let (tx, _) = broadcast::channel(1);
        let hdr = L3_L4_OVERHEAD_TCP;
        for count in [1, 3] {
            let id = count.to_string();
            {
                let mut st = state.write().await;
                st.link_stats.insert(id.clone(), LinkLiveStats::default());
                account_tx(&mut st, &id, &vec![vec![1]; count], 120, hdr, 0);
            }
            for i in 0..count {
                let first = i == 0;
                handle_inbound_envelope(
                    &state,
                    &tx,
                    &id,
                    &flight("model"),
                    1,
                    if first { 120 } else { 0 },
                    if first { hdr } else { 0 },
                    first,
                    now_unix(),
                )
                .await;
            }
            let st = state.read().await;
            let link = &st.link_stats[&id];
            assert_eq!((link.tx_header_bytes, link.rx_header_bytes), (hdr, hdr));
            assert_eq!(
                link.monthly_actual_mb * crate::state::MB,
                (240 + 2 * hdr) as f64
            );
            assert!(link.monthly_est_mb >= link.monthly_actual_mb);
        }
    }

    #[tokio::test]
    async fn extreme_traffic_counters_remain_finite() {
        let dir = TestDir::new();
        let mut st = dir.boot();
        let lk = LinkConfig::default();
        let stats = LinkLiveStats {
            tx_packets: u64::MAX,
            rx_packets: u64::MAX,
            tx_wire_bytes: u64::MAX,
            rx_wire_bytes: u64::MAX,
            tx_header_bytes: u64::MAX,
            rx_header_bytes: u64::MAX,
            ..Default::default()
        };

        st.link_stats.insert(lk.id.clone(), stats);
        st.config.links.push(lk.clone());
        st.codec_stats.frames_tx = u64::MAX;
        st.codec_stats.frames_rx = u64::MAX;
        st.codec_stats.wire_bytes_tx = u64::MAX;
        st.codec_stats.header_est_bytes_tx = u64::MAX;
        st.codec_stats.header_est_bytes_rx = u64::MAX;
        st.codec_stats.json_equiv_bytes_tx = u64::MAX;
        st.codec_stats.json_equiv_bytes_rx = u64::MAX;
        let edge = LinkDigestEntry {
            peer_name: "other".into(),
            transport_code: 1,
            online: true,
            rtt_x10_ms: 1,
            tx_bytes: u64::MAX,
            rx_bytes: u64::MAX,
            tx_packets: u64::MAX,
            rx_packets: u64::MAX,
            monthly_est_x100_mb: 1,
            monthly_cap_x10_mb: 1,
        };
        account_tx(&mut st, &lk.id, &[vec![1]], 1, L3_L4_OVERHEAD_TCP, 10);
        let state = Arc::new(RwLock::new(st));
        let (tx, _) = broadcast::channel(1);
        handle_inbound_envelope(
            &state,
            &tx,
            &lk.id,
            &envelope(1, WirePayload::LinkDigest { edges: vec![edge] }),
            1,
            1,
            L3_L4_OVERHEAD_TCP,
            true,
            1000.0,
        )
        .await;
        let st = state.read().await;
        let est = st.link_stats[&lk.id].monthly_est_mb;
        assert!(est.is_finite() && est > 0.0);
        assert_eq!(st.codec_stats.frames_rx, u64::MAX);
        assert_eq!(st.link_stats[&lk.id].rx_packets, u64::MAX);
        assert_eq!(st.link_stats[&lk.id].rx_header_bytes, u64::MAX);
        assert_eq!(st.link_stats[&lk.id].tx_header_bytes, u64::MAX);
        let data = st.build_node_telemetry_json(1000.0);
        assert_eq!(data["codec"]["json_equiv_bytes"], u64::MAX);
        assert_eq!(data["codec"]["header_est_bytes"], u64::MAX);
        for i in 0..2 {
            assert_eq!(data["cluster_edges"][i]["header_pct"], 98.1);
        }
    }
}
