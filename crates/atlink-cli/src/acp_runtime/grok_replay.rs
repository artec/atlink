//! 只有获得原生完成标记的轮次才可写入历史。
use super::history::{Deliveries, clean_question};
use super::*;
use crate::grok::SPEC;
use std::collections::{HashSet, VecDeque};
fn error() -> ClientError {
    err(SPEC)
}
fn field<'a>(v: &'a Value, k: &str) -> Result<&'a str> {
    super::field(v, k, SPEC)
}
fn canonical(s: &str) -> Result<String> {
    super::canonical(s, SPEC)
}
pub(super) fn check_session(result: &Value, id: &str, cwd: &str) -> Result<()> {
    let detail = &result["_meta"]["x.ai/sessionDetail"];
    if field(detail, "sessionId")? != id || canonical(field(detail, "cwd")?)? != cwd {
        return Err(error());
    }
    Ok(())
}
pub(super) fn turn_count(result: &Value) -> Option<u64> {
    result["_meta"]["x.ai/session/turnCount"].as_u64()
}

#[derive(Default)]
struct Pending {
    seq: u64,
    question: String,
    answer: String,
    asked: i64,
    answered: i64,
}
fn finish(pending: &mut Pending, turns: &mut VecDeque<HistoryTurn>) {
    let question = clean_question(&pending.question);
    if !question.trim().is_empty() && !pending.answer.trim().is_empty() {
        turns.push_back(HistoryTurn {
            seq: pending.seq,
            question,
            answer: std::mem::take(&mut pending.answer),
            asked_at_ms: pending.asked,
            answered_at_ms: pending.answered,
            delivery_id: None,
        });
    }
    *pending = Pending::default();
}
#[derive(Default)]
struct Replay {
    seq: u64,
    current: Pending,
    turns: VecDeque<HistoryTurn>,
}
impl Replay {
    fn note(&mut self, frame: &Value, q: &HistoryRequest, hidden: &HashSet<u64>) {
        if frame["params"]["_meta"]["isReplay"] != true
            || frame["params"]["sessionId"] != q.session_id
        {
            return;
        }
        let update = &frame["params"]["update"];
        let kind = update["sessionUpdate"].as_str().unwrap_or("");
        // Grok 重放正文走 ACP，完成标志走独立的扩展通知。
        let method = if kind == "turn_completed" {
            "_x.ai/session/update"
        } else {
            "session/update"
        };
        if frame["method"] != method {
            return;
        }
        let text = update["content"]["text"].as_str().unwrap_or("");
        let at = frame["params"]["_meta"]["agentTimestampMs"]
            .as_i64()
            .unwrap_or(0);
        match kind {
            "user_message_chunk" => {
                self.seq += 1;
                self.current = Pending {
                    seq: self.seq,
                    question: text.into(),
                    asked: at,
                    ..Pending::default()
                };
            }
            "turn_completed" if update["stop_reason"] == "end_turn" => {
                if self.current.seq > 0
                    && q.before_seq.is_none_or(|before| self.seq < before)
                    && !hidden.contains(&(self.seq - 1))
                {
                    finish(&mut self.current, &mut self.turns);
                    if self.turns.len() > usize::from(q.limit) + 1 {
                        self.turns.pop_front();
                    }
                }
                self.current = Pending::default();
            }
            "turn_completed" => self.current = Pending::default(),
            "agent_message_chunk" if self.current.seq != 0 => {
                self.current.answer.push_str(text);
                self.current.answered = at;
            }
            _ => {}
        }
    }
}

pub(super) fn page(
    rpc: &mut Rpc,
    deliveries: Option<&Deliveries>,
    q: HistoryRequest,
    cwd: &str,
    live: impl Fn() -> bool,
) -> Result<HistoryPage> {
    if !live() {
        return Err(error());
    }
    let hidden = deliveries
        .map(|d| d.hidden(&q.session_id))
        .transpose()?
        .unwrap_or_default();
    let mut replay = Replay::default();
    let result = rpc.call_with(
        "session/load",
        json!({"sessionId":q.session_id,"cwd":cwd,"mcpServers":[]}),
        |frame| {
            if !live() {
                return Err(error());
            }
            replay.note(frame, &q, &hidden);
            Ok(())
        },
    )?;
    check_session(&result, &q.session_id, cwd)?;
    if !live() || turn_count(&result) != Some(replay.seq) {
        return Err(error());
    }
    let mut eligible = replay.turns;
    let ids = deliveries
        .map(|d| d.for_session(&q.session_id))
        .transpose()?
        .unwrap_or_default();
    for turn in &mut eligible {
        turn.delivery_id = ids.get(&(turn.seq - 1)).cloned();
    }
    history::build_page(eligible, &q, SPEC)
}
