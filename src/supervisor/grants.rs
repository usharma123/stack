//! One service launch, one private stream. Only the socket address and the names are
//! recorded. The caller serves the streams while awaiting the supervisor's acknowledgement,
//! then closes even unused listeners (e.g. when the service was already running). A dead
//! caller or a stale spec cannot silently start a service without its required grant.

use super::ServiceSpec;
use crate::error::{Result, StackError};
use crate::process::{RedactStream, Redactor};
use crate::secrets::{self, Resolved};
use indexmap::IndexMap;
use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::time::Duration;

const IO_TIMEOUT: Duration = Duration::from_secs(2);
// The store (1 MiB), one fnox answer (64 KiB) and framing for key/value pairs.
const MAX_MESSAGE: u64 = 2 * 1024 * 1024;

fn failed(err: io::Error) -> StackError {
    StackError::new("start_failed", format!("cannot deliver service secrets to the supervisor: {}", err.kind()))
        .hint("run stack up again to resolve a fresh grant")
}

#[derive(Default)]
pub(super) struct Delivery {
    pending: Vec<(UnixListener, Resolved)>,
    directory: Option<tempfile::TempDir>,
}

impl Delivery {
    pub fn prepare(specs: &mut IndexMap<String, ServiceSpec>, grants: IndexMap<String, Resolved>) -> Result<Self> {
        if grants.is_empty() {
            return Ok(Self::default());
        }
        // Keep paths short enough for sockaddr_un even when the checkout and state paths
        // are long. Nothing is ever written to a regular file here.
        let directory = tempfile::Builder::new().prefix("stack-grants-")
            .permissions(fs::Permissions::from_mode(0o700)).tempdir_in("/tmp").map_err(failed)?;
        let mut pending = Vec::new();
        for (name, grant) in grants {
            let spec = specs.get_mut(&name).ok_or_else(|| StackError::new("invalid_secret", "no service for the requested grant"))?;
            if grant.keys.is_empty() || grant.keys != spec.secrets {
                return Err(StackError::new("invalid_secret", "the service grant does not match its declaration"));
            }
            let path = directory.path().join(pending.len().to_string());
            let listener = UnixListener::bind(&path).map_err(failed)?;
            listener.set_nonblocking(true).map_err(failed)?;
            spec.secret_socket = Some(path);
            for key in &grant.remove {
                spec.env.shift_remove(key);
            }
            pending.push((listener, grant));
        }
        Ok(Self { pending, directory: Some(directory) })
    }

    pub fn send_ready(&mut self) -> Result<()> {
        for i in (0..self.pending.len()).rev() {
            let (mut peer, _) = match self.pending[i].0.accept() {
                Ok(connection) => connection,
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => continue,
                Err(e) => return Err(failed(e)),
            };
            check_peer(&peer).map_err(failed)?;
            let (_, grant) = self.pending.swap_remove(i);
            let bytes = serde_json::to_vec(&grant.set).expect("string pairs serialize");
            if bytes.len() as u64 > MAX_MESSAGE {
                return Err(StackError::new("secret_unsupported", "the service grant exceeds the transfer limit"));
            }
            let timeout = crate::process::bounded(IO_TIMEOUT);
            if timeout.is_zero() {
                return Err(StackError::new("timed_out", "the deadline passed while delivering service secrets"));
            }
            peer.set_nonblocking(false).map_err(failed)?;
            peer.set_write_timeout(Some(timeout)).map_err(failed)?;
            peer.write_all(&bytes).map_err(failed)?;
        }
        if self.pending.is_empty() {
            self.directory.take();
        }
        Ok(())
    }
}

/// Check both ends. A leaked socket name is insufficient even on a filesystem where
/// directory ACLs allow another user to enter a private temporary directory.
fn check_peer(peer: &UnixStream) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    let uid = {
        let mut cred = std::mem::MaybeUninit::<libc::ucred>::uninit();
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        // SAFETY: peer is open, cred has the requested size and is read only on success.
        unsafe {
            if libc::getsockopt(peer.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED, cred.as_mut_ptr().cast(), &mut len) != 0 {
                return Err(io::Error::last_os_error());
            }
            if len as usize != std::mem::size_of::<libc::ucred>() {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            cred.assume_init().uid
        }
    };
    #[cfg(not(target_os = "linux"))]
    let uid = {
        let (mut uid, mut gid) = (0, 0);
        // SAFETY: peer is open, both outputs are writable.
        if unsafe { libc::getpeereid(peer.as_raw_fd(), &mut uid, &mut gid) } != 0 {
            return Err(io::Error::last_os_error());
        }
        uid
    };
    // SAFETY: geteuid only reads our credentials.
    if uid != unsafe { libc::geteuid() } {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

/// Inject only into the process about to run. No parser or socket diagnostic may quote
/// anything received. Independently check the names and redaction before spawning.
pub(super) fn receive(spec: &ServiceSpec, command: &mut std::process::Command) -> io::Result<Redactor> {
    let invalid = || io::Error::other("service secret grant unavailable or invalid, run stack up again");
    if spec.secrets.is_empty() {
        return if spec.secret_socket.is_none() { Ok(Redactor::default()) } else { Err(invalid()) };
    }
    let socket = spec.secret_socket.as_ref().ok_or_else(invalid)?;
    let peer = UnixStream::connect(socket).map_err(|_| invalid())?;
    check_peer(&peer).map_err(|_| invalid())?;
    peer.set_read_timeout(Some(IO_TIMEOUT))?;
    let mut bytes = Vec::new();
    peer.take(MAX_MESSAGE + 1).read_to_end(&mut bytes).map_err(|_| invalid())?;
    if bytes.len() as u64 > MAX_MESSAGE {
        return Err(invalid());
    }
    let set: Vec<(String, String)> = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    let mut seen = std::collections::BTreeSet::new();
    if !set.iter().map(|(k, _)| k).eq(&spec.secrets) || set.iter().any(|(k, v)| {
        secrets::dotenv::name_problem(k).is_some() || k == "PORT" || !seen.insert(k) || spec.env.contains_key(k)
            || v.len() < secrets::MIN_CAPTURED_LEN || v.contains('\0')
    }) {
        return Err(invalid());
    }
    let redactor = Redactor::granted(&set);
    if !redactor.conflicts().is_empty() {
        return Err(invalid());
    }
    command.envs(set);
    Ok(redactor)
}

/// Match the raw stream before the log pump timestamps, splits long records or drops lines.
/// A single value may cross reads, a record boundary or a newline.
pub(super) fn redacted<'a, R: Read + 'a>(reader: R, redactor: &'a Redactor) -> impl Read + 'a {
    Redacted { reader, stream: redactor.stream(), ready: io::Cursor::default(), eof: false }
}

struct Redacted<'a, R> {
    reader: R,
    stream: RedactStream<'a>,
    ready: io::Cursor<Vec<u8>>,
    eof: bool,
}

impl<R: Read> Read for Redacted<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let n = self.ready.read(buf)?;
            if n != 0 || self.eof || buf.is_empty() {
                return Ok(n);
            }
            let n = self.reader.read(buf)?;
            self.eof = n == 0;
            self.ready = io::Cursor::new(if self.eof { self.stream.finish() } else { self.stream.push(&buf[..n]) });
        }
    }
}
