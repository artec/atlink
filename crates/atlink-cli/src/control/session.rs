//! 管理会话：短时配对、过期、CSRF。凭据只走 Cookie 或 Authorization，不进 URL。

use super::{ControlError, Result, now_ms, random_token};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

pub const SESSION_COOKIE: &str = "atlink_mgmt";
pub const CSRF_HEADER: &str = "X-ATLink-CSRF";
pub const REVISION_HEADER: &str = "X-ATLink-Revision";
pub const OPERATION_HEADER: &str = "X-ATLink-Operation-Id";
pub const SESSION_TTL_MS: u64 = 30 * 60 * 1000;
pub const PAIRING_TTL_MS: u64 = 60 * 1000;

#[derive(Debug, Clone)]
pub struct SessionRecord {
    pub token: String,
    pub csrf: String,
    pub expires_at_ms: u64,
}

#[derive(Debug, Clone)]
struct PairingRecord {
    token: String,
    expires_at_ms: u64,
}

#[derive(Debug, Default)]
struct SessionInner {
    pairing: Option<PairingRecord>,
    sessions: HashMap<String, SessionRecord>,
}

#[derive(Clone)]
pub struct ManagementAuth {
    inner: Arc<Mutex<SessionInner>>,
    clock: Arc<dyn Fn() -> u64 + Send + Sync>,
}

pub fn new_management_auth() -> ManagementAuth {
    ManagementAuth {
        inner: Arc::new(Mutex::new(SessionInner::default())),
        clock: Arc::new(now_ms),
    }
}

impl ManagementAuth {
    pub fn with_clock(clock: Arc<dyn Fn() -> u64 + Send + Sync>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(SessionInner::default())),
            clock,
        }
    }

    pub fn now(&self) -> u64 {
        (self.clock)()
    }

    /// 由已验证本机入口发起短时配对。令牌只走 IPC 或 URL fragment，不得进入 HTTP 请求行。
    pub fn begin_pairing(&self) -> Result<String> {
        let token = random_token()?;
        let mut inner = self.inner.lock().expect("session store");
        inner.pairing = Some(PairingRecord {
            token: token.clone(),
            expires_at_ms: self.now().saturating_add(PAIRING_TTL_MS),
        });
        Ok(token)
    }

    pub fn claim_pairing_token(&self, presented: &str) -> Result<SessionRecord> {
        let mut inner = self.inner.lock().expect("session store");
        let pairing = inner
            .pairing
            .as_ref()
            .ok_or_else(|| ControlError::new("pairing_required", "没有待领取的配对"))?;
        if self.now() > pairing.expires_at_ms {
            inner.pairing = None;
            return Err(ControlError::new("pairing_expired", "配对已过期"));
        }
        if pairing.token != presented {
            return Err(ControlError::new("pairing_mismatch", "配对令牌不匹配"));
        }
        inner.pairing = None;
        self.insert_session_locked(&mut inner)
    }

    fn insert_session_locked(&self, inner: &mut SessionInner) -> Result<SessionRecord> {
        let record = SessionRecord {
            token: random_token()?,
            csrf: random_token()?,
            expires_at_ms: self.now().saturating_add(SESSION_TTL_MS),
        };
        inner.sessions.insert(record.token.clone(), record.clone());
        Ok(record)
    }

    pub fn lookup(&self, token: &str) -> Result<SessionRecord> {
        let mut inner = self.inner.lock().expect("session store");
        self.purge_locked(&mut inner);
        inner
            .sessions
            .get(token)
            .cloned()
            .ok_or_else(|| ControlError::new("unauthorized", "管理会话无效或已过期"))
    }

    pub fn expire_all(&self) {
        let mut inner = self.inner.lock().expect("session store");
        inner.sessions.clear();
        inner.pairing = None;
    }

    pub fn restart_clear(&self) {
        self.expire_all();
    }

    fn purge_locked(&self, inner: &mut SessionInner) {
        let now = self.now();
        inner.sessions.retain(|_, s| s.expires_at_ms > now);
        if inner
            .pairing
            .as_ref()
            .is_some_and(|p| p.expires_at_ms <= now)
        {
            inner.pairing = None;
        }
    }
}

pub fn cookie_header(session: &SessionRecord) -> String {
    format!(
        "{SESSION_COOKIE}={}; HttpOnly; SameSite=Strict; Path=/; Max-Age={}",
        session.token,
        SESSION_TTL_MS / 1000
    )
}

pub fn parse_cookie<'a>(header: &'a str, name: &str) -> Option<&'a str> {
    header.split(';').find_map(|part| {
        let (k, v) = part.trim().split_once('=')?;
        (k == name).then_some(v)
    })
}

pub fn bearer_token(header: &str) -> Option<&str> {
    header
        .strip_prefix("Bearer ")
        .or_else(|| header.strip_prefix("bearer "))
        .map(str::trim)
        .filter(|v| !v.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[test]
    fn expired_session_is_rejected() {
        let now = Arc::new(AtomicU64::new(1_000));
        let clock = {
            let now = Arc::clone(&now);
            Arc::new(move || now.load(Ordering::SeqCst)) as Arc<dyn Fn() -> u64 + Send + Sync>
        };
        let auth = ManagementAuth::with_clock(clock);
        let pairing = auth.begin_pairing().unwrap();
        let session = auth.claim_pairing_token(&pairing).unwrap();
        assert!(auth.lookup(&session.token).is_ok());
        now.store(1_000 + SESSION_TTL_MS + 1, Ordering::SeqCst);
        let err = auth.lookup(&session.token).unwrap_err();
        assert_eq!(err.code, "unauthorized");
    }

    #[test]
    fn pairing_token_is_one_time() {
        let auth = new_management_auth();
        let pairing = auth.begin_pairing().unwrap();
        assert!(auth.claim_pairing_token(&pairing).is_ok());
        let err = auth.claim_pairing_token(&pairing).unwrap_err();
        assert_eq!(err.code, "pairing_required");
    }
}
