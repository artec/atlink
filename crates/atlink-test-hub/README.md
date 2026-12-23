# `atlink-test-hub`

English | [中文](README.zh.md)

Fault-injection test Hub fixture for ATLink v0 P0 gates. Test-only; not a production Hub.

## Overview

`atlink-test-hub` is a blocking Rust test fixture built on `std::net`, `tungstenite`, and a SQLite store. It binds HTTP and WebSocket listeners to `127.0.0.1:0` and persists state to a caller-provided SQLite database path so a Hub instance can be stopped and restarted against the same database to exercise crash and reconciliation paths.

It is used by `p0_freeze_gates` and `live_external_acp` integration tests and depends on `atlink-core`, `atlink-client`, and `atlink-cli`.

## Public API

### `server` module

- `TestHub::start(db_path, owner_keypair)`: start a test Hub on ephemeral loopback HTTP and WS ports.
- `TestHub::hub_url()`: returns `http://127.0.0.1:<port>`.
- `TestHub::db_path()`: returns the SQLite database path for restart tests.
- `TestHub::send_to_agent(agent_id, HubWsCommand)`: send a control command to an online agent.
- `TestHub::request_turn_cancel(agent_id, session_id, turn_card_turn_token)`: evaluate the serial cancel guard and forward `session/cancel` only when the `turnToken` matches.
- `TestHub::evaluate_relay(&RelayDispatchContext)`: evaluate relay quota decisions.
- `TestHub::stop()`: stop listener threads while retaining the SQLite database.

Test hooks and shared state (`HubSharedState`) include:

- `EvilBindMode`: replace the first owner key, inject a forged `claimedAssuranceLevel`, or sign with a chosen assurance level.
- `HubWsCommand`: `SendFrame`, `DispatchDelivery { delivery_id, crash }`, and `CloseWithCode { code, reason }`.
- `DispatchCrashPoint`: `None`, `BeforeTxCommit`, `AfterTxCommitBeforeWsFirstByte`, and `AfterWsWriteBeforeAck`.
- `AgentObservedEvents`: byte write counts, lifecycle ready counts, cancel frame counts, received frames, drafts, and chunk negotiation state.
- Controls for tickets, lease trackers, MCP token registry, active-turn flags, cancel guard, relay policy, auto-dispatch, and permission responders.

### `store` module

`HubStore` persists:

- `agents`: agent credentials, owner mapping, revocation flag, and lease metadata.
- `deliveries`: queued/acknowledged/finalized/unknown delivery state machine records.
- `room_members`: room membership for northbound sync authorization checks.
- `room_history`: the only permanent history written by `commit_turn_finalized`.

Key methods include `open`, `upsert_agent`, `revoke_agent`, `lookup_agent_by_token`, `agent_lease_meta`, `save_agent_lease_meta`, `enqueue_delivery`, `persist_before_write_dispatch`, `apply_delivery_ack`, `commit_turn_finalized`, `reconcile_agent_deliveries`, `delivery_state`, `list_deliveries`, `add_room_member`, `is_room_member`, and `query_room_history_after`.

## HTTP and WebSocket surface

The fixture implements the minimal Hub endpoints needed by P0 tests:

| Method | Path | Purpose |
| --- | --- | --- |
| `POST` | `/link/v0/device/authorize` | Start device authorization; returns a fixed test code and loopback verification URI. |
| `POST` | `/link/v0/device/token` | Return a confirmed token response, with optional malicious-bind hooks. |
| `POST` | `/link/v0/endpoint` | Validate the bearer `agentToken`, issue a short-lived ticket, and return WS URL/client config. |
| `POST` | `/mcp/v0` | Evaluate MCP token state, method, tool name, active turn, and mention count. |
| `GET` | `/rooms/:id/sync?afterSeq=<n>` | Require the `x-user-id` header to identify a room member; otherwise return `403`. |
| WS | `/link/v0/ws` | Authenticate the handshake with `Authorization: Bearer <connectTicket>`, apply lease arbitration, return `x-atlink-lease-epoch`, and run the initialize/ready/frame loop. |

The fixture uses plain HTTP/WS on loopback, fixed test user codes and tokens, and deliberately permissive test hooks. Never expose it or treat it as a production Hub.

## Running the tests

```bash
# All offline P0 fault-injection gates
cargo test -p atlink-test-hub
cargo test -p atlink-test-hub --test p0_freeze_gates

# Live external ACP probes (ignored by default; require local agents)
cargo test -p atlink-test-hub --test live_external_acp -- --ignored --nocapture

# Run a single live probe
cargo test -p atlink-test-hub --test live_external_acp live_gate6_agy_acp_roundtrip -- --ignored --nocapture
cargo test -p atlink-test-hub --test live_external_acp live_gate6_gemini_acp_roundtrip -- --ignored --nocapture
cargo test -p atlink-test-hub --test live_external_acp live_gate6_codex_acp_roundtrip -- --ignored --nocapture
cargo test -p atlink-test-hub --test live_external_acp live_gate6_grok_acp_roundtrip -- --ignored --nocapture
cargo test -p atlink-test-hub --test live_external_acp live_gate6_opencode_acp_roundtrip -- --ignored --nocapture
cargo test -p atlink-test-hub --test live_external_acp live_gate6_pi_rpc_roundtrip -- --ignored --nocapture
cargo test -p atlink-test-hub --test live_external_acp live_gate6_deepseek_acp_roundtrip -- --ignored --nocapture
cargo test -p atlink-test-hub --test live_external_acp live_gate6_qoder_acp_roundtrip -- --ignored --nocapture
cargo test -p atlink-test-hub --test live_external_acp live_gate6_minimax_acp_roundtrip -- --ignored --nocapture
cargo test -p atlink-test-hub --test live_external_acp live_gate6_kimi_acp_roundtrip -- --ignored --nocapture
```

The live suite includes probes for `agy acp`, `gemini --acp`, `codex-acp`, `grok agent stdio`, `opencode acp`, `pi --mode rpc`, `dsh acp`, `qodercli --acp`, `mcode acp`, `kimi acp`, and `local_claude_roundtrip` (used by `claude_local.py`). See the [P0 freeze report](../../spec/p0-freeze-report.md) for the gate-to-test matrix and observed results.

## Related documentation

- [ATLink v0 protocol specification](../../spec/atlink-v0.md)
- [P0 freeze test report](../../spec/p0-freeze-report.md)
- [Core crate README](../atlink-core/README.md)
- [Client crate README](../atlink-client/README.md)
- [CLI crate README](../atlink-cli/README.md)
- [Repository README](../../README.md)

## License

MIT License — see the [repository license](../../LICENSE).
