use super::*;

// 此表只记客户端校验材料，绝不作为出站载荷或重发依据。
// 必须先有同一身份的成功回执，且没有被代次下限拦截。
impl LocalLedger {
    pub fn preserve_local_source(
        &mut self,
        target: &ActivityTarget,
        event: &str,
        expires_ms: i64,
        proof: &[u8],
    ) -> Result<()> {
        let owner = target.key();
        let item = serde_json::to_string(&(PUBLISH, event))?;
        let now = crate::transport::worker::now_epoch_ms() as i64;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute("DELETE FROM activity_sources WHERE expires_ms<=?1", [now])?;
        if expires_ms <= now {
            tx.commit()?;
            return Ok(());
        }
        if proof.is_empty() || proof.len() > 16384 {
            return Err(invalid());
        }
        let (task, epoch, receipt): (String, i64, Option<String>) = tx.query_row(
            "SELECT q.task,q.epoch,q.outcome FROM activity_queue q
             LEFT JOIN activity_fences f ON f.owner=q.owner AND f.task=q.task
             WHERE q.owner=?1 AND q.item=?2 AND q.method=?3 AND q.epoch>coalesce(f.cutoff,0)",
            params![owner, item, PUBLISH],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        if !matches!(outcome(receipt)?, ActivityOutcome::Accepted(_)) {
            return Err(invalid());
        }
        let count = tx.execute(
            "INSERT INTO activity_sources(owner,item,task,epoch,expires_ms,proof)
             VALUES(?1,?2,?3,?4,?5,?6)
             ON CONFLICT(owner,item) DO UPDATE SET proof=excluded.proof
             WHERE proof=excluded.proof AND expires_ms=excluded.expires_ms",
            params![owner, item, task, epoch, expires_ms, proof],
        )?;
        if count != 1 {
            return Err(invalid());
        }
        tx.commit()?;
        Ok(())
    }

    pub fn local_source(&self, target: &ActivityTarget, event: &str) -> Result<Option<Vec<u8>>> {
        let item = serde_json::to_string(&(PUBLISH, event))?;
        let now = crate::transport::worker::now_epoch_ms() as i64;
        Ok(self
            .conn
            .query_row(
                "SELECT proof FROM activity_sources WHERE owner=?1 AND item=?2 AND expires_ms>?3",
                params![target.key(), item, now],
                |r| r.get(0),
            )
            .optional()?)
    }
}
