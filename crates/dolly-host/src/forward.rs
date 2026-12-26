//! Connections from confined modules to their services.
//!
//! A module cannot reach any network. For each service it was given there is
//! one socket inside its confinement. The worker accepts connections there and
//! connects them to the address in the deployment file, and to nothing else.
//! The module sees the host name and port of the service, so that encryption
//! and virtual hosts work as if it were connected directly.

use dolly_wire::start::ServiceAddress;
use serde::Serialize;
use std::io;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, copy_bidirectional};
use tokio::net::{TcpListener, TcpStream, UnixListener, UnixStream};
use tokio::runtime::Handle;
use tokio::sync::Semaphore;
use tokio::task::AbortHandle;

/// Open connections of one module to one service.
const MAX_CONNECTIONS: usize = 64;

/// What has become of the connections to one service.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Reach {
    pub open: u64,
    pub connected: u64,
    /// The name of the host is not known.
    pub not_found: u64,
    /// The host answered that nobody accepts connections there.
    pub refused: u64,
    pub timed_out: u64,
    pub failed: u64,
    /// Attempts beyond the limit for open connections.
    pub too_many: u64,
    pub last_error: Option<String>,
}

type Shared = Arc<Mutex<Reach>>;

/// Ends the forwarding and all its connections when dropped.
pub struct Forward {
    pub reach: Shared,
    task: AbortHandle,
}

impl Drop for Forward {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub enum Inside {
    Tcp(std::net::TcpListener),
    Unix(std::os::unix::net::UnixListener),
}

enum Outside {
    Tcp(TcpStream),
    Unix(UnixStream),
}

/// A thread of its own: a large transfer must not delay the modules' requests.
fn thread() -> io::Result<&'static Handle> {
    static THREAD: OnceLock<Handle> = OnceLock::new();
    if let Some(handle) = THREAD.get() {
        return Ok(handle);
    }
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let handle = runtime.handle().clone();
    std::thread::Builder::new()
        .name("dolly-forward".into())
        .spawn(move || runtime.block_on(std::future::pending::<()>()))?;
    Ok(THREAD.get_or_init(|| handle))
}

/// `reach` continues the counts of an earlier process of the module.
pub fn start(inside: Inside, target: ServiceAddress, reach: Shared) -> io::Result<Forward> {
    let handle = thread()?;
    let _context = handle.enter();
    let counts = reach.clone();
    let task = match inside {
        Inside::Tcp(listener) => {
            listener.set_nonblocking(true)?;
            let listener = TcpListener::from_std(listener)?;
            handle.spawn(accept(async move || listener.accept().await.map(|x| x.0), target, counts))
        }
        Inside::Unix(listener) => {
            listener.set_nonblocking(true)?;
            let listener = UnixListener::from_std(listener)?;
            handle.spawn(accept(async move || listener.accept().await.map(|x| x.0), target, counts))
        }
    };
    Ok(Forward { reach, task: task.abort_handle() })
}

async fn accept<S>(next: impl AsyncFn() -> io::Result<S>, target: ServiceAddress, reach: Shared)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let note = |change: &dyn Fn(&mut Reach)| change(&mut reach.lock().expect("no panic"));
    let slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    // Ends together with this task.
    let mut connections = tokio::task::JoinSet::new();
    loop {
        let accepted = tokio::select! {
            a = next() => a,
            Some(_) = connections.join_next() => continue,
        };
        let Ok(mut stream) = accepted else {
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        };
        let Ok(slot) = slots.clone().try_acquire_owned() else {
            note(&|r| r.too_many += 1);
            continue;
        };
        let (target, reach) = (target.clone(), reach.clone());
        connections.spawn(async move {
            let _slot = slot;
            let outside = connect(&target).await;
            {
                let mut r = reach.lock().expect("no panic while held");
                match &outside {
                    Ok(_) => {
                        r.connected += 1;
                        r.open += 1;
                        r.last_error = None;
                    }
                    Err((kind, message)) => {
                        *kind(&mut r) += 1;
                        r.last_error = Some(message.clone());
                    }
                }
            }
            // Without a connection the module sees its own one end at once.
            let Ok(outside) = outside else { return };
            let _open = Open(reach);
            let _ = match outside {
                Outside::Tcp(mut o) => copy_bidirectional(&mut stream, &mut o).await,
                Outside::Unix(mut o) => copy_bidirectional(&mut stream, &mut o).await,
            };
        });
    }
}

struct Open(Shared);

impl Drop for Open {
    fn drop(&mut self) {
        self.0.lock().expect("no panic while held").open -= 1;
    }
}

type Kind = fn(&mut Reach) -> &mut u64;

/// One attempt. What to do after a failure is for the module to decide.
async fn connect(target: &ServiceAddress) -> Result<Outside, (Kind, String)> {
    let failure = |e: io::Error| -> (Kind, String) {
        let kind: Kind = match e.kind() {
            io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound => |r| &mut r.refused,
            io::ErrorKind::TimedOut => |r| &mut r.timed_out,
            _ => |r| &mut r.failed,
        };
        (kind, e.to_string())
    };
    let attempt = async {
        if let Some(path) = &target.path {
            return UnixStream::connect(path).await.map(Outside::Unix).map_err(failure);
        }
        let host = target.host.clone().unwrap_or_default();
        let found = tokio::net::lookup_host((host.as_str(), target.port.unwrap_or(0))).await;
        let addresses: Vec<_> = match found {
            Ok(found) => found.collect(),
            Err(e) => {
                let kind: Kind = |r| &mut r.not_found;
                return Err((kind, e.to_string()));
            }
        };
        let stream = TcpStream::connect(&addresses[..]).await.map_err(failure)?;
        let _ = stream.set_nodelay(true);
        Ok(Outside::Tcp(stream))
    };
    let limit = Duration::from_millis(target.timeout_ms);
    let late = (|r: &mut Reach| &mut r.timed_out) as Kind;
    tokio::time::timeout(limit, attempt)
        .await
        .unwrap_or_else(|_| Err((late, format!("no connection within {limit:?}"))))
}

/// Tries to reach a service once, without sending anything.
pub async fn probe(target: &ServiceAddress) -> Result<(), String> {
    connect(target).await.map(drop).map_err(|(_, message)| message)
}
