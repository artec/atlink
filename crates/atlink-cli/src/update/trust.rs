//! 更新清单信任根。生产根已嵌入负责人离线签发的正式 Ed25519 公钥；测试根必须显式注入。

use super::error::{Result, UpdateError};
use serde::{Deserialize, Serialize};

pub const PRODUCTION_KEY_ID: &str = "ed25519:ac6c2d76d3f34edf0768c839243d4fc8";
pub const PRODUCTION_PUBLIC_KEY_HEX: &str =
    "7b19066b900118f24ca90a23ca280fba7b1707aac5710a2cd0074a4d7b6bb658";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrustKey {
    pub key_id: String,
    pub alg: String,
    pub public_key_hex: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrustRoot {
    pub purpose: String,
    #[serde(default)]
    pub label: String,
    pub keys: Vec<TrustKey>,
}

/// 生产信任根（已嵌入正式离线 Ed25519 公钥，严禁写入测试公钥）。
pub fn production_trust_root() -> TrustRoot {
    TrustRoot {
        purpose: "production".into(),
        label: String::new(),
        keys: vec![TrustKey {
            key_id: PRODUCTION_KEY_ID.into(),
            alg: "ed25519".into(),
            public_key_hex: PRODUCTION_PUBLIC_KEY_HEX.into(),
        }],
    }
}

pub fn assert_trust_root(root: &TrustRoot, allow_test: bool) -> Result<()> {
    if root.purpose == "test" || root.label == "TEST-ONLY-NOT-FOR-PRODUCTION" {
        if !allow_test {
            return Err(UpdateError::new(
                "test-trust-root-rejected",
                "测试信任根必须显式注入",
            ));
        }
        return Ok(());
    }
    if root.purpose != "production" {
        return Err(UpdateError::new("bad-trust-root", "信任根用途不合法"));
    }
    if root.keys.is_empty() {
        return Err(UpdateError::new(
            "empty-trust-root",
            "生产信任根尚未嵌入公钥",
        ));
    }
    Ok(())
}

pub fn find_trust_key<'a>(root: &'a TrustRoot, key_id: &str) -> Result<&'a TrustKey> {
    root.keys
        .iter()
        .find(|item| item.key_id == key_id && item.alg == "ed25519")
        .ok_or_else(|| UpdateError::new("unknown-key", "签名钥匙不在内置信任根中"))
}

pub fn test_trust_root(key_id: &str, public_key_hex: &str) -> TrustRoot {
    TrustRoot {
        purpose: "test".into(),
        label: "TEST-ONLY-NOT-FOR-PRODUCTION".into(),
        keys: vec![TrustKey {
            key_id: key_id.into(),
            alg: "ed25519".into(),
            public_key_hex: public_key_hex.into(),
        }],
    }
}
