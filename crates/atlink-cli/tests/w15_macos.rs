//! W15 macOS 常驻 CLI：隔离 HOME 安装，不碰真实 LaunchAgents。

#![cfg(target_os = "macos")]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_atlink"))
}

fn isolated_root(tag: &str) -> PathBuf {
    let root = PathBuf::from(format!(
        "/tmp/atlw15-cli-{}-{}-{}",
        std::process::id(),
        tag,
        atlink_client::generate_random_hex_id(3).unwrap()
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(root.join("home")).unwrap();
    fs::create_dir_all(root.join("state")).unwrap();
    fs::create_dir_all(root.join("opt")).unwrap();
    root
}

fn stable_launcher(root: &Path) -> PathBuf {
    let launcher = root.join("opt").join("launcher");
    fs::write(&launcher, b"#!/bin/sh\n").unwrap();
    launcher
}

fn real_launch_agent_names() -> Vec<String> {
    let home = passwd_home().unwrap_or_else(|| PathBuf::from(std::env::var("HOME").unwrap()));
    let dir = home.join("Library").join("LaunchAgents");
    let mut names = fs::read_dir(dir)
        .map(|entries| {
            entries
                .filter_map(|entry| entry.ok())
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    names.sort();
    names
}

fn passwd_home() -> Option<PathBuf> {
    let output = Command::new("python3")
        .args([
            "-c",
            "import pwd,os; print(pwd.getpwuid(os.getuid()).pw_dir)",
        ])
        .output()
        .ok()?;
    let text = String::from_utf8(output.stdout).ok()?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(PathBuf::from(trimmed))
    }
}

fn cli(root: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(bin());
    cmd.args(args)
        .env("HOME", root.join("home"))
        .env("ATLINK_PLATFORM_HOME", root.join("home"))
        .env("ATLINK_STATE_DIR", root.join("state"))
        .env("ATLINK_NO_BROWSER", "1")
        .env_remove("ATLINK_HUB_URL");
    cmd
}

fn run_ok(root: &Path, args: &[&str]) -> String {
    let output = cli(root, args).output().unwrap();
    assert!(
        output.status.success(),
        "command {:?} failed: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn cli_refuses_real_install_without_isolated_home() {
    let before = real_launch_agent_names();
    let real = passwd_home().unwrap();
    let plist = real.join("Library/LaunchAgents/cn.at.atlink.plist");
    let before_plist = fs::read(&plist).ok();
    let output = Command::new(bin())
        .args(["service", "install"])
        .env_remove("ATLINK_PLATFORM_HOME")
        .env("HOME", &real)
        .output()
        .unwrap();
    assert!(!output.status.success());
    let err = String::from_utf8_lossy(&output.stderr);
    assert!(err.contains("拒绝") || err.contains("隔离"));
    assert_eq!(fs::read(&plist).ok(), before_plist);
    assert_eq!(real_launch_agent_names(), before);
}

#[test]
fn cli_isolated_install_start_stop_uninstall() {
    let before = real_launch_agent_names();
    let root = isolated_root("life");
    let launcher = stable_launcher(&root);
    let launcher_s = launcher.to_str().unwrap();
    run_ok(
        &root,
        &[
            "service",
            "install",
            "--launcher",
            launcher_s,
            "--state-dir",
            root.join("state").to_str().unwrap(),
        ],
    );
    let plist_path = root.join("home/Library/LaunchAgents/cn.at.atlink.plist");
    let plist = fs::read_to_string(&plist_path).unwrap();
    assert!(plist.contains(launcher_s));
    assert!(plist.contains("<string>service</string>"));
    assert!(plist.contains("<string>run</string>"));
    assert!(!plist.to_ascii_lowercase().contains("open"));
    assert!(root.join("home/Applications/ATLink.app").exists());

    let started = run_ok(&root, &["service", "start"]);
    assert!(!started.contains("http://"));
    assert!(!started.to_ascii_lowercase().contains("browser"));
    assert!(root.join("state/runtime/macos-running").exists());
    assert!(!root.join("state/runtime/user-quit").exists());

    let status = run_ok(&root, &["service", "status"]);
    assert!(status.contains("platformInstalled      : yes"));
    assert!(status.contains("managementUrl          : http://127.0.0.1:9527/"));
    assert!(!status.contains('?'));

    run_ok(&root, &["service", "stop"]);
    assert!(root.join("state/runtime/user-quit").exists());
    assert!(!root.join("state/runtime/macos-running").exists());

    run_ok(&root, &["service", "uninstall"]);
    assert!(!plist_path.exists());
    assert!(!root.join("home/Applications/ATLink.app").exists());
    assert!(root.join("state").exists());
    assert_eq!(real_launch_agent_names(), before);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn cli_login_program_is_service_run_and_user_quit_is_not_crash() {
    let before = real_launch_agent_names();
    let root = isolated_root("login");
    let launcher = stable_launcher(&root);
    run_ok(
        &root,
        &[
            "service",
            "install",
            "--launcher",
            launcher.to_str().unwrap(),
        ],
    );
    let plist =
        fs::read_to_string(root.join("home/Library/LaunchAgents/cn.at.atlink.plist")).unwrap();
    assert!(plist.contains("<string>service</string>\n    <string>run</string>"));
    assert!(plist.contains("<key>SuccessfulExit</key>"));
    assert!(plist.contains("<false/>"));

    run_ok(&root, &["service", "start"]);
    run_ok(&root, &["service", "stop"]);
    let quit = fs::read_to_string(root.join("state/runtime/user-quit")).unwrap();
    assert!(quit.contains('1') || !quit.is_empty());
    assert_eq!(
        atlink_cli::platform::macos::classify_service_exit(true, true),
        atlink_cli::platform::macos::ServiceExit::UserQuit
    );
    assert!(!atlink_cli::platform::macos::should_relaunch_after_exit(
        atlink_cli::platform::macos::ServiceExit::UserQuit
    ));
    assert_eq!(
        atlink_cli::platform::macos::classify_service_exit(false, false),
        atlink_cli::platform::macos::ServiceExit::Crash
    );
    assert!(atlink_cli::platform::macos::should_relaunch_after_exit(
        atlink_cli::platform::macos::ServiceExit::Crash
    ));
    assert_eq!(real_launch_agent_names(), before);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn cli_restart_keeps_isolated_install() {
    let before = real_launch_agent_names();
    let root = isolated_root("restart");
    let launcher = stable_launcher(&root);
    run_ok(
        &root,
        &[
            "service",
            "install",
            "--launcher",
            launcher.to_str().unwrap(),
        ],
    );
    run_ok(&root, &["service", "restart"]);
    assert!(root.join("state/runtime/macos-running").exists());
    assert!(
        root.join("home/Library/LaunchAgents/cn.at.atlink.plist")
            .exists()
    );
    assert_eq!(real_launch_agent_names(), before);
    let _ = fs::remove_dir_all(&root);
}
