use super::*;
use crate::backend::ScheduleAuthority;
use atlink_core::wire::ext::*;

/// The receiver lives on the exact WS connection that accepted the request.
/// At most one outstanding control operation, independent of model execution.
#[derive(Default)]
pub(super) struct Control {
    pub followup: bool,
    pending: Option<Preparation>,
    queued: std::collections::VecDeque<JsonRpcFrame>,
    connection: Option<ScheduleConnection>,
    schedule: bool,
    away: bool,
    history: bool,
    memory: bool,
    skills: bool,
    connectors: bool,
    closed: Arc<AtomicBool>,
    consumed: HashMap<String, u64>,
}

impl Drop for Control {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Release);
    }
}
impl Control {
    fn accept(
        &mut self,
        hub: &str,
        id: &JsonRpcId,
        p: Value,
    ) -> Option<(ScheduleAuthority, Value)> {
        let msg: ScheduleControl = serde_json::from_value(p).ok()?;
        let now = now_epoch_ms();
        self.consumed.retain(|_, until| *until > now);
        if self.connection.as_ref() != Some(&msg.connection)
            || msg.rpc_id != id.as_key_string()
            || msg.expires_at_ms <= now
            || msg.expires_at_ms > now.saturating_add(30_000)
            || self.consumed.len() >= 1024
            || self.consumed.contains_key(&msg.rpc_id)
        {
            return None;
        }
        self.consumed.insert(msg.rpc_id.clone(), msg.expires_at_ms);
        Some((
            ScheduleAuthority {
                hub_url: hub.to_owned(),
                connection: msg.connection,
                active_grants: msg.active_grants,
                rpc_id: msg.rpc_id,
                expires_at_ms: msg.expires_at_ms,
                closed: self.closed.clone(),
            },
            msg.request,
        ))
    }
}

fn read_history(
    handler: &dyn crate::backend::ControlHandle,
    auth: &ScheduleAuthority,
    body: Value,
) -> Result<Value, (i64, &'static str)> {
    let invalid = (400, "invalid_history");
    let query: HistoryRequest = serde_json::from_value(body).map_err(|_| invalid)?;
    if !query.valid() {
        return Err(invalid);
    }
    let page = handler.history(auth, query.clone())?;
    if !auth.live() || !page.valid_for(&query) {
        return Err((409, "history_unavailable"));
    }
    serde_json::to_value(page).map_err(|_| invalid)
}

struct Preparation {
    history: bool,
    params: Value,
    waiting: Vec<JsonRpcId>,
    replies: Receiver<JsonRpcFrame>,
}
impl ActiveWsSession<'_> {
    pub(super) fn configure_control(&mut self, p: &Value, r: &mut Value) {
        let Some(meta) = r
            .pointer_mut("/agentCapabilities/_meta")
            .and_then(Value::as_object_mut)
        else {
            return;
        };
        let peer = &p["clientCapabilities"]["_meta"];
        let both = |cap: &str| {
            self.worker.control.is_some()
                && peer[cap] == true
                && meta.get(cap) == Some(&Value::Bool(true))
        };
        let schedules = both(CAP_SCHEDULES_DRAFT);
        let away = both(CAP_AWAY);
        let memory = both(CAP_MEMORY);
        let history = both(CAP_SESSION_HISTORY);
        let skills = both(CAP_SKILLS);
        let connectors = both(CAP_CONNECTORS);
        let attachments = both(CAP_ATTACHMENTS);
        if history || schedules || away || memory || skills || connectors || attachments {
            self.control.connection =
                serde_json::from_value::<ScheduleConnection>(peer[SCHEDULE_CONNECTION].clone())
                    .ok()
                    .filter(|c| {
                        c.agent_id == self.identity.agent_id
                            && valid_activity_id(&c.connection_id)
                            && Some(c.lease_epoch) == self.ledger.last_committed_lease_epoch().ok()
                    });
        }
        if attachments
            && let (Some(handler), Some(c)) = (&self.worker.control, &self.control.connection)
        {
            handler.attachments_connected(
                c.clone(),
                crate::backend::ConnectionGuard(self.control.closed.clone()),
            );
        }
        self.control.schedule = schedules && self.control.connection.is_some();
        if self.control.schedule
            && meta.get(CAP_ACTIVITY_PUBLISH) == Some(&Value::Bool(true))
            && let (Some(handler), Some(c)) = (&self.worker.control, &self.control.connection)
        {
            handler.schedule_connected(
                c.clone(),
                crate::backend::ConnectionGuard(self.control.closed.clone()),
            );
        }
        self.control.away = away && self.control.connection.is_some();
        self.control.history = history && self.control.connection.is_some();
        if !self.control.history {
            meta.remove(CAP_SESSION_HISTORY);
        }
        self.control.memory = memory && self.control.connection.is_some();
        self.control.skills = skills && self.control.connection.is_some();
        self.control.connectors = connectors && self.control.connection.is_some();
        if !self.control.schedule {
            meta.remove(CAP_SCHEDULES_DRAFT);
        }
        if !self.control.away {
            meta.remove(CAP_AWAY);
        }
        if !self.control.memory {
            meta.remove(CAP_MEMORY);
        }
        if !self.control.skills {
            meta.remove(CAP_SKILLS);
        }
        if !self.control.connectors {
            meta.remove(CAP_CONNECTORS);
        }
        self.control.followup = self.worker.control.is_some()
            && peer[CAP_BRIEFINGS_FOLLOWUP] == true
            && meta.get(CAP_BRIEFINGS_FOLLOWUP) == Some(&Value::Bool(true));
        if !self.control.followup {
            meta.remove(CAP_BRIEFINGS_FOLLOWUP);
        }
    }
    pub(super) fn handle_control(&mut self, frame: JsonRpcFrame) -> Result<(), ClientError> {
        let Some(id) = frame.id else { return Ok(()) };
        let method = frame.method.unwrap_or_default();
        let Some(handler) = self.worker.control.clone().filter(|_| {
            self.control.followup && method == PREPARE_FOLLOWUP
                || self.control.schedule && schedule_method(&method)
                || self.control.away && away_method(&method)
                || self.control.history && method == HISTORY_READ
                || self.control.memory && memory_method(&method)
                || self.control.skills && skill_method(&method)
                || self.control.connectors && connector_method(&method)
        }) else {
            return self.send_json_frame(&JsonRpcFrame::error(
                Some(id),
                -32601,
                "unsupported_capability",
            ));
        };
        let params = frame.params.unwrap_or_default();
        if let Some(pending) = self.control.pending.as_mut() {
            // Two tabs may race on the first question. Share only an identical
            // preparation on this connection. Never coalesce prompts themselves.
            if method == PREPARE_FOLLOWUP && pending.params == params && pending.waiting.len() < 16
            {
                pending.waiting.push(id);
                return Ok(());
            }
            // Keep overlapping refreshes and edits ordered. Consumption still
            // happens at execution, so expired or replayed RPCs cannot write.
            if self.control.queued.len() < 8 && scoped_method(&method) {
                self.control
                    .queued
                    .push_back(JsonRpcFrame::request(id, method, params));
                return Ok(());
            }
            return self.send_json_frame(&JsonRpcFrame::error(Some(id), 409, "control_busy"));
        }
        let authority = if scoped_method(&method) {
            let Some(pair) = self
                .control
                .accept(&self.identity.hub_url, &id, params.clone())
            else {
                return self.send_json_frame(&JsonRpcFrame::error(
                    Some(id),
                    403,
                    "stale_schedule_control",
                ));
            };
            Some(pair)
        } else {
            None
        };
        let history = method == HISTORY_READ;
        let input = params.clone();
        let (tx, rx) = mpsc::sync_channel(1);
        thread::Builder::new()
            .name("atlink-control".into())
            .spawn(move || {
                let result = match authority {
                    Some((a, body)) if away_method(&method) && a.live() => {
                        handler.away(&a, &method, body)
                    }
                    Some((a, body)) if method == HISTORY_READ && a.live() => {
                        read_history(handler.as_ref(), &a, body)
                    }
                    Some((a, body)) if memory_method(&method) && a.live() => {
                        handler.memory(&a, &method, body)
                    }
                    Some((a, body)) if skill_method(&method) && a.live() => {
                        handler.skills(&a, &method, body)
                    }
                    Some((a, body)) if connector_method(&method) && a.live() => {
                        handler.connectors(&a, &method, body)
                    }
                    Some((a, body)) if a.live() => handler.schedule(&a, &method, body),
                    Some(_) => Err((403, "stale_schedule_control")),
                    None => handler.request(&method, input),
                };
                let reply = match result {
                    Ok(v) => JsonRpcFrame::success(id, v),
                    Err((code, msg)) => JsonRpcFrame::error(Some(id), code, msg),
                };
                let _ = tx.send(reply);
            })?;
        self.control.pending = Some(Preparation {
            history,
            params,
            waiting: vec![],
            replies: rx,
        });
        Ok(())
    }
    pub(super) fn drain_control(&mut self) -> Result<(), ClientError> {
        if let Some(pending) = self.control.pending.take() {
            match pending.replies.try_recv() {
                Ok(mut frame) => {
                    if let Some(value) = &frame.result {
                        frame.result = Some(self.config.scrubber.scrub_json(value));
                    }
                    if pending.history {
                        let max = self.clamped.max_frame_bytes as usize;
                        let budget = if self.chunking_negotiated {
                            atlink_core::wire::max_reassembled_bytes_for_frame_limit(max)
                        } else {
                            max
                        };
                        limit_history_frame(&mut frame, budget)?;
                    }
                    self.send_json_frame(&frame)?;
                    for id in pending.waiting {
                        frame.id = Some(id);
                        self.send_json_frame(&frame)?;
                    }
                }
                Err(mpsc::TryRecvError::Empty) => self.control.pending = Some(pending),
                Err(_) => return Err(ClientError::Backend("控制线程已退出".into())),
            }
        }
        while self.control.pending.is_none() {
            let Some(next) = self.control.queued.pop_front() else {
                break;
            };
            self.handle_control(next)?;
        }
        Ok(())
    }
}

#[test]
fn schedule_request_is_bound_single_use_and_dies_with_socket() {
    let connection = ScheduleConnection {
        agent_id: "device".into(),
        connection_id: "conn".into(),
        lease_epoch: 9,
    };
    let mut state = Control::default();
    state.connection = Some(connection.clone());
    let id = JsonRpcId::String("rpc".into());
    let msg = json!(ScheduleControl {
        connection,
        rpc_id: "rpc".into(),
        expires_at_ms: now_epoch_ms() + 10_000,
        active_grants: [("task".into(), 7)].into(),
        request: json!({})
    });
    for (key, wrong) in [
        ("agentId", json!("other")),
        ("connectionId", json!("earlier")),
        ("leaseEpoch", json!(8)),
    ] {
        let mut invalid = msg.clone();
        invalid["connection"][key] = wrong;
        assert!(state.accept("hub", &id, invalid).is_none());
    }
    let mut stale = msg.clone();
    stale["expiresAtMs"] = json!(now_epoch_ms());
    assert!(state.accept("hub", &id, stale).is_none());
    assert!(
        state
            .accept("hub", &JsonRpcId::Number(4), msg.clone())
            .is_none()
    );
    let (auth, _) = state.accept("hub", &id, msg.clone()).unwrap();
    assert!(auth.live());
    assert_eq!(auth.active_grants.get("task"), Some(&7));
    assert!(state.accept("hub", &id, msg).is_none());
    let guard = auth.connection_guard();
    assert!(guard.connected());
    drop(state);
    assert!(!guard.connected());
    assert!(!auth.live());
}

/// An oversized answer must not disconnect an otherwise healthy agent.
fn limit_history_frame(frame: &mut JsonRpcFrame, max: usize) -> Result<(), ClientError> {
    while let Some(result) = frame.result.as_ref() {
        if serde_json::to_vec(frame)?.len() <= max
            && serde_json::to_vec(result)?.len() <= HISTORY_MAX_BYTES
        {
            break;
        }
        // Keep a contiguous suffix even with a low negotiated frame limit.
        let mut page: HistoryPage = serde_json::from_value(frame.result.take().unwrap())?;
        if page.turns.len() <= 1 {
            *frame = JsonRpcFrame::error(frame.id.take(), 413, "history_too_large");
            break;
        }
        page.turns.remove(0);
        page.next_before_seq = Some(page.turns[0].seq);
        frame.result = Some(serde_json::to_value(page)?);
    }
    Ok(())
}

#[test]
fn oversized_history_without_chunking_is_an_rpc_error() {
    let id = JsonRpcId::String("req1".into());
    let turn = |seq| {
        json!({
            "seq":seq, "question":"Q", "answer":"x".repeat(512), "askedAtMs":10, "answeredAtMs":20
        })
    };
    let mut reply = JsonRpcFrame::success(
        id.clone(),
        json!({
            "projectId":"default","sessionId":"s", "turns":[turn(3),turn(7)], "nextBeforeSeq":null
        }),
    );
    limit_history_frame(&mut reply, 950).unwrap();
    let page = reply.result.as_ref().unwrap();
    assert_eq!(page["turns"].as_array().unwrap().len(), 1);
    assert_eq!(page["turns"][0]["seq"], 7);
    assert_eq!(page["nextBeforeSeq"], 7);
    limit_history_frame(&mut reply, 256).unwrap();
    assert_eq!(reply.id, Some(id));
    assert!(reply.result.is_none());
    assert_eq!(reply.error.unwrap().code, 413);
}
