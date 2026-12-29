//! 基于 `ring 0.17` 的 Ed25519 密钥、双向签名原文构造与验签（规范 §2.1、§7.2）。

use crate::error::{CoreError, RedactedBytes};
use crate::trust::AssuranceLevel;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use ring::rand::SystemRandom;
use ring::signature::{self, KeyPair as RingKeyPair};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fmt;

/// RFC 8032 原始 32 字节 Ed25519 公钥。
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Ed25519PublicKey([u8; 32]);

impl Ed25519PublicKey {
    /// 从原始 32 字节构造公钥。
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// 从切片构造公钥，校验长度必须为 32 字节。
    pub fn from_slice(slice: &[u8]) -> Result<Self, CoreError> {
        if slice.len() != 32 {
            return Err(CoreError::InvalidKeyLength {
                expected: 32,
                actual: slice.len(),
            });
        }
        let mut arr = [0u8; 32];
        arr.copy_from_slice(slice);
        Ok(Self(arr))
    }

    /// 从 64 字符十六进制字符串解码公钥。
    pub fn from_hex(hex: &str) -> Result<Self, CoreError> {
        decode_hex_32(hex).map(Self)
    }

    /// 导出原始 32 字节引用。
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// 编码为小写 64 字符十六进制字符串。
    pub fn to_hex_lower(&self) -> String {
        encode_hex_lower(&self.0)
    }

    /// 派生确定性 `keyId`（`ed25519:` + 公钥 SHA-256 前 16 字节小写 hex）。
    pub fn default_key_id(&self) -> String {
        let digest = sha256_bytes(&self.0);
        format!("ed25519:{}", encode_hex_lower(&digest[..16]))
    }
}

impl fmt::Debug for Ed25519PublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Ed25519PublicKey({})", self.to_hex_lower())
    }
}

impl Serialize for Ed25519PublicKey {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_hex_lower())
    }
}

impl<'de> Deserialize<'de> for Ed25519PublicKey {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Self::from_hex(&s).map_err(serde::de::Error::custom)
    }
}

/// 64 字节 Ed25519 签名。
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Ed25519Signature([u8; 64]);

impl Ed25519Signature {
    /// 从原始 64 字节构造签名。
    pub const fn from_bytes(bytes: [u8; 64]) -> Self {
        Self(bytes)
    }

    /// 从切片构造签名。
    pub fn from_slice(slice: &[u8]) -> Result<Self, CoreError> {
        if slice.len() != 64 {
            return Err(CoreError::InvalidSignatureLength {
                expected: 64,
                actual: slice.len(),
            });
        }
        let mut arr = [0u8; 64];
        arr.copy_from_slice(slice);
        Ok(Self(arr))
    }

    /// 从标准 Base64 解码签名。
    pub fn from_base64(encoded: &str) -> Result<Self, CoreError> {
        let bytes = BASE64_STANDARD
            .decode(encoded.trim())
            .map_err(|_| CoreError::InvalidBase64)?;
        Self::from_slice(&bytes)
    }

    /// 编码为标准 Base64。
    pub fn to_base64(&self) -> String {
        BASE64_STANDARD.encode(self.0)
    }

    /// 从 128 字符十六进制字符串解码 64 字节签名。
    pub fn from_hex(hex: &str) -> Result<Self, CoreError> {
        decode_hex_64(hex).map(Self)
    }

    /// 编码为 128 字符小写十六进制字符串。
    pub fn to_hex_lower(&self) -> String {
        encode_hex_lower(&self.0)
    }

    /// 导出原始 64 字节。
    pub const fn as_bytes(&self) -> &[u8; 64] {
        &self.0
    }
}

impl fmt::Debug for Ed25519Signature {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Ed25519Signature({})", self.to_base64())
    }
}

/// Ed25519 签名密钥对封装（Debug 仅打印公钥，严禁泄漏私钥）。
pub struct Ed25519KeyPair {
    inner: signature::Ed25519KeyPair,
}

impl Ed25519KeyPair {
    /// 使用系统随机源生成新的 Ed25519 密钥对并返回受保护的 PKCS#8 文档供落盘。
    pub fn generate() -> Result<(RedactedBytes, Self), CoreError> {
        let rng = SystemRandom::new();
        let pkcs8 = signature::Ed25519KeyPair::generate_pkcs8(&rng)
            .map_err(|_| CoreError::CryptoKeyError("生成 PKCS#8 密钥失败"))?;
        let kp = Self::from_pkcs8(pkcs8.as_ref())?;
        Ok((RedactedBytes::new(pkcs8.as_ref().to_vec()), kp))
    }

    /// 从 PKCS#8 文档加载密钥对。
    pub fn from_pkcs8(pkcs8: &[u8]) -> Result<Self, CoreError> {
        let inner = signature::Ed25519KeyPair::from_pkcs8(pkcs8)
            .map_err(|_| CoreError::CryptoKeyError("解析 PKCS#8 密钥失败"))?;
        Ok(Self { inner })
    }

    /// 从 32 字节 RFC 8032 私钥种子确定性构造密钥对（便于测试与无状态向量验证）。
    pub fn from_seed(seed: &[u8; 32]) -> Result<Self, CoreError> {
        let inner = signature::Ed25519KeyPair::from_seed_unchecked(seed)
            .map_err(|_| CoreError::CryptoKeyError("从种子构造 Ed25519 密钥失败"))?;
        Ok(Self { inner })
    }

    /// 获取对应的 32 字节原始公钥。
    pub fn public_key(&self) -> Ed25519PublicKey {
        Ed25519PublicKey::from_slice(self.inner.public_key().as_ref())
            .expect("ring Ed25519 公钥恒为 32 字节")
    }

    /// 对任意字节消息执行 Ed25519 签名。
    pub fn sign(&self, message: &[u8]) -> Ed25519Signature {
        let sig = self.inner.sign(message);
        Ed25519Signature::from_slice(sig.as_ref()).expect("ring Ed25519 签名恒为 64 字节")
    }
}

impl fmt::Debug for Ed25519KeyPair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Ed25519KeyPair(pub={})",
            self.public_key().to_hex_lower()
        )
    }
}

/// 校验 Ed25519 签名。
pub fn verify_ed25519(
    public_key: &Ed25519PublicKey,
    message: &[u8],
    sig: &Ed25519Signature,
) -> Result<(), CoreError> {
    let verifier = signature::UnparsedPublicKey::new(&signature::ED25519, public_key.as_bytes());
    verifier
        .verify(message, sig.as_bytes())
        .map_err(|_| CoreError::SignatureVerificationFailed)
}

/// 权限请求签名输入参数（对应 `ATLINK-PERM-REQ-V0`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermRequestSignInput<'a> {
    pub agent_id: &'a str,
    pub session_id: &'a str,
    pub perm_request_id: &'a str,
    pub tool_call_id: &'a str,
    pub summary_sha256: &'a str,
    pub canonical_options_json: &'a str,
    pub expires_at_ms: u64,
}

/// 主人权限审批签名输入参数（对应 `ATLINK-APPROVAL-V0`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermApprovalSignInput<'a> {
    pub agent_id: &'a str,
    pub session_id: &'a str,
    pub perm_request_id: &'a str,
    pub tool_call_id: &'a str,
    pub option_id: &'a str,
    pub summary_sha256: &'a str,
    pub expires_at_ms: u64,
}

/// 校验签名字段不含换行与空字节，防止跨行注入攻击。
fn ensure_no_line_breaks(field_name: &'static str, value: &str) -> Result<(), CoreError> {
    if value.is_empty() || value.bytes().any(|b| b == b'\n' || b == b'\r' || b == 0) {
        return Err(CoreError::InvalidSigningField(field_name));
    }
    Ok(())
}

/// 构造设备绑定确认签名原文（规范 §2.1）：
/// `ATLINK-BIND-CONFIRM-V0\n{hostSigningPubKeyHexLower}\n{ownerApprovalPubKeyHexLower}\n{boundAssuranceLevel}`
pub fn bind_confirm_payload(
    host_signing_pub_key: &Ed25519PublicKey,
    owner_approval_pub_key: &Ed25519PublicKey,
    bound_assurance_level: AssuranceLevel,
) -> Vec<u8> {
    format!(
        "ATLINK-BIND-CONFIRM-V0\n{}\n{}\n{}",
        host_signing_pub_key.to_hex_lower(),
        owner_approval_pub_key.to_hex_lower(),
        bound_assurance_level.as_str()
    )
    .into_bytes()
}

/// 构造追加钥匙背书签名原文（绑定 `hostSigningPubKeyHexLower` 防同一主人名下跨 Agent 重放）：
/// `ATLINK-ENDORSE-KEY-V0\n{hostSigningPubKeyHexLower}\n{endorserPubKeyHexLower}\n{newPubKeyHexLower}\n{requestedAssuranceLevel}`
pub fn key_endorsement_payload(
    host_signing_pub_key: &Ed25519PublicKey,
    endorser_pub_key: &Ed25519PublicKey,
    new_pub_key: &Ed25519PublicKey,
    requested_assurance_level: AssuranceLevel,
) -> Vec<u8> {
    format!(
        "ATLINK-ENDORSE-KEY-V0\n{}\n{}\n{}\n{}",
        host_signing_pub_key.to_hex_lower(),
        endorser_pub_key.to_hex_lower(),
        new_pub_key.to_hex_lower(),
        requested_assurance_level.as_str()
    )
    .into_bytes()
}

/// 构造权限请求宿主签名原文（规范 §7.2）。
pub fn permission_request_payload(input: &PermRequestSignInput<'_>) -> Result<Vec<u8>, CoreError> {
    ensure_no_line_breaks("agent_id", input.agent_id)?;
    ensure_no_line_breaks("session_id", input.session_id)?;
    ensure_no_line_breaks("perm_request_id", input.perm_request_id)?;
    ensure_no_line_breaks("tool_call_id", input.tool_call_id)?;
    ensure_no_line_breaks("summary_sha256", input.summary_sha256)?;
    ensure_no_line_breaks("canonical_options_json", input.canonical_options_json)?;

    Ok(format!(
        "ATLINK-PERM-REQ-V0\n{}\n{}\n{}\n{}\n{}\n{}\n{}",
        input.agent_id,
        input.session_id,
        input.perm_request_id,
        input.tool_call_id,
        input.summary_sha256,
        input.canonical_options_json,
        input.expires_at_ms
    )
    .into_bytes())
}

/// 构造主人权限审批签名原文（规范 §7.2）。
pub fn permission_approval_payload(
    input: &PermApprovalSignInput<'_>,
) -> Result<Vec<u8>, CoreError> {
    ensure_no_line_breaks("agent_id", input.agent_id)?;
    ensure_no_line_breaks("session_id", input.session_id)?;
    ensure_no_line_breaks("perm_request_id", input.perm_request_id)?;
    ensure_no_line_breaks("tool_call_id", input.tool_call_id)?;
    ensure_no_line_breaks("option_id", input.option_id)?;
    ensure_no_line_breaks("summary_sha256", input.summary_sha256)?;

    Ok(format!(
        "ATLINK-APPROVAL-V0\n{}\n{}\n{}\n{}\n{}\n{}\n{}",
        input.agent_id,
        input.session_id,
        input.perm_request_id,
        input.tool_call_id,
        input.option_id,
        input.summary_sha256,
        input.expires_at_ms
    )
    .into_bytes())
}

/// 对绑定确认执行签名。
pub fn sign_bind_confirm(
    owner_keypair: &Ed25519KeyPair,
    host_signing_pub_key: &Ed25519PublicKey,
    bound_assurance_level: AssuranceLevel,
) -> Ed25519Signature {
    let payload = bind_confirm_payload(
        host_signing_pub_key,
        &owner_keypair.public_key(),
        bound_assurance_level,
    );
    owner_keypair.sign(&payload)
}

/// 校验绑定确认签名。
pub fn verify_bind_confirm(
    host_signing_pub_key: &Ed25519PublicKey,
    owner_approval_pub_key: &Ed25519PublicKey,
    bound_assurance_level: AssuranceLevel,
    sig: &Ed25519Signature,
) -> Result<(), CoreError> {
    let payload = bind_confirm_payload(
        host_signing_pub_key,
        owner_approval_pub_key,
        bound_assurance_level,
    );
    verify_ed25519(owner_approval_pub_key, &payload, sig)
}

/// 对权限请求执行宿主签名（`hostSigBase64`）。
pub fn sign_permission_request(
    host_keypair: &Ed25519KeyPair,
    input: &PermRequestSignInput<'_>,
) -> Result<Ed25519Signature, CoreError> {
    let payload = permission_request_payload(input)?;
    Ok(host_keypair.sign(&payload))
}

/// 校验权限请求宿主签名。
pub fn verify_permission_request(
    host_pub_key: &Ed25519PublicKey,
    input: &PermRequestSignInput<'_>,
    sig: &Ed25519Signature,
) -> Result<(), CoreError> {
    let payload = permission_request_payload(input)?;
    verify_ed25519(host_pub_key, &payload, sig)
}

/// 对主人审批响应执行签名（`_meta["cn.at/approvalSig"]`）。
pub fn sign_permission_approval(
    owner_keypair: &Ed25519KeyPair,
    input: &PermApprovalSignInput<'_>,
) -> Result<Ed25519Signature, CoreError> {
    let payload = permission_approval_payload(input)?;
    Ok(owner_keypair.sign(&payload))
}

/// 校验主人审批响应签名。
pub fn verify_permission_approval(
    owner_pub_key: &Ed25519PublicKey,
    input: &PermApprovalSignInput<'_>,
    sig: &Ed25519Signature,
) -> Result<(), CoreError> {
    let payload = permission_approval_payload(input)?;
    verify_ed25519(owner_pub_key, &payload, sig)
}

/// 将任意 JSON 值递归按键名字典序排序后序列化为紧凑规范 JSON（用于 `canonicalOptionsJson`）。
pub fn canonical_json(value: &Value) -> String {
    let normalized = sort_json_value(value);
    serde_json::to_string(&normalized).expect("规范 JSON 序列化不会失败")
}

fn sort_json_value(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let ordered: BTreeMap<String, Value> = map
                .iter()
                .map(|(k, v)| (k.clone(), sort_json_value(v)))
                .collect();
            let mut out = Map::new();
            for (k, v) in ordered {
                out.insert(k, v);
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(sort_json_value).collect()),
        other => other.clone(),
    }
}

/// 计算 SHA-256 原始 32 字节摘要。
pub fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    let out = Sha256::digest(data);
    let mut arr = [0u8; 32];
    arr.copy_from_slice(&out);
    arr
}

/// 计算 SHA-256 小写十六进制摘要（用于 `summarySha256`）。
pub fn sha256_hex_lower(data: &[u8]) -> String {
    encode_hex_lower(&sha256_bytes(data))
}

/// 将字节切片编码为小写十六进制字符串。
pub fn encode_hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

/// 将 64 字符十六进制字符串解码为 32 字节数组。
pub fn decode_hex_32(hex: &str) -> Result<[u8; 32], CoreError> {
    let bytes = hex.as_bytes();
    if bytes.len() != 64 {
        return Err(CoreError::InvalidHex);
    }
    let mut out = [0u8; 32];
    for i in 0..32 {
        let hi = decode_nibble(bytes[i * 2])?;
        let lo = decode_nibble(bytes[i * 2 + 1])?;
        out[i] = (hi << 4) | lo;
    }
    Ok(out)
}

/// 将 128 字符十六进制字符串解码为 64 字节数组。
pub fn decode_hex_64(hex: &str) -> Result<[u8; 64], CoreError> {
    let bytes = hex.as_bytes();
    if bytes.len() != 128 {
        return Err(CoreError::InvalidHex);
    }
    let mut out = [0u8; 64];
    for i in 0..64 {
        let hi = decode_nibble(bytes[i * 2])?;
        let lo = decode_nibble(bytes[i * 2 + 1])?;
        out[i] = (hi << 4) | lo;
    }
    Ok(out)
}

fn decode_nibble(byte: u8) -> Result<u8, CoreError> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => Err(CoreError::InvalidHex),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn bind_confirm_and_permission_roundtrip_and_tamper_rejection() {
        let host_kp = Ed25519KeyPair::from_seed(&[0x11; 32]).unwrap();
        let owner_kp = Ed25519KeyPair::from_seed(&[0x22; 32]).unwrap();

        let bind_sig = sign_bind_confirm(
            &owner_kp,
            &host_kp.public_key(),
            AssuranceLevel::Aal1HubHosted,
        );
        verify_bind_confirm(
            &host_kp.public_key(),
            &owner_kp.public_key(),
            AssuranceLevel::Aal1HubHosted,
            &bind_sig,
        )
        .unwrap();
        assert_eq!(
            verify_bind_confirm(
                &host_kp.public_key(),
                &owner_kp.public_key(),
                AssuranceLevel::Aal2Independent,
                &bind_sig,
            ),
            Err(CoreError::SignatureVerificationFailed)
        );

        let options = canonical_json(&json!([{"name":"Allow once","optionId":"allow_once"}]));
        let summary_hash = sha256_hex_lower(b"run cargo test");
        let req = PermRequestSignInput {
            agent_id: "ag-1",
            session_id: "sess-1",
            perm_request_id: "perm-1",
            tool_call_id: "tc-1",
            summary_sha256: &summary_hash,
            canonical_options_json: &options,
            expires_at_ms: 1_700_000_000_000,
        };
        let host_sig = sign_permission_request(&host_kp, &req).unwrap();
        verify_permission_request(&host_kp.public_key(), &req, &host_sig).unwrap();

        let mut tampered_req = req.clone();
        tampered_req.summary_sha256 = "0000";
        assert_eq!(
            verify_permission_request(&host_kp.public_key(), &tampered_req, &host_sig),
            Err(CoreError::SignatureVerificationFailed)
        );

        let appr = PermApprovalSignInput {
            agent_id: "ag-1",
            session_id: "sess-1",
            perm_request_id: "perm-1",
            tool_call_id: "tc-1",
            option_id: "allow_once",
            summary_sha256: &summary_hash,
            expires_at_ms: 1_700_000_000_000,
        };
        let owner_sig = sign_permission_approval(&owner_kp, &appr).unwrap();
        verify_permission_approval(&owner_kp.public_key(), &appr, &owner_sig).unwrap();

        let mut tampered_appr = appr;
        tampered_appr.option_id = "allow_always";
        assert_eq!(
            verify_permission_approval(&owner_kp.public_key(), &tampered_appr, &owner_sig),
            Err(CoreError::SignatureVerificationFailed)
        );
    }

    #[test]
    fn rejects_newline_injection_in_signing_fields() {
        let req = PermRequestSignInput {
            agent_id: "ag-1\nforged",
            session_id: "sess-1",
            perm_request_id: "perm-1",
            tool_call_id: "tc-1",
            summary_sha256: "abc",
            canonical_options_json: "[]",
            expires_at_ms: 100,
        };
        assert_eq!(
            permission_request_payload(&req),
            Err(CoreError::InvalidSigningField("agent_id"))
        );
    }

    #[test]
    fn canonical_json_is_deterministic_across_key_order() {
        let a = json!({"b": 1, "a": [{"z": 2, "x": 3}]});
        let b = json!({"a": [{"x": 3, "z": 2}], "b": 1});
        assert_eq!(canonical_json(&a), canonical_json(&b));
        assert_eq!(canonical_json(&a), r#"{"a":[{"x":3,"z":2}],"b":1}"#);
    }
}
