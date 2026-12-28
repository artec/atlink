//! 工作进程启动说明。只保存绝对项目路径和程序路径，不含令牌。

use super::WORKER_SPEC_FILE;
use crate::control::{ControlError, Result, ensure_runtime_dir};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", try_from = "DiskSpec")]
pub struct WorkerSpec {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub projects: Vec<super::ProjectGrant>,
    #[serde(default = "super::projects::timeout")]
    pub approval_timeout_secs: u64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub assistant_alias: String,
    #[serde(default)]
    pub project_id: String,
    #[serde(default)]
    pub project_dir: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub allow_loopback: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub instance_key: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub adapter_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DiskSpec {
    #[serde(default, deserialize_with = "explicit_projects")]
    projects: Option<Vec<super::ProjectGrant>>,
    #[serde(default = "super::projects::timeout")]
    approval_timeout_secs: u64,
    #[serde(default)]
    assistant_alias: String,
    #[serde(default)]
    project_id: String,
    #[serde(default)]
    project_dir: String,
    command: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    allow_loopback: bool,
    #[serde(default)]
    instance_key: String,
    #[serde(default)]
    adapter_id: String,
}

// 只有缺字段是旧格式；显式 null、空表和损坏的授权不能放宽到旧默认值。
fn explicit_projects<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<Option<Vec<super::ProjectGrant>>, D::Error> {
    Vec::<super::ProjectGrant>::deserialize(d).map(Some)
}

impl TryFrom<DiskSpec> for WorkerSpec {
    type Error = ControlError;
    fn try_from(d: DiskSpec) -> Result<Self> {
        if d.projects.as_ref().is_some_and(Vec::is_empty) {
            return Err(ControlError::new(
                "invalid_spec",
                "不能用空授权表恢复旧项目",
            ));
        }
        let mut spec = Self {
            projects: d.projects.unwrap_or_default(),
            approval_timeout_secs: d.approval_timeout_secs,
            assistant_alias: d.assistant_alias,
            project_id: d.project_id,
            project_dir: d.project_dir,
            command: d.command,
            args: d.args,
            allow_loopback: d.allow_loopback,
            instance_key: d.instance_key,
            adapter_id: d.adapter_id,
        };
        if spec.projects.is_empty() {
            spec.projects = spec.grants();
        }
        if spec.project_id.is_empty() && spec.project_dir.is_empty() {
            let primary = spec
                .projects
                .iter()
                .find(|g| g.is_default)
                .ok_or_else(|| ControlError::new("invalid_spec", "没有默认项目"))?;
            spec.project_id = primary.project_id.clone();
            spec.project_dir = primary.host_dir.clone();
        }
        spec.validate()?;
        Ok(spec)
    }
}

impl WorkerSpec {
    pub fn validate(&self) -> Result<()> {
        if self.project_id.trim().is_empty() || self.project_dir.trim().is_empty() {
            return Err(ControlError::new("invalid_spec", "缺少项目目录"));
        }
        if self.project_id.contains('=') {
            return Err(ControlError::new("invalid_spec", "项目标识不得包含等号"));
        }
        if self.command.trim().is_empty() {
            return Err(ControlError::new("invalid_spec", "缺少助手程序"));
        }
        if !Path::new(&self.project_dir).is_absolute() {
            return Err(ControlError::new("invalid_spec", "项目目录必须是绝对路径"));
        }
        if !self.instance_key.is_empty() {
            atlink_client::instance_dir(Path::new("."), &self.instance_key)
                .map_err(|e| ControlError::new("invalid_spec", e.to_string()))?;
        }
        self.validate_projects()
    }
}

pub fn spec_path(config_root: &Path) -> Result<PathBuf> {
    Ok(ensure_runtime_dir(config_root)?.join(WORKER_SPEC_FILE))
}

pub fn save_worker_spec(config_root: &Path, spec: &WorkerSpec) -> Result<()> {
    spec.validate()?;
    write_spec_file(&spec_path(config_root)?, spec)
}

pub fn load_worker_spec(config_root: &Path) -> Option<WorkerSpec> {
    read_spec_file(&config_root.join("runtime").join(WORKER_SPEC_FILE))
}

pub fn instance_worker_dir(config_root: &Path, instance_key: &str) -> Result<PathBuf> {
    atlink_client::instance_dir(config_root, instance_key)
        .map_err(|_| ControlError::new("invalid_instance", "助手实例无效"))?;
    let dir = ensure_runtime_dir(config_root)?
        .join("workers")
        .join(instance_key);
    atlink_client::ensure_secure_dir_0700(&dir)
        .map_err(|e| ControlError::new("worker_dir", e.to_string()))?;
    Ok(dir)
}

pub fn save_instance_spec(config_root: &Path, spec: &WorkerSpec) -> Result<()> {
    spec.validate()?;
    if spec.instance_key.is_empty() {
        return save_worker_spec(config_root, spec);
    }
    let path = instance_worker_dir(config_root, &spec.instance_key)?.join(WORKER_SPEC_FILE);
    write_spec_file(&path, spec)
}

pub fn load_instance_spec(config_root: &Path, instance_key: &str) -> Option<WorkerSpec> {
    if instance_key.is_empty() {
        return None;
    }
    scoped_spec(config_root, instance_key).ok().flatten()
}

fn scoped_spec(root: &Path, key: &str) -> Result<Option<WorkerSpec>> {
    let invalid = || ControlError::new("invalid_spec", "授权表损坏或与实例不匹配");
    let mut dir = root.join("runtime");
    if !key.is_empty() {
        atlink_client::instance_dir(root, key).map_err(|_| invalid())?;
        dir = dir.join("workers").join(key);
    }
    let bytes = match std::fs::read(dir.join(WORKER_SPEC_FILE)) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(invalid()),
    };
    let mut spec: WorkerSpec = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    if !spec.instance_key.is_empty() && spec.instance_key != key {
        return Err(invalid());
    }
    spec.instance_key = key.into();
    Ok(Some(spec))
}

/// 只有确实不存在实例配置时才兼容旧共享文件。主进程、工作进程及实时权限检查共用这个边界。
pub(super) fn resolved_spec(root: &Path, key: &str) -> Result<Option<WorkerSpec>> {
    let spec = scoped_spec(root, key)?;
    if key.is_empty() || spec.is_some() || super::assistants::instance_is_revoked(root, key) {
        return Ok(spec);
    }
    Ok(scoped_spec(root, "")?.map(|mut spec| {
        spec.instance_key = key.into();
        spec
    }))
}

/// 旧版单项目命令不能覆盖已有矩阵，也不能把只读项目静默改回可写。
pub(super) fn save_launch_spec(root: &Path, requested: &WorkerSpec) -> Result<()> {
    let mut next = requested.clone();
    if let Some(previous) = scoped_spec(root, &requested.instance_key)? {
        if previous.project_id == next.project_id && previous.project_dir == next.project_dir {
            next.projects = previous.grants();
        } else {
            let mut legacy = previous.clone();
            legacy.projects.clear();
            if previous.grants() != legacy.grants() {
                return Err(ControlError::new(
                    "matrix_required",
                    "请在管理页修改项目授权",
                ));
            }
            let dir = super::supervise::runner_dir(root, &requested.instance_key);
            next.approval_timeout_secs = previous.approval_timeout_secs;
            next.assistant_alias = previous.assistant_alias;
            return save_project_change(root, &dir, &next);
        }
        next.approval_timeout_secs = previous.approval_timeout_secs;
        next.assistant_alias = previous.assistant_alias;
    }
    save_instance_spec(root, &next)
}

// 库写锁持有期间先准备暂停记录。配置原子替换失败时事务自动回滚。
pub(super) fn save_project_change(root: &Path, dir: &Path, cfg: &WorkerSpec) -> Result<()> {
    let mut stored = false;
    let mut failure = None;
    crate::agent_jobs::revoke_unmapped_tasks(dir, cfg, || match save_instance_spec(root, cfg) {
        Ok(()) => {
            stored = true;
            true
        }
        Err(e) => {
            failure = Some(e);
            false
        }
    })
    .map_err(|_| {
        if stored {
            ControlError::new("jobs_busy", "授权已保存，任务暂停未确认，请重试")
        } else {
            ControlError::new("jobs_busy", "任务库忙，请重试")
        }
    })?;
    failure.map_or(Ok(()), Err)
}

pub fn discover_instance_keys(config_root: &Path) -> Vec<String> {
    let mut keys = Vec::new();
    collect_keys_from_instances_dir(config_root, &mut keys);
    collect_keys_from_worker_dirs(config_root, &mut keys);
    keys.sort();
    keys.dedup();
    keys
}

fn collect_keys_from_instances_dir(config_root: &Path, keys: &mut Vec<String>) {
    let dir = atlink_client::instances_dir(config_root);
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let key = entry.file_name().to_string_lossy().into_owned();
        if atlink_client::instance_dir(config_root, &key).is_ok() {
            keys.push(key);
        }
    }
}

fn collect_keys_from_worker_dirs(config_root: &Path, keys: &mut Vec<String>) {
    let dir = config_root.join("runtime").join("workers");
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let key = entry.file_name().to_string_lossy().into_owned();
        if atlink_client::instance_dir(config_root, &key).is_ok() {
            keys.push(key);
        }
    }
}

fn write_spec_file(path: &Path, spec: &WorkerSpec) -> Result<()> {
    let mut spec = spec.clone();
    spec.projects = spec.grants();
    let bytes = serde_json::to_vec_pretty(&spec)
        .map_err(|e| ControlError::new("spec_encode", e.to_string()))?;
    atlink_client::atomic_write_0600(path, &bytes)
        .map_err(|e| ControlError::new("spec_write", e.to_string()))
}

fn read_spec_file(path: &Path) -> Option<WorkerSpec> {
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}
