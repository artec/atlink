//! 全回合出站脱敏（Outbound Scrubber）与跨平台 `/@at-project/<projectId>` 双向虚拟路径重写
//!（规范 §5.2、§6.1、AL-I8）。

use crate::error::CoreError;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::HashMap;

/// 协议约定的虚拟项目路径前缀（不要求也不应在本机磁盘存在）。
pub const VIRTUAL_PROJECT_PREFIX: &str = "/@at-project/";

/// 擦除 `$HOME` 后的占位标记。
pub const HOME_PLACEHOLDER: &str = "<HOME>";

/// 默认 `summary` 策略下在审批与 `session/update` 中必须剥离的敏感字段。
const STRIPPED_SUMMARY_KEYS: &[&str] = &[
    "rawInput",
    "rawOutput",
    "locations",
    "diff",
    "terminalOutput",
];

/// 宿主机操作系统路径语义（显式建模，确保在任意平台均可无 I/O 测试 Windows 路径规则）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostOs {
    Posix,
    Windows,
}

/// 出站脱敏详细级别（默认 `Summary`）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DetailLevel {
    #[default]
    Summary,
    Detailed,
}

/// 已规范化的单条白名单项目根路径。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MappedProjectRoot {
    pub project_id: String,
    pub host_os: HostOs,
    pub canonical_root: String,
    pub display_name: Option<String>,
}

#[derive(Debug, Clone)]
struct PathScrubRule {
    host_os: HostOs,
    drive_lower: Option<u8>,
    segments: Vec<String>,
    match_len_score: usize,
    replacement: String,
}

/// 跨平台虚拟路径白名单与双向映射器（规范 §5.2、AL-I8）。
#[derive(Debug, Clone)]
pub struct VirtualPathMapper {
    host_os: HostOs,
    projects: HashMap<String, MappedProjectRoot>,
    home_dir: Option<String>,
    scrub_rules: Vec<PathScrubRule>,
}

impl VirtualPathMapper {
    /// 按目标宿主机 OS 与可选 `$HOME` 目录创建映射器。
    pub fn new(host_os: HostOs, home_dir: Option<&str>) -> Result<Self, CoreError> {
        let normalized_home = match home_dir {
            Some(dir) if !dir.trim().is_empty() => Some(normalize_host_root(host_os, dir)?),
            _ => None,
        };
        let mut mapper = Self {
            host_os,
            projects: HashMap::new(),
            home_dir: normalized_home,
            scrub_rules: Vec::new(),
        };
        mapper.rebuild_scrub_rules();
        Ok(mapper)
    }

    /// 注册一条白名单项目根路径（Windows 强制为合法盘符绝对路径）。
    pub fn register_project(
        &mut self,
        project_id: impl Into<String>,
        host_root: &str,
    ) -> Result<(), CoreError> {
        self.register_project_with_name(project_id, host_root, None)
    }

    /// 注册一条附带可选展示名称的白名单项目根路径（展示名称严禁包含宿主机完整路径）。
    pub fn register_project_with_name(
        &mut self,
        project_id: impl Into<String>,
        host_root: &str,
        display_name: Option<String>,
    ) -> Result<(), CoreError> {
        let project_id = project_id.into();
        validate_project_id(&project_id)?;
        let canonical_root = normalize_host_root(self.host_os, host_root)?;
        let clean_name = display_name
            .map(|n| n.trim().to_string())
            .filter(|n| !n.is_empty());
        self.projects.insert(
            project_id.clone(),
            MappedProjectRoot {
                project_id,
                host_os: self.host_os,
                canonical_root,
                display_name: clean_name,
            },
        );
        self.rebuild_scrub_rules();
        Ok(())
    }

    /// 是否至少已注册一个白名单项目。
    pub fn has_projects(&self) -> bool {
        !self.projects.is_empty()
    }

    /// 导出脱敏虚拟项目目录（仅含 `projectId`、可读目录名与是否默认，绝不暴露宿主机绝对路径）。
    pub fn list_virtual_projects(&self) -> Vec<crate::wire::VirtualProjectInfo> {
        let mut items: Vec<crate::wire::VirtualProjectInfo> = self
            .projects
            .values()
            .map(|proj| {
                let name = proj.display_name.clone().unwrap_or_else(|| {
                    basename_of_root(proj.host_os, &proj.canonical_root, &proj.project_id)
                });
                crate::wire::VirtualProjectInfo {
                    access_mode: None,
                    handoff_key: None,
                    is_default: proj.project_id == "default",
                    project_id: proj.project_id.clone(),
                    name,
                }
            })
            .collect();
        items.sort_by(|a, b| {
            b.is_default
                .cmp(&a.is_default)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                .then_with(|| a.project_id.cmp(&b.project_id))
        });
        items
    }

    /// 将线缆虚拟路径 `/@at-project/<projectId>[/<rel>]` 重写为宿主机真实绝对路径。
    ///
    /// 未命中白名单或含路径穿越一律返回错误（调用方映射为 JSON-RPC `-32602`）。
    pub fn virtual_to_host(&self, virtual_path: &str) -> Result<String, CoreError> {
        let rest = virtual_path.strip_prefix(VIRTUAL_PROJECT_PREFIX).ok_or(
            CoreError::InvalidProjectPath("虚拟路径必须以 /@at-project/ 开头"),
        )?;
        if rest.contains('\\') || rest.contains('\0') {
            return Err(CoreError::InvalidProjectPath(
                "虚拟路径禁止包含反斜杠或空字节",
            ));
        }

        let mut parts = rest.split('/');
        let project_id = parts
            .next()
            .ok_or(CoreError::InvalidProjectPath("缺少 projectId"))?;
        validate_project_id(project_id)?;

        let mapped = self
            .projects
            .get(project_id)
            .ok_or_else(|| CoreError::UnknownProjectId(project_id.to_string()))?;

        let mut rel_segments = Vec::new();
        for seg in parts {
            if seg.is_empty() || seg == "." {
                continue;
            }
            if seg == ".." {
                return Err(CoreError::InvalidProjectPath("虚拟路径禁止包含 .. 穿越"));
            }
            rel_segments.push(seg);
        }

        Ok(join_host_path(
            self.host_os,
            &mapped.canonical_root,
            &rel_segments,
        ))
    }

    /// 在任意出站文本中擦除已映射项目根路径与 `$HOME`（Windows 自动执行大小写不敏感与正反斜杠归一化）。
    pub fn scrub_text(&self, input: &str) -> String {
        if self.scrub_rules.is_empty() || input.is_empty() {
            return input.to_string();
        }
        let mut out = String::with_capacity(input.len());
        let mut i = 0;
        while i < input.len() {
            if let Some((end, rule)) = self.find_best_match(input, i) {
                out.push_str(&rule.replacement);
                i = end;
                if rule.host_os == HostOs::Windows {
                    i = normalize_trailing_windows_subpath(input, i, &mut out);
                }
            } else {
                let ch = input[i..].chars().next().expect("索引必在字符边界");
                out.push(ch);
                i += ch.len_utf8();
            }
        }
        out
    }

    fn rebuild_scrub_rules(&mut self) {
        let mut rules = Vec::new();
        for proj in self.projects.values() {
            rules.push(build_scrub_rule(
                proj.host_os,
                &proj.canonical_root,
                format!("{}{}", VIRTUAL_PROJECT_PREFIX, proj.project_id),
            ));
        }
        if let Some(home) = &self.home_dir {
            rules.push(build_scrub_rule(
                self.host_os,
                home,
                HOME_PLACEHOLDER.to_string(),
            ));
        }
        rules.sort_by_key(|a| std::cmp::Reverse(a.match_len_score));
        self.scrub_rules = rules;
    }

    fn find_best_match(&self, text: &str, start: usize) -> Option<(usize, &PathScrubRule)> {
        if start > 0 {
            let prev = text[..start].chars().next_back()?;
            if prev.is_ascii_alphanumeric() || prev == '_' {
                return None;
            }
        }
        for rule in &self.scrub_rules {
            if let Some(end) = match_rule_at(text, start, rule) {
                return Some((end, rule));
            }
        }
        None
    }
}

/// 全回合出站脱敏器（审批与 `session/update` 统一入口，规范 §6.1）。
#[derive(Debug, Clone)]
pub struct OutboundScrubber {
    detail_level: DetailLevel,
    path_mapper: VirtualPathMapper,
}

impl OutboundScrubber {
    /// 创建出站脱敏器。
    pub const fn new(detail_level: DetailLevel, path_mapper: VirtualPathMapper) -> Self {
        Self {
            detail_level,
            path_mapper,
        }
    }

    /// 获取内部路径映射器引用。
    pub const fn path_mapper(&self) -> &VirtualPathMapper {
        &self.path_mapper
    }

    /// 对出站审批或 `session/update` JSON 载荷执行全回合脱敏。
    pub fn scrub_json(&self, value: &Value) -> Value {
        self.scrub_value(value, false)
    }

    /// 对出站纯文本执行路径与 `$HOME` 擦除。
    pub fn scrub_text(&self, text: &str) -> String {
        self.path_mapper.scrub_text(text)
    }

    fn scrub_value(&self, value: &Value, inside_tool_context: bool) -> Value {
        match value {
            Value::String(s) => Value::String(self.path_mapper.scrub_text(s)),
            Value::Array(items) => {
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    if self.detail_level == DetailLevel::Summary && is_sensitive_content_block(item)
                    {
                        continue;
                    }
                    out.push(self.scrub_value(item, inside_tool_context));
                }
                Value::Array(out)
            }
            Value::Object(map) => self.scrub_object(map, inside_tool_context),
            other => other.clone(),
        }
    }

    fn scrub_object(&self, map: &Map<String, Value>, parent_tool_ctx: bool) -> Value {
        let is_tool_obj = parent_tool_ctx || is_tool_or_permission_object(map);
        let mut out = Map::with_capacity(map.len());
        for (key, val) in map {
            if self.detail_level == DetailLevel::Summary {
                if STRIPPED_SUMMARY_KEYS.contains(&key.as_str()) {
                    continue;
                }
                if is_tool_obj && key == "content" {
                    continue;
                }
            }
            out.insert(key.clone(), self.scrub_value(val, is_tool_obj));
        }
        Value::Object(out)
    }
}

fn is_tool_or_permission_object(map: &Map<String, Value>) -> bool {
    if map.contains_key("toolCallId") || map.contains_key("permRequestId") {
        return true;
    }
    matches!(
        map.get("sessionUpdate").and_then(Value::as_str),
        Some("tool_call" | "tool_call_update")
    )
}

fn is_sensitive_content_block(value: &Value) -> bool {
    value
        .as_object()
        .and_then(|obj| obj.get("type"))
        .and_then(Value::as_str)
        .is_some_and(|kind| matches!(kind, "diff" | "terminal"))
}

/// 校验虚拟项目 `projectId`（仅允许 ASCII 字母数字与 `-`/`_`/`.`，禁止 `.`/`..`/路径分隔符）。
pub fn validate_project_id(project_id: &str) -> Result<(), CoreError> {
    let valid = !project_id.is_empty()
        && project_id != "."
        && project_id != ".."
        && project_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    if !valid {
        return Err(CoreError::InvalidProjectPath("projectId 包含非法字符"));
    }
    Ok(())
}

fn basename_of_root(host_os: HostOs, canonical_root: &str, fallback: &str) -> String {
    let seg = match host_os {
        HostOs::Posix => canonical_root.rsplit('/').find(|s| !s.is_empty()),
        HostOs::Windows => canonical_root
            .rsplit(['\\', '/'])
            .find(|s| !s.is_empty() && !s.ends_with(':')),
    };
    seg.unwrap_or(fallback).to_string()
}

fn normalize_host_root(host_os: HostOs, raw: &str) -> Result<String, CoreError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return Err(CoreError::InvalidProjectPath("宿主机根路径为空或含空字节"));
    }
    match host_os {
        HostOs::Posix => {
            if !trimmed.starts_with('/') {
                return Err(CoreError::InvalidProjectPath("POSIX 根路径必须以 / 开头"));
            }
            let segs: Vec<&str> = trimmed.split('/').filter(|s| !s.is_empty()).collect();
            if segs.contains(&"..") {
                return Err(CoreError::InvalidProjectPath("宿主机根路径禁止包含 .."));
            }
            Ok(format!("/{}", segs.join("/")))
        }
        HostOs::Windows => normalize_windows_root(trimmed),
    }
}

fn strip_windows_verbatim_prefix(raw: &str) -> &str {
    if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest
    } else if let Some(rest) = raw.strip_prefix(r"\\\\?\\") {
        rest
    } else if let Some(rest) = raw.strip_prefix("//?/") {
        rest
    } else {
        raw
    }
}

fn normalize_windows_root(raw: &str) -> Result<String, CoreError> {
    let stripped = strip_windows_verbatim_prefix(raw);
    let bytes = stripped.as_bytes();
    if bytes.len() < 3
        || !bytes[0].is_ascii_alphabetic()
        || bytes[1] != b':'
        || !matches!(bytes[2], b'\\' | b'/')
    {
        return Err(CoreError::InvalidProjectPath(
            "Windows 根路径必须为合法盘符绝对路径（如 C:\\...）",
        ));
    }
    let drive = (bytes[0] as char).to_ascii_uppercase();
    let segs: Vec<&str> = stripped[3..]
        .split(['\\', '/'])
        .filter(|s| !s.is_empty())
        .collect();
    if segs.contains(&"..") {
        return Err(CoreError::InvalidProjectPath("Windows 根路径禁止包含 .."));
    }
    if segs.is_empty() {
        Ok(format!("{drive}:\\"))
    } else {
        Ok(format!("{drive}:\\{}", segs.join("\\")))
    }
}

fn join_host_path(host_os: HostOs, canonical_root: &str, rel_segments: &[&str]) -> String {
    if rel_segments.is_empty() {
        return canonical_root.to_string();
    }
    match host_os {
        HostOs::Posix => {
            let base = canonical_root.trim_end_matches('/');
            format!("{base}/{}", rel_segments.join("/"))
        }
        HostOs::Windows => {
            let base = canonical_root.trim_end_matches('\\');
            format!("{base}\\{}", rel_segments.join("\\"))
        }
    }
}

fn build_scrub_rule(host_os: HostOs, canonical_root: &str, replacement: String) -> PathScrubRule {
    match host_os {
        HostOs::Posix => {
            let segments: Vec<String> = canonical_root
                .split('/')
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .collect();
            PathScrubRule {
                host_os,
                drive_lower: None,
                match_len_score: canonical_root.len(),
                segments,
                replacement,
            }
        }
        HostOs::Windows => {
            let drive_lower = canonical_root.as_bytes()[0].to_ascii_lowercase();
            let segments: Vec<String> = canonical_root[3..]
                .split('\\')
                .filter(|s| !s.is_empty())
                .map(|s| s.to_lowercase())
                .collect();
            PathScrubRule {
                host_os,
                drive_lower: Some(drive_lower),
                match_len_score: canonical_root.len(),
                segments,
                replacement,
            }
        }
    }
}

fn match_rule_at(text: &str, start: usize, rule: &PathScrubRule) -> Option<usize> {
    let mut pos = start;
    match rule.host_os {
        HostOs::Posix => {
            if rule.segments.is_empty() {
                return None;
            }
            for seg in &rule.segments {
                pos = consume_posix_sep(text, pos)?;
                let rest = &text[pos..];
                if !rest.starts_with(seg.as_str()) {
                    return None;
                }
                pos += seg.len();
            }
        }
        HostOs::Windows => {
            pos = consume_optional_windows_verbatim_prefix(text, pos);
            let expected_drive = rule.drive_lower?;
            let rest = text.as_bytes().get(pos..)?;
            if rest.len() < 2 || rest[0].to_ascii_lowercase() != expected_drive || rest[1] != b':' {
                return None;
            }
            pos += 2;
            if rule.segments.is_empty() {
                pos = consume_win_sep(text, pos)?;
            } else {
                for seg in &rule.segments {
                    pos = consume_win_sep(text, pos)?;
                    pos = consume_case_insensitive(text, pos, seg)?;
                }
            }
        }
    }

    if !is_valid_path_right_boundary(text, pos) {
        return None;
    }
    Some(pos)
}

fn consume_optional_windows_verbatim_prefix(text: &str, pos: usize) -> usize {
    let rest = &text[pos..];
    let stripped = strip_windows_verbatim_prefix(rest);
    pos + (rest.len() - stripped.len())
}

fn consume_posix_sep(text: &str, pos: usize) -> Option<usize> {
    if text.as_bytes().get(pos) == Some(&b'/') {
        Some(pos + 1)
    } else {
        None
    }
}

fn consume_win_sep(text: &str, pos: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    match bytes.get(pos) {
        Some(&b'/') => Some(pos + 1),
        Some(&b'\\') => {
            if bytes.get(pos + 1) == Some(&b'\\') {
                Some(pos + 2)
            } else {
                Some(pos + 1)
            }
        }
        _ => None,
    }
}

fn consume_case_insensitive(text: &str, pos: usize, expected_lower: &str) -> Option<usize> {
    let mut text_iter = text[pos..].char_indices();
    let mut matched_bytes = 0usize;
    for exp_ch in expected_lower.chars() {
        let (_, ch) = text_iter.next()?;
        if ch.to_lowercase().ne(exp_ch.to_lowercase()) {
            return None;
        }
        matched_bytes += ch.len_utf8();
    }
    Some(pos + matched_bytes)
}

fn is_valid_path_right_boundary(text: &str, pos: usize) -> bool {
    let Some(next) = text[pos..].chars().next() else {
        return true;
    };
    next.is_whitespace()
        || matches!(
            next,
            '/' | '\\' | '"' | '\'' | '`' | ',' | ';' | ':' | ')' | ']' | '}' | '>'
        )
}

fn normalize_trailing_windows_subpath(text: &str, start: usize, out: &mut String) -> usize {
    let bytes = text.as_bytes();
    if !matches!(bytes.get(start), Some(b'\\') | Some(b'/')) {
        return start;
    }
    let mut pos = start;
    while pos < text.len() {
        let ch = text[pos..].chars().next().expect("索引必在字符边界");
        if ch.is_whitespace()
            || matches!(
                ch,
                '"' | '\'' | '`' | ',' | ';' | ':' | ')' | ']' | '}' | '>'
            )
        {
            break;
        }
        if ch == '\\' {
            out.push('/');
            if bytes.get(pos + 1) == Some(&b'\\') {
                pos += 2;
                continue;
            }
        } else {
            out.push(ch);
        }
        pos += ch.len_utf8();
    }
    pos
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn windows_virtual_path_mapping_and_case_slash_scrubbing() {
        let mut mapper = VirtualPathMapper::new(HostOs::Windows, Some(r"C:\Users\Alice")).unwrap();
        mapper
            .register_project("demo", r"C:\Users\Alice\Work\Repo")
            .unwrap();

        // 合法虚拟路径映射为合法 Windows 盘符绝对路径
        assert_eq!(
            mapper.virtual_to_host("/@at-project/demo").unwrap(),
            r"C:\Users\Alice\Work\Repo"
        );
        assert_eq!(
            mapper
                .virtual_to_host("/@at-project/demo/src/main.rs")
                .unwrap(),
            r"C:\Users\Alice\Work\Repo\src\main.rs"
        );

        // 非法 Windows 根、未知项目、路径穿越全部拒绝
        assert!(mapper.register_project("bad", "/unix/path").is_err());
        assert!(matches!(
            mapper.virtual_to_host("/@at-project/unknown"),
            Err(CoreError::UnknownProjectId(_))
        ));
        assert!(matches!(
            mapper.virtual_to_host("/@at-project/demo/../secret"),
            Err(CoreError::InvalidProjectPath(_))
        ));

        // 大小写不敏感 + 正反斜杠 + 双反斜杠全面擦除且不误伤兄弟目录名
        let raw = r"failed at c:/users/alice/work/repo/src\lib.rs:12 and C:\Users\Alice\Work\Repo\README.md and C:\\Users\\Alice\\.ssh\\id_ed25519 and C:\Users\Alice\Work\Repo2\x.rs";
        let scrubbed = mapper.scrub_text(raw);
        assert!(scrubbed.contains("/@at-project/demo/src/lib.rs:12"));
        assert!(scrubbed.contains("/@at-project/demo/README.md"));
        assert!(scrubbed.contains("<HOME>/.ssh/id_ed25519"));
        assert!(scrubbed.contains("<HOME>/Work/Repo2/x.rs"));
        assert!(!scrubbed.to_lowercase().contains("alice"));
        assert!(!scrubbed.to_lowercase().contains("c:"));
    }

    #[test]
    fn windows_verbatim_prefix_registration_and_scrubbing_leave_no_residue() {
        let mut mapper =
            VirtualPathMapper::new(HostOs::Windows, Some(r"\\?\C:\Users\Alice")).unwrap();
        mapper
            .register_project("demo", r"\\?\C:\Users\Alice\Work\Repo")
            .unwrap();

        assert_eq!(
            mapper
                .virtual_to_host("/@at-project/demo/src/lib.rs")
                .unwrap(),
            r"C:\Users\Alice\Work\Repo\src\lib.rs"
        );

        let raw = r"canonical \\?\C:\Users\Alice\Work\Repo\src\lib.rs and escaped \\\\?\\c:\\users\\alice\\work\\repo\\README.md and //?/C:/Users/Alice/.env";
        let scrubbed = mapper.scrub_text(raw);
        assert_eq!(
            scrubbed,
            "canonical /@at-project/demo/src/lib.rs and escaped /@at-project/demo/README.md and <HOME>/.env"
        );
        assert!(!scrubbed.contains(r"\\?\"));
        assert!(!scrubbed.contains("//?/"));
    }

    #[test]
    fn outbound_scrubber_strips_tool_payloads_while_preserving_agent_text() {
        let mut mapper = VirtualPathMapper::new(HostOs::Posix, Some("/Users/alice")).unwrap();
        mapper
            .register_project("app", "/Users/alice/code/app")
            .unwrap();
        let scrubber = OutboundScrubber::new(DetailLevel::Summary, mapper);

        let tool_update = json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "tc-1",
            "title": "Edit /Users/alice/code/app/src/main.rs",
            "rawInput": {"command": "cat /Users/alice/.env"},
            "rawOutput": {"stdout": "SECRET=123"},
            "locations": [{"path": "/Users/alice/code/app/src/main.rs", "line": 9}],
            "content": [{"type": "diff", "oldText": "a", "newText": "b"}]
        });
        let clean_tool = scrubber.scrub_json(&tool_update);
        assert!(clean_tool.get("rawInput").is_none());
        assert!(clean_tool.get("rawOutput").is_none());
        assert!(clean_tool.get("locations").is_none());
        assert!(clean_tool.get("content").is_none());
        assert_eq!(
            clean_tool["title"],
            json!("Edit /@at-project/app/src/main.rs")
        );

        // 普通回复文本块应保留正文并擦除本机路径
        let msg_update = json!({
            "sessionUpdate": "agent_message_chunk",
            "content": {
                "type": "text",
                "text": "Checked /Users/alice/code/app/Cargo.toml and /Users/alice/.cargo"
            }
        });
        let clean_msg = scrubber.scrub_json(&msg_update);
        assert_eq!(
            clean_msg["content"]["text"],
            json!("Checked /@at-project/app/Cargo.toml and <HOME>/.cargo")
        );
    }
}
