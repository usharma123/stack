//! One open procfs root per session scan. Reopening even a single path by name (including
//! the zombie check inside the liveness fallback) could silently switch PID namespaces.

use super::{liveness_with, parse_linux_stat_is_dead_zombie, parse_linux_stat_process, scan_session_with, session_lookup, SessionScan};
use rustix::fs::{self, Dir, Mode, OFlags};
use std::io;
use std::os::fd::AsRawFd;

pub(super) fn scan(session: u32, expired: impl FnMut() -> bool) -> Result<SessionScan, String> {
    View::open()?.scan(session, expired)
}

pub(super) struct View(Dir);

impl View {
    pub(super) fn open() -> Result<Self, String> {
        let dir = fs::open("/proc", OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC, Mode::empty())
            .and_then(Dir::new)
            .map_err(|e| format!("cannot open /proc ({e})"))?;
        if dir.statfs().map_err(|e| format!("cannot identify /proc ({e})"))?.f_type != fs::PROC_SUPER_MAGIC {
            return Err("/proc is not procfs".into());
        }
        Ok(Self(dir))
    }

    fn read(&self, name: &str) -> io::Result<String> {
        let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
        let fd = fs::openat(self.0.fd()?, name, flags, Mode::empty())?;
        io::read_to_string(std::fs::File::from(fd))
    }

    fn verify_namespace(&self) -> Result<(), String> {
        let stat = self.read("self/stat").map_err(|e| format!("cannot read /proc/self/stat ({e})"))?;
        let status = self.read("self/status").map_err(|e| format!("cannot read /proc/self/status ({e})"))?;
        let root = self.0.fd().map_err(|e| format!("cannot inspect /proc ({e})"))?;
        let has_pid_ns = fs::readlinkat(root, "self/ns/pid", Vec::new()) != Err(rustix::io::Errno::NOENT);
        super::verify_proc_namespace_fields(&stat, &status, std::process::id(), has_pid_ns)
    }

    fn verify_mount(&self) -> Result<(), String> {
        let root = self.0.fd().map_err(|e| format!("cannot inspect /proc ({e})"))?;
        let info = self.read(&format!("self/fdinfo/{}", root.as_raw_fd()));
        let id = info.ok().and_then(|info| super::parse_fdinfo_mnt_id(&info));
        let mounts = self.read("self/mountinfo").map_err(|e| format!("cannot read /proc/self/mountinfo ({e})"))?;
        super::verify_proc_mountinfo(&mounts, id)
    }

    fn zombie(&self, pid: u32) -> Option<bool> {
        parse_linux_stat_is_dead_zombie(&self.read(&format!("{pid}/stat")).ok()?)
    }

    pub(super) fn verified_pids(&mut self, mut expired: impl FnMut() -> bool) -> Result<(Vec<u32>, Option<String>), String> {
        self.verify_namespace()?;
        // Preserve visible members on a restricted mount or partial directory read. Only
        // an enumeration with no observation gaps can confirm that a session is empty.
        let mut incomplete = self.verify_mount().err();
        let mut pids = Vec::new();
        for entry in &mut self.0 {
            if expired() {
                return Err("cleanup budget elapsed during session enumeration".into());
            }
            match entry {
                Ok(entry) => {
                    if let Some(pid) = entry.file_name().to_str().ok().and_then(|s| s.parse().ok()) {
                        pids.push(pid);
                    }
                }
                Err(e) => {
                    incomplete.get_or_insert_with(|| format!("cannot finish reading /proc ({e})"));
                    break;
                }
            }
        }
        Ok((pids, incomplete))
    }

    fn scan(mut self, session: u32, mut expired: impl FnMut() -> bool) -> Result<SessionScan, String> {
        let (pids, incomplete) = self.verified_pids(&mut expired)?;
        scan_session_with(
            session,
            std::process::id(),
            pids,
            incomplete,
            expired,
            session_lookup,
            |pid| parse_linux_stat_process(pid, &self.read(&format!("{pid}/stat")).ok()?),
            |pid| self.zombie(pid),
            |pid| liveness_with(pid, |pid| self.zombie(pid)),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{create_dir, create_dir_all, rename, write, File};
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command, Stdio};

    // An actual session leader for getsid and signal-zero checks. It exits on stdin EOF.
    struct Leader(Child);

    impl Leader {
        fn start() -> Self {
            let mut command = Command::new("cat");
            command.stdin(Stdio::piped()).stdout(Stdio::null());
            // SAFETY: setsid is async-signal-safe.
            unsafe {
                command.pre_exec(|| if libc::setsid() < 0 { Err(io::Error::last_os_error()) } else { Ok(()) });
            }
            Self(command.spawn().unwrap())
        }
    }

    impl Drop for Leader {
        fn drop(&mut self) {
            drop(self.0.stdin.take());
            let _ = self.0.wait();
        }
    }

    #[test]
    fn live_procfs_finds_a_session_leader_and_checks_the_listing_budget() {
        let leader = Leader::start();
        let pid = leader.0.id();
        let (pids, _) = crate::procinfo::imp::try_pids_verified().unwrap();
        assert!(pids.contains(&pid), "verified listing missed our live leader");
        let scan = scan(pid, || false).unwrap();
        assert_eq!(scan.members, vec![crate::procinfo::process(pid).unwrap()]);
        assert!(scan.unreadable_pids.is_empty());
        let expired = super::scan(pid, || true).unwrap_err();
        assert!(expired.contains("budget elapsed"), "{expired}");
    }

    /// Replace the path before *any* reads. Real getsid still binds the process. Every
    /// piece of procfs evidence must come from our old directory, even the zombie fallback.
    #[test]
    fn replacing_the_root_cannot_change_the_mount_listing_or_metadata() {
        let leader = Leader::start();
        let pid = leader.0.id();
        let me = std::process::id();
        for state in ["S", "Z", "unreadable"] {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path().join("proc");
            create_dir_all(root.join("self/fdinfo")).unwrap();
            let dir = Dir::new(File::open(&root).unwrap()).unwrap();
            let fd = dir.fd().unwrap().as_raw_fd();
            write(root.join("self/stat"), format!("{me} (test) R 1")).unwrap();
            write(root.join("self/status"), format!("NSpid:\t{me}\n")).unwrap();
            write(root.join(format!("self/fdinfo/{fd}")), "mnt_id:\t25\n").unwrap();
            write(
                root.join("self/mountinfo"),
                "25 40 0:22 / /proc rw - proc proc rw,hidepid=2\n40 1 0:21 / /proc rw - proc proc rw\n",
            )
            .unwrap();
            create_dir(root.join(pid.to_string())).unwrap();
            if state != "unreadable" {
                let stat = format!("{pid} (worker) {state} {me} {pid} {pid} 0 -1 4194304 0 0 0 0 0 0 0 0 20 0 1 0 12345 0 0");
                write(root.join(format!("{pid}/stat")), stat).unwrap();
            }
            rename(&root, tmp.path().join("old")).unwrap();
            create_dir(&root).unwrap();
            let scan = View(dir).scan(pid, || false).unwrap();
            assert!(scan.incomplete.as_deref().is_some_and(|why| why.contains("hidepid=2")), "{scan:?}");
            if state == "S" {
                assert_eq!(scan.members, vec![crate::procinfo::Process { pid, parent: me, group: pid, started: 12345 }]);
            } else {
                assert!(scan.members.is_empty(), "{scan:?}");
            }
            let unreadable = if state == "unreadable" { vec![pid] } else { Vec::new() };
            assert_eq!(scan.unreadable_pids, unreadable);
        }
    }
}
