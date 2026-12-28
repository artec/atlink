use super::*;
use crate::acp_runtime::process::{Process, message_error};
use std::time::{Duration, Instant};

pub(super) struct Rpc {
    transport: Transport,
    pub usage: HashMap<String, Value>,
    id: u64,
    pub subscribed: std::collections::HashSet<String>,
}
enum Transport {
    #[cfg(unix)]
    Shared(Box<tungstenite::WebSocket<std::os::unix::net::UnixStream>>),
    Private(Process),
}
#[cfg(unix)]
pub(super) fn socket_path() -> Result<std::path::PathBuf> {
    let root = std::env::var_os("CODEX_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join(".codex")))
        .ok_or_else(error)?;
    if !root.is_absolute() {
        return Err(error());
    }
    Ok(root.join("app-server-control/app-server-control.sock"))
}
#[cfg(unix)]
fn shared() -> Result<Transport> {
    use std::os::unix::net::UnixStream;
    let socket = UnixStream::connect(socket_path()?).map_err(|_| error())?;
    socket.set_read_timeout(Some(Duration::from_secs(4)))?;
    socket.set_write_timeout(Some(Duration::from_secs(4)))?;
    let (ws, _) = tungstenite::client("ws://localhost/", socket).map_err(|_| error())?;
    ws.get_ref()
        .set_read_timeout(Some(Duration::from_millis(200)))?;
    Ok(Transport::Shared(Box::new(ws)))
}
impl Rpc {
    pub fn spawn(program: &str, args: &[String]) -> Result<Self> {
        let transport = if args == ["app-server", "proxy"] {
            #[cfg(unix)]
            {
                shared()?
            }
            #[cfg(not(unix))]
            {
                return Err(error());
            }
        } else {
            Transport::Private(Process::spawn(program, args, None)?)
        };
        let mut rpc = Self {
            transport,
            usage: HashMap::new(),
            id: 0,
            subscribed: Default::default(),
        };
        rpc.call("initialize",json!({"clientInfo":{"name":"atlink","title":"ATLink","version":env!("CARGO_PKG_VERSION")}}))?;
        rpc.send(json!({"method":"initialized","params":{}}))?;
        Ok(rpc)
    }
    pub fn exited(&mut self) -> bool {
        match &mut self.transport {
            Transport::Private(p) => p.exited(),
            #[cfg(unix)]
            Transport::Shared(ws) => !ws.can_read() || !ws.can_write(),
        }
    }
    pub fn send(&mut self, v: Value) -> Result<()> {
        match &mut self.transport {
            #[cfg(unix)]
            Transport::Shared(ws) => ws
                .send(tungstenite::Message::text(v.to_string()))
                .map_err(|_| error()),
            Transport::Private(p) => p.send(v),
        }
    }
    pub fn next(&mut self) -> Result<Option<Value>> {
        match &mut self.transport {
            #[cfg(unix)]
            Transport::Shared(ws) => match ws.read() {
                Ok(tungstenite::Message::Text(text)) => {
                    serde_json::from_str(&text).map(Some).map_err(|_| error())
                }
                Ok(tungstenite::Message::Ping(_) | tungstenite::Message::Pong(_)) => Ok(None),
                Err(tungstenite::Error::Io(e))
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                    ) =>
                {
                    Ok(None)
                }
                _ => Err(error()),
            },
            Transport::Private(p) => p.next(),
        }
    }
    pub fn reject(&mut self, v: &Value) -> Result<()> {
        if v.get("method").is_some() && v.get("id").is_some() {
            self.send(json!({"id":v["id"],"error":{"code":-32601,"message":"unsupported"}}))?;
        }
        Ok(())
    }
    pub fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        self.id += 1;
        self.send(json!({"id":self.id,"method":method,"params":params}))?;
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(10) {
            let Some(v) = self.next()? else { continue };
            if v.get("method").is_none() && v["id"] == self.id {
                return v
                    .get("result")
                    .cloned()
                    .ok_or_else(|| message_error(&v["error"]));
            }
            self.reject(&v)?;
        }
        Err(error())
    }
}
