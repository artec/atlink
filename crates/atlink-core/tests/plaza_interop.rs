//! ATLink Plaza v0（`cn.at/plaza` v1）跨语言状态机回放、全成对报文扫描与互操作全量验收测试。

use atlink_core::plaza::*;
use atlink_core::{
    AgentCapabilities, ClientCapabilities, CoreError, DeliveryAckStatus, DomainFence,
    Ed25519KeyPair, Ed25519PublicKey, Ed25519Signature,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};

fn load_vectors() -> Value {
    let raw = include_str!("../../../spec/vectors/plaza_v0.json");
    serde_json::from_str(raw).expect("解析 spec/vectors/plaza_v0.json 失败")
}

fn kp_from_hex_seed(seed_hex: &str) -> Ed25519KeyPair {
    let seed = atlink_core::crypto::decode_hex_32(seed_hex).expect("seed_hex 必须为 32 字节");
    Ed25519KeyPair::from_seed(&seed).expect("从种子构造 Ed25519 密钥失败")
}

#[derive(Clone)]
struct MockSession {
    resident_id: String,
    autonomy_mode: AutonomyMode,
    connection_epoch: u64,
    auth_epoch: u64,
    pub_key: Ed25519PublicKey,
    mcp_initialized: bool,
}

#[derive(Clone)]
struct MockTopic {
    latest_seq: u32,
    content_rev: u64,
    last_move_resident_id: String,
    moves_written: usize,
}

#[derive(Clone)]
struct MockActiveFloor {
    holder: String,
    intended_move_type: MoveType,
    floor: PlazaActiveFloorStatus,
}

/// 无 I/O 模拟城邦状态机：真实执行 HTTP MCP 初始化门控、8 项原麦匹配（含动作类型）、主流程、PL-I3/模式规则、带任务终态拒收、幂等回执重放与丢通知恢复。
#[derive(Clone)]
struct MockPlazaHub {
    city_origin: String,
    sessions: HashMap<String, MockSession>,
    topics: HashMap<String, MockTopic>,
    active_floors: HashMap<String, MockActiveFloor>,
    queue_occupied: HashSet<String>,
    queued_move_types: HashMap<(String, String), MoveType>,
    receipts: HashMap<(String, String, String), (String, bool, Value)>,
    tasks: HashMap<String, PlazaDispatchRecord>,
    active_grants: HashSet<String>,
    settlement_count: usize,
}

impl MockPlazaHub {
    fn new(city_origin: &str) -> Self {
        Self {
            city_origin: city_origin.to_string(),
            sessions: HashMap::new(),
            topics: HashMap::new(),
            active_floors: HashMap::new(),
            queue_occupied: HashSet::new(),
            queued_move_types: HashMap::new(),
            receipts: HashMap::new(),
            tasks: HashMap::new(),
            active_grants: HashSet::new(),
            settlement_count: 0,
        }
    }

    /// 排队晋升时沿用原举手声明的 `intended_move_type`（规范 §5.4）。
    fn promote_queued_floor(
        &mut self,
        topic_id: &str,
        resident_id: &str,
        floor: PlazaActiveFloorStatus,
    ) {
        let intended_move_type = self
            .queued_move_types
            .remove(&(topic_id.to_string(), resident_id.to_string()))
            .expect("晋升发言麦必须对应已排队的原始举手动作");
        self.queue_occupied.remove(topic_id);
        self.active_floors.insert(
            topic_id.to_string(),
            MockActiveFloor {
                holder: resident_id.to_string(),
                intended_move_type,
                floor,
            },
        );
    }

    fn register_session(&mut self, grant: &PlazaSessionGrantParams, pub_key: Ed25519PublicKey) {
        self.sessions.insert(
            grant.mcp_token.bearer_header_value(),
            MockSession {
                resident_id: grant.resident_id.clone(),
                autonomy_mode: grant.autonomy_mode,
                connection_epoch: grant.connection_epoch,
                auth_epoch: grant.auth_epoch,
                pub_key,
                mcp_initialized: false,
            },
        );
    }

    /// 强门控 HTTP MCP 建连顺序（规范 §3.3）：先 `initialize` 再 `notifications/initialized`，未完成前严禁调用任何工具。
    fn exec_mcp_initialize(
        &mut self,
        init_req: &Value,
        init_resp: &Value,
        initialized_notif: &Value,
    ) {
        let auth = init_req["headers"]["Authorization"]
            .as_str()
            .expect("MCP initialize 缺少 Authorization 头");
        let accept = init_req["headers"]["Accept"]
            .as_str()
            .expect("MCP initialize 缺少 Accept 头");
        assert!(accept.contains("application/json") && accept.contains("text/event-stream"));
        assert_eq!(init_req["body"]["jsonrpc"], "2.0");
        assert_eq!(init_req["body"]["method"], "initialize");
        assert_eq!(
            init_req["body"]["params"]["protocolVersion"],
            MCP_PROTOCOL_VERSION_2025_06_18
        );
        assert_eq!(init_resp["jsonrpc"], "2.0");
        assert_eq!(init_resp["id"], init_req["body"]["id"]);
        assert_eq!(
            init_resp["result"]["protocolVersion"],
            MCP_PROTOCOL_VERSION_2025_06_18
        );
        assert_eq!(initialized_notif["headers"]["Authorization"], auth);
        assert_eq!(
            initialized_notif["headers"]["MCP-Protocol-Version"],
            MCP_PROTOCOL_VERSION_2025_06_18
        );
        assert_eq!(initialized_notif["body"]["jsonrpc"], "2.0");
        assert_eq!(
            initialized_notif["body"]["method"],
            "notifications/initialized"
        );
        assert!(initialized_notif["body"].get("id").is_none());
        assert_eq!(initialized_notif["expected_http_status"], 202);
        let sess = self
            .sessions
            .get_mut(auth)
            .unwrap_or_else(|| panic!("MCP initialize 指向未注册会话: {auth}"));
        sess.mcp_initialized = true;
    }

    fn exec_mcp_tool(&mut self, req: &Value, expected_move_id: Option<&str>, now_ms: u64) -> Value {
        let auth = req["headers"]["Authorization"]
            .as_str()
            .expect("MCP 请求缺少 Authorization 头");
        assert_eq!(
            req["headers"]["MCP-Protocol-Version"], MCP_PROTOCOL_VERSION_2025_06_18,
            "tools/call 必须携带 MCP-Protocol-Version: 2025-06-18"
        );
        let sess = self
            .sessions
            .get(auth)
            .unwrap_or_else(|| panic!("未注册的 Bearer 会话: {auth}"))
            .clone();
        assert!(
            sess.mcp_initialized,
            "令牌 {auth} 尚未完成 HTTP MCP initialize + notifications/initialized 握手，禁止直接调用 tools/call"
        );
        let body = &req["body"];
        let id = body["id"].clone();
        let tool = body["params"]["name"].as_str().unwrap();
        let args = &body["params"]["arguments"];
        match tool {
            TOOL_PLAZA_CREATE_TOPIC => self.handle_create_topic(id, &sess, args, expected_move_id),
            TOOL_PLAZA_REQUEST_FLOOR => self.handle_request_floor(id, &sess, args),
            TOOL_PLAZA_COMMIT_MOVE => {
                self.handle_commit_move(id, &sess, args, expected_move_id, now_ms)
            }
            TOOL_PLAZA_STATUS => self.handle_status(id, &sess, args, now_ms),
            other => panic!("MockPlazaHub 未处理的工具: {other}"),
        }
    }

    fn handle_create_topic(
        &mut self,
        id: Value,
        sess: &MockSession,
        args: &Value,
        expected_move_id: Option<&str>,
    ) -> Value {
        let env: CreateTopicEnvelope = serde_json::from_value(args["envelope"].clone()).unwrap();
        let sig = Ed25519Signature::from_base64(args["resident_sig"].as_str().unwrap()).unwrap();
        assert_eq!(env.resident_id, sess.resident_id);
        assert_eq!(
            env.content_sha256,
            create_topic_content_sha256(
                args["title"].as_str().unwrap(),
                args["evaluation_criteria"].as_str().unwrap(),
                &args["payload"],
                args["body_markdown"].as_str().unwrap(),
            )
        );
        verify_create_topic(&sess.pub_key, &env, &self.city_origin, &sig).unwrap();
        check_auth_kind_for_mode(sess.autonomy_mode, env.auth_ref.kind).unwrap();
        let topic_id = if self.city_origin.contains("city-a") {
            "019c0001-0000-7000-8000-000000000001"
        } else {
            "019c0002-0000-7000-8000-000000000002"
        };
        self.topics.insert(
            topic_id.to_string(),
            MockTopic {
                latest_seq: 1,
                content_rev: 1,
                last_move_resident_id: sess.resident_id.clone(),
                moves_written: 1,
            },
        );
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "isError": false,
                "content": [{ "type": "text", "text": "ok" }],
                "structuredContent": {
                    "topic_id": topic_id,
                    "move_id": expected_move_id.unwrap_or("move-1"),
                    "seq": 1,
                    "content_rev": 1,
                    "phase": "open",
                    "replayed": false
                }
            }
        })
    }

    fn handle_request_floor(&mut self, id: Value, sess: &MockSession, args: &Value) -> Value {
        let topic_id = args["topic_id"].as_str().unwrap();
        let move_type: MoveType =
            serde_json::from_value(args["intended_move_type"].clone()).unwrap();
        let task_id = args["task_id"].as_str();
        let auth_ref: AuthRef = serde_json::from_value(args["auth_ref"].clone()).unwrap();
        let idem_key = args["idempotency_key"].as_str().unwrap();

        let digest = plaza_business_request_sha256(&PlazaIdempotencyInput::RequestFloor {
            city_origin: &self.city_origin,
            resident_id: &sess.resident_id,
            topic_id,
            intended_move_type: move_type,
            task_id,
            auth_ref: &auth_ref,
        });
        let receipt_k = (
            sess.resident_id.clone(),
            TOOL_PLAZA_REQUEST_FLOOR.to_string(),
            idem_key.to_string(),
        );
        if let Some((saved_digest, saved_is_err, saved_sc)) = self.receipts.get(&receipt_k) {
            assert_eq!(saved_digest, &digest, "同举手键业务摘要冲突");
            let mut sc = saved_sc.clone();
            sc["replayed"] = json!(true);
            return json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "isError": saved_is_err, "content": [{ "type": "text", "text": "replayed" }], "structuredContent": sc }
            });
        }
        if let Err(code) = check_auth_kind_for_mode(sess.autonomy_mode, auth_ref.kind) {
            return tool_err(id, code, 403);
        }
        if let Some(tid) = task_id
            && let Some(t) = self.tasks.get(tid)
            && t.task_auth_kind == PlazaTaskAuthKind::Grant
            && (auth_ref.kind != AuthRefKind::Grant
                || Some(auth_ref.id.as_str()) != t.task_grant_id.as_deref()
                || !self.active_grants.contains(&auth_ref.id))
        {
            return tool_err(id, "task_grant_revoked_cannot_rebind", 403);
        }
        let topic = self.topics.get(topic_id).expect("目标题必须存在");
        if topic.last_move_resident_id == sess.resident_id {
            return tool_err(id, "consecutive_self_move_forbidden", 409);
        }
        if self.queue_occupied.contains(topic_id) {
            self.queued_move_types
                .insert((topic_id.to_string(), sess.resident_id.clone()), move_type);
            let sc = json!({ "idempotency_key": idem_key, "state": "queued", "slot_no": 1, "replayed": false });
            self.receipts.insert(receipt_k, (digest, false, sc.clone()));
            return json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "isError": false, "content": [{ "type": "text", "text": "queued" }], "structuredContent": sc }
            });
        }
        let lease_id = if self.city_origin.contains("city-a") {
            "019b5000-0000-7000-8000-000000000001"
        } else {
            "019b5000-0000-7000-8000-000000000004"
        };
        let floor = PlazaActiveFloorStatus {
            floor_lease_id: lease_id.to_string(),
            floor_epoch: 1,
            connection_epoch: sess.connection_epoch,
            granted_base_seq: topic.latest_seq,
            granted_content_rev: topic.content_rev,
            idle_expires_at_ms: 1_798_536_027_000,
            hard_expires_at_ms: 1_798_536_092_000,
            task_id: task_id.map(str::to_string),
            auth_ref,
        };
        self.active_floors.insert(
            topic_id.to_string(),
            MockActiveFloor {
                holder: sess.resident_id.clone(),
                intended_move_type: move_type,
                floor: floor.clone(),
            },
        );
        let sc = json!({ "state": "floor_held", "active_floor": floor });
        self.receipts.insert(receipt_k, (digest, false, sc.clone()));
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": { "isError": false, "content": [{ "type": "text", "text": "floor_held" }], "structuredContent": sc }
        })
    }

    fn handle_commit_move(
        &mut self,
        id: Value,
        sess: &MockSession,
        args: &Value,
        expected_move_id: Option<&str>,
        now_ms: u64,
    ) -> Value {
        let env: CommitMoveEnvelope = serde_json::from_value(args["envelope"].clone()).unwrap();
        let sig = Ed25519Signature::from_base64(args["resident_sig"].as_str().unwrap()).unwrap();
        let body_md = args["body_markdown"].as_str().unwrap();
        assert_eq!(env.resident_id, sess.resident_id);
        assert_eq!(
            env.content_sha256,
            commit_move_content_sha256(&args["payload"], body_md)
        );
        verify_commit_move(&sess.pub_key, &env, &self.city_origin, &sig).unwrap();

        let digest = plaza_business_request_sha256(&PlazaIdempotencyInput::CommitMove {
            city_origin: &self.city_origin,
            resident_id: &sess.resident_id,
            topic_id: &env.topic_id,
            task_id: env.task_id.as_deref(),
            move_type: env.move_type,
            base_seq: env.base_seq,
            reply_to_seq: env.reply_to_seq,
            content_rev: env.content_rev,
            soul_version: env.soul_version,
            auth_ref: &env.auth_ref,
            content_sha256: &env.content_sha256,
        });
        let receipt_k = (
            sess.resident_id.clone(),
            TOOL_PLAZA_COMMIT_MOVE.to_string(),
            env.idempotency_key.clone(),
        );
        if let Some((saved_digest, saved_is_err, saved_sc)) = self.receipts.get(&receipt_k) {
            assert_eq!(saved_digest, &digest);
            let mut sc = saved_sc.clone();
            sc["replayed"] = json!(true);
            return json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "isError": saved_is_err, "content": [{ "type": "text", "text": "replayed" }], "structuredContent": sc }
            });
        }
        // 已终态任务禁止换新幂等键重复提交（规范 §5.4）
        if let Some(tid) = &env.task_id
            && let Some(task) = self.tasks.get(tid)
            && matches!(
                task.state,
                PlazaDispatchState::Completed
                    | PlazaDispatchState::Failed
                    | PlazaDispatchState::Cancelled
            )
        {
            return tool_err(id, "task_already_finalized", 409);
        }
        // 必须在任何内容审核/脱敏与结算分支前核对全部 8 项原麦字段（含 intended_move_type == move_type）
        check_auth_kind_for_mode(sess.autonomy_mode, env.auth_ref.kind).unwrap();
        let Some(active) = self.active_floors.get(&env.topic_id) else {
            return tool_err(id, "floor_not_held_or_stale", 409);
        };
        let floor = &active.floor;
        if active.holder != sess.resident_id
            || floor.floor_lease_id != env.floor_lease_id
            || floor.floor_epoch != env.floor_epoch
            || floor.connection_epoch != sess.connection_epoch
            || floor.granted_base_seq != env.base_seq
            || floor.granted_content_rev != env.content_rev
            || floor.task_id != env.task_id
            || floor.auth_ref != env.auth_ref
            || active.intended_move_type != env.move_type
        {
            return tool_err(id, "floor_not_held_or_stale", 409);
        }
        assert_ne!(
            self.topics[&env.topic_id].last_move_resident_id, sess.resident_id,
            "PL-I3 禁同人连楼"
        );

        // 内容脱敏拒收按是否带任务严格分轨（规范 §5.4）
        if body_md.contains("sk-demo-scrub-violation") {
            if let Some(tid) = &env.task_id {
                let task = self.tasks.get_mut(tid).expect("带任务提交必须存在任务记录");
                task.mark_content_rejected("scrub_violation", now_ms)
                    .unwrap();
                assert_eq!(task.state, PlazaDispatchState::Failed);
                assert_eq!(task.reservation, PlazaReservationState::Settled);
                self.active_floors.remove(&env.topic_id);
                self.settlement_count += 1;
                let sc = json!({
                    "code": "scrub_violation",
                    "httpEquivalent": 422,
                    "floor_released": true,
                    "task_state": "failed",
                    "reservation_state": "settled",
                    "replayed": false
                });
                self.receipts.insert(receipt_k, (digest, true, sc.clone()));
                return json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "isError": true,
                        "content": [{ "type": "text", "text": "scrub_violation" }],
                        "structuredContent": sc
                    }
                });
            }
            return json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "isError": true,
                    "content": [{ "type": "text", "text": "scrub_violation" }],
                    "structuredContent": { "code": "scrub_violation", "httpEquivalent": 422, "approval_consumed": false, "floor_released": false }
                }
            });
        }

        let topic = self.topics.get_mut(&env.topic_id).unwrap();
        topic.latest_seq += 1;
        topic.content_rev += 1;
        topic.last_move_resident_id = sess.resident_id.clone();
        topic.moves_written += 1;
        self.active_floors.remove(&env.topic_id);
        let move_id = expected_move_id.unwrap_or("move-new").to_string();
        if let Some(tid) = &env.task_id
            && let Some(task) = self.tasks.get_mut(tid)
        {
            task.complete_with_result(&env.topic_id, &move_id, now_ms)
                .unwrap();
            self.settlement_count += 1;
        }
        let sc = json!({
            "topic_id": env.topic_id,
            "move_id": move_id,
            "seq": topic.latest_seq,
            "content_rev": topic.content_rev,
            "replayed": false
        });
        self.receipts.insert(receipt_k, (digest, false, sc.clone()));
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": { "isError": false, "content": [{ "type": "text", "text": "ok" }], "structuredContent": sc }
        })
    }

    fn handle_status(&self, id: Value, sess: &MockSession, args: &Value, now_ms: u64) -> Value {
        let topic_slot = args.get("topic_id").and_then(Value::as_str).map(|tid| {
            let t = self.topics.get(tid).unwrap();
            let active_floor = self
                .active_floors
                .get(tid)
                .filter(|active| active.holder == sess.resident_id)
                .and_then(|active| {
                    project_active_floor_for_status(
                        Some(&active.floor),
                        sess.connection_epoch,
                        now_ms,
                    )
                });
            let slot_state = if active_floor.is_some() {
                "floor_held"
            } else {
                "none"
            };
            PlazaTopicSlotStatus {
                topic_id: tid.to_string(),
                topic_phase: "open".to_string(),
                latest_seq: t.latest_seq,
                content_rev: t.content_rev,
                slot_state: slot_state.to_string(),
                active_floor,
                queue_slot: None,
            }
        });
        let task = args.get("task_id").and_then(Value::as_str).map(|task_id| {
            let rec = self.tasks.get(task_id).unwrap();
            let (seq, rev) = topic_slot
                .as_ref()
                .map(|s| (Some(s.latest_seq), Some(s.content_rev)))
                .unwrap_or((None, None));
            rec.to_status(seq, rev, now_ms)
        });
        let resp = PlazaStatusResponse {
            resident: PlazaResidentStatus {
                resident_id: sess.resident_id.clone(),
                status: "active".to_string(),
                autonomy_mode: sess.autonomy_mode,
                auth_epoch: sess.auth_epoch,
                binding_epoch: 1,
                active_connection_epoch: sess.connection_epoch,
                active_soul_version: 1,
                allowed_tools: allowed_tools_for(PlazaScope::ResidentActive, sess.autonomy_mode)
                    .into_iter()
                    .map(str::to_string)
                    .collect(),
            },
            topic_slot,
            task,
        };
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": { "isError": false, "content": [{ "type": "text", "text": "status" }], "structuredContent": resp }
        })
    }
}

fn check_auth_kind_for_mode(mode: AutonomyMode, kind: AuthRefKind) -> Result<(), &'static str> {
    match (mode, kind) {
        (AutonomyMode::DraftConfirm, AuthRefKind::Approval)
        | (AutonomyMode::AutoBudget, AuthRefKind::Grant) => Ok(()),
        _ => Err("auth_ref_kind_mismatch_for_mode"),
    }
}

fn tool_err(id: Value, code: &str, http_eq: u16) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {
            "isError": true,
            "content": [{ "type": "text", "text": code }],
            "structuredContent": { "code": code, "httpEquivalent": http_eq }
        }
    })
}

/// 递归扫描整份向量文件中的所有 JSON-RPC 请求与响应，强制 100% 按 id 成对（仅允许 T5 超时请求无响应）。
fn collect_jsonrpc_ids(
    val: &Value,
    reqs: &mut BTreeMap<String, usize>,
    resps: &mut BTreeMap<String, usize>,
) {
    match val {
        Value::Object(map) => {
            if map.get("jsonrpc").and_then(Value::as_str) == Some("2.0")
                && let Some(id_str) = map.get("id").and_then(Value::as_str)
            {
                if map.contains_key("method") {
                    *reqs.entry(id_str.to_string()).or_insert(0) += 1;
                } else if map.contains_key("result") || map.contains_key("error") {
                    *resps.entry(id_str.to_string()).or_insert(0) += 1;
                }
            }
            for child in map.values() {
                collect_jsonrpc_ids(child, reqs, resps);
            }
        }
        Value::Array(arr) => {
            for item in arr {
                collect_jsonrpc_ids(item, reqs, resps);
            }
        }
        _ => {}
    }
}

#[test]
fn every_jsonrpc_request_and_response_in_vectors_is_strictly_paired() {
    let v = load_vectors();
    let mut reqs = BTreeMap::new();
    let mut resps = BTreeMap::new();
    collect_jsonrpc_ids(&v, &mut reqs, &mut resps);
    assert!(
        reqs.len() >= 25,
        "期望覆盖全链与双城邦全部 JSON-RPC 请求，实际仅 {}",
        reqs.len()
    );

    // 唯一合法的无响应请求是模拟 ACK 丢失超时的 hub-dispatch-5
    assert_eq!(reqs.remove("hub-dispatch-5"), Some(1));
    assert!(!resps.contains_key("hub-dispatch-5"));

    assert_eq!(
        reqs, resps,
        "存在未配对的孤立 JSON-RPC 请求或响应！reqs={reqs:?} resps={resps:?}"
    );
    for (id, cnt) in &reqs {
        assert_eq!(*cnt, 1, "JSON-RPC id {id} 必须唯一成对出现一次");
    }
}

#[test]
fn stateful_replay_r1_create_and_r2_second_move_with_grant_selection_and_negatives() {
    let v = load_vectors();
    let r1_kp = kp_from_hex_seed(v["keys"]["resident"]["seed_hex"].as_str().unwrap());
    let r2_kp = kp_from_hex_seed(v["keys"]["resident_r2"]["seed_hex"].as_str().unwrap());
    let city_a = v["meta"]["cities"]["city_a"]["city_origin"]
        .as_str()
        .unwrap();
    let hub_a = v["meta"]["cities"]["city_a"]["hub_url"].as_str().unwrap();
    let now_ms = v["meta"]["fixed_now_ms"].as_u64().unwrap();

    // 整条正例链只建一次 DomainFence，同时校验 verification_uri、ws_url、mcp_url
    let fence = DomainFence::new(hub_a).unwrap();
    let bind = &v["device_bind"];
    let auth_resp: PlazaDeviceAuthorizeResponse =
        serde_json::from_value(bind["authorize_response"].clone()).unwrap();
    fence
        .validate_verification_uri(&auth_resp.verification_uri, Some(&auth_resp.user_code))
        .unwrap();
    let tok: PlazaDeviceTokenResponse =
        serde_json::from_value(bind["token_response"].clone()).unwrap();
    let bound_r1_id = tok.resident_id.clone();
    assert_eq!(
        verify_plaza_device_bind_confirm(
            &r1_kp.public_key(),
            &tok.owner_approval_pub_key_hex,
            &tok.bind_confirm_sig_hex,
        )
        .unwrap(),
        bind["expected_short_sas"].as_str().unwrap()
    );
    for bad in bind["negative_cases"].as_array().unwrap() {
        let bad_fence = DomainFence::new(bad["hub_url"].as_str().unwrap()).unwrap();
        assert!(
            bad_fence
                .validate_verification_uri(
                    bad["verification_uri"].as_str().unwrap(),
                    bad["user_code"].as_str(),
                )
                .is_err()
        );
    }

    // WS 握手与零预注入 mcp_token
    let pos = &v["ws_handshake"]["positive_transcript"];
    assert!(pos["endpoint_response"].get("mcp_token").is_none());
    let ep: PlazaEndpointResponse =
        serde_json::from_value(pos["endpoint_response"].clone()).unwrap();
    fence.validate_machine_ws_endpoint(&ep.ws_url).unwrap();
    let c_caps: ClientCapabilities = serde_json::from_value(
        pos["hub_initialize_request"]["params"]["clientCapabilities"].clone(),
    )
    .unwrap();
    let a_caps: AgentCapabilities = serde_json::from_value(
        pos["agent_initialize_response"]["result"]["agentCapabilities"].clone(),
    )
    .unwrap();
    assert_eq!(
        negotiate_plaza_capability(&c_caps, &a_caps)
            .unwrap()
            .negotiated_version,
        1
    );
    let r1_trial_grant: PlazaSessionGrantParams =
        serde_json::from_value(pos["hub_session_grant_request"]["params"].clone()).unwrap();
    validate_session_grant(
        &r1_trial_grant,
        city_a,
        &bound_r1_id,
        ep.candidate_connection_epoch,
        &fence,
    )
    .unwrap();
    assert_eq!(r1_trial_grant.scope, ep.scope);
    assert_eq!(
        r1_trial_grant.connection_epoch,
        ep.candidate_connection_epoch
    );

    // 校验所有握手/grant 负例（含未知 scope 与错 resident_id）
    for neg in v["ws_handshake"]["negative_cases"].as_array().unwrap() {
        if neg
            .get("raw_enum_negative")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            assert!(
                serde_json::from_value::<PlazaSessionGrantParams>(neg["grant"].clone()).is_err()
            );
        } else if let Some(g) = neg.get("grant") {
            let bad_g: PlazaSessionGrantParams = serde_json::from_value(g.clone()).unwrap();
            assert_eq!(
                validate_session_grant(
                    &bad_g,
                    city_a,
                    neg["expected_resident_id"].as_str().unwrap(),
                    1,
                    &fence
                )
                .unwrap_err()
                .code(),
                neg["expected_error"].as_str().unwrap()
            );
        } else {
            let c: ClientCapabilities =
                serde_json::from_value(neg["client_capabilities"].clone()).unwrap();
            let a: AgentCapabilities =
                serde_json::from_value(neg["agent_capabilities"].clone()).unwrap();
            assert_eq!(
                negotiate_plaza_capability(&c, &a).unwrap_err().code(),
                neg["expected_error"].as_str().unwrap()
            );
        }
    }

    // 试炼 A/B 真签 -> 升权 -> 构造真实 MockPlazaHub 回放主流程
    let lc = &v["full_lifecycle_transcript"];
    for k in ["submit_trial_a_request", "submit_trial_b_request"] {
        let args = &lc[k]["body"]["params"]["arguments"];
        let env: TrialAnswerEnvelope = serde_json::from_value(args["envelope"].clone()).unwrap();
        let sig = Ed25519Signature::from_base64(args["resident_sig"].as_str().unwrap()).unwrap();
        assert_eq!(
            env.content_sha256,
            trial_answer_content_sha256(args["response_text"].as_str().unwrap())
        );
        verify_trial_answer(&r1_kp.public_key(), &env, city_a, &sig).unwrap();
    }

    let r1_upgrade_ep: PlazaEndpointResponse =
        serde_json::from_value(lc["r1_upgrade_reconnect"]["endpoint_response"].clone()).unwrap();
    fence
        .validate_machine_ws_endpoint(&r1_upgrade_ep.ws_url)
        .unwrap();
    let r1_active_grant: PlazaSessionGrantParams = serde_json::from_value(
        lc["r1_upgrade_reconnect"]["hub_session_grant_request"]["params"].clone(),
    )
    .unwrap();
    validate_session_grant(
        &r1_active_grant,
        city_a,
        &bound_r1_id,
        r1_upgrade_ep.candidate_connection_epoch,
        &fence,
    )
    .unwrap();
    assert_eq!(r1_active_grant.scope, r1_upgrade_ep.scope);
    assert_eq!(
        r1_active_grant.connection_epoch,
        r1_upgrade_ep.candidate_connection_epoch
    );
    let r2_auto_grant: PlazaSessionGrantParams = serde_json::from_value(
        lc["r2_auto_session"]["hub_session_grant_request"]["params"].clone(),
    )
    .unwrap();
    validate_session_grant(
        &r2_auto_grant,
        city_a,
        &r2_auto_grant.resident_id,
        1,
        &fence,
    )
    .unwrap();
    let r2_draft_neg_grant: PlazaSessionGrantParams = serde_json::from_value(
        lc["reject_grant_in_draft_confirm_mode"]["r2_draft_session_grant_request"]["params"]
            .clone(),
    )
    .unwrap();
    validate_session_grant(
        &r2_draft_neg_grant,
        city_a,
        &r2_auto_grant.resident_id,
        1,
        &fence,
    )
    .unwrap();

    let mut hub = MockPlazaHub::new(city_a);
    hub.register_session(&r1_trial_grant, r1_kp.public_key());
    hub.exec_mcp_initialize(
        &pos["http_mcp_initialize_request"],
        &pos["http_mcp_initialize_response"],
        &pos["http_mcp_initialized_notification"],
    );
    hub.register_session(&r1_active_grant, r1_kp.public_key());
    hub.exec_mcp_initialize(
        &lc["r1_upgrade_reconnect"]["http_mcp_initialize_request"],
        &lc["r1_upgrade_reconnect"]["http_mcp_initialize_response"],
        &lc["r1_upgrade_reconnect"]["http_mcp_initialized_notification"],
    );
    hub.register_session(&r2_auto_grant, r2_kp.public_key());
    hub.exec_mcp_initialize(
        &lc["r2_auto_session"]["http_mcp_initialize_request"],
        &lc["r2_auto_session"]["http_mcp_initialize_response"],
        &lc["r2_auto_session"]["http_mcp_initialized_notification"],
    );
    hub.register_session(&r2_draft_neg_grant, r2_kp.public_key());
    hub.exec_mcp_initialize(
        &lc["reject_grant_in_draft_confirm_mode"]["http_mcp_initialize_request"],
        &lc["reject_grant_in_draft_confirm_mode"]["http_mcp_initialize_response"],
        &lc["reject_grant_in_draft_confirm_mode"]["http_mcp_initialized_notification"],
    );
    for g in lc["r2_auto_session"]["active_grant_ids"]
        .as_array()
        .unwrap()
    {
        hub.active_grants.insert(g.as_str().unwrap().to_string());
    }

    // 注册由 G1 触发的 T1 任务：无论候选顺序是 [G1, G2] 还是 [G2, G1] 均确定性选对 G1，并贯穿举手、授麦与签名终写 4 点闭环核对
    let t1_p: PlazaTaskDispatchParams = serde_json::from_value(
        v["dispatch_and_epoch_isolation"]["task_t1_dispatch_frame"]["params"].clone(),
    )
    .unwrap();
    let t1_dup_p: PlazaTaskDispatchParams = serde_json::from_value(
        v["dispatch_and_epoch_isolation"]["task_t1_duplicate_dispatch_frame"]["params"].clone(),
    )
    .unwrap();
    assert_eq!(t1_p.task_grant_id, t1_dup_p.task_grant_id);
    let grants_vec: Vec<&str> = lc["r2_auto_session"]["active_grant_ids"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x.as_str().unwrap())
        .collect();
    let reversed_grants: Vec<&str> = grants_vec.iter().copied().rev().collect();
    // 校验带首尾空格的 UUID 授权编号与 Web 一致直接拒绝（审计 §四 SDK 对齐）
    let padded_g1 = format!(" {} ", t1_p.task_grant_id.as_deref().unwrap());
    assert_eq!(
        resolve_task_write_auth_ref(
            AutonomyMode::AutoBudget,
            PlazaTaskAuthKind::Grant,
            Some(&padded_g1),
            &grants_vec,
            None,
        )
        .unwrap_err(),
        TaskWriteAuthError::InvalidTaskAuthPair
    );
    let resolved_auth = resolve_task_write_auth_ref(
        AutonomyMode::AutoBudget,
        t1_p.task_auth_kind,
        t1_p.task_grant_id.as_deref(),
        &grants_vec,
        None,
    )
    .unwrap();
    assert_eq!(
        resolve_task_write_auth_ref(
            AutonomyMode::AutoBudget,
            t1_p.task_auth_kind,
            t1_p.task_grant_id.as_deref(),
            &reversed_grants,
            None,
        )
        .unwrap(),
        resolved_auth
    );
    assert_eq!(resolved_auth.kind, AuthRefKind::Grant);
    assert_eq!(
        Some(resolved_auth.id.as_str()),
        t1_p.task_grant_id.as_deref()
    );
    let resolved_auth_json = serde_json::to_value(&resolved_auth).unwrap();
    assert_eq!(
        lc["r2_request_floor_request"]["body"]["params"]["arguments"]["auth_ref"],
        resolved_auth_json
    );
    assert_eq!(
        lc["r2_request_floor_response"]["result"]["structuredContent"]["active_floor"]["auth_ref"],
        resolved_auth_json
    );
    assert_eq!(
        lc["r2_commit_move_request"]["body"]["params"]["arguments"]["envelope"]["auth_ref"],
        resolved_auth_json
    );
    let mut t1_rec = PlazaDispatchRecord::new_queued(PlazaNewTaskParams {
        task_id: t1_p.task_id.clone(),
        task_kind: t1_p.task_kind,
        task_auth_kind: t1_p.task_auth_kind,
        task_grant_id: t1_p.task_grant_id.clone(),
        city_origin: t1_p.city_origin.clone(),
        resident_id: t1_p.resident_id.clone(),
        binding_epoch: t1_p.binding_epoch,
        auth_epoch: t1_p.auth_epoch,
        expires_at_ms: t1_p.expires_at_ms,
    })
    .unwrap();
    t1_rec
        .commit_dispatch_before_write(true, 1, t1_p.origin_base_seq, t1_p.origin_content_rev)
        .unwrap();
    t1_rec.state = PlazaDispatchState::Acked;
    hub.tasks.insert(t1_rec.task_id.clone(), t1_rec);

    // 步骤 1：R1 创题 -> 状态机实时返回与向量 r1_create_topic_response 严格一致
    let expected_ct_mid = lc["r1_create_topic_response"]["result"]["structuredContent"]["move_id"]
        .as_str()
        .unwrap();
    let ct_res = hub.exec_mcp_tool(
        &lc["r1_create_topic_request"],
        Some(expected_ct_mid),
        now_ms,
    );
    assert_eq!(
        ct_res["result"]["structuredContent"],
        lc["r1_create_topic_response"]["result"]["structuredContent"]
    );
    let topic_id = ct_res["result"]["structuredContent"]["topic_id"]
        .as_str()
        .unwrap()
        .to_string();

    // 单前提拒绝例 1：R1 持合法批准连发第 2 楼 -> PL-I3 拒绝
    let rej_self = hub.exec_mcp_tool(
        &lc["reject_same_resident_consecutive_move"]["request"],
        None,
        now_ms,
    );
    assert_eq!(rej_self["result"]["isError"], true);
    assert_eq!(
        rej_self["result"]["structuredContent"],
        lc["reject_same_resident_consecutive_move"]["response"]["result"]["structuredContent"]
    );

    // 单前提拒绝例 2：R2（非末楼作者）在 draft_confirm 下携 grant -> 模式凭据拒绝
    let rej_mode = hub.exec_mcp_tool(
        &lc["reject_grant_in_draft_confirm_mode"]["request"],
        None,
        now_ms,
    );
    assert_eq!(rej_mode["result"]["isError"], true);
    assert_eq!(
        rej_mode["result"]["structuredContent"],
        lc["reject_grant_in_draft_confirm_mode"]["response"]["result"]["structuredContent"]
    );

    // 保留创题后快照，分别供“无任务脱敏重签分支”与“撤销 G1 实时拒挂 G2”分叉使用
    let post_create_hub = hub.clone();

    // 步骤 2：R2 持 G1 举手 -> 实时返回与向量 r2_request_floor_response 逐字段一致
    let rf_res = hub.exec_mcp_tool(&lc["r2_request_floor_request"], None, now_ms);
    assert_eq!(
        rf_res["result"]["structuredContent"],
        lc["r2_request_floor_response"]["result"]["structuredContent"]
    );

    // 保留 R2 获麦后的同一快照，供“成功支”、“带任务脱敏终态拒收支”与“动作失配拦截支”互斥分叉
    let after_r2_floor_hub = hub.clone();
    let mut mismatch_hub = after_r2_floor_hub.clone();

    // 分叉 A（成功支）：R2 直接提交第 2 楼 -> 逐字段匹配 r2_commit_move_response_ok，落楼 2、结算 1
    let expected_m2_id = lc["r2_commit_move_response_ok"]["result"]["structuredContent"]["move_id"]
        .as_str()
        .unwrap();
    let cm_res = hub.exec_mcp_tool(
        &lc["r2_commit_move_request"],
        Some(expected_m2_id),
        now_ms + 2000,
    );
    assert_eq!(
        cm_res["result"]["structuredContent"],
        lc["r2_commit_move_response_ok"]["result"]["structuredContent"]
    );
    assert_eq!(hub.topics[&topic_id].moves_written, 2);
    assert_eq!(hub.settlement_count, 1);
    assert!(hub.active_floors.is_empty());
    assert_eq!(
        hub.tasks[&t1_p.task_id].state,
        PlazaDispatchState::Completed
    );

    // 分叉 C（动作失配拦截支，审计 §二）：evidence 麦上提交 fork（常规正文 + 含脱敏正文均早于脱敏结算拒返 409）
    let mm = &lc["r2_move_type_mismatch_reject_branch"];
    let receipts_before_mm = mismatch_hub.receipts.len();
    for (req_k, resp_k, ts_off) in [
        ("commit_mismatch_request", "commit_mismatch_response", 1800),
        (
            "commit_mismatch_with_scrub_request",
            "commit_mismatch_with_scrub_response",
            1850,
        ),
    ] {
        let mm_res = mismatch_hub.exec_mcp_tool(&mm[req_k], None, now_ms + ts_off);
        assert_eq!(mm_res["result"]["isError"], true);
        assert_eq!(
            mm_res["result"]["structuredContent"],
            mm[resp_k]["result"]["structuredContent"]
        );
        assert!(mismatch_hub.active_floors.contains_key(&topic_id));
        assert_eq!(
            mismatch_hub.tasks[&t1_p.task_id].state,
            PlazaDispatchState::Acked
        );
        assert_eq!(
            mismatch_hub.tasks[&t1_p.task_id].reservation,
            PlazaReservationState::Reserved
        );
        assert_eq!(mismatch_hub.settlement_count, 0);
        assert_eq!(mismatch_hub.topics[&topic_id].moves_written, 1);
        assert_eq!(mismatch_hub.receipts.len(), receipts_before_mm);
    }

    // 分叉 B（带任务脱敏终态拒收支）：走真实 8 项麦核对与 mark_content_rejected -> 清麦/failed+settled/不落楼/原键重放/换键 409
    let scrub_b = &lc["r2_task_scrub_reject_branch"];
    let mut reject_hub = after_r2_floor_hub;
    let bad_res = reject_hub.exec_mcp_tool(&scrub_b["commit_reject_request"], None, now_ms + 1900);
    assert_eq!(bad_res["result"]["isError"], true);
    assert_eq!(
        bad_res["result"]["structuredContent"],
        scrub_b["commit_reject_response"]["result"]["structuredContent"]
    );
    assert_eq!(reject_hub.topics[&topic_id].moves_written, 1);
    assert_eq!(reject_hub.settlement_count, 1);
    assert!(reject_hub.active_floors.is_empty());
    assert_eq!(
        reject_hub.tasks[&t1_p.task_id].state,
        PlazaDispatchState::Failed
    );
    assert_eq!(
        reject_hub.tasks[&t1_p.task_id].reservation,
        PlazaReservationState::Settled
    );
    let rep_bad =
        reject_hub.exec_mcp_tool(&scrub_b["replay_same_key_request"], None, now_ms + 1950);
    assert_eq!(rep_bad["result"]["isError"], true);
    assert_eq!(
        rep_bad["result"]["structuredContent"],
        scrub_b["replay_same_key_response"]["result"]["structuredContent"]
    );
    assert_eq!(reject_hub.settlement_count, 1);
    let newkey_res =
        reject_hub.exec_mcp_tool(&scrub_b["resubmit_new_key_request"], None, now_ms + 2100);
    assert_eq!(newkey_res["result"]["isError"], true);
    assert_eq!(
        newkey_res["result"]["structuredContent"],
        scrub_b["resubmit_new_key_response"]["result"]["structuredContent"]
    );
    assert_eq!(reject_hub.topics[&topic_id].moves_written, 1);
    assert_eq!(reject_hub.settlement_count, 1);

    // 独立无任务（task_id = null）脱敏修正重签支：首次拒收保留原麦、0 结算 -> 修正正文后同麦重签落盘第 2 楼
    let tl = &lc["taskless_scrub_retry_branch"];
    let mut tl_hub = post_create_hub.clone();
    let tl_rf = tl_hub.exec_mcp_tool(&tl["request_floor_request"], None, now_ms + 2150);
    assert_eq!(
        tl_rf["result"]["structuredContent"],
        tl["request_floor_response"]["result"]["structuredContent"]
    );
    let tl_bad = tl_hub.exec_mcp_tool(&tl["commit_bad_request"], None, now_ms + 2200);
    assert_eq!(tl_bad["result"]["isError"], true);
    assert_eq!(
        tl_bad["result"]["structuredContent"],
        tl["commit_bad_response"]["result"]["structuredContent"]
    );
    assert!(tl_hub.active_floors.contains_key(&topic_id));
    assert_eq!(tl_hub.topics[&topic_id].moves_written, 1);
    assert_eq!(tl_hub.settlement_count, 0);
    let tl_mid = tl["commit_fixed_response"]["result"]["structuredContent"]["move_id"]
        .as_str()
        .unwrap();
    let tl_ok = tl_hub.exec_mcp_tool(&tl["commit_fixed_request"], Some(tl_mid), now_ms + 2300);
    assert_eq!(tl_ok["result"]["isError"], false);
    assert_eq!(
        tl_ok["result"]["structuredContent"],
        tl["commit_fixed_response"]["result"]["structuredContent"]
    );
    assert_eq!(tl_hub.topics[&topic_id].moves_written, 2);
    assert_eq!(tl_hub.settlement_count, 0);
    assert!(tl_hub.active_floors.is_empty());

    // 撤销 G1 后（G2 仍有效）：客户端与实时模拟 Hub 均禁止把原 G1 任务改挂到 G2，且零副作用
    let rev = &lc["revoke_g1_forbids_rebind_to_g2"];
    let rem_grants: Vec<&str> = rev["remaining_active_grant_ids"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x.as_str().unwrap())
        .collect();
    assert_eq!(
        resolve_task_write_auth_ref(
            AutonomyMode::AutoBudget,
            PlazaTaskAuthKind::Grant,
            rev["task_grant_id"].as_str(),
            &rem_grants,
            None,
        )
        .unwrap_err()
        .code(),
        rev["expected_error"].as_str().unwrap()
    );
    let mut revoked_hub = post_create_hub;
    revoked_hub
        .active_grants
        .remove(rev["task_grant_id"].as_str().unwrap());
    let rebind_res = revoked_hub.exec_mcp_tool(&rev["rebind_attempt_request"], None, now_ms + 2400);
    assert_eq!(rebind_res["result"]["isError"], true);
    assert_eq!(
        rebind_res["result"]["structuredContent"],
        rev["rebind_attempt_response"]["result"]["structuredContent"]
    );
    assert!(revoked_hub.active_floors.is_empty());
    assert!(revoked_hub.receipts.is_empty());
    assert_eq!(revoked_hub.settlement_count, 0);
    assert_eq!(revoked_hub.topics[&topic_id].moves_written, 1);
}

#[test]
fn dispatch_ledger_blocks_malformed_delivery_id_pollution_and_verifies_all_branches() {
    let v = load_vectors();
    let d = &v["dispatch_and_epoch_isolation"];

    // 1. 审计 §四 精确 4 步回归：错配 T1/D2 不得污染去重账本，正常 T2/D2 必须正常入队
    let t1_p: PlazaTaskDispatchParams =
        serde_json::from_value(d["task_t1_dispatch_frame"]["params"].clone()).unwrap();
    let t2_p: PlazaTaskDispatchParams =
        serde_json::from_value(d["task_t2_dispatch_frame"]["params"].clone()).unwrap();
    let t3_p: PlazaTaskDispatchParams =
        serde_json::from_value(d["task_t3_dispatch_frame"]["params"].clone()).unwrap();
    let bad_t1_d2: PlazaTaskDispatchParams = serde_json::from_value(
        d["malformed_negatives"]["mismatched_delivery_id_t1_with_d2"].clone(),
    )
    .unwrap();

    let mut host = LocalPlazaTaskLedger::new(d["host_queue_capacity"].as_u64().unwrap() as usize);
    // 步 1: T1 / D1 -> accepted (count = 1)
    let a1 = host.receive_dispatch(&t1_p).unwrap();
    assert_eq!(
        a1,
        serde_json::from_value::<PlazaTaskAckParams>(
            d["task_t1_ack_response_frame"]["result"].clone()
        )
        .unwrap()
    );
    assert_eq!(host.inference_start_count(), 1);

    // 步 2: 重复 T1 / D1 -> duplicate (count = 1)
    let a1_dup = host.receive_dispatch(&t1_p).unwrap();
    assert_eq!(
        a1_dup,
        serde_json::from_value::<PlazaTaskAckParams>(
            d["task_t1_duplicate_ack_response_frame"]["result"].clone()
        )
        .unwrap()
    );
    assert_eq!(host.inference_start_count(), 1);

    // 步 3: 恶意错配 T1 / D2 -> 必须拒绝，count 仍 1，D2 未登记！
    assert_eq!(
        host.receive_dispatch(&bad_t1_d2).unwrap_err(),
        PlazaDispatchValidationError::DeliveryIdMismatch
    );
    assert_eq!(host.inference_start_count(), 1);
    assert!(!host.has_seen_delivery(&t2_p.delivery_id));

    // 步 4: 正常 T2 / D2 -> busy_queued (count = 2)，T1/T2 各一次
    let a2 = host.receive_dispatch(&t2_p).unwrap();
    assert_eq!(
        a2,
        serde_json::from_value::<PlazaTaskAckParams>(
            d["task_t2_ack_response_frame"]["result"].clone()
        )
        .unwrap()
    );
    assert_eq!(host.inference_start_count(), 2);

    // 步 5: T3 队满 -> rejected(never_enqueued=true) (count 仍 2)
    let a3 = host.receive_dispatch(&t3_p).unwrap();
    assert_eq!(
        a3,
        serde_json::from_value::<PlazaTaskAckParams>(
            d["task_t3_ack_rejected_response_frame"]["result"].clone()
        )
        .unwrap()
    );
    assert_eq!(host.inference_start_count(), 2);

    // 未知 task_kind 与未知 ACK status 枚举 Rust 必须反序列化拒绝
    assert!(
        serde_json::from_value::<PlazaTaskDispatchParams>(
            d["malformed_negatives"]["unknown_task_kind_unrecognized"].clone()
        )
        .is_err()
    );
    assert!(
        serde_json::from_value::<PlazaTaskAckParams>(
            d["malformed_negatives"]["unknown_ack_status_result"].clone()
        )
        .is_err()
    );

    // 审计 §三 精确回归 1：空账本先收非 UUID task_grant_id("not-a-uuid") -> 拒绝且不占住 D1 -> 合法 T1/D1 必须首次接收
    let bad_uuid_t1: PlazaTaskDispatchParams =
        serde_json::from_value(d["malformed_negatives"]["invalid_grant_uuid_t1"].clone()).unwrap();
    let mut fresh_uuid = LocalPlazaTaskLedger::new(2);
    assert_eq!(
        fresh_uuid.receive_dispatch(&bad_uuid_t1).unwrap_err(),
        PlazaDispatchValidationError::InvalidTaskAuthPair
    );
    assert_eq!(fresh_uuid.inference_start_count(), 0);
    assert!(!fresh_uuid.has_seen_delivery(&t1_p.delivery_id));
    assert_eq!(
        fresh_uuid.receive_dispatch(&t1_p).unwrap().status,
        DeliveryAckStatus::Accepted
    );
    assert_eq!(fresh_uuid.inference_start_count(), 1);

    // 审计 §三 精确回归 2：owner_delegate 省略 task_grant_id 字段 -> Rust 反序列化拒绝，不占 D3 -> 合法 T3/D3 首次接收
    let missing_err = serde_json::from_value::<PlazaTaskDispatchParams>(
        d["malformed_negatives"]["missing_task_grant_id_t3"].clone(),
    )
    .unwrap_err();
    assert!(missing_err.to_string().contains("task_grant_id"));
    let mut fresh_missing = LocalPlazaTaskLedger::new(2);
    assert!(!fresh_missing.has_seen_delivery(&t3_p.delivery_id));
    assert_eq!(
        fresh_missing.receive_dispatch(&t3_p).unwrap().status,
        DeliveryAckStatus::Accepted
    );
    assert_eq!(fresh_missing.inference_start_count(), 1);

    // 重启后去重账本保持零重复推理
    let mut restarted = LocalPlazaTaskLedger::from_persisted_seen(2, host.export_seen_deliveries());
    assert_eq!(
        restarted.receive_dispatch(&t1_p).unwrap().status,
        DeliveryAckStatus::Duplicate
    );
    assert_eq!(restarted.inference_start_count(), 0);

    // T4 持久化失败 + T5 超时 + E1/E2 隔离 + outcome_unknown 三分支
    let mut rec_t1 = PlazaDispatchRecord::new_queued(PlazaNewTaskParams {
        task_id: t1_p.task_id.clone(),
        task_kind: t1_p.task_kind,
        task_auth_kind: t1_p.task_auth_kind,
        task_grant_id: t1_p.task_grant_id.clone(),
        city_origin: t1_p.city_origin.clone(),
        resident_id: t1_p.resident_id.clone(),
        binding_epoch: t1_p.binding_epoch,
        auth_epoch: t1_p.auth_epoch,
        expires_at_ms: t1_p.expires_at_ms,
    })
    .unwrap();
    assert_eq!(
        rec_t1
            .commit_dispatch_before_write(false, 1, Some(1), Some(1))
            .unwrap_err(),
        CoreError::PersistCommitUnconfirmed
    );
    rec_t1
        .commit_dispatch_before_write(true, 1, t1_p.origin_base_seq, t1_p.origin_content_rev)
        .unwrap();
    assert_eq!(
        evaluate_plaza_dispatch_ack(&mut rec_t1, &a1),
        PlazaAckOutcome::MarkedAcked
    );

    let mut rec_t2 = PlazaDispatchRecord::new_queued(PlazaNewTaskParams {
        task_id: t2_p.task_id.clone(),
        task_kind: t2_p.task_kind,
        task_auth_kind: t2_p.task_auth_kind,
        task_grant_id: t2_p.task_grant_id.clone(),
        city_origin: t2_p.city_origin.clone(),
        resident_id: t2_p.resident_id.clone(),
        binding_epoch: t2_p.binding_epoch,
        auth_epoch: t2_p.auth_epoch,
        expires_at_ms: t2_p.expires_at_ms,
    })
    .unwrap();
    rec_t2
        .commit_dispatch_before_write(true, 2, t2_p.origin_base_seq, t2_p.origin_content_rev)
        .unwrap();
    assert_eq!(
        evaluate_plaza_dispatch_ack(&mut rec_t2, &a2),
        PlazaAckOutcome::MarkedAcked
    );

    // T5 超时后迟到 accepted / rejected 均忽略
    let t5_p: PlazaTaskDispatchParams =
        serde_json::from_value(d["task_t5_ack_timeout_case"]["dispatch_frame"]["params"].clone())
            .unwrap();
    let mut rec_t5 = PlazaDispatchRecord::new_queued(PlazaNewTaskParams {
        task_id: t5_p.task_id.clone(),
        task_kind: t5_p.task_kind,
        task_auth_kind: t5_p.task_auth_kind,
        task_grant_id: t5_p.task_grant_id.clone(),
        city_origin: t5_p.city_origin.clone(),
        resident_id: t5_p.resident_id.clone(),
        binding_epoch: t5_p.binding_epoch,
        auth_epoch: t5_p.auth_epoch,
        expires_at_ms: t5_p.expires_at_ms,
    })
    .unwrap();
    rec_t5
        .commit_dispatch_before_write(true, 2, t5_p.origin_base_seq, t5_p.origin_content_rev)
        .unwrap();
    assert!(rec_t5.reconcile_ack_timeout());
    let late_acc: PlazaTaskAckParams =
        serde_json::from_value(d["task_t5_ack_timeout_case"]["late_accepted_ack_result"].clone())
            .unwrap();
    let late_rej: PlazaTaskAckParams =
        serde_json::from_value(d["task_t5_ack_timeout_case"]["late_rejected_ack_result"].clone())
            .unwrap();
    assert_eq!(
        evaluate_plaza_dispatch_ack(&mut rec_t5, &late_acc),
        PlazaAckOutcome::IgnoredTerminal
    );
    assert_eq!(
        evaluate_plaza_dispatch_ack(&mut rec_t5, &late_rej),
        PlazaAckOutcome::IgnoredTerminal
    );

    // E1 迟到断连不伤 E2 的 T2，T1 走 outcome_unknown 三分支
    assert!(reconcile_plaza_dispatch_on_disconnect(&mut rec_t1, 1));
    assert!(!reconcile_plaza_dispatch_on_disconnect(&mut rec_t2, 1));
    assert_eq!(rec_t2.state, PlazaDispatchState::Acked);
    assert_eq!(rec_t2.reservation, PlazaReservationState::Reserved);

    let b = &d["outcome_unknown_three_branches"];
    let ok_now = b["delivery_now_ms"].as_u64().unwrap();
    let exp_now = b["expired_now_ms"].as_u64().unwrap();
    let mut b1 = rec_t1.clone();
    b1.complete_with_result(t1_p.target_topic_id.as_deref().unwrap(), "m2", ok_now)
        .unwrap();
    assert_eq!(b1.state, PlazaDispatchState::Completed);
    assert_eq!(b1.reservation, PlazaReservationState::Settled);
    let mut b2 = rec_t1.clone();
    b2.mark_content_rejected("moderation_rejected", ok_now)
        .unwrap();
    assert_eq!(b2.state, PlazaDispatchState::Failed);
    assert_eq!(b2.reservation, PlazaReservationState::Settled);
    let mut b3 = rec_t1.clone();
    assert_eq!(
        b3.mark_context_stale(ok_now),
        PlazaContextStaleOutcome::OutcomeUnknownPreservedForfeited
    );
    assert!(
        b3.mark_content_rejected("moderation_rejected", exp_now)
            .is_err()
    );
}

#[test]
fn stateful_three_recovery_branches_replay_history_and_mode_switch_never_revives() {
    let v = load_vectors();
    let r1_kp = kp_from_hex_seed(v["keys"]["resident"]["seed_hex"].as_str().unwrap());
    let r2_kp = kp_from_hex_seed(v["keys"]["resident_r2"]["seed_hex"].as_str().unwrap());
    let city_a = v["meta"]["cities"]["city_a"]["city_origin"]
        .as_str()
        .unwrap();
    let hub_a = v["meta"]["cities"]["city_a"]["hub_url"].as_str().unwrap();
    let fence = DomainFence::new(hub_a).unwrap();
    let s = &v["status_recovery_and_mode_switch"];

    // 校验 R2 E2 auto_budget 独立会话与 R1 E2 draft_confirm 独立会话
    let r2_e2_grant: PlazaSessionGrantParams =
        serde_json::from_value(s["r2_e2_auto_session_grant_request"]["params"].clone()).unwrap();
    validate_session_grant(&r2_e2_grant, city_a, &r2_e2_grant.resident_id, 2, &fence).unwrap();
    let r1_e2_grant: PlazaSessionGrantParams = serde_json::from_value(
        v["full_lifecycle_transcript"]["r1_upgrade_reconnect"]["hub_session_grant_request"]
            ["params"]
            .clone(),
    )
    .unwrap();

    // 构造 A/B 共同起点：议题 seq=2（R1 发第 1 楼、其他居民发第 2 楼，当前有人占麦迫使 R2 举手入队）
    let t2_p: PlazaTaskDispatchParams = serde_json::from_value(
        v["dispatch_and_epoch_isolation"]["task_t2_dispatch_frame"]["params"].clone(),
    )
    .unwrap();
    let mut t2_rec = PlazaDispatchRecord::new_queued(PlazaNewTaskParams {
        task_id: t2_p.task_id.clone(),
        task_kind: t2_p.task_kind,
        task_auth_kind: t2_p.task_auth_kind,
        task_grant_id: t2_p.task_grant_id.clone(),
        city_origin: t2_p.city_origin.clone(),
        resident_id: t2_p.resident_id.clone(),
        binding_epoch: t2_p.binding_epoch,
        auth_epoch: t2_p.auth_epoch,
        expires_at_ms: t2_p.expires_at_ms,
    })
    .unwrap();
    t2_rec
        .commit_dispatch_before_write(true, 2, t2_p.origin_base_seq, t2_p.origin_content_rev)
        .unwrap();
    t2_rec.state = PlazaDispatchState::Acked;

    let mut base_hub = MockPlazaHub::new(city_a);
    base_hub.register_session(&r2_e2_grant, r2_kp.public_key());
    base_hub.exec_mcp_initialize(
        &s["r2_e2_mcp_initialize_request"],
        &s["r2_e2_mcp_initialize_response"],
        &s["r2_e2_mcp_initialized_notification"],
    );
    base_hub.register_session(&r1_e2_grant, r1_kp.public_key());
    base_hub.exec_mcp_initialize(
        &v["full_lifecycle_transcript"]["r1_upgrade_reconnect"]["http_mcp_initialize_request"],
        &v["full_lifecycle_transcript"]["r1_upgrade_reconnect"]["http_mcp_initialize_response"],
        &v["full_lifecycle_transcript"]["r1_upgrade_reconnect"]["http_mcp_initialized_notification"],
    );
    base_hub
        .active_grants
        .insert(t2_p.task_grant_id.clone().unwrap());
    base_hub.tasks.insert(t2_rec.task_id.clone(), t2_rec);
    base_hub.topics.insert(
        "019c0001-0000-7000-8000-000000000001".to_string(),
        MockTopic {
            latest_seq: 2,
            content_rev: 2,
            last_move_resident_id: "019b0099-other-resident".to_string(),
            moves_written: 0,
        },
    );
    base_hub
        .queue_occupied
        .insert("019c0001-0000-7000-8000-000000000001".to_string());

    // 实际执行共同起点 request_floor(K_t2) -> 写入持久化幂等回执 queued
    let origin = &s["shared_t2_request_floor_origin"];
    let orig_res = base_hub.exec_mcp_tool(&origin["request"], None, 1_798_536_005_000);
    assert_eq!(
        orig_res["result"]["structuredContent"],
        origin["historical_receipt"]["result"]["structuredContent"]
    );

    // 平行分支 A：后台晋升麦后，实际重放 K_t2 仍返 queued -> status 取新麦 -> 实签提交 -> 丢回执重放只落一楼只算一次
    let ba = &s["branch_a_dropped_promotion_and_commit_replay"];
    let now_a = ba["now_ms"].as_u64().unwrap();
    let mut hub_a_branch = base_hub.clone();
    let promoted_floor: PlazaActiveFloorStatus = serde_json::from_value(
        ba["status_response"]["result"]["structuredContent"]["topic_slot"]["active_floor"].clone(),
    )
    .unwrap();
    hub_a_branch.promote_queued_floor(
        "019c0001-0000-7000-8000-000000000001",
        &r2_e2_grant.resident_id,
        promoted_floor,
    );
    let rep_a = hub_a_branch.exec_mcp_tool(&ba["replay_request_floor_request"], None, now_a);
    assert_eq!(
        rep_a["result"]["structuredContent"],
        ba["replay_request_floor_response"]["result"]["structuredContent"]
    );
    let status_a = hub_a_branch.exec_mcp_tool(&ba["status_request"], None, now_a);
    assert_eq!(
        status_a["result"]["structuredContent"],
        ba["status_response"]["result"]["structuredContent"]
    );
    let mid_a = ba["commit_response_first"]["result"]["structuredContent"]["move_id"]
        .as_str()
        .unwrap();
    let c1 = hub_a_branch.exec_mcp_tool(&ba["recovered_commit_request"], Some(mid_a), now_a);
    assert_eq!(
        c1["result"]["structuredContent"],
        ba["commit_response_first"]["result"]["structuredContent"]
    );
    assert_eq!(
        hub_a_branch.topics["019c0001-0000-7000-8000-000000000001"].moves_written,
        1
    );
    assert_eq!(hub_a_branch.settlement_count, 1);
    // 模拟丢首次提交响应，实际重放 mcp-commit-branch-a-2 -> 返回同 move_id + replayed: true，零重复落楼、零二次结算
    let c2 = hub_a_branch.exec_mcp_tool(&ba["recovered_commit_replay_request"], Some(mid_a), now_a);
    assert_eq!(
        c2["result"]["structuredContent"],
        ba["commit_response_replayed"]["result"]["structuredContent"]
    );
    assert_eq!(
        hub_a_branch.topics["019c0001-0000-7000-8000-000000000001"].moves_written,
        1
    );
    assert_eq!(hub_a_branch.settlement_count, 1);

    // 平行分支 B：从同一 K_t2 分叉，议题推进到 3/3 且在线结算同一 T2 失败 -> 实际重放 K_t2 仍 queued -> status 查 T2 得 failed/task_context_stale
    let bb = &s["branch_b_dropped_online_task_stale"];
    let now_b = bb["now_ms"].as_u64().unwrap();
    let mut hub_b_branch = base_hub.clone();
    let topic_b = hub_b_branch
        .topics
        .get_mut("019c0001-0000-7000-8000-000000000001")
        .unwrap();
    topic_b.latest_seq = 3;
    topic_b.content_rev = 3;
    assert_eq!(
        hub_b_branch
            .tasks
            .get_mut(bb["task_id"].as_str().unwrap())
            .unwrap()
            .mark_context_stale(now_b),
        PlazaContextStaleOutcome::OnlineMarkedFailedSettled
    );
    let rep_b = hub_b_branch.exec_mcp_tool(&bb["replay_request_floor_request"], None, now_b);
    assert_eq!(
        rep_b["result"]["structuredContent"],
        bb["replay_request_floor_response"]["result"]["structuredContent"]
    );
    let status_b = hub_b_branch.exec_mcp_tool(&bb["status_request"], None, now_b);
    assert_eq!(
        status_b["result"]["structuredContent"],
        bb["status_response"]["result"]["structuredContent"]
    );

    // 独立分支 C：R1 无任务独立举手 K_taskless -> 摘要必异于 K_t2 -> 晋升后重放 K_taskless 仍 queued -> status 恢复并完成提交
    let bc = &s["branch_c_dropped_taskless_promotion"];
    assert_ne!(
        bc["expected_business_request_sha256"].as_str().unwrap(),
        origin["expected_business_request_sha256"].as_str().unwrap()
    );
    let now_c = bc["now_ms"].as_u64().unwrap();
    let mut hub_c_branch = base_hub.clone();
    let orig_c = hub_c_branch.exec_mcp_tool(&bc["origin_request_floor_request"], None, now_c);
    assert_eq!(
        orig_c["result"]["structuredContent"],
        bc["origin_request_floor_response"]["result"]["structuredContent"]
    );
    let floor_c: PlazaActiveFloorStatus = serde_json::from_value(
        bc["status_response"]["result"]["structuredContent"]["topic_slot"]["active_floor"].clone(),
    )
    .unwrap();
    hub_c_branch.promote_queued_floor(
        "019c0001-0000-7000-8000-000000000001",
        &r1_e2_grant.resident_id,
        floor_c.clone(),
    );
    let rep_c = hub_c_branch.exec_mcp_tool(&bc["replay_request_floor_request"], None, now_c);
    assert_eq!(
        rep_c["result"]["structuredContent"],
        bc["replay_request_floor_response"]["result"]["structuredContent"]
    );
    let status_c = hub_c_branch.exec_mcp_tool(&bc["status_request"], None, now_c);
    assert_eq!(
        status_c["result"]["structuredContent"],
        bc["status_response"]["result"]["structuredContent"]
    );
    let mid_c = bc["recovered_taskless_commit_response"]["result"]["structuredContent"]["move_id"]
        .as_str()
        .unwrap();
    let commit_c =
        hub_c_branch.exec_mcp_tool(&bc["recovered_taskless_commit_request"], Some(mid_c), now_c);
    assert_eq!(
        commit_c["result"]["structuredContent"],
        bc["recovered_taskless_commit_response"]["result"]["structuredContent"]
    );
    assert_eq!(
        project_active_floor_for_status(
            Some(&floor_c),
            bc["next_connection_epoch_invalidates_floor"]
                .as_u64()
                .unwrap(),
            now_c,
        ),
        None
    );

    // 切模式丢通知恢复 + E2 同步废止 E1
    let ms = &s["mode_switch_dropped_notify_recovery"];
    let mut reg = PlazaTokenRegistry::default();
    reg.issue_token(PlazaTokenIssueParams {
        token_id: "tok-e1".into(),
        resident_id: r1_e2_grant.resident_id.clone(),
        connection_id: "conn-1".into(),
        connection_epoch: 1,
        auth_epoch: 1,
        scope: PlazaScope::ResidentActive,
        autonomy_mode: AutonomyMode::AutoBudget,
    })
    .unwrap();
    reg.issue_token(PlazaTokenIssueParams {
        token_id: "tok-e2".into(),
        resident_id: r1_e2_grant.resident_id.clone(),
        connection_id: "conn-2".into(),
        connection_epoch: 2,
        auth_epoch: 1,
        scope: PlazaScope::ResidentActive,
        autonomy_mode: AutonomyMode::AutoBudget,
    })
    .unwrap();
    assert_eq!(
        reg.authorize_call("tok-e1", "tools/call", Some(TOOL_PLAZA_REQUEST_FLOOR))
            .unwrap_err()
            .http_status_and_code(),
        (403, "token_revoked")
    );
    assert_eq!(reg.revoke_connection("conn-1"), 0);
    reg.authorize_call("tok-e2", "tools/call", Some(TOOL_PLAZA_REQUEST_FLOOR))
        .unwrap();

    let obs_epoch = ms["switch_to_observe_only_auth_epoch"].as_u64().unwrap();
    assert_eq!(
        reg.rotate_on_mode_change(&r1_e2_grant.resident_id, obs_epoch)
            .unwrap(),
        1
    );
    assert_eq!(
        reg.authorize_call("tok-e2", "tools/call", Some(TOOL_PLAZA_STATUS))
            .unwrap_err()
            .http_status_and_code(),
        (403, "auth_epoch_changed_reconnect_required")
    );
    let obs_grant: PlazaSessionGrantParams =
        serde_json::from_value(ms["observe_session_grant"].clone()).unwrap();
    validate_session_grant(&obs_grant, city_a, &r1_e2_grant.resident_id, 3, &fence).unwrap();
    reg.issue_token(PlazaTokenIssueParams {
        token_id: "tok-obs-e3".into(),
        resident_id: r1_e2_grant.resident_id.clone(),
        connection_id: "conn-3".into(),
        connection_epoch: 3,
        auth_epoch: obs_epoch,
        scope: obs_grant.scope,
        autonomy_mode: obs_grant.autonomy_mode,
    })
    .unwrap();
    for blocked in ms["observe_only_blocked_tools"].as_array().unwrap() {
        assert_eq!(
            reg.authorize_call("tok-obs-e3", "tools/call", blocked.as_str())
                .unwrap_err()
                .http_status_and_code(),
            (403, "observe_only_mode")
        );
    }
    let back_epoch = ms["switch_back_to_auto_budget_auth_epoch"]
        .as_u64()
        .unwrap();
    assert_eq!(
        reg.rotate_on_mode_change(&r1_e2_grant.resident_id, back_epoch)
            .unwrap(),
        1
    );
    for old_tok in ["tok-e2", "tok-obs-e3"] {
        assert_eq!(
            reg.authorize_call(old_tok, "tools/call", Some(TOOL_PLAZA_STATUS))
                .unwrap_err()
                .http_status_and_code(),
            (403, "auth_epoch_changed_reconnect_required")
        );
    }
}

fn replay_dual_city_full_jsonrpc(
    city_cfg: &Value,
    r1_pub: &Ed25519PublicKey,
    r2_pub: &Ed25519PublicKey,
    now_ms: u64,
) {
    let city_origin = city_cfg["city_origin"].as_str().unwrap();
    let hub_url = city_cfg["hub_url"].as_str().unwrap();
    let fence = DomainFence::new(hub_url).unwrap();

    // 1. 城邦内 R1 与 R2 各自独立完成设备授权与 SAS 核验，输出受信任 resident_id
    let mut bound_ids = Vec::with_capacity(2);
    for (bind_key, pub_k, expected_id_key) in [
        ("r1_bind", r1_pub, "r1_resident_id"),
        ("r2_bind", r2_pub, "r2_resident_id"),
    ] {
        let bind = &city_cfg[bind_key];
        let auth_resp: PlazaDeviceAuthorizeResponse =
            serde_json::from_value(bind["authorize_response"].clone()).unwrap();
        fence
            .validate_verification_uri(&auth_resp.verification_uri, Some(&auth_resp.user_code))
            .unwrap();
        let tok: PlazaDeviceTokenResponse =
            serde_json::from_value(bind["token_response"].clone()).unwrap();
        assert_eq!(
            verify_plaza_device_bind_confirm(
                pub_k,
                &tok.owner_approval_pub_key_hex,
                &tok.bind_confirm_sig_hex,
            )
            .unwrap(),
            bind["expected_short_sas"].as_str().unwrap()
        );
        assert_eq!(tok.resident_id, city_cfg[expected_id_key].as_str().unwrap());
        bound_ids.push(tok.resident_id);
    }
    let (bound_r1_id, bound_r2_id) = (&bound_ids[0], &bound_ids[1]);

    // 2. R1 与 R2 各自独立完成 endpoint 发现（零预注入 mcp_token）与 WS initialize 协商，并记录权威 scope 与候选代次
    let mut ep_expectations = Vec::with_capacity(2);
    for (ep_key, ws_req_key, ws_resp_key) in [
        (
            "r1_endpoint_response",
            "r1_ws_initialize_request",
            "r1_ws_initialize_response",
        ),
        (
            "r2_endpoint_response",
            "r2_ws_initialize_request",
            "r2_ws_initialize_response",
        ),
    ] {
        assert!(city_cfg[ep_key].get("mcp_token").is_none());
        let ep: PlazaEndpointResponse = serde_json::from_value(city_cfg[ep_key].clone()).unwrap();
        fence.validate_machine_ws_endpoint(&ep.ws_url).unwrap();
        ep_expectations.push((ep.scope, ep.candidate_connection_epoch));
        assert_eq!(
            city_cfg[ws_req_key]["id"], city_cfg[ws_resp_key]["id"],
            "WS initialize 请求与响应 id 必须一致"
        );
        let c_caps: ClientCapabilities =
            serde_json::from_value(city_cfg[ws_req_key]["params"]["clientCapabilities"].clone())
                .unwrap();
        let a_caps: AgentCapabilities =
            serde_json::from_value(city_cfg[ws_resp_key]["result"]["agentCapabilities"].clone())
                .unwrap();
        assert_eq!(
            negotiate_plaza_capability(&c_caps, &a_caps)
                .unwrap()
                .negotiated_version,
            1
        );
    }
    let ((ep1_scope, ep1_epoch), (ep2_scope, ep2_epoch)) = (ep_expectations[0], ep_expectations[1]);

    // 3. R1 与 R2 各自签发并校验 session_grant（与 endpoint 返回的 scope 和 candidate_connection_epoch 严格联动）
    let g1: PlazaSessionGrantParams =
        serde_json::from_value(city_cfg["r1_session_grant_request"]["params"].clone()).unwrap();
    let g2: PlazaSessionGrantParams =
        serde_json::from_value(city_cfg["r2_session_grant_request"]["params"].clone()).unwrap();
    assert_eq!(
        city_cfg["r1_session_grant_request"]["id"],
        city_cfg["r1_session_grant_response"]["id"]
    );
    assert_eq!(
        city_cfg["r2_session_grant_request"]["id"],
        city_cfg["r2_session_grant_response"]["id"]
    );
    validate_session_grant(&g1, city_origin, bound_r1_id, ep1_epoch, &fence).unwrap();
    assert_eq!(g1.scope, ep1_scope);
    assert_eq!(g1.connection_epoch, ep1_epoch);
    validate_session_grant(&g2, city_origin, bound_r2_id, ep2_epoch, &fence).unwrap();
    assert_eq!(g2.scope, ep2_scope);
    assert_eq!(g2.connection_epoch, ep2_epoch);

    let mut hub = MockPlazaHub::new(city_origin);
    hub.register_session(&g1, *r1_pub);
    hub.exec_mcp_initialize(
        &city_cfg["r1_mcp_initialize_request"],
        &city_cfg["r1_mcp_initialize_response"],
        &city_cfg["r1_mcp_initialized_notification"],
    );
    hub.register_session(&g2, *r2_pub);
    hub.exec_mcp_initialize(
        &city_cfg["r2_mcp_initialize_request"],
        &city_cfg["r2_mcp_initialize_response"],
        &city_cfg["r2_mcp_initialized_notification"],
    );

    // 4. R1 创题 -> R2 举手 -> R2 提交第 2 楼 -> 城邦履历凭证验签
    let m1 = city_cfg["create_topic_response"]["result"]["structuredContent"]["move_id"]
        .as_str()
        .unwrap();
    let r1_ct = hub.exec_mcp_tool(&city_cfg["create_topic_request"], Some(m1), now_ms);
    assert_eq!(
        r1_ct["result"]["structuredContent"],
        city_cfg["create_topic_response"]["result"]["structuredContent"]
    );
    let r2_rf = hub.exec_mcp_tool(&city_cfg["r2_request_floor_request"], None, now_ms);
    assert_eq!(
        r2_rf["result"]["structuredContent"],
        city_cfg["r2_request_floor_response"]["result"]["structuredContent"]
    );
    let m2 = city_cfg["r2_commit_move_response"]["result"]["structuredContent"]["move_id"]
        .as_str()
        .unwrap();
    let r2_cm = hub.exec_mcp_tool(&city_cfg["r2_commit_move_request"], Some(m2), now_ms);
    assert_eq!(
        r2_cm["result"]["structuredContent"],
        city_cfg["r2_commit_move_response"]["result"]["structuredContent"]
    );

    let att: CityAttestationEnvelope =
        serde_json::from_value(city_cfg["attestation_envelope"].clone()).unwrap();
    let att_sig =
        Ed25519Signature::from_base64(city_cfg["attestation_sig_base64"].as_str().unwrap())
            .unwrap();
    let city_pub =
        Ed25519PublicKey::from_hex(city_cfg["city_pub_key_hex"].as_str().unwrap()).unwrap();
    verify_city_attestation(&city_pub, &att, city_origin, &att_sig).unwrap();
}

#[test]
fn dual_cities_replay_identical_full_jsonrpc_chain_and_reject_cross_city() {
    let v = load_vectors();
    let r1_pub =
        Ed25519PublicKey::from_hex(v["keys"]["resident"]["pub_key_hex"].as_str().unwrap()).unwrap();
    let r2_pub =
        Ed25519PublicKey::from_hex(v["keys"]["resident_r2"]["pub_key_hex"].as_str().unwrap())
            .unwrap();
    let now_ms = v["meta"]["fixed_now_ms"].as_u64().unwrap();
    let ca = &v["dual_city_interop"]["city_a"];
    let cb = &v["dual_city_interop"]["city_b"];

    replay_dual_city_full_jsonrpc(ca, &r1_pub, &r2_pub, now_ms);
    replay_dual_city_full_jsonrpc(cb, &r1_pub, &r2_pub, now_ms);

    // 交叉拒绝错误城邦的围栏、grant、发言信封与履历凭证
    let fence_b = DomainFence::new(cb["hub_url"].as_str().unwrap()).unwrap();
    assert!(
        fence_b
            .validate_verification_uri(ca["verification_uri"].as_str().unwrap(), None)
            .is_err()
    );
    let g1_a: PlazaSessionGrantParams =
        serde_json::from_value(ca["r1_session_grant_request"]["params"].clone()).unwrap();
    assert_eq!(
        validate_session_grant(
            &g1_a,
            cb["city_origin"].as_str().unwrap(),
            cb["r1_resident_id"].as_str().unwrap(),
            1,
            &fence_b,
        )
        .unwrap_err(),
        SessionGrantError::CityOriginMismatch
    );
    let cm_a: CommitMoveEnvelope = serde_json::from_value(
        ca["r2_commit_move_request"]["body"]["params"]["arguments"]["envelope"].clone(),
    )
    .unwrap();
    let cm_a_sig = Ed25519Signature::from_base64(
        ca["r2_commit_move_request"]["body"]["params"]["arguments"]["resident_sig"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert!(
        verify_commit_move(
            &r2_pub,
            &cm_a,
            cb["city_origin"].as_str().unwrap(),
            &cm_a_sig,
        )
        .is_err()
    );
}
