mod api;
mod codec;
mod compaction;
mod config;
mod credits_ratio;
mod diagnostics;
mod diagnostics_cli;
mod fitting;
mod local_cli;
mod mesh;
mod observe;
mod update_cli;
mod updater;
use quota_observe::flight::Metric;
mod pace;
mod probe;
mod process_telemetry;
mod radar_cli;
#[cfg(test)]
mod regression;
mod reset_radar;
mod robust_fit;
mod state;
mod storage;

use crate::api::{build_mesh_ws_router, build_router, serve_ipc, ApiCtx};
use crate::config::{default_config_path, load_or_create_config};
use crate::mesh::{bridge_stdio, run_mesh_supervisor};
use crate::probe::run_probe_loop;
use crate::state::NodeState;
use crate::storage::AppendOnlyStore;
use std::net::{SocketAddr, ToSocketAddrs};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{broadcast, mpsc, watch, RwLock};
use tokio::task::JoinSet;

fn now_unix() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn resolve_bind(name: &str, bind: &str) -> Result<Vec<SocketAddr>, String> {
    if bind.is_empty() {
        return Ok(Vec::new());
    }
    let addresses: Vec<_> = bind
        .to_socket_addrs()
        .map_err(|e| format!("failed to resolve {name}: {e}"))?
        .collect();
    if addresses.is_empty() {
        return Err(format!("{name} resolved to no addresses"));
    }
    Ok(addresses)
}

fn validate_binds(api: &str, mesh: &str) -> Result<(Vec<SocketAddr>, Vec<SocketAddr>), String> {
    let (api, mesh) = (api.trim(), mesh.trim());
    let conflict =
        "api_bind and mesh_ws_bind must use distinct addresses to isolate HTTP API routes";
    if !api.is_empty() && api == mesh {
        return Err(conflict.into());
    }
    let api = resolve_bind("api_bind", api)?;
    let mesh = resolve_bind("mesh_ws_bind", mesh)?;
    if api.iter().any(|addr| mesh.contains(addr)) {
        return Err(conflict.into());
    }
    // Bind the checked addresses directly so a second lookup cannot change them.
    Ok((api, mesh))
}

#[cfg(test)]
#[test]
fn reject_conflicting_listener_addresses() {
    assert!(validate_binds(" [::1]:3174 ", "[::1]:3174").is_err());
    assert!(validate_binds("[0:0:0:0:0:0:0:1]:3174", "[::1]:3174").is_err());
    assert!(validate_binds("same", " same ").is_err());
    assert!(validate_binds("[::1]:3174", "[::1]:3175").is_ok());
    assert!(validate_binds("", "  ").is_ok());
    assert!(validate_binds("[::1]:3174", " ").is_ok());
}

#[test]
fn reject_listener_aliases_and_unresolvable_binds() {
    let loopback = SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, 3174)).to_string();
    assert!(validate_binds("localhost:3174", &loopback)
        .unwrap_err()
        .contains("distinct"));
    assert!(validate_binds("localhost:3175", &loopback).is_ok());
    assert!(validate_binds("invalid", "").is_err());
    assert!(validate_binds("", "invalid").is_err());
}

fn wal_interval() -> tokio::time::Interval {
    let mut interval = tokio::time::interval(Duration::from_secs(4));
    // One pass covers the entire pending prefix and prunes to the current
    // time. Replaying missed ticks would only queue more state writers.
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    interval
}

#[tokio::test(start_paused = true)]
async fn wal_does_not_replay_missed_writer_ticks() {
    let mut interval = wal_interval();
    let start = interval.tick().await;
    tokio::time::advance(Duration::from_secs(43)).await;
    interval.tick().await;
    assert_eq!(interval.tick().await - start, Duration::from_secs(44));
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
    let args: Vec<String> = std::env::args().collect();
    if matches!(
        args.get(1).map(String::as_str),
        Some("radar" | "diagnostics" | "update")
    ) {
        let result = if args[1] == "update" {
            update_cli::run(&args[2..]).await
        } else if args[1] == "radar" {
            radar_cli::run(&args[2..]).await
        } else {
            diagnostics_cli::run(&args[2..]).await
        };
        if let Err(e) = result {
            eprintln!("{e}");
            return std::process::ExitCode::FAILURE;
        }
        return std::process::ExitCode::SUCCESS;
    }
    observe::init();
    let mut cfg_path = default_config_path();
    let mut stdio_peer_mode = false;
    let mut http_bind_override: Option<String> = None;
    let mut data_dir_override: Option<String> = None;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--config" if i + 1 < args.len() => {
                cfg_path = PathBuf::from(&args[i + 1]);
                i += 2;
            }
            "--http-bind" if i + 1 < args.len() => {
                http_bind_override = Some(args[i + 1].clone());
                i += 2;
            }
            "--data-dir" if i + 1 < args.len() => {
                data_dir_override = Some(args[i + 1].clone());
                i += 2;
            }
            "--stdio-peer" | "--stdio-relay" => {
                stdio_peer_mode = true;
                i += 1;
            }
            _ => i += 1,
        }
    }

    // P0-03: Strict config loading — never overwrite a malformed node.toml!
    let mut cfg = match if stdio_peer_mode {
        std::fs::read_to_string(&cfg_path)
            .map_err(|e| format!("cannot read daemon config: {e}"))
            .and_then(|raw| toml::from_str(&raw).map_err(|e| e.to_string()))
    } else {
        load_or_create_config(&cfg_path)
    } {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[quota-node] FATAL: {e}");
            observe::fatal(2);
        }
    };
    if let Some(hb) = http_bind_override {
        cfg.api_bind = hb;
    }
    if let Some(dd) = data_dir_override {
        cfg.data_dir = dd;
    }

    if stdio_peer_mode {
        if let Err(e) = bridge_stdio(&cfg.ipc_endpoint).await {
            eprintln!("[quota-node] stdio bridge requires a running IPC daemon: {e}");
            observe::fatal(3);
        }
        return std::process::ExitCode::SUCCESS;
    }
    observe::set_stage(1);
    cfg.api_bind = cfg.api_bind.trim().to_owned();
    cfg.mesh_ws_bind = cfg.mesh_ws_bind.trim().to_owned();
    let (api_addrs, mesh_addrs) =
        validate_binds(&cfg.api_bind, &cfg.mesh_ws_bind).unwrap_or_else(|e| {
            eprintln!("[quota-node] FATAL: {e}");
            observe::fatal(2);
        });
    let now_u = now_unix();
    let store = AppendOnlyStore::open(&cfg.data_path(), now_u, true).unwrap_or_else(|e| {
        eprintln!("[quota-node] FATAL: cannot open or lock data directory: {e}");
        observe::fatal(3);
    });
    let mut node_state = NodeState::new(cfg.clone(), store, now_u);
    if let Err(e) = node_state.recover() {
        eprintln!("[quota-node] FATAL: storage recovery failed: {e}");
        observe::fatal(4);
    }

    let process = Arc::new(process_telemetry::ProcessMonitor::default());
    if cfg.eco_qos {
        if let Err(e) = process.set_eco(true) {
            observe::warning("node.eco_unavailable");
            eprintln!("[quota-node] EcoQoS unavailable: {e}");
            node_state.event(
                "warning",
                None,
                "runtime",
                "EcoQoS unavailable",
                serde_json::json!({}),
            );
        }
    }
    let reset_radar = node_state.reset_radar.clone();
    let shared = Arc::new(RwLock::new(node_state));
    let (mesh_generation, mesh_rx) = watch::channel(1u64);
    let (probe_generation, probe_rx) = tokio::sync::watch::channel(1u64);
    let (radar_config_generation, radar_config_rx) = watch::channel(1u64);
    let (ready_tx, mut probe_ready) = tokio::sync::watch::channel(0u64);
    let (force_tx, force_rx) = mpsc::channel::<()>(8);
    let (relay_tx, _) = broadcast::channel::<(String, crate::codec::MeshEnvelope)>(256);

    let (shutdown_tx, shutdown) = watch::channel(false);
    let mut workers = JoinSet::new();
    workers.spawn(until_shutdown(
        shutdown.clone(),
        observe::monitor(process.clone()),
    ));

    let (radar_refresh_tx, radar_refresh_rx) = mpsc::channel(1);
    workers.spawn(reset_radar::run_reset_radar_loop(
        reset_radar.clone(),
        radar_config_rx,
        radar_refresh_rx,
        shutdown.clone(),
    ));
    workers.spawn(until_shutdown(
        shutdown.clone(),
        compaction::run(shared.clone()),
    ));

    // Background Append-Only WAL Flusher (durable sync_data only when dirty!)
    {
        let st = shared.clone();
        workers.spawn(until_shutdown(shutdown.clone(), async move {
            let gate = st.read().await.compactions.wal_gate.clone();
            let mut iv = wal_interval();
            let mut last_save = std::time::Instant::now();
            loop {
                iv.tick().await;
                let permit = gate.clone().lock_owned().await;
                let waiting = std::time::Instant::now();
                let mut g = st.write().await;
                let held = std::time::Instant::now();
                observe::timing(Metric::LockWait, waiting);
                if g.shutting_down {
                    return;
                }
                let now = now_unix();
                g.prune_rates(now);
                g.refresh_budgets(now);
                if last_save.elapsed() >= Duration::from_secs(60) {
                    last_save = std::time::Instant::now();
                    if let Err(e) = g.flush_traffic() {
                        observe::warning("storage.ledger_error");
                        eprintln!("[quota-node] traffic ledger save failed: {e}");
                    }
                }
                let batch = g.store.wal_batch(permit);
                drop(g);
                observe::timing(Metric::LockHold, held);
                // No await between capture and dispatch. The blocking worker
                // owns the gate through publication even on shutdown cancellation.
                let flushed = match batch {
                    Ok(Some(batch)) => {
                        let state = st.clone();
                        tokio::task::spawn_blocking(move || batch.flush(&state))
                            .await
                            .unwrap_or_else(|e| Err(std::io::Error::other(e)))
                    }
                    Ok(None) => Ok(0),
                    Err(e) => Err(e),
                };
                if let Err(e) = flushed {
                    eprintln!("[quota-node] FATAL: persistence stopped: {e}");
                    observe::fatal(5);
                }
            }
        }));
    }

    workers.spawn(until_shutdown(
        shutdown.clone(),
        run_probe_loop(shared.clone(), force_rx, probe_rx, ready_tx),
    ));

    if probe_ready.wait_for(|&v| v >= 1).await.is_err() {
        eprintln!("[quota-node] probe startup failed");
        observe::fatal(6);
    }

    workers.spawn(run_mesh_supervisor(
        mesh_rx,
        shared.clone(),
        relay_tx.clone(),
        shutdown.clone(),
    ));

    // Local OS-Native Zero-Port IPC Server (Windows Named Pipe / Unix Domain Socket)
    let api_bind = cfg.api_bind.clone();
    let mesh_ws_bind = cfg.mesh_ws_bind.clone();
    let ipc_endpoint = cfg.ipc_endpoint.clone();
    let updater = updater::Service::new(&cfg);
    workers.spawn(until_shutdown(
        shutdown.clone(),
        updater.clone().background(),
    ));
    let ctx = ApiCtx {
        updater: updater.clone(),
        reset_radar,
        radar_refresh_tx,
        config_writer: Default::default(),
        process,
        latency: Default::default(),
        history_workers: Arc::new(tokio::sync::Semaphore::new(2)),
        state: shared.clone(),
        shutdown: shutdown.clone(),
        config_path: cfg_path,
        mesh_generation,
        probe_generation,
        radar_config_generation,
        probe_ready,
        force_tx,
        relay_tx,
    };

    if !ipc_endpoint.is_empty() {
        workers.spawn(serve_ipc(ctx.clone(), ipc_endpoint.clone()));
    }

    eprintln!(
        "[quota-node v{}] node={} roles={:?} ipc={} http={} data={}",
        env!("CARGO_PKG_VERSION"),
        cfg.node_id,
        cfg.roles,
        ipc_endpoint,
        if api_bind.is_empty() {
            "disabled"
        } else {
            &api_bind
        },
        cfg.data_dir
    );

    if !mesh_ws_bind.is_empty() {
        let ws_app = build_mesh_ws_router(ctx.clone());
        match tokio::net::TcpListener::bind(mesh_addrs.as_slice()).await {
            Ok(listener) => {
                eprintln!("[quota-node] direct E2EE mesh WS listening on {mesh_ws_bind}");
                workers.spawn(serve_http(listener, ws_app, shutdown.clone()));
            }
            Err(e) => {
                observe::warning("mesh.bind_error");
                eprintln!("[quota-node] WARN: failed to bind mesh_ws_bind {mesh_ws_bind}: {e}");
            }
        }
    }

    if !api_bind.is_empty() {
        let listener = tokio::net::TcpListener::bind(api_addrs.as_slice())
            .await
            .unwrap_or_else(|e| panic!("failed to bind {api_bind}: {e}"));
        let app = if listener
            .local_addr()
            .is_ok_and(|addr| addr.ip().is_loopback())
        {
            build_router(ctx)
        } else {
            api::base_router(ctx)
        };
        workers.spawn(serve_http(listener, app, shutdown));
    }
    observe::set_stage(2);
    tokio::select! {_=tokio::signal::ctrl_c()=>{},_=updater.shutdown.notified()=>{}}
    observe::set_stage(3);
    if let Err(e) = shutdown_and_flush(&shared, shutdown_tx, workers).await {
        eprintln!("[quota-node] FATAL: shutdown failed: {e}");
        observe::fatal(5);
    }
    observe::shutdown();
    std::process::ExitCode::SUCCESS
}

async fn until_shutdown(
    mut shutdown: watch::Receiver<bool>,
    worker: impl std::future::Future<Output = ()>,
) {
    tokio::select! {
        biased;
        _ = shutdown.wait_for(|&stop| stop) => {},
        _ = worker => {},
    }
}

async fn serve_http(
    listener: tokio::net::TcpListener,
    app: axum::Router,
    mut shutdown: watch::Receiver<bool>,
) {
    if let Err(e) = axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            let _ = shutdown.wait_for(|&stop| stop).await;
        })
        .await
    {
        observe::warning("api.server_error");
        eprintln!("[quota-node] HTTP server stopped: {e}");
    }
}

async fn shutdown_and_flush(
    state: &RwLock<NodeState>,
    shutdown_tx: watch::Sender<bool>,
    mut workers: JoinSet<()>,
) -> std::io::Result<()> {
    let compactions = {
        let mut g = state.write().await;
        g.shutting_down = true;
        g.compactions.cancel();
        shutdown_tx.send_replace(true);
        g.compactions.clone()
    };
    let drain = async {
        while let Some(result) = workers.join_next().await {
            if let Err(e) = result {
                observe::warning("node.worker_error");
                eprintln!("[quota-node] worker stopped: {e}");
            }
        }
    };
    if tokio::time::timeout(Duration::from_secs(3), drain)
        .await
        .is_err()
    {
        workers.shutdown().await;
    }
    compactions.wait_idle().await;
    let _permit = compactions.wal_gate.lock().await;
    let waiting = std::time::Instant::now();
    let mut g = state.write().await;
    let held = std::time::Instant::now();
    observe::timing(Metric::LockWait, waiting);
    let flush = g.store.flush_wal().and(g.flush_traffic());
    drop(g);
    observe::timing(Metric::LockHold, held);
    match (flush, compactions.check_cleanup()) {
        (Ok(_), cleanup) => cleanup,
        (Err(wal), Ok(())) => Err(wal),
        (Err(wal), Err(cleanup)) => Err(std::io::Error::new(
            wal.kind(),
            format!("final persistence flush failed: {wal}\n{cleanup}"),
        )),
    }
}
