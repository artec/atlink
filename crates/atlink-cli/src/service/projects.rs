//! 授权表按实例保存。旧字段始终镜像默认项目，旧版本回退仍能打开默认目录。
use super::WorkerSpec;
use crate::control::{ControlError, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProjectGrant {
    pub project_id: String,
    pub alias: String,
    pub host_dir: String,
    pub access_mode: String,
    #[serde(default)]
    pub allow_attachments: bool,
    #[serde(default)]
    pub allow_artifacts: bool,
    #[serde(default)]
    pub allow_remote_memory: bool,
    #[serde(default)]
    pub allow_remote_skills: bool,
    #[serde(default)]
    pub allow_user_skills: bool,
    #[serde(default = "strict")]
    pub detail_preview: String,
    #[serde(default)]
    pub is_default: bool,
}

fn strict() -> String {
    "strict_summary".into()
}
pub(super) fn timeout() -> u64 {
    180
}

pub(crate) fn valid_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    !name.trim().is_empty()
        && name.chars().count() <= 64
        && !name.contains(|c: char| {
            c.is_control()
                || matches!(c, '/'|'\\'|'='|'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}')
        })
        && !["bearer ", "sk-", "$home", "%userprofile%"]
            .iter()
            .any(|key| lower.contains(key))
}

fn invalid() -> ControlError {
    ControlError::new("invalid_spec", "项目标识、授权目录或权限设置不合法")
}

impl WorkerSpec {
    pub fn grants(&self) -> Vec<ProjectGrant> {
        if !self.projects.is_empty() {
            return self.projects.clone();
        }
        vec![ProjectGrant {
            project_id: self.project_id.clone(),
            alias: self.project_id.clone(),
            host_dir: self.project_dir.clone(),
            access_mode: "ask".into(),
            allow_attachments: true,
            allow_artifacts: false,
            allow_remote_memory: false,
            allow_remote_skills: false,
            allow_user_skills: false,
            detail_preview: strict(),
            is_default: true,
        }]
    }

    pub(super) fn validate_projects(&self) -> Result<()> {
        if !(60..=600).contains(&self.approval_timeout_secs)
            || (!self.assistant_alias.is_empty() && !valid_name(&self.assistant_alias))
            || self.projects.len() > 32
        {
            return Err(invalid());
        }
        let grants = self.grants();
        let mut ids = BTreeSet::new();
        let mut roots = Vec::<PathBuf>::new();
        if grants.iter().filter(|g| g.is_default).count() != 1 {
            return Err(invalid());
        }
        for g in grants {
            let path = PathBuf::from(&g.host_dir);
            if !valid_name(&g.alias)
                || !path.is_absolute()
                || atlink_core::validate_project_id(&g.project_id).is_err()
                || !ids.insert(g.project_id.clone())
                || !matches!(g.access_mode.as_str(), "ask" | "readonly")
                || (g.access_mode == "readonly" && g.allow_artifacts)
                || (g.allow_user_skills && !g.allow_remote_skills)
                || !matches!(g.detail_preview.as_str(), "strict_summary" | "safe_summary")
                || (g.is_default
                    && (g.project_id != self.project_id || g.host_dir != self.project_dir))
            {
                return Err(invalid());
            }
            let path = match path.canonicalize() {
                Ok(real) => real,
                Err(_) if self.projects.len() <= 1 => path,
                Err(_) => return Err(invalid()),
            };
            if roots
                .iter()
                .any(|r| path.starts_with(r) || r.starts_with(&path))
            {
                return Err(invalid());
            }
            roots.push(path);
        }
        Ok(())
    }

    pub(super) fn replace_projects(
        &mut self,
        mut grants: Vec<ProjectGrant>,
        timeout: u64,
    ) -> Result<()> {
        for g in &mut grants {
            if !Path::new(&g.host_dir).is_absolute() || !Path::new(&g.host_dir).is_dir() {
                return Err(invalid());
            }
            let path = std::fs::canonicalize(&g.host_dir).map_err(|_| invalid())?;
            let path = path.to_str().ok_or_else(invalid)?;
            #[cfg(windows)]
            let path = path.strip_prefix(r"\\?\").unwrap_or(path);
            g.host_dir = path.to_owned();
            if self.grants().iter().any(|p| {
                p.project_id == g.project_id
                    && std::fs::canonicalize(&p.host_dir).ok() != std::fs::canonicalize(path).ok()
            }) {
                return Err(ControlError::new(
                    "project_id_reused",
                    "不能将已有标识改指另一目录",
                ));
            }
        }
        let primary = grants.iter().find(|g| g.is_default).ok_or_else(invalid)?;
        self.project_id = primary.project_id.clone();
        self.project_dir = primary.host_dir.clone();
        self.projects = grants;
        self.approval_timeout_secs = timeout;
        self.validate()
    }
}

/// 热更新期间读权威快照，不能拿共享配置覆盖已撤销的实例。
pub fn current_spec(runner_dir: &Path) -> Option<WorkerSpec> {
    if let Some(parent) = runner_dir.parent()
        && parent.file_name().and_then(|n| n.to_str()) == Some(atlink_client::INSTANCES_DIR_NAME)
    {
        let key = runner_dir.file_name()?.to_str()?;
        if !atlink_client::instance_may_accept_work(parent.parent()?, key) {
            return None;
        }
        return super::spec::resolved_spec(parent.parent()?, key)
            .ok()
            .flatten();
    }
    super::spec::resolved_spec(runner_dir, "").ok().flatten()
}
