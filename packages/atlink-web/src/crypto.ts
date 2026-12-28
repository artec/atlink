// 基于标准 WebCrypto Ed25519 的双向规范签名与验签封装（规范 §2.1、§7.2）。

import { type AssuranceLevel, assertAssuranceLevel } from "./sas.ts";

const UTF8 = new TextEncoder();

/** Ed25519 RFC 8410 PKCS#8 v1 固定 16 字节 DER 前缀，后接 32 字节原始私钥种子。 */
const ED25519_PKCS8_PREFIX = new Uint8Array([
  0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06,
  0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04, 0x20,
]);

/** 权限请求签名输入（对应 `ATLINK-PERM-REQ-V0`）。 */
export interface PermRequestSignInput {
  agentId: string;
  sessionId: string;
  permRequestId: string;
  toolCallId: string;
  summarySha256: string;
  canonicalOptionsJson: string;
  expiresAtMs: number;
}

/** 主人审批响应签名输入（对应 `ATLINK-APPROVAL-V0`）。 */
export interface PermApprovalSignInput {
  agentId: string;
  sessionId: string;
  permRequestId: string;
  toolCallId: string;
  optionId: string;
  summarySha256: string;
  expiresAtMs: number;
}

/** ACP 权限选项结构。 */
export interface PermissionOption {
  optionId: string;
  name: string;
  kind: string;
}

/** 标准 ACP 权限响应结构（对应规范 §7.2）。 */
export interface AcpPermissionResponse {
  outcome: {
    outcome: "selected";
    optionId: string;
  };
  _meta: {
    "cn.at/approvalSig": string;
    "cn.at/approvalKeyId": string;
    "cn.at/summarySha256": string;
  };
}

/** 将字节数组编码为小写十六进制字符串。 */
export function encodeHexLower(bytes: Uint8Array): string {
  let out = "";
  for (let i = 0; i < bytes.length; i++) {
    out += bytes[i].toString(16).padStart(2, "0");
  }
  return out;
}

/** 将十六进制字符串严格解码为字节数组。 */
export function decodeHex(hex: string): Uint8Array {
  if (hex.length % 2 !== 0 || !/^[0-9a-fA-F]*$/.test(hex)) {
    throw new Error("十六进制格式非法");
  }
  const out = new Uint8Array(hex.length / 2);
  for (let i = 0; i < out.length; i++) {
    out[i] = Number.parseInt(hex.slice(i * 2, i * 2 + 2), 16);
  }
  return out;
}

/** 将 64 字符十六进制字符串解码为 32 字节数组。 */
export function decodeHex32(hex: string): Uint8Array {
  const bytes = decodeHex(hex);
  if (bytes.length !== 32) {
    throw new Error(`期望 32 字节公钥，实际 ${bytes.length} 字节`);
  }
  return bytes;
}

/** 将字节数组编码为标准 Base64（兼容浏览器与 Node.js）。 */
export function encodeBase64(bytes: Uint8Array): string {
  let binary = "";
  const chunk = 0x8000;
  for (let i = 0; i < bytes.length; i += chunk) {
    binary += String.fromCharCode(...bytes.subarray(i, i + chunk));
  }
  return globalThis.btoa(binary);
}

/** 严格解码标准 Base64 为字节数组。 */
export function decodeBase64(encoded: string): Uint8Array {
  const trimmed = encoded.trim();
  if (trimmed.length % 4 !== 0 || !/^[A-Za-z0-9+/]*={0,2}$/.test(trimmed)) {
    throw new Error("Base64 格式非法");
  }
  const binary = globalThis.atob(trimmed);
  const out = new Uint8Array(binary.length);
  for (let i = 0; i < binary.length; i++) {
    out[i] = binary.charCodeAt(i);
  }
  return out;
}

/** 计算 SHA-256 原始 32 字节摘要。 */
export async function sha256Bytes(data: Uint8Array): Promise<Uint8Array> {
  const buf = await globalThis.crypto.subtle.digest("SHA-256", asBufferSource(data));
  return new Uint8Array(buf);
}

/** 计算 SHA-256 小写十六进制摘要（用于 `summarySha256`）。 */
export async function sha256HexLower(data: Uint8Array | string): Promise<string> {
  const raw = typeof data === "string" ? UTF8.encode(data) : data;
  return encodeHexLower(await sha256Bytes(raw));
}

/** 派生与 Rust `Ed25519PublicKey::default_key_id` 一致的 `keyId`。 */
export async function deriveDefaultKeyId(pubRaw32: Uint8Array): Promise<string> {
  assertBytesLen(pubRaw32, 32, "pubRaw32");
  const hex = await sha256HexLower(pubRaw32);
  return `ed25519:${hex.slice(0, 32)}`;
}

/** 递归按键名严格字典序序列化为紧凑 JSON（与 Rust `canonical_json` 逐字节一致）。 */
export function canonicalJson(value: unknown): string {
  return JSON.stringify(sortJsonValue(value));
}

function sortJsonValue(value: unknown): unknown {
  if (Array.isArray(value)) {
    return value.map(sortJsonValue);
  }
  if (value !== null && typeof value === "object") {
    const record = value as Record<string, unknown>;
    const sorted: Record<string, unknown> = {};
    const keys = Object.keys(record).sort((a, b) => (a < b ? -1 : a > b ? 1 : 0));
    for (const k of keys) {
      if (record[k] !== undefined) {
        sorted[k] = sortJsonValue(record[k]);
      }
    }
    return sorted;
  }
  return value;
}

/** 生成浏览器/Node.js 通用 WebCrypto Ed25519 密钥对。 */
export async function generateEd25519KeyPair(extractable = true): Promise<CryptoKeyPair> {
  return (await globalThis.crypto.subtle.generateKey(
    { name: "Ed25519" },
    extractable,
    ["sign", "verify"],
  )) as CryptoKeyPair;
}

/** 导出 32 字节原始 Ed25519 公钥。 */
export async function exportEd25519PublicKeyRaw(publicKey: CryptoKey): Promise<Uint8Array> {
  const buf = await globalThis.crypto.subtle.exportKey("raw", publicKey);
  return new Uint8Array(buf);
}

/** 导入 32 字节原始 Ed25519 公钥用于验签。 */
export async function importEd25519PublicKeyRaw(raw32: Uint8Array): Promise<CryptoKey> {
  assertBytesLen(raw32, 32, "raw32");
  return globalThis.crypto.subtle.importKey(
    "raw",
    asBufferSource(raw32),
    { name: "Ed25519" },
    true,
    ["verify"],
  );
}

/** 导出 PKCS#8 Ed25519 私钥字节。 */
export async function exportEd25519PrivateKeyPkcs8(privateKey: CryptoKey): Promise<Uint8Array> {
  const buf = await globalThis.crypto.subtle.exportKey("pkcs8", privateKey);
  return new Uint8Array(buf);
}

/** 从 PKCS#8 DER 字节导入 Ed25519 私钥。 */
export async function importEd25519PrivateKeyPkcs8(
  pkcs8: Uint8Array,
  extractable = false,
): Promise<CryptoKey> {
  return globalThis.crypto.subtle.importKey(
    "pkcs8",
    asBufferSource(pkcs8),
    { name: "Ed25519" },
    extractable,
    ["sign"],
  );
}

/** 从 32 字节 RFC 8032 原始种子导入 Ed25519 私钥（用于跨端确定性互测）。 */
export async function importEd25519PrivateKeyFromSeed(
  seed32: Uint8Array,
  extractable = false,
): Promise<CryptoKey> {
  assertBytesLen(seed32, 32, "seed32");
  const pkcs8 = new Uint8Array(ED25519_PKCS8_PREFIX.length + 32);
  pkcs8.set(ED25519_PKCS8_PREFIX, 0);
  pkcs8.set(seed32, ED25519_PKCS8_PREFIX.length);
  return importEd25519PrivateKeyPkcs8(pkcs8, extractable);
}

/** 构造 `ATLINK-BIND-CONFIRM-V0` 规范签名原文。 */
export function bindConfirmPayload(
  hostSigningPubKeyRaw32: Uint8Array,
  ownerApprovalPubKeyRaw32: Uint8Array,
  boundAssuranceLevel: AssuranceLevel,
): Uint8Array {
  assertBytesLen(hostSigningPubKeyRaw32, 32, "hostSigningPubKeyRaw32");
  assertBytesLen(ownerApprovalPubKeyRaw32, 32, "ownerApprovalPubKeyRaw32");
  const level = assertAssuranceLevel(boundAssuranceLevel);
  return UTF8.encode(
    `ATLINK-BIND-CONFIRM-V0\n${encodeHexLower(hostSigningPubKeyRaw32)}\n${encodeHexLower(ownerApprovalPubKeyRaw32)}\n${level}`,
  );
}

/** 构造绑定宿主机公钥的 `ATLINK-ENDORSE-KEY-V0` 规范签名原文（防跨 Agent 重放）。 */
export function keyEndorsementPayload(
  hostSigningPubKeyRaw32: Uint8Array,
  endorserPubKeyRaw32: Uint8Array,
  newPubKeyRaw32: Uint8Array,
  requestedAssuranceLevel: AssuranceLevel,
): Uint8Array {
  assertBytesLen(hostSigningPubKeyRaw32, 32, "hostSigningPubKeyRaw32");
  assertBytesLen(endorserPubKeyRaw32, 32, "endorserPubKeyRaw32");
  assertBytesLen(newPubKeyRaw32, 32, "newPubKeyRaw32");
  const level = assertAssuranceLevel(requestedAssuranceLevel);
  return UTF8.encode(
    `ATLINK-ENDORSE-KEY-V0\n${encodeHexLower(hostSigningPubKeyRaw32)}\n${encodeHexLower(endorserPubKeyRaw32)}\n${encodeHexLower(newPubKeyRaw32)}\n${level}`,
  );
}

/** 构造 `ATLINK-PERM-REQ-V0` 规范签名原文。 */
export function permissionRequestPayload(input: PermRequestSignInput): Uint8Array {
  ensureSafeField("agentId", input.agentId);
  ensureSafeField("sessionId", input.sessionId);
  ensureSafeField("permRequestId", input.permRequestId);
  ensureSafeField("toolCallId", input.toolCallId);
  ensureSafeField("summarySha256", input.summarySha256);
  ensureSafeField("canonicalOptionsJson", input.canonicalOptionsJson);
  ensureNonNegInt("expiresAtMs", input.expiresAtMs);

  return UTF8.encode(
    [
      "ATLINK-PERM-REQ-V0",
      input.agentId,
      input.sessionId,
      input.permRequestId,
      input.toolCallId,
      input.summarySha256,
      input.canonicalOptionsJson,
      String(input.expiresAtMs),
    ].join("\n"),
  );
}

/** 构造 `ATLINK-APPROVAL-V0` 规范签名原文。 */
export function permissionApprovalPayload(input: PermApprovalSignInput): Uint8Array {
  ensureSafeField("agentId", input.agentId);
  ensureSafeField("sessionId", input.sessionId);
  ensureSafeField("permRequestId", input.permRequestId);
  ensureSafeField("toolCallId", input.toolCallId);
  ensureSafeField("optionId", input.optionId);
  ensureSafeField("summarySha256", input.summarySha256);
  ensureNonNegInt("expiresAtMs", input.expiresAtMs);

  return UTF8.encode(
    [
      "ATLINK-APPROVAL-V0",
      input.agentId,
      input.sessionId,
      input.permRequestId,
      input.toolCallId,
      input.optionId,
      input.summarySha256,
      String(input.expiresAtMs),
    ].join("\n"),
  );
}

/** 使用 Ed25519 私钥签名并返回 64 字节原始签名。 */
export async function signEd25519(privateKey: CryptoKey, message: Uint8Array): Promise<Uint8Array> {
  const sig = await globalThis.crypto.subtle.sign(
    { name: "Ed25519" },
    privateKey,
    asBufferSource(message),
  );
  return new Uint8Array(sig);
}

/** 使用 32 字节原始公钥验证 64 字节 Ed25519 签名。 */
export async function verifyEd25519(
  pubRaw32: Uint8Array,
  message: Uint8Array,
  sigRaw64: Uint8Array,
): Promise<boolean> {
  if (pubRaw32.length !== 32 || sigRaw64.length !== 64) {
    return false;
  }
  const key = await importEd25519PublicKeyRaw(pubRaw32);
  return globalThis.crypto.subtle.verify(
    { name: "Ed25519" },
    key,
    asBufferSource(sigRaw64),
    asBufferSource(message),
  );
}

/** 对绑定确认执行签名并返回 Base64。 */
export async function signBindConfirm(
  ownerPrivateKey: CryptoKey,
  hostSigningPubKeyRaw32: Uint8Array,
  ownerApprovalPubKeyRaw32: Uint8Array,
  boundAssuranceLevel: AssuranceLevel,
): Promise<string> {
  const payload = bindConfirmPayload(
    hostSigningPubKeyRaw32,
    ownerApprovalPubKeyRaw32,
    boundAssuranceLevel,
  );
  return encodeBase64(await signEd25519(ownerPrivateKey, payload));
}

/** 校验绑定确认签名。 */
export async function verifyBindConfirm(
  hostSigningPubKeyRaw32: Uint8Array,
  ownerApprovalPubKeyRaw32: Uint8Array,
  boundAssuranceLevel: AssuranceLevel,
  sigBase64: string,
): Promise<boolean> {
  const payload = bindConfirmPayload(
    hostSigningPubKeyRaw32,
    ownerApprovalPubKeyRaw32,
    boundAssuranceLevel,
  );
  return verifyEd25519(ownerApprovalPubKeyRaw32, payload, decodeBase64(sigBase64));
}

/** 对追加钥匙背书执行签名并返回 Base64（绑定宿主机公钥防跨 Agent 重放）。 */
export async function signKeyEndorsement(
  endorserPrivateKey: CryptoKey,
  hostSigningPubKeyRaw32: Uint8Array,
  endorserPubKeyRaw32: Uint8Array,
  newPubKeyRaw32: Uint8Array,
  requestedAssuranceLevel: AssuranceLevel,
): Promise<string> {
  const payload = keyEndorsementPayload(
    hostSigningPubKeyRaw32,
    endorserPubKeyRaw32,
    newPubKeyRaw32,
    requestedAssuranceLevel,
  );
  return encodeBase64(await signEd25519(endorserPrivateKey, payload));
}

/** 校验追加钥匙背书签名。 */
export async function verifyKeyEndorsement(
  hostSigningPubKeyRaw32: Uint8Array,
  endorserPubKeyRaw32: Uint8Array,
  newPubKeyRaw32: Uint8Array,
  requestedAssuranceLevel: AssuranceLevel,
  sigBase64: string,
): Promise<boolean> {
  const payload = keyEndorsementPayload(
    hostSigningPubKeyRaw32,
    endorserPubKeyRaw32,
    newPubKeyRaw32,
    requestedAssuranceLevel,
  );
  return verifyEd25519(endorserPubKeyRaw32, payload, decodeBase64(sigBase64));
}

/** 签发宿主机权限请求签名（`hostSigBase64`）。 */
export async function signPermissionRequest(
  hostPrivateKey: CryptoKey,
  input: PermRequestSignInput,
): Promise<string> {
  const payload = permissionRequestPayload(input);
  return encodeBase64(await signEd25519(hostPrivateKey, payload));
}

/** 校验宿主机发出的 `session/request_permission` 签名（`hostSigBase64`）。 */
export async function verifyPermissionRequest(
  hostPubKeyRaw32: Uint8Array,
  input: PermRequestSignInput,
  hostSigBase64: string,
): Promise<boolean> {
  const payload = permissionRequestPayload(input);
  return verifyEd25519(hostPubKeyRaw32, payload, decodeBase64(hostSigBase64));
}

/** 签发主人审批响应签名（`_meta["cn.at/approvalSig"]`，前端同时拦截 `allow_always`）。 */
export async function signPermissionApproval(
  ownerPrivateKey: CryptoKey,
  input: PermApprovalSignInput,
): Promise<string> {
  if (isForbiddenAllowAlways(input.optionId)) {
    throw new Error("严禁签发 allow_always 权限审批");
  }
  const payload = permissionApprovalPayload(input);
  return encodeBase64(await signEd25519(ownerPrivateKey, payload));
}

/** 校验主人审批响应签名。 */
export async function verifyPermissionApproval(
  ownerPubKeyRaw32: Uint8Array,
  input: PermApprovalSignInput,
  approvalSigBase64: string,
): Promise<boolean> {
  if (isForbiddenAllowAlways(input.optionId)) {
    return false;
  }
  const payload = permissionApprovalPayload(input);
  return verifyEd25519(ownerPubKeyRaw32, payload, decodeBase64(approvalSigBase64));
}

/** 判断选项是否为严禁远程放行的 `allow_always`（同时归一化 `optionId` 与 `kind`）。 */
export function isForbiddenAllowAlways(optionId: string, kind?: string): boolean {
  const normKind = kind?.trim().toLowerCase().replace(/-/g, "_");
  if (normKind === "allow_always") {
    return true;
  }
  return optionId.trim().toLowerCase().replace(/-/g, "_") === "allow_always";
}

/** 过滤出站或展示权限选项列表，剔除 `allow_always`。 */
export function filterOutboundPermissionOptions(
  options: readonly PermissionOption[],
): PermissionOption[] {
  return options.filter((o) => !isForbiddenAllowAlways(o.optionId, o.kind));
}

/** 构造标准 ACP 权限选中响应帧（拒绝 `allow_always`）。 */
export function buildAcpPermissionResponse(params: {
  optionId: string;
  keyId: string;
  summarySha256: string;
  approvalSigBase64: string;
}): AcpPermissionResponse {
  if (isForbiddenAllowAlways(params.optionId)) {
    throw new Error("严禁构造 allow_always 权限响应");
  }
  return {
    outcome: {
      outcome: "selected",
      optionId: params.optionId,
    },
    _meta: {
      "cn.at/approvalSig": params.approvalSigBase64,
      "cn.at/approvalKeyId": params.keyId,
      "cn.at/summarySha256": params.summarySha256,
    },
  };
}

function asBufferSource(bytes: Uint8Array): Uint8Array<ArrayBuffer> {
  const copy = new Uint8Array(bytes.byteLength);
  copy.set(bytes);
  return copy;
}

function assertBytesLen(bytes: Uint8Array, expected: number, label: string): void {
  if (!(bytes instanceof Uint8Array) || bytes.length !== expected) {
    throw new Error(`${label} 长度必须为 ${expected} 字节`);
  }
}

function ensureSafeField(name: string, value: string): void {
  if (!value || /[\r\n\0]/.test(value)) {
    throw new Error(`签名字段 ${name} 为空或包含非法控制字符`);
  }
}

function ensureNonNegInt(name: string, value: number): void {
  if (!Number.isSafeInteger(value) || value < 0) {
    throw new Error(`签名字段 ${name} 必须为非负安全整数`);
  }
}

export type PermissionPreview = {
  actionKind: string;
  riskLevel: string;
  commandPreview: string;
  targetPaths: string[];
  diffSummary?: string;
};

/** 旧卡片沿用原摘要。新卡片按固定次序签入全部展示字段，避免对象键顺序差异。 */
export function permissionSummaryBytes(summaryText: string, preview?: PermissionPreview): Uint8Array {
  const text = preview === undefined ? summaryText : JSON.stringify([
    summaryText, preview.actionKind, preview.riskLevel,
    preview.commandPreview, preview.targetPaths, preview.diffSummary ?? null,
  ]);
  return new TextEncoder().encode(text);
}

/** 只对拒绝选项附言签名，保持旧审批原文兼容。 */
export async function signRejectionReason(privateKey: CryptoKey, approval: string, reason: string) {
  if (!reason || [...reason].length > 200 || /[\x00-\x1f\x7f-\x9f]/u.test(reason))
    throw new Error("invalid_rejection_reason");
  const payload = new TextEncoder().encode(`ATLINK-REJECT-REASON-V0\n${approval}\n${reason}`);
  return encodeBase64(await signEd25519(privateKey,payload));
}
