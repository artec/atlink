//! Gemini CLI (`gemini --acp`) 官方 ACP stdio 适配。只接受本机显式映射的项目。
#[cfg(test)]
mod tests;

use crate::acp_runtime::{AdapterSpec, SimpleAcpBackend};
use crate::agent_jobs::{self, JobKind};
use atlink_client::{
    AgentBackend, CancelHandle, ClientError, PermissionRequester, TurnStreamEvent,
    backend::ControlHandle,
};
use atlink_core::SessionMetadata;
use serde_json::Value;
use std::{path::Path, sync::Arc};

pub(crate) const SPEC: AdapterSpec = AdapterSpec {
    kind: JobKind::Gemini,
    agent_info_name: "gemini",
    label: "Gemini",
    history_db: "gemini-history.sqlite",
    error_message: "Gemini 会话不可用、忙碌或项目不匹配，请刷新后重试",
    list_with_cwd: true,
};

pub fn tasks_cli(dir: std::path::PathBuf, args: &[String]) -> Result<(), String> {
    agent_jobs::tasks_cli(JobKind::Gemini, dir, args)
}

pub fn panel_tasks(dir: &Path, root: &str, path: &str) -> Result<Value, ClientError> {
    agent_jobs::panel_tasks(JobKind::Gemini, dir, root, path)
}

pub struct GeminiBackend(SimpleAcpBackend);

impl GeminiBackend {
    pub fn new(
        program: &str,
        args: &[String],
        projects: &[(String, String)],
        history: bool,
    ) -> Result<Self, ClientError> {
        SimpleAcpBackend::new(SPEC, program, args, projects, history).map(Self)
    }

    pub fn with_loopback(self, allow_loopback: bool) -> Self {
        Self(self.0.with_loopback(allow_loopback))
    }

    pub fn with_state(
        self,
        dir: std::path::PathBuf,
        scrubber: atlink_core::OutboundScrubber,
    ) -> Result<Self, ClientError> {
        self.0.with_state(dir, scrubber).map(Self)
    }
}

impl AgentBackend for GeminiBackend {
    fn initialize(&mut self, params: Value) -> Result<Value, ClientError> {
        self.0.initialize(params)
    }

    fn control_handle(&self) -> Option<Arc<dyn ControlHandle>> {
        self.0.control_handle()
    }

    fn cancel_handle(&self) -> Arc<dyn CancelHandle> {
        self.0.cancel_handle()
    }

    fn create_session(&mut self, params: Value) -> Result<Value, ClientError> {
        self.0.create_session(params)
    }

    fn load_or_resume_session(
        &mut self,
        method: &str,
        params: Value,
    ) -> Result<Value, ClientError> {
        self.0.load_or_resume_session(method, params)
    }

    fn list_sessions(&mut self, cwd: &str) -> Result<Option<Vec<SessionMetadata>>, ClientError> {
        self.0.list_sessions(cwd)
    }

    fn session_controls(
        &mut self,
        project_id: &str,
        session_id: &str,
    ) -> Result<Value, ClientError> {
        self.0.session_controls(project_id, session_id)
    }
    fn set_session_control(&mut self, params: Value) -> Result<Value, ClientError> {
        self.0.set_session_control(params)
    }
    fn run_readonly(
        &mut self,
        project: &str,
        session: &str,
        text: &str,
        emit: &mut dyn FnMut(TurnStreamEvent),
    ) -> std::result::Result<String, ClientError> {
        self.0.run_readonly(project, session, text, emit)
    }
    fn run_prompt(
        &mut self,
        params: Value,
        emit: &mut dyn FnMut(TurnStreamEvent),
        permission: PermissionRequester<'_>,
    ) -> Result<String, ClientError> {
        self.0.run_prompt(params, emit, permission)
    }
}

#[cfg(test)]
impl GeminiBackend {
    fn with_gemini_home(mut self, home: std::path::PathBuf) -> Self {
        self.0.set_home(home);
        self
    }
}
