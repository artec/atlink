//! 与普通派活共用受限目录与 SQLite 连接，独立队列和回执。
//! 键包含 Hub 与用户及不可复用的绑定，绝不跨身份继承。
use super::{BoundIdentity, ClientError, LocalLedger};
use atlink_core::wire::ext::*;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

mod source;

type Result<T> = std::result::Result<T, ClientError>;

pub(super) fn migrate(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS activity_targets(
        agent TEXT NOT NULL,hub TEXT NOT NULL,user TEXT NOT NULL,label TEXT NOT NULL,
        PRIMARY KEY(agent,hub));
        CREATE TABLE IF NOT EXISTS activity_queue(
        owner TEXT NOT NULL, item TEXT NOT NULL, method TEXT NOT NULL, task TEXT NOT NULL,
        epoch INTEGER NOT NULL, priority INTEGER NOT NULL, digest TEXT NOT NULL,
        payload TEXT, outcome TEXT, created_ms INTEGER NOT NULL,
        CHECK((payload IS NULL)<>(outcome IS NULL)),PRIMARY KEY(owner,item));
        CREATE INDEX IF NOT EXISTS activity_pending ON activity_queue(owner,priority,created_ms)
        WHERE outcome IS NULL;
        CREATE INDEX IF NOT EXISTS activity_scope ON activity_queue(owner,task,method,epoch);
        CREATE TABLE IF NOT EXISTS activity_sources(
        owner TEXT NOT NULL,item TEXT NOT NULL,task TEXT NOT NULL,epoch INTEGER NOT NULL,
        expires_ms INTEGER NOT NULL,proof BLOB NOT NULL,PRIMARY KEY(owner,item));
        CREATE INDEX IF NOT EXISTS activity_source_expiry ON activity_sources(expires_ms);
        CREATE INDEX IF NOT EXISTS activity_source_scope ON activity_sources(owner,task,epoch);
        CREATE TABLE IF NOT EXISTS activity_fences(
        owner TEXT NOT NULL,task TEXT NOT NULL,cutoff INTEGER NOT NULL DEFAULT 0,
        version INTEGER NOT NULL DEFAULT 0,PRIMARY KEY(owner,task));",
    )?;
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActivityTarget {
    pub hub_url: String,
    pub agent_id: String,
    pub hub_user_id: String,
    pub owner_account_label: String,
}

impl ActivityTarget {
    fn key(&self) -> String {
        serde_json::to_string(&(&self.hub_url, &self.agent_id, &self.hub_user_id))
            .expect("strings serialize")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ActivityOutcome {
    Pending,
    Accepted(Value),
    Rejected { code: String },
    Overflow,
}

pub enum ActivityOperation<'a> {
    Register(&'a RegisterGrant),
    Publish(&'a ActivityPublishPayload),
    Resolve(&'a ResolveAction),
    Revoke(&'a RevokeSchedule),
}

pub(crate) struct Queued {
    pub key: String,
    pub method: String,
    pub payload: Value,
    pub digest: String,
    pub task: String,
    pub epoch: i64,
    pub priority: i64,
}

fn invalid() -> ClientError {
    ClientError::Backend("动态收件身份、授权或内容不匹配".into())
}

impl Queued {
    fn new(op: ActivityOperation<'_>) -> Result<Self> {
        let (method, task, epoch, id, priority, payload) = match op {
            ActivityOperation::Register(g)
                if valid_activity_id(&g.schedule_id)
                    && g.expected_revoke_version >= 0
                    && (1..i64::MAX).contains(&g.publish_auth_epoch)
                    && (!g.allow_followup || g.publish_mode == PublishMode::WithBody) =>
            {
                (
                    REGISTER_GRANT,
                    g.schedule_id.clone(),
                    g.publish_auth_epoch,
                    "",
                    1,
                    serde_json::to_value(g)?,
                )
            }
            ActivityOperation::Revoke(r)
                if valid_activity_id(&r.schedule_id)
                    && (1..i64::MAX).contains(&r.revoked_up_to_auth_epoch) =>
            {
                (
                    REVOKE_SCHEDULE,
                    r.schedule_id.clone(),
                    r.revoked_up_to_auth_epoch,
                    "",
                    0,
                    serde_json::to_value(r)?,
                )
            }
            ActivityOperation::Resolve(r) if valid_activity_id(&r.action_id) => (
                RESOLVE_ACTION,
                String::new(),
                0,
                r.action_id.as_str(),
                0,
                serde_json::to_value(r)?,
            ),
            ActivityOperation::Publish(p) if p.is_valid() => (
                PUBLISH,
                p.schedule_id.clone(),
                p.publish_auth_epoch,
                p.source_event_id.as_str(),
                if p.kind == ActivityKind::NeedsYou {
                    2
                } else {
                    3
                },
                json!({"payload":p,"contentSha256":canonical_activity_digest(p)}),
            ),
            _ => return Err(invalid()),
        };
        let key = if id.is_empty() {
            serde_json::to_string(&(method, &task, epoch))?
        } else {
            serde_json::to_string(&(method, id))?
        };
        let digest =
            atlink_core::sha256_hex_lower(atlink_core::canonical_json(&payload).as_bytes());
        Ok(Self {
            key,
            method: method.into(),
            payload,
            digest,
            task,
            epoch,
            priority,
        })
    }

    pub(crate) fn matches(&self, target: &ActivityTarget, v: &Value) -> bool {
        let p = &self.payload;
        match self.method.as_str() {
            PUBLISH => {
                let event = &p["payload"]["sourceEventId"];
                v["sourceEventId"] == *event
                    && v["contentSha256"] == p["contentSha256"]
                    && v["receiptId"]
                        == activity_receipt_id(&target.agent_id, event.as_str().unwrap_or_default())
                    && v["feedSeq"].as_i64().is_some_and(|n| n > 0)
                    && (p["payload"]["kind"] != "briefing"
                        || v["briefingId"].as_str().is_some_and(valid_activity_id))
            }
            REGISTER_GRANT => [
                "scheduleId",
                "publishAuthEpoch",
                "publishMode",
                "allowFollowup",
            ]
            .iter()
            .all(|k| v[*k] == p[*k]),
            REVOKE_SCHEDULE => {
                v["scheduleId"] == p["scheduleId"]
                    && v["revokedUpToAuthEpoch"] == self.epoch
                    && v["minValidAuthEpoch"]
                        .as_i64()
                        .is_some_and(|n| n > self.epoch)
                    && v["currentRevokeVersion"].as_i64().is_some_and(|n| n > 0)
            }
            REPORT_GAP => {
                v["utcDay"] == p["utcDay"] && v["feedSeq"].as_i64().is_some_and(|n| n > 0)
            }
            RESOLVE_ACTION => v["actionId"] == p["actionId"] && v["resolution"] == p["resolution"],
            _ => false,
        }
    }
}

impl LocalLedger {
    pub(crate) fn bind_activity_target(
        &mut self,
        identity: &BoundIdentity,
        recipient: ActivityRecipient,
    ) -> Result<ActivityTarget> {
        identity.require_agent_token()?;
        if recipient.lease_epoch == 0
            || self.last_committed_lease_epoch()? != recipient.lease_epoch
            || identity.agent_id != recipient.agent_id
            || !valid_activity_id(&recipient.hub_user_id)
            || !valid_activity_id(&recipient.owner_account_label)
        {
            return Err(invalid());
        }
        let n = self.conn.execute(
            "INSERT INTO activity_targets(agent,hub,user,label) VALUES(?1,?2,?3,?4)
            ON CONFLICT(agent,hub) DO UPDATE SET label=excluded.label WHERE user=excluded.user",
            params![
                identity.agent_id,
                identity.hub_url,
                recipient.hub_user_id,
                recipient.owner_account_label
            ],
        )?;
        if n != 1 {
            return Err(invalid());
        }
        self.activity_target(identity)
    }

    pub fn activity_target(&self, identity: &BoundIdentity) -> Result<ActivityTarget> {
        identity.require_agent_token()?;
        self.conn
            .query_row(
                "SELECT user,label FROM activity_targets WHERE agent=?1 AND hub=?2",
                params![identity.agent_id, identity.hub_url],
                |r| {
                    Ok(ActivityTarget {
                        agent_id: identity.agent_id.clone(),
                        hub_url: identity.hub_url.clone(),
                        hub_user_id: r.get(0)?,
                        owner_account_label: r.get(1)?,
                    })
                },
            )
            .optional()?
            .ok_or_else(invalid)
    }

    /// (最低可用代次, 最近已知撤销版本)。仅供下一次本机显式确认读取。
    pub fn activity_fence(&self, target: &ActivityTarget, task: &str) -> Result<(i64, i64)> {
        Ok(self
            .conn
            .query_row(
                "SELECT cutoff+1,version FROM activity_fences WHERE owner=?1 AND task=?2",
                params![target.key(), task],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
            .unwrap_or((1, 0)))
    }

    /// 仅取回同一发布源的最小签收事实，扫描器不必反复读会话正文。
    pub fn publication_outcome(
        &self,
        target: &ActivityTarget,
        task: &str,
        epoch: i64,
        event: &str,
    ) -> Result<Option<(ActivityOutcome, Option<String>)>> {
        let key = serde_json::to_string(&(PUBLISH, event))?;
        let row = self
            .conn
            .query_row(
                "SELECT outcome,json_extract(payload,'$.contentSha256')
            FROM activity_queue WHERE owner=?1 AND item=?2 AND task=?3 AND epoch=?4",
                params![target.key(), key, task, epoch],
                |r| {
                    Ok((
                        r.get::<_, Option<String>>(0)?,
                        r.get::<_, Option<String>>(1)?,
                    ))
                },
            )
            .optional()?;
        row.map(|(raw, mut hash)| {
            let state = outcome(raw)?;
            if let ActivityOutcome::Accepted(v) = &state {
                hash = v["contentSha256"].as_str().map(str::to_owned);
            }
            Ok((state, hash))
        })
        .transpose()
    }

    /// Stop queued publication even after losing the network credential. This
    /// path cannot publish or create a ledger. None means the account's queue
    /// is no longer on this machine, not that the Hub confirmed revocation.
    pub fn revoke_existing(
        dir: &std::path::Path,
        target: &ActivityTarget,
        revoke: &RevokeSchedule,
    ) -> Result<Option<ActivityOutcome>> {
        let db_path = dir.join(super::LEDGER_FILE_NAME);
        if !db_path.try_exists()? {
            return Ok(None);
        }
        super::ensure_secure_dir_0700(dir)?;
        let conn =
            Connection::open_with_flags(&db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        conn.execute_batch(
            "PRAGMA busy_timeout=5000; PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON;",
        )?;
        super::enforce_sqlite_files_0600(&db_path)?;
        let known: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM activity_targets WHERE agent=?1 AND hub=?2 AND user=?3)",
            params![target.agent_id, target.hub_url, target.hub_user_id],
            |r| r.get(0),
        )?;
        if !known {
            return Ok(None);
        }
        let mut ledger = Self { conn, db_path };
        ledger
            .enqueue_activity(target, ActivityOperation::Revoke(revoke))
            .map(Some)
    }

    pub fn enqueue_activity(
        &mut self,
        target: &ActivityTarget,
        op: ActivityOperation<'_>,
    ) -> Result<ActivityOutcome> {
        let item = Queued::new(op)?;
        let owner = target.key();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let known: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM activity_targets WHERE agent=?1 AND hub=?2 AND user=?3)",
            params![target.agent_id, target.hub_url, target.hub_user_id],
            |r| r.get(0),
        )?;
        if !known {
            return Err(invalid());
        }
        if item.method == REGISTER_GRANT && below_cutoff(&tx, &owner, &item)? {
            return Ok(rejected("revoked"));
        }
        if let Some((digest, result)) = tx
            .query_row(
                "SELECT digest,outcome FROM activity_queue WHERE owner=?1 AND item=?2",
                params![owner, item.key],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
            )
            .optional()?
        {
            if digest != item.digest {
                return Err(invalid());
            }
            return outcome(result);
        }
        if item.method == REVOKE_SCHEDULE {
            fence(&tx, &owner, &item.task, item.epoch, 0)?;
        } else if item.epoch > 0 && below_cutoff(&tx, &owner, &item)? {
            return Ok(rejected("revoked"));
        }
        let now = crate::transport::worker::now_epoch_ms() as i64;
        if item.method == REGISTER_GRANT {
            // 本机新确认已取代旧意图。只拦截旧待发项，不修改云端撤销版本。
            fence(&tx, &owner, &item.task, item.epoch - 1, 0)?;
        }
        let state = insert(&tx, &owner, &item, now)?;
        tx.commit()?;
        Ok(state)
    }

    pub(crate) fn expire_publications(&mut self, target: &ActivityTarget, now: i64) -> Result<()> {
        let owner = target.key();
        let cutoff = now.saturating_sub(72 * 3_600_000);
        let pending: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM activity_queue
            WHERE owner=?1 AND method=?2 AND outcome IS NULL AND created_ms<=?3)",
            params![owner, PUBLISH, cutoff],
            |r| r.get(0),
        )?;
        if !pending {
            return Ok(());
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let n = tx.execute(
            "UPDATE activity_queue SET payload=NULL,outcome=?4
            WHERE owner=?1 AND method=?2 AND outcome IS NULL AND created_ms<=?3",
            params![
                owner,
                PUBLISH,
                cutoff,
                serde_json::to_string(&ActivityOutcome::Overflow)?
            ],
        )?;
        if n > 0 {
            record_gap(&tx, &owner, now)?
        }
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn next_activity(
        &self,
        target: &ActivityTarget,
        high: bool,
    ) -> Result<Option<Queued>> {
        let row=self.conn.query_row("SELECT item,method,payload,digest,task,epoch,priority
            FROM activity_queue q WHERE owner=?1 AND outcome IS NULL AND (priority<3)=?2
            AND (method<>?3 OR EXISTS(SELECT 1 FROM activity_queue g WHERE g.owner=q.owner
             AND g.task=q.task AND g.epoch=q.epoch AND g.method=?4 AND json_extract(g.outcome,'$.Accepted.publishMode')=json_extract(q.payload,'$.payload.publishMode')))
            AND (q.method<>?3 OR q.priority<3 OR NOT EXISTS(
                SELECT 1 FROM activity_queue a WHERE a.owner=q.owner AND a.method=?5 AND a.outcome IS NULL
                AND instr(json_extract(a.payload,'$.actionId'),json_extract(q.payload,'$.payload.sourceEventId')||':act:')=1))
            ORDER BY priority,created_ms,rowid LIMIT 1",params![target.key(),high,PUBLISH,REGISTER_GRANT,RESOLVE_ACTION],
            |r|Ok((r.get::<_,String>(2)?,Queued{key:r.get(0)?,method:r.get(1)?,payload:Value::Null,
                digest:r.get(3)?,task:r.get(4)?,epoch:r.get(5)?,priority:r.get(6)?}))).optional()?;
        let Some((raw, mut item)) = row else {
            return Ok(None);
        };
        if atlink_core::sha256_hex_lower(raw.as_bytes()) != item.digest {
            return Err(invalid());
        }
        item.payload = serde_json::from_str(&raw)?;
        Ok(Some(item))
    }
}

fn below_cutoff(db: &Connection, owner: &str, item: &Queued) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM activity_fences WHERE owner=?1 AND task=?2 AND cutoff>=?3)",
        params![owner, item.task, item.epoch],
        |r| r.get(0),
    )?)
}

fn rejected(code: &str) -> ActivityOutcome {
    ActivityOutcome::Rejected {
        code: code.to_string(),
    }
}
fn outcome(raw: Option<String>) -> Result<ActivityOutcome> {
    Ok(match raw {
        Some(s) => serde_json::from_str(&s)?,
        None => ActivityOutcome::Pending,
    })
}

fn record_gap(db: &Connection, owner: &str, now: i64) -> Result<()> {
    let day = now.div_euclid(86_400_000);
    let key = serde_json::to_string(&(REPORT_GAP, day))?;
    let raw = serde_json::to_string(&ActivityGap { utc_day: day })?;
    db.execute("INSERT INTO activity_queue(owner,item,method,task,epoch,priority,digest,payload,created_ms)
        VALUES(?1,?2,?3,'',0,3,?4,?5,?6) ON CONFLICT(owner,item) DO NOTHING",
        params![owner,key,REPORT_GAP,atlink_core::sha256_hex_lower(raw.as_bytes()),raw,now])?;
    Ok(())
}

fn insert(db: &Connection, owner: &str, item: &Queued, now: i64) -> Result<ActivityOutcome> {
    if item.method == PUBLISH {
        let full: bool = db.query_row(
            "SELECT count(*)>=256 FROM activity_queue WHERE owner=?1
            AND method=?2 AND outcome IS NULL",
            params![owner, PUBLISH],
            |r| r.get(0),
        )?;

        let auth: Option<(Option<String>, Option<String>)> = db
            .query_row(
                "SELECT outcome,json_extract(payload,'$.publishMode') FROM activity_queue
            WHERE owner=?1 AND task=?2 AND epoch=?3 AND method=?4",
                params![owner, item.task, item.epoch, REGISTER_GRANT],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((auth, mode)) = auth else {
            return Err(invalid());
        };
        match outcome(auth)? {
            ActivityOutcome::Pending
                if mode.as_deref() == item.payload["payload"]["publishMode"].as_str() => {}
            ActivityOutcome::Accepted(v)
                if v["publishMode"] == item.payload["payload"]["publishMode"] => {}
            _ => return Ok(rejected("grant_unavailable")),
        }
        if full
            || item.payload["payload"]["occurredAtMs"]
                .as_i64()
                .is_some_and(|at| at <= now.saturating_sub(72 * 3_600_000))
        {
            db.execute("INSERT INTO activity_queue(owner,item,method,task,epoch,priority,digest,outcome,created_ms)
                VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",params![owner,item.key,item.method,item.task,item.epoch,item.priority,
                item.digest,serde_json::to_string(&ActivityOutcome::Overflow)?,now])?;
            record_gap(db, owner, now)?;
            return Ok(ActivityOutcome::Overflow);
        }
    }
    db.execute("INSERT INTO activity_queue(owner,item,method,task,epoch,priority,digest,payload,created_ms)
        VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",params![owner,item.key,item.method,item.task,item.epoch,item.priority,
        item.digest,atlink_core::canonical_json(&item.payload),now])?;
    Ok(ActivityOutcome::Pending)
}

fn fence(db: &Connection, owner: &str, s: &str, e: i64, v: i64) -> Result<()> {
    db.execute(
        "DELETE FROM activity_sources WHERE owner=?1 AND task=?2 AND epoch<=?3",
        params![owner, s, e],
    )?;
    db.execute("INSERT INTO activity_fences(owner,task,cutoff,version) VALUES(?1,?2,?3,?4)
        ON CONFLICT(owner,task) DO UPDATE SET cutoff=max(cutoff,excluded.cutoff),version=max(version,excluded.version)",
        params![owner,s,e,v])?;
    db.execute(
        "UPDATE activity_queue SET payload=NULL,outcome=?1 WHERE owner=?2 AND task=?3
        AND epoch<=?4 AND method IN (?5,?6) AND outcome IS NULL",
        params![
            serde_json::to_string(&rejected("revoked"))?,
            owner,
            s,
            e,
            REGISTER_GRANT,
            PUBLISH
        ],
    )?;
    Ok(())
}
impl LocalLedger {
    pub(crate) fn settle_activity(
        &mut self,
        target: &ActivityTarget,
        item: &Queued,
        lease: u64,
        frame: &atlink_core::JsonRpcFrame,
    ) -> Result<bool> {
        let owner = target.key();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current: String = tx.query_row(
            "SELECT value FROM meta WHERE key='last_committed_lease_epoch'",
            [],
            |r| r.get(0),
        )?;
        if current != lease.to_string() {
            return Ok(false);
        }
        let (state, meta) = match (&frame.result, &frame.error) {
            (Some(v), None) if item.matches(target, v) => {
                let mut clean = json!({});
                for field in [
                    "receiptId",
                    "sourceEventId",
                    "briefingId",
                    "contentSha256",
                    "publishMode",
                    "feedSeq",
                    "currentRevokeVersion",
                    "minValidAuthEpoch",
                ] {
                    if let Some(value) = v.get(field) {
                        clean[field] = value.clone()
                    }
                }
                (
                    ActivityOutcome::Accepted(clean),
                    (item.method == REVOKE_SCHEDULE).then_some(v),
                )
            }
            (None, Some(err)) if matches!(err.code, 400 | 403 | 409 | 410) => {
                let code = match err.message.as_str() {
                    "revoked_or_grant_mismatch"
                    | "revoke_version_mismatch"
                    | "stale_auth_epoch"
                    | "grant_config_conflict"
                    | "expired_or_deleted"
                    | "activity_conflict" => err.message.as_str(),
                    _ => "activity_rejected",
                };
                (rejected(code), err.data.as_ref())
            }
            _ => return Ok(false),
        };
        let n = tx.execute(
            "UPDATE activity_queue SET payload=NULL,outcome=?1
            WHERE owner=?2 AND item=?3 AND digest=?4 AND outcome IS NULL",
            params![serde_json::to_string(&state)?, owner, item.key, item.digest],
        )?;
        if n == 0 {
            return Ok(false);
        }
        if let Some(v) = meta
            && !item.task.is_empty()
        {
            let min = v["minValidAuthEpoch"].as_i64().unwrap_or(1).max(1);
            let version = v["currentRevokeVersion"].as_i64().unwrap_or(0).max(0);
            fence(&tx, &owner, &item.task, min - 1, version)?;
        }
        if matches!(&state,ActivityOutcome::Rejected{code} if code=="revoked_or_grant_mismatch" || code=="revoke_version_mismatch" || code=="stale_auth_epoch")
        {
            fence(&tx, &owner, &item.task, item.epoch, 0)?;
        }
        if item.method == REGISTER_GRANT && matches!(state, ActivityOutcome::Rejected { .. }) {
            tx.execute(
                "UPDATE activity_queue SET payload=NULL,outcome=?1 WHERE owner=?2 AND task=?3
                AND epoch=?4 AND method=?5 AND outcome IS NULL",
                params![
                    serde_json::to_string(&state)?,
                    owner,
                    item.task,
                    item.epoch,
                    PUBLISH
                ],
            )?;
        }
        tx.commit()?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use atlink_core::{JsonRpcFrame, JsonRpcId};

    fn fixture() -> (std::path::PathBuf, LocalLedger, ActivityTarget) {
        let dir = std::env::temp_dir().join(super::super::generate_random_hex_id(12).unwrap());
        let mut l = LocalLedger::open(&dir, "ledger").unwrap();
        l.commit_lease_epoch(5).unwrap();
        l.conn
            .execute(
                "INSERT INTO activity_targets VALUES('a','https://h.test','u','me')",
                [],
            )
            .unwrap();
        let t = ActivityTarget {
            hub_url: "https://h.test".into(),
            hub_user_id: "u".into(),
            agent_id: "a".into(),
            owner_account_label: "me".into(),
        };
        (dir, l, t)
    }
    fn grant() -> RegisterGrant {
        RegisterGrant {
            schedule_id: "s1".into(),
            publish_auth_epoch: 7,
            expected_revoke_version: 0,
            publish_mode: PublishMode::StatusOnly,
            allow_followup: false,
        }
    }
    fn payload() -> ActivityPublishPayload {
        let vectors: Value =
            serde_json::from_str(include_str!("../../../../spec/vectors/activity_v0.json"))
                .unwrap();
        let mut p: ActivityPublishPayload =
            serde_json::from_value(vectors[0]["input"].clone()).unwrap();
        p.occurred_at_ms = crate::transport::worker::now_epoch_ms() as i64;
        p.publish_auth_epoch = 7;
        p
    }
    #[test]
    fn activity_reopen_receipts_and_lease_isolation() {
        let (dir, mut l, t) = fixture();
        let g = grant();
        let p = payload();
        l.enqueue_activity(&t, ActivityOperation::Register(&g))
            .unwrap();
        l.enqueue_activity(&t, ActivityOperation::Publish(&p))
            .unwrap();
        assert!(l.next_activity(&t, false).unwrap().is_none());
        let event = &p.source_event_id;
        let until = p.occurred_at_ms + 3600000;
        assert!(l.preserve_local_source(&t, event, until, b"local").is_err());
        drop(l);
        let mut l = LocalLedger::open(&dir, "ledger").unwrap();
        let r = l.next_activity(&t, true).unwrap().unwrap();
        let ack = JsonRpcFrame::success(JsonRpcId::Number(1), serde_json::to_value(&g).unwrap());
        assert!(!l.settle_activity(&t, &r, 4, &ack).unwrap());
        assert!(l.settle_activity(&t, &r, 5, &ack).unwrap());
        let q = l.next_activity(&t, false).unwrap().unwrap();
        let mut result = json!({"sourceEventId":p.source_event_id,"contentSha256":canonical_activity_digest(&p),
            "receiptId":"wrong","feedSeq":1,"briefingId":"b1"});
        let reply = |v| JsonRpcFrame::success(JsonRpcId::Number(2), v);
        assert!(
            !l.settle_activity(&t, &q, 5, &reply(result.clone()))
                .unwrap()
        );
        let mut other = t.clone();
        other.agent_id = "new".into();
        assert!(l.next_activity(&other, false).unwrap().is_none());
        result["receiptId"] = activity_receipt_id("a", &p.source_event_id).into();
        assert!(l.settle_activity(&t, &q, 5, &reply(result)).unwrap());
        assert!(matches!(
            l.enqueue_activity(&t, ActivityOperation::Publish(&p))
                .unwrap(),
            ActivityOutcome::Accepted(_)
        ));
        assert!(l.next_activity(&t, false).unwrap().is_none());
        assert_eq!(l.last_acked_seq().unwrap(), 0);
        l.preserve_local_source(&t, event, until, b"local").unwrap();
        drop(l);
        let mut l = LocalLedger::open(&dir, "ledger").unwrap();
        assert_eq!(l.local_source(&t, event).unwrap(), Some(b"local".to_vec()));
        assert!(l.local_source(&other, event).unwrap().is_none());
        l.preserve_local_source(&t, event, until, b"local").unwrap();
        assert!(
            l.preserve_local_source(&t, event, until, b"changed")
                .is_err()
        );
        let revoke = RevokeSchedule {
            schedule_id: p.schedule_id.clone(),
            revoked_up_to_auth_epoch: p.publish_auth_epoch,
        };
        l.enqueue_activity(&t, ActivityOperation::Revoke(&revoke))
            .unwrap();
        assert!(l.local_source(&t, event).unwrap().is_none());
        assert!(l.preserve_local_source(&t, event, until, b"local").is_err());
        drop(l);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn activity_waits_for_same_turn_resolution_but_not_other_reports() {
        let (dir, mut ledger, t) = fixture();
        let g = grant();
        ledger
            .enqueue_activity(&t, ActivityOperation::Register(&g))
            .unwrap();
        let register = ledger.next_activity(&t, true).unwrap().unwrap();
        let ack = JsonRpcFrame::success(JsonRpcId::Number(1), serde_json::to_value(&g).unwrap());
        assert!(ledger.settle_activity(&t, &register, 5, &ack).unwrap());
        let mut p = payload();
        p.source_event_id = "turn_a".into();
        ledger
            .enqueue_activity(&t, ActivityOperation::Publish(&p))
            .unwrap();
        p.source_event_id = "turn_b".into();
        ledger
            .enqueue_activity(&t, ActivityOperation::Publish(&p))
            .unwrap();
        let resolve = ResolveAction {
            action_id: "turn_a:act:1".into(),
            resolution: ActionResolution::Denied,
        };
        ledger
            .enqueue_activity(&t, ActivityOperation::Resolve(&resolve))
            .unwrap();
        let next = || {
            ledger.next_activity(&t, false).unwrap().unwrap().payload["payload"]["sourceEventId"]
                .clone()
        };
        assert_eq!(next(), "turn_b");
        let action = ledger.next_activity(&t, true).unwrap().unwrap();
        let ack = JsonRpcFrame::success(
            JsonRpcId::Number(2),
            serde_json::to_value(&resolve).unwrap(),
        );
        assert!(ledger.settle_activity(&t, &action, 5, &ack).unwrap());
        assert_eq!(
            ledger.next_activity(&t, false).unwrap().unwrap().payload["payload"]["sourceEventId"],
            "turn_a"
        );
        drop(ledger);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn activity_revoke_fences_replayed_register_and_publish() {
        let (dir, mut l, t) = fixture();
        let g = grant();
        let p = payload();
        l.enqueue_activity(&t, ActivityOperation::Register(&g))
            .unwrap();
        l.enqueue_activity(&t, ActivityOperation::Publish(&p))
            .unwrap();
        let r = RevokeSchedule {
            schedule_id: g.schedule_id.clone(),
            revoked_up_to_auth_epoch: 7,
        };
        let mut foreign = t.clone();
        foreign.hub_user_id = "other".into();
        assert_eq!(
            LocalLedger::revoke_existing(&dir, &foreign, &r).unwrap(),
            None
        );
        assert_eq!(l.activity_fence(&t, "s1").unwrap(), (7, 0));
        assert_eq!(
            LocalLedger::revoke_existing(&dir, &t, &r).unwrap(),
            Some(ActivityOutcome::Pending)
        );
        assert_eq!(l.activity_fence(&t, "s1").unwrap(), (8, 0));
        assert_eq!(
            l.enqueue_activity(&t, ActivityOperation::Publish(&p))
                .unwrap(),
            rejected("revoked")
        );
        let q = l.next_activity(&t, true).unwrap().unwrap();
        assert_eq!(q.method, REVOKE_SCHEDULE);
        assert!(l.next_activity(&t, false).unwrap().is_none());
        let ack = JsonRpcFrame::success(
            JsonRpcId::Number(1),
            json!({"scheduleId":"s1",
            "revokedUpToAuthEpoch":7,"minValidAuthEpoch":8,"currentRevokeVersion":1}),
        );
        assert!(l.settle_activity(&t, &q, 5, &ack).unwrap());
        assert_eq!(l.activity_fence(&t, "s1").unwrap(), (8, 1));
        drop(l);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn activity_gap_is_durable_deduplicated_and_never_replays_expired_bytes() {
        let (dir, mut ledger, t) = fixture();
        let grant = grant();
        ledger
            .enqueue_activity(&t, ActivityOperation::Register(&grant))
            .unwrap();
        let mut p = payload();
        for n in 0..258 {
            p.source_event_id = n.to_string();
            let o = ledger
                .enqueue_activity(&t, ActivityOperation::Publish(&p))
                .unwrap();
            assert_eq!(
                o,
                if n < 256 {
                    ActivityOutcome::Pending
                } else {
                    ActivityOutcome::Overflow
                }
            );
        }
        let now = crate::transport::worker::now_epoch_ms() as i64;
        ledger
            .conn
            .execute(
                "UPDATE activity_queue SET created_ms=?1 WHERE method=?2",
                params![now - 72 * 3_600_000, PUBLISH],
            )
            .unwrap();
        ledger.expire_publications(&t, now).unwrap();
        drop(ledger);
        let ledger = LocalLedger::open(&dir, "ledger").unwrap();
        let count = |method: &str| {
            ledger
                .conn
                .query_row(
                    "SELECT count(*) FROM activity_queue WHERE method=?1 AND payload IS NOT NULL",
                    [method],
                    |r| r.get::<_, i64>(0),
                )
                .unwrap()
        };
        assert_eq!(count(PUBLISH), 0);
        assert_eq!(count(REPORT_GAP), 1);
        assert_eq!(
            ledger.next_activity(&t, false).unwrap().unwrap().method,
            REPORT_GAP
        );
        assert_eq!(
            ledger
                .publication_outcome(&t, "s1", 7, "0")
                .unwrap()
                .unwrap()
                .0,
            ActivityOutcome::Overflow
        );
        drop(ledger);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
