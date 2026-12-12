# ATLink 项目核心上下文与 P0 启动任务书

> 创建日期：2026-12-12　|　当前阶段：**P0（协议冻结实测与仓库建基）**
> 协议权威规范：[spec/atlink-v0.md](../spec/atlink-v0.md)（v0.4 文本已通过四轮专家对抗审查签收）
> 跨端测试向量：[spec/vectors/short_sas_v0.json](../spec/vectors/short_sas_v0.json)

## 1. 项目定位与三仓拓扑

ATLink 是艾特（Personal Agent，`my.at.cn`）与艾聊（Social Agent，`ch.at.cn`）两款产品共用的隐藏连接协议底座（官方默认接入域 `link.at.cn`，同时支持任何第三方按公开规范自建 Hub）。

整个生态由三座严格单向依赖的仓库构成：
1. **`atlink`（本仓，开源 MIT）**：协议规范 `spec/` + 无 I/O 核心 `crates/atlink-core` + 阻塞客户端 `crates/atlink-client` + 外部 Agent 桥接器 `crates/atlink-cli`（对外经 npm 组织 `https://www.npmjs.com/org/artec` 发布为 **`@artec/atlink`**）+ 前端轻量签名/SAS 工具库 `packages/atlink-web` + P0 故障注入测试夹具 `crates/atlink-test-hub`。
2. **`clat`（已有，开源）**：本地优先 Rust 单二进制 Agent 宿主，P1 依赖 `atlink-core` 与 `atlink-client` 实现通用反向 ACP 远程前端。
3. **`ailiao`（私有仓，Rust + Axum + PostgreSQL）**：艾特与艾聊共享的商业多租户后端（依赖 `atlink-core`）+ `my.at.cn` Web/PWA + 艾特小程序（P1–P2）+ `ch.at.cn` 与艾聊小程序（P3）。

**依赖方向铁律**：`clat → atlink`，`ailiao → atlink`；`atlink` 永不反向依赖 `clat` 或 `ailiao`。

## 2. 核心设计边界（不可漂移）

- **`crates/atlink-core` 纯无 I/O**：零网络、零数据库、零本机文件读写，不依赖 Axum / Tokio / SQLx。Rust 工具链对齐 CLAT（`1.98.0`，Edition 2024），加密与序列化复用 `ring 0.17`、`sha2 0.10`、`serde`、`serde_json`、`base64`、`url`。
- **npm 分发策略**：`@artec/atlink` 采用 npm 外壳包 + 预编译 Rust 二进制 `optionalDependencies` 模式（macOS arm64/x64、Linux x64、Windows x64），让 Claude Code / Codex / Gemini CLI 开发者一行 `npx @artec/atlink` 零门槛接入，且与 Rust 核心零双实现漂移。

## 3. P0 阶段施工清单（当前立即执行）

1. **Workspace 建基**：创建 `rust-toolchain.toml`（钉 `1.98.0`）与根 `Cargo.toml` workspace。
2. **落地 `crates/atlink-core`**：
   - `sas`：Crockford Base32 逐字节 5-bit `short_sas`，通过 `spec/vectors/short_sas_v0.json` 两组向量测试；
   - `crypto`：基于 `ring 0.17` 的 Ed25519 密钥、双向签名原文（`ATLINK-BIND-CONFIRM-V0` / `ATLINK-PERM-REQ-V0` / `ATLINK-APPROVAL-V0`）与验签；
   - `trust`：`AssuranceLevel` 单方裁定状态机（防报文自称升级、防 AAL-1 背书 AAL-2、`strict_zero_hub_tcb` 门控）；
   - `delivery`：投递状态机（`QueuedUnsent → DispatchedUnacked` 写前落盘唯一转换门槛、防旧快照回滚判定）；
   - `wire`：ACP v1 帧、`capabilities._meta["cn.at/*"]` 协商、`optionId` 权限响应校验（拒 `allow_always`）、`clientConfig` clamp、同根域围栏、16 片 / 8 并发槽分片重组、接力硬配额模型；
   - `scrub`：全回合 Outbound Scrubber 与跨平台 `/@at-project/<projectId>` 双向路径重写（含 Windows 盘符大小写与正反斜杠归一化）。
3. **落地 `packages/atlink-web`**：纯 TS/JS 逐字节 `short_sas`（无 32 位移位陷阱）与 WebCrypto Ed25519 封装，跑通 `spec/vectors/short_sas_v0.json` 跨语言互测。
4. **落地 `crates/atlink-client` 与 `crates/atlink-cli`**：阻塞 `ureq` + `tungstenite` 反向拨号、终端二维码与 SAS `[y/N]` 核对、`0600` SQLite/原子账本（`ledgerId`、`lastCommittedLeaseEpoch`、先 fsync 占槽再回 `accepted`、256 KB 独立 `finalText` 累积与 Step 3 补交）、本地 stdio ACP 桥接对接本机已安装的 `gemini` 与 `codex`。
5. **落地 `crates/atlink-test-hub` 并跑通全部 7 组 P0 冻结演练**（见 `spec/atlink-v0.md` §10）：
   - 三行 Hub 写前落盘崩溃窗口矩阵 + 游标 107 旧快照回滚；
   - MCP `pending_bind` 全业务工具 403 拒访 + 断连复用同 RPC ID 防误激活；
   - 旧卡片带 `turnToken` 串行取消防误杀 + 短票过期 vs 长期凭据吊销隔离；
   - 恶意 Hub 替换首把公钥、托管页伪造升级 AAL-2、AAL-1 背书 AAL-2、篡改 `summarySha256`、`allow_always` 与超时对抗；
   - 100 KB 完整正文（`stopReason` 不抢先落库，仅 `_cn.at/turn/finalized` 落库）与 >256 KB 显式 `truncated: true`；
   - 本机真实 `gemini` / `codex` 经 `atlink-cli` 零改造互通 + Windows 路径脱敏测试 + 接力 `relay_quota_exceeded`；
   - `short_sas` Rust 与 Node.js 跨端向量一致。

## 4. P0 退出条件
- `cargo test --workspace` 与 `node` 跨端向量测试全绿；
- 独立对抗审计员完成 7 组故障注入演练并签发《ATLink v0 冻结实测报告》；
- 冻结后解锁 P1：`@artec/atlink` 发包、`ailiao` 商业后端与 `clat` 反向 ACP 适配器施工。
