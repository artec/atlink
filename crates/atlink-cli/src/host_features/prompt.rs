use super::*;
use crate::artifacts;
use atlink_client::BackendPermissionRequest;
use atlink_core::{PermissionOptionKind, filter_outbound_permission_options};

impl Backend {
    fn check_followup(&self, target: &Value, p: &Value) -> Local<()> {
        if !self.followup {
            return Err(denied());
        }
        let target: FollowupTarget =
            serde_json::from_value(target.clone()).map_err(|_| denied())?;
        if !target.valid()
            || p["sessionId"] != format!("briefing-{}", target.source_event_id)
            || p.get("projectId")
                .is_some_and(|id| id != &target.project_id)
            || readonly_text(p)?.trim().is_empty()
        {
            return Err(denied());
        }
        let g = self
            .host
            .project(&target.project_id)
            .map_err(|_| denied())?;
        validate_input(&g, p)
    }
    pub(super) fn run_guarded(
        &mut self,
        mut p: Value,
        emit: &mut dyn FnMut(TurnStreamEvent),
        permission: PermissionRequester<'_>,
    ) -> Local<String> {
        if let Some(target) = p["_meta"].get(CAP_BRIEFINGS_FOLLOWUP) {
            self.check_followup(target, &p)?;
            return self.inner.run_prompt(p, emit, &mut |_| Err(denied()));
        }
        let sid = p["sessionId"].as_str().ok_or_else(denied)?;
        let project = self.sessions.get(sid).ok_or_else(denied)?;
        let g = self.session(project, sid)?;
        if p.get("projectId").is_some_and(|v| v != project) {
            return Err(denied());
        }
        validate_input(&g, &p)?;
        let id = p["deliveryId"].as_str().unwrap_or_default().to_owned();
        let host = &self.host;
        let restricted = host.restricted(&g);
        let conn = host
            .connection
            .lock()
            .unwrap()
            .clone()
            .filter(|(_, guard)| guard.connected());
        let export = g.allow_artifacts && !restricted && conn.is_some() && !id.is_empty();
        let mut instruction = host.context(&g);
        if !instruction.is_empty() {
            instruction = format!("项目记忆（仅供参考）\n{instruction}\n");
        }
        if restricted {
            instruction.push_str("只读任务，禁止命令执行、写文件或修改状态。\n");
        }
        if export {
            instruction.push_str(
                "需要交付给用户的报告或图片请放入项目的 atlink-exports 目录。禁止放入凭据。\n",
            );
        }
        if !instruction.is_empty() {
            prepend(&mut p, instruction)?;
        }
        if restricted {
            let text = readonly_text(&p)?;
            return self.inner.run_readonly(
                project,
                p["sessionId"].as_str().ok_or_else(denied)?,
                &text,
                emit,
            );
        }
        let before = artifacts::snapshot(&g);
        let files = export.then(|| artifacts::exports(Path::new(&g.host_dir)));
        let result = self
            .inner
            .run_prompt(p, emit, &mut |r| host.permission(&g, r, permission))?;
        if result == "end_turn" && host.project(project).as_ref() == Ok(&g) {
            emit(TurnStreamEvent::Heartbeat);
            for change in artifacts::changes(&g, &before, &artifacts::snapshot(&g)) {
                emit(TurnStreamEvent::ProgressStep(change));
            }
            if let (Some(files), Some((c, guard))) = (files, conn)
                && !host.restricted(&g)
            {
                let target = artifacts::Target {
                    dir: &host.dir,
                    project: &g,
                    delivery: &id,
                    conn: &c,
                    guard: &guard,
                };
                artifacts::publish(target, &files, emit);
            }
        }
        Ok(result)
    }
}

pub(super) fn validate_input(g: &ProjectGrant, p: &Value) -> Local<()> {
    let offer = p["_meta"].get(CAP_ATTACHMENTS).is_some();
    let blocks = p["prompt"].as_array().ok_or_else(denied)?;
    if !g.allow_attachments && (offer || blocks.iter().any(|b| b["type"] != "text")) {
        return Err(ClientError::Backend("attachment_unavailable".into()));
    }
    for b in blocks.iter().filter(|b| b["type"] == "image") {
        use base64::{Engine, engine::general_purpose::STANDARD};
        let mime = b["mimeType"].as_str().unwrap_or_default();
        let raw = b["data"].as_str().unwrap_or_default();
        if !mime.starts_with("image/")
            || !media_type_allowed(mime)
            || raw.is_empty()
            || raw.len() as u64 > MAX_OBJECT_BYTES.div_ceil(3) * 4
            || !STANDARD
                .decode(raw)
                .is_ok_and(|d| d.len() as u64 <= MAX_OBJECT_BYTES)
        {
            return Err(denied());
        }
    }
    Ok(())
}

fn readonly_text(p: &Value) -> Local<String> {
    if p["_meta"].get(CAP_ATTACHMENTS).is_some() {
        return Err(denied());
    }
    let blocks = p["prompt"].as_array().ok_or_else(denied)?;
    let text = blocks
        .iter()
        .map(|v| match v["type"].as_str() {
            Some("text") => v["text"].as_str().ok_or_else(denied),
            _ => Err(denied()),
        })
        .collect::<Local<Vec<_>>>()?
        .join("\n");
    Ok(text)
}

fn prepend(p: &mut Value, prefix: String) -> Local<()> {
    let blocks = p["prompt"].as_array_mut().ok_or_else(denied)?;
    blocks.insert(0, json!({"type":"text","text":prefix}));
    Ok(())
}

impl Host {
    fn permission(
        &self,
        g: &ProjectGrant,
        mut r: BackendPermissionRequest,
        request: PermissionRequester<'_>,
    ) -> Local<String> {
        if !self.may_approve(g) {
            return r
                .options
                .iter()
                .find(|o| o.kind == PermissionOptionKind::RejectOnce)
                .map(|o| o.option_id.clone())
                .ok_or_else(denied);
        }
        let id = format!("perm-{}", generate_random_hex_id(16)?);
        r.perm_request_id = Some(id.clone());
        r.ttl_ms = self.timeout.clamp(60, 600) * 1000;
        let mut options = filter_outbound_permission_options(&r.options);
        for o in &mut options {
            o.name = self.scrubber.action_label(&o.name, 128);
        }
        let summary = self.scrubber.action_label(&r.summary_text, 512);
        let preview = self.scrubber.permission_preview(
            &r.summary_text,
            r.raw_input.as_ref().unwrap_or(&Value::Null),
            g.detail_preview == "safe_summary",
        );
        let path = self.dir.join("pending-permission.json");
        let pending = json!({"permRequestId":id,"summary":summary,"options":options,"preview":preview,
            "expiresAtMs":now()+r.ttl_ms});
        atomic_write_0600(&path, pending.to_string().as_bytes())?;
        *self.pending.lock().unwrap() = Some((id, g.clone()));
        let answer = request(r);
        self.pending.lock().unwrap().take();
        let _ = fs::remove_file(&path);
        if !self.may_approve(g) {
            return Err(denied());
        }
        answer
    }

    pub(super) fn may_approve(&self, g: &ProjectGrant) -> bool {
        self.project(&g.project_id).as_ref() == Ok(g) && !self.restricted(g)
    }
}
