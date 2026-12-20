mod api;
mod codec;
mod config;
mod fitting;
mod mesh;
mod probe;
#[cfg(test)]
mod regression;
mod state;
mod storage;

use crate::api::{build_router, serve_ipc, ApiCtx};
use crate::config::{default_config_path, load_or_create_config};
use crate::mesh::{bridge_stdio, run_mesh_supervisor};
use crate::probe::run_probe_loop;
use crate::state::NodeState;
use crate::storage::AppendOnlyStore;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{broadcast, mpsc, RwLock};

fn now_unix() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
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
            std::process::exit(2);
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
            std::process::exit(3);
        }
        return;
    }
    let now_u = now_unix();
    let store = AppendOnlyStore::open(&cfg.data_path(), now_u, true).unwrap_or_else(|e| {
        eprintln!("[quota-node] FATAL: cannot open or lock data directory: {e}");
        std::process::exit(3);
    });
    let mut node_state = NodeState::new(cfg.clone(), store, now_u);
    if let Err(e) = node_state.recover() {
        eprintln!("[quota-node] FATAL: storage recovery failed: {e}");
        std::process::exit(4);
    }

    let shared = Arc::new(RwLock::new(node_state));
    let (config_generation, config_rx) = tokio::sync::watch::channel(1u64);
    let (ready_tx, mut probe_ready) = tokio::sync::watch::channel(0u64);
    let (force_tx, force_rx) = mpsc::channel::<()>(8);
    let (relay_tx, _) = broadcast::channel::<(String, crate::codec::MeshEnvelope)>(256);

    // Background Append-Only WAL Flusher (durable sync_data only when dirty!)
    {
        let st = shared.clone();
        tokio::spawn(async move {
            let mut iv = tokio::time::interval(Duration::from_secs(4));
            loop {
                iv.tick().await;
                let mut g = st.write().await;
                g.prune_rates(now_unix());
                if let Err(e) = g.store.flush_wal() {
                    eprintln!("[quota-node] FATAL: persistence stopped: {e}");
                    std::process::exit(5);
                }
            }
        });
    }

    // OS Kernel FS Watcher Loop (active when Probe role enabled)
    {
        let st = shared.clone();
        tokio::spawn(async move {
            run_probe_loop(st, force_rx, config_rx, ready_tx).await;
        });
    }

    if probe_ready.wait_for(|&v| v >= 1).await.is_err() {
        eprintln!("[quota-node] probe startup failed");
        std::process::exit(6);
    }

    // Decentralized Mesh Supervisor
    {
        let st = shared.clone();
        let rtx = relay_tx.clone();
        tokio::spawn(async move {
            run_mesh_supervisor(st, rtx).await;
        });
    }

    // Local OS-Native Zero-Port IPC Server (Windows Named Pipe / Unix Domain Socket)
    let api_bind = cfg.api_bind.clone();
    let ipc_endpoint = cfg.ipc_endpoint.clone();
    let ctx = ApiCtx {
        state: shared.clone(),
        config_path: cfg_path,
        config_generation,
        probe_ready,
        force_tx,
        relay_tx,
    };

    if !ipc_endpoint.is_empty() {
        let ipc_ctx = ctx.clone();
        let ipc_ep = ipc_endpoint.clone();
        tokio::spawn(async move {
            serve_ipc(ipc_ctx, ipc_ep).await;
        });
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

    if !api_bind.is_empty() {
        let app = build_router(ctx);
        let listener = tokio::net::TcpListener::bind(&api_bind)
            .await
            .unwrap_or_else(|e| panic!("failed to bind {api_bind}: {e}"));
        let shutdown_st = shared.clone();
        axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = tokio::signal::ctrl_c().await;
                let mut g = shutdown_st.write().await;
                if let Err(e) = g.store.flush_wal() {
                    eprintln!("[quota-node] FATAL: final WAL flush failed: {e}");
                    std::process::exit(5);
                }
            })
            .await
            .ok();
    } else {
        let _ = tokio::signal::ctrl_c().await;
        let mut g = shared.write().await;
        if let Err(e) = g.store.flush_wal() {
            eprintln!("[quota-node] FATAL: final WAL flush failed: {e}");
            std::process::exit(5);
        }
    }
}
