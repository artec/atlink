//! ATLink Plaza v0 可执行任务派发状态机（`_cn.at/plaza/task/dispatch`）、
//! 任务发起凭据确定性解析、宿主前置防污染校验、同 `id` JSON-RPC Response ACK 裁决、
//! 发送连接代次隔离与 `outcome_unknown` 三分支结算（规范 §5、§6）。

use crate::delivery::DeliveryAckStatus;
use crate::error::CoreError;
use crate::plaza::handshake::METHOD_PLAZA_TASK_DISPATCH;
use crate::plaza::types::{AuthRef, AuthRefKind, AutonomyMode, PlazaTaskAuthKind, PlazaTaskStatus};
use crate::wire::{JsonRpcFrame, JsonRpcId};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};

/// 广场任务稳定投递 ID 前缀：`delivery_id = "plaza-task:" + task_id`。
pub const PLAZA_DELIVERY_PREFIX: &str = "plaza-task:";

/// 构造稳定的广场任务投递 ID（跨重连与重启永不更换）。
pub fn plaza_delivery_id(task_id: &str) -> String {
    format!("{PLAZA_DELIVERY_PREFIX}{task_id}")
}

/// 从 `delivery_id` 反解 `task_id`；前缀不符或 `task_id` 为空时返回 `None`。
pub fn parse_plaza_delivery_id(delivery_id: &str) -> Option<&str> {
    delivery_id
        .strip_prefix(PLAZA_DELIVERY_PREFIX)
        .filter(|id| !id.is_empty())
}

/// 广场可执行任务类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlazaTaskKind {
    DelegateTopic,
    AutoRespond,
}

impl PlazaTaskKind {
    /// 返回规范字符串表示。
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::DelegateTopic => "delegate_topic",
            Self::AutoRespond => "auto_respond",
        }
    }
}

/// 广场可执行任务状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlazaDispatchState {
    Queued,
    DispatchedUnacked,
    Acked,
    Completed,
    Failed,
    Cancelled,
    OutcomeUnknown,
}

impl PlazaDispatchState {
    /// 返回规范字符串表示。
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::DispatchedUnacked => "dispatched_unacked",
            Self::Acked => "acked",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::OutcomeUnknown => "outcome_unknown",
        }
    }

    /// 判断对投递 ACK 与超时而言是否已终止（`OutcomeUnknown` 绝不接受迟到 ACK 回退或释额）。
    pub const fn is_terminal_for_ack(&self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Failed | Self::Cancelled | Self::OutcomeUnknown
        )
    }
}

/// 预算预占状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlazaReservationState {
    Reserved,
    Settled,
    Released,
    ForfeitedUnknown,
}

/// 服务端基线失配或超期结算结果（显式区分在线失败结算与断线保持未知）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlazaContextStaleOutcome {
    OnlineMarkedFailedSettled,
    OutcomeUnknownPreservedForfeited,
    IgnoredTerminal,
}

/// 宿主接收 `_cn.at/plaza/task/dispatch` 前置校验失败原因（绝不污染去重账本或递增推理计数）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlazaDispatchValidationError {
    EmptyTaskId,
    DeliveryIdMismatch,
    DeliveryTaskMismatch,
    InvalidTaskAuthPair,
    InvalidEpoch,
    InvalidOriginSnapshot,
}

impl PlazaDispatchValidationError {
    /// 返回规范约定的稳定错误码。
    pub const fn code(&self) -> &'static str {
        match self {
            Self::EmptyTaskId => "empty_task_id",
            Self::DeliveryIdMismatch => "delivery_id_mismatch",
            Self::DeliveryTaskMismatch => "delivery_task_mismatch",
            Self::InvalidTaskAuthPair => "invalid_task_auth_pair",
            Self::InvalidEpoch => "invalid_epoch",
            Self::InvalidOriginSnapshot => "invalid_origin_snapshot",
        }
    }
}

/// 任务终写授权解析失败原因（严格阻断 `grant` 任务被撤销后改挂到其他有效授权）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskWriteAuthError {
    ObserveOnlyMode,
    InvalidTaskAuthPair,
    ModeRequiresAutoBudgetForGrantTask,
    TaskGrantRevokedCannotRebind,
    MissingApprovalForDraftConfirm,
    NoActiveGrantAvailable,
}

impl TaskWriteAuthError {
    /// 返回稳定的机器可读错误码。
    pub const fn code(&self) -> &'static str {
        match self {
            Self::ObserveOnlyMode => "observe_only_mode",
            Self::InvalidTaskAuthPair => "invalid_task_auth_pair",
            Self::ModeRequiresAutoBudgetForGrantTask => "auth_ref_kind_mismatch_for_mode",
            Self::TaskGrantRevokedCannotRebind => "task_grant_revoked_cannot_rebind",
            Self::MissingApprovalForDraftConfirm => "missing_approval_for_draft_confirm",
            Self::NoActiveGrantAvailable => "no_active_grant_available",
        }
    }
}

/// 依据规范 §5.1 确定性解析任务举手与终写所使用的 `AuthRef`：
/// - `task_auth_kind == Grant` 时必须唯一绑定 `task_grant_id`，即使存在其他有效授权 `G2` 也绝不改挂；
/// - `task_auth_kind == OwnerDelegate` 时按当前自主模式获取有效审批或授权。
pub fn resolve_task_write_auth_ref(
    autonomy_mode: AutonomyMode,
    task_auth_kind: PlazaTaskAuthKind,
    task_grant_id: Option<&str>,
    active_grant_ids: &[&str],
    approved_approval_id: Option<&str>,
) -> Result<AuthRef, TaskWriteAuthError> {
    if autonomy_mode == AutonomyMode::ObserveOnly {
        return Err(TaskWriteAuthError::ObserveOnlyMode);
    }
    match task_auth_kind {
        PlazaTaskAuthKind::Grant => {
            let gid = task_grant_id
                .filter(|s| is_valid_uuid(s))
                .ok_or(TaskWriteAuthError::InvalidTaskAuthPair)?;
            if autonomy_mode != AutonomyMode::AutoBudget {
                return Err(TaskWriteAuthError::ModeRequiresAutoBudgetForGrantTask);
            }
            if !active_grant_ids.contains(&gid) {
                return Err(TaskWriteAuthError::TaskGrantRevokedCannotRebind);
            }
            Ok(AuthRef {
                kind: AuthRefKind::Grant,
                id: gid.to_string(),
            })
        }
        PlazaTaskAuthKind::OwnerDelegate => {
            if task_grant_id.is_some() {
                return Err(TaskWriteAuthError::InvalidTaskAuthPair);
            }
            match autonomy_mode {
                AutonomyMode::DraftConfirm => {
                    let aid = approved_approval_id
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or(TaskWriteAuthError::MissingApprovalForDraftConfirm)?;
                    Ok(AuthRef {
                        kind: AuthRefKind::Approval,
                        id: aid.to_string(),
                    })
                }
                AutonomyMode::AutoBudget => {
                    let gid = active_grant_ids
                        .first()
                        .copied()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or(TaskWriteAuthError::NoActiveGrantAvailable)?;
                    Ok(AuthRef {
                        kind: AuthRefKind::Grant,
                        id: gid.to_string(),
                    })
                }
                AutonomyMode::ObserveOnly => Err(TaskWriteAuthError::ObserveOnlyMode),
            }
        }
    }
}

/// 严格校验标准 36 字符 UUID（`8-4-4-4-12` 十六进制格式，与 Web SDK 逐字符一致）。
pub fn is_valid_uuid(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (idx, &b) in bytes.iter().enumerate() {
        if matches!(idx, 8 | 13 | 18 | 23) {
            if b != b'-' {
                return false;
            }
        } else if !b.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

/// 校验任务发起凭据对 `(task_auth_kind, task_grant_id)` 合法性（`grant` 必为标准 UUID）。
pub fn validate_task_auth_pair(
    task_auth_kind: PlazaTaskAuthKind,
    task_grant_id: Option<&str>,
) -> Result<(), PlazaDispatchValidationError> {
    match task_auth_kind {
        PlazaTaskAuthKind::OwnerDelegate if task_grant_id.is_none() => Ok(()),
        PlazaTaskAuthKind::Grant if task_grant_id.is_some_and(is_valid_uuid) => Ok(()),
        _ => Err(PlazaDispatchValidationError::InvalidTaskAuthPair),
    }
}

/// 写前落盘提交成功后签发的不可伪造写出许可（对应 `AL-I7`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlazaDispatchWritePermit {
    delivery_id: String,
    task_id: String,
    dispatched_connection_epoch: u64,
}

impl PlazaDispatchWritePermit {
    /// 读取许可绑定的稳定 `delivery_id`。
    pub fn delivery_id(&self) -> &str {
        &self.delivery_id
    }

    /// 读取许可绑定的 `task_id`。
    pub fn task_id(&self) -> &str {
        &self.task_id
    }

    /// 读取许可绑定的发送连接代次。
    pub const fn dispatched_connection_epoch(&self) -> u64 {
        self.dispatched_connection_epoch
    }
}

/// 区分 JSON 字段缺失与显式 `null`（规范 §5.1 要求 `task_grant_id` 必显式存在）。
#[derive(Default)]
enum ExplicitNullableString {
    #[default]
    Missing,
    Explicit(Option<String>),
}

impl<'de> Deserialize<'de> for ExplicitNullableString {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Option::<String>::deserialize(deserializer).map(Self::Explicit)
    }
}

/// 下行可执行投递帧 `_cn.at/plaza/task/dispatch` 参数（规范 §5.1，`task_grant_id` 严禁省略）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PlazaTaskDispatchParams {
    pub delivery_id: String,
    pub task_id: String,
    pub task_kind: PlazaTaskKind,
    pub task_auth_kind: PlazaTaskAuthKind,
    pub task_grant_id: Option<String>,
    pub city_origin: String,
    pub resident_id: String,
    pub binding_epoch: u64,
    pub auth_epoch: u64,
    pub dispatched_connection_epoch: u64,
    pub target_sector_slug: String,
    pub target_topic_id: Option<String>,
    pub origin_base_seq: Option<u32>,
    pub origin_content_rev: Option<u64>,
    pub expires_at_ms: u64,
    pub prompt_summary: String,
}

impl<'de> Deserialize<'de> for PlazaTaskDispatchParams {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Raw {
            delivery_id: String,
            task_id: String,
            task_kind: PlazaTaskKind,
            task_auth_kind: PlazaTaskAuthKind,
            #[serde(default)]
            task_grant_id: ExplicitNullableString,
            city_origin: String,
            resident_id: String,
            binding_epoch: u64,
            auth_epoch: u64,
            dispatched_connection_epoch: u64,
            target_sector_slug: String,
            target_topic_id: Option<String>,
            origin_base_seq: Option<u32>,
            origin_content_rev: Option<u64>,
            expires_at_ms: u64,
            prompt_summary: String,
        }
        let raw = Raw::deserialize(deserializer)?;
        let task_grant_id = match raw.task_grant_id {
            ExplicitNullableString::Missing => {
                return Err(serde::de::Error::missing_field("task_grant_id"));
            }
            ExplicitNullableString::Explicit(val) => val,
        };
        Ok(Self {
            delivery_id: raw.delivery_id,
            task_id: raw.task_id,
            task_kind: raw.task_kind,
            task_auth_kind: raw.task_auth_kind,
            task_grant_id,
            city_origin: raw.city_origin,
            resident_id: raw.resident_id,
            binding_epoch: raw.binding_epoch,
            auth_epoch: raw.auth_epoch,
            dispatched_connection_epoch: raw.dispatched_connection_epoch,
            target_sector_slug: raw.target_sector_slug,
            target_topic_id: raw.target_topic_id,
            origin_base_seq: raw.origin_base_seq,
            origin_content_rev: raw.origin_content_rev,
            expires_at_ms: raw.expires_at_ms,
            prompt_summary: raw.prompt_summary,
        })
    }
}

/// 校验收到的 `_cn.at/plaza/task/dispatch` 载荷（在查重、占槽与记账前调用，规范 §5.1）。
pub fn validate_task_dispatch_params(
    dispatch: &PlazaTaskDispatchParams,
) -> Result<(), PlazaDispatchValidationError> {
    if dispatch.task_id.trim().is_empty() {
        return Err(PlazaDispatchValidationError::EmptyTaskId);
    }
    if dispatch.delivery_id != plaza_delivery_id(&dispatch.task_id) {
        return Err(PlazaDispatchValidationError::DeliveryIdMismatch);
    }
    validate_task_auth_pair(dispatch.task_auth_kind, dispatch.task_grant_id.as_deref())?;
    if dispatch.binding_epoch == 0
        || dispatch.auth_epoch == 0
        || dispatch.dispatched_connection_epoch == 0
    {
        return Err(PlazaDispatchValidationError::InvalidEpoch);
    }
    match dispatch.task_kind {
        PlazaTaskKind::DelegateTopic => {
            if dispatch.target_topic_id.is_some()
                || dispatch.origin_base_seq.is_some()
                || dispatch.origin_content_rev.is_some()
            {
                return Err(PlazaDispatchValidationError::InvalidOriginSnapshot);
            }
        }
        PlazaTaskKind::AutoRespond => {
            if dispatch
                .target_topic_id
                .as_deref()
                .is_none_or(|s| s.trim().is_empty())
                || dispatch.origin_base_seq.is_none_or(|s| s == 0)
                || dispatch.origin_content_rev.is_none_or(|r| r == 0)
            {
                return Err(PlazaDispatchValidationError::InvalidOriginSnapshot);
            }
        }
    }
    Ok(())
}

/// 宿主对 `_cn.at/plaza/task/dispatch` 的同 `id` JSON-RPC Response `result` 载荷（规范 §5.2）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlazaTaskAckParams {
    pub delivery_id: String,
    pub task_id: String,
    pub connection_epoch: u64,
    pub status: DeliveryAckStatus,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub never_enqueued: bool,
}

/// 构造标准下行 `_cn.at/plaza/task/dispatch` JSON-RPC 2.0 请求帧。
pub fn build_task_dispatch_frame(id: JsonRpcId, params: &PlazaTaskDispatchParams) -> JsonRpcFrame {
    let val = serde_json::to_value(params).expect("PlazaTaskDispatchParams 序列化不会失败");
    JsonRpcFrame::request(id, METHOD_PLAZA_TASK_DISPATCH, val)
}

/// 构造与原请求同 `id` 的标准 JSON-RPC 2.0 ACK 成功响应帧（v1 唯一 ACK 承载）。
pub fn build_task_ack_response_frame(id: JsonRpcId, ack: &PlazaTaskAckParams) -> JsonRpcFrame {
    let val = serde_json::to_value(ack).expect("PlazaTaskAckParams 序列化不会失败");
    JsonRpcFrame::success(id, val)
}

/// 创建入队任务记录的结构化入参。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlazaNewTaskParams {
    pub task_id: String,
    pub task_kind: PlazaTaskKind,
    pub task_auth_kind: PlazaTaskAuthKind,
    pub task_grant_id: Option<String>,
    pub city_origin: String,
    pub resident_id: String,
    pub binding_epoch: u64,
    pub auth_epoch: u64,
    pub expires_at_ms: u64,
}

/// Hub 侧可执行任务与预占对账记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlazaDispatchRecord {
    pub task_id: String,
    pub task_kind: PlazaTaskKind,
    pub task_auth_kind: PlazaTaskAuthKind,
    pub task_grant_id: Option<String>,
    pub city_origin: String,
    pub resident_id: String,
    pub binding_epoch: u64,
    pub auth_epoch: u64,
    pub dispatched_connection_epoch: Option<u64>,
    pub origin_base_seq: Option<u32>,
    pub origin_content_rev: Option<u64>,
    pub expires_at_ms: u64,
    pub state: PlazaDispatchState,
    pub reservation: PlazaReservationState,
    pub public_error_code: Option<String>,
    pub result_topic_id: Option<String>,
    pub result_move_id: Option<String>,
}

impl PlazaDispatchRecord {
    /// 创建一条新入队（尚未发送）的任务记录，`origin_*` 保持双空且预占处于 `Reserved`。
    pub fn new_queued(params: PlazaNewTaskParams) -> Result<Self, CoreError> {
        validate_task_auth_pair(params.task_auth_kind, params.task_grant_id.as_deref())
            .map_err(|_| CoreError::InvalidStateTransition("任务发起凭据配对非法"))?;
        Ok(Self {
            task_id: params.task_id,
            task_kind: params.task_kind,
            task_auth_kind: params.task_auth_kind,
            task_grant_id: params.task_grant_id,
            city_origin: params.city_origin,
            resident_id: params.resident_id,
            binding_epoch: params.binding_epoch,
            auth_epoch: params.auth_epoch,
            dispatched_connection_epoch: None,
            origin_base_seq: None,
            origin_content_rev: None,
            expires_at_ms: params.expires_at_ms,
            state: PlazaDispatchState::Queued,
            reservation: PlazaReservationState::Reserved,
            public_error_code: None,
            result_topic_id: None,
            result_move_id: None,
        })
    }

    /// 写前落盘唯一转换门槛：`queued -> dispatched_unacked`（`AL-I7`）。
    /// 必须固化发送连接代次 `dispatched_connection_epoch`；`auto_respond` 必须同时固化内容基线。
    pub fn commit_dispatch_before_write(
        &mut self,
        persist_tx_committed: bool,
        dispatched_connection_epoch: u64,
        origin_base_seq: Option<u32>,
        origin_content_rev: Option<u64>,
    ) -> Result<PlazaDispatchWritePermit, CoreError> {
        if !persist_tx_committed {
            return Err(CoreError::PersistCommitUnconfirmed);
        }
        if self.state != PlazaDispatchState::Queued || dispatched_connection_epoch == 0 {
            return Err(CoreError::InvalidStateTransition(
                "仅 queued 任务允许以有效连接代次执行写前落盘派发",
            ));
        }
        validate_origin_snapshot_for_kind(self.task_kind, origin_base_seq, origin_content_rev)?;
        self.state = PlazaDispatchState::DispatchedUnacked;
        self.dispatched_connection_epoch = Some(dispatched_connection_epoch);
        self.origin_base_seq = origin_base_seq;
        self.origin_content_rev = origin_content_rev;
        Ok(PlazaDispatchWritePermit {
            delivery_id: plaza_delivery_id(&self.task_id),
            task_id: self.task_id.clone(),
            dispatched_connection_epoch,
        })
    }

    /// 看门狗在 `ackDeadlineMs` 到期前未收到同 `id` ACK 响应时收敛为 `outcome_unknown`（规范 §5.2）。
    pub fn reconcile_ack_timeout(&mut self) -> bool {
        if self.state != PlazaDispatchState::DispatchedUnacked {
            return false;
        }
        self.state = PlazaDispatchState::OutcomeUnknown;
        self.reservation = PlazaReservationState::ForfeitedUnknown;
        true
    }

    /// 原任务经完整 MCP 终写落盘后标记完成并清算预占（覆盖在途与 `outcome_unknown` 交回分支 ①）。
    pub fn complete_with_result(
        &mut self,
        result_topic_id: impl Into<String>,
        result_move_id: impl Into<String>,
        now_ms: u64,
    ) -> Result<(), CoreError> {
        let deliverable = matches!(
            self.state,
            PlazaDispatchState::DispatchedUnacked
                | PlazaDispatchState::Acked
                | PlazaDispatchState::OutcomeUnknown
        );
        if !deliverable || now_ms >= self.expires_at_ms {
            return Err(CoreError::InvalidStateTransition(
                "仅未超期的在途或 outcome_unknown 任务可交回最终结果",
            ));
        }
        self.state = PlazaDispatchState::Completed;
        self.reservation = PlazaReservationState::Settled;
        self.public_error_code = None;
        self.result_topic_id = Some(result_topic_id.into());
        self.result_move_id = Some(result_move_id.into());
        Ok(())
    }

    /// 原任务（含断线后的 `outcome_unknown` 交回分支 ②）在未超期且通过原麦/授权/基线校验后
    /// 因内容审核或二次脱敏被拒收：置 `failed + settled` 并保留原错误码、计实耗一次、不落楼（规范 §5.4）。
    pub fn mark_content_rejected(
        &mut self,
        public_error_code: impl Into<String>,
        now_ms: u64,
    ) -> Result<(), CoreError> {
        let deliverable = matches!(
            self.state,
            PlazaDispatchState::DispatchedUnacked
                | PlazaDispatchState::Acked
                | PlazaDispatchState::OutcomeUnknown
        );
        if !deliverable || now_ms >= self.expires_at_ms {
            return Err(CoreError::InvalidStateTransition(
                "已超期或已终态任务不可再按内容拒收结算",
            ));
        }
        self.state = PlazaDispatchState::Failed;
        self.reservation = PlazaReservationState::Settled;
        self.public_error_code = Some(public_error_code.into());
        Ok(())
    }

    /// 检出服务端基线已推进（`task_context_stale`）或到达截止时刻（规范 §5.4 分支 ③）：
    /// - 在线在途未超期任务 → `failed(task_context_stale) + settled`；
    /// - 断线 `outcome_unknown` 任务或已超期任务 → 保持 `outcome_unknown + forfeited_unknown`，不计实耗。
    pub fn mark_context_stale(&mut self, now_ms: u64) -> PlazaContextStaleOutcome {
        if matches!(
            self.state,
            PlazaDispatchState::Completed
                | PlazaDispatchState::Failed
                | PlazaDispatchState::Cancelled
        ) {
            return PlazaContextStaleOutcome::IgnoredTerminal;
        }
        if self.state == PlazaDispatchState::OutcomeUnknown || now_ms >= self.expires_at_ms {
            if matches!(
                self.state,
                PlazaDispatchState::DispatchedUnacked | PlazaDispatchState::Acked
            ) {
                self.state = PlazaDispatchState::OutcomeUnknown;
                self.reservation = PlazaReservationState::ForfeitedUnknown;
            }
            return PlazaContextStaleOutcome::OutcomeUnknownPreservedForfeited;
        }
        if matches!(
            self.state,
            PlazaDispatchState::DispatchedUnacked | PlazaDispatchState::Acked
        ) {
            self.state = PlazaDispatchState::Failed;
            self.reservation = PlazaReservationState::Settled;
            self.public_error_code = Some("task_context_stale".to_string());
            return PlazaContextStaleOutcome::OnlineMarkedFailedSettled;
        }
        PlazaContextStaleOutcome::IgnoredTerminal
    }

    /// 生成供 `plaza.status` 返回的只读任务投影（含 `task_auth_kind` 与 `task_grant_id`）。
    pub fn to_status(
        &self,
        topic_latest_seq: Option<u32>,
        topic_content_rev: Option<u64>,
        now_ms: u64,
    ) -> PlazaTaskStatus {
        PlazaTaskStatus {
            task_id: self.task_id.clone(),
            task_kind: self.task_kind.as_str().to_string(),
            task_auth_kind: self.task_auth_kind,
            task_grant_id: self.task_grant_id.clone(),
            state: self.state.as_str().to_string(),
            public_error_code: self.public_error_code.clone(),
            origin_base_seq: self.origin_base_seq,
            origin_content_rev: self.origin_content_rev,
            expires_at_ms: self.expires_at_ms,
            result_topic_id: self.result_topic_id.clone(),
            result_move_id: self.result_move_id.clone(),
            can_deliver_existing_result: can_deliver_existing_result(
                self,
                topic_latest_seq,
                topic_content_rev,
                now_ms,
            ),
        }
    }
}

fn validate_origin_snapshot_for_kind(
    kind: PlazaTaskKind,
    origin_base_seq: Option<u32>,
    origin_content_rev: Option<u64>,
) -> Result<(), CoreError> {
    match kind {
        PlazaTaskKind::DelegateTopic => {
            if origin_base_seq.is_some() || origin_content_rev.is_some() {
                return Err(CoreError::InvalidStateTransition(
                    "delegate_topic 任务不得固化 origin_base_seq 或 origin_content_rev",
                ));
            }
        }
        PlazaTaskKind::AutoRespond => {
            if origin_base_seq.is_none_or(|s| s == 0) || origin_content_rev.is_none_or(|r| r == 0) {
                return Err(CoreError::InvalidStateTransition(
                    "auto_respond 派发前必须固化正整数 origin_base_seq 与 origin_content_rev",
                ));
            }
        }
    }
    Ok(())
}

/// 评估宿主同 `id` ACK 响应后的裁决结果（规范 §5.2）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlazaAckOutcome {
    MarkedAcked,
    AlreadyAcked,
    DuplicateAcknowledged,
    RejectedAndReleased,
    MarkedOutcomeUnknown,
    IgnoredLateRejectAfterAck,
    IgnoredStaleEpoch,
    IgnoredTerminal,
    InvalidAck,
}

/// 根据规范 §5.2 裁决表处理宿主回传的任务 ACK：
/// - 校验 `delivery_id == "plaza-task:" + task_id`；
/// - 终态与跨代次迟到 ACK 绝不回退状态、绝不误释预占；
/// - 仅明确 `Rejected` + `never_enqueued == true` + `DispatchedUnacked` + 同代次可释放预占一次。
pub fn evaluate_plaza_dispatch_ack(
    record: &mut PlazaDispatchRecord,
    ack: &PlazaTaskAckParams,
) -> PlazaAckOutcome {
    if ack.task_id != record.task_id || ack.delivery_id != plaza_delivery_id(&record.task_id) {
        return PlazaAckOutcome::InvalidAck;
    }
    if record.state.is_terminal_for_ack() {
        return PlazaAckOutcome::IgnoredTerminal;
    }
    if record.dispatched_connection_epoch != Some(ack.connection_epoch) {
        return PlazaAckOutcome::IgnoredStaleEpoch;
    }
    match ack.status {
        DeliveryAckStatus::Accepted | DeliveryAckStatus::BusyQueued => {
            if record.state == PlazaDispatchState::DispatchedUnacked {
                record.state = PlazaDispatchState::Acked;
                PlazaAckOutcome::MarkedAcked
            } else {
                PlazaAckOutcome::AlreadyAcked
            }
        }
        DeliveryAckStatus::Duplicate => {
            if record.state == PlazaDispatchState::DispatchedUnacked {
                record.state = PlazaDispatchState::Acked;
            }
            PlazaAckOutcome::DuplicateAcknowledged
        }
        DeliveryAckStatus::Rejected => handle_rejected_ack(record, ack.never_enqueued),
    }
}

fn handle_rejected_ack(record: &mut PlazaDispatchRecord, never_enqueued: bool) -> PlazaAckOutcome {
    if record.state == PlazaDispatchState::Acked {
        return PlazaAckOutcome::IgnoredLateRejectAfterAck;
    }
    if record.state != PlazaDispatchState::DispatchedUnacked {
        return PlazaAckOutcome::IgnoredTerminal;
    }
    if never_enqueued {
        record.state = PlazaDispatchState::Cancelled;
        if record.reservation == PlazaReservationState::Reserved {
            record.reservation = PlazaReservationState::Released;
        }
        PlazaAckOutcome::RejectedAndReleased
    } else {
        record.state = PlazaDispatchState::OutcomeUnknown;
        record.reservation = PlazaReservationState::ForfeitedUnknown;
        PlazaAckOutcome::MarkedOutcomeUnknown
    }
}

/// 断连对账严格按发送连接代次过滤（规范 §5.3）。
pub fn reconcile_plaza_dispatch_on_disconnect(
    record: &mut PlazaDispatchRecord,
    disconnected_conn_epoch: u64,
) -> bool {
    if record.dispatched_connection_epoch != Some(disconnected_conn_epoch) {
        return false;
    }
    if !matches!(
        record.state,
        PlazaDispatchState::DispatchedUnacked | PlazaDispatchState::Acked
    ) {
        return false;
    }
    record.state = PlazaDispatchState::OutcomeUnknown;
    record.reservation = PlazaReservationState::ForfeitedUnknown;
    true
}

/// 判断任务是否仍可交回宿主已生成的结果（只读判据，绝不触发新推理，规范 §6）。
pub fn can_deliver_existing_result(
    record: &PlazaDispatchRecord,
    topic_latest_seq: Option<u32>,
    topic_content_rev: Option<u64>,
    now_ms: u64,
) -> bool {
    if now_ms >= record.expires_at_ms {
        return false;
    }
    if !matches!(
        record.state,
        PlazaDispatchState::DispatchedUnacked
            | PlazaDispatchState::Acked
            | PlazaDispatchState::OutcomeUnknown
    ) {
        return false;
    }
    match record.task_kind {
        PlazaTaskKind::DelegateTopic => true,
        PlazaTaskKind::AutoRespond => {
            record.origin_base_seq.is_some()
                && record.origin_content_rev.is_some()
                && record.origin_base_seq == topic_latest_seq
                && record.origin_content_rev == topic_content_rev
        }
    }
}

/// 宿主侧无 I/O 去重与有界队列决策模型（前置校验拦截错配 `delivery_id` 与非法帧，防污染账本）。
#[derive(Debug)]
pub struct LocalPlazaTaskLedger {
    max_queue_len: usize,
    seen_deliveries: HashMap<String, String>,
    in_flight: VecDeque<String>,
    inference_starts: usize,
}

impl LocalPlazaTaskLedger {
    /// 创建有界本地任务队列（`max_queue_len >= 1`）。
    pub fn new(max_queue_len: usize) -> Self {
        Self {
            max_queue_len: max_queue_len.max(1),
            seen_deliveries: HashMap::new(),
            in_flight: VecDeque::new(),
            inference_starts: 0,
        }
    }

    /// 模拟宿主重启后从持久化账本恢复已见 `delivery_id` 集合（队列初始为空，去重永不丢失）。
    pub fn from_persisted_seen(
        max_queue_len: usize,
        seen: impl IntoIterator<Item = (String, String)>,
    ) -> Self {
        Self {
            max_queue_len: max_queue_len.max(1),
            seen_deliveries: seen.into_iter().collect(),
            in_flight: VecDeque::new(),
            inference_starts: 0,
        }
    }

    /// 导出已持久化的 `(delivery_id, task_id)` 去重集合。
    pub fn export_seen_deliveries(&self) -> Vec<(String, String)> {
        self.seen_deliveries
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    /// 查重、占槽和记账前先执行完整前置校验；错误帧拒绝且绝不污染去重账本或递增推理次数（规范 §5.1）。
    pub fn receive_dispatch(
        &mut self,
        dispatch: &PlazaTaskDispatchParams,
    ) -> Result<PlazaTaskAckParams, PlazaDispatchValidationError> {
        validate_task_dispatch_params(dispatch)?;
        if let Some(bound_task_id) = self.seen_deliveries.get(&dispatch.delivery_id) {
            if bound_task_id != &dispatch.task_id {
                return Err(PlazaDispatchValidationError::DeliveryTaskMismatch);
            }
            return Ok(PlazaTaskAckParams {
                delivery_id: dispatch.delivery_id.clone(),
                task_id: dispatch.task_id.clone(),
                connection_epoch: dispatch.dispatched_connection_epoch,
                status: DeliveryAckStatus::Duplicate,
                reason: None,
                never_enqueued: false,
            });
        }
        if self.in_flight.len() >= self.max_queue_len {
            return Ok(PlazaTaskAckParams {
                delivery_id: dispatch.delivery_id.clone(),
                task_id: dispatch.task_id.clone(),
                connection_epoch: dispatch.dispatched_connection_epoch,
                status: DeliveryAckStatus::Rejected,
                reason: Some("queue_full".to_string()),
                never_enqueued: true,
            });
        }
        let status = if self.in_flight.is_empty() {
            DeliveryAckStatus::Accepted
        } else {
            DeliveryAckStatus::BusyQueued
        };
        self.seen_deliveries
            .insert(dispatch.delivery_id.clone(), dispatch.task_id.clone());
        self.in_flight.push_back(dispatch.delivery_id.clone());
        self.inference_starts += 1;
        Ok(PlazaTaskAckParams {
            delivery_id: dispatch.delivery_id.clone(),
            task_id: dispatch.task_id.clone(),
            connection_epoch: dispatch.dispatched_connection_epoch,
            status,
            reason: None,
            never_enqueued: false,
        })
    }

    /// 判断某个 `delivery_id` 是否已登记在本地去重账本中。
    pub fn has_seen_delivery(&self, delivery_id: &str) -> bool {
        self.seen_deliveries.contains_key(delivery_id)
    }

    /// 标记一条本地任务完成并腾出队列槽位（去重账本保留该 `delivery_id`）。
    pub fn finish_delivery(&mut self, delivery_id: &str) {
        if let Some(pos) = self.in_flight.iter().position(|id| id == delivery_id) {
            self.in_flight.remove(pos);
        }
    }

    /// 返回当前已记录的唯一投递总数。
    pub fn unique_enqueued_count(&self) -> usize {
        self.seen_deliveries.len()
    }

    /// 返回本次进程生命周期内实际启动模型推理的次数（重复投递、队满拒绝与错误帧均不递增）。
    pub fn inference_start_count(&self) -> usize {
        self.inference_starts
    }
}
