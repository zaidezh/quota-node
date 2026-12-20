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
            "--stdio-peer" | "--stdio-relay" => {
                stdio_peer_mode = true;
                i += 1;
            }
            _ => i += 1,
        }
    }

    let mut cfg = load_or_create_config(&cfg_path);
    if let Some(hb) = http_bind_override {
        cfg.api_bind = hb;
    }
    let now_u = now_unix();
    let store = AppendOnlyStore::open(&cfg.data_path(), now_u);
    let mut node_state = NodeState::new(cfg.clone(), store, now_u);

    // 1. Replay append-only WAL & compressed columnar Zstd archives in strict chronological order!
    let (mut wal_debits, mut wal_anchors) = node_state.store.replay_all(&mut node_state.interner);
    wal_anchors.sort_by(|a, b| a.ts_sec.partial_cmp(&b.ts_sec).unwrap_or(std::cmp::Ordering::Equal));
    wal_debits.sort_by_key(|d| d.ts_ds);
    let mut ai = 0usize;
    let mut di = 0usize;
    while ai < wal_anchors.len() || di < wal_debits.len() {
        let take_anchor = match (wal_anchors.get(ai), wal_debits.get(di)) {
            (Some(a), Some(d)) => a.ts_sec <= (d.ts_ds as f64 / 10.0),
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (None, None) => break,
        };
        if take_anchor {
            let a = wal_anchors[ai].clone();
            ai += 1;
            node_state.record_anchor(a, false);
        } else {
            let d = wal_debits[di].clone();
            di += 1;
            let m = node_state.interner.model_name(d.model_id);
            let o = node_state.interner.node_name(d.origin_id);
            let is_loc = o == node_state.config.node_id;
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
    // Discard WAL re-staging produced during replay so replay never duplicates records on disk!
    node_state.store.clear_staged();

    let shared = Arc::new(RwLock::new(node_state));
    let (force_tx, force_rx) = mpsc::channel::<()>(8);
    let (relay_tx, _) = broadcast::channel::<(String, crate::codec::MeshEnvelope)>(256);

    // 3. Background Append-Only WAL Flusher (flushes small batched appends every 4s ONLY when dirty!)
    {
        let st = shared.clone();
        tokio::spawn(async move {
            let mut iv = tokio::time::interval(Duration::from_secs(4));
            loop {
                iv.tick().await;
                let mut g = st.write().await;
                let _ = g.store.flush_wal();
            }
        });
    }

    // 4. OS Kernel Zero-Polling Probe Loop (active when Probe role enabled)
    if cfg.has_role(NodeRole::Probe) {
        let st = shared.clone();
        tokio::spawn(async move {
            run_probe_loop(st, force_rx).await;
        });
    }

    // 5. Decentralized Mesh Supervisor
    {
        let st = shared.clone();
        let rtx = relay_tx.clone();
        tokio::spawn(async move {
            run_mesh_supervisor(st, rtx).await;
        });
    }

    if stdio_peer_mode {
        // Headless SSH stdio peer/relay mode (zero open ports!)
        run_stdio_peer_loop(shared.clone(), relay_tx).await;
        let mut g = shared.write().await;
        let _ = g.store.flush_wal();
        return;
    }

    // 6. Local OS-Native Zero-Port IPC Server (Windows Named Pipe / Unix Domain Socket)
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

    // Optional local HTTP server ONLY when explicitly enabled in config or --http-bind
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
