# `atlink-core`

[English](README.md) | 中文

ATLink v0 的严格无 I/O（Sans-I/O）Rust 协议核心库。

## 职责

`atlink-core` 只包含纯协议逻辑：

- `short_sas` 与 Crockford Base32 编解码、校验。
- Ed25519 密钥处理，以及设备绑定、钥匙背书、权限请求与审批的规范签名原文构造和验签。
- 本机信任等级单方裁定、钥匙环背书约束、权限六检与单飞状态机。
- 投递状态机、写前落盘许可、重连对账、本机 ACK 规则、租约跟踪、正文累积与串行取消守卫。
- 出站脱敏与跨平台 `/@at-project/<projectId>` 双向路径重写。
- 线缆帧与能力协商、`clientConfig` 硬围栏、域名围栏、分片重组、MCP 令牌门控、接力配额评估及可选扩展线缆类型。

硬边界：

- 零网络、数据库、本机文件系统、进程或异步运行时依赖（无 Tokio/Axum/SQLx）。
- 不按 Agent 名称分支，不包含渠道专有字段。
- 不硬编码任何平台域名；端点由调用方注入的 `hub_url` 构建 `DomainFence` 进行校验。

允许的依赖为 `base64 0.22`、`ring 0.17`、`serde`、`serde_json`、`sha2 0.10`、`url 2.5`。

## 模块

| 模块 | 内容 |
| --- | --- |
| `sas` | `compute_short_sas`、`short_sas_digest`、`encode_40bit_crockford`、`normalize_user_code`、`CROCKFORD_ALPHABET`。 |
| `crypto` | `Ed25519KeyPair`、`Ed25519PublicKey`、`Ed25519Signature`、`verify_ed25519`、签名原文构造与签名/验签辅助函数、`canonical_json`、`sha256_hex_lower`、十六进制辅助函数。 |
| `trust` | `AssuranceLevel`、`BindingChannel`、`PendingBindCeremony`、`TrustedKeyRing`、`PermissionPolicy`、`PermissionSingleFlight`、`filter_outbound_permission_options`。 |
| `delivery` | `DeliveryRecord`、`DispatchWritePermit`、`HubLeaseTracker`、本机 ACK 评估函数、`FinalTextAccumulator`、`ProgressStepRing`、`RoomTurnFinalizer`、`SerialTurnCancelGuard`。 |
| `scrub` | `OutboundScrubber`、`VirtualPathMapper`、`HostOs`、`DetailLevel` 与路径校验辅助函数。 |
| `error` | `CoreError`、`ErrorDisposition`、HTTP/WebSocket 错误三分类、`RedactedSecret`、`RedactedBytes`。 |
| `wire` | JSON-RPC 2.0 帧、能力协商、`ClientConfig`、`DomainFence`、`ChunkReassembler`/`split_into_chunks`、`McpTokenRegistry`、接力配额评估、可选设备登记与维护排空，以及 `wire::ext` 可选扩展（activity、followup、schedules、away、memory、skills、connectors、attachments）。 |

公开导出面见 [`src/lib.rs`](src/lib.rs)；各子系统的详细说明见模块级 rustdoc。

## 示例：计算 `short_sas`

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

官方测试向量见 [`spec/vectors/short_sas_v0.json`](../../spec/vectors/short_sas_v0.json)，由单元测试校验。

## 测试

```bash
cargo test -p atlink-core
```

[`invariants_purity`](tests/invariants_purity.rs) 测试会校验依赖与源码边界（无 I/O 依赖、无硬编码平台域名、无渠道或 Agent 名称特判），并验证跨语言密码学向量。

## 相关文档

- [ATLink v0 协议规范](../../spec/atlink-v0.md)
- [可选动态与控制扩展](../../spec/activity-v0.md)
- [P0 冻结实测报告](../../spec/p0-freeze-report.md)
- [仓库 README](../../README.md)

## 许可证

MIT License — 详见[仓库许可证](../../LICENSE)。
