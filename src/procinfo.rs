//! What can be learned about the processes of this user without privileges.

/// One observation of a process. `started` tells it from a later one with the same number.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Process {
    pub pid: u32,
    pub group: u32,
    pub started: u64,
}

impl Process {
    /// Whether the process observed is still running.
    pub fn alive(&self) -> bool {
        process(self.pid).is_some_and(|now| now.started == self.started)
    }

    /// Send `signal` to the process observed, never to another that took its number.
    pub fn signal(&self, signal: i32) {
        if self.alive() {
            unsafe { libc::kill(self.pid as i32, signal) };
        }
    }

    pub fn session(&self) -> u32 {
        unsafe { libc::getsid(self.pid as i32) }.max(0) as u32
    }

    /// Whether its environment, as it was when it started, holds the entry `var` (`KEY=value`).
    /// macOS hides the environment of its own programs, such as `/bin/sh`: those answer no.
    pub fn carries(&self, var: &str) -> bool {
        imp::environ(self.pid).is_some_and(|vars| vars.split(|b| *b == 0).any(|v| v == var.as_bytes()))
    }
}

/// The process `pid` now. One that exited and was not yet reaped is no process.
pub fn process(pid: u32) -> Option<Process> {
    imp::process(pid)
}

/// Every process of this user but this one.
pub fn all() -> Vec<Process> {
    imp::pids().into_iter().filter(|pid| *pid > 1 && *pid != std::process::id()).filter_map(process).collect()
}

/// This boot of the machine. A process recorded in another boot names nothing that runs now.
pub fn boot() -> String {
    imp::boot().expect("the kernel names its boot")
}

#[cfg(target_os = "macos")]
mod imp {
    use super::Process;

    pub fn boot() -> Option<String> {
        let mut buf = [0u8; 64];
        let mut size = buf.len();
        let rc = unsafe {
            libc::sysctlbyname(
                c"kern.bootsessionuuid".as_ptr(),
                buf.as_mut_ptr().cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        (rc == 0).then(|| String::from_utf8_lossy(&buf[..size]).trim_end_matches('\0').to_string())
    }

    pub fn pids() -> Vec<u32> {
        const PROC_UID_ONLY: u32 = 4;
        let list = |buf: &mut [u32]| {
            unsafe {
                libc::proc_listpids(
                    PROC_UID_ONLY,
                    libc::geteuid(),
                    buf.as_mut_ptr().cast(),
                    std::mem::size_of_val(buf) as i32,
                )
            }
            .max(0) as usize
                / 4
        };
        let mut pids = vec![0; list(&mut []) * 2 + 256];
        let n = list(&mut pids);
        pids.truncate(n);
        pids
    }

    pub fn process(pid: u32) -> Option<Process> {
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of_val(&info) as i32;
        let n = unsafe { libc::proc_pidinfo(pid as i32, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size) };
        (n == size && info.pbi_status != libc::SZOMB).then(|| Process {
            pid,
            group: info.pbi_pgid,
            started: info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec,
        })
    }

    /// From `KERN_PROCARGS2`: the argument count, the program's path padded with NULs to a pointer
    /// boundary, the arguments, then the environment up to an empty entry.
    pub fn environ(pid: u32) -> Option<Vec<u8>> {
        let mut size = unsafe { libc::sysconf(libc::_SC_ARG_MAX) } as usize;
        let mut buf = vec![0u8; size];
        let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid as i32];
        if unsafe { libc::sysctl(mib.as_mut_ptr(), 3, buf.as_mut_ptr().cast(), &mut size, std::ptr::null_mut(), 0) }
            != 0
        {
            return None;
        }
        let argc = i32::from_ne_bytes(buf.get(..4)?.try_into().ok()?);
        let rest = buf.get(4..size)?;
        let mut at = (rest.iter().position(|b| *b == 0)? + 1).div_ceil(8) * 8;
        for _ in 0..argc {
            at += rest.get(at..)?.iter().position(|b| *b == 0)? + 1;
        }
        Some(rest.get(at..)?.to_vec())
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use super::Process;
    use std::fs;

    pub fn boot() -> Option<String> {
        Some(fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?.trim().to_string())
    }

    pub fn pids() -> Vec<u32> {
        fs::read_dir("/proc")
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| e.file_name().to_str()?.parse().ok())
            .collect()
    }

    /// The command name in `/proc/<pid>/stat` may hold anything, so fields are counted after its last `)`.
    pub fn process(pid: u32) -> Option<Process> {
        let stat = fs::read(format!("/proc/{pid}/stat")).ok()?;
        let stat = String::from_utf8_lossy(&stat);
        let fields: Vec<&str> = stat.get(stat.rfind(')')? + 2..)?.split(' ').collect();
        let dead = matches!(*fields.first()?, "Z" | "X") && *fields.get(17)? == "1";
        (!dead).then_some(Process { pid, group: fields.get(2)?.parse().ok()?, started: fields.get(19)?.parse().ok()? })
    }

    pub fn environ(pid: u32) -> Option<Vec<u8>> {
        fs::read(format!("/proc/{pid}/environ")).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn a_process_is_known_by_its_mark_and_its_start_until_it_exits() {
        assert!(!boot().is_empty());
        let mark = format!("STACK_TEST_MARK={}", std::process::id());
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "procinfo::tests::sleeps", "--ignored"])
            .env("STACK_TEST_MARK", std::process::id().to_string())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let found = all().into_iter().find(|p| p.pid == child.id()).expect("listed");
        let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !found.carries(&mark) {
            assert!(std::time::Instant::now() < until, "its environment never showed the mark");
        }
        assert!(found.alive() && !found.carries("STACK_TEST_MARK=other"));
        assert_eq!(found.session(), unsafe { libc::getsid(0) } as u32);
        Process { started: found.started + 1, ..found.clone() }.signal(libc::SIGKILL);
        assert!(found.alive(), "a signal meant for another process reached this one");
        found.signal(libc::SIGKILL);
        child.wait().unwrap();
        assert!(!found.alive());
    }

    #[test]
    #[ignore = "started by the test above"]
    fn sleeps() {
        std::thread::sleep(std::time::Duration::from_secs(60));
    }
}
