#!/usr/bin/env bash
# 核验 GitHub Release 中的已签名 latest.json 与 npmjs 五包字节哈希，随后全量镜像至 R2（cdn.artec.net/atlink/）：
# 1. 先上传全部 5 个已验包体 atlink/vX.Y.Z/<file> 并逐一回读 cmp；
# 2. 再上传 atlink/vX.Y.Z/latest.json；
# 3. 若为当前最新正式版，最后推广 atlink/latest.json、atlink/install.sh、atlink/install.ps1（全部回读 cmp）。
set -euo pipefail
: "${R2_BUCKET:?}" "${R2_ENDPOINT:?}" "${GITHUB_REPOSITORY:?}" "${RELEASE_TAG:?}"
[[ "$RELEASE_TAG" =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]] || {
  echo "非法发布标签：$RELEASE_TAG（需要 vX.Y.Z）" >&2
  exit 1
}

root=$(cd "$(dirname "$0")/.." && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cd "$work"

release() { gh release "$@" --repo "$GITHUB_REPOSITORY"; }
s3() { aws --endpoint-url "$R2_ENDPOINT" s3api "$@"; }

upload_and_verify() {
  local src="$1" key="$2" content_type="$3" cache_control="$4"
  s3 put-object --bucket "$R2_BUCKET" --key "$key" --body "$src" \
    --content-type "$content_type" --cache-control "$cache_control" >/dev/null
  s3 get-object --bucket "$R2_BUCKET" --key "$key" readback >/dev/null
  cmp "$src" readback
  rm -f readback
  echo "✓ R2 回读一致：$key"
}

release view "$RELEASE_TAG" --json tagName,isDraft,isPrerelease,assets > release.json
jq -e --arg tag "$RELEASE_TAG" '.tagName == $tag and (.isDraft or .isPrerelease | not)' release.json >/dev/null

mkdir -p assets packages
release download "$RELEASE_TAG" -p latest.json -D assets
index=assets/latest.json

# 使用仓库内置生产信任根验签，逐个从 npmjs 下载五包核验精确 size 与 sha256，并暂存至 packages/ 供镜像上传。
MANIFEST_PATH="$work/$index" RELEASE_TAG="$RELEASE_TAG" REPO_ROOT="$root" PACKAGES_DIR="$work/packages" node --input-type=module <<'EOF'
import { readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { pathToFileURL } from "node:url";

const verifyMod = await import(
  pathToFileURL(`${process.env.REPO_ROOT}/npm/@artec/atlink/update-verify.mjs`).href
);
const manifest = JSON.parse(readFileSync(process.env.MANIFEST_PATH, "utf8"));
verifyMod.verifyManifest(manifest, verifyMod.PRODUCTION_TRUST_ROOT, {
  allowTestTrustRoot: false,
});
if (`v${manifest.version}` !== process.env.RELEASE_TAG) {
  throw new Error(`清单版本 v${manifest.version} 与标签 ${process.env.RELEASE_TAG} 不一致`);
}
const registry = (process.env.ATLINK_NPM_REGISTRY_URL || "https://registry.npmjs.org").replace(/\/$/, "");
for (const pkg of manifest.packages) {
  const unscoped = pkg.name.split("/").pop();
  const tarballUrl = `${registry}/${pkg.name}/-/${unscoped}-${manifest.version}.tgz`;
  const resp = await fetch(tarballUrl, { redirect: "follow" });
  if (!resp.ok) {
    throw new Error(`npmjs 尚未公开 ${pkg.name}@${manifest.version}（HTTP ${resp.status}）`);
  }
  const bytes = Buffer.from(await resp.arrayBuffer());
  verifyMod.verifyDownloadedPackage(bytes, pkg);
  const file = pkg.locator.file;
  if (!/^[A-Za-z0-9._-]+\.tgz$/.test(file)) {
    throw new Error(`非法包文件名：${file}`);
  }
  writeFileSync(join(process.env.PACKAGES_DIR, file), bytes);
  console.log(`✓ npmjs 核验通过 ${pkg.name}@${manifest.version} (${bytes.length} bytes)`);
}
console.log(`✓ Ed25519 生产签名与五包字节校验全部通过 (${manifest.keyId})`);
EOF

# 1. 先上传全部已验证 .tgz 包体（不可变缓存），确保清单公开前包体已 100% 就位。
for pkg_file in packages/*.tgz; do
  base="${pkg_file##*/}"
  upload_and_verify "$pkg_file" "atlink/$RELEASE_TAG/$base" \
    "application/gzip" "public, max-age=31536000, immutable"
done

# 2. 上传带版本号的 latest.json 归档。
upload_and_verify "$index" "atlink/$RELEASE_TAG/latest.json" \
  "application/json" "public, max-age=300"

# 3. 仅当此标签是 GitHub 当前最新正式版时，推广入口清单与一键安装脚本。
latest=$(release view --json tagName --jq .tagName)
if [[ "$latest" == "$RELEASE_TAG" ]]; then
  upload_and_verify "$index" "atlink/latest.json" \
    "application/json" "no-cache"
  if [[ -f "$root/install.sh" ]]; then
    upload_and_verify "$root/install.sh" "atlink/install.sh" \
      "text/x-shellscript; charset=utf-8" "no-cache"
  fi
  if [[ -f "$root/install.ps1" ]]; then
    upload_and_verify "$root/install.ps1" "atlink/install.ps1" \
      "text/plain; charset=utf-8" "no-cache"
  fi
  echo "Published atlink/latest.json, tarballs, and installers for $RELEASE_TAG"
else
  echo "Mirrored atlink/$RELEASE_TAG/* only. GitHub latest is $latest."
fi
