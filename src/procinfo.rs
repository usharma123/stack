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

    /// Whether the process `self` observed has given up its files, locks and ports: not yet while
    /// it is described, nor for a moment after on macOS (see [`imp::exiting`]).
    pub fn ended(&self) -> bool {
        match process(self.pid) {
            Some(now) => !now.same(self),
            None => !exiting(self.pid),
        }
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

/// Whether `pid`, which [`process`] does not describe, still gives up its files, locks and ports
/// (see [`imp::exiting`]). Which process it was cannot be told any more: only ever a reason to
/// wait, never to signal it.
pub fn exiting(pid: u32) -> bool {
    process(pid).is_none() && imp::exiting(pid)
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

/// Most ancestors [`ancestors`] walks.
const ANCESTOR_LIMIT: usize = 4096;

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
    imp::environ(pid).filter(|vars| !vars.is_empty()).map(|vars| vars.split(|b| *b == 0).any(|v| v == wanted.as_bytes()))
}

/// The value `pid`'s environment sets `key` to: `Some(None)` when it does not set it, `None`
/// when the environment cannot be read (see [`environ_has`]).
pub fn environ_value(pid: u32, key: &str) -> Option<Option<String>> {
    let prefix = format!("{key}=");
    imp::environ(pid)
        .filter(|vars| !vars.is_empty())
        .map(|vars| vars.split(|b| *b == 0).find_map(|v| v.strip_prefix(prefix.as_bytes()).map(|value| String::from_utf8_lossy(value).into_owned())))
}

/// What every variable Stack finds processes by starts with.
const OURS: &str = "STACK_";

/// Which run of a program a process is: its PID, the number the kernel gives no other process,
/// and the version it changes at each `fork` and `exec`. While it stays the same, so does the
/// environment the process was started with.
type Generation = (u32, u64, i32);

/// The generations that were read and name no variable of Stack's ([`OURS`]), or whose environment
/// the platform hides, all noted since `since`.
struct Unmarked {
    since: std::time::Instant,
    known: std::collections::HashSet<Generation>,
}

/// How long a search relies on what earlier ones read, so that no answer outlives the command it
/// was for by more than this in a process that serves many.
const UNMARKED_FOR: std::time::Duration = std::time::Duration::from_secs(5);

/// Every process whose environment sets `key` to `value` (see [`environ_has`]), other than this
/// one, each observed before and after its environment was read, so a process that replaced
/// another under its PID is never credited with what the other carried.
pub fn carrying(key: &str, value: &str) -> Vec<Process> {
    carrying_any(&[(key, value)])
}

/// [`carrying`] for several `(key, value)` pairs at once: every process whose environment sets
/// any of them, each environment read once.
///
/// Processes are listed anew each time. One is passed over unread only while it is the same
/// [`Generation`] as when a search read that nothing it shows, its arguments included, names a
/// variable of Stack's, or that the platform hides its environment. One that names any, that could
/// not be read, or whose generation the platform does not tell is read every time.
pub fn carrying_any(pairs: &[(&str, &str)]) -> Vec<Process> {
    static UNMARKED: std::sync::LazyLock<std::sync::Mutex<Unmarked>> = std::sync::LazyLock::new(|| std::sync::Mutex::new(Unmarked { since: std::time::Instant::now(), known: Default::default() }));
    let mut unmarked = UNMARKED.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if unmarked.since.elapsed() > UNMARKED_FOR {
        *unmarked = Unmarked { since: std::time::Instant::now(), known: Default::default() };
    }
    let ours = pairs.iter().all(|(key, _)| key.starts_with(OURS));
    let me = std::process::id();
    let wanted: Vec<String> = pairs.iter().map(|(key, value)| format!("{key}={value}")).collect();
    imp::readable_pids()
        .into_iter()
        .filter(|pid| *pid != me && *pid > 1)
        .filter_map(|pid| {
            let generation = imp::generation(pid);
            if ours && generation.is_some_and(|g| unmarked.known.contains(&g)) && unmarked.since.elapsed() <= UNMARKED_FOR {
                return None;
            }
            let before = process(pid)?;
            let (vars, named) = imp::environ_naming(pid, OURS.as_bytes())?;
            if !named {
                unmarked.known.extend(generation.filter(|_| imp::generation(pid) == generation));
            }
            let carries = vars.split(|b| *b == 0).any(|v| wanted.iter().any(|w| v == w.as_bytes()));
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
        #[cfg(target_os = "linux")]
        let dead = std::fs::read(format!("/proc/{pid}/stat")).ok().and_then(|stat| procfs::parse_linux_stat_is_dead_zombie(&String::from_utf8_lossy(&stat)));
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
        return Ok(None);
    }
    let err = last_error();
    if err.raw_os_error() == Some(libc::ESRCH) {
        Ok(None)
    } else {
        Err(format!("cannot read session of process {pid} ({err})"))
    }
}

/// The session `pid` is in, or `Ok(None)` when no process has `pid` (`ESRCH`) or the kernel reports
/// session 0 (e.g. a Linux kernel thread or process whose session leader is outside this PID
/// namespace). Any syscall error other than `ESRCH` (for example `EPERM` from a security module) is
/// returned as `Err`.
fn session_lookup(pid: u32) -> Result<Option<u32>, String> {
    let Some(raw) = libc::pid_t::try_from(pid).ok().filter(|p| *p > 0) else {
        return Ok(None);
    };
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
    /// Set whenever any process's session or metadata could not be read reliably during the scan;
    /// visible members are still returned.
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

#[cfg(target_os = "linux")]
mod linux_session;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod procfs;

/// Every live process seen in `session` (other than this one), bounded by `deadline` when given. A
/// zombie is no process. Returns `Err` when the process table cannot be read or does not match this
/// PID namespace, or `deadline` elapsed. When `/proc` matches this PID namespace but has visibility
/// restrictions (`hidepid`), directory iteration errors, or individual unreadable processes,
/// visible members are still returned with `incomplete` set.
pub fn in_session_before(session: u32, deadline: Option<std::time::Instant>) -> Result<SessionScan, String> {
    if deadline.is_some_and(|d| std::time::Instant::now() >= d) {
        return Err("cleanup budget elapsed before session enumeration".into());
    }
    let expired = || deadline.is_some_and(|d| std::time::Instant::now() >= d);
    #[cfg(target_os = "linux")]
    {
        linux_session::scan(session, expired)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let (pids, initial_incomplete) = imp::try_pids_verified()?;
        scan_session_with(
            session,
            std::process::id(),
            pids,
            initial_incomplete,
            expired,
            session_lookup,
            process,
            imp::zombie,
            liveness,
        )
    }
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
/// itself (`kill(pid, 0)`). Only `ESRCH`, or a zombie the kernel's own status shows, is
/// [`Liveness::Gone`]; any other failure is [`Liveness::Unknown`]. The status is read first, so a
/// zombie reaped meanwhile is never taken for a running process again. Unlike
/// [`crate::state::pid_alive`], which answers whether this process may signal it, a process of
/// another user counts as running.
pub fn liveness(pid: u32) -> Liveness {
    liveness_with(pid, imp::zombie)
}

fn liveness_with(pid: u32, zombie: impl FnOnce(u32) -> Option<bool>) -> Liveness {
    let Some(raw) = libc::pid_t::try_from(pid).ok().filter(|p| *p > 0) else {
        return Liveness::Gone;
    };
    if zombie(pid) == Some(true) {
        return Liveness::Gone;
    }
    if unsafe { libc::kill(raw, 0) } != 0 {
        let e = std::io::Error::last_os_error();
        match e.raw_os_error() {
            Some(libc::ESRCH) => return Liveness::Gone,
            Some(libc::EPERM) => {}
            _ => return Liveness::Unknown(format!("whether process {pid} runs cannot be told ({e})")),
        }
    }
    Liveness::Running
}

/// Whether PIDs on this platform are per namespace (Linux), so that one recorded by a process in
/// another namespace may name another process here.
pub const PID_NAMESPACES: bool = cfg!(target_os = "linux");

#[cfg(target_os = "macos")]
mod imp {
    use super::Process;
    use std::sync::{LazyLock, Mutex, PoisonError};

    pub fn pid_namespace() -> Option<u64> {
        None
    }

    /// `kern.bootsessionuuid`: set once per boot. (`kern.boottime` is not an identity: the
    /// kernel rewrites it whenever the clock is stepped, after a sleep for instance.)
    pub fn boot_id() -> Option<String> {
        let mut buf = [0u8; 64];
        let mut size = buf.len();
        let rc = unsafe { libc::sysctlbyname(c"kern.bootsessionuuid".as_ptr(), buf.as_mut_ptr().cast(), &mut size, std::ptr::null_mut(), 0) };
        if rc != 0 {
            return None;
        }
        let id = std::str::from_utf8(&buf[..size.min(buf.len())]).ok()?.trim_end_matches('\0').trim();
        (!id.is_empty()).then(|| id.to_string())
    }

    pub fn try_pids_verified() -> Result<(Vec<u32>, Option<String>), String> {
        list(PROC_ALL_PIDS, 0)
    }

    /// The processes whose environment this one may read: all of them for root, otherwise those
    /// with its own effective user, which is what the kernel compares for both.
    pub fn readable_pids() -> Vec<u32> {
        let user = unsafe { libc::geteuid() };
        list(if user == 0 { PROC_ALL_PIDS } else { PROC_UID_ONLY }, user).map(|(pids, _)| pids).unwrap_or_default()
    }

    const PROC_ALL_PIDS: u32 = 1;
    const PROC_UID_ONLY: u32 = 4;

    /// The PIDs `proc_listpids` returns for `kind` and its argument `id`.
    fn list(kind: u32, id: u32) -> Result<(Vec<u32>, Option<String>), String> {
        const PID: usize = std::mem::size_of::<libc::pid_t>();
        unsafe {
            let size = libc::proc_listpids(kind, id, std::ptr::null_mut(), 0);
            if size <= 0 {
                return Err(format!("proc_listpids failed ({})", std::io::Error::last_os_error()));
            }
            let mut cap = size as usize / PID * 2 + 64;
            for _ in 0..2 {
                let mut pids = vec![0 as libc::pid_t; cap];
                let n = libc::proc_listpids(kind, id, pids.as_mut_ptr().cast(), (pids.len() * PID) as libc::c_int);
                if n <= 0 {
                    return Err(format!("proc_listpids failed ({})", std::io::Error::last_os_error()));
                }
                let n = n as usize / PID;
                if n < pids.len() {
                    pids.truncate(n);
                    return Ok((pids.into_iter().filter_map(|p| u32::try_from(p).ok()).collect(), None));
                }
                cap = cap.saturating_mul(4);
            }
            Err("proc_listpids result was truncated".into())
        }
    }

    pub fn pids() -> Vec<u32> {
        try_pids_verified().map(|(pids, _)| pids).unwrap_or_default()
    }

    fn bsdinfo(pid: u32) -> Option<libc::proc_bsdinfo> {
        let pid = libc::c_int::try_from(pid).ok()?;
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

    /// Whether `pid` is a zombie, when its status can be read: from `sysctl(KERN_PROC_PID)`, which
    /// still describes a zombie (`proc_pidinfo` answers `ESRCH` for one). Its two fields are read
    /// where the SDK puts them on every 64-bit macOS (`kp_proc.p_stat` at 36, `kp_proc.p_pid` at
    /// 40, of 648 bytes); the PID read back must be `pid`, or nothing is concluded.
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

    /// Whether `pid`, which [`process`] does not describe, still gives up its files, locks and
    /// ports: it is not a zombie yet, and this process may signal it. A process of another user
    /// is not described either; it never counts.
    pub fn exiting(pid: u32) -> bool {
        zombie(pid) != Some(true) && crate::state::pid_alive(pid)
    }

    /// `pid`'s generation, from `PROC_PIDUNIQIDENTIFIERINFO`: a UUID, then its number at 16 and
    /// its version at 32, of 56 bytes.
    pub fn generation(pid: u32) -> Option<super::Generation> {
        const PROC_PIDUNIQIDENTIFIERINFO: libc::c_int = 17;
        let mut info = [0u64; 7];
        let size = std::mem::size_of_val(&info) as libc::c_int;
        let n = unsafe { libc::proc_pidinfo(libc::c_int::try_from(pid).ok()?, PROC_PIDUNIQIDENTIFIERINFO, 0, info.as_mut_ptr().cast(), size) };
        (n == size).then_some((pid, info[2], info[4] as i32))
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

    /// `pid`'s environment, NUL-separated: empty only when macOS hides it; `None` when it
    /// cannot be read, holds no entry or its layout is unknown.
    pub fn environ(pid: u32) -> Option<Vec<u8>> {
        procargs(pid, |buf| parse_procargs(buf).map(<[u8]>::to_vec))
    }

    /// [`environ`], and whether `name` is anywhere in what macOS shows of `pid`, its arguments
    /// included: they are in the process's own memory, and which of them an entry is read as
    /// depends on what it wrote there.
    pub fn environ_naming(pid: u32, name: &[u8]) -> Option<(Vec<u8>, bool)> {
        procargs(pid, |buf| {
            let named = buf.windows(name.len()).any(|w| w == name);
            Some((parse_procargs(buf)?.to_vec(), named))
        })
    }

    pub fn argv0(pid: u32) -> Option<Vec<u8>> {
        procargs(pid, parse_argv0)
    }

    /// `parse` of `KERN_PROCARGS2`: argc, the executable path, padding, the arguments, then the
    /// environment, each NUL-terminated.
    fn procargs<T>(pid: u32, parse: impl FnOnce(&[u8]) -> Option<T>) -> Option<T> {
        static BUFFER: LazyLock<Mutex<Vec<u8>>> = LazyLock::new(|| Mutex::new(vec![0; unsafe { libc::sysconf(libc::_SC_ARG_MAX) }.max(0) as usize]));
        let pid = libc::c_int::try_from(pid).ok()?;
        let mut buf = BUFFER.lock().unwrap_or_else(PoisonError::into_inner);
        let mut size = buf.len();
        let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
        unsafe {
            if libc::sysctl(mib.as_mut_ptr(), 3, buf.as_mut_ptr().cast(), &mut size, std::ptr::null_mut(), 0) != 0 {
                return None;
            }
        }
        parse(buf.get(..size)?)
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
    pub(super) fn parse_procargs(buf: &[u8]) -> Option<&[u8]> {
        let (argc, rest, mut at) = arguments(buf)?;
        for _ in 0..argc {
            at += rest.get(at..)?.iter().position(|b| *b == 0)? + 1;
        }
        let vars = rest.get(at..)?;
        let end = vars.windows(2).position(|w| w == [0, 0]).unwrap_or(vars.len());
        (vars.first() != Some(&0)).then_some(&vars[..end])
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use super::Process;

    pub fn pid_namespace() -> Option<u64> {
        super::procfs::parse_namespace(std::fs::read_link("/proc/self/ns/pid").ok()?.to_str()?)
    }

    pub fn boot_id() -> Option<String> {
        let id = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
        Some(id.trim().to_string()).filter(|i| !i.is_empty())
    }

    /// Verify that `/proc` belongs to this exact PID namespace.
    fn verify_proc_namespace() -> Result<(), String> {
        let stat = std::fs::read_to_string("/proc/self/stat").map_err(|e| format!("cannot read /proc/self/stat ({e})"))?;
        let status = std::fs::read_to_string("/proc/self/status").map_err(|e| format!("cannot read /proc/self/status ({e})"))?;
        super::procfs::verify_proc_namespace_fields(&stat, &status, std::process::id(), pid_namespace().is_some())
    }

    /// Group observers only need the verified listing. A session sweep instead
    /// retains the same view through each member's identity and liveness reads.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn try_pids_verified() -> Result<(Vec<u32>, Option<String>), String> {
        super::linux_session::View::open()?.verified_pids(|| false)
    }

    /// Every PID: whether an environment may be read is only told by opening it.
    pub fn readable_pids() -> Vec<u32> {
        pids()
    }

    /// Best-effort PID listing for callers outside session-cleanup confirmation (group and
    /// environment searches).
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
        let path = if pid == std::process::id() {
            format!("/proc/self/task/{pid}/stat")
        } else {
            format!("/proc/{pid}/stat")
        };
        let stat = std::fs::read(path).ok()?;
        super::procfs::parse_linux_stat_process(pid, &String::from_utf8_lossy(&stat))
    }

    /// Whether `pid` is a fully dead zombie thread group (state `Z`/`X` with a single thread
    /// remaining), from its `/proc` status, provided `/proc` matches this exact PID namespace; a
    /// zombie leader with live sibling threads (`num_threads > 1`) is still live.
    pub fn zombie(pid: u32) -> Option<bool> {
        if verify_proc_namespace().is_err() {
            return None;
        }
        let stat = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
        super::procfs::parse_linux_stat_is_dead_zombie(&String::from_utf8_lossy(&stat))
    }

    /// Never: a process is described until it is a zombie, which holds nothing.
    pub fn exiting(_pid: u32) -> bool {
        false
    }

    /// Never told: a start time stays the same through `exec`, and nothing else in `/proc` is
    /// sure to change.
    pub fn generation(_pid: u32) -> Option<super::Generation> {
        None
    }

    /// `pid`'s environment, NUL-separated: empty when it holds no entry, `None` when it cannot be
    /// read.
    pub fn environ(pid: u32) -> Option<Vec<u8>> {
        let vars = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
        Some(if vars.iter().all(|b| *b == 0) { Vec::new() } else { vars })
    }

    /// [`environ`], as if it named `name`: no generation is told, so none is to be remembered.
    pub fn environ_naming(pid: u32, _name: &[u8]) -> Option<(Vec<u8>, bool)> {
        environ(pid).map(|vars| (vars, true))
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
        let hz = u64::try_from(unsafe { libc::sysconf(libc::_SC_CLK_TCK) }).ok().filter(|h| *h > 0)?;
        Some(boot * 1000 + started * 1000 / hz)
    }
}

#[cfg(test)]
mod tests {
    use super::procfs::*;
    use super::*;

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

    /// Each child is killed, and reaped by another thread or, once it counts as ended, here.
    #[test]
    fn a_process_ends_once_it_can_be_reaped_and_never_runs_again() {
        for round in 0..200 {
            let mut child = std::process::Command::new("sleep").arg("30").spawn().unwrap();
            let seen = process(child.id()).unwrap();
            assert!(!seen.ended() && liveness(seen.pid) == Liveness::Running);
            child.kill().unwrap();
            let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
            if round % 2 == 0 {
                let mut ended = seen.ended();
                while !ended && std::time::Instant::now() < until {
                    ended = seen.ended();
                }
                let reaped = child.try_wait().unwrap().is_some();
                child.wait().unwrap();
                assert!(ended && reaped, "round {round}: ended {ended}, can be reaped {reaped}");
                continue;
            }
            let reaper = std::thread::spawn(move || child.wait().unwrap());
            let (mut ended, mut gone, mut again) = (false, false, false);
            while (!reaper.is_finished() || !ended) && std::time::Instant::now() < until {
                let now = (seen.ended(), liveness(seen.pid) == Liveness::Gone);
                again |= ended && !now.0 || gone && !now.1;
                (ended, gone) = now;
            }
            reaper.join().unwrap();
            assert!(ended && !again, "round {round}: ended {ended}, again {again}");
        }
    }

    /// PID 1 is another user's, unless the tests run as root.
    #[test]
    fn a_pid_another_user_has_now_means_the_process_observed_ended() {
        if unsafe { libc::geteuid() } != 0 {
            assert!(Process { pid: 1, parent: 0, group: 0, started: u64::MAX }.ended());
        }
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
        assert!(verify_proc_namespace_fields("42 (stack) R 1", "Name:\tstack\nNSpid:\t42\n", 42, true).is_ok());
        assert!(verify_proc_namespace_fields("100 (stack) R 1", "Name:\tstack\nNSpid:\t100\t42\n", 42, true).is_err());
        let err = verify_proc_namespace_fields("42 (stack) R 1", "Name:\tstack\nNSpid:\t42\t42\n", 42, true).unwrap_err();
        assert!(err.contains("NSpid"), "{err}");
        assert!(verify_proc_namespace_fields("42 (stack) R 1", "Name:\tstack\nPid:\t42\n", 42, true).is_err());
        assert!(verify_proc_namespace_fields("42 (stack) R 1", "Name:\tstack\nPid:\t42\n", 42, false).is_ok());

        assert!(verify_proc_mountinfo("25 1 0:21 / /proc rw,nosuid,nodev - proc proc rw\n", Some(25)).is_ok());
        assert!(verify_proc_mountinfo("25 1 0:21 / /proc rw,nosuid,nodev - proc proc rw\n", None).is_ok());
        assert!(verify_proc_mountinfo("25 1 0:21 / /proc rw - proc proc rw,hidepid=0\n", Some(25)).is_ok());
        assert!(verify_proc_mountinfo("25 1 0:21 / /proc rw - proc proc rw,hidepid=off\n", Some(25)).is_ok());
        for opt in ["hidepid=1", "hidepid=2", "hidepid=4", "hidepid=invisible", "hidepid=noaccess", "hidepid=ptraceable"] {
            let line = format!("25 1 0:21 / /proc rw - proc proc rw,{opt}\n");
            let err = verify_proc_mountinfo(&line, Some(25)).unwrap_err();
            assert!(err.contains("hidepid"), "{opt}: {err}");
        }
        let out_of_order_stacked = "25 40 0:22 / /proc rw - proc proc rw,hidepid=2\n40 1 0:21 / /proc rw - proc proc rw\n";
        let err = verify_proc_mountinfo(out_of_order_stacked, Some(25)).unwrap_err();
        assert!(err.contains("hidepid=2"), "{err}");
        assert!(
            verify_proc_mountinfo(out_of_order_stacked, None).is_err(),
            "ambiguous stacked /proc without opened mount id must fail closed"
        );
        assert!(verify_proc_mountinfo(out_of_order_stacked, Some(40)).is_ok());
        assert!(verify_proc_mountinfo("25 1 0:21 / /proc rw - proc proc rw\n", Some(99)).is_err());
        assert!(verify_proc_mountinfo("25 1 0:21 /sub /proc rw - proc proc rw\n", Some(25)).is_err());
        assert!(verify_proc_mountinfo("25 1 0:21 / /sys rw - sysfs sysfs rw\n", None).is_err());
        assert_eq!(parse_fdinfo_mnt_id("pos:\t0\nflags:\t02100000\nmnt_id:\t25\nino:\t1\n"), Some(25));
        assert_eq!(parse_fdinfo_mnt_id("pos:\t0\nflags:\t02100000\n"), None);
    }

    #[test]
    fn linux_stat_zombie_requires_single_thread_and_fails_closed_when_count_unavailable() {
        let make_stat = |state: &str, num_threads: &str| {
            format!("73 (worker (1)) {state} 72 73 72 0 -1 4194304 0 0 0 0 0 0 0 0 20 0 {num_threads} 0 12345 0 0")
        };

        let running = make_stat("S", "1");
        assert_eq!(
            parse_linux_stat_process(73, &running),
            Some(Process { pid: 73, parent: 72, group: 73, started: 12345 })
        );
        assert_eq!(parse_linux_stat_is_dead_zombie(&running), Some(false));

        let dead_zombie = make_stat("Z", "1");
        assert_eq!(parse_linux_stat_process(73, &dead_zombie), None);
        assert_eq!(parse_linux_stat_is_dead_zombie(&dead_zombie), Some(true));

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

        let zero_threads = make_stat("Z", "0");
        assert_eq!(parse_linux_stat_process(73, &zero_threads), None);
        assert_eq!(parse_linux_stat_is_dead_zombie(&zero_threads), None);

        let truncated = "73 (worker) Z 72 73 72";
        assert_eq!(parse_linux_stat_process(73, truncated), None);
        assert_eq!(parse_linux_stat_is_dead_zombie(truncated), None);
    }

    #[test]
    fn session_lookup_handles_zero_without_reading_stale_errno() {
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
        let parse = |argc: i32, args: &[u8]| {
            let mut buf = argc.to_ne_bytes().to_vec();
            buf.extend_from_slice(b"/bin/x\0\0");
            buf.extend_from_slice(args);
            buf.extend_from_slice(b"A=1\0B=2\0\0junk\0");
            imp::parse_procargs(&buf).map(<[u8]>::to_vec)
        };
        let env = Some(b"A=1\0B=2".to_vec());
        assert_eq!(parse(2, b"x\0y\0"), env);
        assert_eq!(parse(2, b"\0y\0"), env, "an empty argv[0]");
        assert_eq!(parse(3, b"\0\0\0"), env, "only empty arguments");
        assert_eq!(parse(1, b"STACK_CHECKOUT_TOKEN=t\0"), env);
        let mut odd = 1i32.to_ne_bytes().to_vec();
        odd.extend_from_slice(b"/bin/x\0zx\0A=1\0\0");
        assert_eq!(imp::parse_procargs(&odd), None);
    }

    #[test]
    fn a_child_started_now_has_a_start_time_now() {
        let now = || std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
        let before = now();
        let mut child = child_with(|c| {
            c.env("STACK_PROCINFO_TEST", "started");
        });
        let started = process(child.id()).and_then(|p| p.started_unix_ms());
        child.kill().unwrap();
        child.wait().unwrap();
        let started = started.expect("start time readable");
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

    /// Linux cuts a command name to 15 bytes, here in the middle of its last character.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_process_whose_name_is_cut_in_a_character_is_described() {
        use std::os::unix::process::CommandExt;
        let dir = tempfile::tempdir().unwrap();
        let named = dir.path().join("stack-worker-0é");
        std::os::unix::fs::symlink("/bin/sleep", &named).unwrap();
        let mut child = std::process::Command::new(&named).arg("30").arg0("sleep").spawn().unwrap();
        let pid = child.id();
        let comm = std::fs::read(format!("/proc/{pid}/comm")).unwrap();
        let seen = (process(pid).is_some(), imp::zombie(pid), crate::state::pid_alive(pid));
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(String::from_utf8(comm).is_err(), "its name was not cut in a character");
        assert_eq!(seen, (true, Some(false), true));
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

    /// [`carrying_any`] finds what a plain reading of every environment on the machine finds, also
    /// when it searched before, and never a process that only names a pair in its arguments.
    #[test]
    fn a_search_finds_what_reading_every_environment_finds() {
        let (token, mark) = (format!("token-{}", std::process::id()), format!("mark-{}", std::process::id()));
        let pairs = [("STACK_SEARCH_TOKEN", token.as_str()), ("STACK_SEARCH_MARK", mark.as_str())];
        let sets: [&[usize]; 4] = [&[0], &[1], &[0, 1], &[]];
        let mut children: Vec<_> = sets.iter().map(|set| child_with(|c| { c.env("STACK_PROCINFO_TEST", "search").envs(set.iter().map(|i| pairs[*i])); })).collect();
        children.push(child_with(|c| { c.env("STACK_PROCINFO_TEST", "search").arg(format!("STACK_SEARCH_TOKEN={token}")); }));
        children.push(child_with(|c| { c.env("STACK_PROCINFO_TEST", "search").env("STACK_SEARCH_TOKEN", format!("{token}-longer")); }));
        children.push(child_with(|c| { c.env_clear(); }));
        let started = |c: &std::process::Child| imp::argv0(c.id()).is_some_and(|a| a == std::env::current_exe().unwrap().as_os_str().as_encoded_bytes()) && environ_has(c.id(), "STACK_PROCINFO_TEST", "search") != Some(false);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !children.iter().all(started) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let sorted = |mut pids: Vec<u32>| {
            pids.sort_unstable();
            pids
        };
        let search = |pairs: &[(&str, &str)]| sorted(carrying_any(pairs).iter().map(|p| p.pid).collect());
        let one: Vec<_> = pairs.iter().map(|pair| search(&[*pair])).collect();
        let both = [search(&pairs), search(&pairs)];
        let plain = sorted(imp::pids().into_iter().filter(|pid| pairs.iter().any(|(k, v)| environ_has(*pid, k, v) == Some(true))).collect());
        for child in &mut children {
            child.kill().unwrap();
            child.wait().unwrap();
        }
        let expected = |of: &[usize]| sorted(of.iter().map(|n| children[*n].id()).collect());
        assert_eq!(plain, expected(&[0, 1, 2]));
        assert_eq!(both, [plain.clone(), plain]);
        assert_eq!(one, [expected(&[0, 2]), expected(&[1, 2])]);
    }

    #[test]
    fn a_child_is_described_with_its_parent_group_and_environment() {
        let mut child = child();
        let found = process(child.id()).unwrap();
        assert_eq!(found.parent, std::process::id());
        assert_eq!(found.pid, child.id());
        assert!(found.started > 0);
        assert_eq!(process(child.id()), Some(found), "the same observation twice");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while environ_has(child.id(), "STACK_PROCINFO_TEST", "yes") != Some(true) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(environ_has(child.id(), "STACK_PROCINFO_TEST", "yes"), Some(true));
        assert_eq!(environ_has(child.id(), "STACK_PROCINFO_TEST", "no"), Some(false));
        assert_eq!(carrying("STACK_PROCINFO_TEST", "yes").iter().map(|p| p.pid).collect::<Vec<_>>(), [child.id()]);
        child.kill().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while process(child.id()).is_some() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(process(child.id()).is_none());
        child.wait().unwrap();
        assert!(environ_has(child.id(), "STACK_PROCINFO_TEST", "yes").is_none());
    }
}
