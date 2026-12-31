//! 远端更新源：拉取已签名 `atlink.update.v1` 清单、核验 npmjs 五包公开状态，并下载本机平台 `.tgz`。
//!
//! 安全不变量：
//! - 生产模式仅接受 `https://` 且禁止 URL 内凭据；`http://127.0.0.1` 仅允许测试显式启用 `allow_loopback`。
//! - 严格限定响应体读取上限（JSON ≤ 256 KiB，tarball ≤ 32 MiB），防止恶意响应 OOM。
//! - 绝不把 npmjs 返回的 `dist.integrity` / `dist.shasum` 当作信任依据，下载字节只由已验签清单的 `size` + `sha256` 裁决。

use super::download::PackageSource;
use super::error::{Result, UpdateError};
use super::inject::FaultInject;
use super::manifest::{SignedPackage, VerifiedManifest};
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

/// 构造 CDN 镜像压缩包直链：`https://cdn.artec.net/atlink/v0.3.3/artec-atlink-darwin-arm64-0.3.3.tgz`。
pub fn cdn_tarball_url(manifest_url: &str, version: &str, file: &str) -> Option<String> {
    if file.is_empty()
        || file.contains('/')
        || file.contains('\\')
        || file.contains("..")
        || version.is_empty()
        || version.contains('/')
        || version.contains('\\')
    {
        return None;
    }
    let parsed = Url::parse(manifest_url).ok()?;
    let path = parsed.path();
    let dir = match path.rfind('/') {
        Some(idx) => &path[..idx],
        None => "",
    };
    let dir = dir.trim_end_matches('/');
    let version_seg = format!("v{version}");
    let target_path = if dir.ends_with(&format!("/{version_seg}")) || dir == version_seg {
        format!("{dir}/{file}")
    } else if dir.is_empty() {
        format!("/{version_seg}/{file}")
    } else {
        format!("{dir}/{version_seg}/{file}")
    };
    let mut out = parsed;
    out.set_query(None);
    out.set_fragment(None);
    out.set_path(&target_path);
    Some(out.to_string())
}

/// 构造 npmjs 单版本元数据地址：`https://registry.npmjs.org/@artec/atlink-darwin-arm64/0.3.3`。
pub fn npm_package_version_url(registry_url: &str, package: &str, version: &str) -> String {
    format!("{}/{package}/{version}", registry_url.trim_end_matches('/'))
}

/// 构造 npmjs 压缩包直链：`https://registry.npmjs.org/@artec/atlink-darwin-arm64/-/atlink-darwin-arm64-0.3.3.tgz`。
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
    let agent = build_http_agent(timeout_secs);
    http_get_bounded_with(&agent, url, allow_loopback, max_bytes)
}

fn http_get_bounded_with(
    agent: &ureq::Agent,
    url: &str,
    allow_loopback: bool,
    max_bytes: u64,
) -> Result<(u16, Vec<u8>)> {
    validate_remote_url(url, allow_loopback)?;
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

fn http_head_content_length_with(
    agent: &ureq::Agent,
    url: &str,
    allow_loopback: bool,
) -> Option<u64> {
    validate_remote_url(url, allow_loopback).ok()?;
    let response = agent
        .head(url)
        .header("User-Agent", concat!("atlink/", env!("CARGO_PKG_VERSION")))
        .call()
        .ok()?;
    if response.status().as_u16() != 200 {
        return None;
    }
    response
        .headers()
        .get("content-length")
        .and_then(|val| val.to_str().ok())
        .and_then(|val| val.trim().parse::<u64>().ok())
}

/// 优先以 `HEAD` 核验 CDN 上五个镜像包是否均已就位且字节数与签名清单一致；
/// 若 CDN 尚未镜像全部五包则无缝回退至 npmjs 探测。
pub fn probe_release_packages(
    cfg: &RemoteUpdateConfig,
    manifest: &VerifiedManifest,
) -> Result<BTreeMap<String, PackageBytes>> {
    if let Some(cdn_map) = probe_cdn_release_packages(cfg, manifest) {
        return Ok(cdn_map);
    }
    probe_npm_release_packages(cfg, &manifest.version)
}

fn probe_cdn_release_packages(
    cfg: &RemoteUpdateConfig,
    manifest: &VerifiedManifest,
) -> Option<BTreeMap<String, PackageBytes>> {
    let urls: Vec<_> = manifest
        .packages
        .iter()
        .map(|pkg| {
            let url = cdn_tarball_url(&cfg.manifest_url, &manifest.version, &pkg.file)?;
            Some((pkg.name.as_str(), pkg.size, url))
        })
        .collect::<Option<Vec<_>>>()?;
    // 复用单个 ureq::Agent 连接池并并发探测五个镜像包，避免多次串行 TLS 握手。
    let agent = build_http_agent(HTTP_JSON_TIMEOUT_SECS);
    let results: Vec<Option<String>> = std::thread::scope(|scope| {
        let handles: Vec<_> = urls
            .iter()
            .map(|(name, expected_size, url)| {
                let agent = &agent;
                let allow_loopback = cfg.allow_loopback;
                scope.spawn(move || {
                    let len = http_head_content_length_with(agent, url, allow_loopback)?;
                    (len == *expected_size).then(|| (*name).to_string())
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().ok().flatten())
            .collect()
    });
    let mut out = BTreeMap::new();
    for item in results {
        let name = item?;
        out.insert(
            name,
            PackageBytes {
                status: "published".into(),
                bytes: Vec::new(),
                reported_digest: None,
            },
        );
    }
    (out.len() == RELEASE_PACKAGES.len()).then_some(out)
}

/// 并发核验 npmjs 上五个公开包是否已全部可见，不信任同源返回的 digest。
pub fn probe_npm_release_packages(
    cfg: &RemoteUpdateConfig,
    version: &str,
) -> Result<BTreeMap<String, PackageBytes>> {
    let agent = build_http_agent(HTTP_JSON_TIMEOUT_SECS);
    let results: Vec<Result<(String, PackageBytes)>> = std::thread::scope(|scope| {
        let handles: Vec<_> = RELEASE_PACKAGES
            .iter()
            .map(|name| {
                let agent = &agent;
                let url = npm_package_version_url(&cfg.registry_url, name, version);
                let allow_loopback = cfg.allow_loopback;
                scope.spawn(move || {
                    probe_single_npm_package(agent, name, &url, version, allow_loopback)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| {
                h.join().unwrap_or_else(|_| {
                    Err(UpdateError::new(
                        "network-interrupt",
                        "查询 npmjs 包状态异常",
                    ))
                })
            })
            .collect()
    });
    let mut out = BTreeMap::new();
    for res in results {
        let (name, pkg) = res?;
        out.insert(name, pkg);
    }
    Ok(out)
}

fn probe_single_npm_package(
    agent: &ureq::Agent,
    name: &str,
    url: &str,
    version: &str,
    allow_loopback: bool,
) -> Result<(String, PackageBytes)> {
    let (status, bytes) = http_get_bounded_with(agent, url, allow_loopback, MAX_JSON_BYTES)?;
    if status == 404 {
        return Ok((
            name.into(),
            PackageBytes {
                status: "missing".into(),
                bytes: Vec::new(),
                reported_digest: None,
            },
        ));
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
    Ok((
        name.into(),
        PackageBytes {
            status: if published { "published" } else { "missing" }.into(),
            bytes: Vec::new(),
            reported_digest: None,
        },
    ))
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
        if let Some(cdn_url) =
            cdn_tarball_url(&self.config.manifest_url, &package.version, &package.file)
            && let Ok((200, bytes)) = http_get_bounded(
                &cdn_url,
                self.config.allow_loopback,
                MAX_PACKAGE_BYTES,
                HTTP_TARBALL_TIMEOUT_SECS,
            )
            && bytes.len() as u64 == package.size
        {
            return Ok(bytes);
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
    use super::{
        HttpPackageSource, RemoteUpdateConfig, cdn_tarball_url, npm_package_version_url,
        npm_tarball_url, probe_release_packages, validate_remote_url,
    };
    use crate::update::download::PackageSource;
    use crate::update::inject::FaultInject;
    use crate::update::manifest::{SignedPackage, VerifiedManifest, tarball_filename};
    use crate::update::platform::RELEASE_PACKAGES;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    #[test]
    fn cdn_tarball_url_derives_versioned_path_and_rejects_traversal() {
        assert_eq!(
            cdn_tarball_url(
                "https://cdn.artec.net/atlink/latest.json",
                "0.3.3",
                "artec-atlink-darwin-arm64-0.3.3.tgz"
            )
            .as_deref(),
            Some("https://cdn.artec.net/atlink/v0.3.3/artec-atlink-darwin-arm64-0.3.3.tgz")
        );
        assert_eq!(
            cdn_tarball_url(
                "https://cdn.artec.net/atlink/v0.3.3/latest.json",
                "0.3.3",
                "artec-atlink-win32-x64-0.3.3.tgz"
            )
            .as_deref(),
            Some("https://cdn.artec.net/atlink/v0.3.3/artec-atlink-win32-x64-0.3.3.tgz")
        );
        assert_eq!(
            cdn_tarball_url(
                "http://127.0.0.1:9999/latest.json",
                "0.3.3",
                "artec-atlink-linux-x64-0.3.3.tgz"
            )
            .as_deref(),
            Some("http://127.0.0.1:9999/v0.3.3/artec-atlink-linux-x64-0.3.3.tgz")
        );
        assert!(
            cdn_tarball_url(
                "https://cdn.artec.net/atlink/latest.json",
                "0.3.3",
                "../evil.tgz"
            )
            .is_none()
        );
    }

    #[test]
    fn http_source_and_probe_prefer_cdn_and_fallback_to_npm() {
        let payload = b"signed-tarball-payload-0.3.3".to_vec();
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock cdn");
        let addr = listener.local_addr().unwrap();
        let payload_srv = payload.clone();
        // 处理 5 次 HEAD（CDN 探针）+ 1 次 GET（CDN 下载）+ 1 次 GET（404 触发回退 npmjs）+ 1 次 GET（npmjs 下载）= 8 个请求。
        let handle = thread::spawn(move || {
            for _ in 0..8 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut buf = [0u8; 2048];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let mut parts = first_line.split_whitespace();
                let method = parts.next().unwrap_or("");
                let path = parts.next().unwrap_or("");
                if method == "HEAD" && path.starts_with("/atlink/v0.3.3/") {
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        payload_srv.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                } else if method == "GET"
                    && matches!(
                        path,
                        "/atlink/v0.3.3/artec-atlink-darwin-arm64-0.3.3.tgz"
                            | "/@artec/atlink-linux-x64/-/atlink-linux-x64-0.3.3.tgz"
                    )
                {
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        payload_srv.len()
                    );
                    let _ = stream.write_all(header.as_bytes());
                    let _ = stream.write_all(&payload_srv);
                } else {
                    let _ = stream.write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                }
            }
        });

        let cfg = RemoteUpdateConfig {
            manifest_url: format!("http://{addr}/atlink/latest.json"),
            registry_url: format!("http://{addr}"),
            allow_loopback: true,
        };
        let manifest = VerifiedManifest {
            raw: serde_json::json!({}),
            version: "0.3.3".into(),
            sequence: 4,
            min_launcher_version: "0.2.1".into(),
            storage_min: 1,
            storage_max: 1,
            release_notes: String::new(),
            packages: RELEASE_PACKAGES
                .iter()
                .map(|name| SignedPackage {
                    name: (*name).into(),
                    version: "0.3.3".into(),
                    role: if *name == "@artec/atlink" {
                        "launcher"
                    } else {
                        "platform"
                    }
                    .into(),
                    platform: None,
                    arch: None,
                    size: payload.len() as u64,
                    digest_hex: "0".repeat(64),
                    file: tarball_filename(name, "0.3.3"),
                })
                .collect(),
            yanked: Vec::new(),
            revoked: Vec::new(),
            revoked_key_ids: Vec::new(),
            key_id: "ed25519:test".into(),
        };

        let probed = probe_release_packages(&cfg, &manifest).expect("cdn probe");
        assert_eq!(probed.len(), 5);
        assert!(probed.values().all(|item| item.status == "published"));

        let source = HttpPackageSource {
            config: cfg,
            fault: FaultInject::None,
        };
        // darwin-arm64 直接命中 CDN
        let from_cdn = source.fetch(&manifest.packages[0]).expect("cdn fetch");
        assert_eq!(from_cdn, payload);
        // linux-x64 在 CDN 404 时自动回退 npmjs
        let from_npm = source.fetch(&manifest.packages[2]).expect("npm fallback");
        assert_eq!(from_npm, payload);
        handle.join().unwrap();
    }

    #[test]
    fn npm_urls_match_real_npmjs_scoped_layout() {
        assert_eq!(
            npm_package_version_url(
                "https://registry.npmjs.org/",
                "@artec/atlink-darwin-arm64",
                "0.3.3"
            ),
            "https://registry.npmjs.org/@artec/atlink-darwin-arm64/0.3.3"
        );
        assert_eq!(
            npm_tarball_url(
                "https://registry.npmjs.org/",
                "@artec/atlink-darwin-arm64",
                "0.3.3"
            ),
            "https://registry.npmjs.org/@artec/atlink-darwin-arm64/-/atlink-darwin-arm64-0.3.3.tgz"
        );
        assert_eq!(
            npm_tarball_url("https://registry.npmjs.org", "@artec/atlink", "0.3.3"),
            "https://registry.npmjs.org/@artec/atlink/-/atlink-0.3.3.tgz"
        );
    }

    #[test]
    fn concurrent_probe_runs_in_parallel_and_falls_back_to_npm_on_cdn_404() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::{Duration, Instant};

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind slow mock");
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let cdn_ok = Arc::new(AtomicBool::new(true));
        let cdn_ok_srv = Arc::clone(&cdn_ok);
        listener.set_nonblocking(true).unwrap();

        let server = thread::spawn(move || {
            let mut workers = Vec::new();
            while !stop_srv.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let cdn_ok = Arc::clone(&cdn_ok_srv);
                        workers.push(thread::spawn(move || {
                            let mut buf = [0u8; 2048];
                            let n = stream.read(&mut buf).unwrap_or(0);
                            let req = String::from_utf8_lossy(&buf[..n]);
                            let first = req.lines().next().unwrap_or("");
                            let mut parts = first.split_whitespace();
                            let method = parts.next().unwrap_or("");
                            let path = parts.next().unwrap_or("");
                            thread::sleep(Duration::from_millis(120));
                            if method == "HEAD" && path.starts_with("/atlink/v0.5.1/") {
                                let resp = if cdn_ok.load(Ordering::Acquire) {
                                    "HTTP/1.1 200 OK\r\nContent-Length: 42\r\nConnection: close\r\n\r\n"
                                } else {
                                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                };
                                let _ = stream.write_all(resp.as_bytes());
                            } else if method == "GET" && path.starts_with("/@artec/") {
                                let body = r#"{"version":"0.5.1","dist":{"tarball":"http://127.0.0.1/pkg.tgz"}}"#;
                                let resp = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                    body.len(),
                                    body
                                );
                                let _ = stream.write_all(resp.as_bytes());
                            }
                        }));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
            for w in workers {
                let _ = w.join();
            }
        });

        let cfg = RemoteUpdateConfig {
            manifest_url: format!("http://{addr}/atlink/latest.json"),
            registry_url: format!("http://{addr}"),
            allow_loopback: true,
        };
        let manifest = VerifiedManifest {
            raw: serde_json::json!({}),
            version: "0.5.1".into(),
            sequence: 10,
            min_launcher_version: "0.2.1".into(),
            storage_min: 1,
            storage_max: 1,
            release_notes: String::new(),
            packages: RELEASE_PACKAGES
                .iter()
                .map(|name| SignedPackage {
                    name: (*name).into(),
                    version: "0.5.1".into(),
                    role: if *name == "@artec/atlink" {
                        "launcher"
                    } else {
                        "platform"
                    }
                    .into(),
                    platform: None,
                    arch: None,
                    size: 42,
                    digest_hex: "0".repeat(64),
                    file: tarball_filename(name, "0.5.1"),
                })
                .collect(),
            yanked: Vec::new(),
            revoked: Vec::new(),
            revoked_key_ids: Vec::new(),
            key_id: "ed25519:test".into(),
        };

        let t0 = Instant::now();
        let cdn_res = probe_release_packages(&cfg, &manifest).expect("parallel cdn probe");
        let cdn_elapsed = t0.elapsed();
        assert_eq!(cdn_res.len(), 5);
        assert!(cdn_res.values().all(|item| item.status == "published"));
        assert!(
            cdn_elapsed < Duration::from_millis(450),
            "CDN 五包探测应并发执行，实际耗时 {cdn_elapsed:?}"
        );

        cdn_ok.store(false, Ordering::Release);
        let t1 = Instant::now();
        let npm_res = probe_release_packages(&cfg, &manifest).expect("parallel npm fallback");
        let npm_elapsed = t1.elapsed();
        assert_eq!(npm_res.len(), 5);
        assert!(npm_res.values().all(|item| item.status == "published"));
        assert!(
            npm_elapsed < Duration::from_millis(550),
            "CDN 404 回退 npmjs 五包探测应并发执行，实际耗时 {npm_elapsed:?}"
        );

        stop.store(true, Ordering::Release);
        server.join().unwrap();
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
