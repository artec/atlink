// WebCrypto Ed25519 双向规范签名/验签与 Rust `atlink-core`（`ring 0.17`）跨端逐字节互测。

import assert from "node:assert/strict";
import { createPrivateKey, createPublicKey } from "node:crypto";
import { test } from "node:test";
import {
  buildAcpPermissionResponse,
  canonicalJson,
  computeShortSas,
  deriveDefaultKeyId,
  encodeHexLower,
  exportEd25519PrivateKeyPkcs8,
  exportEd25519PublicKeyRaw,
  filterOutboundPermissionOptions,
  generateEd25519KeyPair,
  importEd25519PrivateKeyFromSeed,
  importEd25519PrivateKeyPkcs8,
  sha256HexLower,
  signBindConfirm,
  signKeyEndorsement,
  signPermissionApproval,
  signPermissionRequest,
  verifyBindConfirm,
  verifyKeyEndorsement,
  verifyPermissionApproval,
  verifyPermissionRequest,
} from "../src/index.ts";

/** 与 `crates/atlink-core/tests/invariants_purity.rs` 逐字节对齐的跨端确定性向量。 */
const CROSS_LANG_EXPECTED = {
  hostPubHex: "d04ab232742bb4ab3a1368bd4615e4e6d0224ab71a016baf8520a332c9778737",
  ownerPubHex: "a09aa5f47a6759802ff955f8dc2d2a14a5c99d23be97f864127ff9383455a4f0",
  newPubHex: "17cb79fb2b4120f2b1ec65e4198d6e08b28e813feb01e4a400839b85e18080ce",
  ownerKeyId: "ed25519:1325b850c2871916eae203f0efc3c898",
  sasAal1: "751M-KRB6",
  sasAal2: "ZCGB-K98Z",
  summarySha: "1f63531904d2a7e6735e29f3fae01526494ad5c1778b2f883199fcb4d244f132",
  canonicalOpts:
    '[{"kind":"allow_once","name":"Allow once","optionId":"allow_once"},{"kind":"reject_once","name":"Reject once","optionId":"reject_once"}]',
  bindSigAal1:
    "qhdTsWq6v882mKqHi5mk5GP1lJI6OM3KO7LOn+PnXwaYyyWXFJrN6jeiyCovGd2HwwZLnlHRPCU4IyFpt/cFCA==",
  endorseSig:
    "HkE6d+hugH8JYLK3Vy2anZMcjkDUjiY8TINyLFoQ4x3/XlmA2oiiQP2PEcKCd20TcQds8dCEYGANcv9HYppwCw==",
  permReqSig:
    "7HiwXflGfXPVRkn9u8bNrG366Vb+jvUaORno589Pgyu/OmyZLB66uQZhvjvovxY+Tjc2RutZQt6cFGNQd7deBA==",
  permApprSig:
    "mJbxJKChpSRNlNwRzWFNoQCQLxas7NX+cHPNlGPiIbmraJ4jdATdiMf8BTtKoI+FRWQfClwz4UuVqqH8SxcKAA==",
};

function pubFromSeed(seed: Uint8Array): Uint8Array {
  const prefix = Buffer.from("302e020100300506032b657004220420", "hex");
  const priv = createPrivateKey({
    key: Buffer.concat([prefix, seed]),
    format: "der",
    type: "pkcs8",
  });
  const pubSpki = createPublicKey(priv).export({ format: "der", type: "spki" });
  return new Uint8Array(pubSpki.subarray(pubSpki.length - 32));
}

test("matches Rust atlink-core Ed25519 keys, canonical payloads, and signatures byte-for-byte", async () => {
  const hostSeed = new Uint8Array(32).fill(0x11);
  const ownerSeed = new Uint8Array(32).fill(0x22);
  const newSeed = new Uint8Array(32).fill(0x33);

  const hostPriv = await importEd25519PrivateKeyFromSeed(hostSeed);
  const ownerPriv = await importEd25519PrivateKeyFromSeed(ownerSeed);
  const hostPub = pubFromSeed(hostSeed);
  const ownerPub = pubFromSeed(ownerSeed);
  const newPub = pubFromSeed(newSeed);

  assert.equal(encodeHexLower(hostPub), CROSS_LANG_EXPECTED.hostPubHex);
  assert.equal(encodeHexLower(ownerPub), CROSS_LANG_EXPECTED.ownerPubHex);
  assert.equal(encodeHexLower(newPub), CROSS_LANG_EXPECTED.newPubHex);
  assert.equal(await deriveDefaultKeyId(ownerPub), CROSS_LANG_EXPECTED.ownerKeyId);
  assert.equal(await computeShortSas(hostPub, ownerPub, "aal1_hub_hosted"), CROSS_LANG_EXPECTED.sasAal1);
  assert.equal(await computeShortSas(hostPub, ownerPub, "aal2_independent"), CROSS_LANG_EXPECTED.sasAal2);

  const summarySha = await sha256HexLower("run cargo test in /@at-project/demo");
  const canonicalOpts = canonicalJson([
    { optionId: "allow_once", name: "Allow once", kind: "allow_once" },
    { name: "Reject once", kind: "reject_once", optionId: "reject_once" },
  ]);
  assert.equal(summarySha, CROSS_LANG_EXPECTED.summarySha);
  assert.equal(canonicalOpts, CROSS_LANG_EXPECTED.canonicalOpts);

  const bindSig = await signBindConfirm(ownerPriv, hostPub, ownerPub, "aal1_hub_hosted");
  assert.equal(bindSig, CROSS_LANG_EXPECTED.bindSigAal1);
  assert.equal(await verifyBindConfirm(hostPub, ownerPub, "aal1_hub_hosted", bindSig), true);
  assert.equal(await verifyBindConfirm(hostPub, ownerPub, "aal2_independent", bindSig), false);

  const endorseSig = await signKeyEndorsement(ownerPriv, hostPub, ownerPub, newPub, "aal2_independent");
  assert.equal(endorseSig, CROSS_LANG_EXPECTED.endorseSig);
  assert.equal(await verifyKeyEndorsement(hostPub, ownerPub, newPub, "aal2_independent", endorseSig), true);
  // 跨 Agent（替换 hostPub）重放背书必须验签失败
  assert.equal(await verifyKeyEndorsement(newPub, ownerPub, newPub, "aal2_independent", endorseSig), false);

  const reqInput = {
    agentId: "ag-1",
    sessionId: "sess-1",
    permRequestId: "perm-1",
    toolCallId: "tc-1",
    summarySha256: summarySha,
    canonicalOptionsJson: canonicalOpts,
    expiresAtMs: 1700000000000,
  };
  const reqSig = await signPermissionRequest(hostPriv, reqInput);
  assert.equal(reqSig, CROSS_LANG_EXPECTED.permReqSig);
  assert.equal(await verifyPermissionRequest(hostPub, reqInput, reqSig), true);
  assert.equal(await verifyPermissionRequest(hostPub, { ...reqInput, summarySha256: "0000" }, reqSig), false);

  const apprInput = {
    agentId: "ag-1",
    sessionId: "sess-1",
    permRequestId: "perm-1",
    toolCallId: "tc-1",
    optionId: "allow_once",
    summarySha256: summarySha,
    expiresAtMs: 1700000000000,
  };
  const apprSig = await signPermissionApproval(ownerPriv, apprInput);
  assert.equal(apprSig, CROSS_LANG_EXPECTED.permApprSig);
  assert.equal(await verifyPermissionApproval(ownerPub, apprInput, apprSig), true);
  assert.equal(await verifyPermissionApproval(ownerPub, { ...apprInput, optionId: "reject_once" }, apprSig), false);
});

test("WebCrypto keypair lifecycle, allow_always guards, and ACP response wire schema", async () => {
  const hostPair = await generateEd25519KeyPair(true);
  const ownerPair = await generateEd25519KeyPair(true);
  const hostPub = await exportEd25519PublicKeyRaw(hostPair.publicKey);
  const ownerPub = await exportEd25519PublicKeyRaw(ownerPair.publicKey);
  const ownerPkcs8 = await exportEd25519PrivateKeyPkcs8(ownerPair.privateKey);
  const reimportedOwnerPriv = await importEd25519PrivateKeyPkcs8(ownerPkcs8);

  const bindSig = await signBindConfirm(reimportedOwnerPriv, hostPub, ownerPub, "aal2_independent");
  assert.equal(await verifyBindConfirm(hostPub, ownerPub, "aal2_independent", bindSig), true);

  const filtered = filterOutboundPermissionOptions([
    { optionId: "allow_once", name: "Allow once", kind: "allow_once" },
    { optionId: "allow_always", name: "Allow always", kind: "allow_always" },
    { optionId: "custom_id", name: "Allow Always Variant", kind: "Allow-Always" },
    { optionId: "reject_once", name: "Reject once", kind: "reject_once" },
  ]);
  assert.equal(filtered.length, 2);

  const summary = await sha256HexLower("git status");
  await assert.rejects(() =>
    signPermissionApproval(reimportedOwnerPriv, {
      agentId: "ag-1",
      sessionId: "s-1",
      permRequestId: "p-1",
      toolCallId: "t-1",
      optionId: "allow_always",
      summarySha256: summary,
      expiresAtMs: 9999,
    }),
  );
  await assert.rejects(() =>
    signPermissionApproval(reimportedOwnerPriv, {
      agentId: "ag-1\nforged",
      sessionId: "s-1",
      permRequestId: "p-1",
      toolCallId: "t-1",
      optionId: "allow_once",
      summarySha256: summary,
      expiresAtMs: 9999,
    }),
  );

  const sig = await signPermissionApproval(reimportedOwnerPriv, {
    agentId: "ag-1",
    sessionId: "s-1",
    permRequestId: "p-1",
    toolCallId: "t-1",
    optionId: "allow_once",
    summarySha256: summary,
    expiresAtMs: 9999,
  });
  const keyId = await deriveDefaultKeyId(ownerPub);
  const resp = buildAcpPermissionResponse({
    optionId: "allow_once",
    keyId,
    summarySha256: summary,
    approvalSigBase64: sig,
  });
  assert.deepEqual(resp.outcome, { outcome: "selected", optionId: "allow_once" });
  assert.equal(resp._meta["cn.at/approvalSig"], sig);
  assert.equal(resp._meta["cn.at/approvalKeyId"], keyId);
  assert.equal(resp._meta["cn.at/summarySha256"], summary);
  assert.throws(() =>
    buildAcpPermissionResponse({
      optionId: "allow_always",
      keyId,
      summarySha256: summary,
      approvalSigBase64: sig,
    }),
  );
});
