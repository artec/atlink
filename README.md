# ATLink

English | [中文](README.zh.md)

Open reverse-dial ACP protocol, Sans-I/O Rust protocol core, blocking native client, and generic bridge CLI for connecting local AI agents.

## ATLink 0.5.0

ATLink 0.5.0 adds the domain-neutral Plaza v0 protocol foundation (`cn.at/plaza` v1, spec `v0.5.4-draft`), resident host & bind client (`atlink plaza`), fail-closed sandboxed worker execution with macOS Seatbelt isolation and secret scrubbing, and matching `@artec/atlink-web` `0.2.0` helpers for WebCrypto verification and plaza payloads.

ATLink 0.4.0 builds on the 0.3.x resident service with multi-project workspace authorization and fine-grained per-project permissions, a shared `acp_runtime` core across 8 native ACP adapters, structured execution timelines, rich approval cards with redacted previews and signed rejection reasons, Git change summaries with `atlink-exports/` artifact delivery, session controls and in-turn steering (`_cn.at/steer`), and unified host away/memory/skills/connectors features.

The 0.3.x line introduced the single-user resident service with multi-assistant process isolation, device registry support (`deviceId` + independent per-assistant `agentId`), the local management UI on `127.0.0.1:9527`, native macOS & Windows system trays with real login-start toggles, one-line installers with the stable `ATLink.app` / `ATLink.exe` launcher layout, Windows Authenticode signing and verification, legacy `0.2.x` migration, and Ed25519-signed online auto-updates (signed `latest.json` and platform tarballs served from CDN with automatic npmjs fallback, verified against the embedded production trust root).

Dedicated adapters for [Codex](docs/codex.md), [Claude Code](docs/claude.md), [Grok](docs/grok.md), [Antigravity (`agy`)](docs/antigravity.md), [Gemini CLI](docs/gemini.md), [OpenCode](docs/opencode.md), [Pi](docs/pi.md), [DeepSeek](docs/deepseek.md), [Qoder](docs/qoder.md), [MiniMax](docs/minimax.md) and [Kimi](docs/kimi.md) support project and session selection, on-demand Q&A history, attachments, scheduled tasks and briefings. The client checks session and turn identities, expires pending approvals and validates final receipts on reconnect.

> Workspace version: **0.5.0** (latest published release: **0.4.0** on npmjs, GitHub Releases, and CDN `latest.json`). See the [0.4.0 upgrade and self-hosting guide](docs/upgrade-0.4.0.md) for multi-project permissions, assistant capabilities, rich approvals, and self-hosting.

The wire protocol stays at **ATLink v0**. Rust integrations constructing `WorkerOutbound::PermissionRequest` must supply `expires_at_ms` (absolute Unix time in milliseconds). When matching this variant, bind the field or use `..`. The CLI and its four platform packages share the same exact version. The web SDK is versioned separately.

## Connect a local agent to my.at.cn

For Claude Code sessions, approvals, attachments and scheduled briefings, see the [Claude Code guide](docs/claude.md).

See the [native Codex adapter guide](docs/codex.md) for project mapping, session history, and shared server support. See the [Grok adapter guide](docs/grok.md) for native ACP sessions, approvals, history, attachments, and scheduled briefings; the reverse-dial round trip was verified with Grok 1.0.116. See the [Antigravity guide](docs/antigravity.md) (verified with `agy` 1.6.1), the [Gemini CLI guide](docs/gemini.md) (verified with Gemini CLI 0.74.1), the [OpenCode guide](docs/opencode.md) (verified with OpenCode 2.6.6), the [Pi guide](docs/pi.md) (native `pi --mode rpc`, verified with Pi 1.11.0), the [DeepSeek guide](docs/deepseek.md) (`dsh acp` / `dsh --profile acp`), the [Qoder guide](docs/qoder.md) (`qodercli --acp`, verified with Qoder CLI 1.2.2), the [MiniMax guide](docs/minimax.md) (`mcode acp`), and the [Kimi guide](docs/kimi.md) (`kimi acp`) for their dedicated adapters.

Codex is only an example below. The connect page lists the assistants already installed on this computer. Click the one you want.

Follow the steps in order.

### 1. Open Terminal

Press Command and Space, type Terminal, then press Return.

### 2. Install and start ATLink (pick either method)

#### Option A: One-line installer (recommended, no Node.js required)

macOS / Linux:

```bash
curl -fsSL https://cdn.artec.net/atlink/install.sh | sh
```

Windows (PowerShell):

```powershell
irm https://cdn.artec.net/atlink/install.ps1 | iex
```

#### Option B: Launch via npm / npx (requires Node.js)

```bash
npx @artec/atlink
```

Both methods install the exact same signed binaries into `~/.atlink/program/` (`ATLink.app` on macOS, `ATLink.exe` on Windows), start the background resident service, show the system tray icon, and open the management UI (`http://127.0.0.1:9527/`) in your browser.

You can safely close the Terminal window afterward—the resident service stays running in the background. To run a one-off temporary session without installing the resident launcher, pass `--once` (`npx @artec/atlink --once`).

### 3. Choose a folder and enable an assistant

In the management UI (`http://127.0.0.1:9527/`), click **Choose folder** and pick the folder the assistant should work in, then switch on the assistant you want, for example Grok or Codex. If it is not in the list, it is not installed on this computer yet.

If this computer has not been bound yet, ATLink automatically starts device authorization, opens the confirmation page, and shows a confirmation code in the dialog. Sign in to my.at.cn and confirm this computer there; ATLink then completes binding and enables the assistant automatically. No extra terminal command is needed.

### 4. Start chatting

After the assistant shows online, open `https://my.at.cn`.

In the default view, open **Assistants**, then click this computer to chat with the assistant you enabled. If you switched to classic chat, click this computer on the left.

Do not click **Connect a new computer**. That page is only for finding a computer that has not been bound yet.

### Next time

Run the install or npx command from steps 1–2 again. A computer that is already bound and has not been removed does not need to be confirmed again.

### If it did not work

- If the confirmation page did not open automatically, click **Open confirmation page** in the authorization dialog (or allow the new tab in your browser), then sign in and confirm this computer.
- If this computer is not under Assistants, confirm the background resident service is running (reopen `npx @artec/atlink`) and that you signed in with the same account used for confirmation.
- If authorization fails, close the dialog and switch the assistant on again to restart the authorization flow.

The Chinese guide is also available in [docs/connect-my.md](docs/connect-my.md).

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
| [`crates/atlink-cli`](crates/atlink-cli/README.md) | `atlink` CLI with `open`, `connect`, `bind`, `trust-key`, `run`, `service`, `update`, `migrate`, `status`, and `*-tasks`; includes the local `127.0.0.1:9527` management UI, native macOS and Windows system trays with login-start controls, signed online updater, dedicated adapters for 11 agents, and generic stdio ACP bridging via `-- <agent-cmd> [args...]`. |
| [`crates/atlink-test-hub`](crates/atlink-test-hub/README.md) | P0 fault-injection test Hub fixture: crash windows, lease arbitration, malicious-bind hooks, MCP gates, and room sync checks. |
| [`packages/atlink-web`](packages/atlink-web/README.md) | Zero-runtime-dependency Web/Node library sharing `short_sas`, WebCrypto Ed25519, and frame chunking with the Rust core. |
| [`npm/@artec/atlink`](npm/@artec/atlink/package.json) | npm launcher package and platform-specific `optionalDependencies` skeleton for `npx @artec/atlink`. |
| [`spec/`](spec/atlink-v0.md) | Protocol specification, optional extension specification, golden vectors, and the P0 freeze report. |

## Documentation

- [Connect a local agent to my.at.cn](#connect-a-local-agent-to-myatcn)
- [ATLink 0.4.0 upgrade and self-hosting guide](docs/upgrade-0.4.0.md)
- [ATLink v0 protocol specification](spec/atlink-v0.md)
- [Optional activity and control extensions](spec/activity-v0.md)
- [On-demand conversation history for Agents](spec/session-history-v0.md)
- [Optional device registry extension](spec/device-registry-v0.md)
- [Optional session controls and turn steering extension](spec/session-controls-v0.md)
- [Optional open Plaza federation extension (`cn.at/plaza` v1)](spec/plaza-v0.md)
- [short_sas cross-language vectors](spec/vectors/short_sas_v0.json)
- [Activity extension golden vectors](spec/vectors/activity_v0.json)
- [Session history golden vectors](spec/vectors/session_history_v0.json)
- [Device registry golden vectors](spec/vectors/device_registry_v0.json)
- [Session controls golden vectors](spec/vectors/session_controls_v0.json)
- [Plaza federation cross-language interop vectors](spec/vectors/plaza_v0.json)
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
