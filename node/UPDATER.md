# 本机更新接口（T23）

仅在回环 HTTP 和本机 IPC 开放。HTTP POST 使用 JSON，不接受带 Origin 的浏览器请求。IPC 保留现有单行 JSON 协议，例如
```json
{"method":"POST","path":"/api/node/update/check","body":{}}
```
成功时 HTTP 直接返回快照，IPC 返回 `{"ok":true,"data":快照}`。操作被拒绝时返回 `{"ok":false,"error":"..."}`。已接受的操作可能随后失败，以快照的 `state` 和 `last_error` 为准。检查、下载和应用是异步操作，轮询 status，避免重复提交。应用中 IPC 会断开，重连后读取 last_apply_result。

| 方法 | /api/node/update/ 后缀 | JSON 请求体 |
| --- | --- | --- |
| GET | status | 无 |
| POST | config | 下列 config 的部分字段。可选字段传 null 清除，成功后清除之前的候选 |
| POST | check | `{}` 或 `{"channel":"stable"}` / `{"channel":"beta"}`，单次覆盖 |
| POST | download | `{}`，要求之前检查成功，按持久化通道复核 |
| POST | cancel | `{}`，中断下载，保留 .part |
| POST | apply | `{"relaunch_visible":false}`，仅 ready_to_apply 且已开启 IPC 时可用 |

默认快照示例（版本、安装方式、目标和公钥状态随构建变化）

```json
{
  "current_version":"0.9.0","target":"windows-x86_64","install_kind":"portable",
  "pubkey_configured":true,
  "config":{"auto_check":false,"channel":"stable","check_interval_hours":12,
    "repo":"zaidezh/quota-node","mirror_base_url":null,"skipped_version":null},
  "state":"idle","available":null,"progress":null,"staged_version":null,
  "last_checked_at":null,"last_error":null,"last_apply_result":null
}
```

- `install_kind` 为 installed 或 portable。当前按默认安装目录识别。检查间隔限制为 1–168 小时，自动检查不触发下载或应用。镜像为兼容 GitHub API 的 HTTPS 根地址。
- `state` 取 idle、checking、up_to_date、available、downloading、verifying、ready_to_apply、applying、manual_upgrade_required、error。取消下载返回 available。同版、旧版或跳过的版本返回 up_to_date。
- `available` 非空时含 version、channel、published_at、notes、asset_filename、asset_size、signature_verified。时间为 RFC 3339。将 notes 作为纯文本展示。manual_upgrade_required 禁止应用。
- `progress` 非空时含 downloaded_bytes、total_bytes、speed_bps，单位为字节和字节每秒。
- `last_apply_result` 非空时含 status、version、error。succeeded 表示新版本，rolled_back 表示已恢复的旧版本。failed 表示未完成预检或关停，rollback_failed 需人工检查安装目录和 .old，不能根据 version 推断当前版本。
- 未配置生产公钥时，check 返回 error 和 release_public_key_not_configured。候选及 ETag 缓存在内存中，重启后重新检查再下载。部分下载保留在数据目录的 updates/staging 下。替换按文件执行，进程中断或断电后如遗留 .old，后续自动应用会拒绝覆盖，需人工检查。日志位于诊断目录 logs/updater.log。

## 命令行

```text
quota-node update status
quota-node update check [--channel stable|beta]
quota-node update download
quota-node update cancel
quota-node update apply [--visible]
quota-node update keygen --out <private-key>
quota-node update pack --out <bundle.tar.zst> <binary> [<binary> ...]
quota-node update sign --manifest <json> (--key-env <name> | --key-file <path>) --out <sig>
quota-node update verify --manifest <json> --sig <sig> [--pubkey <base64>]
```

前五项走 IPC，可追加 --config 或 --endpoint。check 等待检查结束。后四项离线执行。keygen 私钥为 Base64 PKCS#8，标准输出为 Base64 原始 32 字节公钥。私钥在仓库外保管。

正式构建在 `OFFICIAL_RELEASE_PUBKEYS_B64` 中固定可信公钥。轮换时先用旧密钥发布同时包含新旧公钥的版本，再切换签名密钥，过渡期结束后移除旧公钥。列表为空或任一项解码失败时拒绝更新，全部有效时任一公钥验签通过即可。

GitHub 的 `release` 环境仅向 `v*` 标签运行提供 `RELEASE_ED25519_PRIVATE_KEY`。手动触发时也要选择对应的标签作为运行引用，仅填写 tag 输入不足以获得密钥。发布工作流使用已有版本标签且要求标签与 node/Cargo.toml 一致。

## 清单 v1

`quota-node-release.json` 不超过 256 KiB。签名输入是 ASCII 前缀 `quota-node-release-v1\n`（最后一个字节为 LF）拼接清单原始字节。独立文件 `quota-node-release.json.sig` 为 64 字节 Ed25519 签名的标准 Base64，文件上限 4 KiB。

| 字段 | 类型与约束 |
| --- | --- |
| schema_version | 整数 1 |
| version | major.minor.patch，可加 -alpha.N、-beta.N、-rc.N，数字无多余前导零 |
| channel | stable 或 beta，预发布版本必须为 beta |
| published_at、notes | RFC 3339 字符串、最多 32 KiB 的字符串 |
| min_updater_version | 可省略或 null，版本格式同上 |
| assets | 目标名到 pack 输出对象的映射，例如 windows-x86_64 和 linux-x86_64 |
| assets[target] | filename、sha256、size、files。filename 为 .tar.zst 基名 |
| files[name] | sha256、size。Windows 为 quota-node.exe 及可选 quota-gpui.exe，Unix 去掉 .exe |

所有摘要为 64 个小写十六进制字符，size 为 1 至 134217728 字节。使用内置 pack 生成规范 ustar 头、零填充和单帧 Zstd。清单无下载 URL，取 GitHub 同一发布中的同名资产。
