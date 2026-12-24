//! 只读盘点旧目录。未知文件原样保留，不得当成可执行授权。

use super::error::{MigrateError, Result};
use crate::registry::{display_order, task_hooks};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Inventory {
    pub known: Vec<String>,
    pub unknown: Vec<String>,
    pub adapters_with_files: Vec<String>,
    pub has_identity: bool,
    pub has_ledger: bool,
    pub has_wal: bool,
    pub already_migrated: bool,
}

pub fn known_legacy_names() -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    names.insert("identity.json".into());
    names.insert("ledger.sqlite".into());
    names.insert("ledger.sqlite-wal".into());
    names.insert("ledger.sqlite-shm".into());
    names.insert("attachments".into());
    for id in display_order() {
        let Some(hooks) = task_hooks(id) else {
            continue;
        };
        insert_sqlite_family(&mut names, hooks.jobs_db);
        if !hooks.history_file.is_empty() {
            insert_sqlite_family(&mut names, hooks.history_file);
        }
    }
    names
}

fn insert_sqlite_family(names: &mut BTreeSet<String>, db: &str) {
    names.insert(db.to_string());
    names.insert(format!("{db}-wal"));
    names.insert(format!("{db}-shm"));
}

pub fn scan_inventory(config_root: &Path) -> Result<Inventory> {
    let known_names = known_legacy_names();
    let mut known = Vec::new();
    let mut unknown = Vec::new();
    let mut adapters = BTreeSet::new();
    if config_root.is_dir() {
        classify_root_entries(config_root, &known_names, &mut known, &mut unknown)?;
        adapters = adapters_present(config_root);
    }
    let instances = config_root.join("instances");
    let already = !config_root.join("identity.json").is_file()
        && instances.is_dir()
        && instance_has_identity(&instances);
    Ok(Inventory {
        has_identity: config_root.join("identity.json").is_file(),
        has_ledger: config_root.join("ledger.sqlite").is_file(),
        has_wal: config_root.join("ledger.sqlite-wal").is_file(),
        known,
        unknown,
        adapters_with_files: adapters.into_iter().collect(),
        already_migrated: already,
    })
}

fn classify_root_entries(
    config_root: &Path,
    known_names: &BTreeSet<String>,
    known: &mut Vec<String>,
    unknown: &mut Vec<String>,
) -> Result<()> {
    let skip = [
        "instances",
        "device",
        "recovery",
        "runtime",
        "service.json",
        "ledger.lock",
    ];
    for entry in fs::read_dir(config_root)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if skip.contains(&name.as_str()) {
            continue;
        }
        if known_names.contains(&name) {
            known.push(name);
        } else {
            unknown.push(name);
        }
    }
    known.sort();
    unknown.sort();
    Ok(())
}

fn adapters_present(config_root: &Path) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    for id in display_order() {
        let Some(hooks) = task_hooks(id) else {
            continue;
        };
        if config_root.join(hooks.jobs_db).is_file()
            || (!hooks.history_file.is_empty() && config_root.join(hooks.history_file).is_file())
        {
            found.insert(id.to_string());
        }
    }
    found
}

fn instance_has_identity(instances: &Path) -> bool {
    let Ok(entries) = fs::read_dir(instances) else {
        return false;
    };
    entries.flatten().any(|entry| {
        entry.path().join("identity.json").is_file() && entry.path().join("ledger.sqlite").is_file()
    })
}

pub fn reject_symlink(path: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Err(MigrateError::new(
            "symlink",
            format!("拒绝迁移符号链接：{}", path.display()),
        ));
    }
    Ok(())
}

pub fn list_movable_files(config_root: &Path) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for name in known_legacy_names() {
        let path = config_root.join(&name);
        if path.exists() {
            reject_symlink(&path)?;
            out.push(path);
        }
    }
    out.sort();
    Ok(out)
}

pub fn dir_bytes(path: &Path) -> u64 {
    let mut total = 0u64;
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    if meta.is_file() {
        return meta.len();
    }
    if !meta.is_dir() {
        return 0;
    }
    let Ok(entries) = fs::read_dir(path) else {
        return 0;
    };
    for entry in entries.flatten() {
        total = total.saturating_add(dir_bytes(&entry.path()));
    }
    total
}

#[cfg(test)]
mod tests {
    use super::scan_inventory;

    #[test]
    fn migrated_layout_without_root_identity_is_already_migrated() {
        let root = std::env::temp_dir().join(format!(
            "atlink-inv-{}-{}",
            std::process::id(),
            atlink_client::generate_random_hex_id(4).unwrap()
        ));
        let inst = root.join("instances").join("inst-key-0002");
        std::fs::create_dir_all(&inst).unwrap();
        std::fs::write(inst.join("identity.json"), b"{}").unwrap();
        std::fs::write(inst.join("ledger.sqlite"), b"").unwrap();
        let clean = scan_inventory(&root).unwrap();
        assert!(clean.already_migrated);
        std::fs::write(
            root.join("identity.json"),
            b"{\"agentToken\":\"tok-secret\"}",
        )
        .unwrap();
        let leftover = scan_inventory(&root).unwrap();
        assert!(!leftover.already_migrated);
        let _ = std::fs::remove_dir_all(&root);
    }
}
