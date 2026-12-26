//! Framed requests over a local socket, used between the command line, the
//! manager and the workers. The frame format is the one modules use.

use crate::{HostError, Result, fail};
use dolly_wire::frame::{self, Decoder};
use rustix::fs::{Mode, OFlags};
use serde_json::{Value, json};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};

/// A socket path is limited to about 100 bytes. Going through a descriptor of
/// its directory makes any location usable. Keep the descriptor alive while
/// the path is used.
fn short_path(path: &Path) -> std::io::Result<(OwnedFd, PathBuf)> {
    let directory = path.parent().unwrap_or(Path::new("."));
    let flags = OFlags::DIRECTORY | OFlags::PATH | OFlags::CLOEXEC;
    let descriptor = rustix::fs::open(directory, flags, Mode::empty())?;
    let name = path.file_name().unwrap_or_default();
    let short = Path::new("/proc/self/fd").join(descriptor.as_raw_fd().to_string()).join(name);
    Ok((descriptor, short))
}

/// Listens on a socket file. The caller holds a lock that proves that a file
/// already there is a leftover. The directory must be private.
pub fn listen(path: &Path) -> std::io::Result<UnixListener> {
    let _ = std::fs::remove_file(path);
    let (_directory, short) = short_path(path)?;
    UnixListener::bind(short)
}

/// The socket that systemd opened for this process, if it was started because
/// somebody connected to it. See `sd_listen_fds(3)`.
pub fn inherited_listener() -> std::io::Result<Option<UnixListener>> {
    const FIRST: i32 = 3;
    let is = |name: &str, value: u32| {
        std::env::var(name).is_ok_and(|v| v.parse::<u32>().is_ok_and(|v| v == value))
    };
    if !is("LISTEN_PID", std::process::id()) || !is("LISTEN_FDS", 1) {
        return Ok(None);
    }
    // SAFETY: by the protocol above this descriptor belongs to this process and
    // nothing in it uses it.
    let descriptor = unsafe { OwnedFd::from_raw_fd(FIRST) };
    rustix::io::fcntl_setfd(&descriptor, rustix::io::FdFlags::CLOEXEC)?;
    let listener = std::os::unix::net::UnixListener::from(descriptor);
    listener.set_nonblocking(true)?;
    UnixListener::from_std(listener).map(Some)
}

/// Whether the other end runs as the same user.
pub fn same_user(stream: &UnixStream) -> bool {
    stream.peer_cred().is_ok_and(|c| c.uid() == rustix::process::geteuid().as_raw())
}

/// The next frame, `None` at a clean end of the stream.
pub async fn read_frame(
    reader: &mut (impl AsyncRead + Unpin),
    decoder: &mut Decoder,
) -> std::io::Result<Option<Value>> {
    let invalid = |e: String| std::io::Error::new(std::io::ErrorKind::InvalidData, e);
    let mut buffer = [0; 8192];
    loop {
        if let Some(value) = decoder.next_frame().map_err(|e| invalid(e.to_string()))? {
            return Ok(Some(value));
        }
        match reader.read(&mut buffer).await? {
            0 if decoder.is_empty() => return Ok(None),
            0 => return Err(std::io::ErrorKind::UnexpectedEof.into()),
            n => decoder.push(&buffer[..n]),
        }
    }
}

pub async fn write_frame(
    writer: &mut (impl AsyncWrite + Unpin),
    value: &Value,
) -> std::io::Result<()> {
    let bytes = frame::encode(value)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;
    writer.write_all(&bytes).await?;
    writer.flush().await
}

/// Why a request to another process has no result.
#[derive(Debug, Clone, PartialEq)]
pub enum CallError {
    /// Nobody listens. The request was certainly not carried out.
    Unreachable(String),
    /// The answer did not arrive. The request may or may not have been
    /// carried out; ask for the operation before repeating it.
    Unknown(String),
    /// The request was refused.
    Refused { code: String, message: String },
}

impl std::fmt::Display for CallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CallError::Unreachable(e) => write!(f, "not reachable: {e}"),
            CallError::Unknown(e) => write!(f, "result unknown: {e}"),
            CallError::Refused { code, message } => write!(f, "{code}: {message}"),
        }
    }
}

impl From<CallError> for HostError {
    fn from(e: CallError) -> Self {
        HostError(e.to_string())
    }
}

/// Sends one request over a new connection and returns the `ok` part.
pub async fn call(
    socket: &Path,
    op: &str,
    parameters: Value,
    limit: Duration,
) -> std::result::Result<Value, CallError> {
    let unreachable = |e: std::io::Error| CallError::Unreachable(e.to_string());
    let connect = async {
        let (_directory, short) = short_path(socket)?;
        UnixStream::connect(short).await
    };
    let connected = tokio::time::timeout(limit, connect).await;
    let mut stream = connected
        .map_err(|_| CallError::Unreachable("the connection timed out".into()))?
        .map_err(unreachable)?;
    if !same_user(&stream) {
        return Err(CallError::Unreachable("the socket belongs to another user".into()));
    }
    let unknown = |e: std::io::Error| CallError::Unknown(e.to_string());
    let exchange = async {
        write_frame(&mut stream, &json!({"id": 1, "op": op, "p": parameters})).await?;
        read_frame(&mut stream, &mut Decoder::new()).await
    };
    let answer = tokio::time::timeout(limit, exchange)
        .await
        .map_err(|_| CallError::Unknown("no answer in time".into()))?
        .map_err(unknown)?;
    let Some(Value::Object(mut answer)) = answer else {
        return Err(CallError::Unknown("the connection was closed".into()));
    };
    if let Some(error) = answer.get("error") {
        let text = |k: &str| error[k].as_str().unwrap_or_default().to_string();
        return Err(CallError::Refused { code: text("code"), message: text("message") });
    }
    Ok(answer.remove("ok").unwrap_or_default())
}

/// The control socket of a running worker.
pub fn worker_socket(root: &Path) -> PathBuf {
    root.join("run/worker.sock")
}

/// Calls a worker and turns failures into operator messages.
pub async fn call_worker(root: &Path, op: &str, parameters: Value) -> Result<Value> {
    match call(&worker_socket(root), op, parameters, Duration::from_secs(10)).await {
        Ok(value) => Ok(value),
        Err(e) => fail(format!("{}: {e}", root.display())),
    }
}
