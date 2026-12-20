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

- **OS Kernel FS Watcher + Adaptive Probes (`notify`)**  
  Watches local AI session logs via `ReadDirectoryChangesW` (Windows), `inotify` (Linux), and `FSEvents` (macOS) with incomplete-line JSONL buffering and pre-boot history protection. Outbound mesh dispatch is `tokio::sync::Notify` event-driven; lightweight background timers handle WAL flush (4s when dirty), link reconciliation (2s), and periodic official usage refreshes (120s idle / 25s active, subject to Anchor Lease deduplication).
- **Zero Open Local Ports by Default (OS-Native IPC)**  
  `desktop` ↔ `node` communicates over Windows Named Pipes (`\\.\pipe\quota-node-v1`) or Unix Domain Sockets (`0600`). Optional local HTTP (`--http-bind`) and LAN UDP (`lan_udp`) are disabled by default and only enabled when explicitly configured.
- **Compact Binary Wire Codec (`qwire v2`) + E2EE**  
  - Isolated per-link dictionary namespaces (`WireDeltaState`) for node & model IDs — prevents cross-machine ID collisions
  - Authoritative absolute anchor & debit values on wire (fresh or divergent peers always decode exact balances)
  - In-memory `(origin, incarnation, seq)` deduplication with a 128-packet window for each of four recent incarnations per origin. Self-contained UDP datagrams use `echo_seq`-correlated RTT
  - Micro-batch coalescing (`WIRE_MAGIC_BATCH`) over SSH stdio links + **ChaCha20-Poly1305** E2EE with **BLAKE3** KDF (random 256-bit hex PSK generated on first boot)
  - Monthly traffic projection & adaptive heartbeat backoff warnings (not a hard packet drop firewall)
- **Crash-Safe Append-Only WAL & Transactional Columnar Zstd Archival**  
  - Exclusive single-writer data-directory lock (`quota-node.lock`)
  - CRC32-framed binary WAL (`QWL2`) with monotonic `event_ordinal`, `sync_data()` durability, rollback on partial write, and automatic corrupt-tail truncation on startup
  - Lossless **Columnar v3 + Zstd Level 15** archive blocks (`.qblk.zst`) with strict decode validation and transactional WAL rewrite (zero duplicate counting across compaction/restart cycles)
- **Origin-Keyed CRDT Curve Fitting & Zero-Maintenance Models**  
  Per-origin sufficient statistics with a deterministic lexicographic merge and broadcasts after local calibration, damped Kaczmarz/RLS calibration with a Huber dirty-window gate, and rule-based short-name generation for unknown future models.
- **Architectural Micro-Depth UI (`zh` / `en` I18N)**  
  Windows 11 taskbar strip with upward flyout + 3-tab dashboard (`Quota` / `Mesh & Transfer` / `Engine & Storage`).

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

Use Rust 1.89 or later for the node. Stop the previous daemon and keep a copy of its data directory before upgrading. The new daemon holds an OS file lock for its lifetime. The lock file may remain after shutdown.

- A valid legacy `QWAL` is backed up as `wal.qlog.v1.bak` and atomically converted to `QWL2` in record order. The old format omitted the prefill share, so migration assigns 720 per mille. Invalid legacy records and conflicting backups stop startup.
- Legacy Columnar v2 snapshots could overlap each other and the unpruned WAL. The daemon reports and renames each to `*.qblk.zst.v2.bak`. It does not import these snapshots. If only snapshots survive, retain them for separate recovery.
- Empty WAL files are allowed. Short or unknown nonempty headers, failed tail repairs, and unreadable v3 archives stop startup. A partial final frame or bad final checksum is truncated and synced before appends resume.
- Compaction writes at most 250,000 debits per v3 block, verifies each synced file against its input before publication, then replaces the WAL. Unix builds sync the containing directories. The WAL retains dictionaries, complete anchor history, accepted curve updates and newer debits. Replay deduplicates archive/WAL overlap by ordinal. The next compaction includes only debits absent from the archives.
- New anchor and curve record types require 0.6.1. Restore the pre-upgrade copy if rolling back to an older binary.

### SSH stdio bridge

Run a daemon with local IPC enabled on the remote host. The SSH command below connects to that daemon using the same config. It starts no probes, listeners or storage writer of its own.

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
```

---

## Security Notes / 安全说明

- Credential files (`auth.json`, `.credentials.json`, cookies) are explicitly skipped by the file watcher.
- On first boot, `quota-node` generates a random 256-bit hex `cluster_psk` in `node.toml`. Copy the same `cluster_psk` to peer nodes joining your private mesh.
- Local IPC uses OS user-level isolation (Windows Named Pipe / Unix `0600` socket) with no default TCP listener and no wildcard CORS headers.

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
