import { spawnSync } from "node:child_process";
import {
  createHash,
  createPrivateKey,
  createPublicKey,
  generateKeyPairSync,
  sign as signEd25519,
} from "node:crypto";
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
import { homedir } from "node:os";
import { dirname, isAbsolute, join, relative, resolve } from "node:path";
import {
  LAUNCHER_PACK_FILES,
  MAIN_PACKAGE,
  PLATFORM_PACKAGES,
  PRODUCTION_TRUST_ROOT,
  RELEASE_PACKAGES,
  derivedKeyId,
  evaluateOffer,
  evaluatePublisherRelease,
  sha256Hex,
  signingBytes,
  tarballFilename,
  verifyManifest,
} from "../npm/@artec/atlink/update-verify.mjs";

const root = resolve(import.meta.dir, "..");
const registry = "https://registry.npmjs.org/";
const defaultManifestUrl = "https://cdn.artec.net/atlink/latest.json";
const main = "@artec/atlink";
const DEFAULT_MACOS_SIGNING_IDENTITY =
  "Developer ID Application: Artec Inc. (VJUBRKV7K9)";
const MACOS_BUNDLE_ID = "cn.at.atlink";
const SIGN_WINDOWS_WORKFLOW = "sign-windows.yml";
const MACOS_APP_REQUIRED_FILES = [
  "package.json",
  "bin/atlink",
  "bin/ATLink.app/Contents/Info.plist",
  "bin/ATLink.app/Contents/MacOS/ATLink",
  "bin/ATLink.app/Contents/Resources/ATLink.icns",
  "bin/ATLink.app/Contents/_CodeSignature/CodeResources",
];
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
  delete env.APPLE_SIGNING_IDENTITY;
  delete env.ATLINK_APPLE_SIGNING_IDENTITY;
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

export interface WindowsBuildOptions {
  /** 显式传入已签名的本地 atlink.exe 路径。 */
  winBinPath?: string;
  /** 是否跳过云端 Certum 签名，退回本地 cargo xwin 编译。 */
  unsignedWin?: boolean;
}

/**
 * 在 macOS/Linux 本地字节级校验 Windows PE32+ 二进制确实包含有效的 Authenticode PKCS#7 签名表
 * （IMAGE_DIRECTORY_ENTRY_SECURITY，index=4，wCertificateType=0x0002），拦截未签名或被截断的 exe。
 */
export function verifyPeHasAuthenticodeSignature(bytes: Uint8Array): {
  certOffset: number;
  certSize: number;
} {
  if (bytes.length < 0x100) {
    throw Error("Windows PE 文件过小，不是合法的可执行文件");
  }
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  if (view.getUint16(0, true) !== 0x5a4d) {
    throw Error("Windows 二进制缺少 MZ 文件头");
  }
  const peOffset = view.getUint32(0x3c, true);
  if (peOffset + 4 + 20 + 240 > bytes.length) {
    throw Error("Windows PE 头偏移越界");
  }
  if (view.getUint32(peOffset, true) !== 0x00004550) {
    throw Error("Windows 二进制缺少 PE\\0\\0 魔数");
  }
  const optOffset = peOffset + 24;
  const magic = view.getUint16(optOffset, true);
  if (magic !== 0x20b) {
    throw Error(`Windows 二进制不是 PE32+ x64 格式（magic=0x${magic.toString(16)}）`);
  }
  const numRvaAndSizes = view.getUint32(optOffset + 108, true);
  if (numRvaAndSizes <= 4) {
    throw Error("Windows PE 缺少 Security DataDirectory");
  }
  // PE32+ DataDirectory 起始于 OptionalHeader + 112，索引 4（Certificate Table）在 +112 + 4*8 = +144。
  const certDirOffset = optOffset + 144;
  const certOffset = view.getUint32(certDirOffset, true);
  const certSize = view.getUint32(certDirOffset + 4, true);
  if (certOffset === 0 || certSize < 8) {
    throw Error("Windows atlink.exe 未包含 Authenticode 签名块（Certificate Table 为空）");
  }
  if (certOffset + certSize > bytes.length) {
    throw Error("Windows atlink.exe 的 Authenticode 签名块越界或已截断");
  }
  const dwLength = view.getUint32(certOffset, true);
  const wCertificateType = view.getUint16(certOffset + 6, true);
  if (dwLength < 8 || dwLength > certSize || wCertificateType !== 0x0002) {
    throw Error(
      `Windows atlink.exe 签名块格式异常（type=0x${wCertificateType.toString(16)}）`,
    );
  }
  return { certOffset, certSize };
}

export function resolveWindowsBuildStrategy(
  action: string,
  opts: WindowsBuildOptions,
  env: NodeJS.ProcessEnv = process.env,
): "prebuilt-signed" | "github-certum" | "local-xwin" {
  if (opts.winBinPath?.trim()) return "prebuilt-signed";
  if (opts.unsignedWin || env.ATLINK_SKIP_WIN_SIGN === "1") return "local-xwin";
  if (action === "publish") return "github-certum";
  return "local-xwin";
}

function assertCleanPushedHeadForRemoteWinSign(version: string) {
  const dirty = run(
    [
      "git",
      "status",
      "--porcelain",
      "--",
      "Cargo.toml",
      "Cargo.lock",
      "rust-toolchain.toml",
      "crates/",
      ".github/workflows/sign-windows.yml",
    ],
    true,
  );
  if (dirty) {
    throw Error(
      `Windows Certum 云端签名要求工作区已提交且与远端一致。\n请先提交并推送版本 ${version} 改动（例如 bun run bump ${version} → git commit → git push），再执行 bun release ${version}；\n若本次临时仅需应急发未签名 Windows 包，可显式附加 --unsigned-win。`,
    );
  }
  const headSha = run(["git", "rev-parse", "HEAD"], true);
  const remoteBranches = run(["git", "branch", "-r", "--contains", headSha], true);
  if (!remoteBranches) {
    throw Error(
      `当前提交 ${headSha.slice(0, 8)} 尚未推送到 GitHub 远端，无法触发云端 Windows 签名。\n请先执行 git push，再重跑 bun release ${version}；或显式附加 --unsigned-win。`,
    );
  }
  const branch = run(["git", "rev-parse", "--abbrev-ref", "HEAD"], true);
  return {
    headSha,
    workflowRef: branch === "HEAD" ? "main" : branch,
  };
}

function triggerAndDownloadSignedWindowsBinary(
  version: string,
  stage: string,
): string {
  const { headSha, workflowRef } = assertCleanPushedHeadForRemoteWinSign(version);
  console.log(
    `→ 触发 GitHub Actions Windows Certum 签名（${SIGN_WINDOWS_WORKFLOW}, ref=${headSha.slice(0, 8)}, version=${version}）`,
  );
  const beforeMs = Date.now() - 5_000;
  run([
    "gh",
    "workflow",
    "run",
    SIGN_WINDOWS_WORKFLOW,
    "--ref",
    workflowRef,
    "-f",
    `ref=${headSha}`,
    "-f",
    `version=${version}`,
  ]);
  let runInfo: { databaseId: number; url: string; createdAt: string } | null =
    null;
  for (let i = 0; i < 20; i++) {
    Bun.sleepSync(2_000);
    const raw = run(
      [
        "gh",
        "run",
        "list",
        "--workflow",
        SIGN_WINDOWS_WORKFLOW,
        "--event",
        "workflow_dispatch",
        "--limit",
        "5",
        "--json",
        "databaseId,url,createdAt,status",
      ],
      true,
    );
    const items = JSON.parse(raw) as Array<{
      databaseId: number;
      url: string;
      createdAt: string;
      status: string;
    }>;
    const found = items.find((item) => Date.parse(item.createdAt) >= beforeMs);
    if (found) {
      runInfo = found;
      break;
    }
  }
  if (!runInfo) {
    throw Error(
      `已触发 ${SIGN_WINDOWS_WORKFLOW} 但未能在 40 秒内定位 Run ID，请前往 GitHub Actions 查看。`,
    );
  }
  console.log("→ Windows 签名任务已创建：", runInfo.url);
  console.log(
    "  若 certum-signing 环境配置了审批人（Required Reviewer），请打开上述链接点击 Review deployments → Approve。",
  );
  run(["gh", "run", "watch", String(runInfo.databaseId), "--exit-status"]);

  const dlDir = join(stage, "win-signed");
  mkdirSync(dlDir, { recursive: true });
  run([
    "gh",
    "run",
    "download",
    String(runInfo.databaseId),
    "-n",
    `atlink-win32-x64-signed-v${version}`,
    "-D",
    dlDir,
  ]);
  const exePath = join(dlDir, "atlink.exe");
  const shaPath = join(dlDir, "atlink.exe.sha256");
  if (!existsSync(exePath) || !existsSync(shaPath)) {
    throw Error("已下载的 Windows 签名产物不完整（缺少 atlink.exe 或 .sha256）");
  }
  const expectedHash = read(shaPath).trim().split(/\s+/)[0]?.toLowerCase();
  const exeBytes = readFileSync(exePath);
  const actualHash = sha256Hex(exeBytes);
  if (!expectedHash || expectedHash !== actualHash) {
    throw Error(
      `已下载的 Windows 签名产物 SHA-256 校验失败（期望 ${expectedHash}，实际 ${actualHash}）`,
    );
  }
  const sigInfo = verifyPeHasAuthenticodeSignature(exeBytes);
  console.log(
    `✓ Windows 已签名产物校验通过（sha256=${actualHash.slice(0, 12)}…, Authenticode=${sigInfo.certSize} bytes）`,
  );
  return exePath;
}

function pack(
  version: string,
  out: string,
  action = "pack",
  winOpts: WindowsBuildOptions = {},
) {
  if (names.some((name) => existsSync(receipt(out, name, version))))
    throw Error("此版本已有受理记录，请保留产物并用 bun run release --resume");
  if (process.platform !== "darwin") throw Error("四平台构建需要 macOS");
  if (resolveWindowsBuildStrategy(action, winOpts) === "github-certum") {
    // 提前校验工作区与远端同步状态，避免先编译完 macOS/Linux 后才发现尚未提交推送。
    assertCleanPushedHeadForRemoteWinSign(version);
  }
  mkdirSync(out, { recursive: true });
  const stage = mkdtempSync(join(out, "stage-"));
  try {
    buildPackages(version, out, stage, action, winOpts);
  } finally {
    rmSync(stage, { recursive: true, force: true });
  }
}

export function resolveMacosSigningIdentity(
  env: NodeJS.ProcessEnv = process.env,
) {
  const identity =
    env.ATLINK_APPLE_SIGNING_IDENTITY?.trim() ||
    env.APPLE_SIGNING_IDENTITY?.trim() ||
    DEFAULT_MACOS_SIGNING_IDENTITY;
  const allowAdhoc = env.ATLINK_ALLOW_ADHOC_SIGN === "1";
  if (identity === "-" && !allowAdhoc) {
    throw Error("正式发布禁止使用 ad-hoc（-）临时签名");
  }
  const teamMatch = identity.match(/\(([A-Z0-9]{10})\)\s*$/);
  return { identity, teamId: teamMatch?.[1] ?? null, adhoc: identity === "-" };
}

export function renderMacosAppInfoPlist(version: string) {
  const safeVersion = version.replace(/[&<>"']/g, "");
  return `<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key>
  <string>ATLink</string>
  <key>CFBundleDisplayName</key>
  <string>ATLink</string>
  <key>CFBundleIdentifier</key>
  <string>${MACOS_BUNDLE_ID}</string>
  <key>CFBundleExecutable</key>
  <string>ATLink</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleIconFile</key>
  <string>ATLink</string>
  <key>CFBundleShortVersionString</key>
  <string>${safeVersion}</string>
  <key>CFBundleVersion</key>
  <string>${safeVersion}</string>
  <key>LSUIElement</key>
  <true/>
  <key>NSHighResolutionCapable</key>
  <true/>
  <key>LSMinimumSystemVersion</key>
  <string>12.0</string>
</dict>
</plist>
`;
}

export function verifyCodesignInfo(
  details: string,
  expected: { teamId: string | null; adhoc: boolean; identifier: string },
) {
  if (!details.includes(`Identifier=${expected.identifier}`)) {
    throw Error(`签名 Identifier 不匹配（期望 ${expected.identifier}）`);
  }
  if (!/\bflags=.*\bruntime\b/.test(details)) {
    throw Error("签名缺少 Hardened Runtime（--options runtime）");
  }
  if (!expected.adhoc) {
    if (!details.includes("Authority=Developer ID Application:")) {
      throw Error("签名不是正式 Developer ID Application 证书");
    }
    if (details.includes("TeamIdentifier=not set")) {
      throw Error("签名缺少 TeamIdentifier");
    }
    if (
      expected.teamId &&
      !details.includes(`TeamIdentifier=${expected.teamId}`)
    ) {
      throw Error(`签名 TeamIdentifier 不匹配（期望 ${expected.teamId}）`);
    }
  }
}

function codesignDetails(targetPath: string) {
  const res = spawnSync("codesign", ["-dvvv", targetPath], {
    encoding: "utf8",
    stdio: ["inherit", "pipe", "pipe"],
  });
  if (res.error) throw res.error;
  if (res.status !== 0) {
    throw Error(`codesign -dvvv 失败：${res.stderr?.trim() || targetPath}`);
  }
  return `${res.stdout ?? ""}\n${res.stderr ?? ""}`;
}

function signAndVerifyMacosArtifact(
  targetPath: string,
  signing: { identity: string; teamId: string | null; adhoc: boolean },
) {
  const args = [
    "--force",
    "--options",
    "runtime",
    ...(signing.adhoc ? [] : ["--timestamp"]),
    "--identifier",
    MACOS_BUNDLE_ID,
    "--sign",
    signing.identity,
    targetPath,
  ];
  run(["codesign", ...args]);
  run(["codesign", "--verify", "--deep", "--strict", targetPath]);
  verifyCodesignInfo(codesignDetails(targetPath), {
    teamId: signing.teamId,
    adhoc: signing.adhoc,
    identifier: MACOS_BUNDLE_ID,
  });
}

function buildMacosAppBundle(
  binDir: string,
  platform: string,
  version: string,
) {
  const arch = platform.endsWith("arm64") ? "arm64" : "x86_64";
  const appDir = join(binDir, "ATLink.app");
  const contents = join(appDir, "Contents");
  const macosDir = join(contents, "MacOS");
  const resourcesDir = join(contents, "Resources");
  mkdirSync(macosDir, { recursive: true });
  mkdirSync(resourcesDir, { recursive: true });

  const stubSrc = join(root, "crates/atlink-cli/macos/atlink_launcher.c");
  const stubBin = join(macosDir, "ATLink");
  run([
    "clang",
    "-arch",
    arch,
    "-O2",
    "-mmacosx-version-min=12.0",
    "-Wall",
    "-Wextra",
    "-Werror",
    stubSrc,
    "-o",
    stubBin,
  ]);
  chmodSync(stubBin, 0o755);
  copyFileSync(
    join(root, "crates/atlink-cli/assets/ATLink.icns"),
    join(resourcesDir, "ATLink.icns"),
  );
  chmodSync(join(resourcesDir, "ATLink.icns"), 0o644);
  writeFileSync(join(contents, "Info.plist"), renderMacosAppInfoPlist(version));
  chmodSync(join(contents, "Info.plist"), 0o644);
  return appDir;
}

function notarizeMacosAppIfConfigured(appDir: string, stage: string) {
  const profile = process.env.ATLINK_NOTARY_PROFILE?.trim();
  if (!profile) {
    console.log(
      "提示：已用 Developer ID 正式签名；如需公证，可设置 ATLINK_NOTARY_PROFILE=<profile>",
    );
    return;
  }
  const zipPath = join(stage, `ATLink-notary-${Date.now()}.zip`);
  try {
    run(["ditto", "-c", "-k", "--keepParent", appDir, zipPath]);
    run([
      "xcrun",
      "notarytool",
      "submit",
      zipPath,
      "--keychain-profile",
      profile,
      "--wait",
    ]);
    run(["xcrun", "stapler", "staple", appDir]);
    run(["spctl", "--assess", "--type", "exec", "--verbose", appDir]);
  } finally {
    rmSync(zipPath, { force: true });
  }
}

function verifyPackedMacosTarball(tarball: string, stage: string) {
  const checkDir = mkdtempSync(join(stage, "sigcheck-"));
  try {
    run(["tar", "-xzf", tarball, "-C", checkDir]);
    const unpackedBin = join(checkDir, "package/bin/atlink");
    const unpackedApp = join(checkDir, "package/bin/ATLink.app");
    const unpackedStub = join(unpackedApp, "Contents/MacOS/ATLink");
    run(["codesign", "--verify", "--deep", "--strict", unpackedBin]);
    run(["codesign", "--verify", "--deep", "--strict", unpackedApp]);
    const checkExec = (filePath: string) => {
      const mode = run(["stat", "-f", "%Lp", filePath], true);
      if ((parseInt(mode, 8) & 0o111) === 0) {
        throw Error(`打包后缺少可执行权限：${filePath} (${mode})`);
      }
    };
    checkExec(unpackedBin);
    checkExec(unpackedStub);
  } finally {
    rmSync(checkDir, { recursive: true, force: true });
  }
}

export function selftestLauncherEnv(
  baseEnv: NodeJS.ProcessEnv,
  isolatedHome: string,
): NodeJS.ProcessEnv {
  return {
    ...baseEnv,
    ATLINK_BIN_PATH: "",
    ATLINK_STATE_DIR: join(isolatedHome, ".atlink"),
    ATLINK_PROGRAM_DIR: "",
    HOME: isolatedHome,
    USERPROFILE: isolatedHome,
  };
}

function stagePackages(
  version: string,
  stage: string,
  action = "pack",
  winOpts: WindowsBuildOptions = {},
) {
  const macosSigning = resolveMacosSigningIdentity();
  const winStrategy = resolveWindowsBuildStrategy(action, winOpts);
  for (const [platform, target] of Object.entries(platforms)) {
    let source: string;
    if (platform === "win32-x64" && winStrategy === "prebuilt-signed") {
      source = resolve(winOpts.winBinPath!);
      const exeBytes = readFileSync(source);
      const sigInfo = verifyPeHasAuthenticodeSignature(exeBytes);
      console.log(
        `→ 复用本地已签名 Windows 产物 ${source}（Authenticode=${sigInfo.certSize} bytes）`,
      );
    } else if (platform === "win32-x64" && winStrategy === "github-certum") {
      source = triggerAndDownloadSignedWindowsBinary(version, stage);
    } else {
      if (platform === "win32-x64" && action === "publish") {
        console.warn(
          "⚠ 已显式跳过 Windows Certum 签名，当前将使用本地 cargo xwin 无签名产物",
        );
      }
      source = build(platform, target);
    }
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
    if (platform.startsWith("darwin-")) {
      console.log("→ 签名与打包", platform, "ATLink.app");
      signAndVerifyMacosArtifact(bin, macosSigning);
      const appDir = buildMacosAppBundle(join(dir, "bin"), platform, version);
      signAndVerifyMacosArtifact(appDir, macosSigning);
      notarizeMacosAppIfConfigured(appDir, stage);
    }
  }
  const launcher = join(stage, main);
  mkdirSync(launcher);
  for (const f of ["package.json", "cli.mjs", "README.md", "update-verify.mjs"])
    copyFileSync("npm/" + main + "/" + f, join(launcher, f));
  chmodSync(join(launcher, "cli.mjs"), 0o755);
  const selftestHome = mkdtempSync(join(stage, ".selftest-home-"));
  let actual = "";
  try {
    actual = run(
      ["node", join(launcher, "cli.mjs"), "--version"],
      true,
      root,
      selftestLauncherEnv(process.env, selftestHome),
    );
  } finally {
    rmSync(selftestHome, { recursive: true, force: true });
  }
  if (actual !== "atlink " + version) throw Error("启动器版本异常 " + actual);
}

function buildPackages(
  version: string,
  out: string,
  stage: string,
  action = "pack",
  winOpts: WindowsBuildOptions = {},
) {
  stagePackages(version, stage, action, winOpts);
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
        { ...process.env, COPYFILE_DISABLE: "1" },
      ),
    );
    const file = filename(name, version);
    const isDarwin = name.includes("darwin-");
    const files =
      name === main
        ? LAUNCHER_PACK_FILES
        : isDarwin
          ? MACOS_APP_REQUIRED_FILES
          : [
              "package.json",
              name.includes("win32") ? "bin/atlink.exe" : "bin/atlink",
            ];
    const hasJunk = pkg.files.some((f: { path: string }) =>
      /(^|\/)(\._.*|__MACOSX|\.DS_Store)$/.test(f.path),
    );
    if (
      hasJunk ||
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
    if (isDarwin) {
      verifyPackedMacosTarball(join(stage, file), stage);
    }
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

function ed25519PrivateKeyFromSeed(seedHex: string) {
  if (!/^[0-9a-f]{64}$/.test(seedHex)) throw Error("Ed25519 私钥种子必须为 64 位小写 hex");
  const seed = Buffer.from(seedHex, "hex");
  const prefix = Buffer.from("302e020100300506032b657004220420", "hex");
  return createPrivateKey({
    key: Buffer.concat([prefix, seed]),
    format: "der",
    type: "pkcs8",
  });
}

export type ProductionSigningKey = {
  purpose: "production";
  alg: "ed25519";
  keyId: string;
  seedHex: string;
  publicKeyHex: string;
  createdAt: string;
};

export function defaultProductionKeyPath() {
  return (
    process.env.ATLINK_UPDATE_SIGNING_KEY?.trim() ||
    join(homedir(), ".atlink-release", "atlink-update-signing-key.json")
  );
}

/** 生成 ATLink 专属离线生产 Ed25519 密钥对，严格拒绝写入代码仓库内并强制 0700/0600 权限。 */
export function generateProductionSigningKey(
  outPath = defaultProductionKeyPath(),
  repoRoot = root,
) {
  const absOut = resolve(outPath);
  const rel = relative(resolve(repoRoot), absOut);
  if (!rel.startsWith("..") && !isAbsolute(rel)) {
    throw Error("拒绝将生产私钥写入代码仓库内，请放到仓库外目录（如 ~/.atlink-release/）");
  }
  if (existsSync(absOut)) {
    throw Error("密钥文件已存在，拒绝覆盖：" + absOut);
  }
  const { publicKey, privateKey } = generateKeyPairSync("ed25519");
  const seedHex = Buffer.from(
    privateKey.export({ format: "der", type: "pkcs8" }),
  )
    .subarray(-32)
    .toString("hex");
  const publicKeyHex = Buffer.from(
    publicKey.export({ format: "der", type: "spki" }),
  )
    .subarray(-32)
    .toString("hex");
  const keyId = derivedKeyId(publicKeyHex);
  const record: ProductionSigningKey = {
    purpose: "production",
    alg: "ed25519",
    keyId,
    seedHex,
    publicKeyHex,
    createdAt: new Date().toISOString(),
  };
  mkdirSync(dirname(absOut), { recursive: true, mode: 0o700 });
  chmodSync(dirname(absOut), 0o700);
  writeFileSync(absOut, JSON.stringify(record, null, 2) + "\n", { mode: 0o600 });
  chmodSync(absOut, 0o600);
  return { path: absOut, keyId, publicKeyHex };
}

export function loadProductionSigningKey(keyPath: string): ProductionSigningKey {
  const data = JSON.parse(read(keyPath)) as Partial<ProductionSigningKey> & {
    label?: string;
  };
  if (data.label === TEST_KEY_LABEL || data.purpose !== "production") {
    throw Error("拒绝将测试密钥或非生产密钥用于正式签名");
  }
  if (
    data.alg !== "ed25519" ||
    !data.seedHex ||
    !data.publicKeyHex ||
    !data.keyId
  ) {
    throw Error("生产签名密钥文件缺少必要字段");
  }
  const priv = ed25519PrivateKeyFromSeed(data.seedHex);
  const derivedPub = Buffer.from(
    createPublicKey(priv).export({ format: "der", type: "spki" }),
  )
    .subarray(-32)
    .toString("hex");
  if (derivedPub !== data.publicKeyHex || derivedKeyId(derivedPub) !== data.keyId) {
    throw Error("生产签名密钥文件公钥或 keyId 与私钥不匹配");
  }
  return data as ProductionSigningKey;
}

/** 使用负责人离线生产私钥对 5 个打包产物生成可上传至 CDN 的 `latest.json` 清单。 */
export function signProductionManifest(input: {
  outDir: string;
  version: string;
  keyPath: string;
  sequence: number;
  releaseNotes: string;
  minLauncherVersion?: string;
  storage?: { min: number; max: number };
  signedAt?: string;
  outFile?: string;
  yank?: {
    yankedVersions: string[];
    revokedVersions: string[];
    revokedKeyIds: string[];
  };
}) {
  if (!Number.isSafeInteger(input.sequence) || input.sequence < 1) {
    throw Error("sequence 必须为正整数");
  }
  const key = loadProductionSigningKey(input.keyPath);
  const packages = readPackedBytes(input.outDir, input.version);
  const unsigned = {
    schema: "atlink.update.v1",
    version: input.version,
    channel: "stable",
    sequence: input.sequence,
    minLauncherVersion: input.minLauncherVersion ?? "0.2.1",
    storage: input.storage ?? { min: 1, max: 1 },
    releaseNotes: input.releaseNotes,
    packages: RELEASE_PACKAGES.map((name) =>
      packageManifestEntry(name, input.version, packages[name]),
    ),
    yank: input.yank ?? {
      yankedVersions: [],
      revokedVersions: [],
      revokedKeyIds: [],
    },
    signedAt: input.signedAt ?? new Date().toISOString(),
    keyId: key.keyId,
  };
  const signature = signEd25519(
    null,
    signingBytes(unsigned),
    ed25519PrivateKeyFromSeed(key.seedHex),
  );
  const signed = {
    ...unsigned,
    signature: { alg: "ed25519", value: Buffer.from(signature).toString("base64") },
  };
  verifyManifest(
    signed,
    {
      purpose: "production",
      keys: [{ keyId: key.keyId, alg: "ed25519", publicKeyHex: key.publicKeyHex }],
    },
    { allowTestTrustRoot: false },
  );
  const outFile = input.outFile ?? join(input.outDir, "latest.json");
  writeFileSync(outFile, JSON.stringify(signed, null, 2) + "\n");
  return { signed, outFile };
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
    ed25519PrivateKeyFromSeed(signer.seedHex),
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

/** 根据线上 latest.json 自动计算下一个单调递增 sequence：首次 404 返回 1，同版本续发复用原序号，新版本 +1。 */
export async function resolveNextSequence(
  version: string,
  manifestUrl = process.env.ATLINK_UPDATE_MANIFEST_URL?.trim() || defaultManifestUrl,
  fetcher: typeof fetch = fetch,
): Promise<number> {
  const resp = await fetcher(manifestUrl, {
    headers: { Accept: "application/json", "Cache-Control": "no-cache" },
    signal: AbortSignal.timeout(10_000),
  });
  if (resp.status === 404) return 1;
  if (!resp.ok) {
    throw Error(`无法查询线上更新清单（HTTP ${resp.status}），为防序号回退已中止发布 CDN`);
  }
  const live = (await resp.json()) as { version?: unknown; sequence?: unknown };
  if (
    typeof live.sequence !== "number" ||
    !Number.isSafeInteger(live.sequence) ||
    live.sequence < 1
  ) {
    throw Error("线上 latest.json 的 sequence 字段异常，已中止发布 CDN");
  }
  return live.version === version ? live.sequence : live.sequence + 1;
}

/** 解析 `git ls-remote --tags origin refs/tags/<tag> refs/tags/<tag>^{}` 输出，优先返回 annotated tag 解引用后的 commit SHA。 */
export function parseRemoteTagCommit(output: string, tag: string): string | null {
  const ref = `refs/tags/${tag}`;
  const peeledRef = `${ref}^{}`;
  let direct: string | null = null;
  let peeled: string | null = null;
  for (const rawLine of output.split(/\r?\n/)) {
    const line = rawLine.trim();
    if (!line) continue;
    const [sha, name] = line.split(/\s+/);
    if (!sha || !/^[0-9a-f]{40}$/i.test(sha)) continue;
    if (name === peeledRef) peeled = sha.toLowerCase();
    else if (name === ref) direct = sha.toLowerCase();
  }
  return peeled ?? direct;
}

function assertPushedReleaseCommit(
  version: string,
  exec: (args: string[], capture?: boolean) => string = (args, capture) =>
    run(args, capture),
): string {
  const current = syncVersion(root);
  if (current !== version) {
    throw Error(
      `当前 HEAD 版本为 ${current}，与发布目标 ${version} 不一致。\n请先运行 bun run bump ${version} → git commit → git push，再执行 bun run release ${version}。`,
    );
  }
  const dirty = exec(
    [
      "git",
      "status",
      "--porcelain",
      "--",
      "Cargo.toml",
      "Cargo.lock",
      "npm/",
    ],
    true,
  );
  if (dirty) {
    throw Error(
      `版本文件存在未提交改动，无法保证 GitHub Release tag 指向正确提交。\n请先提交并推送版本 ${version} 改动（git commit → git push），再执行 bun run release ${version}。`,
    );
  }
  const headSha = exec(["git", "rev-parse", "HEAD"], true).toLowerCase();
  const remoteBranches = exec(["git", "branch", "-r", "--contains", headSha], true);
  if (!remoteBranches) {
    throw Error(
      `当前提交 ${headSha.slice(0, 8)} 尚未推送到 GitHub 远端，为防止 tag 错位已中止发布。\n请先执行 git push（如需签名 tag，可先 git tag -s v${version} && git push origin v${version}），再执行 bun run release ${version}。`,
    );
  }
  const tag = "v" + version;
  const remoteTagSha = parseRemoteTagCommit(
    exec(["git", "ls-remote", "--tags", "origin", `refs/tags/${tag}`, `refs/tags/${tag}^{}`], true),
    tag,
  );
  if (remoteTagSha && remoteTagSha !== headSha) {
    throw Error(
      `远端已存在标签 ${tag}，但它指向 ${remoteTagSha.slice(0, 8)}，与当前提交 ${headSha.slice(0, 8)} 不一致，已中止发布以防张冠李戴。`,
    );
  }
  return headSha;
}

/** 将已签名的 latest.json 挂到 GitHub Release，自动触发 mirror-r2.yml 上传至 R2 CDN。 */
export function publishGithubReleaseManifest(
  version: string,
  manifestFile: string,
  notes: string,
  exec: (args: string[], capture?: boolean) => string = (args, capture) =>
    run(args, capture),
  targetCommit?: string,
) {
  const tag = "v" + version;
  let exists = false;
  try {
    exec(["gh", "release", "view", tag], true);
    exists = true;
  } catch {
    exists = false;
  }
  if (!exists) {
    const args = [
      "gh",
      "release",
      "create",
      tag,
      manifestFile,
      "--title",
      "ATLink " + tag,
      "--notes",
      notes,
    ];
    if (targetCommit) {
      const normalizedTarget = targetCommit.toLowerCase();
      const remoteTagSha = parseRemoteTagCommit(
        exec(
          [
            "git",
            "ls-remote",
            "--tags",
            "origin",
            `refs/tags/${tag}`,
            `refs/tags/${tag}^{}`,
          ],
          true,
        ),
        tag,
      );
      if (remoteTagSha) {
        if (remoteTagSha !== normalizedTarget) {
          throw Error(
            `远端已存在标签 ${tag}，但它指向 ${remoteTagSha.slice(0, 8)}，与当前提交 ${normalizedTarget.slice(0, 8)} 不一致，已中止创建 Release。`,
          );
        }
        // 远端已有同名 tag（例如负责人手工 SSH 签名推送），显式复用而不让 gh 新建未签名 tag。
        args.push("--verify-tag");
      } else {
        args.push("--target", normalizedTarget);
      }
    }
    exec(args);
    return "created";
  }
  exec(["gh", "release", "upload", tag, manifestFile, "--clobber"]);
  exec(["gh", "workflow", "run", "mirror-r2.yml", "-f", "tag=" + tag]);
  return "updated";
}

async function publishCdnUpdate(
  out: string,
  version: string,
  notes: string,
  targetCommit: string,
) {
  const keyPath = defaultProductionKeyPath();
  if (!existsSync(keyPath)) {
    console.warn(
      `⚠ 未找到生产签名私钥 ${keyPath}，已跳过 CDN 更新清单推送（先运行 bun run update:keygen 或设置 ATLINK_UPDATE_SIGNING_KEY）`,
    );
    return;
  }
  const sequence = await resolveNextSequence(version);
  const { outFile, signed } = signProductionManifest({
    outDir: out,
    version,
    keyPath,
    sequence,
    releaseNotes: notes,
  });
  verifyManifest(signed, PRODUCTION_TRUST_ROOT, { allowTestTrustRoot: false });
  console.log("✓ 已自动签名更新清单", outFile, `(sequence=${sequence})`);
  const mode = publishGithubReleaseManifest(
    version,
    outFile,
    notes,
    undefined,
    targetCommit,
  );
  console.log(
    mode === "created"
      ? `✓ 已发布 GitHub Release v${version}，GitHub Actions 将自动验签并更新 cdn.artec.net/atlink/latest.json`
      : `✓ 已更新 GitHub Release v${version} 并触发 mirror-r2.yml 同步至 CDN`,
  );
}

function parseFlagValue(args: string[], flag: string): string | undefined {
  const idx = args.indexOf(flag);
  if (idx < 0) return undefined;
  const val = args[idx + 1];
  if (!val || val.startsWith("--")) throw Error("参数 " + flag + " 缺少取值");
  return val;
}

function stripFlagPairs(args: string[], flags: string[]): string[] {
  const out: string[] = [];
  for (let i = 0; i < args.length; i++) {
    if (flags.includes(args[i])) {
      i++;
      continue;
    }
    out.push(args[i]);
  }
  return out;
}

function handleKeygen(rest: string[]) {
  const outPath = parseFlagValue(rest, "--out") ?? defaultProductionKeyPath();
  const created = generateProductionSigningKey(outPath);
  console.log("✓ 已生成 ATLink 生产更新 Ed25519 密钥对（私钥仅保存在仓库外，严禁提交到 Git）");
  console.log("私钥文件      :", created.path);
  console.log("keyId         :", created.keyId);
  console.log("publicKeyHex  :", created.publicKeyHex);
  console.log("\n请将以下公钥片段嵌入 crates/atlink-cli/src/update/trust.rs -> production_trust_root():");
  console.log(`TrustKey {\n    key_id: "${created.keyId}".into(),\n    alg: "ed25519".into(),\n    public_key_hex: "${created.publicKeyHex}".into(),\n}`);
  console.log("\n以及 npm/@artec/atlink/update-verify.mjs -> PRODUCTION_TRUST_ROOT.keys:");
  console.log(`{ keyId: "${created.keyId}", alg: "ed25519", publicKeyHex: "${created.publicKeyHex}" }`);
}

async function handleSignManifest(rest: string[], version: string) {
  const keyPath = parseFlagValue(rest, "--key") ?? defaultProductionKeyPath();
  const seqRaw = parseFlagValue(rest, "--sequence");
  const sequence = seqRaw ? Number(seqRaw) : await resolveNextSequence(version);
  const notes = parseFlagValue(rest, "--notes") ?? `ATLink ${version}`;
  const outDir = parseFlagValue(rest, "--dir") ?? join(root, "dist/npm", version);
  const outFile = parseFlagValue(rest, "--out");
  const { outFile: written, signed } = signProductionManifest({
    outDir,
    version,
    keyPath,
    sequence,
    releaseNotes: notes,
    outFile,
  });
  console.log("✓ 已使用生产私钥签名并自验通过：", written);
  console.log("version  :", signed.version, "sequence :", signed.sequence, "keyId :", signed.keyId);
}

async function mainCommand() {
  process.chdir(root);
  const [action, ...rest] = Bun.argv.slice(2);
  if (action === "keygen") {
    handleKeygen(rest);
    return;
  }
  if (action === "sign-manifest") {
    const current = syncVersion(root);
    await handleSignManifest(rest, current);
    return;
  }
  const notesOpt = parseFlagValue(rest, "--notes");
  const winBinOpt = parseFlagValue(rest, "--win-bin");
  const skipCdn = rest.includes("--no-cdn");
  const unsignedWin = rest.includes("--unsigned-win");
  const positional = stripFlagPairs(
    rest.filter((item) => item !== "--no-cdn" && item !== "--unsigned-win"),
    ["--notes", "--win-bin"],
  );
  const [arg, ...extra] = positional;
  const resume = action === "publish" && arg === "--resume";
  if (
    !["bump", "pack", "publish", "manifest"].includes(action) ||
    extra.length ||
    (action === "bump" && !arg) ||
    ((action === "pack" || action === "manifest") && arg) ||
    arg === "--help"
  ) {
    console.log(
      "bun run bump patch|minor|major|X.Y.Z\nbun run pack:npm [--win-bin <path>]\nbun run update:keygen [--out <path>]\nbun run release [X.Y.Z|patch|minor|major|--resume|--status] [--notes <说明>] [--win-bin <path>] [--unsigned-win] [--no-cdn]",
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
  let releaseCommit: string | undefined;
  if (action === "publish") {
    const scoped = run(["npm", "config", "get", "@artec:registry"], true);
    if (
      scoped !== "undefined" &&
      scoped.replace(/\/$/, "") !== registry.slice(0, -1)
    )
      throw Error("请检查 @artec:registry，目标必须为 npmjs");
    if (!skipCdn) {
      releaseCommit = assertPushedReleaseCommit(version);
    }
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
  if (!resume)
    pack(version, out, action, {
      winBinPath: winBinOpt,
      unsignedWin,
    });
  if (action === "pack") writeTestSignedManifest(out, version);
  console.log("产物目录", out);
  if (action === "publish") {
    try {
      await publish(out, version, resume);
      if (!skipCdn) {
        await publishCdnUpdate(
          out,
          version,
          notesOpt ?? `ATLink ${version}`,
          releaseCommit ?? assertPushedReleaseCommit(version),
        );
      }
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
