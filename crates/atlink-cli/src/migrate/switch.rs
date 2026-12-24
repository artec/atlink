//! 切换布局：实例目录成为唯一写者，根目录已知文件退到 recovery。

use super::error::{MigrateError, Result};
use super::inventory::list_movable_files;
use super::journal::{MigrateJournal, backup_dir, legacy_dir, stage_dir};
use super::sqlite::snapshot_ledger;
use atlink_client::{
    BoundIdentity, IDENTITY_FILE_NAME, InstanceEnablement, LEDGER_FILE_NAME, instance_dir,
};
use std::fs;
use std::path::Path;

pub fn switch_layout(
    config_root: &Path,
    journal: &MigrateJournal,
    fault: super::apply::FaultInject,
) -> Result<()> {
    let dest = instance_path(config_root, journal)?;
    refuse_other_instance_identity(config_root, &dest)?;
    let stage = stage_dir(config_root, &journal.instance_key)?;
    if stage.join(LEDGER_FILE_NAME).is_file() {
        refuse_overwrite_if_new_writes(config_root, journal)?;
    }
    atlink_client::ensure_secure_dir_0700(&dest)
        .map_err(|e| MigrateError::new("instance", e.to_string()))?;
    move_dir_contents(&stage, &dest)?;
    if fault == super::apply::FaultInject::AfterContentsMoved {
        return Err(MigrateError::new(
            "interrupted",
            "迁移在放入实例目录后被中断",
        ));
    }
    write_enablement(config_root, journal)?;
    retire_root_known(config_root)?;
    if fault == super::apply::FaultInject::AfterRootRetired {
        return Err(MigrateError::new("interrupted", "迁移在移走根目录后被中断"));
    }
    write_single_instance_config(config_root, journal)?;
    copy_worker_spec(config_root, journal)?;
    Ok(())
}

fn instance_path(config_root: &Path, journal: &MigrateJournal) -> Result<std::path::PathBuf> {
    instance_dir(config_root, &journal.instance_key)
        .map_err(|e| MigrateError::new("instance", e.to_string()))
}

fn refuse_other_instance_identity(config_root: &Path, dest: &Path) -> Result<()> {
    let instances = atlink_client::instances_dir(config_root);
    if !instances.is_dir() {
        return Ok(());
    }
    for entry in fs::read_dir(&instances)? {
        let path = entry?.path();
        if path != dest && path.join(IDENTITY_FILE_NAME).is_file() {
            return Err(MigrateError::new(
                "multi_copy",
                "已有其他实例身份，拒绝复制根 identity.json",
            ));
        }
    }
    Ok(())
}

pub fn refuse_overwrite_if_new_writes(config_root: &Path, journal: &MigrateJournal) -> Result<()> {
    let Ok(dest) = instance_path(config_root, journal) else {
        return Ok(());
    };
    let live = dest.join(LEDGER_FILE_NAME);
    if !live.is_file() {
        return Ok(());
    }
    let now = snapshot_ledger(&live)?;
    let Some(before) = &journal.snapshot else {
        return Ok(());
    };
    if now.last_acked_seq > before.last_acked_seq || now.digest != before.digest {
        return Err(MigrateError::new(
            "ledger_advanced",
            "新账本已有写入，禁止用旧快照覆盖",
        ));
    }
    Ok(())
}

fn move_dir_contents(src: &Path, dst: &Path) -> Result<()> {
    if !src.is_dir() {
        return Ok(());
    }
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let target = dst.join(entry.file_name());
        if target.exists() {
            continue;
        }
        fs::rename(entry.path(), target)?;
    }
    Ok(())
}

fn write_enablement(config_root: &Path, journal: &MigrateJournal) -> Result<()> {
    let dir = instance_path(config_root, journal)?;
    let identity = BoundIdentity::load_from_dir(&dir)
        .map_err(|e| MigrateError::new("identity", e.to_string()))?;
    let enabled = identity
        .agent_token
        .as_ref()
        .is_some_and(|tok| !tok.is_empty());
    InstanceEnablement {
        instance_key: journal.instance_key.clone(),
        agent_id: journal.agent_id.clone(),
        enabled,
        revoked: !enabled,
    }
    .save(config_root)
    .map_err(|e| MigrateError::new("enablement", e.to_string()))
}

fn retire_root_known(config_root: &Path) -> Result<()> {
    let legacy = legacy_dir(config_root)?;
    for path in list_movable_files(config_root)? {
        let Some(name) = path.file_name() else {
            continue;
        };
        let target = legacy.join(name);
        if target.is_dir() {
            fs::remove_dir_all(&target)?;
        } else if target.exists() {
            fs::remove_file(&target)?;
        }
        fs::rename(&path, target)?;
    }
    Ok(())
}

fn write_single_instance_config(config_root: &Path, journal: &MigrateJournal) -> Result<()> {
    let store = crate::control::ConfigStore::open(config_root)
        .map_err(|e| MigrateError::new("config", e.to_string()))?;
    let mut cfg = store
        .load_or_default()
        .map_err(|e| MigrateError::new("config", e.to_string()))?;
    if cfg
        .instances
        .iter()
        .any(|item| item.instance_key != journal.instance_key)
    {
        return Err(MigrateError::new(
            "multi_copy",
            "配置中已有其他实例，拒绝复制根身份",
        ));
    }
    cfg.instances = vec![crate::control::config::InstanceConfig {
        instance_key: journal.instance_key.clone(),
        adapter_id: journal.adapter_id.clone(),
        enabled: true,
    }];
    store
        .save_atomic(&cfg)
        .map_err(|e| MigrateError::new("config", e.to_string()))
}

fn copy_worker_spec(config_root: &Path, journal: &MigrateJournal) -> Result<()> {
    let src = config_root.join("runtime").join("worker-spec.json");
    if !src.is_file() {
        return Ok(());
    }
    let dir = config_root
        .join("runtime")
        .join("workers")
        .join(&journal.instance_key);
    atlink_client::ensure_secure_dir_0700(&dir)
        .map_err(|e| MigrateError::new("spec", e.to_string()))?;
    fs::copy(&src, dir.join("worker-spec.json"))?;
    atlink_client::storage::enforce_file_mode_0600(&dir.join("worker-spec.json"))
        .map_err(|e| MigrateError::new("spec", e.to_string()))
}

pub fn keep_revoked_token_cleared(config_root: &Path, journal: &MigrateJournal) -> Result<()> {
    let dir = instance_path(config_root, journal)?;
    let live = BoundIdentity::load_from_dir(&dir)
        .map_err(|e| MigrateError::new("identity", e.to_string()))?;
    if live.agent_token.as_ref().is_some_and(|tok| !tok.is_empty()) {
        return Ok(());
    }
    let backup_root = backup_dir(config_root)?;
    if backup_root.join(IDENTITY_FILE_NAME).is_file() {
        live.save_to_dir(&dir)
            .map_err(|e| MigrateError::new("identity", e.to_string()))?;
    }
    Ok(())
}

pub fn restore_original(config_root: &Path, journal: &MigrateJournal) -> Result<()> {
    if journal.stage.is_irreversible() {
        return Err(MigrateError::new(
            "irreversible",
            "切换后不能用旧目录覆盖新布局",
        ));
    }
    let stage_root = config_root.join("recovery").join(super::journal::STAGE_DIR);
    if stage_root.exists() {
        fs::remove_dir_all(&stage_root)?;
    }
    remove_unswitched_instance(config_root, journal)
}

fn remove_unswitched_instance(config_root: &Path, journal: &MigrateJournal) -> Result<()> {
    let Ok(dest) = instance_path(config_root, journal) else {
        return Ok(());
    };
    if dest.exists() && config_root.join(IDENTITY_FILE_NAME).is_file() {
        fs::remove_dir_all(dest)?;
    }
    Ok(())
}

pub fn finish_message() -> String {
    "已迁入单个实例，继续单助手使用。未升级设备登记。".into()
}
