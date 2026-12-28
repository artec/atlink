//! 可选设备登记客户端：能力探测、先落盘意图、再向 Hub 登记/添加/恢复/吊销。
//!
//! 主进程持有 `device/` 下的登记权。工作进程只拿 `instances/<instanceKey>/` 里的助手材料。
//! 同用户进程隔离不是安全沙箱。旧 Hub 无 `cn.at/device.registry` 时保持 0.2.x 单助手绑定。

use crate::bind::{
    BindInteraction, BindOptions, build_blocking_http_agent, build_domain_fence, join_hub_path,
    perform_device_bind, post_json_with_bearer, post_json_without_auth,
};
use crate::error::ClientError;
use crate::storage::{
    BoundIdentity, DeviceRegistrationRecord, InstanceEnablement, LocalLedger, RegistryIntent,
    RegistryIntentKind, generate_random_hex_id, instance_dir, instance_may_accept_work,
    load_instance_intent, load_register_intent, load_worker_identity,
};
use atlink_core::{
    AssuranceLevel, DomainFence, Ed25519KeyPair, HttpEndpointKind, RedactedSecret,
    wire::{
        AssistantCardinality, CAPABILITY_PROBE_TIMEOUT_MS, ChallengePurpose, DeviceAddRequest,
        DeviceAssistantCredential, DeviceRecoverRequest, DeviceRecoverTokenRequest,
        DeviceRecoverTokenResponse, DeviceRegisterRequest, DeviceRegisterResponse,
        DeviceRegistryGrant, DeviceRevokeRequest, DeviceRevokeResponse, DeviceStatusRequest,
        DeviceStatusResponse, DeviceUnbindRequest, DeviceUnbindResponse, HubCapabilitiesRequest,
        HubCapabilitiesResponse, PATH_CAPABILITIES, PATH_REGISTRY_ADD, PATH_REGISTRY_CHALLENGE,
        PATH_REGISTRY_RECOVER, PATH_REGISTRY_RECOVER_DEVICE, PATH_REGISTRY_REGISTER,
        PATH_REGISTRY_REVOKE, PATH_REGISTRY_STATUS, PATH_REGISTRY_UNBIND, PROTOCOL_VERSION,
        RegistryChallengeRequest, RegistryChallengeResponse, assistant_cardinality,
        device_add_payload, device_recover_payload, device_recover_token_payload,
        device_register_payload, device_revoke_payload, device_unbind_payload,
    },
};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// 设备登记 HTTP 调用配置。`state_dir` 必须是隔离目录，禁止指向真实用户目录做破坏性试验。
#[derive(Debug, Clone)]
pub struct RegistryClientOptions {
    pub hub_url: String,
    pub state_dir: PathBuf,
    pub allow_loopback: bool,
}

/// 绑定完成后的本机结果。旧 Hub 只有首个助手身份。
#[derive(Debug, Clone)]
pub enum BoundDeviceOutcome {
    SingleAssistant {
        identity: BoundIdentity,
    },
    DeviceRegistry {
        identity: BoundIdentity,
        device: DeviceRegistrationRecord,
        instance_key: String,
    },
}

struct RegistryHttp {
    http: ureq::Agent,
    fence: DomainFence,
    hub_url: String,
}

/// 探测 Hub 是否声明 `cn.at/device.registry`。失败、404、非布尔一律视为单助手。
pub fn probe_hub_capabilities(
    opts: &RegistryClientOptions,
) -> Result<AssistantCardinality, ClientError> {
    let fence = build_domain_fence(&opts.hub_url, opts.allow_loopback)?;
    let url = join_hub_path(&opts.hub_url, PATH_CAPABILITIES)?;
    fence.validate_machine_http_endpoint(&url)?;
    let http = probe_http_agent();
    let req = HubCapabilitiesRequest {
        protocol: PROTOCOL_VERSION.to_string(),
    };
    match post_json_without_auth::<_, HubCapabilitiesResponse>(
        &http,
        &url,
        &req,
        HttpEndpointKind::DeviceFlow,
    ) {
        Ok(resp) if resp.valid() => Ok(resp.cardinality()),
        Ok(_) => Ok(AssistantCardinality::SingleAssistant),
        Err(ClientError::HttpStatus { status: 404, .. }) => {
            Ok(AssistantCardinality::SingleAssistant)
        }
        Err(ClientError::HttpTransport(_)) => Ok(AssistantCardinality::SingleAssistant),
        Err(_) => Ok(assistant_cardinality(None)),
    }
}

fn probe_http_agent() -> ureq::Agent {
    crate::bind::ensure_rustls_ring_provider();
    let config = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_millis(CAPABILITY_PROBE_TIMEOUT_MS)))
        .build();
    ureq::Agent::new_with_config(config)
}

/// 先走既有绑定，再按能力决定是否登记设备。不把 `deviceToken` 写入旧绑定必填字段。
pub fn perform_device_bind_with_registry(
    bind: &BindOptions,
    interaction: &mut dyn BindInteraction,
    grant_add_assistants: bool,
) -> Result<BoundDeviceOutcome, ClientError> {
    let identity = perform_device_bind(bind, interaction)?;
    let opts = RegistryClientOptions {
        hub_url: bind.hub_url.clone(),
        state_dir: bind.state_dir.clone(),
        allow_loopback: bind.allow_loopback,
    };
    finish_bind_with_optional_registry(&opts, identity, grant_add_assistants)
}

pub fn finish_bind_with_optional_registry(
    opts: &RegistryClientOptions,
    identity: BoundIdentity,
    grant_add_assistants: bool,
) -> Result<BoundDeviceOutcome, ClientError> {
    match probe_hub_capabilities(opts)? {
        AssistantCardinality::SingleAssistant => {
            Ok(BoundDeviceOutcome::SingleAssistant { identity })
        }
        AssistantCardinality::DeviceRegistry => {
            let (device, instance_key) =
                register_device_after_bind(opts, &identity, grant_add_assistants)?;
            Ok(BoundDeviceOutcome::DeviceRegistry {
                identity,
                device,
                instance_key,
            })
        }
    }
}

/// 在既有绑定成功后登记设备与首个实例。意图落盘失败则不得启用。
pub fn register_device_after_bind(
    opts: &RegistryClientOptions,
    first: &BoundIdentity,
    grant_add_assistants: bool,
) -> Result<(DeviceRegistrationRecord, String), ClientError> {
    if let Ok(existing) = DeviceRegistrationRecord::load_from_state_dir(&opts.state_dir)
        && !existing.unbound
    {
        if existing.first_agent_id == first.agent_id {
            return Ok((existing.clone(), existing.first_instance_key));
        }
        return Err(ClientError::BindFailed(
            "这台电脑已登记设备，禁止把未登记凭据写入现有设备".into(),
        ));
    }
    if let Some(pending) = load_register_intent(&opts.state_dir)?
        && !pending.enabled
        && !pending.revoked
    {
        if pending_register_matches_identity(&pending, first) {
            return resume_register(opts, first, pending);
        }
        discard_stale_register_intent(&opts.state_dir, &pending)?;
    }
    let intent = fresh_register_intent(first, grant_add_assistants)?;
    persist_intent_or_refuse(&opts.state_dir, &intent)?;
    resume_register(opts, first, intent)
}

fn pending_register_matches_identity(intent: &RegistryIntent, first: &BoundIdentity) -> bool {
    intent.first_agent_id.as_deref() == Some(first.agent_id.as_str())
        && intent.ledger_id == first.ledger_id
        && intent.instance_id == first.instance_id
}

fn discard_stale_register_intent(
    state_dir: &Path,
    pending: &RegistryIntent,
) -> Result<(), ClientError> {
    remove_if_exists(
        &crate::storage::device_dir(state_dir).join(crate::storage::REGISTRY_INTENT_FILE_NAME),
    )?;
    let Ok(dir) = instance_dir(state_dir, &pending.instance_key) else {
        return Ok(());
    };
    let matches_pending =
        load_instance_intent(state_dir, &pending.instance_key)?.is_some_and(|inst| {
            inst.kind == RegistryIntentKind::Add
                && inst.instance_key == pending.instance_key
                && inst.idempotency_key == pending.idempotency_key
                && inst.ledger_id == pending.ledger_id
                && inst.instance_id == pending.instance_id
                && inst.first_agent_id == pending.first_agent_id
        });
    if matches_pending {
        remove_if_exists(&dir.join(crate::storage::REGISTRY_INTENT_FILE_NAME))?;
        let _ = std::fs::remove_dir(&dir);
    }
    Ok(())
}

fn remove_if_exists(path: &Path) -> Result<(), ClientError> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
    }
}

fn persist_instance_credentials(
    state_dir: &Path,
    intent: &RegistryIntent,
    identity: &BoundIdentity,
) -> Result<(), ClientError> {
    let dir = instance_dir(state_dir, &intent.instance_key)?;
    identity.save_to_dir(&dir)?;
    let _ = LocalLedger::open(&dir, &identity.ledger_id)?;
    retire_duplicate_root_identity(state_dir, identity)?;
    Ok(())
}

fn retire_duplicate_root_identity(
    state_dir: &Path,
    identity: &BoundIdentity,
) -> Result<(), ClientError> {
    let path = state_dir.join(crate::storage::IDENTITY_FILE_NAME);
    if !path.is_file() {
        return Ok(());
    }
    let Ok(root) = BoundIdentity::load_from_dir(state_dir) else {
        return Ok(());
    };
    if root.agent_id != identity.agent_id {
        return Ok(());
    }
    std::fs::remove_file(path)?;
    Ok(())
}

/// 在已登记设备上通过云端设备登记接口新增受管助手，返回新实例目录 key。
/// 绝不把未挂靠 `deviceId` 的独立绑定塞进已有实例目录，确保整机解绑可彻底吊销。
pub fn add_assistant_for_registered_device(
    opts: &RegistryClientOptions,
) -> Result<(DeviceRegistrationRecord, BoundIdentity, String), ClientError> {
    let device = require_active_device(&opts.state_dir)?;
    let keyring_source = load_keyring_source_identity(&opts.state_dir, &device)?;
    let (identity, instance_key) = add_device_assistant_with_key(opts, &keyring_source)?;
    Ok((device, identity, instance_key))
}

/// 当云端明确返回设备令牌吊销或已解绑时，把本机设备记录标为解绑、清掉全部实例令牌并清理旧登记意图。
pub fn mark_device_unbound_locally(state_dir: &Path) -> Result<(), ClientError> {
    if let Ok(mut device) = DeviceRegistrationRecord::load_from_state_dir(state_dir) {
        device.unbound = true;
        device.registration_blocked = true;
        device.device_token = None;
        device.save_to_state_dir(state_dir)?;
    }
    let intent_path =
        crate::storage::device_dir(state_dir).join(crate::storage::REGISTRY_INTENT_FILE_NAME);
    if intent_path.is_file() {
        let _ = std::fs::remove_file(intent_path);
    }
    revoke_all_local_instances(state_dir)?;
    Ok(())
}

fn revoke_all_local_instances(state_dir: &Path) -> Result<(), ClientError> {
    let dir = crate::storage::instances_dir(state_dir);
    if !dir.is_dir() {
        return Ok(());
    }
    for entry in std::fs::read_dir(&dir)? {
        let entry = entry?;
        let key = entry.file_name().to_string_lossy().into_owned();
        if !entry.path().is_dir() || instance_dir(state_dir, &key).is_err() {
            continue;
        }
        let agent_id = InstanceEnablement::load(state_dir, &key)
            .ok()
            .map(|row| row.agent_id)
            .or_else(|| {
                BoundIdentity::load_from_dir(&entry.path())
                    .ok()
                    .map(|id| id.agent_id)
            })
            .unwrap_or_default();
        disable_revoked_instance(state_dir, &key, &agent_id)?;
    }
    Ok(())
}

/// 判断设备登记请求错误是否表明云端设备已被解绑或设备令牌已吊销。
pub fn is_device_auth_revoked(err: &ClientError) -> bool {
    match err {
        ClientError::HttpStatus {
            status,
            error_code,
            disposition,
        } => {
            if matches!(
                error_code.as_deref(),
                Some("device_unbound" | "device_revoked" | "token_revoked" | "bootstrap_required")
            ) {
                return true;
            }
            if matches!(error_code.as_deref(), Some("grant_scope_denied")) {
                return false;
            }
            *status == 401
                || *status == 410
                || *disposition == atlink_core::ErrorDisposition::FailClosedRevoked
        }
        _ => false,
    }
}

/// 按 Hub 设备状态同步云端已删除/撤销的助手：清空本地令牌并标记实例已撤销。
/// 这样暂停或离线的助手也能在云端删除后从本机管理页移除，且旧目录仍留下不可复用墓碑。
pub fn sync_revoked_assistants(opts: &RegistryClientOptions) -> Result<Vec<String>, ClientError> {
    let device = require_active_device(&opts.state_dir)?;
    if opts.hub_url.trim_end_matches('/') != device.hub_url.trim_end_matches('/') {
        return Err(ClientError::BindFailed(
            "设备状态查询与登记的 Hub 不一致".into(),
        ));
    }
    let http = open_registry_http(opts)?;
    let url = join_hub_path(&opts.hub_url, PATH_REGISTRY_STATUS)?;
    http.fence.validate_machine_http_endpoint(&url)?;
    let req = DeviceStatusRequest {
        device_id: device.device_id.clone(),
    };
    if !req.valid() {
        return Err(ClientError::BindFailed("设备状态请求字段非法".into()));
    }
    let resp: DeviceStatusResponse = post_json_with_bearer(
        &http.http,
        &url,
        device.require_device_token()?,
        &req,
        HttpEndpointKind::DeviceFlow,
    )?;
    if resp.device_id != device.device_id
        || require_active_device(&opts.state_dir)?.device_id != device.device_id
    {
        return Err(ClientError::BindFailed("设备状态响应不匹配".into()));
    }
    let mut revoked = Vec::new();
    for assistant in resp.assistants.into_iter().filter(|item| item.revoked) {
        let Ok(row) = InstanceEnablement::load(&opts.state_dir, &assistant.instance_key) else {
            continue;
        };
        if row.agent_id != assistant.agent_id || row.revoked {
            continue;
        }
        disable_revoked_instance(
            &opts.state_dir,
            &assistant.instance_key,
            &assistant.agent_id,
        )?;
        revoked.push(assistant.instance_key);
    }
    Ok(revoked)
}

/// 运行期收到 `4001 token_revoked` 且位于 `instances/<key>` 目录时，同步标记实例已吊销。
pub(crate) fn mark_instance_revoked_if_registered(runner_dir: &Path, agent_id: &str) {
    let Some(parent) = runner_dir.parent() else {
        return;
    };
    if parent.file_name().and_then(|n| n.to_str()) != Some(crate::storage::INSTANCES_DIR_NAME) {
        return;
    }
    let (Some(root), Some(key)) = (
        parent.parent(),
        runner_dir.file_name().and_then(|n| n.to_str()),
    ) else {
        return;
    };
    let _ = disable_revoked_instance(root, key, agent_id);
}

fn load_keyring_source_identity(
    state_dir: &Path,
    device: &DeviceRegistrationRecord,
) -> Result<BoundIdentity, ClientError> {
    if let Ok(dir) = instance_dir(state_dir, &device.first_instance_key)
        && let Ok(identity) = BoundIdentity::load_from_dir(&dir)
    {
        return Ok(identity);
    }
    if let Ok(entries) = std::fs::read_dir(crate::storage::instances_dir(state_dir)) {
        for entry in entries.flatten() {
            if let Ok(identity) = BoundIdentity::load_from_dir(&entry.path()) {
                return Ok(identity);
            }
        }
    }
    BoundIdentity::load_from_dir(state_dir)
}

fn enable_instance_after_disk_write(
    state_dir: &Path,
    intent: &RegistryIntent,
    identity: &BoundIdentity,
) -> Result<(), ClientError> {
    InstanceEnablement {
        instance_key: intent.instance_key.clone(),
        agent_id: identity.agent_id.clone(),
        enabled: true,
        revoked: false,
    }
    .save(state_dir)?;
    if !instance_may_accept_work(state_dir, &intent.instance_key) {
        return Err(ClientError::BindFailed("凭据落盘后实例仍不可接单".into()));
    }
    Ok(())
}

fn fresh_register_intent(
    first: &BoundIdentity,
    grant_add_assistants: bool,
) -> Result<RegistryIntent, ClientError> {
    let (device_pkcs8, _) = Ed25519KeyPair::generate()?;
    let instance_key = generate_random_hex_id(16)?;
    let idempotency_key = generate_random_hex_id(16)?;
    if instance_key == first.instance_id {
        return Err(ClientError::BindFailed(
            "instanceKey 不得等于 instanceId".into(),
        ));
    }
    Ok(RegistryIntent {
        kind: RegistryIntentKind::Register,
        instance_key,
        idempotency_key,
        ledger_id: first.ledger_id.clone(),
        instance_id: first.instance_id.clone(),
        host_signing_pkcs8_base64: first.host_signing_pkcs8_base64.clone(),
        device_signing_pkcs8_base64: Some(RedactedSecret::new(
            BASE64_STANDARD.encode(device_pkcs8.expose_bytes()),
        )),
        first_agent_id: Some(first.agent_id.clone()),
        add_assistants: grant_add_assistants,
        device_id: None,
        enabled: false,
        revoked: false,
    })
}

fn persist_intent_or_refuse(state_dir: &Path, intent: &RegistryIntent) -> Result<(), ClientError> {
    intent.persist(state_dir)?;
    if intent.kind == RegistryIntentKind::Register {
        let mut inst = intent.clone();
        inst.kind = RegistryIntentKind::Add;
        inst.persist(state_dir)?;
    }
    if instance_may_accept_work(state_dir, &intent.instance_key) {
        return Err(ClientError::BindFailed(
            "登记意图落盘后不得提前启用实例".into(),
        ));
    }
    Ok(())
}

fn resume_register(
    opts: &RegistryClientOptions,
    first: &BoundIdentity,
    intent: RegistryIntent,
) -> Result<(DeviceRegistrationRecord, String), ClientError> {
    if intent.revoked {
        return Err(ClientError::BindFailed(
            "已撤销的登记不得自动重新登记".into(),
        ));
    }
    persist_intent_or_refuse(&opts.state_dir, &intent)?;
    let resp = match post_register(opts, first, &intent) {
        Ok(resp) => resp,
        Err(err) if lost_registry_response(&err) => post_register(opts, first, &intent)?,
        Err(err) => return Err(err),
    };
    persist_register_success(opts, first, &intent, resp)
}

fn post_register(
    opts: &RegistryClientOptions,
    first: &BoundIdentity,
    intent: &RegistryIntent,
) -> Result<DeviceRegisterResponse, ClientError> {
    let http = open_registry_http(opts)?;
    let challenge = fetch_challenge(&http, ChallengePurpose::Register, None)?;
    let req = build_register_request(opts, first, intent, &challenge)?;
    let token = first.require_agent_token()?;
    let url = join_hub_path(&opts.hub_url, PATH_REGISTRY_REGISTER)?;
    http.fence.validate_machine_http_endpoint(&url)?;
    post_json_with_bearer(&http.http, &url, token, &req, HttpEndpointKind::DeviceFlow)
}

fn build_register_request(
    opts: &RegistryClientOptions,
    first: &BoundIdentity,
    intent: &RegistryIntent,
    challenge: &RegistryChallengeResponse,
) -> Result<DeviceRegisterRequest, ClientError> {
    let device_kp = intent_device_keypair(intent)?;
    let host_kp = first.host_keypair()?;
    let grant = DeviceRegistryGrant {
        add_assistants: intent.add_assistants,
        claimed_assurance_level: None,
    };
    grant.locked_assurance_level(AssuranceLevel::Aal1HubHosted)?;
    let mut req = DeviceRegisterRequest {
        instance_key: intent.instance_key.clone(),
        idempotency_key: intent.idempotency_key.clone(),
        device_signing_pub_key: device_kp.public_key(),
        host_signing_pub_key: host_kp.public_key(),
        ledger_id: intent.ledger_id.clone(),
        instance_id: intent.instance_id.clone(),
        first_agent_id: intent
            .first_agent_id
            .clone()
            .unwrap_or_else(|| first.agent_id.clone()),
        grant,
        challenge: challenge.challenge.clone(),
        expires_at_ms: challenge.expires_at_ms,
        device_sig_base64: String::new(),
    };
    req.device_sig_base64 = device_kp
        .sign(&device_register_payload(&req, &opts.hub_url)?)
        .to_base64();
    if !req.valid() {
        return Err(ClientError::BindFailed("登记请求字段非法".into()));
    }
    Ok(req)
}

fn persist_register_success(
    opts: &RegistryClientOptions,
    first: &BoundIdentity,
    intent: &RegistryIntent,
    resp: DeviceRegisterResponse,
) -> Result<(DeviceRegistrationRecord, String), ClientError> {
    if !resp.valid() || resp.instance_key != intent.instance_key || resp.agent_id != first.agent_id
    {
        return Err(ClientError::BindFailed(
            "登记响应与本机首个助手不一致".into(),
        ));
    }
    resp.grant
        .locked_assurance_level(AssuranceLevel::Aal1HubHosted)?;
    opts_fence_discovery(opts, &resp.discovery_url)?;
    let device_token = match resp.device_token.clone() {
        Some(token) if !token.is_empty() => token,
        _ => recover_device_token(opts, intent, &resp.device_id)?,
    };
    let device = DeviceRegistrationRecord {
        hub_url: opts.hub_url.clone(),
        discovery_url: resp.discovery_url.clone(),
        device_id: resp.device_id,
        device_token: Some(device_token),
        device_signing_pkcs8_base64: intent
            .device_signing_pkcs8_base64
            .clone()
            .ok_or(ClientError::MissingCredentials("登记意图缺少设备私钥"))?,
        add_assistants: resp.grant.add_assistants,
        first_agent_id: first.agent_id.clone(),
        first_instance_key: intent.instance_key.clone(),
        unbound: false,
        registration_blocked: false,
    };
    persist_instance_credentials(&opts.state_dir, intent, first)?;
    device.save_to_state_dir(&opts.state_dir)?;
    enable_instance_after_disk_write(&opts.state_dir, intent, first)?;
    mark_intent_enabled(&opts.state_dir, intent)?;
    let mut inst_intent = intent.clone();
    inst_intent.kind = RegistryIntentKind::Add;
    inst_intent.device_id = Some(device.device_id.clone());
    inst_intent.enabled = true;
    inst_intent.persist(&opts.state_dir)?;
    Ok((device, intent.instance_key.clone()))
}

/// 本机再次确认后添加独立助手。只使用 `deviceToken`，旧 `agentToken` 不得调用。
pub fn add_device_assistant(
    opts: &RegistryClientOptions,
    keyring_source: &BoundIdentity,
) -> Result<BoundIdentity, ClientError> {
    add_device_assistant_with_key(opts, keyring_source).map(|(identity, _)| identity)
}

fn add_device_assistant_with_key(
    opts: &RegistryClientOptions,
    keyring_source: &BoundIdentity,
) -> Result<(BoundIdentity, String), ClientError> {
    let device = require_active_device(&opts.state_dir)?;
    if !device.add_assistants {
        return Err(ClientError::BindFailed("当前授权不允许添加助手".into()));
    }
    let intent = fresh_add_intent(&device)?;
    let instance_key = intent.instance_key.clone();
    persist_intent_or_refuse(&opts.state_dir, &intent)?;
    let identity = resume_add(opts, &device, keyring_source, intent)?;
    Ok((identity, instance_key))
}

fn fresh_add_intent(device: &DeviceRegistrationRecord) -> Result<RegistryIntent, ClientError> {
    let (pkcs8, _) = Ed25519KeyPair::generate()?;
    let instance_key = generate_random_hex_id(16)?;
    let instance_id = generate_random_hex_id(16)?;
    if instance_key == instance_id {
        return Err(ClientError::BindFailed(
            "instanceKey 不得等于 instanceId".into(),
        ));
    }
    Ok(RegistryIntent {
        kind: RegistryIntentKind::Add,
        instance_key,
        idempotency_key: generate_random_hex_id(16)?,
        ledger_id: generate_random_hex_id(16)?,
        instance_id,
        host_signing_pkcs8_base64: RedactedSecret::new(
            BASE64_STANDARD.encode(pkcs8.expose_bytes()),
        ),
        device_signing_pkcs8_base64: None,
        first_agent_id: None,
        add_assistants: device.add_assistants,
        device_id: Some(device.device_id.clone()),
        enabled: false,
        revoked: false,
    })
}

fn resume_add(
    opts: &RegistryClientOptions,
    device: &DeviceRegistrationRecord,
    keyring_source: &BoundIdentity,
    intent: RegistryIntent,
) -> Result<BoundIdentity, ClientError> {
    if intent.revoked {
        return Err(ClientError::BindFailed("已撤销实例不得自动重新登记".into()));
    }
    persist_intent_or_refuse(&opts.state_dir, &intent)?;
    match post_add(opts, device, &intent) {
        Ok(cred) => persist_add_success(opts, keyring_source, &intent, cred),
        Err(err) if lost_registry_response(&err) => match post_add(opts, device, &intent) {
            Ok(cred) => persist_add_success(opts, keyring_source, &intent, cred),
            Err(_) => recover_device_assistant(opts, keyring_source, &intent.instance_key),
        },
        Err(err) => Err(err),
    }
}

fn post_add(
    opts: &RegistryClientOptions,
    device: &DeviceRegistrationRecord,
    intent: &RegistryIntent,
) -> Result<DeviceAssistantCredential, ClientError> {
    let http = open_registry_http(opts)?;
    let challenge = fetch_challenge(&http, ChallengePurpose::Add, Some(device.device_id.clone()))?;
    let req = build_add_request(opts, device, intent, &challenge)?;
    let url = join_hub_path(&opts.hub_url, PATH_REGISTRY_ADD)?;
    http.fence.validate_machine_http_endpoint(&url)?;
    post_json_with_bearer(
        &http.http,
        &url,
        device.require_device_token()?,
        &req,
        HttpEndpointKind::DeviceFlow,
    )
}

fn build_add_request(
    opts: &RegistryClientOptions,
    device: &DeviceRegistrationRecord,
    intent: &RegistryIntent,
    challenge: &RegistryChallengeResponse,
) -> Result<DeviceAddRequest, ClientError> {
    let host_kp = intent.host_keypair()?;
    let mut req = DeviceAddRequest {
        device_id: device.device_id.clone(),
        instance_key: intent.instance_key.clone(),
        idempotency_key: intent.idempotency_key.clone(),
        host_signing_pub_key: host_kp.public_key(),
        ledger_id: intent.ledger_id.clone(),
        instance_id: intent.instance_id.clone(),
        challenge: challenge.challenge.clone(),
        expires_at_ms: challenge.expires_at_ms,
        device_sig_base64: String::new(),
    };
    req.device_sig_base64 = device
        .device_keypair()?
        .sign(&device_add_payload(&req, &opts.hub_url)?)
        .to_base64();
    if !req.valid() {
        return Err(ClientError::BindFailed("添加实例请求字段非法".into()));
    }
    Ok(req)
}

fn persist_add_success(
    opts: &RegistryClientOptions,
    keyring_source: &BoundIdentity,
    intent: &RegistryIntent,
    cred: DeviceAssistantCredential,
) -> Result<BoundIdentity, ClientError> {
    if !cred.valid() || cred.instance_key != intent.instance_key {
        return Err(ClientError::BindFailed("添加响应与本机实例不一致".into()));
    }
    opts_fence_discovery(opts, &cred.discovery_url)?;
    let identity = identity_from_credential(opts, keyring_source, intent, cred)?;
    persist_instance_credentials(&opts.state_dir, intent, &identity)?;
    enable_instance_after_disk_write(&opts.state_dir, intent, &identity)?;
    mark_intent_enabled(&opts.state_dir, intent)?;
    Ok(identity)
}

/// 回包丢失或本机丢失助手令牌、但仍持有宿主钥时，恢复原 `agentId` 并换发该实例凭据。
pub fn recover_device_assistant(
    opts: &RegistryClientOptions,
    keyring_source: &BoundIdentity,
    instance_key: &str,
) -> Result<BoundIdentity, ClientError> {
    let device = require_active_device(&opts.state_dir)?;
    let mut intent = load_instance_intent(&opts.state_dir, instance_key)?.ok_or(
        ClientError::MissingCredentials("没有可恢复的实例意图或宿主钥"),
    )?;
    if intent.revoked {
        return Err(ClientError::BindFailed("已吊销实例不得借恢复复活".into()));
    }
    intent.kind = RegistryIntentKind::Recover;
    persist_intent_or_refuse_recover(&opts.state_dir, &intent)?;
    let cred = post_recover(opts, &device, &intent)?;
    persist_add_success(opts, keyring_source, &intent, cred)
}

fn persist_intent_or_refuse_recover(
    state_dir: &Path,
    intent: &RegistryIntent,
) -> Result<(), ClientError> {
    intent.persist(state_dir)?;
    Ok(())
}

fn post_recover(
    opts: &RegistryClientOptions,
    device: &DeviceRegistrationRecord,
    intent: &RegistryIntent,
) -> Result<DeviceAssistantCredential, ClientError> {
    let http = open_registry_http(opts)?;
    let challenge = fetch_challenge(
        &http,
        ChallengePurpose::Recover,
        Some(device.device_id.clone()),
    )?;
    let req = build_recover_request(opts, device, intent, &challenge)?;
    let url = join_hub_path(&opts.hub_url, PATH_REGISTRY_RECOVER)?;
    http.fence.validate_machine_http_endpoint(&url)?;
    post_json_with_bearer(
        &http.http,
        &url,
        device.require_device_token()?,
        &req,
        HttpEndpointKind::DeviceFlow,
    )
}

fn build_recover_request(
    opts: &RegistryClientOptions,
    device: &DeviceRegistrationRecord,
    intent: &RegistryIntent,
    challenge: &RegistryChallengeResponse,
) -> Result<DeviceRecoverRequest, ClientError> {
    let host_kp = intent.host_keypair()?;
    let mut req = DeviceRecoverRequest {
        device_id: device.device_id.clone(),
        instance_key: intent.instance_key.clone(),
        idempotency_key: intent.idempotency_key.clone(),
        host_signing_pub_key: host_kp.public_key(),
        challenge: challenge.challenge.clone(),
        expires_at_ms: challenge.expires_at_ms,
        host_sig_base64: String::new(),
    };
    req.host_sig_base64 = host_kp
        .sign(&device_recover_payload(&req, &opts.hub_url)?)
        .to_base64();
    if !req.valid() {
        return Err(ClientError::BindFailed("恢复实例请求字段非法".into()));
    }
    Ok(req)
}

/// 吊销一名助手。本机清除该实例令牌，重启后不得自动重新登记。
pub fn revoke_device_assistant(
    opts: &RegistryClientOptions,
    agent_id: &str,
    instance_key: &str,
) -> Result<(), ClientError> {
    let device = require_active_device(&opts.state_dir)?;
    post_revoke(opts, &device, agent_id)?;
    disable_revoked_instance(&opts.state_dir, instance_key, agent_id)
}

fn post_revoke(
    opts: &RegistryClientOptions,
    device: &DeviceRegistrationRecord,
    agent_id: &str,
) -> Result<DeviceRevokeResponse, ClientError> {
    let http = open_registry_http(opts)?;
    let challenge = fetch_challenge(
        &http,
        ChallengePurpose::Revoke,
        Some(device.device_id.clone()),
    )?;
    let mut req = DeviceRevokeRequest {
        device_id: device.device_id.clone(),
        agent_id: agent_id.to_string(),
        challenge: challenge.challenge,
        expires_at_ms: challenge.expires_at_ms,
        device_sig_base64: String::new(),
    };
    req.device_sig_base64 = device
        .device_keypair()?
        .sign(&device_revoke_payload(&req, &opts.hub_url)?)
        .to_base64();
    let url = join_hub_path(&opts.hub_url, PATH_REGISTRY_REVOKE)?;
    http.fence.validate_machine_http_endpoint(&url)?;
    post_json_with_bearer(
        &http.http,
        &url,
        device.require_device_token()?,
        &req,
        HttpEndpointKind::DeviceFlow,
    )
}

fn disable_revoked_instance(
    state_dir: &Path,
    instance_key: &str,
    agent_id: &str,
) -> Result<(), ClientError> {
    let dir = instance_dir(state_dir, instance_key)?;
    if let Ok(mut identity) = BoundIdentity::load_from_dir(&dir) {
        identity.clear_agent_token_and_save(&dir)?;
    }
    if let Ok(root) = BoundIdentity::load_from_dir(state_dir)
        && root.agent_id == agent_id
    {
        let _ = std::fs::remove_file(state_dir.join(crate::storage::IDENTITY_FILE_NAME));
    }
    InstanceEnablement {
        instance_key: instance_key.to_string(),
        agent_id: agent_id.to_string(),
        enabled: false,
        revoked: true,
    }
    .save(state_dir)?;
    if let Some(mut intent) = load_instance_intent(state_dir, instance_key)? {
        intent.enabled = false;
        intent.revoked = true;
        intent.persist(state_dir)?;
    }
    Ok(())
}

/// 整机解绑。本机标记阻止登记、吊销清理所有本地实例令牌，不得后台自动重新登记。
pub fn unbind_registered_device(opts: &RegistryClientOptions) -> Result<(), ClientError> {
    let device = require_active_device(&opts.state_dir)?;
    let resp = post_unbind(opts, &device)?;
    if !resp.unbound || !resp.registration_blocked {
        return Err(ClientError::BindFailed("整机解绑响应未阻止后续登记".into()));
    }
    mark_device_unbound_locally(&opts.state_dir)?;
    Ok(())
}

fn post_unbind(
    opts: &RegistryClientOptions,
    device: &DeviceRegistrationRecord,
) -> Result<DeviceUnbindResponse, ClientError> {
    let http = open_registry_http(opts)?;
    let challenge = fetch_challenge(
        &http,
        ChallengePurpose::Unbind,
        Some(device.device_id.clone()),
    )?;
    let mut req = DeviceUnbindRequest {
        device_id: device.device_id.clone(),
        challenge: challenge.challenge,
        expires_at_ms: challenge.expires_at_ms,
        device_sig_base64: String::new(),
    };
    req.device_sig_base64 = device
        .device_keypair()?
        .sign(&device_unbind_payload(&req, &opts.hub_url)?)
        .to_base64();
    let url = join_hub_path(&opts.hub_url, PATH_REGISTRY_UNBIND)?;
    http.fence.validate_machine_http_endpoint(&url)?;
    post_json_with_bearer(
        &http.http,
        &url,
        device.require_device_token()?,
        &req,
        HttpEndpointKind::DeviceFlow,
    )
}

/// 崩溃后按落盘意图续作。已吊销或已解绑时拒绝自动重新登记。
pub fn resume_pending_registry(
    opts: &RegistryClientOptions,
    first: &BoundIdentity,
) -> Result<Option<BoundIdentity>, ClientError> {
    if let Ok(device) = DeviceRegistrationRecord::load_from_state_dir(&opts.state_dir)
        && (device.unbound || device.registration_blocked)
    {
        return Err(ClientError::BindFailed(
            "设备已解绑，禁止自动重新登记".into(),
        ));
    }
    if let Some(intent) = load_register_intent(&opts.state_dir)?
        && !intent.enabled
    {
        register_device_after_bind(opts, first, intent.add_assistants)?;
    }
    resume_pending_adds(opts, first)
}

fn resume_pending_adds(
    opts: &RegistryClientOptions,
    first: &BoundIdentity,
) -> Result<Option<BoundIdentity>, ClientError> {
    let dir = crate::storage::instances_dir(&opts.state_dir);
    if !dir.exists() {
        return Ok(None);
    }
    for entry in std::fs::read_dir(&dir)? {
        let entry = entry?;
        let key = entry.file_name().to_string_lossy().into_owned();
        if let Some(intent) = load_instance_intent(&opts.state_dir, &key)?
            && !intent.enabled
            && !intent.revoked
            && intent.kind != RegistryIntentKind::Register
        {
            let device = require_active_device(&opts.state_dir)?;
            return resume_add(opts, &device, first, intent).map(Some);
        }
    }
    Ok(None)
}

/// 工作进程入口：只返回该实例助手材料。
pub fn worker_assistant_materials(
    state_dir: &Path,
    instance_key: &str,
) -> Result<BoundIdentity, ClientError> {
    load_worker_identity(state_dir, instance_key)
}

fn mark_intent_enabled(state_dir: &Path, intent: &RegistryIntent) -> Result<(), ClientError> {
    let mut done = intent.clone();
    done.enabled = true;
    done.persist(state_dir)?;
    Ok(())
}

fn identity_from_credential(
    opts: &RegistryClientOptions,
    keyring_source: &BoundIdentity,
    intent: &RegistryIntent,
    cred: DeviceAssistantCredential,
) -> Result<BoundIdentity, ClientError> {
    Ok(BoundIdentity {
        hub_url: opts.hub_url.clone(),
        discovery_url: cred.discovery_url,
        agent_id: cred.agent_id,
        agent_token: Some(cred.agent_token),
        ledger_id: intent.ledger_id.clone(),
        instance_id: intent.instance_id.clone(),
        host_signing_pkcs8_base64: intent.host_signing_pkcs8_base64.clone(),
        keyring: keyring_source.keyring.clone(),
    })
}

fn require_active_device(state_dir: &Path) -> Result<DeviceRegistrationRecord, ClientError> {
    let device = DeviceRegistrationRecord::load_from_state_dir(state_dir)?;
    if device.unbound || device.registration_blocked {
        return Err(ClientError::BindFailed("设备已解绑，禁止继续登记".into()));
    }
    device.require_device_token()?;
    Ok(device)
}

fn intent_device_keypair(intent: &RegistryIntent) -> Result<Ed25519KeyPair, ClientError> {
    let secret = intent
        .device_signing_pkcs8_base64
        .as_ref()
        .ok_or(ClientError::MissingCredentials("登记意图缺少设备私钥"))?;
    let pkcs8 = BASE64_STANDARD
        .decode(secret.expose_for_bearer_header())
        .map_err(|_| atlink_core::CoreError::InvalidBase64)?;
    Ok(Ed25519KeyPair::from_pkcs8(&pkcs8)?)
}

fn open_registry_http(opts: &RegistryClientOptions) -> Result<RegistryHttp, ClientError> {
    Ok(RegistryHttp {
        http: build_blocking_http_agent(),
        fence: build_domain_fence(&opts.hub_url, opts.allow_loopback)?,
        hub_url: opts.hub_url.clone(),
    })
}

fn fetch_challenge(
    http: &RegistryHttp,
    purpose: ChallengePurpose,
    device_id: Option<String>,
) -> Result<RegistryChallengeResponse, ClientError> {
    let url = join_hub_path(&http.hub_url, PATH_REGISTRY_CHALLENGE)?;
    http.fence.validate_machine_http_endpoint(&url)?;
    let req = RegistryChallengeRequest { purpose, device_id };
    if !req.valid() {
        return Err(ClientError::BindFailed("挑战请求字段非法".into()));
    }
    let resp: RegistryChallengeResponse =
        post_json_without_auth(&http.http, &url, &req, HttpEndpointKind::DeviceFlow)?;
    if !resp.valid() || resp.purpose != purpose {
        return Err(ClientError::BindFailed("挑战响应非法".into()));
    }
    Ok(resp)
}

fn opts_fence_discovery(
    opts: &RegistryClientOptions,
    discovery_url: &str,
) -> Result<(), ClientError> {
    let fence = build_domain_fence(&opts.hub_url, opts.allow_loopback)?;
    fence.validate_machine_http_endpoint(discovery_url)?;
    Ok(())
}

fn recover_device_token(
    opts: &RegistryClientOptions,
    intent: &RegistryIntent,
    device_id: &str,
) -> Result<RedactedSecret, ClientError> {
    let http = open_registry_http(opts)?;
    let challenge = fetch_challenge(
        &http,
        ChallengePurpose::RecoverDevice,
        Some(device_id.to_string()),
    )?;
    let device_kp = intent_device_keypair(intent)?;
    let mut req = DeviceRecoverTokenRequest {
        device_id: device_id.to_string(),
        challenge: challenge.challenge,
        expires_at_ms: challenge.expires_at_ms,
        device_sig_base64: String::new(),
    };
    req.device_sig_base64 = device_kp
        .sign(&device_recover_token_payload(&req, &opts.hub_url)?)
        .to_base64();
    if !req.valid() {
        return Err(ClientError::BindFailed("换发设备凭据请求字段非法".into()));
    }
    let url = join_hub_path(&opts.hub_url, PATH_REGISTRY_RECOVER_DEVICE)?;
    http.fence.validate_machine_http_endpoint(&url)?;
    let resp: DeviceRecoverTokenResponse =
        post_json_without_auth(&http.http, &url, &req, HttpEndpointKind::DeviceFlow)?;
    if !resp.valid() || resp.device_id != device_id {
        return Err(ClientError::BindFailed("换发设备凭据响应非法".into()));
    }
    Ok(resp.device_token)
}

fn lost_registry_response(err: &ClientError) -> bool {
    matches!(err, ClientError::HttpTransport(_))
}

/// 仅向登记时的 Hub 发起操作。返回结果不能用于另一台设备或重绑后的身份。
fn device_profile_request(
    opts: &RegistryClientOptions,
    action: &str,
    body: serde_json::Value,
) -> Result<serde_json::Value, ClientError> {
    let device = require_active_device(&opts.state_dir)?;
    if opts.hub_url.trim_end_matches('/') != device.hub_url.trim_end_matches('/')
        || device.device_id.is_empty()
        || !device
            .device_id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_".contains(&c))
    {
        return Err(ClientError::BindFailed("设备资料请求与登记不匹配".into()));
    }
    let http = open_registry_http(opts)?;
    let path = format!("/link/v0/devices/{}/{action}", device.device_id);
    let url = join_hub_path(&device.hub_url, &path)?;
    http.fence.validate_machine_http_endpoint(&url)?;
    let response = post_json_with_bearer(
        &http.http,
        &url,
        device.require_device_token()?,
        &body,
        HttpEndpointKind::DeviceFlow,
    )?;
    let active = require_active_device(&opts.state_dir)?;
    if active.device_id != device.device_id || active.hub_url != device.hub_url {
        return Err(ClientError::BindFailed("设备资料响应不匹配".into()));
    }
    Ok(response)
}

pub fn rename_registered_device(
    opts: &RegistryClientOptions,
    label: &str,
) -> Result<(), ClientError> {
    let label = label.trim();
    if label.is_empty()
        || label.chars().count() > 64
        || label.contains(['/', '\\'])
        || label.chars().any(char::is_control)
    {
        return Err(ClientError::BindFailed("电脑名称不合法".into()));
    }
    device_profile_request(opts, "rename", serde_json::json!({"machineLabel":label}))?;
    Ok(())
}

pub fn device_candidates(opts: &RegistryClientOptions) -> Result<serde_json::Value, ClientError> {
    device_profile_request(opts, "candidates", serde_json::json!({}))
}

#[cfg(test)]
mod credential_layout {
    use super::{disable_revoked_instance, persist_instance_credentials};
    use crate::storage::{
        BoundIdentity, IDENTITY_FILE_NAME, RegistryIntent, RegistryIntentKind,
        generate_random_hex_id,
    };
    use atlink_core::{
        AssuranceLevel, Ed25519KeyPair, RedactedSecret, TrustedKeyRing, TrustedOwnerKey,
    };
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
    use std::fs;
    use std::path::Path;

    fn identity(agent_id: &str) -> BoundIdentity {
        let (pkcs8, _) = Ed25519KeyPair::generate().unwrap();
        let owner = Ed25519KeyPair::from_seed(&[0x55; 32]).unwrap();
        BoundIdentity {
            hub_url: "https://link.example.test".into(),
            discovery_url: "https://link.example.test/link/v0/endpoint".into(),
            agent_id: agent_id.into(),
            agent_token: Some(RedactedSecret::new("tok-secret")),
            ledger_id: "ledger-layout".into(),
            instance_id: "inst-layout".into(),
            host_signing_pkcs8_base64: RedactedSecret::new(
                BASE64_STANDARD.encode(pkcs8.expose_bytes()),
            ),
            keyring: TrustedKeyRing::with_anchor(TrustedOwnerKey {
                key_id: owner.public_key().default_key_id(),
                public_key: owner.public_key(),
                assurance_level: AssuranceLevel::Aal1HubHosted,
            }),
        }
    }

    fn intent() -> RegistryIntent {
        RegistryIntent {
            kind: RegistryIntentKind::Add,
            instance_key: "inst-key-0002".into(),
            idempotency_key: "idem-layout".into(),
            ledger_id: "ledger-layout".into(),
            instance_id: "inst-layout".into(),
            host_signing_pkcs8_base64: identity("ag-layout").host_signing_pkcs8_base64,
            device_signing_pkcs8_base64: None,
            first_agent_id: None,
            add_assistants: false,
            device_id: None,
            enabled: false,
            revoked: false,
        }
    }

    fn contains_token(dir: &Path) -> bool {
        fn walk(path: &Path, hit: &mut bool) {
            if *hit || !path.exists() {
                return;
            }
            if path.is_file() {
                if fs::read(path)
                    .ok()
                    .is_some_and(|bytes| bytes.windows(10).any(|w| w == b"tok-secret"))
                {
                    *hit = true;
                }
                return;
            }
            if let Ok(entries) = fs::read_dir(path) {
                for entry in entries.flatten() {
                    walk(&entry.path(), hit);
                }
            }
        }
        let mut hit = false;
        walk(dir, &mut hit);
        hit
    }

    #[test]
    fn instance_copy_removes_root_identity_and_revoke_leaves_no_token() {
        let dir = std::env::temp_dir().join(format!(
            "atlink-root-id-{}-{}",
            std::process::id(),
            generate_random_hex_id(4).unwrap()
        ));
        fs::create_dir_all(&dir).unwrap();
        let bound = identity("ag-layout");
        bound.save_to_dir(&dir).unwrap();
        persist_instance_credentials(&dir, &intent(), &bound).unwrap();
        assert!(!dir.join(IDENTITY_FILE_NAME).exists());
        bound.save_to_dir(&dir).unwrap();
        disable_revoked_instance(&dir, "inst-key-0002", "ag-layout").unwrap();
        assert!(!contains_token(&dir), "吊销后状态目录不得残留助手令牌");
        let _ = fs::remove_dir_all(&dir);
    }
}
