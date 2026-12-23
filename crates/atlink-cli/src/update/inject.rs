//! 测试故障注入。生产路径默认全部关闭。

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FaultInject {
    #[default]
    None,
    NetworkInterrupt,
    DiskFull,
    CrashAfterSwitch,
    SelfCheckFail,
    OfflineHealthy,
}

impl FaultInject {
    pub fn parse(raw: &str) -> Self {
        match raw {
            "network" => Self::NetworkInterrupt,
            "disk-full" => Self::DiskFull,
            "crash-after-switch" => Self::CrashAfterSwitch,
            "self-check-fail" => Self::SelfCheckFail,
            "offline-healthy" => Self::OfflineHealthy,
            _ => Self::None,
        }
    }
}
