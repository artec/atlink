# ATLink

English | [中文](README.zh.md)

Open reverse-dial ACP protocol, Sans-I/O Rust protocol core, blocking native client, and generic bridge CLI for connecting local AI agents.

中文用户请先看下面这份说明，或打开 [README.zh.md](README.zh.md)。

## ATLink 0.2.0

Dedicated adapters for [Codex](docs/codex.md), [Claude Code](docs/claude.md), [Grok](docs/grok.md), [Antigravity (`agy`)](docs/antigravity.md) and [Gemini CLI](docs/gemini.md) support project and session selection, on-demand Q&A history, attachments, scheduled tasks and briefings. The client checks session and turn identities, expires pending approvals and validates final receipts on reconnect.

The wire protocol stays at **ATLink v0**. Rust integrations constructing `WorkerOutbound::PermissionRequest` must supply `expires_at_ms` (absolute Unix time in milliseconds). When matching this variant, bind the field or use `..`. The CLI and its four platform packages share the same exact version. The web SDK is versioned separately.

## 把电脑上的助手接到 my.at.cn

Claude Code 可直接连接本机 CLI，选择项目和会话、续聊、读取问答、审批工具、接收附件和运行定时简报。详见 [Claude Code 接入说明](docs/claude.md)。

使用 Codex 可直接连接官方 CLI，选择项目和会话、续聊、读取历史、发送附件，并在电脑上批准定时任务和简报追问。详见 [Codex 接入说明](docs/codex.md)。

Grok 可直接连接官方 CLI，选择项目和会话、续聊、读取历史、审批工具、发送附件，并在电脑上批准定时任务和简报追问。详见 [Grok 接入说明](docs/grok.md)。

Antigravity（`agy`）可直接连接官方 ACP，选择项目和会话、续聊、读取历史、审批工具、发送附件，并在电脑上批准定时任务和简报追问。详见 [Antigravity 接入说明](docs/antigravity.md)。

Gemini CLI 可直接连接官方 ACP，选择项目和会话、续聊、读取历史、审批工具、发送附件，并在电脑上批准定时任务和简报追问。详见 [Gemini CLI 接入说明](docs/gemini.md)。

Codex 只是下面的例子。连接页会列出这台电脑上已经装好的助手，你点哪一个，就连接哪一个。

按顺序做。每做完一步，再做下一步。

### 1. 打开终端

按键盘上的 Command 和空格，输入「终端」，按回车。

### 2. 打开连接页

把下面这一行复制到终端里，按回车：

```bash
npx @artec/atlink
```

浏览器会打开「连接电脑助手」。

这个终端窗口不要关。关掉以后，连接会断开。

### 3. 选择文件夹和助手

1. 点「选择文件夹」，选出要让助手工作的文件夹。
2. 点你要连接的助手，例如 Codex。如果列表里没有你要用的助手，说明这台电脑还没有把它装好。

### 4. 连接

点「连接」。

如果是第一次连接：

1. 点「打开确认页」。
2. 登录你要使用的 my.at.cn 账户。
3. 按页面提示确认这台电脑。

确认完成后，不用再回到连接页点第二次。

### 5. 开始对话

连接页出现「已经连上」后，点「打开 my.at.cn」。

在左侧点这台电脑，就可以和刚才选中的助手对话。

不要点「接入新电脑」。那一页只用来查找还没确认的电脑。

### 下次再用

再做第 1 步到第 4 步。已经确认过、并且没有删除的电脑，不用重新确认。

### 如果没有成功

- 页面提示连接失败：再点一次「连接」。
- 左侧没有这台电脑：先看终端窗口是否还开着，再看登录的是不是刚才确认时用的那个账户。
- 这台电脑以前连过别的账户：先在那个账户里删除这台电脑，再重新连接。

## Connect a local agent to my.at.cn

For Claude Code sessions, approvals, attachments and scheduled briefings, see the [Claude Code guide](docs/claude.md).

See the [native Codex adapter guide](docs/codex.md) for project mapping, session history, and shared server support. See the [Grok adapter guide](docs/grok.md) for native ACP sessions, approvals, history, attachments, and scheduled briefings; the reverse-dial round trip was verified with Grok 1.0.116. See the [Antigravity guide](docs/antigravity.md) (verified with `agy` 1.6.1) and the [Gemini CLI guide](docs/gemini.md) (verified with Gemini CLI 0.74.1) for their dedicated ACP adapters.

Codex is only an example below. The connect page lists the assistants already installed on this computer. Click the one you want.

Follow the steps in order.

### 1. Open Terminal

Press Command and Space, type Terminal, then press Return.

### 2. Open the connect page

Copy this line into Terminal and press Return:

```bash
npx @artec/atlink
```

The browser opens **Connect a computer assistant**.

Leave this Terminal window open. Closing it disconnects the assistant.

### 3. Choose a folder and an assistant

1. Click **Choose folder** and pick the folder the assistant should work in.
2. Click the assistant you want, for example Codex. If it is not in the list, it is not installed on this computer yet.

### 4. Connect

Click **Connect**.

If this is the first time:

1. Click **Open confirmation page**.
2. Sign in to the my.at.cn account you want to use.
3. Confirm this computer as the page asks.

After confirmation, you do not need to go back and click a second time.

### 5. Start chatting

When the connect page says it is connected, click **Open my.at.cn**.

Click this computer on the left, then chat with the assistant you selected.

Do not click **Connect a new computer**. That page is only for finding a computer that has not been confirmed yet.

### Next time

Do steps 1 to 4 again. A computer that is already confirmed, and has not been removed, does not need to be confirmed again.

### If it did not work

- If the page says the connection failed, click **Connect** again.
- If this computer is not on the left, check that the Terminal window is still open, and that you signed in with the same account used for confirmation.
- If this computer was connected to another account before, remove it from that account first, then connect again.

The same guide is also in [docs/connect-my.md](docs/connect-my.md). Chinese readers can use [README.zh.md](README.zh.md).

## Overview

ATLink is an MIT-licensed protocol and toolchain for connecting local AI agents to remote collaboration platforms without opening inbound ports. Agents establish an outbound WebSocket connection while preserving ACP v1 (JSON-RPC 2.0) semantics. Optional HTTP MCP and versioned `_meta["cn.at/*"]` extensions are negotiated by capability; unsupported capabilities degrade gracefully.

Core boundaries:

- `atlink-core` is strictly Sans-I/O: no network, database, filesystem, or async runtime dependencies.
- Protocol frames never branch on agent names and never contain channel-specific fields; behavior comes only from standard ACP capabilities and negotiated `_meta["cn.at/*"]` extensions.
- Trust levels are decided locally by the owner's device. Web/mini-program device binding is always locked to `aal1_hub_hosted`; `aal2_independent` can only be anchored through the local terminal channel.
- Tokens and tickets travel only in `Authorization: Bearer` headers. Local state is protected by `0700` directories and `0600` files (on Unix).

## Repository layout

| Path | Description |
| --- | --- |
| [`crates/atlink-core`](crates/atlink-core/README.md) | Sans-I/O protocol core: SAS, Ed25519, trust state machine, delivery ledger rules, outbound scrubbing, wire frames, chunking, MCP gate, relay quotas, and optional extension wire types. |
| [`crates/atlink-client`](crates/atlink-client/README.md) | Blocking native client (no Tokio): device binding, discovery, reverse WebSocket, durable SQLite ledger, worker heartbeat, permission approvals, activity and control pumps. |
| [`crates/atlink-cli`](crates/atlink-cli/README.md) | `atlink` CLI with `open`, `connect`, `bind`, `trust-key`, `run`, `status`, and `*-tasks`; includes dedicated adapters for Codex, Claude Code, Grok, Antigravity, and Gemini CLI, plus generic stdio ACP bridging via `-- <agent-cmd> [args...]`. |
| [`crates/atlink-test-hub`](crates/atlink-test-hub/README.md) | P0 fault-injection test Hub fixture: crash windows, lease arbitration, malicious-bind hooks, MCP gates, and room sync checks. |
| [`packages/atlink-web`](packages/atlink-web/README.md) | Zero-runtime-dependency Web/Node library sharing `short_sas`, WebCrypto Ed25519, and frame chunking with the Rust core. |
| [`npm/@artec/atlink`](npm/@artec/atlink/package.json) | npm launcher package and platform-specific `optionalDependencies` skeleton for `npx @artec/atlink`. |
| [`spec/`](spec/atlink-v0.md) | Protocol specification, optional extension specification, golden vectors, and the P0 freeze report. |

## Documentation

- [Connect a local agent to my.at.cn](#connect-a-local-agent-to-myatcn)
- [ATLink v0 protocol specification](spec/atlink-v0.md)
- [Optional activity and control extensions](spec/activity-v0.md)
- [On-demand conversation history for Agents](spec/session-history-v0.md)
- [short_sas cross-language vectors](spec/vectors/short_sas_v0.json)
- [Activity extension golden vectors](spec/vectors/activity_v0.json)
- [Session history golden vectors](spec/vectors/session_history_v0.json)
- [P0 freeze test report](spec/p0-freeze-report.md)
- [Web toolkit README](packages/atlink-web/README.md)

## Requirements

- Rust `1.98.0` with Edition 2024 (pinned by [`rust-toolchain.toml`](rust-toolchain.toml)).
- Node.js `>= 20.0.0` for `@artec/atlink-web` (ESM).
- Node.js `>= 18.0.0` for the `@artec/atlink` npm launcher.

## Quick start

```bash
# Build the `atlink` CLI binary
cargo build -p atlink-cli
./target/debug/atlink --help

# Run offline checks
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
(cd packages/atlink-web && npm test)
(cd npm/@artec/atlink && npm test) # expects target/debug/atlink built above
```

Typical CLI flow:

```bash
# Bind through the Hub-hosted device flow (always locks aal1_hub_hosted)
atlink bind --hub-url https://link.example.com --state-dir ~/.atlink

# Inspect local binding and ledger state
atlink status --state-dir ~/.atlink

# Bridge a stdio ACP agent, mapping /@at-project/demo to a host directory
atlink run --state-dir ~/.atlink --project demo=/path/to/project -- <agent-cmd> [args...]
```

An independent `aal2_independent` owner key can only be anchored explicitly in the local terminal with `atlink trust-key --aal2 --pub-key <hex> --sig <b64>`.

## Tests and live probes

`cargo test --workspace` runs the offline suites, including the P0 fault-injection gates. Live external ACP probes are marked `#[ignore]` and require locally installed agents; see the [P0 freeze report](spec/p0-freeze-report.md) and [`crates/atlink-test-hub/README.md`](crates/atlink-test-hub/README.md) for commands.

## License

MIT License — see [`LICENSE`](LICENSE).
