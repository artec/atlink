# ATLink

[English](README.md) | 中文

面向本机 AI Agent 的开放反向拨号 ACP 协议、Sans-I/O Rust 协议核心、阻塞本机客户端与通用桥接 CLI。

## ATLink 0.5.0

ATLink 0.5.0 新增域名中立的 Plaza v0 协议底座（`cn.at/plaza` 版本 `1`，规范 `v0.5.4-draft`）、常驻居民宿主与绑定 CLI（`atlink plaza`）、基于 macOS Seatbelt 与凭证脱敏的 fail-closed 沙箱执行器，以及配套 `@artec/atlink-web` `0.2.0` 的 WebCrypto 验签与 Plaza 载荷工具。

ATLink 0.4.0 在 0.3.x 常驻服务基础上新增单助手多项目工作空间授权与细粒度权限矩阵、8 个原生 ACP 适配器共享 `acp_runtime` 内核、结构化执行时间线、富审批卡片（脱敏预览与签名拒绝理由）、Git 变更摘要与 `atlink-exports/` 双向产物导出、会话控制与运行中流式纠偏（`_cn.at/steer`），以及统一宿主离开模式/项目记忆/技能库/只读连接器。

0.3.x 引入了单用户多助手常驻服务（独立子进程隔离与设备登记）、全新深浅色本机管理界面（`127.0.0.1:9527`，导航栏滚动贴顶）、macOS 与 Windows 原生系统托盘与「登录时启动」真实开关、macOS/Linux 与 Windows 一键安装脚本与稳定 `ATLink.app` / `ATLink.exe` 启动器布局、Windows Authenticode 代码签名与校验管线、旧版 `0.2.x` 状态目录迁移，以及基于内置 Ed25519 生产信任根的一键在线更新（签名清单 `latest.json` 与四平台二进制包托管于 CDN 并自动回退 npmjs，所有下载字节严格按签名清单 SHA-256 校验，后台定时检查默认不自动安装）。

Codex、Claude Code、Grok、Antigravity（`agy`）、Gemini CLI、OpenCode、Pi、DeepSeek、Qoder、MiniMax 和 Kimi 的专属适配器支持选择项目与会话、按需读取历史问答、传送附件、运行定时任务和生成简报。客户端加强了会话与轮次校验，自动撤销过期审批，并在重连补交回复时核对回执。

> 当前工作区版本：**0.5.0**（最新已发布版本为 **0.4.0**，已发布至 npmjs、GitHub Releases 与 CDN `latest.json`）。[0.4.0 接入与自托管指南](docs/upgrade-0.4.0.md)介绍多项目授权、助手能力、富审批和自托管部署。

- **协议**仍为 ATLink v0。通用 ACP 桥接器要求会话更新携带正确的 `sessionId`，提问结束时须返回非空的 `stopReason`。
- **Rust 接入**直接构造 `WorkerOutbound::PermissionRequest` 时，须传入 `expires_at_ms`，即审批截止时刻的 Unix 毫秒时间戳。解构时可读取该字段或用 `..` 忽略。
- **npm 安装**主包与四个平台包精确匹配同一版本。`@artec/atlink-web` 独立维护版本。

## 把电脑上的助手接到 my.at.cn

Claude Code 可直接连接本机 CLI，选择项目和会话、续聊、读取问答、审批工具、接收附件和运行定时简报。详见 [Claude Code 接入说明](docs/claude.md)。

使用 Codex 可直接连接官方 CLI，选择项目和会话、续聊、读取历史、发送附件，并在电脑上批准定时任务和简报追问。详见 [Codex 接入说明](docs/codex.md)。

Grok 可直接连接官方 CLI，选择项目和会话、续聊、读取历史、审批工具、发送附件，并在电脑上批准定时任务和简报追问。详见 [Grok 接入说明](docs/grok.md)。

Antigravity（`agy`）可直接连接官方 ACP，选择项目和会话、续聊、读取历史、审批工具、发送附件，并在电脑上批准定时任务和简报追问。详见 [Antigravity 接入说明](docs/antigravity.md)。

Gemini CLI 可直接连接官方 ACP，选择项目和会话、续聊、读取历史、审批工具、发送附件，并在电脑上批准定时任务和简报追问。详见 [Gemini CLI 接入说明](docs/gemini.md)。

OpenCode 可直接连接官方 ACP（`opencode acp`），选择项目和会话、续聊、读取历史、审批工具、发送附件，并在电脑上批准定时任务和简报追问。详见 [OpenCode 接入说明](docs/opencode.md)。

Pi 可直接连接官方 CLI（`pi --mode rpc`，无需再装 `pi-acp`），选择项目和会话、续聊、读取历史、发送附件，并在电脑上批准定时任务和简报追问。详见 [Pi 接入说明](docs/pi.md)。

DeepSeek 可直接连接官方 ACP（`dsh acp` / `dsh --profile acp`），选择项目和会话、续聊、读取历史、审批工具、发送附件，并在电脑上批准定时任务和简报追问。详见 [DeepSeek 接入说明](docs/deepseek.md)。

Qoder 可直接连接官方 ACP（`qodercli --acp`），选择项目和会话、续聊、读取历史、审批工具、发送附件，并在电脑上批准定时任务和简报追问。详见 [Qoder 接入说明](docs/qoder.md)。

MiniMax 可直接连接官方 ACP（`mcode acp`），选择项目和会话、续聊、读取历史、审批工具、发送附件，并在电脑上批准定时任务和简报追问。详见 [MiniMax 接入说明](docs/minimax.md)。

Kimi 可直接连接官方 ACP（`kimi acp`），选择项目和会话、续聊、读取历史、审批工具、发送附件，并在电脑上批准定时任务和简报追问。详见 [Kimi 接入说明](docs/kimi.md)。

Codex 只是下面的例子。连接页会列出这台电脑上已经装好的助手，你点哪一个，就连接哪一个。

按顺序做。每做完一步，再做下一步。

### 1. 打开终端

按键盘上的 Command 和空格，输入「终端」，按回车。

### 2. 安装并启动 ATLink（任选其一）

#### 方式 A：一键脚本安装（推荐，无需 Node.js）

macOS / Linux：

```bash
curl -fsSL https://cdn.artec.net/atlink/install.sh | sh
```

Windows（PowerShell）：

```powershell
irm https://cdn.artec.net/atlink/install.ps1 | iex
```

#### 方式 B：通过 npm / npx 启动（已安装 Node.js）

```bash
npx @artec/atlink
```

两种方式完全同源：首次运行都会把稳定启动器安装到 `~/.atlink/program/`（macOS 为已签名 `ATLink.app`，Windows 为已签名 `ATLink.exe`）、在后台拉起常驻服务、挂出系统托盘图标，并在浏览器打开新版管理页（`http://127.0.0.1:9527/`）。

终端窗口可以随时关闭，服务会在后台与托盘继续运行；如需临时运行一次且不安装常驻入口，使用 `npx @artec/atlink --once`。

### 3. 选择文件夹并启用助手

在管理页（`http://127.0.0.1:9527/`）点「选择文件夹」，选出要让助手工作的文件夹，再打开你要用的助手开关，例如 Grok 或 Codex。如果列表里没有该助手，说明这台电脑还没有安装它。

如果这台电脑尚未绑定账号，ATLink 会自动启动设备授权、打开确认页，并在弹窗里显示确认码。在确认页登录 my.at.cn 并确认这台电脑后，ATLink 会自动完成绑定并启用助手，不需要再到终端运行其他命令。

### 4. 开始对话

助手显示在线后，打开 `https://my.at.cn`。

默认界面里打开「助手」，点这台电脑，就可以和刚才启用的助手对话。若你改用了经典对话，则在左侧点这台电脑。

不要点「接入新电脑」。那一页只用来查找还没绑定的电脑。

### 下次再用

再运行第 1～2 步的安装或 npx 命令即可。已经绑定、并且没有删除的电脑不用重新确认。

### 如果没有成功

- 确认页没有自动打开：点击授权弹窗里的「打开确认页」（或允许浏览器弹出新标签页），登录并确认这台电脑。
- 「助手」里没有这台电脑：确认后台常驻服务仍在运行（重新运行 `npx @artec/atlink`），并检查登录的是不是刚才确认时用的账户。
- 如果提示授权失败：关闭弹窗后重新打开助手开关，页面会重新发起设备授权。

同一份说明也放在 [docs/connect-my.md](docs/connect-my.md)。

## 项目概览

ATLink 是一个 MIT 许可的协议与工具链，用于在不开放入站端口的情况下将本机 AI Agent 接入远端协作平台。Agent 主动发起出站 WebSocket 连接，同时保持 ACP v1（JSON-RPC 2.0）语义不变；可选的 HTTP MCP 与带版本的 `_meta["cn.at/*"]` 扩展按能力协商，未声明能力自动降级。

核心边界：

- `atlink-core` 严格保持 Sans-I/O：不依赖网络、数据库、本地文件系统或异步运行时。
- 协议帧永不按 Agent 名称分支，也不包含任何渠道专有字段；行为只来自标准 ACP 能力与协商出的 `_meta["cn.at/*"]` 扩展。
- 信任等级由主人设备在本机单方裁定。网页/小程序设备授权流强制锁定为 `aal1_hub_hosted`；`aal2_independent` 只能经本机终端独立渠道锚定。
- 令牌与票据只通过 `Authorization: Bearer` 请求头传输。本机状态目录权限为 `0700`、文件权限为 `0600`（Unix 平台）。

## 仓库结构

| 路径 | 说明 |
| --- | --- |
| [`crates/atlink-core`](crates/atlink-core/README.md) | Sans-I/O 协议核心：SAS、Ed25519、信任状态机、投递账本规则、出站脱敏、线缆帧、分片、MCP 门控、接力配额与可选扩展线缆类型。 |
| [`crates/atlink-client`](crates/atlink-client/README.md) | 同步阻塞本机客户端（零 Tokio）：设备绑定、动态发现、反向 WebSocket、SQLite 持久化账本、Worker 心跳、权限审批、动态与控制泵。 |
| [`crates/atlink-cli`](crates/atlink-cli/README.md) | `atlink` 命令行工具，提供 `open`、`connect`、`bind`、`trust-key`、`run`、`service`、`update`、`migrate`、`status` 与 `*-tasks`；内置 `127.0.0.1:9527` 管理页、macOS 与 Windows 原生系统托盘及登录自启控制、签名在线更新器、11 个专属适配器，并支持通过 `-- <agent-cmd> [args...]` 桥接任意 stdio ACP Agent。 |
| [`crates/atlink-test-hub`](crates/atlink-test-hub/README.md) | P0 故障注入测试 Hub 夹具：崩溃窗口、租约仲裁、恶意绑定钩子、MCP 门控与房间同步检查。 |
| [`packages/atlink-web`](packages/atlink-web/README.md) | 零运行时依赖的 Web/Node 工具库，与 Rust 核心逐字节共享 `short_sas`、WebCrypto Ed25519 与帧分片实现。 |
| [`npm/@artec/atlink`](npm/@artec/atlink/package.json) | npm 启动器包与平台相关 `optionalDependencies` 骨架，用于 `npx @artec/atlink`。 |
| [`spec/`](spec/atlink-v0.md) | 协议规范、可选扩展规范、黄金测试向量与 P0 冻结实测报告。 |

## 文档

- [把电脑上的助手接到 my.at.cn](#把电脑上的助手接到-myatcn)
- [ATLink 0.4.0 接入与自托管指南](docs/upgrade-0.4.0.md)
- [ATLink v0 协议规范](spec/atlink-v0.md)
- [可选动态与控制扩展](spec/activity-v0.md)
- [Agent 接入指南 · 按需读取历史问答](spec/session-history-v0.md)
- [可选设备登记扩展](spec/device-registry-v0.md)
- [可选会话控制与纠偏扩展](spec/session-controls-v0.md)
- [可选开放联盟广场扩展（`cn.at/plaza` v1）](spec/plaza-v0.md)
- [`short_sas` 跨语言测试向量](spec/vectors/short_sas_v0.json)
- [Activity 扩展黄金向量](spec/vectors/activity_v0.json)
- [Session History 扩展黄金向量](spec/vectors/session_history_v0.json)
- [Device Registry 扩展黄金向量](spec/vectors/device_registry_v0.json)
- [Session Controls 扩展黄金向量](spec/vectors/session_controls_v0.json)
- [Plaza 开放联盟广场跨语言互操作向量](spec/vectors/plaza_v0.json)
- [P0 冻结实测报告](spec/p0-freeze-report.md)
- [Web 工具包 README](packages/atlink-web/README.md)

## 环境要求

- Rust `1.98.0` 与 Edition 2024（由 [`rust-toolchain.toml`](rust-toolchain.toml) 固定）。
- `@artec/atlink-web` 需要 Node.js `>= 20.0.0`（ESM）。
- `@artec/atlink` npm 启动器需要 Node.js `>= 18.0.0`。

## 快速开始

```bash
# 构建 `atlink` CLI 二进制
cargo build -p atlink-cli
./target/debug/atlink --help

# 运行离线检查
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
(cd packages/atlink-web && npm test)
(cd npm/@artec/atlink && npm test) # 依赖上一步构建出的 target/debug/atlink
```

典型 CLI 流程：

```bash
# 经 Hub 托管设备授权流绑定（始终锁定为 aal1_hub_hosted）
atlink bind --hub-url https://link.example.com --state-dir ~/.atlink

# 查看本机绑定与账本状态
atlink status --state-dir ~/.atlink

# 桥接 stdio ACP Agent，并将 /@at-project/demo 映射到宿主机目录
atlink run --state-dir ~/.atlink --project demo=/path/to/project -- <agent-cmd> [args...]
```

独立的 `aal2_independent` 主人钥匙只能在终端显式执行 `atlink trust-key --aal2 --pub-key <hex> --sig <b64>` 锚定。

## 测试与真机探针

`cargo test --workspace` 会运行离线测试套件（包含 P0 故障注入门禁）。真机外部 ACP 探针标记为 `#[ignore]`，需要本机已安装对应 Agent；命令见 [P0 冻结实测报告](spec/p0-freeze-report.md) 与 [`crates/atlink-test-hub/README.md`](crates/atlink-test-hub/README.md)。

## 发布 npm CLI

在 macOS 仓库根目录运行。需要 Bun、Node.js、npm、Rust、Xcode 命令行工具、Docker Desktop、cargo-xwin、LLVM 和 LLD。Apple Silicon 机器还需执行一次 `rustup target add x86_64-apple-darwin x86_64-pc-windows-msvc`。Intel Mac 将前一个目标换为 `aarch64-apple-darwin`。发布前用有 @artec 发布权限的账号登录 npmjs，按 npm 提示完成双重验证。

- `bun run release patch`（或 `bun run release 0.4.0`）将同步版本、构建并公开发布五个 npm 包；五包核验通过后，若本机存在 `~/.atlink-release/atlink-update-signing-key.json`，还会自动从线上 `https://cdn.artec.net/atlink/latest.json` 计算下一个递增 `sequence`、签发 `latest.json` 并创建/更新 GitHub Release，触发 `.github/workflows/mirror-r2.yml` 验签核对 npmjs 五包字节后自动上传清单到 Cloudflare R2 CDN。可选 `--notes "更新说明"` 与 `--no-cdn`。
- `bun run update:keygen` 仅在首次需要生成 ATLink 专属离线生产 Ed25519 密钥对时运行（拒绝写入仓库内，私钥保存在仓库外 `0600` 文件）。
- `bun run bump patch` 只改版本，同步根 Cargo.toml、Cargo.lock、五个 package.json 和主包四项可选依赖。随后用 `bun run release` 发布当前版本，避免再次升版。
- `bun run pack:npm` 只构建并校验当前版本，产物在 `dist/npm/<版本>/`。Linux 默认使用 Docker 的 amd64 Rust 镜像，可用 `ATLINK_LINUX_IMAGE` 指定相同工具链的本地 amd64 镜像。
- `bun run release --status` 只读核对当前版本的五个本地包与 npm 公开版本。上传命令报错时会自动核验，只有同版本 SHA-512 一致才继续。若版本仍在暂存审批中，先在 npmjs 核对并处理审批，再续发。
- 若编译失败，修复后用 `bun run release` 重试。若上传中断，保留产物并用 `bun run release --resume` 续发。续发不重新构建。npm 受理后会在产物旁写入 `.accepted` 文件，续发时只核验该包，不重复上传。平台包依次提交后再逐一核验，每个已受理的包最多等待 60 次，每次间隔 10 秒。全部公开且校验一致后才发布主包。
- `bun run test:release` 运行发布脚本测试。

发布顺序为 macOS ARM64、macOS x64、Linux x64、Windows x64，逐个核验 npmjs 上的包后再发布 `@artec/atlink`。脚本使用当前工作区源码，不提交、不推送，也不发布独立的 atlink-web 包。

## 许可证

MIT License — 详见 [`LICENSE`](LICENSE)。
