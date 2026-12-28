//! 给普通用户的一键连接：找出本机已安装的助手，绑定后直接启动。

use crate::registry::{self, DetectSpec};
use std::env;
use std::path::{Path, PathBuf};

/// 一个可被自动发现的本机助手。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoundAgent {
    pub id: &'static str,
    pub label: &'static str,
    pub command: String,
    pub args: Vec<String>,
}

/// 在给定目录列表里查找已安装的助手。目录通常来自 `PATH`。
pub fn detect_agents(path_dirs: &[PathBuf]) -> Vec<FoundAgent> {
    registry::detect_specs()
        .into_iter()
        .filter(|item| visible(item, path_dirs))
        .map(found_from_spec)
        .collect()
}

fn visible(item: &DetectSpec, path_dirs: &[PathBuf]) -> bool {
    command_exists(item.command, path_dirs)
        && item
            .hidden_when_present
            .is_none_or(|native| !command_exists(native, path_dirs))
}

pub fn adapter_id_for_panel(agents: &[FoundAgent], agent_id: &str) -> Option<String> {
    found_agent_for_panel(agents, agent_id, "").map(|item| item.id.to_string())
}

/// 连接页按稳定 `agent_id` 选助手。只有旧状态没有 id、且展示名唯一时才按名称兜底。
pub fn found_agent_for_panel<'a>(
    agents: &'a [FoundAgent],
    agent_id: &str,
    agent_label: &str,
) -> Option<&'a FoundAgent> {
    if !agent_id.is_empty() {
        return agents.iter().find(|item| item.id == agent_id);
    }
    let mut matched = agents.iter().filter(|item| item.label == agent_label);
    let first = matched.next()?;
    if matched.next().is_some() {
        None
    } else {
        Some(first)
    }
}

fn found_from_spec(item: DetectSpec) -> FoundAgent {
    FoundAgent {
        id: item.id,
        label: item.label,
        command: item.command.to_string(),
        args: item.args.iter().map(|arg| (*arg).to_string()).collect(),
    }
}

/// 读取当前进程的 `PATH` 并查找助手。
pub fn detect_agents_on_path() -> Vec<FoundAgent> {
    let path = env::var_os("PATH").unwrap_or_default();
    let dirs = env::split_paths(&path).collect::<Vec<_>>();
    let mut found = detect_agents(&dirs);
    for agent in &mut found {
        if agent.command == "codex" && crate::codex::shared_available() {
            agent.args.push("proxy".into());
        }
    }
    found
}

/// 当前 `PATH` 里是否有这个命令。
pub fn command_on_path(name: &str) -> bool {
    let path = env::var_os("PATH").unwrap_or_default();
    let dirs = env::split_paths(&path).collect::<Vec<_>>();
    command_exists(name, &dirs)
}

fn command_exists(name: &str, path_dirs: &[PathBuf]) -> bool {
    path_dirs
        .iter()
        .any(|dir| candidate_paths(dir, name).any(|path| path.is_file()))
}

fn candidate_paths(dir: &Path, name: &str) -> impl Iterator<Item = PathBuf> {
    let base = dir.join(name);
    let mut paths = vec![base.clone()];
    if cfg!(windows) {
        paths.push(dir.join(format!("{name}.exe")));
        paths.push(dir.join(format!("{name}.cmd")));
    }
    paths.into_iter()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn native_claude_or_single_legacy_entry() {
        let dir = env::temp_dir().join(atlink_client::generate_random_hex_id(12).unwrap());
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("claude-agent-acp"), b"").unwrap();
        assert_eq!(
            detect_agents(std::slice::from_ref(&dir))[0].command,
            "claude-agent-acp"
        );
        fs::write(dir.join("claude"), b"").unwrap();
        let rows = detect_agents(std::slice::from_ref(&dir));
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].command, "claude");
        assert!(rows[0].args.is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn detects_only_installed_launchers() {
        let dir = env::temp_dir().join(format!("atlink-detect-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("codex-acp"), b"").unwrap();
        fs::write(dir.join("agy"), b"").unwrap();

        let found = detect_agents(std::slice::from_ref(&dir));
        let labels: Vec<_> = found.iter().map(|item| item.label).collect();
        assert_eq!(labels, vec!["Codex", "Antigravity"]);
        assert_eq!(found[0].command, "codex-acp");
        fs::write(dir.join("codex"), b"").unwrap();
        let native = detect_agents(std::slice::from_ref(&dir));
        assert_eq!(native.len(), 2);
        assert_eq!(native[0].command, "codex");
        assert_eq!(native[0].args, ["app-server"]);
        assert_eq!(found[1].args, vec!["acp".to_string()]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn detects_grok_native_acp_launcher() {
        let dir = env::temp_dir().join(format!("atlink-detect-grok-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("grok"), b"").unwrap();

        let found = detect_agents(std::slice::from_ref(&dir));

        assert_eq!(found.len(), 1);
        assert_eq!(found[0].label, "Grok");
        assert_eq!(found[0].command, "grok");
        assert_eq!(
            found[0].args,
            ["--no-auto-update", "agent", "stdio"].map(str::to_string)
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn prefers_native_pi_over_legacy_pi_acp() {
        let dir = env::temp_dir().join(format!("atlink-detect-pi-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("pi-acp"), b"").unwrap();
        let legacy = detect_agents(std::slice::from_ref(&dir));
        assert_eq!(legacy.len(), 1);
        assert_eq!(legacy[0].command, "pi-acp");
        fs::write(dir.join("pi"), b"").unwrap();
        let native = detect_agents(std::slice::from_ref(&dir));
        assert_eq!(native.len(), 1);
        assert_eq!(native[0].label, "Pi");
        assert_eq!(native[0].command, "pi");
        assert_eq!(native[0].args, ["--mode", "rpc"].map(str::to_string));
        fs::write(dir.join("opencode"), b"").unwrap();
        let ordered = detect_agents(std::slice::from_ref(&dir));
        let labels: Vec<_> = ordered.iter().map(|item| item.label).collect();
        assert_eq!(labels, vec!["OpenCode", "Pi"]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn detects_minimax_and_kimi_acp_launchers() {
        let dir = env::temp_dir().join(format!("atlink-detect-cn-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("mcode"), b"").unwrap();
        fs::write(dir.join("kimi"), b"").unwrap();

        let found = detect_agents(std::slice::from_ref(&dir));
        let labels: Vec<_> = found.iter().map(|item| item.label).collect();
        assert_eq!(labels, vec!["Kimi", "MiniMax"]);
        assert_eq!(found[0].command, "kimi");
        assert_eq!(found[0].args, ["acp"].map(str::to_string));
        assert_eq!(found[1].command, "mcode");
        assert_eq!(found[1].args, ["acp"].map(str::to_string));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn grok_takes_agy_slot_and_agy_follows_gemini() {
        let dir = env::temp_dir().join(format!("atlink-detect-order-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        for name in ["claude", "grok", "opencode", "gemini", "agy"] {
            fs::write(dir.join(name), b"").unwrap();
        }
        let found = detect_agents(std::slice::from_ref(&dir));
        let labels: Vec<_> = found.iter().map(|item| item.label).collect();
        assert_eq!(
            labels,
            vec!["Claude Code", "Grok", "OpenCode", "Gemini", "Antigravity"]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn panel_bind_matches_agent_id_when_labels_collide() {
        let agents = [
            FoundAgent {
                id: "codex",
                label: "Codex",
                command: "codex".into(),
                args: vec![],
            },
            FoundAgent {
                id: "codex-acp",
                label: "Codex",
                command: "codex-acp".into(),
                args: vec![],
            },
        ];
        assert_eq!(
            adapter_id_for_panel(&agents, "codex-acp").as_deref(),
            Some("codex-acp")
        );
        assert_eq!(adapter_id_for_panel(&agents, "missing").as_deref(), None);
        assert!(found_agent_for_panel(&agents, "", "Codex").is_none());
        let unique = [FoundAgent {
            id: "pi",
            label: "Pi",
            command: "pi".into(),
            args: vec![],
        }];
        assert_eq!(
            found_agent_for_panel(&unique, "", "Pi").map(|item| item.id),
            Some("pi")
        );
    }
}
