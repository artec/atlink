//! 控制面测试用的短临时目录，避免 Unix 套接字路径超长，也不碰真实 `~/.atlink`。

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static SEQ: AtomicU64 = AtomicU64::new(0);

pub fn short_temp_root(tag: &str) -> PathBuf {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let root = PathBuf::from(format!("/tmp/atlw03-{}-{}-{}", std::process::id(), tag, n));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("temp config root");
    root
}
