//! 追加请求只能在当前运行的协议泵内发送。根本没有活动泵或超时则拒绝，绝不留给下一轮。
use super::{ClientError, Result};
use serde_json::{Value, json};
use std::{
    sync::{
        Mutex,
        mpsc::{self, SyncSender},
    },
    time::{Duration, Instant},
};

struct Request {
    params: Value,
    expires: Instant,
    reply: SyncSender<bool>,
}
#[derive(Default)]
pub(crate) struct Steering(Mutex<Option<(String, Option<Request>)>>);

pub(crate) struct Window<'a> {
    owner: &'a Steering,
    pending: Option<SyncSender<bool>>,
    serial: u64,
}

fn unavailable() -> ClientError {
    ClientError::Backend("steer_unavailable".into())
}

impl Steering {
    pub(crate) fn open(&self, id: &str) -> Window<'_> {
        *self.0.lock().unwrap() = Some((id.to_owned(), None));
        Window {
            owner: self,
            pending: None,
            serial: 0,
        }
    }
    pub(crate) fn submit(&self, params: Value) -> Result<Value> {
        let (reply, rx) = mpsc::sync_channel(1);
        let expires = Instant::now() + Duration::from_millis(1400);
        let key = params["clientMsgId"].clone();
        {
            let mut guard = self.0.lock().unwrap();
            let (id, slot) = guard.as_mut().ok_or_else(unavailable)?;
            if params["sessionId"] != *id
                || slot.is_some()
                || params["text"]
                    .as_str()
                    .is_none_or(|s| s.trim().is_empty() || s.len() > 16384)
            {
                return Err(unavailable());
            }
            *slot = Some(Request {
                params,
                reply,
                expires,
            });
        }
        if rx.recv_timeout(expires.saturating_duration_since(Instant::now())) == Ok(true) {
            Ok(json!({"accepted":true}))
        } else if let Some((_, slot)) = self.0.lock().unwrap().as_mut()
            && slot
                .as_ref()
                .is_some_and(|req| req.expires == expires && req.params["clientMsgId"] == key)
        {
            *slot = None;
            Ok(json!({"accepted":false}))
        } else {
            Err(unavailable())
        }
    }
}
impl Window<'_> {
    pub(crate) fn request_id(&self) -> String {
        format!("at-steer-{}", self.serial)
    }
    pub(crate) fn matches(&self, v: &Value) -> bool {
        self.pending.is_some() && v.get("method").is_none() && v["id"] == self.request_id()
    }
    pub(crate) fn take(&mut self) -> Option<Value> {
        if self.pending.is_some() {
            return None;
        }
        let mut guard = self.owner.0.lock().unwrap();
        let slot = &mut guard.as_mut()?.1;
        if Instant::now() >= slot.as_ref()?.expires {
            return None;
        }
        let req = slot.take()?;
        drop(guard);
        static SERIAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        self.serial = SERIAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.pending = Some(req.reply);
        Some(req.params)
    }
    pub(crate) fn complete(&mut self, ok: bool) {
        if let Some(tx) = self.pending.take() {
            let _ = tx.try_send(ok);
        }
    }
}
impl Drop for Window<'_> {
    fn drop(&mut self) {
        *self.owner.0.lock().unwrap() = None;
    }
}

#[test]
fn close_rejects_pending_and_never_delivers_to_next_turn() {
    let owner = Steering::default();
    let msg = || json!({"sessionId":"a","text":"请先停一下"});
    assert!(owner.submit(msg()).is_err());
    let mut window = owner.open("a");
    assert!(
        owner
            .submit(json!({"sessionId":"b","text":"错会话"}))
            .is_err()
    );
    std::thread::scope(|s| {
        let task = s.spawn(|| owner.submit(msg()));
        let start = Instant::now();
        while window.take().is_none() {
            assert!(start.elapsed() < Duration::from_secs(2));
            std::thread::yield_now()
        }
        window.complete(true);
        assert_eq!(task.join().unwrap().unwrap()["accepted"], true);
    });
    drop(window);
    assert!(owner.open("a").take().is_none());
}
