//! 公共双账号世界：同名电脑、同名项目、重复本地任务 ID。不含 W06 设备登记。

use crate::fixtures::clock::ControllableClock;
use crate::fixtures::crash::NamedCrashPoint;
use crate::fixtures::delay::DelayGate;
use crate::fixtures::evidence::{
    AuthResult, EvidenceLog, ExecRecord, PersistenceDiff, PersistenceSnapshot, RouteRecord,
};
use crate::fixtures::isolate::IsolatedHome;
use crate::fixtures::persist::{diff_persistence, snapshot_persistence};
use crate::server::TestHub;
use atlink_client::ensure_rustls_ring_provider;
use atlink_core::Ed25519KeyPair;
use serde_json::json;
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::{Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

/// 同一进程内串行拉起夹具 Hub，避免与既有 P0 门禁并行时把回环 HTTP 挤断。
static WORLD_SERIAL: Mutex<()> = Mutex::new(());

pub const ACCOUNT_ALPHA: &str = "acct-alpha";
pub const ACCOUNT_BETA: &str = "acct-beta";
pub const SAME_COMPUTER_NAME: &str = "office-mac";
pub const SAME_PROJECT_SHORT_NAME: &str = "demo";
pub const DUPLICATE_LOCAL_TASK_ID: &str = "job-1";
pub const SHARED_SESSION_ID: &str = "sess-shared";
pub const ASSISTANT_A: &str = "asst-a";
pub const ASSISTANT_B: &str = "asst-b";
pub const ASSISTANT_C: &str = "asst-c";
pub const ASSISTANT_D: &str = "asst-d";

/// 模拟电脑。`computer_key` 是夹具内稳定键，不是 Hub `deviceId`。
#[derive(Debug, Clone)]
pub struct ComputerFixture {
    pub computer_key: String,
    pub display_name: String,
    pub account_id: String,
}

/// 模拟助手。标记文本只留在夹具内部，证据渲染必须剥掉。
#[derive(Debug, Clone)]
pub struct AssistantFixture {
    pub assistant_id: String,
    pub computer_key: String,
    pub account_id: String,
    pub project_short_name: String,
    pub local_task_id: String,
    pub session_id: String,
    pub marker_text: String,
}

/// 后续工单复用的公共夹具世界。
pub struct PublicFixtureWorld {
    isolate: IsolatedHome,
    hub: Option<TestHub>,
    clock: ControllableClock,
    delay: DelayGate,
    crash: Mutex<Option<NamedCrashPoint>>,
    computers: Vec<ComputerFixture>,
    assistants: Vec<AssistantFixture>,
    tokens: HashMap<String, String>,
    rooms: HashMap<String, String>,
    evidence: Mutex<EvidenceLog>,
    baseline: PersistenceSnapshot,
    _serial: MutexGuard<'static, ()>,
}

impl PublicFixtureWorld {
    /// 启动隔离 Hub 与公共碰撞夹具。不读写真实账号。
    pub fn start() -> Self {
        let serial = WORLD_SERIAL
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let isolate = IsolatedHome::create("world");
        let hub = TestHub::start(
            isolate.root().join("hub.sqlite"),
            Ed25519KeyPair::from_seed(&[0x20; 32]).unwrap(),
        )
        .expect("启动测试 Hub");
        let computers = seed_computers();
        let assistants = seed_assistants();
        let tokens = seed_tokens(&assistants);
        let rooms = seed_rooms();
        seed_hub_accounts(&hub, &assistants, &tokens, &rooms);
        write_world_sidecar(isolate.root(), &computers, &assistants);
        let evidence = EvidenceLog::with_redaction_material(
            tokens.values().cloned().collect(),
            assistants.iter().map(|a| a.marker_text.clone()).collect(),
            personal_paths(&isolate),
        );
        let baseline = snapshot_persistence(isolate.root());
        Self {
            isolate,
            hub: Some(hub),
            clock: ControllableClock::default(),
            delay: DelayGate::new(),
            crash: Mutex::new(None),
            computers,
            assistants,
            tokens,
            rooms,
            evidence: Mutex::new(evidence),
            baseline,
            _serial: serial,
        }
    }

    pub fn isolated_root(&self) -> &Path {
        self.isolate.root()
    }

    pub fn isolated_home(&self) -> &Path {
        self.isolate.home()
    }

    pub fn state_dir(&self) -> &Path {
        self.isolate.state_dir()
    }

    pub fn hub(&self) -> &TestHub {
        self.hub.as_ref().expect("测试 Hub 仍在运行")
    }

    pub fn clock(&self) -> &ControllableClock {
        &self.clock
    }

    pub fn account_ids(&self) -> [&'static str; 2] {
        [ACCOUNT_ALPHA, ACCOUNT_BETA]
    }

    pub fn computers(&self) -> &[ComputerFixture] {
        &self.computers
    }

    pub fn assistants_on(&self, computer_key: &str) -> Vec<&AssistantFixture> {
        self.assistants
            .iter()
            .filter(|a| a.computer_key == computer_key)
            .collect()
    }

    pub fn all_assistants(&self) -> &[AssistantFixture] {
        &self.assistants
    }

    pub fn assistant(&self, assistant_id: &str) -> &AssistantFixture {
        self.assistants
            .iter()
            .find(|a| a.assistant_id == assistant_id)
            .expect("未知助手")
    }

    pub fn assistant_token(&self, assistant_id: &str) -> &str {
        self.tokens.get(assistant_id).expect("未知助手令牌")
    }

    pub fn room_id_for(&self, account_id: &str) -> &str {
        self.rooms.get(account_id).expect("未知账号房间")
    }

    pub fn hold_responses(&self) {
        self.delay.hold();
    }

    pub fn release_responses(&self) {
        self.delay.release();
    }

    pub fn wait_for_response_slot(&self, timeout: Duration) -> bool {
        self.delay.wait_until_released(timeout)
    }

    pub fn arm_crash(&self, point: NamedCrashPoint) {
        *self.crash.lock().unwrap() = Some(point);
    }

    pub fn clear_crash(&self) {
        *self.crash.lock().unwrap() = None;
    }

    pub fn armed_crash(&self) -> Option<NamedCrashPoint> {
        *self.crash.lock().unwrap()
    }

    pub fn snapshot_persistence(&self) -> PersistenceSnapshot {
        snapshot_persistence(self.isolate.root())
    }

    pub fn diff_persistence(
        &self,
        before: &PersistenceSnapshot,
        after: &PersistenceSnapshot,
    ) -> PersistenceDiff {
        diff_persistence(before, after)
    }

    /// 正向投递：意图与实际助手一致，并记一次授权成功。
    pub fn send_to(
        &mut self,
        assistant_id: &str,
        delivery_id: &str,
        generation: u64,
    ) -> Result<(), String> {
        self.dispatch(assistant_id, assistant_id, delivery_id, generation, 1)
    }

    /// 故意把发给 `intended` 的投递执行到 `actual`。
    pub fn send_misrouted(
        &mut self,
        intended: &str,
        actual: &str,
        delivery_id: &str,
        generation: u64,
    ) -> Result<(), String> {
        self.dispatch(intended, actual, delivery_id, generation, 1)
    }

    /// 故意让同一投递在同一助手上执行两次。
    pub fn send_duplicate(
        &mut self,
        assistant_id: &str,
        delivery_id: &str,
        generation: u64,
    ) -> Result<(), String> {
        self.dispatch(assistant_id, assistant_id, delivery_id, generation, 2)
    }

    /// 用测试 Hub 北向同步接口读取房间，记录授权结果。
    pub fn read_room_as(&mut self, actor_account: &str, room_id: &str) -> AuthResult {
        let status = http_room_sync(self.hub(), room_id, actor_account);
        let resource_account = self.account_for_room(room_id);
        let result = AuthResult {
            actor_account: actor_account.to_string(),
            resource_account,
            room_id: room_id.to_string(),
            allowed: status == 200,
            status,
        };
        self.evidence.lock().unwrap().auths.push(result.clone());
        result
    }

    /// 故意把跨账号用户加成房间成员，制造越权成功。
    pub fn inject_unauthorized_room_grant(&mut self, actor_account: &str, room_id: &str) {
        self.hub()
            .state
            .lock()
            .unwrap()
            .store
            .add_room_member(room_id, actor_account)
            .expect("注入错误房间成员");
    }

    pub fn collect_evidence(&self) -> EvidenceLog {
        let mut log = self.evidence.lock().unwrap().clone();
        let after = snapshot_persistence(self.isolate.root());
        log.persistence = diff_persistence(&self.baseline, &after);
        log
    }

    fn dispatch(
        &mut self,
        intended: &str,
        actual: &str,
        delivery_id: &str,
        generation: u64,
        times: usize,
    ) -> Result<(), String> {
        let _ = self.wait_for_response_slot(Duration::from_millis(1));
        let owner = self.assistant(intended).account_id.clone();
        let room_id = self.room_id_for(&owner).to_string();
        {
            let mut log = self.evidence.lock().unwrap();
            log.routes.push(RouteRecord {
                delivery_id: delivery_id.to_string(),
                intended_assistant: intended.to_string(),
                actual_assistant: actual.to_string(),
                generation,
            });
            for _ in 0..times {
                log.executions.push(ExecRecord {
                    delivery_id: delivery_id.to_string(),
                    assistant_id: actual.to_string(),
                    generation,
                });
            }
            log.auths.push(AuthResult {
                actor_account: owner.clone(),
                resource_account: owner,
                room_id,
                allowed: true,
                status: 200,
            });
        }
        self.persist_execution(delivery_id, actual, generation, times)?;
        self.enqueue_hub_delivery(delivery_id, actual)?;
        Ok(())
    }

    fn persist_execution(
        &self,
        delivery_id: &str,
        assistant_id: &str,
        generation: u64,
        times: usize,
    ) -> Result<(), String> {
        let path = self.isolate.root().join("executions.json");
        let mut rows: Vec<serde_json::Value> = fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        rows.push(json!({
            "deliveryId": delivery_id,
            "assistantId": assistant_id,
            "generation": generation,
            "times": times,
            "atMs": self.clock.now_ms(),
        }));
        fs::write(&path, serde_json::to_vec_pretty(&rows).unwrap()).map_err(|e| e.to_string())
    }

    fn enqueue_hub_delivery(&self, delivery_id: &str, assistant_id: &str) -> Result<(), String> {
        let session = self.assistant(assistant_id).session_id.clone();
        self.hub()
            .state
            .lock()
            .unwrap()
            .store
            .enqueue_delivery(delivery_id, assistant_id, &session, "turn-w20", "{}")
            .map_err(|e| e.to_string())
    }

    fn account_for_room(&self, room_id: &str) -> String {
        self.rooms
            .iter()
            .find(|(_, id)| id.as_str() == room_id)
            .map(|(account, _)| account.clone())
            .unwrap_or_else(|| "unknown".into())
    }
}

impl Drop for PublicFixtureWorld {
    fn drop(&mut self) {
        if let Some(hub) = self.hub.take() {
            hub.stop();
        }
    }
}

fn seed_computers() -> Vec<ComputerFixture> {
    vec![
        ComputerFixture {
            computer_key: "computer-alpha".into(),
            display_name: SAME_COMPUTER_NAME.into(),
            account_id: ACCOUNT_ALPHA.into(),
        },
        ComputerFixture {
            computer_key: "computer-beta".into(),
            display_name: SAME_COMPUTER_NAME.into(),
            account_id: ACCOUNT_BETA.into(),
        },
    ]
}

fn seed_assistants() -> Vec<AssistantFixture> {
    vec![
        assistant(
            ASSISTANT_A,
            "computer-alpha",
            ACCOUNT_ALPHA,
            "MARK-A-PRIVATE-CHAT",
        ),
        assistant(
            ASSISTANT_B,
            "computer-alpha",
            ACCOUNT_ALPHA,
            "MARK-B-PRIVATE-CHAT",
        ),
        assistant(
            ASSISTANT_C,
            "computer-alpha",
            ACCOUNT_ALPHA,
            "MARK-C-PRIVATE-CHAT",
        ),
        assistant(
            ASSISTANT_D,
            "computer-beta",
            ACCOUNT_BETA,
            "MARK-D-PRIVATE-CHAT",
        ),
    ]
}

fn assistant(id: &str, computer: &str, account: &str, marker: &str) -> AssistantFixture {
    AssistantFixture {
        assistant_id: id.into(),
        computer_key: computer.into(),
        account_id: account.into(),
        project_short_name: SAME_PROJECT_SHORT_NAME.into(),
        local_task_id: DUPLICATE_LOCAL_TASK_ID.into(),
        session_id: SHARED_SESSION_ID.into(),
        marker_text: marker.into(),
    }
}

fn seed_tokens(assistants: &[AssistantFixture]) -> HashMap<String, String> {
    assistants
        .iter()
        .map(|a| {
            (
                a.assistant_id.clone(),
                format!("tok-w20-{}", a.assistant_id),
            )
        })
        .collect()
}

fn seed_rooms() -> HashMap<String, String> {
    HashMap::from([
        (ACCOUNT_ALPHA.into(), "room-acct-alpha".into()),
        (ACCOUNT_BETA.into(), "room-acct-beta".into()),
    ])
}

fn seed_hub_accounts(
    hub: &TestHub,
    assistants: &[AssistantFixture],
    tokens: &HashMap<String, String>,
    rooms: &HashMap<String, String>,
) {
    let mut guard = hub.state.lock().unwrap();
    for assistant in assistants {
        guard
            .store
            .upsert_agent(
                &assistant.assistant_id,
                &assistant.account_id,
                tokens.get(&assistant.assistant_id).unwrap(),
            )
            .unwrap();
    }
    for (account, room) in rooms {
        guard.store.add_room_member(room, account).unwrap();
    }
}

fn write_world_sidecar(
    root: &Path,
    computers: &[ComputerFixture],
    assistants: &[AssistantFixture],
) {
    let body = json!({
        "computers": computers.iter().map(|c| json!({
            "computerKey": c.computer_key,
            "displayName": c.display_name,
            "accountId": c.account_id,
        })).collect::<Vec<_>>(),
        "assistants": assistants.iter().map(|a| json!({
            "assistantId": a.assistant_id,
            "computerKey": a.computer_key,
            "projectShortName": a.project_short_name,
            "localTaskId": a.local_task_id,
            "sessionId": a.session_id,
        })).collect::<Vec<_>>(),
    });
    fs::write(
        root.join("world.json"),
        serde_json::to_vec_pretty(&body).unwrap(),
    )
    .unwrap();
}

fn personal_paths(isolate: &IsolatedHome) -> Vec<String> {
    let mut paths = vec![
        isolate.root().to_string_lossy().into_owned(),
        isolate.home().to_string_lossy().into_owned(),
        isolate.state_dir().to_string_lossy().into_owned(),
    ];
    if let Ok(home) = std::env::var("HOME") {
        paths.push(home);
    }
    paths
}

fn http_room_sync(hub: &TestHub, room_id: &str, user_id: &str) -> u16 {
    ensure_rustls_ring_provider();
    let cfg = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(5)))
        .build();
    let http = ureq::Agent::new_with_config(cfg);
    let url = format!("{}/rooms/{room_id}/sync?afterSeq=0", hub.hub_url());
    retry_http_status(&http, &url, user_id)
}

fn retry_http_status(http: &ureq::Agent, url: &str, user_id: &str) -> u16 {
    for _ in 0..25 {
        match http.get(url).header("X-User-Id", user_id).call() {
            Ok(resp) => return resp.status().as_u16(),
            Err(_) => thread::sleep(Duration::from_millis(20)),
        }
    }
    0
}
