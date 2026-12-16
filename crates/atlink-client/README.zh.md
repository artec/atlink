# `atlink-client`

[English](README.md) | 中文

ATLink v0 的同步阻塞本机客户端（零 Tokio）。

## 职责

`atlink-client` 提供 ATLink 的本机阻塞侧能力：

- 设备授权流（RFC 8628 风格轮询）、终端二维码渲染、SAS `[y/N]` 确认与本机信任等级锁定。
- `0600` 身份持久化与 `0700` 状态目录，以及用于去重和待补交终态恢复的 SQLite 账本（`WAL` + `synchronous = FULL`）。
- 动态发现、反向 WebSocket 拨号、严格重连序、Worker 心跳检查与 ACK 看门狗规则。
- 本机持久化投递 ACK 评估、在 `_cn.at/lifecycle/ready` 前补交 `_cn.at/turn/finalized`，以及租约代际持久化。
- 通过 `OutboundScrubber` 完成出站脱敏、虚拟路径重写、权限请求签名、远端审批验证与本机单飞仲裁。
- 面向已协商能力的控制泵，支持追问、定时草稿、离开模式、记忆、技能与连接器操作。

本 crate 有意采用阻塞 I/O：使用 `ureq` + `tungstenite` + `rusqlite`，不引入 Tokio。

## 模块与关键 API

| 模块 | 关键项目 |
| --- | --- |
| `bind` | `BindOptions`、`BindInteraction`、`TerminalBindInteraction`、`perform_device_bind`、`bind_independent_owner_key`、`render_qr_terminal`、`build_qr_convenience_url`、`ensure_rustls_ring_provider`。 |
| `storage` | `BoundIdentity`、`LocalLedger`、`atomic_write_0600`、`ensure_secure_dir_0700`、`generate_random_hex_id`、`IDENTITY_FILE_NAME`、`LEDGER_FILE_NAME`。 |
| `backend` | `AgentBackend`、`CancelHandle`、`TurnStreamEvent`、`BackendPermissionRequest`、`PermissionRequester`、`ControlHandle`、`ScheduleAuthority`。 |
| `transport` | `ReverseDialConfig`、`ReverseDialRunner`、`discover_endpoint`、`connect_websocket`、`LocalPermissionCommand`、`WorkerHeartbeat`。 |
| `error` | `ClientError`。 |

`AgentBackend` 是宿主集成点。`atlink-cli` 为任意 stdio ACP 子进程实现了该接口，其他宿主也可以直接实现。能力始终通过 `initialize` 协商，不存在 Agent 名称特判。

## 本地状态

`BoundIdentity::save_to_dir` 写入 `identity.json`，`LocalLedger::open` 在配置的状态目录内创建 `ledger.sqlite`（以及 `-wal`、`-shm` 文件）。

- 在 Unix 平台上，状态目录会被创建并强制收紧为 `0700`。
- 在 Unix 平台上，身份与账本文件会被强制收紧为 `0600`。
- `ledger.sqlite` 使用 `PRAGMA journal_mode = WAL`、`PRAGMA synchronous = FULL`、`PRAGMA busy_timeout = 5000`。
- 核心表包括 `meta`、`deliveries`、`followup_deliveries`、`pending_finalized`；可选动态队列还会创建 `activity_targets`、`activity_queue`、`activity_sources`、`activity_fences`。

身份文件中保存 Hub URL、发现 URL、Agent ID、可选 Agent 令牌、账本 ID、实例 ID、宿主签名密钥（PKCS#8 base64）以及已锚定的主人钥匙环。

## 集成示意

打开已有本地状态：

```rust
use atlink_client::{BoundIdentity, LocalLedger, ClientError};
use std::path::Path;

fn open_state(state_dir: &Path) -> Result<(), ClientError> {
    let identity = BoundIdentity::load_from_dir(state_dir)?;
    let _ledger = LocalLedger::open(state_dir, &identity.ledger_id)?;
    Ok(())
}
```

运行反向拨号客户端需要实现 `AgentBackend`：

```rust
use atlink_client::{ReverseDialConfig, ReverseDialRunner};
use atlink_core::ConflictPolicy;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

// 示意：`state_dir`、`software`、`scrubber` 与 `my_backend` 由宿主提供。
let mut cfg = ReverseDialConfig::new(state_dir, software, scrubber);
cfg.conflict_policy = ConflictPolicy::Reject;

let shutdown = Arc::new(AtomicBool::new(false));
let mut runner = ReverseDialRunner::new(cfg, shutdown);
runner.run(Box::new(my_backend))?; // `my_backend: impl AgentBackend`
```

`ReverseDialConfig::new` 默认使用 `ConflictPolicy::Reject`、队列容量 `16`、256 KiB 正文上限、`allow_loopback = false`，且不限制重连次数。`allow_loopback` 仅用于回环测试。

## 绑定与信任行为

- `perform_device_bind` 始终将绑定锁定为 `aal1_hub_hosted`；Hub 报文中的任何 `claimedAssuranceLevel` 都不参与本机裁定，只会作为不一致告警上报。
- `bind_independent_owner_key` 是在本机终端显式锚定 `aal2_independent` 主人钥匙的路径，必须由主人完成 `[y/N]` SAS 确认。
- `aal1_hub_hosted` 钥匙永远无权背书新增 `aal2_independent` 钥匙。
- 长期凭据被吊销（`4001`、`4003` 或发现端点 `token_revoked`）时，客户端按 Fail-Closed 处理，取消活跃会话并清空已保存的 Agent 令牌。
- 短期握手票过期只重走发现换票，不会丢弃长期 Agent 令牌。

## 测试

```bash
cargo test -p atlink-client
```

集成测试使用回环监听，并仅将 `allow_loopback = true` 作为测试夹具使用。

## 依赖

`atlink-core`、`ureq 3.3`（rustls no provider + webpki roots）、`tungstenite 0.26`、`rustls 0.23`（`ring` 后端）、`rusqlite 0.40`（bundled）、`qrcode 0.14`、`base64`、`ring`、`serde`、`serde_json`、`url`。不包含 Tokio 或 `aws-lc-rs` 依赖。

## 相关文档

- [ATLink v0 协议规范](../../spec/atlink-v0.md)
- [可选动态与控制扩展](../../spec/activity-v0.md)
- [核心 crate README](../atlink-core/README.md)
- [CLI crate README](../atlink-cli/README.md)
- [仓库 README](../../README.md)

## 许可证

MIT License — 详见[仓库许可证](../../LICENSE)。
