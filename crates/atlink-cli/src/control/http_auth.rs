//! 常驻模式 HTTP 认证。未认证只放行静态入口和图标。

use super::ControlError;
use super::session::{CSRF_HEADER, ManagementAuth, SESSION_COOKIE, bearer_token, parse_cookie};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthDecision {
    AllowPublic,
    AllowSession { csrf: String },
    AllowPairing,
    Deny { status: u16, error: &'static str },
}

pub fn is_public_route(method: &str, path: &str) -> bool {
    method == "GET" && matches!(path, "/" | "/favicon.svg" | "/favicon.ico")
}

pub fn is_pairing_route(method: &str, path: &str) -> bool {
    method == "POST" && path == "/session"
}

pub fn is_sensitive_route(method: &str, path: &str) -> bool {
    if path == "/status" || path == "/dirs" || path == "/folder" || path == "/start" {
        return true;
    }
    if path == "/yes" || path == "/no" {
        return true;
    }
    path.starts_with("/agent/")
        || path.starts_with("/jobs/")
        || (method == "POST" && path == "/session")
}

pub fn header_value<'a>(req: &'a str, key: &str) -> Option<&'a str> {
    req.lines()
        .skip(1)
        .take_while(|s| !s.is_empty())
        .filter_map(|v| v.split_once(':'))
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v.trim())
}

pub fn host_matches(req: &str, addr: &str) -> bool {
    header_value(req, "Host") == Some(addr)
}

pub fn origin_matches(req: &str, addr: &str) -> bool {
    header_value(req, "Origin") == Some(format!("http://{addr}").as_str())
}

pub fn cross_site(req: &str) -> bool {
    matches!(header_value(req, "Sec-Fetch-Site"), Some("cross-site"))
}

pub fn authorize_resident(
    req: &str,
    method: &str,
    path: &str,
    addr: &str,
    auth: &ManagementAuth,
) -> AuthDecision {
    if !host_matches(req, addr) {
        return deny(403, "forbidden_host");
    }
    if cross_site(req) {
        return deny(403, "forbidden_cross_site");
    }
    if is_public_route(method, path) {
        return AuthDecision::AllowPublic;
    }
    if is_pairing_route(method, path) {
        return authorize_pairing(req, addr, auth);
    }
    authorize_session(req, method, addr, auth)
}

fn authorize_pairing(req: &str, addr: &str, auth: &ManagementAuth) -> AuthDecision {
    if !origin_matches(req, addr) && header_value(req, "Authorization").is_none() {
        return deny(403, "forbidden_origin");
    }
    if let Some(origin) = header_value(req, "Origin")
        && origin != format!("http://{addr}")
    {
        return deny(403, "forbidden_origin");
    }
    if pairing_secret(req).is_none() {
        return deny(401, "pairing_required");
    }
    let _ = auth;
    AuthDecision::AllowPairing
}

fn authorize_session(req: &str, method: &str, addr: &str, auth: &ManagementAuth) -> AuthDecision {
    if method != "GET" && method != "POST" {
        return deny(405, "method_not_allowed");
    }
    if method == "POST" && !origin_matches(req, addr) {
        return deny(403, "forbidden_origin");
    }
    if let Some(origin) = header_value(req, "Origin")
        && origin != format!("http://{addr}")
    {
        return deny(403, "forbidden_origin");
    }
    let Some(token) = presented_session(req) else {
        return deny(401, "unauthorized");
    };
    let session = match auth.lookup(token) {
        Ok(s) => s,
        Err(_) => return deny(401, "unauthorized"),
    };
    if method == "POST" {
        match header_value(req, CSRF_HEADER) {
            Some(csrf) if csrf == session.csrf => {}
            _ => return deny(403, "forbidden_csrf"),
        }
    }
    AuthDecision::AllowSession { csrf: session.csrf }
}

fn presented_session(req: &str) -> Option<&str> {
    if let Some(cookie) = header_value(req, "Cookie")
        && let Some(token) = parse_cookie(cookie, SESSION_COOKIE)
    {
        return Some(token);
    }
    header_value(req, "Authorization").and_then(bearer_token)
}

fn deny(status: u16, error: &'static str) -> AuthDecision {
    AuthDecision::Deny { status, error }
}

pub fn pairing_secret(req: &str) -> Option<&str> {
    header_value(req, "Authorization").and_then(bearer_token)
}

pub fn check_revision(req: &str, current: u64) -> std::result::Result<(), ControlError> {
    let Some(raw) = header_value(req, super::session::REVISION_HEADER) else {
        return Err(ControlError::new("revision_required", "写操作缺少预期修订"));
    };
    let expected: u64 = raw
        .parse()
        .map_err(|_| ControlError::new("invalid_revision", "修订号无法解析"))?;
    if expected != current {
        return Err(ControlError::new("revision_conflict", "配置修订已变化"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::session::new_management_auth;

    fn req(lines: &str) -> String {
        lines.replace('\n', "\r\n")
    }

    #[test]
    fn unauthenticated_status_is_denied() {
        let auth = new_management_auth();
        let raw = req("GET /status HTTP/1.1\nHost: 127.0.0.1:9527\n\n");
        let decision = authorize_resident(&raw, "GET", "/status", "127.0.0.1:9527", &auth);
        assert_eq!(
            decision,
            AuthDecision::Deny {
                status: 401,
                error: "unauthorized"
            }
        );
    }

    #[test]
    fn write_without_revision_header_is_rejected() {
        let raw = req("POST /yes HTTP/1.1\nHost: 127.0.0.1:9527\n\n");
        let err = check_revision(&raw, 1).unwrap_err();
        assert_eq!(err.code, "revision_required");
    }

    #[test]
    fn public_entry_and_icons_are_allowed() {
        let auth = new_management_auth();
        for path in ["/", "/favicon.svg", "/favicon.ico"] {
            let raw = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:9527\r\n\r\n");
            assert_eq!(
                authorize_resident(&raw, "GET", path, "127.0.0.1:9527", &auth),
                AuthDecision::AllowPublic
            );
        }
    }

    #[test]
    fn pairing_without_token_is_rejected() {
        let auth = new_management_auth();
        let raw =
            req("POST /session HTTP/1.1\nHost: 127.0.0.1:9527\nOrigin: http://127.0.0.1:9527\n\n");
        assert_eq!(
            authorize_resident(&raw, "POST", "/session", "127.0.0.1:9527", &auth),
            AuthDecision::Deny {
                status: 401,
                error: "pairing_required"
            }
        );
    }

    #[test]
    fn wrong_host_and_cross_site_are_forbidden() {
        let auth = new_management_auth();
        let bad_host = req("GET /status HTTP/1.1\nHost: evil.example\n\n");
        assert_eq!(
            authorize_resident(&bad_host, "GET", "/status", "127.0.0.1:9527", &auth),
            AuthDecision::Deny {
                status: 403,
                error: "forbidden_host"
            }
        );
        let cross = req("GET /dirs HTTP/1.1\nHost: 127.0.0.1:9527\nSec-Fetch-Site: cross-site\n\n");
        assert_eq!(
            authorize_resident(&cross, "GET", "/dirs", "127.0.0.1:9527", &auth),
            AuthDecision::Deny {
                status: 403,
                error: "forbidden_cross_site"
            }
        );
    }
}
