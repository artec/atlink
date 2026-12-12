// 校验 `packages/atlink-web` 对官方 `spec/vectors/short_sas_v0.json` 与 40-bit 边界位运算的一致性。

import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import {
  CROCKFORD_ALPHABET,
  assertAssuranceLevel,
  computeShortSas,
  decodeHex32,
  encode40BitCrockford,
  encodeHexLower,
  normalizeUserCode,
  shortSasDigest,
} from "../src/index.ts";

interface SasVectorFile {
  alphabet: string;
  vectors: Array<{
    name: string;
    host_signing_pub_key_hex: string;
    owner_approval_pub_key_hex: string;
    bound_assurance_level: string;
    expected_sha256_hex: string;
    expected_prefix5_hex: string;
    expected_sas: string;
  }>;
}

test("matches official spec/vectors/short_sas_v0.json byte-for-byte", async () => {
  const vectorUrl = new URL("../../../spec/vectors/short_sas_v0.json", import.meta.url);
  const parsed = JSON.parse(readFileSync(vectorUrl, "utf8")) as SasVectorFile;

  assert.equal(parsed.alphabet, CROCKFORD_ALPHABET);
  assert.equal(parsed.vectors.length, 2);

  for (const v of parsed.vectors) {
    const host = decodeHex32(v.host_signing_pub_key_hex);
    const owner = decodeHex32(v.owner_approval_pub_key_hex);
    const level = assertAssuranceLevel(v.bound_assurance_level);

    const digest = await shortSasDigest(host, owner, level);
    assert.equal(encodeHexLower(digest), v.expected_sha256_hex, `${v.name} SHA-256 应一致`);
    assert.equal(
      encodeHexLower(digest.subarray(0, 5)),
      v.expected_prefix5_hex,
      `${v.name} prefix5 应一致`,
    );
    assert.equal(await computeShortSas(host, owner, level), v.expected_sas, `${v.name} SAS 应一致`);
  }
});

test("40-bit byte-wise Crockford extraction has no 32-bit shift overflow and validates userCode", async () => {
  assert.equal(encode40BitCrockford(new Uint8Array([0x00, 0x00, 0x00, 0x00, 0x00])), "0000-0000");
  assert.equal(encode40BitCrockford(new Uint8Array([0xff, 0xff, 0xff, 0xff, 0xff])), "ZZZZ-ZZZZ");
  // 高位字节置 0x80 验无符号右移（防 JS 有符号 32 位移位陷阱）
  assert.equal(encode40BitCrockford(new Uint8Array([0x80, 0x00, 0x00, 0x00, 0x00])), "G000-0000");

  assert.equal(normalizeUserCode("abcd1234"), "ABCD-1234");
  assert.equal(normalizeUserCode("ab cd-1234"), "ABCD-1234");
  assert.throws(() => normalizeUserCode("ABCD-123I"));
  assert.throws(() => normalizeUserCode("ABCD-123O"));
  assert.throws(() => normalizeUserCode("ABCD-123L"));
  assert.throws(() => normalizeUserCode("ABCD-123U"));

  const host = new Uint8Array(32).fill(0x11);
  const owner = new Uint8Array(32).fill(0x22);
  const tampered = new Uint8Array(owner);
  tampered[31] ^= 0x01;
  assert.notEqual(
    await computeShortSas(host, owner, "aal1_hub_hosted"),
    await computeShortSas(host, tampered, "aal1_hub_hosted"),
  );
  assert.notEqual(
    await computeShortSas(host, owner, "aal1_hub_hosted"),
    await computeShortSas(host, owner, "aal2_independent"),
  );
});
