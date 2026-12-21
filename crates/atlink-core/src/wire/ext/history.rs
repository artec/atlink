//! 主人按需读取已结束的纯问答，不参与恢复、派活或历史写入。
use super::*;

pub const CAP_SESSION_HISTORY: &str = "cn.at/sessions.history";
pub const HISTORY_READ: &str = "_cn.at/sessions/history";
pub const HISTORY_MAX_BYTES: usize = 1024 * 1024;
const JS_MAX: u64 = (1 << 53) - 1;

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HistoryRequest {
    pub project_id: String,
    pub session_id: String,
    pub before_seq: Option<u64>,
    pub limit: u8,
}

impl HistoryRequest {
    pub fn valid(&self) -> bool {
        crate::validate_project_id(&self.project_id).is_ok()
            && valid_activity_id(&self.session_id)
            && self.before_seq.is_none_or(|s| s > 0 && s <= JS_MAX)
            && (1..=20).contains(&self.limit)
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HistoryTurn {
    pub seq: u64,
    pub question: String,
    pub answer: String,
    pub asked_at_ms: i64,
    pub answered_at_ms: i64,
    pub delivery_id: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HistoryPage {
    pub project_id: String,
    pub session_id: String,
    pub turns: Vec<HistoryTurn>,
    pub next_before_seq: Option<u64>,
}

impl HistoryPage {
    pub fn valid_for(&self, query: &HistoryRequest) -> bool {
        let mut prev = 0;
        let mut seen = std::collections::HashSet::new();
        query.valid()
            && self.project_id == query.project_id
            && self.session_id == query.session_id
            && self.turns.len() <= usize::from(query.limit)
            && self
                .next_before_seq
                .is_none_or(|s| self.turns.first().is_some_and(|t| t.seq == s))
            && self.turns.iter().all(|t| {
                let ordered =
                    t.seq > prev && t.seq <= JS_MAX && query.before_seq.is_none_or(|s| t.seq < s);
                prev = t.seq;
                ordered
                    && !t.question.trim().is_empty()
                    && !t.answer.trim().is_empty()
                    && [t.asked_at_ms, t.answered_at_ms]
                        .iter()
                        .all(|n| (0..=8_640_000_000_000_000).contains(n))
                    && t.delivery_id
                        .as_ref()
                        .is_none_or(|d| valid_activity_id(d) && seen.insert(d))
            })
            && serde_json::to_vec(self).is_ok_and(|b| b.len() <= HISTORY_MAX_BYTES)
    }
}

#[test]
fn history_scope_cursor_and_closed_schema() {
    use serde_json::json;
    assert!(scoped_method(HISTORY_READ));
    let q = HistoryRequest {
        project_id: "project".into(),
        session_id: "s".into(),
        before_seq: Some(6),
        limit: 2,
    };
    let mut page: HistoryPage = serde_json::from_value(json!({
        "projectId":"project","sessionId":"s",
        "turns":[{"seq":5,"question":"q","answer":"a","askedAtMs":1,"answeredAtMs":2}],
        "nextBeforeSeq":5
    }))
    .unwrap();
    for limit in [0, 21] {
        assert!(!HistoryRequest { limit, ..q.clone() }.valid());
    }
    assert!(
        !HistoryRequest {
            before_seq: Some(0),
            ..q.clone()
        }
        .valid()
    );
    assert!(
        !HistoryRequest {
            project_id: "../".into(),
            ..q.clone()
        }
        .valid()
    );
    assert!(page.valid_for(&q));
    page.session_id = "other".into();
    assert!(!page.valid_for(&q));
    page.session_id = "s".into();
    page.next_before_seq = Some(4);
    assert!(!page.valid_for(&q));
    page.next_before_seq = None;
    page.turns[0].seq = 6;
    assert!(!page.valid_for(&q));
    page.turns[0].seq = 5;
    page.turns.push(page.turns[0].clone());
    assert!(!page.valid_for(&q));
    let mut v = serde_json::to_value(page).unwrap();
    v["turns"][0]["tool"] = json!("secret");
    assert!(serde_json::from_value::<HistoryPage>(v).is_err());
}

#[test]
fn history_interoperability_vectors_cover_both_pages() {
    let v: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../../spec/vectors/session_history_v0.json"
    ))
    .unwrap();
    assert_eq!(v["clientMeta"][CAP_SESSION_HISTORY], true);
    assert_eq!(v["agentMeta"][CAP_SESSION_HISTORY], true);
    let mut cursor = None;
    let mut seqs = Vec::new();
    for entry in v["pages"].as_array().unwrap() {
        let rpc = &entry["request"];
        assert_eq!(rpc["method"], HISTORY_READ);
        let envelope: ScheduleControl = serde_json::from_value(rpc["params"].clone()).unwrap();
        assert_eq!(rpc["id"], envelope.rpc_id);
        assert_eq!(rpc["id"], entry["response"]["id"]);
        assert_eq!(
            rpc["params"]["connection"],
            v["clientMeta"][SCHEDULE_CONNECTION]
        );
        let req: HistoryRequest = serde_json::from_value(envelope.request).unwrap();
        assert_eq!(req.before_seq, cursor);
        let page: HistoryPage =
            serde_json::from_value(entry["response"]["result"].clone()).unwrap();
        assert!(page.valid_for(&req));
        cursor = page.next_before_seq;
        seqs.extend(page.turns.iter().rev().map(|t| t.seq));
    }
    assert_eq!(seqs, [31, 17, 3]);
    assert!(cursor.is_none());
}
