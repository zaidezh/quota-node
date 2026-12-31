# quota-observe · 本地诊断 v1

## GPUI 接入

每个进程创建一个 `Logger` 和一个 `FlightRecorder`，共用同一诊断根目录。初始化示例使用 `quota_observe` 的公开 API。

```rust
use quota_observe::{flight::FlightRecorder, logger, panic, paths};

let root = paths::diag_dir(None);
let session = quota_observe::id();
panic::install_panic_hook("gpui", env!("CARGO_PKG_VERSION"), &session, &root, || "running");
let log = logger::Logger::new(root, "gpui", session);
let flight = FlightRecorder::new(paths::diag_dir(None), Some(log.clone()));
let _ = logger::init_log_bridge(log);
flight.record_frame(16_000, 0, 0);
```

阶段回调必须无锁。第三方日志只保留来源分类和级别，动态文本默认丢弃。业务事件请使用稳定事件码和数值字段，新增词汇时检查 `redact.rs`。帧耗时单位为微秒。快照、日志排空和打包都应在后台执行。

## 本地协议

HTTP 控制路由只在回环监听器启用。Named Pipe 和 UDS 使用逐行 JSON，请求形如
`{"method":"POST","path":"/api/node/diagnostics/record","body":{"duration_sec":300}}`。
IPC 成功响应为 `{"ok":true,"data":...}`，其中 `data` 即下表的 HTTP 响应对象。业务失败为 `{"ok":false,"error":"..."}`。

| 路由 | JSON 请求体 | 成功字段 |
| --- | --- | --- |
| GET /api/node/diagnostics/status | 无 | ok, diag_dir, node_session, recording_remaining_sec, incidents_24h, crashes_24h, errors_24h, flight, health_summary |
| POST /api/node/diagnostics/record | `{"duration_sec":300}` 或 `{"stop":true}` | ok, recording_remaining_sec |
| POST /api/node/diagnostics/export | `{"output_path":null,"gpui_snapshot":null}`，两项均可省略 | ok, path, size_bytes, health_summary, redaction_report |

- `duration_sec` 为正整数，超过 300 时截为 300。节点录制只影响节点，GPUI 可同步调用自身的 `start_recording` 或 `stop_recording`。
- `flight` 包含 sample_count、peak_us、dropped_count、log_dropped_count、suppressed_count、peak_latency_us。轨迹 kind 从 0 到 6 依次对应 WAL 同步、等锁、持锁、Live、History、Telemetry、帧呈现。
- `health_summary` 包含 incidents_24h、crashes_24h、errors_24h、slow_wal_24h、ipc_errors_24h、stalls_24h。统计来自本地留存数据，限频窗口未结束时可能有延迟。崩溃统计含致命退出。
- `redaction_report.counts` 按类别统计导出时的替换次数。GPUI 快照请优先使用数值、布尔值及内置字段名。未知键会被编号，未识别的文本会被替换。
- `output_path` 请使用本地绝对路径，父目录须存在，目标必须是未占用的 .zip。默认写到诊断目录同级的 quota-support 目录。导出物由用户管理，不参与 16 MiB 自动清理。
- 离线时可在后台调用 `bundle::export_support_bundle`，将 `BundleOptions.flight` 置为 `None`，GPUI 数据放入 `gpui_snapshot`。离线包保留磁盘事故中已有的轨迹。节点当前内存环在进程退出后不可恢复。节点状态锁忙时在线包允许配置摘要为空。

## CLI

```text
quota-node diagnostics [--config PATH] [--endpoint PIPE_OR_UDS | --http http://127.0.0.1:PORT] status
quota-node diagnostics record [--duration 300 | --stop]
quota-node diagnostics export [--output PATH.zip]
```

所有命令均接受上述连接选项。只有 export 在连接不到节点时降级为离线导出。设置 `QUOTA_OBSERVE_DIR` 可隔离本地诊断数据。运行 ZIP 互操作测试需要 Windows 的 python 或 Linux 的 python3。
