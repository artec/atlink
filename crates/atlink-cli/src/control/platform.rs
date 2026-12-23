//! 平台服务接口骨架。W15–W17 实现真实安装，W03 只提供替身，不注册启动项。

use super::{ControlError, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallSpec {
    pub launcher_path: String,
    pub config_root: String,
    pub login_start: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlatformStatus {
    pub installed: bool,
    pub running: bool,
    pub login_start: bool,
}

pub trait PlatformService {
    fn install(&mut self, spec: &InstallSpec) -> Result<()>;
    fn uninstall(&mut self) -> Result<()>;
    fn start(&mut self) -> Result<()>;
    fn stop(&mut self) -> Result<()>;
    fn status(&self) -> Result<PlatformStatus>;
    fn open_management_ui(&mut self) -> Result<()>;
}

/// 测试替身：只在内存记录调用，不写 LaunchAgent、计划任务或 systemd 单元。
#[derive(Debug, Default)]
pub struct TestPlatform {
    pub installed: bool,
    pub running: bool,
    pub login_start: bool,
    pub last_spec: Option<InstallSpec>,
    pub opened_ui: bool,
}

impl PlatformService for TestPlatform {
    fn install(&mut self, spec: &InstallSpec) -> Result<()> {
        if spec.launcher_path.is_empty() || spec.config_root.is_empty() {
            return Err(ControlError::new("invalid_install", "安装参数不完整"));
        }
        self.installed = true;
        self.login_start = spec.login_start;
        self.last_spec = Some(spec.clone());
        Ok(())
    }

    fn uninstall(&mut self) -> Result<()> {
        self.installed = false;
        self.running = false;
        self.login_start = false;
        self.last_spec = None;
        Ok(())
    }

    fn start(&mut self) -> Result<()> {
        if !self.installed {
            return Err(ControlError::new("not_installed", "尚未安装常驻服务"));
        }
        self.running = true;
        Ok(())
    }

    fn stop(&mut self) -> Result<()> {
        self.running = false;
        Ok(())
    }

    fn status(&self) -> Result<PlatformStatus> {
        Ok(PlatformStatus {
            installed: self.installed,
            running: self.running,
            login_start: self.login_start,
        })
    }

    fn open_management_ui(&mut self) -> Result<()> {
        self.opened_ui = true;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_platform_install_does_not_require_real_files() {
        let mut platform = TestPlatform::default();
        platform
            .install(&InstallSpec {
                launcher_path: "/tmp/atlink-launcher".into(),
                config_root: "/tmp/atlink-root".into(),
                login_start: true,
            })
            .unwrap();
        platform.start().unwrap();
        let status = platform.status().unwrap();
        assert!(status.installed && status.running && status.login_start);
        platform.uninstall().unwrap();
        assert!(!platform.status().unwrap().installed);
    }
}
