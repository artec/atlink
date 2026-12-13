# `@artec/atlink-web`

ATLink v0 Web / PWA / 小程序（通过极薄 `crypto.subtle` 垫片）前端协议原语库，与 Rust 核心库 `atlink-core` 保持逐字节一致、零外部运行依赖。

## 核心能力

- **8 位核对码（`short_sas`）**：与 `spec/vectors/short_sas_v0.json` 及 `atlink-core` 逐字节对齐的 40-bit Crockford Base32 核对码（`computeShortSas`、`normalizeUserCode`、`shortSasDigest`）。
- **WebCrypto Ed25519 签名与验签**：支持设备绑定确认（`signBindConfirm` / `verifyBindConfirm`）、远程权限双向签名与 `allow_always` 过滤（`filterOutboundPermissionOptions`、`verifyPermissionRequest`、`signPermissionApproval`、`buildAcpPermissionResponse`）以及密钥背书（`signKeyEndorsement` / `verifyKeyEndorsement`）。
- **帧长 Clamp 与分片重组**：与 `atlink-core` 一致的 `clampClientConfig`、`chunkPayloadLimitForFrame`、`splitIntoChunks` 与有界防 DoS 重组器 `ChunkReassembler`。

## 安装

```bash
npm install @artec/atlink-web
```

## 快速示例

```ts
import {
  computeShortSas,
  decodeHex32,
  exportEd25519PublicKeyRaw,
  generateEd25519KeyPair,
  signBindConfirm,
} from "@artec/atlink-web";

const ownerPair = await generateEd25519KeyPair(false);
const ownerPub = await exportEd25519PublicKeyRaw(ownerPair.publicKey);
const hostPub = decodeHex32("<64-hex-host-signing-pub-key>");

const sigB64 = await signBindConfirm(
  ownerPair.privateKey,
  hostPub,
  ownerPub,
  "aal1_hub_hosted",
);
const sas = await computeShortSas(hostPub, ownerPub, "aal1_hub_hosted");
console.log({ sas, sigB64 });
```

## 运行环境要求

- 浏览器 / PWA：支持标准 WebCrypto `Ed25519` 与 `SHA-256`。
- Node.js：`>= 20.0.0`（ESM）。
- 微信小程序：通过 `wx.getRandomValues` + `@noble/ed25519` / `@noble/hashes` 注入极薄 `globalThis.crypto.subtle` 垫片后直接复用本包。

## 许可证

MIT License — 详见 [LICENSE](./LICENSE)。
