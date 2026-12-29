//! ATLink 核心不变量与宪法边界判别测试（Sans-I/O、零硬编码域名、零渠道/Agent 特判）。

use atlink_core::{
    AssuranceLevel, BindingChannel, Ed25519KeyPair, PendingBindCeremony, PendingPermissionSlot,
    PermApprovalSignInput, PermRequestSignInput, PermissionOption, PermissionOptionKind,
    PermissionPolicy, PermissionRejection, PermissionSingleFlight, RemotePermissionApproval,
    TrustedKeyRing, canonical_json, crypto, filter_outbound_permission_options, sha256_hex_lower,
};
use serde_json::json;

fn collect_files_with_ext(root: &std::path::Path, ext: &str, out: &mut Vec<std::path::PathBuf>) {
    let entries = std::fs::read_dir(root)
        .unwrap_or_else(|e| panic!("读取源码目录失败 {}: {e}", root.display()));
    for entry in entries {
        let path = entry.expect("读取目录项失败").path();
        if path.is_dir() {
            collect_files_with_ext(&path, ext, out);
        } else if path.extension().and_then(|s| s.to_str()) == Some(ext) {
            out.push(path);
        }
    }
}

#[test]
fn cargo_manifest_and_sources_obey_sans_io_and_neutrality_constitution() {
    let manifest = include_str!("../Cargo.toml");
    for forbidden_dep in [
        "tokio",
        "axum",
        "sqlx",
        "rusqlite",
        "ureq",
        "tungstenite",
        "reqwest",
    ] {
        assert!(
            !manifest.contains(forbidden_dep),
            "atlink-core 严禁引入 I/O 或运行时依赖：{forbidden_dep}"
        );
    }

    let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let core_src = manifest_dir.join("src");
    let web_src = manifest_dir.join("../../packages/atlink-web/src");

    let mut rust_files = Vec::new();
    collect_files_with_ext(&core_src, "rs", &mut rust_files);
    assert!(
        rust_files.len() >= 15,
        "期望递归扫描到全部 atlink-core 源码文件（含 plaza/），实际仅 {} 个",
        rust_files.len()
    );

    let mut web_files = Vec::new();
    collect_files_with_ext(&web_src, "ts", &mut web_files);
    assert!(
        web_files.len() >= 4,
        "期望递归扫描到全部 atlink-web 源码文件（含 plaza.ts），实际仅 {} 个",
        web_files.len()
    );

    let forbidden_domains_and_brands = [
        "at.cn",
        "link.at.cn",
        "my.at.cn",
        "ch.at.cn",
        "au.at.cn",
        "mo.at.cn",
        "rd.at.cn",
        "wechat",
        "feishu",
        "telegram",
        "\"clat\"",
    ];
    let forbidden_rust_io = ["std::fs", "std::net", "std::process"];

    for path in &rust_files {
        let content = std::fs::read_to_string(path).expect("读取 Rust 源码失败");
        let lower = content.to_ascii_lowercase();
        for token in forbidden_rust_io
            .iter()
            .chain(forbidden_domains_and_brands.iter())
        {
            assert!(
                !lower.contains(token),
                "文件 {} 违反核心宪法红线（PL-I18），包含禁止标记：{token}",
                path.display()
            );
        }
    }

    for path in &web_files {
        let content = std::fs::read_to_string(path).expect("读取 TS 源码失败");
        let lower = content.to_ascii_lowercase();
        for token in forbidden_domains_and_brands {
            assert!(
                !lower.contains(token),
                "文件 {} 违反协议纯度红线（PL-I18），包含禁止标记：{token}",
                path.display()
            );
        }
    }
}

fn anchor_key_for_channel(
    host_kp: &Ed25519KeyPair,
    owner_kp: &Ed25519KeyPair,
    channel: BindingChannel,
) -> atlink_core::TrustedOwnerKey {
    let ceremony = PendingBindCeremony::new(host_kp.public_key(), channel);
    let sig = crypto::sign_bind_confirm(
        owner_kp,
        &host_kp.public_key(),
        ceremony.locked_assurance_level(),
    );
    ceremony
        .verify_confirmation(owner_kp.public_key(), &sig, None)
        .unwrap()
        .finalize_after_owner_confirmation(true)
        .unwrap()
}

fn make_remote_approval(
    kp: &Ed25519KeyPair,
    key_id: String,
    summary_sha: &str,
) -> RemotePermissionApproval {
    let appr_input = PermApprovalSignInput {
        agent_id: "agent-01",
        session_id: "sess-01",
        perm_request_id: "perm-99",
        tool_call_id: "tc-99",
        option_id: "allow_once",
        summary_sha256: summary_sha,
        expires_at_ms: 99_000,
    };
    let sig = crypto::sign_permission_approval(kp, &appr_input).unwrap();
    RemotePermissionApproval {
        perm_request_id: "perm-99".into(),
        option_id: "allow_once".into(),
        summary_sha256: summary_sha.to_string(),
        key_id,
        approval_sig: sig,
    }
}

#[test]
fn end_to_end_bind_to_bidirectional_permission_flow_enforces_strict_tcb() {
    let host_kp = Ed25519KeyPair::from_seed(&[0x41; 32]).unwrap();
    let owner_aal1_kp = Ed25519KeyPair::from_seed(&[0x42; 32]).unwrap();
    let owner_aal2_kp = Ed25519KeyPair::from_seed(&[0x43; 32]).unwrap();

    let key1 = anchor_key_for_channel(
        &host_kp,
        &owner_aal1_kp,
        BindingChannel::HubHostedWebOrMiniProgram,
    );
    let key2 = anchor_key_for_channel(
        &host_kp,
        &owner_aal2_kp,
        BindingChannel::IndependentTerminalChannel {
            requested_level: AssuranceLevel::Aal2Independent,
        },
    );
    let mut keyring = TrustedKeyRing::with_anchor(key1.clone());
    keyring.insert_locally_verified(key2.clone());

    let filtered = filter_outbound_permission_options(&[
        PermissionOption {
            option_id: "allow_once".into(),
            name: "Allow once".into(),
            kind: PermissionOptionKind::AllowOnce,
        },
        PermissionOption {
            option_id: "allow_always".into(),
            name: "Allow always".into(),
            kind: PermissionOptionKind::AllowAlways,
        },
        PermissionOption {
            option_id: "reject_once".into(),
            name: "Reject once".into(),
            kind: PermissionOptionKind::RejectOnce,
        },
    ]);
    let canonical_opts = canonical_json(&json!(filtered));
    let summary_sha = sha256_hex_lower(b"Run unit tests in /@at-project/demo");
    let req_sign = PermRequestSignInput {
        agent_id: "agent-01",
        session_id: "sess-01",
        perm_request_id: "perm-99",
        tool_call_id: "tc-99",
        summary_sha256: &summary_sha,
        canonical_options_json: &canonical_opts,
        expires_at_ms: 99_000,
    };
    let host_sig = crypto::sign_permission_request(&host_kp, &req_sign).unwrap();
    crypto::verify_permission_request(&host_kp.public_key(), &req_sign, &host_sig).unwrap();

    let mut sf = PermissionSingleFlight::default();
    sf.register(PendingPermissionSlot {
        agent_id: "agent-01".into(),
        session_id: "sess-01".into(),
        perm_request_id: "perm-99".into(),
        tool_call_id: "tc-99".into(),
        summary_sha256: summary_sha.clone(),
        allowed_option_ids: filtered.iter().map(|o| o.option_id.clone()).collect(),
        expires_at_ms: 99_000,
    })
    .unwrap();

    let strict = PermissionPolicy {
        strict_zero_hub_tcb: true,
    };
    let aal1_appr = make_remote_approval(&owner_aal1_kp, key1.key_id, &summary_sha);
    assert_eq!(
        sf.evaluate_remote_approval(&aal1_appr, &keyring, strict, 50_000),
        Err(PermissionRejection::BlockedByStrictZeroHubTcb)
    );
    let aal2_appr = make_remote_approval(&owner_aal2_kp, key2.key_id, &summary_sha);
    let approved = sf
        .evaluate_remote_approval(&aal2_appr, &keyring, strict, 50_000)
        .unwrap();
    assert_eq!(approved.assurance_level, AssuranceLevel::Aal2Independent);
}

#[test]
fn rust_matches_webcrypto_keys_sas_and_bind_endorsement_vectors() {
    let host_kp = Ed25519KeyPair::from_seed(&[0x11; 32]).unwrap();
    let owner_kp = Ed25519KeyPair::from_seed(&[0x22; 32]).unwrap();
    let new_kp = Ed25519KeyPair::from_seed(&[0x33; 32]).unwrap();

    assert_eq!(
        host_kp.public_key().to_hex_lower(),
        "d04ab232742bb4ab3a1368bd4615e4e6d0224ab71a016baf8520a332c9778737"
    );
    assert_eq!(
        owner_kp.public_key().to_hex_lower(),
        "a09aa5f47a6759802ff955f8dc2d2a14a5c99d23be97f864127ff9383455a4f0"
    );
    assert_eq!(
        new_kp.public_key().to_hex_lower(),
        "17cb79fb2b4120f2b1ec65e4198d6e08b28e813feb01e4a400839b85e18080ce"
    );
    assert_eq!(
        owner_kp.public_key().default_key_id(),
        "ed25519:1325b850c2871916eae203f0efc3c898"
    );
    assert_eq!(
        atlink_core::compute_short_sas(
            host_kp.public_key().as_bytes(),
            owner_kp.public_key().as_bytes(),
            AssuranceLevel::Aal1HubHosted,
        ),
        "751M-KRB6"
    );
    assert_eq!(
        atlink_core::compute_short_sas(
            host_kp.public_key().as_bytes(),
            owner_kp.public_key().as_bytes(),
            AssuranceLevel::Aal2Independent,
        ),
        "ZCGB-K98Z"
    );

    let bind_sig = crypto::sign_bind_confirm(
        &owner_kp,
        &host_kp.public_key(),
        AssuranceLevel::Aal1HubHosted,
    );
    assert_eq!(
        bind_sig.to_base64(),
        "qhdTsWq6v882mKqHi5mk5GP1lJI6OM3KO7LOn+PnXwaYyyWXFJrN6jeiyCovGd2HwwZLnlHRPCU4IyFpt/cFCA=="
    );

    let endorse_payload = crypto::key_endorsement_payload(
        &host_kp.public_key(),
        &owner_kp.public_key(),
        &new_kp.public_key(),
        AssuranceLevel::Aal2Independent,
    );
    assert_eq!(
        owner_kp.sign(&endorse_payload).to_base64(),
        "HkE6d+hugH8JYLK3Vy2anZMcjkDUjiY8TINyLFoQ4x3/XlmA2oiiQP2PEcKCd20TcQds8dCEYGANcv9HYppwCw=="
    );
}

#[test]
fn rust_matches_webcrypto_permission_request_and_approval_vectors() {
    let host_kp = Ed25519KeyPair::from_seed(&[0x11; 32]).unwrap();
    let owner_kp = Ed25519KeyPair::from_seed(&[0x22; 32]).unwrap();

    let summary_sha = sha256_hex_lower(b"run cargo test in /@at-project/demo");
    let canonical_opts = canonical_json(&json!([
        {"optionId": "allow_once", "name": "Allow once", "kind": "allow_once"},
        {"name": "Reject once", "kind": "reject_once", "optionId": "reject_once"}
    ]));
    assert_eq!(
        summary_sha,
        "1f63531904d2a7e6735e29f3fae01526494ad5c1778b2f883199fcb4d244f132"
    );

    let perm_req_sig = crypto::sign_permission_request(
        &host_kp,
        &PermRequestSignInput {
            agent_id: "ag-1",
            session_id: "sess-1",
            perm_request_id: "perm-1",
            tool_call_id: "tc-1",
            summary_sha256: &summary_sha,
            canonical_options_json: &canonical_opts,
            expires_at_ms: 1_700_000_000_000,
        },
    )
    .unwrap();
    assert_eq!(
        perm_req_sig.to_base64(),
        "7HiwXflGfXPVRkn9u8bNrG366Vb+jvUaORno589Pgyu/OmyZLB66uQZhvjvovxY+Tjc2RutZQt6cFGNQd7deBA=="
    );

    let perm_appr_sig = crypto::sign_permission_approval(
        &owner_kp,
        &PermApprovalSignInput {
            agent_id: "ag-1",
            session_id: "sess-1",
            perm_request_id: "perm-1",
            tool_call_id: "tc-1",
            option_id: "allow_once",
            summary_sha256: &summary_sha,
            expires_at_ms: 1_700_000_000_000,
        },
    )
    .unwrap();
    assert_eq!(
        perm_appr_sig.to_base64(),
        "mJbxJKChpSRNlNwRzWFNoQCQLxas7NX+cHPNlGPiIbmraJ4jdATdiMf8BTtKoI+FRWQfClwz4UuVqqH8SxcKAA=="
    );
}
