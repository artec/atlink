//! 旧目录归属判定。禁止按最后一次显示名批量归属。

use super::error::{MigrateError, Result};
use super::inventory::Inventory;
use crate::registry::task_hooks;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ownership {
    Unique { adapter_id: String },
    NeedsConfirm { adapters: Vec<String> },
    Empty,
}

pub fn determine_ownership(inv: &Inventory, confirm_adapter: Option<&str>) -> Result<Ownership> {
    if inv.already_migrated {
        return Ok(Ownership::Empty);
    }
    if !inv.has_identity {
        return Ok(Ownership::Empty);
    }
    match inv.adapters_with_files.len() {
        0 => confirm_or_need(confirm_adapter),
        1 => unique_or_confirm(&inv.adapters_with_files[0], confirm_adapter),
        _ => resolve_ambiguous(&inv.adapters_with_files, confirm_adapter),
    }
}

fn confirm_or_need(confirm_adapter: Option<&str>) -> Result<Ownership> {
    let Some(want) = confirm_adapter.filter(|s| !s.is_empty()) else {
        return Ok(Ownership::NeedsConfirm {
            adapters: Vec::new(),
        });
    };
    if task_hooks(want).is_none() {
        return Err(MigrateError::new(
            "unknown_adapter",
            format!("无法确认助手 `{want}`，请在本机选择已记录的助手"),
        ));
    }
    Ok(Ownership::Unique {
        adapter_id: want.to_string(),
    })
}

fn unique_or_confirm(found: &str, confirm_adapter: Option<&str>) -> Result<Ownership> {
    if let Some(want) = confirm_adapter.filter(|s| !s.is_empty())
        && want != found
    {
        return Err(MigrateError::new(
            "adapter_mismatch",
            format!("本机确认的助手 `{want}` 与目录中唯一记录 `{found}` 不一致"),
        ));
    }
    Ok(Ownership::Unique {
        adapter_id: found.to_string(),
    })
}

fn resolve_ambiguous(adapters: &[String], confirm_adapter: Option<&str>) -> Result<Ownership> {
    let Some(want) = confirm_adapter.filter(|s| !s.is_empty()) else {
        return Ok(Ownership::NeedsConfirm {
            adapters: adapters.to_vec(),
        });
    };
    if task_hooks(want).is_none() {
        return Err(MigrateError::new(
            "unknown_adapter",
            format!("无法确认助手 `{want}`，请在本机选择已记录的助手"),
        ));
    }
    if !adapters.iter().any(|id| id == want) {
        return Err(MigrateError::new(
            "adapter_mismatch",
            format!("本机确认的助手 `{want}` 不在旧目录已有记录中"),
        ));
    }
    Ok(Ownership::Unique {
        adapter_id: want.to_string(),
    })
}

pub fn mixed_history(inv: &Inventory) -> bool {
    inv.adapters_with_files.len() > 1
}
