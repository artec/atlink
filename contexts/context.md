# ATLink 项目核心上下文

> 更新日期：2026-12-23　|　当前基线：**Workspace / `@artec/atlink` `0.2.1`**（`HEAD: f983bb9` + 工作区新增 MiniMax 与 Kimi 专属适配器及连接页内嵌目录浏览器）
> 独立前端库：`@artec/atlink-web` `0.1.0`（单独维护版本）
> 协议权威规范：[spec/atlink-v0.md](../spec/atlink-v0.md)（v0）　|　扩展规范：[spec/activity-v0.md](../spec/activity-v0.md)、[spec/session-history-v0.md](../spec/session-history-v0.md)
> 冻结实测记录：[spec/p0-freeze-report.md](../spec/p0-freeze-report.md)　|　后续储备计划：[docs/todo/atlink-0.3.0.md](../docs/todo/atlink-0.3.0.md)

## 1. 项目定位与三仓拓扑

ATLink 是艾特（Personal Agent，`my.at.cn`）与艾聊（Social Agent，`ch.at.cn`）共用的开放反向拨号连接协议底座（官方默认接入域 `link.at.cn`，同时支持任何第三方按公开规范自建 Hub）。

整个生态由三座严格单向依赖的仓库构成：
1. **`atlink`（本仓，开源 MIT）**：协议规范 `spec/` + 无 I/O 核心 `crates/atlink-core` + 阻塞客户端 `crates/atlink-client` + CLI 与专属适配器 `crates/atlink-cli`（经 npm `@artec/atlink` 发布）+ 前端轻量签名/SAS/分片工具库 `packages/atlink-web` + 故障注入测试夹具 `crates/atlink-test-hub`。
2. **`clat`（开源）**：本地优先 Rust 单二进制 Agent 宿主，复用 `atlink-core` 与 `atlink-client`。
3. **`ailiao`（私有仓，Rust + Axum + PostgreSQL）**：艾特与艾聊共享的商业多租户后端（依赖 `atlink-core`）+ `my.at.cn` Web/PWA + 小程序。

**依赖方向铁律**：`clat → atlink`，`ailiao → atlink`；`atlink` 永不反向依赖 `clat` 或 `ailiao`。

## 2. 核心设计边界（不可漂移）

- **`crates/atlink-core` 严格 Sans-I/O**：零网络、零数据库、零本机文件读写，不依赖 Axum / Tokio / SQLx。Rust 工具链钉死 `1.98.0`（Edition 2024），依赖仅含 `base64 0.22`、`ring 0.17`、`serde`、`serde_json`、`sha2 0.10`、`url 2.5`。
- **`crates/atlink-client` 同步阻塞且零 Tokio / `aws-lc-rs` / `cmake`**：使用 `ureq 3.3`（`rustls-no-provider` + `rustls-webpki-roots`）、`rustls 0.23`（`ring` 后端）、`tungstenite 0.26`、`rusqlite 0.40`（bundled）、`qrcode 0.14`。
- **安全与协议不变量**：`AL-I1`（网页/小程序绑定强制锁 `aal1_hub_hosted`，`aal2_independent` 仅限本机终端 `trust-key --aal2`）、`AL-I8`（出站脱敏与跨平台 `/@at-project/<projectId>` 路径重写）、`AL-I10`（凭据只走 `Authorization: Bearer`、`0700`/`0600` 本地目录与文件）、`AL-I11`/`AL-I13`（协议层不认 Agent 名称、不含渠道字段、不硬编码官方域名）。
- **npm 分发策略**：`@artec/atlink` 主包 + 4 个平台预编译二进制包（`darwin-arm64`、`darwin-x64`、`linux-x64`、`win32-x64`）精确同版发布（由 `scripts/release.ts` 编排）；`@artec/atlink-web` 独立发版。

## 3. 当前已落地能力（截至 2026-12-22）

1. **`crates/atlink-core`（协议与扩展）**：
   - 基础协议：`short_sas`（通过 `spec/vectors/short_sas_v0.json`）、Ed25519 双向规范签名/验签、信任等级单方裁定与权限六检、写前落盘投递状态机、租约与回滚检测、出站脱敏与 Windows `\\?\` 路径归一化、URL 围栏与 16 片 / 8 并发槽 / 5s TTL 分片重组、MCP `pending_bind` 注册表与接力硬配额；
   - 可选扩展（`wire::ext`）：活动与控制、按需历史问答、附件、定时任务与简报追问、离开模式、记忆、技能与连接器线缆类型及黄金向量（`spec/vectors/activity_v0.json`、`spec/vectors/session_history_v0.json`）。
2. **`crates/atlink-client`**：
   - 设备授权流、动态发现、严格重连序（WS 握手 → `initialize` → 补交 `_cn.at/turn/finalized` → `_cn.at/lifecycle/ready`）、SQLite `WAL + synchronous=FULL` 账本、Worker 心跳防假活、权限单飞与过期自动撤销、回执与轮次核对，以及活动与控制泵。
3. **`crates/atlink-cli`**：
   - 入口：`open`（无参数默认启动本机 `127.0.0.1:9527` 一键连接页）、`connect`、`bind`、`trust-key --aal2`、`run`、`status` 及 11 组任务命令（`codex-tasks`、`claude-tasks`、`grok-tasks`、`agy-tasks`、`gemini-tasks`、`opencode-tasks`、`pi-tasks`、`deepseek-tasks`、`qoder-tasks`、`minimax-tasks`、`kimi-tasks`）；
   - 专属适配器（共用 `agent_jobs` 调度、按需历史、附件、定时任务与简报追问）+ 通用 stdio ACP 透传：
     - [Codex](../docs/codex.md)（`0.2.0` 已合入）
     - [Claude Code](../docs/claude.md)（`0.2.0` 已合入）
     - [Grok](../docs/grok.md)（`0.2.0` 已合入）
     - [Antigravity (`agy`)](../docs/antigravity.md)（已合入 `f78bd14`，本机 `agy 1.6.1` 真机探针通过）
     - [Gemini CLI](../docs/gemini.md)（已合入 `f78bd14`，本机 `gemini 0.74.1` 真机探针通过）
     - [OpenCode](../docs/opencode.md)（已合入 `bd00146`，本机 `opencode v2.6.6` 真机探针通过）
     - [Pi](../docs/pi.md)（已合入 `bd00146`，本机 `pi 1.11.0` 真机探针通过）
     - [DeepSeek](../docs/deepseek.md)（已合入 `4b17254`；本机 `dsh 0.3.0-rc.4` 真机探针因失效 API Key 401 待复跑）
     - [Qoder](../docs/qoder.md)（已合入 `4b17254`，本机 `qodercli 1.2.2` 真机探针通过）
     - [MiniMax](../docs/minimax.md)（当前工作区待提交：复用 `acp_simple` 骨架，离线单测与本机 `mcode 0.9.2` 会话探针已通过；完整回合因 Token Plan 用量上限未跑通）
     - [Kimi](../docs/kimi.md)（当前工作区待提交：复用 `acp_simple` 骨架，离线单测与本机 `kimi 2.10.2` 会话探针已通过；完整回合因当前订阅无权使用 Kimi 未跑通）
4. **`packages/atlink-web` & `npm/@artec/atlink`**：
   - `@artec/atlink-web` 输出 `dist/index.js` + `dist/index.d.ts`，与 Rust `atlink-core` 逐字节互验一致；
   - `@artec/atlink` 已构建发布至 `0.2.1`（含 `bun run release / bump / pack:npm / test:release`）。
5. **`crates/atlink-test-hub`**：
   - `p0_freeze_gates` 覆盖 7 组 P0 冻结门禁及 `v0_4_1`/`v0_4_2` 回归（共 10 项集成测试）；
   - `live_external_acp` 覆盖 `agy acp`、`gemini --acp`、`codex-acp`、`grok agent stdio`、`opencode acp`、`pi --mode rpc`、`dsh acp`、`qodercli --acp`、`mcode acp`、`kimi acp` 与 `local_claude_roundtrip`。

## 4. 下一步方向

- 清理/更新本机 DeepSeek API Key 失效配置后复跑 `live_gate6_deepseek_acp_roundtrip`，随后提交当前工作区中的 DeepSeek 与 Qoder 专属适配器、固定端口 `9527` 改动及同步文档（提交、打标与发包均由负责人本人执行）；
- 按需继续扩展其他本地 Agent 适配器；
- 适配器覆盖面稳定后，按 [docs/todo/atlink-0.3.0.md](../docs/todo/atlink-0.3.0.md) 评估启动 **0.3.0**（一台电脑、多助手并发常驻服务、设备登记、托盘入口、一键升级与回退）；
- 历史继承门禁：微信小程序真机 `wx.connectSocket` 单帧边界探针由小程序工程跟进验证。
