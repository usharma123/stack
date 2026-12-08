//! The machine a tool runs on: its platform name (`macos-arm64`, `linux-x64-musl`), the C
//! library of a Linux host, and the CPU baseline that selects a build variant (Bun's AVX2 or
//! baseline builds).
//!
//! Names follow mise's, so the provider lock and the native store name a machine the same way:
//! `<os>-<arch>`, with `-musl` on a musl Linux, and Bun's variants added to that.

use std::path::Path;

/// The platform this process runs on, as mise names it for every backend but Bun's:
/// `<os>-<arch>`, with `-musl` on a musl Linux (`linux-x64-musl`). See [`Host`].
pub fn current_platform() -> String {
    Host::current().name()
}

pub(crate) fn platform_of(os: &str, arch: &str) -> String {
    format!("{os}-{}", arch_of(arch))
}

fn arch_of(arch: &str) -> &str {
    match arch {
        "aarch64" => "arm64",
        "x86_64" => "x64",
        other => other,
    }
}

/// A platform name in mise's form. Version 2 locks recorded Rust's names (`macos-aarch64`).
pub fn canonical_platform(name: &str) -> String {
    match name.split_once('-') {
        Some((os, rest)) => {
            let (arch, suffix) = rest.split_once('-').map_or((rest, None), |(a, s)| (a, Some(s)));
            let base = platform_of(os, arch);
            suffix.map_or(base.clone(), |s| format!("{base}-{s}"))
        }
        None => name.to_string(),
    }
}

/// `<os>-<arch>[-<qualifier>]` with the components mise 2026.10.3 accepts for `--platform`.
/// Acceptance does not mean a backend publishes an artifact for it.
pub(crate) fn valid_platform(name: &str) -> bool {
    let mut parts = name.splitn(3, '-');
    let (Some(os), Some(arch)) = (parts.next(), parts.next()) else { return false };
    matches!(os, "linux" | "macos" | "windows" | "android")
        && matches!(arch, "x64" | "arm64" | "x86" | "loongarch64" | "riscv64")
        && parts.next().is_none_or(|q| matches!(q, "gnu" | "glibc" | "musl" | "msvc" | "baseline" | "musl-baseline"))
}

/// The C library of a Linux machine, as mise decides it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Libc {
    Gnu,
    Musl,
    /// Neither `/etc/os-release` nor a dynamic loader in `/lib` or `/lib64` says. mise then
    /// falls back to the C library its own binary was built for, which stack cannot see.
    Undetected,
}

/// The machine a locked install runs on, as far as mise's choice of lock entry depends on it.
///
/// mise 2026.9.18 and 2026.10.3 look up `platforms.<key>` with one key per backend
/// (`get_platform_key`): `<os>-<arch>`, plus `-musl` on a musl Linux, for every backend but
/// core:bun, which adds its build variant: `-baseline` on an x64 CPU without AVX2, `-musl` or
/// `-musl-baseline` on musl. Stack withholds `MISE_OS`, `MISE_ARCH` and `MISE_LIBC` and gives
/// mise no `[settings]` that change them, so mise detects all of this itself; [`Host::detect`]
/// repeats its detection. The key for a provider-lock entry is `Host::key` in
/// `crate::artifacts`, which knows the backends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Host {
    pub os: String,
    pub arch: String,
    /// `None` off Linux.
    pub libc: Option<Libc>,
    /// Whether the CPU has AVX2. Only consulted on x64.
    pub avx2: bool,
}

impl Host {
    /// This machine, detected once per process.
    pub fn current() -> Host {
        static HOST: std::sync::OnceLock<Host> = std::sync::OnceLock::new();
        HOST.get_or_init(|| Host::detect(Path::new("/"))).clone()
    }

    /// This process's OS and architecture and CPU, with the C library read under `root` (`/`).
    pub fn detect(root: &Path) -> Host {
        let os = std::env::consts::OS.to_string();
        let libc = (os == "linux").then(|| detect_libc(root));
        Host { arch: arch_of(std::env::consts::ARCH).to_string(), os, libc, avx2: has_avx2() }
    }

    /// `<os>-<arch>`.
    pub fn base(&self) -> String {
        format!("{}-{}", self.os, self.arch)
    }

    /// mise's `Platform::current()`: the key every backend but core:bun requires here.
    pub fn name(&self) -> String {
        match self.libc {
            Some(Libc::Musl) => format!("{}-musl", self.base()),
            _ => self.base(),
        }
    }

    /// Why no key can be named here, if none can.
    pub(crate) fn undetermined(&self) -> Option<String> {
        (self.libc == Some(Libc::Undetected)).then(|| {
            format!("stack cannot tell whether this {} machine uses glibc or musl (no /etc/os-release ID and no ld-linux-* or ld-musl-* loader in /lib or /lib64), so it cannot name the lock entry mise requires here", self.base())
        })
    }

    /// The key a Bun build is chosen by here: [`Host::base`] plus its variant, `-baseline` on
    /// an x64 CPU without AVX2, `-musl` or `-musl-baseline` on musl. Meaningless where
    /// [`Host::undetermined`] says why no key can be named.
    pub fn bun_key(&self) -> String {
        let musl = self.libc == Some(Libc::Musl);
        let variant = match self.arch.as_str() {
            "x64" => match (musl, self.avx2) {
                (true, true) => Some("musl"),
                (true, false) => Some("musl-baseline"),
                (false, true) => None,
                (false, false) => Some("baseline"),
            },
            "arm64" => musl.then_some("musl"),
            _ => None,
        };
        variant.map_or_else(|| self.base(), |v| format!("{}-{v}", self.base()))
    }
}

/// mise's `detect_libc` (crates/mise-util/src/platform.rs, identical in 2026.9.18 and
/// 2026.10.3) up to its last step: a known musl distribution in `/etc/os-release` (`ID`, then
/// `ID_LIKE`), else a glibc loader, else a musl loader in `/lib` or `/lib64`. mise's last step is
/// the C library it was built for; stack's own build says nothing about mise's, so that case is
/// `Undetected` rather than a guess.
pub(crate) fn detect_libc(root: &Path) -> Libc {
    const MUSL_DISTROS: &[&str] = &["alpine", "postmarketos", "chimera"];
    let release = std::fs::read_to_string(root.join("etc/os-release")).unwrap_or_default();
    if os_release_ids(&release).iter().any(|id| MUSL_DISTROS.contains(&id.as_str())) {
        return Libc::Musl;
    }
    let has = |prefix: &str| {
        ["lib", "lib64"].iter().any(|dir| {
            std::fs::read_dir(root.join(dir))
                .map(|entries| entries.flatten().any(|e| e.file_name().to_string_lossy().starts_with(prefix)))
                .unwrap_or(false)
        })
    };
    if has("ld-linux-") {
        Libc::Gnu
    } else if has("ld-musl-") {
        Libc::Musl
    } else {
        Libc::Undetected
    }
}

/// `ID` then each `ID_LIKE` word, unquoted as mise unquotes them. Nothing without an `ID`.
pub(crate) fn os_release_ids(text: &str) -> Vec<String> {
    let mut id = None;
    let mut like = String::new();
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
        let Some((key, value)) = line.split_once('=') else { continue };
        let value = unquote(value.trim());
        match key.trim() {
            "ID" => id = Some(value),
            "ID_LIKE" => like = value,
            _ => {}
        }
    }
    let Some(id) = id else { return Vec::new() };
    std::iter::once(id).chain(like.split_whitespace().map(str::to_string)).collect()
}

fn unquote(value: &str) -> String {
    let Some(quote) = value.chars().next().filter(|c| *c == '"' || *c == '\'') else { return value.to_string() };
    let mut out = String::new();
    let mut chars = value[1..].chars();
    while let Some(c) = chars.next() {
        if c == quote {
            break;
        }
        if quote == '"' && c == '\\' {
            if let Some(next) = chars.next() {
                out.push(next);
            }
            continue;
        }
        out.push(c);
    }
    out
}

/// mise's Bun check (`is_x86_feature_detected!("avx2")`, false on other architectures).
fn has_avx2() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        std::arch::is_x86_feature_detected!("avx2")
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        false
    }
}
