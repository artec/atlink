#!/usr/bin/env bash
# 核验 GitHub Release 中的已签名 latest.json 与 npmjs 五包字节哈希，随后镜像上传至 R2（cdn.artec.net/atlink/）。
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

release view "$RELEASE_TAG" --json tagName,isDraft,isPrerelease,assets > release.json
jq -e --arg tag "$RELEASE_TAG" '.tagName == $tag and (.isDraft or .isPrerelease | not)' release.json >/dev/null

mkdir assets
release download "$RELEASE_TAG" -p latest.json -D assets
index=assets/latest.json

# 使用仓库内置生产信任根验签，并逐个从 npmjs 下载五包核验精确 size 与 sha256。
MANIFEST_PATH="$work/$index" RELEASE_TAG="$RELEASE_TAG" REPO_ROOT="$root" node --input-type=module <<'EOF'
import { readFileSync } from "node:fs";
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
  console.log(`✓ npmjs 核验通过 ${pkg.name}@${manifest.version} (${bytes.length} bytes)`);
}
console.log(`✓ Ed25519 生产签名与五包字节校验全部通过 (${manifest.keyId})`);
EOF

versioned_key="atlink/$RELEASE_TAG/latest.json"
s3 put-object --bucket "$R2_BUCKET" --key "$versioned_key" --body "$index" \
  --content-type application/json --cache-control 'public, max-age=300' >/dev/null
s3 get-object --bucket "$R2_BUCKET" --key "$versioned_key" readback >/dev/null
cmp "$index" readback

latest=$(release view --json tagName --jq .tagName)
if [[ "$latest" == "$RELEASE_TAG" ]]; then
  s3 put-object --bucket "$R2_BUCKET" --key atlink/latest.json --body "$index" \
    --content-type application/json --cache-control 'no-cache' >/dev/null
  s3 get-object --bucket "$R2_BUCKET" --key atlink/latest.json readback >/dev/null
  cmp "$index" readback
  echo "Published atlink/latest.json for $RELEASE_TAG"
else
  echo "Mirrored $versioned_key. GitHub latest is $latest."
fi
