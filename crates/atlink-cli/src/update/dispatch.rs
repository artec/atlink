//! 稳定启动器把进程交给 `current` 指向的已验证版本。未验证内容不得运行。

use super::layout::{
    ProgramLayout, is_versioned_binary, program_dir_from_env, resolve_current_binary,
};
use super::platform::host_target;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

pub fn dispatch_current_if_launcher() -> Option<ExitCode> {
    let exe = std::env::current_exe().ok()?;
    if is_versioned_binary(&exe) {
        return None;
    }
    let program_dir = resolve_launcher_program_dir(&exe)?;
    let layout = match super::layout::ProgramLayout::open(&program_dir) {
        Ok(layout) => layout,
        Err(_) => return Some(ExitCode::FAILURE),
    };
    if exe != super::layout::launcher_path(&layout) && !is_launcher_exe(&exe, &program_dir) {
        return None;
    }
    match spawn_current(&program_dir) {
        Ok(code) => Some(code),
        Err(_) => Some(ExitCode::FAILURE),
    }
}

fn resolve_launcher_program_dir(exe: &Path) -> Option<PathBuf> {
    if let Some(parent) = exe.parent()
        && is_launcher_exe(exe, parent)
        && parent.join("current").is_file()
    {
        return Some(parent.to_path_buf());
    }
    let config_root = crate::runtime::user_config_root();
    let program_dir = program_dir_from_env(&config_root);
    program_dir.join("current").is_file().then_some(program_dir)
}

fn is_launcher_exe(exe: &Path, program_dir: &Path) -> bool {
    let name = exe.file_name().and_then(|n| n.to_str()).unwrap_or("");
    name == "launcher" || name == "launcher.exe" || exe.starts_with(program_dir)
}

fn spawn_current(program_dir: &Path) -> Result<ExitCode, String> {
    let layout = ProgramLayout::open(program_dir).map_err(|e| e.to_string())?;
    let host = host_target().map_err(|e| e.to_string())?;
    let binary = resolve_current_binary(&layout, host).map_err(|e| e.to_string())?;
    let args: Vec<String> = std::env::args().skip(1).collect();
    let status = Command::new(&binary)
        .args(args)
        .status()
        .map_err(|e| format!("无法启动当前版本：{e}"))?;
    Ok(if status.success() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}
