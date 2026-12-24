// `@artec/atlink` npm 外壳启动器自测：校验四平台映射与真实 Rust `atlink` 二进制透传。

import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import {
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  symlinkSync,
  writeFileSync,
} from "node:fs";
import { createServer } from "node:net";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import {
  launcherEnv,
  resolveBinaryPath,
  resolveInstalledProgram,
  resolveLaunchBinary,
  resolvePlatformTarget,
} from "../cli.mjs";
import {
  PRODUCTION_TRUST_ROOT,
  derivedKeyId,
  evaluateOffer,
  verifyManifest,
} from "../update-verify.mjs";

const SELF_DIR = dirname(fileURLToPath(import.meta.url));

test("resolves all four planned platform optionalDependencies and rejects unknown platform", () => {
  assert.deepEqual(resolvePlatformTarget("darwin", "arm64"), {
    pkg: "@artec/atlink-darwin-arm64",
    bin: "atlink",
  });
  assert.deepEqual(resolvePlatformTarget("darwin", "x64"), {
    pkg: "@artec/atlink-darwin-x64",
    bin: "atlink",
  });
  assert.deepEqual(resolvePlatformTarget("linux", "x64"), {
    pkg: "@artec/atlink-linux-x64",
    bin: "atlink",
  });
  assert.deepEqual(resolvePlatformTarget("win32", "x64"), {
    pkg: "@artec/atlink-win32-x64",
    bin: "atlink.exe",
  });
  assert.throws(() => resolvePlatformTarget("freebsd", "riscv64"), /暂不支持的平台组合/);
});

test("launcher invokes compiled Rust atlink binary transparently via ATLINK_BIN_PATH", () => {
  const repoRoot = resolve(SELF_DIR, "../../../..");
  const exe = process.platform === "win32" ? "atlink.exe" : "atlink";
  const binPath = join(repoRoot, "target", "debug", exe);
  assert.ok(existsSync(binPath), `请先编译 atlink-cli 二进制：${binPath}`);

  assert.equal(resolveBinaryPath({ ATLINK_BIN_PATH: binPath }), binPath);

  const cliPath = resolve(SELF_DIR, "../cli.mjs");
  const out = spawnSync(process.execPath, [cliPath, "--version"], {
    env: { ...process.env, ATLINK_BIN_PATH: binPath },
    encoding: "utf8",
  });
  assert.equal(out.status, 0);
  assert.match(out.stdout.trim(), /^atlink \d+\.\d+\.\d+$/);

  // 回归测试：通过 npm/npx 常见的 symlink（如 node_modules/.bin/atlink）调用不得静默退出
  const linkDir = mkdtempSync(join(tmpdir(), "atlink-symlink-test-"));
  try {
    const symlinkPath = join(linkDir, "atlink");
    symlinkSync(cliPath, symlinkPath);
    const viaLink = spawnSync(process.execPath, [symlinkPath, "--version"], {
      env: { ...process.env, ATLINK_BIN_PATH: binPath },
      encoding: "utf8",
    });
    assert.equal(viaLink.status, 0);
    assert.match(viaLink.stdout.trim(), /^atlink \d+\.\d+\.\d+$/);
  } finally {
    rmSync(linkDir, { recursive: true, force: true });
  }
});

function debugBinary() {
  const repoRoot = resolve(SELF_DIR, "../../../..");
  const exe = process.platform === "win32" ? "atlink.exe" : "atlink";
  const binPath = join(repoRoot, "target", "debug", exe);
  assert.ok(existsSync(binPath), `请先编译 atlink-cli 二进制：${binPath}`);
  return binPath;
}

function isolatedRoot(tag) {
  const base = process.platform === "win32" ? tmpdir() : "/tmp";
  const root = mkdtempSync(join(base, `atw02-${tag}-`));
  const state = join(root, "状态 目录");
  mkdirSync(state, { recursive: true });
  return { root, state };
}

function writeInstall(state, programPath) {
  const runtime = join(state, "runtime");
  mkdirSync(runtime, { recursive: true });
  writeFileSync(
    join(runtime, "install.json"),
    JSON.stringify({
      launcherPath: programPath,
      programPath,
      serviceCwd: state,
    }),
  );
}

function runBin(binPath, args, env, timeoutMs = 5000) {
  return new Promise((resolveRun, rejectRun) => {
    const child = spawn(binPath, args, { env });
    let stdout = "";
    let stderr = "";
    child.stdout.on("data", (chunk) => {
      stdout += chunk;
    });
    child.stderr.on("data", (chunk) => {
      stderr += chunk;
    });
    const timer = setTimeout(() => {
      child.kill("SIGTERM");
      rejectRun(new Error(`timeout: ${stderr || stdout}`));
    }, timeoutMs);
    child.on("error", rejectRun);
    child.on("exit", (status) => {
      clearTimeout(timer);
      resolveRun({ status, stdout, stderr });
    });
  });
}

function isolatedEnv(state, extra = {}) {
  return {
    ...process.env,
    HOME: state,
    USERPROFILE: state,
    ATLINK_STATE_DIR: state,
    ATLINK_BIN_PATH: "",
    ATLINK_NO_BROWSER: "1",
    PATH: "",
    ...extra,
  };
}

test("GUI login without PATH still locates config root and fills system PATH", () => {
  const env = launcherEnv({ HOME: "/Users/demo", PATH: "" }, "darwin");
  assert.equal(env.PATH, "/usr/bin:/bin:/usr/sbin:/sbin");
  assert.equal(
    resolveLaunchBinary(["service", "status"], {
      HOME: "/Users/demo",
      ATLINK_STATE_DIR: "/tmp/atw02-gui-state",
      ATLINK_BIN_PATH: debugBinary(),
      PATH: "",
    }),
    debugBinary(),
  );
});

test("installed launcher wins after npx cache is cleared", () => {
  const { root, state } = isolatedRoot("cache");
  try {
    const binPath = debugBinary();
    writeInstall(state, binPath);
    const env = isolatedEnv(state);
    assert.equal(resolveInstalledProgram(env).path, binPath);
    assert.equal(resolveLaunchBinary(["service", "status"], env), binPath);
    const cliPath = resolve(SELF_DIR, "../cli.mjs");
    const out = spawnSync(process.execPath, [cliPath, "service", "status"], {
      env: launcherEnv(env),
      encoding: "utf8",
    });
    assert.equal(out.status, 0, out.stderr);
    assert.match(out.stdout, /installed\s+:\s+yes/);
    assert.match(out.stdout, /状态 目录/);
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

test("moved installed binary reports repair instead of falling back silently", () => {
  const { root, state } = isolatedRoot("moved");
  try {
    writeInstall(state, join(state, "missing-atlink"));
    const env = isolatedEnv(state);
    assert.equal(resolveInstalledProgram(env).missing, true);
    assert.throws(() => resolveLaunchBinary(["open"], env), /重新定位稳定入口/);
    const cliPath = resolve(SELF_DIR, "../cli.mjs");
    const out = spawnSync(process.execPath, [cliPath, "open"], {
      env: launcherEnv(env),
      encoding: "utf8",
    });
    assert.equal(out.status, 1);
    assert.match(out.stderr, /重新定位稳定入口/);
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

test("open wakes installed service over IPC and old npx cannot start a second writer", async () => {
  if (process.platform === "win32") {
    return;
  }
  const { root, state } = isolatedRoot("ipc");
  const sock = join(state, "runtime", "control.sock");
  mkdirSync(join(state, "runtime"), { recursive: true });
  const server = createServer((socket) => {
    let buf = "";
    socket.on("data", (chunk) => {
      buf += chunk.toString("utf8");
      if (!buf.includes("\n")) {
        return;
      }
      socket.end(
        `${JSON.stringify({
          ok: true,
          protocol: "atlink-control/0",
          revision: 1,
          generation: 1,
          status: "completed",
          result: {
            managementUrl: "http://127.0.0.1:9527/",
            pairingToken: "ipc-only-not-for-url",
            pairingTransport: "ipc",
          },
        })}\n`,
      );
    });
  });
  await new Promise((resolveListen, rejectListen) => {
    server.once("error", rejectListen);
    server.listen(sock, resolveListen);
  });
  try {
    const binPath = debugBinary();
    const env = isolatedEnv(state, { ATLINK_BIN_PATH: binPath });
    const opened = await runBin(binPath, ["open"], launcherEnv(env));
    assert.equal(opened.status, 0, `${opened.stderr}\n${opened.stdout}`);
    assert.match(opened.stdout, /http:\/\/127\.0\.0\.1:9527\//);
    assert.doesNotMatch(opened.stdout, /pairingToken|ipc-only/);

    const oldNpx = await runBin(binPath, ["run", "--", "claude"], launcherEnv(env));
    assert.equal(oldNpx.status, 1);
    assert.match(oldNpx.stderr, /第二个账本写者/);
  } finally {
    server.close();
    rmSync(root, { recursive: true, force: true });
  }
});

test("held service lock blocks old CLI writer without takeover", async () => {
  if (process.platform === "win32") {
    return;
  }
  const { root, state } = isolatedRoot("lock");
  mkdirSync(join(state, "runtime"), { recursive: true });
  const lockPath = join(state, "runtime", "service.lock");
  writeFileSync(lockPath, "");
  const holder = spawn(
    "python3",
    [
      "-c",
      "import fcntl,os,sys,time\nfd=os.open(sys.argv[1], os.O_RDWR)\nfcntl.flock(fd, fcntl.LOCK_EX)\nprint('held', flush=True)\ntime.sleep(8)\n",
      lockPath,
    ],
    { stdio: ["ignore", "pipe", "pipe"] },
  );
  try {
    await new Promise((resolveHeld, rejectHeld) => {
      holder.stdout.once("data", resolveHeld);
      holder.once("error", rejectHeld);
      holder.once("exit", (code) => {
        rejectHeld(new Error(`lock holder exited: ${code}`));
      });
    });
    const binPath = debugBinary();
    const env = isolatedEnv(state, { ATLINK_BIN_PATH: binPath });
    const run = spawnSync(binPath, ["run", "--state-dir", state, "--", "claude"], {
      env: launcherEnv(env),
      encoding: "utf8",
      timeout: 5000,
    });
    assert.equal(run.status, 1);
    assert.match(run.stderr, /第二个账本写者/);
  } finally {
    holder.kill("SIGTERM");
    rmSync(root, { recursive: true, force: true });
  }
});

test("production trust root embeds valid production key and rejects invalid manifests", () => {
  assert.equal(PRODUCTION_TRUST_ROOT.purpose, "production");
  assert.equal(PRODUCTION_TRUST_ROOT.keys.length, 1);
  const key = PRODUCTION_TRUST_ROOT.keys[0];
  assert.equal(key.keyId, "ed25519:ac6c2d76d3f34edf0768c839243d4fc8");
  assert.equal(derivedKeyId(key.publicKeyHex), key.keyId);
  const pkg = JSON.parse(readFileSync(resolve(SELF_DIR, "../package.json"), "utf8"));
  assert.deepEqual(pkg.files, ["cli.mjs", "update-verify.mjs"]);
  const rejected = evaluateOffer({
    manifest: { schema: "atlink.update.v1" },
    trustRoot: PRODUCTION_TRUST_ROOT,
    registry: {},
    launcherVersion: "0.2.1",
    storageVersion: 1,
    currentVersion: "0.2.1",
  });
  assert.equal(rejected.offer, false);
  assert.throws(() => verifyManifest({ schema: "nope" }, PRODUCTION_TRUST_ROOT));
});

test("bare launch installs stable launcher, starts resident service, wakes, and restarts after stop", async () => {
  if (process.platform === "win32") {
    return;
  }
  const { root, state } = isolatedRoot("bare");
  const cliPath = resolve(SELF_DIR, "../cli.mjs");
  const binPath = debugBinary();
  const baseEnv = isolatedEnv(state, {
    ATLINK_SERVICE_NO_PANEL: "1",
    PATH: process.env.PATH || "/usr/bin:/bin",
  });
  const firstEnv = launcherEnv({ ...baseEnv, ATLINK_BIN_PATH: binPath });
  const installedEnv = launcherEnv({ ...baseEnv, ATLINK_BIN_PATH: "" });
  try {
    // 1. 首次裸跑 `npx @artec/atlink`（无参数）：自动安装稳定入口并在后台启动常驻服务
    const first = await runBin(process.execPath, [cliPath], firstEnv, 12000);
    assert.equal(first.status, 0, `${first.stderr}\n${first.stdout}`);
    assert.match(first.stdout, /http:\/\/127\.0\.0\.1:9527\//);
    assert.doesNotMatch(first.stdout, /pairingToken|#/);

    const installPath = join(state, "runtime", "install.json");
    assert.ok(existsSync(installPath), "首次启动必须写入 runtime/install.json");
    const install = JSON.parse(readFileSync(installPath, "utf8"));
    assert.ok(existsSync(install.launcherPath), "稳定 launcher 必须存在");
    assert.ok(existsSync(join(state, "program", "current")), "program/current 必须存在");

    // 2. 不再提供 ATLINK_BIN_PATH，完全经已安装 launcher 查询状态、二次唤起并拒绝 --once 双写
    const statusRunning = await runBin(
      process.execPath,
      [cliPath, "service", "status"],
      installedEnv,
      5000,
    );
    assert.equal(statusRunning.status, 0, statusRunning.stderr);
    assert.match(statusRunning.stdout, /installed\s+:\s+yes/);
    assert.match(statusRunning.stdout, /running\s+:\s+yes/);
    assert.match(statusRunning.stdout, /ipc\s+:\s+up/);

    const second = await runBin(process.execPath, [cliPath], installedEnv, 5000);
    assert.equal(second.status, 0, `${second.stderr}\n${second.stdout}`);
    assert.match(second.stdout, /http:\/\/127\.0\.0\.1:9527\//);

    const onceConflict = await runBin(process.execPath, [cliPath, "--once"], installedEnv, 5000);
    assert.equal(onceConflict.status, 1);
    assert.match(onceConflict.stderr, /第二个账本写者/);

    // 3. 停止常驻服务并模拟残留失效套接字后，再次裸跑应自动清理并重新拉起常驻服务
    const stopped = await runBin(
      process.execPath,
      [cliPath, "service", "stop"],
      installedEnv,
      5000,
    );
    assert.equal(stopped.status, 0, stopped.stderr);
    await new Promise((resolveWait) => setTimeout(resolveWait, 250));
    writeFileSync(join(state, "runtime", "control.sock"), "");

    const restarted = await runBin(process.execPath, [cliPath], installedEnv, 12000);
    assert.equal(restarted.status, 0, `${restarted.stderr}\n${restarted.stdout}`);
    assert.match(restarted.stdout, /http:\/\/127\.0\.0\.1:9527\//);

    const statusRestarted = await runBin(
      process.execPath,
      [cliPath, "service", "status"],
      installedEnv,
      5000,
    );
    assert.equal(statusRestarted.status, 0, statusRestarted.stderr);
    assert.match(statusRestarted.stdout, /running\s+:\s+yes/);
    assert.match(statusRestarted.stdout, /ipc\s+:\s+up/);
  } finally {
    await runBin(process.execPath, [cliPath, "service", "stop"], installedEnv, 5000).catch(() => {});
    await new Promise((resolveWait) => setTimeout(resolveWait, 200));
    rmSync(root, { recursive: true, force: true });
  }
});
