# quota-node

[![CI](https://github.com/zaidezh/quota-node/actions/workflows/ci.yml/badge.svg)](https://github.com/zaidezh/quota-node/actions/workflows/ci.yml)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](#license)

**Continuous AI quota telemetry, three-way burn reconciliation, and task endurance monitoring — a Rust daemon with a native GPUI console and a legacy Tauri v2 client.**

> 面向重度多智能体 / 多设备开发者的 **实时连续 AI 配额遥测、未知消耗三方对账、任务续航建议与 Windows 11 原生任务栏监控套件**（Rust 引擎 + GPUI 原生桌面端，保留 Tauri v2 兼容客户端）。

---

## Why quota-node?

Official AI subscription dashboards typically report coarse integer percentages (`80% → 79% → 78%`), hide concurrent multi-device usage, and never warn you when an unmonitored background agent or cloud job is silently draining your weekly pool.

`quota-node` uses three independent signals to estimate consumption and project remaining runtime.

1. **Event-Driven Local Token Telemetry** — Zero-polling filesystem watchers (`notify`) tail local Codex / Antigravity session logs in real time with `0` default open ports.
2. **Official Anchor Calibration & Out-of-Sample Validation** — Turns coarse official balance steps into continuous `0.01%`-resolution estimates and validates every prediction *strictly out-of-sample* before updating per-model burn coefficients ($\kappa$).
3. **Three-Way Financial Reconciliation (`Local + Peers vs. Official`)** — Automatically detects and isolates **unlinked cloud or background-agent burn** that never passed through local probes, preventing model fitting pollution and alerting you immediately.
4. **Endurance & Concurrency Advisor** — Projects remaining runtime (`ETA`) vs. reset countdown with live concurrency trim / headroom badges right inside the dashboard and Windows 11 taskbar.

```mermaid
flowchart LR
  A["Local Session Logs<br/>(Codex / Antigravity)"] --> D["quota-node (Rust)<br/>Continuous Estimator &<br/>Online OOS Calibrator"]
  B["Linked Peer Nodes<br/>(LAN UDP / SSH stdio / WSS)"] --> D
  C["Official Balance Anchors<br/>(Lease-Deduplicated)"] --> D
  D --> E["Three-Way Reconciliation<br/>Local + Peer vs. Official"]
  E --> F["Windows 11 Taskbar &<br/>GPUI console or legacy Tauri UI"]
  E --> G["WAL + Columnar Zstd-15<br/>Archive History"]
```

---

## Supported Subscriptions & Platforms

| Target | Telemetry Source | Weekly Pool | 5h Short Window | Unlinked Burn Detection |
| --- | --- | :---: | :---: | :---: |
| **OpenAI Codex (Pro / Plus)** | Local `rollout-*.jsonl` + official `rate_limits` (`primary`/`secondary`) | Yes | Yes (when present) | Yes |
| **Google Antigravity (Gemini)** | Local session logs + official `agy usage --json` | Yes | Yes | Yes |
| **Google Antigravity (Claude 3P)** | Local session logs + official `agy usage --json` | Yes | Yes | Yes |
| **Multi-Device Mesh** | Windows / Linux / macOS headless `quota-node` peers | Shared | Shared | Fleet-wide |

---

## What's new in v0.10.0

- **Signed updates.** Check GitHub Releases in Settings, choose Stable or Beta and resume interrupted downloads. Automatic checks are off by default. On Windows, a failed IPC health check restores the previous daemon and GPUI client.
- **Flight Recorder.** Inspect recent incidents or export a redacted Support Bundle from Settings. `quota-node diagnostics export` also works when the daemon is offline.
- **Reset forecasts.** Use `quota-node radar` to mark a reset window and its confidence. Compare the shaded range with separate window and trend projections.
- **Smoother charts.** The crosshair stays with the pointer across lane gaps. History preparation runs off the UI thread, and the daemon spends less time holding the state lock during WAL writes.

See the [changelog](CHANGELOG.md#v0100) for details and the [updater guide](node/UPDATER.md) for CLI commands and key rotation.

## Install v0.10.0

Download the assets from [GitHub Releases](https://github.com/zaidezh/quota-node/releases/tag/v0.10.0). For a manual upgrade, stop the clients and daemon and back up the configuration and data directories before replacing binaries.

### Verify the download

`SHA256SUMS.txt` lists both update archives, the Windows ZIP, the manifest and its signature. Compare the SHA-256 of your download with the matching entry. On Windows, use `Get-FileHash .\quota-node-v0.10.0-windows-x86_64.zip -Algorithm SHA256`.

The Ed25519 signature covers `quota-node-release.json`, which authenticates the `.tar.zst` archives and their executables. The Windows ZIP is checksummed separately. The in-app updater verifies the signature and hashes automatically. For manual verification, use a trusted copy of `quota-node` with the pinned release key, then compare the archive's size and SHA-256 with its entry in `assets`.

```sh
quota-node update verify --manifest quota-node-release.json --sig quota-node-release.json.sig
```

### Windows 11 x64

Extract `quota-node-v0.10.0-windows-x86_64.zip`. Keep `install-windows.ps1`, `quota-node.exe` and `quota-gpui.exe` together.

From PowerShell in the extracted folder, preview and install the default GPUI client with the [Windows installer](scripts/install-windows.ps1).

```powershell
.\install-windows.ps1 -NonInteractive -DryRun
.\install-windows.ps1 -NonInteractive
```

The installer copies local files and leaves programs stopped. Add `-AutoStart` to register logon startup. A fresh installation leaves Radar off. Upgrades preserve the existing radar configuration unless you select `-EnableResetRadar` or `-ResetRadarLocalFile` with an absolute path.

GPUI-only installation disables the current user's legacy `LOS-QuotaBar` logon task and stops Quota Bar in the current session, even without `-AutoStart`. Use `-DryRun` to preview this migration.

Start `quota-node.exe` from `%LOCALAPPDATA%\QuotaNode\bin`, then start `quota-gpui.exe` from the same directory. For portable use, run the daemon and client directly from the extracted directory. The daemon uses the local named pipe `\\.\pipe\quota-node-v1` by default.

### Linux x86_64

Download and verify `quota-node-v0.10.0-linux-x86_64.tar.zst`. Use GNU tar with Zstandard support to extract the headless daemon on a glibc-based system.

```sh
tar --zstd -xf quota-node-v0.10.0-linux-x86_64.tar.zst
./quota-node
```

---

## Live Fleet Footprint & Measured Telemetry

Historical measurements from the legacy client on a 3-node deployment (Windows workstation + Windows laptop + Linux VPS relay):

| Metric | Measured Value | Notes |
| --- | --- | --- |
| **Daemon RAM (`quota-node`)** | `~21 MB` RSS | Event-driven watchers, 6,000-row RAM cache + WAL |
| **Taskbar UI RAM (`quota-bar`)** | `~40 MB` RSS | Tauri v2 + direct zero-flash `deskband11lib` host & system tray |
| **Linux Static Binary** | `4.3 MB` | Stripped LTO `x86_64-unknown-linux-musl` (`static-pie`) |
| **Default Listening Ports** | `0` | OS Named Pipe / `0600` Unix Domain Socket only |
| **Gemini OOS Validation (188 windows)** | `MAE 0.099%` (`bias +0.039%`) | Honest `drifted` badge when upstream `-1.00%` reservation holds/refunds oscillate |
| **Unlinked Background CLI Detection** | `2.754%` exact match | Caught 4 unmonitored CLI Opus calls (`34.71% → 31.96%`) to the exact second via official reconciliation |

> **Honest Accuracy Policy**: `quota-node` separates **official out-of-sample anchor error** (`OOS MAE`, `Bias`, `Relative Error`, `Coverage %`, `Rejected / Drops`) from internal step-runtime residuals. Models only earn `Verified` after at least **3 solo windows (`>= 95%` token purity)** with recent mean relative OOS error `<= 25%` — never from unverified priors or 80/20 error cancellation.

---

## Build from Source

### 1. Rust Telemetry Node (`node/`)

```bash
cd node
cargo test
cargo build --release
./target/release/quota-node
```

### 2. Native Windows console (`desktop-gpui/`)

Use the x64 MSVC toolchain with Rust 1.101.0. See the [GPUI build guide](desktop-gpui/README.md) for prerequisites and verification.

```powershell
cd desktop-gpui
cargo test --locked
cargo build --release --locked
```

### 3. Legacy Windows 11 desktop app (`desktop/`)

Requires Rust toolchain, Node.js 20+, and Microsoft Edge WebView2 Runtime.

```bash
cd desktop
npm ci
npm test
npm run build
cd src-tauri
cargo test
cargo build --release --locked --features custom-protocol
```

The release build requires `desktop/dist/index.html` and `custom-protocol` to embed the frontend. Only use `QUOTA_BAR_ALLOW_DEV_RELEASE=1` for local profiling with a running Vite server. Never distribute that development build.

Place `deskband11lib.dll` alongside `desktop/src-tauri/target/release/quota-bar.exe`.

---

## Configuration & Multi-Device Mesh

On first launch (only when `node.toml` does not exist), `quota-node` generates a config with a random 256-bit `cluster_psk`. Malformed existing configs are **never** overwritten.

```toml
node_id = "workstation-01"
display_name = "workstation-01"
roles = ["probe", "ui", "backup", "relay"]
ipc_endpoint = "\\\\.\\pipe\\quota-node-v1"
api_bind = ""
udp_bind = ""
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

CLI flags:

```bash
./quota-node --config /path/to/node.toml --data-dir /path/to/data --http-bind 127.0.0.1:3174
./quota-node --stdio-peer   # SSH stdio bridge attaching to the host's running daemon over local IPC
```

---

<details>
<summary><strong>Deep Technical Reference: Protocol (`qwire v2`), Storage (`QWL3` / Columnar v5), Calibration & Upgrade Guide</strong></summary>

### Repository Layout

```text
quota-node/
├── node/      # Pure Rust headless telemetry daemon, mesh router & columnar archiver
├── desktop-gpui/  # GPUI console, Win32 shell integration and renderer patches
├── scripts/       # Windows bundle installer
└── desktop/       # Tauri v2 desktop app (Win32 Deskband + Named Pipe IPC + React/TS UI)
```

### Session Probes, Rolling Usage & Archive-Backed History

- The probe registers kernel filesystem watches with `notify` and starts at EOF for files present at startup or reactivation. Newly discovered files and replacements start at byte zero. Only records timestamped at or after activation and at most two seconds ahead of the local clock can change live flights or usage. Windows identifies files by volume + file index from an open handle; Unix uses device + inode.
- Watch roots and mesh links are reconciled every 2 seconds, with a 12-second recursive sweep for missed files and size changes. The optional AGY usage probe targets 120s idle / 25s active, subject to the distributed anchor lease.
- Minute counters track exact 1h, 6h, and 24h calls and burn. History queries merge the 6,000-row RAM cache with uncompacted WAL rows and matching `.qblk.zst` archive blocks by event ordinal outside the global state write lock (2 bounded worker permits, returning up to 80 recent debits and 120,000 bucket events with explicit `event_limit` and `truncated` metadata, and surfacing unreadable block errors explicitly).

### Binary Mesh Protocol (`qwire v2`) & Order-Independent Convergence

- Link-local dictionaries resolve node and model names. Anchors and debits carry absolute values.
- **Unified half-open `[start, end)` bounds**: balance coverage (`ts < anchor_ds`), calibration windows, and delayed unlinked-burn adjustments all share `[start, end)`. Within one decisecond, competing anchors resolve by total order `(ts_ds, reset_ts_sec, Reverse(rem_ubp), origin_node)` so reordered peers converge identically before and after compaction.
- Native mesh packets use ChaCha20-Poly1305 with a BLAKE3-derived key from `cluster_psk`. Each origin maintains a 128-sequence dedup window across 4 recent monotonic boot `incarnation`s.
- A persistent UTC monthly traffic ledger (`traffic_ledger.json`) drives a 4-tier adaptive watchdog (`Normal` / `Coalesce` / `Throttled` / `Hard Cap` with an 8 KiB byte token bucket) across SSH stdio and WebSocket links with `monthly_cap_mb > 0`.

### WAL (`QWL3`) & Columnar Zstd-15 Archives

- Exclusive `quota-node.lock` per data directory; dirty WAL flushes via `sync_data()` every 4 seconds and cleanly drains archive staging on shutdown.
- `QWL3` frames contain little-endian 32-bit length, CRC32 of length, CRC32 of body, and body (up to 4 MiB, including WAL record types 7/8 for persisted debit `relay_ttl` and durable TTL upgrades). Replay orders events by ordinal.
- Zstd level-15 blocks encode Columnar v3 (unversioned), v4 (versioned without relay TTL), or v5 (versioned with persisted debit `relay_ttl`), with a backward-compatible reader across v3/v4/v5; blocks are staged, synced, and verified by readback before publishing. Compaction retains all admitted Codex votes verbatim (guaranteeing lossless arrival-order convergence for rollover and credits state machines across live state, compaction, and restart) while keeping each AGY pool's latest 14 days and thinning older idle Gemini/Claude poll runs, preserving hourly samples, calibration/debit boundaries, metadata changes, and per-origin version floors.

### Online Calibration & Out-of-Sample Validation

- Official validation scores frozen predicted burn against the official drop *before* any projection, skipping windows where an active model already incorporated the closing target via a peer curve.
- Solo verification requires `>= 95%` token purity across `>= 3` windows with recent mean relative OOS error `<= 25%`. Calibrated models cap mid-band positive cloud residuals (`> 0.15%`) and limit single-window $\kappa$ updates to `±10%`.
- Per-pool coverage divides capped predictions across accepted windows by total official drops across accepted, rejected, and pure-cloud windows.

### Upgrading Legacy Storage (`<= 0.5.x`)

Stop the old daemon and back up the entire data directory before upgrading:
- `quota-node` validates `QWAL` / `QWL2` before converting to `QWL3` (retaining `wal.qlog.v1.bak` / `wal.qlog.v2.bak`) and quarantines legacy Columnar v2 snapshots as `*.qblk.zst.v2.bak`.
- Existing `v0.8.0` binaries can still read Columnar v3/v4 archives, but cannot read newly introduced `QWL3` record types 7/8 or Columnar v5 blocks (written once persisted debit `relay_ttl` metadata is present); rolling back requires the pre-upgrade backup.

</details>

---

## Security & Privacy

- By default the daemon uses local IPC. Configuring mesh links or network listeners changes which systems can exchange data. Enabling built-in Reset Forecast Radar makes outbound requests to the selected sources.
- Credential files (`auth.json`, `.credentials.json`, browser cookies) are **never read or stored**.
- Every mesh link encrypts frames end-to-end with `ChaCha20-Poly1305` keyed via `BLAKE3` from your own `cluster_psk`.

---

## License

Original quota-node code is dual-licensed under either of the following licenses.

- **MIT License** ([LICENSE-MIT](LICENSE-MIT))
- **Apache License, Version 2.0** ([LICENSE-APACHE](LICENSE-APACHE))

Choose either license for the original code. Third-party components retain their own licenses.

The vendored GPUI 0.3.0 patches from Zed Industries in [gpui_platform_windows](desktop-gpui/patches/gpui_platform_windows/LICENSE-APACHE) and [gpui_renderer_d3d11](desktop-gpui/patches/gpui_renderer_d3d11/LICENSE-APACHE) are Apache-2.0. Local changes cover cursor ownership, frame scheduling, presentation and graphics recovery. Preserve the upstream licenses, modification notices and embedded MIT shader attributions when redistributing. See [third-party notices](THIRD_PARTY_NOTICES.md).
