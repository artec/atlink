//! 每个用例使用独立绑定、私有目录和三组项目授权，绝不查找系统服务。
use super::*;
use crate::service::WORKER_SPEC_FILE;
use atlink_core::{DetailLevel, HostOs, RedactedSecret, VirtualPathMapper};

pub(super) struct Fixture(pub(super) Host);
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0.dir);
    }
}
pub(super) fn fixture() -> Fixture {
    let dir = std::env::temp_dir().join(generate_random_hex_id(16).unwrap());
    let identity = BoundIdentity {
        hub_url: "https://test.invalid".into(),
        discovery_url: "https://test.invalid/endpoint".into(),
        agent_id: "test".into(),
        instance_id: "one".into(),
        ledger_id: "ledger".into(),
        agent_token: Some(RedactedSecret::new("fixture")),
        keyring: Default::default(),
        host_signing_pkcs8_base64: RedactedSecret::new("fixture"),
    };
    identity.save_to_dir(&dir).unwrap();
    let grants:Vec<ProjectGrant>=["regular","review","export"].iter().enumerate().map(|(i,id)|{
        let path=dir.join(format!("项目{i}"));
        fs::create_dir(&path).unwrap();
        serde_json::from_value(json!({"projectId":id,"alias":id,"hostDir":path,
            "accessMode":if i==1{"readonly"}else{"ask"},"allowAttachments":i!=1,
            "allowArtifacts":i==2,"allowRemoteMemory":i==2,"allowRemoteSkills":i==2,"isDefault":i==0})).unwrap()
    }).collect();
    save(
        &dir.join("runtime").join(WORKER_SPEC_FILE),
        &json!({"projects":grants,"command":"agent",
        "projectId":"regular","projectDir":grants[0].host_dir}),
    )
    .unwrap();
    Fixture(Host {
        inner: None,
        grants,
        dir,
        timeout: 180,
        lock: Default::default(),
        pending: Default::default(),
        connection: Default::default(),
        scrubber: OutboundScrubber::new(
            DetailLevel::Summary,
            VirtualPathMapper::new(HostOs::Posix, None).unwrap(),
        ),
    })
}
#[test]
fn readonly_and_live_revocation() {
    let f = fixture();
    let h = &f.0;
    let g = h.project("regular").unwrap();
    assert!(h.may_approve(&g));
    let r = h.project("review").unwrap();
    assert!(!h.may_approve(&r));
    let p = json!({"prompt":[{"type":"image","mimeType":"image/png","data":"YQ=="}]});
    assert!(prompt::validate_input(&r, &p).is_err());
    assert!(prompt::validate_input(&g, &p).is_ok());
    fs::remove_file(h.dir.join("runtime").join(WORKER_SPEC_FILE)).unwrap();
    assert!(!h.may_approve(&g));
    assert!(h.project("export").is_err());
}
#[test]
fn default_deny_and_memory_revision() {
    let f = fixture();
    let h = &f.0;
    assert!(h.memory_grant("regular").is_err());
    assert!(h.skill_grant("regular").is_err());
    let g = h.memory_grant("export").unwrap();
    let mut entries = vec![];
    let res = h
        .edit_memory(
            &g,
            MEMORY_CREATE,
            json!({"projectId":"export","content":"默认端口 port=3000"}),
            &mut entries,
        )
        .unwrap();
    assert_eq!(res["entry"]["editable"], true);
    let id = &res["entry"]["id"];
    let mut req = json!({"projectId":"export","id":id,"content":"Bearer abc","expectedRevision":1});
    assert_eq!(
        h.edit_memory(&g, MEMORY_UPDATE, req.clone(), &mut entries)
            .unwrap()["entry"]["editable"],
        false
    );
    assert_eq!(
        h.edit_memory(&g, MEMORY_UPDATE, req.clone(), &mut entries),
        Err(STALE)
    );
    req["expectedRevision"] = json!(2);
    assert_eq!(
        h.edit_memory(&g, MEMORY_UPDATE, req, &mut entries),
        Err((409, "memory_redacted_readonly"))
    );
    assert!(
        h.edit_memory(
            &g,
            MEMORY_CREATE,
            json!({"projectId":"export","content":"x".repeat(16385)}),
            &mut entries
        )
        .is_err()
    );
    save(&h.scope(Some(&g)).unwrap().join("memory.json"), &entries).unwrap();
    assert!(h.context(&g).is_empty());
    h.edit_memory(
        &g,
        MEMORY_DELETE,
        json!({"projectId":"export","id":id,"expectedRevision":2}),
        &mut entries,
    )
    .unwrap();
    assert!(entries.is_empty());
    assert_ne!(
        h.scope(Some(&g)).unwrap(),
        h.scope(Some(&h.grants[0])).unwrap()
    );
}

#[test]
fn restricted_prompt_never_uses_ordinary_backend() {
    struct Ordinary;
    impl AgentBackend for Ordinary {
        fn initialize(&mut self, _: Value) -> Local<Value> {
            unreachable!()
        }
        fn create_session(&mut self, _: Value) -> Local<Value> {
            Ok(json!({"sessionId":"s"}))
        }
        fn load_or_resume_session(&mut self, _: &str, _: Value) -> Local<Value> {
            unreachable!()
        }
        fn run_prompt(
            &mut self,
            _: Value,
            _: &mut dyn FnMut(TurnStreamEvent),
            _: PermissionRequester<'_>,
        ) -> Local<String> {
            panic!("普通后端不允许处理只读回合")
        }
    }
    let f = fixture();
    let h = &f.0;
    let mut backend = wrap(
        Box::new(Ordinary),
        h.grants.clone(),
        h.dir.clone(),
        h.scrubber.clone(),
        180,
    );
    backend
        .create_session(json!({"cwd":h.grants[1].host_dir}))
        .unwrap();
    let p = json!({"sessionId":"s","prompt":[{"type":"text","text":"hi"}]});
    let mut follow = p.clone();
    follow["_meta"] = json!({CAP_BRIEFINGS_FOLLOWUP:{"projectId":"export","sourceEventId":"x","briefingId":"id","publishAuthEpoch":1,"contentSha256":"a".repeat(64)}});
    follow["sessionId"] = json!("briefing-x");
    assert!(
        backend
            .run_prompt(follow, &mut |_| {}, &mut |_| unreachable!())
            .is_err()
    );
    let result = backend.run_prompt(p, &mut |_| {}, &mut |_| unreachable!());
    assert!(matches!(result,Err(ClientError::Backend(code)) if code=="readonly_unavailable"));
}
