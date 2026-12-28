use super::*;
use crate::acp_runtime::{native::Catalog, process::Process};
use std::time::{Duration, Instant};

fn probe(program: &str, cwd: &str) -> Result<Catalog> {
    let args = [
        "-p",
        "--verbose",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--no-session-persistence",
        "--permission-prompt-tool",
        "stdio",
    ]
    .map(String::from);
    let mut process = Process::spawn(program, &args, Some(cwd))?;
    process.send(
        json!({"type":"control_request","request_id":"catalog","request":{"subtype":"initialize"}}),
    )?;
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(2) {
        let Some(v) = process.next()? else { continue };
        let response = &v["response"];
        if v["type"] != "control_response" || response["request_id"] != "catalog" {
            continue;
        }
        if response["subtype"] != "success" {
            return Err(error());
        }
        let result = &response["response"];
        return Ok(Catalog {
            models: result["models"].clone(),
            modes: json!([{"mode":"default"},{"mode":"plan"}]),
            commands: result["commands"].clone(),
        });
    }
    Err(error())
}

impl ClaudeBackend {
    pub(super) fn controls(&mut self, project: &str, id: &str) -> Result<Value> {
        let cwd = self.cfg.projects.get(project).ok_or_else(error)?;
        if self.routes.get(id) != Some(cwd) {
            return Err(error());
        }
        if !self.catalog.contains_key(project) {
            self.catalog
                .insert(project.into(), probe(&self.cfg.program, cwd)?);
        }
        let catalog = self.catalog.get(project).ok_or_else(error)?;
        let sel = self
            .settings
            .entry(id.into())
            .or_insert_with(|| catalog.defaults());
        Ok(catalog.snapshot(sel))
    }
}
