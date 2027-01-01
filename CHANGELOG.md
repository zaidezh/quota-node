# Changelog

## v0.10.0

### Signed in-app updates

- Added Stable and Beta channels for GitHub Releases. Check manually in Settings or opt in to periodic checks. The updater makes no background requests with `auto_check = false`, the default. A small indicator in the top bar shows when an update is available.
- The updater verifies the release manifest with RFC 8032 Ed25519 and pinned public keys that can overlap during rotation. Downloads resume into staging. The updater checks the size and SHA-256 of the `.tar.zst` archive and each executable before installation.
- On Windows, the helper replaces the daemon and GPUI client with atomic file renames. It restores both backups if replacement fails or the new daemon fails its IPC health check within 15 seconds.

### Diagnostics and Flight Recorder

- Added `quota-observe` to the daemon and GPUI client. Both processes write rotating JSONL logs without blocking callers. Lock-free Flight Recorder rings retain recent events for incident snapshots.
- Export a Support Bundle `.zip` in one click, with three layers of redaction and a local fallback when the daemon is offline. Use `quota-node diagnostics` to inspect status, record an incident or export a bundle.

### Reset Forecast Radar and forecasting

- Set manual reset ranges (`window_start..window_end`) and confidence tiers with `quota-node radar`. Translucent chart bands show the range of possible reset times.
- Added separate window and trend projections, robust Huber-Ridge fitting and consistency checks between Gemini's 5-hour and 7-day estimates.

### Desktop and taskbar

- Kept chart lanes and KPI cards aligned down to the 1024 × 540 minimum window size. Cards adapt to the space available.
- The crosshair tracks the pointer 1:1 across lane gaps while the floating detail card trails it. Hysteresis on the Win32 taskbar's left-start anchor prevents brief layout changes from making the card jump right.

### Performance and resilience

- The daemon updates `/live` pace caches incrementally. Periodic WAL sync and compaction staging now run outside the state lock. Compaction appends the validated suffix written concurrently. Late Codex events replay from a sealed prefix.
- History requests (`/history`) merge in bounded batches and stop cooperatively when clients disconnect. Four pre-created Windows named pipe listeners absorb simultaneous dashboard requests.
- GPUI prepares history curves off the UI thread and defers calendar conversion until a fader tick is activated.

## v0.9.0

### Windows desktop

- Added the native GPUI console with a collapsible sidebar, custom titlebar, reorderable quota lanes, aligned KPIs, dual time faders and GPU cursor fallback. Fluid mode targets refresh rates up to 200 Hz on suitable hardware.
- Added a Rust Win32 taskbar with UI Automation placement, liquid and T3 eco styles, tray controls and an optional floating display. The legacy Tauri client remains available.
- Added ten searchable settings groups, diagnostics, runtime telemetry and a local Windows bundle installer. Logon startup is opt-in.
- Added demand-based frame scheduling, bounded presentation retry delays and device-loss suspension. Taskbar provider replacement runs on one MTA worker.

### Daemon

- Added opt-in Reset Forecast Radar with built-in feeds and local-file mode. Fresh installations and configurations missing the radar section default to Off.
- Added Codex credit-to-percentage calibration, archive compaction controls, process metrics and diagnostic reporting. Low sustained rates below the reporting floor now use consistent ETA and pace calculations.

### Upgrade and rollback

Stop both clients and the daemon before replacing binaries. Back up the full daemon data directory including `node.toml`, WAL, archives and calibration data. On Windows also save `%LOCALAPPDATA%\QuotaNode` and `%LOCALAPPDATA%\QuotaBar` if present. Include any custom data directory.

Legacy Tauri settings without a visual style default to the card. GPUI stores separate preferences and reads legacy display names and model aliases. Earlier GPUI files without lane order use Codex, Gemini, Claude. Unknown and duplicate lane IDs are skipped. An omitted quota view now selects buckets. An explicit overlay choice is preserved.

To roll back, stop the new processes, restore the matching pre-upgrade data and settings, then reinstall the previous binaries. Keep the newer data separately if you need changes made after upgrading. v0.8.0 cannot read QWL3 record types 7 and 8 or Columnar v5 blocks.

## v0.8.1

Improved Codex rollover convergence, added credits mode and a configurable pace window, and updated persistence for relay TTL metadata.

## v0.8.0

Added adaptive Windows taskbar modes, enhanced tray controls, unlinked cloud usage buckets and improvements to Codex and Claude usage tracking.
