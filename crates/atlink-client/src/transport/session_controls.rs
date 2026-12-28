//! 纠偏在当前连接直接交给取消句柄，不能排到模型线程的下一回合。
use super::*;
use atlink_core::wire::ext::*;

const STEER_LIMIT: usize = 128;

#[derive(Default)]
pub(super) struct Extensions {
    pub preview: bool,
    controls: bool,
    steer: bool,
    admitted: HashMap<(String, String), HashSet<String>>,
    confirmed: HashMap<(String, String, String), String>,
}
impl Extensions {
    pub fn admit(&mut self, sid: &str, token: &str) {
        if self.steer && self.admitted.len() < STEER_LIMIT {
            self.admitted.entry((sid.into(), token.into())).or_default();
        }
    }
    pub fn cancel(&mut self, sid: &str) {
        self.confirmed.retain(|(id, _, _), _| id != sid);
        self.admitted.retain(|(id, _), _| id != sid);
    }
    pub fn finish(&mut self, sid: &str, token: &str) {
        self.confirmed
            .retain(|(id, t, _), _| id != sid || t != token);
        self.admitted.remove(&(sid.into(), token.into()));
    }
    // 重复消息可能已经被执行，不能引导浏览器将它再次排队。
    fn rejected(&self, p: &SteerParams) -> Result<Value, (i64, &'static str)> {
        if self
            .admitted
            .get(&(p.session_id.clone(), p.turn_token.clone()))
            .is_some_and(|ids| ids.contains(&p.client_msg_id))
        {
            return Err((409, "duplicate_steer"));
        }
        if self
            .admitted
            .get(&(p.session_id.clone(), p.turn_token.clone()))
            .is_some_and(|ids| ids.len() >= STEER_LIMIT)
            || self.admitted.len() >= STEER_LIMIT
        {
            return Err((429, "steer_capacity"));
        }
        Ok(json!({"accepted":false}))
    }
    fn dispatch(
        &mut self,
        current: &std::sync::Mutex<Option<(String, String)>>,
        p: &SteerParams,
        send: impl FnOnce() -> Result<Value, (i64, &'static str)>,
    ) -> Result<Value, (i64, &'static str)> {
        let key = (
            p.session_id.clone(),
            p.turn_token.clone(),
            p.client_msg_id.clone(),
        );
        let digest = atlink_core::sha256_hex_lower(p.text.as_bytes());
        if self.confirmed.get(&key) == Some(&digest) {
            return Ok(json!({"accepted":true}));
        }
        let active = current.lock().unwrap();
        if !self.consume(active.as_ref(), p) {
            let turn = (p.session_id.clone(), p.turn_token.clone());
            if active.as_ref() == Some(&turn)
                && !self.admitted.contains_key(&turn)
                && self.admitted.len() < STEER_LIMIT
            {
                return Err((409, "steer_unavailable"));
            }
            return self.rejected(p);
        }
        drop(active);
        let reply = send()?;
        if reply["accepted"] == true {
            self.confirmed.insert(key, digest);
        } else if reply["accepted"] == false {
            // 仅明确未消费时释放占位。超时、错误或缺失回执继续防重。
            if let Some(ids) = self.admitted.get_mut(&(key.0, key.1)) {
                ids.remove(&key.2);
            }
        }
        Ok(reply)
    }
    fn consume(&mut self, active: Option<&(String, String)>, p: &SteerParams) -> bool {
        let key = (p.session_id.clone(), p.turn_token.clone());
        active == Some(&key)
            && self
                .admitted
                .get_mut(&key)
                .is_some_and(|ids| ids.len() < STEER_LIMIT && ids.insert(p.client_msg_id.clone()))
    }
}

impl ActiveWsSession<'_> {
    pub(super) fn configure_session_extensions(&mut self, peer: &Value, result: &mut Value) {
        let offered = &peer["clientCapabilities"]["_meta"];
        let meta = &mut result["agentCapabilities"]["_meta"];
        if !meta.is_object() {
            return;
        }
        meta[CAP_PERMISSION_PREVIEW] = json!(true);
        self.extensions.preview = offered[CAP_PERMISSION_PREVIEW] == true;
        let valid =
            serde_json::from_value::<ScheduleConnection>(offered[SCHEDULE_CONNECTION].clone())
                .is_ok_and(|c| {
                    c.agent_id == self.identity.agent_id
                        && valid_activity_id(&c.connection_id)
                        && Some(c.lease_epoch) == self.ledger.last_committed_lease_epoch().ok()
                });
        for (cap, enabled) in [
            (CAP_SESSION_CONTROLS, &mut self.extensions.controls),
            (CAP_TURN_STEER, &mut self.extensions.steer),
        ] {
            *enabled = valid && offered[cap] == true && meta[cap] == true;
            if !*enabled {
                meta.as_object_mut().unwrap().remove(cap);
            }
        }
    }

    pub(super) fn session_extension(&mut self, frame: JsonRpcFrame) -> Result<(), ClientError> {
        let Some(id) = frame.id else { return Ok(()) };
        let method = frame.method.unwrap_or_default();
        let steer = method == METHOD_STEER;
        if !(if steer {
            self.extensions.steer
        } else {
            self.extensions.controls
        }) {
            return self.send_json_frame(&JsonRpcFrame::error(
                Some(id),
                -32601,
                "unsupported_capability",
            ));
        }
        let params = frame.params.unwrap_or_default();
        let result = if steer {
            self.steer(params)
        } else {
            self.control_snapshot(params, method == METHOD_SESSION_SET_CONTROL)
        };
        let reply = match result {
            Ok(v) => JsonRpcFrame::success(id, self.config.scrubber.scrub_json(&v)),
            Err((code, message)) => JsonRpcFrame::error(Some(id), code, message),
        };
        self.send_json_frame(&reply)
    }

    fn steer(&mut self, params: Value) -> Result<Value, (i64, &'static str)> {
        let p = serde_json::from_value::<SteerParams>(params.clone())
            .ok()
            .filter(SteerParams::valid)
            .ok_or((-32602, "invalid_steer"))?;
        self.extensions
            .dispatch(&self.worker.heartbeat.current, &p, || {
                self.cancel_handle
                    .steer_turn(params)
                    .map_err(|_| (409, "steer_unavailable"))
            })
    }

    fn control_snapshot(&self, params: Value, write: bool) -> Result<Value, (i64, &'static str)> {
        let ok = if write {
            serde_json::from_value::<SetSessionControl>(params.clone()).is_ok_and(|p| p.valid())
        } else {
            serde_json::from_value::<SessionControlsQuery>(params.clone()).is_ok_and(|p| {
                atlink_core::validate_project_id(&p.project_id).is_ok()
                    && valid_activity_id(&p.session_id)
            })
        };
        if !ok {
            return Err((-32602, "invalid_control"));
        }
        if self.worker.active_turn.load(Ordering::Acquire)
            || self.config.reload.load(Ordering::Acquire)
            || self.draining
        {
            return Err((409, "control_busy"));
        }
        let v = self
            .call_worker_sync(|reply_tx| WorkerCommand::Controls {
                params,
                write,
                reply_tx,
            })
            .map_err(|_| (403, "control_denied"))?;
        serde_json::from_value::<SessionControlsSnapshot>(v.clone())
            .map_err(|_| (409, "invalid_snapshot"))?;
        Ok(v)
    }
}

#[test]
fn steer_requires_active_lease_turn_and_unique_id() {
    let mut state = Extensions {
        steer: true,
        ..Default::default()
    };
    let p = || SteerParams {
        session_id: "s".into(),
        turn_token: "t".into(),
        client_msg_id: "m".into(),
        text: "x".into(),
    };
    let active = ("s".into(), "t".into());
    assert!(!state.consume(Some(&active), &p()));
    state.admit("s", "t");
    assert!(!state.consume(None, &p()));
    assert_eq!(state.rejected(&p()).unwrap()["accepted"], false);
    assert!(!state.consume(Some(&("s".into(), "old".into())), &p()));
    let current = std::sync::Mutex::new(Some(active.clone()));
    state
        .dispatch(&current, &p(), || {
            assert!(current.try_lock().is_ok());
            Ok(json!({"accepted":true}))
        })
        .unwrap();
    assert!(!state.consume(Some(&active), &p()));
    assert!(state.rejected(&p()).is_err());
    assert_eq!(
        state
            .dispatch(&current, &p(), || panic!("duplicate"))
            .unwrap()["accepted"],
        true
    );
    let mut other = p();
    other.text = "other".into();
    assert!(
        state
            .dispatch(&current, &other, || panic!("changed"))
            .is_err()
    );
    for i in 1..128 {
        let mut m = p();
        m.client_msg_id = i.to_string();
        assert!(state.consume(Some(&active), &m));
    }
    let mut overflow = p();
    overflow.client_msg_id = "overflow".into();
    assert!(!state.consume(Some(&active), &overflow));
    assert_eq!(state.rejected(&overflow), Err((429, "steer_capacity")));
    state.cancel("s");
    assert!(!state.consume(Some(&active), &p()));
}

#[test]
fn closeout_steer_retry_only_after_explicit_refusal() {
    let mut state = Extensions {
        steer: true,
        ..Default::default()
    };
    state.admit("s", "t");
    let active = std::sync::Mutex::new(Some(("s".into(), "t".into())));
    let p = SteerParams {
        session_id: "s".into(),
        turn_token: "t".into(),
        client_msg_id: "m".into(),
        text: "x".into(),
    };
    let send = |reply| Ok(json!({"accepted":reply}));
    assert_eq!(state.dispatch(&active, &p, || send(false)), send(false));
    assert_eq!(state.dispatch(&active, &p, || send(true)), send(true));
    assert_eq!(
        state.dispatch(&active, &p, || panic!("replayed")),
        send(true)
    );
    let unknown = SteerParams {
        client_msg_id: "unknown".into(),
        ..p
    };
    assert!(
        state
            .dispatch(&active, &unknown, || Err((409, "timeout")))
            .is_err()
    );
    assert_eq!(
        state.dispatch(&active, &unknown, || panic!("uncertain")),
        Err((409, "duplicate_steer"))
    );
}

#[test]
fn closeout_steer_turn_capacity() {
    let mut state = Extensions {
        steer: true,
        ..Default::default()
    };
    for n in 0..128 {
        state.admit("s", &n.to_string());
    }
    state.admit("s", "overflow");
    let active = std::sync::Mutex::new(Some(("s".into(), "overflow".into())));
    let p = SteerParams {
        session_id: "s".into(),
        turn_token: "overflow".into(),
        client_msg_id: "m".into(),
        text: "x".into(),
    };
    assert_eq!(
        state.dispatch(&active, &p, || panic!("full")),
        Err((429, "steer_capacity"))
    );
}
