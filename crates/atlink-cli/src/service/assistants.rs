//! 在已登记电脑上启用或停用助手。只写实例凭据与启动说明，不改冻结控制契约以外的云端身份。

use super::spec::{WorkerSpec, discover_instance_keys, load_instance_spec, save_launch_spec};
use crate::control::{ConfigStore, InstanceConfig};
use crate::registry;
use atlink_client::{
    BoundIdentity, DeviceRegistrationRecord, InstanceEnablement, RegistryClientOptions,
    add_device_assistant, instance_may_accept_work,
};
use std::path::Path;

pub fn enable_assistant(
    root: &Path,
    adapter_id: &str,
    project_id: &str,
    project_dir: &str,
    allow_loopback: bool,
) -> Result<String, String> {
    let record = registry::record(adapter_id).ok_or_else(|| "适配器不受支持".to_string())?;
    if !Path::new(project_dir).is_absolute() {
        return Err("项目目录必须是绝对路径".into());
    }
    let device = DeviceRegistrationRecord::load_from_state_dir(root).map_err(|err| match err {
        atlink_client::ClientError::MissingCredentials(_) => {
            "这台电脑尚未绑定账号，请先在终端运行 `npx @artec/atlink bind` 完成绑定。".to_string()
        }
        other => other.to_string(),
    })?;
    if device.unbound {
        return Err("这台电脑已经解除连接".into());
    }
    let instance_key = resolve_enable_key(root, adapter_id, allow_loopback, &device)?;
    let (command, args) = launch_command(record.id, record.command)?;
    let spec = WorkerSpec {
        projects: vec![],
        approval_timeout_secs: 180,
        assistant_alias: String::new(),
        project_id: project_id.to_string(),
        project_dir: project_dir.to_string(),
        command,
        args,
        allow_loopback: allow_loopback || hub_is_loopback(root),
        instance_key: instance_key.clone(),
        adapter_id: adapter_id.to_string(),
    };
    save_launch_spec(root, &spec).map_err(|err| err.to_string())?;
    remember_instance_adapter(root, &instance_key, adapter_id)?;
    set_enabled(root, &instance_key, true)?;
    Ok(instance_key)
}

pub fn disable_assistant(root: &Path, adapter_id: &str) -> Result<String, String> {
    let key =
        instance_key_for_adapter(root, adapter_id).ok_or_else(|| "还没有这个助手".to_string())?;
    set_enabled(root, &key, false)?;
    set_config_enabled(root, &key, false)?;
    Ok(key)
}

pub fn enabled_instance_keys(root: &Path) -> Vec<String> {
    discover_instance_keys(root)
        .into_iter()
        .filter(|key| instance_may_accept_work(root, key))
        .collect()
}

pub fn remember_instance_adapter(
    root: &Path,
    instance_key: &str,
    adapter_id: &str,
) -> Result<(), String> {
    let store = ConfigStore::open(root).map_err(|err| err.to_string())?;
    let mut cfg = store.load_or_default().map_err(|err| err.to_string())?;
    if let Some(existing) = cfg
        .instances
        .iter_mut()
        .find(|item| item.instance_key == instance_key)
    {
        existing.adapter_id = adapter_id.to_string();
        existing.enabled = true;
    } else {
        cfg.instances.push(InstanceConfig {
            instance_key: instance_key.to_string(),
            adapter_id: adapter_id.to_string(),
            enabled: true,
        });
    }
    store_config(root, cfg)
}

fn set_config_enabled(root: &Path, instance_key: &str, enabled: bool) -> Result<(), String> {
    let store = ConfigStore::open(root).map_err(|err| err.to_string())?;
    let mut cfg = store.load_or_default().map_err(|err| err.to_string())?;
    drop(store);
    let Some(existing) = cfg
        .instances
        .iter_mut()
        .find(|item| item.instance_key == instance_key)
    else {
        return Ok(());
    };
    existing.enabled = enabled;
    store_config(root, cfg)
}

fn store_config(root: &Path, mut cfg: crate::control::ServiceConfig) -> Result<(), String> {
    let store = ConfigStore::open(root).map_err(|err| err.to_string())?;
    let expected = cfg.revision;
    cfg.revision = expected.saturating_add(1);
    store
        .save_if_revision(expected, cfg)
        .map(|_| ())
        .map_err(|err| err.to_string())
}

fn resolve_enable_key(
    root: &Path,
    adapter_id: &str,
    allow_loopback: bool,
    device: &DeviceRegistrationRecord,
) -> Result<String, String> {
    if let Some(key) = instance_key_for_adapter(root, adapter_id) {
        return Ok(key);
    }
    if first_instance_unassigned(root, &device.first_instance_key) {
        return Ok(device.first_instance_key.clone());
    }
    add_assistant_instance(root, device, allow_loopback)
}

fn add_assistant_instance(
    root: &Path,
    device: &DeviceRegistrationRecord,
    allow_loopback: bool,
) -> Result<String, String> {
    if !device.add_assistants {
        return Err("当前授权不允许添加助手".into());
    }
    let first = BoundIdentity::load_from_dir(
        &atlink_client::instance_dir(root, &device.first_instance_key)
            .map_err(|e| e.to_string())?,
    )
    .or_else(|_| BoundIdentity::load_from_dir(root))
    .map_err(|err| err.to_string())?;
    let opts = RegistryClientOptions {
        hub_url: device.hub_url.clone(),
        state_dir: root.to_path_buf(),
        allow_loopback: allow_loopback || crate::bind::loopback_bind_allowed(&device.hub_url),
    };
    let added = add_device_assistant(&opts, &first).map_err(|err| err.to_string())?;
    instance_key_for_agent(root, &added.agent_id).ok_or_else(|| "添加助手后找不到实例".into())
}

pub(super) fn instance_is_revoked(root: &Path, instance_key: &str) -> bool {
    InstanceEnablement::load(root, instance_key)
        .ok()
        .is_some_and(|row| row.revoked)
}

pub fn first_instance_unassigned(root: &Path, first_key: &str) -> bool {
    !first_key.is_empty()
        && !instance_is_revoked(root, first_key)
        && adapter_from_config(root, first_key).is_none()
        && load_instance_spec(root, first_key)
            .map(|spec| spec.adapter_id.is_empty())
            .unwrap_or(true)
}

/// 返回已通过 `atlink bind` 登记但尚未指派任何助手、未吊销且仍有令牌的首实例 key。
pub fn unassigned_first_instance_key(root: &Path) -> Option<String> {
    let device = DeviceRegistrationRecord::load_from_state_dir(root).ok()?;
    if device.unbound || device.registration_blocked {
        return None;
    }
    if !first_instance_unassigned(root, &device.first_instance_key) {
        return None;
    }
    let dir = atlink_client::instance_dir(root, &device.first_instance_key).ok()?;
    let identity = BoundIdentity::load_from_dir(&dir).ok()?;
    identity
        .require_agent_token()
        .ok()
        .map(|_| device.first_instance_key)
}

pub fn instance_key_for_adapter(root: &Path, adapter_id: &str) -> Option<String> {
    if adapter_id.is_empty() {
        return None;
    }
    for key in discover_instance_keys(root) {
        if InstanceEnablement::load(root, &key)
            .ok()
            .is_some_and(|row| row.revoked)
        {
            continue;
        }
        if load_instance_spec(root, &key).is_some_and(|spec| spec.adapter_id == adapter_id) {
            return Some(key);
        }
        if adapter_from_config(root, &key).as_deref() == Some(adapter_id) {
            return Some(key);
        }
    }
    None
}

/// 包含已吊销实例。重新绑定要写回原来的目录，不能因为已吊销就当成没有这个助手。
pub fn instance_key_for_adapter_including_revoked(root: &Path, adapter_id: &str) -> Option<String> {
    if let Some(key) = instance_key_for_adapter(root, adapter_id) {
        return Some(key);
    }
    if adapter_id.is_empty() {
        return None;
    }
    for key in discover_instance_keys(root) {
        if load_instance_spec(root, &key).is_some_and(|spec| spec.adapter_id == adapter_id) {
            return Some(key);
        }
        if adapter_from_config(root, &key).as_deref() == Some(adapter_id) {
            return Some(key);
        }
    }
    None
}

fn adapter_from_config(root: &Path, instance_key: &str) -> Option<String> {
    ConfigStore::open(root)
        .ok()?
        .load_or_default()
        .ok()?
        .instances
        .into_iter()
        .find(|item| item.instance_key == instance_key)
        .map(|item| item.adapter_id)
}

fn instance_key_for_agent(root: &Path, agent_id: &str) -> Option<String> {
    discover_instance_keys(root).into_iter().find(|key| {
        InstanceEnablement::load(root, key)
            .ok()
            .is_some_and(|row| row.agent_id == agent_id)
    })
}

fn set_enabled(root: &Path, instance_key: &str, enabled: bool) -> Result<(), String> {
    let mut row = InstanceEnablement::load(root, instance_key).map_err(|err| err.to_string())?;
    row.enabled = enabled;
    row.save(root).map_err(|err| err.to_string())
}

fn launch_command(adapter_id: &str, command: &str) -> Result<(String, Vec<String>), String> {
    let spec = registry::detect_specs()
        .into_iter()
        .find(|item| item.id == adapter_id)
        .ok_or_else(|| "适配器不受支持".to_string())?;
    let mut args: Vec<String> = spec.args.iter().map(|arg| (*arg).to_string()).collect();
    if adapter_id == "codex" && crate::codex::shared_available() {
        args.push("proxy".into());
    }
    Ok((resolve_program(command), args))
}

fn hub_is_loopback(root: &Path) -> bool {
    DeviceRegistrationRecord::load_from_state_dir(root)
        .ok()
        .is_some_and(|device| crate::bind::loopback_bind_allowed(&device.hub_url))
}

fn resolve_program(command: &str) -> String {
    if Path::new(command).is_absolute() {
        return command.to_string();
    }
    find_on_path(command).unwrap_or_else(|| command.to_string())
}

fn find_on_path(name: &str) -> Option<String> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate.to_string_lossy().into_owned());
        }
    }
    None
}
