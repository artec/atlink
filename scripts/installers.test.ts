import { test, expect } from "bun:test";
import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import {
  chmodSync,
  existsSync,
  lstatSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  readlinkSync,
  rmSync,
  symlinkSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { PRODUCTION_TRUST_ROOT } from "../npm/@artec/atlink/update-verify.mjs";

const REPO_ROOT = resolve(import.meta.dir, "..");
const INSTALL_SH = join(REPO_ROOT, "install.sh");
const INSTALL_PS1 = join(REPO_ROOT, "install.ps1");
const MIRROR_SH = join(REPO_ROOT, "scripts/mirror-release-r2.sh");
const PROD_KEY_ID = PRODUCTION_TRUST_ROOT.keys[0].keyId;

function sha256(bytes: Uint8Array): string {
  return createHash("sha256").update(bytes).digest("hex");
}

function hostPlatformSlug(): string {
  if (process.platform === "darwin") {
    return process.arch === "arm64" ? "darwin-arm64" : "darwin-x64";
  }
  return "linux-x64";
}

function makeFakePackageTgz(
  workDir: string,
  version: string,
  opts: { withSymlink?: boolean; withTraversal?: boolean; withApp?: boolean } = {},
): Uint8Array {
  const stage = join(workDir, `pkg-${version}-${Math.random().toString(16).slice(2)}`);
  const binDir = join(stage, "package/bin");
  mkdirSync(binDir, { recursive: true });
  const binPath = join(binDir, "atlink");
  writeFileSync(binPath, `#!/bin/sh\necho "atlink ${version}"\n`);
  chmodSync(binPath, 0o755);

  if (opts.withApp) {
    const appExeDir = join(binDir, "ATLink.app/Contents/MacOS");
    mkdirSync(appExeDir, { recursive: true });
    const appExe = join(appExeDir, "ATLink");
    writeFileSync(appExe, `#!/bin/sh\necho "app-atlink ${version}"\n`);
    chmodSync(appExe, 0o755);
  }
  if (opts.withSymlink) {
    symlinkSync("/etc/passwd", join(binDir, "leak"));
  }

  const outTgz = join(workDir, `out-${version}-${Math.random().toString(16).slice(2)}.tgz`);
  if (opts.withTraversal) {
    // 构造带 ../escape.txt 路径穿越条目的恶意 tar.gz
    const py = spawnSync(
      "python3",
      [
        "-c",
        `import io, tarfile, sys
with tarfile.open(sys.argv[1], 'w:gz') as tf:
    info = tarfile.TarInfo('../escape.txt')
    data = b'pwn'
    info.size = len(data)
    tf.addfile(info, io.BytesIO(data))`,
        outTgz,
      ],
      { encoding: "utf8" },
    );
    if (py.status !== 0) {
      throw new Error(`无法构造路径穿越测试归档: ${py.stderr}`);
    }
    return readFileSync(outTgz);
  }

  const tar = spawnSync("tar", ["-czf", outTgz, "-C", stage, "package"], {
    encoding: "utf8",
  });
  if (tar.status !== 0) {
    throw new Error(`tar 失败: ${tar.stderr}`);
  }
  return readFileSync(outTgz);
}

function makeManifest(
  platform: string,
  version: string,
  tarBytes: Uint8Array,
  overrides: { keyId?: string; hex?: string } = {},
) {
  const pkgName = `@artec/atlink-${platform}`;
  const file = `artec-atlink-${platform}-${version}.tgz`;
  return {
    schema: "atlink.update.v1",
    version,
    channel: "stable",
    sequence: 1,
    minLauncherVersion: "0.2.1",
    storage: { min: 1, max: 1 },
    releaseNotes: `ATLink ${version}`,
    packages: [
      {
        name: pkgName,
        role: "platform",
        platform: platform.split("-")[0],
        arch: platform.split("-")[1],
        locator: {
          type: "npm-tarball",
          package: pkgName,
          version,
          file,
        },
        size: tarBytes.length,
        digest: {
          alg: "sha256",
          hex: overrides.hex ?? sha256(tarBytes),
        },
      },
    ],
    yank: { yankedVersions: [], revokedVersions: [], revokedKeyIds: [] },
    signedAt: "2026-12-25T00:00:00.000Z",
    keyId: overrides.keyId ?? PROD_KEY_ID,
    signature: { alg: "ed25519", value: "stub" },
  };
}

test("install.sh 与 mirror-release-r2.sh 通过严格语法检查", () => {
  const shCheck = spawnSync("/bin/sh", ["-n", INSTALL_SH], { encoding: "utf8" });
  expect(shCheck.status).toBe(0);
  const mirrorCheck = spawnSync("bash", ["-n", MIRROR_SH], { encoding: "utf8" });
  expect(mirrorCheck.status).toBe(0);
});

test("install.sh 完整安装、无 jq 纯 awk 解析、CDN 404 回退 npmjs、升级保留 previous 与离线校验拦截", async () => {
  const work = mkdtempSync(join(tmpdir(), "atlink-installer-test-"));
  const platform = hostPlatformSlug();
  const isDarwin = process.platform === "darwin";

  const tgzV1 = makeFakePackageTgz(work, "0.3.3", { withApp: isDarwin });
  const tgzV2 = makeFakePackageTgz(work, "0.3.4", { withApp: isDarwin });
  const tgzSymlink = makeFakePackageTgz(work, "0.3.5", { withSymlink: true });
  const tgzTraversal = makeFakePackageTgz(work, "0.3.6", { withTraversal: true });

  let mode: "v1-cdn" | "v2-npm-fallback" | "bad-key" | "bad-sha" | "symlink" | "traversal" =
    "v1-cdn";

  const server = Bun.serve({
    port: 0,
    fetch(req) {
      const url = new URL(req.url);
      if (url.pathname === "/atlink/latest.json") {
        if (mode === "v1-cdn") {
          return Response.json(makeManifest(platform, "0.3.3", tgzV1));
        }
        if (mode === "v2-npm-fallback") {
          return Response.json(makeManifest(platform, "0.3.4", tgzV2));
        }
        if (mode === "bad-key") {
          return Response.json(
            makeManifest(platform, "0.3.3", tgzV1, { keyId: "ed25519:deadbeef" }),
          );
        }
        if (mode === "bad-sha") {
          return Response.json(
            makeManifest(platform, "0.3.3", tgzV1, { hex: "0".repeat(64) }),
          );
        }
        if (mode === "symlink") {
          return Response.json(makeManifest(platform, "0.3.5", tgzSymlink));
        }
        if (mode === "traversal") {
          return Response.json(makeManifest(platform, "0.3.6", tgzTraversal));
        }
      }
      if (url.pathname === `/atlink/v0.3.3/artec-atlink-${platform}-0.3.3.tgz`) {
        return new Response(tgzV1);
      }
      if (url.pathname === `/@artec/atlink-${platform}/-/atlink-${platform}-0.3.4.tgz`) {
        return new Response(tgzV2);
      }
      if (url.pathname === `/atlink/v0.3.5/artec-atlink-${platform}-0.3.5.tgz`) {
        return new Response(tgzSymlink);
      }
      if (url.pathname === `/atlink/v0.3.6/artec-atlink-${platform}-0.3.6.tgz`) {
        return new Response(tgzTraversal);
      }
      return new Response("Not Found", { status: 404 });
    },
  });

  const base = `http://127.0.0.1:${server.port}`;
  const fakeHome = join(work, "home");
  const stateDir = join(fakeHome, ".atlink");
  const binDir = join(fakeHome, ".local/bin");
  mkdirSync(fakeHome, { recursive: true });

  // 刻意使用不含 Homebrew/jq 的系统基础 PATH，顺带实测裸机 macOS/Linux 的纯 awk JSON 解析路径。
  const runInstaller = async (extraEnv: Record<string, string> = {}) => {
    const proc = Bun.spawn(["/bin/sh", INSTALL_SH, "--no-launch"], {
      stdout: "pipe",
      stderr: "pipe",
      env: {
        ...process.env,
        PATH: "/usr/bin:/bin:/usr/sbin:/sbin",
        HOME: fakeHome,
        ATLINK_STATE_DIR: stateDir,
        ATLINK_BIN_DIR: binDir,
        ATLINK_CDN_BASE: `${base}/atlink`,
        ATLINK_NPM_REGISTRY_URL: base,
        ATLINK_SKIP_CODESIGN_VERIFY: "1",
        ...extraEnv,
      },
    });
    const [status, stdout, stderr] = await Promise.all([
      proc.exited,
      new Response(proc.stdout).text(),
      new Response(proc.stderr).text(),
    ]);
    return { status, stdout, stderr };
  };

  try {
    // 1. 首次从 CDN 完整安装 0.3.3（单行压缩 JSON + 无 jq 纯 awk 解析）
    mode = "v1-cdn";
    const r1 = await runInstaller();
    expect(r1.status, r1.stderr || r1.stdout).toBe(0);
    expect(readFileSync(join(stateDir, "program/current"), "utf8")).toBe("0.3.3");
    expect(
      existsSync(join(stateDir, `program/versions/0.3.3/${platform}/atlink`)),
    ).toBe(true);
    const installJson = JSON.parse(
      readFileSync(join(stateDir, "runtime/install.json"), "utf8"),
    );
    const expectedEntry = isDarwin
      ? join(stateDir, "program/ATLink.app/Contents/MacOS/ATLink")
      : join(stateDir, "program/ATLink");
    expect(installJson.launcherPath).toBe(expectedEntry);
    expect(lstatSync(join(binDir, "atlink")).isSymbolicLink()).toBe(true);
    expect(readlinkSync(join(binDir, "atlink"))).toBe(expectedEntry);

    // 2. CDN 404 回退 npmjs 升级至 0.3.4，且保留 previous=0.3.3
    mode = "v2-npm-fallback";
    const r2 = await runInstaller();
    expect(r2.status, r2.stderr || r2.stdout).toBe(0);
    expect(readFileSync(join(stateDir, "program/current"), "utf8")).toBe("0.3.4");
    expect(readFileSync(join(stateDir, "program/previous"), "utf8")).toBe("0.3.3");

    // 3. 错误 keyId 必须拒绝
    mode = "bad-key";
    const rBadKey = await runInstaller();
    expect(rBadKey.status).not.toBe(0);

    // 4. SHA-256 篡改必须拒绝且不污染 current
    mode = "bad-sha";
    const rBadSha = await runInstaller();
    expect(rBadSha.status).not.toBe(0);
    expect(readFileSync(join(stateDir, "program/current"), "utf8")).toBe("0.3.4");

    // 5. 含符号链接的恶意 tar 必须拒绝
    mode = "symlink";
    const rSymlink = await runInstaller();
    expect(rSymlink.status).not.toBe(0);
    expect(readFileSync(join(stateDir, "program/current"), "utf8")).toBe("0.3.4");

    // 6. 含 ../ 路径穿越的恶意 tar 必须拒绝
    mode = "traversal";
    const rTraversal = await runInstaller();
    expect(rTraversal.status).not.toBe(0);
    expect(readFileSync(join(stateDir, "program/current"), "utf8")).toBe("0.3.4");
  } finally {
    server.stop(true);
    rmSync(work, { recursive: true, force: true });
  }
});

test("install.ps1 守住生产信任根 keyId、SHA-256、归档安全、Authenticode 校验与无 BOM UTF-8 写入", () => {
  const ps1 = readFileSync(INSTALL_PS1, "utf8");
  expect(ps1).toContain("atlink.update.v1");
  expect(ps1).toContain(PROD_KEY_ID);
  expect(ps1).toContain("Get-FileHash -LiteralPath $archive -Algorithm SHA256");
  expect(ps1).toContain("Verify-TarSafety");
  expect(ps1).toContain("[IO.FileAttributes]::ReparsePoint");
  expect(ps1).toContain("Get-AuthenticodeSignature -LiteralPath $srcBin");
  expect(ps1).toContain("HashMismatch");
  expect(ps1).toContain("System.Text.UTF8Encoding($false)");
  expect(ps1).toContain('[Environment]::SetEnvironmentVariable("Path", $newPath, "User")');
  expect(ps1).not.toContain("setx ");
});
