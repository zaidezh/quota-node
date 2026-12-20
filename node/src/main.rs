mod api;
mod codec;
mod config;
mod fitting;
mod mesh;
mod probe;
mod state;
mod storage;

use crate::api::{build_router, serve_ipc, ApiCtx};
use crate::config::{default_config_path, load_or_create_config, NodeRole};
use crate::mesh::{run_mesh_supervisor, run_stdio_peer_loop};
use crate::probe::run_probe_loop;
use crate::state::NodeState;
use crate::storage::{AppendOnlyStore, WalEvent};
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
    let mut cfg = match load_or_create_config(&cfg_path) {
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

    let now_u = now_unix();
    // P1-14: Single-writer exclusive lock on data_dir (prevents daemon + --stdio-peer from corrupting same WAL!)
    let store = match AppendOnlyStore::open(&cfg.data_path(), now_u, true) {
        Ok(s) => s,
        Err(e) => {
            if stdio_peer_mode {
                // If daemon already owns data_dir, run ephemeral isolated peer store so SSH tunnel still works safely!
                let ephem = std::env::temp_dir().join(format!("quota-node-stdio-{}", std::process::id()));
                eprintln!(
                    "[quota-node] primary data_dir busy ({e}); using isolated stdio peer store at {}",
                    ephem.display()
                );
                AppendOnlyStore::open(&ephem, now_u, true).unwrap_or_else(|e2| {
                    eprintln!("[quota-node] FATAL: failed to open stdio store: {e2}");
                    std::process::exit(3);
                })
            } else {
                eprintln!("[quota-node] FATAL: data_dir lock failed ({e})");
                std::process::exit(3);
            }
        }
    };

    let mut node_state = NodeState::new(cfg.clone(), store, now_u);

    // P0-01 + P0-02 + P0-06 + P1-07: Replay unified CRC32-verified ordinal-ordered event stream
    // AND re-run online fitting on replayed debits so model parameters match across restarts!
    let ordered_events = node_state.store.replay_all_ordered(&mut node_state.interner);
    for ev in ordered_events {
        match ev {
            WalEvent::Anchor(a) => {
                node_state.record_anchor(a, false, false);
            }
            WalEvent::Debit(d) => {
                let m = node_state.interner.model_name(d.model_id);
                let o = node_state.interner.node_name(d.origin_id);
                let is_loc = o == node_state.config.node_id;
                node_state.fitter.observe_step_and_record_residual(
                    &o,
                    &m,
                    d.pool,
                    d.actual_ubp,
                    d.elapsed_ds,
                    d.prefill_share_permille as i64,
                );
                node_state.uncompacted_debits.push(d.clone());
                node_state.apply_debit_to_ram(
                    d.ts_ds as f64 / 10.0,
                    &o,
                    is_loc,
                    d.pool,
                    &m,
                    d.actual_ubp,
                    d.pred_ubp,
                    d.actual_ubp - d.pred_ubp,
                    d.equiv_out_tokens,
                    d.elapsed_ds as f64 / 10.0,
                );
            }
        }
    }
    node_state.store.clear_staged();

    let shared = Arc::new(RwLock::new(node_state));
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
                if let Err(e) = g.store.flush_wal() {
                    eprintln!("[quota-node] WAL flush error: {e}");
                }
            }
        });
    }

    // OS Kernel FS Watcher Loop (active when Probe role enabled)
    if cfg.has_role(NodeRole::Probe) {
        let st = shared.clone();
        tokio::spawn(async move {
            run_probe_loop(st, force_rx).await;
        });
    }

    // Decentralized Mesh Supervisor
    {
        let st = shared.clone();
        let rtx = relay_tx.clone();
        tokio::spawn(async move {
            run_mesh_supervisor(st, rtx).await;
        });
    }

    if stdio_peer_mode {
        run_stdio_peer_loop(shared.clone(), relay_tx).await;
        let mut g = shared.write().await;
        let _ = g.store.flush_wal();
        return;
    }

    // Local OS-Native Zero-Port IPC Server (Windows Named Pipe / Unix Domain Socket)
    let api_bind = cfg.api_bind.clone();
    let ipc_endpoint = cfg.ipc_endpoint.clone();
    let ctx = ApiCtx {
        state: shared.clone(),
        config_path: cfg_path,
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
        if api_bind.is_empty() { "disabled" } else { &api_bind },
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
                let _ = g.store.flush_wal();
            })
            .await
            .ok();
    } else {
        let _ = tokio::signal::ctrl_c().await;
        let mut g = shared.write().await;
        let _ = g.store.flush_wal();
    }
}
