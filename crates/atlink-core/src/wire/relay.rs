//! 接力硬配额策略与结构化错误模型（规范 §5.5、AL-I6）。

use serde::{Deserialize, Serialize};

/// 触发接力硬配额顶时的标准结构化错误码。
pub const RELAY_QUOTA_EXCEEDED_CODE: &str = "relay_quota_exceeded";

/// `sponsorOwnerId` 接力硬配额配置（规范 §5.5）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RelayQuotaPolicy {
    /// 自动接力最大深度，默认 3；达到即暂停待出钱方确认。
    pub max_auto_depth: u32,
    /// 单条接力链硬上限，默认 10。
    pub max_relay_turns_per_chain: u32,
    /// 每小时接力回合硬上限，默认 30。
    pub max_relay_turns_per_hour: u32,
    /// 可选单日预算硬上限（分）。
    pub max_daily_budget_cents: Option<u64>,
}

impl Default for RelayQuotaPolicy {
    fn default() -> Self {
        Self {
            max_auto_depth: 3,
            max_relay_turns_per_chain: 10,
            max_relay_turns_per_hour: 30,
            max_daily_budget_cents: None,
        }
    }
}

/// 单次接力派发时的配额评估上下文。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelayDispatchContext<'a> {
    pub sponsor_owner_id: &'a str,
    pub target_owner_id: &'a str,
    pub current_depth: u32,
    pub chain_turns_used: u32,
    pub hourly_turns_used: u32,
    pub daily_budget_spent_cents: u64,
    pub projected_turn_cost_cents: u64,
    /// 出钱方是否已就本次跨主人首跳或深度暂停给出明确确认。
    pub sponsor_confirmed_pause: bool,
}

/// 接力超限或暂停原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RelayQuotaReason {
    MaxRelayTurnsPerChain,
    MaxRelayTurnsPerHour,
    MaxDailyBudgetCents,
    CrossOwnerFirstHopRequiresConfirmation,
    MaxAutoDepthReached,
}

/// 接力派发判定结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum RelayDecision {
    /// 允许自动派发下一跳。
    Allowed,
    /// 暂停派发，等待 `sponsorOwnerId` 明确确认。
    PauseForSponsorConfirmation { reason: RelayQuotaReason },
    /// 触及硬顶，拒绝派发并返回结构化 `relay_quota_exceeded`。
    Denied {
        code: String,
        reason: RelayQuotaReason,
    },
}

/// 评估一次接力派发是否允许、暂停或触顶拒发（规范 §5.5）。
pub fn evaluate_relay_dispatch(
    policy: RelayQuotaPolicy,
    ctx: &RelayDispatchContext<'_>,
) -> RelayDecision {
    if ctx.chain_turns_used >= policy.max_relay_turns_per_chain {
        return RelayDecision::Denied {
            code: RELAY_QUOTA_EXCEEDED_CODE.to_string(),
            reason: RelayQuotaReason::MaxRelayTurnsPerChain,
        };
    }
    if ctx.hourly_turns_used >= policy.max_relay_turns_per_hour {
        return RelayDecision::Denied {
            code: RELAY_QUOTA_EXCEEDED_CODE.to_string(),
            reason: RelayQuotaReason::MaxRelayTurnsPerHour,
        };
    }
    if let Some(budget_cap) = policy.max_daily_budget_cents
        && ctx
            .daily_budget_spent_cents
            .saturating_add(ctx.projected_turn_cost_cents)
            > budget_cap
    {
        return RelayDecision::Denied {
            code: RELAY_QUOTA_EXCEEDED_CODE.to_string(),
            reason: RelayQuotaReason::MaxDailyBudgetCents,
        };
    }

    if !ctx.sponsor_confirmed_pause {
        if ctx.sponsor_owner_id != ctx.target_owner_id {
            return RelayDecision::PauseForSponsorConfirmation {
                reason: RelayQuotaReason::CrossOwnerFirstHopRequiresConfirmation,
            };
        }
        if ctx.current_depth >= policy.max_auto_depth {
            return RelayDecision::PauseForSponsorConfirmation {
                reason: RelayQuotaReason::MaxAutoDepthReached,
            };
        }
    }

    RelayDecision::Allowed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_ctx<'a>(
        sponsor: &'a str,
        target: &'a str,
        depth: u32,
        chain_turns: u32,
        confirmed: bool,
    ) -> RelayDispatchContext<'a> {
        RelayDispatchContext {
            sponsor_owner_id: sponsor,
            target_owner_id: target,
            current_depth: depth,
            chain_turns_used: chain_turns,
            hourly_turns_used: chain_turns,
            daily_budget_spent_cents: 100,
            projected_turn_cost_cents: 50,
            sponsor_confirmed_pause: confirmed,
        }
    }

    #[test]
    fn relay_quota_enforces_pause_points_and_hard_caps() {
        let policy = RelayQuotaPolicy {
            max_daily_budget_cents: Some(500),
            ..RelayQuotaPolicy::default()
        };

        assert_eq!(
            evaluate_relay_dispatch(policy, &base_ctx("owner-1", "owner-1", 2, 2, false)),
            RelayDecision::Allowed
        );
        assert_eq!(
            evaluate_relay_dispatch(policy, &base_ctx("owner-1", "owner-2", 1, 1, false)),
            RelayDecision::PauseForSponsorConfirmation {
                reason: RelayQuotaReason::CrossOwnerFirstHopRequiresConfirmation
            }
        );
        assert_eq!(
            evaluate_relay_dispatch(policy, &base_ctx("owner-1", "owner-1", 3, 3, false)),
            RelayDecision::PauseForSponsorConfirmation {
                reason: RelayQuotaReason::MaxAutoDepthReached
            }
        );
        assert_eq!(
            evaluate_relay_dispatch(policy, &base_ctx("owner-1", "owner-1", 3, 10, true)),
            RelayDecision::Denied {
                code: RELAY_QUOTA_EXCEEDED_CODE.to_string(),
                reason: RelayQuotaReason::MaxRelayTurnsPerChain,
            }
        );
    }
}
