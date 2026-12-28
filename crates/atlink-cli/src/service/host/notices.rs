//! 任务库扫描在监督循环之外，通知只包含数量。
use super::*;
use crate::service::{approvals, supervise::runner_dir};

#[derive(Default)]
pub(super) struct Notices {
    pub drafts: BTreeMap<String, usize>,
    pub approvals: usize,
}

impl Notices {
    pub fn summary(&self) -> String {
        let drafts: usize = self.drafts.values().sum();
        match (self.approvals, drafts) {
            (0, 0) => String::new(),
            (0, n) => format!("有 {n} 个待批定时任务"),
            (n, 0) => format!("有 {n} 项待审批"),
            (n, m) => format!("有 {n} 项待审批，{m} 个待批定时任务"),
        }
    }
}

pub(super) fn spawn(shared: Arc<Mutex<ServiceHost>>) {
    thread::spawn(move || {
        loop {
            let (root, slots) = {
                let host = shared.lock().expect("host");
                if host.quit.load(Ordering::Acquire) {
                    return;
                }
                let slots = host
                    .slots
                    .values()
                    .filter(|slot| slot.blocked.is_none())
                    .map(|slot| (slot.key.clone(), slot.spec.clone(), slot.alive()))
                    .collect::<Vec<_>>();
                (host.root.clone(), slots)
            };
            let mut notices = Notices::default();
            for (key, cfg, alive) in slots {
                let dir = runner_dir(&root, &key);
                if alive && !approvals::snapshot(&dir).is_null() {
                    notices.approvals += 1
                }
                let count = crate::agent_jobs::drafts(&dir, &cfg).unwrap_or(0);
                if count > 0 {
                    notices.drafts.insert(key, count);
                }
            }
            let previous = {
                let mut host = shared.lock().expect("host");
                let send = host.panel_enabled
                    && (notices.approvals > host.notices.approvals
                        || notices.drafts.iter().any(|(key, n)| {
                            *n > host.notices.drafts.get(key).copied().unwrap_or(0)
                        }));
                let text = send.then(|| notices.summary());
                host.notices = notices;
                text
            };
            if let Some(message) = previous {
                notify(&message)
            }
            thread::sleep(Duration::from_secs(1));
        }
    });
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn notify(message: &str) {
    use std::process::{Command, Stdio};
    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = Command::new("/usr/bin/osascript");
        c.args([
            "-e",
            "on run argv",
            "-e",
            "display notification (item 1 of argv) with title \"ATLink\"",
            "-e",
            "end run",
            message,
        ]);
        c
    };
    #[cfg(target_os = "linux")]
    let mut cmd = {
        let mut c = Command::new("/usr/bin/notify-send");
        c.args(["ATLink", message]);
        c
    };
    if let Ok(mut child) = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        thread::spawn(move || {
            let _ = child.wait();
        });
    }
}

// Windows 在托盘消息循环内触发 Shell_NotifyIconW。
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn notify(_: &str) {}

#[test]
fn notices_preserve_independent_counts() {
    let mut n = Notices::default();
    assert!(n.summary().is_empty());
    n.approvals = 2;
    assert_eq!(n.summary(), "有 2 项待审批");
    n.drafts.insert("a".into(), 1);
    n.drafts.insert("b".into(), 2);
    assert_eq!(n.summary(), "有 2 项待审批，3 个待批定时任务");
}
