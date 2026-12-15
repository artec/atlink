//! 设备授权流（RFC 8628 改良）、终端二维码渲染、SAS `[y/N]` 核对与本地信任等级单方裁定
//!（规范 §2.1、AL-I1、AL-I10）。

use crate::error::ClientError;
use crate::storage::{BoundIdentity, LocalLedger, generate_random_hex_id};
use atlink_core::{
    AssuranceLevel, BindingChannel, DomainFence, Ed25519KeyPair, Ed25519PublicKey,
    Ed25519Signature, ErrorDisposition, HttpEndpointKind, PendingBindCeremony, RedactedSecret,
    TrustedKeyRing, classify_http_error, normalize_user_code,
    wire::{
        ClientSoftwareInfo, DeviceAuthorizeRequest, DeviceAuthorizeResponse, DevicePollStatus,
        DeviceTokenPollResponse,
    },
};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use qrcode::QrCode;
use qrcode::render::unicode;
use serde::Deserialize;
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::sync::Once;
use std::thread;
use std::time::Duration;
use url::Url;

static INSTALL_RING_TLS: Once = Once::new();

/// 安装纯 `ring` 作为全局 `rustls` CryptoProvider（对齐 CLAT 零 `aws-lc-rs`/`cmake` 基线，幂等调用）。
#[allow(deprecated)]
pub fn ensure_rustls_ring_provider() {
    INSTALL_RING_TLS.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

/// 展示给电脑终端主人的设备授权引导信息。
#[derive(Debug, Clone)]
pub struct BindDisplayInfo {
    pub user_code: String,
    pub verification_uri: String,
    pub qr_convenience_url: String,
    pub qr_terminal_art: String,
}

/// 展示给电脑终端主人执行 `[y/N]` 最终核对的 SAS 与本机锁定等级信息。
#[derive(Debug, Clone)]
pub struct BindConfirmPrompt {
    pub short_sas: String,
    pub locked_assurance_level: AssuranceLevel,
    pub wire_claimed_level_mismatch: bool,
    pub owner_key_id: String,
}

/// 设备绑定终端交互钩子（生产用标准输入输出，测试或 Web/Desktop 宿主机可注入自定义实现）。
pub trait BindInteraction {
    /// 展示授权页地址、8 位 `userCode` 与基于 `qrHandle` 的终端二维码。
    fn show_device_code(&mut self, info: &BindDisplayInfo);

    /// 展示 `short_sas` 与本机锁定信任等级，必须由主人在电脑终端 `[y/N]` 确认。
    fn confirm_sas(&mut self, prompt: &BindConfirmPrompt) -> Result<bool, ClientError>;

    /// 轮询等待期间检查调用方是否已取消本次绑定（默认不取消）。
    fn is_cancelled(&self) -> bool {
        false
    }
}

/// 默认终端交互实现（提示输出到 stderr，交互读取 stdin，默认拒绝 `N`）。
pub struct TerminalBindInteraction;

impl BindInteraction for TerminalBindInteraction {
    fn show_device_code(&mut self, info: &BindDisplayInfo) {
        let mut err = io::stderr().lock();
        let _ = writeln!(err, "\n=== ATLink 设备绑定 ===");
        let _ = writeln!(
            err,
            "请使用手机扫码或手动打开确认页：{}",
            info.verification_uri
        );
        let _ = writeln!(err, "终端核对码（userCode）：{}", info.user_code);
        let _ = writeln!(
            err,
            "二维码便利链接（仅含不透明 qrHandle）：{}",
            info.qr_convenience_url
        );
        let _ = writeln!(err, "\n{}", info.qr_terminal_art);
        let _ = writeln!(err, "等待手机端完成确认...");
    }

    fn confirm_sas(&mut self, prompt: &BindConfirmPrompt) -> Result<bool, ClientError> {
        let mut err = io::stderr().lock();
        let _ = writeln!(err, "\n=== 请核对手机端与本终端显示的 SAS 校验码 ===");
        let _ = writeln!(err, "short_sas       : {}", prompt.short_sas);
        let _ = writeln!(
            err,
            "本机锁定信任等级: {}",
            prompt.locked_assurance_level.as_str()
        );
        let _ = writeln!(err, "主人审批钥匙 ID : {}", prompt.owner_key_id);
        if prompt.wire_claimed_level_mismatch {
            let _ = writeln!(
                err,
                "[安全警告] Hub 报文自称信任等级与本机绑定渠道不符，已被本机忽略并强制锁定！"
            );
        }
        let _ = write!(err, "请确认手机端 SAS 完全一致后再落盘 [y/N]: ");
        let _ = err.flush();

        let mut line = String::new();
        io::stdin().lock().read_line(&mut line)?;
        let answer = line.trim().to_ascii_lowercase();
        Ok(matches!(answer.as_str(), "y" | "yes"))
    }
}

/// 经 Hub 托管网页/小程序设备授权流绑定配置（AL-I1：本流无条件锁定 `aal1_hub_hosted`）。
#[derive(Debug, Clone)]
pub struct BindOptions {
    pub hub_url: String,
    pub state_dir: PathBuf,
    pub machine_label: String,
    pub software: ClientSoftwareInfo,
    /// 生产必须为 false；仅本地回环测试夹具允许开启 `http://127.0.0.1`。
    pub allow_loopback: bool,
    pub max_poll_attempts: u32,
    pub poll_interval_override_ms: Option<u64>,
}

/// 将任意 URL 渲染为紧凑的终端 Unicode 半块二维码。
pub fn render_qr_terminal(content: &str) -> Result<String, ClientError> {
    let code = QrCode::new(content.as_bytes())
        .map_err(|e| ClientError::BindFailed(format!("生成二维码失败：{e}")))?;
    Ok(code.render::<unicode::Dense1x2>().quiet_zone(true).build())
}

/// 构建带不透明 `qrHandle` 的扫码便利链接（严禁包含 `userCode`，AL-I10）。
pub fn build_qr_convenience_url(
    verification_uri: &str,
    qr_handle: &str,
) -> Result<String, ClientError> {
    if qr_handle.trim().is_empty() {
        return Err(ClientError::BindFailed("qrHandle 不能为空".into()));
    }
    let parsed = Url::parse(verification_uri)
        .map_err(|_| atlink_core::CoreError::InvalidUrl("verificationUri 语法非法"))?;
    let mut qr_url = parsed.clone();
    qr_url.set_path("/d");
    qr_url.set_query(None);
    qr_url.set_fragment(None);
    qr_url.query_pairs_mut().append_pair("h", qr_handle);
    Ok(qr_url.into())
}

/// 执行经 Hub 托管网页/小程序的设备授权流：
/// 严格执行 AL-I1，函数内部无条件强制锁定 `BindingChannel::HubHostedWebOrMiniProgram`
///（`aal1_hub_hosted`），彻底杜绝经网页流锚定 `aal2_independent`。
pub fn perform_device_bind(
    opts: &BindOptions,
    interaction: &mut dyn BindInteraction,
) -> Result<BoundIdentity, ClientError> {
    let fence = build_domain_fence(&opts.hub_url, opts.allow_loopback)?;
    let (pkcs8, host_kp) = Ed25519KeyPair::generate()?;
    let ledger_id = generate_random_hex_id(16)?;
    let instance_id = generate_random_hex_id(16)?;
    let ceremony = PendingBindCeremony::new(
        host_kp.public_key(),
        BindingChannel::HubHostedWebOrMiniProgram,
    );

    let http = build_blocking_http_agent();
    let authorize_url = join_hub_path(&opts.hub_url, "/link/v0/device/authorize")?;
    fence.validate_machine_http_endpoint(&authorize_url)?;

    let auth_req = DeviceAuthorizeRequest {
        client_info: opts.software.clone(),
        machine_label: opts.machine_label.clone(),
        ledger_id: ledger_id.clone(),
        host_signing_pub_key: host_kp.public_key(),
    };
    let auth_resp: DeviceAuthorizeResponse = post_json_without_auth(
        &http,
        &authorize_url,
        &auth_req,
        HttpEndpointKind::DeviceFlow,
    )?;

    let normalized_code = normalize_user_code(&auth_resp.user_code)?;
    fence.validate_verification_uri(&auth_resp.verification_uri, Some(&normalized_code))?;
    let qr_url = build_qr_convenience_url(&auth_resp.verification_uri, &auth_resp.qr_handle)?;
    let qr_art = render_qr_terminal(&qr_url)?;

    interaction.show_device_code(&BindDisplayInfo {
        user_code: normalized_code,
        verification_uri: auth_resp.verification_uri.clone(),
        qr_convenience_url: qr_url,
        qr_terminal_art: qr_art,
    });

    let token_url = join_hub_path(&opts.hub_url, "/link/v0/device/token")?;
    let confirmed = poll_until_confirmed(
        &http,
        &fence,
        token_url,
        &auth_resp.device_code,
        auth_resp.poll_interval,
        opts,
        interaction,
    )?;

    finalize_and_persist_bind(
        opts,
        &fence,
        &ceremony,
        &pkcs8,
        ledger_id,
        instance_id,
        confirmed,
        interaction,
    )
}

/// 离线/独立终端渠道导入 `aal2_independent` 主人审批公钥（规范 §2.1）。
pub fn bind_independent_owner_key(
    identity: &mut BoundIdentity,
    state_dir: &std::path::Path,
    owner_pub_key: Ed25519PublicKey,
    bind_confirm_sig: &Ed25519Signature,
    interaction: &mut dyn BindInteraction,
) -> Result<String, ClientError> {
    let host_kp = identity.host_keypair()?;
    let ceremony = PendingBindCeremony::new(
        host_kp.public_key(),
        BindingChannel::IndependentTerminalChannel {
            requested_level: AssuranceLevel::Aal2Independent,
        },
    );
    let preview = ceremony.verify_confirmation(owner_pub_key, bind_confirm_sig, None)?;
    let key_id = owner_pub_key.default_key_id();
    let accepted = interaction.confirm_sas(&BindConfirmPrompt {
        short_sas: preview.short_sas.clone(),
        locked_assurance_level: preview.locked_assurance_level,
        wire_claimed_level_mismatch: false,
        owner_key_id: key_id.clone(),
    })?;
    let anchored = preview.finalize_after_owner_confirmation(accepted)?;
    identity.keyring.insert_locally_verified(anchored);
    identity.save_to_dir(state_dir)?;
    Ok(key_id)
}

#[allow(clippy::too_many_arguments)]
fn finalize_and_persist_bind(
    opts: &BindOptions,
    fence: &DomainFence,
    ceremony: &PendingBindCeremony,
    pkcs8: &atlink_core::RedactedBytes,
    ledger_id: String,
    instance_id: String,
    confirmed: DeviceTokenPollResponse,
    interaction: &mut dyn BindInteraction,
) -> Result<BoundIdentity, ClientError> {
    let agent_id = confirmed
        .agent_id
        .ok_or_else(|| ClientError::BindFailed("confirmed 响应缺少 agentId".into()))?;
    let agent_token = confirmed
        .agent_token
        .ok_or_else(|| ClientError::BindFailed("confirmed 响应缺少 agentToken".into()))?;
    let discovery_url = confirmed
        .discovery_url
        .ok_or_else(|| ClientError::BindFailed("confirmed 响应缺少 discoveryUrl".into()))?;
    fence.validate_machine_http_endpoint(&discovery_url)?;

    let owner_pub = confirmed
        .owner_approval_pub_key
        .ok_or_else(|| ClientError::BindFailed("confirmed 响应缺少 ownerApprovalPubKey".into()))?;
    let sig_b64 = confirmed
        .bind_confirm_sig_base64
        .ok_or_else(|| ClientError::BindFailed("confirmed 响应缺少 bindConfirmSigBase64".into()))?;
    let sig = Ed25519Signature::from_base64(&sig_b64)?;

    let preview = ceremony.verify_confirmation(
        owner_pub,
        &sig,
        confirmed.claimed_assurance_level.as_deref(),
    )?;
    let accepted = interaction.confirm_sas(&BindConfirmPrompt {
        short_sas: preview.short_sas.clone(),
        locked_assurance_level: preview.locked_assurance_level,
        wire_claimed_level_mismatch: preview.wire_claimed_level_mismatch,
        owner_key_id: owner_pub.default_key_id(),
    })?;
    let anchored = preview.finalize_after_owner_confirmation(accepted)?;

    let identity = BoundIdentity {
        hub_url: opts.hub_url.clone(),
        discovery_url,
        agent_id,
        agent_token: Some(agent_token),
        ledger_id: ledger_id.clone(),
        instance_id,
        host_signing_pkcs8_base64: RedactedSecret::new(
            BASE64_STANDARD.encode(pkcs8.expose_bytes()),
        ),
        keyring: TrustedKeyRing::with_anchor(anchored),
    };
    identity.save_to_dir(&opts.state_dir)?;
    let _ = LocalLedger::open(&opts.state_dir, &ledger_id)?;
    Ok(identity)
}

#[allow(clippy::too_many_arguments)]
fn poll_until_confirmed(
    http: &ureq::Agent,
    fence: &DomainFence,
    mut token_url: String,
    device_code: &str,
    server_poll_interval_s: u64,
    opts: &BindOptions,
    interaction: &dyn BindInteraction,
) -> Result<DeviceTokenPollResponse, ClientError> {
    let sleep_ms = opts
        .poll_interval_override_ms
        .unwrap_or_else(|| server_poll_interval_s.clamp(1, 30) * 1_000);
    let max_attempts = opts.max_poll_attempts.max(1);

    for _ in 0..max_attempts {
        if interaction.is_cancelled() {
            return Err(ClientError::BindCancelled);
        }
        fence.validate_machine_http_endpoint(&token_url)?;
        let body = serde_json::json!({ "deviceCode": device_code });
        let resp: DeviceTokenPollResponse =
            post_json_without_auth(http, &token_url, &body, HttpEndpointKind::DeviceFlow)?;
        match resp.status {
            DevicePollStatus::Pending | DevicePollStatus::Scanned => {
                if sleep_poll_interruptible(sleep_ms, interaction) {
                    return Err(ClientError::BindCancelled);
                }
            }
            DevicePollStatus::Redirect => {
                let next = resp.redirect_url.ok_or_else(|| {
                    ClientError::BindFailed("redirect 响应缺少 redirectUrl".into())
                })?;
                fence.validate_machine_http_endpoint(&next)?;
                token_url = next;
            }
            DevicePollStatus::Confirmed => return Ok(resp),
            DevicePollStatus::Expired => {
                return Err(ClientError::BindFailed("设备授权码已过期".into()));
            }
            DevicePollStatus::Denied => {
                return Err(ClientError::BindFailed("手机端已拒绝本次绑定".into()));
            }
        }
    }
    Err(ClientError::BindFailed("设备授权轮询超时".into()))
}

fn sleep_poll_interruptible(total_ms: u64, interaction: &dyn BindInteraction) -> bool {
    let mut remaining = total_ms;
    while remaining > 0 {
        if interaction.is_cancelled() {
            return true;
        }
        let step = remaining.min(100);
        thread::sleep(Duration::from_millis(step));
        remaining -= step;
    }
    interaction.is_cancelled()
}

/// 根据是否显式启用本地回环模式构造域名围栏。
pub(crate) fn build_domain_fence(
    hub_url: &str,
    allow_loopback: bool,
) -> Result<DomainFence, ClientError> {
    if allow_loopback {
        Ok(DomainFence::for_loopback_testing(hub_url)?)
    } else {
        Ok(DomainFence::new(hub_url)?)
    }
}

/// 构造阻塞式 `ureq` 客户端（先安装纯 `ring` TLS Provider，禁用自动状态抛错交由三分类函数处置）。
pub(crate) fn build_blocking_http_agent() -> ureq::Agent {
    ensure_rustls_ring_provider();
    let config = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(30)))
        .build();
    ureq::Agent::new_with_config(config)
}

/// 拼接 Hub 基础 URL 与固定路径。
pub(crate) fn join_hub_path(hub_url: &str, path: &str) -> Result<String, ClientError> {
    let mut parsed =
        Url::parse(hub_url).map_err(|_| atlink_core::CoreError::InvalidUrl("hub_url 语法非法"))?;
    parsed.set_path(path);
    parsed.set_query(None);
    parsed.set_fragment(None);
    Ok(parsed.into())
}

#[derive(Deserialize)]
struct ErrorBody {
    error: Option<String>,
}

/// 执行无鉴权 JSON POST 并按规范 §3.5 分类错误。
pub(crate) fn post_json_without_auth<Req: serde::Serialize, Resp: serde::de::DeserializeOwned>(
    http: &ureq::Agent,
    url: &str,
    body: &Req,
    kind: HttpEndpointKind,
) -> Result<Resp, ClientError> {
    let mut resp = http
        .post(url)
        .send_json(body)
        .map_err(|e| ClientError::HttpTransport(e.to_string()))?;
    parse_http_json_response(&mut resp, kind)
}

/// 执行携带 `Authorization: Bearer` 头的 JSON POST（凭据绝不入 URL 或错误字符串）。
pub(crate) fn post_json_with_bearer<Req: serde::Serialize, Resp: serde::de::DeserializeOwned>(
    http: &ureq::Agent,
    url: &str,
    bearer_token: &RedactedSecret,
    body: &Req,
    kind: HttpEndpointKind,
) -> Result<Resp, ClientError> {
    let mut resp = http
        .post(url)
        .header("Authorization", &bearer_token.bearer_header_value())
        .send_json(body)
        .map_err(|e| ClientError::HttpTransport(e.to_string()))?;
    parse_http_json_response(&mut resp, kind)
}

fn parse_http_json_response<Resp: serde::de::DeserializeOwned>(
    resp: &mut ureq::http::Response<ureq::Body>,
    kind: HttpEndpointKind,
) -> Result<Resp, ClientError> {
    let status = resp.status().as_u16();
    let text = resp
        .body_mut()
        .read_to_string()
        .map_err(|e| ClientError::HttpTransport(e.to_string()))?;
    if !(200..300).contains(&status) {
        let error_code = serde_json::from_str::<ErrorBody>(&text)
            .ok()
            .and_then(|b| b.error);
        let disposition: ErrorDisposition =
            classify_http_error(kind, status, error_code.as_deref());
        return Err(ClientError::HttpStatus {
            status,
            error_code,
            disposition,
        });
    }
    Ok(serde_json::from_str(&text)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qr_convenience_url_uses_opaque_handle_and_renders_unicode_qr() {
        let url = build_qr_convenience_url("https://app.example.com/device", "hdl-9988").unwrap();
        assert_eq!(url, "https://app.example.com/d?h=hdl-9988");
        assert!(!url.contains("ABCD"));
        let art = render_qr_terminal(&url).unwrap();
        assert!(!art.is_empty());
    }
}
