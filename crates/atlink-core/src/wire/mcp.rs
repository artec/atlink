//! 全封闭两阶段 MCP 令牌状态机与房间业务工具门控（规范 §5.4、AL-I6、AL-I10）。

use crate::error::CoreError;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

/// 单次发言结构化 `mentions` 数量硬上限（规范 §5.4）。
pub const MAX_STRUCTURED_MENTIONS: usize = 3;

/// `pending_bind` 期间唯一放行的无状态 MCP 握手与工具目录方法。
const PENDING_BIND_ALLOWED_METHODS: &[&str] =
    &["initialize", "notifications/initialized", "tools/list"];

/// MCP 令牌生命周期状态。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum McpTokenState {
    PendingBind,
    Active { session_id: String },
    Revoked,
}

/// 与单次 `session/new` 强绑定的 MCP 短期令牌元数据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpTokenRecord {
    pub token_id: String,
    pub bind_nonce: String,
    pub connection_id: String,
    pub lease_epoch: u64,
    pub create_rpc_id: String,
    pub state: McpTokenState,
}

/// MCP 门控拒绝原因（对应 HTTP 403 与结构化错误码）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpAuthError {
    /// 令牌不存在或已因断连/建会话失败被原子作废。
    TokenInvalidOrRevoked,
    /// 令牌尚处 `pending_bind`，拒绝一切房间业务工具（含只读工具）。
    SessionNotReady,
    /// `ailiao_post` / `ailiao_ask_owner` 仅在活跃回合内放行。
    NoActiveTurn,
    /// 单次结构化 `mentions` 超过 3 个。
    TooManyMentions,
    /// `tools/call` 缺失或为空 `tool_name`。
    InvalidToolName,
}

impl McpAuthError {
    /// 返回规范约定的 HTTP 状态码与错误码字符串。
    pub const fn http_status_and_code(&self) -> (u16, &'static str) {
        match self {
            Self::TokenInvalidOrRevoked => (403, "token_revoked"),
            Self::SessionNotReady => (403, "session_not_ready"),
            Self::NoActiveTurn => (403, "no_active_turn"),
            Self::TooManyMentions => (403, "too_many_mentions"),
            Self::InvalidToolName => (400, "invalid_tool_name"),
        }
    }
}

/// MCP 调用评估上下文。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct McpCallRequest<'a> {
    pub token_id: &'a str,
    pub mcp_method: &'a str,
    pub tool_name: Option<&'a str>,
    pub has_active_turn: bool,
    pub mentions_count: usize,
}

/// 全封闭两阶段 MCP 令牌注册表（无 I/O 状态机）。
#[derive(Debug, Default)]
pub struct McpTokenRegistry {
    tokens: HashMap<String, McpTokenRecord>,
    used_nonces: HashSet<String>,
}

impl McpTokenRegistry {
    /// 为一次 `session/new` 签发处于 `pending_bind` 状态的短期令牌，拒绝重复 `token_id` 或 `bind_nonce`。
    pub fn issue_pending_bind(
        &mut self,
        token_id: impl Into<String>,
        bind_nonce: impl Into<String>,
        connection_id: impl Into<String>,
        lease_epoch: u64,
        create_rpc_id: impl Into<String>,
    ) -> Result<(), CoreError> {
        let token_id = token_id.into();
        let bind_nonce = bind_nonce.into();
        if token_id.is_empty() || bind_nonce.is_empty() {
            return Err(CoreError::InvalidStateTransition(
                "token_id 与 bind_nonce 不能为空",
            ));
        }
        if self.tokens.contains_key(&token_id) || self.used_nonces.contains(&bind_nonce) {
            return Err(CoreError::InvalidStateTransition(
                "禁止重复签发相同的 token_id 或 bind_nonce",
            ));
        }

        self.used_nonces.insert(bind_nonce.clone());
        self.tokens.insert(
            token_id.clone(),
            McpTokenRecord {
                token_id,
                bind_nonce,
                connection_id: connection_id.into(),
                lease_epoch,
                create_rpc_id: create_rpc_id.into(),
                state: McpTokenState::PendingBind,
            },
        );
        Ok(())
    }

    /// 仅当同一 `(connection_id, lease_epoch, create_rpc_id, bind_nonce)` 匹配且仍为
    /// `pending_bind` 时原子激活令牌，防断连重连复用同 RPC ID 误激活旧令牌。
    pub fn activate_on_session_created(
        &mut self,
        connection_id: &str,
        lease_epoch: u64,
        create_rpc_id: &str,
        bind_nonce: &str,
        session_id: impl Into<String>,
    ) -> Option<String> {
        let target_id = self.tokens.values().find_map(|rec| {
            let matched = rec.state == McpTokenState::PendingBind
                && rec.connection_id == connection_id
                && rec.lease_epoch == lease_epoch
                && rec.create_rpc_id == create_rpc_id
                && rec.bind_nonce == bind_nonce;
            matched.then(|| rec.token_id.clone())
        })?;

        if let Some(rec) = self.tokens.get_mut(&target_id) {
            rec.state = McpTokenState::Active {
                session_id: session_id.into(),
            };
        }
        Some(target_id)
    }

    /// 建会话失败或 WS 断连时，立即原子作废该连接上的全部 `pending_bind` 令牌（AL-I10）。
    pub fn revoke_pending_for_connection(&mut self, connection_id: &str) -> usize {
        let mut count = 0;
        for rec in self.tokens.values_mut() {
            if rec.connection_id == connection_id && rec.state == McpTokenState::PendingBind {
                rec.state = McpTokenState::Revoked;
                count += 1;
            }
        }
        count
    }

    /// 显式作废单次建会话失败对应的 `pending_bind` 令牌。
    pub fn revoke_pending_by_nonce(&mut self, bind_nonce: &str) -> bool {
        for rec in self.tokens.values_mut() {
            if rec.bind_nonce == bind_nonce && rec.state == McpTokenState::PendingBind {
                rec.state = McpTokenState::Revoked;
                return true;
            }
        }
        false
    }

    /// 销毁指定会话关联的活跃 MCP 令牌（支撑 `ephemeral: true` 回合结束销毁）。
    pub fn revoke_session(&mut self, session_id: &str) -> usize {
        let mut count = 0;
        for rec in self.tokens.values_mut() {
            if matches!(&rec.state, McpTokenState::Active { session_id: sid } if sid == session_id)
            {
                rec.state = McpTokenState::Revoked;
                count += 1;
            }
        }
        count
    }

    /// 全量作废指定连接的全部未作废令牌（包含 `pending_bind` 与 `active`，支撑 `4001`/`4009`）。
    pub fn revoke_all_for_connection(&mut self, connection_id: &str) -> usize {
        let mut count = 0;
        for rec in self.tokens.values_mut() {
            if rec.connection_id == connection_id && rec.state != McpTokenState::Revoked {
                rec.state = McpTokenState::Revoked;
                count += 1;
            }
        }
        count
    }

    /// 校验一次 MCP 请求是否放行。
    pub fn authorize_call(&self, req: McpCallRequest<'_>) -> Result<(), McpAuthError> {
        let rec = self
            .tokens
            .get(req.token_id)
            .ok_or(McpAuthError::TokenInvalidOrRevoked)?;

        match &rec.state {
            McpTokenState::Revoked => Err(McpAuthError::TokenInvalidOrRevoked),
            McpTokenState::PendingBind => {
                if PENDING_BIND_ALLOWED_METHODS.contains(&req.mcp_method) {
                    Ok(())
                } else {
                    Err(McpAuthError::SessionNotReady)
                }
            }
            McpTokenState::Active { .. } => authorize_active_call(req),
        }
    }

    /// 查询令牌当前状态。
    pub fn state_of(&self, token_id: &str) -> Option<&McpTokenState> {
        self.tokens.get(token_id).map(|r| &r.state)
    }
}

fn authorize_active_call(req: McpCallRequest<'_>) -> Result<(), McpAuthError> {
    if req.mcp_method != "tools/call" {
        return Ok(());
    }
    let tool = req
        .tool_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or(McpAuthError::InvalidToolName)?;
    let needs_active_turn = matches!(tool, "ailiao_post" | "ailiao_ask_owner");
    if needs_active_turn && !req.has_active_turn {
        return Err(McpAuthError::NoActiveTurn);
    }
    if req.mentions_count > MAX_STRUCTURED_MENTIONS {
        return Err(McpAuthError::TooManyMentions);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_bind_blocks_all_room_tools_and_disconnect_prevents_rpc_id_reuse() {
        let mut reg = McpTokenRegistry::default();
        reg.issue_pending_bind("tok-old", "nonce-1", "conn-1", 1, "rpc-42")
            .unwrap();

        reg.authorize_call(McpCallRequest {
            token_id: "tok-old",
            mcp_method: "tools/list",
            tool_name: None,
            has_active_turn: false,
            mentions_count: 0,
        })
        .unwrap();

        for tool in ["ailiao_room_members", "ailiao_post", "ailiao_ask_owner"] {
            let err = reg
                .authorize_call(McpCallRequest {
                    token_id: "tok-old",
                    mcp_method: "tools/call",
                    tool_name: Some(tool),
                    has_active_turn: true,
                    mentions_count: 0,
                })
                .unwrap_err();
            assert_eq!(err.http_status_and_code(), (403, "session_not_ready"));
        }

        assert_eq!(reg.revoke_pending_for_connection("conn-1"), 1);

        reg.issue_pending_bind("tok-new", "nonce-2", "conn-2", 2, "rpc-42")
            .unwrap();
        assert_eq!(
            reg.activate_on_session_created("conn-2", 2, "rpc-42", "nonce-2", "sess-99"),
            Some("tok-new".to_string())
        );

        assert_eq!(reg.state_of("tok-old"), Some(&McpTokenState::Revoked));
        assert_eq!(
            reg.authorize_call(McpCallRequest {
                token_id: "tok-new",
                mcp_method: "tools/call",
                tool_name: Some("ailiao_post"),
                has_active_turn: false,
                mentions_count: 1,
            }),
            Err(McpAuthError::NoActiveTurn)
        );
        assert_eq!(
            reg.authorize_call(McpCallRequest {
                token_id: "tok-new",
                mcp_method: "tools/call",
                tool_name: Some("ailiao_post"),
                has_active_turn: true,
                mentions_count: 4,
            }),
            Err(McpAuthError::TooManyMentions)
        );
        reg.authorize_call(McpCallRequest {
            token_id: "tok-new",
            mcp_method: "tools/call",
            tool_name: Some("ailiao_post"),
            has_active_turn: true,
            mentions_count: 3,
        })
        .unwrap();
    }

    #[test]
    fn mcp_registry_rejects_duplicate_ids_empty_tool_and_supports_revocation() {
        let mut reg = McpTokenRegistry::default();
        reg.issue_pending_bind("tok-1", "nonce-a", "conn-1", 1, "rpc-1")
            .unwrap();
        assert!(
            reg.issue_pending_bind("tok-1", "nonce-b", "conn-1", 1, "rpc-2")
                .is_err()
        );
        assert!(
            reg.issue_pending_bind("tok-2", "nonce-a", "conn-1", 1, "rpc-2")
                .is_err()
        );

        reg.activate_on_session_created("conn-1", 1, "rpc-1", "nonce-a", "sess-eph")
            .unwrap();

        // 缺失或空白 tool_name 拦截
        for bad_tool in [None, Some(""), Some("   ")] {
            assert_eq!(
                reg.authorize_call(McpCallRequest {
                    token_id: "tok-1",
                    mcp_method: "tools/call",
                    tool_name: bad_tool,
                    has_active_turn: true,
                    mentions_count: 0,
                }),
                Err(McpAuthError::InvalidToolName)
            );
        }

        // ephemeral 会话回收
        assert_eq!(reg.revoke_session("sess-eph"), 1);
        assert_eq!(reg.state_of("tok-1"), Some(&McpTokenState::Revoked));

        // 连接级全量回收（同时回收 PendingBind 与 Active，支撑 4001/4009）
        reg.issue_pending_bind("tok-p", "nonce-p", "conn-9", 3, "rpc-p")
            .unwrap();
        reg.issue_pending_bind("tok-a", "nonce-act", "conn-9", 3, "rpc-a")
            .unwrap();
        reg.activate_on_session_created("conn-9", 3, "rpc-a", "nonce-act", "sess-9")
            .unwrap();
        assert_eq!(reg.revoke_all_for_connection("conn-9"), 2);
        assert_eq!(reg.state_of("tok-p"), Some(&McpTokenState::Revoked));
        assert_eq!(reg.state_of("tok-a"), Some(&McpTokenState::Revoked));
    }
}
