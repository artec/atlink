//! 连接内一次只跟踪一个独立控制请求，WS 读循环不等待回执、模型或审批。
use super::*;
use crate::storage::activity::{ActivityTarget, Queued};
use atlink_core::wire::ext::*;
use std::time::Instant;

struct InFlight {
    sent: Instant,
    rpc: JsonRpcId,
    item: Queued,
}

pub(super) struct ActivityPump {
    target: ActivityTarget,
    lease: u64,
    pending: Option<InFlight>,
    windows: [SendWindow; 2],
}

pub(super) fn take_recipient(params: &mut Value) -> Option<ActivityRecipient> {
    let meta = params
        .pointer_mut("/clientCapabilities/_meta")?
        .as_object_mut()?;
    let raw = meta.remove(META_ACTIVITY_RECIPIENT)?;
    if meta.get(CAP_ACTIVITY_PUBLISH) != Some(&Value::Bool(true)) {
        return None;
    }
    serde_json::from_value(raw).ok()
}

impl ActiveWsSession<'_> {
    pub(super) fn prepare_activity(
        &mut self,
        recipient: Option<ActivityRecipient>,
        result: &mut Value,
    ) -> Result<(), ClientError> {
        let Some(meta) = result
            .pointer_mut("/agentCapabilities/_meta")
            .and_then(Value::as_object_mut)
        else {
            return Ok(());
        };
        if meta.get(CAP_ACTIVITY_PUBLISH) != Some(&Value::Bool(true)) {
            return Ok(());
        }
        let Some(recipient) = recipient else {
            meta.remove(CAP_ACTIVITY_PUBLISH);
            return Ok(());
        };
        let lease = recipient.lease_epoch;
        let target = self.ledger.bind_activity_target(self.identity, recipient)?;
        self.activity = Some(ActivityPump {
            target,
            lease,
            pending: None,
            windows: [SendWindow::new(6), SendWindow::new(10)],
        });
        Ok(())
    }

    pub(super) fn pump_activity(&mut self) -> Result<(), ClientError> {
        let Some(pump) = &mut self.activity else {
            return Ok(());
        };
        if let Some(p) = &pump.pending {
            if p.sent.elapsed() < Duration::from_secs(15) {
                return Ok(());
            }
            pump.pending = None;
        }
        for slot in 0..2 {
            if !pump.windows[slot].ready(Instant::now()) {
                continue;
            }

            self.ledger
                .expire_publications(&pump.target, now_epoch_ms() as i64)?;
            let Some(item) = self.ledger.next_activity(&pump.target, slot == 0)? else {
                pump.windows[slot].next = Instant::now() + Duration::from_millis(400);
                continue;
            };
            let rpc = JsonRpcId::String(format!(
                "act-{}-{}",
                pump.lease,
                generate_random_hex_id(12)?
            ));
            let request = JsonRpcFrame::request(rpc.clone(), &item.method, item.payload.clone());
            pump.windows[slot].sent(Instant::now());
            pump.pending = Some(InFlight {
                rpc,
                item,
                sent: Instant::now(),
            });
            return self.send_json_frame(&request);
        }
        Ok(())
    }

    pub(super) fn activity_reply(&mut self, frame: &JsonRpcFrame) -> Result<bool, ClientError> {
        let Some(pump) = &mut self.activity else {
            return Ok(false);
        };
        if !pump
            .pending
            .as_ref()
            .is_some_and(|f| Some(&f.rpc) == frame.id.as_ref())
        {
            return Ok(false);
        }
        let sent = pump.pending.take().expect("matched in-flight request");
        if !self
            .ledger
            .settle_activity(&pump.target, &sent.item, pump.lease, frame)?
        {
            let slot = usize::from(sent.item.priority >= 3);
            let delay = if frame.error.as_ref().is_some_and(|e| e.code == 429) {
                60
            } else {
                10
            };
            pump.windows[slot].next = Instant::now() + Duration::from_secs(delay);
        }
        Ok(true)
    }
}

// 以最近一分钟的真实发送次数计费。仍有余量时，关闭审批不必在登记
// 或上次提醒之后再等十秒。重连后的总限额由 Hub 按绑定复核。
struct SendWindow {
    limit: usize,
    times: std::collections::VecDeque<Instant>,
    next: Instant,
}
impl SendWindow {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            times: Default::default(),
            next: Instant::now(),
        }
    }
    fn ready(&mut self, now: Instant) -> bool {
        while self
            .times
            .front()
            .is_some_and(|t| now.duration_since(*t) >= Duration::from_secs(60))
        {
            self.times.pop_front();
        }
        now >= self.next && self.times.len() < self.limit
    }
    fn sent(&mut self, now: Instant) {
        self.times.push_back(now);
    }
}

#[test]
fn independent_activity_windows_allow_fast_resolve_and_bound_bursts() {
    for n in [6, 10] {
        let mut w = SendWindow::new(n);
        let start = Instant::now();
        for i in 0..n {
            let t = start + Duration::from_millis(i as u64 * 100);
            assert!(w.ready(t));
            w.sent(t);
        }
        assert!(!w.ready(start + Duration::from_millis(59_999)));
        let next = start + Duration::from_secs(60);
        assert!(w.ready(next));
        w.sent(next);
        assert!(!w.ready(next));
        w.next = next + Duration::from_secs(10);
        assert!(!w.ready(next + Duration::from_secs(9)));
        assert!(w.ready(next + Duration::from_secs(10)));
    }
}
