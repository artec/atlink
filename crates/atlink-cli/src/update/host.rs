//! 通过现有 IPC 读取快照、暂停与退出。不改写 service/ 内部实现。

use super::drain::{DrainView, drain_view_from_snapshot};
use super::error::{Result, UpdateError};
use crate::control::contract::{ControlOp, ControlRequest};
use crate::control::ipc::IpcClient;
use serde_json::Value;
use std::path::Path;

pub trait ServiceGate {
    fn snapshot(&self) -> Result<Value>;
    fn pause(&self) -> Result<()>;
    fn resume(&self) -> Result<()>;
    fn quit(&self) -> Result<()>;
    fn start(&self) -> Result<()>;
    fn scheduler_count(&self) -> u32;
}

pub struct IpcGate<'a> {
    pub root: &'a Path,
}

impl ServiceGate for IpcGate<'_> {
    fn snapshot(&self) -> Result<Value> {
        ipc_result(self.root, ControlOp::Snapshot, None, None)
    }

    fn pause(&self) -> Result<()> {
        let snap = self.snapshot()?;
        let rev = snap_revision(self.root)?;
        ipc_ok(self.root, ControlOp::Pause, Some(rev), Some("update-pause"))?;
        let _ = snap;
        Ok(())
    }

    fn resume(&self) -> Result<()> {
        let rev = snap_revision(self.root)?;
        ipc_ok(
            self.root,
            ControlOp::Start,
            Some(rev),
            Some("update-resume"),
        )
    }

    fn quit(&self) -> Result<()> {
        let snap = self.snapshot()?;
        let wait_panel = snap
            .get("panelEnabled")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let rev = snap_revision(self.root)?;
        ipc_ok(self.root, ControlOp::Quit, Some(rev), Some("update-quit"))?;
        // 必须等旧服务彻底释放实例锁、IPC 套接字与 127.0.0.1:9527，避免新版本启动撞上端口或锁而秒退。
        crate::service::wait_for_service_stopped(
            self.root,
            wait_panel,
            std::time::Duration::from_secs(12),
        )
        .map_err(|e| UpdateError::new("stop-timeout", e))
    }

    fn start(&self) -> Result<()> {
        let locate = crate::runtime::locate_service(self.root);
        let program = if locate.layout.program_path.is_file() {
            locate.layout.program_path
        } else {
            std::env::current_exe().map_err(|e| UpdateError::new("start", e.to_string()))?
        };
        if ipc_available(self.root) {
            return Ok(());
        }
        // 启动前再等一瞬确保旧进程已彻底释放锁与管理页端口（尤其回滚重拉时）。
        let _ = crate::service::wait_for_service_stopped(
            self.root,
            true,
            std::time::Duration::from_secs(3),
        );
        let mut cmd = std::process::Command::new(program);
        cmd.args(["service", "run", "--state-dir"])
            .arg(self.root)
            .env("ATLINK_STATE_DIR", self.root)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        detach_process(&mut cmd);
        let mut child = cmd
            .spawn()
            .map_err(|e| UpdateError::new("start", e.to_string()))?;
        wait_for_started_ipc(self.root, &mut child)
    }

    fn scheduler_count(&self) -> u32 {
        u32::from(crate::runtime::locate_service(self.root).lock_held)
    }
}

pub struct MemoryGate {
    pub snapshot: Value,
    pub paused: bool,
    pub schedulers: u32,
    pub started: u32,
}

impl ServiceGate for MemoryGate {
    fn snapshot(&self) -> Result<Value> {
        Ok(self.snapshot.clone())
    }
    fn pause(&self) -> Result<()> {
        Ok(())
    }
    fn resume(&self) -> Result<()> {
        Ok(())
    }
    fn quit(&self) -> Result<()> {
        Ok(())
    }
    fn start(&self) -> Result<()> {
        if self.schedulers > 0 {
            return Err(UpdateError::new(
                "scheduler-conflict",
                "禁止并行启动两个调度器",
            ));
        }
        Ok(())
    }
    fn scheduler_count(&self) -> u32 {
        self.schedulers + self.started
    }
}

pub fn view_from_gate(gate: &dyn ServiceGate) -> Result<DrainView> {
    Ok(drain_view_from_snapshot(&gate.snapshot()?))
}

fn snap_revision(root: &Path) -> Result<u64> {
    let mut req = ControlRequest::new(ControlOp::Snapshot, ipc_root(root));
    req.expected_revision = None;
    let resp = IpcClient::call(root, &req).map_err(|e| UpdateError::new("ipc", e.to_string()))?;
    Ok(resp.revision)
}

fn ipc_result(
    root: &Path,
    op: ControlOp,
    revision: Option<u64>,
    operation_id: Option<&str>,
) -> Result<Value> {
    let resp = ipc_call(root, op, revision, operation_id)?;
    resp.result
        .ok_or_else(|| UpdateError::new("ipc", "快照缺少结果"))
}

fn ipc_ok(
    root: &Path,
    op: ControlOp,
    revision: Option<u64>,
    operation_id: Option<&str>,
) -> Result<()> {
    ipc_call(root, op, revision, operation_id).map(|_| ())
}

fn ipc_call(
    root: &Path,
    op: ControlOp,
    revision: Option<u64>,
    operation_id: Option<&str>,
) -> Result<crate::control::ControlResponse> {
    let mut req = ControlRequest::new(op, ipc_root(root));
    req.expected_revision = revision;
    req.operation_id = operation_id.map(str::to_string);
    let resp = IpcClient::call(root, &req).map_err(|e| UpdateError::new("ipc", e.to_string()))?;
    if resp.ok {
        Ok(resp)
    } else {
        Err(UpdateError::new(
            "ipc",
            resp.error.unwrap_or_else(|| "ipc-failed".into()),
        ))
    }
}

fn ipc_root(root: &Path) -> String {
    root.canonicalize()
        .unwrap_or_else(|_| root.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

pub fn ipc_available(root: &Path) -> bool {
    crate::runtime::locate_service(root).ipc_up
}

fn wait_for_started_ipc(root: &Path, child: &mut std::process::Child) -> Result<()> {
    // 服务绑定 IPC 前可能续作设备登记（单个请求超时 10 秒），等待上限需明显大于它。
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        if ipc_available(root) {
            return Ok(());
        }
        match child.try_wait() {
            Ok(Some(_)) => {
                return Err(UpdateError::new("start-exited", "新服务在 IPC 就绪前退出"));
            }
            Ok(None) => {}
            Err(err) => return Err(UpdateError::new("start", err.to_string())),
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(UpdateError::new("start-timeout", "等待新服务 IPC 超时"));
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// 将子进程脱离父服务会话/进程组，避免旧服务退出时连带杀死更新进程或新拉起的服务。
pub(super) fn detach_process(cmd: &mut std::process::Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            cmd.pre_exec(|| {
                unsafe extern "C" {
                    fn setsid() -> i32;
                }
                if setsid() < 0 {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(crate::platform::windows::hidden_spawn_flags());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::test_support::short_temp_root;
    use std::time::{Duration, Instant};

    #[test]
    fn wait_for_service_stopped_blocks_until_instance_lock_released() {
        let root = short_temp_root("upd-stop");
        let lock = crate::control::InstanceLock::acquire(&root).expect("acquire lock");
        let held_err =
            crate::service::wait_for_service_stopped(&root, false, Duration::from_millis(120));
        assert!(held_err.is_err(), "持锁期间不得提前判定旧服务已退出");

        let start = Instant::now();
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(120));
            drop(lock);
        });
        crate::service::wait_for_service_stopped(&root, false, Duration::from_secs(2))
            .expect("释放锁后应立即返回 Ok");
        releaser.join().unwrap();
        assert!(start.elapsed() >= Duration::from_millis(100));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn memory_gate_resume_helper_preserves_running_and_paused_intent() {
        let running = MemoryGate {
            snapshot: serde_json::json!({
                "paused": false,
                "online": false,
                "drainNegotiated": true,
                "inFlight": 0,
                "instances": []
            }),
            paused: false,
            schedulers: 0,
            started: 0,
        };
        assert!(!view_from_gate(&running).unwrap().paused);
        let paused = MemoryGate {
            snapshot: serde_json::json!({
                "paused": true,
                "online": false,
                "drainNegotiated": true,
                "inFlight": 0,
                "instances": []
            }),
            paused: true,
            schedulers: 0,
            started: 0,
        };
        assert!(view_from_gate(&paused).unwrap().paused);
    }
}
