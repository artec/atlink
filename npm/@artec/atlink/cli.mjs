#!/usr/bin/env node
// `@artec/atlink` 轻量外壳启动器：按当前平台解析对应预编译 Rust 二进制并透明透传 stdio 与退出码。
// 无参数、`open` 与 `service` 优先使用已安装的稳定入口，不把 npx 缓存当作常驻路径。

import { spawnSync } from "node:child_process";
import { existsSync, readFileSync, realpathSync } from "node:fs";
import { createRequire } from "node:module";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const PLATFORM_PACKAGES = {
  "darwin-arm64": { pkg: "@artec/atlink-darwin-arm64", bin: "atlink" },
  "darwin-x64": { pkg: "@artec/atlink-darwin-x64", bin: "atlink" },
  "linux-x64": { pkg: "@artec/atlink-linux-x64", bin: "atlink" },
  "win32-x64": { pkg: "@artec/atlink-win32-x64", bin: "atlink.exe" },
};

const DEFAULT_UNIX_PATH = "/usr/bin:/bin:/usr/sbin:/sbin";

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

/** 用户配置根：`ATLINK_STATE_DIR` 优先，否则家目录 `.atlink`。不读 shell 初始化脚本。 */
export function resolveConfigRoot(env = process.env) {
  if (env.ATLINK_STATE_DIR && String(env.ATLINK_STATE_DIR).trim()) {
    return String(env.ATLINK_STATE_DIR).trim();
  }
  const home = String(env.HOME || env.USERPROFILE || "").trim();
  return home ? join(home, ".atlink") : ".atlink";
}

function readInstallRecord(configRoot) {
  const path = join(configRoot, "runtime", "install.json");
  if (!existsSync(path)) {
    return null;
  }
  try {
    return JSON.parse(readFileSync(path, "utf8"));
  } catch {
    return null;
  }
}

function firstExisting(paths) {
  for (const candidate of paths) {
    if (candidate && existsSync(candidate)) {
      return candidate;
    }
  }
  return null;
}

/** 定位已安装的稳定程序。记录路径失效时标记 missing，不回落到 npx 缓存去接管。 */
export function resolveInstalledProgram(env = process.env) {
  const names = [
    join("ATLink.app", "Contents", "MacOS", "ATLink"),
    "ATLink",
    "ATLink.exe",
    "launcher",
    "atlink",
    "atlink.exe",
  ];
  const programDir = String(env.ATLINK_PROGRAM_DIR || "").trim();
  if (programDir) {
    const found = firstExisting(names.map((name) => join(programDir, name)));
    if (found) {
      return { path: found, missing: false };
    }
  }
  const record = readInstallRecord(resolveConfigRoot(env));
  if (!record) {
    return { path: null, missing: false };
  }
  const recorded = String(record.launcherPath || record.programPath || "").trim();
  if (!recorded) {
    return { path: null, missing: false };
  }
  if (existsSync(recorded)) {
    return { path: recorded, missing: false };
  }
  return { path: recorded, missing: true };
}

export function prefersInstalled(args = []) {
  if (!args.length) {
    return true;
  }
  return ["open", "service", "update", "--once", "--temporary"].includes(args[0]);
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

/** 启动时选择二进制：显式覆盖优先，其次已安装入口，最后才用当前 npm 包。 */
export function resolveLaunchBinary(
  args = [],
  env = process.env,
  platform = process.platform,
  arch = process.arch,
) {
  if (env.ATLINK_BIN_PATH && String(env.ATLINK_BIN_PATH).trim()) {
    return String(env.ATLINK_BIN_PATH).trim();
  }
  const installed = resolveInstalledProgram(env);
  if (installed.missing && prefersInstalled(args)) {
    throw new Error(
      `已安装程序不在记录路径 \`${installed.path}\`。请重新定位稳定入口后再打开。`,
    );
  }
  if (installed.path && !installed.missing) {
    return installed.path;
  }
  return resolveBinaryPath(env, platform, arch);
}

/** GUI 登录可能没有交互式 PATH。只补系统默认路径，不执行 shell 初始化脚本。 */
export function launcherEnv(env = process.env, platform = process.platform) {
  const next = { ...env };
  if (!next.PATH || !String(next.PATH).trim()) {
    if (platform === "win32") {
      const root = next.SystemRoot || "C:\\Windows";
      next.PATH = `${root}\\System32;${root}`;
    } else {
      next.PATH = DEFAULT_UNIX_PATH;
    }
  }
  return next;
}

function spawnCwd(env = process.env) {
  const root = resolveConfigRoot(env);
  return existsSync(root) ? root : undefined;
}

function main() {
  const args = process.argv.slice(2);
  let binPath;
  try {
    binPath = resolveLaunchBinary(args);
  } catch (err) {
    console.error(`[atlink] ${err instanceof Error ? err.message : String(err)}`);
    process.exit(1);
  }

  const res = spawnSync(binPath, args, {
    stdio: "inherit",
    env: launcherEnv(),
    cwd: spawnCwd(),
  });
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
