//! 证据输出脱敏：令牌、Bearer、个人绝对路径与对话正文。

/// 把一段证据文本中的秘密、路径和对话正文替换成占位符。
pub fn redact_evidence_text(
    input: &str,
    secrets: &[String],
    conversation_texts: &[String],
    personal_paths: &[String],
) -> String {
    let mut out = input.to_string();
    for secret in secrets {
        if !secret.is_empty() {
            out = out.replace(secret, "[redacted-token]");
        }
    }
    for text in conversation_texts {
        if !text.is_empty() {
            out = out.replace(text, "[redacted-conversation]");
        }
    }
    for path in personal_paths {
        if !path.is_empty() {
            out = out.replace(path, "[redacted-path]");
        }
    }
    redact_bearer_and_home_patterns(&out)
}

fn redact_bearer_and_home_patterns(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut hide_next = false;
    for token in input.split_inclusive(|c: char| c.is_whitespace() || c == '"' || c == '\'') {
        let (piece, hide) = redact_token_piece(token, hide_next);
        out.push_str(&piece);
        hide_next = hide;
    }
    redact_unix_user_paths(&out)
}

fn redact_token_piece(piece: &str, hide_next: bool) -> (String, bool) {
    let trimmed = piece.trim_matches(|c: char| c.is_whitespace() || c == '"' || c == '\'');
    if hide_next && !trimmed.is_empty() {
        return (piece.replace(trimmed, "[redacted-token]"), false);
    }
    if trimmed.eq_ignore_ascii_case("bearer") {
        return (piece.replace(trimmed, "[redacted]"), true);
    }
    if looks_like_token(trimmed) {
        return (piece.replace(trimmed, "[redacted-token]"), false);
    }
    (piece.to_string(), hide_next && trimmed.is_empty())
}

fn looks_like_token(trimmed: &str) -> bool {
    trimmed.starts_with("tok-")
        || trimmed.starts_with("ticket-")
        || trimmed.starts_with("atok-")
        || trimmed.starts_with("dtok-")
}

fn redact_unix_user_paths(input: &str) -> String {
    let mut out = input.to_string();
    for prefix in ["/Users/", "/home/", "C:\\Users\\", "C:/Users/"] {
        while let Some(start) = out.find(prefix) {
            let rest = &out[start..];
            let end = rest
                .find(|c: char| c.is_whitespace() || c == '"' || c == '\'' || c == ',')
                .unwrap_or(rest.len());
            out.replace_range(start..start + end, "[redacted-path]");
        }
    }
    out
}
