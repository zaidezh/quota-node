# Quota Node GPUI 0.10.0

`quota-gpui.exe` is the native Windows 11 x64 client. Start `quota-node.exe` first. The client uses the local named pipe `\\.\pipe\quota-node-v1` to fetch live readings, history and telemetry and to submit management commands. It reconnects when the daemon returns.

## Build and verify

Install Rust 1.101.0 for x86_64-pc-windows-msvc, Visual Studio C++ Build Tools and the Windows SDK including the FXC shader compiler. From this directory run the following commands.

```powershell
cargo test --locked
cargo check --release --locked
cargo build --release --locked
```

With a populated Cargo cache, append `--offline`. The release executable is in `target\release` unless you override the target directory. The default test suite excludes the live daemon and interactive Explorer checks. It does not measure presentation rate or exercise a device reset.

## Using the console

- Reorder quota lanes and compare each vertical KPI with its chart. Choose reset-aligned, time-aligned or unified time ranges. Drag the two knurled faders or adjust the date labels to change the interval.
- Fluid mode follows native refresh, with 200 Hz possible on compatible displays. Balanced limits chart animation to approximately 60 Hz. Eco and Off use the system cursor. Off stops chart history requests. Reduced motion shortens or skips transitions.
- The 36 px titlebar uses Windows hit testing for dragging, resizing and caption controls. Close-to-tray requires an available restore surface. The native shell offers a layered liquid card, T3 eco text, a tray icon and an optional floating bar.
- Search the ten Settings groups to configure display, startup, quota alerts and diagnostics. Reset Forecast Radar starts off. Selecting built-in feeds enables external polling by the daemon. Local-file mode reads a configured JSON file.
- GPUI preferences live in `%LOCALAPPDATA%\QuotaNode\gpui-settings.json`. Missing fields use defaults. Legacy display names and model aliases can be read from `%LOCALAPPDATA%\QuotaBar\config.json`. The two clients keep separate preference files.

## Rendering and shell integration

GPUI invalidation and next-frame callbacks wake a per-window frame scheduler. The compositor worker checks visibility and device health periodically when idle. Busy swap chains retain presentation demand and back off after two fast retries. The cursor overlay takes over only after a successful presentation in an eligible client area. Device loss restores the system pointer and suspends drawing until resources are rebuilt.

A single windowless MTA worker serializes taskbar UI Automation subscriptions. Occupancy changes are debounced for 65 ms with a 225 ms ceiling. An unchanged measurement preserves the verified slot. Unverified data expires after two seconds, and failed providers are reacquired with bounded backoff.

The [Windows platform](patches/gpui_platform_windows/LICENSE-APACHE) and [D3D11 renderer](patches/gpui_renderer_d3d11/LICENSE-APACHE) are modified Apache-2.0 GPUI crates. See the [release notes](../CHANGELOG.md) and [distribution notices](../THIRD_PARTY_NOTICES.md).
