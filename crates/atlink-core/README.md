# `atlink-core`

English | [中文](README.zh.md)

Strict Sans-I/O Rust protocol core for ATLink v0.

## Responsibilities

`atlink-core` contains only pure protocol logic:

- `short_sas` and Crockford Base32 encoding/validation.
- Ed25519 key handling and canonical signing payloads for binding, key endorsement, permission requests, and approvals.
- Local trust-level adjudication, key-ring endorsement constraints, and permission six-check/single-flight state machines.
- Delivery state machine, persist-before-write permits, reconnect reconciliation, local ACK rules, lease tracking, final text accumulation, and serial cancel guards.
- Outbound scrubbing and cross-platform `/@at-project/<projectId>` path rewriting.
- Wire frames and capability negotiation, `clientConfig` clamping, domain fencing, frame chunking, MCP token gating, relay quota evaluation, and optional extension wire types.

Hard boundaries:

- No network, database, filesystem, process, or async runtime dependencies (no Tokio/Axum/SQLx).
- No agent-name branching and no channel-specific fields.
- No hardcoded platform domains; endpoints are validated through a `DomainFence` built from caller-supplied `hub_url`.

Allowed dependencies are `base64 0.22`, `ring 0.17`, `serde`, `serde_json`, `sha2 0.10`, and `url 2.5`.

## Modules

| Module | Contents |
| --- | --- |
| `sas` | `compute_short_sas`, `short_sas_digest`, `encode_40bit_crockford`, `normalize_user_code`, `CROCKFORD_ALPHABET`. |
| `crypto` | `Ed25519KeyPair`, `Ed25519PublicKey`, `Ed25519Signature`, `verify_ed25519`, signing payload builders/sign/verify helpers, `canonical_json`, `sha256_hex_lower`, hex helpers. |
| `trust` | `AssuranceLevel`, `BindingChannel`, `PendingBindCeremony`, `TrustedKeyRing`, `PermissionPolicy`, `PermissionSingleFlight`, `filter_outbound_permission_options`. |
| `delivery` | `DeliveryRecord`, `DispatchWritePermit`, `HubLeaseTracker`, `evaluate_local_delivery_ack`, `FinalTextAccumulator`, `ProgressStepRing`, `RoomTurnFinalizer`, `SerialTurnCancelGuard`. |
| `scrub` | `OutboundScrubber`, `VirtualPathMapper`, `HostOs`, `DetailLevel`, path validation helpers. |
| `error` | `CoreError`, `ErrorDisposition`, HTTP/WebSocket error classification, `RedactedSecret`, `RedactedBytes`. |
| `wire` | JSON-RPC 2.0 frames, capability negotiation, `ClientConfig`, `DomainFence`, `ChunkReassembler`/`split_into_chunks`, `McpTokenRegistry`, relay quota evaluation, optional device registry/maintenance drain, and `wire::ext` optional extensions (activity, followups, schedules, away, memory, skills, connectors, attachments). |

The public surface is defined in [`src/lib.rs`](src/lib.rs); module-level rustdoc describes each subsystem in detail.

## Example: computing `short_sas`

```rust
use atlink_core::{AssuranceLevel, compute_short_sas, crypto::decode_hex_32};

fn main() -> Result<(), atlink_core::CoreError> {
    let host = decode_hex_32(
        "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f",
    )?;
    let owner = decode_hex_32(
        "202122232425262728292a2b2c2d2e2f303132333435363738393a3b3c3d3e3f",
    )?;

    let sas = compute_short_sas(&host, &owner, AssuranceLevel::Aal1HubHosted);
    assert_eq!(sas, "D9WN-4VHN");
    Ok(())
}
```

The official test vectors live in [`spec/vectors/short_sas_v0.json`](../../spec/vectors/short_sas_v0.json) and are verified by unit tests.

## Testing

```bash
cargo test -p atlink-core
```

The [`invariants_purity`](tests/invariants_purity.rs) test asserts the dependency and source-code boundaries (no I/O dependencies, no hardcoded platform domains, no channel or agent-name special cases) and verifies cross-language crypto vectors.

## Related documentation

- [ATLink v0 protocol specification](../../spec/atlink-v0.md)
- [Optional activity and control extensions](../../spec/activity-v0.md)
- [P0 freeze test report](../../spec/p0-freeze-report.md)
- [Repository README](../../README.md)

## License

MIT License — see the [repository license](../../LICENSE).
