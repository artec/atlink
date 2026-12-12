//! `short_sas` 确定性算法与 Crockford Base32 编码（规范 §2.2）。
//!
//! 严格使用逐字节 1..7 位移位，保证 Rust、TypeScript/JS 与其他语言逐字节一致。

use crate::error::CoreError;
use crate::trust::AssuranceLevel;
use sha2::{Digest, Sha256};

/// Crockford Base32 精确 32 字符字母表（剔除易混淆字符 I、L、O、U）。
pub const CROCKFORD_ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// `short_sas` 摘要域分离前缀。
const SAS_DOMAIN_PREFIX: &[u8] = b"ATLINK-SAS-V0\n";

/// 计算 `short_sas` 的完整 SHA-256 摘要。
///
/// 摘要输入：
/// `UTF8("ATLINK-SAS-V0\n") || hostSigningPubKeyRaw32 || 0x0A || ownerApprovalPubKeyRaw32 || 0x0A || UTF8(boundAssuranceLevel)`
pub fn short_sas_digest(
    host_signing_pub_key: &[u8; 32],
    owner_approval_pub_key: &[u8; 32],
    bound_assurance_level: AssuranceLevel,
) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(SAS_DOMAIN_PREFIX);
    hasher.update(host_signing_pub_key);
    hasher.update([0x0A]);
    hasher.update(owner_approval_pub_key);
    hasher.update([0x0A]);
    hasher.update(bound_assurance_level.as_str().as_bytes());
    let out = hasher.finalize();
    let mut digest = [0u8; 32];
    digest.copy_from_slice(&out);
    digest
}

/// 将 5 字节（40-bit 大端）按跨语言无歧义逐字节取位编码为 `XXXX-XXXX` Crockford Base32。
pub fn encode_40bit_crockford(prefix5: &[u8; 5]) -> String {
    let d = prefix5;
    let indices: [u8; 8] = [
        (d[0] >> 3) & 0x1F,
        ((d[0] & 0x07) << 2) | (d[1] >> 6),
        (d[1] >> 1) & 0x1F,
        ((d[1] & 0x01) << 4) | (d[2] >> 4),
        ((d[2] & 0x0F) << 1) | (d[3] >> 7),
        (d[3] >> 2) & 0x1F,
        ((d[3] & 0x03) << 3) | (d[4] >> 5),
        d[4] & 0x1F,
    ];

    let mut out = String::with_capacity(9);
    for (pos, idx) in indices.iter().enumerate() {
        if pos == 4 {
            out.push('-');
        }
        out.push(CROCKFORD_ALPHABET[*idx as usize] as char);
    }
    out
}

/// 计算 8 位格式化 `short_sas`（`XXXX-XXXX`，40-bit 熵）。
pub fn compute_short_sas(
    host_signing_pub_key: &[u8; 32],
    owner_approval_pub_key: &[u8; 32],
    bound_assurance_level: AssuranceLevel,
) -> String {
    let digest = short_sas_digest(
        host_signing_pub_key,
        owner_approval_pub_key,
        bound_assurance_level,
    );
    let prefix5: [u8; 5] = [digest[0], digest[1], digest[2], digest[3], digest[4]];
    encode_40bit_crockford(&prefix5)
}

/// 将 5 字节随机熵编码为 `XXXX-XXXX` 格式的 `userCode`。
pub fn format_user_code(entropy5: &[u8; 5]) -> String {
    encode_40bit_crockford(entropy5)
}

/// 校验并规范化 8 位 Crockford Base32 `userCode`（严格拒绝 I/L/O/U 与非法字符）。
pub fn normalize_user_code(raw: &str) -> Result<String, CoreError> {
    let mut cleaned = Vec::with_capacity(8);
    for ch in raw.chars() {
        if ch == '-' || ch == ' ' {
            continue;
        }
        let upper = ch.to_ascii_uppercase();
        if !upper.is_ascii() || !CROCKFORD_ALPHABET.contains(&(upper as u8)) {
            return Err(CoreError::InvalidUserCode);
        }
        cleaned.push(upper);
    }

    if cleaned.len() != 8 {
        return Err(CoreError::InvalidUserCode);
    }

    let mut out = String::with_capacity(9);
    for (pos, ch) in cleaned.into_iter().enumerate() {
        if pos == 4 {
            out.push('-');
        }
        out.push(ch);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::{decode_hex_32, encode_hex_lower};
    use serde::Deserialize;

    #[derive(Deserialize)]
    struct VectorFile {
        alphabet: String,
        vectors: Vec<SasVector>,
    }

    #[derive(Deserialize)]
    struct SasVector {
        name: String,
        host_signing_pub_key_hex: String,
        owner_approval_pub_key_hex: String,
        bound_assurance_level: String,
        expected_sha256_hex: String,
        expected_prefix5_hex: String,
        expected_sas: String,
    }

    #[test]
    fn matches_official_short_sas_v0_vectors() {
        let raw = include_str!("../../../spec/vectors/short_sas_v0.json");
        let parsed: VectorFile = serde_json::from_str(raw).expect("测试向量 JSON 应合法");
        assert_eq!(parsed.alphabet.as_bytes(), CROCKFORD_ALPHABET);
        assert_eq!(parsed.vectors.len(), 2);

        for v in parsed.vectors {
            let host = decode_hex_32(&v.host_signing_pub_key_hex).expect("host 公钥 hex 合法");
            let owner = decode_hex_32(&v.owner_approval_pub_key_hex).expect("owner 公钥 hex 合法");
            let level = AssuranceLevel::parse_strict(&v.bound_assurance_level)
                .expect("向量中的 assurance level 合法");

            let digest = short_sas_digest(&host, &owner, level);
            assert_eq!(
                encode_hex_lower(&digest),
                v.expected_sha256_hex,
                "SHA-256 摘要不匹配：{}",
                v.name
            );
            assert_eq!(
                encode_hex_lower(&digest[..5]),
                v.expected_prefix5_hex,
                "前 5 字节不匹配：{}",
                v.name
            );
            assert_eq!(
                compute_short_sas(&host, &owner, level),
                v.expected_sas,
                "short_sas 不匹配：{}",
                v.name
            );
        }
    }

    #[test]
    fn boundary_40bit_crockford_patterns_and_user_code_validation() {
        assert_eq!(encode_40bit_crockford(&[0x00; 5]), "0000-0000");
        assert_eq!(encode_40bit_crockford(&[0xFF; 5]), "ZZZZ-ZZZZ");
        assert_eq!(normalize_user_code("abcd1234").unwrap(), "ABCD-1234");
        assert_eq!(normalize_user_code("ab cd-1234").unwrap(), "ABCD-1234");
        assert_eq!(
            normalize_user_code("ABCD-123I"),
            Err(CoreError::InvalidUserCode)
        );
        assert_eq!(
            normalize_user_code("ABCD-123O"),
            Err(CoreError::InvalidUserCode)
        );
        assert_eq!(
            normalize_user_code("ABCD-123"),
            Err(CoreError::InvalidUserCode)
        );
    }

    #[test]
    fn replacing_single_bit_of_key_changes_short_sas() {
        let host = [0x11u8; 32];
        let owner = [0x22u8; 32];
        let mut tampered_owner = owner;
        tampered_owner[31] ^= 0x01;

        let sas_orig = compute_short_sas(&host, &owner, AssuranceLevel::Aal1HubHosted);
        let sas_tampered = compute_short_sas(&host, &tampered_owner, AssuranceLevel::Aal1HubHosted);
        let sas_aal2 = compute_short_sas(&host, &owner, AssuranceLevel::Aal2Independent);

        assert_ne!(sas_orig, sas_tampered);
        assert_ne!(sas_orig, sas_aal2);
    }
}
