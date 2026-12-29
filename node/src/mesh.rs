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
    E2eeCipher, LinkDigestEntry, MeshEnvelope, PoolCode, TxCheckpoint, WireDeltaState, WirePayload,
    MAX_FRAME_BYTES, SEALED_FRAME_OVERHEAD, SEND_BATCH_FRAMES,
};
use crate::config::{LinkConfig, LinkTransport, SyncProfile, SyncTopic};
use crate::fitting::UBP_PER_BP;
use crate::probe::MAX_FUTURE_SKEW_SEC;
use crate::state::{skew_end_ds, ActiveFlight, BudgetTier, LinkLiveStats, NodeState};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use std::collections::{HashMap, HashSet, VecDeque};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpStream, UdpSocket};
use tokio::sync::{broadcast, RwLock};
use tokio_tungstenite::tungstenite::Message;

const L3_L4_OVERHEAD_UDP: u64 = 64;
pub(crate) const L3_L4_OVERHEAD_TCP: u64 = 52;

#[cfg(test)]
tokio::task_local! {
    static TEST_CLOCK: (f64, tokio::time::Instant);
}

fn now_unix() -> f64 {
    #[cfg(test)]
    if let Ok(now) = TEST_CLOCK.try_with(|(epoch, start)| epoch + start.elapsed().as_secs_f64()) {
        return now;
    }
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
        Some(t) => topics.contains(&t),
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

async fn broadcast_local_batch(
    tx: &broadcast::Sender<(String, MeshEnvelope)>,
    batch: Vec<MeshEnvelope>,
) {
    // Tokio broadcast sends are synchronous. Give receivers a chance to
    // drain a burst before one producer turn fills the 256-slot channel.
    for (i, env) in batch.into_iter().enumerate() {
        if i > 0 && i % 32 == 0 {
            tokio::task::yield_now().await;
        }
        let _ = tx.send(("__local__".to_string(), env));
    }
}

/// Core Mesh Supervisor: drains `state.outbound_queue` into broadcast bus, runs UDP listeners & link workers
pub async fn run_mesh_supervisor(
    mesh_generation: tokio::sync::watch::Receiver<u64>,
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
                broadcast_local_batch(&tx, batch).await;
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

    run_link_reconciler(
        &state,
        &relay_tx,
        mesh_generation,
        &mut shutdown,
        &mut workers,
    )
    .await;
    workers.shutdown().await;
}

#[derive(PartialEq)]
struct LinkFingerprint {
    link: LinkConfig,
    effective_proxy: String,
    psk_hash: blake3::Hash,
}

fn link_fingerprint(cfg: &crate::config::NodeConfig, link: &LinkConfig) -> LinkFingerprint {
    LinkFingerprint {
        link: link.clone(),
        effective_proxy: cfg.effective_proxy(&link.proxy),
        psk_hash: blake3::hash(cfg.cluster_psk.as_bytes()),
    }
}

async fn run_link_reconciler(
    state: &Arc<RwLock<NodeState>>,
    relay_tx: &broadcast::Sender<(String, MeshEnvelope)>,
    mut mesh_generation: tokio::sync::watch::Receiver<u64>,
    shutdown: &mut tokio::sync::watch::Receiver<bool>,
    workers: &mut tokio::task::JoinSet<()>,
) {
    let mut running: HashMap<String, (LinkFingerprint, tokio::task::AbortHandle)> = HashMap::new();
    loop {
        mesh_generation.borrow_and_update();
        let mut desired: HashMap<_, _> = {
            let g = state.read().await;
            g.config
                .links
                .iter()
                .filter(|link| link.enabled)
                .map(|link| (link.id.clone(), link_fingerprint(&g.config, link)))
                .collect()
        };

        // Keep unchanged workers and their buffered UDP debits across config edits.
        running.retain(|id, (fingerprint, handle)| {
            if !handle.is_finished() && desired.get(id) == Some(fingerprint) {
                desired.remove(id);
                true
            } else {
                handle.abort();
                false
            }
        });
        for (id, fingerprint) in desired {
            let handle = workers.spawn(run_single_link_worker(
                state.clone(),
                fingerprint.link.clone(),
                relay_tx.clone(),
                relay_tx.subscribe(),
            ));
            running.insert(id, (fingerprint, handle));
        }
        while workers.try_join_next().is_some() {}
        tokio::select! {
            _ = shutdown.wait_for(|&stop| stop) => break,
            changed = mesh_generation.changed() => if changed.is_err() { break; },
            _ = tokio::time::sleep(Duration::from_secs(2)) => {}
        }
    }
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

#[expect(clippy::too_many_arguments)]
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
        let fresh = allowed && g.ingest_for_mesh(env, now_u, relay_enabled);
        if fresh {
            g.event(
                "mesh_rx",
                None,
                "mesh",
                "Accepted inbound envelope",
                serde_json::json!({"wire_bytes":wire_bytes}),
            );
        }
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
                        relay_ttl: None,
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
    g.event(
        "mesh_rx",
        None,
        "legacy",
        "Accepted legacy peer frame",
        serde_json::json!({"wire_bytes":raw_json.len()}),
    );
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

fn durable(payload: &WirePayload) -> bool {
    matches!(
        payload,
        WirePayload::DictDefine { .. }
            | WirePayload::AnchorResidual { .. }
            | WirePayload::DebitResidual { .. }
            | WirePayload::CurveCrdt { .. }
    )
}

fn hard_cap_allowed(payload: &WirePayload, stream: bool) -> bool {
    matches!(payload, WirePayload::Heartbeat { .. })
        || if stream {
            durable(payload)
        } else {
            matches!(
                payload,
                WirePayload::DictDefine { .. } | WirePayload::AnchorResidual { .. }
            )
        }
}

// Remove the superseded snapshot and append its replacement in sequence
// order. Debit events and dictionary definitions are never interchangeable.
fn coalesce_push(batch: &mut Vec<MeshEnvelope>, env: MeshEnvelope) {
    use WirePayload::*;
    // The first copy may still be queued when a stronger route arrives.
    if let AnchorResidual { pool, .. } = env.payload {
        if let Some(old) = batch.iter_mut().find(|old| {
            old.origin_name == env.origin_name
                && old.incarnation == env.incarnation
                && old.seq == env.seq
                && matches!(old.payload, AnchorResidual { pool: p, .. } if p == pool)
        }) {
            old.ttl = old.ttl.max(env.ttl);
            return;
        }
    }
    if let AnchorResidual {
        pool: PoolCode::Codex,
        ..
    } = env.payload
    {
        // Compare only with the same sender. A tie across deadlines may
        // resolve differently once a delayed opening arrives.
        let same_tick = |old: &MeshEnvelope| {
            old.origin_name == env.origin_name
                && old.ts_ds == env.ts_ds
                && matches!(
                    old.payload,
                    AnchorResidual {
                        pool: PoolCode::Codex,
                        ..
                    }
                )
        };
        // A delayed dated floor may disqualify only the undated zero.
        // Keep the best reading in each eligibility class in either order.
        // A higher rank or incarnation only supersedes a vote if it can
        // reach every hop that the other vote can reach.
        let supersedes = |winner: &MeshEnvelope, loser: &MeshEnvelope| {
            if winner.ttl < loser.ttl {
                return false;
            }
            if winner.incarnation != loser.incarnation {
                return winner.incarnation > loser.incarnation;
            }
            let a = winner.anchor_rank().unwrap();
            let b = loser.anchor_rank().unwrap();
            a.same_codex_eligibility(b) && a >= b
        };
        if batch
            .iter()
            .any(|old| same_tick(old) && supersedes(old, &env))
        {
            return;
        }
        // Even identical readings at different ticks can straddle another
        // origin's poll and change its cycle eligibility.
        batch.retain(|old| !same_tick(old) || !supersedes(&env, old));
        batch.push(env);
        return;
    }
    let previous = batch
        .iter()
        .position(|old| match (&old.payload, &env.payload) {
            (Heartbeat { .. }, Heartbeat { .. })
            | (FlightDelta { .. }, FlightDelta { .. })
            | (LinkDigest { .. }, LinkDigest { .. }) => old.origin_name == env.origin_name,
            // Distinct AGY ticks may be on opposite sides of the peer's skew boundary.
            (AnchorResidual { pool: a, .. }, AnchorResidual { pool: b, .. }) => {
                a == b && old.ts_ds == env.ts_ds
            }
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

// One cursor per stream, initialized under the same read lock and at the
// same instant as reconnect replay. No timer runs on an idle, caught-up link.
pub(crate) struct DeferredReplay {
    eligible_watermark_ds: i64,
    next_future_ds: Option<i64>,
    // A competing read, echo or packet reservation can cancel next() while
    // it waits for the state lock. Keep the consumed broadcast across polls.
    pending: Option<(String, MeshEnvelope)>,
}

impl DeferredReplay {
    pub(crate) fn new(state: &NodeState, now: f64) -> Self {
        let eligible_watermark_ds = skew_end_ds(now);
        Self {
            eligible_watermark_ds,
            next_future_ds: state.next_future_eligible_ds(eligible_watermark_ds),
            pending: None,
        }
    }

    async fn wait(next: Option<i64>) {
        let Some(tick) = next else {
            return std::future::pending().await;
        };
        // Recheck distant wall-clock deadlines in bounded increments. Leave
        // half a tick for rounding at the inclusive skew boundary.
        let delay = tick as f64 / 10. - MAX_FUTURE_SKEW_SEC + 0.05 - now_unix();
        // An already due timer must remain ready even if select! restarts
        // this future on every incoming frame.
        if delay > 0. {
            let wait = Duration::from_secs_f64(delay.min(86_400.));
            tokio::time::sleep_until(tokio::time::Instant::now() + wait).await;
        }
    }

    // The leading replay count lets configured links flush eligible records
    // through their budget queue without starting another coalescing window.
    pub(crate) async fn next(
        &mut self,
        state: &RwLock<NodeState>,
        link_id: &str,
        rx: &mut broadcast::Receiver<(String, MeshEnvelope)>,
    ) -> Result<(Vec<MeshEnvelope>, usize), broadcast::error::RecvError> {
        if self.pending.is_none() {
            tokio::select! {
                _ = Self::wait(self.next_future_ds) => {}
                res = rx.recv() => self.pending = Some(res?),
            }
        }
        let g = state.read().await;
        let now = now_unix();
        let (mut batch, next) = g.deferred_future_envelopes(self.eligible_watermark_ds, now);
        self.eligible_watermark_ds = skew_end_ds(now);
        self.next_future_ds = next;
        let mut live = None;
        if let Some((src, env)) = self.pending.take() {
            // A live event can also fall inside the newly visible interval.
            // Apply the normal source exclusion and send that version once.
            let same_version = |e: &MeshEnvelope| {
                (e.incarnation, e.seq, &e.origin_name)
                    == (env.incarnation, env.seq, &env.origin_name)
            };
            if src == link_id {
                batch.retain(|e| !same_version(e));
            } else if !skew_excluded(&env, self.eligible_watermark_ds)
                && !batch.iter().any(same_version)
            {
                live = Some(env);
            }
        }
        let replayed = batch.len();
        batch.extend(live);
        Ok((batch, replayed))
    }
}

fn skew_excluded(env: &MeshEnvelope, end: i64) -> bool {
    env.ts_ds > end
        && matches!(
            env.payload,
            WirePayload::AnchorResidual {
                pool: PoolCode::Codex,
                ..
            } | WirePayload::DebitResidual { .. }
        )
}

#[derive(Default)]
struct Outbox {
    deferred: Option<DeferredReplay>,
    replay_due: bool,
    batch: Vec<MeshEnvelope>,
    started: Option<Instant>,
    last_hb: Option<Instant>,
    last_hb_seq: u64,
    digests: HashMap<String, (Vec<LinkDigestEntry>, Instant)>,
}

impl Outbox {
    fn filter(&mut self, tier: BudgetTier, stream: bool) {
        self.batch.retain(|env| {
            if tier == BudgetTier::HardCap {
                return hard_cap_allowed(&env.payload, stream);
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
        tx_pending: bool,
    ) -> Vec<MeshEnvelope> {
        let stream = link.transport != LinkTransport::LanUdp;
        loop {
            let (tier, idle) = {
                let g = state.read().await;
                let stats = g.link_stats.get(&link.id);
                if stream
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
            // Continue draining broadcasts into this link's unencoded queue
            // while an earlier packet owns the delta baseline and awaits tokens.
            if !tx_pending
                && (self.replay_due || wait.is_zero() || self.batch.len() >= batch_limit(tier))
            {
                if hb_wait.is_zero() {
                    let mut g = state.write().await;
                    let hb = build_heartbeat_env(&mut g, 0);
                    self.last_hb = Some(Instant::now());
                    self.last_hb_seq = hb.seq;
                    self.batch.push(hb);
                }
                self.filter(tier, stream);
                self.replay_due = false;
                self.started = None;
                if !self.batch.is_empty() {
                    return std::mem::take(&mut self.batch);
                }
                continue;
            }
            tokio::select! {
                _ = tokio::time::sleep(wait), if !tx_pending => {}
                result = async {
                    if let Some(replay) = &mut self.deferred {
                        replay.next(state, &link.id, rx).await
                    } else {
                        rx.recv().await.map(|(src, env)| {
                            (if src == link.id { Vec::new() } else { vec![env] }, 0)
                        })
                    }
                } => match result {
                    Ok((envs, replayed)) => for (i, env) in envs.into_iter().enumerate() {
                        if !topic_allowed(&link.send_topics, &env.payload)
                            || (tier == BudgetTier::HardCap && !hard_cap_allowed(&env.payload, stream)) {
                            continue;
                        }
                        self.started.get_or_insert_with(Instant::now);
                        self.replay_due |= i < replayed;
                        if stream && durable(&env.payload) {
                            self.batch.push(env);
                        } else {
                            coalesce_push(&mut self.batch, env);
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) if stream => {
                        // An empty batch closes either stream worker. Its next
                        // handshake starts a fresh codec and durable replay.
                        eprintln!("mesh link {} lagged by {skipped} frames, reconnecting", link.id);
                        return Vec::new();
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

const REPLAY_PACKET_BYTES: u64 = 4096;

// Only HardCap reservations must fit one burst including transport framing.
fn stream_frame_limit(ssh: bool, hard_cap: bool) -> usize {
    if !hard_cap {
        // The stdio bridge streams arbitrarily long QW1 lines in chunks.
        return if ssh { usize::MAX } else { MAX_FRAME_BYTES };
    }
    let bytes = crate::state::BURST as usize - L3_L4_OVERHEAD_TCP as usize;
    let sealed = if ssh {
        (bytes - b"QW1:\n".len()) / 4 * 3 // padded base64
    } else {
        bytes
    };
    sealed - SEALED_FRAME_OVERHEAD
}

// Preflight only the identity. The actual reservation happens after connect.
async fn outbound_handshake(
    state: &Arc<RwLock<NodeState>>,
    link: &LinkConfig,
) -> Option<(WireDeltaState, StreamPacket)> {
    loop {
        let delay = {
            let g = state.read().await;
            let mut delta = WireDeltaState::default();
            let hello = dict_handshake(&g, false);
            let frames = delta.encode_link(&hello);
            let cipher = E2eeCipher::from_psk(&g.config.cluster_psk);
            let ssh = link.transport == LinkTransport::SshStdio;
            let bytes = stream_packet(&cipher, &frames, ssh);
            let cost = bytes.len() as u64 + L3_L4_OVERHEAD_TCP;
            let now = now_unix();
            if cost > REPLAY_PACKET_BYTES {
                drop(g);
                mark_link_error(state, &link.id, "identity exceeds handshake limit").await;
                return None;
            }
            if g.available_tx(&link.id, now) >= cost as f64 {
                return Some((
                    delta,
                    StreamPacket {
                        checkpoint: None,
                        bytes,
                        frames,
                        durable: Vec::new(),
                        json_bytes: estimate_json_equiv_bytes(&hello[0].payload),
                    },
                ));
            }
            g.tx_retry_delay(&link.id, now, cost)
                .unwrap_or(Duration::from_secs(30))
        };
        mark_link_error(state, &link.id, "waiting for traffic budget").await;
        tokio::time::sleep(delay).await;
    }
}

fn outbound_replay(g: &NodeState, link: &LinkConfig, now: f64) -> Vec<MeshEnvelope> {
    let hard = g
        .link_stats
        .get(&link.id)
        .is_some_and(|s| s.budget_tier == BudgetTier::HardCap);
    let mut envs = Vec::new();
    if !hard {
        // At HardCap, encode_link still defines names on first use.
        envs.extend(dict_handshake(g, true).into_iter().skip(1));
    }
    // Replay only the latest requested snapshots, in sequence order before
    // anchor replay can advance the receiver's shared deduplication window.
    let first = envs.len();
    envs.extend(
        g.published_curves
            .values()
            .chain(g.published_flights.iter())
            .filter(|e| topic_allowed(&link.send_topics, &e.payload))
            .cloned(),
    );
    envs[first..].sort_unstable_by_key(|e| e.seq);
    if link.send_topics.contains(&SyncTopic::Anchors) {
        envs.extend(g.reconnect_anchors(now));
    }
    if link.send_topics.contains(&SyncTopic::Debits) {
        envs.extend(g.reconnect_debits(now));
    }
    envs
}

struct StreamPacket {
    checkpoint: Option<TxCheckpoint>,
    bytes: Vec<u8>,
    frames: Vec<Vec<u8>>,
    json_bytes: u64,
    // Original envelopes survive failed reservations and writes. Encoded
    // deltas and link-local dictionaries cannot cross a connection boundary.
    durable: Vec<MeshEnvelope>,
}

enum Reservation {
    Ready,
    Reframe(TxCheckpoint),
}

impl StreamPacket {
    // Wait only for this packet. Keep receiving while tokens refill and
    // never hold the state lock across a sleep or a transport write.
    async fn reserve(&self, state: &RwLock<NodeState>, id: &str) -> std::io::Result<Reservation> {
        let cost = self.bytes.len() as u64 + L3_L4_OVERHEAD_TCP;
        loop {
            let delay = {
                let mut g = state.write().await;
                if g.shutting_down {
                    return Err(std::io::Error::other("node shutting down"));
                }
                let now = now_unix();
                if g.allow_tx(id, now, cost) {
                    return Ok(Reservation::Ready);
                }
                if let Some(saved) = self.checkpoint.filter(|_| {
                    g.link_stats
                        .get(id)
                        .is_some_and(|s| s.budget_tier == BudgetTier::HardCap)
                }) {
                    return Ok(Reservation::Reframe(saved));
                }
                g.tx_retry_delay(id, now, cost)
                    .ok_or_else(|| std::io::Error::other("monthly traffic budget exhausted"))?
            };
            tokio::time::sleep(delay).await;
        }
    }

    async fn send(
        &mut self,
        state: &RwLock<NodeState>,
        id: &str,
        mut sink: StreamSink<'_>,
    ) -> std::io::Result<()> {
        sink.send_packet(
            state,
            id,
            std::mem::take(&mut self.bytes),
            &self.frames,
            self.json_bytes,
        )
        .await
    }

    async fn handshake(
        mut self,
        state: &RwLock<NodeState>,
        id: &str,
        sink: StreamSink<'_>,
    ) -> std::io::Result<()> {
        self.reserve(state, id).await?;
        self.send(state, id, sink).await
    }
}

// A queued definition can outgrow the bucket when the tier changes. Roll
// back to the last sent frame and re-encode unsent durable events so the
// usual HardCap filter also skips payloads requiring a missing definition.
async fn reserve_front(
    pending: &mut VecDeque<StreamPacket>,
    state: &RwLock<NodeState>,
    id: &str,
    delta: &mut WireDeltaState,
    cipher: &E2eeCipher,
    ssh: bool,
) -> std::io::Result<bool> {
    while let Some(packet) = pending.front() {
        match packet.reserve(state, id).await? {
            Reservation::Ready => return Ok(true),
            Reservation::Reframe(saved) => {
                delta.restore_tx(saved);
                let unsent: Vec<_> = pending.drain(..).flat_map(|p| p.durable).collect();
                *pending = stream_packets(
                    cipher,
                    delta,
                    &unsent,
                    ssh,
                    true,
                    batch_limit(BudgetTier::HardCap),
                );
            }
        }
    }
    Ok(false)
}

fn carry_unsent(
    pending: VecDeque<StreamPacket>,
    outbox: Outbox,
    link: &LinkConfig,
) -> Vec<MeshEnvelope> {
    // A disconnect can race the state read after receiving a broadcast.
    let received = outbox
        .deferred
        .and_then(|cursor| cursor.pending)
        .filter(|(src, env)| src != &link.id && topic_allowed(&link.send_topics, &env.payload))
        .map(|(_, env)| env);
    pending
        .into_iter()
        .flat_map(|p| p.durable)
        .chain(outbox.batch.into_iter().filter(|e| durable(&e.payload)))
        .chain(received.filter(|e| durable(&e.payload)))
        .collect()
}

// The replay owns the stream until its last packet. A failed write ends
// the connection, so no live batch can use a partially sent delta baseline.
async fn replay_packets(
    state: &RwLock<NodeState>,
    link: &LinkConfig,
    delta: &mut WireDeltaState,
    cipher: &E2eeCipher,
    carry_durable: &mut Vec<MeshEnvelope>,
) -> (VecDeque<StreamPacket>, DeferredReplay) {
    let (mut envs, hard_cap, deferred) = {
        let g = state.read().await;
        let hard_cap = g
            .link_stats
            .get(&link.id)
            .is_some_and(|s| s.budget_tier == BudgetTier::HardCap);
        let now = now_unix();
        (
            outbound_replay(&g, link, now),
            hard_cap,
            DeferredReplay::new(&g, now),
        )
    };
    if !carry_durable.is_empty() {
        // Keep the timeline order of rebuilt snapshots. Sequence zero
        // definitions are interned by name by the fresh link codec.
        let mut seen = HashSet::new();
        envs.extend(
            carry_durable
                .drain(..)
                .filter(|e| !skew_excluded(e, deferred.eligible_watermark_ds)),
        );
        envs.retain(|e| e.seq == 0 || seen.insert((e.origin_name.clone(), e.incarnation, e.seq)));
    }
    let packets = stream_packets(
        cipher,
        delta,
        &envs,
        link.transport == LinkTransport::SshStdio,
        hard_cap,
        batch_limit(BudgetTier::HardCap),
    );
    (packets, deferred)
}

fn stream_packets(
    cipher: &E2eeCipher,
    delta: &mut WireDeltaState,
    envs: &[MeshEnvelope],
    ssh: bool,
    hard_cap: bool,
    limit: usize,
) -> VecDeque<StreamPacket> {
    let max_frame = stream_frame_limit(ssh, hard_cap);
    let burst_limit = stream_frame_limit(ssh, true);
    let mut checkpoints = HashMap::new();
    let mut json_bytes = 0;
    let mut frames = VecDeque::new();
    let mut originals = VecDeque::new();
    for env in envs {
        let (encoded, oversized) = delta.encode_queued(env, max_frame, burst_limit);
        if encoded.is_empty() {
            continue;
        }
        for (i, saved) in oversized {
            checkpoints.insert(frames.len() + i, saved);
        }
        json_bytes += estimate_json_equiv_bytes(&env.payload);
        frames.extend(encoded);
        if durable(&env.payload) {
            // Implicit definitions can span packets. Retire the envelope
            // only with its final frame, after the actual payload is sent.
            originals.push_back((frames.len(), env));
        }
    }
    let mut through = 0;
    let mut packets = VecDeque::new();
    while !frames.is_empty() {
        let mut count = frames.len().min(limit);
        let bytes = loop {
            let bytes = stream_packet(cipher, &frames.make_contiguous()[..count], ssh);
            if count == 1 || bytes.len() as u64 + L3_L4_OVERHEAD_TCP <= REPLAY_PACKET_BYTES {
                break bytes;
            }
            count /= 2;
        };
        // Every frame above the burst is isolated by the smaller replay packet limit.
        let checkpoint = checkpoints.remove(&through);
        through += count;
        let mut durable = Vec::new();
        while originals.front().is_some_and(|(end, _)| *end <= through) {
            durable.push(originals.pop_front().unwrap().1.clone());
        }
        packets.push_back(StreamPacket {
            checkpoint,
            bytes,
            frames: frames.drain(..count).collect(),
            json_bytes: std::mem::take(&mut json_bytes),
            durable,
        });
    }
    packets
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
        let batch = outbox.next(&state, &link, relay_rx, false).await;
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
        if (hard && !hard_cap_allowed(&env.payload, false))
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
    let mut carry_durable = Vec::new();
    loop {
        let Some((mut tx_delta, hello)) = outbound_handshake(&state, &link).await else {
            return;
        };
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
        let mut rx_delta = WireDeltaState::default();
        let mut outbox = Outbox::default();
        let cipher = E2eeCipher::from_psk(&state.read().await.config.cluster_psk);
        let Some(mut pending) = exchange_handshake(
            hello.handshake(&state, &link.id, StreamSink::Ssh(&mut stdin)),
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

        let (mut pending_tx, deferred) =
            replay_packets(&state, &link, &mut tx_delta, &cipher, &mut carry_durable).await;
        outbox.deferred = Some(deferred);
        loop {
            let queued = !pending_tx.is_empty();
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
                ready = reserve_front(&mut pending_tx, &state, &link.id, &mut tx_delta, &cipher, true), if queued => {
                    if matches!(ready, Ok(false)) { continue; }
                    if ready.is_err() || pending_tx[0].send(&state, &link.id, StreamSink::Ssh(&mut stdin)).await.is_err() {
                        break;
                    }
                    pending_tx.pop_front();
                }
                batch = outbox.next(&state, &link, relay_rx, queued) => {
                    if batch.is_empty() || write_stream_batch(
                        &state, &link.id, &mut tx_delta, &batch,
                        StreamSink::Ssh(&mut stdin), Some(&mut pending_tx),
                    ).await.is_err() {
                        break;
                    }
                }
            }
        }

        carry_durable = carry_unsent(pending_tx, outbox, &link);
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
    write_stream_batch(
        state,
        link_id,
        tx_delta,
        envs,
        StreamSink::InboundWs(sink),
        None,
    )
    .await
}

async fn write_ssh_qwire_batch(
    state: &Arc<RwLock<NodeState>>,
    stdin: &mut (impl tokio::io::AsyncWrite + Unpin + Send),
    link_id: &str,
    tx_delta: &mut WireDeltaState,
    envs: &[MeshEnvelope],
) -> std::io::Result<()> {
    write_stream_batch(state, link_id, tx_delta, envs, StreamSink::Ssh(stdin), None).await
}

// Configured stream workers drain pending packets in select! alongside
// inbound reads. A direct writer waits here instead.
async fn write_stream_batch(
    state: &RwLock<NodeState>,
    link_id: &str,
    tx_delta: &mut WireDeltaState,
    envs: &[MeshEnvelope],
    mut sink: StreamSink<'_>,
    pending: Option<&mut VecDeque<StreamPacket>>,
) -> std::io::Result<()> {
    let ssh = matches!(sink, StreamSink::Ssh(_));
    let (cipher, tier, capped) = {
        let g = state.read().await;
        let stats = g.link_stats.get(link_id);
        (
            E2eeCipher::from_psk(&g.config.cluster_psk),
            stats.map(|s| s.budget_tier).unwrap_or_default(),
            stats.is_some_and(|s| s.monthly_cap_mb != 0.0),
        )
    };
    // Include implicit dictionary frames in the packet limit. Normal
    // handshakes retain the original v2 chunk size.
    let limit = if tier == BudgetTier::Normal {
        SEND_BATCH_FRAMES
    } else {
        batch_limit(tier)
    };
    if (capped || pending.is_some()) && envs.iter().any(|e| durable(&e.payload)) {
        // The tier can change after the outbox drained a mixed batch.
        let filtered;
        let envs = if tier == BudgetTier::HardCap && envs.iter().any(|e| !durable(&e.payload)) {
            filtered = envs
                .iter()
                .filter(|e| durable(&e.payload))
                .cloned()
                .collect::<Vec<_>>();
            &filtered[..]
        } else {
            envs
        };
        if let Some(queue) = pending {
            // No later delta can be encoded until the queue drains. A failed
            // reservation or write closes the stream and discards its codec.
            queue.extend(stream_packets(
                &cipher,
                tx_delta,
                envs,
                ssh,
                tier == BudgetTier::HardCap,
                limit,
            ));
        } else {
            let mut next = tx_delta.clone();
            let mut queue = stream_packets(
                &cipher,
                &mut next,
                envs,
                ssh,
                tier == BudgetTier::HardCap,
                limit,
            );
            while reserve_front(&mut queue, state, link_id, &mut next, &cipher, ssh).await? {
                let packet = queue.pop_front().unwrap();
                sink.send_packet(
                    state,
                    link_id,
                    packet.bytes,
                    &packet.frames,
                    packet.json_bytes,
                )
                .await?;
            }
            *tx_delta = next;
        }
        return Ok(());
    }
    // Ephemeral updates may be skipped without advancing the delta baseline.
    let critical_only = envs.iter().all(|e| hard_cap_allowed(&e.payload, true));
    if tier == BudgetTier::HardCap && !critical_only {
        return Ok(());
    }
    let mut staged = capped.then(|| tx_delta.clone());
    let frames = staged
        .as_mut()
        .unwrap_or(tx_delta)
        .encode_stream(envs, stream_frame_limit(ssh, tier == BudgetTier::HardCap));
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
        sink.send_packet(
            state,
            link_id,
            packet,
            chunk,
            std::mem::take(&mut json_total),
        )
        .await?;
    }
    Ok(())
}

impl StreamSink<'_> {
    async fn send_packet(
        &mut self,
        state: &RwLock<NodeState>,
        link_id: &str,
        packet: Vec<u8>,
        chunk: &[Vec<u8>],
        json_bytes: u64,
    ) -> std::io::Result<()> {
        let ssh = matches!(self, StreamSink::Ssh(_));
        let wire = packet.len() as u64;
        match self {
            StreamSink::Ssh(writer) => {
                // A single dictionary frame may exceed the packet target.
                // Split writes without changing the QW1 line or delta framing.
                for chunk in packet.chunks(REPLAY_PACKET_BYTES as usize) {
                    writer.write_all(chunk).await?;
                }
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
        if (ssh || matches!(self, StreamSink::InboundWs(_))) && !g.link_stats.contains_key(link_id)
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
        account_tx(&mut g, link_id, chunk, wire, L3_L4_OVERHEAD_TCP, json_bytes);
        Ok(())
    }
}

/// Outbound WSS link with transparent `direct` / `system` / manual `http://` / manual `socks5://` proxy connector!
async fn run_wss_link(
    state: Arc<RwLock<NodeState>>,
    link: LinkConfig,
    relay_tx: broadcast::Sender<(String, MeshEnvelope)>,
    relay_rx: &mut broadcast::Receiver<(String, MeshEnvelope)>,
) {
    let mut carry_durable = Vec::new();
    'connect: loop {
        let Some((mut tx_delta, hello)) = outbound_handshake(&state, &link).await else {
            return;
        };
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
        let mut rx_delta = WireDeltaState::default();
        let mut outbox = Outbox::default();
        let psk = state.read().await.config.cluster_psk.clone();
        let cipher = E2eeCipher::from_psk(&psk);
        let Some(pending) = exchange_handshake(
            hello.handshake(&state, &link.id, StreamSink::Ws(&mut ws_tx)),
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
        let (mut pending_tx, deferred) =
            replay_packets(&state, &link, &mut tx_delta, &cipher, &mut carry_durable).await;
        outbox.deferred = Some(deferred);
        // The reader must never wait for the sink. Only the newest heartbeat
        // echo matters, and tungstenite flushes automatic pongs on the next poll.
        let (echo_tx, mut echo_rx) = tokio::sync::watch::channel(0u64);
        let read = async {
            while let Some(Ok(msg)) = ws_rx.next().await {
                match msg {
                    Message::Binary(pkt) => {
                        let now_u = now_unix();
                        let psk = state.read().await.config.cluster_psk.clone();
                        let cipher = E2eeCipher::from_psk(&psk);
                        let Some(frames) = stream_frames(&cipher, &mut rx_delta, &pkt) else {
                            break;
                        };
                        for (idx, (env, plain_len)) in frames.into_iter().enumerate() {
                            if let WirePayload::Heartbeat { echo_seq, .. } = env.payload {
                                if echo_seq != 0 {
                                    echo_tx.send_replace(echo_seq);
                                }
                            }
                            handle_inbound_envelope(
                                &state,
                                &relay_tx,
                                &link.id,
                                &env,
                                plain_len,
                                if idx == 0 { pkt.len() as u64 } else { 0 },
                                if idx == 0 { L3_L4_OVERHEAD_TCP } else { 0 },
                                idx == 0,
                                now_u,
                            )
                            .await;
                        }
                    }
                    Message::Ping(p) => {
                        let bytes = p.len() as u64;
                        let mut g = state.write().await;
                        g.record_traffic(&link.id, now_unix(), false, bytes, L3_L4_OVERHEAD_TCP);
                        if !g.allow_tx(&link.id, now_unix(), bytes + L3_L4_OVERHEAD_TCP) {
                            break;
                        }
                        g.record_traffic(&link.id, now_unix(), true, bytes, L3_L4_OVERHEAD_TCP);
                    }
                    Message::Pong(p) => {
                        state.write().await.record_traffic(
                            &link.id,
                            now_unix(),
                            false,
                            p.len() as u64,
                            L3_L4_OVERHEAD_TCP,
                        );
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
        };
        // Keep unencoded durable events available for reconnect if the reader
        // closes while write_stream_batch is waiting for the state lock.
        let mut in_flight = Vec::new();
        let write = async {
            loop {
                let queued = !pending_tx.is_empty();
                tokio::select! {
                    Ok(()) = echo_rx.changed() => {
                        let echo = *echo_rx.borrow_and_update();
                        if let Some(rtt) = outbox.rtt(echo) {
                            if let Some(ls) = state.write().await.link_stats.get_mut(&link.id) {
                                ls.rtt_ms = Some(rtt);
                            }
                        }
                    }
                    ready = reserve_front(&mut pending_tx, &state, &link.id, &mut tx_delta, &cipher, false), if queued => {
                        if matches!(ready, Ok(false)) { continue; }
                        if ready.is_err() || pending_tx[0].send(&state, &link.id, StreamSink::Ws(&mut ws_tx)).await.is_err() {
                            break;
                        }
                        pending_tx.pop_front();
                    }
                    batch = outbox.next(&state, &link, relay_rx, queued) => {
                        in_flight = batch;
                        if in_flight.is_empty() || write_stream_batch(
                            &state, &link.id, &mut tx_delta, &in_flight,
                            StreamSink::Ws(&mut ws_tx), Some(&mut pending_tx),
                        ).await.is_err() {
                            break;
                        }
                        in_flight.clear();
                    }
                }
            }
        };
        tokio::select! {
            _ = read => {}
            _ = write => {}
        }
        outbox.batch.extend(in_flight);

        carry_durable = carry_unsent(pending_tx, outbox, &link);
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

// A full queue and a pending final flush are both healthy while stdout
// advances. Start a fresh grace period after an idle connection.
async fn while_stdout_progresses<F: std::future::Future>(
    work: F,
    start: Instant,
    last_stdout_progress_ms: &AtomicU64,
) -> Option<F::Output> {
    const STALL_MS: u64 = 1600;
    let waiting_since = start.elapsed().as_millis() as u64;
    tokio::pin!(work);
    loop {
        let last = waiting_since.max(last_stdout_progress_ms.load(Ordering::Relaxed));
        let idle = (start.elapsed().as_millis() as u64).saturating_sub(last);
        if idle >= STALL_MS {
            return None;
        }
        if let Ok(result) =
            tokio::time::timeout(Duration::from_millis(STALL_MS - idle), &mut work).await
        {
            return Some(result);
        }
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
    let start = Instant::now();
    let last_stdout_progress_ms = Arc::new(AtomicU64::new(0));
    let progress = last_stdout_progress_ms.clone();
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
                progress.store(start.elapsed().as_millis() as u64, Ordering::Relaxed);
            }
            let _ = done.send(());
        })?;
    let mut stalled = false;
    let result = tokio::select! {
        r = async {
            while let Some(line) = rx.recv().await {
                wr.write_all(line.as_bytes()).await?;
            }
            wr.flush().await
        } => r,
        r = async {
            // Bound each blocking write so a 4 KiB/s reader can report
            // progress every quarter second, even during a long replay.
            let mut buf = [0; 1024];
            loop {
                let n = rd.read(&mut buf).await?;
                if n == 0 { break; }
                // A stalled queue also prevents reading daemon EOF. Close the
                // session on sustained backpressure instead of dropping bytes.
                let send = out_tx.send(buf[..n].to_vec());
                match while_stdout_progresses(send, start, &last_stdout_progress_ms).await {
                    Some(Ok(())) => {}
                    Some(Err(_)) => break,
                    None => {
                        stalled = true;
                        break;
                    }
                }
            }
            Ok(())
        } => r,
        _ = out_tx.closed() => Ok(()),
    };
    drop(out_tx);
    if !stalled {
        let _ = while_stdout_progresses(drained, start, &last_stdout_progress_ms).await;
    }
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

    let handshake = dict_handshake(&*state.read().await, false);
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

    // Only identity is deadline-bound. Use the outbound replay builder so
    // model definitions, snapshots and durable events share one delta stream.
    let link = LinkConfig {
        id: link_id.clone(),
        transport: LinkTransport::SshStdio,
        ..Default::default()
    };
    let (mut pending_tx, mut deferred) =
        replay_packets(&state, &link, &mut tx_delta, &cipher, &mut Vec::new()).await;
    // Keep reading while a write is backpressured, even when both peers
    // replay at once. One writer owns the codec and never interleaves deltas.
    let (ack_tx, mut ack_rx) = tokio::sync::watch::channel(0u64);
    let write = async {
        while let Ok(true) = reserve_front(
            &mut pending_tx,
            &state,
            &link_id,
            &mut tx_delta,
            &cipher,
            true,
        )
        .await
        {
            let mut packet = pending_tx.pop_front().unwrap();
            if packet
                .send(&state, &link_id, StreamSink::Ssh(&mut stdout))
                .await
                .is_err()
            {
                return;
            }
        }
        if !pending_tx.is_empty() {
            return;
        }
        loop {
            let batch = tokio::select! {
                // Only the latest heartbeat needs an echo after a slow replay.
                Ok(()) = ack_rx.changed() => {
                    let echo = *ack_rx.borrow_and_update();
                    vec![build_heartbeat_env(&mut *state.write().await, echo)]
                }
                res = deferred.next(&state, &link_id, &mut relay_rx) => {
                    // On lag, close the session so the peer reconnects and replays.
                    let Ok((batch, _)) = res else { break };
                    if batch.is_empty() { continue; }
                    batch
                }
            };
            if write_ssh_qwire_batch(&state, &mut stdout, &link_id, &mut tx_delta, &batch)
                .await
                .is_err()
            {
                break;
            }
        }
    };
    let read = async {
        while let Ok(Some(line)) = buffered_line(&mut pending, &mut stdin_lines).await {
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
                ack_tx.send_replace(echo);
            }
        }
    };
    tokio::select! {
        _ = read => {}
        _ = write => {}
    }
    state.write().await.link_stats.remove(&link_id);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::regression::{envelope, TestDir};

    #[test]
    fn link_fingerprint_tracks_effective_proxy_and_psk() {
        let mut cfg = crate::config::NodeConfig::default();
        let direct = LinkConfig {
            transport: LinkTransport::LanUdp,
            proxy: "direct".into(),
            ..Default::default()
        };
        let inherited = LinkConfig {
            proxy: "default".into(),
            ..direct.clone()
        };
        let udp = link_fingerprint(&cfg, &direct);
        let before = link_fingerprint(&cfg, &inherited);
        cfg.default_proxy = "http://localhost:8080".into();
        assert!(udp == link_fingerprint(&cfg, &direct));
        assert!(before != link_fingerprint(&cfg, &inherited));
        cfg.cluster_psk.push('x');
        assert!(udp != link_fingerprint(&cfg, &direct));
    }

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
    fn coalescing_preserves_credit_drop_before_a_rebound() {
        let dir = crate::regression::TestDir::new();
        let mut peer = dir.boot();
        let poll = |seq, tick, credits: i64| {
            let mut env = envelope(
                seq,
                WirePayload::AnchorResidual {
                    pool: PoolCode::Codex,
                    server_rem_ubp: 0,
                    window_5h_ubp: -1,
                    reset_ts_sec: 10_000,
                    credits_x100: credits * 100,
                },
            );
            env.ts_ds = tick;
            env
        };
        assert!(peer.ingest_remote_envelope(&poll(1, 9900, 500), 990.));
        let mut batch = Vec::new();
        coalesce_push(&mut batch, poll(2, 10000, 450));
        let mut absent = poll(3, 10001, 0);
        if let WirePayload::AnchorResidual { credits_x100, .. } = &mut absent.payload {
            *credits_x100 = -1;
        }
        coalesce_push(&mut batch, absent);
        assert_eq!(batch.len(), 2);
        coalesce_push(&mut batch, poll(4, 10002, 500));
        assert_eq!(batch.len(), 3);
        for env in &batch {
            assert!(peer.ingest_remote_envelope(env, 1000.2));
        }
        let live = &peer.build_live_json(1000.2)["codex"];
        assert_eq!(live["credits"], 450.);
        // The first hour uses a minimum half-hour of coverage.
        assert_eq!(live["credits_rate_1h"], 100.);
    }

    #[test]
    fn codex_coalescing_preserves_both_sides_of_an_intervening_peer_poll() {
        use crate::regression::codex_wire;
        let dir = TestDir::new();
        let mut peer = dir.boot();
        assert!(peer.ingest_remote_envelope(&codex_wire("q", 1, 1, 1001, 0, 10000, 450), 1002.));
        let mut batch = Vec::new();
        coalesce_push(&mut batch, codex_wire("p", 1, 1, 1000, 99, 20000, 500));
        coalesce_push(&mut batch, codex_wire("p", 1, 2, 1002, 98, 20000, 500));
        assert_eq!(batch.len(), 2);
        for env in batch {
            assert!(peer.ingest_remote_envelope(&env, 1002.));
        }
        assert_eq!(peer.build_live_json(1002.)["codex"]["credits"], 500.);
    }

    #[tokio::test]
    async fn r14_02_undated_zero_preserves_same_tick_fallback_in_every_order() {
        use crate::regression::{check_codex_recovery, codex_wire, THREE_POLL_ORDERS};
        let polls = [
            codex_wire("q", 1, 1, 1000, 99, 10000, 500),
            codex_wire("p", 1, 1, 1020, 4, 0, 500),
            codex_wire("p", 1, 2, 1020, 0, 0, 450),
        ];
        for order in THREE_POLL_ORDERS {
            let dir = TestDir::new();
            let mut st = dir.boot();
            let mut batch = Vec::new();
            for i in order {
                coalesce_push(&mut batch, polls[i].clone());
            }
            assert_eq!(batch.len(), 3, "{order:?}");
            for poll in batch {
                st.ingest_remote_envelope(&poll, 1020.);
            }
            check_codex_recovery(&dir, st, |s| {
                assert_eq!(s.pools[0].rem_pct, Some(4.), "{order:?}");
                assert_eq!(
                    s.build_live_json(1020.)["codex"]["rem_pct"],
                    4.,
                    "{order:?}"
                );
            })
            .await;
        }
    }

    #[test]
    fn r16_03_undated_exhaustion_matches_coalescing_live_and_history() {
        use crate::regression::codex_wire;
        for (ubp, exhausted) in [(500, true), (501, true), (504, true), (505, false)] {
            let mut low = codex_wire("p", 1, 2, 1020, 0, 0, 500);
            if let WirePayload::AnchorResidual { server_rem_ubp, .. } = &mut low.payload {
                *server_rem_ubp = ubp;
            }
            let dir = TestDir::new();
            let mut st = dir.boot();
            assert!(st.ingest_remote_envelope(&low, 1020.));
            assert_eq!(
                st.build_live_json(1020.)["codex"]["credits_mode"],
                exhausted
            );
            let h = st.history_snapshot(0., 1020.).build_history_json().unwrap();
            assert_eq!(
                h["series"][0]["codex_smooth_pct"],
                if exhausted { 0.005 } else { 0.0051 }
            );

            let fallback = codex_wire("p", 1, 1, 1020, 4, 0, 500);
            for polls in [[&low, &fallback], [&fallback, &low]] {
                let mut batch = Vec::new();
                for poll in polls {
                    coalesce_push(&mut batch, poll.clone());
                }
                assert_eq!(batch.len(), if exhausted { 2 } else { 1 });
                let dir = TestDir::new();
                let mut peer = dir.boot();
                for poll in batch {
                    peer.ingest_remote_envelope(&poll, 1020.);
                }
                // The delayed opening must disqualify only the exhausted variant.
                peer.ingest_remote_envelope(&codex_wire("q", 1, 1, 1000, 99, 10000, 500), 1020.);
                assert_eq!(
                    peer.pools[0].rem_pct,
                    Some(if exhausted { 4. } else { 0.00505 })
                );
            }
        }
    }

    #[test]
    fn codex_coalescing_respects_origins_deadlines_and_incarnations() {
        use crate::regression::codex_wire;
        let mut batch = Vec::new();
        for env in [
            codex_wire("p", 1, 1, 1000, 0, 10000, 500),
            codex_wire("q", 1, 1, 1010, 0, 10000, 450),
            codex_wire("p", 1, 2, 1010, 0, 9500, 450),
            codex_wire("p", 1, 3, 1010, 1, 10000, 450),
            codex_wire("p", 2, 1, 1020, 0, 10000, 400),
        ] {
            coalesce_push(&mut batch, env);
        }
        assert_eq!(batch.len(), 5);
        coalesce_push(&mut batch, codex_wire("p", 2, 2, 1010, 2, 0, 500));
        coalesce_push(&mut batch, codex_wire("p", 1, 4, 1010, 0, 9500, 400));
        assert_eq!(batch.len(), 4);
        assert_eq!(batch[1].origin_name, "q");
        assert_eq!(batch[3].incarnation, 2);
    }

    #[tokio::test]
    async fn r23_01_dominated_vote_reaches_peers_live_and_after_recovery() {
        check_losing_vote_relay(400, 3, 1, 500).await;
    }

    #[tokio::test]
    async fn r24_01_same_incarnation_loser_keeps_its_longer_route_in_both_orders() {
        check_losing_vote_relay(500, 2, 2, 490).await;
    }

    async fn check_losing_vote_relay(loser_credits: i64, inc: u32, seq: u64, winner_credits: i64) {
        use crate::regression::{check_codex_recovery, codex_wire};
        let old = codex_wire("p", 1, 1, 1000, 0, 10000, 300);
        let a = codex_wire("p", 2, 1, 1000, 99, 10000, loser_credits);
        let mut b = codex_wire("p", inc, seq, 1000, 99, 10000, winner_credits);
        b.ttl = 1;
        let short = MeshEnvelope {
            ttl: 1,
            ..a.clone()
        };
        let downstream = |frames: &[MeshEnvelope]| {
            assert_eq!(frames.len(), 1);
            let e = &frames[0];
            assert_eq!((e.incarnation, e.seq, e.ttl), (2, 1, 3));
            let dir = TestDir::new();
            let mut peer = dir.boot_as("downstream");
            assert!(peer.ingest_remote_envelope(&old, 1000.));
            assert_eq!(peer.pools[0].rem_pct, Some(0.));
            assert!(peer.ingest_remote_envelope(e, 1000.));
            let live = peer.build_live_json(1000.);
            assert_eq!(live["codex"]["rem_pct"], 99.);
            assert_eq!(live["codex"]["credits"], loser_credits as f64);
        };
        for order in [vec![&a, &b], vec![&b, &a], vec![&b, &short, &a]] {
            let mut batch = Vec::new();
            for e in &order {
                coalesce_push(&mut batch, (*e).clone());
            }
            assert_eq!(batch.len(), 2);
            let udp_dir = TestDir::new();
            let mut udp = udp_dir.boot_as("udp");
            for e in batch {
                udp.ingest_remote_envelope(&e, 1000.);
            }
            downstream(udp.outbound_queue.make_contiguous());
            let dir = TestDir::new();
            let relay = Arc::new(RwLock::new(dir.boot()));
            let (tx, mut rx) = broadcast::channel(8);
            for env in order {
                handle_inbound_envelope(&relay, &tx, "source", env, 1, 1, 1, true, 1000.).await;
                if env.incarnation == 2 && env.seq == 1 && env.ttl == 1 {
                    let s = relay.read().await;
                    assert_eq!(s.persisted_anchors[1].relay_ttl, Some(0));
                    assert!(s.reconnect_anchors(1000.).is_empty());
                    assert!(s.outbound_queue.is_empty() && rx.is_empty());
                }
            }
            let mut relay = Arc::into_inner(relay).unwrap().into_inner();
            let mut live: Vec<_> = relay.outbound_queue.drain(..).collect();
            while let Ok((_, e)) = rx.try_recv() {
                live.push(e);
            }
            downstream(&live);
            assert_eq!(relay.codec_stats.relayed_frames, 1);
            assert_eq!(relay.codec_stats.dedup_dropped, 0);
            // Force a WAL rewrite even though both Codex votes must survive.
            relay.record_local_debit(1000., PoolCode::Gemini, "test", 1000, 1., 0);
            check_codex_recovery(&dir, relay, |s| {
                let live = s.build_live_json(1000.);
                assert_eq!(live["codex"]["rem_pct"], 99.);
                assert_eq!(live["codex"]["credits"], winner_credits as f64);
                assert_eq!(s.persisted_anchors.len(), 2);
                assert!(s.persisted_anchors.iter().all(|a| !a.floor_only));
                assert_eq!(s.compacted_anchors(1_500_000.), s.persisted_anchors);
                downstream(&s.reconnect_anchors(1000.));
            })
            .await;
        }
    }

    #[tokio::test]
    async fn r24_02_established_cutoff_relays_losing_rollover_immediately_in_both_orders() {
        use crate::regression::codex_wire;
        let p = codex_wire("p", 2, 1, 900, 0, 5000, 500);
        let a = codex_wire("p", 2, 2, 1000, 99, 10000, 500);
        let mut b = codex_wire("q", 1, 1, 1000, 99, 10000, 500);
        b.ttl = 1;
        for order in [[&p, &a, &b], [&p, &b, &a]] {
            let dir = TestDir::new();
            let peer_dir = TestDir::new();
            let relay = Arc::new(RwLock::new(dir.boot_as("relay")));
            let mut peer = peer_dir.boot_as("downstream");
            let (tx, mut rx) = broadcast::channel(8);
            for env in order {
                handle_inbound_envelope(&relay, &tx, "source", env, 1, 1, 1, true, 1000.).await;
                if env.origin_name == "p" {
                    let (src, frame) = rx.try_recv().unwrap();
                    assert_eq!(src, "source");
                    assert_eq!(
                        (
                            frame.origin_name.as_str(),
                            frame.incarnation,
                            frame.seq,
                            frame.ttl
                        ),
                        ("p", 2, env.seq, 3)
                    );
                    assert!(peer.ingest_remote_envelope(&frame, 1000.));
                    assert_eq!(
                        peer.pools[0].rem_pct,
                        Some(if env.seq == 1 { 0. } else { 99. })
                    );
                }
                assert!(rx.is_empty() && relay.read().await.outbound_queue.is_empty());
            }
            handle_inbound_envelope(&relay, &tx, "source", &a, 1, 1, 1, true, 1000.).await;
            let relay = relay.read().await;
            assert!(rx.is_empty() && relay.outbound_queue.is_empty());
            assert_eq!(relay.pools[0].last_anchor_origin, "q");
            assert_eq!(relay.persisted_anchors.len(), 3);
            assert_eq!(relay.codec_stats.relayed_frames, 2);
            assert_eq!(relay.codec_stats.dedup_dropped, 1);
            assert_eq!(peer.build_live_json(1000.)["codex"]["rem_pct"], 99.);
        }
    }

    #[tokio::test]
    async fn r18_03_stronger_routes_reach_the_third_node_once_in_either_order() {
        for order in [[2, 4], [4, 2]] {
            let (da, db, dc) = (TestDir::new(), TestDir::new(), TestDir::new());
            let a = Arc::new(RwLock::new(da.boot_as("a")));
            let b = Arc::new(RwLock::new(db.boot_as("b")));
            let mut c = dc.boot_as("c");
            let (tx, mut rx) = broadcast::channel(8);
            let mut deliveries = 0;
            for ttl in order {
                let mut frames = vec![envelope(1, anchor(PoolCode::Codex)), envelope(2, debit())];
                for env in &mut frames {
                    env.ttl = ttl;
                }
                for relay in [&a, &b] {
                    for env in &frames {
                        handle_inbound_envelope(relay, &tx, "source", env, 1, 1, 1, true, 1020.)
                            .await;
                    }
                    frames.clear();
                    while let Ok((_, env)) = rx.try_recv() {
                        frames.push(env);
                    }
                    frames.extend(relay.write().await.outbound_queue.drain(..));
                }
                for env in frames {
                    assert_eq!(env.ttl, 2);
                    assert!(c.ingest_remote_envelope(&env, 1020.));
                    deliveries += 1;
                }
            }
            assert_eq!(deliveries, 2);
            for node in [&*a.read().await, &*b.read().await, &c] {
                assert_eq!(node.persisted_anchors.len(), 1);
                assert_eq!(node.debits.len(), 1);
            }
            // R19-05: the first relay forwards both upgrades and drops
            // both weaker duplicates in the reverse order.
            let stats = &a.read().await.codec_stats;
            let expected = if order == [2, 4] { (4, 0) } else { (2, 2) };
            assert_eq!((stats.relayed_frames, stats.dedup_dropped), expected);
        }
    }

    #[test]
    fn r18_03_coalescing_keeps_the_highest_anchor_ttl() {
        for pool in [PoolCode::Codex, PoolCode::Gemini, PoolCode::Claude] {
            let mut batch = Vec::new();
            for ttl in [1, 3, 1] {
                let mut env = envelope(1, anchor(pool));
                env.ttl = ttl;
                coalesce_push(&mut batch, env);
            }
            assert_eq!(batch.len(), 1);
            assert_eq!(batch[0].ttl, 3);
        }
    }

    #[tokio::test]
    async fn r9_03_losing_cutoff_reaches_peer_before_relay_sees_the_withdrawn_vote() {
        use crate::regression::codex_wire;
        let relay_dir = TestDir::new();
        let downstream_dir = TestDir::new();
        let relay = Arc::new(RwLock::new(relay_dir.boot_as("relay")));
        let mut downstream = downstream_dir.boot_as("downstream");
        let (tx, mut rx) = broadcast::channel(8);
        let old = codex_wire("p", 1, 1, 1010, 0, 10000, 450);
        let winner = codex_wire("q", 1, 1, 1000, 99, 10000, 500);
        let cutoff = codex_wire("p", 2, 1, 1000, 100, 10000, 500);
        assert!(downstream.ingest_remote_envelope(&old, 1020.));
        for source in [&winner, &cutoff, &old, &cutoff] {
            handle_inbound_envelope(&relay, &tx, "source", source, 1, 1, 1, true, 1020.).await;
        }
        for source in [&winner, &cutoff, &old] {
            let (_, forwarded) = rx.try_recv().unwrap();
            assert_eq!(forwarded.origin_name, source.origin_name);
            assert_eq!(forwarded.incarnation, source.incarnation);
            assert_eq!(forwarded.ttl, source.ttl - 1);
            downstream.ingest_remote_envelope(&forwarded, 1020.);
        }
        assert!(rx.try_recv().is_err());
        for s in [&*relay.read().await, &downstream] {
            let live = &s.build_live_json(1020.)["codex"];
            assert_eq!(live["rem_pct"], 99.);
            assert_eq!(live["credits"], 500.);
        }
    }

    #[tokio::test]
    async fn r9_03_earlier_losing_cutoff_relays_once_and_respects_hop_policy() {
        use crate::regression::codex_wire;
        for (enabled, ttl, expected) in [(true, 2, Some(1)), (false, 4, None), (true, 1, None)] {
            let dir = TestDir::new();
            let mut node = dir.boot();
            node.config.links.push(LinkConfig {
                id: "source".into(),
                relay_forward: enabled,
                ..Default::default()
            });
            for t in [990, 1000] {
                assert!(node.ingest_remote_envelope(
                    &codex_wire("q", 1, t as u64, t, 99, 10000, 500),
                    1020.
                ));
            }
            assert!(
                !node.ingest_remote_envelope(&codex_wire("p", 2, 2, 1000, 100, 10000, 500), 1020.)
            );
            let relay = Arc::new(RwLock::new(node));
            let (tx, mut rx) = broadcast::channel(8);
            // Each distinct losing vote can reach a different set of peers.
            for (inc, seq) in [(2, 1), (2, 3), (1, 4)] {
                let mut env = codex_wire("p", inc, seq, 990, 100, 10000, 500);
                env.ttl = ttl;
                handle_inbound_envelope(&relay, &tx, "source", &env, 1, 1, 1, true, 1020.).await;
                assert_eq!(
                    rx.try_recv().ok().map(|(_, e)| (e.seq, e.ttl)),
                    expected.map(|ttl| (seq, ttl))
                );
            }
            assert!(rx.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn losing_incarnation_vote_retracts_later_poll_downstream() {
        use crate::regression::codex_wire;
        let relay_dir = TestDir::new();
        let downstream_dir = TestDir::new();
        let relay = Arc::new(RwLock::new(relay_dir.boot_as("relay")));
        let mut downstream = downstream_dir.boot_as("downstream");
        let (tx, mut rx) = broadcast::channel(8);
        for source in [
            codex_wire("q", 1, 1, 1000, 99, 10000, 500),
            codex_wire("p", 1, 1, 1010, 0, 10000, 450),
            codex_wire("p", 2, 1, 1000, 100, 10000, 500),
        ] {
            handle_inbound_envelope(&relay, &tx, "source", &source, 1, 1, 1, true, 1020.).await;
            let (_, forwarded) = rx.try_recv().unwrap();
            assert_eq!(forwarded.ttl, source.ttl - 1);
            assert_eq!(forwarded.incarnation, source.incarnation);
            assert!(downstream.ingest_remote_envelope(&forwarded, 1020.));
            let relay = relay.read().await;
            for s in [&*relay, &downstream] {
                let live = &s.build_live_json(1020.)["codex"];
                let low = source.ts_ds == 10100;
                assert_eq!(live["credits"], if low { 450. } else { 500. });
                assert_eq!(live["rem_pct"], if low { 0. } else { 99. });
            }
        }
    }

    #[tokio::test]
    async fn r15_04_non_forwarding_trigger_preserves_original_vote_hop_budgets() {
        use crate::regression::{codex_wire, reading};
        for (origin, ttl, expected) in [("local", 0, Some(4)), ("r", 3, Some(2)), ("r", 1, None)] {
            let p_dir = TestDir::new();
            let q_dir = TestDir::new();
            let mut p = p_dir.boot();
            let mut q = q_dir.boot_as("q");
            p.config.links.push(LinkConfig {
                id: "source".into(),
                relay_forward: false,
                ..Default::default()
            });
            for (t, rem) in [(1000., 99.), (1100., 4.)] {
                let mut poll = reading(PoolCode::Codex, t, rem);
                poll.origin_node = "q".into();
                poll.credits = Some(500.);
                poll.reset_ts_sec = 10000;
                assert!(q.record_anchor(poll, true, true));
            }
            let a = q.outbound_queue.pop_front().unwrap();
            let b = q.outbound_queue.pop_front().unwrap();
            assert!(p.ingest_remote_envelope(&a, 1200.));
            assert_eq!(p.outbound_queue.pop_front().unwrap().seq, a.seq);
            if origin == "local" {
                let mut c = reading(PoolCode::Codex, 1200., 0.);
                c.credits = Some(450.);
                assert!(!p.record_anchor(c, true, true));
            } else {
                let mut c = codex_wire(origin, 1, 1, 1200, 0, 0, 450);
                c.ttl = ttl;
                assert!(!p.ingest_remote_envelope(&c, 1200.));
            }
            // Local and remote votes travel on admission. Promotion must
            // neither repeat the vote nor change its original hop budget.
            let immediate = p.outbound_queue.pop_front();
            assert_eq!(immediate.as_ref().map(|e| e.ttl), expected);
            assert!(p.outbound_queue.is_empty());
            let state = Arc::new(RwLock::new(p));
            let (tx, mut rx) = broadcast::channel(8);
            handle_inbound_envelope(&state, &tx, "source", &b, 1, 1, 1, true, 1200.).await;
            assert!(rx.try_recv().is_err());
            let p = state.read().await;
            assert!(p.outbound_queue.is_empty());
            if let Some(c) = immediate {
                assert_eq!((c.origin_name.as_str(), c.ts_ds), (origin, 12000));
                assert!(q.ingest_remote_envelope(&c, 1200.));
                for s in [&*p, &q] {
                    assert_eq!(s.pools[0].rem_pct, Some(0.));
                    assert_eq!(s.build_live_json(1200.)["codex"]["credits"], 450.);
                }
            }
        }
    }

    #[tokio::test]
    async fn dormant_relay_recovers_versions_after_restart_or_cache_eviction() {
        use crate::regression::codex_wire;
        for restart in [true, false] {
            let relay_dir = TestDir::new();
            let downstream_dir = TestDir::new();
            let relay = Arc::new(RwLock::new(relay_dir.boot_as("relay")));
            let mut downstream = downstream_dir.boot_as("downstream");
            let (tx, mut rx) = broadcast::channel(8);
            let b = codex_wire("p", 1, 2, 1010, 0, 10200, 500);
            let mut c = codex_wire("p", 1, 3, 1020, 0, 9800, 450);
            c.ttl = 2;
            for env in [&b, &c] {
                handle_inbound_envelope(&relay, &tx, "source", env, 1, 1, 1, true, 1020.).await;
                let (_, forwarded) = rx.try_recv().unwrap();
                assert_eq!((forwarded.seq, forwarded.ttl), (env.seq, env.ttl - 1));
                downstream.ingest_remote_envelope(&forwarded, 1020.);
            }
            assert!(rx.try_recv().is_err());
            let relay = if restart {
                relay.write().await.store.flush_wal().unwrap();
                drop(relay);
                Arc::new(RwLock::new(relay_dir.boot_as("relay")))
            } else {
                for i in 1..=256 {
                    let stale = codex_wire("q", 1, i, 1020 + i as i64, 0, 1000, 0);
                    let mut s = relay.write().await;
                    assert!(!s.ingest_remote_envelope(&stale, 1300.));
                    assert_eq!(s.outbound_queue.pop_front().unwrap().seq, i);
                }
                relay
            };
            let a = codex_wire("p", 1, 1, 1000, 0, 10000, 500);
            handle_inbound_envelope(&relay, &tx, "source", &a, 1, 1, 1, true, 1020.).await;
            downstream.ingest_remote_envelope(&rx.try_recv().unwrap().1, 1020.);
            let relay = relay.read().await;
            let promoted = relay
                .reconnect_anchors(1020.)
                .into_iter()
                .find(|e| e.origin_name == "p" && e.seq == 3)
                .unwrap();
            assert_eq!(
                (
                    promoted.ts_ds,
                    promoted.incarnation,
                    promoted.seq,
                    promoted.ttl
                ),
                (10200, 1, 3, 1)
            );
            assert_eq!(promoted.origin_name, "p");
            assert!(relay.outbound_queue.is_empty());
            assert!(!downstream.ingest_remote_envelope(&promoted, 1020.));
            for s in [&*relay, &downstream] {
                assert_eq!(s.build_live_json(1020.)["codex"]["credits"], 450.);
            }
        }
    }

    #[tokio::test]
    async fn dormant_codex_poll_reaches_downstream_once_before_promotion() {
        use crate::regression::codex_wire;
        for (events, rem, credits) in [
            (
                [
                    codex_wire("p", 1, 2, 1010, 0, 10200, 500),
                    codex_wire("p", 1, 3, 1020, 0, 9800, 450),
                    codex_wire("p", 1, 1, 1000, 0, 10000, 500),
                ],
                0.,
                450.,
            ),
            (
                [
                    codex_wire("p", 1, 1, 1000, 0, 10000, 0),
                    codex_wire("q", 1, 1, 1000, 1, 10000, 50),
                    codex_wire("p", 2, 1, 1000, 2, 10000, 100),
                ],
                1.,
                50.,
            ),
        ] {
            let relay_dir = TestDir::new();
            let downstream_dir = TestDir::new();
            let relay = Arc::new(RwLock::new(relay_dir.boot_as("relay")));
            let mut downstream = downstream_dir.boot_as("downstream");
            let (tx, mut rx) = broadcast::channel(8);
            for source in &events {
                handle_inbound_envelope(&relay, &tx, "source", source, 1, 1, 1, true, 1020.).await;
                let (_, forwarded) = rx.try_recv().unwrap();
                assert_eq!(forwarded.origin_name, source.origin_name);
                assert_eq!(
                    (forwarded.incarnation, forwarded.seq, forwarded.ttl),
                    (source.incarnation, source.seq, source.ttl - 1)
                );
                downstream.ingest_remote_envelope(&forwarded, 1020.);
            }
            let relay = relay.read().await;
            assert_eq!(relay.codec_stats.relayed_frames, 3);
            assert!(rx.is_empty());
            assert!(relay.outbound_queue.is_empty());
            for node in [&*relay, &downstream] {
                let live = &node.build_live_json(1020.)["codex"];
                assert_eq!(live["rem_pct"], rem);
                assert_eq!(live["credits"], credits);
            }
        }
    }

    #[test]
    fn coalescing_keeps_the_current_codex_poll_alongside_a_late_correction() {
        let dir = crate::regression::TestDir::new();
        let mut peer = dir.boot();
        let mut batch = Vec::new();
        for (seq, tick, credits) in [(2, 11000, 450), (3, 10500, 500)] {
            let mut env = envelope(
                seq,
                WirePayload::AnchorResidual {
                    pool: PoolCode::Codex,
                    server_rem_ubp: 0,
                    window_5h_ubp: -1,
                    reset_ts_sec: 10_000,
                    credits_x100: credits * 100,
                },
            );
            env.ts_ds = tick;
            coalesce_push(&mut batch, env);
        }
        assert_eq!(
            batch.iter().map(|e| e.ts_ds).collect::<Vec<_>>(),
            [11000, 10500]
        );
        for env in &batch {
            assert!(peer.ingest_remote_envelope(env, 1100.));
        }
        assert_eq!(peer.build_live_json(1100.)["codex"]["credits"], 450.);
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
        out.filter(BudgetTier::HardCap, true);
        assert_eq!(out.batch.len(), 8);
        assert!(out.batch.iter().all(|e| durable(&e.payload)));
        out.filter(BudgetTier::HardCap, false);
        assert_eq!(out.batch.len(), 4);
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
            out.filter(BudgetTier::Throttled, true);
            assert_eq!(out.batch.len(), count);
        }
        let steady = out.batch[0].clone();
        out.filter(BudgetTier::Throttled, true);
        assert!(out.batch.is_empty());
        out.digests.get_mut(&steady.origin_name).unwrap().1 -= Duration::from_secs(120);
        out.batch.push(steady);
        out.filter(BudgetTier::Throttled, true);
        assert_eq!(out.batch.len(), 1);
        out.filter(BudgetTier::HardCap, true);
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
        let batch = out.next(&state, &link, &mut rx, false).await;
        assert_eq!(batch.len(), 2);
        assert_eq!(batch[0].seq, 9);
        assert_eq!(batch[1].seq, 10);
        state
            .write()
            .await
            .record_traffic("test", now_unix(), false, crate::state::MB as u64, 0);
        assert!(out.next(&state, &link, &mut rx, false).await.is_empty());
        assert!(
            tokio::time::timeout(Duration::from_millis(20), outbound_handshake(&state, &link))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn r14_08_websocket_peers_drain_large_simultaneous_replays_then_live_events() {
        use crate::regression::test_api;
        const COUNT: usize = 384;
        let (left, right) = (TestDir::new(), TestDir::new());
        let now = now_unix();
        let seed = |dir: &TestDir, name: &str| {
            let mut node = dir.boot_as(name);
            // Distinct origins force an inline dictionary definition for each
            // replayed debit, without inflating either identity handshake.
            for i in 0..COUNT {
                let mut env = envelope(1, debit());
                env.origin_name = format!("{name}-{i:01024}");
                env.ts_ds = (now * 10.) as i64;
                env.ttl = 2;
                assert!(node.ingest_remote_envelope(&env, now));
            }
            assert_eq!(node.reconnect_debits(now).len(), COUNT);
            node
        };
        let client = Arc::new(RwLock::new(seed(&left, "left")));
        let mut ctx = test_api(seed(&right, "right"));
        let server = ctx.state.clone();
        server.write().await.config.cluster_psk = client.read().await.config.cluster_psk.clone();
        let (stop, shutdown) = tokio::sync::watch::channel(false);
        ctx.shutdown = shutdown;
        let server_tx = ctx.relay_tx.clone();
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.set_send_buffer_size(16 * 1024).unwrap();
        socket.set_recv_buffer_size(16 * 1024).unwrap();
        socket
            .bind((std::net::Ipv4Addr::LOCALHOST, 0).into())
            .unwrap();
        let listener = socket.listen(1).unwrap();
        let link = LinkConfig {
            id: "test".into(),
            transport: LinkTransport::Wss,
            endpoint: format!("ws://{}/mesh/ws", listener.local_addr().unwrap()),
            proxy: "direct".into(),
            ..Default::default()
        };
        let (tx, rx) = broadcast::channel(16);
        let worker = run_single_link_worker(client.clone(), link, tx.clone(), rx);
        let serve = axum::serve(listener, crate::api::build_mesh_ws_router(ctx));
        let verify = async {
            for expected in [COUNT * 2, COUNT * 2 + 1] {
                for node in [&client, &server] {
                    loop {
                        let g = node.read().await;
                        if g.uncompacted_debits.len() >= expected {
                            assert_eq!(g.uncompacted_debits.len(), expected);
                            assert!(g.codec_stats.wire_bytes_rx > 256 * 1024);
                            break;
                        }
                        drop(g);
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                }
                if expected == COUNT * 2 {
                    for (name, channel) in [("left", &tx), ("right", &server_tx)] {
                        let mut env = envelope(2, debit());
                        env.origin_name = name.into();
                        env.ttl = 1;
                        env.ts_ds = (now * 10.) as i64;
                        channel.send(("local".into(), env)).unwrap();
                    }
                }
            }
        };
        tokio::select! {
            _ = worker => panic!("WebSocket worker exited"),
            _ = serve => panic!("WebSocket server exited"),
            _ = verify => {}
            _ = tokio::time::sleep(Duration::from_secs(15)) => panic!("bidirectional replay stalled"),
        }
        stop.send_replace(true);
        tokio::time::timeout(Duration::from_secs(2), async {
            while Arc::strong_count(&server) > 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("WebSocket session did not release the store");
    }

    #[tokio::test]
    async fn r15_05_oversized_dictionary_does_not_block_ws_anchor_and_debit_replay() {
        check_oversized_ws_replay(0., BudgetTier::Normal, false).await;
        check_oversized_ws_replay(32_768., BudgetTier::HardCap, false).await;
    }

    #[tokio::test]
    async fn r16_04_positive_cap_allows_large_ws_dictionary_until_hard_cap() {
        check_oversized_ws_replay(50., BudgetTier::Normal, false).await;
        check_oversized_ws_replay(50., BudgetTier::Normal, true).await;
    }

    async fn check_oversized_ws_replay(cap: f64, initial: BudgetTier, transition: bool) {
        use crate::regression::reading;
        use tokio_tungstenite::{tungstenite::protocol::Role, WebSocketStream};

        let dir = TestDir::new();
        let mut node = dir.boot();
        let now = now_unix();
        budget_link(&mut node, cap);
        let initially_hard = initial == BudgetTier::HardCap;
        if initially_hard {
            node.record_traffic(
                "test",
                now,
                false,
                ((cap - 1.) * crate::state::MB) as u64,
                0,
            );
        }
        assert_eq!(node.link_stats["test"].budget_tier, initial);
        let link = LinkConfig {
            id: "test".into(),
            transport: LinkTransport::Wss,
            monthly_cap_mb: cap,
            ..Default::default()
        };
        // HardCap omits eager definitions. Force an implicit one before
        // the anchor, then use the same name again during debit replay.
        let big = "m".repeat(8192);
        let mut snapshot = envelope(node.next_seq(), curve(&big));
        snapshot.origin_name = node.config.node_id.clone();
        snapshot.incarnation = node.incarnation;
        node.push_outbound(snapshot);
        assert!(node.record_anchor(reading(PoolCode::Codex, now - 5., 80.), true, true));
        node.record_local_debit(now - 2., PoolCode::Codex, &big, 1000, 1., 500);
        node.record_local_debit(now, PoolCode::Codex, "small", 1000, 1., 500);
        let cipher = E2eeCipher::from_psk(&node.config.cluster_psk);
        let state = Arc::new(RwLock::new(node));
        let (mut tx, hello) = outbound_handshake(&state, &link).await.unwrap();
        let (mut packets, _) =
            replay_packets(&state, &link, &mut tx, &cipher, &mut Vec::new()).await;
        packets.push_front(hello);
        let (writer, reader) = tokio::io::duplex(32_768);
        let mut sink = WebSocketStream::from_raw_socket(writer, Role::Client, None).await;
        let mut source = WebSocketStream::from_raw_socket(reader, Role::Server, None).await;
        let mut rx = WireDeltaState::default();
        let mut received = Vec::new();
        let mut transitioned = false;
        while !packets.is_empty() {
            if transition && packets[0].bytes.len() > 8192 {
                assert!(!transitioned);
                transitioned = true;
                state
                    .write()
                    .await
                    .link_stats
                    .get_mut("test")
                    .unwrap()
                    .budget_tier = BudgetTier::HardCap;
            }
            assert!(tokio::time::timeout(
                Duration::from_secs(1),
                reserve_front(&mut packets, &state, "test", &mut tx, &cipher, false)
            )
            .await
            .unwrap()
            .unwrap());
            let mut packet = packets.pop_front().unwrap();
            packet
                .send(&state, "test", StreamSink::Ws(&mut sink))
                .await
                .unwrap();
            let bytes = source.next().await.unwrap().unwrap().into_data();
            for (env, _) in stream_frames(&cipher, &mut rx, &bytes).unwrap() {
                match env.payload {
                    WirePayload::AnchorResidual {
                        pool: PoolCode::Codex,
                        ..
                    } => received.push("anchor".to_owned()),
                    WirePayload::DebitResidual { model_name, .. } => received.push(model_name),
                    _ => {}
                }
            }
        }
        assert_eq!(transitioned, transition);
        assert_eq!(
            rx.peer_models.values().any(|name| name == &big),
            !initially_hard && !transition
        );
        if !initially_hard && !transition {
            assert_eq!(received, ["anchor", &big, "small"]);
        } else {
            assert_eq!(received, ["anchor", "small"]);
        }
    }

    #[tokio::test]
    async fn r16_04_live_queue_preserves_sent_origin_when_skipping_implicit_model() {
        for tier in [
            BudgetTier::Normal,
            BudgetTier::Coalesce,
            BudgetTier::Throttled,
        ] {
            let dir = TestDir::new();
            let mut node = dir.boot();
            budget_link(&mut node, 50.);
            node.link_stats.get_mut("test").unwrap().budget_tier = tier;
            let cipher = E2eeCipher::from_psk(&node.config.cluster_psk);
            let state = RwLock::new(node);
            let mut tx = WireDeltaState::default();
            let mut rx = WireDeltaState::default();
            let mut queue = VecDeque::new();
            let mut wire = Vec::new();
            let mut next = envelope(2, debit());
            next.ts_ds += 123;
            write_stream_batch(
                &state,
                "test",
                &mut tx,
                &[envelope(1, curve(&"m".repeat(8192))), next.clone()],
                StreamSink::Ssh(&mut wire),
                Some(&mut queue),
            )
            .await
            .unwrap();
            assert!(queue.iter().any(|p| p.bytes.len() > 8192));
            let mut received = Vec::new();
            while !queue.is_empty() {
                if queue[0].bytes.len() > 8192 {
                    assert_eq!(rx.peer_nodes[&1], "remote");
                    state
                        .write()
                        .await
                        .link_stats
                        .get_mut("test")
                        .unwrap()
                        .budget_tier = BudgetTier::HardCap;
                }
                assert!(
                    reserve_front(&mut queue, &state, "test", &mut tx, &cipher, true)
                        .await
                        .unwrap()
                );
                let packet = queue.pop_front().unwrap();
                for frame in packet.frames {
                    let env = rx.decode_envelope(&frame).unwrap();
                    if !matches!(env.payload, WirePayload::DictDefine { .. }) {
                        received.push((env.origin_name, env.seq, env.ts_ds));
                    }
                }
            }
            assert_eq!(received, [(next.origin_name, next.seq, next.ts_ds)]);
            assert_eq!(rx.peer_models[&9], "model");
        }
    }

    #[tokio::test]
    async fn r9_05_hard_cap_ws_identifies_then_streams_512_changing_credit_polls() {
        check_hard_cap_ws_replay(false).await;
    }

    #[tokio::test]
    async fn r11_02_hard_cap_ws_drains_live_rollover_and_320_broadcasts_during_retry() {
        check_hard_cap_ws_replay(true).await;
    }

    async fn check_hard_cap_ws_replay(broadcast_during_retry: bool) {
        use crate::regression::codex_wire;
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let dir = TestDir::new();
        let mut node = dir.boot();
        // Project above the cap with enough actual allowance left and a
        // fast refill, without changing the production 8192-byte burst.
        let cap = 32_768.;
        budget_link(&mut node, cap);
        node.record_traffic(
            "test",
            now_unix(),
            false,
            ((cap - 1.) * crate::state::MB) as u64,
            0,
        );
        assert_eq!(node.link_stats["test"].budget_tier, BudgetTier::HardCap);
        let link = LinkConfig {
            id: "test".into(),
            transport: LinkTransport::Wss,
            endpoint: format!("ws://{}/mesh/ws", listener.local_addr().unwrap()),
            monthly_cap_mb: cap,
            ..Default::default()
        };
        let now = now_unix() as i64;
        let poll = |i: i64| codex_wire("p", 1, i as u64, now - 512 + i, 80, now + 10000, 1000 - i);
        for i in 1..=512 {
            assert!(node.ingest_remote_envelope(&poll(i), now as f64));
        }
        let cipher = E2eeCipher::from_psk(&node.config.cluster_psk);
        let state = Arc::new(RwLock::new(node));
        let (tx, rx) = broadcast::channel(256);
        let worker = tokio::spawn(run_single_link_worker(state.clone(), link, tx.clone(), rx));
        let downstream = TestDir::new();
        let mut peer = downstream.boot_as("receiver");
        let result = tokio::time::timeout(Duration::from_secs(5), async {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let mut rx = WireDeltaState::default();
            let hello = ws.next().await.unwrap().unwrap().into_data();
            assert!(hello.len() as u64 + L3_L4_OVERHEAD_TCP <= REPLAY_PACKET_BYTES);
            let frames = stream_frames(&cipher, &mut rx, &hello).unwrap();
            assert_eq!(frames.len(), 1);
            assert!(matches!(
                frames[0].0.payload,
                WirePayload::DictDefine { is_node: true, .. }
            ));
            let response = WireDeltaState::default().encode_link(&dict_handshake(&peer, false));
            if broadcast_during_retry {
                // Hold the first replay packet behind an empty token bucket.
                let mut g = state.write().await;
                assert!(g.allow_tx("test", now_unix() + 1., crate::state::BURST as u64));
            }
            ws.send(Message::Binary(cipher.seal_batch(&response).into()))
                .await
                .unwrap();
            if broadcast_during_retry {
                while !state.read().await.link_stats["test"].online {
                    tokio::task::yield_now().await;
                }
                let rollover = codex_wire("p", 1, 513, now + 1, 99, now + 605800, 488);
                assert!(state
                    .write()
                    .await
                    .ingest_remote_envelope(&rollover, now as f64));
                let mut batch = vec![rollover];
                // Exercise multiple turns of the 256-slot bus. Exactly 64
                // durable events must flush without a coalescing timeout.
                for i in 1..=320 {
                    let e = if i <= 63 {
                        envelope(i, debit())
                    } else {
                        flight("m")
                    };
                    batch.push(e);
                }
                broadcast_local_batch(&tx, batch).await;
                while !tx.is_empty() {
                    tokio::task::yield_now().await;
                }
                // The bus drained before any refill. Let the real token
                // bucket pace the remaining replay and live traffic.
                assert_eq!(state.read().await.available_tx("test", now_unix()), 0.);
            }
            let mut total = 0;
            let mut received = 0;
            while received < 512 {
                let packet = ws.next().await.unwrap().unwrap().into_data();
                let cost = packet.len() as u64 + L3_L4_OVERHEAD_TCP;
                assert!(cost <= REPLAY_PACKET_BYTES);
                total += cost;
                for (env, _) in stream_frames(&cipher, &mut rx, &packet).unwrap() {
                    if let WirePayload::AnchorResidual { credits_x100, .. } = env.payload {
                        received += 1;
                        assert_eq!(env.seq, received);
                        assert_eq!(credits_x100, (1000 - received as i64) * 100);
                        assert!(peer.ingest_remote_envelope(&env, now as f64));
                    }
                }
            }
            assert!(total > 8192);
            assert_eq!(peer.build_live_json(now as f64)["codex"]["credits"], 488.);
            if broadcast_during_retry {
                let mut debits = 0;
                while debits < 63 {
                    let packet = ws.next().await.unwrap().unwrap().into_data();
                    for (env, _) in stream_frames(&cipher, &mut rx, &packet).unwrap() {
                        match env.payload {
                            WirePayload::AnchorResidual { .. } => {
                                assert_eq!(env.seq, 513);
                                assert!(peer.ingest_remote_envelope(&env, now as f64 + 1.));
                            }
                            WirePayload::DebitResidual { .. } => debits += 1,
                            _ => {}
                        }
                    }
                }
                assert_eq!(peer.pools[0].rem_pct, Some(99.));
            }
            let g = state.read().await;
            assert!(g.link_stats["test"].online);
            assert_eq!(g.link_stats["test"].budget_tier, BudgetTier::HardCap);
        })
        .await;
        worker.abort();
        let _ = worker.await;
        result.expect("HardCap handshake or incremental replay stalled");
    }

    #[tokio::test]
    async fn r12_04_lag_recovers_waiting_and_evicted_debits_on_both_streams() {
        use crate::regression::{compact, reading};
        use tokio_tungstenite::{tungstenite::protocol::Role, WebSocketStream};
        for transport in [LinkTransport::Wss, LinkTransport::SshStdio] {
            let dir = TestDir::new();
            let mut node = dir.boot();
            budget_link(&mut node, 10.);
            let link = LinkConfig {
                id: "test".into(),
                transport,
                monthly_cap_mb: 10.,
                ..Default::default()
            };
            let ssh = link.transport == LinkTransport::SshStdio;
            let now = now_unix();
            let mut poll = reading(PoolCode::Codex, now - 10., 0.5);
            poll.credits = Some(500.);
            assert!(node.record_anchor(poll, true, true));
            let opening = node.outbound_queue.pop_front().unwrap();
            node.record_local_debit(now, PoolCode::Codex, "gpt-5", 526_316, 10., 720);
            let debit = node.outbound_queue.pop_front().unwrap();
            let version = (debit.incarnation, debit.seq);
            assert_eq!(node.uncompacted_debits[0].source_version, Some(version));
            assert_eq!(node.uncompacted_debits[0].actual_ubp, 50_000);
            assert_eq!(node.pools[0].rem_pct, Some(0.));
            assert_eq!(node.build_live_json(now)["codex"]["credits_mode"], true);
            node.link_stats.get_mut("test").unwrap().budget_tier = BudgetTier::HardCap;
            assert!(node.allow_tx("test", now, crate::state::BURST as u64));
            let cipher = E2eeCipher::from_psk(&node.config.cluster_psk);
            let state = RwLock::new(node);
            for waiting in [true, false] {
                let downstream = TestDir::new();
                let mut peer = downstream.boot_as("receiver");
                assert!(peer.ingest_remote_envelope(&opening, now));
                assert_eq!(peer.pools[0].rem_pct, Some(0.5));
                if !waiting {
                    // A later snapshot can already have moved the shared
                    // 128-sequence window past the evicted debit.
                    let mut later = flight("m");
                    later.origin_name = debit.origin_name.clone();
                    later.incarnation = debit.incarnation;
                    later.seq = debit.seq + 256;
                    assert!(peer.ingest_remote_envelope(&later, now));
                }
                let (tx, mut rx) = broadcast::channel(2);
                let mut out = Outbox::default();
                let mut queue = VecDeque::new();
                if waiting {
                    queue = stream_packets(
                        &cipher,
                        &mut WireDeltaState::default(),
                        std::slice::from_ref(&debit),
                        ssh,
                        true,
                        64,
                    );
                    assert!(tokio::time::timeout(
                        Duration::from_millis(10),
                        queue[0].reserve(&state, "test")
                    )
                    .await
                    .is_err());
                    // Also keep an uncached relay still in the unencoded outbox.
                    out.batch.push(envelope(4, curve("relay-model")));
                } else {
                    tx.send(("__local__".into(), debit.clone())).unwrap();
                }
                for _ in 0..4 {
                    tx.send(("other".into(), flight("m"))).unwrap();
                }
                assert!(out.next(&state, &link, &mut rx, true).await.is_empty());
                let mut carry = carry_unsent(queue, out, &link);
                assert_eq!(carry.len(), if waiting { 2 } else { 0 });
                let mut delta = WireDeltaState::default();
                let (replay, _) =
                    replay_packets(&state, &link, &mut delta, &cipher, &mut carry).await;
                assert!(carry.is_empty());
                let mut decoder = WireDeltaState::default();
                let mut received = 0;
                let mut relayed = false;
                // Advance the bucket to fund the reconnect, then exercise the
                // real reservation and stream writers with a fresh codec.
                let (writer, reader) = tokio::io::duplex(16384);
                let mut sink = WebSocketStream::from_raw_socket(writer, Role::Client, None).await;
                let mut source = WebSocketStream::from_raw_socket(reader, Role::Server, None).await;
                {
                    let mut g = state.write().await;
                    g.link_stats.get_mut("test").unwrap().budget_tier = BudgetTier::HardCap;
                    assert!(g.allow_tx("test", now + 600., 0));
                }
                for mut packet in replay {
                    tokio::time::timeout(Duration::from_secs(1), packet.reserve(&state, "test"))
                        .await
                        .unwrap()
                        .unwrap();
                    let bytes = if ssh {
                        let mut wire = Vec::new();
                        packet
                            .send(&state, "test", StreamSink::Ssh(&mut wire))
                            .await
                            .unwrap();
                        line_packet(std::str::from_utf8(&wire).unwrap()).unwrap()
                    } else {
                        packet
                            .send(&state, "test", StreamSink::Ws(&mut sink))
                            .await
                            .unwrap();
                        source.next().await.unwrap().unwrap().into_data().to_vec()
                    };
                    for (env, _) in stream_frames(&cipher, &mut decoder, &bytes).unwrap() {
                        if matches!(env.payload, WirePayload::DebitResidual { .. }) {
                            assert_eq!((env.incarnation, env.seq), version);
                            received += 1;
                        }
                        relayed |= matches!(env.payload, WirePayload::CurveCrdt { .. });
                        peer.ingest_remote_envelope(&env, now);
                    }
                }
                assert_eq!(received, 1);
                assert_eq!(relayed, waiting);
                assert!(!peer.ingest_remote_envelope(&debit, now));
                assert_eq!(peer.uncompacted_debits.len(), 1);
                let live = &peer.build_live_json(now)["codex"];
                assert_eq!(live["rem_pct"], 0.);
                assert_eq!(live["credits_mode"], true);
                compact(peer).await;
                let mut cold = downstream.boot_as("receiver");
                assert!(!cold.ingest_remote_envelope(&debit, now));
                assert_eq!(cold.pools[0].rem_pct, Some(0.));
            }
            let mut node = state.into_inner();
            node.store.flush_wal().unwrap();
            drop(node);
            let node = dir.boot();
            assert_eq!(node.uncompacted_debits[0].source_version, Some(version));
            compact(node).await;
            let archived = dir.boot().reconnect_debits(now);
            assert_eq!(archived.len(), 1);
            assert_eq!((archived[0].incarnation, archived[0].seq), version);
        }
    }

    #[tokio::test]
    async fn r11_02_lagged_streams_close_and_replay_the_evicted_rollover() {
        let dir = TestDir::new();
        let mut node = dir.boot();
        let rollover = crate::regression::codex_wire("p", 1, 2, 1000, 99, 10000, 500);
        assert!(node.ingest_remote_envelope(&rollover, 1000.));
        let state = RwLock::new(node);
        for transport in [LinkTransport::Wss, LinkTransport::SshStdio] {
            let link = LinkConfig {
                transport,
                ..Default::default()
            };
            let (tx, mut rx) = broadcast::channel(256);
            tx.send(("other".into(), rollover.clone())).unwrap();
            for _ in 0..320 {
                tx.send(("other".into(), flight("m"))).unwrap();
            }
            let mut out = Outbox::default();
            let batch = tokio::time::timeout(
                Duration::from_secs(1),
                out.next(&state, &link, &mut rx, true),
            )
            .await
            .unwrap();
            assert!(batch.is_empty());
            let replay = outbound_replay(&*state.read().await, &link, now_unix());
            let downstream = TestDir::new();
            let mut peer = downstream.boot_as("receiver");
            for env in replay {
                peer.ingest_remote_envelope(&env, 1000.);
            }
            assert_eq!(peer.pools[0].rem_pct, Some(99.));
        }
    }

    #[tokio::test]
    async fn r10_03_hard_cap_ws_retries_live_rollover_after_replay_drains_bucket() {
        use crate::regression::codex_wire;
        use tokio_tungstenite::{tungstenite::protocol::Role, WebSocketStream};

        let dir = TestDir::new();
        let mut node = dir.boot();
        budget_link(&mut node, 10.);
        let link = LinkConfig {
            id: "test".into(),
            transport: LinkTransport::Wss,
            monthly_cap_mb: 10.,
            ..Default::default()
        };
        let now = now_unix();
        let t = now as i64;
        node.record_traffic("test", now, false, 9 * crate::state::MB as u64, 0);
        for i in 1..=192 {
            let poll = codex_wire("p", 1, i as u64, t - 193 + i, 0, t + 1000, 500 - i);
            assert!(node.ingest_remote_envelope(&poll, now));
        }
        let cipher = E2eeCipher::from_psk(&node.config.cluster_psk);
        let state = RwLock::new(node);
        let (writer, reader) = tokio::io::duplex(16384);
        let mut sink = WebSocketStream::from_raw_socket(writer, Role::Client, None).await;
        let mut source = WebSocketStream::from_raw_socket(reader, Role::Server, None).await;
        let mut tx = WireDeltaState::default();
        let mut rx = WireDeltaState::default();
        let (mut queue, _) = replay_packets(&state, &link, &mut tx, &cipher, &mut Vec::new()).await;
        let cost: u64 = queue
            .iter()
            .map(|p| p.bytes.len() as u64 + L3_L4_OVERHEAD_TCP)
            .sum();
        assert!((1..=8192).contains(&cost));
        // Leave exactly enough of the initial burst for reconnect replay.
        let hard = |g: &mut NodeState| {
            g.link_stats.get_mut("test").unwrap().budget_tier = BudgetTier::HardCap;
        };
        {
            let mut g = state.write().await;
            hard(&mut g);
            assert!(g.allow_tx("test", now, 8192 - cost));
        }
        let downstream = TestDir::new();
        let mut peer = downstream.boot_as("receiver");
        while let Some(mut packet) = queue.pop_front() {
            hard(&mut *state.write().await);
            packet.reserve(&state, "test").await.unwrap();
            packet
                .send(&state, "test", StreamSink::Ws(&mut sink))
                .await
                .unwrap();
            let data = source.next().await.unwrap().unwrap().into_data();
            for (env, _) in stream_frames(&cipher, &mut rx, &data).unwrap() {
                peer.ingest_remote_envelope(&env, now);
            }
        }
        assert_eq!(peer.pools[0].rem_pct, Some(0.));
        let rollover = codex_wire("p", 1, 193, t, 99, t + 605800, 308);
        {
            let mut g = state.write().await;
            hard(&mut g);
            assert!(g.ingest_remote_envelope(&rollover, now));
            // Advance the ledger by the ten-second coalescing window.
            assert!(g.allow_tx("test", now + 10., 0));
            assert!(g.available_tx("test", now + 10.) < L3_L4_OVERHEAD_TCP as f64);
        }
        write_stream_batch(
            &state,
            "test",
            &mut tx,
            &[flight("m"), rollover],
            StreamSink::Ws(&mut sink),
            Some(&mut queue),
        )
        .await
        .unwrap();
        assert_eq!(queue.len(), 1);
        // Servicing an inbound read cancels the wait, never the queued packet.
        assert!(
            tokio::time::timeout(Duration::from_millis(20), queue[0].reserve(&state, "test"))
                .await
                .is_err()
        );
        assert!(state.write().await.allow_tx("test", now + 60., 0));
        let mut packet = queue.pop_front().unwrap();
        tokio::time::timeout(Duration::from_secs(1), packet.reserve(&state, "test"))
            .await
            .unwrap()
            .unwrap();
        packet
            .send(&state, "test", StreamSink::Ws(&mut sink))
            .await
            .unwrap();
        let data = source.next().await.unwrap().unwrap().into_data();
        let frames = stream_frames(&cipher, &mut rx, &data).unwrap();
        assert_eq!(frames.len(), 1);
        assert!(peer.ingest_remote_envelope(&frames[0].0, now));
        assert_eq!(peer.pools[0].rem_pct, Some(99.));
    }

    #[tokio::test]
    async fn r9_05_replay_sizes_implicit_dictionaries_and_filters_cached_snapshots() {
        let dir = TestDir::new();
        let mut node = dir.boot();
        budget_link(&mut node, 1.);
        node.link_stats.get_mut("test").unwrap().budget_tier = BudgetTier::HardCap;
        let model = "m".repeat(2200);
        for mut env in [
            envelope(1, curve(&model)),
            envelope(2, curve(&model)),
            envelope(3, curve(&"n".repeat(2200))),
            flight(&"f".repeat(4200)),
        ] {
            env.origin_name = node.config.node_id.clone();
            node.push_outbound(env);
        }
        node.outbound_queue.clear();
        let cipher = E2eeCipher::from_psk(&node.config.cluster_psk);
        let state = Arc::new(RwLock::new(node));
        for transport in [LinkTransport::Wss, LinkTransport::SshStdio] {
            let mut link = LinkConfig {
                id: "test".into(),
                transport,
                ..Default::default()
            };
            let (mut delta, _) = outbound_handshake(&state, &link).await.unwrap();
            let (packets, _) =
                replay_packets(&state, &link, &mut delta, &cipher, &mut Vec::new()).await;
            let mut large = 0;
            for packet in packets {
                let cost = packet.bytes.len() as u64 + L3_L4_OVERHEAD_TCP;
                assert!(cost < 8192);
                if cost > REPLAY_PACKET_BYTES {
                    assert_eq!(packet.frames.len(), 1);
                    large += 1;
                }
            }
            assert_eq!(large, 1);
            let g = state.read().await;
            let versions = |link: &LinkConfig| {
                outbound_replay(&g, link, now_unix())
                    .iter()
                    .map(|env| env.seq)
                    .collect::<Vec<_>>()
            };
            assert_eq!(versions(&link), [2, 3, 8]);
            link.send_topics = vec![SyncTopic::Flights];
            assert_eq!(versions(&link), [8]);
        }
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
        // An unsendable dictionary entry is skipped without closing the stream.
        write_ssh_qwire_batch(&st, &mut wire, "test", &mut tx, &[rejected])
            .await
            .unwrap();
        assert_eq!(tx.last_seq, 0);
        assert!(wire.is_empty());
        for seq in 1..=150 {
            let env = envelope(seq, anchor(PoolCode::Codex));
            match tokio::time::timeout(
                Duration::from_millis(100),
                write_ssh_qwire_batch(&st, &mut wire, "test", &mut tx, &[env]),
            )
            .await
            {
                Ok(result) => result.unwrap(),
                Err(_) => {
                    // The first refill wait must not commit a refused delta.
                    assert_eq!(tx.last_seq, seq - 1);
                    break;
                }
            }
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
        write_stream_batch(
            &state,
            "test",
            &mut tx,
            &envs,
            StreamSink::Ws(&mut sink),
            None,
        )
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
    async fn outbound_reconnect_preserves_rebuilt_floor_and_topic_filter() {
        use crate::regression::codex_wire;
        let dir = TestDir::new();
        let mut node = dir.boot();
        for (seq, t, credits) in [(1, 1000, 500), (3, 1020, 500), (2, 1010, 450)] {
            assert!(
                node.ingest_remote_envelope(&codex_wire("p", 1, seq, t, 0, 10000, credits), 1020.)
            );
        }
        let state = Arc::new(RwLock::new(node));
        for transport in [LinkTransport::Wss, LinkTransport::SshStdio] {
            let mut link = LinkConfig {
                transport,
                send_topics: vec![SyncTopic::Anchors],
                ..Default::default()
            };
            let mut batch = Vec::new();
            for env in outbound_replay(&*state.read().await, &link, now_unix()) {
                if env.anchor_rank().is_some() {
                    coalesce_push(&mut batch, env);
                }
            }
            assert_eq!(
                batch
                    .iter()
                    .map(|e| (e.ts_ds, e.seq, e.ttl))
                    .collect::<Vec<_>>(),
                [(10000, 1, 3), (10100, 2, 3), (10200, 3, 3)]
            );
            link.send_topics.clear();
            assert!(outbound_replay(&*state.read().await, &link, now_unix())
                .iter()
                .all(|e| e.anchor_rank().is_none()));
        }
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

    #[tokio::test(start_paused = true)]
    async fn r26_05_broadcast_arms_idle_hard_cap_streams_and_preserves_topics() {
        for transport in [
            LinkTransport::TcpE2ee,
            LinkTransport::Wss,
            LinkTransport::SshStdio,
        ] {
            let dir = TestDir::new();
            let mut node = dir.boot();
            budget_link(&mut node, 1.);
            node.link_stats.get_mut("test").unwrap().budget_tier = BudgetTier::HardCap;
            let link = LinkConfig {
                id: "test".into(),
                transport,
                send_topics: vec![SyncTopic::Debits],
                ..Default::default()
            };
            let mut out = Outbox {
                deferred: Some(DeferredReplay::new(&node, 1000.)),
                ..Default::default()
            };
            let (tx, mut rx) = broadcast::channel(8);
            let anchor = crate::regression::codex_wire("p", 1, 1, 1003, 99, 605800, 500);
            assert!(node.ingest_for_mesh(&anchor, 1000., true));
            node.record_local_debit(1003., PoolCode::Codex, "gpt-5", 526_316, 10., 720);
            tx.send(("__local__".into(), node.outbound_queue.pop_back().unwrap()))
                .unwrap();
            let state = RwLock::new(node);
            let start = tokio::time::Instant::now();
            let batch = tokio::time::timeout(
                Duration::from_millis(1200),
                TEST_CLOCK.scope((1000., start), out.next(&state, &link, &mut rx, false)),
            )
            .await
            .unwrap();
            assert!(start.elapsed() >= Duration::from_secs(1));
            assert_eq!(batch.len(), 1);
            assert!(matches!(
                batch[0].payload,
                WirePayload::DebitResidual {
                    actual_ubp: 50_000,
                    ..
                }
            ));
            assert_eq!(out.deferred.unwrap().next_future_ds, None);
        }
        for next in [None, Some(i64::MAX)] {
            assert!(
                tokio::time::timeout(Duration::from_secs(1), DeferredReplay::wait(next))
                    .await
                    .is_err()
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn r26_05_idle_stdio_stream_delivers_rollover_and_debit_at_eligibility() {
        let dir = TestDir::new();
        let node = crate::regression::r26_future_relay(&dir);
        let cipher = E2eeCipher::from_psk(&node.config.cluster_psk);
        let state = Arc::new(RwLock::new(node));
        let downstream = TestDir::new();
        let mut peer = downstream.boot_as("downstream");
        let (mut client, server) = tokio::io::duplex(8192);
        let (read, write) = tokio::io::split(server);
        let start = tokio::time::Instant::now();
        let session = tokio::spawn(TEST_CLOCK.scope(
            (1000., start),
            run_stdio_peer_loop(
                state,
                broadcast::channel(8).0,
                BufReader::new(read).lines(),
                write,
            ),
        ));
        let frames = WireDeltaState::default().encode_link(&dict_handshake(&peer, false));
        client
            .write_all(&stream_packet(&cipher, &frames, true))
            .await
            .unwrap();
        let mut lines = BufReader::new(client).lines();
        let mut rx = WireDeltaState::default();
        let mut versions = Vec::new();
        // Only the identity goes upstream. The paused clock advances solely
        // to pending timers after the initial reconnect packet drains.
        tokio::time::timeout(Duration::from_millis(1200), async {
            while versions.len() < 3 {
                let line = lines.next_line().await.unwrap().expect("peer disconnected");
                let packet = line_packet(&line).unwrap();
                for (env, _) in stream_frames(&cipher, &mut rx, &packet).unwrap() {
                    if matches!(env.payload, WirePayload::DictDefine { .. }) {
                        continue;
                    }
                    let elapsed = start.elapsed();
                    if env.ts_ds == 9000 {
                        assert!(elapsed < Duration::from_secs(1));
                    } else {
                        assert_eq!(env.ts_ds, 10_030);
                        assert!(elapsed >= Duration::from_secs(1));
                    }
                    assert!(peer.ingest_remote_envelope(&env, 1000. + elapsed.as_secs_f64()));
                    versions.push((env.origin_name, env.incarnation, env.seq, env.ttl));
                    if versions.len() == 1 {
                        assert_eq!(peer.pools[0].rem_pct, Some(0.));
                    }
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(
            versions,
            [
                ("source".into(), 7, 1, 3),
                ("source".into(), 7, 2, 3),
                ("source".into(), 7, 3, 2),
            ]
        );
        assert_eq!(peer.pools[0].last_anchor_rem_pct, Some(99.));
        assert_eq!(peer.uncompacted_debits[0].actual_ubp, 50_000);
        assert_eq!(peer.pools[0].rem_pct, Some(98.5));
        drop(lines);
        session.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn r13_06_inbound_ssh_replay_outlives_identity_deadline_on_a_slow_stream() {
        use crate::regression::reading;
        const DEBITS: usize = 4096;
        let dir = TestDir::new();
        let mut node = dir.boot();
        let now = now_unix();
        for pool in [PoolCode::Codex, PoolCode::Gemini, PoolCode::Claude] {
            assert!(node.record_anchor(reading(pool, now - 6000., 99.), true, true));
        }
        for mut snapshot in [envelope(7, curve("custom")), flight("custom")] {
            snapshot.origin_name = node.config.node_id.clone();
            snapshot.incarnation = node.incarnation;
            snapshot.seq = node.next_seq();
            node.push_outbound(snapshot);
        }
        for i in 0..DEBITS {
            node.record_local_debit(
                now - 5000. + i as f64,
                PoolCode::Codex,
                "custom",
                1000,
                10.,
                720,
            );
        }
        node.outbound_queue.clear();
        let cipher = E2eeCipher::from_psk(&node.config.cluster_psk);
        let state = Arc::new(RwLock::new(node));
        let (mut client, server) = tokio::io::duplex(1024);
        let (read, write) = tokio::io::split(server);
        let peer = tokio::spawn(run_stdio_peer_loop(
            state.clone(),
            broadcast::channel(8).0,
            BufReader::new(read).lines(),
            write,
        ));
        let hello = envelope(
            0,
            WirePayload::DictDefine {
                is_node: true,
                id: 1,
                name: "remote".into(),
            },
        );
        let frames = WireDeltaState::default().encode_link(&[hello]);
        let start = tokio::time::Instant::now();
        client
            .write_all(&stream_packet(&cipher, &frames, true))
            .await
            .unwrap();
        let mut lines = BufReader::with_capacity(1024, client).lines();
        let mut rx = WireDeltaState::default();
        let identity = lines.next_line().await.unwrap().unwrap();
        let first = stream_frames(&cipher, &mut rx, &line_packet(&identity).unwrap()).unwrap();
        assert_eq!(first.len(), 1);
        assert!(matches!(
            first[0].0.payload,
            WirePayload::DictDefine { is_node: true, .. }
        ));
        assert!(start.elapsed() < HANDSHAKE_TIMEOUT);

        let (mut bytes, mut debits, mut anchors, mut curves, mut flights) = (0, 0, 0, 0, 0);
        tokio::time::timeout(Duration::from_secs(90), async {
            while debits < DEBITS {
                let line = lines
                    .next_line()
                    .await
                    .unwrap()
                    .expect("replay disconnected");
                let size = line.len() + 1;
                assert!(size <= 4096);
                bytes += size;
                // Limit the reader to 4 KiB/s with only 1 KiB of pipe buffering.
                tokio::time::sleep(Duration::from_secs_f64(size as f64 / 4096.)).await;
                for (env, _) in
                    stream_frames(&cipher, &mut rx, &line_packet(&line).unwrap()).unwrap()
                {
                    match env.payload {
                        WirePayload::DebitResidual { model_name, .. } => {
                            assert_eq!(model_name, "custom");
                            debits += 1;
                        }
                        WirePayload::AnchorResidual { .. } => anchors += 1,
                        WirePayload::CurveCrdt { .. } => curves += 1,
                        WirePayload::FlightDelta { .. } => flights += 1,
                        _ => {}
                    }
                }
            }
        })
        .await
        .unwrap();
        assert!(bytes > 80 * 1024);
        assert!(start.elapsed() > HANDSHAKE_TIMEOUT);
        assert_eq!((debits, anchors, curves, flights), (DEBITS, 3, 1, 1));
        assert!(state.read().await.codec_stats.frames_rx > 0);
        drop(lines);
        peer.await.unwrap();
    }

    fn start_stdio_test_peer(
        state: Arc<RwLock<NodeState>>,
        pipe: tokio::io::DuplexStream,
    ) -> (
        broadcast::Sender<(String, MeshEnvelope)>,
        tokio::task::JoinHandle<()>,
    ) {
        let (read, write) = tokio::io::split(pipe);
        let (tx, _) = broadcast::channel(8);
        let task = tokio::spawn(run_stdio_peer_loop(
            state,
            tx.clone(),
            BufReader::new(read).lines(),
            write,
        ));
        (tx, task)
    }

    #[tokio::test]
    async fn r28_04_legacy_out_of_range_anchor_does_not_break_mesh_reconnect() {
        use crate::regression::{codex_wire, compact, reading};
        use crate::storage::AnchorRecord;

        let dir = TestDir::new();
        let mut node = dir.boot();
        let pool = PoolCode::Codex;
        // Bypass today's encoder. Include a negative present window which
        // rounds to the wire sentinel, plus an invalid future reading.
        for (seq, t, rem, window, reset) in [
            (1, 1000., 100.00001, 50., 10000),
            (2, 1001., -0.00001, 50., 10000),
            (3, 1002., 80., 100.00001, 10000),
            (4, 1003., 80., -0.00001, 10000),
            (5, 1010., 70., 50., 10000),
            (6, 1020., 100., 50., 20000),
            (7, 1100., 99., 100.00001, 20000),
        ] {
            let a = AnchorRecord {
                origin_node: "source".into(),
                source_version: Some((1, seq)),
                relay_ttl: Some(3),
                event_ordinal: node.store.alloc_ordinal(),
                window_5h_pct: Some(window),
                reset_ts_sec: reset,
                reset_time: chrono::DateTime::from_timestamp(reset, 0).map(|d| d.to_rfc3339()),
                ..reading(pool, t, rem)
            };
            node.store.stage_anchor(&a);
        }
        node.record_local_debit(1025., pool, "gpt-5", 100_000, 5., 700);
        node.store.flush_wal().unwrap();
        drop(node);

        let check = |s: &mut NodeState| {
            assert_eq!(s.persisted_anchors.len(), 7);
            for seq in [1, 2, 3, 4, 7] {
                // Even a valid payload cannot reuse a retained legacy version.
                let duplicate = codex_wire("source", 1, seq, 1200, 42, 30000, 500);
                assert!(!s.ingest_remote_envelope(&duplicate, 1200.));
            }
            assert_eq!(s.persisted_anchors.len(), 7);
            assert!(s.outbound_queue.is_empty());
            assert_eq!(s.next_future_eligible_ds(9999), Some(10100));
            assert_eq!(s.next_future_eligible_ds(10250), None);
            let (due, next) = s.deferred_future_envelopes(10250, 1200.);
            assert!(due.is_empty() && next.is_none());
            let replay = s.reconnect_anchors(1200.);
            assert_eq!(replay.iter().map(|a| a.seq).collect::<Vec<_>>(), [5, 6]);
        };
        let mut recovered = dir.boot();
        check(&mut recovered);
        compact(recovered).await;
        let mut recovered = dir.boot();
        check(&mut recovered);

        let other = TestDir::new();
        let mut peer = other.boot_as("peer");
        peer.config.cluster_psk = recovered.config.cluster_psk.clone();
        let sender = Arc::new(RwLock::new(recovered));
        let receiver = Arc::new(RwLock::new(peer));
        // Force a reconnect with a new offline debit, then prove each stream
        // also carries a live debit after the durable replay has drained.
        for round in 0..2 {
            if round == 1 {
                sender
                    .write()
                    .await
                    .record_local_debit(1040., pool, "gpt-5", 100_000, 5., 700);
            }
            let (left, right) = tokio::io::duplex(4096);
            let (tx, a) = start_stdio_test_peer(sender.clone(), left);
            let (_peer_tx, b) = start_stdio_test_peer(receiver.clone(), right);
            tokio::time::timeout(Duration::from_secs(5), async {
                while receiver.read().await.debits.len() < 1 + 2 * round {
                    tokio::task::yield_now().await;
                }
                {
                    let mut s = sender.write().await;
                    s.record_local_debit(
                        1030. + round as f64 * 20.,
                        pool,
                        "gpt-5",
                        100_000,
                        5.,
                        700,
                    );
                    tx.send((String::new(), s.outbound_queue.pop_back().unwrap()))
                        .unwrap();
                }
                while receiver.read().await.debits.len() < 2 + 2 * round {
                    tokio::task::yield_now().await;
                }
                let peer = receiver.read().await;
                assert_eq!(peer.persisted_anchors.len(), 2);
                assert_eq!(peer.pools[0].reset_ts_sec, 20000);
                assert_eq!(peer.pools[0].last_anchor_ts, 1020.);
                assert_eq!(
                    sender.read().await.build_live_json(1200.)["codex"],
                    peer.build_live_json(1200.)["codex"]
                );
                let times: Vec<_> = peer.debits.iter().map(|d| d.t).collect();
                assert_eq!(times, [1025., 1030., 1040., 1050.][..2 + 2 * round]);
                assert!(!a.is_finished() && !b.is_finished());
            })
            .await
            .expect("reliable replay or subsequent live debit stalled");
            a.abort();
            b.abort();
            let _ = tokio::join!(a, b);
        }
    }

    #[tokio::test]
    async fn live_stdio_peers_rotate_psk_and_reject_old_key() {
        let left = TestDir::new();
        let right = TestDir::new();
        let a = Arc::new(RwLock::new(left.boot_as("left")));
        let b = Arc::new(RwLock::new(right.boot_as("right")));
        let (client, server) = tokio::io::duplex(4096);
        let old = a.read().await.config.cluster_psk.clone();
        let next = b.read().await.config.cluster_psk.clone();
        b.write().await.config.cluster_psk = old.clone();

        let (tx_a, task_a) = start_stdio_test_peer(a.clone(), client);
        let (tx_b, task_b) = start_stdio_test_peer(b.clone(), server);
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
