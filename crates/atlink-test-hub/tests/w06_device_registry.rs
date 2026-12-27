//! W06：测试 Hub 设备登记、回包丢失、恢复、换钥冲突、旧 Hub 与撤销后重启。

use atlink_client::{
    BindConfirmPrompt, BindDisplayInfo, BindInteraction, BindOptions, BoundIdentity, ClientError,
    DeviceRegistrationRecord, RegistryClientOptions, add_device_assistant,
    finish_bind_with_optional_registry, instance_dir, instance_may_accept_work,
    load_worker_identity, perform_device_bind, recover_device_assistant,
    register_device_after_bind, resume_pending_registry, revoke_device_assistant,
    sync_revoked_assistants, worker_assistant_materials,
};
use atlink_core::wire::{AssistantCardinality, ClientSoftwareInfo};
use atlink_test_hub::PublicFixtureWorld;
use serde_json::{Value, json};
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;

struct AcceptSas;

impl BindInteraction for AcceptSas {
    fn show_device_code(&mut self, _info: &BindDisplayInfo) {}
    fn confirm_sas(&mut self, _prompt: &BindConfirmPrompt) -> Result<bool, ClientError> {
        Ok(true)
    }
}

fn bind_opts(world: &PublicFixtureWorld, state_dir: std::path::PathBuf) -> BindOptions {
    BindOptions {
        hub_url: world.hub().hub_url(),
        state_dir,
        machine_label: "office-mac".into(),
        software: ClientSoftwareInfo {
            name: "w06".into(),
            version: env!("CARGO_PKG_VERSION").into(),
        },
        allow_loopback: true,
        max_poll_attempts: 5,
        poll_interval_override_ms: Some(10),
    }
}

fn registry_opts(
    world: &PublicFixtureWorld,
    state_dir: std::path::PathBuf,
) -> RegistryClientOptions {
    RegistryClientOptions {
        hub_url: world.hub().hub_url(),
        state_dir,
        allow_loopback: true,
    }
}

fn client_state(world: &PublicFixtureWorld, tag: &str) -> std::path::PathBuf {
    let dir = world.isolated_root().join(format!("client-{tag}"));
    atlink_client::ensure_secure_dir_0700(&dir).unwrap();
    dir
}

fn bind_first(world: &PublicFixtureWorld, state: &std::path::Path) -> BoundIdentity {
    perform_device_bind(&bind_opts(world, state.to_path_buf()), &mut AcceptSas).unwrap()
}

fn post_json(url: &str, bearer: Option<&str>, body: &serde_json::Value) -> (u16, String) {
    let host = url.trim_start_matches("http://");
    let (addr, path) = host.split_once('/').unwrap();
    let mut stream = TcpStream::connect(addr).unwrap();
    let payload = body.to_string();
    let mut req = format!(
        "POST /{path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
        payload.len()
    );
    if let Some(token) = bearer {
        req.push_str(&format!("Authorization: Bearer {token}\r\n"));
    }
    req.push_str("\r\n");
    req.push_str(&payload);
    stream.write_all(req.as_bytes()).unwrap();
    let mut buf = String::new();
    stream.read_to_string(&mut buf).unwrap();
    let status = buf
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let body = buf.split("\r\n\r\n").nth(1).unwrap_or("").to_string();
    (status, body)
}

#[test]
fn old_hub_without_capability_keeps_single_assistant_bind() {
    let world = PublicFixtureWorld::start();
    let state = client_state(&world, "old-hub");
    let identity = bind_first(&world, &state);
    let opts = registry_opts(&world, state.clone());
    assert_eq!(
        atlink_client::probe_hub_capabilities(&opts).unwrap(),
        AssistantCardinality::SingleAssistant
    );
    let outcome = finish_bind_with_optional_registry(&opts, identity.clone(), true).unwrap();
    match outcome {
        atlink_client::BoundDeviceOutcome::SingleAssistant { identity: kept } => {
            assert_eq!(kept.agent_id, identity.agent_id);
        }
        atlink_client::BoundDeviceOutcome::DeviceRegistry { .. } => {
            panic!("老 Hub 不得进入设备登记");
        }
    }
    assert!(!state.join("device").join("registration.json").exists());
    assert_eq!(world.hub().registry_device_count(), 0);
}

#[test]
fn register_lost_response_retry_keeps_one_device() {
    let world = PublicFixtureWorld::start();
    world.hub().set_device_registry_enabled(true);
    let state = client_state(&world, "lost-reg");
    let identity = bind_first(&world, &state);
    world.hub().drop_next_registry_response();
    let opts = registry_opts(&world, state.clone());
    let (device, instance_key) = register_device_after_bind(&opts, &identity, true).unwrap();
    assert_eq!(world.hub().registry_device_count(), 1);
    assert_eq!(world.hub().registry_active_assistant_count(), 1);
    assert!(instance_may_accept_work(&state, &instance_key));
    let again = register_device_after_bind(&opts, &identity, true).unwrap();
    assert_eq!(again.0.device_id, device.device_id);
    assert_eq!(world.hub().registry_device_count(), 1);
}

#[test]
fn crash_after_intent_resumes_same_instance() {
    let world = PublicFixtureWorld::start();
    world.hub().set_device_registry_enabled(true);
    let state = client_state(&world, "crash");
    let identity = bind_first(&world, &state);
    let opts = registry_opts(&world, state.clone());
    let (_device, instance_key) = register_device_after_bind(&opts, &identity, true).unwrap();
    let added = add_device_assistant(&opts, &identity).unwrap();
    let added_key = fs::read_dir(state.join("instances"))
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .find(|k| k != &instance_key)
        .unwrap();
    let intent_path = instance_dir(&state, &added_key)
        .unwrap()
        .join("intent.json");
    let mut intent: atlink_client::RegistryIntent =
        serde_json::from_slice(&fs::read(&intent_path).unwrap()).unwrap();
    intent.enabled = false;
    fs::write(&intent_path, serde_json::to_vec_pretty(&intent).unwrap()).unwrap();
    let enable_path = instance_dir(&state, &added_key)
        .unwrap()
        .join("enablement.json");
    let _ = fs::remove_file(&enable_path);
    assert!(!instance_may_accept_work(&state, &added_key));
    let resumed = resume_pending_registry(&opts, &identity).unwrap().unwrap();
    assert_eq!(resumed.agent_id, added.agent_id);
    assert_eq!(world.hub().registry_active_assistant_count(), 2);
    assert!(instance_may_accept_work(&state, &added_key));
}

#[test]
fn rebind_after_failed_registration_discards_stale_pending_intent() {
    let world = PublicFixtureWorld::start();
    world.hub().set_device_registry_enabled(true);
    let state = client_state(&world, "stale-intent");
    let old_identity = bind_first(&world, &state);
    let stale_key = atlink_client::generate_random_hex_id(16).unwrap();
    let stale = atlink_client::RegistryIntent {
        kind: atlink_client::RegistryIntentKind::Register,
        instance_key: stale_key.clone(),
        idempotency_key: atlink_client::generate_random_hex_id(16).unwrap(),
        ledger_id: old_identity.ledger_id.clone(),
        instance_id: old_identity.instance_id.clone(),
        host_signing_pkcs8_base64: old_identity.host_signing_pkcs8_base64.clone(),
        device_signing_pkcs8_base64: Some(old_identity.host_signing_pkcs8_base64.clone()),
        first_agent_id: Some(old_identity.agent_id.clone()),
        add_assistants: true,
        device_id: None,
        enabled: false,
        revoked: false,
    };
    stale.persist(&state).unwrap();
    let mut stale_instance = stale.clone();
    stale_instance.kind = atlink_client::RegistryIntentKind::Add;
    stale_instance.persist(&state).unwrap();

    let fresh_identity = bind_first(&world, &state);
    assert_ne!(fresh_identity.agent_id, old_identity.agent_id);
    let opts = registry_opts(&world, state.clone());
    let (device, instance_key) = register_device_after_bind(&opts, &fresh_identity, true).unwrap();
    assert_eq!(device.first_agent_id, fresh_identity.agent_id);
    assert_ne!(instance_key, stale_key);
    assert_eq!(world.hub().registry_device_count(), 1);
    assert!(!instance_dir(&state, &stale_key).unwrap().exists());
    let root_intent: Value =
        serde_json::from_slice(&fs::read(state.join("device").join("intent.json")).unwrap())
            .unwrap();
    assert_eq!(root_intent["firstAgentId"], fresh_identity.agent_id);
    assert_eq!(root_intent["instanceKey"], instance_key);
    assert!(instance_may_accept_work(&state, &instance_key));
}

#[test]
fn lost_assistant_credentials_recover_same_agent_id() {
    let world = PublicFixtureWorld::start();
    world.hub().set_device_registry_enabled(true);
    let state = client_state(&world, "lost-cred");
    let identity = bind_first(&world, &state);
    let opts = registry_opts(&world, state.clone());
    register_device_after_bind(&opts, &identity, true).unwrap();
    let added = add_device_assistant(&opts, &identity).unwrap();
    let added_key = fs::read_dir(state.join("instances"))
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .find(|k| {
            load_worker_identity(&state, k)
                .ok()
                .is_some_and(|id| id.agent_id == added.agent_id)
        })
        .unwrap();
    let inst = instance_dir(&state, &added_key).unwrap();
    let mut local = BoundIdentity::load_from_dir(&inst).unwrap();
    local.clear_agent_token_and_save(&inst).unwrap();
    let recovered = recover_device_assistant(&opts, &identity, &added_key).unwrap();
    assert_eq!(recovered.agent_id, added.agent_id);
    assert_eq!(world.hub().registry_active_assistant_count(), 2);
    assert!(instance_may_accept_work(&state, &added_key));
}

#[test]
fn duplicate_instance_key_rotation_is_rejected() {
    let world = PublicFixtureWorld::start();
    world.hub().set_device_registry_enabled(true);
    let state = client_state(&world, "rotate");
    let identity = bind_first(&world, &state);
    let opts = registry_opts(&world, state.clone());
    let (device, _) = register_device_after_bind(&opts, &identity, true).unwrap();
    let added = add_device_assistant(&opts, &identity).unwrap();
    let added_key = fs::read_dir(state.join("instances"))
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .find(|k| {
            BoundIdentity::load_from_dir(&instance_dir(&state, k).unwrap())
                .ok()
                .is_some_and(|id| id.agent_id == added.agent_id)
        })
        .unwrap();
    let (_chal_status, chal_body) = post_json(
        &format!(
            "{}/link/v0/device/registry/challenge",
            world.hub().hub_url()
        ),
        None,
        &json!({"purpose":"add","deviceId": device.device_id}),
    );
    let chal: Value = serde_json::from_str(&chal_body).unwrap();
    let (_pkcs8, new_host) = atlink_core::Ed25519KeyPair::generate().unwrap();
    let req = atlink_core::wire::DeviceAddRequest {
        device_id: device.device_id.clone(),
        instance_key: added_key.clone(),
        idempotency_key: "idem-rotate-other".into(),
        host_signing_pub_key: new_host.public_key(),
        ledger_id: "ledger-rotate".into(),
        instance_id: "instance-rotate".into(),
        challenge: chal["challenge"].as_str().unwrap().into(),
        expires_at_ms: chal["expiresAtMs"].as_u64().unwrap(),
        device_sig_base64: {
            let mut tmp = atlink_core::wire::DeviceAddRequest {
                device_id: device.device_id.clone(),
                instance_key: added_key.clone(),
                idempotency_key: "idem-rotate-other".into(),
                host_signing_pub_key: new_host.public_key(),
                ledger_id: "ledger-rotate".into(),
                instance_id: "instance-rotate".into(),
                challenge: chal["challenge"].as_str().unwrap().into(),
                expires_at_ms: chal["expiresAtMs"].as_u64().unwrap(),
                device_sig_base64: String::new(),
            };
            let payload =
                atlink_core::wire::device_add_payload(&tmp, &world.hub().hub_url()).unwrap();
            tmp.device_sig_base64 = device.device_keypair().unwrap().sign(&payload).to_base64();
            tmp.device_sig_base64
        },
    };
    let token = device.require_device_token().unwrap();
    let (status, body) = post_json(
        &format!("{}/link/v0/device/registry/add", world.hub().hub_url()),
        Some(token.expose_for_bearer_header()),
        &serde_json::to_value(&req).unwrap(),
    );
    assert_eq!(status, 409, "{body}");
    assert!(body.contains("instance_key_conflict"));
    assert_eq!(world.hub().registry_active_assistant_count(), 2);
    assert_eq!(
        load_worker_identity(&state, &added_key).unwrap().agent_id,
        added.agent_id
    );
}

#[test]
fn assistant_token_cannot_mint_sibling_and_revoke_survives_restart() {
    let world = PublicFixtureWorld::start();
    world.hub().set_device_registry_enabled(true);
    let state = client_state(&world, "revoke");
    let identity = bind_first(&world, &state);
    let opts = registry_opts(&world, state.clone());
    let (device, first_key) = register_device_after_bind(&opts, &identity, true).unwrap();
    let added = add_device_assistant(&opts, &identity).unwrap();
    let added_key = fs::read_dir(state.join("instances"))
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .find(|k| k != &first_key)
        .unwrap();

    let (chal_status, chal_body) = post_json(
        &format!(
            "{}/link/v0/device/registry/challenge",
            world.hub().hub_url()
        ),
        None,
        &json!({"purpose":"add","deviceId": device.device_id}),
    );
    assert_eq!(chal_status, 200);
    let chal: Value = serde_json::from_str(&chal_body).unwrap();
    let sibling_token = added.agent_token.as_ref().unwrap();
    let (status, body) = post_json(
        &format!("{}/link/v0/device/registry/add", world.hub().hub_url()),
        Some(sibling_token.expose_for_bearer_header()),
        &json!({
            "deviceId": device.device_id,
            "instanceKey": "inst-key-forged",
            "idempotencyKey": "idem-forged",
            "hostSigningPubKey": identity.host_keypair().unwrap().public_key().to_hex_lower(),
            "ledgerId": "ledger-forged",
            "instanceId": "instance-forged",
            "challenge": chal["challenge"],
            "expiresAtMs": chal["expiresAtMs"],
            "deviceSigBase64": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=="
        }),
    );
    assert_eq!(status, 403, "{body}");
    assert!(body.contains("agent_token_cannot_register"));

    revoke_device_assistant(&opts, &added.agent_id, &added_key).unwrap();
    assert!(!instance_may_accept_work(&state, &added_key));
    assert!(instance_may_accept_work(&state, &first_key));
    assert!(resume_pending_registry(&opts, &identity).unwrap().is_none());
    assert!(!instance_may_accept_work(&state, &added_key));
    assert_eq!(world.hub().registry_active_assistant_count(), 1);
    let worker = worker_assistant_materials(&state, &first_key).unwrap();
    assert_eq!(worker.agent_id, identity.agent_id);
    let device_dump = fs::read_to_string(state.join("device").join("registration.json")).unwrap();
    let worker_dump = fs::read_to_string(
        instance_dir(&state, &first_key)
            .unwrap()
            .join("identity.json"),
    )
    .unwrap();
    assert!(device_dump.contains("deviceToken") || device_dump.contains("device_token"));
    assert!(!worker_dump.contains("deviceToken"));
    let _ = DeviceRegistrationRecord::load_from_state_dir(&state).unwrap();
}

#[test]
fn device_status_sync_revokes_assistant_deleted_on_web() {
    let world = PublicFixtureWorld::start();
    world.hub().set_device_registry_enabled(true);
    let state = client_state(&world, "remote-delete");
    let identity = bind_first(&world, &state);
    let opts = registry_opts(&world, state.clone());
    let (_device, first_key) = register_device_after_bind(&opts, &identity, true).unwrap();
    let added = add_device_assistant(&opts, &identity).unwrap();
    let added_key = fs::read_dir(state.join("instances"))
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .find(|k| k != &first_key)
        .unwrap();
    world.hub().revoke_registry_assistant(&added.agent_id);
    assert!(instance_may_accept_work(&state, &added_key));
    let revoked = sync_revoked_assistants(&opts).unwrap();
    assert_eq!(revoked, vec![added_key.clone()]);
    let row = atlink_client::InstanceEnablement::load(&state, &added_key).unwrap();
    assert!(row.revoked);
    assert!(!row.enabled);
    assert!(!instance_may_accept_work(&state, &added_key));
    assert!(instance_may_accept_work(&state, &first_key));
    assert!(sync_revoked_assistants(&opts).unwrap().is_empty());
    let identity_after =
        BoundIdentity::load_from_dir(&instance_dir(&state, &added_key).unwrap()).unwrap();
    assert!(identity_after.require_agent_token().is_err());
}

#[test]
fn revocation_sync_refuses_a_different_hub_before_requesting_status() {
    let world = PublicFixtureWorld::start();
    world.hub().set_device_registry_enabled(true);
    let state = client_state(&world, "status-scope");
    let identity = bind_first(&world, &state);
    let mut opts = registry_opts(&world, state.clone());
    let (_, key) = register_device_after_bind(&opts, &identity, true).unwrap();
    opts.hub_url.push_str("/different");
    assert!(matches!(
        sync_revoked_assistants(&opts),
        Err(ClientError::BindFailed(reason)) if reason == "设备状态查询与登记的 Hub 不一致"
    ));
    assert!(instance_may_accept_work(&state, &key));
}
