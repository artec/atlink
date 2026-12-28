//! 默认只生成允许的展示字段，原始输入永远不进入审批帧。
use crate::{OutboundScrubber, sha256_hex_lower};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub const CAP_PERMISSION_PREVIEW: &str = "cn.at/permission.preview";

pub fn diagnostic_code(raw: &str) -> &'static str {
    let s = raw.to_lowercase();
    let has = |patterns: &[&str]| patterns.iter().any(|v| s.contains(v));
    let status = |code: &str| {
        s.split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .any(|part| part == code)
    };
    for code in [
        "binary_missing",
        "busy_external",
        "turn_timeout",
        "dir_unauthorized",
        "quota_exceeded",
        "auth_required",
        "process_crashed",
    ] {
        if status(code) {
            return code;
        }
    }
    for (code, matched) in [
        (
            "binary_missing",
            has(&["not found", "no such file", "未安装", "找不到"])
                || s.split_once("os error ").is_some_and(|(_, tail)| {
                    tail.split(|c: char| !c.is_ascii_digit()).next() == Some("2")
                }),
        ),
        ("busy_external", has(&["busy", "locked", "占用", "繁忙"])),
        ("turn_timeout", has(&["timeout", "timed out", "超时"])),
        (
            "quota_exceeded",
            status("429")
                || has(&[
                    "quota",
                    "rate limit",
                    "insufficient balance",
                    "额度",
                    "余额",
                ]),
        ),
        (
            "auth_required",
            status("401")
                || has(&[
                    "unauthorized",
                    "login",
                    "logged in",
                    "sign in",
                    "authentication",
                    "登录",
                ]),
        ),
        (
            "dir_unauthorized",
            has(&[
                "directory",
                "project denied",
                "project not allowed",
                "工作目录",
                "目录",
                "项目未授权",
                "attachment_unavailable",
            ]),
        ),
    ] {
        if matched {
            return code;
        }
    }
    "process_crashed"
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepKind {
    Thought,
    Plan,
    Tool,
    Status,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    Pending,
    Running,
    Done,
    Failed,
    WaitingApproval,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StructuredStep {
    pub id: String,
    pub kind: StepKind,
    pub title: String,
    pub status: StepStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub updated_at_ms: u64,
}

impl OutboundScrubber {
    /// 遇到可能跨空格的凭据时整段封闭，避免只删标签留下值。
    pub fn preview_text(&self, raw: &str, limit: usize) -> String {
        let text = self.scrub_text(raw);
        if contains_credentials(raw) || text.contains('\\') || text.contains("<home>") {
            return "[已隐藏]".into();
        }
        let mut out = String::new();
        for word in text.split_inclusive(char::is_whitespace) {
            if contains_local_path(word) && !self.safe_virtual_path(word.trim()) {
                out.push_str("[路径]");
                if word.ends_with(char::is_whitespace) {
                    out.push(' ')
                }
            } else {
                out.push_str(word)
            }
            if out.len() > limit.saturating_mul(4) {
                break;
            }
        }
        out.chars()
            .filter(|c| !c.is_control() || *c == '\n')
            .take(limit)
            .collect()
    }

    /// 结构化差异是补丁唯一允许的预览通道。命令、标题、选项和时间线都只接受单行摘要。
    pub fn action_label(&self, raw: &str, limit: usize) -> String {
        if raw.contains(['\n', '\r', '\u{2028}', '\u{2029}']) {
            return "[已隐藏]".into();
        }
        self.thought_summary(raw, limit)
    }

    pub fn thought_summary(&self, raw: &str, limit: usize) -> String {
        let lower = raw.to_ascii_lowercase();
        if [
            "<<",
            "apply_patch",
            "git apply",
            "@@ ",
            "*** begin patch",
            "diff --git",
            "--- ",
            "+++ ",
        ]
        .iter()
        .any(|m| lower.contains(m))
        {
            return "[已隐藏]".into();
        }
        self.preview_text(raw, limit)
    }

    fn safe_virtual_path(&self, p: &str) -> bool {
        !p.contains([':', '\\', '\0'])
            && !p.contains("//")
            && self.path_mapper().virtual_to_host(p).is_ok()
    }

    fn target_paths(&self, input: &Value, value: &Value) -> (Vec<String>, bool) {
        let mut paths = Vec::new();
        let mut outside = false;
        for path in ["path", "file_path", "filePath", "target", "cwd"]
            .iter()
            .filter_map(|k| value[k].as_str())
            .chain(
                input["locations"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|v| v["path"].as_str()),
            )
            .take(8)
        {
            let p = self.action_label(path, 512);
            if self.safe_virtual_path(&p) {
                paths.push(p)
            } else {
                outside = true
            }
        }
        (paths, outside)
    }

    pub fn permission_preview(
        &self,
        title: &str,
        input: &Value,
        allow_diff: bool,
    ) -> PermissionPreview {
        let value = input.get("rawInput").unwrap_or(input);
        let cmd = &value["command"];
        let joined = cmd.as_array().map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(" ")
        });
        let raw = cmd
            .as_str()
            .or(joined.as_deref())
            .or_else(|| value["cmd"].as_str())
            .unwrap_or(title);
        let (paths, outside) = self.target_paths(input, value);
        let descriptor = format!("{title} {raw}").to_ascii_lowercase();
        let has = |terms: &[&str]| terms.iter().any(|t| descriptor.contains(t));
        let kind = if has(&["delete", "remove", "rm "]) {
            "file_delete"
        } else if !cmd.is_null() || has(&["shell", "bash", "command", "terminal"]) {
            "shell"
        } else if has(&["write", "edit", "patch", "create"]) {
            "file_write"
        } else if has(&["http", "fetch", "network"]) {
            "network"
        } else if has(&["mcp"]) {
            "mcp_tool"
        } else {
            "other"
        };
        let command_preview = self.action_label(raw, 512);
        let high = outside
            || command_preview.contains("[路径]")
            || kind == "file_delete"
            || has(&[
                "--force",
                "push -f",
                "sudo ",
                "chmod ",
                "rm -",
                "reset --hard",
            ]);
        let risk = if high {
            "high"
        } else if kind == "other" && has(&["read", "list"]) {
            "low"
        } else {
            "medium"
        };
        PermissionPreview {
            action_kind: kind.into(),
            risk_level: risk.into(),
            command_preview,
            target_paths: paths,
            diff_summary: allow_diff
                .then(|| {
                    value["diff"]
                        .as_str()
                        .or_else(|| value["patch"].as_str())
                        .map(|s| self.preview_text(s, 2048))
                })
                .flatten(),
        }
    }

    pub fn structured_steps(&self, u: &Value, now: u64) -> Vec<StructuredStep> {
        let event = u["sessionUpdate"].as_str().unwrap_or("");
        let make = |id: String, kind, title: &str, status, detail: Option<&str>| StructuredStep {
            id,
            kind,
            title: self.action_label(title, 256),
            status,
            detail: detail.map(|s| self.preview_text(s, 1024)),
            updated_at_ms: now,
        };
        match event {
            "agent_thought_chunk" => vec![make(
                "thought".into(),
                StepKind::Thought,
                "",
                StepStatus::Running,
                // 分片可能把凭据拆开，客户端先聚合再脱敏。单片只报告进度。
                Some(""),
            )],
            "plan" => u["entries"]
                .as_array()
                .into_iter()
                .flatten()
                .take(64)
                .enumerate()
                .map(|(i, e)| {
                    make(
                        format!("plan-{i}"),
                        StepKind::Plan,
                        e["content"].as_str().unwrap_or(""),
                        status(e),
                        None,
                    )
                })
                .collect(),
            "tool_call" | "tool_call_update" => {
                let Some(id) = u["toolCallId"].as_str() else {
                    return vec![];
                };
                vec![make(
                    format!("tool-{}", &sha256_hex_lower(id.as_bytes())[..24]),
                    StepKind::Tool,
                    u["title"].as_str().unwrap_or(""),
                    status(u),
                    None,
                )]
            }
            _ => vec![],
        }
    }
}

/// 审批、会话标题与导出共用。始终检查完整输入，不能先截断或逐片审查。
pub fn contains_credentials(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    if [
        "bearer",
        "sk-",
        "password",
        "passwd",
        "secret",
        "api_key",
        "apikey",
        "api-key",
        "authorization",
        "cookie",
        "private key",
        "-----begin",
        "$home",
        "${home}",
        ".env",
        "id_rsa",
        ".pem",
        ".key",
        "ghp_",
        "ghs_",
        "gho_",
        "ghu_",
        "ghr_",
        "npm_",
        "sk_live_",
        "github_pat_",
        "ssh-",
        "glpat-",
        "xoxb-",
        "xoxa-",
        "xoxp-",
        "xoxr-",
        "xoxs-",
        "xoxe-",
        "xoxc-",
        "accesskey",
        "privatekey",
        "auth_token",
        "passphrase",
        "xapp-",
        "--user ",
        "--user=",
        "access_key",
        "access-key",
        "private_key",
        "database_url",
        "connectticket",
        "%userprofile%",
        "credentials",
    ]
    .iter()
    .any(|s| lower.contains(s))
    {
        return true;
    }
    has_auth_argument(&lower) || has_key_marker(&lower)
}

fn has_auth_argument(lower: &str) -> bool {
    lower.split_whitespace().any(|w| {
        matches!(w, "--user" | "--auth" | "--pwd")
            || w == "-u"
            || (w.starts_with("-u") && w.contains(':'))
            || w.split_once("://").is_some_and(|(_, v)| {
                v.split(['/', '?', '#'])
                    .next()
                    .is_some_and(|host| host.contains('@'))
            })
    })
}

// 短字段名只在赋值、映射或显式命令行参数中表示凭据。
fn has_short_assignment(lower: &str) -> bool {
    ["auth", "pwd"].iter().any(|key| {
        lower.match_indices(key).any(|(i, _)| {
            !lower[..i].ends_with(|c: char| c.is_ascii_alphanumeric())
                && lower[i + key.len()..]
                    .trim_start_matches(['"', '\''])
                    .trim_start()
                    .starts_with(['=', ':', '：'])
        })
    })
}

fn has_key_marker(lower: &str) -> bool {
    if lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|key| key.ends_with("token"))
        || has_short_assignment(lower)
        || lower
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '.')
            .any(|word| word.starts_with("sg."))
    {
        return true;
    }
    lower
        .split(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '.' | '_' | '-'))
        .any(|word| {
            ["akia", "asia", "aiza"].iter().any(|prefix| {
                word.split_once(prefix)
                    .is_some_and(|(_, tail)| tail.len() >= 8)
            }) || word
                .split_once("eyj")
                .is_some_and(|(_, tail)| tail.matches('.').count() >= 2)
        })
}

pub fn contains_local_path(text: &str) -> bool {
    text.split(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '"' | '\'' | '=' | '(' | '[' | '<' | '>' | '，' | '：' | ',' | ';' | '|'
            )
    })
    .any(|word| {
        if !word.contains("://")
            && word.match_indices('/').any(|(i, _)| {
                word[..i].ends_with(|c: char| !c.is_ascii())
                    && word[i + 1..].starts_with(|c: char| c.is_ascii())
            })
        {
            return true;
        }
        let rest = word
            .strip_prefix("https://")
            .or_else(|| word.strip_prefix("http://"))
            .unwrap_or(word);
        rest.contains('\\')
            || rest.split(':').any(|field| {
                field.starts_with("~/")
                    || field.starts_with("../")
                    || (field.starts_with('/') && field != "//")
            })
    })
}

fn status(v: &Value) -> StepStatus {
    match v["status"].as_str() {
        Some("completed" | "done" | "success") => StepStatus::Done,
        Some("failed" | "cancelled" | "error") => StepStatus::Failed,
        Some("pending") => StepStatus::Pending,
        Some("waiting_approval") => StepStatus::WaitingApproval,
        _ => StepStatus::Running,
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PermissionPreview {
    pub action_kind: String,
    pub risk_level: String,
    pub command_preview: String,
    pub target_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_summary: Option<String>,
}
impl PermissionPreview {
    pub fn summary_bytes(&self, summary: &str) -> Vec<u8> {
        json!([
            summary,
            self.action_kind,
            self.risk_level,
            self.command_preview,
            self.target_paths,
            self.diff_summary
        ])
        .to_string()
        .into_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DetailLevel, HostOs, VirtualPathMapper};
    fn scrubber() -> OutboundScrubber {
        let mut m = VirtualPathMapper::new(HostOs::Posix, Some("/Users/a")).unwrap();
        m.register_project("p", "/work").unwrap();
        OutboundScrubber::new(DetailLevel::Summary, m)
    }
    #[test]
    fn preview_signs_all_fields_and_hides_secrets() {
        let s = scrubber();
        let input = json!({"path":"/work/a","command":"git push --force","diff":"safe"});
        let p = s.permission_preview("shell", &input, false);
        assert_eq!(p.risk_level, "high");
        assert_eq!(p.target_paths, ["/@at-project/p/a"]);
        assert!(p.diff_summary.is_none());
        assert_eq!(
            s.permission_preview("shell", &input, true)
                .diff_summary
                .as_deref(),
            Some("safe")
        );
        for needle in [
            "$HOME",
            r"\\?\C:\Users\me",
            "Bearer abc",
            "sk-123",
            "PASSWORD=q",
            "/root/file",
            "读取/Users/me/data",
            ".env",
        ] {
            assert!(!s.preview_text(needle, 512).contains(needle));
        }
        for key in [
            "riskLevel",
            "commandPreview",
            "actionKind",
            "diffSummary",
            "targetPaths",
        ] {
            let mut v = json!(p);
            v[key] = if key == "targetPaths" {
                json!([])
            } else {
                json!("tamper")
            };
            let altered: PermissionPreview = serde_json::from_value(v).unwrap();
            assert_ne!(altered.summary_bytes("x"), p.summary_bytes("x"));
        }
    }
    #[test]
    fn review_preview() {
        let s = scrubber();
        for good in [
            "git log --format=oneline -n 5",
            "cargo test -- --test-threads=1",
            "const x = 1; // normal diff",
            "默认端口 port=3000，测试用",
            "src/main.rs https://example.org/demo",
        ] {
            assert_eq!(s.preview_text(good, 512), good);
        }
    }
    #[test]
    fn closeout_prefixes() {
        for prefix in ["ghs_", "gho_", "ghu_", "ghr_", "npm_", "sk_live_", "SG."] {
            let raw = format!("value={prefix}abc123xyz");
            assert!(contains_credentials(&raw), "{prefix}");
        }
        assert!(!contains_credentials("git diff src/msg.rs"));
    }

    #[test]
    fn closeout_words_and_paths() {
        let s = scrubber();
        for plain in [
            "检查 auth 模块",
            "git diff src/auth/mod.rs",
            "pwd",
            "运行 pwd 查看目录",
            "简中/繁中/英文",
        ] {
            assert_eq!(s.preview_text(plain, 512), plain);
        }
        for raw in [
            "pwd = abc",
            "AUTH: abc",
            r#"{"auth" : "abc"}"#,
            "db_pwd=abc",
            "--auth abc",
        ] {
            assert!(contains_credentials(raw), "{raw}");
        }
        for path in ["读取/Users/me/file", "/用户/文档", "检查/tmp/a"] {
            assert!(contains_local_path(path), "{path}");
        }
    }

    #[test]
    fn review_credentials() {
        let s = scrubber();
        for bad in [
            "AKIAIOSFODNN7EXAMPLE",
            "ASIAIOSFODNN7EXAMPLE",
            "xoxb-123456-789012-dummy",
            "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.sig",
            "curl --user alice:s3cr3t https://example.com",
            "glpat-12345678",
            r#"{"pwd":"abc"}"#,
            r#"{"auth":"abc"}"#,
            "redis://:pass@host:123",
            "AIzaSyDemo1234567890",
        ] {
            assert_eq!(s.preview_text(bad, 512), "[已隐藏]");
        }
    }
    #[test]
    fn tool_id_stable_and_status_updated() {
        let s = scrubber();
        let mut u = json!({"sessionUpdate":"tool_call","toolCallId":"sk-secret","title":"Bearer something"});
        let a = s.structured_steps(&u, 1);
        u["sessionUpdate"] = json!("tool_call_update");
        u["status"] = json!("completed");
        let b = s.structured_steps(&u, 2);
        assert_eq!(a[0].id, b[0].id);
        assert_eq!(b[0].status, StepStatus::Done);
        assert!(!json!(a).to_string().contains("secret"));
    }
}

#[test]
fn diagnostics_never_return_raw_errors() {
    for (raw, expected) in [
        ("No such file or directory (os error 2)", "binary_missing"),
        ("spawn failed: project cli not found", "binary_missing"),
        ("busy locked directory", "busy_external"),
        ("exit status 4010", "process_crashed"),
        ("timeout after 1429ms", "turn_timeout"),
        ("401", "auth_required"),
        ("quota", "quota_exceeded"),
        ("not found", "binary_missing"),
        ("directory", "dir_unauthorized"),
        ("crash", "process_crashed"),
        ("timeout", "turn_timeout"),
        ("busy", "busy_external"),
    ] {
        assert_eq!(
            diagnostic_code(&format!("{raw} Bearer abc /Users/foo sk-test")),
            expected
        );
    }
}

#[test]
fn strict_preview_excludes_embedded_patch_and_fragmented_thought() {
    use crate::{DetailLevel, HostOs, VirtualPathMapper};
    let scrub = OutboundScrubber::new(
        DetailLevel::Summary,
        VirtualPathMapper::new(HostOs::Posix, None).unwrap(),
    );
    for text in [
        "git apply <<'PATCH'\n@@ -1 +1 @@\n-old\n+INTERNAL_FIXTURE\nPATCH",
        "apply_patch *** Begin Patch *** Add File: a +INTERNAL_FIXTURE *** End Patch",
        "git apply - <<< INTERNAL_FIXTURE",
        "cmd\rINTERNAL_FIXTURE",
    ] {
        let v = scrub.permission_preview(text, &json!({"command":text}), false);
        assert!(!v.command_preview.contains("INTERNAL_FIXTURE"));
        assert!(v.diff_summary.is_none());
    }
    for chunk in ["Bea", "rer SAMPLE_VALUE", "sk-", "SAMPLE_VALUE"] {
        let events = scrub.structured_steps(
            &json!({"sessionUpdate":"agent_thought_chunk","content":{"text":chunk}}),
            1,
        );
        assert_eq!(events.len(), 1);
        assert!(!json!(events).to_string().contains(chunk));
    }
}
