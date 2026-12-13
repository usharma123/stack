//! One private directory per Unix listener. Its ownership record is separate
//! from the credentials, so even a lost password need not strand a socket.
use super::Kind;
use crate::supervisor::Proc;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

const PREFIX: &str = "stack-m1-";
const RANDOM: usize = 16;
// Darwin has 104 bytes including NUL. Reserve the same amount on Linux,
// including space for Postgres's largest socket name.
const PATH_BYTES: usize = 103;

pub(crate) fn uid() -> u32 {
    // SAFETY: no arguments or side effects.
    unsafe { libc::geteuid() }
}

pub(super) fn denied(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, what)
}

/// Require each ancestor of the canonical path to protect its entries. A
/// root-owned sticky directory (e.g. /tmp) also protects our own entries.
pub(super) fn protected(path: &Path) -> io::Result<()> {
    let me = uid();
    for dir in path.ancestors() {
        let meta = dir.symlink_metadata()?;
        let sticky_root = meta.uid() == 0 && meta.mode() & 0o1000 != 0;
        if !meta.is_dir() || (meta.uid() != me && meta.uid() != 0) || (meta.mode() & 0o022 != 0 && !sticky_root) {
            return Err(denied("local authentication needs a protected state directory and ancestors"));
        }
    }
    Ok(())
}

fn suitable(base: &Path) -> bool {
    // Avoid libpq host lists, configuration escaping, URI delimiters and
    // lossy conversions. The path is still URI-encoded where appropriate.
    base.as_os_str().as_bytes().iter().all(|b| b.is_ascii_alphanumeric() || b"/-_.".contains(b))
        && base.as_os_str().as_bytes().len() + PREFIX.len() + RANDOM + "/.s.PGSQL.65535".len() < PATH_BYTES
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Directory {
    pub path: PathBuf,
    dev: u64,
    ino: u64,
    kind: Kind,
    port: u16,
}

impl Directory {
    pub(super) fn create(state: &Path, kind: Kind, port: u16) -> io::Result<(Self, tempfile::TempDir)> {
        let state = state.canonicalize()?;
        let base = if suitable(&state) { state } else { Path::new("/tmp").canonicalize()? };
        if !suitable(&base) {
            return Err(denied("no suitable location for a private Unix socket"));
        }
        protected(&base)?;
        let tmp = tempfile::Builder::new().prefix(PREFIX).rand_bytes(RANDOM).permissions(fs::Permissions::from_mode(0o700)).tempdir_in(&base)?;
        let path = tmp.path().to_owned();
        let meta = path.symlink_metadata()?;
        let dir = Self { path, dev: meta.dev(), ino: meta.ino(), kind, port };
        dir.check()?;
        Ok((dir, tmp))
    }

    pub(super) fn check(&self) -> io::Result<()> {
        protected(&self.path)?;
        let meta = self.path.symlink_metadata()?;
        if !meta.is_dir() || meta.uid() != uid() || meta.mode() & 0o777 != 0o700 || (meta.dev(), meta.ino()) != (self.dev, self.ino) {
            return Err(denied("the private Unix socket directory changed"));
        }
        Ok(())
    }

    fn leaf(&self) -> String {
        match self.kind {
            Kind::Postgres => format!(".s.PGSQL.{}", self.port),
            Kind::Redis => "valkey.sock".into(),
        }
    }

    pub(crate) fn socket(&self) -> PathBuf {
        self.path.join(self.leaf())
    }

    /// Never recursively remove a directory read from state. A replaced leaf,
    /// unexpected entry or changed parent needs the operator's attention.
    pub(super) fn remove(&self, state: &Path) -> io::Result<()> {
        let base = self.path.parent().ok_or_else(|| denied("missing socket parent"))?;
        let name = self.path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        if !name.starts_with(PREFIX)
            || name.len() != PREFIX.len() + RANDOM
            || (base != state.canonicalize()? && base != Path::new("/tmp").canonicalize()?)
        {
            return Err(denied("unexpected socket directory name"));
        }
        if let Err(e) = self.check() {
            return if e.kind() == io::ErrorKind::NotFound { Ok(()) } else { Err(e) };
        }
        let mut owned = Vec::new();
        for entry in self.path.read_dir()? {
            let path = entry?.path();
            let meta = path.symlink_metadata()?;
            let socket = path == self.socket() && meta.file_type().is_socket();
            let lock =
                self.kind == Kind::Postgres && path == self.path.join(format!("{}.lock", self.leaf())) && meta.is_file() && meta.nlink() == 1;
            if meta.uid() != uid() || !(socket || lock) {
                return Err(denied("unexpected file in the private Unix socket directory"));
            }
            owned.push(path);
        }
        for path in owned {
            fs::remove_file(path)?;
        }
        fs::remove_dir(&self.path)
    }
}

/// Never issue a blocking connect. In particular, Linux returns EAGAIN when
/// the listener's queue is full. Treat that as unavailable, never connected.
/// The supervisor retries on a later tick and remains free to process stops.
pub(crate) fn connect(dir: &Directory, process: &Proc) -> io::Result<UnixStream> {
    dir.check()?;
    let path = dir.socket();
    let meta = path.symlink_metadata()?;
    if !meta.file_type().is_socket() || meta.uid() != uid() || meta.mode() & 0o777 != 0o700 {
        return Err(denied("expected a private socket owned by this user"));
    }
    let stream = try_connect(&path)?;
    let (peer_uid, peer_pid) = peer(&stream)?;
    verify_peer(process, peer_uid, peer_pid)?;
    Ok(stream)
}

fn try_connect(path: &Path) -> io::Result<UnixStream> {
    use rustix::net::{connect, AddressFamily, SocketAddrUnix, SocketType};
    #[cfg(target_os = "linux")]
    let fd = rustix::net::socket_with(
        AddressFamily::UNIX,
        SocketType::STREAM,
        rustix::net::SocketFlags::CLOEXEC | rustix::net::SocketFlags::NONBLOCK,
        None,
    )?;
    #[cfg(not(target_os = "linux"))]
    let fd = {
        let fd = rustix::net::socket(AddressFamily::UNIX, SocketType::STREAM, None)?;
        rustix::io::fcntl_setfd(&fd, rustix::io::FdFlags::CLOEXEC)?;
        fd
    };
    let stream = UnixStream::from(fd);
    #[cfg(not(target_os = "linux"))]
    stream.set_nonblocking(true)?;
    connect(&stream, &SocketAddrUnix::new(path)?)?;
    stream.set_nonblocking(false)?;
    Ok(stream)
}

fn verify_peer(process: &Proc, peer_uid: u32, peer_pid: libc::pid_t) -> io::Result<()> {
    if peer_uid != uid() || peer_pid <= 0 || process.pid != peer_pid as u32 || !process.alive() {
        return Err(denied("cannot confirm the Unix peer as the supervised service"));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn peer(stream: &UnixStream) -> io::Result<(u32, libc::pid_t)> {
    let mut cred = libc::ucred { pid: 0, uid: 0, gid: 0 };
    let mut len = std::mem::size_of_val(&cred) as libc::socklen_t;
    // SAFETY: cred is writable for exactly len bytes. stream owns a live socket.
    if unsafe { libc::getsockopt(stream.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED, (&raw mut cred).cast(), &mut len) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if len as usize != std::mem::size_of_val(&cred) {
        return Err(denied("incomplete Unix peer credentials"));
    }
    Ok((cred.uid, cred.pid))
}

#[cfg(target_os = "macos")]
fn peer(stream: &UnixStream) -> io::Result<(u32, libc::pid_t)> {
    let (mut uid, mut gid, mut pid) = (0, 0, 0 as libc::pid_t);
    let mut len = std::mem::size_of_val(&pid) as libc::socklen_t;
    // SAFETY: uid, gid and pid have the types and sizes required by the socket APIs.
    if unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) } != 0
        || unsafe { libc::getsockopt(stream.as_raw_fd(), libc::SOL_LOCAL, libc::LOCAL_PEERPID, (&raw mut pid).cast(), &mut len) } != 0
    {
        return Err(io::Error::last_os_error());
    }
    if len as usize != std::mem::size_of_val(&pid) {
        return Err(denied("incomplete Unix peer PID"));
    }
    Ok((uid, pid))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn peer(_: &UnixStream) -> io::Result<(u32, libc::pid_t)> {
    Err(denied("cannot authenticate Unix peers on this platform"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    #[test]
    fn peers_need_the_live_generation_and_complete_uid_and_pid() {
        let me = Proc::observe(std::process::id()).unwrap();
        let pid = me.pid as i32;
        assert!(verify_peer(&me, uid(), pid).is_ok());
        for bad in [-1, 0, pid + 1] {
            assert!(verify_peer(&me, uid(), bad).is_err());
        }
        assert!(verify_peer(&me, uid() + 1, pid).is_err());
        let changed = Proc { started: me.started + 1, ..me.clone() };
        assert!(verify_peer(&changed, uid(), pid).is_err());
        let tmp = tempfile::tempdir_in("/tmp").unwrap();
        let (dir, _keep) = Directory::create(tmp.path(), Kind::Redis, 1).unwrap();
        let _listener = UnixListener::bind(dir.socket()).unwrap();
        fs::set_permissions(dir.socket(), fs::Permissions::from_mode(0o700)).unwrap();
        connect(&dir, &me).unwrap();
        let wrong_pid = Proc { pid: me.pid + 1, ..me.clone() };
        assert!(connect(&dir, &wrong_pid).is_err());
        assert!(connect(&dir, &changed).is_err());
        fs::set_permissions(dir.socket(), fs::Permissions::from_mode(0o777)).unwrap();
        assert!(connect(&dir, &me).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn full_accept_queue_never_waits_for_a_reader() {
        let tmp = tempfile::tempdir_in("/tmp").unwrap();
        let path = tmp.path().join("queue");
        let listener = UnixListener::bind(&path).unwrap();
        rustix::net::listen(&listener, 0).unwrap();
        let _full = try_connect(&path).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || tx.send(try_connect(&path).unwrap_err().kind()).unwrap());
        let result = rx.recv_timeout(std::time::Duration::from_millis(500));
        drop(listener);
        handle.join().unwrap();
        assert_eq!(result, Ok(io::ErrorKind::WouldBlock));
    }

    #[test]
    fn directory_cleanup_checks_the_original_inode_and_each_leaf() {
        let tmp = tempfile::tempdir_in("/tmp").unwrap();
        let (dir, keep) = Directory::create(tmp.path(), Kind::Postgres, 65535).unwrap();
        let original = tmp.path().join("old");
        fs::rename(&dir.path, &original).unwrap();
        fs::create_dir(&dir.path).unwrap();
        fs::set_permissions(&dir.path, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(dir.remove(tmp.path()).is_err());
        fs::remove_dir(&dir.path).unwrap();
        fs::rename(&original, &dir.path).unwrap();
        fs::write(dir.socket(), "somebody else's file").unwrap();
        assert!(dir.remove(tmp.path()).is_err());
        assert_eq!(fs::read_to_string(dir.socket()).unwrap(), "somebody else's file");
        fs::remove_file(dir.socket()).unwrap();
        std::os::unix::fs::symlink(&original, dir.socket()).unwrap();
        assert!(dir.remove(tmp.path()).is_err());
        fs::remove_file(dir.socket()).unwrap();
        let _listener = UnixListener::bind(dir.socket()).unwrap();
        dir.remove(tmp.path()).unwrap();
        assert!(!keep.path().exists());
    }
}
