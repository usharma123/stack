//! Keep the syscalls separate from classification so a macOS build can test
//! observations from Linux (including denials and unavailable /proc).
use super::*;
use Enforcement::{External, Unknown as Outer};
use libc::{EACCES, EINVAL, ENOENT, ENOSYS, EOPNOTSUPP, EPERM};

type Probe<T> = Result<T, i32>;

#[cfg(target_os = "linux")]
pub(super) fn observe(host: &mut Security) {
    use std::fs;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    fn result(value: libc::c_long) -> Probe<u32> {
        u32::try_from(value).map_err(|_| std::io::Error::last_os_error().raw_os_error().unwrap_or(libc::EIO))
    }

    fn sysctl(key: &str) -> Probe<i64> {
        fs::read_to_string(format!("/proc/sys/{key}")).map_err(|e| e.raw_os_error().unwrap_or(libc::EIO))?
            .trim().parse().map_err(|_| EINVAL)
    }

    // SAFETY: only our own PID, the descriptor is owned immediately and
    // dropped on every path. Signal zero checks permission without delivery.
    let pid = unsafe { libc::syscall(libc::SYS_pidfd_open, std::process::id() as libc::pid_t, 0u32) };
    host.pidfd = pidfd(result(pid).map(|fd| unsafe {
        let fd = OwnedFd::from_raw_fd(fd as i32);
        result(libc::syscall(libc::SYS_pidfd_send_signal, fd.as_raw_fd(), 0i32, std::ptr::null::<libc::siginfo_t>(), 0u32))
    }));
    // SAFETY: a version query takes a null attribute and zero size. It
    // neither creates a ruleset nor applies one to this thread.
    const LANDLOCK_CREATE_RULESET_VERSION: u32 = 1;
    host.landlock = landlock(result(unsafe {
        libc::syscall(libc::SYS_landlock_create_ruleset, std::ptr::null::<libc::c_void>(), 0usize, LANDLOCK_CREATE_RULESET_VERSION)
    }));
    let status = fs::read("/proc/self/status").ok();
    let status = status.as_deref().map(String::from_utf8_lossy);
    host.seccomp = seccomp(status.as_deref(), || {
        const SECCOMP_GET_ACTION_AVAIL: u32 = 2;
        const SECCOMP_RET_ERRNO: u32 = 0x0005_0000;
        // SAFETY: the query only reads this u32. No filter is installed.
        result(unsafe { libc::syscall(libc::SYS_seccomp, SECCOMP_GET_ACTION_AVAIL, 0u32, &SECCOMP_RET_ERRNO as *const u32) })
    });
    host.user_namespaces = userns(
        fs::metadata("/proc/self").is_ok(),
        fs::metadata("/proc/self/uid_map").map(|_| ()).map_err(|e| e.raw_os_error().unwrap_or(libc::EIO)),
        sysctl("user/max_user_namespaces"),
        sysctl("kernel/unprivileged_userns_clone"),
        sysctl("kernel/apparmor_restrict_unprivileged_userns"),
    );
}

fn pidfd(probes: Probe<Probe<u32>>) -> Capability {
    let (support, policy, why) = match probes {
        Ok(Ok(0)) => (Available, Available, "pidfd_open and pidfd_send_signal(0) succeeded on current process".into()),
        Ok(Err(e @ (EPERM | EACCES))) => (Available, Unavailable, format!("pidfd_open succeeded, but pidfd_send_signal(0) was denied by policy (errno {e})")),
        Ok(Err(ENOSYS)) => (Unavailable, Unknown, "pidfd_open succeeded, but pidfd_send_signal returned ENOSYS".into()),
        Ok(other) => (Available, Unknown, format!("pidfd_open succeeded, but pidfd_send_signal(0) returned {other:?}")),
        Err(ENOSYS) => (Unavailable, Unknown, "pidfd_open returned ENOSYS (kernel lacks pidfd or syscall filter returned ENOSYS)".into()),
        Err(e @ (EPERM | EACCES)) => (Unknown, Unavailable, format!("pidfd_open denied by policy (errno {e})")),
        Err(e) => (Unknown, Unknown, format!("pidfd_open could not be probed (errno {e})")),
    };
    Capability::new(support, policy, Enforcement::None, why)
}

fn landlock(probe: Probe<u32>) -> Capability {
    match probe {
        Ok(abi @ 1..) => Capability::new(Available, Available, Outer,
            format!("Landlock ABI v{abi} enabled (read-only ABI query, no ruleset created, outer enforcement not observable)"))
            .with(CapabilityDetails::Landlock {
                abi, fs: true, refer: abi >= 2, truncate: abi >= 3, tcp: abi >= 4, ioctl_dev: abi >= 5, scope: abi >= 6,
            }),
        Err(EOPNOTSUPP) => Capability::new(Available, Unavailable, Enforcement::None, "Landlock is compiled into the kernel but disabled at boot (EOPNOTSUPP)"),
        Err(ENOSYS) => Capability::new(Unavailable, Unknown, Outer, "landlock_create_ruleset returned ENOSYS (kernel lacks Landlock or syscall filter returned ENOSYS)"),
        Err(e @ (EPERM | EACCES)) => Capability::new(Unknown, Unavailable, Outer, format!("landlock_create_ruleset denied by policy (errno {e})")),
        other => Capability::new(Unknown, Unknown, Outer, format!("landlock_create_ruleset returned unexpected result ({other:?})")),
    }
}

fn seccomp(status: Option<&str>, query: impl FnOnce() -> Probe<u32>) -> Capability {
    let field = |key: &str| status?.lines().find_map(|line| line.strip_prefix(key)).map(str::trim);
    let raw = field("Seccomp:");
    let (process_mode, enforcement) = match raw {
        Some("0") => (Some("disabled"), Enforcement::None),
        Some("1") => (Some("strict"), External),
        Some("2") => (Some("filter"), External),
        None if status.is_some() => (None, Enforcement::None),
        _ => (None, Outer),
    };
    let mode = process_mode.unwrap_or("unknown");
    let observed = if raw.is_some() { Available } else { Unknown };
    let (support, policy, why) = if mode == "strict" {
        (Available, Unavailable, "process is already in strict seccomp mode (external enforcement), seccomp(2) not probed".into())
    } else {
        match query() {
            Ok(0) => (Available, Available, format!("seccomp(2) SECCOMP_GET_ACTION_AVAIL succeeded (filter installation not attempted), process mode={mode}")),
            Err(e @ (EPERM | EACCES)) => (observed, Unavailable, format!("seccomp(2) denied by policy (errno {e}), process mode={mode}")),
            Err(e @ (EINVAL | EOPNOTSUPP)) => (Unavailable, Unknown, format!("seccomp(2) filter action query unsupported by kernel (errno {e})")),
            Err(ENOSYS) if raw.is_some() => (Unknown, Unavailable, "Seccomp is present in /proc/self/status, but seccomp(2) returned ENOSYS (old kernel or syscall filter)".into()),
            Err(ENOSYS) => (Unavailable, Unknown, "seccomp(2) returned ENOSYS (CONFIG_SECCOMP absent or syscall filter)".into()),
            other => (observed, Unknown, format!("seccomp(2) probe returned unexpected result ({other:?})")),
        }
    };
    Capability::new(support, policy, enforcement, why).with(CapabilityDetails::Seccomp {
        process_mode,
        filters: field("Seccomp_filters:").and_then(|n| n.parse().ok()),
        no_new_privs: match field("NoNewPrivs:") { Some("0") => Some(false), Some("1") => Some(true), _ => None },
    })
}

fn userns(proc_present: bool, uid_map: Probe<()>, max: Probe<i64>, clone: Probe<i64>, apparmor: Probe<i64>) -> Capability {
    let support = match (uid_map, max) {
        (Ok(()), _) | (_, Ok(_)) => Available,
        (Err(ENOENT), Err(ENOENT)) if proc_present => Unavailable,
        _ => Unknown,
    };
    let (policy, why) = match (max, clone, apparmor) {
        _ if support == Unavailable => (Unknown, "kernel lacks user namespace support (CONFIG_USER_NS disabled)".into()),
        (Ok(0), _, _) => (Unavailable, "user.max_user_namespaces is 0".into()),
        (_, Ok(0), _) => (Unavailable, "kernel.unprivileged_userns_clone is 0".into()),
        (_, _, Ok(n)) if n != 0 => (Unavailable, format!("kernel.apparmor_restrict_unprivileged_userns is {n} (AppArmor restricts unconfined unprivileged user namespaces)")),
        (Ok(n), _, _) if n > 0 => (Unknown, format!("max_user_namespaces={n}, no blocking sysctl observed. Read-only probes cannot verify seccomp, LSM policy or quota headroom")),
        _ => (Unknown, format!("could not read a usable /proc/sys/user/max_user_namespaces ({max:?})")),
    };
    Capability::new(support, policy, Outer, why).with(CapabilityDetails::UserNamespaces {
        max_user_namespaces: max.ok(),
        unprivileged_userns_clone: clone.ok(),
        apparmor_restrict_unprivileged_userns: apparmor.ok(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn expect(c: &Capability, status: State, support: State, policy: State, enforcement: Enforcement) {
        assert_eq!((c.status, c.support, c.policy, c.enforcement), (status, support, policy, enforcement), "{c:?}");
        assert!(!c.reason.is_empty());
    }

    #[test]
    fn syscall_denials_are_distinct_from_unavailable_kernels_and_resource_exhaustion() {
        use Enforcement::None as Off;
        expect(&pidfd(Ok(Ok(0))), Available, Available, Available, Off);
        expect(&pidfd(Err(ENOSYS)), Unavailable, Unavailable, Unknown, Off);
        expect(&pidfd(Err(EPERM)), Unavailable, Unknown, Unavailable, Off);
        expect(&pidfd(Ok(Err(EPERM))), Unavailable, Available, Unavailable, Off);
        expect(&pidfd(Err(libc::EMFILE)), Unknown, Unknown, Unknown, Off);
        expect(&landlock(Err(EOPNOTSUPP)), Unavailable, Available, Unavailable, Off);
        expect(&landlock(Err(ENOSYS)), Unavailable, Unavailable, Unknown, Outer);
        expect(&landlock(Err(EPERM)), Unavailable, Unknown, Unavailable, Outer);
        expect(&landlock(Err(EINVAL)), Unknown, Unknown, Unknown, Outer);
        for abi in 1..=7 {
            let c = landlock(Ok(abi));
            expect(&c, Available, Available, Available, Outer);
            let v = serde_json::to_value(c).unwrap();
            for (i, key) in ["fs", "refer", "truncate", "tcp", "ioctl_dev", "scope"].iter().enumerate() {
                assert_eq!(v["details"][key], i < abi as usize);
            }
        }
    }

    #[test]
    fn probe_permission_is_independent_of_an_external_filter() {
        let filtered = Some("NoNewPrivs: 1\nSeccomp: 2\nSeccomp_filters: 3");
        let c = seccomp(filtered, || Ok(0));
        expect(&c, Available, Available, Available, External);
        assert!(matches!(c.details, Some(CapabilityDetails::Seccomp { filters: Some(3), no_new_privs: Some(true), .. })));
        expect(&seccomp(Some("Seccomp: 0"), || Ok(0)), Available, Available, Available, Enforcement::None);
        expect(&seccomp(filtered, || Err(EPERM)), Unavailable, Available, Unavailable, External);
        expect(&seccomp(Some("Seccomp: 1"), || panic!("strict")), Unavailable, Available, Unavailable, External);
        expect(&seccomp(Some("Name: test"), || Err(ENOSYS)), Unavailable, Unavailable, Unknown, Enforcement::None);
        expect(&seccomp(None, || Err(libc::EIO)), Unknown, Unknown, Unknown, Outer);
        expect(&seccomp(Some("Seccomp: -\nNoNewPrivs: ?"), || Err(libc::EIO)), Unknown, Available, Unknown, Outer);
    }

    #[test]
    fn positive_quota_never_proves_permission() {
        let absent = Err(ENOENT);
        let max = Ok(63452);
        for (max, clone, aa) in [(Ok(0), absent, absent), (max, Ok(0), absent), (max, absent, Ok(1))] {
            expect(&userns(true, Ok(()), max, clone, aa), Unavailable, Available, Unavailable, Outer);
        }
        expect(&userns(true, Ok(()), max, absent, absent), Unknown, Available, Unknown, Outer);
        expect(&userns(true, Err(ENOENT), absent, absent, absent), Unavailable, Unavailable, Unknown, Outer);
        expect(&userns(false, Err(ENOENT), absent, absent, absent), Unknown, Unknown, Unknown, Outer);
        expect(&userns(true, Err(ENOENT), Err(EACCES), absent, absent), Unknown, Unknown, Unknown, Outer);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn live_denials() {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "doctor::security::linux::tests::denied_child", "--ignored", "--nocapture"])
            .output().unwrap();
        assert!(out.status.success() && String::from_utf8_lossy(&out.stdout).contains("1 passed"), "{out:?}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "only in a child of live_denials"]
    fn denied_child() {
        let insn = |code, jt, k| libc::sock_filter { code, jt, jf: 0, k };
        let mut filter = [
            insn(0x20, 0, 0), // load syscall number
            insn(0x15, 2, libc::SYS_pidfd_open as u32),
            insn(0x15, 1, libc::SYS_landlock_create_ruleset as u32),
            insn(0x06, 0, 0x7fff_0000), // allow
            insn(0x06, 0, 0x0005_0000 | EPERM as u32),
        ];
        let prog = libc::sock_fprog { len: filter.len() as u16, filter: filter.as_mut_ptr() };
        // SAFETY: install a deny-only filter in this disposable child.
        // Synchronize the process leader too, which /proc/self/status describes.
        unsafe {
            assert_eq!(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0), 0, "PR_SET_NO_NEW_PRIVS: {}", std::io::Error::last_os_error());
            assert_eq!(libc::syscall(libc::SYS_seccomp, 1u32, 1u32, &prog), 0, "seccomp filter with TSYNC: {}", std::io::Error::last_os_error());
        }
        let host = probe();
        expect(&host.pidfd, Unavailable, Unknown, Unavailable, Enforcement::None);
        expect(&host.landlock, Unavailable, Unknown, Unavailable, Outer);
        assert_eq!(host.seccomp.enforcement, External);
    }
}
