// ATLink 更新清单离线校验。信任只来自内置信任根对清单的签名，以及下载字节的本地摘要。
// 下载地址或 registry 同源返回的 digest / integrity 不是独立信任依据。

import { createHash, createPublicKey, verify as verifyEd25519Sig } from "node:crypto";

export const MANIFEST_SCHEMA = "atlink.update.v1";
export const SIGNING_PREFIX = "ATLINK-UPDATE-MANIFEST-V1\n";
export const MAX_PACKAGE_BYTES = 32 * 1024 * 1024;
export const MAIN_PACKAGE = "@artec/atlink";
export const PLATFORM_PACKAGES = [
  { name: "@artec/atlink-darwin-arm64", platform: "darwin", arch: "arm64" },
  { name: "@artec/atlink-darwin-x64", platform: "darwin", arch: "x64" },
  { name: "@artec/atlink-linux-x64", platform: "linux", arch: "x64" },
  { name: "@artec/atlink-win32-x64", platform: "win32", arch: "x64" },
];
export const RELEASE_PACKAGES = [...PLATFORM_PACKAGES.map((p) => p.name), MAIN_PACKAGE];
export const LAUNCHER_PACK_FILES = [
  "package.json",
  "cli.mjs",
  "README.md",
  "update-verify.mjs",
];

/** 生产信任根（已嵌入正式离线 Ed25519 公钥，严禁写入测试公钥）。 */
export const PRODUCTION_TRUST_ROOT = Object.freeze({
  purpose: "production",
  keys: Object.freeze([
    Object.freeze({
      keyId: "ed25519:ac6c2d76d3f34edf0768c839243d4fc8",
      alg: "ed25519",
      publicKeyHex: "7b19066b900118f24ca90a23ca280fba7b1707aac5710a2cd0074a4d7b6bb658",
    }),
  ]),
});

const TOP_LEVEL_FIELDS = [
  "schema",
  "version",
  "channel",
  "sequence",
  "minLauncherVersion",
  "storage",
  "releaseNotes",
  "packages",
  "yank",
  "signedAt",
  "keyId",
  "signature",
];
const PACKAGE_FIELDS = ["name", "role", "platform", "arch", "locator", "size", "digest"];
const LOCATOR_FIELDS = ["type", "package", "version", "file"];
const YANK_FIELDS = ["yankedVersions", "revokedVersions", "revokedKeyIds"];
const STABLE_VERSION = /^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$/;
const SHA256_HEX = /^[0-9a-f]{64}$/;
const KEY_ID = /^ed25519:[0-9a-f]{32}$/;

export function fail(reason, message = reason) {
  const err = new Error(message);
  err.reason = reason;
  throw err;
}

export function sha256Hex(bytes) {
  return createHash("sha256").update(bytes).digest("hex");
}

export function tarballFilename(name, version) {
  return name.slice(1).replace("/", "-") + "-" + version + ".tgz";
}

export function parseStableVersion(version) {
  if (!STABLE_VERSION.test(version)) fail("bad-version", "版本必须为稳定版 X.Y.Z");
  return version.split(".").map(Number);
}

export function compareStableVersion(a, b) {
  const left = parseStableVersion(a);
  const right = parseStableVersion(b);
  for (let i = 0; i < 3; i++) {
    if (left[i] !== right[i]) return left[i] < right[i] ? -1 : 1;
  }
  return 0;
}

export function canonicalJson(value) {
  return JSON.stringify(sortJsonValue(value));
}

function sortJsonValue(value) {
  if (Array.isArray(value)) return value.map(sortJsonValue);
  if (value !== null && typeof value === "object") {
    const sorted = {};
    for (const key of Object.keys(value).sort((a, b) => (a < b ? -1 : a > b ? 1 : 0))) {
      if (value[key] !== undefined) sorted[key] = sortJsonValue(value[key]);
    }
    return sorted;
  }
  return value;
}

export function unsignedManifest(manifest) {
  const unsigned = { ...manifest };
  delete unsigned.signature;
  return unsigned;
}

export function signingBytes(manifest) {
  return Buffer.from(SIGNING_PREFIX + canonicalJson(unsignedManifest(manifest)), "utf8");
}

function publicKeyFromRawHex(hex) {
  if (!SHA256_HEX.test(hex)) fail("bad-trust-root", "公钥必须为 32 字节小写 hex");
  const raw = Buffer.from(hex, "hex");
  const spki = Buffer.concat([Buffer.from("302a300506032b6570032100", "hex"), raw]);
  return createPublicKey({ key: spki, format: "der", type: "spki" });
}

function assertExactKeys(value, fields, reason) {
  if (value === null || typeof value !== "object" || Array.isArray(value))
    fail(reason, "字段必须为对象");
  const keys = Object.keys(value);
  if (keys.length !== fields.length || fields.some((field) => !keys.includes(field)))
    fail(reason, "字段集合不符合 atlink.update.v1");
}

function assertStringArray(value, reason) {
  if (!Array.isArray(value) || value.some((item) => typeof item !== "string"))
    fail(reason, "必须为字符串数组");
}

export function assertTrustRoot(trustRoot, options = {}) {
  if (!trustRoot || !Array.isArray(trustRoot.keys)) fail("bad-trust-root");
  if (trustRoot.purpose === "test" || trustRoot.label === "TEST-ONLY-NOT-FOR-PRODUCTION") {
    if (!options.allowTestTrustRoot) fail("test-trust-root-rejected");
    return;
  }
  if (trustRoot.purpose !== "production") fail("bad-trust-root");
  if (trustRoot.keys.length === 0) fail("empty-trust-root", "生产信任根尚未嵌入公钥");
}

function assertSignatureShape(signature) {
  assertExactKeys(signature, ["alg", "value"], "bad-signature");
  if (signature.alg !== "ed25519" || typeof signature.value !== "string")
    fail("bad-signature");
}

function assertYankShape(yank) {
  assertExactKeys(yank, YANK_FIELDS, "bad-yank");
  for (const field of YANK_FIELDS) assertStringArray(yank[field], "bad-yank");
}

function expectedPackageMeta(name) {
  if (name === MAIN_PACKAGE) return { role: "launcher", platform: null, arch: null };
  const platform = PLATFORM_PACKAGES.find((item) => item.name === name);
  if (!platform) fail("bad-package", "未知包名 " + name);
  return { role: "platform", platform: platform.platform, arch: platform.arch };
}

function assertLocator(locator, name, version) {
  assertExactKeys(locator, LOCATOR_FIELDS, "bad-locator");
  if (
    locator.type !== "npm-tarball" ||
    locator.package !== name ||
    locator.version !== version ||
    locator.file !== tarballFilename(name, version)
  )
    fail("bad-locator");
}

function assertDigest(digest) {
  assertExactKeys(digest, ["alg", "hex"], "bad-digest");
  if (digest.alg !== "sha256" || !SHA256_HEX.test(digest.hex)) fail("bad-digest");
}

function assertPackageEntry(entry, version) {
  assertExactKeys(entry, PACKAGE_FIELDS, "bad-package");
  const meta = expectedPackageMeta(entry.name);
  if (entry.role !== meta.role || entry.platform !== meta.platform || entry.arch !== meta.arch)
    fail("bad-package", "平台架构与包名不一致 " + entry.name);
  if (!Number.isSafeInteger(entry.size) || entry.size <= 0 || entry.size > MAX_PACKAGE_BYTES)
    fail("bad-size", "包大小超出允许范围 " + entry.name);
  assertLocator(entry.locator, entry.name, version);
  assertDigest(entry.digest);
}

export function assertManifestShape(manifest) {
  assertExactKeys(manifest, TOP_LEVEL_FIELDS, "bad-manifest");
  if (manifest.schema !== MANIFEST_SCHEMA) fail("bad-schema");
  parseStableVersion(manifest.version);
  parseStableVersion(manifest.minLauncherVersion);
  if (manifest.channel !== "stable") fail("bad-channel");
  if (!Number.isSafeInteger(manifest.sequence) || manifest.sequence < 1) fail("bad-sequence");
  if (typeof manifest.releaseNotes !== "string") fail("bad-notes");
  if (typeof manifest.signedAt !== "string" || !manifest.signedAt.endsWith("Z"))
    fail("bad-signed-at");
  if (!KEY_ID.test(manifest.keyId)) fail("bad-key-id");
  assertExactKeys(manifest.storage, ["min", "max"], "bad-storage");
  if (
    !Number.isSafeInteger(manifest.storage.min) ||
    !Number.isSafeInteger(manifest.storage.max) ||
    manifest.storage.min < 1 ||
    manifest.storage.max < manifest.storage.min
  )
    fail("bad-storage");
  if (!Array.isArray(manifest.packages) || manifest.packages.length !== 5)
    fail("bad-package", "清单必须包含五个包");
  const names = manifest.packages.map((entry) => entry.name);
  if (RELEASE_PACKAGES.some((name, index) => names[index] !== name))
    fail("bad-package", "包顺序必须为四平台包在前、主包在后");
  for (const entry of manifest.packages) assertPackageEntry(entry, manifest.version);
  assertYankShape(manifest.yank);
  assertSignatureShape(manifest.signature);
}

function findTrustKey(trustRoot, keyId) {
  const key = trustRoot.keys.find((item) => item.keyId === keyId);
  if (!key || key.alg !== "ed25519" || typeof key.publicKeyHex !== "string")
    fail("unknown-key", "签名钥匙不在内置信任根中");
  return key;
}

export function derivedKeyId(publicKeyHex) {
  if (!SHA256_HEX.test(publicKeyHex)) fail("bad-trust-root", "公钥必须为 32 字节小写 hex");
  return "ed25519:" + sha256Hex(Buffer.from(publicKeyHex, "hex")).slice(0, 32);
}

export function manifestDigest(manifest) {
  return sha256Hex(signingBytes(manifest));
}

export function verifyManifest(manifest, trustRoot, options = {}) {
  assertManifestShape(manifest);
  assertTrustRoot(trustRoot, options);
  if (manifest.yank.revokedKeyIds.includes(manifest.keyId)) fail("revoked-key");
  const persisted = options.persistedRevokedKeyIds ?? [];
  if (persisted.includes(manifest.keyId)) fail("revoked-key");
  const key = findTrustKey(trustRoot, manifest.keyId);
  if (derivedKeyId(key.publicKeyHex) !== manifest.keyId)
    fail("bad-key-id", "keyId 必须由公钥 SHA-256 前 16 字节派生");
  let signature;
  try {
    signature = Buffer.from(manifest.signature.value, "base64");
  } catch {
    fail("bad-signature");
  }
  if (signature.length !== 64) fail("bad-signature");
  const ok = verifyEd25519Sig(
    null,
    signingBytes(manifest),
    publicKeyFromRawHex(key.publicKeyHex),
    signature,
  );
  if (!ok) fail("bad-signature", "清单签名校验失败");
  return manifest;
}

export function verifyDownloadedPackage(bytes, signedPackage) {
  if (!bytes || typeof signedPackage?.size !== "number") fail("content-mismatch");
  if (bytes.length !== signedPackage.size) fail("content-mismatch", "大小与签名清单不一致");
  if (sha256Hex(bytes) !== signedPackage.digest.hex)
    fail("content-mismatch", "摘要与签名清单不一致");
}

function registryEntry(registry, name) {
  return registry?.[name] ?? { status: "missing" };
}

function assertPackagesPublished(manifest, registry) {
  for (const name of RELEASE_PACKAGES) {
    const entry = registryEntry(registry, name);
    if (entry.status === "staged") {
      fail(name === MAIN_PACKAGE ? "main-unconfirmed" : "staged-unpublished");
    }
    if (entry.status !== "published") {
      fail(name === MAIN_PACKAGE ? "main-unconfirmed" : "missing-platform-package");
    }
    if (!manifest.packages.find((item) => item.name === name))
      fail("bad-package", "签名清单缺少包");
  }
}

function assertReleaseComplete(manifest, registry) {
  assertPackagesPublished(manifest, registry);
  for (const name of RELEASE_PACKAGES) {
    const entry = registryEntry(registry, name);
    const signed = manifest.packages.find((item) => item.name === name);
    verifyDownloadedPackage(entry.bytes, signed);
  }
}

function hostPackageName(input) {
  if (input.hostPackage) return input.hostPackage;
  const platform = input.platform ?? process.platform;
  const arch = input.arch ?? process.arch;
  const found = PLATFORM_PACKAGES.find(
    (item) => item.platform === platform && item.arch === arch,
  );
  return found?.name;
}

function assertClientRelease(manifest, registry, input) {
  assertPackagesPublished(manifest, registry);
  const hostName = hostPackageName(input);
  if (!hostName) fail("wrong-arch", "清单缺少本机平台包");
  for (const name of [hostName, MAIN_PACKAGE]) {
    const entry = registryEntry(registry, name);
    if (entry.bytes) {
      const signed = manifest.packages.find((item) => item.name === name);
      verifyDownloadedPackage(entry.bytes, signed);
    }
  }
}

function assertSequence(manifest, input) {
  const trusted = input.trustedSequence ?? 0;
  if (manifest.sequence < trusted) fail("sequence-replay", "拒绝低于已信任序号的清单");
  if (manifest.sequence === trusted) {
    if (
      !input.trustedSequenceDigest ||
      manifestDigest(manifest) !== input.trustedSequenceDigest
    )
      fail("sequence-replay", "同一序号只允许摘要完全相同的幂等重试");
  }
}

function assertClientCompatible(manifest, input) {
  if (compareStableVersion(input.launcherVersion, manifest.minLauncherVersion) < 0)
    fail("launcher-too-old");
  if (
    input.storageVersion < manifest.storage.min ||
    input.storageVersion > manifest.storage.max
  )
    fail("storage-incompatible");
  if (compareStableVersion(manifest.version, input.currentVersion) <= 0)
    fail("not-newer");
}

function assertNotYanked(manifest) {
  if (manifest.yank.revokedVersions.includes(manifest.version)) fail("revoked");
  if (manifest.yank.yankedVersions.includes(manifest.version)) fail("yanked");
}

function evaluateCommon(input, publisher) {
  const manifest = verifyManifest(input.manifest, input.trustRoot, {
    allowTestTrustRoot: input.allowTestTrustRoot === true,
    persistedRevokedKeyIds: input.persistedRevokedKeyIds ?? [],
  });
  assertSequence(manifest, input);
  assertNotYanked(manifest);
  assertClientCompatible(manifest, input);
  if (publisher) assertReleaseComplete(manifest, input.registry);
  else assertClientRelease(manifest, input.registry, input);
  return { offer: true, version: manifest.version, reason: "complete" };
}

function evaluateCaught(fn) {
  try {
    return fn();
  } catch (error) {
    return {
      offer: false,
      reason: error.reason || "rejected",
      message: error instanceof Error ? error.message : String(error),
    };
  }
}

/** 发布端：五包齐全且字节与签名清单一致。registry.reportedDigest 故意不参与判定。 */
export function evaluatePublisherRelease(input) {
  return evaluateCaught(() => evaluateCommon(input, true));
}

/** 客户端：验清单签名、确认五包已公开，仅在提供本机平台包或主包字节时做摘要校验。 */
export function evaluateOffer(input) {
  return evaluateCaught(() => evaluateCommon(input, input.publisher === true));
}
