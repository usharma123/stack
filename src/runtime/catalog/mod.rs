//! Stack's tool catalog: for each tool it knows, how an exact release on one platform maps to
//! the artifacts to download, how they unpack, and where their checksums come from.
//!
//! Recipes never call the GitHub API. Releases are listed from upstream indexes (nodejs.org,
//! go.dev, static.rust-lang.org, CockroachDB's release data), from a repository's tag list as Git
//! serves it over HTTPS, or from the redirect of `releases/latest`; checksums come from the
//! files and indexes the upstreams publish, and only where none exists from
//! hashing the download itself (`checksum = "computed"`).
//!
//! Recipes are pure functions of what [`Session`] fetched; every request goes through it, so
//! tests replay recorded upstream responses (see `resolve`).
//!
//! PostgreSQL and Valkey (which the `redis` preset runs) are Stack's own builds, released from
//! `usharma123/stack-binaries` (see `binaries`). fnox's skills are not here yet: its release
//! archives hold only the binary, and GitHub's generated source archives can be recompressed
//! (changing their digest), so the skills are to come from an archive the publisher uploads to
//! `usharma123/stack-binaries`, wired in a later change.

pub(crate) mod binaries;
mod checksum;
pub(crate) mod generic;
mod github;
mod python_releases;
mod upstream;
pub(crate) mod version;

pub(crate) use checksum::{find as find_checksum, ChecksumError};

use crate::runtime::lock::{Checksum, Format, Role};
use crate::runtime::platform::Host;
use crate::runtime::resolve::{Error, Session};
use std::collections::BTreeMap;
use version::Spec;

/// The platforms a lock covers unless the project says otherwise.
#[cfg(test)]
pub(crate) const DEFAULT_PLATFORMS: [&str; 3] = ["macos-arm64", "linux-x64", "linux-arm64"];

/// Every catalog name, tools then services.
pub(crate) const NAMES: [&str; 18] = [
    "bun", "fnox", "go", "jq", "node", "pnpm", "python", "rust", "uv",
    "cockroach", "mailpit", "meilisearch", "nats-server", "postgres", "qdrant", "spicedb", "temporal", "valkey",
];

/// A tool Stack knows how to resolve.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Recipe {
    Bun,
    Fnox,
    Go,
    Jq,
    Node,
    Pnpm,
    Python,
    Rust,
    Uv,
    Cockroach,
    Mailpit,
    Meilisearch,
    Nats,
    Postgres,
    Qdrant,
    Spicedb,
    Temporal,
    Valkey,
}

/// The catalog recipe called `name`.
pub(crate) fn find(name: &str) -> Option<Recipe> {
    Some(match name {
        "bun" => Recipe::Bun,
        "fnox" => Recipe::Fnox,
        "go" => Recipe::Go,
        "jq" => Recipe::Jq,
        "node" => Recipe::Node,
        "pnpm" => Recipe::Pnpm,
        "python" => Recipe::Python,
        "rust" => Recipe::Rust,
        "uv" => Recipe::Uv,
        "cockroach" => Recipe::Cockroach,
        "mailpit" => Recipe::Mailpit,
        "meilisearch" => Recipe::Meilisearch,
        "nats-server" => Recipe::Nats,
        "postgres" => Recipe::Postgres,
        "qdrant" => Recipe::Qdrant,
        "spicedb" => Recipe::Spicedb,
        "temporal" => Recipe::Temporal,
        "valkey" => Recipe::Valkey,
        _ => return None,
    })
}

/// The platform key under which a lock holds `tool`'s artifacts for `host`: Bun's build
/// variant key (`linux-x64-baseline` on a CPU without AVX2), otherwise the host's platform.
pub(crate) fn host_key(tool: &str, host: &Host) -> String {
    if find(tool) == Some(Recipe::Bun) {
        host.bun_key()
    } else {
        host.name()
    }
}

/// One platform a recipe can be asked about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Platform {
    pub os: Os,
    pub arch: Arch,
    pub musl: bool,
    /// Bun's build for x64 CPUs without AVX2.
    pub baseline: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Os {
    Macos,
    Linux,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Arch {
    X64,
    Arm64,
}

impl Platform {
    /// `macos-arm64`, `linux-x64`, `linux-arm64-musl`, `linux-x64-baseline`; anything else
    /// (Windows, other architectures) is a platform no recipe supports.
    pub(crate) fn parse(name: &str) -> Result<Platform, String> {
        let mut parts = name.splitn(3, '-');
        let os = match parts.next() {
            Some("macos") => Os::Macos,
            Some("linux") => Os::Linux,
            _ => return Err(format!("Stack's catalog has no builds for {name}")),
        };
        let arch = match parts.next() {
            Some("x64") => Arch::X64,
            Some("arm64") => Arch::Arm64,
            _ => return Err(format!("Stack's catalog has no builds for {name}")),
        };
        let (musl, baseline) = match parts.next() {
            None => (false, false),
            Some("musl") if os == Os::Linux => (true, false),
            Some("baseline") if arch == Arch::X64 => (false, true),
            Some("musl-baseline") if os == Os::Linux && arch == Arch::X64 => (true, true),
            Some(_) => return Err(format!("Stack's catalog has no builds for {name}")),
        };
        Ok(Platform { os, arch, musl, baseline })
    }

    /// The Rust target triple (`aarch64-apple-darwin`, `x86_64-unknown-linux-musl`).
    pub(crate) fn triple(&self) -> &'static str {
        match (self.os, self.arch, self.musl) {
            (Os::Macos, Arch::Arm64, _) => "aarch64-apple-darwin",
            (Os::Macos, Arch::X64, _) => "x86_64-apple-darwin",
            (Os::Linux, Arch::X64, false) => "x86_64-unknown-linux-gnu",
            (Os::Linux, Arch::X64, true) => "x86_64-unknown-linux-musl",
            (Os::Linux, Arch::Arm64, false) => "aarch64-unknown-linux-gnu",
            (Os::Linux, Arch::Arm64, true) => "aarch64-unknown-linux-musl",
        }
    }

    /// Go's names: `darwin`/`linux` and `amd64`/`arm64`.
    pub(crate) fn go_os(&self) -> &'static str {
        match self.os {
            Os::Macos => "darwin",
            Os::Linux => "linux",
        }
    }

    pub(crate) fn go_arch(&self) -> &'static str {
        match self.arch {
            Arch::X64 => "amd64",
            Arch::Arm64 => "arm64",
        }
    }
}

/// What a recipe says one target is, before checksums and sizes are filled in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Plan {
    pub bin: Vec<String>,
    pub skills_dir: Option<String>,
    pub env: BTreeMap<String, String>,
    pub downloads: Vec<Download>,
}

impl Plan {
    fn new(bin: &[&str], downloads: Vec<Download>) -> Plan {
        Plan { bin: bin.iter().map(|b| b.to_string()).collect(), skills_dir: None, env: BTreeMap::new(), downloads }
    }

    fn env(mut self, key: &str, value: &str) -> Plan {
        self.env.insert(key.to_string(), value.to_string());
        self
    }
}

/// One artifact of a [`Plan`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Download {
    pub role: Role,
    pub url: String,
    pub format: Format,
    pub strip: u32,
    pub include: Vec<String>,
    pub name: Option<String>,
    pub digest: Digest,
}

impl Download {
    fn archive(url: String, format: Format, strip: u32, digest: Digest) -> Download {
        Download { role: Role::Main, url, format, strip, include: Vec::new(), name: None, digest }
    }

    fn bin(url: String, name: &str, digest: Digest) -> Download {
        Download { role: Role::Main, url, format: Format::Bin, strip: 0, include: Vec::new(), name: Some(name.to_string()), digest }
    }
}

/// Where a download's SHA-256 (and size) come from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Digest {
    /// Read from an index already fetched; the size too if the index gives it.
    Known { sha256: String, size: Option<u64> },
    /// The line for `file` in the checksum file at `url`.
    Listed { url: String, file: String },
    /// None published: download and hash.
    Computed,
    /// None published, and already downloaded and hashed while planning.
    Hashed { sha256: String, size: u64 },
}

impl Digest {
    pub(crate) fn checksum(&self) -> Checksum {
        match self {
            Digest::Computed | Digest::Hashed { .. } => Checksum::Computed,
            _ => Checksum::Upstream,
        }
    }
}

/// What a recipe answers for one platform.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Planned {
    Plan(Plan),
    /// The upstream publishes no build for it, and why.
    Unsupported(String),
}

/// An exact release, with whatever its index said that the targets need.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Release {
    pub version: String,
    pub(crate) data: ReleaseData,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ReleaseData {
    None,
    /// python-build-standalone's release tag.
    Python { tag: String },
    /// nodejs.org's `files` for the release.
    Node { files: Vec<String> },
    /// go.dev's archive files.
    Go { files: Vec<upstream::GoFile> },
    /// The release's channel manifest.
    Rust { manifest: toml::Table },
    /// fnox's release attestation.
    Fnox(github::FnoxAttestation),
}

impl Release {
    fn plain(version: impl Into<String>) -> Release {
        Release { version: version.into(), data: ReleaseData::None }
    }

    /// What a pin records to resolve more platforms of this exact release later: Python's
    /// standalone build.
    pub(crate) fn tag(&self) -> Option<&str> {
        match &self.data {
            ReleaseData::Python { tag } => Some(tag),
            _ => None,
        }
    }
}

impl Recipe {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Recipe::Bun => "bun",
            Recipe::Fnox => "fnox",
            Recipe::Go => "go",
            Recipe::Jq => "jq",
            Recipe::Node => "node",
            Recipe::Pnpm => "pnpm",
            Recipe::Python => "python",
            Recipe::Rust => "rust",
            Recipe::Uv => "uv",
            Recipe::Cockroach => "cockroach",
            Recipe::Mailpit => "mailpit",
            Recipe::Meilisearch => "meilisearch",
            Recipe::Nats => "nats-server",
            Recipe::Postgres => "postgres",
            Recipe::Qdrant => "qdrant",
            Recipe::Spicedb => "spicedb",
            Recipe::Temporal => "temporal",
            Recipe::Valkey => "valkey",
        }
    }

    /// Whether a `[[service]]` may run it.
    pub(crate) fn is_service(self) -> bool {
        crate::runtime::preset::Preset::ALL.iter().any(|preset| preset.recipe() == self)
    }

    /// The platform keys a lock holds for `requested` platforms: the same, except that Bun
    /// adds its baseline build next to each x64 platform (see [`host_key`]).
    pub(crate) fn lock_platforms(self, requested: &[String]) -> Vec<String> {
        let mut out = Vec::new();
        for p in requested {
            out.push(p.clone());
            if self == Recipe::Bun && Platform::parse(p).is_ok_and(|q| q.arch == Arch::X64 && !q.baseline) {
                out.push(format!("{p}-baseline"));
            }
        }
        out.dedup();
        out
    }

    /// Check requests before resolving any sibling that could need the network.
    pub(crate) fn check_request(self, version: &str) -> Result<(), String> {
        match self {
            Recipe::Postgres | Recipe::Valkey => binaries::check_request(self, &Spec::parse(version)?),
            Recipe::Node => Spec::node(version).map(drop),
            _ => Spec::validate(version),
        }
    }

    // The launchers depend on flags and health routes present in these releases.
    // In particular both Mailpit invocations must disable its online version check.
    fn service_minimum(self) -> Option<[u64; 3]> {
        match self {
            Self::Mailpit => Some([1, 27, 6]),
            Self::Meilisearch => Some([1, 0, 0]),
            Self::Qdrant | Self::Temporal => Some([1, 8, 0]),
            _ => None,
        }
    }

    /// Check a service request before resolution, then its exact answer, including pins
    /// reused offline or migrated from an older lock. Standalone tools use `check_request`.
    pub(crate) fn check_service_version(self, request: &str, resolved: Option<&str>) -> Result<(), String> {
        let Some(min) = self.service_minimum() else {
            return if resolved.is_some() { Ok(()) } else { self.check_request(request) };
        };
        let supported = |v: &str, exact: bool| {
            version::numeric(v).is_some_and(|parts| {
                (parts.len() == 3 || (!exact && parts.len() < 3))
                    && parts.as_slice() >= &min[..parts.len()]
                    && !v.split('.').any(|p| p.len() > 1 && p.starts_with('0'))
            })
        };
        if (request != "latest" && !supported(request, false)) || resolved.is_some_and(|v| !supported(v, true)) {
            let [major, minor, patch] = min;
            return Err(format!("the {} preset requires a stable release {major}.{minor}.{patch} or later (use latest, a numeric prefix, or major.minor.patch)", self.name()));
        }
        if let Some(v) = resolved {
            if !Spec::parse(request)?.admits(v) {
                return Err(format!("{} {v} does not satisfy {request:?}", self.name()));
            }
        }
        Ok(())
    }

    /// The exact release `spec` means now.
    pub(crate) fn release(self, spec: &Spec, s: &mut Session) -> Result<Release, Error> {
        match self {
            Recipe::Python => upstream::python_release(spec, s),
            Recipe::Node => upstream::node_release(spec, s),
            Recipe::Go => upstream::go_release(spec, s),
            Recipe::Rust => upstream::rust_release(spec, s),
            Recipe::Cockroach => upstream::cockroach_release(spec, s),
            Recipe::Fnox => github::fnox_release(spec, s),
            Recipe::Postgres => binaries::postgres_release(spec, s),
            Recipe::Valkey => binaries::valkey_release(spec, s),
            _ => github::release(self, spec, s),
        }
    }

    /// The pinned release `version` exactly (whatever its component count; it is never a
    /// prefix), with the build `tag` the pin recorded, for resolving more of its platforms.
    pub(crate) fn pinned(self, version: &str, tag: Option<&str>, s: &mut Session) -> Result<Release, Error> {
        if let (Recipe::Python, Some(tag)) = (self, tag) {
            return Ok(Release { version: version.to_string(), data: ReleaseData::Python { tag: tag.to_string() } });
        }
        let release = self.release(&Spec::Exact(version.to_string()), s)?;
        if release.version != version {
            return Err(Error::version(self.name(), &Spec::Exact(version.to_string()), format!("resolves to {}", release.version)));
        }
        Ok(release)
    }

    /// What `release` is on `platform`.
    pub(crate) fn plan(self, release: &Release, platform: &str) -> Result<Planned, Error> {
        let p = match Platform::parse(platform) {
            Ok(p) => p,
            Err(why) => return Ok(Planned::Unsupported(why)),
        };
        if p.baseline && self != Recipe::Bun {
            return Ok(Planned::Unsupported(format!("{platform} is a Bun build variant")));
        }
        match self {
            Recipe::Python => upstream::python_plan(release, p),
            Recipe::Node => upstream::node_plan(release, p),
            Recipe::Go => upstream::go_plan(release, p),
            Recipe::Rust => upstream::rust_plan(release, p),
            Recipe::Cockroach => upstream::cockroach_plan(release, p),
            Recipe::Fnox => github::fnox_plan(release, p),
            Recipe::Postgres | Recipe::Valkey => binaries::plan(self, release, p, platform),
            _ => github::plan(self, release, p),
        }
    }
}

/// Checks a pin's recorded tag against its resolution, without the network:
/// - a GitHub artifact's `tag` is `<resolved>` or `v<resolved>`, and every target's artifact is
///   the URL rebuilt from the repository, that tag and the asset expanded for the platform;
/// - a Python pin's `tag` is its standalone build, and every target is that build's
///   `install_only` archive for the platform;
/// - nothing else carries a tag;
/// - a catalog Node release must satisfy its requested version or npm range;
/// - the versioned service recipes check both the release and its platform assets.
pub(crate) fn check_pin(pin: &crate::runtime::lock::Pin) -> Result<(), String> {
    use crate::runtime::lock::Kind;
    match (pin.kind, &pin.spec, &pin.tag) {
        (Some(Kind::Artifact), Some(spec), tag) => generic::check_pin(pin, spec, tag.as_deref()),
        (Some(Kind::Catalog), None, tag) if find(&pin.name) == Some(Recipe::Python) => {
            let Some(tag) = tag else { return Err("a python pin needs its standalone build tag".into()) };
            upstream::check_python_pin(pin, tag)
        }
        (_, _, Some(_)) => Err("only a github artifact or a python pin takes a tag".into()),
        (_, None, None) => match find(pin.tool.as_deref().unwrap_or(&pin.name)) {
            Some(Recipe::Node) if pin.kind == Some(Kind::Catalog) => {
                let spec = Spec::node(&pin.requested)?;
                if spec.admits(&pin.resolved) {
                    Ok(())
                } else {
                    Err(format!("Node {} does not satisfy {:?}", pin.resolved, pin.requested))
                }
            }
            Some(recipe @ (Recipe::Postgres | Recipe::Valkey)) if !pin.is_local() => binaries::check_pin(recipe, pin),
            Some(recipe) if pin.tool.is_some() && recipe.service_minimum().is_some() => github::check_service_pin(recipe, pin),
            _ => Ok(()),
        },
        _ => Ok(()),
    }
}

/// Decodes standard base64 (with or without padding); `None` for anything else.
pub(crate) fn base64_decode(text: &str) -> Option<Vec<u8>> {
    let text = text.trim_end_matches('=');
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    let mut acc = 0u32;
    let mut bits = 0;
    for b in text.bytes() {
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    (bits < 6).then_some(out)
}

#[cfg(test)]
mod tests;
