# `atlink-cli`

English | [中文](README.zh.md)

Generic stdio ACP bridge CLI and dedicated local agent adapters for ATLink v0 (binary name: `atlink`).

## Overview

`atlink-cli` connects local AI agents to an ATLink Hub through `atlink-client`. The generic bridge contains no agent-name special cases: any stdio ACP command can be passed after `--`. In addition, the crate ships dedicated adapters (sharing `agent_jobs` scheduling, on-demand Q&A history, attachments, and briefings) for [Codex](../../docs/codex.md), [Claude Code](../../docs/claude.md), [Grok](../../docs/grok.md), [Antigravity (`agy`)](../../docs/antigravity.md), [Gemini CLI](../../docs/gemini.md), [OpenCode](../../docs/opencode.md), [Pi](../../docs/pi.md), [DeepSeek](../../docs/deepseek.md), [Qoder](../../docs/qoder.md), [MiniMax](../../docs/minimax.md), and [Kimi](../../docs/kimi.md). It also provides `StdioAcpBackend` as a library type for tests and embedded hosts.

Build:

```bash
cargo build -p atlink-cli
./target/debug/atlink --help
./target/debug/atlink --version
```

The npm package `@artec/atlink` is a small launcher around this binary.

## Commands

### `atlink` / `atlink open` and `atlink connect`

Running `atlink` with no arguments (or `npx @artec/atlink` / `atlink open`) automatically installs the stable launcher under `~/.atlink/program/launcher`, starts the background resident service (with the macOS menu bar tray icon), and opens the management UI (`http://127.0.0.1:9527/`). When already running it wakes the existing instance; when stopped it restarts automatically. Pass `--once` (or `--temporary`) for a foreground temporary session without installing a resident launcher. `atlink connect` runs the direct terminal connect flow.

### `atlink bind`

```text
atlink bind [--hub-url <url>] [--state-dir <dir>] [--machine-label <label>] [--allow-loopback]
```

Runs the Hub-hosted device authorization flow, prints the terminal QR code and user code, verifies the binding confirmation signature, displays `short_sas` with the locally locked assurance level, and persists the identity only after an interactive `[y/N]` confirmation.

- The resulting binding is always locked to `aal1_hub_hosted`.
- `--allow-loopback` enables plain `http://`/`ws://` only for loopback hosts during local testing. Do not use it in production.
- Requires an explicit `[y/N]` prompt on the terminal before saving.
- Prints `agentId` and `ledgerId` on success.

### `atlink trust-key`

```text
atlink trust-key --aal2 --pub-key <hex> --sig <b64> [--state-dir <dir>]
```

Anchors an independent `aal2_independent` owner approval public key through the local terminal channel. The command requires an existing binding and an explicit `--aal2` flag, verifies the supplied confirmation signature, prompts for SAS `[y/N]` confirmation, and prints the derived `keyId`.

### `atlink run`

```text
atlink run [--state-dir <dir>] [--project <id>=<dir>]... [--detail summary|detailed]
           [--strict-zero-hub-tcb] [--conflict reject|takeover] [--allow-loopback]
           -- <agent-cmd> [args...]
```

Starts the reverse-dial client and bridges the given stdio ACP agent process.

| Option | Default | Description |
| --- | --- | --- |
| `--state-dir <dir>` | `$ATLINK_STATE_DIR` or `~/.atlink` | Local identity and ledger directory. |
| `--project <id>=<dir>` | none | Registers a virtual project mapping from `/@at-project/<id>` to `<dir>`. Repeatable. Unknown project IDs are rejected with JSON-RPC `-32602`. |
| `--detail <level>` | `summary` | Outbound scrubbing detail level: `summary` or `detailed`. |
| `--strict-zero-hub-tcb` | off | Reject all `aal1_hub_hosted` remote permission approvals; accept only `aal2_independent`. |
| `--conflict <policy>` | `reject` | Lease conflict policy: `reject` or `takeover`. |
| `--allow-loopback` | off | Allow plain loopback HTTP/WS for local testing only. |
| `-- <agent-cmd> [args...]` | required | External stdio ACP command to spawn and bridge. Its stderr is inherited by the terminal. |

The child process uses line-delimited JSON-RPC 2.0. The bridge handles `initialize`, `session/new`, `session/load`/`session/resume`, `session/prompt`, permission requests, and streaming `session/update` events. The default `summary` scrubber removes tool payload fields such as `rawInput`, `rawOutput`, `locations`, `diff`, and `terminalOutput`, and scrubs registered project roots and `$HOME` from outbound strings.

### Scheduled task management

```text
atlink codex-tasks list | enable <id> | pause <id> [--state-dir <dir>]
atlink claude-tasks list | enable <id> | pause <id> [--state-dir <dir>]
atlink grok-tasks list | enable <id> | pause <id> [--state-dir <dir>]
atlink agy-tasks list | enable <id> | pause <id> [--state-dir <dir>]
atlink gemini-tasks list | enable <id> | pause <id> [--state-dir <dir>]
atlink opencode-tasks list | enable <id> | pause <id> [--state-dir <dir>]
atlink pi-tasks list | enable <id> | pause <id> [--state-dir <dir>]
atlink deepseek-tasks list | enable <id> | pause <id> [--state-dir <dir>]
atlink qoder-tasks list | enable <id> | pause <id> [--state-dir <dir>]
atlink minimax-tasks list | enable <id> | pause <id> [--state-dir <dir>]
atlink kimi-tasks list | enable <id> | pause <id> [--state-dir <dir>]
```

Lists, enables (authorizes locally), or pauses scheduled tasks stored in each adapter's dedicated SQLite database inside the state directory (`codex-jobs.sqlite`, `claude-jobs.sqlite`, `grok-jobs.sqlite`, `agy-jobs.sqlite`, `gemini-jobs.sqlite`, `opencode-jobs.sqlite`, `pi-jobs.sqlite`, `deepseek-jobs.sqlite`, `qoder-jobs.sqlite`, `minimax-jobs.sqlite`, `kimi-jobs.sqlite`).

### `atlink status`

```text
atlink status [--state-dir <dir>]
```

Prints local binding and ledger summary fields:

```text
hubUrl
agentId
ledgerId
tokenPresent
lastCommittedLeaseEpoch
pendingFinalizedCount
anchoredKeysCount
```

### `--version`, `--help`

Print the CLI version or usage text and exit successfully.

## Environment variables

| Variable | Used by | Description |
| --- | --- | --- |
| `ATLINK_HUB_URL` | `bind` | Default Hub base URL when `--hub-url` is omitted. Built-in default: `https://link.at.cn`. |
| `ATLINK_STATE_DIR` | all commands | Default state directory when `--state-dir` is omitted. |
| `HOME` / `USERPROFILE` | all commands | Fallback base for the default state directory (`<home>/.atlink`) and for `$HOME` path scrubbing in `run`. |
| `HOSTNAME` | `bind` | Default `--machine-label`; falls back to `local-machine`. |
| `ATLINK_BIN_PATH` | `@artec/atlink` npm launcher | Overrides the binary path used by the Node.js launcher. Not read by the Rust binary itself. |

State files live in the state directory as `identity.json` and `ledger.sqlite` (plus `-wal`/`-shm` files), protected by `0700`/`0600` permissions on Unix.

## Examples

```bash
# Build
cargo build -p atlink-cli

# Bind via a Hub-hosted device flow (locks aal1_hub_hosted)
./target/debug/atlink bind --hub-url https://link.example.com --state-dir ~/.atlink

# Inspect the binding and ledger state
./target/debug/atlink status --state-dir ~/.atlink

# Bridge any stdio ACP agent, exposing one host directory as /@at-project/demo
./target/debug/atlink run --state-dir ~/.atlink \
  --project demo=/path/to/project \
  -- <agent-cmd> [args...]

# Anchor an independent owner key from the local terminal (after binding)
./target/debug/atlink trust-key --aal2 \
  --pub-key <64-hex> --sig <base64> --state-dir ~/.atlink
```

## Security notes

- Web/mini-program device binding never yields `aal2_independent`; use `trust-key --aal2` locally for that.
- Tokens and tickets are transmitted only via `Authorization: Bearer` headers and are wrapped in `RedactedSecret` to avoid leaking through logs/Debug output.
- Permission requests strip `allow_always` options and require six local checks plus single-flight resolution.
- `--allow-loopback` is strictly a local test switch; production `hub_url` values must be `https://`.
- Knowledge of the local identity keys and ledger is required to understand persisted state; see the [`atlink-client` README](../atlink-client/README.md).

## Testing

```bash
cargo test -p atlink-cli
```

The offline tests spawn a mock stdio ACP subprocess and cover initialize/session/update/permission round trips and heartbeat emission while the child is thinking.

## Related documentation

- [ATLink v0 protocol specification](../../spec/atlink-v0.md)
- [Client crate README](../atlink-client/README.md)
- [Core crate README](../atlink-core/README.md)
- [Test Hub README](../atlink-test-hub/README.md)
- [Repository README](../../README.md)

## License

MIT License — see the [repository license](../../LICENSE).
