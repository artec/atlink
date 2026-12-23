//! 受控时钟。测试推进时间，不依赖墙钟睡眠来表达业务超时。

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// 可设定、可推进的毫秒时钟。
#[derive(Debug, Clone)]
pub struct ControllableClock {
    now_ms: Arc<AtomicU64>,
}

impl ControllableClock {
    pub fn new(start_ms: u64) -> Self {
        Self {
            now_ms: Arc::new(AtomicU64::new(start_ms)),
        }
    }

    pub fn now_ms(&self) -> u64 {
        self.now_ms.load(Ordering::SeqCst)
    }

    pub fn set_ms(&self, now_ms: u64) {
        self.now_ms.store(now_ms, Ordering::SeqCst);
    }

    pub fn advance_ms(&self, delta_ms: u64) {
        self.now_ms.fetch_add(delta_ms, Ordering::SeqCst);
    }
}

impl Default for ControllableClock {
    fn default() -> Self {
        Self::new(1_700_000_000_000)
    }
}
