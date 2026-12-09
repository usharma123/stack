//! `[lock]` in stack.toml: the platforms a stack locks and whether every pin must be covered on
//! each of them.

use crate::error::{Result, StackError};
use crate::runtime::platform::{valid_platform, Host};
use serde::Serialize;
use serde_json::json;

/// What `[lock] platforms` means when a project does not say: the platforms stacks with services
/// run on. Intel macOS is not among them; a tools-only project lists `macos-x64` (or
/// `"current"`) itself.
pub const DEFAULT_PLATFORMS: &[&str] = &["macos-arm64", "linux-x64", "linux-arm64"];

/// `[lock] artifacts`: whether every pin must be checked on every listed platform.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Requirement {
    #[default]
    BestEffort,
    Required,
}

/// `[lock]` in stack.toml, project only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Policy {
    pub platforms: Vec<String>,
    pub artifacts: Requirement,
}

impl Default for Policy {
    fn default() -> Self {
        Self { platforms: DEFAULT_PLATFORMS.iter().map(|p| p.to_string()).collect(), artifacts: Requirement::BestEffort }
    }
}

impl Policy {
    pub fn from_settings(settings: &crate::manifest::LockSettings) -> Result<Self> {
        Self::from_settings_on(settings, &Host::current())
    }

    /// `"current"` expands to `host`'s platform name (`linux-x64-musl` on a musl Linux).
    pub fn from_settings_on(settings: &crate::manifest::LockSettings, host: &Host) -> Result<Self> {
        let invalid = |why: String| {
            StackError::new("manifest_invalid", format!("stack.toml [lock]: {why}"))
                .hint(format!("platforms are platform names ({}, or \"current\"); artifacts is \"best-effort\" or \"required\"", DEFAULT_PLATFORMS.join(", ")))
        };
        let artifacts = match settings.artifacts.as_deref() {
            None | Some("best-effort") => Requirement::BestEffort,
            Some("required") => Requirement::Required,
            Some(other) => return Err(invalid(format!("artifacts = {other:?} is not \"best-effort\" or \"required\""))),
        };
        let Some(listed) = &settings.platforms else {
            return Ok(Self { artifacts, ..Self::default() });
        };
        let mut platforms: Vec<String> = Vec::new();
        for name in listed {
            let name = if name == "current" { host.name() } else { name.clone() };
            if !valid_platform(&name) {
                return Err(invalid(format!("platform {name:?} is not a platform name")));
            }
            if !platforms.contains(&name) {
                platforms.push(name);
            }
        }
        if platforms.is_empty() {
            return Err(invalid("platforms must name at least one platform".into()));
        }
        Ok(Self { platforms, artifacts })
    }

    pub fn required(&self) -> bool {
        self.artifacts == Requirement::Required
    }

    /// Locked operations under `required` refuse a machine `platforms` does not list: stack.lock
    /// commits nothing that says what may be installed or run there. Ordinary compile is not a
    /// locked operation and may lock other platforms from any machine.
    pub fn check_runtime_platform(&self) -> Result<()> {
        self.check_host(&Host::current())
    }

    /// A machine is listed when a listed platform is, or covers, its name or its Bun build's
    /// key: `linux-x64` lists a musl or non-AVX2 x64 Linux (it covers Bun's variants for them);
    /// `linux-x64-musl` lists a musl x64 Linux and nothing else. Whether each pin has its
    /// entry is coverage, checked separately. A Linux whose C library stack cannot tell is
    /// listed by any platform of its OS and architecture; its coverage is `missing`.
    pub fn check_host(&self, host: &Host) -> Result<()> {
        let listed = if host.undetermined().is_some() {
            self.platforms.iter().any(|p| *p == host.base() || p.starts_with(&format!("{}-", host.base())))
        } else {
            [host.name(), host.bun_key()].iter().any(|k| self.platforms.iter().any(|t| t == k || bun_variants(t).iter().any(|v| v == k)))
        };
        if listed {
            return Ok(());
        }
        self.check_platform(&host.name())
    }

    fn check_platform(&self, platform: &str) -> Result<()> {
        if !self.required() || self.platforms.iter().any(|p| p == platform) {
            return Ok(());
        }
        Err(StackError::new(
            "artifact_unlocked",
            format!("[lock] artifacts = \"required\", but this machine's platform {platform} is not in [lock] platforms ({})", self.platforms.join(", ")),
        )
        .hint("add the platform to `[lock] platforms` and run `stack compile`, or relax `[lock] artifacts`")
        .with_detail(json!({ "platform": platform, "state": "unlisted", "platforms": self.platforms })))
    }
}

/// The Bun build keys an unqualified platform covers: `linux-x64` covers
/// `linux-x64-{baseline,musl,musl-baseline}`. A qualified platform covers only itself.
fn bun_variants(platform: &str) -> Vec<String> {
    if platform.splitn(3, '-').nth(2).is_some() {
        return Vec::new();
    }
    let qualifiers: &[&str] = match platform {
        "linux-x64" => &["baseline", "musl", "musl-baseline"],
        "linux-arm64" => &["musl"],
        "macos-x64" | "windows-x64" => &["baseline"],
        _ => &[],
    };
    qualifiers.iter().map(|q| format!("{platform}-{q}")).collect()
}

#[cfg(test)]
mod tests;
