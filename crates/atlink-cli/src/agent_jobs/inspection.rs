//! 与调度器共用相同的 owner、目录和项目 ID。只读面板不能创建新的任务库。
use super::*;
use crate::service::{ProjectGrant, WorkerSpec, current_spec};
use rusqlite::OpenFlags;

fn matches_grant(g: &ProjectGrant, t: &Task) -> bool {
    g.project_id == t.d.project_id && canonical(&g.host_dir).is_ok_and(|p| p == t.root)
}

fn stored(dir: &Path) -> bool {
    let mut file = config_root_of(dir).join("runtime");
    if let Some(key) = instance_key_of(dir) {
        file = file.join("workers").join(key)
    }
    file.join(crate::service::WORKER_SPEC_FILE).exists()
}

pub(super) fn current_task(dir: &Path, t: &Task) -> bool {
    match current_spec(dir) {
        Some(spec) => spec.grants().iter().any(|g| matches_grant(g, t)),
        None => !stored(dir),
    }
}

pub(super) fn current_attachment(dir: &Path, root: &str) -> bool {
    match current_spec(dir) {
        Some(spec) => spec
            .grants()
            .iter()
            .any(|g| g.allow_attachments && canonical(&g.host_dir).is_ok_and(|p| p == root)),
        None => !stored(dir),
    }
}

fn db_path(dir: &Path, cfg: &WorkerSpec) -> Option<PathBuf> {
    let path = dir.join(crate::registry::task_hooks(&cfg.adapter_id)?.jobs_db);
    path.is_file().then_some(path)
}

pub(crate) fn revoke_unmapped_tasks(
    dir: &Path,
    cfg: &WorkerSpec,
    persist: impl FnOnce() -> bool,
) -> Result<()> {
    let Some(path) = db_path(dir, cfg) else {
        persist();
        return Ok(());
    };
    let mut db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    let owner = Scope::new(dir, &BoundIdentity::load_from_dir(dir)?)?.key;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    for mut t in load(&tx, &owner)? {
        if t.phase == "enabled" && !cfg.grants().iter().any(|g| matches_grant(g, &t)) {
            t.pause();
            t.revision += 1;
            save(&tx, &owner, &t)?;
        }
    }
    if persist() {
        tx.commit()?;
    }
    Ok(())
}

pub(crate) fn drafts(dir: &Path, cfg: &WorkerSpec) -> Result<usize> {
    let Some(path) = db_path(dir, cfg) else {
        return Ok(0);
    };
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.busy_timeout(std::time::Duration::from_millis(20))?;
    let owner = Scope::new(dir, &BoundIdentity::load_from_dir(dir)?)?.key;
    let grants = cfg.grants();
    Ok(load(&db, &owner)?
        .iter()
        .filter(|t| t.phase == "draft" && grants.iter().any(|g| matches_grant(g, t)))
        .count())
}

pub(super) fn task_row(db: &Connection, owner: &str, t: &Task) -> Result<Value> {
    let mut st =
        db.prepare("SELECT data FROM reports WHERE owner=? ORDER BY rowid DESC LIMIT 64")?;
    let mut logs = vec![];
    for row in st.query_map([owner], |r| r.get::<_, String>(0))? {
        let p: ActivityPublishPayload = serde_json::from_str(&row?)?;
        if p.schedule_id == t.id && p.project_id == t.d.project_id {
            logs.push(json!({"time":p.occurred_at_ms,"kind":p.kind,"summary":p.summary}));
            if logs.len() == 3 {
                break;
            }
        }
    }
    Ok(
        json!({"id":t.id,"revision":t.revision,"title":t.d.title,"instruction":t.d.instruction,
        "time":t.d.time,"previous":t.d.previous_day,"phase":t.phase,"remaining":t.limit()-t.used,
        "projectId":t.d.project_id,"nextAtMs":t.next,"run":t.run,"logs":logs}),
    )
}
