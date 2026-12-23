//! Hub 侧 SQLite 持久化账本（支持真实进程/实例重启演练、写前落盘崩溃窗口注入与房间历史落库）。

use atlink_core::sha256_hex_lower;
use atlink_core::{
    DeliveryAckStatus, DeliveryRecord, DeliveryState, DispatchWritePermit, ReconcileDecision,
    UnknownOutcomeReason,
};
use rusqlite::{Connection, OptionalExtension, params};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

const BOOTSTRAP_TTL_MS: u64 = 24 * 60 * 60 * 1000;

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn hash_device_token(token: &str) -> String {
    sha256_hex_lower(token.as_bytes())
}

/// 写前落盘崩溃点注入开关（对应规范 §10 门禁 1 三行矩阵）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchCrashPoint {
    /// 正常执行：写前落盘提交成功后写出首字节。
    None,
    /// 行 1：事务未提交崩溃（回滚，WS 写 0 字节，重启仍为 `queued_unsent`）。
    BeforeTxCommit,
    /// 行 2：事务已提交 `dispatched_unacked`、WS 首字节写出前崩溃（WS 写 0 字节，重启置 `outcome_unknown`）。
    AfterTxCommitBeforeWsFirstByte,
    /// 行 3：正常写出 WS 帧让对端执行，但在记录 ACK 前模拟 Hub 崩溃丢连接。
    AfterWsWriteBeforeAck,
}

/// 持久化的派活记录视图。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HubDeliveryRow {
    pub delivery_id: String,
    pub agent_id: String,
    pub session_id: String,
    pub turn_token: String,
    pub prompt_json: String,
    pub record: DeliveryRecord,
}

/// 房间永久历史消息记录（唯一由 `_cn.at/turn/finalized` 落库）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HubRoomMessage {
    pub msg_seq: u64,
    pub room_id: String,
    pub delivery_id: String,
    pub stop_reason: String,
    pub final_text: String,
    pub truncated: bool,
}

/// 持久化测试 Hub SQLite 存储（WAL + `synchronous = FULL`，支持关闭后重载模拟重启）。
pub struct HubStore {
    conn: Connection,
}

impl HubStore {
    /// 打开或初始化 Hub SQLite 文件。
    pub fn open(db_path: &Path) -> Result<Self, rusqlite::Error> {
        let conn = Connection::open(db_path)?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = FULL;
             PRAGMA busy_timeout = 5000;
             CREATE TABLE IF NOT EXISTS agents (
                 agent_id TEXT PRIMARY KEY,
                 owner_id TEXT NOT NULL,
                 agent_token TEXT NOT NULL,
                 revoked INTEGER NOT NULL DEFAULT 0,
                 last_ledger_id TEXT,
                 last_active_lease_epoch INTEGER NOT NULL DEFAULT 0,
                 bootstrap_consumed INTEGER NOT NULL DEFAULT 0,
                 bootstrap_expires_at_ms INTEGER NOT NULL DEFAULT 0
             );
             CREATE TABLE IF NOT EXISTS deliveries (
                 delivery_id TEXT PRIMARY KEY,
                 agent_id TEXT NOT NULL,
                 session_id TEXT NOT NULL,
                 turn_token TEXT NOT NULL,
                 prompt_json TEXT NOT NULL,
                 state_json TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS room_members (
                 room_id TEXT NOT NULL,
                 user_id TEXT NOT NULL,
                 PRIMARY KEY (room_id, user_id)
             );
             CREATE TABLE IF NOT EXISTS room_history (
                 msg_seq INTEGER PRIMARY KEY AUTOINCREMENT,
                 room_id TEXT NOT NULL,
                 delivery_id TEXT UNIQUE NOT NULL,
                 stop_reason TEXT NOT NULL,
                 final_text TEXT NOT NULL,
                 truncated INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS devices (
                 device_id TEXT PRIMARY KEY,
                 owner_id TEXT NOT NULL,
                 device_pub_hex TEXT NOT NULL,
                 device_token_hash TEXT NOT NULL,
                 add_assistants INTEGER NOT NULL,
                 unbound INTEGER NOT NULL DEFAULT 0,
                 registration_blocked INTEGER NOT NULL DEFAULT 0,
                 first_agent_id TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS device_instances (
                 device_id TEXT NOT NULL,
                 instance_key TEXT NOT NULL,
                 agent_id TEXT NOT NULL,
                 host_pub_hex TEXT NOT NULL,
                 ledger_id TEXT NOT NULL,
                 instance_id TEXT NOT NULL,
                 idempotency_key TEXT NOT NULL,
                 fingerprint TEXT NOT NULL,
                 revoked INTEGER NOT NULL DEFAULT 0,
                 PRIMARY KEY (device_id, instance_key)
             );
             CREATE TABLE IF NOT EXISTS registry_challenges (
                 challenge TEXT PRIMARY KEY,
                 purpose TEXT NOT NULL,
                 device_id TEXT,
                 expires_at_ms INTEGER NOT NULL,
                 used INTEGER NOT NULL DEFAULT 0
             );
             CREATE TABLE IF NOT EXISTS registry_idempotency (
                 idempotency_key TEXT PRIMARY KEY,
                 fingerprint TEXT NOT NULL,
                 response_json TEXT NOT NULL
             );",
        )?;
        Ok(Self { conn })
    }

    /// 注册或更新一个 Agent 凭据记录。
    pub fn upsert_agent(
        &mut self,
        agent_id: &str,
        owner_id: &str,
        agent_token: &str,
    ) -> Result<(), rusqlite::Error> {
        self.conn.execute(
            "INSERT INTO agents (agent_id, owner_id, agent_token, revoked,
                                 bootstrap_consumed, bootstrap_expires_at_ms)
             VALUES (?1, ?2, ?3, 0, 0, ?4)
             ON CONFLICT(agent_id) DO UPDATE SET
               owner_id = excluded.owner_id,
               agent_token = excluded.agent_token,
               revoked = 0",
            params![
                agent_id,
                owner_id,
                agent_token,
                (now_ms() + BOOTSTRAP_TTL_MS) as i64
            ],
        )?;
        Ok(())
    }

    pub fn insert_assistant_agent(
        &mut self,
        agent_id: &str,
        owner_id: &str,
        agent_token: &str,
    ) -> Result<(), rusqlite::Error> {
        self.conn.execute(
            "INSERT INTO agents (agent_id, owner_id, agent_token, revoked,
                                 bootstrap_consumed, bootstrap_expires_at_ms)
             VALUES (?1, ?2, ?3, 0, 1, 0)
             ON CONFLICT(agent_id) DO UPDATE SET
               owner_id = excluded.owner_id,
               agent_token = excluded.agent_token,
               revoked = 0,
               bootstrap_consumed = 1",
            params![agent_id, owner_id, agent_token],
        )?;
        Ok(())
    }

    pub fn agent_may_bootstrap_register(&self, agent_id: &str) -> Result<bool, rusqlite::Error> {
        let row: Option<(i64, i64)> = self
            .conn
            .query_row(
                "SELECT bootstrap_consumed, bootstrap_expires_at_ms FROM agents WHERE agent_id = ?1",
                params![agent_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        Ok(row.is_some_and(|(consumed, expires)| consumed == 0 && now_ms() <= expires as u64))
    }

    pub fn consume_register_bootstrap(&mut self, agent_id: &str) -> Result<(), rusqlite::Error> {
        self.conn.execute(
            "UPDATE agents SET bootstrap_consumed = 1 WHERE agent_id = ?1",
            params![agent_id],
        )?;
        Ok(())
    }

    /// 吊销单个 Agent 的 `agentToken`（绝不影响同主人名下其他 Agent 与主人账号）。
    pub fn revoke_agent(&mut self, agent_id: &str) -> Result<(), rusqlite::Error> {
        self.conn.execute(
            "UPDATE agents SET revoked = 1 WHERE agent_id = ?1",
            params![agent_id],
        )?;
        Ok(())
    }

    /// 读取当前 `agentToken`，仅供测试 Hub 幂等回放。
    pub fn lookup_agent_token(&self, agent_id: &str) -> Result<Option<String>, rusqlite::Error> {
        self.conn
            .query_row(
                "SELECT agent_token FROM agents WHERE agent_id = ?1",
                params![agent_id],
                |row| row.get(0),
            )
            .optional()
    }

    /// 按 `agentId` 读取主人与吊销状态。
    pub fn lookup_agent_by_id(
        &self,
        agent_id: &str,
    ) -> Result<Option<(String, String, bool)>, rusqlite::Error> {
        self.conn
            .query_row(
                "SELECT agent_id, owner_id, revoked FROM agents WHERE agent_id = ?1",
                params![agent_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get::<_, i64>(2)? != 0)),
            )
            .optional()
    }

    /// 校验发现端点 Bearer `agentToken`，返回 `(agent_id, owner_id, revoked)`。
    pub fn lookup_agent_by_token(
        &self,
        token: &str,
    ) -> Result<Option<(String, String, bool)>, rusqlite::Error> {
        self.conn
            .query_row(
                "SELECT agent_id, owner_id, revoked FROM agents WHERE agent_token = ?1",
                params![token],
                |row| Ok((row.get(0)?, row.get(1)?, row.get::<_, i64>(2)? != 0)),
            )
            .optional()
    }

    /// 查询指定 Agent 持久化租约代际与账本 ID。
    pub fn agent_lease_meta(
        &self,
        agent_id: &str,
    ) -> Result<(Option<String>, u64), rusqlite::Error> {
        let row = self
            .conn
            .query_row(
                "SELECT last_ledger_id, last_active_lease_epoch FROM agents WHERE agent_id = ?1",
                params![agent_id],
                |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, i64>(1)? as u64)),
            )
            .optional()?;
        Ok(row.unwrap_or((None, 0)))
    }

    /// 持久化握手提交后的新租约代际与账本 ID。
    pub fn save_agent_lease_meta(
        &mut self,
        agent_id: &str,
        ledger_id: &str,
        lease_epoch: u64,
    ) -> Result<(), rusqlite::Error> {
        self.conn.execute(
            "UPDATE agents SET last_ledger_id = ?2, last_active_lease_epoch = ?3 WHERE agent_id = ?1",
            params![agent_id, ledger_id, lease_epoch as i64],
        )?;
        Ok(())
    }

    /// 新增一条待派发的 `queued_unsent` 派活记录。
    pub fn enqueue_delivery(
        &mut self,
        delivery_id: &str,
        agent_id: &str,
        session_id: &str,
        turn_token: &str,
        prompt_json: &str,
    ) -> Result<(), rusqlite::Error> {
        let state_json = serde_json::to_string(&DeliveryState::QueuedUnsent).unwrap();
        self.conn.execute(
            "INSERT INTO deliveries (delivery_id, agent_id, session_id, turn_token, prompt_json, state_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![delivery_id, agent_id, session_id, turn_token, prompt_json, state_json],
        )?;
        Ok(())
    }

    /// 按 `atlink-core` 写前落盘门槛执行原子提交：`queued_unsent -> dispatched_unacked`。
    /// 注入 `BeforeTxCommit` 时回滚事务并返回 `None`（绝不颁发 `DispatchWritePermit`）。
    pub fn persist_before_write_dispatch(
        &mut self,
        delivery_id: &str,
        connection_id: &str,
        lease_epoch: u64,
        crash: DispatchCrashPoint,
    ) -> Result<Option<DispatchWritePermit>, String> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        let state_raw: String = tx
            .query_row(
                "SELECT state_json FROM deliveries WHERE delivery_id = ?1",
                params![delivery_id],
                |r| r.get(0),
            )
            .map_err(|e| e.to_string())?;
        let state: DeliveryState = serde_json::from_str(&state_raw).map_err(|e| e.to_string())?;
        let mut rec = DeliveryRecord {
            delivery_id: delivery_id.to_string(),
            state,
        };

        if crash == DispatchCrashPoint::BeforeTxCommit {
            // 事务未提交即崩溃回滚：严格返回 Err(PersistCommitUnconfirmed)，0 字节写出
            let _ = rec.commit_dispatch_before_write(false, connection_id, lease_epoch);
            drop(tx);
            return Ok(None);
        }

        let permit = rec
            .commit_dispatch_before_write(true, connection_id, lease_epoch)
            .map_err(|e| e.to_string())?;
        let next_json = serde_json::to_string(&rec.state).map_err(|e| e.to_string())?;
        tx.execute(
            "UPDATE deliveries SET state_json = ?2 WHERE delivery_id = ?1",
            params![delivery_id, next_json],
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;

        if crash == DispatchCrashPoint::AfterTxCommitBeforeWsFirstByte {
            // 事务已提交，但在向 WS 写出首字节前崩溃：丢弃 permit，0 字节写出
            return Ok(None);
        }
        Ok(Some(permit))
    }

    /// 记录对端返回的 `_cn.at/delivery/ack`。
    pub fn apply_delivery_ack(
        &mut self,
        delivery_id: &str,
        status: DeliveryAckStatus,
        reason: Option<String>,
    ) -> Result<(), String> {
        self.update_delivery_record(delivery_id, |rec| rec.apply_ack(status, reason))
    }

    pub(crate) fn matches_turn(
        &self,
        agent_id: &str,
        turn: &atlink_core::wire::TurnFinalizedParams,
    ) -> Result<bool, String> {
        self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM deliveries WHERE delivery_id = ?1 AND agent_id = ?2 AND session_id = ?3 AND turn_token = ?4)",
            params![turn.delivery_id, agent_id, turn.session_id, turn.turn_token],
            |r| r.get(0),
        ).map_err(|e| e.to_string())
    }

    /// 记录 `_cn.at/turn/finalized` 幂等落库并迁入 `Finalized` 终态。
    pub fn commit_turn_finalized(
        &mut self,
        room_id: &str,
        delivery_id: &str,
        stop_reason: &str,
        final_text: &str,
        truncated: bool,
    ) -> Result<u64, String> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;

        let existing: Option<i64> = tx
            .query_row(
                "SELECT msg_seq FROM room_history WHERE delivery_id = ?1",
                params![delivery_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;

        let msg_seq = if let Some(seq) = existing {
            seq as u64
        } else {
            tx.execute(
                "INSERT INTO room_history (room_id, delivery_id, stop_reason, final_text, truncated)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![room_id, delivery_id, stop_reason, final_text, i64::from(truncated)],
            )
            .map_err(|e| e.to_string())?;
            tx.last_insert_rowid() as u64
        };

        if let Some(state_raw) = tx
            .query_row(
                "SELECT state_json FROM deliveries WHERE delivery_id = ?1",
                params![delivery_id],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .map_err(|e| e.to_string())?
        {
            let state: DeliveryState =
                serde_json::from_str(&state_raw).map_err(|e| e.to_string())?;
            let mut rec = DeliveryRecord {
                delivery_id: delivery_id.to_string(),
                state,
            };
            rec.mark_finalized(msg_seq).map_err(|e| e.to_string())?;
            let next_json = serde_json::to_string(&rec.state).map_err(|e| e.to_string())?;
            tx.execute(
                "UPDATE deliveries SET state_json = ?2 WHERE delivery_id = ?1",
                params![delivery_id, next_json],
            )
            .map_err(|e| e.to_string())?;
        }
        tx.commit().map_err(|e| e.to_string())?;
        Ok(msg_seq)
    }

    /// 重启或重连收到 `_cn.at/lifecycle/ready` 时对某 Agent 全量派活记录执行对账。
    /// 返回可首发派送的 `queued_unsent` 列表（`dispatched_unacked` 未见于对端一律置 `outcome_unknown`）。
    pub fn reconcile_agent_deliveries(
        &mut self,
        agent_id: &str,
        known_in_flight: &[String],
    ) -> Result<Vec<HubDeliveryRow>, String> {
        let rows = self.list_deliveries(agent_id).map_err(|e| e.to_string())?;
        let mut to_dispatch = Vec::new();
        for mut row in rows {
            match row.record.reconcile_after_reconnect(known_in_flight) {
                ReconcileDecision::EligibleForFirstDispatch => to_dispatch.push(row),
                ReconcileDecision::MarkedOutcomeUnknown => {
                    self.save_delivery_state(
                        &row.delivery_id,
                        &DeliveryState::OutcomeUnknown {
                            reason: UnknownOutcomeReason::MissingFromPeerLedgerAfterDispatch,
                        },
                    )
                    .map_err(|e| e.to_string())?;
                }
                ReconcileDecision::AwaitInFlightCompletion | ReconcileDecision::AlreadyTerminal => {
                }
            }
        }
        Ok(to_dispatch)
    }

    /// 查询单条派活记录状态。
    pub fn delivery_state(&self, delivery_id: &str) -> Result<Option<DeliveryState>, String> {
        let raw: Option<String> = self
            .conn
            .query_row(
                "SELECT state_json FROM deliveries WHERE delivery_id = ?1",
                params![delivery_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        raw.map(|s| serde_json::from_str(&s).map_err(|e| e.to_string()))
            .transpose()
    }

    /// 列出指定 Agent 的全部派活记录。
    pub fn list_deliveries(&self, agent_id: &str) -> Result<Vec<HubDeliveryRow>, rusqlite::Error> {
        let mut stmt = self.conn.prepare(
            "SELECT delivery_id, agent_id, session_id, turn_token, prompt_json, state_json
             FROM deliveries WHERE agent_id = ?1 ORDER BY rowid ASC",
        )?;
        let rows = stmt.query_map(params![agent_id], |r| {
            let delivery_id: String = r.get(0)?;
            let state_raw: String = r.get(5)?;
            let state: DeliveryState =
                serde_json::from_str(&state_raw).unwrap_or(DeliveryState::QueuedUnsent);
            Ok(HubDeliveryRow {
                record: DeliveryRecord {
                    delivery_id: delivery_id.clone(),
                    state,
                },
                delivery_id,
                agent_id: r.get(1)?,
                session_id: r.get(2)?,
                turn_token: r.get(3)?,
                prompt_json: r.get(4)?,
            })
        })?;
        let mut out = Vec::new();
        for item in rows {
            out.push(item?);
        }
        Ok(out)
    }

    /// 添加房间在籍成员（用于北向 `GET /rooms/:id/sync` 403 拦截测试）。
    pub fn add_room_member(&mut self, room_id: &str, user_id: &str) -> Result<(), rusqlite::Error> {
        self.conn.execute(
            "INSERT OR IGNORE INTO room_members (room_id, user_id) VALUES (?1, ?2)",
            params![room_id, user_id],
        )?;
        Ok(())
    }

    /// 校验用户是否为房间有效在籍成员。
    pub fn is_room_member(&self, room_id: &str, user_id: &str) -> Result<bool, rusqlite::Error> {
        let hit: Option<i64> = self
            .conn
            .query_row(
                "SELECT 1 FROM room_members WHERE room_id = ?1 AND user_id = ?2",
                params![room_id, user_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(hit.is_some())
    }

    /// 增量拉取房间永久历史消息（`msg_seq > after_seq`）。
    pub fn query_room_history_after(
        &self,
        room_id: &str,
        after_seq: u64,
    ) -> Result<Vec<HubRoomMessage>, rusqlite::Error> {
        let mut stmt = self.conn.prepare(
            "SELECT msg_seq, room_id, delivery_id, stop_reason, final_text, truncated
             FROM room_history WHERE room_id = ?1 AND msg_seq > ?2 ORDER BY msg_seq ASC",
        )?;
        let rows = stmt.query_map(params![room_id, after_seq as i64], |r| {
            Ok(HubRoomMessage {
                msg_seq: r.get::<_, i64>(0)? as u64,
                room_id: r.get(1)?,
                delivery_id: r.get(2)?,
                stop_reason: r.get(3)?,
                final_text: r.get(4)?,
                truncated: r.get::<_, i64>(5)? != 0,
            })
        })?;
        let mut out = Vec::new();
        for item in rows {
            out.push(item?);
        }
        Ok(out)
    }

    fn update_delivery_record<F>(&mut self, delivery_id: &str, f: F) -> Result<(), String>
    where
        F: FnOnce(&mut DeliveryRecord) -> Result<(), atlink_core::CoreError>,
    {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        let raw: String = tx
            .query_row(
                "SELECT state_json FROM deliveries WHERE delivery_id = ?1",
                params![delivery_id],
                |r| r.get(0),
            )
            .map_err(|e| e.to_string())?;
        let mut rec = DeliveryRecord {
            delivery_id: delivery_id.to_string(),
            state: serde_json::from_str(&raw).map_err(|e| e.to_string())?,
        };
        f(&mut rec).map_err(|e| e.to_string())?;
        let next = serde_json::to_string(&rec.state).map_err(|e| e.to_string())?;
        tx.execute(
            "UPDATE deliveries SET state_json = ?2 WHERE delivery_id = ?1",
            params![delivery_id, next],
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(())
    }

    fn save_delivery_state(
        &mut self,
        delivery_id: &str,
        state: &DeliveryState,
    ) -> Result<(), rusqlite::Error> {
        let next = serde_json::to_string(state).unwrap();
        self.conn.execute(
            "UPDATE deliveries SET state_json = ?2 WHERE delivery_id = ?1",
            params![delivery_id, next],
        )?;
        Ok(())
    }

    pub fn insert_challenge(
        &mut self,
        challenge: &str,
        purpose: &str,
        device_id: Option<&str>,
        expires_at_ms: u64,
    ) -> Result<(), rusqlite::Error> {
        self.conn.execute(
            "INSERT INTO registry_challenges (challenge, purpose, device_id, expires_at_ms, used)
             VALUES (?1, ?2, ?3, ?4, 0)",
            params![challenge, purpose, device_id, expires_at_ms as i64],
        )?;
        Ok(())
    }

    pub fn consume_challenge(
        &mut self,
        challenge: &str,
        purpose: &str,
        device_id: Option<&str>,
        expires_at_ms: u64,
        now_ms: u64,
    ) -> Result<Result<(), &'static str>, rusqlite::Error> {
        let row: Option<(String, Option<String>, i64, i64)> = self
            .conn
            .query_row(
                "SELECT purpose, device_id, expires_at_ms, used FROM registry_challenges WHERE challenge = ?1",
                params![challenge],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        let Some((stored_purpose, stored_device, expires, used)) = row else {
            return Ok(Err("invalid_request"));
        };
        if used != 0 {
            return Ok(Err("challenge_replayed"));
        }
        if stored_purpose != purpose {
            return Ok(Err("invalid_request"));
        }
        if stored_device.as_deref() != device_id {
            return Ok(Err("invalid_request"));
        }
        if expires_at_ms != expires as u64 {
            return Ok(Err("invalid_request"));
        }
        if now_ms > expires as u64 {
            return Ok(Err("challenge_expired"));
        }
        self.conn.execute(
            "UPDATE registry_challenges SET used = 1 WHERE challenge = ?1",
            params![challenge],
        )?;
        Ok(Ok(()))
    }

    pub fn lookup_idempotency(
        &self,
        key: &str,
    ) -> Result<Option<(String, String)>, rusqlite::Error> {
        self.conn
            .query_row(
                "SELECT fingerprint, response_json FROM registry_idempotency WHERE idempotency_key = ?1",
                params![key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
    }

    pub fn save_idempotency(
        &mut self,
        key: &str,
        fingerprint: &str,
        response_json: &str,
    ) -> Result<(), rusqlite::Error> {
        self.conn.execute(
            "INSERT INTO registry_idempotency (idempotency_key, fingerprint, response_json)
             VALUES (?1, ?2, ?3)",
            params![key, fingerprint, response_json],
        )?;
        Ok(())
    }

    pub fn lookup_device_by_token(
        &self,
        token: &str,
    ) -> Result<Option<DeviceRow>, rusqlite::Error> {
        self.conn
            .query_row(
                "SELECT device_id, owner_id, device_pub_hex, device_token_hash, add_assistants, unbound,
                        registration_blocked, first_agent_id
                 FROM devices WHERE device_token_hash = ?1",
                params![hash_device_token(token)],
                device_row,
            )
            .optional()
    }

    pub fn lookup_device(&self, device_id: &str) -> Result<Option<DeviceRow>, rusqlite::Error> {
        self.conn
            .query_row(
                "SELECT device_id, owner_id, device_pub_hex, device_token_hash, add_assistants, unbound,
                        registration_blocked, first_agent_id
                 FROM devices WHERE device_id = ?1",
                params![device_id],
                device_row,
            )
            .optional()
    }

    pub fn lookup_device_by_first_agent(
        &self,
        agent_id: &str,
    ) -> Result<Option<DeviceRow>, rusqlite::Error> {
        self.conn
            .query_row(
                "SELECT device_id, owner_id, device_pub_hex, device_token_hash, add_assistants, unbound,
                        registration_blocked, first_agent_id
                 FROM devices WHERE first_agent_id = ?1",
                params![agent_id],
                device_row,
            )
            .optional()
    }

    pub fn insert_device(&mut self, row: &DeviceRow) -> Result<(), rusqlite::Error> {
        self.conn.execute(
            "INSERT INTO devices (device_id, owner_id, device_pub_hex, device_token_hash, add_assistants,
                                  unbound, registration_blocked, first_agent_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                row.device_id,
                row.owner_id,
                row.device_pub_hex,
                row.device_token_hash,
                row.add_assistants as i64,
                row.unbound as i64,
                row.registration_blocked as i64,
                row.first_agent_id
            ],
        )?;
        Ok(())
    }

    pub fn lookup_instance(
        &self,
        device_id: &str,
        instance_key: &str,
    ) -> Result<Option<InstanceRow>, rusqlite::Error> {
        self.conn
            .query_row(
                "SELECT device_id, instance_key, agent_id, host_pub_hex, ledger_id, instance_id,
                        idempotency_key, fingerprint, revoked
                 FROM device_instances WHERE device_id = ?1 AND instance_key = ?2",
                params![device_id, instance_key],
                instance_row,
            )
            .optional()
    }

    pub fn lookup_instance_by_agent(
        &self,
        agent_id: &str,
    ) -> Result<Option<InstanceRow>, rusqlite::Error> {
        self.conn
            .query_row(
                "SELECT device_id, instance_key, agent_id, host_pub_hex, ledger_id, instance_id,
                        idempotency_key, fingerprint, revoked
                 FROM device_instances WHERE agent_id = ?1",
                params![agent_id],
                instance_row,
            )
            .optional()
    }

    pub fn insert_instance(&mut self, row: &InstanceRow) -> Result<(), rusqlite::Error> {
        self.conn.execute(
            "INSERT INTO device_instances (device_id, instance_key, agent_id, host_pub_hex, ledger_id,
                                           instance_id, idempotency_key, fingerprint, revoked)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                row.device_id,
                row.instance_key,
                row.agent_id,
                row.host_pub_hex,
                row.ledger_id,
                row.instance_id,
                row.idempotency_key,
                row.fingerprint,
                row.revoked as i64
            ],
        )?;
        Ok(())
    }

    pub fn count_devices(&self) -> Result<i64, rusqlite::Error> {
        self.conn
            .query_row("SELECT COUNT(*) FROM devices WHERE unbound = 0", [], |r| {
                r.get(0)
            })
    }

    pub fn count_devices_for_owner(&self, owner_id: &str) -> Result<i64, rusqlite::Error> {
        self.conn.query_row(
            "SELECT COUNT(*) FROM devices WHERE unbound = 0 AND owner_id = ?1",
            params![owner_id],
            |r| r.get(0),
        )
    }

    pub fn count_active_instances(&self) -> Result<i64, rusqlite::Error> {
        self.conn.query_row(
            "SELECT COUNT(*) FROM device_instances WHERE revoked = 0",
            [],
            |r| r.get(0),
        )
    }

    pub fn count_active_instances_for_device(
        &self,
        device_id: &str,
    ) -> Result<i64, rusqlite::Error> {
        self.conn.query_row(
            "SELECT COUNT(*) FROM device_instances WHERE revoked = 0 AND device_id = ?1",
            params![device_id],
            |r| r.get(0),
        )
    }

    pub fn rotate_device_token_hash(
        &mut self,
        device_id: &str,
        token_hash: &str,
    ) -> Result<(), rusqlite::Error> {
        self.conn.execute(
            "UPDATE devices SET device_token_hash = ?2 WHERE device_id = ?1",
            params![device_id, token_hash],
        )?;
        Ok(())
    }

    pub fn count_instances_for_key(&self, instance_key: &str) -> Result<i64, rusqlite::Error> {
        self.conn.query_row(
            "SELECT COUNT(*) FROM device_instances WHERE instance_key = ?1",
            params![instance_key],
            |r| r.get(0),
        )
    }

    pub fn revoke_instance_agent(&mut self, agent_id: &str) -> Result<(), rusqlite::Error> {
        self.conn.execute(
            "UPDATE device_instances SET revoked = 1 WHERE agent_id = ?1",
            params![agent_id],
        )?;
        self.revoke_agent(agent_id)
    }

    pub fn unbind_device(&mut self, device_id: &str) -> Result<(), rusqlite::Error> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "UPDATE devices SET registration_blocked = 1, unbound = 1, device_token_hash = '' WHERE device_id = ?1",
            params![device_id],
        )?;
        let mut stmt = tx.prepare("SELECT agent_id FROM device_instances WHERE device_id = ?1")?;
        let ids: Vec<String> = stmt
            .query_map(params![device_id], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        drop(stmt);
        tx.execute(
            "UPDATE device_instances SET revoked = 1 WHERE device_id = ?1",
            params![device_id],
        )?;
        for agent_id in ids {
            tx.execute(
                "UPDATE agents SET revoked = 1 WHERE agent_id = ?1",
                params![agent_id],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn rotate_agent_token(
        &mut self,
        agent_id: &str,
        owner_id: &str,
        new_token: &str,
    ) -> Result<(), rusqlite::Error> {
        self.upsert_agent(agent_id, owner_id, new_token)
    }

    pub fn list_device_assistants(
        &self,
        device_id: &str,
    ) -> Result<Vec<(String, String, bool)>, rusqlite::Error> {
        let mut stmt = self.conn.prepare(
            "SELECT instance_key, agent_id, revoked FROM device_instances WHERE device_id = ?1",
        )?;
        let rows = stmt.query_map(params![device_id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)? != 0))
        })?;
        rows.collect()
    }
}

/// 测试 Hub 上的设备登记行。
#[derive(Debug, Clone)]
pub struct DeviceRow {
    pub device_id: String,
    pub owner_id: String,
    pub device_pub_hex: String,
    pub device_token_hash: String,
    pub add_assistants: bool,
    pub unbound: bool,
    pub registration_blocked: bool,
    pub first_agent_id: String,
}

/// 测试 Hub 上的实例关联行。
#[derive(Debug, Clone)]
pub struct InstanceRow {
    pub device_id: String,
    pub instance_key: String,
    pub agent_id: String,
    pub host_pub_hex: String,
    pub ledger_id: String,
    pub instance_id: String,
    pub idempotency_key: String,
    pub fingerprint: String,
    pub revoked: bool,
}

fn device_row(row: &rusqlite::Row<'_>) -> Result<DeviceRow, rusqlite::Error> {
    Ok(DeviceRow {
        device_id: row.get(0)?,
        owner_id: row.get(1)?,
        device_pub_hex: row.get(2)?,
        device_token_hash: row.get(3)?,
        add_assistants: row.get::<_, i64>(4)? != 0,
        unbound: row.get::<_, i64>(5)? != 0,
        registration_blocked: row.get::<_, i64>(6)? != 0,
        first_agent_id: row.get(7)?,
    })
}

fn instance_row(row: &rusqlite::Row<'_>) -> Result<InstanceRow, rusqlite::Error> {
    Ok(InstanceRow {
        device_id: row.get(0)?,
        instance_key: row.get(1)?,
        agent_id: row.get(2)?,
        host_pub_hex: row.get(3)?,
        ledger_id: row.get(4)?,
        instance_id: row.get(5)?,
        idempotency_key: row.get(6)?,
        fingerprint: row.get(7)?,
        revoked: row.get::<_, i64>(8)? != 0,
    })
}
