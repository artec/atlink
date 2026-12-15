//! 记忆中心可选控制面：独立协商 `cn.at/memory`，仅经本机显式授权后开放。
//! 首版仅允许项目级新增、修改与删除，用户级须另行确认且只读；绝不透传本机路径、来源摘要或凭据。

use super::*;

pub const CAP_MEMORY: &str = "cn.at/memory";
pub const MEMORY_LIST: &str = "_cn.at/memory/list";
pub const MEMORY_GET: &str = "_cn.at/memory/get";
pub const MEMORY_CREATE: &str = "_cn.at/memory/create";
pub const MEMORY_UPDATE: &str = "_cn.at/memory/update";
pub const MEMORY_DELETE: &str = "_cn.at/memory/delete";
pub const MAX_MEMORY_CONTENT_BYTES: usize = 16 * 1024;

/// 判断方法是否属于记忆中心控制面。
pub fn memory_method(method: &str) -> bool {
    matches!(
        method,
        MEMORY_LIST | MEMORY_GET | MEMORY_CREATE | MEMORY_UPDATE | MEMORY_DELETE
    )
}

/// 记忆作用域（首版仅 `project` 可远程写入，`user` 需二次确认且只读）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RemoteMemoryScope {
    Project,
    User,
}

/// 脱敏后的记忆条目出站投影（不含 `projectKey`、`source`、`sourceDigest` 与本机路径）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RemoteMemoryEntry {
    pub id: String,
    pub scope: RemoteMemoryScope,
    pub revision: u64,
    pub stale: bool,
    pub created_at: String,
    pub updated_at: String,
    pub content: String,
    pub content_truncated: bool,
    pub content_redacted: bool,
    pub editable: bool,
}

/// 列表查询请求：缺省 `projectId` 返回受信项目目录；指定项目时默认仅返项目级记忆。
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MemoryListRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(default)]
    pub include_user: bool,
    #[serde(default)]
    pub confirm_user_read: bool,
}

/// 单条完整详情查询请求（用于展开长预览、编辑前拉全文与冲突对照）。
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MemoryGetRequest {
    pub project_id: String,
    pub id: String,
    #[serde(default)]
    pub confirm_user_read: bool,
}

/// 新增项目级记忆请求（线缆禁止携带 `scope` 与 `source`，杜绝伪造用户级写入或本地文件探测）。
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MemoryCreateRequest {
    pub project_id: String,
    pub content: String,
}

/// 修改项目级记忆请求（必须携带原版本号 `expectedRevision >= 1`）。
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MemoryUpdateRequest {
    pub project_id: String,
    pub id: String,
    pub expected_revision: u64,
    pub content: String,
}

/// 删除项目级记忆请求（必须携带原版本号 `expectedRevision >= 1`）。
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MemoryDeleteRequest {
    pub project_id: String,
    pub id: String,
    pub expected_revision: u64,
}

/// 校验记忆记录 ID（非空、<=128、仅限 ASCII 字母数字与 `-`/`_`，防路径穿越与控制字符）。
pub fn valid_memory_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

/// 校验记忆正文（裁剪后 1..=16 KiB UTF-8，禁止除换行与制表符外的控制字符）。
pub fn valid_memory_content(content: &str) -> bool {
    let trimmed = content.trim();
    !trimmed.is_empty()
        && trimmed.len() <= MAX_MEMORY_CONTENT_BYTES
        && !trimmed
            .chars()
            .any(|ch| ch.is_control() && !matches!(ch, '\n' | '\t'))
}

impl MemoryListRequest {
    pub fn valid(&self) -> bool {
        match &self.project_id {
            Some(id) => crate::validate_project_id(id).is_ok(),
            None => !self.include_user && !self.confirm_user_read,
        }
    }
}

impl MemoryGetRequest {
    pub fn valid(&self) -> bool {
        crate::validate_project_id(&self.project_id).is_ok() && valid_memory_id(&self.id)
    }
}

impl MemoryCreateRequest {
    pub fn valid(&self) -> bool {
        crate::validate_project_id(&self.project_id).is_ok() && valid_memory_content(&self.content)
    }
}

impl MemoryUpdateRequest {
    pub fn valid(&self) -> bool {
        crate::validate_project_id(&self.project_id).is_ok()
            && valid_memory_id(&self.id)
            && self.expected_revision >= 1
            && valid_memory_content(&self.content)
    }
}

impl MemoryDeleteRequest {
    pub fn valid(&self) -> bool {
        crate::validate_project_id(&self.project_id).is_ok()
            && valid_memory_id(&self.id)
            && self.expected_revision >= 1
    }
}

#[cfg(test)]
mod memory_tests {
    use super::*;
    use serde_json::{from_value, json};

    #[test]
    fn memory_requests_reject_unknown_fields_invalid_ids_and_zero_revisions() {
        let create = json!({"projectId": "default", "content": "用 pnpm 构建"});
        assert!(from_value::<MemoryCreateRequest>(create.clone()).is_ok_and(|r| r.valid()));
        // 严禁客户端伪造 scope 或 source
        for (k, v) in [
            ("scope", json!("user")),
            ("source", json!("file:secret.txt")),
            ("projectId", json!("../other")),
            ("content", json!("   ")),
            ("content", json!("bad\0null")),
            ("content", json!("a".repeat(MAX_MEMORY_CONTENT_BYTES + 1))),
        ] {
            let mut bad = create.clone();
            bad[k] = v;
            assert!(
                !from_value::<MemoryCreateRequest>(bad).is_ok_and(|r| r.valid()),
                "应拒绝非法新增字段 {k}"
            );
        }

        let update = json!({
            "projectId": "default",
            "id": "11111111-1111-4111-8111-111111111111",
            "expectedRevision": 2,
            "content": "更新内容"
        });
        assert!(from_value::<MemoryUpdateRequest>(update.clone()).is_ok_and(|r| r.valid()));
        for (k, v) in [
            ("expectedRevision", json!(0)),
            ("id", json!("../secret")),
            ("scope", json!("user")),
        ] {
            let mut bad = update.clone();
            bad[k] = v;
            assert!(
                !from_value::<MemoryUpdateRequest>(bad).is_ok_and(|r| r.valid()),
                "应拒绝非法修改字段 {k}"
            );
        }

        let del = json!({
            "projectId": "default",
            "id": "11111111-1111-4111-8111-111111111111",
            "expectedRevision": 1
        });
        assert!(from_value::<MemoryDeleteRequest>(del.clone()).is_ok_and(|r| r.valid()));
        let mut zero_del = del;
        zero_del["expectedRevision"] = json!(0);
        assert!(!from_value::<MemoryDeleteRequest>(zero_del).is_ok_and(|r| r.valid()));

        // 方法命名空间与离开模式、定时草稿严格隔离
        assert!(memory_method(MEMORY_LIST) && scoped_method(MEMORY_UPDATE));
        assert!(!away_method(MEMORY_LIST) && !schedule_method(MEMORY_CREATE));
        assert!(!memory_method(AWAY_SET) && !memory_method(SCHEDULE_CREATE));
    }
}
