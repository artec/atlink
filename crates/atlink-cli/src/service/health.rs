//! 健康探测只接受注册表里的命令；不执行用户提交的参数，不返回进程输出和环境变量。
use std::{
    io::Read,
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

const CODES: [&str; 7] = [
    "auth_required",
    "quota_exceeded",
    "binary_missing",
    "dir_unauthorized",
    "process_crashed",
    "turn_timeout",
    "busy_external",
];

pub fn last_diagnostic(dir: &Path, spec: &super::WorkerSpec) -> Option<String> {
    if spec
        .grants()
        .iter()
        .any(|g| !Path::new(&g.host_dir).is_dir())
    {
        return Some("dir_unauthorized".into());
    }
    if Path::new(&spec.command).is_absolute() && !Path::new(&spec.command).is_file() {
        return Some("binary_missing".into());
    }
    let bytes = std::fs::read(dir.join("diagnostic.json")).ok()?;
    let v: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let code = v["code"].as_str()?;
    CODES.contains(&code).then(|| code.into())
}

pub fn diagnose(adapter: &str) -> Result<String, &'static str> {
    let info = crate::registry::record(adapter)
        .filter(|r| r.dedicated)
        .ok_or("binary_missing")?;
    let mut cmd = Command::new(info.command);
    cmd.arg("--version")
        .env_clear()
        .envs(crate::runtime::allowed_child_env())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(crate::platform::windows::hidden_spawn_flags());
    }
    let deadline = Instant::now() + Duration::from_millis(1850);
    #[cfg(unix)]
    let mut reader = diagnostic_stream(&mut cmd).map_err(|_| "process_crashed")?;
    let mut child = cmd.spawn().map_err(|_| "binary_missing")?;
    drop(cmd);
    let mut bytes = Vec::new();
    while Instant::now() < deadline {
        let status = child.try_wait();
        #[cfg(unix)]
        {
            let _ = (&mut reader)
                .take(4096 - bytes.len() as u64)
                .read_to_end(&mut bytes);
        }
        #[cfg(windows)]
        {
            if let Some(out) = &mut child.stdout {
                drain(out, &mut bytes);
            }
            if let Some(err) = &mut child.stderr {
                drain(err, &mut bytes);
            }
        }
        if let Ok(Some(status)) = status {
            let raw = String::from_utf8_lossy(&bytes);
            if !status.success() {
                return Err(atlink_core::wire::diagnostic_code(&raw));
            }
            return Ok(version(&raw).unwrap_or("可用").into());
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    let _ = child.kill();
    let _ = child.wait();
    Err("turn_timeout")
}

// 不等待继承描述符的孙进程关闭管道，也不留下阻塞读线程。
#[cfg(unix)]
fn diagnostic_stream(cmd: &mut Command) -> std::io::Result<std::os::unix::net::UnixStream> {
    use std::os::{fd::OwnedFd, unix::net::UnixStream};
    let (reader, writer) = UnixStream::pair()?;
    reader.set_nonblocking(true)?;
    cmd.stdout(Stdio::from(OwnedFd::from(writer.try_clone()?)))
        .stderr(Stdio::from(OwnedFd::from(writer)));
    Ok(reader)
}
#[cfg(windows)]
fn drain(pipe: &mut (impl Read + std::os::windows::io::AsRawHandle), buf: &mut Vec<u8>) {
    use windows_sys::Win32::System::Pipes::PeekNamedPipe;
    let mut count = 0;
    // SAFETY: 存活子进程管道的只读句柄；只请求可读字节数，输出指针在调用期间有效。
    let ok = unsafe {
        PeekNamedPipe(
            pipe.as_raw_handle() as _,
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            &mut count,
            std::ptr::null_mut(),
        )
    };
    if ok != 0 && count > 0 {
        let _ = pipe
            .take((count as u64).min(4096 - buf.len() as u64))
            .read_to_end(buf);
    }
}

fn version(raw: &str) -> Option<&str> {
    raw.split_whitespace()
        .map(|s| s.trim_start_matches('v'))
        .find(|s| {
            let mut fields = s.split('.');
            let valid = |part: &str| {
                !part.is_empty() && part.len() <= 5 && part.bytes().all(|b| b.is_ascii_digit())
            };
            fields.by_ref().take(3).filter(|part| valid(part)).count() == 3
                && fields.next().is_none()
        })
}

#[test]
fn version_output_is_not_forwarded() {
    assert_eq!(version("cli v1.3.4 macOS"), Some("1.3.4"));
    assert_eq!(version("Bearer /Users/me/.env sk-1.2.3"), None);
}
