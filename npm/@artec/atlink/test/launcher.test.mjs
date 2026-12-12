// `@artec/atlink` npm 外壳启动器自测：校验四平台映射与真实 Rust `atlink` 二进制透传。

import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { existsSync, mkdtempSync, rmSync, symlinkSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { resolveBinaryPath, resolvePlatformTarget } from "../cli.mjs";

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
