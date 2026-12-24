//! `atlink migrate`：默认预览；`apply` / `resume` 才写入。

use super::apply::{FaultInject, MigrateOptions, apply_migrate, resume_migrate};
use super::journal::MigrateStage;
use super::preview::preview_migrate;
use std::path::{Path, PathBuf};

pub fn run_cli(args: &[String], default_root: PathBuf) -> Result<(), String> {
    let parsed = parse_args(args, default_root)?;
    match parsed.action {
        Action::Preview => print_preview(&parsed.root, parsed.confirm.as_deref()),
        Action::Apply => print_outcome(apply_migrate(&parsed.root, &parsed.options())),
        Action::Resume => print_outcome(resume_migrate(&parsed.root, &parsed.options())),
    }
}

enum Action {
    Preview,
    Apply,
    Resume,
}

struct Parsed {
    root: PathBuf,
    action: Action,
    confirm: Option<String>,
}

impl Parsed {
    fn options(&self) -> MigrateOptions {
        MigrateOptions {
            confirm_adapter: self.confirm.clone(),
            fault: fault_from_env(),
        }
    }
}

fn parse_args(args: &[String], default_root: PathBuf) -> Result<Parsed, String> {
    let mut root = default_root;
    let mut action = Action::Preview;
    let mut confirm = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "preview" => action = Action::Preview,
            "apply" => action = Action::Apply,
            "resume" => action = Action::Resume,
            "--state-dir" => {
                i += 1;
                root = PathBuf::from(args.get(i).ok_or("--state-dir 缺少取值")?);
            }
            "--confirm-adapter" => {
                i += 1;
                confirm = Some(args.get(i).ok_or("--confirm-adapter 缺少取值")?.clone());
            }
            other => return Err(format!("未知参数：{other}")),
        }
        i += 1;
    }
    Ok(Parsed {
        root,
        action,
        confirm,
    })
}

fn print_preview(root: &Path, confirm: Option<&str>) -> Result<(), String> {
    let report = preview_migrate(root, confirm).map_err(|e| e.to_string())?;
    let json = serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?;
    println!("{json}");
    Ok(())
}

fn print_outcome(result: super::error::Result<super::apply::MigrateOutcome>) -> Result<(), String> {
    let outcome = result.map_err(|e| e.to_string())?;
    println!("{}", outcome.message);
    println!("stage={}", outcome.stage.as_str());
    println!("instanceKey={}", outcome.instance_key);
    println!("agentId={}", outcome.agent_id);
    println!("ledgerId={}", outcome.ledger_id);
    Ok(())
}

fn fault_from_env() -> FaultInject {
    if !cfg!(test) {
        return FaultInject::None;
    }
    let Ok(raw) = std::env::var("ATLINK_MIGRATE_FAULT") else {
        return FaultInject::None;
    };
    match raw.as_str() {
        "preflight" => FaultInject::After(MigrateStage::Preflight),
        "locked" => FaultInject::After(MigrateStage::Locked),
        "checkpointed" => FaultInject::After(MigrateStage::Checkpointed),
        "backedUp" => FaultInject::After(MigrateStage::BackedUp),
        "copied" => FaultInject::After(MigrateStage::Copied),
        "verified" => FaultInject::After(MigrateStage::Verified),
        "switching" => FaultInject::After(MigrateStage::Switching),
        "moved" => FaultInject::AfterContentsMoved,
        "retired" => FaultInject::AfterRootRetired,
        "switched" => FaultInject::After(MigrateStage::Switched),
        _ => FaultInject::None,
    }
}
