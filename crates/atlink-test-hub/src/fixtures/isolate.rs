//! 隔离临时 HOME 与状态目录。禁止写入真实 `~/.atlink`。

use atlink_client::{ensure_secure_dir_0700, generate_random_hex_id};
use std::fs;
use std::path::{Path, PathBuf};

/// 一次测试专用的隔离根、假 HOME 与 `.atlink` 状态目录。
#[derive(Debug)]
pub struct IsolatedHome {
    root: PathBuf,
    home: PathBuf,
    state_dir: PathBuf,
}

impl IsolatedHome {
    /// 在系统临时目录创建隔离世界。若路径落入真实 `~/.atlink` 则立即失败。
    pub fn create(tag: &str) -> Self {
        let suffix = generate_random_hex_id(6).expect("生成隔离目录后缀");
        let root = std::env::temp_dir().join(format!("atlink-w20-{tag}-{suffix}"));
        let home = root.join("home");
        let state_dir = home.join(".atlink");
        assert_not_real_atlink(&root);
        assert_not_real_atlink(&home);
        assert_not_real_atlink(&state_dir);
        ensure_secure_dir_0700(&root).expect("创建隔离根目录");
        ensure_secure_dir_0700(&home).expect("创建隔离 HOME");
        ensure_secure_dir_0700(&state_dir).expect("创建隔离状态目录");
        Self {
            root,
            home,
            state_dir,
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn home(&self) -> &Path {
        &self.home
    }

    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }
}

impl Drop for IsolatedHome {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// 拒绝任何落在真实用户 `~/.atlink` 下的路径。
pub fn assert_not_real_atlink(path: &Path) {
    let Some(home) = std::env::var_os("HOME") else {
        return;
    };
    let real = PathBuf::from(home).join(".atlink");
    assert!(
        path != real && !path.starts_with(&real),
        "测试夹具禁止使用真实 ~/.atlink"
    );
}
