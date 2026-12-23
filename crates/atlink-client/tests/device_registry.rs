//! 客户端设备登记：旧 Hub 兼容、意图先落盘、磁盘失败不得接单。

use atlink_client::{
    BindConfirmPrompt, BindDisplayInfo, BindInteraction, BindOptions, ClientError,
    RegistryClientOptions, ensure_secure_dir_0700, generate_random_hex_id,
    instance_may_accept_work, perform_device_bind, probe_hub_capabilities,
};
use atlink_core::{
    AssuranceLevel, Ed25519KeyPair,
    crypto::sign_bind_confirm,
    wire::{
        AssistantCardinality, ClientSoftwareInfo, DeviceAuthorizeResponse, DevicePollStatus,
        DeviceTokenPollResponse,
    },
};
use serde_json::Value;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::thread;

struct AcceptSas;

impl BindInteraction for AcceptSas {
    fn show_device_code(&mut self, _info: &BindDisplayInfo) {}
    fn confirm_sas(&mut self, _prompt: &BindConfirmPrompt) -> Result<bool, ClientError> {
        Ok(true)
    }
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "atlink-w06-{tag}-{}",
        generate_random_hex_id(6).unwrap()
    ));
    ensure_secure_dir_0700(&dir).unwrap();
    dir
}

fn read_http_request(stream: &mut TcpStream) -> (String, String) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut first = String::new();
    reader.read_line(&mut first).unwrap();
    let mut content_len = 0usize;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        if line == "\r\n" || line.is_empty() {
            break;
        }
        if let Some(rest) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            content_len = rest.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0u8; content_len];
    if content_len > 0 {
        reader.read_exact(&mut body).unwrap();
    }
    (first, String::from_utf8_lossy(&body).into_owned())
}

fn write_http_json(stream: &mut TcpStream, status: &str, body: &Value) {
    let payload = body.to_string();
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        payload.len()
    );
    stream.write_all(resp.as_bytes()).unwrap();
}

#[test]
fn old_hub_capability_probe_404_keeps_single_assistant() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let (first, _) = read_http_request(&mut stream);
        assert!(first.contains("/link/v0/capabilities"));
        write_http_json(
            &mut stream,
            "404 Not Found",
            &serde_json::json!({ "error": "capability_absent" }),
        );
    });
    let opts = RegistryClientOptions {
        hub_url: format!("http://{addr}"),
        state_dir: temp_dir("probe-404"),
        allow_loopback: true,
    };
    assert_eq!(
        probe_hub_capabilities(&opts).unwrap(),
        AssistantCardinality::SingleAssistant
    );
    server.join().unwrap();
}

#[test]
fn old_hub_bind_still_writes_root_identity_without_device_dir() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let owner_kp = Ed25519KeyPair::from_seed(&[0x77; 32]).unwrap();
    let owner_pub = owner_kp.public_key();
    let server = thread::spawn(move || {
        let mut host_pub = None;
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().unwrap();
            let (first, body) = read_http_request(&mut stream);
            if first.contains("/device/authorize") {
                let req: Value = serde_json::from_str(&body).unwrap();
                host_pub = Some(
                    atlink_core::Ed25519PublicKey::from_hex(
                        req["hostSigningPubKey"].as_str().unwrap(),
                    )
                    .unwrap(),
                );
                let resp = DeviceAuthorizeResponse {
                    device_code: "dev-1".into(),
                    user_code: "ABCD-1234".into(),
                    verification_uri: format!("http://{addr}/device"),
                    qr_handle: "opaque-hdl".into(),
                    expires_in: 60,
                    poll_interval: 1,
                };
                write_http_json(&mut stream, "200 OK", &serde_json::to_value(resp).unwrap());
            } else {
                let sig = sign_bind_confirm(
                    &owner_kp,
                    host_pub.as_ref().unwrap(),
                    AssuranceLevel::Aal1HubHosted,
                );
                let resp = DeviceTokenPollResponse {
                    status: DevicePollStatus::Confirmed,
                    redirect_url: None,
                    agent_id: Some("ag-demo".into()),
                    agent_token: Some(atlink_core::RedactedSecret::new("tok-demo")),
                    discovery_url: Some(format!("http://{addr}/link/v0/endpoint")),
                    owner_approval_pub_key: Some(owner_pub),
                    bind_confirm_sig_base64: Some(sig.to_base64()),
                    claimed_assurance_level: None,
                };
                write_http_json(&mut stream, "200 OK", &serde_json::to_value(resp).unwrap());
            }
        }
    });

    let dir = temp_dir("old-bind");
    let opts = BindOptions {
        hub_url: format!("http://{addr}"),
        state_dir: dir.clone(),
        machine_label: "mac-test".into(),
        software: ClientSoftwareInfo {
            name: "test".into(),
            version: "0.1".into(),
        },
        allow_loopback: true,
        max_poll_attempts: 5,
        poll_interval_override_ms: Some(10),
    };
    let identity = perform_device_bind(&opts, &mut AcceptSas).unwrap();
    assert_eq!(identity.agent_id, "ag-demo");
    assert!(dir.join("identity.json").exists());
    assert!(!dir.join("device").exists());
    let dumped = fs::read_to_string(dir.join("identity.json")).unwrap();
    assert!(!dumped.contains("deviceToken"));
    server.join().unwrap();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn disk_write_failure_does_not_enable_instance() {
    let dir = temp_dir("disk-fail");
    fs::write(dir.join("device"), b"not-a-dir").unwrap();
    let intent = atlink_client::RegistryIntent {
        kind: atlink_client::RegistryIntentKind::Register,
        instance_key: "inst-key-disk".into(),
        idempotency_key: "idem-disk".into(),
        ledger_id: "ledger-1".into(),
        instance_id: "instance-1".into(),
        host_signing_pkcs8_base64: atlink_core::RedactedSecret::new("cGs4"),
        device_signing_pkcs8_base64: None,
        first_agent_id: Some("ag-1".into()),
        add_assistants: true,
        device_id: None,
        enabled: false,
        revoked: false,
    };
    assert!(intent.persist(&dir).is_err());
    assert!(!instance_may_accept_work(&dir, "inst-key-disk"));
    let _ = fs::remove_dir_all(&dir);
}
