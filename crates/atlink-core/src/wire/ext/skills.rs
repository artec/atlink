//! 技能库可选控制面。独立协商 `cn.at/skills`。
//! 审阅摘要只承诺「看过的内容」，确认时必须整份重算。保存不等于启用。

use super::connectors::connector_method;
use serde::{Deserialize, Serialize};

pub const CAP_SKILLS: &str = "cn.at/skills";
pub const SKILL_LIST: &str = "_cn.at/skills/list";
pub const SKILL_REVIEW: &str = "_cn.at/skills/review";
pub const SKILL_COMMIT: &str = "_cn.at/skills/commit";

pub fn skill_method(method: &str) -> bool {
    matches!(method, SKILL_LIST | SKILL_REVIEW | SKILL_COMMIT)
}

pub fn library_method(method: &str) -> bool {
    skill_method(method) || connector_method(method)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LibraryScope {
    Project,
    User,
}

impl LibraryScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::User => "user",
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SkillListRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum SkillSourceInput {
    #[serde(rename = "draft")]
    Draft {
        description: String,
        body: String,
        #[serde(rename = "originLabel")]
        origin_label: String,
    },
    #[serde(rename = "existing")]
    Existing { scope: LibraryScope },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SkillReviewRequest {
    pub project_id: String,
    pub target_scope: LibraryScope,
    pub name: String,
    pub source: SkillSourceInput,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SkillCommitRequest {
    pub project_id: String,
    pub target_scope: LibraryScope,
    pub name: String,
    pub source: SkillSourceInput,
    pub review_sha256: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SkillResourceFact {
    pub path: String,
    pub sha256: String,
    pub bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillReviewFacts {
    pub project_id: String,
    pub target_scope: LibraryScope,
    pub name: String,
    pub text_sha256: String,
    pub resources: Vec<SkillResourceFact>,
    pub user_live: String,
    pub project_live: String,
    pub user_inbox: String,
    pub project_inbox: String,
    pub saveable: bool,
}

pub fn valid_skill_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return false;
    }
    let mut segment_start = true;
    for byte in bytes {
        match byte {
            b'a'..=b'z' | b'0'..=b'9' => segment_start = false,
            b'-' if !segment_start => segment_start = true,
            _ => return false,
        }
    }
    !segment_start
}

pub fn valid_origin_label(label: &str) -> bool {
    let trimmed = label.trim();
    !trimmed.is_empty()
        && trimmed.chars().count() <= 40
        && !trimmed
            .chars()
            .any(|ch| ch.is_control() || ch == '/' || ch == '\\' || ch == ':')
}

pub fn valid_review_sha(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn valid_revision_token(value: &str) -> bool {
    value == "missing" || valid_review_sha(value)
}

fn valid_resource(fact: &SkillResourceFact) -> bool {
    valid_resource_path(&fact.path) && valid_review_sha(&fact.sha256) && fact.bytes <= 256 * 1024
}

pub fn valid_resource_path(path: &str) -> bool {
    if path.is_empty() || path.contains('\\') || path.len() > 180 {
        return false;
    }
    let mut parts = path.split('/');
    let Some(first) = parts.next() else {
        return false;
    };
    if !matches!(first, "references" | "scripts" | "assets") {
        return false;
    }
    let mut rest = false;
    for part in parts {
        rest = true;
        if part.is_empty() || part == "." || part == ".." || !part.is_ascii() {
            return false;
        }
    }
    rest
}

impl SkillListRequest {
    pub fn valid(&self) -> bool {
        self.project_id
            .as_deref()
            .is_none_or(|id| crate::validate_project_id(id).is_ok())
    }
}

impl SkillReviewRequest {
    pub fn valid(&self) -> bool {
        crate::validate_project_id(&self.project_id).is_ok()
            && valid_skill_name(&self.name)
            && self.source.valid()
    }
}

impl SkillCommitRequest {
    pub fn valid(&self) -> bool {
        crate::validate_project_id(&self.project_id).is_ok()
            && valid_skill_name(&self.name)
            && valid_review_sha(&self.review_sha256)
            && self.source.valid()
    }
}

impl SkillSourceInput {
    pub fn valid(&self) -> bool {
        match self {
            Self::Draft {
                description,
                body,
                origin_label,
            } => {
                !description.is_empty()
                    && description.chars().count() <= 500
                    && !description.contains(['\n', '\r', ':', '#'])
                    && !body.is_empty()
                    && body.len() <= 64 * 1024
                    && !body.contains('\0')
                    && valid_origin_label(origin_label)
            }
            Self::Existing { .. } => true,
        }
    }
}

impl SkillReviewFacts {
    pub fn valid(&self) -> bool {
        crate::validate_project_id(&self.project_id).is_ok()
            && valid_skill_name(&self.name)
            && valid_review_sha(&self.text_sha256)
            && valid_revision_token(&self.user_live)
            && valid_revision_token(&self.project_live)
            && valid_revision_token(&self.user_inbox)
            && valid_revision_token(&self.project_inbox)
            && self.resources.len() <= 32
            && self.resources.iter().all(valid_resource)
    }

    pub fn sha256(&self) -> Option<String> {
        if !self.valid() {
            return None;
        }
        let mut lines = vec![
            "ATLINK-SKILL-REVIEW-V1".to_owned(),
            self.project_id.clone(),
            self.target_scope.as_str().to_owned(),
            self.name.clone(),
            self.text_sha256.clone(),
            self.user_live.clone(),
            self.project_live.clone(),
            self.user_inbox.clone(),
            self.project_inbox.clone(),
            if self.saveable { "save" } else { "hold" }.to_owned(),
        ];
        let mut resources = self.resources.clone();
        resources.sort_by(|a, b| a.path.cmp(&b.path));
        for fact in resources {
            lines.push(format!("{} {} {}", fact.path, fact.bytes, fact.sha256));
        }
        Some(crate::sha256_hex_lower(lines.join("\n").as_bytes()))
    }
}

#[cfg(test)]
mod skill_protocol_tests {
    use super::*;
    use serde_json::{from_value, json};

    #[test]
    fn skill_requests_reject_paths_secrets_and_unknown_fields() {
        let draft = json!({
            "projectId": "desk",
            "targetScope": "project",
            "name": "release-notes",
            "source": {
                "kind": "draft",
                "description": "写发布说明",
                "body": "先列改动，再写验证。",
                "originLabel": "你写下的做法"
            }
        });
        let parsed = from_value::<SkillReviewRequest>(draft.clone());
        assert!(parsed.as_ref().is_ok_and(|item| item.valid()), "{parsed:?}");
        for (key, value) in [
            ("projectId", json!("../other")),
            ("name", json!("Release")),
            ("command", json!("cat")),
            ("targetScope", json!("bundled")),
        ] {
            let mut bad = draft.clone();
            bad[key] = value;
            assert!(
                !from_value::<SkillReviewRequest>(bad).is_ok_and(|r| r.valid()),
                "{key}"
            );
        }
        assert!(library_method(SKILL_COMMIT));
        assert!(!library_method(super::super::AWAY_SET));
        assert!(!skill_method("_cn.at/connectors/list"));
    }

    #[test]
    fn review_digest_changes_when_a_resource_or_scope_changes() {
        let base = facts(true);
        let first = base.sha256().expect("digest");
        let mut changed = base.clone();
        changed.resources[0].sha256 = "a".repeat(64);
        assert_ne!(changed.sha256().unwrap(), first);
        changed = base.clone();
        changed.target_scope = LibraryScope::User;
        assert_ne!(changed.sha256().unwrap(), first);
        changed = base;
        changed.saveable = false;
        assert_ne!(changed.sha256().unwrap(), first);
    }

    fn facts(saveable: bool) -> SkillReviewFacts {
        SkillReviewFacts {
            project_id: "desk".into(),
            target_scope: LibraryScope::Project,
            name: "release-notes".into(),
            text_sha256: "b".repeat(64),
            resources: vec![SkillResourceFact {
                path: "references/guide.md".into(),
                sha256: "c".repeat(64),
                bytes: 12,
            }],
            user_live: "missing".into(),
            project_live: "missing".into(),
            user_inbox: "missing".into(),
            project_inbox: "missing".into(),
            saveable,
        }
    }
}
