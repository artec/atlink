#!/usr/bin/env node
// `@artec/atlink` 轻量外壳启动器：按当前平台解析对应预编译 Rust 二进制并透明透传 stdio 与退出码。

import { spawnSync } from "node:child_process";
import { existsSync, realpathSync } from "node:fs";
import { createRequire } from "node:module";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const PLATFORM_PACKAGES = {
  "darwin-arm64": { pkg: "@artec/atlink-darwin-arm64", bin: "atlink" },
  "darwin-x64": { pkg: "@artec/atlink-darwin-x64", bin: "atlink" },
  "linux-x64": { pkg: "@artec/atlink-linux-x64", bin: "atlink" },
  "win32-x64": { pkg: "@artec/atlink-win32-x64", bin: "atlink.exe" },
};

/** 根据 `(platform, arch)` 返回对应的平台子包元数据。 */
export function resolvePlatformTarget(platform = process.platform, arch = process.arch) {
  const key = `${platform}-${arch}`;
  const target = PLATFORM_PACKAGES[key];
  if (!target) {
    throw new Error(
      `暂不支持的平台组合：${key}（已规划支持：${Object.keys(PLATFORM_PACKAGES).join(", ")}）`,
    );
  }
  return target;
}

/** 定位本机可执行 Rust `atlink` 二进制路径。 */
export function resolveBinaryPath(env = process.env, platform = process.platform, arch = process.arch) {
  if (env.ATLINK_BIN_PATH && env.ATLINK_BIN_PATH.trim()) {
    return env.ATLINK_BIN_PATH.trim();
  }
  const { pkg, bin } = resolvePlatformTarget(platform, arch);
  const require = createRequire(import.meta.url);
  try {
    const pkgJsonPath = require.resolve(`${pkg}/package.json`);
    const candidate = join(dirname(pkgJsonPath), "bin", bin);
    if (existsSync(candidate)) {
      return candidate;
    }
  } catch {
    // 继续尝试单仓本地相对路径
  }

  const selfDir = dirname(fileURLToPath(import.meta.url));
  const localCandidate = join(selfDir, "..", pkg.replace("@artec/", ""), "bin", bin);
  if (existsSync(localCandidate)) {
    return localCandidate;
  }

  throw new Error(
    `未找到 ${pkg} 的预编译二进制（bin/${bin}）。请确认已安装对应 optionalDependencies 或通过 ATLINK_BIN_PATH 指定二进制路径。`,
  );
}

function main() {
  let binPath;
  try {
    binPath = resolveBinaryPath();
  } catch (err) {
    console.error(`[atlink] ${err instanceof Error ? err.message : String(err)}`);
    process.exit(1);
  }

  const res = spawnSync(binPath, process.argv.slice(2), { stdio: "inherit" });
  if (res.error) {
    console.error(`[atlink] 启动二进制失败：${res.error.message}`);
    process.exit(1);
  }
  if (res.signal) {
    process.kill(process.pid, res.signal);
  }
  process.exit(res.status ?? 0);
}

function isInvokedAsMain() {
  if (!process.argv[1]) {
    return false;
  }
  try {
    return realpathSync(fileURLToPath(import.meta.url)) === realpathSync(process.argv[1]);
  } catch {
    return false;
  }
}

if (isInvokedAsMain()) {
  main();
}
