//! 附件与产物。上传和取回是两次授权，卡片编号不是下载权。
//! 线上载荷不含本机路径、凭据或临时文件名。

use serde::{Deserialize, Serialize};

pub const CAP_ATTACHMENTS: &str = "cn.at/attachments";
pub const PULL: &str = "_cn.at/attachments/pull";
pub const PUBLISH_ARTIFACT: &str = "_cn.at/attachments/publish";
pub const MAX_OBJECT_BYTES: u64 = 8 * 1024 * 1024;
pub const MAX_CHUNK_BYTES: u64 = 256 * 1024;
pub const MAX_DISPLAY_CHARS: usize = 80;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachmentKind {
    Upload,
    Artifact,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachmentStatus {
    Available,
    Expired,
    Revoked,
    Deleted,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AttachmentCard {
    pub object_id: String,
    pub task_key: String,
    pub kind: AttachmentKind,
    pub display_name: String,
    pub media_type: String,
    pub byte_size: u64,
    pub status: AttachmentStatus,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AttachmentPull {
    pub object_id: String,
    pub retrieval_id: String,
    pub task_key: String,
    pub room_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PublishArtifact {
    pub room_id: String,
    pub task_key: String,
    pub display_name: String,
    pub media_type: String,
    pub byte_size: u64,
    pub sha256: String,
}

/// 只保留最后一段名称，去掉路径、控制字符和过长部分。
pub fn sanitize_display_name(raw: &str) -> String {
    let leaf = raw.rsplit(['/', '\\']).next().unwrap_or(raw);
    let cleaned: String = leaf
        .chars()
        .filter(|ch| !ch.is_control() && *ch != '\u{202e}')
        .take(MAX_DISPLAY_CHARS)
        .collect();
    let trimmed = cleaned.trim().trim_matches('.');
    if trimmed.is_empty() {
        "未命名文件".to_string()
    } else {
        trimmed.to_string()
    }
}

pub fn media_type_allowed(media_type: &str) -> bool {
    let ok = [
        "image/jpeg",
        "image/png",
        "image/webp",
        "image/gif",
        "text/plain",
        "text/markdown",
        "application/pdf",
        "application/json",
        "application/zip",
        "application/octet-stream",
    ];
    ok.contains(&media_type)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_name_drops_paths_and_controls() {
        assert_eq!(sanitize_display_name("../../etc/passwd"), "passwd");
        assert_eq!(sanitize_display_name("..\\secret.txt"), "secret.txt");
        assert_eq!(sanitize_display_name("a\u{0000}b\n.png"), "ab.png");
        assert_eq!(sanitize_display_name(".."), "未命名文件");
        assert!(sanitize_display_name(&"名".repeat(200)).chars().count() <= MAX_DISPLAY_CHARS);
    }

    #[test]
    fn unknown_media_type_is_rejected() {
        assert!(media_type_allowed("image/png"));
        assert!(!media_type_allowed("application/x-msdownload"));
        assert!(!media_type_allowed("image/png\n"));
    }

    #[test]
    fn card_does_not_need_a_retrieval_id() {
        let card = AttachmentCard {
            object_id: "obj".into(),
            task_key: "artifact:obj".into(),
            kind: AttachmentKind::Artifact,
            display_name: "报告.pdf".into(),
            media_type: "application/pdf".into(),
            byte_size: 12,
            status: AttachmentStatus::Available,
        };
        let text = serde_json::to_string(&card).unwrap();
        assert!(!text.contains("retrieval"));
        assert!(!text.contains("passwd"));
        assert!(!text.contains("\\\\"));
    }
}
