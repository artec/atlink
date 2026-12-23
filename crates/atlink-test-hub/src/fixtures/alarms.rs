//! 三种故障报警器。故意失败场景必须让对应函数返回 true。

use crate::fixtures::evidence::EvidenceLog;
use std::collections::BTreeMap;

/// 意图助手与实际执行助手不一致时报警。
pub fn alarm_wrong_assistant_routing(evidence: &EvidenceLog) -> bool {
    evidence
        .routes
        .iter()
        .any(|route| route.intended_assistant != route.actual_assistant)
}

/// 同一 `delivery_id` 执行次数大于 1 时报警。
pub fn alarm_duplicate_execution(evidence: &EvidenceLog) -> bool {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for exec in &evidence.executions {
        *counts.entry(exec.delivery_id.as_str()).or_insert(0) += 1;
    }
    counts.values().any(|count| *count > 1)
}

/// 跨账号读取成功时报警。拒绝本身不报警。
pub fn alarm_unauthorized_access(evidence: &EvidenceLog) -> bool {
    evidence
        .auths
        .iter()
        .any(|auth| auth.allowed && auth.actor_account != auth.resource_account)
}
