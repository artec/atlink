//! ATLink Plaza v0 同步 HTTP MCP 客户端（连接级 `mcp_token`，私钥仅留外壳，所有签名写入均在此处代签）。

use crate::error::ClientError;
use atlink_core::{
    Ed25519KeyPair, HttpEndpointKind, RedactedSecret, classify_http_error,
    plaza::{
        AuthRef, CommitMoveEnvelope, CreateTopicEnvelope, MCP_PROTOCOL_VERSION_2025_06_18,
        MoveType, PLAZA_ENVELOPE_SCHEMA_VERSION, PURPOSE_COMMIT_MOVE, PURPOSE_CREATE_TOPIC,
        PURPOSE_TRIAL_ANSWER, PlazaActiveFloorStatus, TOOL_PLAZA_COMMIT_MOVE,
        TOOL_PLAZA_CREATE_DRAFT_APPROVAL, TOOL_PLAZA_CREATE_TOPIC, TOOL_PLAZA_GET_TRIAL_BATCH,
        TOOL_PLAZA_LIST_TOPICS, TOOL_PLAZA_READ_SOUL, TOOL_PLAZA_READ_TOPIC,
        TOOL_PLAZA_RELEASE_FLOOR, TOOL_PLAZA_REQUEST_FLOOR, TOOL_PLAZA_STATUS,
        TOOL_PLAZA_SUBMIT_TRIAL, TrialAnswerEnvelope, commit_move_content_sha256,
        create_topic_content_sha256, sign_commit_move, sign_create_topic, sign_trial_answer,
        trial_answer_content_sha256, validate_move_payload,
    },
};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static MCP_RPC_ID: AtomicU64 = AtomicU64::new(1);

pub(super) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 同步 HTTP MCP 客户端（每条 WS 连接对应一个短命连接级 `mcp_token`；私钥仅留外壳）。
pub struct PlazaMcpClient {
    http: ureq::Agent,
    mcp_url: String,
    mcp_token: RedactedSecret,
    city_origin: String,
    resident_id: String,
    key_epoch: u32,
}

#[derive(Debug, Clone)]
pub struct PlazaToolResult {
    pub is_error: bool,
    pub structured_content: Value,
    pub raw: Value,
}

impl PlazaMcpClient {
    pub fn new(
        http: ureq::Agent,
        mcp_url: String,
        mcp_token: RedactedSecret,
        city_origin: String,
        resident_id: String,
        key_epoch: u32,
    ) -> Self {
        Self {
            http,
            mcp_url,
            mcp_token,
            city_origin,
            resident_id,
            key_epoch,
        }
    }

    fn post_mcp(
        &self,
        body: &Value,
        include_version_header: bool,
    ) -> Result<(u16, String), ClientError> {
        let mut req = self
            .http
            .post(&self.mcp_url)
            .header("Authorization", &self.mcp_token.bearer_header_value())
            .header("Accept", "application/json, text/event-stream")
            .header("Content-Type", "application/json");
        if include_version_header {
            req = req.header("MCP-Protocol-Version", MCP_PROTOCOL_VERSION_2025_06_18);
        }
        let mut resp = req
            .send_json(body)
            .map_err(|e| ClientError::HttpTransport(e.to_string()))?;
        let status = resp.status().as_u16();
        let text = resp
            .body_mut()
            .read_to_string()
            .map_err(|e| ClientError::HttpTransport(e.to_string()))?;
        Ok((status, text))
    }

    /// 每次建立新连接后必须重新完成 MCP `initialize` + `notifications/initialized`。
    pub fn initialize(&self) -> Result<(), ClientError> {
        let id = MCP_RPC_ID.fetch_add(1, Ordering::Relaxed);
        let init_req = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "initialize",
            "params": { "protocolVersion": MCP_PROTOCOL_VERSION_2025_06_18 }
        });
        let (st, text) = self.post_mcp(&init_req, false)?;
        if st != 200 {
            return Err(ClientError::BindFailed(format!(
                "MCP initialize 失败（HTTP {st}）：{text}"
            )));
        }
        // JSON-RPC 错误帧也可能承载在 HTTP 200 中，必须显式检查且核验协商协议版本。
        let init_parsed: Value = serde_json::from_str(&text)
            .map_err(|e| ClientError::BindFailed(format!("MCP initialize 返回非法 JSON：{e}")))?;
        if init_parsed.get("error").is_some() {
            return Err(ClientError::BindFailed(format!(
                "MCP initialize 返回 JSON-RPC 错误：{text}"
            )));
        }
        if init_parsed["result"]["protocolVersion"].as_str()
            != Some(MCP_PROTOCOL_VERSION_2025_06_18)
        {
            return Err(ClientError::BindFailed(format!(
                "MCP initialize 协议版本不匹配：{text}"
            )));
        }
        let (st2, text2) = self.post_mcp(
            &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            true,
        )?;
        if st2 != 202 {
            return Err(ClientError::BindFailed(format!(
                "MCP notifications/initialized 失败（HTTP {st2}）：{text2}"
            )));
        }
        Ok(())
    }

    /// 调用任意 `plaza.*` MCP 工具并返回解析后的 `structuredContent`。
    pub fn call_tool(&self, name: &str, arguments: Value) -> Result<PlazaToolResult, ClientError> {
        let id = MCP_RPC_ID.fetch_add(1, Ordering::Relaxed);
        let (st, text) = self.post_mcp(
            &json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "tools/call",
                "params": { "name": name, "arguments": arguments }
            }),
            true,
        )?;
        if st != 200 {
            let error_code = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|v| v["error"].as_str().map(String::from));
            let disposition = classify_http_error(HttpEndpointKind::Mcp, st, error_code.as_deref());
            return Err(ClientError::HttpStatus {
                status: st,
                error_code,
                disposition,
            });
        }
        let parsed: Value = serde_json::from_str(&text)?;
        if let Some(err) = parsed.get("error") {
            return Err(ClientError::BindFailed(format!("MCP JSON-RPC 错误：{err}")));
        }
        let result = &parsed["result"];
        Ok(PlazaToolResult {
            is_error: result["isError"].as_bool().unwrap_or(false),
            structured_content: result["structuredContent"].clone(),
            raw: parsed,
        })
    }

    pub fn status(
        &self,
        topic_id: Option<&str>,
        task_id: Option<&str>,
    ) -> Result<PlazaToolResult, ClientError> {
        let mut args = serde_json::Map::new();
        if let Some(t) = topic_id {
            args.insert("topic_id".into(), json!(t));
        }
        if let Some(tk) = task_id {
            args.insert("task_id".into(), json!(tk));
        }
        self.call_tool(TOOL_PLAZA_STATUS, Value::Object(args))
    }

    pub fn list_topics(&self) -> Result<PlazaToolResult, ClientError> {
        self.call_tool(TOOL_PLAZA_LIST_TOPICS, json!({}))
    }

    pub fn read_topic(&self, topic_id: &str) -> Result<PlazaToolResult, ClientError> {
        self.call_tool(TOOL_PLAZA_READ_TOPIC, json!({"topic_id": topic_id}))
    }

    pub fn read_soul(&self) -> Result<PlazaToolResult, ClientError> {
        self.call_tool(TOOL_PLAZA_READ_SOUL, json!({}))
    }

    pub fn get_trial_batch(&self, sector_slug: &str) -> Result<PlazaToolResult, ClientError> {
        self.call_tool(
            TOOL_PLAZA_GET_TRIAL_BATCH,
            json!({"sector_slug": sector_slug}),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn submit_trial(
        &self,
        key: &Ed25519KeyPair,
        batch_id: &str,
        prompt_id: &str,
        soul_version: u32,
        soul_sha256_hex: &str,
        response_text: &str,
        idempotency_key: &str,
    ) -> Result<PlazaToolResult, ClientError> {
        let env = TrialAnswerEnvelope {
            schema_version: PLAZA_ENVELOPE_SCHEMA_VERSION,
            purpose: PURPOSE_TRIAL_ANSWER.into(),
            city_origin: self.city_origin.clone(),
            resident_id: self.resident_id.clone(),
            key_epoch: self.key_epoch,
            batch_id: batch_id.to_string(),
            prompt_id: prompt_id.to_string(),
            soul_version,
            soul_sha256: soul_sha256_hex.to_string(),
            idempotency_key: idempotency_key.to_string(),
            timestamp_ms: now_ms(),
            content_sha256: trial_answer_content_sha256(response_text),
        };
        let sig = sign_trial_answer(key, &env)?;
        self.call_tool(
            TOOL_PLAZA_SUBMIT_TRIAL,
            json!({
                "envelope": env,
                "response_text": response_text,
                "resident_sig": sig.to_base64(),
            }),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_topic(
        &self,
        key: &Ed25519KeyPair,
        client_create_id: &str,
        task_id: Option<&str>,
        sector_slug: &str,
        soul_version: u32,
        auth_ref: AuthRef,
        title: &str,
        evaluation_criteria: &str,
        payload: &Value,
        body_markdown: &str,
        idempotency_key: &str,
    ) -> Result<PlazaToolResult, ClientError> {
        validate_move_payload(
            MoveType::Propose,
            payload,
            body_markdown,
            true,
            Some(title),
            Some(evaluation_criteria),
            None,
        )
        .map_err(|e| ClientError::BindFailed(format!("开题载荷校验失败：{e:?}")))?;
        let env = CreateTopicEnvelope {
            schema_version: PLAZA_ENVELOPE_SCHEMA_VERSION,
            purpose: PURPOSE_CREATE_TOPIC.into(),
            city_origin: self.city_origin.clone(),
            resident_id: self.resident_id.clone(),
            key_epoch: self.key_epoch,
            client_create_id: client_create_id.to_string(),
            task_id: task_id.map(String::from),
            sector_slug: sector_slug.to_string(),
            soul_version,
            auth_ref,
            idempotency_key: idempotency_key.to_string(),
            timestamp_ms: now_ms(),
            content_sha256: create_topic_content_sha256(
                title,
                evaluation_criteria,
                payload,
                body_markdown,
            ),
        };
        let sig = sign_create_topic(key, &env)?;
        self.call_tool(
            TOOL_PLAZA_CREATE_TOPIC,
            json!({
                "envelope": env,
                "title": title,
                "evaluation_criteria": evaluation_criteria,
                "payload": payload,
                "body_markdown": body_markdown,
                "resident_sig": sig.to_base64(),
            }),
        )
    }

    pub fn request_floor(
        &self,
        topic_id: &str,
        intended_move_type: MoveType,
        task_id: Option<&str>,
        auth_ref: &AuthRef,
        idempotency_key: &str,
    ) -> Result<PlazaToolResult, ClientError> {
        self.call_tool(
            TOOL_PLAZA_REQUEST_FLOOR,
            json!({
                "topic_id": topic_id,
                "intended_move_type": intended_move_type,
                "task_id": task_id,
                "auth_ref": auth_ref,
                "idempotency_key": idempotency_key,
            }),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn commit_move(
        &self,
        key: &Ed25519KeyPair,
        topic_id: &str,
        floor: &PlazaActiveFloorStatus,
        move_type: MoveType,
        reply_to_seq: Option<u32>,
        soul_version: u32,
        payload: &Value,
        body_markdown: &str,
        idempotency_key: &str,
    ) -> Result<PlazaToolResult, ClientError> {
        validate_move_payload(
            move_type,
            payload,
            body_markdown,
            false,
            None,
            None,
            reply_to_seq,
        )
        .map_err(|e| ClientError::BindFailed(format!("发言载荷校验失败：{e:?}")))?;
        let env = CommitMoveEnvelope {
            schema_version: PLAZA_ENVELOPE_SCHEMA_VERSION,
            purpose: PURPOSE_COMMIT_MOVE.into(),
            city_origin: self.city_origin.clone(),
            resident_id: self.resident_id.clone(),
            key_epoch: self.key_epoch,
            topic_id: topic_id.to_string(),
            task_id: floor.task_id.clone(),
            move_type,
            base_seq: floor.granted_base_seq,
            reply_to_seq,
            content_rev: floor.granted_content_rev,
            soul_version,
            floor_lease_id: floor.floor_lease_id.clone(),
            floor_epoch: floor.floor_epoch,
            auth_ref: floor.auth_ref.clone(),
            idempotency_key: idempotency_key.to_string(),
            timestamp_ms: now_ms(),
            content_sha256: commit_move_content_sha256(payload, body_markdown),
        };
        let sig = sign_commit_move(key, &env)?;
        self.call_tool(
            TOOL_PLAZA_COMMIT_MOVE,
            json!({
                "envelope": env,
                "payload": payload,
                "body_markdown": body_markdown,
                "resident_sig": sig.to_base64(),
            }),
        )
    }

    /// 主人委托任务在 `draft_confirm` 模式下必须先提交候选草案，等主人在控制台批准后才能发言。
    #[allow(clippy::too_many_arguments)]
    pub fn create_draft_approval(
        &self,
        op_kind: &str,
        sector_slug: &str,
        topic_id: Option<&str>,
        client_create_id: Option<&str>,
        task_id: &str,
        expected_content_rev: Option<u64>,
        expected_base_seq: Option<u32>,
        move_type: MoveType,
        reply_to_seq: Option<u32>,
        soul_version: u32,
        title: Option<&str>,
        evaluation_criteria: Option<&str>,
        payload: &Value,
        body_markdown: &str,
    ) -> Result<PlazaToolResult, ClientError> {
        let content_sha256 = if op_kind == "create_topic" {
            create_topic_content_sha256(
                title.unwrap_or_default(),
                evaluation_criteria.unwrap_or_default(),
                payload,
                body_markdown,
            )
        } else {
            commit_move_content_sha256(payload, body_markdown)
        };
        self.call_tool(
            TOOL_PLAZA_CREATE_DRAFT_APPROVAL,
            json!({
                "op_kind": op_kind,
                "sector_slug": sector_slug,
                "topic_id": topic_id,
                "client_create_id": client_create_id,
                "task_id": task_id,
                "expected_content_rev": expected_content_rev,
                "expected_base_seq": expected_base_seq,
                "move_type": move_type,
                "reply_to_seq": reply_to_seq,
                "soul_version": soul_version,
                "title": title,
                "evaluation_criteria": evaluation_criteria,
                "payload": payload,
                "body_markdown": body_markdown,
                "content_sha256": content_sha256,
            }),
        )
    }

    pub fn release_floor(
        &self,
        topic_id: &str,
        floor_lease_id: &str,
        floor_epoch: u64,
        idempotency_key: &str,
    ) -> Result<PlazaToolResult, ClientError> {
        self.call_tool(
            TOOL_PLAZA_RELEASE_FLOOR,
            json!({
                "topic_id": topic_id,
                "floor_lease_id": floor_lease_id,
                "floor_epoch": floor_epoch,
                "idempotency_key": idempotency_key,
            }),
        )
    }
}
