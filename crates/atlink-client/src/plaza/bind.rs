//! ATLink Plaza v0 设备授权绑定流（独立重算 `short_sas` + `aal1_hub_hosted` 验签 + 多城目录落盘）。

use crate::bind::{
    BindConfirmPrompt, BindDisplayInfo, BindInteraction, build_blocking_http_agent,
    build_domain_fence, join_hub_path, post_json_without_auth, render_qr_terminal,
};
use crate::error::ClientError;
use crate::plaza::storage::{
    PlazaResidentIdentity, PlazaTaskLedger, canonical_city_origin, is_safe_resident_id,
    plaza_resident_dir,
};
use atlink_core::{
    AssuranceLevel, Ed25519KeyPair, Ed25519PublicKey, HttpEndpointKind, RedactedSecret,
    compute_short_sas,
    plaza::{
        PlazaDeviceAuthorizeExt, PlazaDeviceAuthorizeRequest, PlazaDeviceAuthorizeResponse,
        PlazaDeviceTokenRequest, PlazaDeviceTokenResponse, verify_plaza_device_bind_confirm,
    },
};
use base64::{Engine, engine::general_purpose::STANDARD as BASE64_STANDARD};
use serde::Deserialize;
use std::path::PathBuf;
use std::thread;
use std::time::Duration;
use url::Url;

const PLAZA_DEVICE_GRANT_TYPE: &str = "urn:ietf:params:oauth:grant-type:device_code";
const PLAZA_SCOPE_RESIDENT: &str = "plaza:resident";
const PLAZA_AAL_HUB_HOSTED: &str = "aal1_hub_hosted";

/// 广场居民设备授权绑定选项（完全域名中立，任意符合 ATLink 宪法的城邦均可接入）。
#[derive(Debug, Clone)]
pub struct PlazaBindOptions {
    pub city_origin: String,
    pub hub_url: String,
    pub state_dir: PathBuf,
    pub client_id: String,
    /// 生产必须为 false；仅本地回环测试允许开启。
    pub allow_loopback: bool,
    pub max_poll_attempts: u32,
    pub poll_interval_override_ms: Option<u64>,
}

#[derive(Deserialize)]
struct DeviceErrorBody {
    error: Option<String>,
}

fn is_loopback_host_str(host: &str) -> bool {
    matches!(host, "127.0.0.1" | "localhost" | "::1" | "[::1]")
}

fn validate_city_origin(city_origin: &str, allow_loopback: bool) -> Result<String, ClientError> {
    let parsed = Url::parse(city_origin.trim())
        .map_err(|_| atlink_core::CoreError::InvalidUrl("city_origin 语法非法"))?;
    let scheme = parsed.scheme();
    if scheme != "https" && !(allow_loopback && scheme == "http") {
        return Err(ClientError::BindFailed(
            "city_origin 必须使用 https（仅回环测试允许 http）".into(),
        ));
    }
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(ClientError::BindFailed(
            "city_origin 不得携带认证信息、查询串或片段".into(),
        ));
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| ClientError::BindFailed("city_origin 缺少主机名".into()))?;
    // 明文 http 仅允许本机回环，绝不放行公网主机。
    if scheme == "http" && !is_loopback_host_str(host) {
        return Err(ClientError::BindFailed(
            "明文 http 仅允许本机回环城邦".into(),
        ));
    }
    Ok(canonical_city_origin(city_origin))
}

fn validate_verification_uri(
    verification_uri: &str,
    city_origin: &str,
    allow_loopback: bool,
) -> Result<(), ClientError> {
    let parsed = Url::parse(verification_uri)
        .map_err(|_| atlink_core::CoreError::InvalidUrl("verification_uri 语法非法"))?;
    let city = Url::parse(city_origin)
        .map_err(|_| atlink_core::CoreError::InvalidUrl("city_origin 语法非法"))?;
    if parsed.scheme() != "https" && !(allow_loopback && parsed.scheme() == "http") {
        return Err(ClientError::BindFailed("verification_uri 协议非法".into()));
    }
    if parsed.scheme() == "http" && !parsed.host_str().is_some_and(is_loopback_host_str) {
        return Err(ClientError::BindFailed(
            "明文 http 的 verification_uri 仅允许本机回环".into(),
        ));
    }
    if parsed.host_str() != city.host_str() || parsed.port() != city.port() {
        return Err(ClientError::BindFailed(
            "verification_uri 主机与目标 city_origin 不一致，已拒绝".into(),
        ));
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(ClientError::BindFailed(
            "verification_uri 不得在 URL 中夹带查询参数或凭据".into(),
        ));
    }
    Ok(())
}

/// 执行 ATLink Plaza v0 设备授权绑定：
/// 1. 本机生成 Ed25519 居民密钥对；
/// 2. 请求 `/plaza/v0/device/authorize` 并展示 `verification_uri`、`user_code` 与终端二维码；
/// 3. 轮询 `/plaza/v0/device/token` 直至授权完成；
/// 4. 独立验证 `bind_confirm_sig_hex` 并本机重算 8 位 `short_sas`，经主人 `[y/N]` 确认后原子落盘 `0600`。
pub fn perform_plaza_bind(
    opts: &PlazaBindOptions,
    interaction: &mut dyn BindInteraction,
) -> Result<PlazaResidentIdentity, ClientError> {
    let city_origin = validate_city_origin(&opts.city_origin, opts.allow_loopback)?;
    let fence = build_domain_fence(&opts.hub_url, opts.allow_loopback)?;
    let auth_url = join_hub_path(&opts.hub_url, "/plaza/v0/device/authorize")?;
    let token_url = join_hub_path(&opts.hub_url, "/plaza/v0/device/token")?;
    fence.validate_machine_http_endpoint(&auth_url)?;
    fence.validate_machine_http_endpoint(&token_url)?;

    let (pkcs8, resident_kp) = Ed25519KeyPair::generate()?;
    let resident_pub_hex = resident_kp.public_key().to_hex_lower();
    let http = build_blocking_http_agent();

    let auth_req = PlazaDeviceAuthorizeRequest {
        client_id: opts.client_id.clone(),
        scope: PLAZA_SCOPE_RESIDENT.to_string(),
        atlink_extension: PlazaDeviceAuthorizeExt {
            city_origin: city_origin.clone(),
            resident_signing_pub_key_hex: resident_pub_hex.clone(),
            aal: PLAZA_AAL_HUB_HOSTED.to_string(),
        },
    };
    let auth_resp: PlazaDeviceAuthorizeResponse =
        post_json_without_auth(&http, &auth_url, &auth_req, HttpEndpointKind::DeviceFlow)?;
    // 先过核心围栏（同主机/同可注册父域、拒 userinfo、拒 user_code 入路径/查询/分片），再要求与目标城邦同源。
    fence.validate_verification_uri(&auth_resp.verification_uri, Some(&auth_resp.user_code))?;
    validate_verification_uri(
        &auth_resp.verification_uri,
        &city_origin,
        opts.allow_loopback,
    )?;

    let qr_art = render_qr_terminal(&auth_resp.verification_uri)?;
    interaction.show_device_code(&BindDisplayInfo {
        user_code: auth_resp.user_code.clone(),
        verification_uri: auth_resp.verification_uri.clone(),
        qr_convenience_url: auth_resp.verification_uri.clone(),
        qr_terminal_art: qr_art,
    });

    let mut interval_ms = opts
        .poll_interval_override_ms
        .unwrap_or_else(|| auth_resp.interval.clamp(1, 30) * 1000);

    let token_resp = loop_poll_device_token(
        &http,
        &token_url,
        &opts.client_id,
        &auth_resp.device_code,
        opts.max_poll_attempts.max(1),
        &mut interval_ms,
        interaction,
    )?;

    // 远端响应不可信：在任何落盘与目录拼接之前先校验关键字段。
    if !is_safe_resident_id(token_resp.resident_id.trim()) {
        return Err(ClientError::BindFailed(
            "城邦返回的 resident_id 不是合法 UUID，已拒绝".into(),
        ));
    }
    if token_resp
        .resident_token
        .expose_for_bearer_header()
        .is_empty()
        || token_resp.binding_epoch < 1
        || token_resp.key_epoch < 1
        || !matches!(
            token_resp.status.as_str(),
            "draft" | "trial_pending" | "active" | "paused" | "suspended" | "revoked"
        )
    {
        return Err(ClientError::BindFailed(
            "城邦返回的居民凭据、状态或代次字段无效".into(),
        ));
    }

    // 独立验证主人绑定确认签名，绝不信任未验签响应。
    verify_plaza_device_bind_confirm(
        &resident_kp.public_key(),
        &token_resp.owner_approval_pub_key_hex,
        &token_resp.bind_confirm_sig_hex,
    )?;

    let owner_pub = Ed25519PublicKey::from_hex(&token_resp.owner_approval_pub_key_hex)?;
    let short_sas = compute_short_sas(
        resident_kp.public_key().as_bytes(),
        owner_pub.as_bytes(),
        AssuranceLevel::Aal1HubHosted,
    );

    let confirmed = interaction.confirm_sas(&BindConfirmPrompt {
        short_sas: short_sas.clone(),
        locked_assurance_level: AssuranceLevel::Aal1HubHosted,
        wire_claimed_level_mismatch: false,
        owner_key_id: owner_pub.default_key_id(),
    })?;
    if !confirmed {
        return Err(ClientError::BindCancelled);
    }

    let identity = PlazaResidentIdentity {
        city_origin: city_origin.clone(),
        hub_url: opts.hub_url.clone(),
        resident_id: token_resp.resident_id.clone(),
        resident_token: token_resp.resident_token,
        binding_epoch: token_resp.binding_epoch,
        key_epoch: token_resp.key_epoch,
        status: token_resp.status,
        resident_signing_pkcs8_base64: RedactedSecret::new(
            BASE64_STANDARD.encode(pkcs8.expose_bytes()),
        ),
        resident_signing_pub_key_hex: resident_pub_hex,
        owner_approval_pub_key_hex: token_resp.owner_approval_pub_key_hex,
        bind_confirm_sig_hex: token_resp.bind_confirm_sig_hex,
        short_sas,
        aal: PLAZA_AAL_HUB_HOSTED.to_string(),
        min_expected_connection_epoch: 0,
        allow_loopback: opts.allow_loopback,
    };
    identity.save_to_root(&opts.state_dir)?;
    let resident_dir = plaza_resident_dir(&opts.state_dir, &city_origin, &identity.resident_id)?;
    let _ledger = PlazaTaskLedger::open(&resident_dir)?;
    Ok(identity)
}

fn loop_poll_device_token(
    http: &ureq::Agent,
    token_url: &str,
    client_id: &str,
    device_code: &str,
    max_attempts: u32,
    interval_ms: &mut u64,
    interaction: &mut dyn BindInteraction,
) -> Result<PlazaDeviceTokenResponse, ClientError> {
    let poll_req = PlazaDeviceTokenRequest {
        grant_type: PLAZA_DEVICE_GRANT_TYPE.to_string(),
        client_id: client_id.to_string(),
        device_code: device_code.to_string(),
    };
    for attempt in 0..max_attempts {
        if interaction.is_cancelled() {
            return Err(ClientError::BindCancelled);
        }
        if attempt > 0 {
            // 分片休眠，确保主人取消能在 100ms 内生效。
            let mut waited = 0u64;
            while waited < *interval_ms {
                if interaction.is_cancelled() {
                    return Err(ClientError::BindCancelled);
                }
                let step = (*interval_ms - waited).min(100);
                thread::sleep(Duration::from_millis(step));
                waited += step;
            }
        }
        let mut resp = http
            .post(token_url)
            .send_json(&poll_req)
            .map_err(|e| ClientError::HttpTransport(e.to_string()))?;
        let status = resp.status().as_u16();
        let text = resp
            .body_mut()
            .read_to_string()
            .map_err(|e| ClientError::HttpTransport(e.to_string()))?;
        if (200..300).contains(&status) {
            return Ok(serde_json::from_str(&text)?);
        }
        // 临时性服务端错误或限流：退避重试，不直接判定绑定失败。
        if status == 429 || (500..600).contains(&status) {
            *interval_ms = (*interval_ms + 2000).min(30_000);
            continue;
        }
        let code = serde_json::from_str::<DeviceErrorBody>(&text)
            .ok()
            .and_then(|b| b.error)
            .unwrap_or_default();
        match code.as_str() {
            "authorization_pending" => continue,
            "slow_down" => {
                *interval_ms = (*interval_ms + 5000).min(30_000);
                continue;
            }
            "access_denied" => {
                return Err(ClientError::BindFailed("网页端已拒绝本次绑定请求".into()));
            }
            "expired_token" => {
                return Err(ClientError::BindFailed(
                    "设备绑定码已过期，请重新发起".into(),
                ));
            }
            other => {
                return Err(ClientError::BindFailed(format!(
                    "设备令牌轮询失败（HTTP {status}：{other}）"
                )));
            }
        }
    }
    Err(ClientError::BindFailed("等待网页确认超时".into()))
}
