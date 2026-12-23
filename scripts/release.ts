import { spawnSync } from "node:child_process";
import { createHash, createPrivateKey, sign as signEd25519 } from "node:crypto";
import {
  chmodSync,
  copyFileSync,
  existsSync,
  rmSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  writeFileSync,
} from "node:fs";
import { join, resolve } from "node:path";
import {
  LAUNCHER_PACK_FILES,
  MAIN_PACKAGE,
  PLATFORM_PACKAGES,
  RELEASE_PACKAGES,
  evaluateOffer,
  evaluatePublisherRelease,
  sha256Hex,
  signingBytes,
  tarballFilename,
  verifyManifest,
} from "../npm/@artec/atlink/update-verify.mjs";

const root = resolve(import.meta.dir, "..");
const registry = "https://registry.npmjs.org/";
const main = "@artec/atlink";
const platforms = {
  "darwin-arm64": "aarch64-apple-darwin",
  "darwin-x64": "x86_64-apple-darwin",
  "linux-x64": "x86_64-unknown-linux-gnu",
  "win32-x64": "x86_64-pc-windows-msvc",
};
const names = [...Object.keys(platforms).map((p) => main + "-" + p), main];
const read = (path: string) => readFileSync(path, "utf8");
const integrity = (path: string) =>
  "sha512-" + createHash("sha512").update(readFileSync(path)).digest("base64");
const filename = (name: string, version: string) =>
  name.slice(1).replace("/", "-") + "-" + version + ".tgz";

function run(args: string[], capture = false, cwd = root, env = process.env) {
  const r = spawnSync(args[0], args.slice(1), {
    cwd,
    env,
    encoding: "utf8",
    stdio: ["inherit", capture ? "pipe" : "inherit", "inherit"],
  });
  if (r.error) throw r.error;
  if (r.status !== 0) throw Error(args.join(" ") + " 执行失败");
  return r.stdout?.trim() ?? "";
}

export function versionFor(current: string, requested = current) {
  const [a, b, c] = current.split(".").map(Number);
  const version =
    requested === "patch"
      ? [a, b, c + 1].join(".")
      : requested === "minor"
        ? [a, b + 1, 0].join(".")
        : requested === "major"
          ? [a + 1, 0, 0].join(".")
          : requested;
  if (
    !/^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$/.test(version) ||
    !version.split(".").every((n) => Number.isSafeInteger(Number(n))) ||
    Bun.semver.order(version, current) < 0
  )
    throw Error("版本必须为不低于当前版本的 X.Y.Z");
  return version;
}

// 一次计算全部变更，Cargo 与 npm 的无关依赖保持原样。
export function syncVersion(dir: string, requested?: string) {
  const cargo = join(dir, "Cargo.toml");
  const lock = join(dir, "Cargo.lock");
  const manifest = read(cargo);
  const parseVersion = (text: string) =>
    (Bun.TOML.parse(text) as { workspace: { package: { version: string } } })
      .workspace.package.version;
  const current = parseVersion(manifest);
  const version = versionFor(current, requested);
  const edits = new Map<string, string>();
  const updated = manifest.replace(
    /(\[workspace\.package\]\s+version = ")[^"]+"/,
    (_, prefix) => prefix + version + '"',
  );
  if (parseVersion(updated) !== version) throw Error("无法更新 workspace 版本");
  edits.set(cargo, updated);
  let locked = read(lock);
  for (const crate of [
    "atlink-cli",
    "atlink-client",
    "atlink-core",
    "atlink-test-hub",
  ]) {
    const key =
      '[[package]]\nname = "' + crate + '"\nversion = "' + current + '"';
    if (locked.split(key).length !== 2)
      throw Error("Cargo.lock 版本异常 " + crate);
    locked = locked.replace(key, key.replace(current, version));
  }
  edits.set(lock, locked);
  for (const name of names) {
    const path = join(dir, "npm", name, "package.json");
    const raw = read(path);
    const pkg = JSON.parse(raw);
    if (pkg.name !== name || pkg.version !== current)
      throw Error("包版本不一致 " + name);
    if (name === main) {
      const deps = pkg.optionalDependencies;
      if (
        Object.keys(deps).length !== 4 ||
        names.slice(0, 4).some((n) => deps[n] !== current)
      )
        throw Error("主包的平台依赖异常");
    } else {
      const [os, cpu] = name.slice(main.length + 1).split("-");
      if (
        pkg.os?.length !== 1 ||
        pkg.os[0] !== os ||
        pkg.cpu?.length !== 1 ||
        pkg.cpu[0] !== cpu
      )
        throw Error("平台声明错误 " + name);
    }
    edits.set(
      path,
      raw.replace(
        /("(?:version|@artec\/atlink-[\w-]+)"\s*:\s*")[^"]+"/g,
        (_, prefix) => prefix + version + '"',
      ),
    );
  }
  if (current !== version)
    for (const [path, data] of edits) writeFileSync(path, data);
  return version;
}

function build(platform: string, target: string) {
  console.log("→ 编译", platform);
  const flags = [
    "--locked",
    "--release",
    "-p",
    "atlink-cli",
    "--bin",
    "atlink",
  ];
  const env = { ...process.env, CARGO_TARGET_DIR: join(root, "target") };
  if (platform === "linux-x64") {
    const image = process.env.ATLINK_LINUX_IMAGE || "rust:1.98.0-bookworm";
    const cache = process.env.CARGO_HOME || join(process.env.HOME!, ".cargo");
    run(["cargo", "fetch", "--locked", "--target", target]);
    run([
      "docker",
      "run",
      "--rm",
      "--platform",
      "linux/amd64",
      "-v",
      root + ":/src",
      "-w",
      "/src",
      ...["index", "cache"].flatMap((d) => [
        "-v",
        join(cache, "registry", d) + ":/usr/local/cargo/registry/" + d + ":ro",
      ]),
      "-v",
      "atlink-cargo-src:/usr/local/cargo/registry/src",
      "-e",
      "CARGO_TARGET_DIR=/src/target/linux-amd64",
      image,
      "cargo",
      "build",
      ...flags,
      "--offline",
    ]);
    return "target/linux-amd64/release/atlink";
  }
  if (platform === "win32-x64") {
    const llvm = process.arch === "arm64" ? "/opt/homebrew" : "/usr/local";
    run(["cargo", "xwin", "build", ...flags, "--target", target], false, root, {
      ...env,
      PATH: llvm + "/opt/llvm/bin:" + env.PATH,
    });
    return "target/" + target + "/release/atlink.exe";
  }
  const native = platform === "darwin-" + process.arch;
  run(
    ["cargo", "build", ...flags, ...(native ? [] : ["--target", target])],
    false,
    root,
    env,
  );
  return native
    ? "target/release/atlink"
    : "target/" + target + "/release/atlink";
}

function pack(version: string, out: string) {
  if (names.some((name) => existsSync(receipt(out, name, version))))
    throw Error("此版本已有受理记录，请保留产物并用 bun run release --resume");
  if (process.platform !== "darwin") throw Error("四平台构建需要 macOS");
  mkdirSync(out, { recursive: true });
  const stage = mkdtempSync(join(out, "stage-"));
  try {
    buildPackages(version, out, stage);
  } finally {
    rmSync(stage, { recursive: true, force: true });
  }
}

function stagePackages(version: string, stage: string) {
  for (const [platform, target] of Object.entries(platforms)) {
    const source = build(platform, target);
    const name = main + "-" + platform;
    const dir = join(stage, name);
    mkdirSync(join(dir, "bin"), { recursive: true });
    copyFileSync("npm/" + name + "/package.json", join(dir, "package.json"));
    const bin = join(
      dir,
      "bin",
      platform.startsWith("win") ? "atlink.exe" : "atlink",
    );
    copyFileSync(source, bin);
    chmodSync(bin, 0o755);
    const info = run(["file", "-b", bin], true);
    const format = platform.startsWith("win")
      ? /PE32\+.*x86-64/
      : platform.startsWith("linux")
        ? /ELF 64-bit.*x86-64/
        : platform.endsWith("arm64")
          ? /Mach-O.*arm64/
          : /Mach-O.*x86_64/;
    if (!format.test(info)) throw Error("二进制平台不匹配 " + info);
  }
  const launcher = join(stage, main);
  mkdirSync(launcher);
  for (const f of ["package.json", "cli.mjs", "README.md", "update-verify.mjs"])
    copyFileSync("npm/" + main + "/" + f, join(launcher, f));
  chmodSync(join(launcher, "cli.mjs"), 0o755);
  const actual = run(
    ["node", join(launcher, "cli.mjs"), "--version"],
    true,
    root,
    { ...process.env, ATLINK_BIN_PATH: "" },
  );
  if (actual !== "atlink " + version) throw Error("启动器版本异常 " + actual);
}

function buildPackages(version: string, out: string, stage: string) {
  stagePackages(version, stage);
  const hashes: Hashes = {};
  for (const name of names) {
    const [pkg] = JSON.parse(
      run(
        [
          "npm",
          "pack",
          "--ignore-scripts",
          "--json",
          "--pack-destination",
          stage,
        ],
        true,
        join(stage, name),
      ),
    );
    const file = filename(name, version);
    const files =
      name === main
        ? LAUNCHER_PACK_FILES
        : [
            "package.json",
            name.includes("win32") ? "bin/atlink.exe" : "bin/atlink",
          ];
    if (
      pkg.filename !== file ||
      pkg.files.length !== files.length ||
      !files.every((path) =>
        pkg.files.some(
          (f: { path: string; size: number }) => f.path === path && f.size > 0,
        ),
      ) ||
      pkg.integrity !== integrity(join(stage, file))
    )
      throw Error("打包校验失败 " + name);
    hashes[name] = pkg.integrity;
    console.log("✓", file);
  }
  for (const name of names)
    copyFileSync(
      join(stage, filename(name, version)),
      join(out, filename(name, version)),
    );
  writeFileSync(
    join(out, "integrity.json"),
    JSON.stringify(hashes, null, 2) + "\n",
  );
}

const registryFlag = "--registry=" + registry;
function remoteHash(name: string, version: string) {
  const view = (...args: string[]) =>
    JSON.parse(
      run(
        ["npm", "view", ...args, "--json", "--prefer-online", registryFlag],
        true,
      ),
    );
  const data = view(name, "dist-tags.latest", "versions");
  if (Bun.semver.order(data["dist-tags.latest"], version) > 0)
    throw Error(name + " 已有更新版本，禁止覆盖 latest");
  if (!data.versions.includes(version)) return null;
  const hash = view(name + "@" + version, "dist.integrity");
  if (!hash) throw Error("无法校验 " + name);
  return hash;
}

type Hashes = Record<string, string>;
export function publishOrder(
  local: Hashes,
  remote: Record<string, string | null>,
) {
  return names.filter((name) => {
    if (!local[name] || (remote[name] !== null && remote[name] !== local[name]))
      throw Error(name + " 同版本内容不一致，停止发布");
    return remote[name] === null;
  });
}

// 返回成功只表示已受理。将上传与公开可见分开，避免重复提交仍在处理的包。
export async function verifyPublished(
  name: string,
  expected: string,
  accepted: boolean,
  lookup: () => string | null,
  wait: (ms: number) => Promise<void> = (ms) => Bun.sleep(ms),
) {
  if (!expected) throw Error(name + " 缺少本地校验值");
  const attempts = accepted ? 61 : 6;
  for (let attempt = 1; attempt <= attempts; attempt++) {
    const hash = lookup();
    if (hash === expected) {
      console.log("✓", name, "线上内容一致");
      return;
    }
    if (hash !== null) throw Error(name + " 同版本内容不一致，停止发布");
    if (attempt === attempts) break;
    if (accepted && (attempt === 1 || attempt % 6 === 0))
      console.log(name + " npm 已受理，等待公开并核验（" + attempt + "/60）");
    await wait(accepted ? 10000 : 2500);
  }
  throw Error(
    name +
      (accepted
        ? " npm 已受理，仍未确认公开，续发时将只核验此包"
        : " 未确认公开发布，请先核对 npm 暂存审批及公开版本"),
  );
}

function receipt(out: string, name: string, version: string) {
  return join(out, filename(name, version) + ".accepted");
}

export function submitted(
  out: string,
  name: string,
  version: string,
  hash: string,
) {
  const path = receipt(out, name, version);
  if (!existsSync(path)) return false;
  if (read(path).trim() !== hash)
    throw Error(name + " 已受理的包与现有产物不同，请恢复原始产物");
  return true;
}

export function submitOnce(
  out: string,
  name: string,
  version: string,
  hash: string,
  upload: () => void,
) {
  if (submitted(out, name, version, hash)) return;
  upload();
  writeFileSync(receipt(out, name, version), hash + "\n");
}

function inspectRelease(out: string, version: string, resume: boolean) {
  const hashes = JSON.parse(read(join(out, "integrity.json")));
  const remote: Record<string, string | null> = {};
  for (const name of names) {
    if (integrity(join(out, filename(name, version))) !== hashes[name])
      throw Error(name + " 本地包已变化");
    remote[name] = remoteHash(name, version);
    if (!resume && remote[name]) throw Error(name + " 已发布，请核对版本");
  }
  const pending = publishOrder(hashes, remote);
  for (const name of names)
    console.log(
      name,
      pending.includes(name)
        ? submitted(out, name, version, hashes[name])
          ? "已受理，等待公开"
          : "尚未公开"
        : "✓ 线上内容一致，跳过",
    );
  return { hashes, pending };
}

export async function publishInOrder(
  pending: string[],
  submit: (name: string) => void,
  verify: (name: string, accepted: boolean) => Promise<void>,
) {
  for (const batch of [
    pending.filter((name) => name !== main),
    pending.filter((name) => name === main),
  ]) {
    // 串行完成每个包的交互认证，平台包可由 npm 同时处理，主包必须等全部核验。
    const accepted: string[] = [];
    for (const name of batch) {
      try {
        submit(name);
        accepted.push(name);
      } catch (error) {
        // 命令报错时仍可能已经生效，只核验，不再次上传。
        console.warn(
          name + " 上传命令异常，正在核验 npmjs 的实际内容",
          error instanceof Error ? error.message : "",
        );
        await verify(name, false);
      }
    }
    for (const name of accepted) await verify(name, true);
  }
}

async function publish(out: string, version: string, resume: boolean) {
  const { hashes, pending } = inspectRelease(out, version, resume);
  await publishInOrder(
    pending,
    (name) => {
      const file = join(out, filename(name, version));
      if (integrity(file) !== hashes[name]) throw Error(file + " 已变化");
      submitOnce(out, name, version, hashes[name], () => {
        console.log("→ 发布", name, version);
        run([
          "npm",
          "publish",
          file,
          "--access",
          "public",
          "--tag",
          "latest",
          "--ignore-scripts",
          registryFlag,
        ]);
      });
    },
    (name, accepted) =>
      verifyPublished(name, hashes[name], accepted, () =>
        remoteHash(name, version),
      ),
  );
  console.log("✓ 五个 npm 包均已核验", version);
}

const TEST_KEY_PATH = join(root, "scripts/fixtures/atlink-update-test-keys.json");
const TEST_KEY_LABEL = "TEST-ONLY-NOT-FOR-PRODUCTION";

type TestKeyFile = {
  label: string;
  purpose: string;
  keys: Array<{
    role: string;
    keyId: string;
    seedHex: string;
    publicKeyHex: string;
  }>;
};

export function loadTestUpdateKeys(): TestKeyFile {
  const data = JSON.parse(read(TEST_KEY_PATH)) as TestKeyFile;
  if (data.label !== TEST_KEY_LABEL || data.purpose !== "test")
    throw Error("只允许加载标明 TEST-ONLY-NOT-FOR-PRODUCTION 的更新测试密钥");
  if (!data.keys?.some((key) => key.role === "test-signer" && key.seedHex))
    throw Error("测试密钥夹具缺少 test-signer");
  return data;
}

export function testTrustRoot() {
  const data = loadTestUpdateKeys();
  return {
    purpose: "test" as const,
    label: data.label,
    keys: data.keys.map((key) => ({
      keyId: key.keyId,
      alg: "ed25519",
      publicKeyHex: key.publicKeyHex,
    })),
  };
}

function testPrivateKey(seedHex: string) {
  const seed = Buffer.from(seedHex, "hex");
  if (seed.length !== 32) throw Error("测试种子长度异常");
  const prefix = Buffer.from("302e020100300506032b657004220420", "hex");
  return createPrivateKey({
    key: Buffer.concat([prefix, seed]),
    format: "der",
    type: "pkcs8",
  });
}

function packageManifestEntry(name: string, version: string, bytes: Uint8Array) {
  const platform = PLATFORM_PACKAGES.find((item) => item.name === name);
  return {
    name,
    role: name === MAIN_PACKAGE ? "launcher" : "platform",
    platform: platform?.platform ?? null,
    arch: platform?.arch ?? null,
    locator: {
      type: "npm-tarball",
      package: name,
      version,
      file: tarballFilename(name, version),
    },
    size: bytes.length,
    digest: { alg: "sha256", hex: sha256Hex(bytes) },
  };
}

export function buildUnsignedManifest(input: {
  version: string;
  packages: Record<string, Uint8Array>;
  releaseNotes: string;
  minLauncherVersion?: string;
  storage?: { min: number; max: number };
  sequence?: number;
  signedAt?: string;
  yank?: {
    yankedVersions: string[];
    revokedVersions: string[];
    revokedKeyIds: string[];
  };
}) {
  for (const name of RELEASE_PACKAGES)
    if (!input.packages[name]?.length) throw Error("缺少打包产物 " + name);
  const signer = loadTestUpdateKeys().keys.find((key) => key.role === "test-signer")!;
  return {
    schema: "atlink.update.v1",
    version: input.version,
    channel: "stable",
    sequence: input.sequence ?? 1,
    minLauncherVersion: input.minLauncherVersion ?? "0.2.1",
    storage: input.storage ?? { min: 1, max: 1 },
    releaseNotes: input.releaseNotes,
    packages: RELEASE_PACKAGES.map((name) =>
      packageManifestEntry(name, input.version, input.packages[name]),
    ),
    yank: input.yank ?? {
      yankedVersions: [],
      revokedVersions: [],
      revokedKeyIds: [],
    },
    signedAt: input.signedAt ?? "2026-12-23T00:00:00.000Z",
    keyId: signer.keyId,
  };
}

export function signManifestWithTestKey(unsigned: Record<string, unknown>) {
  const signer = loadTestUpdateKeys().keys.find((key) => key.role === "test-signer");
  if (!signer) throw Error("缺少测试签名钥匙");
  if (unsigned.keyId !== signer.keyId)
    throw Error("W18 只允许使用测试签名钥匙，禁止接触生产私钥");
  const signature = signEd25519(
    null,
    signingBytes(unsigned),
    testPrivateKey(signer.seedHex),
  );
  return {
    ...unsigned,
    signature: { alg: "ed25519", value: Buffer.from(signature).toString("base64") },
  };
}

export function readPackedBytes(out: string, version: string) {
  const packed: Record<string, Buffer> = {};
  for (const name of names) {
    const path = join(out, filename(name, version));
    if (!existsSync(path)) throw Error("缺少离线候选包 " + name);
    packed[name] = readFileSync(path);
  }
  return packed;
}

export function writeTestSignedManifest(
  out: string,
  version: string,
  notes = "TEST-ONLY offline candidate; not a production release.",
) {
  const unsigned = buildUnsignedManifest({
    version,
    packages: readPackedBytes(out, version),
    releaseNotes: notes,
  });
  const signed = signManifestWithTestKey(unsigned);
  verifyManifest(signed, testTrustRoot(), { allowTestTrustRoot: true });
  writeFileSync(
    join(out, "update-manifest.test.json"),
    JSON.stringify(signed, null, 2) + "\n",
  );
  return signed;
}

export { evaluateOffer, evaluatePublisherRelease, verifyManifest };

function ensureLogin() {
  const result = spawnSync("npm", ["whoami", registryFlag], {
    encoding: "utf8",
  });
  if (result.status === 0) {
    console.log("npm 账号", result.stdout.trim());
    return;
  }
  if (result.error) throw result.error;
  if (!process.stdin.isTTY || !/E401|ENEEDAUTH/.test(result.stderr)) {
    throw Error(
      "npm 身份检查失败，请检查网络和 npm whoami，必要时运行 npm login " +
        registryFlag,
    );
  }
  console.log("npm 登录已失效，请按提示在浏览器中登录");
  run(["npm", "login", registryFlag]);
  run(["npm", "whoami", registryFlag]);
}

async function mainCommand() {
  process.chdir(root);
  const [action, arg, ...extra] = Bun.argv.slice(2);
  const resume = action === "publish" && arg === "--resume";
  if (
    !["bump", "pack", "publish", "manifest"].includes(action) ||
    extra.length ||
    (action === "bump" && !arg) ||
    ((action === "pack" || action === "manifest") && arg) ||
    arg === "--help"
  ) {
    console.log(
      "bun run bump patch|minor|major|X.Y.Z\nbun run pack:npm\nbun scripts/release.ts manifest\nbun run release [X.Y.Z|patch|minor|major|--resume|--status]",
    );
    if (arg !== "--help") process.exitCode = 1;
    return;
  }
  const current = syncVersion(root);
  if (action === "publish" && arg === "--status") {
    inspectRelease(join(root, "dist/npm", current), current, true);
    return;
  }
  const version = versionFor(current, resume ? current : arg);
  console.log("ATLink", current, "→", version);
  if (action === "publish") {
    const scoped = run(["npm", "config", "get", "@artec:registry"], true);
    if (
      scoped !== "undefined" &&
      scoped.replace(/\/$/, "") !== registry.slice(0, -1)
    )
      throw Error("请检查 @artec:registry，目标必须为 npmjs");
    if (!resume) {
      // 编译前先检查之前的部分发布，避免覆盖续发所需的原始压缩包。
      for (const name of [...names].reverse()) {
        console.log("→ 检查", name, version);
        if (remoteHash(name, version))
          throw Error(
            name +
              " 已发布，请指定新版本。上次中断请用 bun run release --resume",
          );
      }
    }
    ensureLogin();
  }
  syncVersion(root, version);
  if (action === "bump") return;
  const out = join(root, "dist/npm", version);
  if (action === "manifest") {
    writeTestSignedManifest(out, version);
    console.log("已写入测试签名清单", join(out, "update-manifest.test.json"));
    return;
  }
  if (!resume) pack(version, out);
  if (action === "pack") writeTestSignedManifest(out, version);
  console.log("产物目录", out);
  if (action === "publish") {
    try {
      await publish(out, version, resume);
    } catch (e) {
      console.error(
        "请保留本次产物，用 bun run release --status 核对，排除问题后执行 bun run release --resume",
      );
      throw e;
    }
  }
}
if (import.meta.main)
  mainCommand().catch((e) => {
    console.error(e.message);
    process.exitCode = 1;
  });
