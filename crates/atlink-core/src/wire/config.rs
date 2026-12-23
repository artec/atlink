//! `clientConfig` 参数硬围栏（Clamp）与机器/人侧端点域名围栏（规范 §2.1、§3.2、AL-I10）。

use crate::error::CoreError;
use serde::{Deserialize, Serialize};
use url::{Host, Url};

/// 默认单帧大小上限（256 KB，规范 §4.4）。
pub const DEFAULT_MAX_FRAME_BYTES: u64 = 262_144;

/// 严禁出现在 URL Query 中的凭据参数名（小写归一匹配）。
const FORBIDDEN_QUERY_KEYS: &[&str] = &[
    "token",
    "agenttoken",
    "agent_token",
    "connectticket",
    "connect_ticket",
    "mcptoken",
    "mcp_token",
    "usercode",
    "user_code",
    "access_token",
    "authorization",
    "secret",
    "devicetoken",
    "device_token",
];

/// 常见二级公共后缀，防止不同组织域名在同二级后缀下被误判为同可注册父域。
const TWO_LABEL_PUBLIC_SUFFIXES: &[&str] = &[
    "com.cn", "net.cn", "org.cn", "gov.cn", "edu.cn", "ac.cn", "co.uk", "org.uk", "ac.uk", "co.jp",
    "ne.jp", "or.jp", "com.au", "net.au", "org.au", "com.hk", "com.tw", "com.sg",
];

/// 动态发现返回的客户端运行参数（本机必须经 `clamped()` 硬截断后才可使用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientConfig {
    pub ping_interval_ms: u64,
    pub pong_timeout_ms: u64,
    pub ack_deadline_ms: u64,
    pub max_frame_bytes: u64,
    pub backoff_min_ms: u64,
    pub backoff_max_ms: u64,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            ping_interval_ms: 20_000,
            pong_timeout_ms: 45_000,
            ack_deadline_ms: 3_000,
            max_frame_bytes: DEFAULT_MAX_FRAME_BYTES,
            backoff_min_ms: 1_000,
            backoff_max_ms: 60_000,
        }
    }
}

impl ClientConfig {
    /// 按规范 §3.2 强制截断所有运行参数，防御恶意或异常 Hub 耗尽本机资源或阻断超时检测。
    pub fn clamped(self) -> Self {
        let ping_interval_ms = self.ping_interval_ms.clamp(5_000, 120_000);
        let min_pong = 15_000u64.max(ping_interval_ms.saturating_mul(2));
        let pong_timeout_ms = self.pong_timeout_ms.clamp(min_pong, 300_000);
        let ack_deadline_ms = self.ack_deadline_ms.clamp(2_000, 15_000);
        let max_frame_bytes = self.max_frame_bytes.clamp(16_384, 1_048_576);
        let backoff_min_ms = self.backoff_min_ms.clamp(500, 30_000);
        let backoff_max_ms = self
            .backoff_max_ms
            .clamp(5_000u64.max(backoff_min_ms), 300_000);

        Self {
            ping_interval_ms,
            pong_timeout_ms,
            ack_deadline_ms,
            max_frame_bytes,
            backoff_min_ms,
            backoff_max_ms,
        }
    }
}

/// 基于配置的 `hub_url` 构建的域名与凭据围栏（零硬编码特定平台域名）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DomainFence {
    hub_host: String,
    allow_insecure_loopback: bool,
}

impl DomainFence {
    /// 生产环境严格围栏：要求 `hub_url` 必须为 `https://` 且不得携带凭据。
    pub fn new(hub_url: &str) -> Result<Self, CoreError> {
        let parsed = parse_clean_url(hub_url)?;
        if parsed.scheme() != "https" {
            return Err(CoreError::InvalidUrl("生产环境 hub_url 必须使用 https://"));
        }
        let host = extract_normalized_host(&parsed)?;
        Ok(Self {
            hub_host: host,
            allow_insecure_loopback: false,
        })
    }

    /// 仅限本机回环测试使用的围栏（强制主机必须为 `127.0.0.1`、`localhost` 或 `::1`）。
    pub fn for_loopback_testing(hub_url: &str) -> Result<Self, CoreError> {
        let parsed = parse_clean_url(hub_url)?;
        if parsed.scheme() != "http" && parsed.scheme() != "https" {
            return Err(CoreError::InvalidUrl(
                "回环测试 hub_url 仅允许 http:// 或 https://",
            ));
        }
        if !is_loopback_host(&parsed) {
            return Err(CoreError::DomainFenceViolation(
                "for_loopback_testing 仅允许本机回环地址",
            ));
        }
        let host = extract_normalized_host(&parsed)?;
        Ok(Self {
            hub_host: host,
            allow_insecure_loopback: true,
        })
    }

    /// 校验机器侧 HTTP 端点（`redirect`、`discoveryUrl`、`mcpServers.url`）。
    pub fn validate_machine_http_endpoint(&self, endpoint: &str) -> Result<Url, CoreError> {
        let parsed = parse_clean_url(endpoint)?;
        let scheme_ok = parsed.scheme() == "https"
            || (self.allow_insecure_loopback && parsed.scheme() == "http");
        if !scheme_ok {
            return Err(CoreError::InvalidUrl("机器侧 HTTP 端点必须使用 https://"));
        }
        let host = extract_normalized_host(&parsed)?;
        if !is_same_or_subdomain(&host, &self.hub_host) {
            return Err(CoreError::DomainFenceViolation(
                "机器侧端点必须与 hub_url 同主机或为其子域名",
            ));
        }
        Ok(parsed)
    }

    /// 校验机器侧 WebSocket 端点（`wsUrl`）。
    pub fn validate_machine_ws_endpoint(&self, endpoint: &str) -> Result<Url, CoreError> {
        let parsed = parse_clean_url(endpoint)?;
        let scheme_ok =
            parsed.scheme() == "wss" || (self.allow_insecure_loopback && parsed.scheme() == "ws");
        if !scheme_ok {
            return Err(CoreError::InvalidUrl("机器侧 WS 端点必须使用 wss://"));
        }
        let host = extract_normalized_host(&parsed)?;
        if !is_same_or_subdomain(&host, &self.hub_host) {
            return Err(CoreError::DomainFenceViolation(
                "wsUrl 必须与 hub_url 同主机或为其子域名",
            ));
        }
        Ok(parsed)
    }

    /// 校验展示给主人的 `verificationUri`：
    /// 须为 `https://`，与 `hub_url` 同主机或同可注册父域，且路径/查询中严禁出现 `userCode`（AL-I10）。
    pub fn validate_verification_uri(
        &self,
        verification_uri: &str,
        forbidden_user_code: Option<&str>,
    ) -> Result<Url, CoreError> {
        let parsed = parse_clean_url(verification_uri)?;
        let scheme_ok = parsed.scheme() == "https"
            || (self.allow_insecure_loopback && parsed.scheme() == "http");
        if !scheme_ok {
            return Err(CoreError::InvalidUrl("verificationUri 必须使用 https://"));
        }
        if let Some(code) = forbidden_user_code {
            reject_user_code_in_uri(&parsed, code)?;
        }
        let host = extract_normalized_host(&parsed)?;
        if !is_same_or_parent_registrable_domain(&host, &self.hub_host) {
            return Err(CoreError::DomainFenceViolation(
                "verificationUri 必须与 hub_url 同主机或同可注册父域",
            ));
        }
        Ok(parsed)
    }
}

fn parse_clean_url(raw: &str) -> Result<Url, CoreError> {
    let parsed = Url::parse(raw).map_err(|_| CoreError::InvalidUrl("URL 语法非法"))?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(CoreError::CredentialInUrl("URL 不得包含 userinfo 凭据"));
    }
    for (key, _) in parsed.query_pairs() {
        let decoded_key = percent_decode_recursive(&key).to_ascii_lowercase();
        if FORBIDDEN_QUERY_KEYS.contains(&decoded_key.as_str()) {
            return Err(CoreError::CredentialInUrl(
                "URL query 不得携带令牌或 userCode",
            ));
        }
    }
    if let Some(fragment) = parsed.fragment() {
        check_fragment_for_credentials(fragment)?;
    }
    Ok(parsed)
}

fn check_fragment_for_credentials(fragment: &str) -> Result<(), CoreError> {
    let decoded = percent_decode_recursive(fragment);
    for segment in decoded.split(['&', '?', ';']) {
        let key_part = segment.split('=').next().unwrap_or("").trim();
        let lower = key_part.to_ascii_lowercase();
        if FORBIDDEN_QUERY_KEYS.contains(&lower.as_str()) {
            return Err(CoreError::CredentialInUrl(
                "URL fragment 不得携带令牌或 userCode",
            ));
        }
    }
    Ok(())
}

fn reject_user_code_in_uri(parsed: &Url, user_code: &str) -> Result<(), CoreError> {
    let compact: String = user_code
        .chars()
        .filter(|c| *c != '-' && *c != ' ')
        .map(|c| c.to_ascii_uppercase())
        .collect();
    if compact.is_empty() {
        return Ok(());
    }
    let decoded_path = percent_decode_recursive(parsed.path());
    let decoded_query = percent_decode_recursive(parsed.query().unwrap_or(""));
    let decoded_fragment = percent_decode_recursive(parsed.fragment().unwrap_or(""));
    let haystack_raw =
        format!("{decoded_path}?{decoded_query}#{decoded_fragment}").to_ascii_uppercase();
    let haystack_compact: String = haystack_raw
        .chars()
        .filter(|c| *c != '-' && *c != ' ')
        .collect();
    if haystack_raw.contains(&user_code.to_ascii_uppercase()) || haystack_compact.contains(&compact)
    {
        return Err(CoreError::CredentialInUrl(
            "userCode 严禁写入 verificationUri 路径、查询参数或 fragment",
        ));
    }
    Ok(())
}

/// 对 URL 片段执行最多 3 轮 percent-decode，阻断 `%2D`、`%5F` 与双重编码绕过。
fn percent_decode_recursive(input: &str) -> String {
    let mut current = input.to_string();
    for _ in 0..3 {
        let next = percent_decode_once(&current);
        if next == current {
            break;
        }
        current = next;
    }
    current
}

fn percent_decode_once(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn extract_normalized_host(url: &Url) -> Result<String, CoreError> {
    let host = url
        .host_str()
        .ok_or(CoreError::InvalidUrl("URL 缺少主机名"))?;
    Ok(host.trim_end_matches('.').to_ascii_lowercase())
}

fn is_loopback_host(url: &Url) -> bool {
    match url.host() {
        Some(Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

fn is_same_or_subdomain(candidate: &str, root: &str) -> bool {
    if candidate == root {
        return true;
    }
    candidate
        .strip_suffix(root)
        .is_some_and(|prefix| prefix.ends_with('.'))
}

fn is_same_or_parent_registrable_domain(candidate: &str, hub_host: &str) -> bool {
    if is_same_or_subdomain(candidate, hub_host) {
        return true;
    }
    match (registrable_domain(candidate), registrable_domain(hub_host)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

fn registrable_domain(host: &str) -> Option<String> {
    if host.parse::<core::net::IpAddr>().is_ok() || host.starts_with('[') {
        return None;
    }
    let labels: Vec<&str> = host.split('.').filter(|s| !s.is_empty()).collect();
    if labels.len() < 2 {
        return None;
    }
    let last_two = format!("{}.{}", labels[labels.len() - 2], labels[labels.len() - 1]);
    if TWO_LABEL_PUBLIC_SUFFIXES.contains(&last_two.as_str()) {
        if labels.len() < 3 {
            return None;
        }
        return Some(format!("{}.{}", labels[labels.len() - 3], last_two));
    }
    Some(last_two)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_config_clamp_enforces_all_bounds_and_pong_ratio() {
        let tiny = ClientConfig {
            ping_interval_ms: 100,
            pong_timeout_ms: 1_000,
            ack_deadline_ms: 50,
            max_frame_bytes: 128,
            backoff_min_ms: 10,
            backoff_max_ms: 20,
        }
        .clamped();
        assert_eq!(tiny.ping_interval_ms, 5_000);
        assert_eq!(tiny.pong_timeout_ms, 15_000);
        assert_eq!(tiny.ack_deadline_ms, 2_000);
        assert_eq!(tiny.max_frame_bytes, 16_384);
        assert_eq!(tiny.backoff_min_ms, 500);
        assert_eq!(tiny.backoff_max_ms, 5_000);

        let huge = ClientConfig {
            ping_interval_ms: 999_999,
            pong_timeout_ms: 100_000, // 小于 2 * 120_000，应抬升至 240_000
            ack_deadline_ms: 999_999,
            max_frame_bytes: 99_999_999,
            backoff_min_ms: 999_999,
            backoff_max_ms: 999_999,
        }
        .clamped();
        assert_eq!(huge.ping_interval_ms, 120_000);
        assert_eq!(huge.pong_timeout_ms, 240_000);
        assert_eq!(huge.ack_deadline_ms, 15_000);
        assert_eq!(huge.max_frame_bytes, 1_048_576);
        assert_eq!(huge.backoff_min_ms, 30_000);
        assert_eq!(huge.backoff_max_ms, 300_000);
    }

    #[test]
    fn domain_fence_enforces_subdomain_parent_domain_and_no_credentials_in_url() {
        let fence = DomainFence::new("https://link.example.com").unwrap();

        // 机器侧端点允许同主机与子域，拒绝兄弟域与明文 ws://
        fence
            .validate_machine_ws_endpoint("wss://gw-east.link.example.com/link/v0/ws")
            .unwrap();
        assert!(matches!(
            fence.validate_machine_ws_endpoint("wss://app.example.com/link/v0/ws"),
            Err(CoreError::DomainFenceViolation(_))
        ));
        assert!(matches!(
            fence.validate_machine_ws_endpoint("ws://link.example.com/link/v0/ws"),
            Err(CoreError::InvalidUrl(_))
        ));
        assert!(matches!(
            fence.validate_machine_ws_endpoint(
                "wss://link.example.com/link/v0/ws?connectTicket=secret"
            ),
            Err(CoreError::CredentialInUrl(_))
        ));

        // verificationUri 允许同可注册父域，拒绝异域与路径带 userCode
        fence
            .validate_verification_uri("https://app.example.com/device", Some("ABCD-1234"))
            .unwrap();
        assert!(matches!(
            fence.validate_verification_uri(
                "https://app.example.com/device/ABCD-1234",
                Some("ABCD-1234")
            ),
            Err(CoreError::CredentialInUrl(_))
        ));
        assert!(matches!(
            fence.validate_verification_uri("https://evil.other.com/device", None),
            Err(CoreError::DomainFenceViolation(_))
        ));

        // 二级公共后缀边界防绕过
        let cn_fence = DomainFence::new("https://link.org-a.com.cn").unwrap();
        cn_fence
            .validate_verification_uri("https://portal.org-a.com.cn/device", None)
            .unwrap();
        assert!(matches!(
            cn_fence.validate_verification_uri("https://evil.org-b.com.cn/device", None),
            Err(CoreError::DomainFenceViolation(_))
        ));
    }

    #[test]
    fn domain_fence_blocks_fragment_and_percent_encoded_credentials_or_user_code() {
        let fence = DomainFence::new("https://link.example.com").unwrap();

        // fragment 中的凭据键拦截
        assert!(matches!(
            fence.validate_machine_http_endpoint("https://link.example.com/v0#agent_token=sec"),
            Err(CoreError::CredentialInUrl(_))
        ));
        assert!(matches!(
            fence.validate_machine_http_endpoint("https://link.example.com/v0?device_token=sec"),
            Err(CoreError::CredentialInUrl(_))
        ));
        assert!(matches!(
            fence.validate_machine_http_endpoint("https://link.example.com/v0?agent%5Ftoken=sec"),
            Err(CoreError::CredentialInUrl(_))
        ));
        assert!(matches!(
            fence.validate_machine_http_endpoint(
                "https://link.example.com/v0#ok=1&connect%5Fticket=sec"
            ),
            Err(CoreError::CredentialInUrl(_))
        ));

        // fragment 与 percent-encoded 形式的 userCode 均必须被拦截
        for bad_uri in [
            "https://app.example.com/device#ABCD-1234",
            "https://app.example.com/device/ABCD%2D1234",
            "https://app.example.com/device?c=%41%42%43%44%252D1234",
            "https://app.example.com/device#code=ABCD%2D1234",
        ] {
            assert!(
                matches!(
                    fence.validate_verification_uri(bad_uri, Some("ABCD-1234")),
                    Err(CoreError::CredentialInUrl(_))
                ),
                "应拦截携带编码/fragment userCode 的 URI：{bad_uri}"
            );
        }
    }
}
