//! Optional Local HTTP/WebSocket Debug API + Primary Zero-Port OS-Native IPC Server
//!
//! Primary local interface: Windows Named Pipe (`\\.\pipe\quota-node-v1`) / Unix Domain Socket (`0600`).
//! Optional HTTP server is disabled by default (`api_bind = ""`) and only binds loopback when explicitly requested.

use crate::codec::{E2eeCipher, WireDeltaState, WirePayload};
use crate::config::{save_config, LinkConfig, NodeRole, MAX_PACE_WINDOW_SEC, MIN_PACE_WINDOW_SEC};
use crate::mesh::{
    handle_inbound_envelope, ingest_legacy_json_frame, write_inbound_ws_batch, L3_L4_OVERHEAD_TCP,
};
use crate::process_telemetry::{ProcessMonitor, Route, RouteLatencyTracker};
use crate::state::{LinkLiveStats, NodeState};
use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        Path, Query, State,
    },
    http::{StatusCode, Uri},
    response::IntoResponse,
    routing::{delete, get, post, put},
    Json, Router,
};
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{broadcast, mpsc, RwLock};

#[derive(Clone)]
pub struct ApiCtx {
    pub updater: Arc<crate::updater::Service>,
    pub reset_radar: Arc<crate::reset_radar::ResetRadarService>,
    pub radar_refresh_tx: mpsc::Sender<()>,
    pub config_writer: Arc<tokio::sync::Mutex<()>>,
    pub process: Arc<ProcessMonitor>,
    pub latency: Arc<RouteLatencyTracker>,
    pub history_workers: Arc<tokio::sync::Semaphore>,
    pub state: Arc<RwLock<NodeState>>,
    pub shutdown: tokio::sync::watch::Receiver<bool>,
    pub config_path: PathBuf,
    pub radar_config_generation: tokio::sync::watch::Sender<u64>,
    pub mesh_generation: tokio::sync::watch::Sender<u64>,
    pub probe_generation: tokio::sync::watch::Sender<u64>,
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
    let controls = Router::new()
        .route(
            "/api/node/update/status",
            get(|State(ctx): State<ApiCtx>| async move {
                Json(crate::updater::dispatch(&ctx, "status", Value::Null).await)
            }),
        )
        .route("/api/node/update/{op}", post(update_post))
        .route("/api/node/diagnostics/status", get(crate::observe::status))
        .route("/api/node/diagnostics/record", post(crate::observe::record))
        .route("/api/node/diagnostics/export", post(crate::observe::export))
        .with_state(ctx.clone());
    base_router(ctx).merge(controls)
}

async fn update_post(
    State(ctx): State<ApiCtx>,
    Path(op): Path<String>,
    headers: axum::http::HeaderMap,
    body: Option<Json<Value>>,
) -> Json<Value> {
    if headers.contains_key("origin")
        || !matches!(
            op.as_str(),
            "config" | "check" | "download" | "cancel" | "apply"
        )
    {
        return Json(json!({"ok":false,"error":"invalid_update_request"}));
    }
    Json(crate::updater::dispatch(&ctx, &op, body.map_or(Value::Null, |v| v.0)).await)
}

// Never expose local file export on a non-loopback listener.
pub fn base_router(ctx: ApiCtx) -> Router {
    Router::new()
        // Telemetry & refresh endpoints consumed by the desktop UI
        .route("/live", get(get_live))
        .route("/api/node/reset-radar", get(get_radar))
        .route("/api/node/reset-radar/ack", post(ack_radar))
        .route("/api/node/reset-radar/notices", post(set_notice))
        .route(
            "/api/node/reset-radar/notices/clear",
            post(clear_notices).delete(delete_clear_key),
        )
        .route("/api/node/reset-radar/notices/{key}", delete(delete_notice))
        .route("/api/node/reset-radar/refresh", post(refresh_radar))
        .route("/history", get(get_history))
        .route("/peers", get(get_peers))
        .route("/peer/push", post(post_legacy_peer_push))
        .route("/peer/mode", post(post_peer_mode))
        .route("/refresh", post(post_refresh))
        // Rich Node Mesh, Codec, Fitting & Storage Control Plane
        .route("/api/node/events", get(get_events))
        .route("/api/node/diagnostics", get(get_diagnostics))
        .route("/api/node/telemetry", get(get_node_telemetry))
        .route("/api/node/config", put(put_node_config))
        .route("/api/node/links", post(post_upsert_link))
        .route("/api/node/links/{id}", delete(delete_link))
        .route("/api/node/archive/compact", post(post_compact_archive))
        // Inbound Mesh WebSocket endpoint (authenticated via E2EE ChaCha20-Poly1305 envelope)
        .route("/mesh/ws", get(ws_mesh_handler))
        .with_state(ctx)
}

async fn read_snapshot(ctx: &ApiCtx, build: fn(&NodeState, f64) -> Value) -> Value {
    let job = {
        let state = ctx.state.read().await;
        // Without a rebuild there is no off-lock work. Rejoining the fair
        // RwLock queue here would let a second batch of writers delay this poll.
        let now = now_unix();
        let Some(job) = state.ratio_rebuild(now) else {
            return build(&state, now);
        };
        job
    };
    let output = match tokio::task::spawn_blocking(move || job.run()).await {
        Ok(Ok(output)) => Some(output),
        Ok(Err(e)) => {
            crate::observe::warning("node.credits_error");
            eprintln!("Cannot reconcile Codex credits: {e}");
            None
        }
        Err(e) => {
            crate::observe::warning("node.credits_error");
            eprintln!("Credits ratio worker stopped: {e}");
            None
        }
    };
    let state = ctx.state.read().await;
    let fresh_now = now_unix();
    if let Some(output) = output {
        state.publish_ratio(fresh_now, output);
    }
    build(&state, fresh_now)
}

async fn get_live(State(ctx): State<ApiCtx>) -> Json<Value> {
    let start = Instant::now();
    let mut value = read_snapshot(&ctx, NodeState::build_live_json).await;
    value["reset_radar"] = ctx.reset_radar.live();
    crate::observe::timing(quota_observe::flight::Metric::Live, start);
    ctx.latency.record(Route::Live, start.elapsed());
    Json(value)
}

async fn get_radar(State(ctx): State<ApiCtx>) -> Json<Value> {
    Json(ctx.reset_radar.full())
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RadarAck {
    keys: Vec<String>,
    all: bool,
}

async fn ack_radar(State(ctx): State<ApiCtx>, Json(req): Json<RadarAck>) -> Json<Value> {
    Json(ctx.reset_radar.ack(req.keys, req.all).await)
}

type RadarBody = Result<Json<Value>, axum::extract::rejection::JsonRejection>;

fn radar_response(value: Value) -> (StatusCode, Json<Value>) {
    let status = if value["ok"] == true {
        StatusCode::OK
    } else {
        StatusCode::BAD_REQUEST
    };
    (status, Json(value))
}
async fn set_notice(State(ctx): State<ApiCtx>, body: RadarBody) -> impl IntoResponse {
    radar_response(
        ctx.reset_radar
            .upsert(body.map_or(Value::Null, |b| b.0))
            .await,
    )
}
async fn clear_notices(State(ctx): State<ApiCtx>, body: RadarBody) -> impl IntoResponse {
    radar_response(
        ctx.reset_radar
            .clear(body.map_or(Value::Null, |b| b.0))
            .await,
    )
}
async fn delete_notice(State(ctx): State<ApiCtx>, Path(key): Path<String>) -> impl IntoResponse {
    radar_response(ctx.reset_radar.clear(json!({"keys":[key]})).await)
}
// Axum resolves static paths before parameterized paths, including for DELETE.
async fn delete_clear_key(ctx: State<ApiCtx>) -> impl IntoResponse {
    delete_notice(ctx, Path("clear".into())).await
}

async fn refresh_radar(State(ctx): State<ApiCtx>) -> Json<Value> {
    if ctx.reset_radar.off() {
        return Json(json!({"ok":false,"error":"reset_radar is off"}));
    }
    match ctx.radar_refresh_tx.try_send(()) {
        Err(mpsc::error::TrySendError::Closed(_)) => {
            Json(json!({"ok":false,"error":"radar worker stopped"}))
        }
        _ => Json(json!({"ok":true})),
    }
}

#[derive(Deserialize)]
struct HistoryQuery {
    hours: Option<f64>,
    sparkline_only: Option<String>,
}

// Use Axum's form decoder for both transports (exact keys, %XX and +).
fn history_query(uri: &Uri) -> Result<(f64, bool), &'static str> {
    let Query(q) =
        Query::<HistoryQuery>::try_from_uri(uri).map_err(|_| "invalid history query or hours")?;
    let hours = q.hours.unwrap_or(24.);
    if !hours.is_finite() || hours < 0. {
        return Err("hours must be finite and non-negative");
    }
    Ok((
        hours,
        matches!(q.sparkline_only.as_deref(), Some("1" | "true")),
    ))
}

async fn get_history(State(ctx): State<ApiCtx>, uri: Uri) -> (StatusCode, Json<Value>) {
    let start = Instant::now();
    let result = history_response(&ctx, &uri).await;
    crate::observe::timing(quota_observe::flight::Metric::History, start);
    ctx.latency.record(Route::History, start.elapsed());
    result
}

async fn history_response(ctx: &ApiCtx, uri: &Uri) -> (StatusCode, Json<Value>) {
    let (hours, sparkline) = match history_query(uri) {
        Ok(q) => q,
        Err(error) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"ok":false,"error":error})),
            )
        }
    };
    match history(ctx, hours, sparkline).await {
        Ok(value) => (StatusCode::OK, Json(value)),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok":false, "error":error})),
        ),
    }
}

async fn history(ctx: &ApiCtx, hours: f64, sparkline_only: bool) -> Result<Value, String> {
    history_worker(ctx, hours, move |snapshot, _| {
        if sparkline_only {
            snapshot.build_history_json_opts(true)
        } else {
            snapshot.build_history_json()
        }
    })
    .await
}

async fn history_worker<T: Send + 'static>(
    ctx: &ApiCtx,
    hours: f64,
    build: impl FnOnce(
            crate::state::HistorySnapshot,
            &mut crate::observe::HistoryTiming,
        ) -> Result<T, String>
        + Send
        + 'static,
) -> Result<T, String> {
    // Bound snapshot work under the read lock as well as archive reads. The
    // worker owns the permit even if its caller is cancelled.
    let start = Instant::now();
    let permit = ctx
        .history_workers
        .clone()
        .acquire_owned()
        .await
        .map_err(|e| format!("history worker unavailable: {e}"))?;
    let admitted = Instant::now();
    let state = ctx.state.read().await;
    let locked = Instant::now();
    let snapshot = state.history_snapshot(hours, now_unix());
    drop(state);
    let queued = Instant::now();
    let (result, mut timing, done) = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let running = Instant::now();
        let mut timing = crate::observe::HistoryTiming {
            permit_us: (admitted - start).as_micros() as u64,
            lock_us: (locked - admitted).as_micros() as u64,
            snapshot_us: (queued - locked).as_micros() as u64,
            dispatch_us: (running - queued).as_micros() as u64,
            ..Default::default()
        };
        #[cfg(windows)]
        let cpu = crate::observe::worker_cpu_us();
        let result = build(snapshot, &mut timing);
        #[cfg(windows)]
        timing.record_cpu(cpu);
        let done = Instant::now();
        timing.build_us = ((done - running).as_micros() as u64).saturating_sub(timing.encode_us);
        (result, timing, done)
    })
    .await
    .map_err(|e| format!("history worker failed: {e}"))?;
    let resumed = Instant::now();
    timing.resume_us = (resumed - done).as_micros() as u64;
    timing.total_us = (resumed - start).as_micros() as u64;
    timing.finish();
    result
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
    let _writer = ctx.config_writer.lock().await;
    let g = ctx.state.read().await;
    if g.shutting_down {
        return Json(json!({"ok":false,"error":"shutting down"}));
    }
    if let Some(err) = &g.store.metrics.storage_fatal_error {
        return Json(json!({"ok":false,"error":err}));
    }
    let mut candidate = g.config.clone();
    candidate.peer_sync_mode = m.to_string();
    drop(g);
    let saved = save_config(&ctx.config_path, &candidate);
    let mut g = ctx.state.write().await;
    if let Err(e) = saved {
        return Json(json!({ "ok": false, "error": format!("mode save failed: {e}") }));
    }
    apply_config(&ctx, &mut g, candidate);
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
    let start = Instant::now();
    let value = telemetry(&ctx).await;
    crate::observe::timing(quota_observe::flight::Metric::Telemetry, start);
    ctx.latency.record(Route::Telemetry, start.elapsed());
    Json(value)
}

async fn telemetry(ctx: &ApiCtx) -> Value {
    let mut value = read_snapshot(ctx, NodeState::build_node_telemetry_json).await;
    value["process"] = json!(ctx.process.sample());
    value["ipc_latency"] = ctx.latency.snapshot();
    value
}

#[derive(Deserialize)]
struct EventsQuery {
    since_seq: Option<u64>,
    limit: Option<usize>,
    kind: Option<String>,
    pool: Option<String>,
}

async fn get_events(State(ctx): State<ApiCtx>, Query(q): Query<EventsQuery>) -> Json<Value> {
    Json(ctx.state.read().await.events.query(
        q.since_seq,
        q.limit.unwrap_or(100),
        q.kind.as_deref(),
        q.pool.as_deref(),
    ))
}

async fn get_diagnostics(State(ctx): State<ApiCtx>) -> Json<Value> {
    let mut value = {
        let state = ctx.state.read().await;
        crate::diagnostics::bundle(&state, now_unix())
    };
    value["process"] = json!(ctx.process.sample());
    value["ipc_latency"] = ctx.latency.snapshot();
    Json(value)
}

#[derive(Deserialize)]
struct NodeConfigPatch {
    reset_radar: Option<crate::config::ResetRadarConfig>,
    display_name: Option<String>,
    roles: Option<Vec<NodeRole>>,
    default_proxy: Option<String>,
    anchor_lease_sec: Option<f64>,
    pace_window_sec: Option<u64>,
    claude_auto_start_cycle: Option<bool>,
    #[serde(default)]
    eco_qos: Option<bool>,
    cluster_psk: Option<String>,
}

#[cfg(test)]
pub(crate) async fn test_put_config(ctx: &ApiCtx, patch: Value) -> Value {
    put_node_config(
        State(ctx.clone()),
        Json(serde_json::from_value(patch).unwrap()),
    )
    .await
    .0
}

fn apply_config(ctx: &ApiCtx, g: &mut NodeState, candidate: crate::config::NodeConfig) -> bool {
    let old = &g.config;
    let proxy_changed = candidate.default_proxy != old.default_proxy;
    let mesh_changed = proxy_changed
        || candidate.links != old.links
        || candidate.cluster_psk != old.cluster_psk
        || candidate.roles != old.roles
        || candidate.peer_sync_mode != old.peer_sync_mode
        || candidate.udp_bind != old.udp_bind
        || candidate.mesh_ws_bind != old.mesh_ws_bind
        || candidate.legacy_udp_bind != old.legacy_udp_bind;
    let toggled = old.has_role(NodeRole::Probe) != candidate.has_role(NodeRole::Probe);
    if proxy_changed || candidate.reset_radar != old.reset_radar {
        ctx.reset_radar.configure(&candidate);
        ctx.radar_config_generation
            .send_modify(|v| *v = v.wrapping_add(1));
    }
    g.replace_config(candidate);
    if mesh_changed {
        ctx.mesh_generation.send_modify(|v| *v = v.wrapping_add(1));
    }
    if toggled {
        g.probe_generation = g.probe_generation.saturating_add(1);
        ctx.probe_generation.send_replace(g.probe_generation);
    }
    toggled
}

async fn put_node_config(
    State(ctx): State<ApiCtx>,
    Json(patch): Json<NodeConfigPatch>,
) -> Json<Value> {
    let _writer = ctx.config_writer.lock().await;
    let mut g = ctx.state.write().await;
    if g.shutting_down {
        return Json(json!({"ok":false,"error":"shutting down"}));
    }
    if let Some(err) = &g.store.metrics.storage_fatal_error {
        return Json(json!({"ok":false,"error":err}));
    }
    let mut candidate = g.config.clone();
    if let Some(mut radar) = patch.reset_radar {
        if let Err(error) = radar.normalize() {
            return Json(json!({"ok":false,"error":error}));
        }
        candidate.reset_radar = radar;
    }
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
    if let Some(pw) = patch.pace_window_sec {
        candidate.pace_window_sec = pw.clamp(MIN_PACE_WINDOW_SEC, MAX_PACE_WINDOW_SEC);
    }
    if let Some(psk) = patch.cluster_psk {
        if psk.len() >= 8 {
            candidate.cluster_psk = psk;
        }
    }
    if let Some(enabled) = patch.claude_auto_start_cycle {
        candidate.claude_auto_start_cycle = enabled;
    }
    if let Some(enabled) = patch.eco_qos {
        candidate.eco_qos = enabled;
    }
    let enabling = candidate.claude_auto_start_cycle && !g.config.claude_auto_start_cycle;
    // Commit the latch first while the feature is still disabled. A crash
    // between the two writes cannot start a command.
    let previous = g.claude_ping.clone();
    if enabling && g.rearm_ping().is_err() {
        return Json(json!({"ok":false,"error":"could not persist Claude cycle latch"}));
    }
    drop(g);
    let saved = save_config(&ctx.config_path, &candidate);
    let mut g = ctx.state.write().await;
    if let Err(e) = saved {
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
    let toggled = apply_config(&ctx, &mut g, candidate);
    if let Some(enabled) = patch.eco_qos {
        if let Err(e) = ctx.process.set_eco(enabled) {
            crate::observe::warning("node.eco_unavailable");
            eprintln!("[quota-node] EcoQoS unavailable: {e}");
            g.event("warning", None, "runtime", "EcoQoS unavailable", json!({}));
        }
    }
    g.event(
        "config",
        None,
        "local",
        "Updated node configuration",
        json!({"eco_qos":g.config.eco_qos}),
    );
    drop(_writer);
    let generation = g.probe_generation;
    drop(g);
    if enabling {
        let _ = ctx.force_tx.try_send(());
    }
    let mut ready = ctx.probe_ready.clone();
    if toggled && ready.wait_for(|&v| v >= generation).await.is_err() {
        return Json(json!({"ok":false,"error":"probe worker stopped"}));
    }
    Json(telemetry(&ctx).await)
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
    let _writer = ctx.config_writer.lock().await;
    let g = ctx.state.read().await;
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
    drop(g);
    let saved = save_config(&ctx.config_path, &candidate);
    let mut g = ctx.state.write().await;
    if let Err(e) = saved {
        return Json(json!({ "ok": false, "error": format!("link save failed: {e}") }));
    }
    apply_config(&ctx, &mut g, candidate);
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
    let _writer = ctx.config_writer.lock().await;
    let g = ctx.state.read().await;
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
    drop(g);
    let saved = save_config(&ctx.config_path, &candidate);
    let mut g = ctx.state.write().await;
    if let Err(e) = saved {
        return Json(json!({ "ok": false, "error": format!("link delete save failed: {e}") }));
    }
    apply_config(&ctx, &mut g, candidate);
    g.link_stats.remove(&id);
    Json(g.build_node_telemetry_json(now_unix()))
}

pub(crate) async fn post_compact_archive(State(ctx): State<ApiCtx>) -> Json<Value> {
    crate::compaction::compact(&ctx.state, false).await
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
    let (replay, mut deferred) = {
        let g = ctx.state.read().await;
        let now = now_unix();
        let mut envs = g.reconnect_anchors(now);
        envs.extend(g.reconnect_debits(now));
        (envs, crate::mesh::DeferredReplay::new(&g, now))
    };
    // Keep draining the peer even if our replay or a live write fills the
    // socket. The writer alone advances the transmit delta baseline.
    let (ack_tx, mut ack_rx) = tokio::sync::watch::channel((0i64, 0u64));
    let write = async {
        if !replay.is_empty()
            && write_inbound_ws_batch(&ctx.state, &mut ws_tx, &link_id, &mut tx_delta, &replay)
                .await
                .is_err()
        {
            return;
        }
        loop {
            let batch = tokio::select! {
                Ok(()) = ack_rx.changed() => {
                    let (ts_ds, echo_seq) = *ack_rx.borrow_and_update();
                    let mut g = ctx.state.write().await;
                    vec![crate::codec::MeshEnvelope {
                        origin_id: g.local_id,
                        origin_name: g.config.node_id.clone(),
                        incarnation: g.incarnation,
                        seq: g.next_seq(),
                        ttl: 1,
                        ts_ds,
                        payload: WirePayload::Heartbeat {
                            active_flights: g.local_flights.len() as u16,
                            mode_code: 0,
                            echo_seq,
                        },
                    }]
                }
                res = deferred.next(&ctx.state, &link_id, &mut relay_rx) => {
                    // On lag, close the session so the peer reconnects and replays.
                    let Ok((batch, _)) = res else { break };
                    if batch.is_empty() { continue; }
                    batch
                }
            };
            if write_inbound_ws_batch(&ctx.state, &mut ws_tx, &link_id, &mut tx_delta, &batch)
                .await
                .is_err()
            {
                break;
            }
        }
    };
    let read = async {
        while let Some(Ok(msg)) = ws_rx.next().await {
            let pkt = match msg {
                Message::Binary(pkt) => pkt,
                Message::Close(_) => break,
                _ => continue,
            };
            let psk = ctx.state.read().await.config.cluster_psk.clone();
            let cipher = E2eeCipher::from_psk(&psk);
            let Some(frames) = crate::mesh::stream_frames(&cipher, &mut rx_delta, &pkt) else {
                break;
            };
            let now_u = now_unix();
            for (idx, (env, plain_len)) in frames.into_iter().enumerate() {
                handle_inbound_envelope(
                    &ctx.state,
                    &ctx.relay_tx,
                    &link_id,
                    &env,
                    plain_len,
                    if idx == 0 { pkt.len() as u64 } else { 0 },
                    if idx == 0 { L3_L4_OVERHEAD_TCP } else { 0 },
                    idx == 0,
                    now_u,
                )
                .await;
                if matches!(env.payload, WirePayload::Heartbeat { .. }) {
                    ack_tx.send_replace((env.ts_ds, env.seq));
                }
            }
        }
    };
    tokio::select! {
        _ = read => {}
        _ = write => {}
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
        ("GET", "/api/node/update/status") => {
            crate::updater::dispatch(ctx, "status", Value::Null).await
        }
        ("POST", path) if path.starts_with("/api/node/update/") && !path.ends_with("/status") => {
            crate::updater::dispatch(
                ctx,
                &path["/api/node/update/".len()..],
                req.body.unwrap_or_default(),
            )
            .await
        }
        ("GET", "/api/node/reset-radar") => get_radar(State(ctx.clone())).await.0,
        ("POST", "/api/node/reset-radar/refresh") => refresh_radar(State(ctx.clone())).await.0,
        ("POST", "/api/node/reset-radar/notices") => {
            ctx.reset_radar.upsert(req.body.unwrap_or_default()).await
        }
        ("POST", "/api/node/reset-radar/notices/clear") => {
            ctx.reset_radar.clear(req.body.unwrap_or_default()).await
        }
        ("DELETE", p) if p.starts_with("/api/node/reset-radar/notices/") => {
            let key = p.trim_start_matches("/api/node/reset-radar/notices/");
            match percent_encoding::percent_decode_str(key).decode_utf8() {
                Ok(decoded) if !key.is_empty() && !key.contains('/') => {
                    ctx.reset_radar.clear(json!({"keys":[decoded]})).await
                }
                _ => json!({"ok":false,"error":"invalid notice key"}),
            }
        }
        ("POST", "/api/node/reset-radar/ack") => {
            match serde_json::from_value(req.body.unwrap_or(Value::Null)) {
                Ok(ack) => ack_radar(State(ctx.clone()), Json(ack)).await.0,
                Err(_) => json!({"ok":false,"error":"invalid acknowledgement"}),
            }
        }
        ("GET", "/live") => get_live(State(ctx.clone())).await.0,
        ("GET", s) if s == "/history" || s.starts_with("/history?") => match s.parse::<Uri>() {
            Ok(uri) => {
                let (_, Json(body)) = get_history(State(ctx.clone()), uri).await;
                body
            }
            Err(_) => json!({"ok":false, "error":"invalid history query"}),
        },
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
            post_peer_mode(State(ctx.clone()), Json(PeerModeReq { mode: mode.into() }))
                .await
                .0
        }
        ("POST", "/refresh") => {
            let _ = ctx.force_tx.try_send(());
            json!({ "ok": true })
        }
        ("GET", "/api/node/telemetry") => get_node_telemetry(State(ctx.clone())).await.0,
        ("GET", "/api/node/diagnostics/status") => crate::observe::status().await.0,
        ("POST", "/api/node/diagnostics/record") => {
            crate::observe::record(Json(req.body.unwrap_or(Value::Null)))
                .await
                .0
        }
        ("POST", "/api/node/diagnostics/export") => {
            crate::observe::export(
                State(ctx.clone()),
                Json(req.body.unwrap_or_else(|| json!({}))),
            )
            .await
            .0
        }
        ("GET", "/api/node/diagnostics") => get_diagnostics(State(ctx.clone())).await.0,
        ("GET", s) if s == "/api/node/events" || s.starts_with("/api/node/events?") => {
            match s
                .parse::<Uri>()
                .ok()
                .and_then(|uri| Query::<EventsQuery>::try_from_uri(&uri).ok())
            {
                Some(q) => get_events(State(ctx.clone()), q).await.0,
                None => json!({"ok":false,"error":"invalid events query"}),
            }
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

// Keep invalid queries on the standard error path. Successful history
// requests can go straight from the blocking worker to the wire.
fn ipc_history_query(req: &IpcRequest) -> Option<(f64, bool)> {
    if !req.method.eq_ignore_ascii_case("GET")
        || !(req.path == "/history" || req.path.starts_with("/history?"))
    {
        return None;
    }
    history_query(&req.path.parse::<Uri>().ok()?).ok()
}

async fn handle_ipc_stream<S>(stream: S, ctx: ApiCtx, named_pipe: bool)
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
                if let Some((hours, sparkline)) = ipc_history_query(&req) {
                    let start = Instant::now();
                    // Dropping the receiver also signals an already running
                    // spawn_blocking job, which cannot be aborted by Tokio.
                    let (worker, guard) = tokio::sync::oneshot::channel::<()>();
                    let request = history_worker(&ctx, hours, move |snap, timing| {
                        snap.timed_history_ipc_bytes(sparkline, timing, || worker.is_closed())
                    });
                    tokio::pin!(request);
                    let result = tokio::select! {
                        biased;
                        next = lines.get_mut().fill_buf(), if named_pipe => {
                            match next {
                                Ok(bytes) if !bytes.is_empty() => request.await,
                                _ => {
                                    crate::observe::history_abandoned();
                                    return;
                                }
                            }
                        }
                        result = &mut request => result,
                    };
                    drop(guard);
                    crate::observe::timing(quota_observe::flight::Metric::History, start);
                    ctx.latency.record(Route::History, start.elapsed());
                    let mut bytes = result.unwrap_or_else(|error| {
                        json!({"ok":false,"error":error}).to_string().into_bytes()
                    });
                    bytes.push(b'\n');
                    if let Err(e) = wr.write_all(&bytes).await {
                        crate::observe::ipc_error(&e, false);
                        break;
                    }
                    let _ = wr.flush().await;
                    continue;
                }
                // A disconnected Windows pipe cannot receive a reply. Cancel
                // abandoned dashboard reads while queued behind state writers.
                // Unix clients can half-close, and mutations must run to completion.
                let watch_disconnect = named_pipe
                    && req.method.eq_ignore_ascii_case("GET")
                    && matches!(req.path.as_str(), "/live" | "/api/node/telemetry");
                let request = dispatch_ipc(&ctx, req);
                tokio::pin!(request);
                let data = tokio::select! {
                    biased;
                    next = lines.get_mut().fill_buf(), if watch_disconnect => {
                        match next {
                            // Leave pipelined input buffered for the next request.
                            Ok(bytes) if !bytes.is_empty() => request.await,
                            _ => return,
                        }
                    }
                    data = &mut request => data,
                };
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
        if let Err(e) = wr.write_all(out.as_bytes()).await {
            crate::observe::ipc_error(&e, false);
            break;
        }
        let _ = wr.flush().await;
    }
}

#[tokio::test]
async fn cached_snapshot_finishes_before_a_later_writer() {
    use crate::regression::{test_api, TestDir};
    let dir = TestDir::new();
    let ctx = test_api(dir.boot());
    let first = ctx.state.write().await;
    let read = read_snapshot(&ctx, NodeState::build_node_telemetry_json);
    tokio::pin!(read);
    assert!(futures_util::poll!(&mut read).is_pending());
    let later = ctx.state.write();
    tokio::pin!(later);
    assert!(futures_util::poll!(&mut later).is_pending());
    drop(first);
    assert!(futures_util::poll!(&mut read).is_ready());
    assert!(futures_util::poll!(&mut later).is_ready());
}

#[tokio::test]
async fn disconnected_dashboard_polls_leave_the_state_queue() {
    use crate::regression::{test_api, TestDir};
    use tokio::io::AsyncWriteExt;
    let dir = TestDir::new();
    for named_pipe in [false, true] {
        let ctx = test_api(dir.boot());
        let guard = ctx.state.write().await;
        let mut pending = Vec::new();
        for path in ["/live", "/api/node/telemetry"]
            .into_iter()
            .cycle()
            .take(12)
        {
            let (mut client, server) = tokio::io::duplex(1024);
            let line = format!("{{\"method\":\"GET\",\"path\":\"{path}\"}}\n");
            client.write_all(line.as_bytes()).await.unwrap();
            let mut session = Box::pin(handle_ipc_stream(server, ctx.clone(), named_pipe));
            assert!(futures_util::poll!(&mut session).is_pending());
            drop(client);
            pending.push(session);
        }
        let mut remaining = Vec::new();
        for mut session in pending {
            if futures_util::poll!(&mut session).is_pending() {
                remaining.push(session);
            }
        }
        let pending = remaining;
        assert_eq!(pending.len(), if named_pipe { 0 } else { 12 });
        let start = Instant::now();
        drop(guard);
        futures_util::future::join_all(pending).await;
        let latency = ctx.latency.snapshot();
        eprintln!(
            "named_pipe={named_pipe} drain={:?} live={} telemetry={}",
            start.elapsed(),
            latency["live"]["count"],
            latency["telemetry"]["count"]
        );
        for route in ["live", "telemetry"] {
            assert_eq!(latency[route]["count"], if named_pipe { 0 } else { 6 });
        }
    }
}

#[tokio::test]
async fn disconnected_history_releases_permit_while_waiting_for_state() {
    use crate::regression::{test_api, TestDir};
    use tokio::io::AsyncWriteExt;
    let dir = TestDir::new();
    let ctx = test_api(dir.boot());
    let held = ctx.state.write().await;
    let (mut client, server) = tokio::io::duplex(1024);
    client
        .write_all(b"{\"method\":\"GET\",\"path\":\"/history?hours=168\"}\n")
        .await
        .unwrap();
    let mut session = Box::pin(handle_ipc_stream(server, ctx.clone(), true));
    assert!(futures_util::poll!(&mut session).is_pending());
    assert_eq!(ctx.history_workers.available_permits(), 1);
    drop(client);
    assert!(futures_util::poll!(&mut session).is_ready());
    assert_eq!(ctx.history_workers.available_permits(), 2);
    drop(held);
}

#[tokio::test]
async fn dashboard_pipe_preserves_pipelined_requests() {
    use crate::regression::{test_api, TestDir};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let dir = TestDir::new();
    let ctx = test_api(dir.boot());
    let (mut client, server) = tokio::io::duplex(1024);
    let task = tokio::spawn(handle_ipc_stream(server, ctx, true));
    client
        .write_all(
            concat!(
                "{\"method\":\"GET\",\"path\":\"/history?hours=168\"}\n",
                "{\"method\":\"GET\",\"path\":\"/live\"}\n",
                "{\"method\":\"GET\",\"path\":\"/api/node/telemetry\"}\n"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let mut lines = BufReader::new(client).lines();
    let line = lines.next_line().await.unwrap().unwrap();
    assert!(serde_json::from_str::<Value>(&line).unwrap()["data"]["series"].is_array());
    for key in ["codex", "process"] {
        let line = lines.next_line().await.unwrap().unwrap();
        let response: Value = serde_json::from_str(&line).unwrap();
        assert!(response["data"][key].is_object());
    }
    drop(lines);
    task.await.unwrap();
}

// Live, history, diagnostics and one local command can arrive in the same
// scheduler turn. Keep instances available even before connect() is polled.
#[cfg(windows)]
const PIPE_LISTENERS: usize = 4;

#[cfg(windows)]
pub async fn serve_ipc(ctx: ApiCtx, endpoint: String) {
    use futures_util::stream::FuturesUnordered;
    use tokio::net::windows::named_pipe::ServerOptions;
    let mut shutdown = ctx.shutdown.clone();
    let mut sessions = tokio::task::JoinSet::new();
    let mut listeners = FuturesUnordered::new();
    let mut first = true;
    let mut retry = None;
    loop {
        while listeners.len() < PIPE_LISTENERS && retry.is_none() {
            let result = ServerOptions::new()
                .first_pipe_instance(first)
                .create(&endpoint);
            match result {
                Ok(server) => {
                    first = false;
                    listeners.push(async move {
                        server.connect().await?;
                        Ok::<_, std::io::Error>(server)
                    });
                }
                Err(e) => {
                    crate::observe::ipc_error(&e, true);
                    eprintln!("[quota-node] named pipe bind warning on {endpoint}: {e}");
                    retry = Some(tokio::time::Instant::now() + std::time::Duration::from_secs(2));
                }
            }
        }
        tokio::select! {
            _ = shutdown.wait_for(|&stop| stop) => break,
            // A failed replenishment must not pause existing listeners.
            _ = async { tokio::time::sleep_until(retry.unwrap()).await }, if retry.is_some() => {
                retry = None;
            }
            Some(result) = listeners.next(), if !listeners.is_empty() => {
                match result {
                    Ok(server) => {
                        sessions.spawn(handle_ipc_stream(server, ctx.clone(), true));
                    }
                    Err(e) => crate::observe::ipc_error(&e, false),
                }
            }
        }
        while sessions.try_join_next().is_some() {}
    }
    sessions.shutdown().await;
}

#[cfg(windows)]
#[tokio::test]
async fn pipe_burst_can_open_before_accept_loop_resumes() {
    use crate::regression::{test_api, TestDir};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::windows::named_pipe::ClientOptions;
    let dir = TestDir::new();
    let mut ctx = test_api(dir.boot());
    let (stop, shutdown) = tokio::sync::watch::channel(false);
    ctx.shutdown = shutdown;
    let name = format!(r"\\.\pipe\quota-test-burst-{}", std::process::id());
    // Reproduce the old one-listener failure without touching the live pipe.
    {
        let _one = tokio::net::windows::named_pipe::ServerOptions::new()
            .first_pipe_instance(true)
            .create(&name)
            .unwrap();
        let _client = ClientOptions::new().open(&name).unwrap();
        assert_eq!(
            ClientOptions::new().open(&name).unwrap_err().raw_os_error(),
            Some(231)
        );
    }
    let mut server = Box::pin(serve_ipc(ctx, name.clone()));
    assert!(futures_util::poll!(&mut server).is_pending());
    let task = tokio::spawn(server);
    // This test uses a single runtime thread. No yield between opens.
    for _ in 0..2 {
        let clients: Vec<_> = (0..4)
            .map(|_| ClientOptions::new().open(&name).unwrap())
            .collect();
        for mut client in clients {
            client
                .write_all(b"{\"method\":\"GET\",\"path\":\"/live\"}\n")
                .await
                .unwrap();
            let mut response = String::new();
            BufReader::new(client)
                .read_line(&mut response)
                .await
                .unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(&response).unwrap()["ok"],
                true
            );
        }
    }
    stop.send(true).unwrap();
    task.await.unwrap();
    assert!(ClientOptions::new().open(&name).is_err());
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
            crate::observe::ipc_error(&e, false);
            eprintln!("[quota-node] unix socket bind warning on {endpoint}: {e}");
            return;
        }
    };
    let listener = match private_socket(listener, &path) {
        Ok(listener) => listener,
        Err(e) => {
            crate::observe::ipc_error(&e, false);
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
                sessions.spawn(handle_ipc_stream(stream, ctx.clone(), false));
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
async fn pace_window_config_persists_and_updates_telemetry_and_live() {
    let dir = crate::regression::TestDir::new();
    let mut ctx = crate::regression::test_api(dir.boot());
    ctx.config_path = dir.0.join("node.toml");
    let legacy: crate::config::NodeConfig = toml::from_str("anchor_lease_sec = 100.0").unwrap();
    assert_eq!(legacy.pace_window_sec, 300);

    let request = |method: &str, path: &str, body| {
        dispatch_ipc(
            &ctx,
            IpcRequest {
                method: method.into(),
                path: path.into(),
                body,
            },
        )
    };
    for (body, expected) in [
        (json!({"pace_window_sec": 60}), 60),
        (json!({"anchor_lease_sec": 90}), 60),
        (json!({"pace_window_sec": 0}), 30),
        (json!({"pace_window_sec": 86401}), 86400),
    ] {
        let updated = request("PUT", "/api/node/config", Some(body)).await;
        assert_eq!(updated["node"]["pace_window_sec"], expected);
        let saved = crate::config::load_or_create_config(&ctx.config_path).unwrap();
        assert_eq!(saved.pace_window_sec, expected);
        let telemetry = request("GET", "/api/node/telemetry", None).await;
        assert_eq!(telemetry["node"]["pace_window_sec"], expected);
        let live = request("GET", "/live", None).await;
        assert_eq!(live["pace_window_sec"], expected);
    }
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
async fn history_query_parity() {
    use crate::regression::{test_api, TestDir};
    let dir = TestDir::new();
    let ctx = test_api(dir.boot());
    let ipc = |path: &str| {
        dispatch_ipc(
            &ctx,
            IpcRequest {
                method: "GET".into(),
                path: path.into(),
                body: None,
            },
        )
    };
    for (path, hours) in [
        ("/history", 24.),
        ("/history?otherhours=1&hours=168", 168.),
        ("/history?hours=%30", 0.),
    ] {
        let (status, Json(http)) = get_history(State(ctx.clone()), path.parse().unwrap()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(http["hours"], hours);
        assert_eq!(ipc(path).await["hours"], hours);
    }
    for value in ["invalid", "NaN", "inf", "-1", "", "%2D1", "1&hours=2"] {
        let path = format!("/history?hours={value}");
        let (status, Json(body)) = get_history(State(ctx.clone()), path.parse().unwrap()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["ok"], false);
        assert_eq!(ipc(&path).await, body);
    }
    assert_eq!(ipc("/historyfoo?hours=6").await["ok"], false);
}

#[cfg(test)]
#[tokio::test]
async fn sparkline_history_preserves_series_and_credits_over_http_and_ipc() {
    use crate::codec::PoolCode;
    use crate::regression::{reading, test_api, TestDir};

    let dir = TestDir::new();
    let mut st = dir.boot();
    let now = now_unix().floor();
    for (age, rem) in [(300., 10.), (200., 0.)] {
        let mut a = reading(PoolCode::Codex, now - age, rem);
        a.reset_ts_sec = now as i64 + 3600;
        a.credits = Some(42.);
        assert!(st.record_anchor(a, false, true));
    }
    st.record_local_debit(now - 120., PoolCode::Codex, "gpt-5", 1000, 10., 700);
    assert!(st.record_anchor(reading(PoolCode::Gemini, now - 60., 80.), false, true));
    let rev = st.codex_state_rev;
    let ctx = test_api(st);
    for (path, sparkline) in [
        ("/history?hours=6", false),
        ("/history?hours=6&sparkline_only=1", true),
        ("/history?otherhours=1&hours=6&sparkline_only=%31", true),
        ("/history?sparkline_only=true&hours=6", true),
        ("/history?hours=6&sparkline_only=false", false),
    ] {
        let query = path.parse().unwrap();
        let (status, Json(http)) = get_history(State(ctx.clone()), query).await;
        assert_eq!(status, StatusCode::OK);
        let ipc = dispatch_ipc(
            &ctx,
            IpcRequest {
                method: "GET".into(),
                path: path.into(),
                body: None,
            },
        )
        .await;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let (mut client, server) = tokio::io::duplex(1024);
        let worker = tokio::spawn(handle_ipc_stream(server, ctx.clone(), true));
        let request = json!({"method":"GET","path":path}).to_string() + "\n";
        client.write_all(request.as_bytes()).await.unwrap();
        let mut lines = BufReader::new(client).lines();
        let mut response: Value =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(response["ok"], true);
        drop(lines);
        worker.await.unwrap();
        for actual in [http, ipc, response["data"].take()] {
            let mut expected = ctx
                .state
                .read()
                .await
                .history_snapshot(6., actual["t"].as_f64().unwrap())
                .build_history_json()
                .unwrap();
            assert!(expected["series"].as_array().unwrap().len() >= 2);
            assert_eq!(expected["codex_state_rev"], rev);
            let Json(live) = get_live(State(ctx.clone())).await;
            assert_ne!(live["daemon_gen"], 0);
            assert_eq!(actual["daemon_gen"], live["daemon_gen"]);
            assert_eq!(expected["codex_credits_mode"], true);
            assert_eq!(expected["codex_credits"], 42.);
            assert_eq!(expected["has_unlinked"], true);
            assert!(!expected["bucket_events"].as_array().unwrap().is_empty());
            assert!(!expected["recent_debits"].as_array().unwrap().is_empty());
            if sparkline {
                expected["bucket_events"] = json!([]);
                expected["recent_debits"] = json!([]);
                expected["has_unlinked"] = json!(false);
            }
            assert_eq!(actual, expected, "{path}");
        }
    }
}

#[cfg(test)]
#[tokio::test]
async fn history_reserves_capacity_before_waiting_for_state() {
    let dir = crate::regression::TestDir::new();
    let ctx = crate::regression::test_api(dir.boot());
    let writer = ctx.state.write().await;
    let request = history(&ctx, 1.0, false);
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
            get_history(State(ctx.clone()), "/history?hours=0".parse().unwrap()).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body["ok"], false);
        assert!(body["error"].as_str().unwrap().contains(expected), "{body}");
        let (mut client, server) = tokio::io::duplex(4096);
        let task = tokio::spawn(handle_ipc_stream(server, ctx.clone(), false));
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
        history(&ctx, 0.0, false).await.unwrap()["bucket_events"]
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
    assert!(history(&ctx, 1.0, false).await.is_ok());
    std::fs::remove_file(&path).unwrap();
    check_error(&ctx, &name).await;
}

#[cfg(test)]
#[tokio::test]
async fn node_observability_over_http_and_ipc() {
    use crate::{
        codec::PoolCode,
        regression::{reading, test_api, TestDir},
    };
    let dir = TestDir::new();
    let legacy: crate::config::NodeConfig = toml::from_str("anchor_lease_sec = 100.0").unwrap();
    assert!(!legacy.eco_qos);
    let mut st = dir.boot();
    st.config.cluster_psk = "secret-value-123".into();
    st.config.default_proxy = "socks5://private.proxy:1080".into();
    st.config.links.push(LinkConfig {
        endpoint: "private.peer:443".into(),
        peer_name: "private-peer".into(),
        remote_cmd: Some("private-command".into()),
        ..Default::default()
    });
    st.link_stats.insert(
        "link-1".into(),
        LinkLiveStats {
            last_error: Some(
                "private.peer:443 secret-value-123 /home/bob/file Bearer token123".into(),
            ),
            ..Default::default()
        },
    );
    st.store.metrics.last_io_error =
        Some(r"failed C:\Users\Alice\log socks5://private.proxy:1080".into());
    st.store.metrics.wal_path = r"C:\Users\Alice\wal.qlog".into();
    assert!(st.record_anchor(reading(PoolCode::Gemini, now_unix(), 70.), false, true));
    let mut ctx = test_api(st);
    ctx.config_path = dir.0.join("node.toml");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let root = format!("http://{}", listener.local_addr().unwrap());
    let router = build_router(ctx.clone());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let request = |ipc: bool, path: &'static str, body: Option<Value>| {
        let client = &client;
        let root = &root;
        let ctx = &ctx;
        async move {
            if ipc {
                dispatch_ipc(
                    ctx,
                    IpcRequest {
                        method: if body.is_some() { "PUT" } else { "GET" }.into(),
                        path: path.into(),
                        body,
                    },
                )
                .await
            } else {
                let url = format!("{root}{path}");
                let req = if let Some(value) = body {
                    client.put(url).json(&value)
                } else {
                    client.get(url)
                };
                req.send()
                    .await
                    .unwrap()
                    .error_for_status()
                    .unwrap()
                    .json::<Value>()
                    .await
                    .unwrap()
            }
        }
    };
    for ipc in [false, true] {
        let events = request(
            ipc,
            "/api/node/events?since_seq=0&limit=1&kind=%61nchor&pool=gemini",
            None,
        )
        .await;
        assert_eq!(events["count"], 1);
        assert_eq!(events["events"][0]["seq"], 1);
        assert_eq!(
            request(ipc, "/api/node/events?since_seq=1&pool=gemini", None).await["count"],
            0
        );
        for enabled in [true, false] {
            let reply = request(ipc, "/api/node/config", Some(json!({"eco_qos":enabled}))).await;
            assert_eq!(reply["node"]["eco_qos"], enabled);
            assert_eq!(reply["process"]["eco_qos_active"], enabled && cfg!(windows));
            assert_eq!(
                crate::config::load_or_create_config(&ctx.config_path)
                    .unwrap()
                    .eco_qos,
                enabled
            );
        }
        for path in [
            "/live",
            "/history",
            "/api/node/telemetry",
            "/api/node/diagnostics",
        ] {
            let reply = request(ipc, path, None).await;
            if path.starts_with("/api/") {
                assert_eq!(reply["process"]["pid"], std::process::id());
                assert!(reply["ipc_latency"]["live"]["count"].as_u64().unwrap() > 0);
            }
            if path.ends_with("diagnostics") {
                assert_eq!(reply["schema_version"], 1);
                assert_eq!(reply["recent_events"][0]["kind"], "anchor");
                assert_eq!(reply["links"]["total"], 1);
                assert!(reply["fitting"]["credits_ratio"]["status"].is_string());
                let serialized = reply.to_string();
                for forbidden in [
                    "cluster_psk",
                    "secret-value",
                    "default_proxy",
                    "socks5",
                    "private.proxy",
                    "private.peer",
                    "private-command",
                    "private-peer",
                    "Alice",
                    "bob",
                    "token123",
                    "endpoint",
                    "node_id",
                    "display_name",
                ] {
                    assert!(!serialized.contains(forbidden), "{forbidden}");
                }
            }
        }
    }
    for route in ["live", "history", "telemetry"] {
        assert_eq!(ctx.latency.snapshot()[route]["count"], 2);
    }
    server.abort();
    let _ = server.await;
}

#[cfg(test)]
#[tokio::test]
async fn mesh_edits_only_advance_probe_generation_on_probe_transition() {
    let dir = crate::regression::TestDir::new();
    let mut st = dir.boot();
    st.config.roles = vec![NodeRole::Ui];
    let mut ctx = crate::regression::test_api(st);
    ctx.config_path = dir.0.join("node.toml");
    ctx.probe_ready = tokio::sync::watch::channel(2).1;
    test_put_config(&ctx, json!({"default_proxy":"direct"})).await;
    assert_eq!(*ctx.mesh_generation.borrow(), 2);
    assert_eq!(*ctx.probe_generation.borrow(), 1);
    test_put_config(&ctx, json!({"roles":["ui","relay"]})).await;
    assert_eq!(*ctx.mesh_generation.borrow(), 3);
    assert_eq!(*ctx.probe_generation.borrow(), 1);
    test_put_config(&ctx, json!({"roles":["ui","relay","probe"]})).await;
    assert_eq!(*ctx.probe_generation.borrow(), 2);
}

#[cfg(test)]
#[tokio::test]
async fn reset_radar_http_and_ipc_contract() {
    for ipc in [false, true] {
        let dir = crate::regression::TestDir::new();
        let mut st = dir.boot();
        st.config.data_dir = dir.0.to_string_lossy().into_owned();
        st.reset_radar = Arc::new(crate::reset_radar::ResetRadarService::new(&st.config));
        let mut ctx = crate::regression::test_api(st);
        ctx.config_path = dir.0.join("node.toml");
        let (tx, rx) = mpsc::channel(1);
        ctx.radar_refresh_tx = tx;
        let (stop, shutdown) = tokio::sync::watch::channel(false);
        let worker = tokio::spawn(crate::reset_radar::run_reset_radar_loop(
            ctx.reset_radar.clone(),
            ctx.radar_config_generation.subscribe(),
            rx,
            shutdown,
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let root = format!("http://{}", listener.local_addr().unwrap());
        let router = build_router(ctx.clone());
        let mut server_stop = stop.subscribe();
        let server = tokio::spawn(async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(async move {
                    let _ = server_stop.changed().await;
                })
                .await
                .unwrap()
        });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let request = |method: &'static str, path: &'static str, body: Value| {
            let ctx = &ctx;
            let client = &client;
            let url = format!("{root}{path}");
            async move {
                if ipc {
                    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
                    let (mut connection, stream) = tokio::io::duplex(8192);
                    let task = tokio::spawn(handle_ipc_stream(stream, ctx.clone(), false));
                    let frame = json!({"method":method, "path":path, "body":body});
                    connection
                        .write_all(format!("{frame}\n").as_bytes())
                        .await
                        .unwrap();
                    connection.shutdown().await.unwrap();
                    let line = BufReader::new(connection)
                        .lines()
                        .next_line()
                        .await
                        .unwrap()
                        .unwrap();
                    task.await.unwrap();
                    let mut response: Value = serde_json::from_str(&line).unwrap();
                    return if response["ok"] == true {
                        response["data"].take()
                    } else {
                        response
                    };
                }
                client
                    .request(method.parse().unwrap(), url)
                    .json(&body)
                    .send()
                    .await
                    .unwrap()
                    .error_for_status()
                    .unwrap()
                    .json::<Value>()
                    .await
                    .unwrap()
            }
        };
        let radar = "/api/node/reset-radar";
        let refresh = "/api/node/reset-radar/refresh";
        assert_eq!(
            request("GET", "/live", Value::Null).await["reset_radar"]["mode"],
            "off"
        );
        assert_eq!(
            request("GET", radar, Value::Null).await["config"]["mode"],
            "off"
        );
        assert_eq!(
            request("POST", refresh, json!({})).await,
            json!({"ok":false,"error":"reset_radar is off"})
        );
        let notices = "/api/node/reset-radar/notices";
        let clear = "/api/node/reset-radar/notices/clear";
        let bad = json!({"pool":"bad"});
        if ipc {
            assert_eq!(request("POST", notices, bad).await["ok"], false);
        } else {
            let resp = client
                .post(format!("{root}{notices}"))
                .json(&bad)
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
            assert_eq!(resp.json::<Value>().await.unwrap()["ok"], false);
        }
        let t = chrono::Utc::now().timestamp();
        let body =
            json!({"pool":"CLAUDE","key":"manual:test","from":t,"to":t+600,"confidence":"95%"});
        let result = request("POST", notices, body.clone()).await;
        assert_eq!(result["manual_count"], 1);
        let n = &result["notice"];
        assert_eq!(n["origin"], "manual");
        assert_eq!(n.as_object().unwrap().len(), 18);
        assert!((n["confidence"].as_f64().unwrap() - 0.95).abs() < 1e-6);
        let live = &request("GET", "/live", Value::Null).await["reset_radar"];
        assert_eq!(live["healthy"], true);
        assert_eq!(live["stale"], false);
        assert_eq!(live["active_notices"][0], *n);
        assert_eq!(live["active_windows"][0], *n);
        assert_eq!(
            request("POST", "/api/node/reset-radar/ack", json!({"all":true})).await["unread_count"],
            0
        );
        let full = request("GET", radar, Value::Null).await;
        assert_eq!(full["active_notices"], json!([]));
        assert_eq!(full["active_windows"][0]["acknowledged"], true);
        assert_eq!(full["manual_count"], 1);
        assert_eq!(
            request(
                "DELETE",
                "/api/node/reset-radar/notices/manual%3Atest",
                Value::Null
            )
            .await["removed"],
            1
        );
        assert_eq!(request("POST", notices, body).await["unread_count"], 1);
        assert_eq!(
            request("POST", clear, json!({"pool":"codex","all":true})).await["removed"],
            0
        );
        assert_eq!(
            request("POST", clear, json!({"pool":"claude","all":true})).await,
            json!({"ok":true,"removed":1,"manual_count":0,"unread_count":0})
        );
        for bad in ["file://private", "javascript:alert(1)", "https://"] {
            assert_eq!(
                request(
                    "PUT",
                    "/api/node/config",
                    json!({"reset_radar":{"mode":"builtin","custom_feed_url":bad}})
                )
                .await["ok"],
                false
            );
            assert!(!ctx.config_path.exists());
        }
        let path = dir.0.join("private-watcher.json");
        std::fs::write(
            &path,
            r#"{"recent_alerts":[{"title":"Gemini preview","key":"a"}]}"#,
        )
        .unwrap();
        let patch = json!({"reset_radar":{"mode":"local_file","local_state_path":path,"custom_feed_url":"https://private.invalid/feed","auto_expire_hours":900,"poll_interval_sec":1}});
        request("PUT", "/api/node/config", patch).await;
        assert_eq!(*ctx.probe_generation.borrow(), 1);
        assert_eq!(*ctx.radar_config_generation.borrow(), 2);
        let saved = crate::config::load_or_create_config(&ctx.config_path).unwrap();
        assert_eq!(saved.reset_radar.auto_expire_hours, 168);
        assert_eq!(saved.reset_radar.poll_interval_sec, 60);
        assert_eq!(request("POST", refresh, json!({})).await["ok"], true);
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while ctx.reset_radar.live()["unread_count"] != 1 {
                tokio::task::yield_now().await
            }
        })
        .await
        .unwrap();
        let live = request("GET", "/live", Value::Null).await;
        assert_eq!(
            live["reset_radar"]["active_notices"][0]["title"],
            "Gemini preview"
        );
        let full = request("GET", radar, Value::Null).await;
        assert_eq!(full["mode"], "local_file");
        assert_eq!(full["unread_gemini"], 1);
        let diag = request("GET", "/api/node/diagnostics", Value::Null).await;
        assert_eq!(diag["reset_radar"]["unread_count"], 1);
        assert!(
            !diag.to_string().contains("private-watcher")
                && !diag.to_string().contains("private.invalid")
        );
        assert_eq!(
            request(
                "POST",
                "/api/node/reset-radar/ack",
                json!({"keys":[full["notices"][0]["key"]]})
            )
            .await,
            json!({"ok":true,"unread_count":0})
        );
        assert_eq!(
            request("GET", radar, Value::Null).await["notices"][0]["acknowledged"],
            true
        );
        stop.send_replace(true);
        worker.await.unwrap();
        server.await.unwrap();
    }
}
#[cfg(test)]
#[tokio::test]
async fn updater_local_contract() {
    for ipc in [true, false] {
        let dir = crate::regression::TestDir::new();
        let mut state = dir.boot();
        state.config.data_dir = dir.0.to_string_lossy().into_owned();
        let mut ctx = crate::regression::test_api(state);
        ctx.config_path = dir.0.join("node.toml");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let root = format!("http://{}", listener.local_addr().unwrap());
        let app = build_router(ctx.clone());
        let (stop, rx) = tokio::sync::oneshot::channel::<()>();
        let worker = tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async {
                    let _ = rx.await;
                })
                .await
                .unwrap()
        });
        let request = |op: &'static str, body: Value| {
            let path = format!("/api/node/update/{op}");
            let method = if op == "status" { "GET" } else { "POST" };
            let url = format!("{root}{path}");
            let ctx = ctx.clone();
            async move {
                if ipc {
                    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
                    let (mut client, server) = tokio::io::duplex(8192);
                    let task = tokio::spawn(handle_ipc_stream(server, ctx, false));
                    let frame = json!({"method":method,"path":path,"body":body});
                    client
                        .write_all(format!("{frame}\n").as_bytes())
                        .await
                        .unwrap();
                    client.shutdown().await.unwrap();
                    let line = BufReader::new(client)
                        .lines()
                        .next_line()
                        .await
                        .unwrap()
                        .unwrap();
                    task.await.unwrap();
                    let mut reply: Value = serde_json::from_str(&line).unwrap();
                    if reply["ok"] == true {
                        reply["data"].take()
                    } else {
                        reply
                    }
                } else {
                    reqwest::Client::builder()
                        .no_proxy()
                        .build()
                        .unwrap()
                        .request(method.parse().unwrap(), url)
                        .json(&body)
                        .send()
                        .await
                        .unwrap()
                        .error_for_status()
                        .unwrap()
                        .json::<Value>()
                        .await
                        .unwrap()
                }
            }
        };
        let initial = request("status", Value::Null).await;
        assert_eq!(initial["config"]["auto_check"], false);
        assert_eq!(initial["config"]["channel"], "stable");
        assert_eq!(initial["state"], "idle");
        assert_eq!(
            request("config", json!({"repo":"../bad"})).await["ok"],
            false
        );
        assert_eq!(
            request("config", json!({"mirror_base_url":"http://example.com"})).await["ok"],
            false
        );
        let saved = request(
            "config",
            json!({"channel":"beta","check_interval_hours":500,"skipped_version":"1.0.0"}),
        )
        .await;
        assert_eq!(saved["config"]["check_interval_hours"], 168);
        let cfg = crate::config::load_or_create_config(&ctx.config_path).unwrap();
        assert_eq!(json!(cfg.updater), saved["config"]);
        for op in ["download", "apply"] {
            assert_eq!(request(op, json!({})).await["ok"], false);
        }
        assert_eq!(request("cancel", json!({})).await["state"], "idle");
        if initial["pubkey_configured"] == false {
            let check = request("check", json!({})).await;
            assert_eq!(check["last_error"], "release_public_key_not_configured");
        }
        stop.send(()).unwrap();
        worker.await.unwrap();
    }
}
