//! 本机面板只提交候选答案，最终仍由连接线程的单飞槽位判决。
use crate::control::{ControlError, Result};
use atlink_client::LocalPermissionCommand;
use atlink_core::{LocalDecisionSource, PermissionOption, PermissionOptionKind};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver},
    },
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const PENDING: &str = "pending-permission.json";
const ANSWER: &str = "permission-answer.json";

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Pending {
    perm_request_id: String,
    summary: String,
    #[serde(default)]
    preview: Option<atlink_core::wire::PermissionPreview>,
    options: Vec<PermissionOption>,
    expires_at_ms: u64,
}

fn read(dir: &Path) -> Option<Pending> {
    let mut pending: Pending =
        serde_json::from_slice(&std::fs::read(dir.join(PENDING)).ok()?).ok()?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_millis();
    if u128::from(pending.expires_at_ms) <= now {
        return None;
    }
    pending.options.retain(|o| {
        matches!(
            o.kind,
            PermissionOptionKind::AllowOnce | PermissionOptionKind::RejectOnce
        ) && !atlink_core::is_forbidden_allow_always(&o.option_id, Some(&o.kind))
    });
    Some(pending)
}

pub(super) fn snapshot(dir: &Path) -> Value {
    json!(read(dir))
}

fn command(dir: &Path, payload: &Value) -> Option<LocalPermissionCommand> {
    let pending = read(dir)?;
    if payload["permRequestId"] != pending.perm_request_id {
        return None;
    }
    let option = pending
        .options
        .iter()
        .find(|o| payload["optionId"] == o.option_id)?;
    Some(LocalPermissionCommand {
        perm_request_id: pending.perm_request_id,
        option_id: option.option_id.clone(),
        source: LocalDecisionSource::LocalWorkbench,
    })
}

pub(super) fn answer(dir: &Path, payload: &Value) -> Result<()> {
    let error = || ControlError::new("approval_expired", "该审批已结束或选项无效");
    let cmd = command(dir, payload).ok_or_else(error)?;
    let path = dir.join(ANSWER);
    // 同目录已同步的临时文件以硬链接原子占位，读取方不会看见半写 JSON。
    let tmp = dir.join(format!(
        ".answer-{}",
        atlink_client::generate_random_hex_id(16).map_err(|_| error())?
    ));
    let value = json!({"permRequestId":cmd.perm_request_id,"optionId":cmd.option_id});
    atlink_client::atomic_write_0600(&tmp, value.to_string().as_bytes()).map_err(|_| error())?;
    let result = std::fs::hard_link(&tmp, path).map_err(|_| error());
    let _ = std::fs::remove_file(tmp);
    result
}

pub(super) fn watch(
    dir: PathBuf,
    spec: super::WorkerSpec,
    reload: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
) -> Receiver<LocalPermissionCommand> {
    let (tx, rx) = mpsc::channel();
    let path = dir.join(ANSWER);
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(dir.join(PENDING));
    thread::spawn(move || {
        while !stop.load(Ordering::Acquire) {
            if let Ok(bytes) = std::fs::read(&path) {
                let _ = std::fs::remove_file(&path);
                if let Ok(value) = serde_json::from_slice(&bytes)
                    && let Some(cmd) = command(&dir, &value)
                    && tx.send(cmd).is_err()
                {
                    break;
                }
            }
            if super::current_spec(&dir).is_some_and(|current| current != spec) {
                reload.store(true, Ordering::Release);
            }
            thread::sleep(Duration::from_millis(125));
        }
    });
    rx
}

#[test]
fn answers_require_live_matching_single_use_choice() {
    let root = crate::control::test_support::short_temp_root("answer");
    std::fs::create_dir_all(&root).unwrap();
    let mut pending = json!({"permRequestId":"p","summary":"查看摘要","expiresAtMs":u64::MAX,
        "options":[{"name":"单次","optionId":"a","kind":"allow_once"},
        {"name":"永久","optionId":"allow_always","kind":"allow_always"}]});
    let write = |v: &Value| std::fs::write(root.join(PENDING), v.to_string()).unwrap();
    write(&pending);
    assert_eq!(snapshot(&root)["options"].as_array().unwrap().len(), 1);
    let request = json!({"permRequestId":"p","optionId":"a"});
    assert!(
        answer(
            &root,
            &json!({"permRequestId":"p","optionId":"allow_always"})
        )
        .is_err()
    );
    assert!(answer(&root, &json!({"permRequestId":"q","optionId":"a"})).is_err());
    let wins = thread::scope(|scope| {
        let jobs = (0..8)
            .map(|_| scope.spawn(|| answer(&root, &request).is_ok()))
            .collect::<Vec<_>>();
        jobs.into_iter()
            .map(|j| j.join().unwrap())
            .filter(|won| *won)
            .count()
    });
    assert_eq!(wins, 1);
    assert!(answer(&root, &request).is_err());
    std::fs::remove_file(root.join(ANSWER)).unwrap();
    pending["expiresAtMs"] = json!(0);
    write(&pending);
    assert!(answer(&root, &request).is_err());
    std::fs::remove_dir_all(root).unwrap();
}
