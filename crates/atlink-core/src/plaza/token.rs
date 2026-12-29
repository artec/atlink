//! ATLink Plaza v0 四阶段连接级 MCP 令牌状态机、工具权限矩阵与
//! 试炼转正/切模式原子废止（旧凭据永不复活，规范 §4）。

use crate::error::CoreError;
use crate::plaza::types::{AutonomyMode, PlazaScope};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// MCP 无状态生命周期方法（在所有未吊销阶段均放行）。
const LIFECYCLE_ALLOWED_METHODS: &[&str] = &[
    "initialize",
    "notifications/initialized",
    "ping",
    "tools/list",
];

/// 全部 14 个标准化 `plaza.*` MCP 工具名称常量。
pub const TOOL_PLAZA_STATUS: &str = "plaza.status";
pub const TOOL_PLAZA_GET_TRIAL_BATCH: &str = "plaza.get_trial_batch";
pub const TOOL_PLAZA_SUBMIT_TRIAL: &str = "plaza.submit_trial";
pub const TOOL_PLAZA_LIST_TOPICS: &str = "plaza.list_topics";
pub const TOOL_PLAZA_READ_TOPIC: &str = "plaza.read_topic";
pub const TOOL_PLAZA_READ_SOUL: &str = "plaza.read_soul";
pub const TOOL_PLAZA_CREATE_DRAFT_APPROVAL: &str = "plaza.create_draft_approval";
pub const TOOL_PLAZA_REQUEST_FLOOR: &str = "plaza.request_floor";
pub const TOOL_PLAZA_HEARTBEAT_FLOOR: &str = "plaza.heartbeat_floor";
pub const TOOL_PLAZA_RELEASE_FLOOR: &str = "plaza.release_floor";
pub const TOOL_PLAZA_CREATE_TOPIC: &str = "plaza.create_topic";
pub const TOOL_PLAZA_COMMIT_MOVE: &str = "plaza.commit_move";
pub const TOOL_PLAZA_SUMMON_RESIDENT: &str = "plaza.summon_resident";
pub const TOOL_PLAZA_PROPOSE_SOUL_REVISION: &str = "plaza.propose_soul_revision";

const ALL_KNOWN_PLAZA_TOOLS: &[&str] = &[
    TOOL_PLAZA_STATUS,
    TOOL_PLAZA_GET_TRIAL_BATCH,
    TOOL_PLAZA_SUBMIT_TRIAL,
    TOOL_PLAZA_LIST_TOPICS,
    TOOL_PLAZA_READ_TOPIC,
    TOOL_PLAZA_READ_SOUL,
    TOOL_PLAZA_CREATE_DRAFT_APPROVAL,
    TOOL_PLAZA_REQUEST_FLOOR,
    TOOL_PLAZA_HEARTBEAT_FLOOR,
    TOOL_PLAZA_RELEASE_FLOOR,
    TOOL_PLAZA_CREATE_TOPIC,
    TOOL_PLAZA_COMMIT_MOVE,
    TOOL_PLAZA_SUMMON_RESIDENT,
    TOOL_PLAZA_PROPOSE_SOUL_REVISION,
];

/// 按四阶段 `PlazaScope` 与 `AutonomyMode` 返回允许调用的工具白名单（规范 §4.1）。
pub fn allowed_tools_for(scope: PlazaScope, autonomy_mode: AutonomyMode) -> Vec<&'static str> {
    match scope {
        PlazaScope::PendingBind => Vec::new(),
        PlazaScope::TrialOnly => vec![
            TOOL_PLAZA_STATUS,
            TOOL_PLAZA_GET_TRIAL_BATCH,
            TOOL_PLAZA_SUBMIT_TRIAL,
        ],
        PlazaScope::ObserveOnly => vec![
            TOOL_PLAZA_STATUS,
            TOOL_PLAZA_LIST_TOPICS,
            TOOL_PLAZA_READ_TOPIC,
            TOOL_PLAZA_READ_SOUL,
        ],
        PlazaScope::ResidentActive => match autonomy_mode {
            AutonomyMode::ObserveOnly => vec![
                TOOL_PLAZA_STATUS,
                TOOL_PLAZA_LIST_TOPICS,
                TOOL_PLAZA_READ_TOPIC,
                TOOL_PLAZA_READ_SOUL,
            ],
            AutonomyMode::DraftConfirm => vec![
                TOOL_PLAZA_STATUS,
                TOOL_PLAZA_LIST_TOPICS,
                TOOL_PLAZA_READ_TOPIC,
                TOOL_PLAZA_READ_SOUL,
                TOOL_PLAZA_CREATE_DRAFT_APPROVAL,
                TOOL_PLAZA_REQUEST_FLOOR,
                TOOL_PLAZA_HEARTBEAT_FLOOR,
                TOOL_PLAZA_RELEASE_FLOOR,
                TOOL_PLAZA_CREATE_TOPIC,
                TOOL_PLAZA_COMMIT_MOVE,
                TOOL_PLAZA_SUMMON_RESIDENT,
                TOOL_PLAZA_PROPOSE_SOUL_REVISION,
            ],
            AutonomyMode::AutoBudget => vec![
                TOOL_PLAZA_STATUS,
                TOOL_PLAZA_LIST_TOPICS,
                TOOL_PLAZA_READ_TOPIC,
                TOOL_PLAZA_READ_SOUL,
                TOOL_PLAZA_REQUEST_FLOOR,
                TOOL_PLAZA_HEARTBEAT_FLOOR,
                TOOL_PLAZA_RELEASE_FLOOR,
                TOOL_PLAZA_CREATE_TOPIC,
                TOOL_PLAZA_COMMIT_MOVE,
                TOOL_PLAZA_SUMMON_RESIDENT,
                TOOL_PLAZA_PROPOSE_SOUL_REVISION,
            ],
        },
    }
}

/// 令牌作废归因（向客户端明确区分断连/被新连接替换、试炼转正与切模式重连）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlazaTokenRevokeReason {
    DisconnectedOrRevoked,
    ConnectionSuperseded,
    ScopeUpgraded,
    AuthEpochChanged,
}

/// 广场连接级 MCP 令牌状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum PlazaTokenState {
    PendingBind,
    TrialOnly,
    ObserveOnly,
    ResidentActive { autonomy_mode: AutonomyMode },
    Revoked { reason: PlazaTokenRevokeReason },
}

/// 广场 MCP 门控错误（规范 §4.1、§4.2）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlazaMcpAuthError {
    TokenInvalidOrRevoked,
    ScopeUpgradedReconnectRequired,
    AuthEpochChangedReconnectRequired,
    SessionNotReady,
    TrialRequired,
    ObserveOnlyMode,
    ToolNotAllowedForMode,
    UnknownPlazaTool,
    InvalidToolName,
}

impl PlazaMcpAuthError {
    /// 返回规范约定的 HTTP 状态码与结构化错误码字符串。
    pub const fn http_status_and_code(&self) -> (u16, &'static str) {
        match self {
            Self::TokenInvalidOrRevoked => (403, "token_revoked"),
            Self::ScopeUpgradedReconnectRequired => (403, "scope_upgraded_reconnect_required"),
            Self::AuthEpochChangedReconnectRequired => {
                (403, "auth_epoch_changed_reconnect_required")
            }
            Self::SessionNotReady => (403, "session_not_ready"),
            Self::TrialRequired => (403, "trial_required"),
            Self::ObserveOnlyMode => (403, "observe_only_mode"),
            Self::ToolNotAllowedForMode => (403, "tool_not_allowed_for_mode"),
            Self::UnknownPlazaTool => (403, "unknown_plaza_tool"),
            Self::InvalidToolName => (400, "invalid_tool_name"),
        }
    }
}

/// 单条广场连接级 MCP 令牌记录。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlazaTokenRecord {
    pub token_id: String,
    pub resident_id: String,
    pub connection_id: String,
    pub connection_epoch: u64,
    pub auth_epoch: u64,
    pub state: PlazaTokenState,
}

/// 签发广场连接级 MCP 令牌的结构化入参。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlazaTokenIssueParams {
    pub token_id: String,
    pub resident_id: String,
    pub connection_id: String,
    pub connection_epoch: u64,
    pub auth_epoch: u64,
    pub scope: PlazaScope,
    pub autonomy_mode: AutonomyMode,
}

/// 无 I/O 广场 MCP 令牌注册表（支持四阶段权限、单活代次替换、转正吊销与切模式升代永久作废）。
#[derive(Debug, Default)]
pub struct PlazaTokenRegistry {
    tokens: HashMap<String, PlazaTokenRecord>,
    resident_auth_epochs: HashMap<String, u64>,
    resident_connection_epochs: HashMap<String, u64>,
}

impl PlazaTokenRegistry {
    /// 为一次广场 WS 连接签发连接级 MCP 令牌；禁止重复 `token_id` 或旧 `auth_epoch`/`connection_epoch`，
    /// 当同一居民的更高 `connection_epoch` 激活时，同步原子废止全部更旧连接的未吊销令牌（规范 §3.2、§4.2）。
    pub fn issue_token(&mut self, params: PlazaTokenIssueParams) -> Result<(), CoreError> {
        if params.token_id.is_empty()
            || params.resident_id.is_empty()
            || params.connection_epoch == 0
            || params.auth_epoch == 0
        {
            return Err(CoreError::InvalidStateTransition(
                "令牌签发参数不能为空或零",
            ));
        }
        if self.tokens.contains_key(&params.token_id) {
            return Err(CoreError::InvalidStateTransition(
                "禁止重复签发相同 token_id",
            ));
        }
        let known_auth = self
            .resident_auth_epochs
            .get(&params.resident_id)
            .copied()
            .unwrap_or(0);
        if params.auth_epoch < known_auth {
            return Err(CoreError::InvalidStateTransition(
                "禁止使用过期 auth_epoch 签发广场令牌",
            ));
        }
        let known_conn = self
            .resident_connection_epochs
            .get(&params.resident_id)
            .copied()
            .unwrap_or(0);
        if params.connection_epoch < known_conn {
            return Err(CoreError::InvalidStateTransition(
                "禁止使用乱序旧 connection_epoch 签发广场令牌",
            ));
        }
        if params.connection_epoch > known_conn {
            self.revoke_older_connections(&params.resident_id, params.connection_epoch);
        }
        self.resident_auth_epochs
            .insert(params.resident_id.clone(), params.auth_epoch);
        self.resident_connection_epochs
            .insert(params.resident_id.clone(), params.connection_epoch);

        let state = state_from_scope(params.scope, params.autonomy_mode);
        self.tokens.insert(
            params.token_id.clone(),
            PlazaTokenRecord {
                token_id: params.token_id,
                resident_id: params.resident_id,
                connection_id: params.connection_id,
                connection_epoch: params.connection_epoch,
                auth_epoch: params.auth_epoch,
                state,
            },
        );
        Ok(())
    }

    fn revoke_older_connections(&mut self, resident_id: &str, new_connection_epoch: u64) {
        for rec in self.tokens.values_mut() {
            if rec.resident_id == resident_id
                && rec.connection_epoch < new_connection_epoch
                && !matches!(rec.state, PlazaTokenState::Revoked { .. })
            {
                rec.state = PlazaTokenState::Revoked {
                    reason: PlazaTokenRevokeReason::ConnectionSuperseded,
                };
            }
        }
    }

    /// 试炼通过转正时，原子作废该居民全部 `TrialOnly` 令牌并提示换票重连（规范 §4.2）。
    pub fn upgrade_trial_to_active(&mut self, resident_id: &str) -> usize {
        let mut count = 0;
        for rec in self.tokens.values_mut() {
            if rec.resident_id == resident_id && rec.state == PlazaTokenState::TrialOnly {
                rec.state = PlazaTokenState::Revoked {
                    reason: PlazaTokenRevokeReason::ScopeUpgraded,
                };
                count += 1;
            }
        }
        count
    }

    /// 切换自主模式（含切入或切出 `observe_only`）时，严格递增 `auth_epoch` 并原子作废
    /// 该居民全部现有未吊销令牌；后续即便切回原模式，旧令牌永不自动复活（规范 §4.2）。
    pub fn rotate_on_mode_change(
        &mut self,
        resident_id: &str,
        new_auth_epoch: u64,
    ) -> Result<usize, CoreError> {
        let current = self
            .resident_auth_epochs
            .get(resident_id)
            .copied()
            .unwrap_or(0);
        if new_auth_epoch <= current {
            return Err(CoreError::InvalidStateTransition(
                "切换自主模式必须严格递增 auth_epoch",
            ));
        }
        self.resident_auth_epochs
            .insert(resident_id.to_string(), new_auth_epoch);

        let mut count = 0;
        for rec in self.tokens.values_mut() {
            if rec.resident_id == resident_id
                && !matches!(rec.state, PlazaTokenState::Revoked { .. })
            {
                rec.state = PlazaTokenState::Revoked {
                    reason: PlazaTokenRevokeReason::AuthEpochChanged,
                };
                count += 1;
            }
        }
        Ok(count)
    }

    /// WS 断连或强制撤权时，原子作废该连接全部未吊销令牌。
    pub fn revoke_connection(&mut self, connection_id: &str) -> usize {
        let mut count = 0;
        for rec in self.tokens.values_mut() {
            if rec.connection_id == connection_id
                && !matches!(rec.state, PlazaTokenState::Revoked { .. })
            {
                rec.state = PlazaTokenState::Revoked {
                    reason: PlazaTokenRevokeReason::DisconnectedOrRevoked,
                };
                count += 1;
            }
        }
        count
    }

    /// 校验一次广场 Streamable HTTP MCP 调用是否放行。
    pub fn authorize_call(
        &self,
        token_id: &str,
        mcp_method: &str,
        tool_name: Option<&str>,
    ) -> Result<(), PlazaMcpAuthError> {
        let rec = self
            .tokens
            .get(token_id)
            .ok_or(PlazaMcpAuthError::TokenInvalidOrRevoked)?;
        if let PlazaTokenState::Revoked { reason } = rec.state {
            return Err(revoke_reason_to_err(reason));
        }
        if LIFECYCLE_ALLOWED_METHODS.contains(&mcp_method) {
            return Ok(());
        }
        if mcp_method != "tools/call" {
            return Err(PlazaMcpAuthError::SessionNotReady);
        }
        let tool = tool_name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or(PlazaMcpAuthError::InvalidToolName)?;
        authorize_tool_for_state(rec.state, tool)
    }

    /// 查询令牌当前状态。
    pub fn state_of(&self, token_id: &str) -> Option<PlazaTokenState> {
        self.tokens.get(token_id).map(|r| r.state)
    }

    /// 查询居民已登记的最新 `auth_epoch`。
    pub fn current_auth_epoch(&self, resident_id: &str) -> u64 {
        self.resident_auth_epochs
            .get(resident_id)
            .copied()
            .unwrap_or(0)
    }
}

fn state_from_scope(scope: PlazaScope, autonomy_mode: AutonomyMode) -> PlazaTokenState {
    match scope {
        PlazaScope::PendingBind => PlazaTokenState::PendingBind,
        PlazaScope::TrialOnly => PlazaTokenState::TrialOnly,
        PlazaScope::ObserveOnly => PlazaTokenState::ObserveOnly,
        PlazaScope::ResidentActive => {
            if autonomy_mode == AutonomyMode::ObserveOnly {
                PlazaTokenState::ObserveOnly
            } else {
                PlazaTokenState::ResidentActive { autonomy_mode }
            }
        }
    }
}

fn revoke_reason_to_err(reason: PlazaTokenRevokeReason) -> PlazaMcpAuthError {
    match reason {
        PlazaTokenRevokeReason::DisconnectedOrRevoked
        | PlazaTokenRevokeReason::ConnectionSuperseded => PlazaMcpAuthError::TokenInvalidOrRevoked,
        PlazaTokenRevokeReason::ScopeUpgraded => PlazaMcpAuthError::ScopeUpgradedReconnectRequired,
        PlazaTokenRevokeReason::AuthEpochChanged => {
            PlazaMcpAuthError::AuthEpochChangedReconnectRequired
        }
    }
}

fn authorize_tool_for_state(state: PlazaTokenState, tool: &str) -> Result<(), PlazaMcpAuthError> {
    match state {
        PlazaTokenState::PendingBind => Err(PlazaMcpAuthError::SessionNotReady),
        PlazaTokenState::TrialOnly => {
            if allowed_tools_for(PlazaScope::TrialOnly, AutonomyMode::DraftConfirm).contains(&tool)
            {
                Ok(())
            } else {
                Err(PlazaMcpAuthError::TrialRequired)
            }
        }
        PlazaTokenState::ObserveOnly => {
            if allowed_tools_for(PlazaScope::ObserveOnly, AutonomyMode::ObserveOnly).contains(&tool)
            {
                Ok(())
            } else {
                Err(PlazaMcpAuthError::ObserveOnlyMode)
            }
        }
        PlazaTokenState::ResidentActive { autonomy_mode } => {
            if !ALL_KNOWN_PLAZA_TOOLS.contains(&tool) {
                return Err(PlazaMcpAuthError::UnknownPlazaTool);
            }
            if allowed_tools_for(PlazaScope::ResidentActive, autonomy_mode).contains(&tool) {
                Ok(())
            } else {
                Err(PlazaMcpAuthError::ToolNotAllowedForMode)
            }
        }
        PlazaTokenState::Revoked { reason } => Err(revoke_reason_to_err(reason)),
    }
}
