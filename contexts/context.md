# ATLink 项目核心上下文

> 更新日期：2026-12-29　|　当前版本 **`0.4.0`**（远端标签 `v0.4.0` = `origin/main` `6dc107e`，已于 2026-12-28 公开发布至 npmjs 五包、GitHub Releases 与 CDN `latest.json` `sequence: 6`；本地 `main` 另领先 1 个未推送增量提交 `94bf830`）
> 独立前端库：`@artec/atlink-web` `0.1.0`（单独维护版本）
> 协议权威规范：[spec/atlink-v0.md](../spec/atlink-v0.md)（v0）　|　扩展规范：[spec/activity-v0.md](../spec/activity-v0.md)、[spec/session-history-v0.md](../spec/session-history-v0.md)、[spec/device-registry-v0.md](../spec/device-registry-v0.md)、[spec/session-controls-v0.md](../spec/session-controls-v0.md)
> 冻结实测与审计：[spec/p0-freeze-report.md](../spec/p0-freeze-report.md)、[docs/todo/atlink-0.3.0-w22.md](../docs/todo/atlink-0.3.0-w22.md)、[docs/audit/atlink-0.4.0-independent-review.md](../docs/audit/atlink-0.4.0-independent-review.md)　|　0.3.0 初始总计划：[docs/todo/atlink-0.3.0.md](../docs/todo/atlink-0.3.0.md)

## 1. 项目定位与三仓拓扑

ATLink 是艾特（Personal Agent，`my.at.cn`）与艾聊（Social Agent，`ch.at.cn`）共用的开放反向拨号连接协议底座（官方默认接入域 `link.at.cn`，同时支持任何第三方按公开规范自建 Hub）。

整个生态由三座严格单向依赖的仓库构成：
1. **`atlink`（本仓，开源 MIT）**：协议规范 `spec/` + 无 I/O 核心 `crates/atlink-core` + 阻塞客户端 `crates/atlink-client` + CLI、常驻服务、管理界面与专属适配器 `crates/atlink-cli`（经 npm `@artec/atlink` 发布）+ 前端轻量签名/SAS/分片工具库 `packages/atlink-web` + 故障注入测试夹具 `crates/atlink-test-hub`。
2. **`clat`（开源）**：本地优先 Rust 单二进制 Agent 宿主，复用 `atlink-core` 与 `atlink-client`。
3. **`ailiao`（私有仓，Rust + Axum + PostgreSQL）**：艾特与艾聊共享的商业多租户后端（依赖 `atlink-core`）+ `my.at.cn` Web/PWA + 小程序。

**依赖方向铁律**：`clat → atlink`，`ailiao → atlink`；`atlink` 永不反向依赖 `clat` 或 `ailiao`。

## 2. 核心设计边界（不可漂移）

- **`crates/atlink-core` 严格 Sans-I/O**：零网络、零数据库、零本机文件读写，不依赖 Axum / Tokio / SQLx。Rust 工具链钉死 `1.98.0`（Edition 2024），依赖仅含 `base64 0.22`、`ring 0.17`、`serde`、`serde_json`、`sha2 0.10`、`url 2.5`。
- **`crates/atlink-client` 同步阻塞且零 Tokio / `aws-lc-rs` / `cmake`**：使用 `ureq 3.3`（`rustls-no-provider` + `rustls-webpki-roots`）、`rustls 0.23`（`ring` 后端）、`tungstenite 0.26`、`rusqlite 0.40`（bundled）、`qrcode 0.14`。
- **安全与协议不变量**：`AL-I1`（网页/小程序绑定强制锁 `aal1_hub_hosted`，`aal2_independent` 仅限本机终端 `trust-key --aal2`）、`AL-I8`（出站脱敏与跨平台 `/@at-project/<projectId>` 路径重写）、`AL-I10`（凭据只走 `Authorization: Bearer`、`0700`/`0600` 本地目录与文件）、`AL-I11`/`AL-I13`（协议层不认 Agent 名称、不含渠道字段、不硬编码官方域名）。
- **分发与自动更新策略**：
  - `@artec/atlink` 主包 + 4 个平台预编译二进制包（`darwin-arm64`、`darwin-x64`、`linux-x64`、`win32-x64`）精确同版发布到 npmjs；
  - Cloudflare R2 CDN（`https://cdn.artec.net/atlink/latest.json`）仅托管几 KB 的 Ed25519 签名清单，二进制 `.tgz` 由客户端直接从 npmjs 下载并按内置生产信任根验签后的 `size` + `sha256` 逐字节校验（忽略同源 `dist.integrity`）；
  - `@artec/atlink-web` 独立发版。

## 3. 既有版本记录（截至 2026-12-26）

1. **`crates/atlink-core`（协议与扩展）**：
   - 基础协议：`short_sas`（通过 `spec/vectors/short_sas_v0.json`）、Ed25519 双向规范签名/验签、信任等级单方裁定与权限六检、写前落盘投递状态机、租约与回滚检测、出站脱敏与 Windows `\\?\` 路径归一化、URL 围栏与 16 片 / 8 并发槽 / 5s TTL 分片重组、MCP `pending_bind` 注册表与接力硬配额；
   - 可选扩展（`wire::ext` & `spec/device-registry-v0.md`）：活动与控制、按需历史问答、附件、定时任务与简报追问、设备登记（`deviceId` + 独立助手 `agentId`）、离开模式、记忆、技能与连接器线缆类型及黄金向量。
2. **`crates/atlink-client`**：
   - 设备授权流与设备登记、动态发现、严格重连序（WS 握手 → `initialize` → 补交 `_cn.at/turn/finalized` → `_cn.at/lifecycle/ready`）、SQLite `WAL + synchronous=FULL` 账本、Worker 心跳防假活、权限单飞与过期自动撤销、回执与轮次核对，以及活动与控制泵。
3. **`crates/atlink-cli`**：
   - 默认入口与常驻服务：裸跑 `npx @artec/atlink` / `atlink open` 自动原子安装稳定入口 `~/.atlink/program/launcher` 与 `runtime/install.json`（脱离 `_npx` 缓存）、`launcher` 在 Unix 通过 `exec` 零包装进程切换至 `current` 版本、后台脱离终端拉起常驻服务（含 macOS/Windows 原生系统托盘与 `127.0.0.1:9527` 新版管理页）并自动打开浏览器，停服或异常残留失效套接字后再次运行自动恢复；`--once` 保留前台临时模式；macOS/Linux `install.sh` 与 Windows `install.ps1` 一键安装脚本复用同一套签名清单、CDN/npmjs 回退、平台签名校验与标准 `~/.atlink/program/` 布局；
   - 控制面与迁移：`service run|install|start|stop|restart|status|uninstall|enable|disable|tray`、本机独占锁与 Unix socket / 命名管道 IPC（`ControlOp::Update` 独立 25s 读超时）、多助手独立子进程监督、旧版 `0.2.x` 目录迁移（`migrate`）；
   - 本机管理页（`127.0.0.1:9527`）：深浅色主题自适应、sticky 悬浮导航栏、实时状态轮询同步、macOS 风格开关、原生 `<dialog>` 文件夹授权与确认弹窗、当前版本与升级阶段展示；
   - macOS 与 Windows 原生系统托盘（`macos_tray.rs`、`macos_tray/alerts.rs`、`windows_tray.rs`）：零额外 crate 直接调用 AppKit/Foundation 与 Win32，包含实时状态、暂停/恢复联动、登录自启开关、更新提醒与主题适配；本地提交 `94bf830` 新增 macOS 品牌化更新确认弹窗与版本卡片（未推送）；
   - 在线签名更新器（`update/`）：已嵌入正式生产 Ed25519 公钥（`ed25519:ac6c2d76d3f34edf0768c839243d4fc8`），支持签名清单校验、CDN 平台包下载与 npmjs 自动回退、五包精确版本与 SHA-256 核对、`launcher` 目录首次自举、独立子进程升级防 IPC 自锁、隔离自检与失败自动回退；常驻服务启动延迟检查一次后每 24 小时定时检查，自动更新默认关闭，可由管理页或托盘显式开启；
   - 专属适配器（共用 `agent_jobs` 调度、按需历史、附件与 `allow_loopback` 围栏透传、定时任务与简报追问）+ 通用 stdio ACP 透传：Codex、Claude Code、Grok、Antigravity（`agy`）、Gemini CLI、OpenCode、Pi、DeepSeek、Qoder、MiniMax、Kimi 共 11 个。
4. **发布与自动化管线**：
   - `scripts/release.ts` 集成 `bun run release`（编译打包 npm 五包、macOS App 包与 Windows 签名校验 → 自动递增 `sequence` → 读取本机离线私钥签发 `latest.json` → 创建/更新 GitHub Release）与 `bun run update:keygen`；
   - `.github/workflows/mirror-r2.yml` + `scripts/mirror-release-r2.sh` 在 GitHub Release 发布后自动验签、核对 npmjs 五包字节哈希并镜像 `atlink/latest.json` 至 R2 CDN（仓库 4 项 R2 Secrets/Vars 已配齐）。
5. **审计与验证状态**：
   - W22 独立复审（第十二轮）已完成，双仓 P0/P1/P2 代码缺陷全部清零；`atlink` 工作区测试、`bun run test:release`（22 项）、`launcher.test.mjs`（9 项，含裸启动自动安装常驻与停服/残留套接字恢复全链路回归）及 `clippy` 零告警全通过。

## 4. 0.4.0 正式发布与后续增量（2026-12-28 → 2026-12-29）

见[0.4.0 接入与自托管指南](../docs/upgrade-0.4.0.md)与[会话控制契约](../spec/session-controls-v0.md)：

- **已正式发布 `v0.4.0`（`6dc107e`，2026-12-28）**：远端标签 `v0.4.0`、npmjs 五包（`@artec/atlink` 与四个平台二进制包）及 `https://cdn.artec.net/atlink/latest.json`（`channel: stable`、`sequence: 6`）均已上线。包含多项目工作空间授权与细粒度权限矩阵、8 个原生 ACP 适配器共享 `acp_runtime` 内核（Codex / Claude Code / Pi 保留各自协议）、结构化执行时间线、富审批与脱敏预览、Git 变更摘要与 `atlink-exports/` 双向产物导出、会话控制与运行中流式纠偏（`_cn.at/steer`）、统一宿主离开模式/项目记忆/技能库/只读连接器。旧 `WorkerSpec` 映射为一个默认项目，审批默认不附差异，记忆、技能和产物默认关闭。
- **独立复审与发版策略**：[第五轮独立复审](../docs/audit/atlink-0.4.0-independent-review.md)（§5）确认 0.4.0 源码主干通过，复审 §5.2 的 3 项小修（`ghs_`/`sk_live_` 等 7 个凭据前缀、脱敏误杀收窄、`steer_capacity` 429）已核对并随 `6dc107e` 发布；按 §5.4 负责人拍板（当前单用户阶段免除 `0.3.4 → 0.4.0` 旧数据迁移兼容）已完成发版。
- **本地待推送增量提交**：`94bf830`（2026-12-28 20:56，macOS 托盘品牌化更新弹窗与版本卡片）在 `v0.4.0` 之后产生，当前仅在本机 `main`，尚未推送到 `origin/main`（属于下一版增量）。
- **跨仓钉定现状**：
  - `ailiao` 主干 `ce4586e`（含迁移 `0023`–`0025` 与已上线的 `my.at.cn` 前端）已钉定 `6dc107e`（`v0.4.0`）；其工作区未提交的 `atlink.rev` 已提前改至本机 `94bf830`（推送前不可直接推 `ailiao` 触发远端构建）；
  - `clat` 工作区未提交的 `atlink.rev` 已升级至 `6dc107e`（`v0.4.0`）。

## 5. 后续验收

- 推送本地增量提交 `94bf830`（及随后的 `0.4.1` 补丁发版视需求推进），并在本地执行 `git fetch --tags` 同步远端 `v0.3.3` / `v0.3.4` / `v0.4.0` 标签；
- 补齐 Windows x64、Linux x64、macOS Intel 多机实测（安装/常驻/托盘/在线更新/卸载）及 11 个外部 Agent 长稳演练；
- 确认 `connectors` 仅展示静态配置状态（`disabled` / 凭据存在标记，实时连接状态为 `unknown`）是否在后续版本再补运行时健康探针；
- 历史继承门禁：微信小程序真机 `wx.connectSocket` 单帧边界探针由 `ailiao` 小程序工程跟进验证。
