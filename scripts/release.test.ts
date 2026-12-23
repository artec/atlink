import { test, expect } from "bun:test";
import {
  copyFileSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { join } from "node:path";
import { tmpdir } from "node:os";
import {
  syncVersion,
  versionFor,
  publishOrder,
  verifyPublished,
  publishInOrder,
  submitOnce,
  buildUnsignedManifest,
  signManifestWithTestKey,
  testTrustRoot,
  evaluateOffer,
  evaluatePublisherRelease,
  writeTestSignedManifest,
  loadTestUpdateKeys,
} from "./release";
import {
  PRODUCTION_TRUST_ROOT,
  RELEASE_PACKAGES,
  sha256Hex,
} from "../npm/@artec/atlink/update-verify.mjs";

const main = "@artec/atlink";
const root = join(import.meta.dir, "..");
const read = (file: string) => readFileSync(file, "utf8");
const names = [
  ...Object.keys(
    JSON.parse(read(join(root, "npm", main, "package.json")))
      .optionalDependencies,
  ),
  main,
];

test("同步工作区、锁文件、五个 npm 包和精确依赖，拒绝部分变更", () => {
  const dir = mkdtempSync(join(tmpdir(), "atlink-versions-"));
  try {
    for (const f of [
      "Cargo.toml",
      "Cargo.lock",
      ...names.map((n) => "npm/" + n + "/package.json"),
    ]) {
      mkdirSync(join(dir, f, ".."), { recursive: true });
      copyFileSync(join(root, f), join(dir, f));
    }
    const current = syncVersion(dir);
    const next = versionFor(current, "patch");
    expect(syncVersion(dir, "patch")).toBe(next);
    expect(syncVersion(dir)).toBe(next);
    expect(
      read(join(dir, "Cargo.lock")).split('version = "' + next + '"').length -
        read(join(root, "Cargo.lock")).split('version = "' + next + '"').length,
    ).toBe(4);
    const launcher = join(dir, "npm", main, "package.json");
    const pkg = JSON.parse(read(launcher));
    expect(Object.values(pkg.optionalDependencies)).toEqual(
      Array(4).fill(next),
    );
    pkg.optionalDependencies[names[0]] = current;
    writeFileSync(launcher, JSON.stringify(pkg));
    expect(() => syncVersion(dir, "patch")).toThrow();
    expect(read(join(dir, "Cargo.toml"))).toContain('version = "' + next + '"');
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("版本只允许稳定版，禁止降级", () => {
  expect(versionFor("0.1.2", "patch")).toBe("0.1.3");
  expect(versionFor("0.1.2", "minor")).toBe("0.2.0");
  expect(versionFor("0.1.2", "major")).toBe("1.0.0");
  for (const v of ["0.1.1", "0.1.3-beta", "v0.1.3", "../a", "0.1.03"])
    expect(() => versionFor("0.1.2", v)).toThrow();
});

test("四平台先发，主包最后，仅跳过内容完全相同的已发布包", () => {
  const hashes = Object.fromEntries(names.map((n) => [n, "digest-" + n]));
  const remote: Record<string, string | null> = Object.fromEntries(
    names.map((n) => [n, null]),
  );
  expect(publishOrder(hashes, remote)).toEqual(names);
  remote[names[0]] = hashes[names[0]];
  expect(publishOrder(hashes, remote)).toEqual(names.slice(1));
  expect(publishOrder(hashes, hashes)).toEqual([]);
  remote[names[1]] = "different";
  expect(() => publishOrder(hashes, remote)).toThrow();
});

test("npm 报 E409 后线上稍晚可见，内容一致继续且不重复上传", async () => {
  let uploads = 0;
  const replies = [null, "same"];
  await uploadAndVerify(
    main,
    "same",
    () => {
      uploads++;
      throw Error("E409");
    },
    () => replies.shift()!,
    async () => {},
  );
  expect(uploads).toBe(1);
  expect(replies).toHaveLength(0);
});

test("上传异常后若内容不同或始终不可见，均不得放行", async () => {
  for (const hash of ["other", null]) {
    let checks = 0;
    await expect(
      uploadAndVerify(
        main,
        "same",
        () => {
          throw Error("E409");
        },
        () => {
          checks++;
          return hash;
        },
        async () => {},
      ),
    ).rejects.toThrow(hash ? "内容不一致" : "未确认");
    expect(checks).toBe(hash ? 1 : 6);
  }
});

test("npm 受理后超过原先六次查询才可见，只上传一次", async () => {
  let checks = 0,
    uploads = 0;
  await uploadAndVerify(
    main,
    "same",
    () => {
      uploads++;
    },
    () => (++checks === 14 ? "same" : null),
    async () => {},
  );
  expect(uploads).toBe(1);
  expect(checks).toBe(14);
});

function uploadAndVerify(
  name: string,
  expected: string,
  upload: () => void,
  lookup: () => string | null,
  wait: () => Promise<void>,
) {
  return publishInOrder([name], upload, (_, accepted) =>
    verifyPublished(name, expected, accepted, lookup, wait),
  );
}

test("已受理的包在重新启动后只核验，校验失败拦住主包", async () => {
  const dir = mkdtempSync(join(tmpdir(), "atlink-receipt-"));
  try {
    const events: string[] = [];
    const upload = (name: string) =>
      submitOnce(dir, name, "0.1.3", "digest", () => {
        events.push(name);
      });
    upload(names[0]);
    events.length = 0;
    await expect(
      publishInOrder(names, upload, async (name) => {
        events.push("verify:" + name);
        throw Error("尚未公开");
      }),
    ).rejects.toThrow("尚未公开");
    expect(events).toEqual([...names.slice(1, 4), "verify:" + names[0]]);
    expect(() =>
      submitOnce(dir, names[0], "0.1.3", "changed", () => {}),
    ).toThrow("不同");
    events.length = 0;
    await publishInOrder(names, upload, async (name) => {
      events.push("verify:" + name);
    });
    expect(events).toEqual([
      ...names.slice(0, 4).map((n) => "verify:" + n),
      main,
      "verify:" + main,
    ]);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("受理后等待十分钟仍未公开，不能放行", async () => {
  let duration = 0;
  await expect(
    verifyPublished(
      main,
      "same",
      true,
      () => null,
      async (ms) => {
        duration += ms;
      },
    ),
  ).rejects.toThrow("仍未确认");
  expect(duration).toBe(600000);
});

const NEXT = "0.2.2";
const mockBytes = () =>
  Object.fromEntries(names.map((name) => [name, Buffer.from("tarball-" + name)]));
const publishedRegistry = (
  bytes: Record<string, Buffer>,
  extra: Record<string, { status: string; bytes?: Buffer; reportedDigest?: string }> = {},
) =>
  Object.fromEntries(
    names.map((name) => [
      name,
      extra[name] ?? { status: "published", bytes: bytes[name] },
    ]),
  );
const signedCandidate = (bytes: Record<string, Buffer>, version = NEXT) =>
  signManifestWithTestKey(
    buildUnsignedManifest({
      version,
      packages: bytes,
      releaseNotes: "W18 mock candidate",
    }),
  );
const offerInput = (
  manifest: unknown,
  registry: Record<string, { status: string; bytes?: Buffer; reportedDigest?: string }>,
) => ({
  manifest,
  registry,
  trustRoot: testTrustRoot(),
  allowTestTrustRoot: true,
  launcherVersion: "0.2.1",
  storageVersion: 1,
  currentVersion: "0.2.1",
});

test("测试密钥夹具标明非生产，生产信任根为空则关闭", () => {
  const keys = loadTestUpdateKeys();
  expect(keys.label).toBe("TEST-ONLY-NOT-FOR-PRODUCTION");
  expect(PRODUCTION_TRUST_ROOT.keys).toEqual([]);
  const bytes = mockBytes();
  const manifest = signedCandidate(bytes);
  expect(
    evaluateOffer({
      ...offerInput(manifest, publishedRegistry(bytes)),
      trustRoot: PRODUCTION_TRUST_ROOT,
      allowTestTrustRoot: false,
    }).offer,
  ).toBe(false);
  expect(
    evaluateOffer({
      ...offerInput(manifest, publishedRegistry(bytes)),
      allowTestTrustRoot: false,
    }).reason,
  ).toBe("test-trust-root-rejected");
});

test("五包齐全且签名、摘要匹配时才提供新版本", () => {
  const bytes = mockBytes();
  const manifest = signedCandidate(bytes);
  expect(manifest.packages.map((entry: { name: string }) => entry.name)).toEqual(
    RELEASE_PACKAGES,
  );
  expect(
    evaluatePublisherRelease(offerInput(manifest, publishedRegistry(bytes))),
  ).toEqual({
    offer: true,
    version: NEXT,
    reason: "complete",
  });
  expect(evaluateOffer(offerInput(manifest, publishedRegistry(bytes))).offer).toBe(
    true,
  );
});

test("四个平台包缺一不可对外提供新版本", () => {
  const bytes = mockBytes();
  const registry = publishedRegistry(bytes, {
    [names[2]]: { status: "missing" },
  });
  expect(
    evaluatePublisherRelease(offerInput(signedCandidate(bytes), registry)),
  ).toMatchObject({
    offer: false,
    reason: "missing-platform-package",
  });
});

test("公开内容与签名清单不一致时不提供新版本", () => {
  const bytes = mockBytes();
  const registry = publishedRegistry(bytes, {
    [names[0]]: {
      status: "published",
      bytes: Buffer.from("tampered-" + names[0]),
      reportedDigest: sha256Hex(bytes[names[0]]),
    },
  });
  expect(
    evaluatePublisherRelease(offerInput(signedCandidate(bytes), registry)),
  ).toMatchObject({
    offer: false,
    reason: "content-mismatch",
  });
});

test("平台包已暂存但未公开时不提供新版本", () => {
  const bytes = mockBytes();
  const registry = publishedRegistry(bytes, {
    [names[1]]: { status: "staged", bytes: bytes[names[1]] },
  });
  expect(
    evaluatePublisherRelease(offerInput(signedCandidate(bytes), registry)),
  ).toMatchObject({
    offer: false,
    reason: "staged-unpublished",
  });
});

test("主包未确认公开时不提供新版本", () => {
  const bytes = mockBytes();
  const registry = publishedRegistry(bytes, {
    [main]: { status: "staged", bytes: bytes[main] },
  });
  expect(
    evaluatePublisherRelease(offerInput(signedCandidate(bytes), registry)),
  ).toMatchObject({
    offer: false,
    reason: "main-unconfirmed",
  });
});

test("下载地址同源摘要不能代替内置信任根或本地字节校验", () => {
  const bytes = mockBytes();
  const manifest = signedCandidate(bytes);
  const registry = publishedRegistry(bytes);
  for (const name of names)
    registry[name].reportedDigest = manifest.packages.find(
      (entry: { name: string }) => entry.name === name,
    ).digest.hex;
  registry[names[3]].bytes = Buffer.from("other-bytes");
  expect(evaluatePublisherRelease(offerInput(manifest, registry)).reason).toBe(
    "content-mismatch",
  );
  const forged = { ...manifest, signature: { alg: "ed25519", value: "A".repeat(88) } };
  expect(evaluateOffer(offerInput(forged, publishedRegistry(bytes))).offer).toBe(false);
});

test("同序号缺少已记录摘要时不提供新版本", () => {
  const bytes = mockBytes();
  const manifest = signedCandidate(bytes);
  const input = offerInput(manifest, publishedRegistry(bytes));
  expect(
    evaluateOffer({ ...input, trustedSequence: manifest.sequence }).reason,
  ).toBe("sequence-replay");
});

test("撤版或吊销后的清单不得提供该版本", () => {
  const bytes = mockBytes();
  const yanked = signManifestWithTestKey(
    buildUnsignedManifest({
      version: NEXT,
      packages: bytes,
      releaseNotes: "yanked",
      yank: {
        yankedVersions: [NEXT],
        revokedVersions: [],
        revokedKeyIds: [],
      },
    }),
  );
  expect(
    evaluatePublisherRelease(offerInput(yanked, publishedRegistry(bytes))).reason,
  ).toBe("yanked");
});

test("离线候选清单只使用测试密钥并可写回临时目录", () => {
  const dir = mkdtempSync(join(tmpdir(), "atlink-manifest-"));
  try {
    const bytes = mockBytes();
    for (const name of names)
      writeFileSync(
        join(dir, name.slice(1).replace("/", "-") + "-" + NEXT + ".tgz"),
        bytes[name],
      );
    const signed = writeTestSignedManifest(dir, NEXT);
    expect(signed.keyId).toBe(loadTestUpdateKeys().keys[0].keyId);
    expect(read(join(dir, "update-manifest.test.json"))).toContain(
      "TEST-ONLY offline candidate",
    );
    expect(
      evaluatePublisherRelease(offerInput(signed, publishedRegistry(bytes))).offer,
    ).toBe(true);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("主包 files 白名单包含离线校验辅助文件", () => {
  const pkg = JSON.parse(read(join(root, "npm", main, "package.json")));
  expect(pkg.files).toEqual(["cli.mjs", "update-verify.mjs"]);
  expect(pkg.version).toBe("0.2.1");
  expect(Object.values(pkg.optionalDependencies)).toEqual(Array(4).fill("0.2.1"));
});
