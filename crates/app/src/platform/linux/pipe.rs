//! The resident Arke's Unix domain socket (`instance.rs` has the protocol): the first Arke
//! listens on `$XDG_RUNTIME_DIR/arke-*.sock`; later launches connect, send one framed message,
//! and read the reply.

use std::io::{ErrorKind, Read as _, Write as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::instance::{
    Asked, CLIENT_TIMEOUT, Quit, Reply, Request, SendOutcome, decode, encode, same_file,
};

const MAX_MESSAGE_BYTES: usize = 4 * 1024 * 1024;

fn socket_path() -> PathBuf {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    // SAFETY: `getuid()` is always safe and has no preconditions.
    let uid = unsafe { libc::getuid() };
    let profile = if cfg!(debug_assertions) { "-dbg" } else { "" };
    let portable = crate::platform::paths::portable_dir().map_or_else(String::new, |p| {
        let key = p.to_string_lossy();
        format!("-p{:016x}", arke_core::hash::fnv1a(key.as_bytes()))
    });
    dir.join(format!("arke{profile}{portable}-{uid}.sock"))
}

/// The listening Unix socket; holding it means this process is the resident one.
pub(crate) struct Listener {
    listener: UnixListener,
    path: PathBuf,
}

impl Drop for Listener {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Whether a resident process is listening on its socket.
pub(crate) fn resident_exists() -> bool {
    UnixStream::connect(socket_path()).is_ok()
}

/// Try to become the resident process. Returns `None` if another one already is.
pub(crate) fn listen() -> Option<Listener> {
    listen_at(socket_path())
}

fn listen_at(path: PathBuf) -> Option<Listener> {
    if path.exists() {
        if UnixStream::connect(&path).is_ok() {
            return None;
        }
        // Stale socket from a crashed/killed instance.
        let _ = std::fs::remove_file(&path);
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let listener = UnixListener::bind(&path).ok()?;
    Some(Listener { listener, path })
}

fn write_frame(stream: &mut UnixStream, bytes: &[u8]) -> std::io::Result<()> {
    let len = u32::try_from(bytes.len())
        .map_err(|_| std::io::Error::new(ErrorKind::InvalidInput, "message too large"))?;
    stream.write_all(&len.to_le_bytes())?;
    stream.write_all(bytes)?;
    stream.flush()
}

fn read_frame(stream: &mut UnixStream) -> Option<Vec<u8>> {
    let mut header = [0u8; 4];
    stream.read_exact(&mut header).ok()?;
    let len = u32::from_le_bytes(header) as usize;
    if len > MAX_MESSAGE_BYTES {
        return None;
    }
    let mut buf = vec![0u8; len];
    stream.read_exact(&mut buf).ok()?;
    Some(buf)
}

/// Handle requests on a background thread.
pub(crate) fn serve<R: Into<Reply>>(
    listener: Listener,
    handler: impl Fn(Request) -> R + Send + 'static,
) {
    let spawned = std::thread::Builder::new()
        .name("arke-instance".into())
        .spawn(move || {
            let _keep_path = &listener.path;
            for incoming in listener.listener.incoming() {
                match incoming {
                    Ok(mut stream) => handle_connection(&mut stream, &handler),
                    Err(err) => {
                        log::warn!("resident socket accept failed: {err}");
                        std::thread::sleep(Duration::from_millis(50));
                    }
                }
            }
        });
    if let Err(err) = spawned {
        log::error!("cannot start resident service thread: {err}");
    }
}

fn handle_connection<R: Into<Reply>>(stream: &mut UnixStream, handler: &impl Fn(Request) -> R) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let reply = if let Some(buf) = read_frame(stream) {
        if let Some(req) = decode(&buf) {
            handler(req).into()
        } else {
            log::warn!("resident socket got an unparsable message ({} bytes)", buf.len());
            Reply::Status(false)
        }
    } else {
        Reply::Status(false)
    };
    let bytes = match reply {
        Reply::Status(status) => vec![u8::from(status)],
        Reply::Data(data) => data,
    };
    if let Err(err) = write_frame(stream, &bytes) {
        log::debug!("resident socket reply failed: {err}");
    }
}

/// Hand the request to the resident process, waiting at most `timeout`.
pub(crate) fn send(req: &Request, timeout: Duration) -> SendOutcome {
    send_to(socket_path(), req, timeout)
}

fn send_to(path: PathBuf, req: &Request, timeout: Duration) -> SendOutcome {
    let message = encode(req);
    let (tx, rx) = flume::bounded(1);
    let spawned = std::thread::Builder::new()
        .name("arke-instance-client".into())
        .spawn(move || {
            let outcome = match connect(&path, timeout) {
                Ok(mut stream) => talk(&mut stream, &message),
                Err(outcome) => outcome,
            };
            let _ = tx.send(outcome);
        });
    if spawned.is_err() {
        return SendOutcome::Failed;
    }
    rx.recv_timeout(timeout).unwrap_or(SendOutcome::Failed)
}

fn connect(path: &Path, timeout: Duration) -> Result<UnixStream, SendOutcome> {
    match UnixStream::connect(path) {
        Ok(stream) => {
            let _ = stream.set_read_timeout(Some(timeout));
            let _ = stream.set_write_timeout(Some(timeout));
            Ok(stream)
        }
        Err(err)
            if matches!(
                err.kind(),
                ErrorKind::NotFound | ErrorKind::ConnectionRefused
            ) =>
        {
            Err(SendOutcome::NoServer)
        }
        Err(err) => {
            log::warn!("resident socket connect failed: {err}");
            Err(SendOutcome::Failed)
        }
    }
}

fn talk(stream: &mut UnixStream, message: &[u8]) -> SendOutcome {
    if write_frame(stream, message).is_err() {
        return SendOutcome::Failed;
    }
    match read_frame(stream) {
        Some(reply) if reply.len() == 1 && reply[0] == 1 => SendOutcome::Delivered,
        _ => SendOutcome::Failed,
    }
}

/// Sends an integration API request (`arke --api <json>`) to the resident process.
pub(crate) fn ask(json: &str, timeout: Duration) -> Asked {
    ask_at(socket_path(), json, timeout)
}

fn ask_at(path: PathBuf, json: &str, timeout: Duration) -> Asked {
    let message = encode(&Request::Api(json.to_owned()));
    let (tx, rx) = flume::bounded(1);
    let spawned = std::thread::Builder::new()
        .name("arke-instance-api".into())
        .spawn(move || {
            let asked = match connect(&path, timeout) {
                Ok(mut stream) => {
                    if write_frame(&mut stream, &message).is_err() {
                        Asked::Failed
                    } else {
                        match read_frame(&mut stream) {
                            Some(reply) if reply.len() > 1 => Asked::Replied(reply),
                            _ => Asked::Failed,
                        }
                    }
                }
                Err(SendOutcome::NoServer) => Asked::NoServer,
                Err(_) => Asked::Failed,
            };
            let _ = tx.send(asked);
        });
    if spawned.is_err() {
        return Asked::Failed;
    }
    rx.recv_timeout(timeout).unwrap_or(Asked::Failed)
}

fn server_pid(stream: &UnixStream) -> Option<u32> {
    use std::os::fd::AsRawFd as _;
    let mut cred = std::mem::MaybeUninit::<libc::ucred>::zeroed();
    let mut len = u32::try_from(std::mem::size_of::<libc::ucred>()).ok()?;
    // SAFETY: `stream` is a connected AF_UNIX stream socket and `cred` is a valid out buffer.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            cred.as_mut_ptr().cast(),
            &raw mut len,
        )
    };
    if rc != 0 {
        return None;
    }
    // SAFETY: `getsockopt(SO_PEERCRED)` succeeded and initialized `cred`.
    let cred = unsafe { cred.assume_init() };
    u32::try_from(cred.pid).ok().filter(|&p| p > 0)
}

/// Asks the resident Arke running `exe` to quit and waits up to `timeout`.
pub(crate) fn quit_resident_of(exe: &Path, timeout: Duration) -> Quit {
    quit_at(&socket_path(), exe, timeout)
}

fn quit_at(path: &Path, exe: &Path, timeout: Duration) -> Quit {
    if UnixStream::connect(path).is_err() {
        return Quit::Gone;
    }
    let (tx, rx) = flume::bounded(1);
    let (sock_path, exe) = (path.to_path_buf(), exe.to_path_buf());
    let spawned = std::thread::Builder::new()
        .name("arke-instance-quit".into())
        .spawn(move || {
            let Ok(mut stream) = connect(&sock_path, CLIENT_TIMEOUT) else {
                let _ = tx.send(None);
                return;
            };
            let other = server_pid(&stream)
                .and_then(process_exe)
                .filter(|server| !same_file(server, &exe));
            if other.is_none() {
                let _ = talk(&mut stream, &encode(&Request::Quit));
            }
            let _ = tx.send(other);
        });
    if spawned.is_err() {
        return Quit::StillRunning;
    }
    if let Ok(Some(other)) = rx.recv_timeout(CLIENT_TIMEOUT) {
        return Quit::OtherCopy(other);
    }
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        if UnixStream::connect(path).is_err() {
            std::thread::sleep(Duration::from_millis(200));
            return Quit::Gone;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Quit::StillRunning
}

/// Full path of the executable process `pid` runs, from `/proc/<pid>/exe`.
pub(crate) fn process_exe(pid: u32) -> Option<PathBuf> {
    arke_platform::linux::process::process_exe(pid)
}
