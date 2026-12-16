# `atlink-client`

English | [中文](README.zh.md)

Synchronous blocking native client for ATLink v0 (no Tokio).

## Responsibilities

`atlink-client` provides the local, blocking side of ATLink:

- Device authorization flow (`RFC 8628`-style polling), terminal QR rendering, SAS `[y/N]` confirmation, and local trust-level locking.
- `0600` identity persistence and a `0700` state directory, plus a SQLite ledger (`WAL` + `synchronous = FULL`) for deduplication and pending finalization recovery.
- Dynamic endpoint discovery, reverse WebSocket dialing, strict reconnect lifecycle, worker heartbeat checks, and ACK watchdog rules.
- Durable local delivery ACK evaluation, `_cn.at/turn/finalized` resubmission before `_cn.at/lifecycle/ready`, and lease epoch persistence.
- Outbound scrubbing through `OutboundScrubber`, virtual path rewriting, permission request signing, remote approval verification, and local single-flight arbitration.
- An event-driven control pump for negotiated followup, schedule draft, away mode, memory, skills, and connector operations.

This crate is deliberately blocking: it uses `ureq` + `tungstenite` + `rusqlite` and does not introduce Tokio.

## Modules and key APIs

| Module | Key items |
| --- | --- |
| `bind` | `BindOptions`, `BindInteraction`, `TerminalBindInteraction`, `perform_device_bind`, `bind_independent_owner_key`, `render_qr_terminal`, `build_qr_convenience_url`, `ensure_rustls_ring_provider`. |
| `storage` | `BoundIdentity`, `LocalLedger`, `atomic_write_0600`, `ensure_secure_dir_0700`, `generate_random_hex_id`, `IDENTITY_FILE_NAME`, `LEDGER_FILE_NAME`. |
| `backend` | `AgentBackend`, `CancelHandle`, `TurnStreamEvent`, `BackendPermissionRequest`, `PermissionRequester`, `ControlHandle`, `ScheduleAuthority`. |
| `transport` | `ReverseDialConfig`, `ReverseDialRunner`, `discover_endpoint`, `connect_websocket`, `LocalPermissionCommand`, `WorkerHeartbeat`. |
| `error` | `ClientError`. |

`AgentBackend` is the host integration point. The `atlink-cli` crate implements it for arbitrary stdio ACP child processes; other hosts can implement it directly. Capabilities are always exchanged through `initialize`; there is no agent-name special casing.

## Local state

`BoundIdentity::save_to_dir` writes `identity.json` and `LocalLedger::open` creates `ledger.sqlite` (plus `-wal` and `-shm` files) inside the configured state directory.

- The state directory is created and enforced as `0700` on Unix.
- Identity and ledger files are enforced as `0600` on Unix.
- `ledger.sqlite` uses `PRAGMA journal_mode = WAL`, `PRAGMA synchronous = FULL`, and `PRAGMA busy_timeout = 5000`.
- Core tables include `meta`, `deliveries`, `followup_deliveries`, and `pending_finalized`; optional activity queues add `activity_targets`, `activity_queue`, `activity_sources`, and `activity_fences`.

The identity stores the Hub URL, discovery URL, agent ID, optional agent token, ledger ID, instance ID, host signing key (PKCS#8 base64), and the trusted owner key ring.

## Integration sketch

Open existing local state:

```rust
use atlink_client::{BoundIdentity, LocalLedger, ClientError};
use std::path::Path;

fn open_state(state_dir: &Path) -> Result<(), ClientError> {
    let identity = BoundIdentity::load_from_dir(state_dir)?;
    let _ledger = LocalLedger::open(state_dir, &identity.ledger_id)?;
    Ok(())
}
```

Running a reverse-dial client requires an implementation of `AgentBackend`:

```rust
use atlink_client::{ReverseDialConfig, ReverseDialRunner};
use atlink_core::ConflictPolicy;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

// Sketch: `state_dir`, `software`, `scrubber`, and `my_backend` come from the host.
let mut cfg = ReverseDialConfig::new(state_dir, software, scrubber);
cfg.conflict_policy = ConflictPolicy::Reject;

let shutdown = Arc::new(AtomicBool::new(false));
let mut runner = ReverseDialRunner::new(cfg, shutdown);
runner.run(Box::new(my_backend))?; // `my_backend: impl AgentBackend`
```

`ReverseDialConfig::new` defaults to `ConflictPolicy::Reject`, queue capacity `16`, a 256 KiB final-text limit, `allow_loopback = false`, and no reconnect-attempt cap. `allow_loopback` is intended only for loopback tests.

## Binding and trust behavior

- `perform_device_bind` always locks the binding to `aal1_hub_hosted`; any `claimedAssuranceLevel` from the Hub is ignored for adjudication and only reported as a mismatch warning.
- `bind_independent_owner_key` is the explicit local-terminal path for anchoring an `aal2_independent` owner key. It requires the owner's `[y/N]` SAS confirmation.
- `aal1_hub_hosted` keys can never endorse new `aal2_independent` keys.
- When a long-lived credential is revoked (`4001`, `4003`, or discovery `token_revoked`), the client fails closed, cancels active sessions, and clears the stored agent token.
- A short-lived ticket expiry refreshes discovery without discarding the long-lived agent token.

## Testing

```bash
cargo test -p atlink-client
```

Integration tests use loopback listeners and `allow_loopback = true` only as test fixtures.

## Dependencies

`atlink-core`, `ureq 3.3` (rustls no provider + webpki roots), `tungstenite 0.26`, `rustls 0.23` (`ring` backend), `rusqlite 0.40` (bundled), `qrcode 0.14`, `base64`, `ring`, `serde`, `serde_json`, and `url`. There is no Tokio or `aws-lc-rs` dependency.

## Related documentation

- [ATLink v0 protocol specification](../../spec/atlink-v0.md)
- [Optional activity and control extensions](../../spec/activity-v0.md)
- [Core crate README](../atlink-core/README.md)
- [CLI crate README](../atlink-cli/README.md)
- [Repository README](../../README.md)

## License

MIT License — see the [repository license](../../LICENSE).
