//! 可阻塞的响应门。用于延迟回包与“旧页不得被慢响应覆盖”类场景。

use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

/// 默认放行；`hold` 后所有等待者停在门上，直到 `release`。
#[derive(Debug, Default)]
pub struct DelayGate {
    held: Mutex<bool>,
    cv: Condvar,
}

impl DelayGate {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn hold(&self) {
        *self.held.lock().unwrap() = true;
    }

    pub fn release(&self) {
        *self.held.lock().unwrap() = false;
        self.cv.notify_all();
    }

    pub fn is_held(&self) -> bool {
        *self.held.lock().unwrap()
    }

    /// 等到放行或超时。返回是否已放行。
    pub fn wait_until_released(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut held = self.held.lock().unwrap();
        while *held {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let (guard, wait) = self.cv.wait_timeout(held, deadline - now).unwrap();
            held = guard;
            if wait.timed_out() && *held {
                return false;
            }
        }
        true
    }
}
