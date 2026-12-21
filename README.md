# quota-node

A lightweight, decentralized, event-driven AI quota telemetry node (**100% Rust**) paired with a Windows 11 native taskbar monitor and 3-tab mesh dashboard (**Tauri v2 · Rust + React/TypeScript**).

> 去中心化、事件驱动、零默认监听端口的跨平台 AI 配额遥测节点（**纯 Rust 引擎**）+ Windows 11 原生任务栏内联监控与三页控制台（**Tauri v2 · Rust + React/TS**）。

---

## Architecture / 架构概览

```text
quota-node/
├── node/      # 100% pure Rust headless telemetry daemon, mesh router & columnar archiver
└── desktop/   # Tauri v2 desktop app (Rust Win32 Deskband + Named Pipe IPC + React/TS UI)
```

### Core Capabilities / 核心特性

- **Session probes and rolling usage**
  - The probe registers filesystem watches with `notify` and starts at EOF for files present at startup or reactivation. Newly discovered files and replacements start at byte zero. Only records timestamped at or after activation and at most two seconds ahead of the local clock can change the live model, flight or usage. Windows uses volume and file indices from an open handle. Unix uses device and inode.
  - Watch roots and mesh links are reconciled every two seconds. Every 12 seconds the probe also scans existing roots recursively for missed files and size changes. A full notification queue, watcher error or rescan request triggers an immediate sweep. Active files get additional checks. The optional AGY usage probe targets 120 seconds idle and 25 seconds active, subject to the anchor lease. Mesh dispatch uses `tokio::sync::Notify`.
  - Minute counters track calls and burn for 1, 6 and 24 hours. Boundary minutes use the stored decisecond timestamps. The display cache keeps the newest 6,000 debits by timestamp. History queries merge this cache with the unarchived WAL and overlapping archive blocks by event ordinal. Two workers serve history requests. Each returns the newest 80 debits and up to 120,000 bucket events. The response includes `event_limit` and sets `truncated` when the cap excludes matching events. Unreadable blocks and unavailable workers produce explicit errors.
- **Local IPC & Optional Direct LAN Mesh**
  - The daemon uses a Windows named pipe or a Unix domain socket (required mode `0600`). The desktop client targets Windows. HTTP requires `api_bind` or `--http-bind`. Dedicated E2EE-only WebSocket mesh listening (without exposing any HTTP API routes) requires `mesh_ws_bind`. UDP listening requires `udp_bind` or an enabled `lan_udp` link.
- **Binary mesh protocol (`qwire v2`)**
  - Link-local dictionaries resolve node and model names. Anchors and debits carry absolute values. Each anchor covers only earlier wire deciseconds. Within one decisecond, a later reset takes priority, followed by lower remaining quota and then the lexicographically greater origin name. Reconnects preserve the identity and remaining relay hops of the winning anchor. Flight snapshots and link digests each allow up to 64 entries. Receivers reject trailing bytes. Stream peers must send their own identity and finish the local dictionary write within one 10-second deadline. Invalid stream batches close the connection. A bad UDP frame discards the rest of that datagram.
  - Each origin has a 128-sequence deduplication window for each of four recent incarnations. Flight snapshots and heartbeat liveness share a separate version check. Each upgraded sender persists its increasing boot number in `incarnation`. Upgrade senders together because older senders generated random boot numbers that cannot be ordered reliably across restarts.
  - Native SSH stdio links carry authenticated QWIRE frames and support micro-batches. Native mesh packets use ChaCha20-Poly1305 with a BLAKE3-derived key from the cluster PSK. Relays with the PSK can read and forward messages. A persistent UTC monthly traffic ledger (`traffic_ledger.json`) drives a 4-tier adaptive watchdog (`Normal` / `Coalesce` / `Throttled` / `Hard Cap` with an 8 KiB byte token bucket) across SSH stdio and WebSocket links for links with `monthly_cap_mb > 0`.
- **WAL and columnar archives**
  - A daemon holds the exclusive `quota-node.lock` for its lifetime. The dirty WAL is flushed with `sync_data()` on a four-second timer. On Ctrl+C the daemon stops accepting observations, cancels archive staging and allows up to three seconds for workers and HTTP requests to drain. It waits for worker termination and staged file cleanup before the final WAL flush. A crash can lose buffered observations. A failed flush or directory sync after WAL replacement stops ingestion and causes the daemon to exit.
  - `QWL3` frames contain a little-endian 32-bit length, CRC32 of the length bytes, CRC32 of the body and the body (up to 4 MiB). Replay orders events by ordinal.
  - Zstd level 15 blocks use Columnar v3 for unversioned data and v4 when remote debit versions are present.
- **Per-origin fitting**
  - A cumulative curve covers earlier debits from that origin through its envelope version. Later debits contribute separately. Curve updates carry the calibration weight, value and provenance. The decoded envelope timestamp identifies the last calibrated window so an accompanying anchor cannot train it twice. At the same frontier, an anchor origin's calibration takes priority over estimates derived by other nodes.
  - Official validation measures predicted burn against the server drop before calibration. Validation skips the interval if an active model already incorporated its closing target. Model-level validation requires at least 95% of the interval's equivalent tokens. Verification requires three local solo windows with a mean relative error of at most 25% over the latest three. Per-pool coverage divides the sum of predictions capped at each accepted drop by the total drop across accepted, rejected and pure-cloud windows. The separate step residual measures the runtime estimate against the token estimate.
  - Local calibration uses a damped projection and a dirty-window threshold. QWIRE v2 encodes a nonnegative calibration frontier `t` in deciseconds. Authoritative curves use `t` and provisional curves use `-t - 1`. Delta encoding uses the signed wire value. Older receivers can read the step statistics and treat the negative frontier as stale.
- **Architectural Micro-Depth UI (`zh` / `en` I18N)**  
  Windows 11 taskbar strip with customizable subscription/model aliases, upward flyout, and 3-tab dashboard (`Quota` with 120Hz cylindrical-projection dual-ruler time faders & ultra-fine stacked model buckets / `Mesh & Transfer` / `Engine & Storage`).

---

## Quick Start / 快速构建

### 1. Build & Run the Rust Node (`node/`)

```bash
cd node
cargo test
cargo build --release
./target/release/quota-node
```

### Upgrading storage to 0.6.1

Stop the old daemon and back up the entire data directory. The lock file may remain after shutdown.

- The daemon validates `QWAL` and `QWL2` before replacing them with `QWL3`. Original bytes are retained in `wal.qlog.v1.bak` or `wal.qlog.v2.bak`. A conflicting backup blocks migration.
- Older writers reserved model IDs 1–8 and local node ID 1. Keep the original node identity during migration. `QWAL` redefinitions apply in stream order, and missing prefill shares default to 720 per mille. Unresolved references and conflicting modern definitions stop startup. Old records lack sender versions, so historical curve overlap cannot be reconstructed exactly.
- Empty WALs are allowed. Unknown or short file headers, invalid lengths, checksum mismatches in complete frames and failed repairs stop startup. Recovery checks incomplete tails for later valid frames. It truncates and syncs an incomplete `QWL3` tail or omits an incomplete `QWL2` tail during conversion. The older format has no length checksum.
- Legacy Columnar v2 snapshots may overlap. The daemon quarantines them as `*.qblk.zst.v2.bak` and does not import them. Retain snapshot-only data for separate recovery. Unreadable v3 or v4 archives stop startup.
- Compaction stages, syncs and reads back blocks of up to 250,000 debits outside the state write lock. Under the lock it publishes verified blocks and rewrites the WAL with dictionaries, anchors, accepted curves and remaining debits. Matching archive/WAL records replay once by ordinal. Compaction keeps all anchors from the latest 14 days. It thins older runs of identical polls while retaining hourly samples, calibration and debit boundaries, changes in gauge metadata, and the latest reading and highest source version for each origin and pool. Unix builds sync containing directories. Windows builds sync file contents only.
- Rolling back requires the pre-upgrade backup. Older binaries cannot read `QWL3` or Columnar v4.

Round 3 verification ran on Windows with Rust 1.94.1. Unix-specific code paths, including directory synchronization and socket permissions, were not exercised on a Unix host. The post-rename failure test uses fault injection.

### SSH stdio bridge

Run a daemon with local IPC enabled on the remote host. The SSH command below connects to that daemon using the same config. It starts no probes, listeners or storage writer of its own. The bridge closes a session if its stdout queue stays full for one second and allows 300 ms for pending output to drain on exit.

```bash
./quota-node --stdio-peer
```

Optional flags:

```bash
./quota-node --config /path/to/node.toml --data-dir /path/to/data --http-bind 127.0.0.1:3174
```

### Example `node.toml`

On first start (only when `node.toml` does not exist), `quota-node` generates a default config with a random 256-bit `cluster_psk`. Malformed existing configs are **never** overwritten.

```toml
node_id = "workstation-01"
display_name = "workstation-01"
roles = ["probe", "ui", "backup", "relay"]
ipc_endpoint = "\\\\.\\pipe\\quota-node-v1"
api_bind = ""
udp_bind = ""
legacy_udp_bind = ""
cluster_psk = "<64-hex-char-random-key>"
anchor_lease_sec = 120.0
default_proxy = "system"
peer_sync_mode = "low_bw"

[[links]]
id = "link-relay-01"
peer_name = "relay-vps-01"
transport = "ssh_stdio"
endpoint = "relay-vps"
remote_cmd = "/usr/local/bin/quota-node --stdio-peer"
proxy = "default"
profile = "low_bw"
enabled = true
send_topics = ["flights", "debits", "anchors", "curves"]
recv_topics = ["flights", "debits", "anchors", "curves"]
relay_forward = true
monthly_cap_mb = 50.0
coalesce_ms = 300
```

### 2. Build the Desktop Taskbar App (`desktop/`, Windows 11)

Requires Rust toolchain, Node.js 20+, and WebView2 Runtime.

```bash
cd desktop
npm ci
npm run build
npx tauri build --no-bundle
# Or build directly with Cargo (must include custom-protocol to embed dist/):
# cd src-tauri && cargo build --release --features custom-protocol
```

> **Packaging note (Windows 11):** Keep `deskband11lib.dll` (generated alongside `quota-bar.exe` in `desktop/src-tauri/target/release/`) in the **same directory** as `quota-bar.exe` when copying to another Windows machine; otherwise the taskbar Deskband host cannot initialize.

---

## Security Notes / 安全说明

- Credential files (`auth.json`, `.credentials.json`, cookies) are explicitly skipped by the file watcher.
- On first boot, `quota-node` generates a random 256-bit hex `cluster_psk` in `node.toml`. Copy the same `cluster_psk` to peer nodes joining your private mesh.
- Local IPC uses a Windows named pipe or a Unix socket (the listener closes if setting mode `0600` fails) with no default TCP listener and no wildcard CORS headers.

---

## Roadmap

- Durable offline history catch-up sync (`HistoryBatchZstd` checkpoints)
- Native P2P QUIC hole-punching transport (`iroh`)
- Multi-account profile isolation & macOS/Linux tray frontends

---

## License

Dual-licensed under either of:

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT License ([LICENSE-MIT](LICENSE-MIT))

at your option.
