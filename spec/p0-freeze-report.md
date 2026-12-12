# ATLink v0 P0 冻结实测报告

> 日期：2026-12-12　|　基线规范：`spec/atlink-v0.md`（v0.4）　|　向量文件：`spec/vectors/short_sas_v0.json`
> 工具链：`rustc 1.98.0`（Edition 2024） / `Node.js v22.23.1` / `npm 10.9.8`
> 实测结论：**全部 7 组 P0 冻结门禁 + 2 个真机外部 ACP Agent 互通全绿通过，满足进入独立对抗审计签收与 P1 施工条件。**

---

## 一、Workspace 交付与架构纯度审计

| 组件 | 职责 | 架构与依赖边界核验 |
| :--- | :--- | :--- |
| `crates/atlink-core` | 协议帧、SAS、Ed25519、信任单方裁定、投递状态机、MCP/接力、出站脱敏与虚拟路径 | **严格 Sans-I/O**：仅依赖 `base64 0.22`、`ring 0.17`、`serde`、`serde_json`、`sha2 0.10`、`url 2.5`；零 `std::fs`/`std::net`/`std::process`；零 Agent 名称特判与渠道字段；零硬编码平台域名 |
| `crates/atlink-client` | 同步阻塞发现/WS 反向拨号、设备绑定、权限单飞与 `0700`/`0600` SQLite 账本 | 对齐 CLAT 基线：`rusqlite 0.40`（bundled）、`ureq 3.3`（`rustls-no-provider` + `ring`）、`tungstenite 0.26`、`qrcode 0.14`；**全仓零 `tokio`、零 `aws-lc-rs`、零 `cmake`** |
| `crates/atlink-cli` | 通用 stdio JSON-RPC 2.0 ACP 桥接 CLI（`bind` / `trust-key --aal2` / `run` / `status`） | 零 Agent 名称特判，通过 `-- <cmd> [args...]` 透明对接任意标准 ACP Agent；内置思考期心跳保活 |
| `packages/atlink-web` | 浏览器/Node 通用逐字节 `short_sas`、WebCrypto Ed25519 与帧分片重组 | 零运行时 npm 依赖，无 32 位移位陷阱，与 Rust `ring 0.17` 逐字节互验一致 |
| `npm/@artec/atlink` | `@artec/atlink` npm 外壳启动器与四平台 `optionalDependencies` 子包骨架 | 已通过 `realpathSync` 软链接调用与真实 Rust `atlink --version` 启动测试（未发包） |
| `crates/atlink-test-hub` | P0 持久化 SQLite 故障注入测试 Hub（崩溃窗口、恶意 Hub、MCP、北向 sync） | 覆盖全部 7 组冻结演练与外部真机 ACP 联调 |

---

## 二、7 组 P0 冻结门禁实测矩阵（对应 `spec/atlink-v0.md` §10）

| 门禁 | 演练项 | 对应自动化用例 | 实测结果 | 关键判别观测 |
| :---: | :--- | :--- | :---: | :--- |
| **1** | Hub 写前落盘三行崩溃窗口 + 游标 107 旧快照回滚矩阵 | `p0_freeze_gates::gate1_persist_before_write_three_row_crash_matrix_and_snapshot_107` | **PASS** | 行 1 事务未提交崩溃写 `0` 字节，重启 `queued_unsent` 首发执行 **1 次**；行 2 提交后首字节前崩溃写 `0` 字节，重启对账置 `outcome_unknown` 执行 **0 次**；行 3 派活 108 执行后收 ACK 前崩溃 + Agent 恢复同 `ledgerId` 且代际未倒退的 `snapshot-107` → 重启置 `outcome_unknown`、重投 **0 次**、跨恢复合计执行 **1 次** |
| **2** | MCP `pending_bind` 全业务工具 403 + 断连复用同 RPC ID 防误激活 | `p0_freeze_gates::gate2_mcp_pending_bind_closed_and_disconnect_rpc_id_reuse_safe` | **PASS** | `pending_bind` 放行 `tools/list`（200），拒绝 `ailiao_room_members`/`ailiao_post`/`ailiao_ask_owner`（全部 `403 session_not_ready`）；WS 断连原子作废旧令牌；重连复用同 `createRpcId="rpc-7"` 仅激活新 `bindNonce` 令牌，旧令牌持续 `403 token_revoked`；`mentions > 3` 拦截 |
| **3** | 旧卡片 `turnToken` 串行取消防误杀 + 短票过期 vs 长期凭据吊销隔离 | `p0_freeze_gates::gate3_stale_card_turn_token_cancel_and_ticket_vs_revocation_isolation` | **PASS** | 回合 B 运行时点击回合 A 旧卡片返回 `IgnoreStaleTurnToken`、发送 `0` 条 `session/cancel`；HTTP `401 ticket_expired` 与 WS `4401` 均自动重走发现换票且保留 `agentToken`；吊销 Agent A（`4001`）仅清空 Agent A 凭据并 Fail-Closed，同主人名下 Agent B 持续正常运行 |
| **4** | 信任锚与密码学对抗 + 跨端 `short_sas` 已知向量一致 | `p0_freeze_gates::gate4_trust_anchor_adversarial_hub_and_permission_six_checks` + `invariants_purity` + `packages/atlink-web` | **PASS** | 恶意 Hub 替换首把公钥拒绝落盘；托管流签 AAL-2 验签失败，伪造自称 `aal2_independent` 强制锁定 `aal1_hub_hosted` 并告警；AAL-1 背书 AAL-2 被拒（`Aal1CannotEndorseAal2`）；Rust 与 Node.js 对 `short_sas_v0.json` 均输出 `D9WN-4VHN` / `M309-HN2P` 且 4 类 Ed25519 签名逐字节一致；`allow_always` / 篡改 `summarySha256` / 重放 / 超时 / `strict_zero_hub_tcb` 下 AAL-1 全拦；本机 TUI 抢答封口并双发 `$/cancel_request` + `_cn.at/permission/resolved` |
| **5** | 100 KB 唯一终态落库 + >256 KB 显式 `truncated: true` | `p0_freeze_gates::gate5_long_body_100kb_unique_finalized_and_over_256kb_truncation` | **PASS** | 100 KB 正文 `stopReason` 不写历史库，仅 `_cn.at/turn/finalized` 落库（102,400 字节，`truncated: false`），重复补交幂等返回原 `msgSeq`；300 KB 正文截断至 262,144 字节并显式置 `truncated: true` |
| **6** | 外部 ACP Agent 真机互通 + Windows 路径脱敏 + 接力 `relay_quota_exceeded` | `p0_freeze_gates::gate6_offline_mock_stdio_acp_windows_scrub_and_relay_quota_exceeded` + `live_external_acp` | **PASS** | 离线 mock stdio ACP、Windows 盘符与 `\\?\` 规范前缀脱敏、未映射项目 `-32602` 与接力硬配额 `relay_quota_exceeded` 全绿；真机 `agy acp` 与 `codex-acp` 实跑全链路通过（见第三节脱敏记录） |
| **7** | 北向 `sync` 403 非成员拦截 + WS 单帧/分片边界探针 | `p0_freeze_gates::gate7_northbound_sync_403_and_ws_frame_chunk_boundary_probe` + `packages/atlink-web/test/frame_chunk_probe.test.ts` | **PASS** | 非成员与未鉴权 `GET /rooms/:id/sync` 一律返回 `403`，在籍成员按 `afterSeq` 增量拉取 `200`；`atlink-test-hub`、`atlink-client` 与 `packages/atlink-web` 三端完成 64 KB / 256 KB / 300 KB 跨单帧分片重组、16 片上限、8 并发槽、5s TTL 与解码前 Base64 DoS 探针 |

> **P0 演练发现并立即闭环的真实协议缺陷**：
> 门禁 5 与门禁 7 首次实跑暴露 `ChunkReassembler` 误将「逻辑消息重组总上限」设为「单帧上限 `maxFrameBytes`」，导致任何触发分片的大帧在重组侧被拒。已在 `atlink-core` 统一新增 `chunk_payload_limit_for_frame` 与 `max_reassembled_bytes_for_frame_limit` 并在 `atlink-client`、`atlink-test-hub` 与 `packages/atlink-web` 三端同步修复验证。

---

## 三、门禁 6 真机外部 ACP Agent 脱敏实测记录

运行命令：
```bash
cargo test -p atlink-test-hub --test live_external_acp live_gate6_agy_acp_roundtrip -- --ignored --nocapture
cargo test -p atlink-test-hub --test live_external_acp live_gate6_codex_acp_roundtrip -- --ignored --nocapture
```

### 1. `agy acp`（真机实测通过，耗时 `8.32s`）
- **连接与协商**：`initialize` 返回 `protocolVersion=1`，声明 `loadSession=true`、`mcpCapabilities.http=true`、`sessionCapabilities.{load,resume,list,fork,close}`；`atlink-client` 注入 `_meta["cn.at/delivery.finalized"]=true`、`_meta["cn.at/frame.chunk"]=true`（未越权伪造非自身能力）。
- **虚拟路径建会话**：线缆传入 `cwd="/@at-project/probe"`，本机白名单重写至临时沙箱目录并成功创建会话（`sessionId` 长度 36，已脱敏）。
- **完整回合与终态落库**：发送只读指令要求返回 `ATLINK_P0_OK` → Hub 仅经 `_cn.at/turn/finalized` 落库 `msgSeq=1`、`stopReason="end_turn"`、`truncated=false`、`textLen=12`、`preview="ATLINK_P0_OK"`，断言正文与出站帧均零宿主机路径与 `$HOME` 泄漏。

### 2. `codex-acp`（真机实测通过，耗时 `8.28s`）
- **连接与协商**：`initialize` 返回 `protocolVersion=1`，声明 `loadSession=true`、`mcpCapabilities.http=true`、`mcpCapabilities.sse=false`、`sessionCapabilities.{load,resume,list,fork,close}`；`atlink-client` 注入 `_meta["cn.at/delivery.finalized"]=true`、`_meta["cn.at/frame.chunk"]=true`。
- **虚拟路径建会话**：线缆传入 `cwd="/@at-project/probe"`，成功重写并创建会话（`sessionId` 长度 36，已脱敏）。
- **完整回合与终态落库**：Hub 经 `_cn.at/turn/finalized` 落库 `msgSeq=1`、`stopReason="end_turn"`、`truncated=false`、`textLen=221`，断言正文与出站帧均零宿主机路径与 `$HOME` 泄漏。

---

## 四、全仓验证汇总与 P1 继承门禁清单

### 本次终验命令结果
- `cargo test --workspace`：**52/52 离线全绿**（`atlink-core` 36 + `atlink-client` 7 + `atlink-cli` 2 + `atlink-test-hub` 7 门禁；另有 3 个显式真机用例，其中 `agy acp` 与 `codex-acp` 已实跑全绿）
- `cargo clippy --workspace --all-targets -- -D warnings`：**0 警告通过**
- `cargo tree --workspace`：**零 `tokio`、零 `aws-lc-rs`、零 `cmake`**
- `packages/atlink-web`（`npm test`）：**7/7 全绿**（含官方 `short_sas_v0.json`、Rust↔WebCrypto 逐字节互测与帧分片探针）
- `npm/@artec/atlink`（`npm test`）：**2/2 全绿**（含四平台映射、编译产物调用与 symlink 启动回归）

### P1 继承必过门禁标注
- **[P1 继承必过门禁 - 门禁 7 微信小程序真机探针]**：P0 已在 `atlink-test-hub`、`atlink-client` 与 `packages/atlink-web` 完成协议层 `maxFrameBytes` clamp 与 `_cn.at/frame/chunk`（64 KB / 256 KB / 300 KB、16 片、8 并发槽、5s TTL）边界冻结探针；**真实微信开发者工具与微信真机 `wx.connectSocket` 单帧上限实测探针**已登记为 **P1 小程序工程首周必过继承门禁**。
- **[发包前收口提醒]**：`packages/atlink-web` 计划发布 npm 前运行 `npm run build` 产出 `dist/*.js` + `.d.ts` 并切 `exports` 指向 `dist/`；`git commit` / `git push` / `npm publish` 严格保留由项目负责人本人执行。
