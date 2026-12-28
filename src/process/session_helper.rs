//! The helper process inside a command's session on macOS, seen from both ends of its pipes, and
//! the disposable child it signals a process group from.

use super::*;
use crate::procinfo::Process;
use crate::stopping::SessionSignal;
use std::os::fd::{AsRawFd, OwnedFd};

pub(super) const HELPER_KILLED: u8 = 1;
pub(super) const HELPER_NOT_IN_SESSION: u8 = 2;
pub(super) const HELPER_UNBOUND: u8 = 3;

pub(super) const DISPOSABLE_EXIT_INVALID_TARGET: i32 = 2;
pub(super) const DISPOSABLE_EXIT_NOT_IN_SESSION: i32 = 3;
pub(super) const DISPOSABLE_EXIT_KILL_FAILED: i32 = 4;
pub(super) const DISPOSABLE_EXIT_UNBOUND: i32 = 5;
pub(super) const DISPOSABLE_EXIT_RECYCLED_SESSION: i32 = 6;

/// Join and signal a group on macOS from a process that can die with it (a
/// disposable child, or the probe's session helper just before it exits).
///
/// XNU's `setpgid(0, pgid)` checks session membership, drops the group reference, and then calls
/// `enterpgrp`, which looks `pgid` up again without another session check. To prevent signalling
/// a group whose ID was recycled into another session across that gap, this verifies the
/// single-threaded child's own kernel-reported `getpgrp()` and `getsid(0)` after `setpgid`
/// succeeds (while the child itself pins the joined group) before sending `kill(0, SIGKILL)`.
#[allow(clippy::too_many_arguments)]
pub(super) fn disposable_join_and_kill(
    pgid: libc::pid_t,
    my_pid: libc::pid_t,
    helper_pid: libc::pid_t,
    expected_sid: libc::pid_t,
    getsid: fn(libc::pid_t) -> libc::pid_t,
    setpgid: fn(libc::pid_t, libc::pid_t) -> Result<(), libc::c_int>,
    getpgrp: fn() -> libc::pid_t,
    kill_self_group: fn() -> libc::c_int,
) -> i32 {
    if pgid <= 1 || pgid == my_pid || pgid == helper_pid || expected_sid <= 1 {
        return DISPOSABLE_EXIT_INVALID_TARGET;
    }
    if getsid(0) != expected_sid {
        return DISPOSABLE_EXIT_UNBOUND;
    }
    if let Err(errno) = setpgid(0, pgid) {
        return if errno == libc::EPERM || errno == libc::ESRCH {
            DISPOSABLE_EXIT_NOT_IN_SESSION
        } else {
            DISPOSABLE_EXIT_UNBOUND
        };
    }
    if getpgrp() != pgid {
        return DISPOSABLE_EXIT_UNBOUND;
    }
    let joined_sid = getsid(0);
    if joined_sid < 0 {
        return DISPOSABLE_EXIT_UNBOUND;
    }
    if joined_sid != expected_sid {
        return DISPOSABLE_EXIT_RECYCLED_SESSION;
    }
    let _ = kill_self_group();
    DISPOSABLE_EXIT_KILL_FAILED
}

/// Map a disposable child's `waitpid` status to the helper's protocol reply byte based on the
/// evidence available.
pub(super) fn classify_disposable_status(status: libc::c_int) -> u8 {
    if libc::WIFSIGNALED(status) && libc::WTERMSIG(status) == libc::SIGKILL {
        HELPER_KILLED
    } else if libc::WIFEXITED(status) {
        match libc::WEXITSTATUS(status) {
            DISPOSABLE_EXIT_NOT_IN_SESSION | DISPOSABLE_EXIT_RECYCLED_SESSION => HELPER_NOT_IN_SESSION,
            _ => HELPER_UNBOUND,
        }
    } else {
        HELPER_UNBOUND
    }
}

/// Validate the macOS helper startup handshake `[helper_pid, helper_sid]` against the command's
/// session leader PID.
pub(super) fn validate_helper_handshake(buf: &[u8; std::mem::size_of::<[libc::pid_t; 2]>()], leader_pid: u32) -> Option<u32> {
    let half = std::mem::size_of::<libc::pid_t>();
    let raw_pid = libc::pid_t::from_ne_bytes(buf[..half].try_into().ok()?);
    let raw_sid = libc::pid_t::from_ne_bytes(buf[half..].try_into().ok()?);
    let pid = u32::try_from(raw_pid).ok().filter(|p| *p > 1 && *p != leader_pid)?;
    let sid = u32::try_from(raw_sid).ok()?;
    (sid == leader_pid).then_some(pid)
}

/// A lightweight helper process living inside a command's session on macOS (in its own process
/// group, reparented to PID 1). When Stack needs to end a secondary process group in that
/// session, this helper forks a disposable child that joins the target group with
/// `setpgid(0, pgid)`, verifies afterwards via its own kernel-reported `getpgrp()` and
/// `getsid(0)` that the now-pinned group still belongs to the command's session, and only then
/// calls `kill(0, SIGKILL)` on its own pinned group.
pub(super) struct SessionHelper {
    pub(super) identity: Option<Process>,
    pub(super) req_w: Option<OwnedFd>,
    pub(super) ack_r: Option<OwnedFd>,
}

impl SessionHelper {
    #[cfg(test)]
    pub(super) fn pid(&self) -> Option<u32> {
        self.identity.as_ref().map(|p| p.pid)
    }

    pub(super) fn identity(&self) -> Option<&Process> {
        self.identity.as_ref()
    }

    pub(super) fn available(&self) -> bool {
        self.identity.is_some() && self.req_w.is_some() && self.ack_r.is_some()
    }

    fn invalidate(&mut self) {
        self.identity = None;
        self.req_w = None;
        self.ack_r = None;
    }

    pub(super) fn kill_group(&mut self, pgid: u32, budget: Duration) -> SessionSignal {
        let (Some(helper_group), Some(req_w_fd), Some(ack_r_fd)) = (
            self.identity.as_ref().map(|p| p.group),
            self.req_w.as_ref().map(AsRawFd::as_raw_fd),
            self.ack_r.as_ref().map(AsRawFd::as_raw_fd),
        ) else {
            return SessionSignal::Unbound("in-session helper is unavailable".into());
        };
        if pgid == helper_group {
            return SessionSignal::Unbound("process shares the in-session helper's process group".into());
        }
        let Ok(raw_pgid) = libc::pid_t::try_from(pgid) else {
            return SessionSignal::Gone;
        };
        let bytes = raw_pgid.to_ne_bytes();
        if !write_all_fd(req_w_fd, &bytes) {
            self.invalidate();
            return SessionSignal::Unbound("in-session helper exited before signalling".into());
        }
        let mut reply = [0u8; 1];
        match read_exact_timeout(ack_r_fd, &mut reply, budget) {
            Ok(true) => match reply[0] {
                HELPER_KILLED => SessionSignal::Delivered,
                HELPER_NOT_IN_SESSION => SessionSignal::Gone,
                _ => SessionSignal::Unbound("in-session helper could not bind secondary process group".into()),
            },
            Ok(false) => {
                self.invalidate();
                SessionSignal::Unbound("in-session helper exited unexpectedly".into())
            }
            Err(reason) => {
                self.invalidate();
                SessionSignal::Unbound(reason)
            }
        }
    }

    /// Close `req_w` so the helper exits on EOF, then wait briefly for `ack_r` EOF so the
    /// helper is gone before the command's call returns.
    pub(super) fn shutdown(self) {
        let Self { req_w, ack_r, .. } = self;
        drop(req_w);
        if let Some(ack_r) = ack_r {
            let mut buf = [0u8; 1];
            let _ = read_exact_timeout(ack_r.as_raw_fd(), &mut buf, Duration::from_millis(500));
            drop(ack_r);
        }
    }
}

pub(super) fn real_getsid(pid: libc::pid_t) -> libc::pid_t {
    unsafe { libc::getsid(pid) }
}

pub(super) fn real_setpgid(pid: libc::pid_t, pgid: libc::pid_t) -> Result<(), libc::c_int> {
    if unsafe { libc::setpgid(pid, pgid) } == 0 {
        Ok(())
    } else {
        Err(unsafe { *errno_location() })
    }
}

pub(super) fn real_getpgrp() -> libc::pid_t {
    unsafe { libc::getpgrp() }
}

pub(super) fn real_kill_self_group() -> libc::c_int {
    unsafe { libc::kill(0, libc::SIGKILL) }
}

pub(super) unsafe fn kill_secondary_group_in_session(pgid: libc::pid_t, helper_pid: libc::pid_t, expected_sid: libc::pid_t) -> u8 {
    let child = libc::fork();
    if child < 0 {
        return HELPER_UNBOUND;
    }
    if child == 0 {
        let my_pid = libc::getpid();
        let code = disposable_join_and_kill(
            pgid,
            my_pid,
            helper_pid,
            expected_sid,
            real_getsid,
            real_setpgid,
            real_getpgrp,
            real_kill_self_group,
        );
        libc::_exit(code);
    }
    let mut status: libc::c_int = 0;
    while libc::waitpid(child, &mut status, 0) < 0 {
        if *errno_location() != libc::EINTR {
            return HELPER_UNBOUND;
        }
    }
    classify_disposable_status(status)
}

pub(super) unsafe fn write_all_raw(fd: libc::c_int, mut buf: &[u8]) -> bool {
    while !buf.is_empty() {
        let n = libc::write(fd, buf.as_ptr().cast(), buf.len());
        if n > 0 {
            buf = &buf[n as usize..];
        } else if n < 0 && *errno_location() == libc::EINTR {
            continue;
        } else {
            return false;
        }
    }
    true
}

pub(super) unsafe fn read_exact_raw(fd: libc::c_int, mut buf: &mut [u8]) -> bool {
    while !buf.is_empty() {
        let n = libc::read(fd, buf.as_mut_ptr().cast(), buf.len());
        if n > 0 {
            buf = &mut buf[n as usize..];
        } else if n < 0 && *errno_location() == libc::EINTR {
            continue;
        } else {
            return false;
        }
    }
    true
}

pub(super) fn write_all_fd(fd: libc::c_int, buf: &[u8]) -> bool {
    unsafe { write_all_raw(fd, buf) }
}

/// Read exactly `buf.len()` bytes from `fd` within `timeout`. Returns `Ok(true)` when filled,
/// `Ok(false)` on EOF, or `Err(reason)` on timeout or I/O error.
pub(super) fn read_exact_timeout(fd: libc::c_int, buf: &mut [u8], timeout: Duration) -> Result<bool, String> {
    let deadline = Instant::now() + timeout;
    let mut filled = 0;
    while filled < buf.len() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("timed out waiting for in-session helper".into());
        }
        let n = unsafe { libc::read(fd, buf[filled..].as_mut_ptr().cast(), buf.len() - filled) };
        if n > 0 {
            filled += n as usize;
            continue;
        }
        if n == 0 {
            return Ok(false);
        }
        let err = io::Error::last_os_error();
        match err.kind() {
            io::ErrorKind::Interrupted => continue,
            io::ErrorKind::WouldBlock => {}
            _ => return Err(format!("read from in-session helper failed ({err})")),
        }
        let millis = remaining.as_millis().clamp(1, 10) as libc::c_int;
        let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        if unsafe { libc::poll(&mut pfd, 1, millis) } < 0 {
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::Interrupted {
                return Err(format!("poll on in-session helper failed ({err})"));
            }
        }
    }
    Ok(true)
}
