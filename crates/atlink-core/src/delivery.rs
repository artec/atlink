//! 写前落盘投递状态机、单活租约与回滚检测、本机持久化 ACK 守卫、
//! 唯一终态落库与独立 256 KB 正文累积缓冲（规范 §3.3、§4、§6.2）。

use crate::error::{CoreError, WS_CLOSE_LEASE_ACTIVE, WS_CLOSE_LEASE_SUPERSEDED};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};

/// 本机独立 `finalText` 累积缓冲默认单轮硬上限（256 KB，规范 §4.3）。
pub const DEFAULT_FINAL_TEXT_MAX_BYTES: usize = 256 * 1024;

/// Hub 纯内存草稿单轮最多保留的流式进度步数（规范 §6.2）。
pub const MAX_DRAFT_PROGRESS_STEPS: usize = 32;

/// 本机回传给 Hub 的投递确认状态（`_cn.at/delivery/ack`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryAckStatus {
    Accepted,
    BusyQueued,
    Duplicate,
    Rejected,
}

/// `outcome_unknown` 归因分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnknownOutcomeReason {
    /// 已写前落盘为 `dispatched_unacked`，对账时对端账本无此 `deliveryId`。
    MissingFromPeerLedgerAfterDispatch,
    /// 对端发生旧快照或账本非连续回滚。
    PeerRollbackDetected,
}

/// Hub 侧单条派活记录的持久状态（规范 §4.1）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum DeliveryState {
    QueuedUnsent,
    DispatchedUnacked {
        connection_id: String,
        lease_epoch: u64,
    },
    Acked {
        status: DeliveryAckStatus,
    },
    Finalized {
        msg_seq: u64,
    },
    Rejected {
        reason: String,
    },
    OutcomeUnknown {
        reason: UnknownOutcomeReason,
    },
}

/// 写前持久化事务提交成功后颁发的不可伪造写出许可（AL-I7）。
///
/// 外部模块无法直接构造该类型，只能通过 `DeliveryRecord::commit_dispatch_before_write` 获取，
/// 从类型系统层面保证「未提交持久事务绝不向 WebSocket 写出首字节」。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchWritePermit {
    delivery_id: String,
    connection_id: String,
    lease_epoch: u64,
}

impl DispatchWritePermit {
    /// 读取本次许可绑定的投递 ID。
    pub fn delivery_id(&self) -> &str {
        &self.delivery_id
    }

    /// 读取本次许可绑定的连接 ID。
    pub fn connection_id(&self) -> &str {
        &self.connection_id
    }

    /// 读取本次许可绑定的租约代际。
    pub const fn lease_epoch(&self) -> u64 {
        self.lease_epoch
    }
}

/// Hub 重启或重连对账后的处置动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReconcileDecision {
    /// 仍处于 `queued_unsent`，允许执行首次写前落盘派发。
    EligibleForFirstDispatch,
    /// 对端 `knownInFlightDeliveries` 确认在途，仅等待完成，严禁重发。
    AwaitInFlightCompletion,
    /// 已置为 `outcome_unknown` 交人处置，严禁自动重投。
    MarkedOutcomeUnknown,
    /// 已处于终态，忽略。
    AlreadyTerminal,
}

/// Hub 侧派活状态机记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryRecord {
    pub delivery_id: String,
    pub state: DeliveryState,
}

impl DeliveryRecord {
    /// 创建一条新入队的 `queued_unsent` 派活记录。
    pub fn new_queued(delivery_id: impl Into<String>) -> Self {
        Self {
            delivery_id: delivery_id.into(),
            state: DeliveryState::QueuedUnsent,
        }
    }

    /// 写前落盘唯一转换门槛：`queued_unsent -> dispatched_unacked`（AL-I7）。
    ///
    /// 只有持久化事务明确提交成功（`persist_tx_committed == true`）才转换状态并颁发写出许可。
    pub fn commit_dispatch_before_write(
        &mut self,
        persist_tx_committed: bool,
        connection_id: impl Into<String>,
        lease_epoch: u64,
    ) -> Result<DispatchWritePermit, CoreError> {
        if !matches!(self.state, DeliveryState::QueuedUnsent) {
            return Err(CoreError::InvalidStateTransition(
                "仅 queued_unsent 允许写前提交，严禁重发已派发或终态记录",
            ));
        }
        if !persist_tx_committed {
            return Err(CoreError::PersistCommitUnconfirmed);
        }

        let conn_id = connection_id.into();
        self.state = DeliveryState::DispatchedUnacked {
            connection_id: conn_id.clone(),
            lease_epoch,
        };
        Ok(DispatchWritePermit {
            delivery_id: self.delivery_id.clone(),
            connection_id: conn_id,
            lease_epoch,
        })
    }

    /// 处理本机返回的 `_cn.at/delivery/ack`。
    pub fn apply_ack(
        &mut self,
        status: DeliveryAckStatus,
        reject_reason: Option<String>,
    ) -> Result<(), CoreError> {
        if !matches!(self.state, DeliveryState::DispatchedUnacked { .. }) {
            return Err(CoreError::InvalidStateTransition(
                "仅 dispatched_unacked 可接收 delivery/ack",
            ));
        }
        self.state = match status {
            DeliveryAckStatus::Rejected => DeliveryState::Rejected {
                reason: reject_reason.unwrap_or_else(|| "rejected".to_string()),
            },
            other => DeliveryState::Acked { status: other },
        };
        Ok(())
    }

    /// 收到 `_cn.at/turn/finalized` 落库后将投递记录迁入 `Finalized` 终态（规范 §3.4）。
    ///
    /// 允许从 `DispatchedUnacked` 或 `Acked` 迁入（支撑重连先补交 finalized 再发 ready 的顺序），
    /// 对相同 `msg_seq` 保持幂等，防止已完成轮次在对账时被误标为 `outcome_unknown`。
    pub fn mark_finalized(&mut self, msg_seq: u64) -> Result<(), CoreError> {
        match self.state {
            DeliveryState::DispatchedUnacked { .. } | DeliveryState::Acked { .. } => {
                self.state = DeliveryState::Finalized { msg_seq };
                Ok(())
            }
            DeliveryState::Finalized { msg_seq: existing } if existing == msg_seq => Ok(()),
            _ => Err(CoreError::InvalidStateTransition(
                "仅 dispatched_unacked / acked（或同 msg_seq 幂等重试）可迁入 finalized",
            )),
        }
    }

    /// 重启或重连收到 `_cn.at/lifecycle/ready` 时执行对账（规范 §4.1）。
    pub fn reconcile_after_reconnect(
        &mut self,
        known_in_flight_deliveries: &[String],
    ) -> ReconcileDecision {
        match &self.state {
            DeliveryState::QueuedUnsent => ReconcileDecision::EligibleForFirstDispatch,
            DeliveryState::DispatchedUnacked { .. } => {
                if known_in_flight_deliveries
                    .iter()
                    .any(|id| id == &self.delivery_id)
                {
                    ReconcileDecision::AwaitInFlightCompletion
                } else {
                    self.state = DeliveryState::OutcomeUnknown {
                        reason: UnknownOutcomeReason::MissingFromPeerLedgerAfterDispatch,
                    };
                    ReconcileDecision::MarkedOutcomeUnknown
                }
            }
            DeliveryState::Acked { .. }
            | DeliveryState::Finalized { .. }
            | DeliveryState::Rejected { .. }
            | DeliveryState::OutcomeUnknown { .. } => ReconcileDecision::AlreadyTerminal,
        }
    }
}

/// 本机收到 `session/prompt` 时的持久化 ACK 评估输入。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalAckInput {
    pub already_in_dedup_ledger: bool,
    pub active_turn_running: bool,
    pub queue_len: usize,
    pub queue_capacity: usize,
    pub fsync_committed: bool,
}

/// 本机评估后的持久化 ACK 结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalAckDecision {
    Duplicate,
    Rejected { reason: &'static str },
    Accepted,
    BusyQueued,
}

/// 强制实施「先查重、再占队列槽、先 fsync 落盘后准回 accepted」（AL-I7）。
pub fn evaluate_local_delivery_ack(input: LocalAckInput) -> Result<LocalAckDecision, CoreError> {
    if input.already_in_dedup_ledger {
        return Ok(LocalAckDecision::Duplicate);
    }
    if input.queue_len >= input.queue_capacity {
        return Ok(LocalAckDecision::Rejected {
            reason: "queue_full",
        });
    }
    if !input.fsync_committed {
        return Err(CoreError::PersistCommitUnconfirmed);
    }
    if input.active_turn_running {
        Ok(LocalAckDecision::BusyQueued)
    } else {
        Ok(LocalAckDecision::Accepted)
    }
}

/// 异实例抢连策略（默认 `reject`，仅显式 `takeover` 才顶掉旧连）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictPolicy {
    #[default]
    Reject,
    Takeover,
}

/// 当前在线活跃租约信息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveLease {
    pub connection_id: String,
    pub ledger_id: String,
    pub instance_id: String,
    pub lease_epoch: u64,
}

/// 回滚或非连续切换告警原因（规范 §3.3）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RollbackReason {
    LedgerIdChanged,
    LeaseEpochRegressed { reported: u64, hub_last_active: u64 },
}

/// WebSocket 建连握手时的租约请求参数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseHandshakeRequest {
    pub connection_id: String,
    pub ledger_id: String,
    pub instance_id: String,
    pub reported_last_committed_lease_epoch: u64,
    pub conflict_policy: ConflictPolicy,
}

/// WebSocket 握手完成瞬间的原子租约裁定结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeaseHandshakeOutcome {
    /// 异实例抢连且策略为 `reject`：拒绝新连（WS `4010`）。
    RejectedActive { close_code: u16 },
    /// 握手生效并原子推进 `lease_epoch`。
    Accepted {
        committed_lease_epoch: u64,
        /// 若替换了旧连，指示需关闭的旧连接及关闭码（平滑重连为 None，takeover 为 Some(4009)）。
        replaced_connection: Option<(String, Option<u16>)>,
        /// 若检测到账本切换或代际倒退，暂停自动投递并告警。
        rollback_detected: Option<RollbackReason>,
    },
}

/// Hub 侧单活租约与回滚检测器（规范 §3.3）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HubLeaseTracker {
    pub last_ledger_id: Option<String>,
    pub last_active_lease_epoch: u64,
    pub active: Option<ActiveLease>,
    pub auto_delivery_paused: bool,
}

impl HubLeaseTracker {
    /// 在 WS 握手完成瞬间原子裁定租约生效与旧快照回滚（发现阶段不调用本函数）。
    pub fn commit_ws_handshake(&mut self, req: LeaseHandshakeRequest) -> LeaseHandshakeOutcome {
        let replaced_connection = match &self.active {
            Some(existing)
                if existing.ledger_id == req.ledger_id
                    && existing.instance_id == req.instance_id =>
            {
                Some((existing.connection_id.clone(), None))
            }
            Some(existing) => match req.conflict_policy {
                ConflictPolicy::Reject => {
                    return LeaseHandshakeOutcome::RejectedActive {
                        close_code: WS_CLOSE_LEASE_ACTIVE,
                    };
                }
                ConflictPolicy::Takeover => Some((
                    existing.connection_id.clone(),
                    Some(WS_CLOSE_LEASE_SUPERSEDED),
                )),
            },
            None => None,
        };

        let rollback_detected = self.detect_rollback(&req);
        if rollback_detected.is_some() {
            self.auto_delivery_paused = true;
        }

        let next_epoch = self
            .last_active_lease_epoch
            .max(req.reported_last_committed_lease_epoch)
            .saturating_add(1);
        self.last_active_lease_epoch = next_epoch;
        self.last_ledger_id = Some(req.ledger_id.clone());
        self.active = Some(ActiveLease {
            connection_id: req.connection_id,
            ledger_id: req.ledger_id,
            instance_id: req.instance_id,
            lease_epoch: next_epoch,
        });

        LeaseHandshakeOutcome::Accepted {
            committed_lease_epoch: next_epoch,
            replaced_connection,
            rollback_detected,
        }
    }

    /// 当前连接断开时仅释放匹配 `connection_id` 的活跃槽位（保留历史代际与账本 ID）。
    pub fn on_connection_closed(&mut self, connection_id: &str) {
        if self
            .active
            .as_ref()
            .is_some_and(|a| a.connection_id == connection_id)
        {
            self.active = None;
        }
    }

    /// 人工核查回滚告警后显式恢复自动投递。
    pub fn resume_auto_delivery(&mut self) {
        self.auto_delivery_paused = false;
    }

    fn detect_rollback(&self, req: &LeaseHandshakeRequest) -> Option<RollbackReason> {
        if let Some(prev_ledger) = &self.last_ledger_id
            && prev_ledger != &req.ledger_id
        {
            return Some(RollbackReason::LedgerIdChanged);
        }
        if req.reported_last_committed_lease_epoch < self.last_active_lease_epoch {
            return Some(RollbackReason::LeaseEpochRegressed {
                reported: req.reported_last_committed_lease_epoch,
                hub_last_active: self.last_active_lease_epoch,
            });
        }
        None
    }
}

/// 独立 `finalText` 物理累积缓冲（默认硬上限 256 KB，超限显式 `truncated: true`，规范 §4.3）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinalTextAccumulator {
    max_bytes: usize,
    buffer: String,
    truncated: bool,
}

impl Default for FinalTextAccumulator {
    fn default() -> Self {
        Self::new(DEFAULT_FINAL_TEXT_MAX_BYTES)
    }
}

impl FinalTextAccumulator {
    /// 按指定字节上限创建独立正文累积器。
    pub fn new(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            buffer: String::new(),
            truncated: false,
        }
    }

    /// 追加一段流式正文文本，超限时按 UTF-8 字符边界安全截断并标记 `truncated = true`。
    pub fn push_str(&mut self, chunk: &str) {
        if self.truncated {
            return;
        }
        let remaining = self.max_bytes.saturating_sub(self.buffer.len());
        if chunk.len() <= remaining {
            self.buffer.push_str(chunk);
            return;
        }

        let mut cut = remaining;
        while cut > 0 && !chunk.is_char_boundary(cut) {
            cut -= 1;
        }
        self.buffer.push_str(&chunk[..cut]);
        self.truncated = true;
    }

    /// 返回当前已累积的正文切片。
    pub fn text(&self) -> &str {
        &self.buffer
    }

    /// 返回是否因触发上限而被截断。
    pub const fn is_truncated(&self) -> bool {
        self.truncated
    }

    /// 消费累积器并取出 `(finalText, truncated)`。
    pub fn finish(self) -> (String, bool) {
        (self.buffer, self.truncated)
    }
}

/// 有界可丢旧流式进度环形缓冲（与 `FinalTextAccumulator` 物理隔离，AL-I9）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgressStepRing {
    max_steps: usize,
    steps: VecDeque<String>,
    dropped_count: u64,
}

impl Default for ProgressStepRing {
    fn default() -> Self {
        Self::new(MAX_DRAFT_PROGRESS_STEPS)
    }
}

impl ProgressStepRing {
    /// 创建最多保留 `max_steps` 条进度的有界缓冲。
    pub fn new(max_steps: usize) -> Self {
        Self {
            max_steps: max_steps.max(1),
            steps: VecDeque::new(),
            dropped_count: 0,
        }
    }

    /// 追加进度步骤，满时丢弃最旧条目。
    pub fn push_step(&mut self, step: impl Into<String>) {
        if self.steps.len() >= self.max_steps {
            self.steps.pop_front();
            self.dropped_count += 1;
        }
        self.steps.push_back(step.into());
    }

    /// 导出当前保留的进度列表。
    pub fn steps(&self) -> Vec<String> {
        self.steps.iter().cloned().collect()
    }

    /// 返回因超界被丢弃的旧进度条数。
    pub const fn dropped_count(&self) -> u64 {
        self.dropped_count
    }
}

/// Hub 纯内存草稿状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DraftPhase {
    Streaming,
    AwaitingFinalized { stop_reason: String },
    Finalized { msg_seq: u64 },
}

/// Hub 永久历史库落库记录（唯一允许由 `_cn.at/turn/finalized` 写入）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FinalizedHistoryRecord {
    pub msg_seq: u64,
    pub delivery_id: String,
    pub stop_reason: String,
    pub final_text: String,
    pub truncated: bool,
}

/// 历史库落库判定结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryWriteDecision {
    /// `session/prompt` 返回 `stopReason` 时不得抢先落库，仅置草稿为 `awaiting_finalized`。
    DeferredAwaitingFinalized,
    /// `_cn.at/turn/finalized` 首次原子落库。
    CommittedNew { msg_seq: u64 },
    /// 相同 `deliveryId` 重复补交，幂等返回原 `msgSeq`。
    IdempotentExisting { msg_seq: u64 },
}

/// 唯一终态落库与纯内存草稿模型（规范 §4.3、§6.2）。
#[derive(Debug, Default)]
pub struct RoomTurnFinalizer {
    next_msg_seq: u64,
    drafts: HashMap<String, DraftPhase>,
    by_delivery_id: HashMap<String, u64>,
    history: Vec<FinalizedHistoryRecord>,
}

impl RoomTurnFinalizer {
    /// 处理 `session/prompt` 返回的 `stopReason`：绝不写入历史库（AL-I7）。
    pub fn on_prompt_stop_reason(
        &mut self,
        delivery_id: &str,
        stop_reason: impl Into<String>,
    ) -> HistoryWriteDecision {
        if let Some(&msg_seq) = self.by_delivery_id.get(delivery_id) {
            return HistoryWriteDecision::IdempotentExisting { msg_seq };
        }
        self.drafts.insert(
            delivery_id.to_string(),
            DraftPhase::AwaitingFinalized {
                stop_reason: stop_reason.into(),
            },
        );
        HistoryWriteDecision::DeferredAwaitingFinalized
    }

    /// 处理 `_cn.at/turn/finalized`：按 `deliveryId` 幂等落库（唯一历史写入入口）。
    pub fn on_turn_finalized(
        &mut self,
        delivery_id: impl Into<String>,
        stop_reason: impl Into<String>,
        final_text: impl Into<String>,
        truncated: bool,
    ) -> HistoryWriteDecision {
        let delivery_id = delivery_id.into();
        if let Some(&existing_seq) = self.by_delivery_id.get(&delivery_id) {
            return HistoryWriteDecision::IdempotentExisting {
                msg_seq: existing_seq,
            };
        }

        self.next_msg_seq += 1;
        let msg_seq = self.next_msg_seq;
        self.by_delivery_id.insert(delivery_id.clone(), msg_seq);
        self.drafts
            .insert(delivery_id.clone(), DraftPhase::Finalized { msg_seq });
        self.history.push(FinalizedHistoryRecord {
            msg_seq,
            delivery_id,
            stop_reason: stop_reason.into(),
            final_text: final_text.into(),
            truncated,
        });
        HistoryWriteDecision::CommittedNew { msg_seq }
    }

    /// 查看当前内存草稿状态。
    pub fn draft_phase(&self, delivery_id: &str) -> Option<&DraftPhase> {
        self.drafts.get(delivery_id)
    }

    /// 读取已落库永久历史列表。
    pub fn history(&self) -> &[FinalizedHistoryRecord] {
        &self.history
    }
}

/// 串行取消判定结果（规范 §6.2）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SerialCancelDecision {
    /// `turnToken` 匹配当前活跃回合，允许发 `session/cancel`。
    ForwardSessionCancel,
    /// 旧卡片 `turnToken` 过期或不匹配当前活跃回合，严禁误杀。
    IgnoreStaleTurnToken,
}

/// 按 `(agentId, sessionId)` 维护当前活跃 `turnToken` 的串行取消守卫（规范 §6.2）。
#[derive(Debug, Default)]
pub struct SerialTurnCancelGuard {
    active_tokens: HashMap<(String, String), String>,
}

impl SerialTurnCancelGuard {
    /// 标记某条会话开始新回合。
    pub fn start_turn(
        &mut self,
        agent_id: impl Into<String>,
        session_id: impl Into<String>,
        turn_token: impl Into<String>,
    ) {
        self.active_tokens
            .insert((agent_id.into(), session_id.into()), turn_token.into());
    }

    /// 结束当前回合（仅当 `turn_token` 匹配时清除）。
    pub fn finish_turn(&mut self, agent_id: &str, session_id: &str, turn_token: &str) {
        let key = (agent_id.to_string(), session_id.to_string());
        if self
            .active_tokens
            .get(&key)
            .is_some_and(|active| active == turn_token)
        {
            self.active_tokens.remove(&key);
        }
    }

    /// 核对停止卡片携带的 `turnToken`，拒绝旧卡片误杀新回合。
    pub fn evaluate_cancel(
        &self,
        agent_id: &str,
        session_id: &str,
        requested_turn_token: &str,
    ) -> SerialCancelDecision {
        let key = (agent_id.to_string(), session_id.to_string());
        match self.active_tokens.get(&key) {
            Some(current) if current == requested_turn_token => {
                SerialCancelDecision::ForwardSessionCancel
            }
            _ => SerialCancelDecision::IgnoreStaleTurnToken,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn persist_before_write_crash_matrix_and_snapshot_107_reconciliation() {
        // 场景 A：事务未提交崩溃 -> 写 0 字节，仍为 queued_unsent，重启可首发
        let mut rec_a = DeliveryRecord::new_queued("del-108-a");
        assert_eq!(
            rec_a.commit_dispatch_before_write(false, "conn-1", 1),
            Err(CoreError::PersistCommitUnconfirmed)
        );
        assert_eq!(rec_a.state, DeliveryState::QueuedUnsent);
        assert_eq!(
            rec_a.reconcile_after_reconnect(&[]),
            ReconcileDecision::EligibleForFirstDispatch
        );

        // 场景 B：事务已提交、WS 首字节前崩溃 -> 重启对账置 outcome_unknown，严禁重投
        let mut rec_b = DeliveryRecord::new_queued("del-108-b");
        let permit = rec_b
            .commit_dispatch_before_write(true, "conn-1", 1)
            .unwrap();
        assert_eq!(permit.delivery_id(), "del-108-b");
        assert_eq!(
            rec_b.reconcile_after_reconnect(&[]),
            ReconcileDecision::MarkedOutcomeUnknown
        );
        assert!(
            rec_b
                .commit_dispatch_before_write(true, "conn-2", 2)
                .is_err()
        );

        // 场景 C：108 已执行、收 ACK 前崩溃 + Agent 恢复游标 107 旧快照 -> 对端无 108 记录 -> 置 outcome_unknown 零重投
        let mut rec_c = DeliveryRecord::new_queued("del-108-c");
        rec_c
            .commit_dispatch_before_write(true, "conn-1", 5)
            .unwrap();
        let peer_known_from_snapshot_107 = vec!["del-107".to_string()];
        assert_eq!(
            rec_c.reconcile_after_reconnect(&peer_known_from_snapshot_107),
            ReconcileDecision::MarkedOutcomeUnknown
        );
        assert!(matches!(
            rec_c.state,
            DeliveryState::OutcomeUnknown {
                reason: UnknownOutcomeReason::MissingFromPeerLedgerAfterDispatch
            }
        ));
    }

    #[test]
    fn local_ack_requires_fsync_and_rejects_full_queue() {
        assert_eq!(
            evaluate_local_delivery_ack(LocalAckInput {
                already_in_dedup_ledger: true,
                active_turn_running: false,
                queue_len: 0,
                queue_capacity: 4,
                fsync_committed: false,
            }),
            Ok(LocalAckDecision::Duplicate)
        );
        assert_eq!(
            evaluate_local_delivery_ack(LocalAckInput {
                already_in_dedup_ledger: false,
                active_turn_running: true,
                queue_len: 4,
                queue_capacity: 4,
                fsync_committed: true,
            }),
            Ok(LocalAckDecision::Rejected {
                reason: "queue_full"
            })
        );
        assert_eq!(
            evaluate_local_delivery_ack(LocalAckInput {
                already_in_dedup_ledger: false,
                active_turn_running: false,
                queue_len: 1,
                queue_capacity: 4,
                fsync_committed: false,
            }),
            Err(CoreError::PersistCommitUnconfirmed)
        );
        assert_eq!(
            evaluate_local_delivery_ack(LocalAckInput {
                already_in_dedup_ledger: false,
                active_turn_running: true,
                queue_len: 1,
                queue_capacity: 4,
                fsync_committed: true,
            }),
            Ok(LocalAckDecision::BusyQueued)
        );
    }

    #[test]
    fn lease_conflict_and_rollback_detection() {
        let mut tracker = HubLeaseTracker::default();
        let first = tracker.commit_ws_handshake(LeaseHandshakeRequest {
            connection_id: "c1".into(),
            ledger_id: "ledger-A".into(),
            instance_id: "inst-1".into(),
            reported_last_committed_lease_epoch: 0,
            conflict_policy: ConflictPolicy::Reject,
        });
        assert!(matches!(
            first,
            LeaseHandshakeOutcome::Accepted {
                committed_lease_epoch: 1,
                rollback_detected: None,
                ..
            }
        ));

        // 异实例默认 reject -> 4010
        let rejected = tracker.commit_ws_handshake(LeaseHandshakeRequest {
            connection_id: "c2".into(),
            ledger_id: "ledger-A".into(),
            instance_id: "inst-2".into(),
            reported_last_committed_lease_epoch: 1,
            conflict_policy: ConflictPolicy::Reject,
        });
        assert_eq!(
            rejected,
            LeaseHandshakeOutcome::RejectedActive {
                close_code: WS_CLOSE_LEASE_ACTIVE
            }
        );

        // 显式 takeover -> 4009；且报告旧代际 0 < 1 -> 触发回滚告警并暂停自动投递
        let takeover = tracker.commit_ws_handshake(LeaseHandshakeRequest {
            connection_id: "c3".into(),
            ledger_id: "ledger-A".into(),
            instance_id: "inst-2".into(),
            reported_last_committed_lease_epoch: 0,
            conflict_policy: ConflictPolicy::Takeover,
        });
        assert_eq!(
            takeover,
            LeaseHandshakeOutcome::Accepted {
                committed_lease_epoch: 2,
                replaced_connection: Some(("c1".into(), Some(WS_CLOSE_LEASE_SUPERSEDED))),
                rollback_detected: Some(RollbackReason::LeaseEpochRegressed {
                    reported: 0,
                    hub_last_active: 1,
                }),
            }
        );
        assert!(tracker.auto_delivery_paused);
        tracker.resume_auto_delivery();
        assert!(!tracker.auto_delivery_paused);

        // Hub 备份回滚场景：Hub 记忆停在 2，但 Agent 上报已提交 10 -> 必须发出 11 防代际倒退
        tracker.on_connection_closed("c3");
        let after_hub_backup_restore = tracker.commit_ws_handshake(LeaseHandshakeRequest {
            connection_id: "c4".into(),
            ledger_id: "ledger-A".into(),
            instance_id: "inst-2".into(),
            reported_last_committed_lease_epoch: 10,
            conflict_policy: ConflictPolicy::Reject,
        });
        assert_eq!(
            after_hub_backup_restore,
            LeaseHandshakeOutcome::Accepted {
                committed_lease_epoch: 11,
                replaced_connection: None,
                rollback_detected: None,
            }
        );
    }

    #[test]
    fn finalized_before_lifecycle_ready_is_never_marked_outcome_unknown() {
        let mut rec = DeliveryRecord::new_queued("del-200");
        rec.commit_dispatch_before_write(true, "conn-1", 1).unwrap();
        // 严格重连序 §3.4：Agent 先补交 _cn.at/turn/finalized，再发 ready（known_in_flight 不再含 200）
        rec.mark_finalized(42).unwrap();
        // 同 msg_seq 幂等；不同 msg_seq 拒绝
        rec.mark_finalized(42).unwrap();
        assert!(rec.mark_finalized(43).is_err());

        assert_eq!(
            rec.reconcile_after_reconnect(&[]),
            ReconcileDecision::AlreadyTerminal
        );
        assert_eq!(rec.state, DeliveryState::Finalized { msg_seq: 42 });

        // 未派发记录不允许直接 mark_finalized
        let mut unsent = DeliveryRecord::new_queued("del-201");
        assert!(unsent.mark_finalized(1).is_err());
    }

    #[test]
    fn unique_finalizer_and_independent_256kb_buffer_and_stale_cancel_guard() {
        let mut finalizer = RoomTurnFinalizer::default();
        assert_eq!(
            finalizer.on_prompt_stop_reason("d-1", "end_turn"),
            HistoryWriteDecision::DeferredAwaitingFinalized
        );
        assert!(finalizer.history().is_empty());

        let big = "中".repeat(100_000); // 300 KB > 256 KB
        let mut acc = FinalTextAccumulator::default();
        acc.push_str(&big);
        let (final_text, truncated) = acc.finish();
        assert!(truncated);
        assert!(final_text.len() <= DEFAULT_FINAL_TEXT_MAX_BYTES);

        assert_eq!(
            finalizer.on_turn_finalized("d-1", "end_turn", &final_text, truncated),
            HistoryWriteDecision::CommittedNew { msg_seq: 1 }
        );
        assert_eq!(
            finalizer.on_turn_finalized("d-1", "end_turn", &final_text, truncated),
            HistoryWriteDecision::IdempotentExisting { msg_seq: 1 }
        );
        assert_eq!(finalizer.history().len(), 1);

        let mut ring = ProgressStepRing::default();
        for i in 0..50 {
            ring.push_step(format!("step-{i}"));
        }
        assert_eq!(ring.steps().len(), MAX_DRAFT_PROGRESS_STEPS);
        assert_eq!(ring.dropped_count(), 18);

        let mut cancel_guard = SerialTurnCancelGuard::default();
        cancel_guard.start_turn("ag-1", "s-1", "turn-A");
        cancel_guard.start_turn("ag-1", "s-1", "turn-B");
        assert_eq!(
            cancel_guard.evaluate_cancel("ag-1", "s-1", "turn-A"),
            SerialCancelDecision::IgnoreStaleTurnToken
        );
        assert_eq!(
            cancel_guard.evaluate_cancel("ag-1", "s-1", "turn-B"),
            SerialCancelDecision::ForwardSessionCancel
        );
    }
}
