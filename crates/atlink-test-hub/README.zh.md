# `atlink-test-hub`

[English](README.md) | 中文

ATLink v0 P0 门禁的故障注入测试 Hub 夹具。仅用于测试，不是生产 Hub。

## 概览

`atlink-test-hub` 是用于 ATLink v0 P0 门禁的阻塞式 Rust 测试夹具，基于 `std::net`、`tungstenite` 与 SQLite 存储。HTTP 与 WebSocket 监听绑定在 `127.0.0.1:0`，状态持久化到调用方提供的 SQLite 数据库路径，因此可以在同一数据库上停止并重启 Hub 实例，以演练崩溃与对账路径。

它被 `p0_freeze_gates` 与 `live_external_acp` 集成测试使用，依赖 `atlink-core`、`atlink-client` 和 `atlink-cli`。

## 公开 API

### `server` 模块

- `TestHub::start(db_path, owner_keypair)`：在临时回环 HTTP 与 WS 端口上启动测试 Hub。
- `TestHub::hub_url()`：返回 `http://127.0.0.1:<port>`。
- `TestHub::db_path()`：返回用于重启测试的 SQLite 数据库路径。
- `TestHub::send_to_agent(agent_id, HubWsCommand)`：向在线 Agent 发送控制命令。
- `TestHub::request_turn_cancel(agent_id, session_id, card_turn_token)`：通过串行取消守卫判定，仅当 `turnToken` 匹配时才下发 `session/cancel`。
- `TestHub::evaluate_relay(&RelayDispatchContext)`：评估接力配额处置。
- `TestHub::stop()`：停止监听线程并保留 SQLite 数据库。

测试钩子与共享状态（`HubSharedState`）包括：

- `EvilBindMode`：替换主人首把公钥、注入伪造 `claimedAssuranceLevel`，或指定签名等级。
- `HubWsCommand`：`SendFrame`、`DispatchDelivery { delivery_id, crash }`、`CloseWithCode { code, reason }`。
- `DispatchCrashPoint`：`None`、`BeforeTxCommit`、`AfterTxCommitBeforeWsFirstByte`、`AfterWsWriteBeforeAck`。
- `AgentObservedEvents`：写字节数、ready 次数、取消帧数、收到的帧、草稿与分片协商状态。
- 票据、租约跟踪器、MCP 令牌注册表、活跃回合标记、取消守卫、接力策略、自动派发与权限响应回调等控制项。

### `store` 模块

`HubStore` 持久化：

- `agents`：Agent 凭据、主人映射、吊销标记与租约元数据。
- `deliveries`：排队、确认、终态、未知等投递状态机记录。
- `room_members`：用于北向同步鉴权的房间成员关系。
- `room_history`：唯一由 `commit_turn_finalized` 写入的永久历史。

关键方法包括 `open`、`upsert_agent`、`revoke_agent`、`lookup_agent_by_token`、`agent_lease_meta`、`save_agent_lease_meta`、`enqueue_delivery`、`persist_before_write_dispatch`、`apply_delivery_ack`、`commit_turn_finalized`、`reconcile_agent_deliveries`、`delivery_state`、`list_deliveries`、`add_room_member`、`is_room_member`、`query_room_history_after`。

## HTTP 与 WebSocket 表面

该夹具实现 P0 测试所需的最小 Hub 端点：

| 方法 | 路径 | 用途 |
| --- | --- | --- |
| `POST` | `/link/v0/device/authorize` | 启动设备授权，返回固定测试码与回环验证地址。 |
| `POST` | `/link/v0/device/token` | 返回 confirmed 令牌响应，可启用恶意绑定钩子。 |
| `POST` | `/link/v0/endpoint` | 校验 Bearer `agentToken`，签发短票并返回 WS URL 与客户端配置。 |
| `POST` | `/mcp/v0` | 评估 MCP 令牌状态、方法、工具名、活跃回合与 mention 数量。 |
| `GET` | `/rooms/:id/sync?afterSeq=<n>` | 要求 `x-user-id` 请求头对应房间成员，否则返回 `403`。 |
| WS | `/link/v0/ws` | 使用 `Authorization: Bearer <connectTicket>` 鉴权握手，执行租约仲裁，返回 `x-atlink-lease-epoch`，进入 initialize/ready/帧循环。 |

该夹具使用回环明文 HTTP/WS、固定测试 userCode 与令牌，并提供刻意宽松的测试钩子。严禁暴露到外部网络或将其当作生产 Hub 使用。

## 运行测试

```bash
# 全部离线 P0 故障注入门禁
cargo test -p atlink-test-hub
cargo test -p atlink-test-hub --test p0_freeze_gates

# 真机外部 ACP 探针（默认 ignore，需本机已安装对应 Agent）
cargo test -p atlink-test-hub --test live_external_acp -- --ignored --nocapture

# 运行单个真机探针
cargo test -p atlink-test-hub --test live_external_acp live_gate6_agy_acp_roundtrip -- --ignored --nocapture
cargo test -p atlink-test-hub --test live_external_acp live_gate6_gemini_acp_roundtrip -- --ignored --nocapture
cargo test -p atlink-test-hub --test live_external_acp live_gate6_codex_acp_roundtrip -- --ignored --nocapture
cargo test -p atlink-test-hub --test live_external_acp live_gate6_grok_acp_roundtrip -- --ignored --nocapture
cargo test -p atlink-test-hub --test live_external_acp live_gate6_opencode_acp_roundtrip -- --ignored --nocapture
cargo test -p atlink-test-hub --test live_external_acp live_gate6_pi_rpc_roundtrip -- --ignored --nocapture
cargo test -p atlink-test-hub --test live_external_acp live_gate6_deepseek_acp_roundtrip -- --ignored --nocapture
cargo test -p atlink-test-hub --test live_external_acp live_gate6_qoder_acp_roundtrip -- --ignored --nocapture
cargo test -p atlink-test-hub --test live_external_acp live_gate6_minimax_acp_roundtrip -- --ignored --nocapture
cargo test -p atlink-test-hub --test live_external_acp live_gate6_kimi_acp_roundtrip -- --ignored --nocapture
```

真机测试套件包含 `agy acp`、`gemini --acp`、`codex-acp`、`grok agent stdio`、`opencode acp`、`pi --mode rpc`、`dsh acp`、`qodercli --acp`、`mcode acp`、`kimi acp` 与 `local_claude_roundtrip`（供 `claude_local.py` 调用）。门禁与测试用例矩阵及实测观测见 [P0 冻结实测报告](../../spec/p0-freeze-report.md)。

## 相关文档

- [ATLink v0 协议规范](../../spec/atlink-v0.md)
- [P0 冻结实测报告](../../spec/p0-freeze-report.md)
- [核心 crate README](../atlink-core/README.md)
- [客户端 crate README](../atlink-client/README.md)
- [CLI crate README](../atlink-cli/README.md)
- [仓库 README](../../README.md)

## 许可证

MIT License — 详见[仓库许可证](../../LICENSE)。
