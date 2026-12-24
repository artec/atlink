//! CLI 与连接页共用的绑定入口：先完成既有设备流，再按 Hub 能力登记电脑。

use atlink_client::{
    BindInteraction, BindOptions, BoundDeviceOutcome, BoundIdentity, DeviceRegistrationRecord,
    RegistryClientOptions, add_assistant_for_registered_device, is_device_auth_revoked,
    mark_device_unbound_locally, perform_device_bind_with_registry,
};
use std::path::Path;

/// 绑定这台电脑。未登记时走既有设备流并按 Hub 能力登记电脑；
/// 已登记时绝不把游离的独立绑定塞进已有实例目录，而是经云端设备登记接口颁发新受管助手。
pub fn bind_and_register(
    opts: &BindOptions,
    interaction: &mut dyn BindInteraction,
    adapter_id: Option<&str>,
) -> Result<BoundDeviceOutcome, String> {
    if let Some(adapter) = adapter_id
        && crate::registry::record(adapter).is_none()
    {
        return Err("适配器不受支持".into());
    }
    if let Some(existing) = active_registered_device(&opts.state_dir)
        && let Some(outcome) = reuse_or_add_on_registered_device(opts, &existing, adapter_id)?
    {
        return Ok(outcome);
    }
    let outcome = perform_device_bind_with_registry(opts, interaction, true)
        .map_err(|err| err.to_string())?;
    if let BoundDeviceOutcome::DeviceRegistry { instance_key, .. } = &outcome
        && let Some(adapter) = adapter_id
    {
        remember_first_adapter(&opts.state_dir, instance_key, adapter)?;
    }
    Ok(outcome)
}

fn active_registered_device(root: &Path) -> Option<DeviceRegistrationRecord> {
    DeviceRegistrationRecord::load_from_state_dir(root)
        .ok()
        .filter(|device| !device.unbound && !device.registration_blocked)
}

fn reuse_or_add_on_registered_device(
    opts: &BindOptions,
    existing: &DeviceRegistrationRecord,
    adapter_id: Option<&str>,
) -> Result<Option<BoundDeviceOutcome>, String> {
    if let Some(adapter) = adapter_id {
        if let Some(key) = crate::service::instance_key_for_adapter(&opts.state_dir, adapter)
            && let Some(identity) = load_live_instance_identity(&opts.state_dir, &key)
        {
            return Ok(Some(BoundDeviceOutcome::DeviceRegistry {
                identity,
                device: existing.clone(),
                instance_key: key,
            }));
        }
        if let Some(first_key) = crate::service::unassigned_first_instance_key(&opts.state_dir)
            && let Some(identity) = load_live_instance_identity(&opts.state_dir, &first_key)
        {
            remember_first_adapter(&opts.state_dir, &first_key, adapter)?;
            return Ok(Some(BoundDeviceOutcome::DeviceRegistry {
                identity,
                device: existing.clone(),
                instance_key: first_key,
            }));
        }
    } else if any_live_instance(&opts.state_dir) {
        return Err(
            "这台电脑已经接入账号，不能直接覆盖现有助手；如需重新绑定整台电脑，请先解绑。".into(),
        );
    }
    add_managed_assistant_or_clear_unbound(opts, existing, adapter_id)
}

fn add_managed_assistant_or_clear_unbound(
    opts: &BindOptions,
    existing: &DeviceRegistrationRecord,
    adapter_id: Option<&str>,
) -> Result<Option<BoundDeviceOutcome>, String> {
    let reg_opts = RegistryClientOptions {
        hub_url: existing.hub_url.clone(),
        state_dir: opts.state_dir.clone(),
        allow_loopback: opts.allow_loopback || loopback_bind_allowed(&existing.hub_url),
    };
    match add_assistant_for_registered_device(&reg_opts) {
        Ok((device, identity, new_key)) => {
            if let Some(adapter) = adapter_id {
                remember_first_adapter(&opts.state_dir, &new_key, adapter)?;
            }
            Ok(Some(BoundDeviceOutcome::DeviceRegistry {
                identity,
                device,
                instance_key: new_key,
            }))
        }
        Err(err) if is_device_auth_revoked(&err) => {
            mark_device_unbound_locally(&opts.state_dir).map_err(|e| e.to_string())?;
            Ok(None)
        }
        Err(err) => Err(err.to_string()),
    }
}

fn load_live_instance_identity(root: &Path, instance_key: &str) -> Option<BoundIdentity> {
    let dir = atlink_client::credential_dir(root, Some(instance_key)).ok()?;
    let identity = BoundIdentity::load_from_dir(&dir).ok()?;
    identity.require_agent_token().ok()?;
    Some(identity)
}

fn any_live_instance(root: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(atlink_client::instances_dir(root)) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let key = entry.file_name().to_string_lossy().into_owned();
        !atlink_client::InstanceEnablement::load(root, &key)
            .ok()
            .is_some_and(|row| row.revoked)
            && load_live_instance_identity(root, &key).is_some()
    })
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

/// 附件拉取沿用客户端围栏。只有显式回环开关才接受本机 `http://`，其他 `http://` 一律拒绝。
pub fn attachment_hub_allowed(hub_url: &str, allow_loopback: bool) -> bool {
    let fence = if allow_loopback {
        atlink_core::DomainFence::for_loopback_testing(hub_url)
    } else {
        atlink_core::DomainFence::new(hub_url)
    };
    let Ok(fence) = fence else {
        return false;
    };
    let endpoint = format!("{}/link/v0/attachments/pull", hub_url.trim_end_matches('/'));
    fence.validate_machine_http_endpoint(&endpoint).is_ok()
}

fn remember_first_adapter(root: &Path, instance_key: &str, adapter_id: &str) -> Result<(), String> {
    if crate::registry::record(adapter_id).is_none() {
        return Err("适配器不受支持".into());
    }
    crate::service::remember_instance_adapter(root, instance_key, adapter_id)
}

#[cfg(test)]
mod tests {
    use super::{attachment_hub_allowed, bind_and_register};
    use crate::registry::{self, LaunchPlan};
    use crate::service::{first_instance_unassigned, remember_instance_adapter};
    use atlink_client::{
        BindConfirmPrompt, BindDisplayInfo, BindInteraction, BindOptions, BoundDeviceOutcome,
        BoundIdentity, ClientError, DeviceRegistrationRecord, InstanceEnablement,
        RegistryClientOptions, ensure_secure_dir_0700, instance_dir, instance_may_accept_work,
        revoke_device_assistant, unbind_registered_device,
    };
    use atlink_core::wire::ClientSoftwareInfo;
    use atlink_core::{
        AssuranceLevel, Ed25519KeyPair, RedactedSecret, TrustedKeyRing, TrustedOwnerKey,
    };
    use atlink_test_hub::PublicFixtureWorld;
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD as BASE64;
    use std::fs;
    use std::path::{Path, PathBuf};

    struct PanicBindUi;
    impl BindInteraction for PanicBindUi {
        fn show_device_code(&mut self, _info: &BindDisplayInfo) {}
        fn confirm_sas(&mut self, _prompt: &BindConfirmPrompt) -> Result<bool, ClientError> {
            panic!("已登记设备不应直接进入独立设备流覆盖现有助手")
        }
    }

    struct AcceptBindUi;
    impl BindInteraction for AcceptBindUi {
        fn show_device_code(&mut self, _info: &BindDisplayInfo) {}
        fn confirm_sas(&mut self, _prompt: &BindConfirmPrompt) -> Result<bool, ClientError> {
            Ok(true)
        }
    }

    #[test]
    fn attachment_fence_allows_only_explicit_loopback() {
        assert!(attachment_hub_allowed("http://127.0.0.1:8080", true));
        assert!(!attachment_hub_allowed("http://127.0.0.1:8080", false));
        assert!(!attachment_hub_allowed("http://example.com", true));
        assert!(attachment_hub_allowed("https://link.example.test", false));
    }

    #[test]
    fn unassigned_first_instance_from_bind_is_claimed_once_and_blocks_second_adapter() {
        let root = temp_root("claim-first");
        seed_device(&root, "inst-first-0001", "ag-first", true);
        let dir = instance_dir(&root, "inst-first-0001").unwrap();
        identity("ag-first", "tok-first").save_to_dir(&dir).unwrap();
        InstanceEnablement {
            instance_key: "inst-first-0001".into(),
            agent_id: "ag-first".into(),
            enabled: true,
            revoked: false,
        }
        .save(&root)
        .unwrap();

        assert_eq!(
            registry::launch_plan(&root, "codex").unwrap(),
            LaunchPlan::ClaimFirst("inst-first-0001".into())
        );
        let cred = registry::run_state_dir(&root, "codex", None).unwrap();
        assert_eq!(cred, dir);
        assert_eq!(
            registry::launch_plan(&root, "codex").unwrap(),
            LaunchPlan::Ready(Some("inst-first-0001".into()))
        );
        let err = registry::run_state_dir(&root, "claude", None).unwrap_err();
        assert!(err.contains("不能使用另一位助手"), "{err}");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn revoked_first_instance_is_never_treated_as_unassigned() {
        let root = temp_root("revoked-first");
        seed_device(&root, "inst-first-rev", "ag-rev", true);
        let dir = instance_dir(&root, "inst-first-rev").unwrap();
        identity("ag-rev", "tok-rev").save_to_dir(&dir).unwrap();
        InstanceEnablement {
            instance_key: "inst-first-rev".into(),
            agent_id: "ag-rev".into(),
            enabled: false,
            revoked: true,
        }
        .save(&root)
        .unwrap();

        assert!(!first_instance_unassigned(&root, "inst-first-rev"));
        assert!(registry::run_state_dir(&root, "codex", None).is_err());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn switched_assistant_does_not_borrow_other_identity() {
        let root = temp_root("borrow");
        seed_instance(&root, "inst-key-0011", "codex", "tok-codex-only", false);
        let err = registry::launch_plan(&root, "claude").unwrap_err();
        assert!(err.contains("不能使用另一位助手"), "{err}");
        let run_err = registry::run_state_dir(&root, "claude", None).unwrap_err();
        assert!(run_err.contains("不能使用另一位助手"), "{run_err}");
        let cred = registry::run_state_dir(&root, "codex", None).unwrap();
        assert_eq!(cred, instance_dir(&root, "inst-key-0011").unwrap());
        assert!(!root.join("identity.json").exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn cli_bind_refuses_to_overwrite_live_registered_assistant() {
        let root = temp_root("no-clobber");
        seed_device(&root, "inst-key-0021", "ag-live", true);
        seed_instance(&root, "inst-key-0021", "codex", "tok-live-keep", false);
        let opts = sample_bind_opts("https://link.example.test", root.clone(), false);
        let mut ui = PanicBindUi;
        let err = bind_and_register(&opts, &mut ui, None).unwrap_err();
        assert!(err.contains("不能直接覆盖现有助手"), "{err}");
        let stored =
            BoundIdentity::load_from_dir(&instance_dir(&root, "inst-key-0021").unwrap()).unwrap();
        assert_eq!(
            stored
                .require_agent_token()
                .unwrap()
                .expose_for_bearer_header(),
            "tok-live-keep"
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn revoked_codex_directory_is_never_reused_by_claude() {
        let root = temp_root("no-hijack-revoked");
        seed_device(&root, "inst-key-0031", "ag-codex-rev", false);
        seed_instance(&root, "inst-key-0031", "codex", "tok-old", true);
        let opts = sample_bind_opts("https://link.example.test", root.clone(), false);
        let mut ui = PanicBindUi;
        let err = bind_and_register(&opts, &mut ui, Some("claude")).unwrap_err();
        assert!(err.contains("不允许添加助手"), "{err}");
        let row = InstanceEnablement::load(&root, "inst-key-0031").unwrap();
        assert!(row.revoked);
        assert_eq!(row.agent_id, "ag-old");
        assert!(!root.join("identity.json").exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn revoked_assistant_reconnects_under_same_device_and_unbind_kills_it() {
        let world = PublicFixtureWorld::start();
        world.hub().set_device_registry_enabled(true);
        let root = world.isolated_root().join("bind-e2e");
        ensure_secure_dir_0700(&root).unwrap();
        let opts = sample_bind_opts(&world.hub().hub_url(), root.clone(), true);

        // 1. 首次 `atlink bind`（无 adapter_id）：未指派首实例落盘，根目录不留 identity.json。
        let first_outcome = bind_and_register(&opts, &mut AcceptBindUi, None).unwrap();
        let BoundDeviceOutcome::DeviceRegistry {
            identity: first_id,
            device: first_dev,
            instance_key: first_key,
        } = first_outcome
        else {
            panic!("应进入设备登记模式");
        };
        assert!(!root.join("identity.json").exists());

        // 2. 真实 `atlink run -- codex` 认领首实例，随后 `claude` 禁止借用。
        let claimed = registry::run_state_dir(&root, "codex", None).unwrap();
        assert_eq!(claimed, instance_dir(&root, &first_key).unwrap());
        assert!(registry::run_state_dir(&root, "claude", None).is_err());

        // 3. 吊销首个助手后重连：须走同一 deviceId 颁发新实例，不复写旧目录、不留根明文。
        let reg_opts = RegistryClientOptions {
            hub_url: world.hub().hub_url(),
            state_dir: root.clone(),
            allow_loopback: true,
        };
        revoke_device_assistant(&reg_opts, &first_id.agent_id, &first_key).unwrap();
        assert!(!instance_may_accept_work(&root, &first_key));
        assert_eq!(world.hub().registry_active_assistant_count(), 0);

        let reconnected = bind_and_register(&opts, &mut PanicBindUi, Some("codex")).unwrap();
        let BoundDeviceOutcome::DeviceRegistry {
            identity: second_id,
            device: second_dev,
            instance_key: second_key,
        } = reconnected
        else {
            panic!("重连应维持设备登记");
        };
        assert_eq!(second_dev.device_id, first_dev.device_id);
        assert_ne!(second_key, first_key);
        assert_ne!(second_id.agent_id, first_id.agent_id);
        assert!(!root.join("identity.json").exists());
        assert!(instance_may_accept_work(&root, &second_key));
        assert_eq!(world.hub().registry_active_assistant_count(), 1);
        assert_eq!(
            registry::run_state_dir(&root, "codex", None).unwrap(),
            instance_dir(&root, &second_key).unwrap()
        );

        // 4. 整机解绑必须同时吊销重连后的新实例，并清掉本机所有残余令牌（不得穿透或残留明文）。
        let second_token = second_id
            .require_agent_token()
            .unwrap()
            .expose_for_bearer_header()
            .to_string();
        unbind_registered_device(&reg_opts).unwrap();
        assert_eq!(world.hub().registry_device_count(), 0);
        assert_eq!(world.hub().registry_active_assistant_count(), 0);
        assert!(!instance_may_accept_work(&root, &second_key));
        assert!(
            !tree_contains(&root, second_token.as_bytes()),
            "整机解绑后状态目录不得残留旧助手令牌"
        );

        // 5. 整机解绑后显式重新绑定可干净登记新设备，不被旧实例或旧登记意图干扰。
        let rebound = bind_and_register(&opts, &mut AcceptBindUi, Some("codex")).unwrap();
        let BoundDeviceOutcome::DeviceRegistry {
            device: fresh_dev,
            instance_key: fresh_key,
            ..
        } = rebound
        else {
            panic!("解绑后重绑应登记新设备");
        };
        assert_ne!(fresh_dev.device_id, first_dev.device_id);
        assert_ne!(fresh_key, second_key);
        assert_eq!(world.hub().registry_device_count(), 1);
        assert_eq!(world.hub().registry_active_assistant_count(), 1);
        assert_eq!(
            registry::run_state_dir(&root, "codex", None).unwrap(),
            instance_dir(&root, &fresh_key).unwrap()
        );
    }

    fn tree_contains(root: &Path, needle: &[u8]) -> bool {
        fn walk(path: &Path, needle: &[u8], hit: &mut bool) {
            if *hit || !path.exists() {
                return;
            }
            if path.is_file() {
                if fs::read(path)
                    .ok()
                    .is_some_and(|b| b.windows(needle.len()).any(|w| w == needle))
                {
                    *hit = true;
                }
                return;
            }
            if let Ok(entries) = fs::read_dir(path) {
                for entry in entries.flatten() {
                    walk(&entry.path(), needle, hit);
                }
            }
        }
        let mut hit = false;
        walk(root, needle, &mut hit);
        hit
    }

    fn sample_bind_opts(hub_url: &str, state_dir: PathBuf, allow_loopback: bool) -> BindOptions {
        BindOptions {
            hub_url: hub_url.into(),
            state_dir,
            machine_label: "test-host".into(),
            software: ClientSoftwareInfo {
                name: "atlink".into(),
                version: "0.2.1".into(),
            },
            allow_loopback,
            max_poll_attempts: 5,
            poll_interval_override_ms: Some(10),
        }
    }

    fn temp_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "atlink-bind-{tag}-{}-{}",
            std::process::id(),
            atlink_client::generate_random_hex_id(4).unwrap()
        ));
        let _ = fs::remove_dir_all(&dir);
        ensure_secure_dir_0700(&dir).unwrap();
        dir
    }

    fn seed_device(root: &Path, first_key: &str, first_agent_id: &str, add_assistants: bool) {
        let (pkcs8, _) = Ed25519KeyPair::generate().unwrap();
        DeviceRegistrationRecord {
            hub_url: "https://link.example.test".into(),
            discovery_url: "https://link.example.test/link/v0/endpoint".into(),
            device_id: "dev-test-01".into(),
            device_token: Some(RedactedSecret::new("dtok-test-01")),
            device_signing_pkcs8_base64: RedactedSecret::new(BASE64.encode(pkcs8.expose_bytes())),
            add_assistants,
            first_agent_id: first_agent_id.into(),
            first_instance_key: first_key.into(),
            unbound: false,
            registration_blocked: false,
        }
        .save_to_state_dir(root)
        .unwrap();
    }

    fn seed_instance(root: &Path, key: &str, adapter: &str, token: &str, revoked: bool) {
        let dir = instance_dir(root, key).unwrap();
        let mut id = identity("ag-old", token);
        if revoked {
            id.agent_token = None;
        }
        id.save_to_dir(&dir).unwrap();
        InstanceEnablement {
            instance_key: key.to_string(),
            agent_id: "ag-old".into(),
            enabled: !revoked,
            revoked,
        }
        .save(root)
        .unwrap();
        remember_instance_adapter(root, key, adapter).unwrap();
    }

    fn identity(agent_id: &str, token: &str) -> BoundIdentity {
        let (pkcs8, _) = Ed25519KeyPair::generate().unwrap();
        let owner = Ed25519KeyPair::from_seed(&[0x55; 32]).unwrap();
        BoundIdentity {
            hub_url: "https://link.example.test".into(),
            discovery_url: "https://link.example.test/link/v0/endpoint".into(),
            agent_id: agent_id.into(),
            agent_token: Some(RedactedSecret::new(token)),
            ledger_id: "ledger-rebind".into(),
            instance_id: "instance-rebind".into(),
            host_signing_pkcs8_base64: RedactedSecret::new(BASE64.encode(pkcs8.expose_bytes())),
            keyring: TrustedKeyRing::with_anchor(TrustedOwnerKey {
                key_id: owner.public_key().default_key_id(),
                public_key: owner.public_key(),
                assurance_level: AssuranceLevel::Aal1HubHosted,
            }),
        }
    }
}
