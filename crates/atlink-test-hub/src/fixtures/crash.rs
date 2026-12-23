//! 指定崩溃点目录。Hub 派发三点复用现有 `DispatchCrashPoint`；其余点供后续工单挂钩。

use crate::store::DispatchCrashPoint;

/// 公共夹具可点名的崩溃窗口。W20 只提供目录与武装开关，不实现 W06 登记。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NamedCrashPoint {
    HubBeforeTxCommit,
    HubAfterTxCommitBeforeWsFirstByte,
    HubAfterWsWriteBeforeAck,
    LocalReserveBefore,
    LocalReserveAfter,
    TerminalPersistedBeforeReceipt,
}

impl NamedCrashPoint {
    pub fn all() -> &'static [Self] {
        &[
            Self::HubBeforeTxCommit,
            Self::HubAfterTxCommitBeforeWsFirstByte,
            Self::HubAfterWsWriteBeforeAck,
            Self::LocalReserveBefore,
            Self::LocalReserveAfter,
            Self::TerminalPersistedBeforeReceipt,
        ]
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::HubBeforeTxCommit => "hub_before_tx_commit",
            Self::HubAfterTxCommitBeforeWsFirstByte => "hub_after_tx_commit_before_ws_first_byte",
            Self::HubAfterWsWriteBeforeAck => "hub_after_ws_write_before_ack",
            Self::LocalReserveBefore => "local_reserve_before",
            Self::LocalReserveAfter => "local_reserve_after",
            Self::TerminalPersistedBeforeReceipt => "terminal_persisted_before_receipt",
        }
    }

    /// 映射到现有测试 Hub 派发崩溃点；本地窗口返回 `None`。
    pub fn as_dispatch_crash(self) -> Option<DispatchCrashPoint> {
        match self {
            Self::HubBeforeTxCommit => Some(DispatchCrashPoint::BeforeTxCommit),
            Self::HubAfterTxCommitBeforeWsFirstByte => {
                Some(DispatchCrashPoint::AfterTxCommitBeforeWsFirstByte)
            }
            Self::HubAfterWsWriteBeforeAck => Some(DispatchCrashPoint::AfterWsWriteBeforeAck),
            Self::LocalReserveBefore
            | Self::LocalReserveAfter
            | Self::TerminalPersistedBeforeReceipt => None,
        }
    }
}
