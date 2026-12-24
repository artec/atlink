//! 按实例解析任务库路径。优先 `instances/<instanceKey>/`，未迁移的单助手仍用配置根。
use super::*;
use atlink_client::{instance_dir, instances_dir};
use std::fs::{File, OpenOptions};

pub(super) const SCHEDULER_LOCK: &str = "jobs.scheduler.lock";

pub(super) fn instance_key_of(dir: &Path) -> Option<String> {
    let parent = dir.parent()?;
    if parent.file_name()?.to_str()? != "instances" {
        return None;
    }
    dir.file_name()?.to_str().map(str::to_owned)
}

pub(super) fn config_root_of(dir: &Path) -> PathBuf {
    if instance_key_of(dir).is_some() {
        dir.parent()
            .and_then(Path::parent)
            .unwrap_or(dir)
            .to_path_buf()
    } else {
        dir.to_path_buf()
    }
}

pub(super) fn list_instance_keys(root: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(instances_dir(root)) else {
        return Vec::new();
    };
    let mut keys = entries
        .flatten()
        .filter_map(|e| e.file_name().to_str().map(str::to_owned))
        .filter(|k| instance_dir(root, k).is_ok_and(|d| d.is_dir()))
        .collect::<Vec<_>>();
    keys.sort();
    keys
}

fn list_active_instance_keys(root: &Path) -> Vec<String> {
    list_instance_keys(root)
        .into_iter()
        .filter(|k| {
            !atlink_client::InstanceEnablement::load(root, k)
                .ok()
                .is_some_and(|row| row.revoked)
        })
        .collect()
}

pub(crate) fn resolve_job_dir(root: &Path, instance_key: Option<&str>) -> Result<PathBuf> {
    if instance_key_of(root).is_some() {
        return Ok(root.to_path_buf());
    }
    if let Some(key) = instance_key.filter(|k| !k.is_empty()) {
        let dir = instance_dir(root, key).map_err(|_| error())?;
        if dir.is_dir() {
            return Ok(dir);
        }
        return Err(error());
    }
    let active = list_active_instance_keys(root);
    match active.as_slice() {
        [only] => instance_dir(root, only).map_err(|_| error()),
        [] => match list_instance_keys(root).as_slice() {
            [] => Ok(root.to_path_buf()),
            [only] => instance_dir(root, only).map_err(|_| error()),
            _ => Err(error()),
        },
        _ => Err(error()),
    }
}

pub(super) fn instance_blocked(dir: &Path) -> bool {
    let root = config_root_of(dir);
    if service_paused_all(&root) {
        return true;
    }
    let Some(key) = instance_key_of(dir) else {
        return false;
    };
    instance_paused(&root, &key) || !atlink_client::instance_may_accept_work(&root, &key)
}

fn service_paused_all(root: &Path) -> bool {
    let Ok(bytes) = std::fs::read(root.join("service.json")) else {
        return false;
    };
    serde_json::from_slice::<Value>(&bytes)
        .ok()
        .and_then(|v| v.get("paused").and_then(Value::as_bool))
        .unwrap_or(false)
}

fn instance_paused(root: &Path, key: &str) -> bool {
    let Ok(bytes) = std::fs::read(root.join("runtime").join("instance-pause.json")) else {
        return false;
    };
    serde_json::from_slice::<Value>(&bytes)
        .ok()
        .and_then(|v| v.get("pausedKeys").cloned())
        .and_then(|v| serde_json::from_value::<Vec<String>>(v).ok())
        .is_some_and(|keys| keys.iter().any(|k| k == key))
}

pub(super) fn acquire_scheduler_lock(dir: &Path) -> Result<File> {
    atlink_client::ensure_secure_dir_0700(dir)?;
    let path = dir.join(SCHEDULER_LOCK);
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&path)
        .map_err(|_| error())?;
    try_lock_exclusive(&file)?;
    atlink_client::storage::enforce_file_mode_0600(&path)?;
    Ok(file)
}

#[cfg(unix)]
fn try_lock_exclusive(file: &File) -> Result<()> {
    use std::os::unix::io::AsRawFd;
    const LOCK_EX: i32 = 2;
    const LOCK_NB: i32 = 4;
    unsafe extern "C" {
        fn flock(fd: i32, operation: i32) -> i32;
    }
    if unsafe { flock(file.as_raw_fd(), LOCK_EX | LOCK_NB) } == 0 {
        Ok(())
    } else {
        Err(error())
    }
}

#[cfg(windows)]
fn try_lock_exclusive(file: &File) -> Result<()> {
    crate::platform::windows::lock_file_exclusive(file).map_err(|_| error())
}

#[cfg(not(any(unix, windows)))]
fn try_lock_exclusive(_file: &File) -> Result<()> {
    Err(error())
}

pub(super) fn take_cli_flags(
    mut dir: PathBuf,
    args: &[String],
) -> std::result::Result<(PathBuf, Option<String>, Vec<String>), String> {
    let mut instance = None;
    let mut rest = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--state-dir" => {
                dir = args
                    .get(i + 1)
                    .ok_or_else(|| "参数 --state-dir 缺少取值".to_string())?
                    .into();
                i += 2;
            }
            "--instance-key" => {
                instance = Some(
                    args.get(i + 1)
                        .ok_or_else(|| "参数 --instance-key 缺少取值".to_string())?
                        .clone(),
                );
                i += 2;
            }
            other => {
                rest.push(other.to_string());
                i += 1;
            }
        }
    }
    Ok((dir, instance, rest))
}

#[cfg(test)]
mod tests {
    use super::resolve_job_dir;
    use atlink_client::{InstanceEnablement, ensure_secure_dir_0700, instance_dir};

    #[test]
    fn resolve_job_dir_skips_revoked_instance_when_single_active_exists() {
        let root = std::env::temp_dir().join(format!(
            "atlink-jobs-store-{}-{}",
            std::process::id(),
            atlink_client::generate_random_hex_id(4).unwrap()
        ));
        let _ = std::fs::remove_dir_all(&root);
        ensure_secure_dir_0700(&root).unwrap();
        let rev_dir = instance_dir(&root, "inst-rev-0001").unwrap();
        let live_dir = instance_dir(&root, "inst-live-0002").unwrap();
        ensure_secure_dir_0700(&rev_dir).unwrap();
        ensure_secure_dir_0700(&live_dir).unwrap();
        InstanceEnablement {
            instance_key: "inst-rev-0001".into(),
            agent_id: "ag-rev".into(),
            enabled: false,
            revoked: true,
        }
        .save(&root)
        .unwrap();
        InstanceEnablement {
            instance_key: "inst-live-0002".into(),
            agent_id: "ag-live".into(),
            enabled: true,
            revoked: false,
        }
        .save(&root)
        .unwrap();
        assert_eq!(resolve_job_dir(&root, None).unwrap(), live_dir);
        let _ = std::fs::remove_dir_all(&root);
    }
}
