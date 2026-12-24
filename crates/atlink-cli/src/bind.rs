//! CLI 与连接页共用的绑定入口：先完成既有设备流，再按 Hub 能力登记电脑。

use atlink_client::{
    BindInteraction, BindOptions, BoundDeviceOutcome, perform_device_bind_with_registry,
};
use std::path::Path;

/// 绑定这台电脑。Hub 声明设备登记时写入 `device/`，并允许之后添加助手。
pub fn bind_and_register(
    opts: &BindOptions,
    interaction: &mut dyn BindInteraction,
    adapter_id: Option<&str>,
) -> Result<BoundDeviceOutcome, String> {
    let outcome = perform_device_bind_with_registry(opts, interaction, true)
        .map_err(|err| err.to_string())?;
    if let BoundDeviceOutcome::DeviceRegistry { instance_key, .. } = &outcome
        && let Some(adapter_id) = adapter_id
    {
        remember_first_adapter(&opts.state_dir, instance_key, adapter_id)?;
    }
    Ok(outcome)
}

/// 本机回环 Hub 允许 HTTP 绑定。官方域名仍走 HTTPS。
pub fn loopback_bind_allowed(hub_url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(hub_url) else {
        return false;
    };
    if parsed.scheme() != "http" || !parsed.username().is_empty() || parsed.password().is_some() {
        return false;
    }
    match parsed.host() {
        Some(url::Host::Domain(host)) => host.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip == std::net::Ipv4Addr::LOCALHOST,
        Some(url::Host::Ipv6(ip)) => ip == std::net::Ipv6Addr::LOCALHOST,
        None => false,
    }
}

pub fn bind_allow_loopback(hub_url: &str, explicit: bool) -> bool {
    explicit || loopback_bind_allowed(hub_url)
}

fn remember_first_adapter(root: &Path, instance_key: &str, adapter_id: &str) -> Result<(), String> {
    if crate::registry::record(adapter_id).is_none() {
        return Err("适配器不受支持".into());
    }
    crate::service::remember_instance_adapter(root, instance_key, adapter_id)
}
