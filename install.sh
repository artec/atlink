#!/usr/bin/env sh
# ATLink 一键安装脚本（macOS / Linux，零 Node.js 依赖，严格 POSIX sh 兼容 dash/sh/zsh/bash）。
#
# 用法：
#   curl -fsSL https://cdn.artec.net/atlink/install.sh | sh
#   curl -fsSL https://cdn.artec.net/atlink/install.sh | sh -s -- --no-launch
#
# 安全不变量：
# - 校验 latest.json 的 schema（atlink.update.v1）与内置正式生产 keyId；
# - 强制校验下载包精确字节数与 SHA-256；
# - 解压前预检 tar 条目，拒绝路径穿越、绝对路径、盘符、软/硬链接；
# - 安装进标准 ~/.atlink/program/ 布局，与 npx @artec/atlink 完全同源，无缝衔接自动更新。
set -eu

CDN_BASE="${ATLINK_CDN_BASE:-https://cdn.artec.net/atlink}"
CDN_BASE="${CDN_BASE%/}"
NPM_REGISTRY="${ATLINK_NPM_REGISTRY_URL:-https://registry.npmjs.org}"
NPM_REGISTRY="${NPM_REGISTRY%/}"
EXPECTED_KEY_ID="${ATLINK_EXPECTED_KEY_ID:-ed25519:ac6c2d76d3f34edf0768c839243d4fc8}"
NO_LAUNCH="${ATLINK_INSTALL_NO_LAUNCH:-0}"
INSTALL_LOCALE="zh-Hans"

info() { printf '\033[1;36m>\033[0m %s\n' "$*"; }
warn() { printf '\033[1;33m!\033[0m %s\n' "$*"; }
fail() { printf '\033[1;31mx\033[0m %s\n' "$*" >&2; exit 1; }

resolve_locale() {
  raw="$1"
  if [ "$raw" = "system" ]; then
    raw="${LC_ALL:-${LC_MESSAGES:-${LANG:-en}}}"
  fi
  norm=$(printf '%s' "$raw" | tr '[:upper:]_' '[:lower:]-')
  case "$norm" in
    zh*hant*|zh-tw*|zh-hk*|zh-mo*) INSTALL_LOCALE="zh-Hant" ;;
    zh*) INSTALL_LOCALE="zh-Hans" ;;
    *) INSTALL_LOCALE="en" ;;
  esac
}

msg() {
  key="$1"
  case "$INSTALL_LOCALE:$key" in
    zh-Hans:installing) printf '%s' "正在安装 ATLink（$CDN_BASE）" ;;
    zh-Hant:installing) printf '%s' "正在安裝 ATLink（$CDN_BASE）" ;;
    en:installing) printf '%s' "Installing ATLink ($CDN_BASE)" ;;
    zh-Hans:target) printf '%s' "检测到平台：$2" ;;
    zh-Hant:target) printf '%s' "偵測到平台：$2" ;;
    en:target) printf '%s' "Detected platform: $2" ;;
    zh-Hans:manifest_fail) printf '%s' "无法获取或解析发布清单：$2" ;;
    zh-Hant:manifest_fail) printf '%s' "無法取得或解析發佈清單：$2" ;;
    en:manifest_fail) printf '%s' "Failed to fetch or parse release manifest: $2" ;;
    zh-Hans:bad_key) printf '%s' "发布清单 keyId 与内置正式信任根不匹配，已中止安装" ;;
    zh-Hant:bad_key) printf '%s' "發佈清單 keyId 與內建正式信任根不符，已中止安裝" ;;
    en:bad_key) printf '%s' "Manifest keyId does not match the embedded production trust root; aborting" ;;
    zh-Hans:downloading) printf '%s' "正在下载 ATLink $2（$3）" ;;
    zh-Hant:downloading) printf '%s' "正在下載 ATLink $2（$3）" ;;
    en:downloading) printf '%s' "Downloading ATLink $2 ($3)" ;;
    zh-Hans:fallback_npm) printf '%s' "CDN 暂未同步该版本，正在回退从 npmjs 下载……" ;;
    zh-Hant:fallback_npm) printf '%s' "CDN 暫未同步該版本，正在回退從 npmjs 下載……" ;;
    en:fallback_npm) printf '%s' "CDN mirror unavailable; falling back to npmjs..." ;;
    zh-Hans:download_fail) printf '%s' "下载安装包失败，请检查网络连接后重试" ;;
    zh-Hant:download_fail) printf '%s' "下載安裝包失敗，請檢查網路連線後重試" ;;
    en:download_fail) printf '%s' "Failed to download package; check your network and retry" ;;
    zh-Hans:verifying) printf '%s' "正在校验文件大小与 SHA-256 摘要……" ;;
    zh-Hant:verifying) printf '%s' "正在校驗檔案大小與 SHA-256 摘要……" ;;
    en:verifying) printf '%s' "Verifying package size and SHA-256 digest..." ;;
    zh-Hans:checksum_fail) printf '%s' "安装包摘要校验失败，已中止安装" ;;
    zh-Hant:checksum_fail) printf '%s' "安裝包摘要校驗失敗，已中止安裝" ;;
    en:checksum_fail) printf '%s' "Package integrity verification failed; aborting" ;;
    zh-Hans:archive_unsafe) printf '%s' "发布归档包含不安全路径或链接，已中止安装：$2" ;;
    zh-Hant:archive_unsafe) printf '%s' "發佈封存檔包含不安全路徑或連結，已中止安裝：$2" ;;
    en:archive_unsafe) printf '%s' "Unsafe entry detected in archive; aborting: $2" ;;
    zh-Hans:codesign_fail) printf '%s' "macOS 代码签名校验失败，已中止安装" ;;
    zh-Hant:codesign_fail) printf '%s' "macOS 程式碼簽章校驗失敗，已中止安裝" ;;
    en:codesign_fail) printf '%s' "macOS code signature verification failed; aborting" ;;
    zh-Hans:installed) printf '%s' "已安装 ATLink $2 到 $3" ;;
    zh-Hant:installed) printf '%s' "已安裝 ATLink $2 至 $3" ;;
    en:installed) printf '%s' "Installed ATLink $2 to $3" ;;
    zh-Hans:path_hint) printf '%s' "可将 $2 加入 PATH 以便在终端直接运行 atlink，例如：export PATH=\"$2:\$PATH\"" ;;
    zh-Hant:path_hint) printf '%s' "可將 $2 加入 PATH 以便在終端直接執行 atlink，例如：export PATH=\"$2:\$PATH\"" ;;
    en:path_hint) printf '%s' "Add $2 to PATH to run 'atlink' directly, e.g.: export PATH=\"$2:\$PATH\"" ;;
    zh-Hans:launching) printf '%s' "正在启动 ATLink 常驻服务并打开管理界面……" ;;
    zh-Hant:launching) printf '%s' "正在啟動 ATLink 常駐服務並開啟管理介面……" ;;
    en:launching) printf '%s' "Starting ATLink resident service and opening management UI..." ;;
    zh-Hans:headless_hint) printf '%s' "未检测到图形桌面，已完成安装。可运行：$2 service start" ;;
    zh-Hant:headless_hint) printf '%s' "未偵測到圖形桌面，已完成安裝。可執行：$2 service start" ;;
    en:headless_hint) printf '%s' "No GUI session detected. Start the service with: $2 service start" ;;
    zh-Hans:done) printf '%s' "安装完成" ;;
    zh-Hant:done) printf '%s' "安裝完成" ;;
    en:done) printf '%s' "Done" ;;
    zh-Hans:unsupported_os) printf '%s' "不支持的操作系统：$2（Windows 请使用 PowerShell 运行 irm https://cdn.artec.net/atlink/install.ps1 | iex）" ;;
    zh-Hant:unsupported_os) printf '%s' "不支援的作業系統：$2（Windows 請使用 PowerShell 執行 irm https://cdn.artec.net/atlink/install.ps1 | iex）" ;;
    en:unsupported_os) printf '%s' "Unsupported OS: $2 (on Windows use PowerShell: irm https://cdn.artec.net/atlink/install.ps1 | iex)" ;;
    zh-Hans:unsupported_arch) printf '%s' "不支持的 $2 架构：$3" ;;
    zh-Hant:unsupported_arch) printf '%s' "不支援的 $2 架構：$3" ;;
    en:unsupported_arch) printf '%s' "Unsupported $2 architecture: $3" ;;
    *) printf '%s' "$key" ;;
  esac
}

parse_args() {
  lang="${ATLINK_LANG:-system}"
  while [ $# -gt 0 ]; do
    case "$1" in
      --no-launch) NO_LAUNCH=1 ;;
      --lang)
        shift
        [ $# -gt 0 ] || fail "用法：install.sh [--no-launch] [--lang system|en|zh-Hans|zh-Hant]"
        lang="$1"
        ;;
      -h|--help)
        printf 'Usage: install.sh [--no-launch] [--lang system|en|zh-Hans|zh-Hant]\n'
        exit 0
        ;;
      *) fail "未知参数：$1" ;;
    esac
    shift
  done
  resolve_locale "$lang"
}

detect_platform() {
  os=$(uname -s)
  arch=$(uname -m)
  case "$os" in
    Darwin)
      case "$arch" in
        arm64|aarch64) printf '%s' "darwin-arm64" ;;
        x86_64)
          # Apple Silicon 在 Rosetta 转译终端下 uname -m 返回 x86_64，优先安装原生 arm64。
          if [ "$(sysctl -n sysctl.proc_translated 2>/dev/null || echo 0)" = "1" ]; then
            printf '%s' "darwin-arm64"
          else
            printf '%s' "darwin-x64"
          fi
          ;;
        *) fail "$(msg unsupported_arch macOS "$arch")" ;;
      esac
      ;;
    Linux)
      case "$arch" in
        x86_64|amd64) printf '%s' "linux-x64" ;;
        *) fail "$(msg unsupported_arch Linux "$arch")" ;;
      esac
      ;;
    *)
      fail "$(msg unsupported_os "$os")"
      ;;
  esac
}

compute_sha256() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{print tolower($1)}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1" | awk '{print tolower($1)}'
  else
    fail "缺少 sha256sum 或 shasum，无法校验安装包摘要"
  fi
}

# 解析 latest.json（优先 jq；无 jq 时使用纯 POSIX awk，不依赖 python3/node，避免裸机 macOS 弹装 CLT）。
parse_manifest_fields() {
  manifest_file="$1"
  pkg_name="$2"
  if command -v jq >/dev/null 2>&1; then
    jq -r --arg pkg "$pkg_name" '
      (.packages[] | select(.name == $pkg)) as $p |
      [
        (.schema // ""),
        (.keyId // ""),
        (.version // ""),
        ($p.locator.file // ""),
        (($p.size // "") | tostring),
        ($p.digest.hex // "")
      ] | join("\t")
    ' "$manifest_file" 2>/dev/null || true
    return
  fi

  awk -v target="$pkg_name" '
    {
      line = $0
      gsub(/\\"/, "__ESCQ__", line)
      text = text " " line
    }
    END {
      schema = ""
      keyid = ""
      ver = ""
      if (match(text, /"schema"[[:space:]]*:[[:space:]]*"[^"]+"/)) {
        s = substr(text, RSTART, RLENGTH)
        sub(/^"schema"[[:space:]]*:[[:space:]]*"/, "", s)
        sub(/"$/, "", s)
        schema = s
      }
      if (match(text, /"keyId"[[:space:]]*:[[:space:]]*"[^"]+"/)) {
        s = substr(text, RSTART, RLENGTH)
        sub(/^"keyId"[[:space:]]*:[[:space:]]*"/, "", s)
        sub(/"$/, "", s)
        keyid = s
      }
      if (match(text, /"version"[[:space:]]*:[[:space:]]*"[^"]+"/)) {
        s = substr(text, RSTART, RLENGTH)
        sub(/^"version"[[:space:]]*:[[:space:]]*"/, "", s)
        sub(/"$/, "", s)
        ver = s
      }

      idx = index(text, "\"" target "\"")
      if (idx == 0) { exit 1 }
      rest = substr(text, idx)
      next_pkg = index(substr(rest, 20), "\"name\"")
      if (next_pkg > 0) {
        block = substr(rest, 1, 19 + next_pkg)
      } else {
        block = rest
      }

      file = ""
      size = ""
      hex = ""
      if (match(block, /"file"[[:space:]]*:[[:space:]]*"[^"]+"/)) {
        s = substr(block, RSTART, RLENGTH)
        sub(/^"file"[[:space:]]*:[[:space:]]*"/, "", s)
        sub(/"$/, "", s)
        file = s
      }
      if (match(block, /"size"[[:space:]]*:[[:space:]]*[0-9]+/)) {
        s = substr(block, RSTART, RLENGTH)
        sub(/^"size"[[:space:]]*:[[:space:]]*/, "", s)
        size = s
      }
      if (match(block, /"hex"[[:space:]]*:[[:space:]]*"[0-9a-fA-F]+"/)) {
        s = substr(block, RSTART, RLENGTH)
        sub(/^"hex"[[:space:]]*:[[:space:]]*"/, "", s)
        sub(/"$/, "", s)
        hex = tolower(s)
      }
      printf "%s\t%s\t%s\t%s\t%s\t%s\n", schema, keyid, ver, file, size, hex
    }
  ' "$manifest_file" 2>/dev/null || true
}

verify_tar_safety() {
  tarball="$1"
  entries_file="$2"
  verbose_file="$3"

  tar -tzf "$tarball" > "$entries_file" || fail "$(msg archive_unsafe "$tarball")"
  while IFS= read -r entry; do
    first="${entry%%/*}"
    case "$entry" in
      ""|/*|*\\*) fail "$(msg archive_unsafe "$entry")" ;;
    esac
    case "$first" in
      *:*) fail "$(msg archive_unsafe "$entry")" ;;
    esac
    case "/$entry/" in
      *"/../"*) fail "$(msg archive_unsafe "$entry")" ;;
    esac
  done < "$entries_file"

  tar -tvzf "$tarball" > "$verbose_file" || fail "$(msg archive_unsafe "$tarball")"
  while IFS= read -r entry; do
    case "$entry" in
      l*|h*|*" link to "*) fail "$(msg archive_unsafe "$entry")" ;;
    esac
  done < "$verbose_file"
}

json_escape() {
  printf '%s' "$1" | sed 's/\\/\\\\/g; s/"/\\"/g'
}

atomic_write_0600() {
  dest="$1"
  content="$2"
  tmp_file="${dest}.tmp.$$"
  umask 077
  printf '%s' "$content" > "$tmp_file"
  chmod 600 "$tmp_file"
  mv -f "$tmp_file" "$dest"
}

install_macos_app_atomic() {
  src_app="$1"
  dest_app="$2"
  parent_dir=$(dirname "$dest_app")
  tmp_app="$parent_dir/.ATLink.app.tmp.$$"
  bak_app="$parent_dir/.ATLink.app.bak.$$"
  rm -rf "$tmp_app" "$bak_app"
  if command -v ditto >/dev/null 2>&1; then
    ditto "$src_app" "$tmp_app"
  else
    cp -R "$src_app" "$tmp_app"
  fi
  if [ -e "$dest_app" ]; then
    mv "$dest_app" "$bak_app"
  fi
  if ! mv "$tmp_app" "$dest_app"; then
    [ -e "$bak_app" ] && mv "$bak_app" "$dest_app" || true
    rm -rf "$tmp_app"
    fail "安装 ATLink.app 失败"
  fi
  rm -rf "$bak_app"
}

stop_running_service_if_any() {
  state_dir="$1"
  program_dir="$2"
  for candidate in \
    "$program_dir/ATLink.app/Contents/MacOS/ATLink" \
    "$program_dir/ATLink" \
    "$program_dir/launcher"; do
    if [ -x "$candidate" ]; then
      ATLINK_STATE_DIR="$state_dir" "$candidate" service stop >/dev/null 2>&1 || true
      break
    fi
  done
}

main() {
  parse_args "$@"
  command -v curl >/dev/null 2>&1 || fail "缺少 curl"
  command -v tar >/dev/null 2>&1 || fail "缺少 tar"

  info "$(msg installing)"
  platform=$(detect_platform)
  info "$(msg target "$platform")"
  pkg_name="@artec/atlink-$platform"

  tmp=$(mktemp -d)
  trap 'rm -rf "$tmp"' EXIT INT TERM

  manifest_url="$CDN_BASE/latest.json"
  manifest_file="$tmp/latest.json"
  curl -fsSL -H 'Cache-Control: no-cache' -o "$manifest_file" "$manifest_url" \
    || fail "$(msg manifest_fail "$manifest_url")"

  parsed=$(parse_manifest_fields "$manifest_file" "$pkg_name")
  [ -n "$parsed" ] || fail "$(msg manifest_fail "$manifest_url")"

  IFS='	' read -r schema key_id version file expected_size expected_hex <<EOF
$parsed
EOF

  [ "$schema" = "atlink.update.v1" ] || fail "$(msg manifest_fail "$manifest_url")"
  [ "$key_id" = "$EXPECTED_KEY_ID" ] || fail "$(msg bad_key)"
  case "$version" in
    ""|*[!0-9.]*) fail "$(msg manifest_fail "$version")" ;;
  esac
  case "$file" in
    ""|*[!A-Za-z0-9._-]*|*/*) fail "$(msg manifest_fail "$file")" ;;
    *.tgz) ;;
    *) fail "$(msg manifest_fail "$file")" ;;
  esac
  case "$expected_size" in
    ""|*[!0-9]*) fail "$(msg manifest_fail "$expected_size")" ;;
  esac
  case "$expected_hex" in
    ""|*[!0-9a-f]*) fail "$(msg manifest_fail "$expected_hex")" ;;
  esac
  [ "${#expected_hex}" -eq 64 ] || fail "$(msg manifest_fail "$expected_hex")"

  tarball="$tmp/$file"
  cdn_pkg_url="$CDN_BASE/v$version/$file"
  unscoped="${pkg_name##*/}"
  npm_pkg_url="$NPM_REGISTRY/$pkg_name/-/$unscoped-$version.tgz"

  info "$(msg downloading "v$version" "$platform")"
  if ! curl -fsSL -o "$tarball" "$cdn_pkg_url"; then
    warn "$(msg fallback_npm)"
    curl -fsSL -o "$tarball" "$npm_pkg_url" || fail "$(msg download_fail)"
  fi

  info "$(msg verifying)"
  actual_size=$(wc -c < "$tarball" | tr -d '[:space:]')
  [ "$actual_size" = "$expected_size" ] || fail "$(msg checksum_fail)"
  actual_hex=$(compute_sha256 "$tarball")
  [ "$actual_hex" = "$expected_hex" ] || fail "$(msg checksum_fail)"

  verify_tar_safety "$tarball" "$tmp/tar.entries" "$tmp/tar.verbose"
  extract_dir="$tmp/extract"
  mkdir -p "$extract_dir"
  tar -xzf "$tarball" -C "$extract_dir" || fail "解压安装包失败"

  found_link=$(find "$extract_dir" -type l -print 2>/dev/null | head -n 1 || true)
  [ -z "$found_link" ] || fail "$(msg archive_unsafe "$found_link")"

  src_bin="$extract_dir/package/bin/atlink"
  [ -f "$src_bin" ] && [ ! -L "$src_bin" ] || fail "$(msg archive_unsafe "package/bin/atlink")"

  src_app="$extract_dir/package/bin/ATLink.app"
  if [ "$(uname -s)" = "Darwin" ] && [ "${ATLINK_SKIP_CODESIGN_VERIFY:-0}" != "1" ]; then
    if command -v codesign >/dev/null 2>&1; then
      codesign --verify --strict "$src_bin" >/dev/null 2>&1 || fail "$(msg codesign_fail)"
      if [ -d "$src_app" ]; then
        codesign --verify --deep --strict "$src_app" >/dev/null 2>&1 || fail "$(msg codesign_fail)"
      fi
    fi
  fi

  state_dir="${ATLINK_STATE_DIR:-$HOME/.atlink}"
  program_dir="${ATLINK_PROGRAM_DIR:-$state_dir/program}"
  ver_dir="$program_dir/versions/$version/$platform"
  runtime_dir="$state_dir/runtime"

  mkdir -p "$state_dir" "$runtime_dir" "$program_dir" "$program_dir/versions" "$ver_dir"
  chmod 700 "$state_dir" "$runtime_dir" "$program_dir" "$program_dir/versions"

  prev_ver=""
  if [ -f "$program_dir/current" ]; then
    prev_ver=$(tr -d '\r\n ' < "$program_dir/current" 2>/dev/null || true)
  fi
  if [ -n "$prev_ver" ] && [ "$prev_ver" != "$version" ]; then
    stop_running_service_if_any "$state_dir" "$program_dir"
  fi

  dest_bin="$ver_dir/atlink"
  cp "$src_bin" "$dest_bin.tmp.$$"
  chmod 755 "$dest_bin.tmp.$$"
  mv -f "$dest_bin.tmp.$$" "$dest_bin"

  plain_launcher="$program_dir/ATLink"
  cp "$src_bin" "$plain_launcher.tmp.$$"
  chmod 755 "$plain_launcher.tmp.$$"
  mv -f "$plain_launcher.tmp.$$" "$plain_launcher"

  entry_launcher="$plain_launcher"
  if [ "$(uname -s)" = "Darwin" ] && [ -d "$src_app" ]; then
    dest_app="$program_dir/ATLink.app"
    install_macos_app_atomic "$src_app" "$dest_app"
    if [ -x "$dest_app/Contents/MacOS/ATLink" ]; then
      entry_launcher="$dest_app/Contents/MacOS/ATLink"
    fi
  fi

  if [ -n "$prev_ver" ] && [ "$prev_ver" != "$version" ]; then
    atomic_write_0600 "$program_dir/previous" "$prev_ver"
  fi
  atomic_write_0600 "$program_dir/current" "$version"

  escaped_entry=$(json_escape "$entry_launcher")
  escaped_state=$(json_escape "$state_dir")
  atomic_write_0600 "$runtime_dir/install.json" \
    "{\"launcherPath\":\"$escaped_entry\",\"programPath\":\"$escaped_entry\",\"serviceCwd\":\"$escaped_state\"}"

  bin_dir="${ATLINK_BIN_DIR:-$HOME/.local/bin}"
  mkdir -p "$bin_dir"
  ln -sfn "$entry_launcher" "$bin_dir/atlink"

  info "$(msg installed "v$version" "$program_dir")"
  case ":${PATH:-}:" in
    *":$bin_dir:"*) ;;
    *) warn "$(msg path_hint "$bin_dir")" ;;
  esac

  if [ "$NO_LAUNCH" != "1" ]; then
    if [ "$(uname -s)" = "Linux" ] && [ -z "${DISPLAY:-}" ] && [ -z "${WAYLAND_DISPLAY:-}" ]; then
      info "$(msg headless_hint "$bin_dir/atlink")"
    else
      info "$(msg launching)"
      ATLINK_STATE_DIR="$state_dir" "$entry_launcher" || true
    fi
  fi
  info "$(msg done)"
}

main "$@"
