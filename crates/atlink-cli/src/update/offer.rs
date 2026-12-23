//! 是否向用户提供新版本。五包未齐、主包未确认、yank/revoke 或序号回放都拒绝。

use super::error::{Result, UpdateError};
use super::manifest::{VerifiedManifest, compare_stable_version, verify_manifest};
use super::platform::{HostTarget, RELEASE_PACKAGES};
use super::trust::TrustRoot;
use atlink_core::sha256_hex_lower;
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Debug, Clone)]
pub struct PackageBytes {
    pub status: String,
    pub bytes: Vec<u8>,
    pub reported_digest: Option<String>,
}

#[derive(Debug, Clone)]
pub struct OfferInput<'a> {
    pub manifest: &'a Value,
    pub trust: &'a TrustRoot,
    pub allow_test_trust_root: bool,
    pub launcher_version: &'a str,
    pub storage_version: u64,
    pub current_version: &'a str,
    pub trusted_sequence: u64,
    pub trusted_digest: Option<String>,
    pub persisted_revoked_key_ids: Vec<String>,
    pub registry: &'a BTreeMap<String, PackageBytes>,
    pub host: HostTarget,
    pub require_all_package_bytes: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfferDecision {
    pub offer: bool,
    pub version: Option<String>,
    pub reason: String,
    pub notes: String,
}

pub fn evaluate_offer(input: &OfferInput<'_>) -> OfferDecision {
    match evaluate_offer_inner(input) {
        Ok(manifest) => OfferDecision {
            offer: true,
            version: Some(manifest.version),
            reason: "complete".into(),
            notes: manifest.release_notes,
        },
        Err(err) => OfferDecision {
            offer: false,
            version: None,
            reason: err.code.into(),
            notes: err.message,
        },
    }
}

pub fn evaluate_offer_inner(input: &OfferInput<'_>) -> Result<VerifiedManifest> {
    let manifest = verify_manifest(input.manifest, input.trust, input.allow_test_trust_root)?;
    if input
        .persisted_revoked_key_ids
        .iter()
        .any(|id| id == &manifest.key_id)
    {
        return Err(UpdateError::new(
            "revoked-key",
            "签名钥匙已被本地吊销记录拒绝",
        ));
    }
    assert_sequence(
        &manifest,
        input.trusted_sequence,
        input.trusted_digest.as_deref(),
    )?;
    assert_not_yanked(&manifest)?;
    assert_client_compatible(&manifest, input)?;
    assert_host_package(&manifest, input.host)?;
    if input.require_all_package_bytes {
        assert_release_complete(&manifest, input.registry)?;
    } else {
        assert_client_release(&manifest, input.registry, input.host)?;
    }
    if current_revoked(&manifest, input.current_version) {
        // 当前版本被撤销时仍允许切入更新的未撤销版本，但不把已撤销包当可运行目标。
    }
    Ok(manifest)
}

pub(crate) fn assert_sequence(
    manifest: &VerifiedManifest,
    trusted: u64,
    trusted_digest: Option<&str>,
) -> Result<()> {
    if manifest.sequence < trusted {
        return Err(UpdateError::new(
            "sequence-replay",
            "拒绝低于已信任序号的清单",
        ));
    }
    if manifest.sequence == trusted {
        let digest = super::manifest::manifest_digest(&manifest.raw)?;
        if trusted_digest != Some(digest.as_str()) {
            return Err(UpdateError::new(
                "sequence-replay",
                "同一序号只允许摘要完全相同的幂等重试",
            ));
        }
    }
    Ok(())
}

fn assert_not_yanked(manifest: &VerifiedManifest) -> Result<()> {
    if manifest
        .revoked
        .iter()
        .any(|item| item == &manifest.version)
    {
        return Err(UpdateError::new("revoked", "目标版本已被撤销"));
    }
    if manifest.yanked.iter().any(|item| item == &manifest.version) {
        return Err(UpdateError::new("yanked", "目标版本已停止提供"));
    }
    Ok(())
}

fn assert_client_compatible(manifest: &VerifiedManifest, input: &OfferInput<'_>) -> Result<()> {
    if compare_stable_version(input.launcher_version, &manifest.min_launcher_version)? < 0 {
        return Err(UpdateError::new("launcher-too-old", "启动器版本过低"));
    }
    if input.storage_version < manifest.storage_min || input.storage_version > manifest.storage_max
    {
        return Err(UpdateError::new(
            "storage-incompatible",
            "本机存储版本不兼容",
        ));
    }
    if compare_stable_version(&manifest.version, input.current_version)? <= 0 {
        return Err(UpdateError::new("not-newer", "清单版本不新于当前版本"));
    }
    Ok(())
}

fn assert_host_package(manifest: &VerifiedManifest, host: HostTarget) -> Result<()> {
    let found = manifest
        .packages
        .iter()
        .find(|item| item.name == host.package);
    let Some(pkg) = found else {
        return Err(UpdateError::new("wrong-arch", "清单缺少本机平台包"));
    };
    if pkg.platform.as_deref() != Some(host.platform) || pkg.arch.as_deref() != Some(host.arch) {
        return Err(UpdateError::new("wrong-arch", "平台包架构与本机不一致"));
    }
    Ok(())
}

fn assert_release_complete(
    manifest: &VerifiedManifest,
    registry: &BTreeMap<String, PackageBytes>,
) -> Result<()> {
    for name in RELEASE_PACKAGES {
        let entry = registry.get(name);
        assert_package_public(name, entry)?;
        let signed = manifest
            .packages
            .iter()
            .find(|item| item.name == name)
            .ok_or_else(|| UpdateError::new("bad-package", "签名清单缺少包"))?;
        let bytes = &entry.expect("status checked").bytes;
        verify_local_bytes(bytes, signed.size, &signed.digest_hex)?;
        let _ = entry.and_then(|item| item.reported_digest.as_ref());
    }
    Ok(())
}

fn assert_client_release(
    manifest: &VerifiedManifest,
    registry: &BTreeMap<String, PackageBytes>,
    host: HostTarget,
) -> Result<()> {
    for name in RELEASE_PACKAGES {
        assert_package_public(name, registry.get(name))?;
    }
    let signed = manifest
        .packages
        .iter()
        .find(|item| item.name == host.package)
        .ok_or_else(|| UpdateError::new("wrong-arch", "清单缺少本机平台包"))?;
    if let Some(entry) = registry.get(host.package)
        && !entry.bytes.is_empty()
    {
        verify_local_bytes(&entry.bytes, signed.size, &signed.digest_hex)?;
    }
    if let Some(entry) = registry.get(super::platform::MAIN_PACKAGE)
        && !entry.bytes.is_empty()
    {
        let main = manifest
            .packages
            .iter()
            .find(|item| item.name == super::platform::MAIN_PACKAGE)
            .ok_or_else(|| UpdateError::new("bad-package", "签名清单缺少主包"))?;
        verify_local_bytes(&entry.bytes, main.size, &main.digest_hex)?;
    }
    Ok(())
}

fn assert_package_public(name: &str, entry: Option<&PackageBytes>) -> Result<()> {
    let Some(entry) = entry else {
        return Err(missing_reason(name));
    };
    if entry.status == "staged" {
        return Err(if name == super::platform::MAIN_PACKAGE {
            UpdateError::new("main-unconfirmed", "主包尚未确认公开")
        } else {
            UpdateError::new("staged-unpublished", "平台包暂存未公开")
        });
    }
    if entry.status != "published" {
        return Err(missing_reason(name));
    }
    Ok(())
}

fn missing_reason(name: &str) -> UpdateError {
    if name == super::platform::MAIN_PACKAGE {
        UpdateError::new("main-unconfirmed", "主包尚未确认公开")
    } else {
        UpdateError::new("missing-platform-package", "平台包未齐")
    }
}

pub fn verify_local_bytes(bytes: &[u8], size: u64, digest_hex: &str) -> Result<()> {
    if bytes.len() as u64 != size {
        return Err(UpdateError::new("content-mismatch", "大小与签名清单不一致"));
    }
    if sha256_hex_lower(bytes) != digest_hex {
        return Err(UpdateError::new("content-mismatch", "摘要与签名清单不一致"));
    }
    Ok(())
}

pub fn current_revoked(manifest: &VerifiedManifest, current: &str) -> bool {
    manifest.revoked.iter().any(|item| item == current)
}
