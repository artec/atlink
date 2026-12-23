//! 测试 Hub 的可选设备登记模拟端点。默认关闭，表现为老 Hub。
//! 登记状态机放在本模块与 `store.rs`，不写入 W20 `fixtures/`。

use crate::server::HubSharedState;
use crate::store::{DeviceRow, InstanceRow, hash_device_token};
use atlink_core::{
    Ed25519PublicKey, RedactedSecret,
    wire::{
        CAP_DEVICE_REGISTRY, CAP_MAINTENANCE_DRAIN, CHALLENGE_TTL_MS, ChallengePurpose,
        DeviceAddRequest, DeviceAssistantCredential, DeviceAssistantStatus, DeviceRecoverRequest,
        DeviceRecoverTokenRequest, DeviceRecoverTokenResponse, DeviceRegisterRequest,
        DeviceRegisterResponse, DeviceRegistryGrant, DeviceRevokeRequest, DeviceRevokeResponse,
        DeviceStatusRequest, DeviceStatusResponse, DeviceUnbindRequest, DeviceUnbindResponse,
        HubCapabilitiesRequest, HubCapabilitiesResponse, HubCapabilityLimits,
        RegistryChallengeRequest, RegistryChallengeResponse, device_add_payload,
        device_recover_payload, device_recover_token_payload, device_register_payload,
        device_revoke_payload, device_unbind_payload, verify_device_signature,
    },
};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_ASSISTANTS_PER_DEVICE: i64 = 8;
const MAX_DEVICES_PER_ACCOUNT: i64 = 4;

pub fn handle_registry_http(
    state: &Arc<Mutex<HubSharedState>>,
    path: &str,
    headers: &HashMap<String, String>,
    body: &str,
) -> Option<(u16, Value)> {
    match path {
        "/link/v0/capabilities" => Some(handle_capabilities(state, body)),
        "/link/v0/device/registry/challenge" => Some(handle_challenge(state, body)),
        "/link/v0/device/registry/register" => Some(handle_register(state, headers, body)),
        "/link/v0/device/registry/add" => Some(handle_add(state, headers, body)),
        "/link/v0/device/registry/recover" => Some(handle_recover(state, headers, body)),
        "/link/v0/device/registry/recover-device" => {
            Some(handle_recover_device(state, headers, body))
        }
        "/link/v0/device/registry/revoke" => Some(handle_revoke(state, headers, body)),
        "/link/v0/device/registry/unbind" => Some(handle_unbind(state, headers, body)),
        "/link/v0/device/registry/status" => Some(handle_status(state, headers, body)),
        _ => None,
    }
}

fn registry_enabled(state: &Arc<Mutex<HubSharedState>>) -> bool {
    state.lock().unwrap().device_registry_enabled
}

fn absent() -> (u16, Value) {
    (404, json!({ "error": "capability_absent" }))
}

fn err(status: u16, code: &str) -> (u16, Value) {
    (status, json!({ "error": code }))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn hub_audience(guard: &HubSharedState) -> String {
    format!("http://{}", guard.http_addr)
}

fn bearer(headers: &HashMap<String, String>) -> Option<&str> {
    headers
        .get("authorization")
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn handle_capabilities(state: &Arc<Mutex<HubSharedState>>, body: &str) -> (u16, Value) {
    if !registry_enabled(state) {
        return absent();
    }
    let Ok(req) = serde_json::from_str::<HubCapabilitiesRequest>(body) else {
        return err(400, "invalid_request");
    };
    if !req.valid() {
        return err(400, "invalid_request");
    }
    let resp = HubCapabilitiesResponse {
        protocol: "atlink.v0".into(),
        capabilities: {
            let mut caps = serde_json::Map::new();
            caps.insert(CAP_DEVICE_REGISTRY.into(), json!(true));
            caps.insert(CAP_MAINTENANCE_DRAIN.into(), json!(true));
            caps
        },
        limits: Some(HubCapabilityLimits {
            max_assistants_per_device: Some(MAX_ASSISTANTS_PER_DEVICE as u32),
            max_devices_per_account: Some(MAX_DEVICES_PER_ACCOUNT as u32),
        }),
    };
    (200, serde_json::to_value(resp).unwrap())
}

fn handle_challenge(state: &Arc<Mutex<HubSharedState>>, body: &str) -> (u16, Value) {
    if !registry_enabled(state) {
        return absent();
    }
    let Ok(req) = serde_json::from_str::<RegistryChallengeRequest>(body) else {
        return err(400, "invalid_request");
    };
    if !req.valid() {
        return err(400, "invalid_request");
    }
    let mut guard = state.lock().unwrap();
    let challenge = match atlink_client::generate_random_hex_id(16) {
        Ok(raw) => format!("rch-{raw}"),
        Err(_) => return err(400, "invalid_request"),
    };
    let expires = now_ms() + CHALLENGE_TTL_MS;
    if guard
        .store
        .insert_challenge(
            &challenge,
            req.purpose.as_str(),
            req.device_id.as_deref(),
            expires,
        )
        .is_err()
    {
        return err(400, "invalid_request");
    }
    let resp = RegistryChallengeResponse {
        challenge,
        expires_at_ms: expires,
        purpose: req.purpose,
    };
    (200, serde_json::to_value(resp).unwrap())
}

fn consume(
    guard: &mut HubSharedState,
    challenge: &str,
    purpose: ChallengePurpose,
    device_id: Option<&str>,
    expires_at_ms: u64,
) -> Result<(), (u16, Value)> {
    match guard.store.consume_challenge(
        challenge,
        purpose.as_str(),
        device_id,
        expires_at_ms,
        now_ms(),
    ) {
        Ok(Ok(())) => Ok(()),
        Ok(Err("challenge_replayed")) => Err(err(409, "challenge_replayed")),
        Ok(Err("challenge_expired")) => Err(err(409, "challenge_expired")),
        _ => Err(err(400, "invalid_request")),
    }
}

fn handle_register(
    state: &Arc<Mutex<HubSharedState>>,
    headers: &HashMap<String, String>,
    body: &str,
) -> (u16, Value) {
    if !registry_enabled(state) {
        return absent();
    }
    let Ok(req) = serde_json::from_str::<DeviceRegisterRequest>(body) else {
        return err(400, "invalid_request");
    };
    if !req.valid() {
        return err(400, "invalid_request");
    }
    let mut guard = state.lock().unwrap();
    let owner_id = match authorize_register(&guard, headers, &req) {
        Ok(id) => id,
        Err(e) => return e,
    };
    if let Err(e) = verify_register_sig(&guard, &req) {
        return e;
    }
    if let Err(e) = consume(
        &mut guard,
        &req.challenge,
        ChallengePurpose::Register,
        None,
        req.expires_at_ms,
    ) {
        return e;
    }
    commit_register(&mut guard, req, owner_id)
}

fn authorize_register(
    guard: &HubSharedState,
    headers: &HashMap<String, String>,
    req: &DeviceRegisterRequest,
) -> Result<String, (u16, Value)> {
    let Some(token) = bearer(headers) else {
        return Err(err(401, "unauthorized"));
    };
    if guard
        .store
        .lookup_device_by_token(token)
        .ok()
        .flatten()
        .is_some()
    {
        return Err(err(403, "agent_token_cannot_register"));
    }
    let Ok(Some((agent_id, owner_id, revoked))) = guard.store.lookup_agent_by_token(token) else {
        return Err(err(401, "unauthorized"));
    };
    if revoked {
        return Err(err(401, "token_revoked"));
    }
    if agent_id != req.first_agent_id {
        return Err(err(403, "agent_token_cannot_register"));
    }
    if let Ok(Some(inst)) = guard.store.lookup_instance_by_agent(&agent_id) {
        if inst.instance_key == req.instance_key && inst.idempotency_key == req.idempotency_key {
            return Ok(owner_id);
        }
        return Err(err(403, "agent_token_cannot_register"));
    }
    if !guard
        .store
        .agent_may_bootstrap_register(&agent_id)
        .unwrap_or(false)
    {
        return Err(err(403, "bootstrap_required"));
    }
    Ok(owner_id)
}

fn commit_register(
    guard: &mut HubSharedState,
    req: DeviceRegisterRequest,
    owner_id: String,
) -> (u16, Value) {
    let fingerprint = register_fingerprint(&req);
    if let Some(replay) = replay_or_mismatch(guard, &req.idempotency_key, &fingerprint) {
        return replay;
    }
    if let Ok(Some(existing)) = guard
        .store
        .lookup_device_by_first_agent(&req.first_agent_id)
    {
        return replay_existing_register(guard, &req, existing);
    }
    mint_device(guard, req, owner_id, fingerprint)
}

fn replay_existing_register(
    guard: &HubSharedState,
    req: &DeviceRegisterRequest,
    existing: DeviceRow,
) -> (u16, Value) {
    match guard
        .store
        .lookup_instance(&existing.device_id, &req.instance_key)
    {
        Ok(Some(inst))
            if inst.idempotency_key == req.idempotency_key
                && inst.host_pub_hex == req.host_signing_pub_key.to_hex_lower() =>
        {
            register_response(
                guard,
                &existing,
                &req.instance_key,
                &req.first_agent_id,
                None,
            )
        }
        Ok(Some(_)) => err(409, "instance_key_conflict"),
        _ => err(409, "instance_key_conflict"),
    }
}

fn mint_device(
    guard: &mut HubSharedState,
    req: DeviceRegisterRequest,
    owner_id: String,
    fingerprint: String,
) -> (u16, Value) {
    if guard.store.count_devices_for_owner(&owner_id).unwrap_or(0) >= MAX_DEVICES_PER_ACCOUNT {
        return err(429, "quota_exceeded");
    }
    guard.next_registry_seq += 1;
    let device_id = format!("device-{}", guard.next_registry_seq);
    let device_token = format!("dtok-{}", guard.next_registry_seq);
    let row = DeviceRow {
        device_id: device_id.clone(),
        owner_id,
        device_pub_hex: req.device_signing_pub_key.to_hex_lower(),
        device_token_hash: hash_device_token(&device_token),
        add_assistants: req.grant.add_assistants,
        unbound: false,
        registration_blocked: false,
        first_agent_id: req.first_agent_id.clone(),
    };
    if guard.store.insert_device(&row).is_err() {
        return err(400, "invalid_request");
    }
    let inst = InstanceRow {
        device_id: device_id.clone(),
        instance_key: req.instance_key.clone(),
        agent_id: req.first_agent_id.clone(),
        host_pub_hex: req.host_signing_pub_key.to_hex_lower(),
        ledger_id: req.ledger_id.clone(),
        instance_id: req.instance_id.clone(),
        idempotency_key: req.idempotency_key.clone(),
        fingerprint: fingerprint.clone(),
        revoked: false,
    };
    if guard.store.insert_instance(&inst).is_err() {
        return err(409, "instance_key_conflict");
    }
    let _ = guard.store.consume_register_bootstrap(&req.first_agent_id);
    let (status, body) = register_response(
        guard,
        &row,
        &req.instance_key,
        &req.first_agent_id,
        Some(device_token),
    );
    if status == 200 {
        let _ = guard
            .store
            .save_idempotency(&req.idempotency_key, &fingerprint, &body.to_string());
    }
    (status, body)
}

fn register_response(
    guard: &HubSharedState,
    device: &DeviceRow,
    instance_key: &str,
    agent_id: &str,
    device_token: Option<String>,
) -> (u16, Value) {
    let resp = DeviceRegisterResponse {
        device_id: device.device_id.clone(),
        instance_key: instance_key.to_string(),
        agent_id: agent_id.to_string(),
        grant: DeviceRegistryGrant {
            add_assistants: device.add_assistants,
            claimed_assurance_level: None,
        },
        device_token: device_token.map(RedactedSecret::new),
        discovery_url: format!("http://{}/link/v0/endpoint", guard.http_addr),
    };
    (200, serde_json::to_value(resp).unwrap())
}

fn handle_add(
    state: &Arc<Mutex<HubSharedState>>,
    headers: &HashMap<String, String>,
    body: &str,
) -> (u16, Value) {
    if !registry_enabled(state) {
        return absent();
    }
    let Ok(req) = serde_json::from_str::<DeviceAddRequest>(body) else {
        return err(400, "invalid_request");
    };
    if !req.valid() {
        return err(400, "invalid_request");
    }
    let mut guard = state.lock().unwrap();
    let device = match require_device_token(&guard, headers) {
        Ok(d) => d,
        Err(e) => return e,
    };
    if device.device_id != req.device_id {
        return err(401, "unauthorized");
    }
    if let Err(e) = verify_add_sig(&guard, &device, &req) {
        return e;
    }
    if let Err(e) = consume(
        &mut guard,
        &req.challenge,
        ChallengePurpose::Add,
        Some(&req.device_id),
        req.expires_at_ms,
    ) {
        return e;
    }
    commit_add(&mut guard, req, device)
}

fn commit_add(
    guard: &mut HubSharedState,
    req: DeviceAddRequest,
    device: DeviceRow,
) -> (u16, Value) {
    if device.unbound || device.registration_blocked {
        return err(409, "device_unbinding");
    }
    if !device.add_assistants {
        return err(403, "grant_scope_denied");
    }
    let fingerprint = add_fingerprint(&req);
    if let Some(replay) = replay_or_mismatch(guard, &req.idempotency_key, &fingerprint) {
        return replay;
    }
    match guard
        .store
        .lookup_instance(&req.device_id, &req.instance_key)
    {
        Ok(Some(existing)) => replay_existing_add(guard, &req, existing, &device),
        Ok(None) => mint_assistant(guard, req, device, fingerprint),
        Err(_) => err(400, "invalid_request"),
    }
}

fn replay_existing_add(
    guard: &HubSharedState,
    req: &DeviceAddRequest,
    existing: InstanceRow,
    device: &DeviceRow,
) -> (u16, Value) {
    if existing.revoked {
        return err(410, "instance_revoked");
    }
    if existing.idempotency_key != req.idempotency_key
        || existing.host_pub_hex != req.host_signing_pub_key.to_hex_lower()
    {
        return err(409, "instance_key_conflict");
    }
    let token = guard
        .store
        .lookup_agent_token(&existing.agent_id)
        .ok()
        .flatten();
    assistant_response(guard, device, &existing, token)
}

fn mint_assistant(
    guard: &mut HubSharedState,
    req: DeviceAddRequest,
    device: DeviceRow,
    fingerprint: String,
) -> (u16, Value) {
    let active = guard
        .store
        .count_active_instances_for_device(&device.device_id)
        .unwrap_or(0);
    if active >= MAX_ASSISTANTS_PER_DEVICE {
        return err(429, "quota_exceeded");
    }
    guard.next_registry_seq += 1;
    let agent_id = format!("ag-reg-{}", guard.next_registry_seq);
    let agent_token = format!("atok-{}", guard.next_registry_seq);
    if guard
        .store
        .insert_assistant_agent(&agent_id, &device.owner_id, &agent_token)
        .is_err()
    {
        return err(400, "invalid_request");
    }
    let inst = InstanceRow {
        device_id: req.device_id.clone(),
        instance_key: req.instance_key.clone(),
        agent_id: agent_id.clone(),
        host_pub_hex: req.host_signing_pub_key.to_hex_lower(),
        ledger_id: req.ledger_id.clone(),
        instance_id: req.instance_id.clone(),
        idempotency_key: req.idempotency_key.clone(),
        fingerprint: fingerprint.clone(),
        revoked: false,
    };
    if guard.store.insert_instance(&inst).is_err() {
        return err(409, "instance_key_conflict");
    }
    let (status, body) = assistant_response(guard, &device, &inst, Some(agent_token));
    if status == 200 {
        let _ = guard
            .store
            .save_idempotency(&req.idempotency_key, &fingerprint, &body.to_string());
    }
    (status, body)
}

fn handle_recover(
    state: &Arc<Mutex<HubSharedState>>,
    headers: &HashMap<String, String>,
    body: &str,
) -> (u16, Value) {
    if !registry_enabled(state) {
        return absent();
    }
    let Ok(req) = serde_json::from_str::<DeviceRecoverRequest>(body) else {
        return err(400, "invalid_request");
    };
    if !req.valid() {
        return err(400, "invalid_request");
    }
    let mut guard = state.lock().unwrap();
    let device = match require_device_token(&guard, headers) {
        Ok(d) => d,
        Err(e) => return e,
    };
    if device.device_id != req.device_id {
        return err(401, "unauthorized");
    }
    if let Err(e) = verify_recover_sig(&guard, &req) {
        return e;
    }
    if let Err(e) = consume(
        &mut guard,
        &req.challenge,
        ChallengePurpose::Recover,
        Some(&req.device_id),
        req.expires_at_ms,
    ) {
        return e;
    }
    commit_recover(&mut guard, req, device)
}

fn commit_recover(
    guard: &mut HubSharedState,
    req: DeviceRecoverRequest,
    device: DeviceRow,
) -> (u16, Value) {
    if device.unbound || device.registration_blocked {
        return err(410, "device_unbound");
    }
    let Ok(Some(inst)) = guard
        .store
        .lookup_instance(&req.device_id, &req.instance_key)
    else {
        return err(400, "invalid_request");
    };
    if inst.revoked {
        return err(410, "instance_revoked");
    }
    if inst.idempotency_key != req.idempotency_key
        || inst.host_pub_hex != req.host_signing_pub_key.to_hex_lower()
    {
        return err(409, "instance_key_conflict");
    }
    guard.next_registry_seq += 1;
    let new_token = format!("atok-rec-{}", guard.next_registry_seq);
    if guard
        .store
        .rotate_agent_token(&inst.agent_id, &device.owner_id, &new_token)
        .is_err()
    {
        return err(400, "invalid_request");
    }
    assistant_response(guard, &device, &inst, Some(new_token))
}

fn handle_recover_device(
    state: &Arc<Mutex<HubSharedState>>,
    _headers: &HashMap<String, String>,
    body: &str,
) -> (u16, Value) {
    if !registry_enabled(state) {
        return absent();
    }
    let Ok(req) = serde_json::from_str::<DeviceRecoverTokenRequest>(body) else {
        return err(400, "invalid_request");
    };
    if !req.valid() {
        return err(400, "invalid_request");
    }
    let mut guard = state.lock().unwrap();
    let Ok(Some(device)) = guard.store.lookup_device(&req.device_id) else {
        return err(401, "unauthorized");
    };
    if device.unbound || device.registration_blocked || device.device_token_hash.is_empty() {
        return err(410, "device_unbound");
    }
    if verify_recover_token_sig(&guard, &device, &req).is_err() {
        return err(400, "invalid_request");
    }
    if let Err(e) = consume(
        &mut guard,
        &req.challenge,
        ChallengePurpose::RecoverDevice,
        Some(&req.device_id),
        req.expires_at_ms,
    ) {
        return e;
    }
    guard.next_registry_seq += 1;
    let new_token = format!("dtok-rec-{}", guard.next_registry_seq);
    if guard
        .store
        .rotate_device_token_hash(&device.device_id, &hash_device_token(&new_token))
        .is_err()
    {
        return err(400, "invalid_request");
    }
    let resp = DeviceRecoverTokenResponse {
        device_id: device.device_id,
        device_token: RedactedSecret::new(new_token),
    };
    (200, serde_json::to_value(resp).unwrap())
}

fn handle_revoke(
    state: &Arc<Mutex<HubSharedState>>,
    headers: &HashMap<String, String>,
    body: &str,
) -> (u16, Value) {
    if !registry_enabled(state) {
        return absent();
    }
    let Ok(req) = serde_json::from_str::<DeviceRevokeRequest>(body) else {
        return err(400, "invalid_request");
    };
    if !req.valid() {
        return err(400, "invalid_request");
    }
    let mut guard = state.lock().unwrap();
    let device = match require_device_token(&guard, headers) {
        Ok(d) => d,
        Err(e) => return e,
    };
    if device.device_id != req.device_id {
        return err(401, "unauthorized");
    }
    match guard.store.lookup_instance_by_agent(&req.agent_id) {
        Ok(Some(inst)) if inst.device_id == device.device_id => {}
        _ => return err(401, "unauthorized"),
    }
    if verify_revoke_sig(&guard, &device, &req).is_err() {
        return err(400, "invalid_request");
    }
    if let Err(e) = consume(
        &mut guard,
        &req.challenge,
        ChallengePurpose::Revoke,
        Some(&req.device_id),
        req.expires_at_ms,
    ) {
        return e;
    }
    let _ = guard.store.revoke_instance_agent(&req.agent_id);
    let resp = DeviceRevokeResponse {
        device_id: req.device_id,
        agent_id: req.agent_id,
        revoked: true,
    };
    (200, serde_json::to_value(resp).unwrap())
}

fn handle_unbind(
    state: &Arc<Mutex<HubSharedState>>,
    headers: &HashMap<String, String>,
    body: &str,
) -> (u16, Value) {
    if !registry_enabled(state) {
        return absent();
    }
    let Ok(req) = serde_json::from_str::<DeviceUnbindRequest>(body) else {
        return err(400, "invalid_request");
    };
    if !req.valid() {
        return err(400, "invalid_request");
    }
    let mut guard = state.lock().unwrap();
    let device = match require_device_token(&guard, headers) {
        Ok(d) => d,
        Err(e) => return e,
    };
    if device.device_id != req.device_id {
        return err(401, "unauthorized");
    }
    if verify_unbind_sig(&guard, &device, &req).is_err() {
        return err(400, "invalid_request");
    }
    if let Err(e) = consume(
        &mut guard,
        &req.challenge,
        ChallengePurpose::Unbind,
        Some(&req.device_id),
        req.expires_at_ms,
    ) {
        return e;
    }
    let _ = guard.store.unbind_device(&req.device_id);
    let resp = DeviceUnbindResponse {
        device_id: req.device_id,
        unbound: true,
        registration_blocked: true,
    };
    (200, serde_json::to_value(resp).unwrap())
}

fn handle_status(
    state: &Arc<Mutex<HubSharedState>>,
    headers: &HashMap<String, String>,
    body: &str,
) -> (u16, Value) {
    if !registry_enabled(state) {
        return absent();
    }
    let Ok(req) = serde_json::from_str::<DeviceStatusRequest>(body) else {
        return err(400, "invalid_request");
    };
    if !req.valid() {
        return err(400, "invalid_request");
    }
    let guard = state.lock().unwrap();
    let device = match require_device_token(&guard, headers) {
        Ok(d) => d,
        Err(e) => return e,
    };
    if device.device_id != req.device_id {
        return err(401, "unauthorized");
    }
    let assistants = guard
        .store
        .list_device_assistants(&device.device_id)
        .unwrap_or_default()
        .into_iter()
        .map(|(instance_key, agent_id, revoked)| DeviceAssistantStatus {
            instance_key,
            agent_id,
            revoked,
        })
        .collect();
    let resp = DeviceStatusResponse {
        device_id: device.device_id,
        grant: DeviceRegistryGrant {
            add_assistants: device.add_assistants,
            claimed_assurance_level: None,
        },
        assistants,
    };
    (200, serde_json::to_value(resp).unwrap())
}

fn require_device_token(
    guard: &HubSharedState,
    headers: &HashMap<String, String>,
) -> Result<DeviceRow, (u16, Value)> {
    let Some(token) = bearer(headers) else {
        return Err(err(401, "unauthorized"));
    };
    if guard
        .store
        .lookup_agent_by_token(token)
        .ok()
        .flatten()
        .is_some()
    {
        return Err(err(403, "agent_token_cannot_register"));
    }
    match guard.store.lookup_device_by_token(token) {
        Ok(Some(device)) if device.device_token_hash.is_empty() || device.unbound => {
            Err(err(401, "device_token_revoked"))
        }
        Ok(Some(device)) => Ok(device),
        _ => Err(err(401, "unauthorized")),
    }
}

fn replay_or_mismatch(
    guard: &HubSharedState,
    key: &str,
    fingerprint: &str,
) -> Option<(u16, Value)> {
    match guard.store.lookup_idempotency(key) {
        Ok(Some((stored, body))) if stored == fingerprint => {
            let mut value: Value = serde_json::from_str(&body).unwrap_or(json!({}));
            if let Some(obj) = value.as_object_mut() {
                obj.remove("deviceToken");
            }
            Some((200, value))
        }
        Ok(Some(_)) => Some(err(409, "idempotency_mismatch")),
        _ => None,
    }
}

fn assistant_response(
    guard: &HubSharedState,
    device: &DeviceRow,
    inst: &InstanceRow,
    token: Option<String>,
) -> (u16, Value) {
    let Some(agent_token) = token else {
        return err(400, "invalid_request");
    };
    let resp = DeviceAssistantCredential {
        device_id: device.device_id.clone(),
        instance_key: inst.instance_key.clone(),
        agent_id: inst.agent_id.clone(),
        agent_token: RedactedSecret::new(agent_token),
        ledger_id: inst.ledger_id.clone(),
        instance_id: inst.instance_id.clone(),
        discovery_url: format!("http://{}/link/v0/endpoint", guard.http_addr),
    };
    (200, serde_json::to_value(resp).unwrap())
}

fn register_fingerprint(req: &DeviceRegisterRequest) -> String {
    format!(
        "reg|{}|{}|{}|{}|{}|{}|{}",
        req.instance_key,
        req.device_signing_pub_key.to_hex_lower(),
        req.host_signing_pub_key.to_hex_lower(),
        req.ledger_id,
        req.instance_id,
        req.first_agent_id,
        req.grant.add_assistants
    )
}

fn add_fingerprint(req: &DeviceAddRequest) -> String {
    format!(
        "add|{}|{}|{}|{}|{}",
        req.device_id,
        req.instance_key,
        req.host_signing_pub_key.to_hex_lower(),
        req.ledger_id,
        req.instance_id
    )
}

fn verify_register_sig(
    guard: &HubSharedState,
    req: &DeviceRegisterRequest,
) -> Result<(), (u16, Value)> {
    let payload = device_register_payload(req, &hub_audience(guard))
        .map_err(|_| err(400, "invalid_request"))?;
    verify_device_signature(
        &req.device_signing_pub_key,
        &payload,
        &req.device_sig_base64,
    )
    .map_err(|_| err(400, "invalid_request"))
}

fn verify_add_sig(
    guard: &HubSharedState,
    device: &DeviceRow,
    req: &DeviceAddRequest,
) -> Result<(), (u16, Value)> {
    let pub_key = Ed25519PublicKey::from_hex(&device.device_pub_hex)
        .map_err(|_| err(400, "invalid_request"))?;
    let payload =
        device_add_payload(req, &hub_audience(guard)).map_err(|_| err(400, "invalid_request"))?;
    verify_device_signature(&pub_key, &payload, &req.device_sig_base64)
        .map_err(|_| err(400, "invalid_request"))
}

fn verify_recover_sig(
    guard: &HubSharedState,
    req: &DeviceRecoverRequest,
) -> Result<(), (u16, Value)> {
    let payload = device_recover_payload(req, &hub_audience(guard))
        .map_err(|_| err(400, "invalid_request"))?;
    verify_device_signature(&req.host_signing_pub_key, &payload, &req.host_sig_base64)
        .map_err(|_| err(400, "invalid_request"))
}

fn verify_recover_token_sig(
    guard: &HubSharedState,
    device: &DeviceRow,
    req: &DeviceRecoverTokenRequest,
) -> Result<(), (u16, Value)> {
    let pub_key = Ed25519PublicKey::from_hex(&device.device_pub_hex)
        .map_err(|_| err(400, "invalid_request"))?;
    let payload = device_recover_token_payload(req, &hub_audience(guard))
        .map_err(|_| err(400, "invalid_request"))?;
    verify_device_signature(&pub_key, &payload, &req.device_sig_base64)
        .map_err(|_| err(400, "invalid_request"))
}

fn verify_revoke_sig(
    guard: &HubSharedState,
    device: &DeviceRow,
    req: &DeviceRevokeRequest,
) -> Result<(), (u16, Value)> {
    let pub_key = Ed25519PublicKey::from_hex(&device.device_pub_hex)
        .map_err(|_| err(400, "invalid_request"))?;
    let payload = device_revoke_payload(req, &hub_audience(guard))
        .map_err(|_| err(400, "invalid_request"))?;
    verify_device_signature(&pub_key, &payload, &req.device_sig_base64)
        .map_err(|_| err(400, "invalid_request"))
}

fn verify_unbind_sig(
    guard: &HubSharedState,
    device: &DeviceRow,
    req: &DeviceUnbindRequest,
) -> Result<(), (u16, Value)> {
    let pub_key = Ed25519PublicKey::from_hex(&device.device_pub_hex)
        .map_err(|_| err(400, "invalid_request"))?;
    let payload = device_unbind_payload(req, &hub_audience(guard))
        .map_err(|_| err(400, "invalid_request"))?;
    verify_device_signature(&pub_key, &payload, &req.device_sig_base64)
        .map_err(|_| err(400, "invalid_request"))
}
