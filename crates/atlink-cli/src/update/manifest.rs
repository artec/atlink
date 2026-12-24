//! `atlink.update.v1` 清单形状、规范 JSON 与签名校验。
//! 顺序：信任根 → 签名。同源 digest 不参与本步。

use super::error::{Result, UpdateError};
use super::platform::{MAIN_PACKAGE, MAX_PACKAGE_BYTES, RELEASE_PACKAGES};
use super::trust::{TrustRoot, assert_trust_root, find_trust_key};
use atlink_core::crypto::verify_ed25519;
use atlink_core::{Ed25519PublicKey, Ed25519Signature, canonical_json};
use serde_json::Value;

pub const MANIFEST_SCHEMA: &str = "atlink.update.v1";
pub const SIGNING_PREFIX: &str = "ATLINK-UPDATE-MANIFEST-V1\n";

const TOP_LEVEL: &[&str] = &[
    "schema",
    "version",
    "channel",
    "sequence",
    "minLauncherVersion",
    "storage",
    "releaseNotes",
    "packages",
    "yank",
    "signedAt",
    "keyId",
    "signature",
];

#[derive(Debug, Clone)]
pub struct SignedPackage {
    pub name: String,
    pub version: String,
    pub role: String,
    pub platform: Option<String>,
    pub arch: Option<String>,
    pub size: u64,
    pub digest_hex: String,
    pub file: String,
}

#[derive(Debug, Clone)]
pub struct VerifiedManifest {
    pub raw: Value,
    pub version: String,
    pub sequence: u64,
    pub min_launcher_version: String,
    pub storage_min: u64,
    pub storage_max: u64,
    pub release_notes: String,
    pub packages: Vec<SignedPackage>,
    pub yanked: Vec<String>,
    pub revoked: Vec<String>,
    pub revoked_key_ids: Vec<String>,
    pub key_id: String,
}

pub fn signing_bytes(manifest: &Value) -> Result<Vec<u8>> {
    let mut unsigned = manifest.clone();
    unsigned
        .as_object_mut()
        .ok_or_else(|| UpdateError::new("bad-manifest", "清单必须为对象"))?
        .remove("signature");
    Ok(format!("{SIGNING_PREFIX}{}", canonical_json(&unsigned)).into_bytes())
}

pub fn verify_manifest(
    manifest: &Value,
    trust: &TrustRoot,
    allow_test: bool,
) -> Result<VerifiedManifest> {
    assert_manifest_shape(manifest)?;
    assert_trust_root(trust, allow_test)?;
    let parsed = parse_verified(manifest)?;
    if parsed.revoked_key_ids.iter().any(|id| id == &parsed.key_id) {
        return Err(UpdateError::new("revoked-key", "签名钥匙已被吊销"));
    }
    let key = find_trust_key(trust, &parsed.key_id)?;
    assert_key_id_derivation(&parsed.key_id, &key.public_key_hex)?;
    verify_signature(manifest, key.public_key_hex.as_str())?;
    Ok(parsed)
}

pub fn assert_key_id_derivation(key_id: &str, public_hex: &str) -> Result<()> {
    let public = Ed25519PublicKey::from_hex(public_hex)
        .map_err(|_| UpdateError::new("bad-trust-root", "公钥无法解析"))?;
    if public.default_key_id() != key_id {
        return Err(UpdateError::new(
            "bad-key-id",
            "keyId 必须由公钥 SHA-256 前 16 字节派生",
        ));
    }
    Ok(())
}

pub fn manifest_digest(manifest: &Value) -> Result<String> {
    Ok(atlink_core::sha256_hex_lower(&signing_bytes(manifest)?))
}

fn verify_signature(manifest: &Value, public_hex: &str) -> Result<()> {
    let sig_b64 = manifest["signature"]["value"]
        .as_str()
        .ok_or_else(|| UpdateError::new("bad-signature", "缺少签名"))?;
    let public = Ed25519PublicKey::from_hex(public_hex)
        .map_err(|_| UpdateError::new("bad-trust-root", "公钥无法解析"))?;
    let sig = Ed25519Signature::from_base64(sig_b64)
        .map_err(|_| UpdateError::new("bad-signature", "签名编码无效"))?;
    verify_ed25519(&public, &signing_bytes(manifest)?, &sig)
        .map_err(|_| UpdateError::new("bad-signature", "清单签名校验失败"))
}

pub fn assert_manifest_shape(manifest: &Value) -> Result<()> {
    assert_exact_keys(manifest, TOP_LEVEL, "bad-manifest")?;
    if manifest["schema"] != MANIFEST_SCHEMA {
        return Err(UpdateError::new("bad-schema", "清单 schema 不匹配"));
    }
    parse_stable_version(str_field(manifest, "version")?)?;
    parse_stable_version(str_field(manifest, "minLauncherVersion")?)?;
    if manifest["channel"] != "stable" {
        return Err(UpdateError::new("bad-channel", "首版仅接受 stable"));
    }
    assert_sequence(manifest)?;
    assert_storage(manifest)?;
    assert_signed_meta(manifest)?;
    assert_packages(manifest)?;
    assert_yank(&manifest["yank"])?;
    assert_signature_shape(&manifest["signature"])
}

fn parse_verified(manifest: &Value) -> Result<VerifiedManifest> {
    let packages = manifest["packages"]
        .as_array()
        .ok_or_else(|| UpdateError::new("bad-package", "缺少 packages"))?
        .iter()
        .map(parse_package)
        .collect::<Result<Vec<_>>>()?;
    Ok(VerifiedManifest {
        raw: manifest.clone(),
        version: str_field(manifest, "version")?.into(),
        sequence: manifest["sequence"].as_u64().unwrap_or(0),
        min_launcher_version: str_field(manifest, "minLauncherVersion")?.into(),
        storage_min: manifest["storage"]["min"].as_u64().unwrap_or(0),
        storage_max: manifest["storage"]["max"].as_u64().unwrap_or(0),
        release_notes: str_field(manifest, "releaseNotes")?.into(),
        packages,
        yanked: string_array(&manifest["yank"]["yankedVersions"])?,
        revoked: string_array(&manifest["yank"]["revokedVersions"])?,
        revoked_key_ids: string_array(&manifest["yank"]["revokedKeyIds"])?,
        key_id: str_field(manifest, "keyId")?.into(),
    })
}

fn parse_package(entry: &Value) -> Result<SignedPackage> {
    Ok(SignedPackage {
        name: str_field(entry, "name")?.into(),
        version: entry["locator"]["version"].as_str().unwrap_or("").into(),
        role: str_field(entry, "role")?.into(),
        platform: entry["platform"].as_str().map(str::to_string),
        arch: entry["arch"].as_str().map(str::to_string),
        size: entry["size"].as_u64().unwrap_or(0),
        digest_hex: entry["digest"]["hex"].as_str().unwrap_or("").into(),
        file: entry["locator"]["file"].as_str().unwrap_or("").into(),
    })
}

fn assert_packages(manifest: &Value) -> Result<()> {
    let packages = manifest["packages"]
        .as_array()
        .ok_or_else(|| UpdateError::new("bad-package", "清单必须包含五个包"))?;
    if packages.len() != 5 {
        return Err(UpdateError::new("bad-package", "清单必须包含五个包"));
    }
    let version = str_field(manifest, "version")?;
    for (index, name) in RELEASE_PACKAGES.iter().enumerate() {
        if packages[index]["name"] != *name {
            return Err(UpdateError::new(
                "bad-package",
                "包顺序必须为四平台包在前、主包在后",
            ));
        }
        assert_package_entry(&packages[index], version)?;
    }
    Ok(())
}

fn assert_package_entry(entry: &Value, version: &str) -> Result<()> {
    const FIELDS: &[&str] = &[
        "name", "role", "platform", "arch", "locator", "size", "digest",
    ];
    assert_exact_keys(entry, FIELDS, "bad-package")?;
    let name = str_field(entry, "name")?;
    assert_package_meta(entry, name)?;
    let size = entry["size"].as_u64().unwrap_or(0);
    if size == 0 || size > MAX_PACKAGE_BYTES {
        return Err(UpdateError::new("bad-size", "包大小超出允许范围"));
    }
    assert_locator(&entry["locator"], name, version)?;
    assert_digest(&entry["digest"])
}

fn assert_package_meta(entry: &Value, name: &str) -> Result<()> {
    let (role, platform, arch) = expected_meta(name)?;
    let plat_ok = match platform {
        Some(value) => entry["platform"] == value,
        None => entry["platform"].is_null(),
    };
    let arch_ok = match arch {
        Some(value) => entry["arch"] == value,
        None => entry["arch"].is_null(),
    };
    if entry["role"] != role || !plat_ok || !arch_ok {
        return Err(UpdateError::new("bad-package", "平台架构与包名不一致"));
    }
    Ok(())
}

fn expected_meta(name: &str) -> Result<(&'static str, Option<&'static str>, Option<&'static str>)> {
    match name {
        MAIN_PACKAGE => Ok(("launcher", None, None)),
        "@artec/atlink-darwin-arm64" => Ok(("platform", Some("darwin"), Some("arm64"))),
        "@artec/atlink-darwin-x64" => Ok(("platform", Some("darwin"), Some("x64"))),
        "@artec/atlink-linux-x64" => Ok(("platform", Some("linux"), Some("x64"))),
        "@artec/atlink-win32-x64" => Ok(("platform", Some("win32"), Some("x64"))),
        _ => Err(UpdateError::new("bad-package", "未知包名")),
    }
}

fn assert_locator(locator: &Value, name: &str, version: &str) -> Result<()> {
    const FIELDS: &[&str] = &["type", "package", "version", "file"];
    assert_exact_keys(locator, FIELDS, "bad-locator")?;
    let file = tarball_filename(name, version);
    if locator["type"] != "npm-tarball"
        || locator["package"] != name
        || locator["version"] != version
        || locator["file"] != file
    {
        return Err(UpdateError::new("bad-locator", "包定位与名称版本不一致"));
    }
    Ok(())
}

pub fn tarball_filename(name: &str, version: &str) -> String {
    format!(
        "{}-{version}.tgz",
        name.trim_start_matches('@').replace('/', "-")
    )
}

fn assert_digest(digest: &Value) -> Result<()> {
    assert_exact_keys(digest, &["alg", "hex"], "bad-digest")?;
    let hex = digest["hex"].as_str().unwrap_or("");
    if digest["alg"] != "sha256" || hex.len() != 64 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(UpdateError::new("bad-digest", "摘要必须为 sha256 hex"));
    }
    if hex.chars().any(|c| c.is_ascii_uppercase()) {
        return Err(UpdateError::new("bad-digest", "摘要必须为小写 hex"));
    }
    Ok(())
}

fn assert_yank(yank: &Value) -> Result<()> {
    const FIELDS: &[&str] = &["yankedVersions", "revokedVersions", "revokedKeyIds"];
    assert_exact_keys(yank, FIELDS, "bad-yank")?;
    for field in FIELDS {
        string_array(&yank[field])?;
    }
    Ok(())
}

fn assert_signature_shape(signature: &Value) -> Result<()> {
    assert_exact_keys(signature, &["alg", "value"], "bad-signature")?;
    if signature["alg"] != "ed25519" || !signature["value"].is_string() {
        return Err(UpdateError::new("bad-signature", "签名算法必须为 ed25519"));
    }
    Ok(())
}

fn assert_sequence(manifest: &Value) -> Result<()> {
    match manifest["sequence"].as_u64() {
        Some(value) if value >= 1 => Ok(()),
        _ => Err(UpdateError::new("bad-sequence", "sequence 必须为正整数")),
    }
}

fn assert_storage(manifest: &Value) -> Result<()> {
    assert_exact_keys(&manifest["storage"], &["min", "max"], "bad-storage")?;
    let min = manifest["storage"]["min"].as_u64().unwrap_or(0);
    let max = manifest["storage"]["max"].as_u64().unwrap_or(0);
    if min < 1 || max < min {
        return Err(UpdateError::new("bad-storage", "存储兼容范围不合法"));
    }
    Ok(())
}

fn assert_signed_meta(manifest: &Value) -> Result<()> {
    if !manifest["releaseNotes"].is_string() {
        return Err(UpdateError::new("bad-notes", "缺少发布说明"));
    }
    let signed_at = str_field(manifest, "signedAt")?;
    if !signed_at.ends_with('Z') {
        return Err(UpdateError::new("bad-signed-at", "signedAt 必须以 Z 结尾"));
    }
    let key_id = str_field(manifest, "keyId")?;
    if !key_id.starts_with("ed25519:") || key_id.len() != 40 {
        return Err(UpdateError::new("bad-key-id", "keyId 格式不合法"));
    }
    Ok(())
}

pub fn parse_stable_version(version: &str) -> Result<[u64; 3]> {
    let parts: Vec<&str> = version.split('.').collect();
    if parts.len() != 3 {
        return Err(UpdateError::new("bad-version", "版本必须为稳定版 X.Y.Z"));
    }
    let mut out = [0_u64; 3];
    for (index, part) in parts.iter().enumerate() {
        if part.is_empty() || (part.len() > 1 && part.starts_with('0')) {
            return Err(UpdateError::new("bad-version", "版本必须为稳定版 X.Y.Z"));
        }
        out[index] = part
            .parse()
            .map_err(|_| UpdateError::new("bad-version", "版本必须为稳定版 X.Y.Z"))?;
    }
    Ok(out)
}

pub fn compare_stable_version(left: &str, right: &str) -> Result<i32> {
    let a = parse_stable_version(left)?;
    let b = parse_stable_version(right)?;
    Ok(a.cmp(&b) as i32)
}

fn assert_exact_keys(value: &Value, fields: &[&str], code: &'static str) -> Result<()> {
    let obj = value
        .as_object()
        .ok_or_else(|| UpdateError::new(code, "字段必须为对象"))?;
    if obj.len() != fields.len() || fields.iter().any(|field| !obj.contains_key(*field)) {
        return Err(UpdateError::new(code, "字段集合不符合 atlink.update.v1"));
    }
    Ok(())
}

fn str_field<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    value[key]
        .as_str()
        .ok_or_else(|| UpdateError::new("bad-manifest", format!("缺少字符串字段 {key}")))
}

fn string_array(value: &Value) -> Result<Vec<String>> {
    let items = value
        .as_array()
        .ok_or_else(|| UpdateError::new("bad-yank", "必须为字符串数组"))?;
    items
        .iter()
        .map(|item| {
            item.as_str()
                .map(str::to_string)
                .ok_or_else(|| UpdateError::new("bad-yank", "必须为字符串数组"))
        })
        .collect()
}
