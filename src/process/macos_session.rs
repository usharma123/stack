//! Starting a command as the leader of a session with a [`SessionHelper`] in it.

use super::session_helper::*;
use super::*;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::process::CommandExt;

/// Longest startup waits outside `REGISTRY` for the macOS in-session helper handshake.
const HELPER_STARTUP_LIMIT: Duration = Duration::from_secs(2);

/// Start `command` as the leader of a new session (and so of a new process group), for a user's
/// command stack may have to cut short. The session is what the command still runs in, and
/// [`end_session`] ends it. Not combined with `process_group`: a group leader cannot start a
/// session.
///
/// Also prepares an in-session helper process (double-forked before `exec`, reparented to
/// PID 1, in its own process group).
///
/// The `pre_exec` closure makes only async-signal-safe calls and allocates nothing. It stays in
/// `command` but does nothing once the returned value is dropped, so a later spawn never uses
/// closed descriptors.
pub(super) fn own_session(command: &mut Command, stop_with_parent: bool, mask: Option<libc::sigset_t>) -> io::Result<PendingSessionHelper> {
    let (req_r, req_w) = macos_pipe::make()?;
    let (ack_r, ack_w) = macos_pipe::make()?;
    nonblocking(&ack_r)?;
    os_check(unsafe { libc::fcntl(req_w.as_raw_fd(), libc::F_SETNOSIGPIPE, 1) })?;
    let req_r_raw = req_r.as_raw_fd();
    let ack_w_raw = ack_w.as_raw_fd();
    let armed = std::sync::Arc::new(());
    let active = std::sync::Arc::downgrade(&armed);
    unsafe {
        command.pre_exec(move || {
            if active.strong_count() == 0 {
                return Ok(());
            }
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            spawn_session_helper(req_r_raw, ack_w_raw, stop_with_parent);
            restore_child_mask(mask.as_ref())
        });
    }
    Ok(PendingSessionHelper { _armed: armed, _req_r: req_r, req_w, ack_r, _ack_w: ack_w })
}

/// Pipes created before spawning a session-leading command on macOS. Dropped after `spawn()`
/// returns (closing the parent's copies of the child's pipe ends) via [`finish`](Self::finish).
pub(super) struct PendingSessionHelper {
    _armed: std::sync::Arc<()>,
    pub(super) _req_r: OwnedFd,
    pub(super) req_w: OwnedFd,
    pub(super) ack_r: OwnedFd,
    pub(super) _ack_w: OwnedFd,
}

impl PendingSessionHelper {
    /// Close the parent's copies of the helper's pipe ends, read `[helper_pid, helper_sid]` within
    /// [`HELPER_STARTUP_LIMIT`], and verify that the helper lives in `leader_pid`'s session with a
    /// verified `Process` identity (`pid` + `started`) bracketed while the helper still holds
    /// `ack_w` open. `None` when any of that fails.
    ///
    /// Does not clamp the wait to `bounded(...)`: if the command's deadline or cancellation
    /// fired right after `spawn()`, the helper is still needed to sweep the session.
    pub(super) fn finish(self, leader_pid: u32) -> Option<SessionHelper> {
        let Self { _req_r, ack_r, req_w, _ack_w, .. } = self;
        drop(_req_r);
        drop(_ack_w);
        let mut buf = [0u8; std::mem::size_of::<[libc::pid_t; 2]>()];
        let Ok(true) = read_exact_timeout(ack_r.as_raw_fd(), &mut buf, HELPER_STARTUP_LIMIT) else {
            return None;
        };
        let pid = validate_helper_handshake(&buf, leader_pid)?;
        let proc = crate::procinfo::process(pid)?;
        let matches = proc.pid == pid
            && proc.group == pid
            && crate::procinfo::session(pid) == Some(leader_pid)
            && fd_still_open(ack_r.as_raw_fd());
        matches.then_some(SessionHelper { identity: Some(proc), req_w: Some(req_w), ack_r: Some(ack_r) })
    }
}

/// Whether `fd` (the parent read end of the helper's ack pipe) has not seen peer close/error. Used
/// to bracket the helper's `procinfo::process` read.
pub(super) fn fd_still_open(fd: libc::c_int) -> bool {
    let mut byte = 0u8;
    let n = unsafe { libc::read(fd, std::ptr::addr_of_mut!(byte).cast(), 1) };
    n < 0 && io::Error::last_os_error().kind() == io::ErrorKind::WouldBlock
}

unsafe fn spawn_session_helper(req_r: libc::c_int, ack_w: libc::c_int, stop_with_parent: bool) {
    let mid = libc::fork();
    if mid < 0 {
        return;
    }
    if mid > 0 {
        let mut status: libc::c_int = 0;
        while libc::waitpid(mid, &mut status, 0) < 0 {
            if *errno_location() != libc::EINTR {
                break;
            }
        }
        return;
    }
    let helper = libc::fork();
    if helper != 0 {
        libc::_exit(0);
    }
    run_session_helper(req_r, ack_w, stop_with_parent);
}

unsafe fn run_session_helper(req_r: libc::c_int, ack_w: libc::c_int, stop_with_parent: bool) -> ! {
    if libc::setpgid(0, 0) != 0 {
        libc::_exit(1);
    }
    let my_pid = libc::getpid();
    let my_sid = libc::getsid(0);
    if my_pid <= 1 || my_sid <= 1 {
        libc::_exit(1);
    }
    for sig in [
        libc::SIGINT,
        libc::SIGTERM,
        libc::SIGHUP,
        libc::SIGPIPE,
        libc::SIGTSTP,
        libc::SIGTTIN,
        libc::SIGTTOU,
    ] {
        libc::signal(sig, libc::SIG_IGN);
    }
    libc::signal(libc::SIGCHLD, libc::SIG_DFL);
    let mut empty: libc::sigset_t = std::mem::zeroed();
    libc::sigemptyset(&mut empty);
    libc::sigprocmask(libc::SIG_SETMASK, &empty, std::ptr::null_mut());

    if !close_all_except(req_r, ack_w) {
        libc::_exit(1);
    }
    let mut hello = [0u8; std::mem::size_of::<[libc::pid_t; 2]>()];
    let half = std::mem::size_of::<libc::pid_t>();
    hello[..half].copy_from_slice(&my_pid.to_ne_bytes());
    hello[half..].copy_from_slice(&my_sid.to_ne_bytes());
    let connected = write_all_raw(ack_w, &hello);
    let mut req = [0u8; std::mem::size_of::<libc::pid_t>()];
    while connected && read_exact_raw(req_r, &mut req) {
        let pgid = libc::pid_t::from_ne_bytes(req);
        let reply = if pgid <= 1 || pgid == my_pid {
            HELPER_UNBOUND
        } else {
            kill_secondary_group_in_session(pgid, my_pid, my_sid)
        };
        if !write_all_raw(ack_w, &[reply]) {
            break;
        }
    }
    if stop_with_parent {
        disposable_join_and_kill(
            my_sid, my_pid, my_pid, my_sid,
            real_getsid, real_setpgid, real_getpgrp, real_kill_self_group,
        );
    }
    libc::_exit(if connected { 0 } else { 1 });
}

unsafe fn close_all_except(keep_a: libc::c_int, keep_b: libc::c_int) -> bool {
    let pid = libc::getpid();
    let mut buf = [std::mem::MaybeUninit::<libc::proc_fdinfo>::uninit(); 256];
    let buf_bytes = std::mem::size_of_val(&buf) as libc::c_int;
    for _ in 0..64 {
        let n = libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, buf.as_mut_ptr().cast(), buf_bytes);
        if n <= 0 {
            return false;
        }
        let count = (n as usize) / std::mem::size_of::<libc::proc_fdinfo>();
        let mut closed_any = false;
        for entry in &buf[..count] {
            let fd = entry.assume_init().proc_fd;
            if fd != keep_a && fd != keep_b {
                if libc::close(fd) == 0 {
                    closed_any = true;
                } else if *errno_location() != libc::EBADF {
                    return false;
                }
            }
        }
        if count < buf.len() {
            return true;
        }
        if !closed_any {
            return false;
        }
    }
    false
}
