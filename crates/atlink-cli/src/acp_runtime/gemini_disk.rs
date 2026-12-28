//! 仅在缺少原生会话目录时使用的磁盘读取钩子。
use super::history::{clean_question, stamp};
use super::*;
use sha2::{Digest, Sha256};
use std::{collections::VecDeque, io::Read, path::PathBuf};
fn error() -> ClientError {
    err(crate::gemini::SPEC)
}
pub(super) fn default_gemini_home() -> Option<PathBuf> {
    std::env::var_os("GEMINI_CLI_HOME")
        .map(PathBuf::from)
        .map(|base| base.join(".gemini"))
        .or_else(|| {
            std::env::var_os("HOME")
                .or_else(|| std::env::var_os("USERPROFILE"))
                .map(|d| PathBuf::from(d).join(".gemini"))
        })
        .filter(|p| p.is_absolute())
}

fn fallback_title(id: &str) -> String {
    format!(
        "Gemini · {}",
        id.chars()
            .skip(id.chars().count().saturating_sub(8))
            .collect::<String>()
    )
}

fn extract_message_text(v: &Value) -> String {
    let content = &v["content"];
    if let Some(s) = content.as_str() {
        return s.to_owned();
    }
    if let Some(arr) = content.as_array() {
        return arr
            .iter()
            .filter_map(|part| {
                if let Some(s) = part.as_str() {
                    Some(s)
                } else if part["type"].is_null() || part["type"] == "text" {
                    part["text"].as_str()
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
    }
    String::new()
}

struct DiskSession {
    id: String,
    title: Option<String>,
    last_activity_ms: i64,
    turns: Vec<HistoryTurn>,
}

fn parse_disk_session(path: &Path, live: &impl Fn() -> bool) -> Option<DiskSession> {
    if !live() || !path.symlink_metadata().ok()?.is_file() {
        return None;
    }
    let file = std::fs::File::open(path).ok()?;
    let mut raw = Vec::new();
    file.take(32 * 1024 * 1024).read_to_end(&mut raw).ok()?;
    if raw.len() >= 32 * 1024 * 1024 || !live() {
        return None;
    }
    let is_jsonl = path.extension().and_then(|e| e.to_str()) == Some("jsonl");
    let (id, summary, updated, messages) = if is_jsonl {
        parse_jsonl_records(&raw)?
    } else {
        let v: Value = serde_json::from_slice(&raw).ok()?;
        let id = v["sessionId"].as_str()?.to_owned();
        let summary = v["summary"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .map(|s| s.chars().take(128).collect());
        let updated = stamp(&v["lastUpdated"]).max(stamp(&v["startTime"]));
        let messages = v["messages"].as_array()?.clone();
        (id, summary, updated, messages)
    };
    let mut seq = 0_u64;
    let mut turns = Vec::new();
    let mut pending: Option<(u64, String, i64)> = None;
    let mut first_question = None;
    let mut last_activity_ms = updated;
    for msg in &messages {
        if !live() {
            return None;
        }
        let kind = msg["type"].as_str().unwrap_or("");
        let at = stamp(&msg["timestamp"]);
        last_activity_ms = last_activity_ms.max(at);
        match kind {
            "user" => {
                let q = clean_question(&extract_message_text(msg));
                if q.trim().is_empty() || q.trim_start().starts_with("<session_context>") {
                    continue;
                }
                seq += 1;
                if first_question.is_none() {
                    first_question =
                        Some(q.lines().next().unwrap_or("").chars().take(128).collect());
                }
                pending = Some((seq, q, at));
            }
            "gemini" => {
                let ans = extract_message_text(msg);
                if !ans.trim().is_empty()
                    && let Some((turn_seq, question, asked_at_ms)) = pending.take()
                {
                    turns.push(HistoryTurn {
                        seq: turn_seq,
                        question,
                        answer: ans,
                        asked_at_ms,
                        answered_at_ms: at,
                        delivery_id: None,
                    });
                }
            }
            _ => {}
        }
    }
    let title = summary
        .or(first_question)
        .filter(|s: &String| !s.trim().is_empty());
    Some(DiskSession {
        id,
        title,
        last_activity_ms,
        turns,
    })
}

fn parse_jsonl_records(raw: &[u8]) -> Option<(String, Option<String>, i64, Vec<Value>)> {
    let mut id = None;
    let mut summary = None;
    let mut updated = 0_i64;
    let mut messages = Vec::new();
    for line in raw.split(|&b| b == b'\n') {
        if line.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        if let Some(s) = v["sessionId"].as_str() {
            id = Some(s.to_owned());
        }
        if let Some(s) = v["summary"].as_str().filter(|s| !s.trim().is_empty()) {
            summary = Some(s.chars().take(128).collect());
        }
        updated = updated
            .max(stamp(&v["lastUpdated"]))
            .max(stamp(&v["startTime"]));
        if let Some(set_msgs) = v["$set"]["messages"].as_array() {
            messages = set_msgs.clone();
        } else if matches!(v["type"].as_str(), Some("user" | "gemini")) {
            messages.push(v);
        }
    }
    Some((id?, summary, updated, messages))
}

impl Config {
    fn chat_dirs(&self, cwd: &str) -> Vec<PathBuf> {
        let Some(home) = &self.gemini_home else {
            return vec![];
        };
        let tmp = home.join("tmp");
        if tmp.is_symlink() || !tmp.is_dir() {
            return vec![];
        }
        let hash = format!("{:x}", Sha256::digest(cwd.as_bytes()));
        let mut dirs = Vec::new();
        let Ok(entries) = tmp.read_dir() else {
            return vec![];
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_symlink() || !path.is_dir() {
                continue;
            }
            let name_matches = entry.file_name().to_str() == Some(hash.as_str());
            let root_matches = std::fs::read_to_string(path.join(".project_root"))
                .ok()
                .and_then(|s| canonical(s.trim(), self.spec).ok())
                .is_some_and(|p| p == cwd);
            if name_matches || root_matches {
                let chats = path.join("chats");
                if !chats.is_symlink() && chats.is_dir() {
                    dirs.push(chats);
                }
            }
        }
        dirs
    }

    pub(super) fn list_disk(&self, cwd: &str) -> Result<Vec<SessionMetadata>> {
        if self.allowed(cwd)? != cwd {
            return Err(error());
        }
        let mut by_id: HashMap<String, SessionMetadata> = HashMap::new();
        for dir in self.chat_dirs(cwd) {
            let Ok(entries) = dir.read_dir() else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let name = entry.file_name();
                let Some(name_str) = name.to_str() else {
                    continue;
                };
                if !name_str.starts_with("session-")
                    || !(name_str.ends_with(".json") || name_str.ends_with(".jsonl"))
                {
                    continue;
                }
                let Some(parsed) = parse_disk_session(&path, &|| true) else {
                    continue;
                };
                let meta = SessionMetadata {
                    session_id: parsed.id.clone(),
                    title: Some(parsed.title.unwrap_or_else(|| fallback_title(&parsed.id))),
                    last_activity_ms: parsed.last_activity_ms,
                    turns: parsed.turns.len() as u64,
                    is_active: false,
                };
                by_id
                    .entry(parsed.id)
                    .and_modify(|cur| {
                        if meta.last_activity_ms >= cur.last_activity_ms {
                            *cur = meta.clone();
                        }
                    })
                    .or_insert(meta);
            }
        }
        let mut rows: Vec<_> = by_id.into_values().collect();
        rows.sort_by_key(|m| std::cmp::Reverse(m.last_activity_ms));
        rows.truncate(500);
        Ok(rows)
    }

    pub(crate) fn read_disk_history(
        &self,
        cwd: &str,
        q: &HistoryRequest,
        live: &impl Fn() -> bool,
    ) -> Result<Option<HistoryPage>> {
        let mut best: Option<DiskSession> = None;
        for dir in self.chat_dirs(cwd) {
            let Ok(entries) = dir.read_dir() else {
                continue;
            };
            for entry in entries.flatten() {
                if !live() {
                    return Err(error());
                }
                let path = entry.path();
                let Some(name_str) = entry.file_name().to_str().map(str::to_owned) else {
                    continue;
                };
                if !name_str.starts_with("session-")
                    || !(name_str.ends_with(".json") || name_str.ends_with(".jsonl"))
                {
                    continue;
                }
                if let Some(parsed) = parse_disk_session(&path, live)
                    && parsed.id == q.session_id
                    && best
                        .as_ref()
                        .is_none_or(|cur| parsed.last_activity_ms >= cur.last_activity_ms)
                {
                    best = Some(parsed);
                }
            }
        }
        let Some(session) = best else {
            return Ok(None);
        };
        let hidden = self
            .deliveries
            .as_ref()
            .map(|d| d.hidden(&q.session_id))
            .transpose()?
            .unwrap_or_default();
        let ids = self
            .deliveries
            .as_ref()
            .map(|d| d.for_session(&q.session_id))
            .transpose()?
            .unwrap_or_default();
        let eligible: VecDeque<_> = session
            .turns
            .into_iter()
            .filter(|t| {
                q.before_seq.is_none_or(|before| t.seq < before) && !hidden.contains(&(t.seq - 1))
            })
            .map(|mut t| {
                t.delivery_id = ids.get(&(t.seq - 1)).cloned();
                t
            })
            .collect();
        Ok(Some(history::build_page(eligible, q, self.spec)?))
    }
}
