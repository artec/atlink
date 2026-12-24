//! `0700` 安全状态目录、`0600` 原子凭据落盘（同目录临时文件 `fsync -> rename -> 父目录 fsync`）
//! 与 SQLite `WAL` + `PRAGMA synchronous = FULL` 本地持久化账本。

pub mod activity;

use crate::error::ClientError;
use atlink_core::{
    Ed25519KeyPair, LocalAckDecision, LocalAckInput, RedactedSecret, TrustedKeyRing,
    crypto::encode_hex_lower, evaluate_local_delivery_ack, wire::TurnFinalizedParams,
};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use ring::rand::{SecureRandom, SystemRandom};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// 凭据文件名（位于 `0700` 状态目录内，文件权限 `0600`）。
pub const IDENTITY_FILE_NAME: &str = "identity.json";

/// SQLite 账本文件名（位于 `0700` 状态目录内，文件及 `-wal`/`-shm` 均受 `0700` 目录与 `0600` 保护）。
pub const LEDGER_FILE_NAME: &str = "ledger.sqlite";

/// 主进程设备登记材料目录名。工作进程不得读取其中的 `deviceToken` 与设备私钥。
pub const DEVICE_DIR_NAME: &str = "device";

/// 各助手实例状态目录的父目录名。
pub const INSTANCES_DIR_NAME: &str = "instances";

/// 已完成的设备登记记录（仅主进程）。
pub const DEVICE_REGISTRATION_FILE_NAME: &str = "registration.json";

/// 登记意图与幂等键。必须先于 Hub 写操作落盘。
pub const REGISTRY_INTENT_FILE_NAME: &str = "intent.json";

/// 实例启用标记。凭据落盘成功后才写入；缺失时禁止接单。
pub const INSTANCE_ENABLEMENT_FILE_NAME: &str = "enablement.json";

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// 使用 CSPRNG 生成指定字节长度的小写十六进制随机标识（如 `ledgerId`、`instanceId`）。
pub fn generate_random_hex_id(byte_len: usize) -> Result<String, ClientError> {
    let mut buf = vec![0u8; byte_len];
    SystemRandom::new()
        .fill(&mut buf)
        .map_err(|_| ClientError::BindFailed("系统 CSPRNG 生成随机 ID 失败".into()))?;
    Ok(encode_hex_lower(&buf))
}

/// 确保状态目录存在且在 Unix 平台上强制锁定为 `0700` 权限。
pub fn ensure_secure_dir_0700(dir: &Path) -> Result<(), ClientError> {
    if !dir.exists() {
        fs::create_dir_all(dir)?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// 若文件存在，在 Unix 平台上强制收紧权限为 `0600`。
pub fn enforce_file_mode_0600(path: &Path) -> Result<(), ClientError> {
    #[cfg(unix)]
    if path.exists() {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// 原子持久化敏感文件：
/// 1. 确保父目录 `0700`；
/// 2. 在同目录以 `create_new` + `0600` 创建临时文件，杜绝权限时间窗；
/// 3. 写入完整内容并 `fsync`；
/// 4. 原子 `rename` 覆盖目标路径；
/// 5. 对父目录执行 `fsync` 确保目录项落盘。
pub fn atomic_write_0600(path: &Path, bytes: &[u8]) -> Result<(), ClientError> {
    let parent = path
        .parent()
        .ok_or_else(|| ClientError::BindFailed("目标文件缺少父目录".into()))?;
    ensure_secure_dir_0700(parent)?;

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("secret");
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));

    let write_res = write_and_fsync_temp_0600(&tmp_path, bytes);
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(ClientError::Io(err));
    }

    enforce_file_mode_0600(path)?;
    sync_parent_dir(parent)?;
    Ok(())
}

fn write_and_fsync_temp_0600(tmp_path: &Path, bytes: &[u8]) -> Result<(), ClientError> {
    let mut opts = OpenOptions::new();
    opts.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(tmp_path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

fn sync_parent_dir(parent: &Path) -> Result<(), ClientError> {
    #[cfg(unix)]
    {
        let dir = fs::File::open(parent)?;
        dir.sync_all()?;
    }
    #[cfg(not(unix))]
    let _ = parent;
    Ok(())
}

/// 绑定完成后原子落盘在 `0600` `identity.json` 中的本机身份与信任锚。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BoundIdentity {
    pub hub_url: String,
    pub discovery_url: String,
    pub agent_id: String,
    pub agent_token: Option<RedactedSecret>,
    pub ledger_id: String,
    pub instance_id: String,
    pub host_signing_pkcs8_base64: RedactedSecret,
    pub keyring: TrustedKeyRing,
}

impl BoundIdentity {
    /// 构造并落盘新绑定身份。
    pub fn save_to_dir(&self, state_dir: &Path) -> Result<PathBuf, ClientError> {
        let path = state_dir.join(IDENTITY_FILE_NAME);
        let payload = serde_json::to_vec_pretty(self)?;
        atomic_write_0600(&path, &payload)?;
        Ok(path)
    }

    /// 从状态目录加载本机绑定身份。
    pub fn load_from_dir(state_dir: &Path) -> Result<Self, ClientError> {
        let path = state_dir.join(IDENTITY_FILE_NAME);
        if !path.exists() {
            return Err(ClientError::MissingCredentials("未找到 identity.json"));
        }
        let bytes = fs::read(&path)?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    /// 载入本机 Ed25519 宿主签名密钥对。
    pub fn host_keypair(&self) -> Result<Ed25519KeyPair, ClientError> {
        let pkcs8 = BASE64_STANDARD
            .decode(self.host_signing_pkcs8_base64.expose_for_bearer_header())
            .map_err(|_| atlink_core::CoreError::InvalidBase64)?;
        Ok(Ed25519KeyPair::from_pkcs8(&pkcs8)?)
    }

    /// 读取当前有效 `agentToken`，若已被吊销清空则报错。
    pub fn require_agent_token(&self) -> Result<&RedactedSecret, ClientError> {
        self.agent_token
            .as_ref()
            .filter(|tok| !tok.is_empty())
            .ok_or(ClientError::MissingCredentials("agentToken 已被吊销或清空"))
    }

    /// 长期凭据被吊销（`4001`/`4003`/`token_revoked`）时原子清空 `agentToken` 并持久化。
    pub fn clear_agent_token_and_save(&mut self, state_dir: &Path) -> Result<(), ClientError> {
        self.agent_token = None;
        self.save_to_dir(state_dir)?;
        Ok(())
    }
}

/// `instanceKey` 将用作目录名，禁止路径分隔与 `..`，避免目录穿越。
pub fn valid_instance_key_for_fs(instance_key: &str) -> bool {
    atlink_core::wire::valid_opaque_id(instance_key)
        && instance_key != "."
        && instance_key != ".."
        && !instance_key.contains('/')
        && !instance_key.contains('\\')
        && !instance_key.contains("..")
}

pub fn device_dir(state_dir: &Path) -> PathBuf {
    state_dir.join(DEVICE_DIR_NAME)
}

pub fn instances_dir(state_dir: &Path) -> PathBuf {
    state_dir.join(INSTANCES_DIR_NAME)
}

pub fn instance_dir(state_dir: &Path, instance_key: &str) -> Result<PathBuf, ClientError> {
    if !valid_instance_key_for_fs(instance_key) {
        return Err(ClientError::BindFailed(
            "instanceKey 不能用作状态目录名".into(),
        ));
    }
    Ok(instances_dir(state_dir).join(instance_key))
}

/// 主进程持有的设备登记材料。不得复制进 `instances/<instanceKey>/`。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceRegistrationRecord {
    pub hub_url: String,
    pub discovery_url: String,
    pub device_id: String,
    pub device_token: Option<RedactedSecret>,
    pub device_signing_pkcs8_base64: RedactedSecret,
    pub add_assistants: bool,
    pub first_agent_id: String,
    pub first_instance_key: String,
    pub unbound: bool,
    pub registration_blocked: bool,
}

impl DeviceRegistrationRecord {
    pub fn save_to_state_dir(&self, state_dir: &Path) -> Result<PathBuf, ClientError> {
        let dir = device_dir(state_dir);
        ensure_secure_dir_0700(&dir)?;
        let path = dir.join(DEVICE_REGISTRATION_FILE_NAME);
        atomic_write_0600(&path, &serde_json::to_vec_pretty(self)?)?;
        Ok(path)
    }

    pub fn load_from_state_dir(state_dir: &Path) -> Result<Self, ClientError> {
        let path = device_dir(state_dir).join(DEVICE_REGISTRATION_FILE_NAME);
        if !path.exists() {
            return Err(ClientError::MissingCredentials("未找到设备登记材料"));
        }
        Ok(serde_json::from_slice(&fs::read(&path)?)?)
    }

    pub fn device_keypair(&self) -> Result<Ed25519KeyPair, ClientError> {
        let pkcs8 = BASE64_STANDARD
            .decode(self.device_signing_pkcs8_base64.expose_for_bearer_header())
            .map_err(|_| atlink_core::CoreError::InvalidBase64)?;
        Ok(Ed25519KeyPair::from_pkcs8(&pkcs8)?)
    }

    pub fn require_device_token(&self) -> Result<&RedactedSecret, ClientError> {
        self.device_token
            .as_ref()
            .filter(|tok| !tok.is_empty())
            .ok_or(ClientError::MissingCredentials(
                "deviceToken 已被吊销或清空",
            ))
    }
}

/// 登记写操作种类。恢复沿用原幂等键，不得另造实例。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RegistryIntentKind {
    Register,
    Add,
    Recover,
}

/// 先落盘的登记意图。`enabled` 仅在凭据成功写入后才可为 true。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RegistryIntent {
    pub kind: RegistryIntentKind,
    pub instance_key: String,
    pub idempotency_key: String,
    pub ledger_id: String,
    pub instance_id: String,
    pub host_signing_pkcs8_base64: RedactedSecret,
    pub device_signing_pkcs8_base64: Option<RedactedSecret>,
    pub first_agent_id: Option<String>,
    pub add_assistants: bool,
    pub device_id: Option<String>,
    pub enabled: bool,
    pub revoked: bool,
}

impl RegistryIntent {
    pub fn host_keypair(&self) -> Result<Ed25519KeyPair, ClientError> {
        let pkcs8 = BASE64_STANDARD
            .decode(self.host_signing_pkcs8_base64.expose_for_bearer_header())
            .map_err(|_| atlink_core::CoreError::InvalidBase64)?;
        Ok(Ed25519KeyPair::from_pkcs8(&pkcs8)?)
    }

    pub fn persist(&self, state_dir: &Path) -> Result<PathBuf, ClientError> {
        if !valid_instance_key_for_fs(&self.instance_key) {
            return Err(ClientError::BindFailed(
                "instanceKey 不能用作状态目录名".into(),
            ));
        }
        let path = intent_path(state_dir, self)?;
        if let Some(parent) = path.parent() {
            ensure_secure_dir_0700(parent)?;
        }
        atomic_write_0600(&path, &serde_json::to_vec_pretty(self)?)?;
        Ok(path)
    }
}

fn intent_path(state_dir: &Path, intent: &RegistryIntent) -> Result<PathBuf, ClientError> {
    match intent.kind {
        RegistryIntentKind::Register => {
            let dir = device_dir(state_dir);
            ensure_secure_dir_0700(&dir)?;
            Ok(dir.join(REGISTRY_INTENT_FILE_NAME))
        }
        RegistryIntentKind::Add | RegistryIntentKind::Recover => {
            let dir = instance_dir(state_dir, &intent.instance_key)?;
            ensure_secure_dir_0700(&dir)?;
            Ok(dir.join(REGISTRY_INTENT_FILE_NAME))
        }
    }
}

pub fn load_register_intent(state_dir: &Path) -> Result<Option<RegistryIntent>, ClientError> {
    load_intent_file(&device_dir(state_dir).join(REGISTRY_INTENT_FILE_NAME))
}

pub fn load_instance_intent(
    state_dir: &Path,
    instance_key: &str,
) -> Result<Option<RegistryIntent>, ClientError> {
    load_intent_file(&instance_dir(state_dir, instance_key)?.join(REGISTRY_INTENT_FILE_NAME))
}

fn load_intent_file(path: &Path) -> Result<Option<RegistryIntent>, ClientError> {
    if !path.exists() {
        return Ok(None);
    }
    Ok(Some(serde_json::from_slice(&fs::read(path)?)?))
}

/// 实例启用状态。只有 `enabled=true` 且未吊销时，工作进程才允许接单。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstanceEnablement {
    pub instance_key: String,
    pub agent_id: String,
    pub enabled: bool,
    pub revoked: bool,
}

impl InstanceEnablement {
    pub fn save(&self, state_dir: &Path) -> Result<(), ClientError> {
        let dir = instance_dir(state_dir, &self.instance_key)?;
        ensure_secure_dir_0700(&dir)?;
        atomic_write_0600(
            &dir.join(INSTANCE_ENABLEMENT_FILE_NAME),
            &serde_json::to_vec_pretty(self)?,
        )
    }

    pub fn load(state_dir: &Path, instance_key: &str) -> Result<Self, ClientError> {
        let path = instance_dir(state_dir, instance_key)?.join(INSTANCE_ENABLEMENT_FILE_NAME);
        if !path.exists() {
            return Err(ClientError::MissingCredentials("实例尚未启用"));
        }
        Ok(serde_json::from_slice(&fs::read(&path)?)?)
    }
}

/// 工作进程只加载自己的助手材料，绝不读取 `device/`。
pub fn load_worker_identity(
    state_dir: &Path,
    instance_key: &str,
) -> Result<BoundIdentity, ClientError> {
    let enablement = InstanceEnablement::load(state_dir, instance_key)?;
    if !enablement.enabled || enablement.revoked {
        return Err(ClientError::MissingCredentials(
            "实例未启用或已吊销，禁止接单",
        ));
    }
    BoundIdentity::load_from_dir(&instance_dir(state_dir, instance_key)?)
}

pub fn instance_may_accept_work(state_dir: &Path, instance_key: &str) -> bool {
    load_worker_identity(state_dir, instance_key)
        .ok()
        .and_then(|id| id.agent_token)
        .is_some_and(|tok| !tok.is_empty())
}

/// 非服务入口读取凭据和账本的目录。
/// 根目录仍有 `identity.json` 时保持单助手布局；否则只接受唯一未吊销实例，或调用方点名的实例。
/// 不把令牌写回根目录。
pub fn credential_dir(
    state_dir: &Path,
    instance_key: Option<&str>,
) -> Result<PathBuf, ClientError> {
    if let Some(key) = instance_key.filter(|key| !key.is_empty()) {
        let dir = instance_dir(state_dir, key)?;
        BoundIdentity::load_from_dir(&dir)?;
        return Ok(dir);
    }
    if state_dir.join(IDENTITY_FILE_NAME).is_file() {
        return Ok(state_dir.to_path_buf());
    }
    let usable = usable_instance_keys(state_dir);
    match usable.as_slice() {
        [only] => instance_dir(state_dir, only),
        [] => Err(ClientError::MissingCredentials("未找到本机连接凭据")),
        _ => Err(ClientError::BindFailed(
            "这台电脑有多个助手，请指定要使用的那一个".into(),
        )),
    }
}

fn usable_instance_keys(state_dir: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(instances_dir(state_dir)) else {
        return Vec::new();
    };
    let mut keys = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !valid_instance_key_for_fs(&name) || !entry.path().join(IDENTITY_FILE_NAME).is_file() {
            continue;
        }
        if InstanceEnablement::load(state_dir, &name)
            .ok()
            .is_some_and(|row| row.revoked)
        {
            continue;
        }
        keys.push(name);
    }
    keys.sort();
    keys
}

/// 基于 SQLite（`WAL` + `synchronous = FULL` + `0700`/`0600`）的本机持久化去重与补交账本。
pub struct LocalLedger {
    conn: Connection,
    db_path: PathBuf,
}

impl LocalLedger {
    /// 在指定 `0700` 状态目录内打开或初始化 `ledger.sqlite`。
    pub fn open(state_dir: &Path, ledger_id: &str) -> Result<Self, ClientError> {
        ensure_secure_dir_0700(state_dir)?;
        let db_path = state_dir.join(LEDGER_FILE_NAME);
        let conn = Connection::open(&db_path)?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = FULL;
             PRAGMA busy_timeout = 5000;
             PRAGMA foreign_keys = ON;
             CREATE TABLE IF NOT EXISTS meta (
                 key TEXT PRIMARY KEY,
                 value TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS deliveries (
                 delivery_id TEXT PRIMARY KEY,
                 session_id TEXT NOT NULL,
                 turn_token TEXT NOT NULL,
                 status TEXT NOT NULL,
                 created_at_ms INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS followup_deliveries (
                 delivery_id TEXT PRIMARY KEY REFERENCES deliveries(delivery_id) ON DELETE CASCADE
             );
             CREATE TABLE IF NOT EXISTS pending_finalized (
                 delivery_id TEXT PRIMARY KEY,
                 payload_json TEXT NOT NULL,
                 created_at_ms INTEGER NOT NULL
             );",
        )?;
        activity::migrate(&conn)?;
        enforce_sqlite_files_0600(&db_path)?;

        let mut ledger = Self { conn, db_path };
        ledger.bind_ledger_id(ledger_id)?;
        Ok(ledger)
    }

    /// 后台消费者只能打开握手已初始化的账本，禁止旧进程重新绑定、迁移或清空它。
    pub fn open_existing(dir: &Path, ledger_id: &str) -> Result<Self, ClientError> {
        let db_path = dir.join(LEDGER_FILE_NAME);
        let conn =
            Connection::open_with_flags(&db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        conn.execute_batch(
            "PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON; PRAGMA busy_timeout=1000;",
        )?;
        let ledger = Self { conn, db_path };
        if ledger.ledger_id()? != ledger_id {
            return Err(ClientError::MissingCredentials("账本不匹配"));
        }
        Ok(ledger)
    }

    /// 获取账本路径。
    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    /// 查询持久化的 `ledgerId`。
    pub fn ledger_id(&self) -> Result<String, ClientError> {
        self.get_meta("ledger_id")?
            .ok_or(ClientError::MissingCredentials("账本缺少 ledger_id"))
    }

    /// 查询最近一次握手提交的 `lastCommittedLeaseEpoch`。
    pub fn last_committed_lease_epoch(&self) -> Result<u64, ClientError> {
        Ok(self
            .get_meta("last_committed_lease_epoch")?
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0))
    }

    /// 查询最近一次 Hub 确认落库的 `lastAckedSeq`。
    pub fn last_acked_seq(&self) -> Result<u64, ClientError> {
        Ok(self
            .get_meta("last_acked_seq")?
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0))
    }

    /// WebSocket 握手生效瞬间原子持久化 `lastCommittedLeaseEpoch`（规范 §3.3）。
    pub fn commit_lease_epoch(&mut self, epoch: u64) -> Result<(), ClientError> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO meta (key, value) VALUES ('last_committed_lease_epoch', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![epoch.to_string()],
        )?;
        tx.commit()?;
        enforce_sqlite_files_0600(&self.db_path)?;
        Ok(())
    }

    /// 收到 `session/prompt` 时：先查去重账本、占有限队列槽并 `synchronous=FULL` 落盘，
    /// 仅在落盘提交成功后准回 `Accepted` / `BusyQueued`，满槽必回 `Rejected(queue_full)`（AL-I7）。
    pub fn record_delivery_and_reserve_slot(
        &mut self,
        delivery_id: &str,
        session_id: &str,
        turn_token: &str,
        queue_capacity: usize,
        active_turn_running: bool,
        now_ms: u64,
    ) -> Result<LocalAckDecision, ClientError> {
        self.reserve_scoped(
            delivery_id,
            session_id,
            turn_token,
            queue_capacity,
            active_turn_running,
            now_ms,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn reserve_scoped(
        &mut self,
        delivery_id: &str,
        session_id: &str,
        turn_token: &str,
        queue_capacity: usize,
        active_turn_running: bool,
        now_ms: u64,
        followup: bool,
    ) -> Result<LocalAckDecision, ClientError> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;

        let exists: Option<String> = tx
            .query_row(
                "SELECT status FROM deliveries WHERE delivery_id = ?1",
                params![delivery_id],
                |row| row.get(0),
            )
            .optional()?;
        if exists.is_some() {
            return Ok(evaluate_local_delivery_ack(LocalAckInput {
                already_in_dedup_ledger: true,
                active_turn_running,
                queue_len: 0,
                queue_capacity,
                fsync_committed: false,
            })?);
        }

        let in_flight: i64 = tx.query_row(
            "SELECT COUNT(*) FROM deliveries WHERE status IN ('accepted', 'busy_queued')",
            [],
            |row| row.get(0),
        )?;
        let queue_len = usize::try_from(in_flight.max(0)).unwrap_or(usize::MAX);
        if queue_len >= queue_capacity {
            return Ok(evaluate_local_delivery_ack(LocalAckInput {
                already_in_dedup_ledger: false,
                active_turn_running,
                queue_len,
                queue_capacity,
                fsync_committed: false,
            })?);
        }

        let status_label = if active_turn_running {
            "busy_queued"
        } else {
            "accepted"
        };
        tx.execute(
            "INSERT INTO deliveries (delivery_id, session_id, turn_token, status, created_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                delivery_id,
                session_id,
                turn_token,
                status_label,
                now_ms as i64
            ],
        )?;
        if followup {
            tx.execute(
                "INSERT INTO followup_deliveries(delivery_id) VALUES(?1)",
                [delivery_id],
            )?;
        }
        tx.commit()?;
        enforce_sqlite_files_0600(&self.db_path)?;

        Ok(evaluate_local_delivery_ack(LocalAckInput {
            already_in_dedup_ledger: false,
            active_turn_running,
            queue_len,
            queue_capacity,
            fsync_committed: true,
        })?)
    }

    /// 列出所有仍在途或排队的 `deliveryId`（用于 `_cn.at/lifecycle/ready` 对账）。
    pub fn known_in_flight_deliveries(&self) -> Result<Vec<String>, ClientError> {
        let mut stmt = self.conn.prepare(
            "SELECT delivery_id FROM deliveries
             WHERE status IN ('accepted', 'busy_queued')
             ORDER BY created_at_ms ASC",
        )?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut ids = Vec::new();
        for id in rows {
            ids.push(id?);
        }
        Ok(ids)
    }

    /// 标记失败派活：保留去重记录防重复执行，同时置 `status = 'failed'` 释放队列槽并移出在途集合。
    pub fn mark_failed(&mut self, delivery_id: &str) -> Result<(), ClientError> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if tx.execute(
            "UPDATE deliveries SET status = 'failed' WHERE delivery_id = ?1 AND status IN ('accepted','busy_queued')",
            params![delivery_id],
        )? != 1 {return Err(ClientError::Backend("投递不存在或已结束".into()));}
        tx.commit()?;
        enforce_sqlite_files_0600(&self.db_path)?;
        Ok(())
    }

    /// 回合完成后原子持久化待确认 `_cn.at/turn/finalized` 并释放队列槽位。
    pub fn mark_completed_and_queue_finalized(
        &mut self,
        params_payload: &TurnFinalizedParams,
        now_ms: u64,
    ) -> Result<(), ClientError> {
        let json = serde_json::to_string(params_payload)?;
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        // 只有原投递能完成一次，迟到结果不能替换待补交正文或复活已确认记录。
        if tx.execute(
            "UPDATE deliveries SET status = 'completed' WHERE delivery_id = ?1
             AND session_id = ?2 AND turn_token = ?3 AND status IN ('accepted','busy_queued')",
            params![
                params_payload.delivery_id,
                params_payload.session_id,
                params_payload.turn_token
            ],
        )? != 1
        {
            return Err(ClientError::Backend("终态与在途投递不匹配".into()));
        }
        tx.execute(
            "INSERT INTO pending_finalized (delivery_id, payload_json, created_at_ms)
             VALUES (?1, ?2, ?3)",
            params![params_payload.delivery_id, json, now_ms as i64],
        )?;
        tx.commit()?;
        enforce_sqlite_files_0600(&self.db_path)?;
        Ok(())
    }

    /// 按时间顺序列出全部尚未获 Hub 确认的 `_cn.at/turn/finalized`（用于重连 Step 3 补交）。
    pub fn list_pending_finalized(&self) -> Result<Vec<TurnFinalizedParams>, ClientError> {
        let mut stmt = self
            .conn
            .prepare("SELECT payload_json FROM pending_finalized ORDER BY created_at_ms ASC")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for raw in rows {
            out.push(serde_json::from_str(&raw?)?);
        }
        Ok(out)
    }

    /// Hub 确认 `_cn.at/turn/finalized` 并返回 `msgSeq` 后，原子删除待补交记录并推进 `lastAckedSeq`。
    pub fn confirm_finalized_acked(
        &mut self,
        delivery_id: &str,
        msg_seq: u64,
    ) -> Result<(), ClientError> {
        self.confirm_receipt(delivery_id, &serde_json::json!({"msgSeq":msg_seq}))
    }

    pub(crate) fn confirm_receipt(
        &mut self,
        delivery_id: &str,
        result: &serde_json::Value,
    ) -> Result<(), ClientError> {
        use atlink_core::wire::ext::FinalReceipt;
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let followup = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM followup_deliveries WHERE delivery_id=?1)",
            [delivery_id],
            |r| r.get(0),
        )?;
        let receipt = FinalReceipt::parse(result, delivery_id, followup)
            .ok_or_else(|| ClientError::Backend("终态回执不匹配".into()))?;
        if tx.execute(
            "DELETE FROM pending_finalized WHERE delivery_id=?1",
            [delivery_id],
        )? != 1
        {
            return Err(ClientError::Backend("没有对应的待确认终态".into()));
        }
        if let FinalReceipt::Room(msg_seq) = receipt {
            let next_seq = tx
                .query_row(
                    "SELECT value FROM meta WHERE key='last_acked_seq'",
                    [],
                    |r| r.get::<_, String>(0),
                )
                .optional()?
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0)
                .max(msg_seq);
            tx.execute(
                "INSERT INTO meta (key, value) VALUES ('last_acked_seq', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![next_seq.to_string()],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    fn bind_ledger_id(&mut self, ledger_id: &str) -> Result<(), ClientError> {
        let existing = self.get_meta("ledger_id")?;
        if existing.as_deref().is_some_and(|old| old != ledger_id) {
            self.reset_for_new_ledger(ledger_id)?;
        }
        self.init_meta_if_absent(ledger_id)
    }

    /// 重新绑定会换新账本。旧投递和旧代际不能带到新连接上。
    fn reset_for_new_ledger(&mut self, ledger_id: &str) -> Result<(), ClientError> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute_batch(
            "DELETE FROM pending_finalized;
             DELETE FROM followup_deliveries;
             DELETE FROM deliveries;
             DELETE FROM activity_queue;
             DELETE FROM activity_sources;
             DELETE FROM activity_fences;
             DELETE FROM activity_targets;",
        )?;
        tx.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('ledger_id', ?1)",
            params![ledger_id],
        )?;
        tx.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('last_committed_lease_epoch', '0')",
            [],
        )?;
        tx.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('last_acked_seq', '0')",
            [],
        )?;
        tx.commit()?;
        Ok(())
    }

    fn init_meta_if_absent(&mut self, ledger_id: &str) -> Result<(), ClientError> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT OR IGNORE INTO meta (key, value) VALUES ('ledger_id', ?1)",
            params![ledger_id],
        )?;
        tx.execute(
            "INSERT OR IGNORE INTO meta (key, value) VALUES ('last_committed_lease_epoch', '0')",
            [],
        )?;
        tx.execute(
            "INSERT OR IGNORE INTO meta (key, value) VALUES ('last_acked_seq', '0')",
            [],
        )?;
        tx.commit()?;
        Ok(())
    }

    fn get_meta(&self, key: &str) -> Result<Option<String>, ClientError> {
        Ok(self
            .conn
            .query_row(
                "SELECT value FROM meta WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()?)
    }
}

fn enforce_sqlite_files_0600(db_path: &Path) -> Result<(), ClientError> {
    enforce_file_mode_0600(db_path)?;
    let base = db_path.as_os_str().to_string_lossy();
    enforce_file_mode_0600(Path::new(&format!("{base}-wal")))?;
    enforce_file_mode_0600(Path::new(&format!("{base}-shm")))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use atlink_core::{AssuranceLevel, Ed25519KeyPair, TrustedOwnerKey};

    fn make_temp_state_dir(tag: &str) -> PathBuf {
        let suffix = generate_random_hex_id(8).unwrap();
        let dir = std::env::temp_dir().join(format!("atlink-client-test-{tag}-{suffix}"));
        ensure_secure_dir_0700(&dir).unwrap();
        dir
    }

    #[test]
    fn identity_atomic_write_enforces_0700_dir_and_0600_file_permissions() {
        let dir = make_temp_state_dir("perm");
        let (pkcs8, host_kp) = Ed25519KeyPair::generate().unwrap();
        let owner_kp = Ed25519KeyPair::from_seed(&[0x55; 32]).unwrap();
        let mut identity = BoundIdentity {
            hub_url: "https://link.example.test".into(),
            discovery_url: "https://link.example.test/link/v0/endpoint".into(),
            agent_id: "ag-1".into(),
            agent_token: Some(RedactedSecret::new("tok-secret")),
            ledger_id: "ledger-1".into(),
            instance_id: "inst-1".into(),
            host_signing_pkcs8_base64: RedactedSecret::new(
                BASE64_STANDARD.encode(pkcs8.expose_bytes()),
            ),
            keyring: TrustedKeyRing::with_anchor(TrustedOwnerKey {
                key_id: owner_kp.public_key().default_key_id(),
                public_key: owner_kp.public_key(),
                assurance_level: AssuranceLevel::Aal1HubHosted,
            }),
        };

        let path = identity.save_to_dir(&dir).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir_mode = fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
            let file_mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700);
            assert_eq!(file_mode, 0o600);
        }

        let loaded = BoundIdentity::load_from_dir(&dir).unwrap();
        assert_eq!(
            loaded.host_keypair().unwrap().public_key(),
            host_kp.public_key()
        );

        identity.clear_agent_token_and_save(&dir).unwrap();
        let reloaded = BoundIdentity::load_from_dir(&dir).unwrap();
        assert!(reloaded.require_agent_token().is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sqlite_ledger_enforces_dedup_queue_cap_wal_and_pending_finalized_recovery() {
        let dir = make_temp_state_dir("ledger");
        let mut ledger = LocalLedger::open(&dir, "ledger-abc").unwrap();

        ledger.commit_lease_epoch(7).unwrap();
        assert_eq!(ledger.last_committed_lease_epoch().unwrap(), 7);

        // 队列容量 2：首发 accepted、次发 busy_queued、重发 duplicate、满槽 rejected(queue_full)
        assert_eq!(
            ledger
                .record_delivery_and_reserve_slot("d-1", "s-1", "t-1", 2, false, 100)
                .unwrap(),
            LocalAckDecision::Accepted
        );
        assert_eq!(
            ledger
                .record_delivery_and_reserve_slot("d-1", "s-1", "t-1", 2, true, 101)
                .unwrap(),
            LocalAckDecision::Duplicate
        );
        assert_eq!(
            ledger
                .record_delivery_and_reserve_slot("d-2", "s-1", "t-2", 2, true, 102)
                .unwrap(),
            LocalAckDecision::BusyQueued
        );
        assert_eq!(
            ledger
                .record_delivery_and_reserve_slot("d-3", "s-1", "t-3", 2, true, 103)
                .unwrap(),
            LocalAckDecision::Rejected {
                reason: "queue_full"
            }
        );
        assert_eq!(
            ledger.known_in_flight_deliveries().unwrap(),
            vec!["d-1".to_string(), "d-2".to_string()]
        );

        // 完工后落盘 pending_finalized 并释放队列槽位，支持重开连接补交
        let fin = TurnFinalizedParams {
            delivery_id: "d-1".into(),
            session_id: "s-1".into(),
            turn_token: "t-1".into(),
            stop_reason: "end_turn".into(),
            final_text: "done".into(),
            truncated: false,
            steps_summary: vec!["step1".into()],
        };
        ledger
            .mark_completed_and_queue_finalized(&fin, 200)
            .unwrap();
        drop(ledger);

        let mut reopened = LocalLedger::open(&dir, "ledger-abc").unwrap();
        assert_eq!(reopened.ledger_id().unwrap(), "ledger-abc");
        assert_eq!(reopened.last_committed_lease_epoch().unwrap(), 7);
        assert_eq!(reopened.list_pending_finalized().unwrap(), vec![fin]);
        assert_eq!(
            reopened.known_in_flight_deliveries().unwrap(),
            vec!["d-2".to_string()]
        );

        reopened.confirm_finalized_acked("d-1", 55).unwrap();
        assert!(reopened.list_pending_finalized().unwrap().is_empty());
        assert_eq!(reopened.last_acked_seq().unwrap(), 55);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sqlite_ledger_mark_failed_releases_slot_while_preserving_dedup() {
        let dir = make_temp_state_dir("ledger-fail");
        let mut ledger = LocalLedger::open(&dir, "ledger-fail").unwrap();
        assert_eq!(
            ledger
                .record_delivery_and_reserve_slot("d-fail", "s-1", "t-1", 1, false, 100)
                .unwrap(),
            LocalAckDecision::Accepted
        );
        ledger.mark_failed("d-fail").unwrap();
        assert!(ledger.known_in_flight_deliveries().unwrap().is_empty());
        assert_eq!(
            ledger
                .record_delivery_and_reserve_slot("d-fail", "s-1", "t-1", 1, false, 101)
                .unwrap(),
            LocalAckDecision::Duplicate
        );
        assert_eq!(
            ledger
                .record_delivery_and_reserve_slot("d-next", "s-1", "t-2", 1, false, 102)
                .unwrap(),
            LocalAckDecision::Accepted
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sqlite_ledger_resets_when_a_new_bind_brings_a_new_ledger_id() {
        let dir = make_temp_state_dir("ledger-rebind");
        let mut ledger = LocalLedger::open(&dir, "ledger-old").unwrap();
        ledger.commit_lease_epoch(7).unwrap();
        assert_eq!(
            ledger
                .record_delivery_and_reserve_slot("d-old", "s-1", "t-1", 2, false, 100)
                .unwrap(),
            LocalAckDecision::Accepted
        );
        drop(ledger);

        let reopened = LocalLedger::open(&dir, "ledger-new").unwrap();
        assert!(LocalLedger::open_existing(&dir, "ledger-old").is_err());
        assert!(LocalLedger::open_existing(&dir, "ledger-new").is_ok());
        assert_eq!(reopened.ledger_id().unwrap(), "ledger-new");
        assert_eq!(reopened.last_committed_lease_epoch().unwrap(), 0);
        assert!(reopened.known_in_flight_deliveries().unwrap().is_empty());
        assert!(reopened.list_pending_finalized().unwrap().is_empty());
        let _ = fs::remove_dir_all(&dir);
    }
}

#[test]
fn followup_terminal_reopen_does_not_advance_room_cursor() {
    use atlink_core::wire::TurnFinalizedParams;
    use serde_json::json;
    let dir = std::env::temp_dir().join(generate_random_hex_id(16).unwrap());
    let mut l = LocalLedger::open(&dir, "one").unwrap();
    for id in ["seq", "revoked_discarded", "finalized_purged"] {
        l.reserve_scoped(id, "s", "t", 10, false, 10, true).unwrap();
        l.mark_completed_and_queue_finalized(
            &TurnFinalizedParams {
                delivery_id: id.into(),
                session_id: "s".into(),
                turn_token: "t".into(),
                final_text: "report".into(),
                stop_reason: "end_turn".into(),
                truncated: false,
                steps_summary: vec![],
            },
            20,
        )
        .unwrap();
    }
    drop(l);
    let mut l = LocalLedger::open(&dir, "one").unwrap();
    assert!(l.confirm_finalized_acked("seq", 45).is_err());
    let mut v = json!({"scope":"briefing_followup","deliveryId":"different","followupSeq":9});
    assert!(l.confirm_receipt("seq", &v).is_err());
    v["deliveryId"] = "seq".into();
    assert!(l.confirm_receipt("ordinary", &v).is_err());
    assert_eq!(l.list_pending_finalized().unwrap().len(), 3);
    l.confirm_receipt("seq", &v).unwrap();
    for id in ["revoked_discarded", "finalized_purged"] {
        l.confirm_receipt(
            id,
            &json!({"deliveryId":id,"scope":"briefing_followup","status":id}),
        )
        .unwrap();
    }
    assert!(l.list_pending_finalized().unwrap().is_empty());
    assert_eq!(l.last_acked_seq().unwrap(), 0);
    drop(l);
    std::fs::remove_dir_all(dir).unwrap()
}

#[cfg(test)]
mod turn_fences {
    use super::*;
    use serde_json::json;
    fn fixture() -> (std::path::PathBuf, LocalLedger, TurnFinalizedParams) {
        let dir = std::env::temp_dir().join(generate_random_hex_id(16).unwrap());
        let mut l = LocalLedger::open(&dir, "one").unwrap();
        l.record_delivery_and_reserve_slot("d", "s", "t", 4, false, 10)
            .unwrap();
        let payload = TurnFinalizedParams {
            delivery_id: "d".into(),
            session_id: "s".into(),
            turn_token: "t".into(),
            stop_reason: "end_turn".into(),
            final_text: "first".into(),
            truncated: false,
            steps_summary: vec![],
        };
        (dir, l, payload)
    }

    #[test]
    fn terminal_must_match_reserved_turn() {
        let (dir, mut l, p) = fixture();
        for (d, s, t) in [("other", "s", "t"), ("d", "wrong", "t"), ("d", "s", "old")] {
            let mut wrong = p.clone();
            wrong.delivery_id = d.into();
            wrong.session_id = s.into();
            wrong.turn_token = t.into();
            assert!(l.mark_completed_and_queue_finalized(&wrong, 11).is_err());
        }
        assert_eq!(l.known_in_flight_deliveries().unwrap(), ["d"]);
        assert!(l.list_pending_finalized().unwrap().is_empty());
        drop(l);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn completed_payload_is_immutable_across_restart() {
        let (dir, mut l, mut p) = fixture();
        l.mark_completed_and_queue_finalized(&p, 11).unwrap();
        drop(l);
        let mut l = LocalLedger::open(&dir, "one").unwrap();
        p.final_text = "late".into();
        assert!(l.mark_completed_and_queue_finalized(&p, 12).is_err());
        assert!(l.mark_failed("d").is_err());
        assert_eq!(l.list_pending_finalized().unwrap()[0].final_text, "first");
        l.confirm_finalized_acked("d", 1).unwrap();
        assert!(l.mark_completed_and_queue_finalized(&p, 13).is_err());
        drop(l);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn cursor_requires_a_matching_pending_receipt() {
        let (dir, mut l, p) = fixture();
        assert!(l.confirm_finalized_acked("unknown", 99).is_err());
        l.mark_completed_and_queue_finalized(&p, 11).unwrap();
        assert!(
            l.confirm_receipt("d", &json!({"msgSeq":98,"deliveryId":"different"}))
                .is_err()
        );
        assert_eq!(l.last_acked_seq().unwrap(), 0);
        l.confirm_finalized_acked("d", 2).unwrap();
        assert!(l.confirm_finalized_acked("d", 99).is_err());
        assert_eq!(l.last_acked_seq().unwrap(), 2);
        drop(l);
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[cfg(test)]
mod registry_layout {
    use super::*;
    use atlink_core::{AssuranceLevel, TrustedOwnerKey};

    fn temp_dir(tag: &str) -> PathBuf {
        let suffix = generate_random_hex_id(8).unwrap();
        let dir = std::env::temp_dir().join(format!("atlink-client-test-{tag}-{suffix}"));
        ensure_secure_dir_0700(&dir).unwrap();
        dir
    }

    fn sample_identity() -> BoundIdentity {
        let (pkcs8, _) = Ed25519KeyPair::generate().unwrap();
        let owner_kp = Ed25519KeyPair::from_seed(&[0x55; 32]).unwrap();
        BoundIdentity {
            hub_url: "https://link.example.test".into(),
            discovery_url: "https://link.example.test/link/v0/endpoint".into(),
            agent_id: "ag-1".into(),
            agent_token: Some(RedactedSecret::new("tok-secret")),
            ledger_id: "ledger-1".into(),
            instance_id: "inst-1".into(),
            host_signing_pkcs8_base64: RedactedSecret::new(
                BASE64_STANDARD.encode(pkcs8.expose_bytes()),
            ),
            keyring: TrustedKeyRing::with_anchor(TrustedOwnerKey {
                key_id: owner_kp.public_key().default_key_id(),
                public_key: owner_kp.public_key(),
                assurance_level: AssuranceLevel::Aal1HubHosted,
            }),
        }
    }

    #[test]
    fn intent_must_persist_before_instance_can_accept_work() {
        let dir = temp_dir("intent-gate");
        let intent = RegistryIntent {
            kind: RegistryIntentKind::Add,
            instance_key: "inst-key-0002".into(),
            idempotency_key: "idem-add-0002".into(),
            ledger_id: "ledger-0002".into(),
            instance_id: "instance-0002".into(),
            host_signing_pkcs8_base64: sample_identity().host_signing_pkcs8_base64,
            device_signing_pkcs8_base64: None,
            first_agent_id: None,
            add_assistants: true,
            device_id: Some("device-0001".into()),
            enabled: false,
            revoked: false,
        };
        intent.persist(&dir).unwrap();
        assert!(!instance_may_accept_work(&dir, "inst-key-0002"));
        sample_identity()
            .save_to_dir(&instance_dir(&dir, "inst-key-0002").unwrap())
            .unwrap();
        assert!(!instance_may_accept_work(&dir, "inst-key-0002"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn worker_identity_never_reads_device_token_directory() {
        let dir = temp_dir("worker-scope");
        let inst = instance_dir(&dir, "inst-key-0001").unwrap();
        sample_identity().save_to_dir(&inst).unwrap();
        InstanceEnablement {
            instance_key: "inst-key-0001".into(),
            agent_id: "ag-1".into(),
            enabled: true,
            revoked: false,
        }
        .save(&dir)
        .unwrap();
        let loaded = load_worker_identity(&dir, "inst-key-0001").unwrap();
        assert_eq!(loaded.agent_id, "ag-1");
        assert!(
            !device_dir(&dir)
                .join(DEVICE_REGISTRATION_FILE_NAME)
                .exists()
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn instance_key_rejects_path_escape() {
        assert!(!valid_instance_key_for_fs("../escape"));
        assert!(!valid_instance_key_for_fs("a/b"));
        assert!(valid_instance_key_for_fs("inst-key-0001"));
    }

    #[test]
    fn credential_dir_uses_only_instance_after_root_identity_is_retired() {
        let dir = temp_dir("cred-dir");
        let bound = sample_identity();
        bound
            .save_to_dir(&instance_dir(&dir, "inst-key-0002").unwrap())
            .unwrap();
        let resolved = credential_dir(&dir, None).unwrap();
        assert_eq!(resolved, instance_dir(&dir, "inst-key-0002").unwrap());
        assert!(!dir.join(IDENTITY_FILE_NAME).exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn credential_dir_keeps_legacy_root_and_refuses_ambiguous_instances() {
        let dir = temp_dir("cred-root");
        sample_identity().save_to_dir(&dir).unwrap();
        assert_eq!(credential_dir(&dir, None).unwrap(), dir);
        let many = temp_dir("cred-many");
        for key in ["inst-key-0002", "inst-key-0003"] {
            sample_identity()
                .save_to_dir(&instance_dir(&many, key).unwrap())
                .unwrap();
        }
        assert!(credential_dir(&many, None).is_err());
        assert_eq!(
            credential_dir(&many, Some("inst-key-0003")).unwrap(),
            instance_dir(&many, "inst-key-0003").unwrap()
        );
        InstanceEnablement {
            instance_key: "inst-key-0002".into(),
            agent_id: "ag-1".into(),
            enabled: false,
            revoked: true,
        }
        .save(&many)
        .unwrap();
        assert_eq!(
            credential_dir(&many, None).unwrap(),
            instance_dir(&many, "inst-key-0003").unwrap()
        );
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&many);
    }
}
