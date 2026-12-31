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
  generateProductionSigningKey,
  loadProductionSigningKey,
  signProductionManifest,
  resolveNextSequence,
  parseRemoteTagCommit,
  publishGithubReleaseManifest,
  resolveMacosSigningIdentity,
  renderMacosAppInfoPlist,
  verifyCodesignInfo,
  selftestLauncherEnv,
  verifyPeHasAuthenticodeSignature,
  resolveWindowsBuildStrategy,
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

test("测试密钥夹具标明非生产，生产信任根已嵌入正式公钥且拒绝测试签名", () => {
  const keys = loadTestUpdateKeys();
  expect(keys.label).toBe("TEST-ONLY-NOT-FOR-PRODUCTION");
  expect(PRODUCTION_TRUST_ROOT.keys).toHaveLength(1);
  expect(PRODUCTION_TRUST_ROOT.keys[0].keyId).toBe(
    "ed25519:ac6c2d76d3f34edf0768c839243d4fc8",
  );
  expect(PRODUCTION_TRUST_ROOT.keys[0].publicKeyHex).not.toBe(
    keys.keys[0].publicKeyHex,
  );
  const bytes = mockBytes();
  const manifest = signedCandidate(bytes);
  expect(
    evaluateOffer({
      ...offerInput(manifest, publishedRegistry(bytes)),
      trustRoot: PRODUCTION_TRUST_ROOT,
      allowTestTrustRoot: false,
    }),
  ).toMatchObject({ offer: false, reason: "unknown-key" });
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
  const workspaceVersion = syncVersion(root);
  expect(pkg.files).toEqual(["cli.mjs", "update-verify.mjs"]);
  expect(pkg.version).toBe(workspaceVersion);
  expect(Object.values(pkg.optionalDependencies)).toEqual(
    Array(4).fill(workspaceVersion),
  );
});

test("生产更新密钥生成拒绝写入仓库内，并可签发通过生产信任根校验的 latest.json", () => {
  expect(() =>
    generateProductionSigningKey(join(root, "bad-key.json"), root),
  ).toThrow("代码仓库内");

  const dir = mkdtempSync(join(tmpdir(), "atlink-prod-sign-"));
  try {
    const keyFile = join(dir, "keys", "atlink-prod.json");
    const created = generateProductionSigningKey(keyFile, root);
    expect(created.keyId).toMatch(/^ed25519:[0-9a-f]{32}$/);
    expect(created.publicKeyHex).toMatch(/^[0-9a-f]{64}$/);
    expect(() => generateProductionSigningKey(keyFile, root)).toThrow("已存在");

    const loaded = loadProductionSigningKey(keyFile);
    expect(loaded.keyId).toBe(created.keyId);

    const testKeyFixture = join(root, "scripts/fixtures/atlink-update-test-keys.json");
    expect(() => loadProductionSigningKey(testKeyFixture)).toThrow("测试密钥");

    const outDir = join(dir, "dist");
    mkdirSync(outDir, { recursive: true });
    const bytes = mockBytes();
    for (const name of names) {
      writeFileSync(
        join(outDir, name.slice(1).replace("/", "-") + "-" + NEXT + ".tgz"),
        bytes[name],
      );
    }
    const { signed, outFile } = signProductionManifest({
      outDir,
      version: NEXT,
      keyPath: keyFile,
      sequence: 3,
      releaseNotes: "0.3.3 正式发版说明",
    });
    expect(outFile).toBe(join(outDir, "latest.json"));
    expect(signed.keyId).toBe(created.keyId);
    expect(signed.sequence).toBe(3);

    const verified = evaluatePublisherRelease({
      manifest: signed,
      trustRoot: {
        purpose: "production",
        keys: [
          {
            keyId: created.keyId,
            alg: "ed25519",
            publicKeyHex: created.publicKeyHex,
          },
        ],
      },
      allowTestTrustRoot: false,
      launcherVersion: "0.2.1",
      storageVersion: 1,
      currentVersion: "0.2.1",
      registry: publishedRegistry(bytes),
    });
    expect(verified.offer).toBe(true);
    expect(verified.version).toBe(NEXT);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("自动 sequence 递增：404 从 1 起步，新版本 +1，同版本续发复用，500 拒绝回退", async () => {
  const mockFetch = (status: number, body?: unknown) =>
    (async () =>
      new Response(body === undefined ? "" : JSON.stringify(body), {
        status,
      })) as unknown as typeof fetch;

  expect(
    await resolveNextSequence("0.3.0", "https://cdn.example/latest.json", mockFetch(404)),
  ).toBe(1);
  expect(
    await resolveNextSequence(
      "0.3.1",
      "https://cdn.example/latest.json",
      mockFetch(200, { version: "0.3.0", sequence: 4 }),
    ),
  ).toBe(5);
  expect(
    await resolveNextSequence(
      "0.3.0",
      "https://cdn.example/latest.json",
      mockFetch(200, { version: "0.3.0", sequence: 4 }),
    ),
  ).toBe(4);
  await expect(
    resolveNextSequence("0.3.1", "https://cdn.example/latest.json", mockFetch(500)),
  ).rejects.toThrow("HTTP 500");
});

test("自动推送 GitHub Release：新建直接触发发布，已存在则覆盖附件并触发 mirror-r2", () => {
  const calls1: string[][] = [];
  const mode1 = publishGithubReleaseManifest("0.3.0", "/tmp/latest.json", "ATLink 0.3.0", (args) => {
    calls1.push(args);
    if (args[1] === "release" && args[2] === "view") throw Error("not found");
    return "";
  });
  expect(mode1).toBe("created");
  expect(calls1[1]).toEqual([
    "gh",
    "release",
    "create",
    "v0.3.0",
    "/tmp/latest.json",
    "--title",
    "ATLink v0.3.0",
    "--notes",
    "ATLink 0.3.0",
  ]);

  const calls2: string[][] = [];
  const mode2 = publishGithubReleaseManifest("0.3.0", "/tmp/latest.json", "ATLink 0.3.0", (args) => {
    calls2.push(args);
    return "";
  });
  expect(mode2).toBe("updated");
  expect(calls2[1]).toEqual(["gh", "release", "upload", "v0.3.0", "/tmp/latest.json", "--clobber"]);
  expect(calls2[2]).toEqual(["gh", "workflow", "run", "mirror-r2.yml", "-f", "tag=v0.3.0"]);
});

test("GitHub Release tag 校验：复用匹配签名 tag、拒绝错位 tag、无 tag 时精确绑定 --target", () => {
  const head = "896f54acce64e685b8064f79cf66ec0ff6e12f98";
  const tagObj = "1bff3fcc543ab70d802bece0171245232fbb42b4";
  const wrong = "f42d842c009a4913ca71c4c0f5c47f8e380a7928";

  expect(
    parseRemoteTagCommit(
      `${tagObj}\trefs/tags/v0.5.0\n${head}\trefs/tags/v0.5.0^{}\n`,
      "v0.5.0",
    ),
  ).toBe(head);
  expect(parseRemoteTagCommit(`${head}\trefs/tags/v0.5.0\n`, "v0.5.0")).toBe(head);
  expect(parseRemoteTagCommit("", "v0.5.0")).toBeNull();

  // 1) 远端已有匹配签名 tag：传 --verify-tag，绝不偷打新 tag。
  const matchedCalls: string[][] = [];
  publishGithubReleaseManifest(
    "0.5.0",
    "/tmp/latest.json",
    "ATLink 0.5.0",
    (args) => {
      matchedCalls.push(args);
      if (args[1] === "release" && args[2] === "view") throw Error("not found");
      if (args[1] === "ls-remote") {
        return `${tagObj}\trefs/tags/v0.5.0\n${head}\trefs/tags/v0.5.0^{}\n`;
      }
      return "";
    },
    head,
  );
  expect(matchedCalls[2]).toContain("--verify-tag");
  expect(matchedCalls[2]).not.toContain("--target");

  // 2) 远端同名 tag 指向其他 commit：立即中止。
  expect(() =>
    publishGithubReleaseManifest(
      "0.5.0",
      "/tmp/latest.json",
      "ATLink 0.5.0",
      (args) => {
        if (args[1] === "release" && args[2] === "view") throw Error("not found");
        if (args[1] === "ls-remote") return `${wrong}\trefs/tags/v0.5.0\n`;
        return "";
      },
      head,
    ),
  ).toThrow("不一致");

  // 3) 远端无 tag：显式传 --target <headSha> 防止错位。
  const targetCalls: string[][] = [];
  publishGithubReleaseManifest(
    "0.5.1",
    "/tmp/latest.json",
    "ATLink 0.5.1",
    (args) => {
      targetCalls.push(args);
      if (args[1] === "release" && args[2] === "view") throw Error("not found");
      if (args[1] === "ls-remote") return "";
      return "";
    },
    head,
  );
  expect(targetCalls[2]).toEqual([
    "gh",
    "release",
    "create",
    "v0.5.1",
    "/tmp/latest.json",
    "--title",
    "ATLink v0.5.1",
    "--notes",
    "ATLink 0.5.1",
    "--target",
    head,
  ]);
});

test("macOS 签名配置、Info.plist 与 codesign 验签校验规则", () => {
  expect(() => resolveMacosSigningIdentity({ APPLE_SIGNING_IDENTITY: "-" })).toThrow("ad-hoc");
  expect(
    resolveMacosSigningIdentity({
      APPLE_SIGNING_IDENTITY: "-",
      ATLINK_ALLOW_ADHOC_SIGN: "1",
    }),
  ).toMatchObject({ identity: "-", adhoc: true, teamId: null });
  expect(resolveMacosSigningIdentity({})).toEqual({
    identity: "Developer ID Application: Artec Inc. (VJUBRKV7K9)",
    teamId: "VJUBRKV7K9",
    adhoc: false,
  });

  const plist = renderMacosAppInfoPlist("0.3.3");
  expect(plist).toContain("<string>ATLink</string>");
  expect(plist).toContain("<string>cn.at.atlink</string>");
  expect(plist).toContain("<string>ATLink</string>");
  expect(plist).toContain("<string>0.3.3</string>");
  expect(plist).toContain("<key>LSUIElement</key>\n  <true/>");

  const valid = [
    "Identifier=cn.at.atlink",
    "CodeDirectory v=20500 size=100 flags=0x10000(runtime) hashes=10+2",
    "Authority=Developer ID Application: Artec Inc. (VJUBRKV7K9)",
    "TeamIdentifier=VJUBRKV7K9",
  ].join("\n");
  expect(() =>
    verifyCodesignInfo(valid, {
      teamId: "VJUBRKV7K9",
      adhoc: false,
      identifier: "cn.at.atlink",
    }),
  ).not.toThrow();

  expect(() =>
    verifyCodesignInfo(valid.replace("runtime", "adhoc"), {
      teamId: "VJUBRKV7K9",
      adhoc: false,
      identifier: "cn.at.atlink",
    }),
  ).toThrow("Hardened Runtime");

  expect(() =>
    verifyCodesignInfo(valid.replace("VJUBRKV7K9", "OTHERTEAM1").replace("TeamIdentifier=VJUBRKV7K9", "TeamIdentifier=OTHERTEAM1"), {
      teamId: "VJUBRKV7K9",
      adhoc: false,
      identifier: "cn.at.atlink",
    }),
  ).toThrow("TeamIdentifier");

  expect(() =>
    verifyCodesignInfo("Identifier=cn.at.atlink\nflags=0x10000(runtime)\nTeamIdentifier=not set", {
      teamId: "VJUBRKV7K9",
      adhoc: false,
      identifier: "cn.at.atlink",
    }),
  ).toThrow("Developer ID");
});

test("打包自检启动器时隔离本机已安装的 ATLink 状态与程序目录", () => {
  const env = selftestLauncherEnv(
    {
      PATH: "/usr/bin:/bin",
      HOME: "/Users/demo",
      USERPROFILE: "C:\\Users\\demo",
      ATLINK_BIN_PATH: "/tmp/old-atlink",
      ATLINK_STATE_DIR: "/Users/demo/.atlink",
      ATLINK_PROGRAM_DIR: "/Users/demo/.atlink/program",
    },
    "/tmp/stage-selftest-home",
  );
  expect(env.ATLINK_BIN_PATH).toBe("");
  expect(env.ATLINK_PROGRAM_DIR).toBe("");
  expect(env.HOME).toBe("/tmp/stage-selftest-home");
  expect(env.USERPROFILE).toBe("/tmp/stage-selftest-home");
  expect(env.ATLINK_STATE_DIR).toBe("/tmp/stage-selftest-home/.atlink");
});

function buildMinimalPe64(withSignature: boolean, certType = 0x0002): Uint8Array {
  const peOffset = 0x80;
  const optOffset = peOffset + 24;
  const baseSize = 0x200;
  const certBytes = withSignature ? 24 : 0;
  const buf = new Uint8Array(baseSize + certBytes);
  const view = new DataView(buf.buffer);
  view.setUint16(0, 0x5a4d, true); // MZ
  view.setUint32(0x3c, peOffset, true);
  view.setUint32(peOffset, 0x00004550, true); // PE\0\0
  view.setUint16(optOffset, 0x20b, true); // PE32+
  view.setUint32(optOffset + 108, 16, true); // NumberOfRvaAndSizes
  if (withSignature) {
    view.setUint32(optOffset + 144, baseSize, true); // Certificate Table offset
    view.setUint32(optOffset + 148, certBytes, true); // Certificate Table size
    view.setUint32(baseSize, certBytes, true); // WIN_CERTIFICATE.dwLength
    view.setUint16(baseSize + 4, 0x0200, true); // wRevision
    view.setUint16(baseSize + 6, certType, true); // wCertificateType
  }
  return buf;
}

test("PE32+ Authenticode 签名块校验拒绝未签名或畸形 exe，放行合法 PKCS#7 签名块", () => {
  expect(() => verifyPeHasAuthenticodeSignature(buildMinimalPe64(false))).toThrow(
    "未包含 Authenticode 签名块",
  );
  expect(() =>
    verifyPeHasAuthenticodeSignature(buildMinimalPe64(true, 0x0001)),
  ).toThrow("签名块格式异常");

  const valid = verifyPeHasAuthenticodeSignature(buildMinimalPe64(true));
  expect(valid.certOffset).toBe(0x200);
  expect(valid.certSize).toBe(24);
});

test("Windows 构建签名策略：publish 默认走 GitHub Certum，支持 --win-bin 与 --unsigned-win", () => {
  expect(resolveWindowsBuildStrategy("publish", {}, {})).toBe("github-certum");
  expect(
    resolveWindowsBuildStrategy("publish", { unsignedWin: true }, {}),
  ).toBe("local-xwin");
  expect(
    resolveWindowsBuildStrategy("publish", {}, { ATLINK_SKIP_WIN_SIGN: "1" }),
  ).toBe("local-xwin");
  expect(
    resolveWindowsBuildStrategy(
      "publish",
      { winBinPath: "/tmp/signed-atlink.exe" },
      {},
    ),
  ).toBe("prebuilt-signed");
  expect(resolveWindowsBuildStrategy("pack", {}, {})).toBe("local-xwin");
});

test("sign-windows.yml 与 mirror-release-r2.sh 守住钉版 ssign、Certum 验签与先包后清单顺序", () => {
  const wf = readFileSync(
    join(import.meta.dir, "..", ".github/workflows/sign-windows.yml"),
    "utf8",
  );
  expect(wf).toContain("environment: certum-signing");
  expect(wf).toContain("v0.1.13/ssign-windows-x86_64.zip");
  expect(wf).toContain(
    "0a24ab7c4f569c04f04434619606bcaee3aa48b4967828067bf9ff1fedaed69f",
  );
  expect(wf).toContain("vars.CERTUM_EMAIL");
  expect(wf).toContain("secrets.CERTUM_OTP");
  expect(wf).toContain("Get-AuthenticodeSignature");
  expect(wf).toContain("Artec Inc");
  expect(wf).toContain("TimeStamperCertificate");

  const mirror = readFileSync(
    join(import.meta.dir, "mirror-release-r2.sh"),
    "utf8",
  );
  const tgzIdx = mirror.indexOf('upload_and_verify "$pkg_file" "atlink/$RELEASE_TAG/$base"');
  const latestIdx = mirror.indexOf('upload_and_verify "$index" "atlink/latest.json"');
  const shIdx = mirror.indexOf('upload_and_verify "$root/install.sh" "atlink/install.sh"');
  const ps1Idx = mirror.indexOf('upload_and_verify "$root/install.ps1" "atlink/install.ps1"');
  expect(tgzIdx).toBeGreaterThan(0);
  expect(latestIdx).toBeGreaterThan(tgzIdx);
  expect(shIdx).toBeGreaterThan(latestIdx);
  expect(ps1Idx).toBeGreaterThan(latestIdx);
  expect(mirror).toContain('cmp "$src" readback');
  expect(mirror).not.toContain('atlink/$RELEASE_TAG/latest.json');
});
