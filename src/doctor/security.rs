//! Advisory, read-only observations. In particular, a positive quota does not
//! prove that creating a user namespace would succeed.

use super::Check;
use serde::Serialize;
use State::{Available, NotApplicable, Unavailable, Unknown};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Available,
    Unavailable,
    Unknown,
    NotApplicable,
}

impl State {
    fn label(self) -> &'static str {
        match self {
            Available => "available",
            Unavailable => "unavailable",
            Unknown => "unknown",
            NotApplicable => "not_applicable",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Enforcement {
    None,
    External,
    Unknown,
    NotApplicable,
}

#[derive(Debug, Serialize)]
pub struct Capability {
    pub status: State,
    pub support: State,
    pub policy: State,
    pub enforcement: Enforcement,
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<CapabilityDetails>,
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
pub enum CapabilityDetails {
    Landlock { abi: u32, fs: bool, refer: bool, truncate: bool, tcp: bool, ioctl_dev: bool, scope: bool },
    Seccomp {
        #[serde(skip_serializing_if = "Option::is_none")]
        process_mode: Option<&'static str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        filters: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        no_new_privs: Option<bool>,
    },
    UserNamespaces {
        #[serde(skip_serializing_if = "Option::is_none")]
        max_user_namespaces: Option<i64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        unprivileged_userns_clone: Option<i64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        apparmor_restrict_unprivileged_userns: Option<i64>,
    },
    Seatbelt { binary: &'static str, binary_present: bool, deprecated: bool },
}

#[derive(Debug, Serialize)]
pub struct Security {
    pub platform: &'static str,
    pub arch: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub os_release: Option<String>,
    pub stack_enforcing: bool,
    pub pidfd: Capability,
    pub landlock: Capability,
    pub seccomp: Capability,
    pub user_namespaces: Capability,
    pub seatbelt: Capability,
}

impl Capability {
    fn new(support: State, policy: State, enforcement: Enforcement, reason: impl Into<String>) -> Self {
        let status = match (support, policy) {
            (NotApplicable, _) => NotApplicable,
            (Unavailable, _) | (_, Unavailable) => Unavailable,
            (Available, Available) => Available,
            _ => Unknown,
        };
        Self { status, support, policy, enforcement, reason: reason.into(), details: None }
    }

    fn with(mut self, details: CapabilityDetails) -> Self {
        self.details = Some(details);
        self
    }
}

impl Security {
    fn empty(platform: &'static str, release: Option<&[u8]>) -> Self {
        let na = |why: &str| Capability::new(NotApplicable, NotApplicable, Enforcement::NotApplicable, why);
        Self {
            platform,
            arch: std::env::consts::ARCH,
            os_release: release.map(|bytes| String::from_utf8_lossy(bytes).into_owned()),
            stack_enforcing: false,
            pidfd: na("pidfd is a Linux-only kernel primitive"),
            landlock: na("Landlock is a Linux-only kernel primitive"),
            seccomp: na("seccomp is a Linux-only kernel primitive"),
            user_namespaces: na("Linux user namespaces are a Linux-only kernel primitive"),
            seatbelt: na("Seatbelt is a macOS-only primitive"),
        }
    }

    pub(super) fn check(self) -> Check {
        let release = self.os_release.as_ref().map(|v| format!(" ({v})")).unwrap_or_default();
        let mut fields = Vec::new();
        for (name, c) in [("pidfd", &self.pidfd), ("landlock", &self.landlock), ("seccomp", &self.seccomp),
                          ("user_namespaces", &self.user_namespaces), ("seatbelt", &self.seatbelt)] {
            if c.status == NotApplicable {
                continue;
            }
            let note = match &c.details {
                Some(CapabilityDetails::Landlock { abi, .. }) => format!(" (v{abi})"),
                Some(CapabilityDetails::Seatbelt { binary_present: true, .. }) => " (binary present, deprecated, policy not probed)".into(),
                Some(CapabilityDetails::Seccomp { .. }) => format!(" (enforcement={:?})", c.enforcement).to_ascii_lowercase(),
                Some(CapabilityDetails::UserNamespaces { apparmor_restrict_unprivileged_userns: Some(n), .. }) if *n != 0 => " (AppArmor-restricted)".into(),
                _ => String::new(),
            };
            fields.push(format!("{name}={}{note}", c.status.label()));
        }
        if fields.is_empty() {
            fields.push("no host probes on this platform".into());
        }
        let detail = format!("{} {}{release}, report only (no Stack containment active), {}", self.platform, self.arch, fields.join(", "));
        Check { name: "security", ok: true, detail, hint: None, storage: None, security: Some(self) }
    }
}

pub(super) fn probe() -> Security {
    let mut name = std::mem::MaybeUninit::<libc::utsname>::uninit();
    // SAFETY: uname fills the output on success, including a NUL-terminated release.
    let release = (unsafe { libc::uname(name.as_mut_ptr()) } == 0)
        .then(|| unsafe { std::ffi::CStr::from_ptr((*name.as_ptr()).release.as_ptr()).to_bytes() });
    let mut security = Security::empty(std::env::consts::OS, release);
    #[cfg(target_os = "linux")]
    linux::observe(&mut security);
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::PermissionsExt;
        security.seatbelt = seatbelt(std::fs::metadata(SANDBOX_EXEC).map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            .map_err(|e| e.raw_os_error().unwrap_or(libc::EIO)));
    }
    security
}

#[cfg(any(test, target_os = "macos"))]
const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";

#[cfg(any(test, target_os = "macos"))]
fn seatbelt(result: Result<bool, i32>) -> Capability {
    use Enforcement::Unknown as Outer;
    let details = |binary_present| CapabilityDetails::Seatbelt { binary: SANDBOX_EXEC, binary_present, deprecated: true };
    match result {
        Ok(true) => Capability::new(Available, Unknown, Outer, "/usr/bin/sandbox-exec is present (deprecated by Apple), policy and outer enforcement not probed").with(details(true)),
        Ok(false) | Err(libc::ENOENT) => Capability::new(Unavailable, Unknown, Outer, "/usr/bin/sandbox-exec is absent or not executable").with(details(false)),
        Err(e @ (libc::EPERM | libc::EACCES)) => Capability::new(Unknown, Unavailable, Outer, format!("stat on {SANDBOX_EXEC} denied by policy (errno {e})")),
        Err(e) => Capability::new(Unknown, Unknown, Outer, format!("could not inspect {SANDBOX_EXEC} (errno {e})")),
    }
}

#[cfg(any(test, target_os = "linux"))]
mod linux;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seatbelt_distinguishes_the_binary_from_permission_and_enforcement() {
        for (stat, expected) in [
            (Ok(true), (Unknown, Available, Unknown)),
            (Ok(false), (Unavailable, Unavailable, Unknown)),
            (Err(libc::ENOENT), (Unavailable, Unavailable, Unknown)),
            (Err(libc::EACCES), (Unavailable, Unknown, Unavailable)),
            (Err(libc::EIO), (Unknown, Unknown, Unknown)),
        ] {
            let mut host = Security::empty("macos", Some(b"24.\xff"));
            host.seatbelt = seatbelt(stat);
            let c = &host.seatbelt;
            assert_eq!((c.status, c.support, c.policy), expected);
            assert_eq!(c.enforcement, Enforcement::Unknown);
            assert!(!c.reason.is_empty());
            let check = host.check();
            assert!(check.ok && check.hint.is_none() && !check.detail.contains("pidfd"));
            let json = serde_json::to_value(check).unwrap();
            assert_eq!(json["security"]["os_release"], "24.�");
            assert_eq!(json["security"]["stack_enforcing"], false);
        }
    }

    #[test]
    fn no_capabilities_on_other_platforms() {
        let check = Security::empty("freebsd", None).check();
        assert!(check.ok && check.detail.contains("no host probes"));
        let json = serde_json::to_value(check).unwrap();
        assert!(json["security"].get("os_release").is_none());
        for key in ["pidfd", "landlock", "seccomp", "user_namespaces", "seatbelt"] {
            for field in ["status", "support", "policy", "enforcement"] {
                assert_eq!(json["security"][key][field], "not_applicable");
            }
        }
    }
}
