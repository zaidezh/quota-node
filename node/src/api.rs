//! Optional Local HTTP/WebSocket Debug API + Primary Zero-Port OS-Native IPC Server
//!
//! Primary local interface: Windows Named Pipe (`\\.\pipe\quota-node-v1`) / Unix Domain Socket (`0600`).
//! Optional HTTP server is disabled by default (`api_bind = ""`) and only binds loopback when explicitly requested.

use crate::codec::{E2eeCipher, WireDeltaState, WirePayload};
use crate::config::{save_config, LinkConfig, NodeRole};
use crate::mesh::{
    handle_inbound_envelope, ingest_legacy_json_frame, write_inbound_ws_batch, L3_L4_OVERHEAD_TCP,
};
use crate::state::{LinkLiveStats, NodeState};
use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        Path, Query, State,
    },
    http::StatusCode,
    response::IntoResponse,
    routing::{delete, get, post, put},
    Json, Router,
};
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::{broadcast, mpsc, RwLock};

#[derive(Clone)]
pub struct ApiCtx {
    pub history_workers: Arc<tokio::sync::Semaphore>,
    pub state: Arc<RwLock<NodeState>>,
    pub shutdown: tokio::sync::watch::Receiver<bool>,
    pub config_path: PathBuf,
    pub config_generation: tokio::sync::watch::Sender<u64>,
    pub probe_ready: tokio::sync::watch::Receiver<u64>,
    pub force_tx: mpsc::Sender<()>,
    pub relay_tx: broadcast::Sender<(String, crate::codec::MeshEnvelope)>,
}

fn now_unix() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn build_mesh_ws_router(ctx: ApiCtx) -> Router {
    Router::new()
        .route("/mesh/ws", get(ws_mesh_handler))
        .with_state(ctx)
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

async fn get_history(
    State(ctx): State<ApiCtx>,
    Query(q): Query<HistoryQuery>,
) -> (StatusCode, Json<Value>) {
    match history(&ctx, q.hours.unwrap_or(24.0)).await {
        Ok(value) => (StatusCode::OK, Json(value)),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok":false, "error":error})),
        ),
    }
}

async fn history(ctx: &ApiCtx, hours: f64) -> Result<Value, String> {
    // Bound snapshot work under the read lock as well as archive reads. The
    // worker owns the permit even if its caller is cancelled.
    let permit = ctx
        .history_workers
        .clone()
        .acquire_owned()
        .await
        .map_err(|e| format!("history worker unavailable: {e}"))?;
    let snapshot = ctx.state.read().await.history_snapshot(hours, now_unix());
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        snapshot.build_history_json()
    })
    .await
    .map_err(|e| format!("history worker failed: {e}"))?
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
    let mode = ingest_legacy_json_frame(&ctx.state, &body, "http").await;
    if mode == "storage_error" {
        return Json(json!({"ok":false,"error":"persistence stopped"}));
    }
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
    if g.shutting_down {
        return Json(json!({"ok":false,"error":"shutting down"}));
    }
    if let Some(err) = &g.store.metrics.storage_fatal_error {
        return Json(json!({"ok":false,"error":err}));
    }
    let mut candidate = g.config.clone();
    candidate.peer_sync_mode = m.to_string();
    if let Err(e) = save_config(&ctx.config_path, &candidate) {
        return Json(json!({ "ok": false, "error": format!("mode save failed: {e}") }));
    }
    g.replace_config(candidate);
    Json(json!({ "ok": true, "mode": m }))
}

async fn post_refresh(State(ctx): State<ApiCtx>) -> Json<Value> {
    if let Some(err) = &ctx.state.read().await.store.metrics.storage_fatal_error {
        return Json(json!({"ok":false,"error":err}));
    }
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
    claude_auto_start_cycle: Option<bool>,
    cluster_psk: Option<String>,
}

async fn put_node_config(
    State(ctx): State<ApiCtx>,
    Json(patch): Json<NodeConfigPatch>,
) -> Json<Value> {
    let mut g = ctx.state.write().await;
    if g.shutting_down {
        return Json(json!({"ok":false,"error":"shutting down"}));
    }
    if let Some(err) = &g.store.metrics.storage_fatal_error {
        return Json(json!({"ok":false,"error":err}));
    }
    let mut candidate = g.config.clone();
    if let Some(dn) = patch.display_name {
        if !dn.trim().is_empty() {
            candidate.display_name = dn.trim().to_string();
        }
    }
    if let Some(roles) = patch.roles {
        candidate.roles = roles;
    }
    if let Some(dp) = patch.default_proxy {
        candidate.default_proxy = dp.trim().to_string();
    }
    if let Some(al) = patch.anchor_lease_sec {
        candidate.anchor_lease_sec = al.clamp(15.0, 900.0);
    }
    if let Some(psk) = patch.cluster_psk {
        if psk.len() >= 8 {
            candidate.cluster_psk = psk;
        }
    }
    if let Some(enabled) = patch.claude_auto_start_cycle {
        candidate.claude_auto_start_cycle = enabled;
    }
    let enabling = candidate.claude_auto_start_cycle && !g.config.claude_auto_start_cycle;
    // Commit the latch first while the feature is still disabled. A crash
    // between the two writes cannot start a command.
    let previous = g.claude_ping.clone();
    if enabling && g.rearm_ping().is_err() {
        return Json(json!({"ok":false,"error":"could not persist Claude cycle latch"}));
    }
    if let Err(e) = save_config(&ctx.config_path, &candidate) {
        if enabling {
            if let Err(rollback) = g.save_ping(previous.clone()) {
                g.claude_ping = previous;
                return Json(
                    json!({"ok":false,"error":format!("config save failed: {e}. Claude cycle latch rollback failed: {rollback}")}),
                );
            }
        }
        return Json(json!({ "ok": false, "error": format!("config save failed: {e}") }));
    }
    let toggled = g.config.has_role(NodeRole::Probe) != candidate.has_role(NodeRole::Probe);
    g.replace_config(candidate);
    if toggled {
        g.config_generation = g.config_generation.saturating_add(1);
        ctx.config_generation.send_replace(g.config_generation);
    }
    let generation = *ctx.config_generation.borrow();
    drop(g);
    if enabling {
        let _ = ctx.force_tx.try_send(());
    }
    let mut ready = ctx.probe_ready.clone();
    if ready.wait_for(|&v| v >= generation).await.is_err() {
        return Json(json!({"ok":false,"error":"probe worker stopped"}));
    }
    Json(ctx.state.read().await.build_node_telemetry_json(now_unix()))
}

fn reserved_link_id(id: &str) -> bool {
    id.starts_with("ws-in-") || id.starts_with("stdio-in-")
}

async fn post_upsert_link(
    State(ctx): State<ApiCtx>,
    Json(mut lk): Json<LinkConfig>,
) -> Json<Value> {
    if reserved_link_id(&lk.id) {
        return Json(json!({"ok":false,"error":"reserved link id prefix"}));
    }
    if lk.id.trim().is_empty() {
        lk.id = format!("link-{}", (now_unix() as u64) % 100000);
    }
    let mut g = ctx.state.write().await;
    if g.shutting_down {
        return Json(json!({"ok":false,"error":"shutting down"}));
    }
    if let Some(err) = &g.store.metrics.storage_fatal_error {
        return Json(json!({"ok":false,"error":err}));
    }
    let mut candidate = g.config.clone();
    if let Some(existing) = candidate.links.iter_mut().find(|x| x.id == lk.id) {
        *existing = lk.clone();
    } else {
        candidate.links.push(lk.clone());
    }
    if let Err(e) = save_config(&ctx.config_path, &candidate) {
        return Json(json!({ "ok": false, "error": format!("link save failed: {e}") }));
    }
    g.replace_config(candidate);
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
    let now = now_unix();
    g.refresh_budgets(now);
    Json(g.build_node_telemetry_json(now))
}

async fn delete_link(State(ctx): State<ApiCtx>, Path(id): Path<String>) -> Json<Value> {
    let mut g = ctx.state.write().await;
    if g.shutting_down {
        return Json(json!({"ok":false,"error":"shutting down"}));
    }
    if let Some(err) = &g.store.metrics.storage_fatal_error {
        return Json(json!({"ok":false,"error":err}));
    }
    if reserved_link_id(&id) && !g.config.links.iter().any(|lk| lk.id == id) {
        return Json(json!({"ok":false,"error":"reserved link id prefix"}));
    }
    let mut candidate = g.config.clone();
    candidate.links.retain(|x| x.id != id);
    if let Err(e) = save_config(&ctx.config_path, &candidate) {
        return Json(json!({ "ok": false, "error": format!("link delete save failed: {e}") }));
    }
    g.replace_config(candidate);
    g.link_stats.remove(&id);
    Json(g.build_node_telemetry_json(now_unix()))
}

pub(crate) async fn post_compact_archive(State(ctx): State<ApiCtx>) -> Json<Value> {
    let day_tag = chrono::Utc::now().format("%Y-%m-%d").to_string();
    // Step 1: Flush WAL and snapshot uncompacted debits under a brief lock.
    let (recs, archive_dir, guard) = {
        let mut g = ctx.state.write().await;
        if g.shutting_down {
            return Json(json!({"ok":false,"error":"shutting down"}));
        }
        if let Err(e) = g.store.flush_wal() {
            return Json(json!({ "ok": false, "error": format!("wal flush failed: {e}") }));
        }
        if g.uncompacted_debits.is_empty() {
            let anchors = g.compacted_anchors();
            if anchors.len() < g.persisted_anchors.len() {
                let interner = g.interner.clone();
                if let Err(e) = g.store.compact_anchors_only(&interner, &anchors) {
                    return Json(
                        json!({"ok": false, "error": format!("anchor compaction failed: {e}")}),
                    );
                }
                g.store.metrics.total_anchors_in_ram = anchors.len();
                g.persisted_anchors = anchors;
            }
            return Json(json!({
                "ok": true,
                "block": null,
                "storage": g.store.metrics,
            }));
        }
        (
            g.uncompacted_debits.clone(),
            g.store.archive_dir.clone(),
            g.compactions.start(),
        )
    };

    // Step 2: Run CPU-heavy Zstd columnar compression OFF the async lock (P1-29).
    let prepared = match tokio::task::spawn_blocking(move || {
        guard.stage_archive_blocks(&day_tag, &recs, &archive_dir)
    })
    .await
    {
        Ok(Ok(p)) => p,
        Ok(Err(e)) => {
            let storage = ctx.state.read().await.store.metrics.clone();
            return Json(json!({
                "ok": false,
                "error": format!("archive staging failed: {e}"),
                "storage": storage,
            }));
        }
        Err(e) => {
            let storage = ctx.state.read().await.store.metrics.clone();
            return Json(json!({
                "ok": false,
                "error": format!("archive worker failed: {e}"),
                "storage": storage,
            }));
        }
    };

    // Step 3: Re-acquire write lock briefly to commit block & rewrite WAL preserving any newly arrived debits!
    let mut g = ctx.state.write().await;
    if g.shutting_down {
        return Json(json!({"ok":false,"error":"shutting down"}));
    }
    if g.uncompacted_debits.first().map(|d| d.event_ordinal) != Some(prepared.0.first_ord) {
        return Json(json!({"ok":false,"error":"compaction snapshot superseded"}));
    }
    let max_ord = prepared.0.max_archived_ord;
    let remaining_debits: Vec<_> = g
        .uncompacted_debits
        .iter()
        .filter(|r| r.event_ordinal > max_ord)
        .cloned()
        .collect();
    let interner_snap = g.interner.clone();
    let anchors_snap = g.compacted_anchors();
    match g.store.commit_prepared_block(
        prepared.0,
        &interner_snap,
        &anchors_snap,
        &remaining_debits,
    ) {
        Ok(info) => {
            g.uncompacted_debits = remaining_debits;
            g.store.metrics.total_anchors_in_ram = anchors_snap.len();
            g.persisted_anchors = anchors_snap;
            Json(json!({
                "ok": true,
                "block": info.last(), "blocks":info,
                "storage": g.store.metrics,
            }))
        }
        Err(e) => Json(json!({
            "ok": false,
            "error": format!("archive commit failed: {e}"),
            "storage": g.store.metrics,
        })),
    }
}

async fn ws_mesh_handler(ws: WebSocketUpgrade, State(ctx): State<ApiCtx>) -> impl IntoResponse {
    ws.on_upgrade(move |socket| {
        crate::until_shutdown(ctx.shutdown.clone(), handle_ws_peer(socket, ctx))
    })
}

async fn handle_ws_peer(socket: WebSocket, ctx: ApiCtx) {
    let (mut ws_tx, mut ws_rx) = socket.split();
    let mut relay_rx = ctx.relay_tx.subscribe();
    let mut rx_delta = WireDeltaState::default();
    let mut tx_delta = WireDeltaState::default();
    let link_id = crate::mesh::inbound_id(&ctx.state, "ws-in-").await;

    let psk = ctx.state.read().await.config.cluster_psk.clone();
    let handshake = crate::mesh::build_dict_handshake_envs(&ctx.state).await;
    let cipher = E2eeCipher::from_psk(&psk);
    let Some(pending) = crate::mesh::exchange_handshake(
        write_inbound_ws_batch(&ctx.state, &mut ws_tx, &link_id, &mut tx_delta, &handshake),
        &mut ws_rx,
        |message, delta| match message {
            Message::Binary(p) => crate::mesh::has_identity(&cipher, delta, p),
            Message::Ping(_) | Message::Pong(_) => Some(false),
            _ => None,
        },
        crate::mesh::HANDSHAKE_TIMEOUT,
    )
    .await
    else {
        ctx.state.write().await.link_stats.remove(&link_id);
        return;
    };
    let mut ws_rx = futures_util::stream::iter(pending.into_iter().map(Ok)).chain(ws_rx);
    // Replay original versions so the receiver's normal deduplication applies.
    let mut init_anchors: Vec<_> = ctx
        .state
        .read()
        .await
        .ws_anchors
        .iter()
        .flatten()
        .cloned()
        .collect();
    // Sending a high sequence first can age another pool out of the dedup window.
    init_anchors.sort_unstable_by(|a, b| {
        (&a.origin_name, a.incarnation, a.seq).cmp(&(&b.origin_name, b.incarnation, b.seq))
    });
    if !init_anchors.is_empty()
        && write_inbound_ws_batch(
            &ctx.state,
            &mut ws_tx,
            &link_id,
            &mut tx_delta,
            &init_anchors,
        )
        .await
        .is_err()
    {
        ctx.state.write().await.link_stats.remove(&link_id);
        return;
    }
    loop {
        tokio::select! {
            msg = ws_rx.next() => {
                match msg {
                    Some(Ok(Message::Binary(pkt))) => {
                        let psk = ctx.state.read().await.config.cluster_psk.clone();
                        let cipher = E2eeCipher::from_psk(&psk);
                        let Some(frames) = crate::mesh::stream_frames(&cipher, &mut rx_delta, &pkt) else {
                            break;
                        };
                        let now_u = now_unix();
                        let mut need_hb_ack = false;
                        let mut last_ts_ds = 0i64;
                        let mut last_hb_seq = 0u64;
                        for (idx, (env, plain_len)) in frames.into_iter().enumerate() {
                            if matches!(env.payload, WirePayload::Heartbeat { .. }) {
                                need_hb_ack = true;
                                last_ts_ds = env.ts_ds;
                                last_hb_seq = env.seq;
                            }
                            let wire_share = if idx == 0 { pkt.len() as u64 } else { 0 };
                            let hdr_share = if idx == 0 { L3_L4_OVERHEAD_TCP } else { 0 };
                            handle_inbound_envelope(
                                &ctx.state,
                                &ctx.relay_tx,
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
                        if need_hb_ack {
                            let ack_env = {
                                let mut g = ctx.state.write().await;
                                let oid = g.local_id;
                                let seq = g.next_seq();
                                let inc = g.incarnation;
                                crate::codec::MeshEnvelope {
                                    origin_id: oid,
                                    origin_name: g.config.node_id.clone(),
                                    incarnation: inc,
                                    seq,
                                    ttl: 1,
                                    ts_ds: last_ts_ds,
                                    payload: WirePayload::Heartbeat {
                                        active_flights: g.local_flights.len() as u16,
                                        mode_code: 0,
                                        echo_seq: last_hb_seq,
                                    },
                                }
                            };
                            if write_inbound_ws_batch(&ctx.state, &mut ws_tx, &link_id, &mut tx_delta, &[ack_env]).await.is_err() {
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
                    if write_inbound_ws_batch(&ctx.state, &mut ws_tx, &link_id, &mut tx_delta, &[env]).await.is_err() {
                        break;
                    }
                }
            }
        }
    }
    ctx.state.write().await.link_stats.remove(&link_id);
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
    if m != "GET" {
        if let Some(err) = &ctx.state.read().await.store.metrics.storage_fatal_error {
            return json!({"ok":false,"error":err});
        }
    }
    match (m.as_str(), p) {
        ("GET", "/live") => ctx.state.read().await.build_live_json(now_unix()),
        ("GET", s) if s.starts_with("/history") => {
            let hours = s
                .split("hours=")
                .nth(1)
                .and_then(|v| v.split('&').next())
                .and_then(|v| v.parse::<f64>().ok())
                .unwrap_or(24.0);
            history(ctx, hours)
                .await
                .unwrap_or_else(|error| json!({"ok":false, "error":error}))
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
            if g.shutting_down {
                return json!({"ok":false,"error":"shutting down"});
            }
            let mut candidate = g.config.clone();
            candidate.peer_sync_mode = norm.to_string();
            if let Err(e) = save_config(&ctx.config_path, &candidate) {
                return json!({ "ok": false, "error": format!("mode save failed: {e}") });
            }
            g.replace_config(candidate);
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
            json!({ "ok": false, "error": "invalid config patch" })
        }
        ("POST", "/api/node/links") => {
            if let Some(body) = req.body {
                if let Ok(lk) = serde_json::from_value::<LinkConfig>(body) {
                    return post_upsert_link(State(ctx.clone()), Json(lk)).await.0;
                }
            }
            json!({ "ok": false, "error": "invalid link payload" })
        }
        ("DELETE", s) if s.starts_with("/api/node/links/") => {
            let id = s.trim_start_matches("/api/node/links/").to_string();
            delete_link(State(ctx.clone()), Path(id)).await.0
        }
        ("POST", "/api/node/archive/compact") => post_compact_archive(State(ctx.clone())).await.0,
        _ => json!({ "ok": false, "error": format!("unknown ipc route {m} {p}") }),
    }
}

async fn handle_ipc_stream<S>(stream: S, ctx: ApiCtx)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send,
{
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let (rd, mut wr) = tokio::io::split(stream);
    let mut lines = BufReader::new(rd).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed == "QWIRE-STDIO" {
            crate::mesh::run_stdio_peer_loop(ctx.state, ctx.relay_tx, lines, wr).await;
            return;
        }
        let resp = match serde_json::from_str::<IpcRequest>(trimmed) {
            Ok(req) => {
                let data = dispatch_ipc(&ctx, req).await;
                if data.get("ok").and_then(|v| v.as_bool()) == Some(false) {
                    json!({
                        "ok": false,
                        "error": data.get("error").and_then(|v| v.as_str()).unwrap_or("request failed"),
                    })
                } else {
                    // Move large history arrays into the response without cloning them.
                    let mut response = json!({ "ok": true });
                    response["data"] = data;
                    response
                }
            }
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
    let mut shutdown = ctx.shutdown.clone();
    let mut sessions = tokio::task::JoinSet::new();
    let mut next_server = {
        let mut opts = ServerOptions::new();
        opts.first_pipe_instance(true);
        match opts.create(&endpoint) {
            Ok(s) => Some(s),
            Err(e) => {
                eprintln!("[quota-node] named pipe bind warning on {endpoint}: {e}");
                None
            }
        }
    };
    loop {
        let server = match next_server.take() {
            Some(s) => s,
            None => match ServerOptions::new().create(&endpoint) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("[quota-node] named pipe bind warning on {endpoint}: {e}");
                    tokio::select! {
                        _ = shutdown.wait_for(|&stop| stop) => break,
                        _ = tokio::time::sleep(std::time::Duration::from_secs(2)) => {}
                    }
                    continue;
                }
            },
        };
        tokio::select! {
            _ = shutdown.wait_for(|&stop| stop) => break,
            result = server.connect() => {
                // Immediately create the next listening pipe instance BEFORE handling this client (zero ERROR_PIPE_BUSY window!)
                next_server = ServerOptions::new().create(&endpoint).ok();
                if result.is_ok() {
                    sessions.spawn(handle_ipc_stream(server, ctx.clone()));
                }
            }
        }
        while sessions.try_join_next().is_some() {}
    }
    sessions.shutdown().await;
}

#[cfg(unix)]
pub async fn serve_ipc(ctx: ApiCtx, endpoint: String) {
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
    let listener = match private_socket(listener, &path) {
        Ok(listener) => listener,
        Err(e) => {
            eprintln!("[quota-node] refusing IPC without socket mode 0600: {e}");
            let _ = std::fs::remove_file(&path);
            return;
        }
    };
    let mut shutdown = ctx.shutdown.clone();
    let mut sessions = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            _ = shutdown.wait_for(|&stop| stop) => break,
            result = listener.accept() => if let Ok((stream, _)) = result {
                sessions.spawn(handle_ipc_stream(stream, ctx.clone()));
            }
        }
        while sessions.try_join_next().is_some() {}
    }
    sessions.shutdown().await;
}

// Ownership ensures a failed chmod closes the listener before any accept.
#[cfg(unix)]
fn private_socket(
    listener: tokio::net::UnixListener,
    path: &std::path::Path,
) -> std::io::Result<tokio::net::UnixListener> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

#[cfg(all(unix, test))]
#[tokio::test]
async fn unix_ipc_requires_private_mode_before_accept() {
    use std::os::unix::fs::PermissionsExt;
    let dir = crate::regression::TestDir::new();
    let path = dir.0.join("ipc.sock");
    let listener = private_socket(tokio::net::UnixListener::bind(&path).unwrap(), &path).unwrap();
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    std::fs::remove_file(&path).unwrap();
    assert!(private_socket(listener, &path).is_err());
}

#[cfg(test)]
#[tokio::test]
async fn claude_ping_only_rearms_on_explicit_enable_and_survives_config_round_trip() {
    let dir = crate::regression::TestDir::new();
    let mut ctx = crate::regression::test_api(dir.boot());
    ctx.config_path = dir.0.join("node.toml");
    let (force_tx, mut force_rx) = mpsc::channel(1);
    ctx.force_tx = force_tx;
    let legacy: crate::config::NodeConfig = toml::from_str("anchor_lease_sec = 100.0").unwrap();
    assert!(!legacy.claude_auto_start_cycle);
    let patch = |body| {
        put_node_config(
            State(ctx.clone()),
            Json(serde_json::from_value(body).unwrap()),
        )
    };
    let initial = patch(json!({"anchor_lease_sec":100})).await.0;
    assert_eq!(initial["node"]["claude_auto_start_cycle"], false);
    assert_eq!(initial["probe"]["claude_cycle_ping"]["state"], "disabled");
    let enabled = patch(json!({"claude_auto_start_cycle":true})).await.0;
    assert_eq!(enabled["probe"]["claude_cycle_ping"]["state"], "armed");
    assert!(force_rx.try_recv().is_ok());
    assert!(
        crate::config::load_or_create_config(&ctx.config_path)
            .unwrap()
            .claude_auto_start_cycle
    );
    let used = crate::state::ClaudePingState {
        armed: false,
        attempted_at: 1000.,
        last_outcome: Some("err: timeout".into()),
        ..Default::default()
    };
    ctx.state.write().await.save_ping(used.clone()).unwrap();
    for body in [
        json!({"anchor_lease_sec":125}),
        json!({"claude_auto_start_cycle":true}),
        json!({"claude_auto_start_cycle":false}),
    ] {
        let result = patch(body).await.0;
        assert!(result.get("node").is_some(), "{result}");
        assert_eq!(ctx.state.read().await.claude_ping, used);
        assert!(force_rx.try_recv().is_err());
    }
    let data = patch(json!({"claude_auto_start_cycle":true})).await.0;
    assert!(data["probe"]["claude_cycle_ping"]["last_attempt_ts"].is_null());
    assert_eq!(data["node"]["claude_auto_start_cycle"], true);
    drop(ctx);
    let st = dir.boot();
    assert!(st.claude_ping.armed);
    assert_eq!(st.claude_ping.attempted_at, 0.);
}

#[cfg(test)]
#[tokio::test]
async fn history_reserves_capacity_before_waiting_for_state() {
    let dir = crate::regression::TestDir::new();
    let ctx = crate::regression::test_api(dir.boot());
    let writer = ctx.state.write().await;
    let request = history(&ctx, 1.0);
    tokio::pin!(request);
    tokio::select! {
        biased;
        _ = &mut request => panic!("snapshot bypassed writer"),
        _ = std::future::ready(()) => {}
    }
    assert_eq!(ctx.history_workers.available_permits(), 1);
    drop(writer);
    request.await.unwrap();
    assert_eq!(ctx.history_workers.available_permits(), 2);
}

#[cfg(test)]
#[tokio::test]
async fn history_archive_and_worker_failures_reach_http_and_ipc() {
    use crate::regression::{compact, test_api, TestDir};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    async fn check_error(ctx: &ApiCtx, expected: &str) {
        let (status, Json(body)) =
            get_history(State(ctx.clone()), Query(HistoryQuery { hours: Some(0.0) })).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body["ok"], false);
        assert!(body["error"].as_str().unwrap().contains(expected), "{body}");
        let (mut client, server) = tokio::io::duplex(4096);
        let task = tokio::spawn(handle_ipc_stream(server, ctx.clone()));
        client
            .write_all(b"{\"method\":\"GET\",\"path\":\"/history?hours=0\"}\n")
            .await
            .unwrap();
        client.shutdown().await.unwrap();
        let mut line = String::new();
        BufReader::new(client).read_line(&mut line).await.unwrap();
        assert_eq!(serde_json::from_str::<Value>(&line).unwrap(), body);
        task.await.unwrap();
    }

    let dir = TestDir::new();
    let mut st = dir.boot();
    st.record_local_debit(
        1000.,
        crate::codec::PoolCode::Codex,
        "dynamic",
        1000,
        10.,
        700,
    );
    compact(st).await;
    let st = dir.boot();
    let name = st.store.metrics.archive_blocks[0].file_name.clone();
    let path = st.store.archive_dir.join(&name);
    let ctx = test_api(st);
    let mut unavailable = ctx.clone();
    unavailable.history_workers = Arc::new(tokio::sync::Semaphore::new(0));
    unavailable.history_workers.close();
    check_error(&unavailable, "history worker").await;
    assert_eq!(
        history(&ctx, 0.0).await.unwrap()["bucket_events"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let saved = ctx.state.read().await.history_snapshot(0.0, now_unix());
    {
        // The detached worker can finish against its own dictionary while a writer holds state.
        let mut state = ctx.state.write().await;
        state.interner = crate::codec::StringInterner::new();
        assert!(
            tokio::task::spawn_blocking(move || saved.build_history_json())
                .await
                .unwrap()
                .is_ok()
        );
    }
    check_error(&ctx, "unresolved history").await;
    let size = std::fs::metadata(&path).unwrap().len() as usize;
    std::fs::write(&path, vec![0; size]).unwrap();
    check_error(&ctx, &name).await;
    // An unrelated time range must not read the broken block.
    assert!(history(&ctx, 1.0).await.is_ok());
    std::fs::remove_file(&path).unwrap();
    check_error(&ctx, &name).await;
}
