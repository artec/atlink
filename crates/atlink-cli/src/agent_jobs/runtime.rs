use super::*;
use std::time::Duration;
mod follow;
#[cfg(test)]
mod w12;

impl Jobs {
    pub(crate) fn connect(self: &Arc<Self>, c: ScheduleConnection, g: ConnectionGuard) {
        if !self.hold_scheduler() {
            return;
        }
        let mut live = self.live.lock().unwrap();
        let first = live.is_none();
        *live = Some((c, g));
        if !first {
            return;
        }
        drop(live);
        let weak = Arc::downgrade(self);
        std::thread::spawn(move || {
            while let Some(j) = weak.upgrade() {
                let cur = j.live.lock().unwrap().clone();
                if let Some((c, g)) = cur
                    && g.connected()
                    && j.tick(&c).is_err()
                {
                    eprintln!("{} 定时任务暂不可用，稍后重试", j.kind.label())
                }
                drop(j);
                std::thread::sleep(Duration::from_secs(2))
            }
        });
    }
    fn hold_scheduler(&self) -> bool {
        let mut slot = self.scheduler_lock.lock().unwrap();
        if slot.is_some() {
            return true;
        }
        match acquire_scheduler_lock(&self.dir) {
            Ok(file) => {
                *slot = Some(file);
                true
            }
            Err(_) => false,
        }
    }
    fn tick(&self, c: &ScheduleConnection) -> Result<()> {
        let mut s = self.scope(c)?;
        let mut db = self.open()?;
        recover_unknown(&mut db, &s.key)?;
        flush(&db, &mut s)?;
        if instance_blocked(&self.dir) || !self.active(c) {
            return Ok(());
        }
        self.invalidate_grants(&mut db, &s)?;
        self.dispatch_due(c, &mut db, &mut s)
    }
    fn invalidate_grants(&self, db: &mut Connection, s: &Scope) -> Result<()> {
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for mut t in load(&tx, &s.key)? {
            if t.phase == "enabled" && (!self.mapped(&t) || !fence(s, &t)?) {
                t.pause();
                t.revision += 1;
                save(&tx, &s.key, &t)?;
            }
        }
        tx.commit()?;
        Ok(())
    }
    fn dispatch_due(
        &self,
        c: &ScheduleConnection,
        db: &mut Connection,
        s: &mut Scope,
    ) -> Result<()> {
        let now = self.now_ms();
        let mut ready = load(db, &s.key)?;
        ready.sort_by_key(|t| t.next);
        for t in ready {
            if !runnable(&t) || !self.mapped(&t) {
                continue;
            }
            if skip_if_missed(db, &s.key, &t, now)? {
                continue;
            }
            match self.register_state(s, &t)? {
                RegisterState::Wait => continue,
                RegisterState::Ready => {
                    if t.next.is_none_or(|n| n > now) {
                        continue;
                    }
                    if let Some(run) = reserve(db, &s.key, &t, now, true)? {
                        self.execute(c, db, s, &run)?;
                    }
                    return Ok(());
                }
                RegisterState::Lost => {
                    reserve(db, &s.key, &t, now, false)?;
                }
            }
        }
        Ok(())
    }
    fn register_state(&self, s: &mut Scope, t: &Task) -> Result<RegisterState> {
        if !fence(s, t)? {
            return Ok(RegisterState::Lost);
        }
        let reg = RegisterGrant {
            schedule_id: t.id.clone(),
            publish_auth_epoch: t.epoch,
            expected_revoke_version: t.version,
            publish_mode: PublishMode::WithBody,
            allow_followup: true,
        };
        Ok(
            match s
                .ledger
                .enqueue_activity(&s.target, ActivityOperation::Register(&reg))?
            {
                ActivityOutcome::Pending => RegisterState::Wait,
                ActivityOutcome::Accepted(_) => RegisterState::Ready,
                _ => RegisterState::Lost,
            },
        )
    }
    fn allowed(&self, c: &ScheduleConnection, k: &str, t: &Task) -> bool {
        self.scope(c)
            .and_then(|s| {
                Ok(
                    s.key == k
                        && self.mapped(t)
                        && fence(&s, t)?
                        && unchanged(&self.open()?, k, t)?,
                )
            })
            .unwrap_or(false)
    }
    fn execute(
        &self,
        c: &ScheduleConnection,
        db: &mut Connection,
        s: &Scope,
        t: &Task,
    ) -> Result<()> {
        let label = time::previous(&t.d, self.now_ms());
        let prompt = format!(
            "{}\n{}请生成简报正文。",
            t.d.instruction,
            label
                .as_ref()
                .map(|v| format!("统计日期：{v}。"))
                .unwrap_or_default()
        );
        let mut body = String::new();
        let stop = || !self.allowed(c, &s.key, t);
        let result = self.runner.run(&t.root, &prompt, &stop, &mut |e| {
            if let TurnStreamEvent::TextDelta(a) = e {
                body = a
            }
        });
        if !matches!(result.as_deref(), Ok("end_turn")) {
            body.clear()
        }
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if self.scope(c)?.key != s.key
            || !self.mapped(t)
            || !unchanged(&tx, &s.key, t)?
            || !fence(s, t)?
        {
            drop(tx);
            mark_review(db, &s.key, t)?;
            return Ok(());
        }
        let report = payload(t, self.scrubber.scrub_text(&body), label, self.now_ms())?;
        tx.execute(
            "INSERT INTO reports VALUES(?,?,?,1)",
            params![
                s.key,
                report.source_event_id,
                serde_json::to_string(&report)?
            ],
        )?;
        finish_run(&tx, &s.key, t)?;
        tx.commit()?;
        Ok(())
    }
}
fn fence(s: &Scope, t: &Task) -> Result<bool> {
    let (floor, version) = s.ledger.activity_fence(&s.target, &t.id)?;
    Ok(t.epoch >= floor && version == t.version)
}
fn unchanged(db: &Connection, k: &str, t: &Task) -> Result<bool> {
    Ok(load(db, k)?
        .iter()
        .any(|x| x.id == t.id && x.revision == t.revision && x.epoch == t.epoch))
}
// 在启动模型之前消费一次额度，崩溃后不重投结果未知的轮次。
fn reserve(
    db: &mut Connection,
    k: &str,
    t: &Task,
    now: i64,
    granted: bool,
) -> Result<Option<Task>> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if t.phase != "enabled" || !unchanged(&tx, k, t)? {
        return Ok(None);
    }
    let mut t = t.clone();
    t.revision += 1;
    if !granted {
        t.pause()
    } else {
        if t.next.is_none_or(|n| n > now) || t.used >= t.limit() {
            return Ok(None);
        }
        t.used += 1;
        t.run = "reserved".into();
        t.next = time::next(&t.d.time, now).filter(|_| t.used < t.limit());
        if t.next.is_none() {
            t.phase = "exhausted".into()
        }
    }
    save(&tx, k, &t)?;
    tx.commit()?;
    Ok(granted.then_some(t))
}
enum RegisterState {
    Wait,
    Ready,
    Lost,
}
fn runnable(t: &Task) -> bool {
    t.phase == "enabled" && t.run != "reserved" && t.run != "review"
}
fn recover_unknown(db: &mut Connection, k: &str) -> Result<()> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    for mut t in load(&tx, k)? {
        if t.run == "reserved" {
            t.run = "review".into();
            t.phase = "review".into();
            t.next = None;
            t.revision += 1;
            save(&tx, k, &t)?;
        }
    }
    tx.commit()?;
    Ok(())
}
fn skip_if_missed(db: &mut Connection, k: &str, t: &Task, now: i64) -> Result<bool> {
    let Some(due) = t.next else {
        return Ok(false);
    };
    if !time::missed(&t.d.time, due, now) {
        return Ok(false);
    }
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if !unchanged(&tx, k, t)? {
        return Ok(true);
    }
    let mut t = t.clone();
    t.revision += 1;
    t.next = time::next(&t.d.time, now);
    if t.next.is_none() {
        t.phase = "exhausted".into();
    }
    save(&tx, k, &t)?;
    tx.commit()?;
    Ok(true)
}
fn mark_review(db: &mut Connection, k: &str, t: &Task) -> Result<()> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if let Some(mut cur) = load(&tx, k)?.into_iter().find(|x| x.id == t.id) {
        cur.run = "review".into();
        cur.phase = "review".into();
        cur.next = None;
        cur.revision += 1;
        save(&tx, k, &cur)?;
    }
    tx.commit()?;
    Ok(())
}
fn finish_run(db: &Connection, k: &str, t: &Task) -> Result<()> {
    if let Some(mut cur) = load(db, k)?.into_iter().find(|x| x.id == t.id) {
        cur.run = "done".into();
        save(db, k, &cur)?;
    }
    Ok(())
}
fn flush(db: &Connection, s: &mut Scope) -> Result<()> {
    let mut st = db.prepare("SELECT data FROM reports WHERE owner=? AND pending=1 LIMIT 16")?;
    for row in st.query_map([&s.key], |r| r.get::<_, String>(0))? {
        let p: ActivityPublishPayload = serde_json::from_str(&row?)?;
        let outcome = s
            .ledger
            .enqueue_activity(&s.target, ActivityOperation::Publish(&p))?;
        match outcome {
            ActivityOutcome::Pending => {}
            ActivityOutcome::Accepted(_) => {
                db.execute(
                    "UPDATE reports SET pending=0 WHERE owner=? AND event=?",
                    params![s.key, p.source_event_id],
                )?;
            }
            ActivityOutcome::Rejected { .. } | ActivityOutcome::Overflow => {
                eprintln!("简报发布被拒绝或队列已满");
                db.execute(
                    "UPDATE reports SET pending=0 WHERE owner=? AND event=?",
                    params![s.key, p.source_event_id],
                )?;
            }
        }
    }
    Ok(())
}
fn payload(
    t: &Task,
    body: String,
    label: Option<String>,
    now: i64,
) -> Result<ActivityPublishPayload> {
    let body = body.replace('\0', "");
    let ok = !body.trim().is_empty();
    let event = atlink_client::generate_random_hex_id(16)?;
    let p = ActivityPublishPayload {
        action_id: None,
        body_markdown: ok.then(|| body[..body.floor_char_boundary(MAX_BODY_BYTES)].into()),
        body_truncated: body.len() > MAX_BODY_BYTES && ok,
        kind: if ok {
            ActivityKind::Briefing
        } else {
            ActivityKind::Failed
        },
        occurred_at_ms: now,
        origin_session_id: ok.then(|| format!("report-{event}")),
        original_bytes: if ok { body.len() as i32 } else { 0 },
        project_alias: t.d.project_id.chars().take(80).collect(),
        project_id: t.d.project_id.clone(),
        publish_auth_epoch: t.epoch,
        publish_mode: PublishMode::WithBody,
        schedule_id: t.id.clone(),
        source_event_id: event,
        stats_window_label: label,
        summary: if ok {
            body.chars().take(160).collect()
        } else {
            "本轮未能生成简报".into()
        },
        title: t.d.title.chars().take(80).collect(),
    };
    if !p.is_valid() {
        return Err(error());
    }
    Ok(p)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> (PathBuf, Connection, HashMap<String, String>, Value) {
        fixture_for(JobKind::Codex)
    }
    fn fixture_for(kind: JobKind) -> (PathBuf, Connection, HashMap<String, String>, Value) {
        let dir = std::env::temp_dir().join(atlink_client::generate_random_hex_id(12).unwrap());
        atlink_client::ensure_secure_dir_0700(&dir).unwrap();
        let db = open(&dir, kind).unwrap();
        let p = json!({"projectId":"p","title":"每小时","instruction":"private","requestedAtMs":1000,"clientRequestId":"x","time":{"kind":"fixed_interval","anchorMs":2000,"everyMs":3600000}});
        (dir, db, [("p".into(), "/private/project".into())].into(), p)
    }
    #[test]
    fn panel_approval_checks_revision_project_and_owner() {
        check_panel(JobKind::Codex);
    }
    #[test]
    fn claude_panel_checks_revision_project_and_owner() {
        check_panel(JobKind::Claude);
    }
    fn check_panel(kind: JobKind) {
        use atlink_core::RedactedSecret;
        let (dir, db, _, mut draft) = fixture_for(kind);
        let root = canonical(dir.to_str().unwrap()).unwrap();
        let b = BoundIdentity {
            hub_url: "https://link.example.test".into(),
            discovery_url: "https://link.example.test/link/v0/endpoint".into(),
            agent_id: "a".into(),
            agent_token: Some(RedactedSecret::new("fixture")),
            ledger_id: "local".into(),
            instance_id: "test".into(),
            host_signing_pkcs8_base64: RedactedSecret::new("fixture"),
            keyring: Default::default(),
        };
        b.save_to_dir(&dir).unwrap();
        let ledger = LocalLedger::open(&dir, &b.ledger_id).unwrap();
        let conn = Connection::open(ledger.db_path()).unwrap();
        conn.execute(
            "INSERT INTO activity_targets(agent,hub,user,label) VALUES(?,?,?,?)",
            params![b.agent_id, b.hub_url, "owner", "Owner"],
        )
        .unwrap();
        let k = Scope::new(&dir, &b).unwrap().key;
        draft["projectId"] = json!("default");
        let project = [("default".to_owned(), root.clone())].into();
        let reply = control(
            &db,
            &k,
            &project,
            &Default::default(),
            SCHEDULE_CREATE,
            draft,
            1000,
        )
        .unwrap();
        let id = reply["task"]["id"].as_str().unwrap();
        let enable = format!("enable/{id}/1");
        assert!(panel_tasks(kind, &dir, &root, &format!("enable/{id}/2")).is_err());
        assert!(panel_tasks(kind, &dir, dir.parent().unwrap().to_str().unwrap(), &enable).is_err());
        assert_eq!(
            panel_tasks(kind, &dir, &root, "list").unwrap()["tasks"][0]["phase"],
            "draft"
        );
        panel_tasks(kind, &dir, &root, &enable).unwrap();
        assert!(panel_tasks(kind, &dir, &root, &enable).is_err());
        assert_eq!(
            panel_tasks(kind, &dir, &root, "list").unwrap()["tasks"][0]["phase"],
            "enabled"
        );
        panel_tasks(kind, &dir, &root, &format!("pause/{id}/2")).unwrap();
        assert_eq!(
            panel_tasks(kind, &dir, &root, "list").unwrap()["tasks"][0]["phase"],
            "paused"
        );
        conn.execute("UPDATE activity_targets SET user='different'", [])
            .unwrap();
        assert_eq!(
            panel_tasks(kind, &dir, &root, "list").unwrap()["tasks"],
            json!([])
        );
        drop((db, conn, ledger));
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn scoped_drafts() {
        let (dir, db, map, p) = fixture();
        let call = |owner: &str, m: &str, v: Value| {
            control(&db, owner, &map, &Default::default(), m, v, 1000)
        };
        let draft = call("a", SCHEDULE_CREATE, p.clone()).unwrap();
        assert_eq!(draft, call("a", SCHEDULE_CREATE, p.clone()).unwrap());
        assert!(!draft.to_string().contains("private"));
        assert_eq!(draft["task"]["phase"], "draft");
        let mut other = p.clone();
        other["instruction"] = json!("changed");
        assert_eq!(call("a", SCHEDULE_CREATE, other).unwrap_err().0, 409);
        let mut unsafe_request = p.clone();
        unsafe_request["enabled"] = json!(true);
        assert_eq!(
            call("a", SCHEDULE_CREATE, unsafe_request).unwrap_err(),
            INVALID
        );
        let mut op = json!({"id":draft["task"]["id"],"revision":1,"projectId":"p"});
        assert_eq!(call("b", SCHEDULE_DELETE, op.clone()).unwrap_err(), DENIED);
        assert_eq!(call("a", SCHEDULE_PAUSE, op.clone()).unwrap_err(), DENIED);
        assert_eq!(call("a", "enable", op.clone()).unwrap_err(), DENIED);
        op["revision"] = json!(2);
        assert!(call("a", SCHEDULE_DELETE, op.clone()).is_err());
        op["revision"] = json!(1);
        call("a", SCHEDULE_DELETE, op).unwrap();
        assert!(call("a", SCHEDULE_CREATE, p).is_err());
        assert_eq!(
            call("a", SCHEDULE_LIST, json!({"projectId":"p"})).unwrap()["tasks"],
            json!([])
        );
        drop(db);
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn dispatch_survives_restart_and_pause_requires_grant() {
        let (dir, mut db, map, p) = fixture();
        control(
            &db,
            "a",
            &map,
            &Default::default(),
            SCHEDULE_CREATE,
            p,
            1000,
        )
        .unwrap();
        let mut t = load(&db, "a").unwrap().pop().unwrap();
        t.phase = "enabled".into();
        t.epoch = 3;
        t.next = Some(2000);
        save(&db, "a", &t).unwrap();
        assert!(reserve(&mut db, "a", &t, 1999, true).unwrap().is_none());
        let r = reserve(&mut db, "a", &t, 2000, true).unwrap().unwrap();
        drop(db);
        let mut db = open(&dir, JobKind::Codex).unwrap();
        assert!(reserve(&mut db, "a", &t, 2000, true).unwrap().is_none());
        assert_eq!(load(&db, "a").unwrap()[0].used, 1);
        let op = json!({"projectId":"p","id":r.id,"revision":r.revision});
        for epoch in [2, 3] {
            let grants = [(r.id.clone(), epoch)].into();
            assert_eq!(
                control(&db, "a", &map, &grants, SCHEDULE_PAUSE, op.clone(), 2000).is_ok(),
                epoch == 3
            );
        }
        assert!(!unchanged(&db, "a", &r).unwrap());
        assert!(reserve(&mut db, "a", &r, 5000000, true).unwrap().is_none());
        let a = payload(&r, "简报".repeat(20000), None, 2000).unwrap();
        assert!(a.body_truncated && a.is_valid());
        assert_eq!(
            payload(&r, String::new(), None, 2000).unwrap().kind,
            ActivityKind::Failed
        );
        drop(db);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
