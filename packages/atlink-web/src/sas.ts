// ATLink v0 逐字节 `short_sas` 确定性算法与 Crockford Base32 编解码（规范 §2.2）。
// 严禁在 JS Number 上使用可能触发 32 位移位取模的表达式（如 `<< 32`），全部移位严格落在 1..7。

/** 信任等级规范字面量。 */
export type AssuranceLevel = "aal1_hub_hosted" | "aal2_independent";

/** Crockford Base32 精确 32 字符字母表（剔除 I、L、O、U）。 */
export const CROCKFORD_ALPHABET = "0123456789ABCDEFGHJKMNPQRSTVWXYZ";

const SAS_DOMAIN_PREFIX = new TextEncoder().encode("ATLINK-SAS-V0\n");
const UTF8 = new TextEncoder();

/** 严格校验信任等级字面量。 */
export function assertAssuranceLevel(raw: string): AssuranceLevel {
  if (raw === "aal1_hub_hosted" || raw === "aal2_independent") {
    return raw;
  }
  throw new Error(`非法信任等级: ${raw}`);
}

/** 校验 32 字节 Ed25519 原始公钥长度。 */
function assertPubKey32(bytes: Uint8Array, label: string): void {
  if (!(bytes instanceof Uint8Array) || bytes.length !== 32) {
    throw new Error(`${label} 必须为 32 字节 Uint8Array`);
  }
}

/**
 * 计算 `short_sas` 的完整 32 字节 SHA-256 摘要：
 * `SHA-256(UTF8("ATLINK-SAS-V0\n") || hostPubRaw32 || 0x0A || ownerPubRaw32 || 0x0A || UTF8(level))`
 */
export async function shortSasDigest(
  hostSigningPubKeyRaw32: Uint8Array,
  ownerApprovalPubKeyRaw32: Uint8Array,
  boundAssuranceLevel: AssuranceLevel,
): Promise<Uint8Array> {
  assertPubKey32(hostSigningPubKeyRaw32, "hostSigningPubKeyRaw32");
  assertPubKey32(ownerApprovalPubKeyRaw32, "ownerApprovalPubKeyRaw32");
  const levelBytes = UTF8.encode(assertAssuranceLevel(boundAssuranceLevel));

  const totalLen =
    SAS_DOMAIN_PREFIX.length +
    hostSigningPubKeyRaw32.length +
    1 +
    ownerApprovalPubKeyRaw32.length +
    1 +
    levelBytes.length;
  const input = new Uint8Array(totalLen);
  let offset = 0;
  input.set(SAS_DOMAIN_PREFIX, offset);
  offset += SAS_DOMAIN_PREFIX.length;
  input.set(hostSigningPubKeyRaw32, offset);
  offset += hostSigningPubKeyRaw32.length;
  input[offset++] = 0x0a;
  input.set(ownerApprovalPubKeyRaw32, offset);
  offset += ownerApprovalPubKeyRaw32.length;
  input[offset++] = 0x0a;
  input.set(levelBytes, offset);

  const digestBuf = await globalThis.crypto.subtle.digest("SHA-256", input);
  return new Uint8Array(digestBuf);
}

/**
 * 将 5 字节（40-bit 大端）按规范 §2.2 逐字节 5-bit 切分为 `XXXX-XXXX` Crockford Base32。
 */
export function encode40BitCrockford(prefix5: Uint8Array): string {
  if (!(prefix5 instanceof Uint8Array) || prefix5.length < 5) {
    throw new Error("prefix5 必须至少包含 5 字节");
  }
  const d0 = prefix5[0];
  const d1 = prefix5[1];
  const d2 = prefix5[2];
  const d3 = prefix5[3];
  const d4 = prefix5[4];

  const indices = [
    (d0 >>> 3) & 0x1f,
    ((d0 & 0x07) << 2) | (d1 >>> 6),
    (d1 >>> 1) & 0x1f,
    ((d1 & 0x01) << 4) | (d2 >>> 4),
    ((d2 & 0x0f) << 1) | (d3 >>> 7),
    (d3 >>> 2) & 0x1f,
    ((d3 & 0x03) << 3) | (d4 >>> 5),
    d4 & 0x1f,
  ];

  let out = "";
  for (let i = 0; i < 8; i++) {
    if (i === 4) {
      out += "-";
    }
    out += CROCKFORD_ALPHABET[indices[i]];
  }
  return out;
}

/** 计算 `XXXX-XXXX` 格式 `short_sas`（40-bit 熵）。 */
export async function computeShortSas(
  hostSigningPubKeyRaw32: Uint8Array,
  ownerApprovalPubKeyRaw32: Uint8Array,
  boundAssuranceLevel: AssuranceLevel,
): Promise<string> {
  const digest = await shortSasDigest(
    hostSigningPubKeyRaw32,
    ownerApprovalPubKeyRaw32,
    boundAssuranceLevel,
  );
  return encode40BitCrockford(digest.subarray(0, 5));
}

/** 校验并规范化 8 位 Crockford Base32 `userCode`（严格拒绝 I/L/O/U）。 */
export function normalizeUserCode(raw: string): string {
  const cleaned: string[] = [];
  for (const ch of raw) {
    if (ch === "-" || ch === " ") {
      continue;
    }
    const upper = ch.toUpperCase();
    if (upper.length !== 1 || !CROCKFORD_ALPHABET.includes(upper)) {
      throw new Error("userCode 不符合 8 位 Crockford Base32 规范");
    }
    cleaned.push(upper);
  }
  if (cleaned.length !== 8) {
    throw new Error("userCode 长度必须为 8 位 Crockford Base32 字符");
  }
  return `${cleaned.slice(0, 4).join("")}-${cleaned.slice(4).join("")}`;
}
