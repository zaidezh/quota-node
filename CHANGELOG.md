# Changelog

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
