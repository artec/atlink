//! 隔离目录持久化快照与差异。只记录相对路径和指纹。

use crate::fixtures::evidence::{PersistenceDiff, PersistenceSnapshot};
use std::collections::hash_map::DefaultHasher;
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::Path;

/// 遍历隔离根目录，生成相对路径指纹。跳过无法读取的文件。
pub fn snapshot_persistence(root: &Path) -> PersistenceSnapshot {
    let mut files = std::collections::BTreeMap::new();
    walk(root, root, &mut files);
    PersistenceSnapshot { files }
}

/// 比较两次快照，得到新增、删除与内容变化的相对路径。
pub fn diff_persistence(
    before: &PersistenceSnapshot,
    after: &PersistenceSnapshot,
) -> PersistenceDiff {
    let mut diff = PersistenceDiff::default();
    for (path, fingerprint) in &after.files {
        match before.files.get(path) {
            None => diff.added_rel_paths.push(path.clone()),
            Some(old) if old != fingerprint => diff.changed_rel_paths.push(path.clone()),
            Some(_) => {}
        }
    }
    for path in before.files.keys() {
        if !after.files.contains_key(path) {
            diff.removed_rel_paths.push(path.clone());
        }
    }
    diff
}

fn walk(root: &Path, current: &Path, files: &mut std::collections::BTreeMap<String, String>) {
    let Ok(entries) = fs::read_dir(current) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            walk(root, &path, files);
            continue;
        }
        if let Some(rel) = relative_slash(root, &path) {
            files.insert(rel, fingerprint(&path));
        }
    }
}

fn relative_slash(root: &Path, path: &Path) -> Option<String> {
    path.strip_prefix(root)
        .ok()
        .map(|p| p.to_string_lossy().replace('\\', "/"))
}

fn fingerprint(path: &Path) -> String {
    let bytes = fs::read(path).unwrap_or_default();
    let mut hasher = DefaultHasher::new();
    bytes.hash(&mut hasher);
    format!("{}:{}", bytes.len(), hasher.finish())
}
