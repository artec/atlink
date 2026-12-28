//! 不支持原生回放时使用已有 turns 表。
use super::{
    history::{Deliveries, clean_question},
    *,
};
use rusqlite::params;
fn error() -> ClientError {
    err(crate::deepseek::SPEC)
}
impl Deliveries {
    #[allow(clippy::too_many_arguments)]
    pub fn record_turn(
        &self,
        session: &str,
        turn_index: u64,
        question: &str,
        answer: &str,
        asked_at_ms: i64,
        answered_at_ms: i64,
        delivery: Option<&str>,
    ) -> Result<()> {
        let turn_index = i64::try_from(turn_index).map_err(|_| error())?;
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction()?;
        tx.execute(
            "INSERT OR REPLACE INTO turns VALUES(?,?,?,?,?,?)",
            params![
                session,
                turn_index,
                question,
                answer,
                asked_at_ms,
                answered_at_ms
            ],
        )?;
        if let Some(delivery) = delivery {
            tx.execute(
                "INSERT OR REPLACE INTO deliveries VALUES(?,?,?)",
                params![session, turn_index, delivery],
            )?;
        }
        tx.execute(
            "DELETE FROM hidden WHERE session=? AND turn_index=?",
            params![session, turn_index],
        )?;
        tx.commit()?;
        Ok(())
    }
    pub fn next_turn_index(&self, session: &str) -> Result<u64> {
        let db = self.db.lock().unwrap();
        let max_idx: Option<i64> = db.query_row(
            "SELECT MAX(turn_index) FROM turns WHERE session=?",
            [session],
            |row| row.get(0),
        )?;
        Ok(max_idx.map_or(0, |v| (v + 1).max(0) as u64))
    }
    pub fn read_local_page(&self, q: HistoryRequest) -> Result<HistoryPage> {
        let hidden = self.hidden(&q.session_id)?;
        let ids = self.for_session(&q.session_id)?;
        let db = self.db.lock().unwrap();
        let mut stmt = db.prepare(
            "SELECT turn_index,question,answer,asked_at_ms,answered_at_ms \
             FROM turns WHERE session=? ORDER BY turn_index ASC",
        )?;
        let rows = stmt.query_map([&q.session_id], |row| {
            Ok((
                row.get::<_, i64>(0)? as u64,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
            ))
        })?;
        let mut eligible = vec![];
        for row in rows {
            let (idx, raw_q, answer, asked, answered) = row?;
            let seq = idx + 1;
            if hidden.contains(&idx) || q.before_seq.is_some_and(|before| seq >= before) {
                continue;
            }
            let question = clean_question(&raw_q);
            if question.trim().is_empty() || answer.trim().is_empty() {
                continue;
            }
            eligible.push(HistoryTurn {
                seq,
                question,
                answer,
                asked_at_ms: asked,
                answered_at_ms: answered,
                delivery_id: ids.get(&idx).cloned(),
            });
        }
        history::build_page(eligible.into(), &q, crate::deepseek::SPEC)
    }
}
