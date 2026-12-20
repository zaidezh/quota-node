//! Optional Local HTTP/WebSocket Debug API + Primary Zero-Port OS-Native IPC Server
//!
//! Primary local interface: Windows Named Pipe (`\\.\pipe\quota-node-v1`) / Unix Domain Socket (`0600`).
//! Optional HTTP server is disabled by default (`api_bind = ""`) and only binds loopback when explicitly requested.

use crate::codec::{E2eeCipher, WireDeltaState, WirePayload};
use crate::config::{save_config, LinkConfig, NodeRole};
use crate::mesh::{handle_inbound_envelope, ingest_legacy_json_frame};
use crate::state::{LinkLiveStats, NodeState};
use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        Path, Query, State,
    },
    response::IntoResponse,
    routing::{delete, get, post, put},
    Json, Router,
};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::{broadcast, mpsc, RwLock};

#[derive(Clone)]
pub struct ApiCtx {
    pub state: Arc<RwLock<NodeState>>,
    pub config_path: PathBuf,
    pub force_tx: mpsc::Sender<()>,
    pub relay_tx: broadcast::Sender<(String, crate::codec::MeshEnvelope)>,
}

fn now_unix() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn build_router(ctx: ApiCtx) -> Router {
    Router::new()
        // Telemetry & refresh endpoints consumed by the desktop UI
        .route("/live", get(get_live))
        .route("/history", get(get_history))
        .route("/peers", get(get_peers))
        .route("/peer/push", post(post_legacy_peer_push))
        .route("/peer/mode", post(post_peer_mode))
        .route("/refresh", post(post_refresh))
        // Rich Node Mesh, Codec, Fitting & Storage Control Plane
        .route("/api/node/telemetry", get(get_node_telemetry))
        .route("/api/node/config", put(put_node_config))
        .route("/api/node/links", post(post_upsert_link))
        .route("/api/node/links/{id}", delete(delete_link))
        .route("/api/node/archive/compact", post(post_compact_archive))
        // Inbound Mesh WebSocket endpoint (authenticated via E2EE ChaCha20-Poly1305 envelope)
        .route("/mesh/ws", get(ws_mesh_handler))
        .with_state(ctx)
}

async fn get_live(State(ctx): State<ApiCtx>) -> Json<Value> {
    let g = ctx.state.read().await;
    Json(g.build_live_json(now_unix()))
}

#[derive(Deserialize)]
struct HistoryQuery {
    hours: Option<f64>,
}

async fn get_history(State(ctx): State<ApiCtx>, Query(q): Query<HistoryQuery>) -> Json<Value> {
    let g = ctx.state.read().await;
    Json(g.build_history_json(q.hours.unwrap_or(24.0), now_unix()))
}

async fn get_peers(State(ctx): State<ApiCtx>) -> Json<Value> {
    let g = ctx.state.read().await;
    let live = g.build_live_json(now_unix());
    Json(json!({
        "mode": g.config.peer_sync_mode,
        "udp_port": 31750,
        "peers": live.get("peers").cloned().unwrap_or_else(|| json!([])),
    }))
}

async fn post_legacy_peer_push(State(ctx): State<ApiCtx>, body: String) -> Json<Value> {
    let mode = ingest_legacy_json_frame(&ctx.state, &body, "127.0.0.1:http").await;
    Json(json!({ "ok": 1, "m": mode }))
}

#[derive(Deserialize)]
struct PeerModeReq {
    mode: String,
}

async fn post_peer_mode(State(ctx): State<ApiCtx>, Json(req): Json<PeerModeReq>) -> Json<Value> {
    let m = match req.mode.as_str() {
        "turbo" | "realtime" => "turbo",
        "eco" => "eco",
        _ => "low_bw",
    };
    let mut g = ctx.state.write().await;
    g.config.peer_sync_mode = m.to_string();
    let _ = save_config(&ctx.config_path, &g.config);
    Json(json!({ "ok": true, "mode": m }))
}

async fn post_refresh(State(ctx): State<ApiCtx>) -> Json<Value> {
    let _ = ctx.force_tx.try_send(());
    Json(json!({ "ok": true }))
}

async fn get_node_telemetry(State(ctx): State<ApiCtx>) -> Json<Value> {
    let g = ctx.state.read().await;
    Json(g.build_node_telemetry_json(now_unix()))
}

#[derive(Deserialize)]
struct NodeConfigPatch {
    display_name: Option<String>,
    roles: Option<Vec<NodeRole>>,
    default_proxy: Option<String>,
    anchor_lease_sec: Option<f64>,
    cluster_psk: Option<String>,
}

async fn put_node_config(
    State(ctx): State<ApiCtx>,
    Json(patch): Json<NodeConfigPatch>,
) -> Json<Value> {
    let mut g = ctx.state.write().await;
    if let Some(dn) = patch.display_name {
        if !dn.trim().is_empty() {
            g.config.display_name = dn.trim().to_string();
        }
    }
    if let Some(roles) = patch.roles {
        g.config.roles = roles;
    }
    if let Some(dp) = patch.default_proxy {
        g.config.default_proxy = dp.trim().to_string();
    }
    if let Some(al) = patch.anchor_lease_sec {
        g.config.anchor_lease_sec = al.clamp(15.0, 900.0);
    }
    if let Some(psk) = patch.cluster_psk {
        if psk.len() >= 8 {
            g.config.cluster_psk = psk;
        }
    }
    let _ = save_config(&ctx.config_path, &g.config);
    Json(g.build_node_telemetry_json(now_unix()))
}

async fn post_upsert_link(State(ctx): State<ApiCtx>, Json(mut lk): Json<LinkConfig>) -> Json<Value> {
    if lk.id.trim().is_empty() {
        lk.id = format!("link-{}", (now_unix() as u64) % 100000);
    }
    let mut g = ctx.state.write().await;
    if let Some(existing) = g.config.links.iter_mut().find(|x| x.id == lk.id) {
        *existing = lk.clone();
    } else {
        g.config.links.push(lk.clone());
    }
    let eff_proxy = g.config.effective_proxy(&lk.proxy);
    g.link_stats.insert(
        lk.id.clone(),
        LinkLiveStats {
            link_id: lk.id.clone(),
            peer_name: lk.peer_name.clone(),
            transport: format!("{:?}", lk.transport).to_lowercase(),
            endpoint: lk.endpoint.clone(),
            proxy: eff_proxy,
            profile: format!("{:?}", lk.profile).to_lowercase(),
            enabled: lk.enabled,
            monthly_cap_mb: lk.monthly_cap_mb,
            ..Default::default()
        },
    );
    let _ = save_config(&ctx.config_path, &g.config);
    Json(g.build_node_telemetry_json(now_unix()))
}

async fn delete_link(State(ctx): State<ApiCtx>, Path(id): Path<String>) -> Json<Value> {
    let mut g = ctx.state.write().await;
    g.config.links.retain(|x| x.id != id);
    g.link_stats.remove(&id);
    let _ = save_config(&ctx.config_path, &g.config);
    Json(g.build_node_telemetry_json(now_unix()))
}

async fn post_compact_archive(State(ctx): State<ApiCtx>) -> Json<Value> {
    let mut g = ctx.state.write().await;
    let _ = g.store.flush_wal();
    let day_tag = chrono::Utc::now().format("%Y-%m-%d").to_string();
    let debits_snap: Vec<_> = g.debits.iter().cloned().collect();
    let mut recs = Vec::with_capacity(debits_snap.len());
    for d in &debits_snap {
        let (oid, _) = g.interner.intern_node(&d.origin_node);
        let (mid, _) = g.interner.intern_model(&d.model);
        recs.push(crate::codec::ColumnarDebitRecord {
            ts_ds: (d.t * 10.0).round() as i64,
            origin_id: oid,
            pool: d.pool,
            model_id: mid,
            elapsed_ds: (d.elapsed_sec * 10.0).round().clamp(10.0, 900.0) as u32,
            actual_ubp: (d.delta_bp * 1000.0).round() as i64,
            pred_ubp: (d.pred_bp * 1000.0).round() as i64,
            equiv_out_tokens: d.equiv_out_tokens,
        });
    }
    let info = if !recs.is_empty() {
        g.store.write_daily_archive(&day_tag, &recs).ok()
    } else {
        None
    };
    Json(json!({
        "ok": true,
        "block": info,
        "storage": g.store.metrics,
    }))
}

async fn ws_mesh_handler(ws: WebSocketUpgrade, State(ctx): State<ApiCtx>) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_ws_peer(socket, ctx))
}

async fn handle_ws_peer(socket: WebSocket, ctx: ApiCtx) {
    let (mut ws_tx, mut ws_rx) = socket.split();
    let mut relay_rx = ctx.relay_tx.subscribe();
    let mut rx_delta = WireDeltaState::default();
    let mut tx_delta = WireDeltaState::default();
    let link_id = format!("ws-in-{}", (now_unix() as u64) % 10000);

    loop {
        tokio::select! {
            msg = ws_rx.next() => {
                match msg {
                    Some(Ok(Message::Binary(pkt))) => {
                        let psk = ctx.state.read().await.config.cluster_psk.clone();
                        let cipher = E2eeCipher::from_psk(&psk);
                        let Some(plains) = cipher.open_any(&pkt) else {
                            // Silently drop unauthenticated probes!
                            break;
                        };
                        let now_u = now_unix();
                        let mut need_hb_ack = false;
                        let mut last_ts_ds = 0i64;
                        for (idx, plain) in plains.iter().enumerate() {
                            let decoded = {
                                let g = ctx.state.read().await;
                                rx_delta.decode_envelope(
                                    plain,
                                    &g.interner,
                                    |pool, mid, el_ds| g.fitter.predict_step_ubp(&g.interner.model_name(mid), pool, el_ds),
                                    |pool| (g.pools[pool as usize].rem_pct.unwrap_or(0.0) * 100_000.0).round() as i64,
                                )
                            };
                            if let Some(env) = decoded {
                                if matches!(env.payload, WirePayload::Heartbeat { .. }) {
                                    need_hb_ack = true;
                                    last_ts_ds = env.ts_ds;
                                }
                                let wire_share = if idx == 0 { pkt.len() as u64 } else { 0 };
                                let hdr_share = if idx == 0 { 52 } else { 0 };
                                handle_inbound_envelope(&ctx.state, &ctx.relay_tx, &link_id, &env, plain.len() as u64, wire_share, hdr_share, idx == 0, now_u).await;
                            }
                        }
                        if need_hb_ack {
                            let ack_env = {
                                let mut g = ctx.state.write().await;
                                let self_id = g.config.node_id.clone();
                                let (oid, _) = g.interner.intern_node(&self_id);
                                let seq = g.next_seq();
                                crate::codec::MeshEnvelope {
                                    origin_id: oid,
                                    origin_name: g.config.node_id.clone(),
                                    seq,
                                    ttl: 1,
                                    ts_ds: last_ts_ds,
                                    payload: WirePayload::Heartbeat {
                                        active_flights: g.local_flights.len() as u16,
                                        mode_code: 0,
                                    },
                                }
                            };
                            let sealed = cipher.seal(&tx_delta.encode_envelope(&ack_env));
                            if ws_tx.send(Message::Binary(sealed.into())).await.is_err() {
                                break;
                            }
                        }
                    }
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                    _ => {}
                }
            }
            res = relay_rx.recv() => {
                if let Ok((src_id, env)) = res {
                    if src_id == link_id {
                        continue;
                    }
                    let psk = ctx.state.read().await.config.cluster_psk.clone();
                    let sealed = E2eeCipher::from_psk(&psk).seal(&tx_delta.encode_envelope(&env));
                    if ws_tx.send(Message::Binary(sealed.into())).await.is_err() {
                        break;
                    }
                }
            }
        }
    }
}

// ==================== OS-Native Zero-Port Local IPC (Windows Named Pipe / Unix Domain Socket) ====================

#[derive(Deserialize)]
struct IpcRequest {
    method: String,
    path: String,
    #[serde(default)]
    body: Option<Value>,
}

async fn dispatch_ipc(ctx: &ApiCtx, req: IpcRequest) -> Value {
    let m = req.method.to_uppercase();
    let p = req.path.as_str();
    match (m.as_str(), p) {
        ("GET", "/live") => ctx.state.read().await.build_live_json(now_unix()),
        ("GET", s) if s.starts_with("/history") => {
            let hours = s
                .split("hours=")
                .nth(1)
                .and_then(|v| v.split('&').next())
                .and_then(|v| v.parse::<f64>().ok())
                .unwrap_or(24.0);
            ctx.state.read().await.build_history_json(hours, now_unix())
        }
        ("GET", "/peers") => {
            let g = ctx.state.read().await;
            let live = g.build_live_json(now_unix());
            json!({
                "mode": g.config.peer_sync_mode,
                "peers": live.get("peers").cloned().unwrap_or_else(|| json!([])),
            })
        }
        ("POST", "/peer/mode") => {
            let mode = req
                .body
                .as_ref()
                .and_then(|b| b.get("mode"))
                .and_then(|v| v.as_str())
                .unwrap_or("low_bw");
            let norm = match mode {
                "turbo" | "realtime" => "turbo",
                "eco" => "eco",
                _ => "low_bw",
            };
            let mut g = ctx.state.write().await;
            g.config.peer_sync_mode = norm.to_string();
            let _ = save_config(&ctx.config_path, &g.config);
            json!({ "ok": true, "mode": norm })
        }
        ("POST", "/refresh") => {
            let _ = ctx.force_tx.try_send(());
            json!({ "ok": true })
        }
        ("GET", "/api/node/telemetry") => {
            ctx.state.read().await.build_node_telemetry_json(now_unix())
        }
        ("PUT", "/api/node/config") => {
            if let Some(body) = req.body {
                if let Ok(patch) = serde_json::from_value::<NodeConfigPatch>(body) {
                    return put_node_config(State(ctx.clone()), Json(patch)).await.0;
                }
            }
            json!({ "error": "invalid config patch" })
        }
        ("POST", "/api/node/links") => {
            if let Some(body) = req.body {
                if let Ok(lk) = serde_json::from_value::<LinkConfig>(body) {
                    return post_upsert_link(State(ctx.clone()), Json(lk)).await.0;
                }
            }
            json!({ "error": "invalid link payload" })
        }
        ("DELETE", s) if s.starts_with("/api/node/links/") => {
            let id = s.trim_start_matches("/api/node/links/").to_string();
            delete_link(State(ctx.clone()), Path(id)).await.0
        }
        ("POST", "/api/node/archive/compact") => {
            post_compact_archive(State(ctx.clone())).await.0
        }
        _ => json!({ "error": format!("unknown ipc route {m} {p}") }),
    }
}

async fn handle_ipc_stream<S>(stream: S, ctx: ApiCtx)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let (rd, mut wr) = tokio::io::split(stream);
    let mut lines = BufReader::new(rd).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let resp = match serde_json::from_str::<IpcRequest>(trimmed) {
            Ok(req) => json!({ "ok": true, "data": dispatch_ipc(&ctx, req).await }),
            Err(e) => json!({ "ok": false, "error": e.to_string() }),
        };
        let mut out = serde_json::to_string(&resp).unwrap_or_else(|_| "{\"ok\":false}".to_string());
        out.push('\n');
        if wr.write_all(out.as_bytes()).await.is_err() {
            break;
        }
        let _ = wr.flush().await;
    }
}

#[cfg(windows)]
pub async fn serve_ipc(ctx: ApiCtx, endpoint: String) {
    use tokio::net::windows::named_pipe::ServerOptions;
    let mut first = true;
    loop {
        let mut opts = ServerOptions::new();
        opts.first_pipe_instance(first);
        first = false;
        let server = match opts.create(&endpoint) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("[quota-node] named pipe bind warning on {endpoint}: {e}");
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                continue;
            }
        };
        if server.connect().await.is_ok() {
            let c = ctx.clone();
            tokio::spawn(async move {
                handle_ipc_stream(server, c).await;
            });
        }
    }
}

#[cfg(unix)]
pub async fn serve_ipc(ctx: ApiCtx, endpoint: String) {
    use std::os::unix::fs::PermissionsExt;
    let path = std::path::PathBuf::from(&endpoint);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::remove_file(&path);
    let listener = match tokio::net::UnixListener::bind(&path) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("[quota-node] unix socket bind warning on {endpoint}: {e}");
            return;
        }
    };
    let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    loop {
        if let Ok((stream, _)) = listener.accept().await {
            let c = ctx.clone();
            tokio::spawn(async move {
                handle_ipc_stream(stream, c).await;
            });
        }
    }
}
