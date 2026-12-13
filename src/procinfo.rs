//! What can be learned about another process of the same user without privileges: its parent,
//! process group, start time and environment. Each answer is `None` when the platform cannot
//! say, which never means "no".

/// One observation of a process. `started` tells a process from a later one reusing its PID;
/// its parent and group may change while it is the same process (an orphan is reparented).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Process {
    pub pid: u32,
    pub parent: u32,
    pub group: u32,
    pub started: u64,
}

impl Process {
    /// Still the process observed: same PID and start time.
    pub fn same(&self, other: &Process) -> bool {
        self.pid == other.pid && self.started == other.started
    }

    /// The process `self` observed, if it is still running.
    pub fn current(&self) -> Option<Process> {
        process(self.pid).filter(|now| now.same(self))
    }

    /// When it started, in Unix milliseconds: exact on macOS; on Linux derived from the boot
    /// time, which the kernel reports in whole seconds, so up to a second early.
    pub fn started_unix_ms(&self) -> Option<u64> {
        imp::started_unix_ms(self.started)
    }
}

/// The process `pid` now. A zombie (exited, not yet reaped) is no process.
pub fn process(pid: u32) -> Option<Process> {
    imp::process(pid)
}

/// A process with the names it can be known by, as `--owner-pid ancestor:<name>` matches them.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Named {
    pub pid: u32,
    pub parent: u32,
    /// The kernel's command name, which it truncates (15 bytes on Linux, 16 on macOS).
    pub comm: String,
    /// The basename of `argv[0]`, which a program may have rewritten (a process title), when it
    /// could be read and differs from `comm`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub argv0: Option<String>,
}

#[cfg(target_os = "linux")]
const COMM_LIMIT: usize = 15;
#[cfg(not(target_os = "linux"))]
const COMM_LIMIT: usize = 16;

impl Named {
    /// Whether `name` is this process's command name or the basename of its `argv[0]`. The
    /// kernel truncates `comm`, so a longer name also matches a `comm` it starts with when that
    /// `comm` is as long as the kernel keeps.
    pub fn named(&self, name: &str) -> bool {
        let truncated = self.comm.len() >= COMM_LIMIT && name.starts_with(self.comm.as_str());
        self.comm == name || truncated || self.argv0.as_deref() == Some(name)
    }
}

/// `pid` with its names, or `None` when it is not running or cannot be read.
pub fn named(pid: u32) -> Option<Named> {
    let process = process(pid)?;
    let comm = imp::comm(pid)?;
    let argv0 = imp::argv0(pid)
        .map(|a| {
            let a = String::from_utf8_lossy(&a).into_owned();
            a.rsplit('/').next().unwrap_or(&a).to_string()
        })
        .filter(|a| !a.is_empty() && *a != comm);
    Some(Named { pid, parent: process.parent, comm, argv0 })
}

/// Most ancestors [`ancestors`] walks, so a corrupt or cyclic answer cannot loop forever.
const ANCESTOR_LIMIT: usize = 64;

/// The parents of this process, nearest first, up to the first one whose parent is 0 or that
/// cannot be read.
pub fn ancestors() -> Vec<Named> {
    let mut chain: Vec<Named> = Vec::new();
    let mut pid = std::os::unix::process::parent_id();
    while pid > 0 && chain.len() < ANCESTOR_LIMIT && !chain.iter().any(|p| p.pid == pid) {
        let Some(found) = named(pid) else { break };
        pid = found.parent;
        chain.push(found);
    }
    chain
}

/// Whether `pid`'s environment, as it was when it started, sets `key` to exactly `value`.
/// macOS shows no environment for its own platform binaries (`/bin/sh`, say), even to their
/// owner, and an environment that cannot be told from the arguments is unknown too: only
/// `Some(true)` is an answer to rely on.
pub fn environ_has(pid: u32, key: &str, value: &str) -> Option<bool> {
    let wanted = format!("{key}={value}");
    imp::environ(pid).filter(|vars| !vars.is_empty()).map(|vars| vars.iter().any(|v| v.as_slice() == wanted.as_bytes()))
}

/// The value `pid`'s environment sets `key` to: `Some(None)` when it does not set it, `None`
/// when the environment cannot be read (see [`environ_has`]).
pub fn environ_value(pid: u32, key: &str) -> Option<Option<String>> {
    let prefix = format!("{key}=");
    imp::environ(pid)
        .filter(|vars| !vars.is_empty())
        .map(|vars| vars.iter().find_map(|v| v.strip_prefix(prefix.as_bytes()).map(|value| String::from_utf8_lossy(value).into_owned())))
}

/// Every process whose environment sets `key` to `value` (see [`environ_has`]), other than this
/// one, each observed before and after its environment was read, so a process that replaced
/// another under its PID is never credited with what the other carried.
pub fn carrying(key: &str, value: &str) -> Vec<Process> {
    let me = std::process::id();
    imp::pids()
        .into_iter()
        .filter(|pid| *pid != me && *pid > 1)
        .filter_map(|pid| {
            let before = process(pid)?;
            (environ_has(pid, key, value) == Some(true) && before.current().is_some()).then_some(before)
        })
        .collect()
}

/// [`carrying`] for several `(key, value)` pairs at once: every process whose environment sets
/// any of them, each environment read once.
pub fn carrying_any(pairs: &[(&str, &str)]) -> Vec<Process> {
    let me = std::process::id();
    let wanted: Vec<String> = pairs.iter().map(|(key, value)| format!("{key}={value}")).collect();
    imp::pids()
        .into_iter()
        .filter(|pid| *pid != me && *pid > 1)
        .filter_map(|pid| {
            let before = process(pid)?;
            let vars = imp::environ(pid).filter(|vars| !vars.is_empty())?;
            let carries = vars.iter().any(|v| wanted.iter().any(|w| v.as_slice() == w.as_bytes()));
            (carries && before.current().is_some()).then_some(before)
        })
        .collect()
}

/// Every live process whose process group is `group` (other than this one).
pub fn in_group(group: u32) -> Vec<Process> {
    let me = std::process::id();
    imp::pids().into_iter().filter(|pid| *pid != me).filter_map(process).filter(|p| p.group == group).collect()
}

/// Keep the readiness probe groups that still have a live member. Their leaders have
/// been reaped, so this is observation only. A partial listing cannot prove a group empty.
/// Check group membership before reading status, and scan once for the whole batch.
pub(crate) fn retain_probe_groups(groups: &mut Vec<u32>) -> Result<(), String> {
    let (pids, mut incomplete) = imp::try_pids_verified()?;
    let wanted: std::collections::HashSet<u32> = groups.iter().copied().collect();
    let mut live = std::collections::HashSet::new();
    for pid in pids.into_iter().filter(|&pid| pid > 1) {
        // SAFETY: getpgid only reads the group of a listed process.
        let group = unsafe { libc::getpgid(pid as libc::pid_t) };
        if group < 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::ESRCH) {
                incomplete.get_or_insert_with(|| format!("cannot read the group of process {pid} ({err})"));
            }
            continue;
        }
        let group = group as u32;
        if !wanted.contains(&group) || live.contains(&group) {
            continue;
        }
        // A name in /proc can end mid-character. Only the ASCII fields after it matter.
        #[cfg(target_os = "linux")]
        let dead = std::fs::read(format!("/proc/{pid}/stat")).ok().and_then(|stat| parse_linux_stat_is_dead_zombie(&String::from_utf8_lossy(&stat)));
        #[cfg(not(target_os = "linux"))]
        let dead = imp::zombie(pid);
        match dead {
            Some(false) => {
                live.insert(group);
            }
            Some(true) => {}
            None => {
                incomplete.get_or_insert_with(|| format!("cannot verify whether process {pid} exited"));
            }
        }
    }
    if let Some(why) = incomplete {
        // Retry while a member is known live, even with an incomplete listing.
        return if live.is_empty() { Err(why) } else { Ok(()) };
    }
    groups.retain(|group| live.contains(group));
    Ok(())
}

fn classify_getsid_result(pid: u32, rc: libc::pid_t, last_error: impl FnOnce() -> std::io::Error) -> Result<Option<u32>, String> {
    if rc > 0 {
        return Ok(u32::try_from(rc).ok());
    }
    if rc == 0 {
        // Valid kernel return (e.g. Linux kernel thread or process whose session leader is
        // outside this PID namespace): never belongs to a Stack-created session, and errno was
        // not set by getsid().
        return Ok(None);
    }
    let err = last_error();
    if err.raw_os_error() == Some(libc::ESRCH) {
        Ok(None)
    } else {
        Err(format!("cannot read session of process {pid} ({err})"))
    }
}

/// The session `pid` is in, or `Ok(None)` when no process has `pid` (`ESRCH`) or the kernel
/// reports session 0 (e.g. a Linux kernel thread or process whose session leader is outside
/// this PID namespace). Any syscall error other than `ESRCH` (for example `EPERM` from a
/// security module) is returned as `Err` so a session scan never mistakes an unreadable process
/// for one outside the session.
fn session_lookup(pid: u32) -> Result<Option<u32>, String> {
    let Some(raw) = libc::pid_t::try_from(pid).ok().filter(|p| *p > 0) else {
        return Ok(None);
    };
    // SAFETY: getsid only reads.
    let rc = unsafe { libc::getsid(raw) };
    classify_getsid_result(pid, rc, std::io::Error::last_os_error)
}

/// The session `pid` is in, or `None` when there is no such process or it cannot be read. A
/// session's number is its first process's PID, and a process joins one only by being forked
/// inside it; `setsid` leaves.
pub fn session(pid: u32) -> Option<u32> {
    session_lookup(pid).ok().flatten()
}

/// Result of one scan of a command's session: every live non-zombie process observed in it,
/// plus any observation gap that prevents confirming the session is empty.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SessionScan {
    pub members: Vec<Process>,
    /// Set whenever any process's session or metadata could not be read reliably during the
    /// scan; visible members are still returned so callers can signal what is bound.
    pub incomplete: Option<String>,
    /// PIDs observed in the session whose live process metadata could not be inspected.
    pub unreadable_pids: Vec<u32>,
}

/// Core session scan parameterized for deterministic testing of incomplete observations.
#[allow(clippy::too_many_arguments)]
fn scan_session_with(
    session: u32,
    me: u32,
    pids: Vec<u32>,
    initial_incomplete: Option<String>,
    mut expired: impl FnMut() -> bool,
    mut lookup_sid: impl FnMut(u32) -> Result<Option<u32>, String>,
    mut inspect: impl FnMut(u32) -> Option<Process>,
    mut is_zombie: impl FnMut(u32) -> Option<bool>,
    mut check_liveness: impl FnMut(u32) -> Liveness,
) -> Result<SessionScan, String> {
    let mut scan = SessionScan {
        members: Vec::new(),
        incomplete: initial_incomplete,
        unreadable_pids: Vec::new(),
    };
    let mut note_incomplete = |reason: String, pid: Option<u32>| {
        if scan.incomplete.is_none() {
            scan.incomplete = Some(reason);
        }
        if let Some(pid) = pid {
            if !scan.unreadable_pids.contains(&pid) {
                scan.unreadable_pids.push(pid);
            }
        }
    };
    for pid in pids {
        if expired() {
            return Err("cleanup budget elapsed during session enumeration".into());
        }
        if pid == me || pid <= 1 {
            continue;
        }
        match lookup_sid(pid) {
            Ok(Some(s)) if s == session => {}
            Ok(_) => continue,
            Err(reason) => {
                note_incomplete(reason, None);
                continue;
            }
        }
        if let Some(p) = inspect(pid) {
            match lookup_sid(pid) {
                Ok(Some(s)) if s == session => scan.members.push(p),
                Ok(_) => {}
                Err(reason) => note_incomplete(reason, Some(pid)),
            }
        } else {
            match lookup_sid(pid) {
                Ok(Some(s)) if s == session => {
                    if is_zombie(pid) == Some(true) {
                        continue;
                    }
                    match check_liveness(pid) {
                        Liveness::Gone => {}
                        Liveness::Running => {
                            note_incomplete(format!("live process {pid} in session {session} could not be inspected"), Some(pid));
                        }
                        Liveness::Unknown(why) => {
                            note_incomplete(format!("process {pid} in session {session} could not be verified ({why})"), Some(pid));
                        }
                    }
                }
                Ok(_) => {}
                Err(reason) => note_incomplete(reason, Some(pid)),
            }
        }
    }
    if expired() {
        return Err("cleanup budget elapsed during session enumeration".into());
    }
    Ok(scan)
}

/// Every live process seen in `session` (other than this one), bounded by `deadline` when
/// given. A zombie is no process. Returns `Err` when the process table cannot be read or does
/// not match this PID namespace, or `deadline` elapsed. When `/proc` matches this PID namespace
/// but has visibility restrictions (`hidepid`), directory iteration errors, or individual
/// unreadable processes, visible members are still returned with `incomplete` set so callers can
/// signal what is bound without reporting confirmed cleanup.
pub fn in_session_before(session: u32, deadline: Option<std::time::Instant>) -> Result<SessionScan, String> {
    if deadline.is_some_and(|d| std::time::Instant::now() >= d) {
        return Err("cleanup budget elapsed before session enumeration".into());
    }
    let (pids, initial_incomplete) = imp::try_pids_verified()?;
    scan_session_with(
        session,
        std::process::id(),
        pids,
        initial_incomplete,
        || deadline.is_some_and(|d| std::time::Instant::now() >= d),
        session_lookup,
        process,
        imp::zombie,
        liveness,
    )
}

/// [`in_session_before`] without an enumeration deadline.
#[cfg_attr(not(test), allow(dead_code))]
pub fn in_session(session: u32) -> Result<SessionScan, String> {
    in_session_before(session, None)
}

/// This boot of the machine: the kernel's boot id on Linux (`/proc/sys/kernel/random/boot_id`),
/// the boot session UUID on macOS (`kern.bootsessionuuid`). A process identity recorded in
/// another boot names nothing that runs now.
pub fn boot_id() -> Option<String> {
    static BOOT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    BOOT.get_or_init(imp::boot_id).clone()
}

/// This process's PID namespace, the only one in which a PID it reads names the process it
/// means: on Linux the namespace `/proc/self/ns/pid` names (`None` when that cannot be read, as
/// when `/proc` is another namespace's). Platforms without PID namespaces have none (`None`), and
/// [`PID_NAMESPACES`] says which those are.
pub fn pid_namespace() -> Option<u64> {
    imp::pid_namespace()
}

/// Whether a process runs, as far as this process can show it (see [`liveness`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Liveness {
    /// A process has the PID: one this process may signal, or one the kernel refuses it
    /// (another user's), which is there all the same.
    Running,
    /// No process has the PID, or the one there is a zombie: it has exited.
    Gone,
    /// Neither can be shown: why, said for a person.
    Unknown(String),
}

/// Whether `pid` names a running process in this process's PID namespace, asked of the kernel
/// itself (`kill(pid, 0)`), so that neither a status this process may not read (another user's
/// process, `/proc` mounted with `hidepid`, another namespace's `/proc`) nor a refused signal is
/// taken for an exit. Only `ESRCH`, or a zombie the kernel's own status shows, is [`Liveness::Gone`];
/// any other failure is [`Liveness::Unknown`]. Unlike [`crate::state::pid_alive`], which answers
/// whether this process may signal it, a process of another user counts as running.
pub fn liveness(pid: u32) -> Liveness {
    // 0 and values that wrap negative would address process groups: no process has them.
    let Some(raw) = libc::pid_t::try_from(pid).ok().filter(|p| *p > 0) else {
        return Liveness::Gone;
    };
    // SAFETY: signal 0 performs only the existence and permission checks; nothing is delivered.
    if unsafe { libc::kill(raw, 0) } != 0 {
        let e = std::io::Error::last_os_error();
        match e.raw_os_error() {
            Some(libc::ESRCH) => return Liveness::Gone,
            // There, but not ours to signal.
            Some(libc::EPERM) => {}
            _ => return Liveness::Unknown(format!("whether process {pid} runs cannot be told ({e})")),
        }
    }
    // The kernel still has it; a zombie has exited all the same. A status that cannot be read
    // leaves it running.
    if imp::zombie(pid) == Some(true) {
        Liveness::Gone
    } else {
        Liveness::Running
    }
}

/// Whether PIDs on this platform are per namespace (Linux), so that one recorded by a process in
/// another namespace may name another process here.
pub const PID_NAMESPACES: bool = cfg!(target_os = "linux");

/// The PID reported as the first field of `/proc/self/stat`, used on Linux to verify that
/// `/proc` matches this process's PID namespace.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_proc_self_pid(stat: &str) -> Option<u32> {
    stat.split(' ').next()?.parse().ok()
}

/// The `NSpid:` list from `/proc/self/status` (PIDs from `/proc`'s namespace down to this
/// process's own PID namespace).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_nspid_line(status: &str) -> Option<Vec<u32>> {
    let line = status.lines().find(|l| l.starts_with("NSpid:"))?;
    let rest = line.strip_prefix("NSpid:")?.trim();
    if rest.is_empty() {
        return None;
    }
    rest.split_whitespace().map(|s| s.parse::<u32>().ok()).collect()
}

/// Verify that `/proc` belongs to this exact PID namespace (not an ancestor namespace, even
/// when the process happens to have the same numeric PID in both namespaces).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn verify_proc_namespace_fields(stat: &str, status: &str, actual_pid: u32, has_pid_ns: bool) -> Result<(), String> {
    let proc_pid = parse_proc_self_pid(stat).ok_or_else(|| "cannot parse /proc/self/stat to verify PID namespace".to_string())?;
    if proc_pid != actual_pid {
        return Err(format!("/proc does not match this process's PID namespace (/proc/self reports PID {proc_pid}, expected {actual_pid})"));
    }
    match parse_nspid_line(status) {
        Some(levels) => {
            if levels.len() != 1 || levels[0] != actual_pid {
                return Err(format!(
                    "/proc does not match this process's PID namespace (/proc/self/status reports NSpid {levels:?}, expected [{actual_pid}])"
                ));
            }
            Ok(())
        }
        None if has_pid_ns => Err("cannot verify /proc PID namespace (NSpid missing from /proc/self/status)".into()),
        None => Ok(()),
    }
}

/// Parse the fields of `/proc/<pid>/stat` that determine thread-group identity and liveness:
/// `(state, ppid, pgrp, num_threads, starttime)`.
/// The command name is parenthesized and may contain anything, so fields follow the last `) `.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_linux_stat(stat: &str) -> Option<(&str, u32, u32, u64, u64)> {
    let fields: Vec<&str> = stat.get(stat.rfind(')')? + 2..)?.split(' ').collect();
    let state = *fields.first()?;
    let parent = fields.get(1)?.parse().ok()?;
    let group = fields.get(2)?.parse().ok()?;
    let num_threads = fields.get(17)?.parse().ok()?;
    let started = fields.get(19)?.parse().ok()?;
    Some((state, parent, group, num_threads, started))
}

/// Build a [`Process`] from `/proc/<pid>/stat`, treating a zombie thread-group leader (`Z`/`X`)
/// with live sibling threads (`num_threads > 1`) as a live thread group rather than exited.
/// A `Z`/`X` leader with `num_threads == 0` returns `None` so callers fail closed.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_linux_stat_process(pid: u32, stat: &str) -> Option<Process> {
    let (state, parent, group, num_threads, started) = parse_linux_stat(stat)?;
    if matches!(state, "Z" | "X" | "x") && num_threads <= 1 {
        return None;
    }
    Some(Process { pid, parent, group, started })
}

/// Whether `/proc/<pid>/stat` describes a fully dead zombie thread group (state `Z`/`X` with
/// `num_threads == 1`, meaning no live sibling threads remain). Returns `Some(false)` if the
/// leader is live OR has live sibling threads (`num_threads > 1`), and `None` when the stat
/// record or thread count cannot be verified (failing closed).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_linux_stat_is_dead_zombie(stat: &str) -> Option<bool> {
    let (state, _, _, num_threads, _) = parse_linux_stat(stat)?;
    if matches!(state, "Z" | "X" | "x") {
        if num_threads == 1 {
            Some(true)
        } else if num_threads > 1 {
            Some(false)
        } else {
            None
        }
    } else {
        Some(false)
    }
}

/// Extract `mnt_id:` from `/proc/self/fdinfo/<fd>`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_fdinfo_mnt_id(fdinfo: &str) -> Option<u64> {
    let line = fdinfo.lines().find(|l| l.starts_with("mnt_id:"))?;
    line.strip_prefix("mnt_id:")?.trim().parse().ok()
}

/// Verify from `/proc/self/mountinfo` that the active `/proc` mount is the root procfs without
/// `hidepid` visibility restrictions that could omit live members of a command's session.
///
/// Linux lists `/proc/self/mountinfo` by mount ID, which can disagree with stack ancestry when
/// `/proc` is overmounted. When `opened_mnt_id` is supplied (from `/proc/self/fdinfo/<fd>` of the
/// opened `/proc` directory), that exact mount row is checked; otherwise multiple `/proc` rows are
/// rejected as ambiguous rather than trusting the last row.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn verify_proc_mountinfo(mountinfo: &str, opened_mnt_id: Option<u64>) -> Result<(), String> {
    let mut rows: Vec<(u64, &str, &str, &str, &str)> = Vec::new();
    for line in mountinfo.lines() {
        let Some((pre, post)) = line.split_once(" - ") else {
            continue;
        };
        let pre_fields: Vec<&str> = pre.split_whitespace().collect();
        let post_fields: Vec<&str> = post.split_whitespace().collect();
        if pre_fields.len() < 6 || post_fields.len() < 3 {
            continue;
        }
        let Ok(mount_id) = pre_fields[0].parse::<u64>() else {
            continue;
        };
        let root = pre_fields[3];
        let mount_point = pre_fields[4];
        let mount_opts = pre_fields[5];
        let fs_type = post_fields[0];
        let super_opts = post_fields[2];
        if mount_point == "/proc" {
            rows.push((mount_id, root, fs_type, mount_opts, super_opts));
        }
    }
    if rows.is_empty() {
        return Err("cannot verify /proc mount in /proc/self/mountinfo".into());
    }
    let (_, root, fs_type, mount_opts, super_opts) = match opened_mnt_id {
        Some(target_id) => rows
            .into_iter()
            .find(|(id, _, _, _, _)| *id == target_id)
            .ok_or_else(|| format!("opened /proc mount id {target_id} not found in /proc/self/mountinfo"))?,
        None => {
            if rows.len() > 1 {
                return Err("multiple /proc mounts in /proc/self/mountinfo and opened /proc mount id could not be verified".into());
            }
            rows[0]
        }
    };
    if fs_type != "proc" {
        return Err(format!("/proc is mounted as {fs_type}, not procfs"));
    }
    if root != "/" {
        return Err(format!("/proc is not mounted from procfs root ({root})"));
    }
    for opt in mount_opts.split(',').chain(super_opts.split(',')) {
        if let Some(val) = opt.strip_prefix("hidepid=") {
            if val != "0" && val != "off" {
                return Err(format!("/proc is mounted with visibility restriction ({opt})"));
            }
        } else if opt == "hidepid" {
            return Err("/proc is mounted with visibility restriction (hidepid)".into());
        }
    }
    Ok(())
}

/// The namespace number in a `/proc/<pid>/ns/pid` link's target, `pid:[4026531836]`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_namespace(link: &str) -> Option<u64> {
    link.strip_prefix("pid:[")?.strip_suffix(']')?.parse().ok()
}

#[cfg(target_os = "macos")]
mod imp {
    use super::Process;

    pub fn pid_namespace() -> Option<u64> {
        None
    }

    /// `kern.bootsessionuuid`: set once per boot. (`kern.boottime` is not an identity: the
    /// kernel rewrites it whenever the clock is stepped, after a sleep for instance.)
    pub fn boot_id() -> Option<String> {
        let mut buf = [0u8; 64];
        let mut size = buf.len();
        // SAFETY: sysctlbyname writes at most `size` bytes into `buf` and sets `size`.
        let rc = unsafe { libc::sysctlbyname(c"kern.bootsessionuuid".as_ptr(), buf.as_mut_ptr().cast(), &mut size, std::ptr::null_mut(), 0) };
        if rc != 0 {
            return None;
        }
        let id = std::str::from_utf8(&buf[..size.min(buf.len())]).ok()?.trim_end_matches('\0').trim();
        (!id.is_empty()).then(|| id.to_string())
    }

    pub fn try_pids_verified() -> Result<(Vec<u32>, Option<String>), String> {
        // SAFETY: with a null buffer proc_listallpids returns the count; then it writes at most
        // `size` bytes.
        unsafe {
            let count = libc::proc_listallpids(std::ptr::null_mut(), 0);
            if count <= 0 {
                return Err(format!("proc_listallpids failed ({})", std::io::Error::last_os_error()));
            }
            let mut cap = count as usize * 2 + 64;
            for _ in 0..2 {
                let mut pids = vec![0 as libc::pid_t; cap];
                let size = (pids.len() * std::mem::size_of::<libc::pid_t>()) as libc::c_int;
                let n = libc::proc_listallpids(pids.as_mut_ptr().cast(), size);
                if n <= 0 {
                    return Err(format!("proc_listallpids failed ({})", std::io::Error::last_os_error()));
                }
                let n = n as usize;
                if n < pids.len() {
                    pids.truncate(n);
                    return Ok((pids.into_iter().filter_map(|p| u32::try_from(p).ok()).collect(), None));
                }
                cap = cap.saturating_mul(4);
            }
            Err("proc_listallpids result was truncated".into())
        }
    }

    pub fn pids() -> Vec<u32> {
        try_pids_verified().map(|(pids, _)| pids).unwrap_or_default()
    }

    fn bsdinfo(pid: u32) -> Option<libc::proc_bsdinfo> {
        let pid = libc::c_int::try_from(pid).ok()?;
        // SAFETY: proc_pidinfo writes at most `size` bytes into the zeroed struct.
        let info = unsafe {
            let mut info: libc::proc_bsdinfo = std::mem::zeroed();
            let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
            let n = libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&mut info as *mut libc::proc_bsdinfo).cast(), size);
            if n != size {
                return None;
            }
            info
        };
        (info.pbi_status != libc::SZOMB).then_some(info)
    }

    /// Whether `pid` is a zombie, when its status can be read: from `sysctl(KERN_PROC_PID)`,
    /// which still describes a zombie (`proc_pidinfo` answers `ESRCH` for one). The `libc` crate
    /// does not declare `struct kinfo_proc` for macOS, so its two fields are read where the SDK
    /// puts them on every 64-bit macOS (`kp_proc.p_stat` at 36, `kp_proc.p_pid` at 40, of 648
    /// bytes); the PID read back must be `pid`, or nothing is concluded.
    pub fn zombie(pid: u32) -> Option<bool> {
        const SIZE: usize = 648;
        const P_STAT: usize = 36;
        const P_PID: usize = 40;
        #[repr(C, align(8))]
        struct KinfoProc([u8; SIZE]);
        let pid = libc::c_int::try_from(pid).ok()?;
        let mut mib = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_PID, pid];
        let mut info = KinfoProc([0; SIZE]);
        let mut size = SIZE;
        // SAFETY: sysctl writes at most `size` bytes into the buffer and sets `size`.
        if unsafe { libc::sysctl(mib.as_mut_ptr(), 4, info.0.as_mut_ptr().cast(), &mut size, std::ptr::null_mut(), 0) } != 0 || size != SIZE {
            return None;
        }
        let found = libc::c_int::from_ne_bytes(info.0[P_PID..P_PID + 4].try_into().ok()?);
        (found == pid).then(|| u32::from(info.0[P_STAT]) == libc::SZOMB)
    }

    pub fn process(pid: u32) -> Option<Process> {
        let info = bsdinfo(pid)?;
        Some(Process {
            pid: info.pbi_pid,
            parent: info.pbi_ppid,
            group: info.pbi_pgid,
            started: info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec,
        })
    }

    /// `started` is microseconds since the epoch.
    pub fn started_unix_ms(started: u64) -> Option<u64> {
        Some(started / 1000)
    }

    /// The kernel's command name (`p_comm`, at most 16 bytes).
    pub fn comm(pid: u32) -> Option<String> {
        let info = bsdinfo(pid)?;
        let bytes: Vec<u8> = info.pbi_comm.iter().take_while(|c| **c != 0).map(|c| *c as u8).collect();
        Some(String::from_utf8_lossy(&bytes).into_owned())
    }

    pub fn environ(pid: u32) -> Option<Vec<Vec<u8>>> {
        parse_procargs(&procargs(pid)?)
    }

    pub fn argv0(pid: u32) -> Option<Vec<u8>> {
        parse_argv0(&procargs(pid)?)
    }

    /// `KERN_PROCARGS2`: argc, the executable path, padding, the arguments, then the environment,
    /// each NUL-terminated.
    fn procargs(pid: u32) -> Option<Vec<u8>> {
        let pid = libc::c_int::try_from(pid).ok()?;
        let mut mib = [libc::CTL_KERN, libc::KERN_ARGMAX];
        let mut max: libc::c_int = 0;
        let mut size = std::mem::size_of::<libc::c_int>();
        // SAFETY: sysctl writes at most `size` bytes into each buffer it is given.
        unsafe {
            if libc::sysctl(mib.as_mut_ptr(), 2, (&mut max as *mut libc::c_int).cast(), &mut size, std::ptr::null_mut(), 0) != 0 {
                return None;
            }
        }
        let mut buf = vec![0u8; usize::try_from(max).ok()?];
        let mut size = buf.len();
        let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
        // SAFETY: as above.
        unsafe {
            if libc::sysctl(mib.as_mut_ptr(), 3, buf.as_mut_ptr().cast(), &mut size, std::ptr::null_mut(), 0) != 0 {
                return None;
            }
        }
        buf.truncate(size);
        Some(buf)
    }

    /// Where the arguments start in a `KERN_PROCARGS2` buffer (see [`parse_procargs`]), with argc.
    fn arguments(buf: &[u8]) -> Option<(usize, &[u8], usize)> {
        let argc = usize::try_from(i32::from_ne_bytes(buf.get(..4)?.try_into().ok()?)).ok()?;
        let rest = buf.get(4..)?;
        let path_end = rest.iter().position(|b| *b == 0)?;
        let at = (path_end + 1).div_ceil(std::mem::size_of::<usize>()) * std::mem::size_of::<usize>();
        if !rest.get(path_end..at)?.iter().all(|b| *b == 0) {
            return None;
        }
        Some((argc, rest, at))
    }

    /// The first argument in a `KERN_PROCARGS2` buffer, as the process holds it now.
    pub(super) fn parse_argv0(buf: &[u8]) -> Option<Vec<u8>> {
        let (argc, rest, at) = arguments(buf)?;
        if argc == 0 {
            return None;
        }
        let arg = rest.get(at..)?;
        Some(arg[..arg.iter().position(|b| *b == 0)?].to_vec())
    }

    /// The environment in a `KERN_PROCARGS2` buffer: argc, the executable path padded with
    /// NULs to a pointer-size boundary (measured on macOS 15 arm64: arguments start at
    /// `round_up(len + 1, 8)` after argc, whatever they are), exactly argc arguments, then the
    /// environment up to an empty entry. A layout that does not match is unknown.
    pub(super) fn parse_procargs(buf: &[u8]) -> Option<Vec<Vec<u8>>> {
        let (argc, rest, mut at) = arguments(buf)?;
        for _ in 0..argc {
            at += rest.get(at..)?.iter().position(|b| *b == 0)? + 1;
        }
        Some(rest.get(at..)?.split(|b| *b == 0).take_while(|f| !f.is_empty()).map(<[u8]>::to_vec).collect())
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use super::Process;

    pub fn pid_namespace() -> Option<u64> {
        super::parse_namespace(std::fs::read_link("/proc/self/ns/pid").ok()?.to_str()?)
    }

    pub fn boot_id() -> Option<String> {
        let id = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
        Some(id.trim().to_string()).filter(|i| !i.is_empty())
    }

    /// Verify that `/proc` belongs to this exact PID namespace.
    fn verify_proc_namespace() -> Result<(), String> {
        let stat = std::fs::read_to_string("/proc/self/stat").map_err(|e| format!("cannot read /proc/self/stat ({e})"))?;
        let status = std::fs::read_to_string("/proc/self/status").map_err(|e| format!("cannot read /proc/self/status ({e})"))?;
        super::verify_proc_namespace_fields(&stat, &status, std::process::id(), pid_namespace().is_some())
    }

    /// Check `/proc/self/mountinfo` for visibility restrictions (`hidepid`, non-root mount),
    /// matching the opened `/proc` directory's mount ID from `/proc/self/fdinfo/<fd>`.
    fn check_proc_mountinfo() -> Option<String> {
        use std::os::fd::AsRawFd;
        let proc_dir = match std::fs::File::open("/proc") {
            Ok(dir) => dir,
            Err(e) => return Some(format!("cannot open /proc ({e})")),
        };
        let opened_mnt_id = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", proc_dir.as_raw_fd()))
            .ok()
            .and_then(|info| super::parse_fdinfo_mnt_id(&info));
        let mountinfo = match std::fs::read_to_string("/proc/self/mountinfo") {
            Ok(m) => m,
            Err(e) => return Some(format!("cannot read /proc/self/mountinfo ({e})")),
        };
        drop(proc_dir);
        super::verify_proc_mountinfo(&mountinfo, opened_mnt_id).err()
    }

    /// Verified PID enumeration for session cleanup: requires `/proc` to match this exact PID
    /// namespace, checks `/proc/self/mountinfo` visibility, and records any visibility
    /// restriction or directory iteration error as `incomplete` while still returning visible
    /// PIDs so callers can signal bound members without ever confirming an incomplete view.
    pub fn try_pids_verified() -> Result<(Vec<u32>, Option<String>), String> {
        verify_proc_namespace()?;
        let mut incomplete = check_proc_mountinfo();
        let entries = std::fs::read_dir("/proc").map_err(|e| format!("cannot read /proc ({e})"))?;
        let mut pids = Vec::new();
        for entry in entries {
            match entry {
                Ok(entry) => {
                    if let Some(pid) = entry.file_name().to_str().and_then(|s| s.parse().ok()) {
                        pids.push(pid);
                    }
                }
                Err(e) => {
                    if incomplete.is_none() {
                        incomplete = Some(format!("cannot finish reading /proc ({e})"));
                    }
                }
            }
        }
        Ok((pids, incomplete))
    }

    /// Best-effort PID listing for callers outside session-cleanup confirmation (group and
    /// environment searches), which must keep working even when `/proc` carries `hidepid`.
    pub fn pids() -> Vec<u32> {
        std::fs::read_dir("/proc")
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| e.file_name().to_str()?.parse().ok())
            .collect()
    }

    pub fn process(pid: u32) -> Option<Process> {
        // After fork, QEMU user mode can give the child its parent's start
        // time in its own process stat. Read the thread-group leader's stat
        // for ourselves so another process sees the same start tick.
        let path = if pid == std::process::id() {
            format!("/proc/self/task/{pid}/stat")
        } else {
            format!("/proc/{pid}/stat")
        };
        let stat = std::fs::read_to_string(path).ok()?;
        super::parse_linux_stat_process(pid, &stat)
    }

    /// Whether `pid` is a fully dead zombie thread group (state `Z`/`X` with a single thread
    /// remaining), from its `/proc` status, provided `/proc` matches this exact PID namespace:
    /// another namespace's `/proc` would describe another process with that number, and a zombie
    /// leader with live sibling threads (`num_threads > 1`) is still live.
    pub fn zombie(pid: u32) -> Option<bool> {
        if verify_proc_namespace().is_err() {
            return None;
        }
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        super::parse_linux_stat_is_dead_zombie(&stat)
    }

    pub fn environ(pid: u32) -> Option<Vec<Vec<u8>>> {
        let bytes = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
        Some(bytes.split(|b| *b == 0).filter(|f| !f.is_empty()).map(<[u8]>::to_vec).collect())
    }

    /// The kernel's command name (at most 15 bytes).
    pub fn comm(pid: u32) -> Option<String> {
        Some(std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?.trim_end_matches('\n').to_string())
    }

    pub fn argv0(pid: u32) -> Option<Vec<u8>> {
        let bytes = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
        bytes.split(|b| *b == 0).next().map(<[u8]>::to_vec)
    }

    /// `started` is clock ticks after boot; the boot time (`btime`) is whole seconds.
    pub fn started_unix_ms(started: u64) -> Option<u64> {
        let boot: u64 = std::fs::read_to_string("/proc/stat").ok()?.lines().find_map(|l| l.strip_prefix("btime "))?.trim().parse().ok()?;
        // SAFETY: sysconf has no preconditions.
        let hz = u64::try_from(unsafe { libc::sysconf(libc::_SC_CLK_TCK) }).ok().filter(|h| *h > 0)?;
        Some(boot * 1000 + started * 1000 / hz)
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
mod imp {
    use super::Process;

    pub fn pid_namespace() -> Option<u64> {
        None
    }

    pub fn boot_id() -> Option<String> {
        None
    }

    pub fn try_pids_verified() -> Result<(Vec<u32>, Option<String>), String> {
        Err("process enumeration is not supported on this platform".into())
    }

    pub fn pids() -> Vec<u32> {
        Vec::new()
    }

    pub fn process(_: u32) -> Option<Process> {
        None
    }

    pub fn zombie(_: u32) -> Option<bool> {
        None
    }

    pub fn environ(_: u32) -> Option<Vec<Vec<u8>>> {
        None
    }

    pub fn started_unix_ms(_: u64) -> Option<u64> {
        None
    }

    pub fn comm(_: u32) -> Option<String> {
        None
    }

    pub fn argv0(_: u32) -> Option<Vec<u8>> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn the_boot_id_is_the_kernels_identity_of_this_boot_and_stable() {
        let first = imp::boot_id().expect("a boot id");
        assert_eq!(imp::boot_id().as_deref(), Some(first.as_str()));
        assert_eq!(boot_id().as_deref(), Some(first.as_str()));
        #[cfg(target_os = "macos")]
        {
            let out = std::process::Command::new("/usr/sbin/sysctl").args(["-n", "kern.bootsessionuuid"]).output().unwrap();
            assert_eq!(String::from_utf8(out.stdout).unwrap().trim(), first);
        }
        #[cfg(target_os = "linux")]
        assert_eq!(std::fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap().trim(), first);
    }

    #[test]
    fn a_pid_namespace_is_read_where_pids_are_per_namespace() {
        assert_eq!(parse_namespace("pid:[4026531836]"), Some(4026531836));
        assert_eq!(parse_namespace("net:[4026531836]"), None);
        assert_eq!(parse_namespace("pid:[x]"), None);
        assert_eq!(parse_proc_self_pid("42 (stack) R 1 42 42 0 -1"), Some(42));
        assert_eq!(parse_proc_self_pid("bad (stack) R"), None);
        #[cfg(target_os = "linux")]
        assert!(pid_namespace().is_some(), "this process's own namespace is readable");
        #[cfg(not(target_os = "linux"))]
        assert_eq!((pid_namespace(), PID_NAMESPACES), (None, false));
    }

    #[test]
    fn procfs_namespace_and_mountinfo_verification_rejects_incomplete_or_mismatched_views() {
        // Matching single-level NSpid passes.
        assert!(verify_proc_namespace_fields("42 (stack) R 1", "Name:\tstack\nNSpid:\t42\n", 42, true).is_ok());
        // Ancestor namespace with different PID fails.
        assert!(verify_proc_namespace_fields("100 (stack) R 1", "Name:\tstack\nNSpid:\t100\t42\n", 42, true).is_err());
        // Same numeric PID in two nested namespaces (equal-number collision) fails via NSpid level count.
        let err = verify_proc_namespace_fields("42 (stack) R 1", "Name:\tstack\nNSpid:\t42\t42\n", 42, true).unwrap_err();
        assert!(err.contains("NSpid"), "{err}");
        // Missing NSpid fails closed when PID namespaces are active.
        assert!(verify_proc_namespace_fields("42 (stack) R 1", "Name:\tstack\nPid:\t42\n", 42, true).is_err());
        assert!(verify_proc_namespace_fields("42 (stack) R 1", "Name:\tstack\nPid:\t42\n", 42, false).is_ok());

        // Normal procfs mount and explicit hidepid=0 / hidepid=off pass (with or without mnt_id).
        assert!(verify_proc_mountinfo("25 1 0:21 / /proc rw,nosuid,nodev - proc proc rw\n", Some(25)).is_ok());
        assert!(verify_proc_mountinfo("25 1 0:21 / /proc rw,nosuid,nodev - proc proc rw\n", None).is_ok());
        assert!(verify_proc_mountinfo("25 1 0:21 / /proc rw - proc proc rw,hidepid=0\n", Some(25)).is_ok());
        assert!(verify_proc_mountinfo("25 1 0:21 / /proc rw - proc proc rw,hidepid=off\n", Some(25)).is_ok());
        // Restricted hidepid options fail closed.
        for opt in ["hidepid=1", "hidepid=2", "hidepid=4", "hidepid=invisible", "hidepid=noaccess", "hidepid=ptraceable"] {
            let line = format!("25 1 0:21 / /proc rw - proc proc rw,{opt}\n");
            let err = verify_proc_mountinfo(&line, Some(25)).unwrap_err();
            assert!(err.contains("hidepid"), "{opt}: {err}");
        }
        // Stacked /proc mount: mount IDs can disagree with stack ancestry, so an upper
        // restricted mount (id 25, parent 40) listed BEFORE a lower unrestricted mount (id 40,
        // parent 1) must fail when opened_mnt_id is 25 OR when opened_mnt_id is unknown (None).
        let out_of_order_stacked = "25 40 0:22 / /proc rw - proc proc rw,hidepid=2\n40 1 0:21 / /proc rw - proc proc rw\n";
        let err = verify_proc_mountinfo(out_of_order_stacked, Some(25)).unwrap_err();
        assert!(err.contains("hidepid=2"), "{err}");
        assert!(
            verify_proc_mountinfo(out_of_order_stacked, None).is_err(),
            "ambiguous stacked /proc without opened mount id must fail closed"
        );
        // When the opened /proc directory's mount ID matches an unrestricted upper mount, it passes.
        assert!(verify_proc_mountinfo(out_of_order_stacked, Some(40)).is_ok());
        // Missing opened mount id fails closed.
        assert!(verify_proc_mountinfo("25 1 0:21 / /proc rw - proc proc rw\n", Some(99)).is_err());
        // Non-root bind mount or missing /proc mount fails closed.
        assert!(verify_proc_mountinfo("25 1 0:21 /sub /proc rw - proc proc rw\n", Some(25)).is_err());
        assert!(verify_proc_mountinfo("25 1 0:21 / /sys rw - sysfs sysfs rw\n", None).is_err());
        assert_eq!(parse_fdinfo_mnt_id("pos:\t0\nflags:\t02100000\nmnt_id:\t25\nino:\t1\n"), Some(25));
        assert_eq!(parse_fdinfo_mnt_id("pos:\t0\nflags:\t02100000\n"), None);
    }

    #[test]
    fn linux_stat_zombie_requires_single_thread_and_fails_closed_when_count_unavailable() {
        // Synthetic /proc/<pid>/stat with 22 standard fields (indices 0..=19 after `) `).
        let make_stat = |state: &str, num_threads: &str| {
            format!("73 (worker (1)) {state} 72 73 72 0 -1 4194304 0 0 0 0 0 0 0 0 20 0 {num_threads} 0 12345 0 0")
        };

        // Live sleeping process: live Process, not a dead zombie.
        let running = make_stat("S", "1");
        assert_eq!(
            parse_linux_stat_process(73, &running),
            Some(Process { pid: 73, parent: 72, group: 73, started: 12345 })
        );
        assert_eq!(parse_linux_stat_is_dead_zombie(&running), Some(false));

        // Single-threaded zombie: dead (None process, Some(true) zombie).
        let dead_zombie = make_stat("Z", "1");
        assert_eq!(parse_linux_stat_process(73, &dead_zombie), None);
        assert_eq!(parse_linux_stat_is_dead_zombie(&dead_zombie), Some(true));

        // Zombie leader with a live sibling thread (num_threads = 2): MUST remain live!
        let live_thread_group = make_stat("Z", "2");
        assert_eq!(
            parse_linux_stat_process(73, &live_thread_group),
            Some(Process { pid: 73, parent: 72, group: 73, started: 12345 }),
            "zombie leader with live sibling thread must not be dropped as dead"
        );
        assert_eq!(
            parse_linux_stat_is_dead_zombie(&live_thread_group),
            Some(false),
            "zombie leader with live sibling thread must not be counted as a dead zombie"
        );

        // Zombie leader with zero or unavailable thread count: fail closed (None from both) so
        // session scan retains PID as unreadable and never confirms cleanup.
        let zero_threads = make_stat("Z", "0");
        assert_eq!(parse_linux_stat_process(73, &zero_threads), None);
        assert_eq!(parse_linux_stat_is_dead_zombie(&zero_threads), None);

        let truncated = "73 (worker) Z 72 73 72";
        assert_eq!(parse_linux_stat_process(73, truncated), None);
        assert_eq!(parse_linux_stat_is_dead_zombie(truncated), None);
    }

    #[test]
    fn session_lookup_handles_zero_without_reading_stale_errno() {
        // Linux returns 0 from getsid() for kernel threads (e.g. PID 2 kthreadd) and processes
        // whose session leader is outside the visible PID namespace. Zero is a valid return,
        // never a syscall error, and must not read stale errno.
        assert_eq!(
            classify_getsid_result(2, 0, || std::io::Error::from_raw_os_error(0)),
            Ok(None),
            "getsid returning 0 with stale errno 0 must be outside any Stack session"
        );
        assert_eq!(
            classify_getsid_result(2, 0, || std::io::Error::from_raw_os_error(libc::EPERM)),
            Ok(None),
            "getsid returning 0 must not inspect stale errno"
        );
        assert_eq!(
            classify_getsid_result(42, 42, || panic!("positive getsid must not read errno")),
            Ok(Some(42))
        );
        assert_eq!(
            classify_getsid_result(42, -1, || std::io::Error::from_raw_os_error(libc::ESRCH)),
            Ok(None)
        );
        let err = classify_getsid_result(42, -1, || std::io::Error::from_raw_os_error(libc::EPERM)).unwrap_err();
        assert!(err.contains("cannot read session of process 42"), "{err}");
    }

    #[test]
    fn scan_session_with_propagates_unknown_sid_and_liveness_while_keeping_visible_members() {
        let visible = Process { pid: 201, parent: 100, group: 201, started: 10 };
        let scan = scan_session_with(
            100,
            999,
            vec![201, 202, 203, 204],
            None,
            || false,
            |pid| match pid {
                201 | 203 | 204 => Ok(Some(100)),
                202 => Err("cannot read session of process 202 (EPERM)".into()),
                _ => Ok(None),
            },
            |pid| (pid == 201).then(|| visible.clone()),
            |pid| (pid == 204).then_some(true),
            |pid| match pid {
                203 => Liveness::Unknown("EIO".into()),
                _ => Liveness::Gone,
            },
        )
        .unwrap();
        assert_eq!(scan.members, vec![visible.clone()], "visible bound members must still be returned");
        assert!(scan.incomplete.is_some(), "unknown SID / unknown liveness must mark scan incomplete");
        assert_eq!(scan.unreadable_pids, vec![203], "unreadable non-zombie member must be recorded");

        // Initial visibility restriction (e.g. hidepid=2) keeps returning visible members so
        // callers can still signal what is bound while preventing confirmation.
        let restricted = scan_session_with(
            100,
            999,
            vec![201],
            Some("/proc is mounted with visibility restriction (hidepid=2)".into()),
            || false,
            |_| Ok(Some(100)),
            |_| Some(visible.clone()),
            |_| Some(false),
            |_| Liveness::Running,
        )
        .unwrap();
        assert_eq!(restricted.members, vec![visible]);
        assert!(restricted.incomplete.as_deref().is_some_and(|r| r.contains("hidepid=2")));

        // Deadline expiry aborts enumeration with Err rather than returning an empty scan.
        let err = scan_session_with(
            100,
            999,
            vec![201],
            None,
            || true,
            |_| Ok(Some(100)),
            |_| None,
            |_| None,
            |_| Liveness::Gone,
        )
        .unwrap_err();
        assert!(err.contains("budget elapsed"), "{err}");
    }

    /// A child to describe: this test binary (not a platform binary, whose environment macOS
    /// hides) running [`sleeper`].
    fn child() -> std::process::Child {
        child_with(|_| {})
    }

    fn child_with(adjust: impl FnOnce(&mut std::process::Command)) -> std::process::Child {
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", "procinfo::tests::sleeper", "--ignored", "--test-threads", "1"])
            .env("STACK_PROCINFO_TEST", "yes")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        adjust(&mut command);
        command.spawn().unwrap()
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_environment_is_told_from_the_arguments() {
        // "/bin/x" and its NUL padded to 8 bytes.
        let parse = |argc: i32, args: &[u8]| {
            let mut buf = argc.to_ne_bytes().to_vec();
            buf.extend_from_slice(b"/bin/x\0\0");
            buf.extend_from_slice(args);
            buf.extend_from_slice(b"A=1\0B=2\0\0junk\0");
            imp::parse_procargs(&buf)
        };
        let env = Some(vec![b"A=1".to_vec(), b"B=2".to_vec()]);
        assert_eq!(parse(2, b"x\0y\0"), env);
        assert_eq!(parse(2, b"\0y\0"), env, "an empty argv[0]");
        assert_eq!(parse(3, b"\0\0\0"), env, "only empty arguments");
        // A variable passed as an argument is an argument.
        assert_eq!(parse(1, b"STACK_CHECKOUT_TOKEN=t\0"), env);
        // Padding that is not NULs is a layout this does not know.
        let mut odd = 1i32.to_ne_bytes().to_vec();
        odd.extend_from_slice(b"/bin/x\0zx\0A=1\0\0");
        assert_eq!(imp::parse_procargs(&odd), None);
    }

    #[test]
    fn a_child_started_now_has_a_start_time_now() {
        let now = || std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
        let before = now();
        // Its own marker: another test counts the children carrying the default one.
        let mut child = child_with(|c| {
            c.env("STACK_PROCINFO_TEST", "started");
        });
        let started = process(child.id()).and_then(|p| p.started_unix_ms());
        child.kill().unwrap();
        child.wait().unwrap();
        let started = started.expect("start time readable");
        // Linux rounds the boot time down to the second.
        assert!(started + 1500 >= before && started <= now(), "{started} vs {before}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_process_and_an_outside_observer_agree_on_its_start_tick() {
        let pid = std::process::id();
        let me = process(pid).unwrap();
        let observer = std::process::Command::new("cat").arg(format!("/proc/{pid}/stat")).output().unwrap();
        assert!(observer.status.success());
        let stat = String::from_utf8(observer.stdout).unwrap();
        assert_eq!(me.started, parse_linux_stat_process(pid, &stat).unwrap().started);
    }

    #[test]
    fn the_ancestor_chain_starts_at_the_parent_and_names_match_comm_or_argv0() {
        let chain = ancestors();
        let parent = chain.first().expect("the parent is readable");
        assert_eq!(parent.pid, std::os::unix::process::parent_id());
        assert!(!parent.comm.is_empty() && parent.named(&parent.comm));
        let me = named(std::process::id()).unwrap();
        assert_eq!(me.parent, parent.pid);
        let p = Named { pid: 2, parent: 1, comm: "node".into(), argv0: Some("claude".into()) };
        assert!(p.named("claude") && p.named("node") && !p.named("clau"));
        let long = Named { comm: "a".repeat(COMM_LIMIT), argv0: None, ..p };
        assert!(long.named(&format!("{}-server", "a".repeat(COMM_LIMIT))));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn argv0_is_the_first_argument() {
        let mut buf = 2i32.to_ne_bytes().to_vec();
        buf.extend_from_slice(b"/bin/x\0\0claude\0y\0A=1\0\0");
        assert_eq!(imp::parse_argv0(&buf), Some(b"claude".to_vec()));
        let mut none = 0i32.to_ne_bytes().to_vec();
        none.extend_from_slice(b"/bin/x\0\0A=1\0\0");
        assert_eq!(imp::parse_argv0(&none), None);
    }

    #[test]
    #[ignore = "a long-running child for the other tests"]
    fn sleeper() {
        std::thread::sleep(std::time::Duration::from_secs(30));
    }

    #[test]
    fn a_live_environment_is_read_past_an_empty_argv0_and_never_from_arguments() {
        use std::os::unix::process::CommandExt;
        let mut child = child_with(|c| {
            c.arg0("").arg("STACK_PROCINFO_ARG=yes").env("STACK_PROCINFO_TEST", "argv0");
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while environ_has(child.id(), "STACK_PROCINFO_TEST", "argv0") != Some(true) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(environ_has(child.id(), "STACK_PROCINFO_TEST", "argv0"), Some(true));
        assert_ne!(environ_has(child.id(), "STACK_PROCINFO_ARG", "yes"), Some(true));
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn a_child_is_described_with_its_parent_group_and_environment() {
        let mut child = child();
        let found = process(child.id()).unwrap();
        assert_eq!(found.parent, std::process::id());
        assert_eq!(found.pid, child.id());
        assert!(found.started > 0);
        assert_eq!(process(child.id()), Some(found), "the same observation twice");
        // The environment is read once the child has exec'd; until then it is the parent's.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while environ_has(child.id(), "STACK_PROCINFO_TEST", "yes") != Some(true) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(environ_has(child.id(), "STACK_PROCINFO_TEST", "yes"), Some(true));
        assert_eq!(environ_has(child.id(), "STACK_PROCINFO_TEST", "no"), Some(false));
        assert_eq!(carrying("STACK_PROCINFO_TEST", "yes").iter().map(|p| p.pid).collect::<Vec<_>>(), [child.id()]);
        child.kill().unwrap();
        // Not yet reaped: a zombie is no process.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while process(child.id()).is_some() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(process(child.id()).is_none());
        child.wait().unwrap();
        assert!(environ_has(child.id(), "STACK_PROCINFO_TEST", "yes").is_none());
    }
}
