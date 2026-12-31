//! 用户级本机 IPC。Unix 使用配置根下的受限套接字；Windows 使用当前用户命名管道。

#[cfg(unix)]
use super::contract::ControlOp;
use super::contract::{CONTROL_PROTOCOL, ControlRequest, ControlResponse};
use super::{ControlError, Result, canonical_config_root, ensure_runtime_dir};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

pub const SOCKET_FILE_NAME: &str = "control.sock";
const MAX_IPC_BYTES: usize = 64 * 1024;
#[cfg(unix)]
const IPC_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);
#[cfg(unix)]
const IPC_UPDATE_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(25);

pub fn ipc_socket_path(config_root: &Path) -> Result<PathBuf> {
    let runtime = ensure_runtime_dir(config_root)?;
    let path = runtime.join(SOCKET_FILE_NAME);
    if path.as_os_str().len() >= 100 {
        return Err(ControlError::new(
            "ipc_path_too_long",
            "IPC 路径过长，请缩短配置根",
        ));
    }
    Ok(path)
}

pub fn verify_peer_owner(peer_uid: u32, owner_uid: u32) -> Result<()> {
    if peer_uid == owner_uid {
        Ok(())
    } else {
        Err(ControlError::new(
            "forbidden_user",
            "IPC 对端不是当前配置根所属用户",
        ))
    }
}

pub fn verify_hello(req: &ControlRequest, expected_root: &Path) -> Result<()> {
    if req.protocol != CONTROL_PROTOCOL {
        return Err(ControlError::new(
            "unsupported_protocol",
            "控制协议版本不匹配",
        ));
    }
    let got = PathBuf::from(&req.config_root);
    let expected = canonical_config_root(expected_root)?;
    let got = got.canonicalize().unwrap_or(got);
    if got != expected {
        return Err(ControlError::new(
            "config_root_mismatch",
            "配置根与当前服务不一致",
        ));
    }
    Ok(())
}

#[cfg(unix)]
mod unix {
    use super::*;
    use std::os::unix::io::AsRawFd;
    use std::os::unix::net::{UnixListener, UnixStream};

    pub struct IpcServer {
        listener: UnixListener,
        path: PathBuf,
        owner_uid: u32,
        config_root: PathBuf,
    }

    pub struct IpcClient;

    pub fn bind_user_ipc(
        config_root: &Path,
        _lock: &crate::control::lock::InstanceLock,
    ) -> Result<IpcServer> {
        let path = ipc_socket_path(config_root)?;
        let _ = std::fs::remove_file(&path);
        let listener =
            UnixListener::bind(&path).map_err(|e| ControlError::new("ipc_bind", e.to_string()))?;
        set_socket_mode(&path)?;
        listener
            .set_nonblocking(false)
            .map_err(|e| ControlError::new("ipc_bind", e.to_string()))?;
        Ok(IpcServer {
            listener,
            path,
            owner_uid: current_uid(),
            config_root: canonical_config_root(config_root)?,
        })
    }

    pub struct AcceptedRequest {
        stream: UnixStream,
        request: ControlRequest,
    }

    impl AcceptedRequest {
        pub fn request(&self) -> &ControlRequest {
            &self.request
        }

        pub fn into_request(self) -> (SelfStream, ControlRequest) {
            (SelfStream(self.stream), self.request)
        }
    }

    pub struct SelfStream(UnixStream);

    impl SelfStream {
        pub fn reply(mut self, resp: &ControlResponse) -> Result<()> {
            write_response(&mut self.0, resp)
        }
    }

    impl IpcServer {
        pub fn path(&self) -> &Path {
            &self.path
        }

        pub fn accept_one(&self) -> Result<UnixStream> {
            let (stream, _) = self
                .listener
                .accept()
                .map_err(|e| ControlError::new("ipc_accept", e.to_string()))?;
            stream
                .set_read_timeout(Some(super::IPC_READ_TIMEOUT))
                .map_err(|e| ControlError::new("ipc_timeout", e.to_string()))?;
            stream
                .set_write_timeout(Some(super::IPC_READ_TIMEOUT))
                .map_err(|e| ControlError::new("ipc_timeout", e.to_string()))?;
            let peer = peer_uid(&stream)?;
            verify_peer_owner(peer, self.owner_uid)?;
            Ok(stream)
        }

        pub fn accept_request(&self) -> Result<Option<AcceptedRequest>> {
            let mut stream = self.accept_one()?;
            let req = read_request(&mut stream)?;
            if let Err(err) = verify_hello(&req, &self.config_root) {
                let resp = ControlResponse::err(0, 0, err.code);
                write_response(&mut stream, &resp)?;
                return Ok(None);
            }
            Ok(Some(AcceptedRequest {
                stream,
                request: req,
            }))
        }

        pub fn serve_one(
            &self,
            mut handler: impl FnMut(ControlRequest) -> ControlResponse,
        ) -> Result<ControlResponse> {
            let Some(accepted) = self.accept_request()? else {
                return Ok(ControlResponse::err(0, 0, "hello_rejected"));
            };
            let (stream, req) = accepted.into_request();
            let resp = handler(req);
            stream.reply(&resp)?;
            Ok(resp)
        }
    }

    impl Drop for IpcServer {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    impl IpcClient {
        pub fn call(config_root: &Path, req: &ControlRequest) -> Result<ControlResponse> {
            let path = ipc_socket_path(config_root)?;
            let mut stream = UnixStream::connect(&path)
                .map_err(|e| ControlError::new("ipc_connect", e.to_string()))?;
            let read_timeout = if matches!(req.op, ControlOp::Update | ControlOp::Configure) {
                super::IPC_UPDATE_READ_TIMEOUT
            } else {
                super::IPC_READ_TIMEOUT
            };
            stream
                .set_read_timeout(Some(read_timeout))
                .map_err(|e| ControlError::new("ipc_timeout", e.to_string()))?;
            stream
                .set_write_timeout(Some(super::IPC_READ_TIMEOUT))
                .map_err(|e| ControlError::new("ipc_timeout", e.to_string()))?;
            write_request(&mut stream, req)?;
            read_response(&mut stream)
        }
    }

    fn set_socket_mode(path: &Path) -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| ControlError::new("ipc_mode", e.to_string()))
    }

    fn current_uid() -> u32 {
        unsafe extern "C" {
            fn getuid() -> u32;
        }
        unsafe { getuid() }
    }

    fn peer_uid(stream: &UnixStream) -> Result<u32> {
        peer_uid_fd(stream.as_raw_fd())
    }

    #[cfg(target_os = "macos")]
    fn peer_uid_fd(fd: i32) -> Result<u32> {
        unsafe extern "C" {
            fn getpeereid(fd: i32, uid: *mut u32, gid: *mut u32) -> i32;
        }
        let mut uid = 0_u32;
        let mut gid = 0_u32;
        let rc = unsafe { getpeereid(fd, &mut uid, &mut gid) };
        if rc == 0 {
            Ok(uid)
        } else {
            Err(ControlError::new("peer_cred", "无法读取 IPC 对端用户"))
        }
    }

    #[cfg(not(target_os = "macos"))]
    fn peer_uid_fd(fd: i32) -> Result<u32> {
        #[repr(C)]
        struct Ucred {
            pid: i32,
            uid: u32,
            gid: u32,
        }
        unsafe extern "C" {
            fn getsockopt(fd: i32, level: i32, name: i32, value: *mut Ucred, len: *mut u32) -> i32;
        }
        const SOL_SOCKET: i32 = 1;
        const SO_PEERCRED: i32 = 17;
        let mut cred = Ucred {
            pid: 0,
            uid: 0,
            gid: 0,
        };
        let mut len = std::mem::size_of::<Ucred>() as u32;
        let rc = unsafe { getsockopt(fd, SOL_SOCKET, SO_PEERCRED, &mut cred, &mut len) };
        if rc == 0 {
            Ok(cred.uid)
        } else {
            Err(ControlError::new("peer_cred", "无法读取 IPC 对端用户"))
        }
    }

    fn read_request(stream: &mut UnixStream) -> Result<ControlRequest> {
        let value = read_json_line(&mut *stream)?;
        serde_json::from_value(value).map_err(|e| ControlError::new("ipc_parse", e.to_string()))
    }

    fn read_response(stream: &mut UnixStream) -> Result<ControlResponse> {
        let value = read_json_line(&mut *stream)?;
        serde_json::from_value(value).map_err(|e| ControlError::new("ipc_parse", e.to_string()))
    }

    fn write_request(stream: &mut UnixStream, req: &ControlRequest) -> Result<()> {
        write_json_line(stream, req)
    }

    fn write_response(stream: &mut UnixStream, resp: &ControlResponse) -> Result<()> {
        write_json_line(stream, resp)
    }
}

#[cfg(unix)]
pub use unix::{IpcClient, IpcServer, bind_user_ipc};

#[cfg(windows)]
mod windows_pipe {
    use super::*;
    use crate::platform::windows::{
        apply_current_user_acl, current_user_sid, named_pipe_path, pipe_sddl, verify_pipe_client,
        wide,
    };
    use std::io::{Read, Write};
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_PIPE_CONNECTED, GENERIC_READ, GENERIC_WRITE, GetLastError, HANDLE,
        INVALID_HANDLE_VALUE, LocalFree,
    };
    use windows_sys::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_FIRST_PIPE_INSTANCE, OPEN_EXISTING,
        PIPE_ACCESS_DUPLEX, ReadFile, WriteFile,
    };
    use windows_sys::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_UNLIMITED_INSTANCES,
    };

    pub struct IpcServer {
        handle: std::sync::Mutex<HANDLE>,
        path: PathBuf,
        owner_sid: String,
        config_root: PathBuf,
    }

    pub struct IpcClient;

    pub struct NamedPipeStream {
        handle: HANDLE,
        server_end: bool,
    }

    pub fn bind_user_ipc(
        config_root: &Path,
        _lock: &crate::control::lock::InstanceLock,
    ) -> Result<IpcServer> {
        let runtime = ensure_runtime_dir(config_root)?;
        let owner_sid = current_user_sid()?;
        apply_current_user_acl(&runtime, &owner_sid)?;
        let name = named_pipe_path(
            &canonical_config_root(config_root)?.to_string_lossy(),
            &owner_sid,
        )?;
        let handle = create_server_pipe(&name, &owner_sid, true)?;
        Ok(IpcServer {
            handle: std::sync::Mutex::new(handle),
            path: PathBuf::from(name),
            owner_sid,
            config_root: canonical_config_root(config_root)?,
        })
    }

    pub struct AcceptedRequest {
        stream: NamedPipeStream,
        request: ControlRequest,
    }

    impl AcceptedRequest {
        pub fn request(&self) -> &ControlRequest {
            &self.request
        }

        pub fn into_request(self) -> (SelfStream, ControlRequest) {
            (SelfStream(self.stream), self.request)
        }
    }

    pub struct SelfStream(NamedPipeStream);

    impl SelfStream {
        pub fn reply(mut self, resp: &ControlResponse) -> Result<()> {
            write_response(&mut self.0, resp)
        }
    }

    impl IpcServer {
        pub fn path(&self) -> &Path {
            &self.path
        }

        pub fn accept_one(&self) -> Result<NamedPipeStream> {
            let handle = *self.handle.lock().expect("ipc pipe");
            connect_server_pipe(handle)?;
            verify_pipe_client(handle, &self.owner_sid)?;
            let next = create_server_pipe(&self.path.to_string_lossy(), &self.owner_sid, false)?;
            *self.handle.lock().expect("ipc pipe") = next;
            Ok(NamedPipeStream {
                handle,
                server_end: true,
            })
        }

        pub fn accept_request(&self) -> Result<Option<AcceptedRequest>> {
            let mut stream = self.accept_one()?;
            let req = read_request(&mut stream)?;
            if let Err(err) = verify_hello(&req, &self.config_root) {
                let resp = ControlResponse::err(0, 0, err.code);
                write_response(&mut stream, &resp)?;
                return Ok(None);
            }
            Ok(Some(AcceptedRequest {
                stream,
                request: req,
            }))
        }

        pub fn serve_one(
            &self,
            mut handler: impl FnMut(ControlRequest) -> ControlResponse,
        ) -> Result<ControlResponse> {
            let Some(accepted) = self.accept_request()? else {
                return Ok(ControlResponse::err(0, 0, "hello_rejected"));
            };
            let (stream, req) = accepted.into_request();
            let resp = handler(req);
            stream.reply(&resp)?;
            Ok(resp)
        }
    }

    impl Drop for IpcServer {
        fn drop(&mut self) {
            let handle = *self.handle.lock().expect("ipc pipe");
            unsafe {
                DisconnectNamedPipe(handle);
                CloseHandle(handle);
            }
        }
    }

    impl IpcClient {
        pub fn call(config_root: &Path, req: &ControlRequest) -> Result<ControlResponse> {
            let owner_sid = current_user_sid()?;
            let name = named_pipe_path(
                &canonical_config_root(config_root)?.to_string_lossy(),
                &owner_sid,
            )?;
            let mut stream = connect_client_pipe(&name)?;
            write_request(&mut stream, req)?;
            read_response(&mut stream)
        }
    }

    impl NamedPipeStream {
        fn read_handle(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let mut read = 0u32;
            let ok = unsafe {
                ReadFile(
                    self.handle,
                    buf.as_mut_ptr(),
                    buf.len() as u32,
                    &mut read,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                return pipe_read_error();
            }
            Ok(read as usize)
        }

        fn write_handle(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let mut written = 0u32;
            let ok = unsafe {
                WriteFile(
                    self.handle,
                    buf.as_ptr(),
                    buf.len() as u32,
                    &mut written,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(written as usize)
            }
        }
    }

    impl Read for NamedPipeStream {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.read_handle(buf)
        }
    }

    impl Write for NamedPipeStream {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.write_handle(buf)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Drop for NamedPipeStream {
        fn drop(&mut self) {
            if self.server_end {
                unsafe {
                    DisconnectNamedPipe(self.handle);
                    CloseHandle(self.handle);
                }
            } else {
                unsafe { CloseHandle(self.handle) };
            }
        }
    }

    fn create_server_pipe(name: &str, owner_sid: &str, first: bool) -> Result<HANDLE> {
        let sddl = pipe_sddl(owner_sid)?;
        let mut sd = std::ptr::null_mut();
        let wide_sddl = wide(&sddl);
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                wide_sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(ControlError::new("ipc_acl", "无法生成命名管道安全描述符"));
        }
        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd,
            bInheritHandle: 0,
        };
        let wide_name = wide(name);
        let open_mode = if first {
            PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE
        } else {
            PIPE_ACCESS_DUPLEX
        };
        let pipe_mode = crate::platform::windows::named_pipe_mode();
        let handle = unsafe {
            CreateNamedPipeW(
                wide_name.as_ptr(),
                open_mode,
                pipe_mode,
                PIPE_UNLIMITED_INSTANCES,
                MAX_IPC_BYTES as u32,
                MAX_IPC_BYTES as u32,
                0,
                &sa,
            )
        };
        unsafe { LocalFree(sd) };
        if handle == INVALID_HANDLE_VALUE {
            Err(ControlError::new("ipc_bind", "无法创建当前用户命名管道"))
        } else {
            Ok(handle)
        }
    }

    fn connect_server_pipe(handle: HANDLE) -> Result<()> {
        let ok = unsafe { ConnectNamedPipe(handle, std::ptr::null_mut()) };
        if ok != 0 {
            return Ok(());
        }
        let err = unsafe { GetLastError() };
        if err == ERROR_PIPE_CONNECTED {
            Ok(())
        } else {
            Err(ControlError::new("ipc_accept", "命名管道等待客户端失败"))
        }
    }

    fn connect_client_pipe(name: &str) -> Result<NamedPipeStream> {
        let wide_name = wide(name);
        let handle = unsafe {
            CreateFileW(
                wide_name.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                0,
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            Err(ControlError::new("ipc_connect", "无法连接当前用户命名管道"))
        } else {
            Ok(NamedPipeStream {
                handle,
                server_end: false,
            })
        }
    }

    fn pipe_read_error() -> std::io::Result<usize> {
        use windows_sys::Win32::Foundation::{
            ERROR_BROKEN_PIPE, ERROR_NO_DATA, ERROR_PIPE_NOT_CONNECTED,
        };
        let err = unsafe { GetLastError() };
        if err == ERROR_BROKEN_PIPE || err == ERROR_NO_DATA || err == ERROR_PIPE_NOT_CONNECTED {
            Ok(0)
        } else {
            Err(std::io::Error::from_raw_os_error(err as i32))
        }
    }

    fn read_request(stream: &mut NamedPipeStream) -> Result<ControlRequest> {
        let value = read_json_line(&mut *stream)?;
        serde_json::from_value(value).map_err(|e| ControlError::new("ipc_parse", e.to_string()))
    }

    fn read_response(stream: &mut NamedPipeStream) -> Result<ControlResponse> {
        let value = read_json_line(&mut *stream)?;
        serde_json::from_value(value).map_err(|e| ControlError::new("ipc_parse", e.to_string()))
    }

    fn write_request(stream: &mut NamedPipeStream, req: &ControlRequest) -> Result<()> {
        write_json_line(stream, req)
    }

    fn write_response(stream: &mut NamedPipeStream, resp: &ControlResponse) -> Result<()> {
        write_json_line(stream, resp)
    }
}

#[cfg(windows)]
pub use windows_pipe::{IpcClient, IpcServer, bind_user_ipc};

#[cfg(not(any(unix, windows)))]
pub struct IpcServer;
#[cfg(not(any(unix, windows)))]
pub struct IpcClient;

#[cfg(not(any(unix, windows)))]
pub fn bind_user_ipc(
    _config_root: &Path,
    _lock: &crate::control::lock::InstanceLock,
) -> Result<IpcServer> {
    Err(ControlError::new(
        "ipc_unsupported",
        "当前平台尚未实现用户级 IPC",
    ))
}

fn read_json_line<R: std::io::Read>(reader: R) -> Result<serde_json::Value> {
    let mut buf = String::new();
    let mut limited = BufReader::new(reader.take((MAX_IPC_BYTES as u64).saturating_add(1)));
    limited
        .read_line(&mut buf)
        .map_err(|e| ControlError::new("ipc_read", e.to_string()))?;
    if buf.len() > MAX_IPC_BYTES {
        return Err(ControlError::new("ipc_frame_too_large", "IPC 帧超过上限"));
    }
    if !buf.ends_with('\n') {
        return Err(ControlError::new(
            "ipc_incomplete_frame",
            "IPC 帧必须以换行结束",
        ));
    }
    serde_json::from_str(buf.trim()).map_err(|e| ControlError::new("ipc_parse", e.to_string()))
}

fn write_json_line<W: Write, T: serde::Serialize>(writer: &mut W, value: &T) -> Result<()> {
    let mut line =
        serde_json::to_vec(value).map_err(|e| ControlError::new("ipc_encode", e.to_string()))?;
    line.push(b'\n');
    writer
        .write_all(&line)
        .map_err(|e| ControlError::new("ipc_write", e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(any(unix, windows))]
    use crate::control::contract::ControlOp;
    #[cfg(unix)]
    use crate::control::test_support::short_temp_root;

    #[test]
    fn peer_uid_mismatch_is_rejected() {
        let err = verify_peer_owner(501, 0).unwrap_err();
        assert_eq!(err.code, "forbidden_user");
        assert!(verify_peer_owner(501, 501).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn ipc_hello_roundtrip_same_user() {
        let root = short_temp_root("ipc");
        let lock = crate::control::lock::InstanceLock::acquire(&root).unwrap();
        let server = bind_user_ipc(&root, &lock).unwrap();
        let root2 = root.clone();
        let handle = std::thread::spawn(move || {
            server.serve_one(|req| {
                ControlResponse::ok(1, 1, serde_json::json!({"op": format!("{:?}", req.op)}))
            })
        });
        let req = ControlRequest::new(ControlOp::Hello, root2.to_string_lossy().as_ref());
        let resp = IpcClient::call(&root2, &req).unwrap();
        assert!(resp.ok);
        handle.join().unwrap().unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn ipc_rejects_wrong_config_root() {
        let root = short_temp_root("ipcroot");
        let other = short_temp_root("ipcother");
        let lock = crate::control::lock::InstanceLock::acquire(&root).unwrap();
        let server = bind_user_ipc(&root, &lock).unwrap();
        let root_clone = root.clone();
        let handle = std::thread::spawn(move || {
            server.serve_one(|_| ControlResponse::ok(1, 1, serde_json::json!({})))
        });
        let req = ControlRequest::new(ControlOp::Snapshot, other.to_string_lossy().as_ref());
        let resp = IpcClient::call(&root_clone, &req).unwrap();
        assert!(!resp.ok);
        assert_eq!(resp.error.as_deref(), Some("config_root_mismatch"));
        handle.join().unwrap().unwrap();
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&other);
    }

    #[cfg(windows)]
    #[test]
    fn windows_ipc_hello_roundtrip_same_user() {
        let root = std::env::temp_dir().join(format!("atlink-win-ipc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let lock = crate::control::lock::InstanceLock::acquire(&root).unwrap();
        let server = bind_user_ipc(&root, &lock).unwrap();
        let root2 = root.clone();
        let handle = std::thread::spawn(move || {
            let first = server.serve_one(|req| {
                ControlResponse::ok(1, 1, serde_json::json!({"op": format!("{:?}", req.op)}))
            });
            // 保留管道实例供后续 named_pipe_connectable 探测，避免与 Hello 往返抢占首帧。
            let _ = first.as_ref().ok();
            let second = server.accept_one();
            (first, second.is_ok())
        });
        let req = ControlRequest::new(ControlOp::Hello, root2.to_string_lossy().as_ref());
        let resp = IpcClient::call(&root2, &req).unwrap();
        assert!(resp.ok);
        assert!(crate::platform::windows::named_pipe_connectable(&root2));
        let (first, second_ok) = handle.join().unwrap();
        first.unwrap();
        assert!(second_ok);
        let _ = std::fs::remove_dir_all(&root);
    }
}
