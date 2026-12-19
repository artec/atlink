# ATLink

English | [中文](README.zh.md)

Open reverse-dial ACP protocol, Sans-I/O Rust protocol core, blocking native client, and generic bridge CLI for connecting local AI agents.

To connect a local agent, start with [Connect a local agent to my.at.cn](docs/connect-my.md).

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
| [`crates/atlink-cli`](crates/atlink-cli/README.md) | `atlink` CLI with `bind`, `trust-key`, `run`, and `status`; bridges any stdio ACP agent via `-- <agent-cmd> [args...]`. |
| [`crates/atlink-test-hub`](crates/atlink-test-hub/README.md) | P0 fault-injection test Hub fixture: crash windows, lease arbitration, malicious-bind hooks, MCP gates, and room sync checks. |
| [`packages/atlink-web`](packages/atlink-web/README.md) | Zero-runtime-dependency Web/Node library sharing `short_sas`, WebCrypto Ed25519, and frame chunking with the Rust core. |
| [`npm/@artec/atlink`](npm/@artec/atlink/package.json) | npm launcher package and platform-specific `optionalDependencies` skeleton for `npx @artec/atlink`. |
| [`spec/`](spec/atlink-v0.md) | Protocol specification, optional extension specification, golden vectors, and the P0 freeze report. |

## Documentation

- [Connect a local agent to my.at.cn](docs/connect-my.md)
- [ATLink v0 protocol specification](spec/atlink-v0.md)
- [Optional activity and control extensions](spec/activity-v0.md)
- [short_sas cross-language vectors](spec/vectors/short_sas_v0.json)
- [Activity extension golden vectors](spec/vectors/activity_v0.json)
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
