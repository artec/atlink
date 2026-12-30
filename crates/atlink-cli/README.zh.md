# `atlink-cli`

[English](README.md) | 中文

ATLink v0 的通用 stdio ACP 桥接 CLI 与本机专属 Agent 适配器集合（二进制名：`atlink`）。

## 概览

当前工作区基线为 ATLink **0.5.0**；CLI 与四个平台二进制包必须保持精确同版。

`atlink-cli` 通过 `atlink-client` 将本机 AI Agent 接入 ATLink Hub。通用桥接路径不包含任何 Agent 名称特判：任何 stdio ACP 命令都可以通过 `--` 传入。同时本 crate 内置了 11 个专属适配器（8 个原生 ACP 适配器共享 `acp_runtime` 内核，另含 Codex `app-server`、Claude Code `stream-json` 与 Pi RPC，统一支持多项目工作空间权限、会话控制、按需历史问答、附件与 `atlink-exports/` 产物导出及 `agent_jobs` 定时简报）：[Codex](../../docs/codex.md)、[Claude Code](../../docs/claude.md)、[Grok](../../docs/grok.md)、[Antigravity（`agy`）](../../docs/antigravity.md)、[Gemini CLI](../../docs/gemini.md)、[OpenCode](../../docs/opencode.md)、[Pi](../../docs/pi.md)、[DeepSeek](../../docs/deepseek.md)、[Qoder](../../docs/qoder.md)、[MiniMax](../../docs/minimax.md) 与 [Kimi](../../docs/kimi.md)。本 crate 还提供 `StdioAcpBackend` 库类型，供测试与嵌入式宿主使用。

构建：

```bash
cargo build -p atlink-cli
./target/debug/atlink --help
./target/debug/atlink --version
```

npm 包 `@artec/atlink` 负责安装并启动该二进制；macOS/Linux 与 Windows 一键安装脚本无需 Node.js 即可写入同一套签名的 `~/.atlink/program/` 目录布局。

## 命令

### `atlink` / `atlink open` 与 `atlink connect`

不带参数运行 `atlink`（或 `npx @artec/atlink` / `atlink open`）会自动安装或更新稳定启动器布局 `~/.atlink/program/`（macOS 为 `ATLink.app`，Windows 为 `ATLink.exe`）、在后台拉起常驻服务与 macOS/Windows 原生系统托盘，并打开新版管理页（`http://127.0.0.1:9527/`）。macOS/Linux 可运行 `curl -fsSL https://cdn.artec.net/atlink/install.sh | sh`，Windows PowerShell 可运行 `irm https://cdn.artec.net/atlink/install.ps1 | iex`，无需 Node.js 即可完成同源安装。服务已在运行时直接唤起管理页，停止后再次运行自动重新拉起。加上 `--once`（或 `--temporary`）则进入前台临时连接页而不安装常驻入口。`atlink connect` 用于直接执行终端连接流程。

### `atlink service`

```text
atlink service status|locate|wake|run|start|stop|restart|install|uninstall|update [--state-dir <dir>]
```

查看或控制后台常驻服务与稳定启动器，包括登录自启、脱离终端启动及服务驱动的更新流程。

### `atlink update`

```text
atlink update [--check] [--yes] [--recover] [--state-dir <dir>]
```

检查或安装新版本：校验 Ed25519 签名清单与平台包精确大小/SHA-256，支持暂存、自检、失败回退恢复及 CDN 到 npmjs 的自动回退。后台定时检查在服务启动后延迟运行一次，此后每 24 小时检查一次；自动安装默认关闭，可在管理页或系统托盘中显式开启。

### `atlink migrate`

```text
atlink migrate [preview|apply|resume] [--state-dir <dir>] [--confirm-adapter <id>]
```

预览、应用或续跑旧版 `0.2.x` 状态目录到 `instances/<instanceKey>/` 布局的迁移，可显式确认特定适配器映射。

### `atlink bind`

```text
atlink bind [--hub-url <url>] [--state-dir <dir>] [--machine-label <label>] [--allow-loopback]
```

执行 Hub 托管设备授权流：打印终端二维码与 `userCode`，校验绑定确认签名，展示 `short_sas` 与本机锁定的信任等级，仅在终端交互确认 `[y/N]` 后才落盘身份。

- 绑定结果始终锁定为 `aal1_hub_hosted`。
- `--allow-loopback` 仅用于本地测试，允许回环主机使用明文 `http://`/`ws://`。生产环境禁止使用。
- 落盘前必须在终端显式输入 `[y/N]`。
- 若常驻服务正在运行，`bind` 会先经本机 IPC 安全停止服务，取得独占写权限后完成绑定，并自动恢复常驻服务；随后可按需重新运行 `npx @artec/atlink` 打开管理页。
- 成功后打印 `agentId` 与 `ledgerId`。

### `atlink trust-key`

```text
atlink trust-key --aal2 --pub-key <hex> --sig <b64> [--state-dir <dir>]
```

通过本机终端独立渠道锚定 `aal2_independent` 主人审批公钥。命令要求已有绑定并显式指定 `--aal2`，校验提供的确认签名，要求终端完成 SAS `[y/N]` 确认，并打印派生出的 `keyId`。

### `atlink run`

```text
atlink run [--state-dir <dir>] [--project <id>=<dir>]... [--detail summary|detailed]
           [--strict-zero-hub-tcb] [--conflict reject|takeover] [--allow-loopback]
           -- <agent-cmd> [args...]
```

启动反向拨号客户端并桥接指定的 stdio ACP Agent 进程。

| 选项 | 默认值 | 说明 |
| --- | --- | --- |
| `--state-dir <dir>` | `$ATLINK_STATE_DIR` 或 `~/.atlink` | 本机身份与账本目录。 |
| `--project <id>=<dir>` | 无 | 注册虚拟项目映射，将 `/@at-project/<id>` 映射到 `<dir>`。可重复指定；未注册项目返回 JSON-RPC `-32602`。 |
| `--detail <level>` | `summary` | 出站脱敏详细级别：`summary` 或 `detailed`。 |
| `--strict-zero-hub-tcb` | 关闭 | 拒绝一切 `aal1_hub_hosted` 远端权限审批，仅接受 `aal2_independent`。 |
| `--conflict <policy>` | `reject` | 租约冲突策略：`reject` 或 `takeover`。 |
| `--allow-loopback` | 关闭 | 仅允许本地测试使用回环明文 HTTP/WS。 |
| `-- <agent-cmd> [args...]` | 必填 | 要启动并桥接的外部 stdio ACP 命令；其 stderr 会被透传到终端。 |

子进程使用按行分隔的 JSON-RPC 2.0。桥接器处理 `initialize`、`session/new`、`session/load`/`session/resume`、`session/prompt`、权限请求以及流式 `session/update` 事件。默认 `summary` 脱敏会移除工具载荷中的 `rawInput`、`rawOutput`、`locations`、`diff`、`terminalOutput` 等字段，并擦除出站字符串中已注册项目根路径与 `$HOME`。

### 定时任务管理

```text
atlink codex-tasks list | enable <id> | pause <id> [--state-dir <dir>] [--instance-key <key>]
atlink claude-tasks list | enable <id> | pause <id> [--state-dir <dir>] [--instance-key <key>]
atlink grok-tasks list | enable <id> | pause <id> [--state-dir <dir>] [--instance-key <key>]
atlink agy-tasks list | enable <id> | pause <id> [--state-dir <dir>] [--instance-key <key>]
atlink gemini-tasks list | enable <id> | pause <id> [--state-dir <dir>] [--instance-key <key>]
atlink opencode-tasks list | enable <id> | pause <id> [--state-dir <dir>] [--instance-key <key>]
atlink pi-tasks list | enable <id> | pause <id> [--state-dir <dir>] [--instance-key <key>]
atlink deepseek-tasks list | enable <id> | pause <id> [--state-dir <dir>] [--instance-key <key>]
atlink qoder-tasks list | enable <id> | pause <id> [--state-dir <dir>] [--instance-key <key>]
atlink minimax-tasks list | enable <id> | pause <id> [--state-dir <dir>] [--instance-key <key>]
atlink kimi-tasks list | enable <id> | pause <id> [--state-dir <dir>] [--instance-key <key>]
```

查看、本机确认启用或暂停对应适配器独立 SQLite 数据库中的定时任务（状态目录下分别为 `codex-jobs.sqlite`、`claude-jobs.sqlite`、`grok-jobs.sqlite`、`agy-jobs.sqlite`、`gemini-jobs.sqlite`、`opencode-jobs.sqlite`、`pi-jobs.sqlite`、`deepseek-jobs.sqlite`、`qoder-jobs.sqlite`、`minimax-jobs.sqlite`、`kimi-jobs.sqlite`）。同一助手登记多个实例时，可用 `--instance-key <key>` 指定具体实例。

### `atlink status`

```text
atlink status [--state-dir <dir>]
```

打印本地绑定与账本摘要字段：

```text
hubUrl
agentId
ledgerId
tokenPresent
lastCommittedLeaseEpoch
pendingFinalizedCount
anchoredKeysCount
```

### `--version`、`--help`

打印 CLI 版本或用法说明并成功退出。

## 环境变量

| 变量 | 使用方 | 说明 |
| --- | --- | --- |
| `ATLINK_HUB_URL` | `bind` | 未指定 `--hub-url` 时的默认 Hub 基础 URL。内置默认值：`https://link.at.cn`。 |
| `ATLINK_STATE_DIR` | 所有命令 | 未指定 `--state-dir` 时的默认状态目录。 |
| `HOME` / `USERPROFILE` | 所有命令 | 默认状态目录（`<home>/.atlink`）的基础路径，以及 `run` 中 `$HOME` 路径脱敏的基准。 |
| `HOSTNAME` | `bind` | 默认 `--machine-label`；缺失时回退为 `local-machine`。 |
| `ATLINK_BIN_PATH` | `@artec/atlink` npm 启动器 | 覆盖 Node.js 启动器使用的二进制路径，不由此 Rust 二进制读取。 |

状态文件位于状态目录下的 `identity.json` 与 `ledger.sqlite`（含 `-wal`/`-shm` 文件），在 Unix 平台受 `0700`/`0600` 权限保护。

## 示例

```bash
# 构建
cargo build -p atlink-cli

# 经 Hub 托管设备授权流绑定（锁定 aal1_hub_hosted）
./target/debug/atlink bind --hub-url https://link.example.com --state-dir ~/.atlink

# 查看绑定与账本状态
./target/debug/atlink status --state-dir ~/.atlink

# 桥接任意 stdio ACP Agent，将宿主机目录暴露为 /@at-project/demo
./target/debug/atlink run --state-dir ~/.atlink \
  --project demo=/path/to/project \
  -- <agent-cmd> [args...]

# 绑定后在本机终端锚定独立主人钥匙
./target/debug/atlink trust-key --aal2 \
  --pub-key <64-hex> --sig <base64> --state-dir ~/.atlink
```

## 安全说明

- 网页/小程序设备绑定绝不会产生 `aal2_independent`；该等级只能在本地使用 `trust-key --aal2` 锚定。
- 令牌与票据只通过 `Authorization: Bearer` 请求头传输，并用 `RedactedSecret` 包装，避免通过日志/Debug 输出泄漏。
- 权限请求会剔除 `allow_always` 选项，并执行本机六检与单飞裁决。
- `--allow-loopback` 严格限于本地测试；生产 `hub_url` 必须为 `https://`。
- 持久化状态依赖本机身份密钥与账本，详见 [`atlink-client` README](../atlink-client/README.md)。

## 测试

```bash
cargo test -p atlink-cli
```

离线测试会拉起模拟 stdio ACP 子进程，覆盖 initialize、session、update、权限往返，以及子进程思考期间的心跳输出。

## 相关文档

- [ATLink v0 协议规范](../../spec/atlink-v0.md)
- [客户端 crate README](../atlink-client/README.md)
- [核心 crate README](../atlink-core/README.md)
- [测试 Hub README](../atlink-test-hub/README.md)
- [仓库 README](../../README.md)

## 许可证

MIT License — 详见[仓库许可证](../../LICENSE)。
