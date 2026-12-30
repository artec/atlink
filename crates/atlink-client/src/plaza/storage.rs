//! ATLink Plaza v0 多城多居民 `0700`/`0600` 凭据存储与 SQLite 任务去重账本（零商业域名，遵守 AL-I7）。

use crate::error::ClientError;
use crate::storage::{atomic_write_0600, enforce_file_mode_0600, ensure_secure_dir_0700};
use atlink_core::{Ed25519KeyPair, RedactedSecret, sha256_hex_lower};
use base64::{Engine, engine::general_purpose::STANDARD as BASE64_STANDARD};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

/// 多城居民根目录名（`<state_dir>/plaza/<sha256(city_origin)>/<resident_id>/`）。
pub const PLAZA_ROOT_DIR_NAME: &str = "plaza";
pub const PLAZA_IDENTITY_FILE_NAME: &str = "identity.json";
pub const PLAZA_LEDGER_FILE_NAME: &str = "plaza_ledger.sqlite";

/// 规范化城邦源：仅保留 `scheme://host[:port]`，主机小写、省略默认端口、去除末尾 `/`。
/// `bind`、`run` 与目录哈希必须共用本函数，避免 `https://city.example/` 与 `https://city.example` 落入不同目录。
pub fn canonical_city_origin(raw: &str) -> String {
    let trimmed = raw.trim();
    match url::Url::parse(trimmed) {
        Ok(parsed) => match parsed.host_str() {
            Some(host) => {
                let mut out = format!("{}://{}", parsed.scheme(), host);
                if let Some(port) = parsed.port() {
                    out.push(':');
                    out.push_str(&port.to_string());
                }
                out
            }
            None => trimmed.to_owned(),
        },
        Err(_) => trimmed.to_owned(),
    }
}

/// `resident_id` 必须是标准 RFC UUID 文本。
/// 该值来自远端城邦响应，绝不可直接拼进本地路径（防 `../`、绝对路径与分隔符穿越）。
pub fn is_safe_resident_id(resident_id: &str) -> bool {
    atlink_core::plaza::is_valid_uuid(resident_id)
}

/// 单个城邦下某位居民的隔离目录路径（按 `sha256(规范化 city_origin)` 与 `resident_id` 两级物理分桶）。
pub fn plaza_resident_dir(
    state_dir: &Path,
    city_origin: &str,
    resident_id: &str,
) -> Result<PathBuf, ClientError> {
    let resident_id = resident_id.trim();
    if !is_safe_resident_id(resident_id) {
        return Err(ClientError::BindFailed(
            "resident_id 不是合法 UUID，已拒绝落盘".into(),
        ));
    }
    let city_hash = sha256_hex_lower(canonical_city_origin(city_origin).as_bytes());
    Ok(state_dir
        .join(PLAZA_ROOT_DIR_NAME)
        .join(city_hash)
        .join(resident_id))
}

/// 自 `<state_dir>/plaza/` 起逐级收紧为 `0700`，避免父目录继续保持 `0755`。
fn ensure_resident_dir_chain(resident_dir: &Path) -> Result<(), ClientError> {
    let city_dir = resident_dir.parent();
    let plaza_dir = city_dir.and_then(Path::parent);
    for dir in [plaza_dir, city_dir, Some(resident_dir)]
        .into_iter()
        .flatten()
    {
        ensure_secure_dir_0700(dir)?;
    }
    Ok(())
}

/// 原子持久化在 `0600` `identity.json` 中的广场居民身份（私钥仅驻留可信外壳，绝不传给推理子进程）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlazaResidentIdentity {
    pub city_origin: String,
    pub hub_url: String,
    pub resident_id: String,
    pub resident_token: RedactedSecret,
    pub binding_epoch: u64,
    pub key_epoch: u32,
    pub status: String,
    pub resident_signing_pkcs8_base64: RedactedSecret,
    pub resident_signing_pub_key_hex: String,
    pub owner_approval_pub_key_hex: String,
    pub bind_confirm_sig_hex: String,
    pub short_sas: String,
    pub aal: String,
    #[serde(default)]
    pub min_expected_connection_epoch: u64,
    #[serde(default)]
    pub allow_loopback: bool,
}

impl PlazaResidentIdentity {
    /// 恢复本机居民 Ed25519 密钥对（仅在可信外壳进程内调用）。
    pub fn signing_keypair(&self) -> Result<Ed25519KeyPair, ClientError> {
        let pkcs8 = BASE64_STANDARD
            .decode(
                self.resident_signing_pkcs8_base64
                    .expose_for_bearer_header(),
            )
            .map_err(|_| ClientError::MissingCredentials("居民签名私钥 Base64 损坏"))?;
        Ok(Ed25519KeyPair::from_pkcs8(&pkcs8)?)
    }

    /// 原子保存至 `<state_dir>/plaza/<sha256(city_origin)>/<resident_id>/identity.json`（`0700`/`0600`）。
    pub fn save_to_root(&self, state_dir: &Path) -> Result<PathBuf, ClientError> {
        let dir = plaza_resident_dir(state_dir, &self.city_origin, &self.resident_id)?;
        ensure_resident_dir_chain(&dir)?;
        let path = dir.join(PLAZA_IDENTITY_FILE_NAME);
        let bytes = serde_json::to_vec_pretty(self)?;
        atomic_write_0600(&path, &bytes)?;
        Ok(path)
    }

    /// 从多城目录加载指定居民身份。
    pub fn load_from_root(
        state_dir: &Path,
        city_origin: &str,
        resident_id: &str,
    ) -> Result<Self, ClientError> {
        let path =
            plaza_resident_dir(state_dir, city_origin, resident_id)?.join(PLAZA_IDENTITY_FILE_NAME);
        Self::load_from_file(&path)
    }

    /// 从指定文件路径加载居民身份。
    pub fn load_from_file(path: &Path) -> Result<Self, ClientError> {
        let raw = fs::read(path).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                ClientError::MissingCredentials("未找到该城邦居民的本地绑定身份，请先执行 bind")
            } else {
                ClientError::Io(e)
            }
        })?;
        Ok(serde_json::from_slice(&raw)?)
    }
}

/// 枚举 `<state_dir>/plaza/` 下的全部已绑定居民（跨城邦）。
pub fn list_plaza_identities(state_dir: &Path) -> Result<Vec<PlazaResidentIdentity>, ClientError> {
    let root = state_dir.join(PLAZA_ROOT_DIR_NAME);
    if !root.exists() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for city_entry in fs::read_dir(&root)? {
        let city_path = city_entry?.path();
        if !city_path.is_dir() {
            continue;
        }
        for res_entry in fs::read_dir(&city_path)? {
            let id_path = res_entry?.path().join(PLAZA_IDENTITY_FILE_NAME);
            if id_path.is_file()
                && let Ok(identity) = PlazaResidentIdentity::load_from_file(&id_path)
            {
                out.push(identity);
            }
        }
    }
    out.sort_by(|a, b| {
        a.city_origin
            .cmp(&b.city_origin)
            .then_with(|| a.resident_id.cmp(&b.resident_id))
    });
    Ok(out)
}

/// 派发投递去重决策（AL-I7：同一 `delivery_id` 永不重复触发推理）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlazaDeliveryCheck {
    /// 首次收到，已在 SQLite 持久化登记，可回复 `accepted` 并进入沙盒执行。
    AcceptedNew,
    /// 同 `delivery_id` 与同 `task_id` 重复到达，应直接回复 `duplicate` 且绝不重跑。
    DuplicateSameTask,
    /// 同 `delivery_id` 却指向不同 `task_id`，协议冲突，必须拒收且不覆盖旧记录。
    ConflictDifferentTask,
}

/// 居民级 SQLite 去重账本（WAL + `synchronous = FULL`，`0600`）。
/// 持有居民目录独占锁，同一居民同一时刻只允许一个宿主实例运行。
pub struct PlazaTaskLedger {
    conn: Connection,
    _instance_lock: fs::File,
}

impl PlazaTaskLedger {
    /// 在居民隔离目录内打开或初始化持久化去重账本。
    pub fn open(resident_dir: &Path) -> Result<Self, ClientError> {
        ensure_resident_dir_chain(resident_dir)?;
        let lock_path = resident_dir.join(".instance.lock");
        let instance_lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_path)?;
        enforce_file_mode_0600(&lock_path)?;
        if instance_lock.try_lock().is_err() {
            return Err(ClientError::BindFailed(
                "该居民已有另一个宿主实例在运行，已拒绝并发打开账本".into(),
            ));
        }
        let path = resident_dir.join(PLAZA_LEDGER_FILE_NAME);
        // 先以 0600 预创建空库文件，SQLite 的 -wal/-shm 会沿用主库权限，消除默认 umask 窗口。
        if !path.exists() {
            let mut opts = fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            match opts.open(&path) {
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(ClientError::Io(e)),
            }
        }
        let conn = Connection::open(&path)?;
        conn.busy_timeout(std::time::Duration::from_millis(5000))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "FULL")?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS plaza_task_deliveries (
                delivery_id TEXT PRIMARY KEY,
                task_id TEXT NOT NULL,
                connection_epoch INTEGER NOT NULL,
                state TEXT NOT NULL,
                accepted_at_ms INTEGER NOT NULL,
                outcome TEXT
            );",
        )?;
        enforce_file_mode_0600(&path)?;
        let base = path.as_os_str().to_string_lossy().into_owned();
        enforce_file_mode_0600(Path::new(&format!("{base}-wal")))?;
        enforce_file_mode_0600(Path::new(&format!("{base}-shm")))?;
        Ok(Self {
            conn,
            _instance_lock: instance_lock,
        })
    }

    /// 原子检查或登记派发任务。仅在所有前置帧校验和模式检查通过后调用，避免非法帧污染账本。
    pub fn accept_or_dedup(
        &mut self,
        delivery_id: &str,
        task_id: &str,
        connection_epoch: u64,
        now_ms: u64,
    ) -> Result<PlazaDeliveryCheck, ClientError> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let existing: Option<String> = tx
            .query_row(
                "SELECT task_id FROM plaza_task_deliveries WHERE delivery_id = ?1",
                params![delivery_id],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(prev_task_id) = existing {
            tx.commit()?;
            return Ok(if prev_task_id == task_id {
                PlazaDeliveryCheck::DuplicateSameTask
            } else {
                PlazaDeliveryCheck::ConflictDifferentTask
            });
        }
        tx.execute(
            "INSERT INTO plaza_task_deliveries (delivery_id, task_id, connection_epoch, state, accepted_at_ms)
             VALUES (?1, ?2, ?3, 'accepted', ?4)",
            params![delivery_id, task_id, connection_epoch as i64, now_ms as i64],
        )?;
        tx.commit()?;
        Ok(PlazaDeliveryCheck::AcceptedNew)
    }

    /// 仅读取已有 `delivery_id` 的任务映射（不写库，用于只读校验）。
    pub fn lookup_task_id(&self, delivery_id: &str) -> Result<Option<String>, ClientError> {
        Ok(self
            .conn
            .query_row(
                "SELECT task_id FROM plaza_task_deliveries WHERE delivery_id = ?1",
                params![delivery_id],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// 记录任务执行终态（不影响去重保护，防止重启重跑）。
    pub fn mark_outcome(
        &mut self,
        delivery_id: &str,
        state: &str,
        outcome: &str,
    ) -> Result<(), ClientError> {
        self.conn.execute(
            "UPDATE plaza_task_deliveries SET state = ?2, outcome = ?3 WHERE delivery_id = ?1",
            params![delivery_id, state, outcome],
        )?;
        Ok(())
    }

    /// 返回当前已登记投递条数（供状态诊断与回归断言）。
    pub fn count(&self) -> Result<usize, ClientError> {
        let n: i64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM plaza_task_deliveries", [], |row| {
                    row.get(0)
                })?;
        Ok(n.max(0) as usize)
    }
}
