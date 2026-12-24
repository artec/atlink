//! 远端更新源：拉取已签名 `atlink.update.v1` 清单、核验 npmjs 五包公开状态，并下载本机平台 `.tgz`。
//!
//! 安全不变量：
//! - 生产模式仅接受 `https://` 且禁止 URL 内凭据；`http://127.0.0.1` 仅允许测试显式启用 `allow_loopback`。
//! - 严格限定响应体读取上限（JSON ≤ 256 KiB，tarball ≤ 32 MiB），防止恶意响应 OOM。
//! - 绝不把 npmjs 返回的 `dist.integrity` / `dist.shasum` 当作信任依据，下载字节只由已验签清单的 `size` + `sha256` 裁决。

use super::download::PackageSource;
use super::error::{Result, UpdateError};
use super::inject::FaultInject;
use super::manifest::SignedPackage;
use super::offer::PackageBytes;
use super::platform::{MAX_PACKAGE_BYTES, RELEASE_PACKAGES};
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::Read;
use std::net::Ipv4Addr;
use std::time::Duration;
use url::{Host, Url};

pub const DEFAULT_MANIFEST_URL: &str = "https://cdn.artec.net/atlink/latest.json";
pub const DEFAULT_NPM_REGISTRY_URL: &str = "https://registry.npmjs.org";
pub const MANIFEST_URL_ENV: &str = "ATLINK_UPDATE_MANIFEST_URL";
pub const NPM_REGISTRY_URL_ENV: &str = "ATLINK_NPM_REGISTRY_URL";

const MAX_JSON_BYTES: u64 = 256 * 1024;
const HTTP_CONNECT_TIMEOUT_SECS: u64 = 5;
const HTTP_JSON_TIMEOUT_SECS: u64 = 15;
const HTTP_TARBALL_TIMEOUT_SECS: u64 = 60;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteUpdateConfig {
    pub manifest_url: String,
    pub registry_url: String,
    pub allow_loopback: bool,
}

impl RemoteUpdateConfig {
    pub fn production() -> Self {
        Self {
            manifest_url: env_non_empty(MANIFEST_URL_ENV)
                .unwrap_or_else(|| DEFAULT_MANIFEST_URL.into()),
            registry_url: env_non_empty(NPM_REGISTRY_URL_ENV)
                .unwrap_or_else(|| DEFAULT_NPM_REGISTRY_URL.into()),
            allow_loopback: false,
        }
    }
}

fn env_non_empty(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

pub fn validate_remote_url(raw: &str, allow_loopback: bool) -> Result<Url> {
    let parsed =
        Url::parse(raw).map_err(|_| UpdateError::new("bad-remote-url", "更新源地址格式不合法"))?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(UpdateError::new("bad-remote-url", "更新源地址不得携带凭据"));
    }
    if parsed.fragment().is_some() {
        return Err(UpdateError::new("bad-remote-url", "更新源地址不得含片段"));
    }
    match parsed.scheme() {
        "https" => Ok(parsed),
        "http" if allow_loopback && is_loopback_host(&parsed) => Ok(parsed),
        _ => Err(UpdateError::new("bad-remote-url", "更新源必须使用 HTTPS")),
    }
}

fn is_loopback_host(url: &Url) -> bool {
    match url.host() {
        Some(Host::Domain(host)) => host.eq_ignore_ascii_case("localhost"),
        Some(Host::Ipv4(ip)) => ip == Ipv4Addr::LOCALHOST,
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

/// 构造 npmjs 单版本元数据地址：`https://registry.npmjs.org/@artec/atlink-darwin-arm64/0.3.0`。
pub fn npm_package_version_url(registry_url: &str, package: &str, version: &str) -> String {
    format!("{}/{package}/{version}", registry_url.trim_end_matches('/'))
}

/// 构造 npmjs 压缩包直链：`https://registry.npmjs.org/@artec/atlink-darwin-arm64/-/atlink-darwin-arm64-0.3.0.tgz`。
pub fn npm_tarball_url(registry_url: &str, package: &str, version: &str) -> String {
    let unscoped = package.split('/').next_back().unwrap_or(package);
    format!(
        "{}/{package}/-/{unscoped}-{version}.tgz",
        registry_url.trim_end_matches('/')
    )
}

fn build_http_agent(timeout_secs: u64) -> ureq::Agent {
    atlink_client::ensure_rustls_ring_provider();
    let config = ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(HTTP_CONNECT_TIMEOUT_SECS)))
        .timeout_global(Some(Duration::from_secs(timeout_secs)))
        .http_status_as_error(false)
        .build();
    ureq::Agent::new_with_config(config)
}

fn http_get_bounded(
    url: &str,
    allow_loopback: bool,
    max_bytes: u64,
    timeout_secs: u64,
) -> Result<(u16, Vec<u8>)> {
    validate_remote_url(url, allow_loopback)?;
    let agent = build_http_agent(timeout_secs);
    let mut response = agent
        .get(url)
        .header("User-Agent", concat!("atlink/", env!("CARGO_PKG_VERSION")))
        .call()
        .map_err(|_| UpdateError::new("network-interrupt", "连接更新源失败，请检查网络后重试"))?;
    let status = response.status().as_u16();
    let mut reader = response
        .body_mut()
        .as_reader()
        .take(max_bytes.saturating_add(1));
    let mut bytes = Vec::new();
    reader
        .read_to_end(&mut bytes)
        .map_err(|_| UpdateError::new("network-interrupt", "读取更新源响应中断，可重试"))?;
    if bytes.len() as u64 > max_bytes {
        return Err(UpdateError::new("bad-size", "远端返回内容超过允许大小上限"));
    }
    Ok((status, bytes))
}

/// 拉取远端已签名的更新清单 JSON。
pub fn fetch_remote_manifest(cfg: &RemoteUpdateConfig) -> Result<Value> {
    let (status, bytes) = http_get_bounded(
        &cfg.manifest_url,
        cfg.allow_loopback,
        MAX_JSON_BYTES,
        HTTP_JSON_TIMEOUT_SECS,
    )?;
    if status == 404 {
        return Err(UpdateError::new("no-manifest", "更新源尚未发布清单"));
    }
    if status != 200 {
        return Err(UpdateError::new(
            "network-interrupt",
            format!("获取更新清单失败（HTTP {status}）"),
        ));
    }
    serde_json::from_slice(&bytes)
        .map_err(|_| UpdateError::new("bad-manifest", "远端更新清单不是合法 JSON"))
}

/// 逐包核验 npmjs 上五个公开包是否已全部可见，不信任同源返回的 digest。
pub fn probe_npm_release_packages(
    cfg: &RemoteUpdateConfig,
    version: &str,
) -> Result<BTreeMap<String, PackageBytes>> {
    let mut out = BTreeMap::new();
    for name in RELEASE_PACKAGES {
        let url = npm_package_version_url(&cfg.registry_url, name, version);
        let (status, bytes) = http_get_bounded(
            &url,
            cfg.allow_loopback,
            MAX_JSON_BYTES,
            HTTP_JSON_TIMEOUT_SECS,
        )?;
        if status == 404 {
            out.insert(
                name.into(),
                PackageBytes {
                    status: "missing".into(),
                    bytes: Vec::new(),
                    reported_digest: None,
                },
            );
            continue;
        }
        if status != 200 {
            return Err(UpdateError::new(
                "network-interrupt",
                format!("查询 npmjs 包状态失败（HTTP {status}）"),
            ));
        }
        let meta: Value = serde_json::from_slice(&bytes)
            .map_err(|_| UpdateError::new("network-interrupt", "npmjs 元数据格式异常"))?;
        let published = meta.get("version").and_then(Value::as_str) == Some(version)
            && meta
                .get("dist")
                .and_then(|dist| dist.get("tarball"))
                .and_then(Value::as_str)
                .is_some();
        out.insert(
            name.into(),
            PackageBytes {
                status: if published { "published" } else { "missing" }.into(),
                bytes: Vec::new(),
                reported_digest: None,
            },
        );
    }
    Ok(out)
}

/// 通过 HTTPS 从 npmjs 拉取本机平台 `.tgz`，随后交由 `download_verified` 按签名清单核对 size/SHA-256。
pub struct HttpPackageSource {
    pub config: RemoteUpdateConfig,
    pub fault: FaultInject,
}

impl PackageSource for HttpPackageSource {
    fn fetch(&self, package: &SignedPackage) -> Result<Vec<u8>> {
        if matches!(
            self.fault,
            FaultInject::NetworkInterrupt | FaultInject::OfflineHealthy
        ) {
            return Err(UpdateError::new("network-interrupt", "下载中断，可重试"));
        }
        let url = npm_tarball_url(&self.config.registry_url, &package.name, &package.version);
        let (status, bytes) = http_get_bounded(
            &url,
            self.config.allow_loopback,
            MAX_PACKAGE_BYTES,
            HTTP_TARBALL_TIMEOUT_SECS,
        )?;
        if status != 200 {
            return Err(UpdateError::new(
                "download-failed",
                format!("下载安装包失败（HTTP {status}）"),
            ));
        }
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::{npm_package_version_url, npm_tarball_url, validate_remote_url};

    #[test]
    fn npm_urls_match_real_npmjs_scoped_layout() {
        assert_eq!(
            npm_package_version_url(
                "https://registry.npmjs.org/",
                "@artec/atlink-darwin-arm64",
                "0.3.0"
            ),
            "https://registry.npmjs.org/@artec/atlink-darwin-arm64/0.3.0"
        );
        assert_eq!(
            npm_tarball_url(
                "https://registry.npmjs.org/",
                "@artec/atlink-darwin-arm64",
                "0.3.0"
            ),
            "https://registry.npmjs.org/@artec/atlink-darwin-arm64/-/atlink-darwin-arm64-0.3.0.tgz"
        );
        assert_eq!(
            npm_tarball_url("https://registry.npmjs.org", "@artec/atlink", "0.3.0"),
            "https://registry.npmjs.org/@artec/atlink/-/atlink-0.3.0.tgz"
        );
    }

    #[test]
    fn remote_url_fence_requires_https_and_rejects_credentials() {
        assert!(validate_remote_url("https://cdn.artec.net/atlink/latest.json", false).is_ok());
        assert!(validate_remote_url("http://cdn.artec.net/atlink/latest.json", false).is_err());
        assert!(validate_remote_url("http://127.0.0.1:9999/latest.json", false).is_err());
        assert!(validate_remote_url("http://127.0.0.1:9999/latest.json", true).is_ok());
        assert!(
            validate_remote_url("https://user:pass@cdn.artec.net/atlink/latest.json", true)
                .is_err()
        );
        assert!(
            validate_remote_url("https://cdn.artec.net/atlink/latest.json#frag", true).is_err()
        );
    }
}
