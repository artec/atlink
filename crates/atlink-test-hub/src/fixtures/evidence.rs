//! 证据账本：调用次数、目标助手、代次、授权结果。渲染前必须脱敏。

use crate::fixtures::redact::redact_evidence_text;
use serde::Serialize;
use std::collections::BTreeMap;

/// 一次投递的意图与实际执行助手。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RouteRecord {
    pub delivery_id: String,
    pub intended_assistant: String,
    pub actual_assistant: String,
    pub generation: u64,
}

/// 一次助手执行计数。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecRecord {
    pub delivery_id: String,
    pub assistant_id: String,
    pub generation: u64,
}

/// 一次授权判定。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthResult {
    pub actor_account: String,
    pub resource_account: String,
    pub room_id: String,
    pub allowed: bool,
    pub status: u16,
}

/// 持久化快照：相对路径到指纹，不含文件正文。
#[derive(Debug, Clone, Default)]
pub struct PersistenceSnapshot {
    pub files: BTreeMap<String, String>,
}

/// 持久化前后差异，只保留相对路径。
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistenceDiff {
    pub added_rel_paths: Vec<String>,
    pub removed_rel_paths: Vec<String>,
    pub changed_rel_paths: Vec<String>,
}

/// 可渲染、可改写的证据集合。改写接口只给判别测试使用。
#[derive(Debug, Clone, Default)]
pub struct EvidenceLog {
    pub routes: Vec<RouteRecord>,
    pub executions: Vec<ExecRecord>,
    pub auths: Vec<AuthResult>,
    pub persistence: PersistenceDiff,
    secrets: Vec<String>,
    conversations: Vec<String>,
    personal_paths: Vec<String>,
}

impl EvidenceLog {
    pub fn with_redaction_material(
        secrets: Vec<String>,
        conversations: Vec<String>,
        personal_paths: Vec<String>,
    ) -> Self {
        Self {
            secrets,
            conversations,
            personal_paths,
            ..Self::default()
        }
    }

    pub fn call_count_for(&self, assistant_id: &str) -> usize {
        self.executions
            .iter()
            .filter(|e| e.assistant_id == assistant_id)
            .count()
    }

    pub fn call_count_for_delivery(&self, delivery_id: &str) -> usize {
        self.executions
            .iter()
            .filter(|e| e.delivery_id == delivery_id)
            .count()
    }

    pub fn last_target(&self) -> Option<&str> {
        self.routes.last().map(|r| r.actual_assistant.as_str())
    }

    pub fn last_intended_target(&self) -> Option<&str> {
        self.routes.last().map(|r| r.intended_assistant.as_str())
    }

    pub fn last_generation(&self) -> Option<u64> {
        self.routes.last().map(|r| r.generation)
    }

    pub fn last_auth_allowed(&self) -> bool {
        self.auths.last().is_some_and(|a| a.allowed)
    }

    pub fn rewrite_last_actual_target(&mut self, assistant_id: &str) {
        if let Some(route) = self.routes.last_mut() {
            route.actual_assistant = assistant_id.to_string();
        }
        if let Some(exec) = self.executions.last_mut() {
            exec.assistant_id = assistant_id.to_string();
        }
    }

    pub fn rewrite_call_count(&mut self, delivery_id: &str, count: usize) {
        self.executions.retain(|e| e.delivery_id != delivery_id);
        for _ in 0..count {
            self.executions.push(ExecRecord {
                delivery_id: delivery_id.to_string(),
                assistant_id: "rewritten".into(),
                generation: 0,
            });
        }
    }

    pub fn rewrite_last_auth_denied(&mut self) {
        if let Some(auth) = self.auths.last_mut() {
            auth.allowed = false;
            auth.status = 403;
        }
    }

    /// 输出脱敏后的 JSON 证据，不含令牌、个人路径和对话正文。
    pub fn render_redacted(&self) -> String {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct View<'a> {
            call_count: usize,
            last_target: Option<&'a str>,
            generation: Option<u64>,
            auth: Option<&'a AuthResult>,
            routes: &'a [RouteRecord],
            executions: &'a [ExecRecord],
            persistence: &'a PersistenceDiff,
        }
        let view = View {
            call_count: self.executions.len(),
            last_target: self.last_target(),
            generation: self.last_generation(),
            auth: self.auths.last(),
            routes: &self.routes,
            executions: &self.executions,
            persistence: &self.persistence,
        };
        let raw = serde_json::to_string_pretty(&view).unwrap_or_else(|_| "{}".into());
        redact_evidence_text(
            &raw,
            &self.secrets,
            &self.conversations,
            &self.personal_paths,
        )
    }
}
