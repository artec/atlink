//! W21 本机联调：绑定后按 Hub 能力登记设备，并能为同一电脑启用多个真实适配器。

use atlink_cli::bind::{bind_and_register, loopback_bind_allowed};
use atlink_cli::service::{disable_assistant, enable_assistant};
use atlink_client::{
    BindConfirmPrompt, BindDisplayInfo, BindInteraction, BindOptions, ClientError,
    DeviceRegistrationRecord, instance_may_accept_work,
};
use atlink_core::wire::ClientSoftwareInfo;
use atlink_test_hub::PublicFixtureWorld;
use std::path::{Path, PathBuf};

struct AcceptSas;

impl BindInteraction for AcceptSas {
    fn show_device_code(&mut self, _info: &BindDisplayInfo) {}
    fn confirm_sas(&mut self, _prompt: &BindConfirmPrompt) -> Result<bool, ClientError> {
        Ok(true)
    }
}

fn bind_opts(world: &PublicFixtureWorld, state: PathBuf) -> BindOptions {
    BindOptions {
        hub_url: world.hub().hub_url(),
        state_dir: state,
        machine_label: "w21-mac".into(),
        software: ClientSoftwareInfo {
            name: "atlink-cli".into(),
            version: env!("CARGO_PKG_VERSION").into(),
        },
        allow_loopback: true,
        max_poll_attempts: 8,
        poll_interval_override_ms: Some(10),
    }
}

fn isolated_state(world: &PublicFixtureWorld, tag: &str) -> PathBuf {
    let dir = world.isolated_root().join(format!("w21-{tag}"));
    atlink_client::ensure_secure_dir_0700(&dir).unwrap();
    dir
}

fn project_dir(root: &Path) -> String {
    let dir = root.join("project");
    std::fs::create_dir_all(&dir).unwrap();
    dir.to_string_lossy().into_owned()
}

#[test]
fn old_hub_bind_stays_single_assistant() {
    let world = PublicFixtureWorld::start();
    let state = isolated_state(&world, "old");
    bind_and_register(&bind_opts(&world, state.clone()), &mut AcceptSas, None).unwrap();
    assert!(state.join("identity.json").is_file());
    assert!(!state.join("device").join("registration.json").exists());
    assert_eq!(world.hub().registry_device_count(), 0);
}

#[test]
fn registry_hub_bind_registers_one_computer() {
    let world = PublicFixtureWorld::start();
    world.hub().set_device_registry_enabled(true);
    let state = isolated_state(&world, "reg");
    bind_and_register(&bind_opts(&world, state.clone()), &mut AcceptSas, None).unwrap();
    let device = DeviceRegistrationRecord::load_from_state_dir(&state).unwrap();
    assert!(!device.unbound);
    assert!(device.add_assistants);
    assert_eq!(world.hub().registry_device_count(), 1);
    assert_eq!(world.hub().registry_active_assistant_count(), 1);
    assert!(instance_may_accept_work(&state, &device.first_instance_key));
}

#[test]
fn enable_three_adapters_on_one_registered_computer() {
    let world = PublicFixtureWorld::start();
    world.hub().set_device_registry_enabled(true);
    let state = isolated_state(&world, "three");
    bind_and_register(
        &bind_opts(&world, state.clone()),
        &mut AcceptSas,
        Some("codex"),
    )
    .unwrap();
    let project = project_dir(&state);
    enable_assistant(&state, "codex", "default", &project, true).unwrap();
    enable_assistant(&state, "claude", "default", &project, true).unwrap();
    enable_assistant(&state, "grok", "default", &project, true).unwrap();
    assert_eq!(world.hub().registry_device_count(), 1);
    assert_eq!(world.hub().registry_active_assistant_count(), 3);
    let keys = atlink_cli::service::enabled_instance_keys(&state);
    assert_eq!(keys.len(), 3);
    for key in keys {
        assert!(instance_may_accept_work(&state, &key));
        let spec = state
            .join("runtime")
            .join("workers")
            .join(&key)
            .join("worker-spec.json");
        assert!(spec.is_file(), "missing spec for {key}");
    }
}

#[test]
fn unknown_adapter_cannot_be_enabled() {
    let world = PublicFixtureWorld::start();
    world.hub().set_device_registry_enabled(true);
    let state = isolated_state(&world, "unknown");
    bind_and_register(&bind_opts(&world, state.clone()), &mut AcceptSas, None).unwrap();
    let err = enable_assistant(
        &state,
        "not-an-adapter",
        "default",
        &project_dir(&state),
        true,
    )
    .unwrap_err();
    assert!(err.contains("适配器"), "{err}");
    assert_eq!(world.hub().registry_active_assistant_count(), 1);
}

#[test]
fn disable_one_assistant_keeps_siblings() {
    let world = PublicFixtureWorld::start();
    world.hub().set_device_registry_enabled(true);
    let state = isolated_state(&world, "disable");
    bind_and_register(
        &bind_opts(&world, state.clone()),
        &mut AcceptSas,
        Some("codex"),
    )
    .unwrap();
    let project = project_dir(&state);
    enable_assistant(&state, "codex", "default", &project, true).unwrap();
    enable_assistant(&state, "claude", "default", &project, true).unwrap();
    disable_assistant(&state, "claude").unwrap();
    let enabled = atlink_cli::service::enabled_instance_keys(&state);
    assert_eq!(enabled.len(), 1);
    assert_eq!(world.hub().registry_active_assistant_count(), 2);
}

#[test]
fn loopback_hub_url_allows_local_bind() {
    assert!(loopback_bind_allowed("http://127.0.0.1:18080"));
    assert!(loopback_bind_allowed("http://localhost:18080"));
    assert!(!loopback_bind_allowed("https://link.at.cn"));
    assert!(!loopback_bind_allowed("http://example.com"));
}

#[test]
fn switching_after_web_removal_and_retrying_keeps_one_active_assistant() {
    use atlink_client::{InstanceEnablement, RegistryClientOptions, sync_revoked_assistants};
    let world = PublicFixtureWorld::start();
    world.hub().set_device_registry_enabled(true);
    let state = isolated_state(&world, "switch");
    bind_and_register(
        &bind_opts(&world, state.clone()),
        &mut AcceptSas,
        Some("grok"),
    )
    .unwrap();
    let project = project_dir(&state);
    let grok = enable_assistant(&state, "grok", "default", &project, true).unwrap();
    disable_assistant(&state, "grok").unwrap();
    let opts = RegistryClientOptions {
        hub_url: world.hub().hub_url(),
        state_dir: state.clone(),
        allow_loopback: true,
    };
    let remove = |key: &str| {
        let row = InstanceEnablement::load(&state, key).unwrap();
        world.hub().revoke_registry_assistant(&row.agent_id);
        assert_eq!(sync_revoked_assistants(&opts).unwrap(), [key]);
        assert!(InstanceEnablement::load(&state, key).unwrap().revoked);
    };
    remove(&grok);
    let enable = || enable_assistant(&state, "agy", "default", &project, true).unwrap();
    let old = enable();
    assert_ne!(old, grok);
    assert_eq!(enable(), old);
    remove(&old);
    let new = enable();
    assert_ne!(old, new);
    assert_eq!(enable(), new);
    assert_eq!(atlink_cli::service::enabled_instance_keys(&state), [new]);
    assert_eq!(world.hub().registry_device_count(), 1);
    assert_eq!(world.hub().registry_active_assistant_count(), 1);
}
