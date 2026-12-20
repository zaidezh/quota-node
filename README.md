# quota-node

A lightweight, decentralized, zero-polling AI quota telemetry node (**100% Rust**) paired with a Windows 11 native taskbar monitor and 3-tab mesh dashboard (**Tauri v2 · Rust + React/TypeScript**).

> 去中心化、零轮询、零默认监听端口的跨平台 AI 配额遥测节点（**纯 Rust 引擎**）+ Windows 11 原生任务栏内联监控与三页控制台（**Tauri v2 · Rust + React/TS**）。

---

## Architecture / 架构概览

```text
quota-node/
├── node/      # 100% pure Rust headless telemetry daemon, mesh router & columnar archiver
└── desktop/   # Tauri v2 desktop app (Rust Win32 Deskband + Named Pipe IPC + React/TS UI)
```

### Core Capabilities / 核心特性

- **Zero-Polling OS Kernel Watchers (`notify`)**  
  Uses `ReadDirectoryChangesW` (Windows), `inotify` (Linux), and `FSEvents` (macOS). Zero CPU and zero disk I/O when idle; never blocks laptop sleep.
- **Zero Open Local Ports by Default (OS-Native IPC)**  
  `desktop` ↔ `node` communicates over Windows Named Pipes (`\\.\pipe\quota-node-v1`) or Unix Domain Sockets (`0600`). Local HTTP (`--http-bind`) and LAN UDP (`lan_udp`) are strictly opt-in / on-demand.
- **Predictive Residual Wire Codec (`qwire`) + E2EE**  
  - Dynamic `u16` string interning dictionary (0-byte model/node names in steady state)
  - Delta timestamps + ZigZag LEB128 varints + deterministic fixed-point (`i64` micro-bp) predictive residual encoding coupled to the online Prefill+Decode curve fitter
  - Micro-batch coalescing (`WIRE_MAGIC_BATCH`) to amortize transport/encryption headers over metered internet links
  - Application-layer **ChaCha20-Poly1305** E2EE with **BLAKE3** KDF (auto-generated random 256-bit PSK on first boot)
- **Decentralized Unified Peer Mesh**  
  Every machine runs the same binary with composable roles (`probe`, `ui`, `backup`, `relay`) across arbitrary topologies (star, P2P, multi-hop cascade) with loop-free `(origin, seq, ttl)` + Version Vector deduplication, Anchor Lease deduplication, `LinkDigest` inter-node transfer gossip (`Node A ⇄ Node B`), and per-link transports (`ssh_stdio`, `lan_udp`, `wss`, `tcp_e2ee`) with `system` / `direct` / manual `socks5://` & `http://` proxy support.
- **Zero Write-Amplification Storage**  
  Hot state stays 100% in RAM (~4–9 MB RSS). Irreversible events append sequentially to a binary WAL (`wal.qlog`) and rotate into **Columnar v2 + Zstd Level 15** archive blocks (`.qblk.zst`, ~20× lossless compression vs JSON).
- **Online CRDT Consensus Fitting & Zero-Maintenance Models**  
  Commutative/associative additive sufficient statistics merge cleanly across offline partitions; damped Kaczmarz/RLS calibration with a Huber dirty-window gate isolates unlinked cloud usage and auto-discovers unknown future models with zero manual configuration.
- **Calm Architectural Micro-Depth UI (`zh` / `en` I18N)**  
  Windows 11 taskbar strip with upward flyout + 3-tab dashboard (`Quota` / `Mesh & Transfer` / `Engine & Storage`) designed around Dark Cockpit human factors, OKLCH luminance elevation, and high Data-Ink density.

---

## Quick Start / 快速构建

### 1. Build & Run the Rust Node (`node/`)

```bash
cd node
cargo test
cargo build --release
./target/release/quota-node
```

Headless SSH peer / backup relay mode (zero open ports on remote server):

```bash
./quota-node --stdio-peer
```

Optional local HTTP debug server (disabled by default):

```bash
./quota-node --http-bind 127.0.0.1:3174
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

- Credential files (`auth.json`, `.credentials.json`, cookies) are explicitly skipped and never read by the probe watcher.
- On first startup, `quota-node` generates a random 256-bit hex `cluster_psk` in `node.toml`. Copy the same `cluster_psk` to peer nodes joining your private mesh.
- Local IPC uses OS user-level isolation (Named Pipe / `0600` Unix socket) with no TCP listener and no wildcard CORS surface.

---

## Roadmap

- Native P2P QUIC hole-punching transport (`iroh`)
- macOS Menu Bar & Linux System Tray frontends

---

## License

Dual-licensed under either of:

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT License ([LICENSE-MIT](LICENSE-MIT))

at your option.
