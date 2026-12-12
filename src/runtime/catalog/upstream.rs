//! Recipes resolved from their upstream's own index: Python (python-build-standalone), Node,
//! Go, Rust (channel manifests, no rustup) and CockroachDB.

use super::version::Spec;
use super::{python_releases, Arch, Digest, Download, Os, Plan, Planned, Platform, Release, ReleaseData};
use crate::runtime::lock::{Format, Role};
use crate::runtime::resolve::{Error, Session};

// ---- python ----

const PBS: &str = "https://github.com/astral-sh/python-build-standalone/releases/download";
pub(crate) const PBS_LATEST: &str = "https://raw.githubusercontent.com/astral-sh/python-build-standalone/latest-release/latest-release.json";

fn pbs_sums(tag: &str) -> String {
    format!("{PBS}/{tag}/SHA256SUMS")
}

pub(super) fn python_release(spec: &Spec, s: &mut Session) -> Result<Release, Error> {
    let release = |version: &str, tag: &str| Release { version: version.to_string(), data: ReleaseData::Python { tag: tag.to_string() } };
    if let Some(v) = spec.exact(3) {
        if let Some((_, tag)) = python_releases::RELEASES.iter().find(|(known, _)| *known == v) {
            return Ok(release(v, tag));
        }
    }
    // Newer than the map, or a prefix: the latest release may carry a newer patch.
    let latest = s.json(PBS_LATEST)?;
    let tag = latest
        .get("tag")
        .and_then(|t| t.as_str())
        .filter(|t| t.len() == 8 && t.bytes().all(|b| b.is_ascii_digit()))
        .ok_or_else(|| Error::upstream(PBS_LATEST, "has no 8-digit release tag"))?
        .to_string();
    let sums_url = pbs_sums(&tag);
    let sums = s.text(&sums_url)?;
    let marker = format!("+{tag}-");
    let mut versions: Vec<(String, String)> = python_releases::RELEASES.iter().map(|(v, t)| (v.to_string(), t.to_string())).collect();
    for line in sums.lines() {
        let Some(name) = line.split_whitespace().nth(1) else { continue };
        let Some(rest) = name.strip_prefix("cpython-") else { continue };
        let Some((version, _)) = rest.split_once(&marker) else { continue };
        versions.retain(|(v, _)| v != version);
        versions.push((version.to_string(), tag.clone()));
    }
    let chosen = spec
        .pick(versions.iter().map(|(v, _)| v.as_str()))
        .ok_or_else(|| Error::version("python", spec, "python-build-standalone has no such CPython build (Stack's map covers 3.9 and later)"))?;
    let tag = &versions.iter().find(|(v, _)| v == chosen).expect("picked from the list").1;
    Ok(release(chosen, tag))
}

fn python_url(version: &str, tag: &str, p: Platform) -> String {
    format!("{PBS}/{tag}/cpython-{version}+{tag}-{}-install_only.tar.gz", p.triple())
}

pub(super) fn check_python_pin(pin: &crate::runtime::lock::Pin, tag: &str) -> Result<(), String> {
    if tag.len() != 8 || !tag.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("python build tag {tag:?} is not 8 digits"));
    }
    for t in &pin.targets {
        let p = Platform::parse(&t.platform)?;
        let want = python_url(&pin.resolved, tag, p);
        if t.artifacts.iter().map(|a| a.url.as_str()).ne([want.as_str()]) {
            return Err(format!("target {} is not python {} from build {tag} ({want})", t.platform, pin.resolved));
        }
    }
    Ok(())
}

pub(super) fn python_plan(release: &Release, p: Platform) -> Result<Planned, Error> {
    let ReleaseData::Python { tag } = &release.data else { unreachable!("a python release carries its tag") };
    let asset = format!("cpython-{}+{tag}-{}-install_only.tar.gz", release.version, p.triple());
    let url = python_url(&release.version, tag, p);
    let digest = Digest::Listed { url: pbs_sums(tag), file: asset };
    Ok(Planned::Plan(Plan::new(&["bin"], vec![Download::archive(url, Format::TarGz, 1, digest)])))
}

// ---- node ----

pub(crate) const NODE_INDEX: &str = "https://nodejs.org/dist/index.json";

pub(super) fn node_release(spec: &Spec, s: &mut Session) -> Result<Release, Error> {
    let index = s.json(NODE_INDEX)?;
    let rows = index.as_array().ok_or_else(|| Error::upstream(NODE_INDEX, "is not a list"))?;
    let mut releases = Vec::new();
    for row in rows {
        let (Some(v), Some(files)) = (row.get("version").and_then(|v| v.as_str()), row.get("files").and_then(|f| f.as_array())) else {
            return Err(Error::upstream(NODE_INDEX, "has a release without version or files"));
        };
        let Some(v) = v.strip_prefix('v') else { return Err(Error::upstream(NODE_INDEX, format!("version {v:?} lacks its v"))) };
        releases.push((v.to_string(), files.iter().filter_map(|f| f.as_str().map(String::from)).collect::<Vec<_>>()));
    }
    let chosen = spec.pick(releases.iter().map(|(v, _)| v.as_str())).ok_or_else(|| Error::version("node", spec, "nodejs.org lists no such release"))?;
    let (version, files) = releases.iter().find(|(v, _)| v == chosen).expect("picked from the list").clone();
    Ok(Release { version, data: ReleaseData::Node { files } })
}

pub(super) fn node_plan(release: &Release, p: Platform) -> Result<Planned, Error> {
    let ReleaseData::Node { files } = &release.data else { unreachable!("a node release carries its files") };
    let (file, asset) = match (p.os, p.arch, p.musl) {
        (Os::Macos, Arch::Arm64, _) => ("osx-arm64-tar", "darwin-arm64"),
        (Os::Macos, Arch::X64, _) => ("osx-x64-tar", "darwin-x64"),
        (Os::Linux, Arch::X64, false) => ("linux-x64", "linux-x64"),
        (Os::Linux, Arch::Arm64, false) => ("linux-arm64", "linux-arm64"),
        (Os::Linux, Arch::X64, true) => ("linux-x64-musl", "linux-x64-musl"),
        (Os::Linux, Arch::Arm64, true) => return Ok(Planned::Unsupported("nodejs.org publishes no official linux-arm64-musl build".into())),
    };
    let v = &release.version;
    if !files.iter().any(|f| f == file) {
        return Ok(Planned::Unsupported(format!("nodejs.org publishes no {asset} build of node {v}")));
    }
    let name = format!("node-v{v}-{asset}.tar.gz");
    let digest = Digest::Listed { url: format!("https://nodejs.org/dist/v{v}/SHASUMS256.txt"), file: name.clone() };
    let url = format!("https://nodejs.org/dist/v{v}/{name}");
    Ok(Planned::Plan(Plan::new(&["bin"], vec![Download::archive(url, Format::TarGz, 1, digest)])))
}

// ---- go ----

pub(crate) const GO_INDEX: &str = "https://go.dev/dl/?mode=json&include=all";

/// One archive in go.dev's index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GoFile {
    pub filename: String,
    pub os: String,
    pub arch: String,
    pub sha256: String,
    pub size: u64,
}

pub(super) fn go_release(spec: &Spec, s: &mut Session) -> Result<Release, Error> {
    let index = s.json(GO_INDEX)?;
    let rows = index.as_array().ok_or_else(|| Error::upstream(GO_INDEX, "is not a list"))?;
    let mut versions = Vec::new();
    for row in rows {
        let v = row.get("version").and_then(|v| v.as_str()).and_then(|v| v.strip_prefix("go"));
        let Some(v) = v else { return Err(Error::upstream(GO_INDEX, "has a release without a go version")) };
        versions.push((v.to_string(), row));
    }
    let chosen = spec.pick(versions.iter().map(|(v, _)| v.as_str())).ok_or_else(|| Error::version("go", spec, "go.dev lists no such release"))?;
    let row = versions.iter().find(|(v, _)| v == chosen).expect("picked from the list").1;
    let mut files = Vec::new();
    for f in row.get("files").and_then(|f| f.as_array()).into_iter().flatten() {
        let field = |k: &str| f.get(k).and_then(|v| v.as_str()).unwrap_or_default().to_string();
        if field("kind") != "archive" {
            continue;
        }
        let sha256 = super::checksum::sha256(&field("sha256"))
            .map_err(|why| Error::upstream(GO_INDEX, format!("{}: {why}", field("filename"))))?;
        let size = f.get("size").and_then(|v| v.as_u64()).filter(|n| *n > 0);
        let Some(size) = size else { return Err(Error::upstream(GO_INDEX, format!("{}: no size", field("filename")))) };
        files.push(GoFile { filename: field("filename"), os: field("os"), arch: field("arch"), sha256, size });
    }
    Ok(Release { version: chosen.to_string(), data: ReleaseData::Go { files } })
}

pub(super) fn go_plan(release: &Release, p: Platform) -> Result<Planned, Error> {
    let ReleaseData::Go { files } = &release.data else { unreachable!("a go release carries its files") };
    if p.musl {
        return Ok(Planned::Unsupported("go.dev publishes no musl build".into()));
    }
    let name = format!("go{}.{}-{}.tar.gz", release.version, p.go_os(), p.go_arch());
    let found: Vec<&GoFile> = files.iter().filter(|f| f.filename == name).collect();
    let file = match found.as_slice() {
        [] => return Ok(Planned::Unsupported(format!("go.dev lists no {name}"))),
        [one] if one.os == p.go_os() && one.arch == p.go_arch() => *one,
        [_] => return Err(Error::upstream(GO_INDEX, format!("{name} is listed for another platform"))),
        _ => return Err(Error::upstream(GO_INDEX, format!("{name} is listed more than once"))),
    };
    let digest = Digest::Known { sha256: file.sha256.clone(), size: Some(file.size) };
    let url = format!("https://dl.google.com/go/{name}");
    Ok(Planned::Plan(Plan::new(&["bin"], vec![Download::archive(url, Format::TarGz, 1, digest)]).env("GOROOT", "{entry}")))
}

// ---- rust ----

const RUST_DIST: &str = "https://static.rust-lang.org/dist";
/// What a merged Rust toolchain keeps of each component (after strip 2): all
/// but `manifest.in`, which every component has and which would collide.
const RUST_INCLUDE: [&str; 5] = ["bin", "etc", "lib", "libexec", "share"];
const RUST_COMPONENTS: [&str; 5] = ["rustc", "cargo", "rust-std", "rustfmt-preview", "clippy-preview"];

/// Whether `url` is `https://static.rust-lang.org/dist/<YYYY-MM-DD>/<file>` exactly: parsed,
/// with no user, port, query or fragment, and the real last path segment equal to `file`.
pub(crate) fn rust_dist_url(url: &str, file: &str) -> bool {
    let Ok(u) = url::Url::parse(url) else { return false };
    let segments: Option<Vec<&str>> = u.path_segments().map(Iterator::collect);
    let date = |d: &str| d.len() == 10 && d.bytes().enumerate().all(|(i, b)| if i == 4 || i == 7 { b == b'-' } else { b.is_ascii_digit() });
    u.scheme() == "https"
        && u.host_str() == Some("static.rust-lang.org")
        && u.port().is_none()
        && u.username().is_empty()
        && u.password().is_none()
        && u.query().is_none()
        && u.fragment().is_none()
        && matches!(segments.as_deref(), Some(["dist", d, f]) if date(d) && *f == file)
}

pub(crate) fn rust_manifest_url(channel: &str) -> String {
    format!("{RUST_DIST}/channel-rust-{channel}.toml")
}

pub(super) fn rust_release(spec: &Spec, s: &mut Session) -> Result<Release, Error> {
    let channel = match spec {
        Spec::Latest => "stable".to_string(),
        Spec::Numeric { parts, .. } if parts.len() == 1 => "stable".to_string(),
        Spec::Numeric { text, .. } | Spec::Exact(text) => text.clone(),
    };
    let url = rust_manifest_url(&channel);
    let Some(text) = s.text_opt(&url)? else {
        return Err(Error::version("rust", spec, "static.rust-lang.org has no channel manifest for it"));
    };
    let manifest: toml::Table = toml::from_str(&text).map_err(|e| Error::upstream(&url, e.message().to_string()))?;
    let version = manifest
        .get("pkg")
        .and_then(|p| p.get("rust"))
        .and_then(|r| r.get("version"))
        .and_then(|v| v.as_str())
        .and_then(|v| v.split_whitespace().next())
        .ok_or_else(|| Error::upstream(&url, "has no pkg.rust.version"))?
        .to_string();
    if !spec.admits(&version) {
        return Err(Error::version("rust", spec, format!("the {channel} channel is rust {version}")));
    }
    Ok(Release { version, data: ReleaseData::Rust { manifest } })
}

pub(super) fn rust_plan(release: &Release, p: Platform) -> Result<Planned, Error> {
    let ReleaseData::Rust { manifest } = &release.data else { unreachable!("a rust release carries its manifest") };
    let url_of = rust_manifest_url(&release.version);
    let triple = p.triple();
    let mut downloads = Vec::new();
    for component in RUST_COMPONENTS {
        let target = manifest.get("pkg").and_then(|p| p.get(component)).and_then(|c| c.get("target")).and_then(|t| t.get(triple));
        let Some(target) = target.filter(|t| t.get("available").and_then(|a| a.as_bool()) == Some(true)) else {
            // The two developer tools are optional on older releases and niche targets.
            if component.ends_with("-preview") {
                continue;
            }
            return Ok(Planned::Unsupported(format!("rust {} has no {component} for {triple}", release.version)));
        };
        let url = target.get("url").and_then(|u| u.as_str()).unwrap_or_default();
        let name = component.strip_suffix("-preview").unwrap_or(component);
        let file = format!("{name}-{}-{triple}.tar.gz", release.version);
        if !rust_dist_url(url, &file) {
            return Err(Error::upstream(&url_of, format!("{component} for {triple} has an unexpected url {url:?}")));
        }
        let hash = target.get("hash").and_then(|h| h.as_str()).unwrap_or_default();
        let sha256 = super::checksum::sha256(hash).map_err(|why| Error::upstream(&url_of, format!("{component} for {triple}: {why}")))?;
        downloads.push(Download {
            role: Role::Component,
            url: url.to_string(),
            format: Format::TarGz,
            strip: 2,
            include: RUST_INCLUDE.iter().map(|s| s.to_string()).collect(),
            name: None,
            digest: Digest::Known { sha256, size: None },
        });
    }
    Ok(Planned::Plan(Plan::new(&["bin"], downloads).env("CARGO_HOME", "{state}")))
}

// ---- cockroach ----

pub(crate) const COCKROACH_INDEX: &str = "https://raw.githubusercontent.com/cockroachdb/docs/main/src/current/_data/releases.yml";

pub(super) fn cockroach_release(spec: &Spec, s: &mut Session) -> Result<Release, Error> {
    if let Some(v) = spec.exact(3) {
        return Ok(Release::plain(v));
    }
    let text = s.text(COCKROACH_INDEX)?;
    let versions = cockroach_versions(&text);
    let chosen = spec.pick(versions.iter().map(String::as_str)).ok_or_else(|| Error::version("cockroach", spec, "CockroachDB lists no such production release"))?;
    Ok(Release::plain(chosen))
}

/// Production releases in CockroachDB's `releases.yml`, without withdrawn and Cloud-only ones.
/// Read line by line: each release starts at `- release_name:` and its fields are indented.
pub(crate) fn cockroach_versions(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current: Option<(String, bool, bool)> = None;
    let finish = |c: Option<(String, bool, bool)>, out: &mut Vec<String>| {
        if let Some((name, production, excluded)) = c {
            if production && !excluded {
                if let Some(v) = name.strip_prefix('v').filter(|v| super::version::numeric(v).is_some()) {
                    out.push(v.to_string());
                }
            }
        }
    };
    for line in text.lines() {
        if let Some(name) = line.strip_prefix("- release_name:") {
            finish(current.take(), &mut out);
            current = Some((name.trim().trim_matches(['"', '\'']).to_string(), false, false));
            continue;
        }
        let Some(c) = current.as_mut() else { continue };
        match line.trim_end() {
            "  release_type: Production" => c.1 = true,
            "  withdrawn: true" | "  cloud_only: true" => c.2 = true,
            _ => {}
        }
    }
    finish(current, &mut out);
    out
}

pub(super) fn cockroach_plan(release: &Release, p: Platform) -> Result<Planned, Error> {
    let suffix = match (p.os, p.arch, p.musl) {
        (_, _, true) => return Ok(Planned::Unsupported("CockroachDB's Linux builds are linked against glibc".into())),
        (Os::Macos, Arch::Arm64, _) => "darwin-11.0-arm64",
        (Os::Macos, Arch::X64, _) => "darwin-10.9-amd64",
        (Os::Linux, Arch::X64, _) => "linux-amd64",
        (Os::Linux, Arch::Arm64, _) => "linux-arm64",
    };
    let name = format!("cockroach-v{}.{suffix}.tgz", release.version);
    let url = format!("https://binaries.cockroachdb.com/{name}");
    let digest = Digest::Listed { url: format!("{url}.sha256sum"), file: name };
    Ok(Planned::Plan(Plan::new(&["."], vec![Download::archive(url, Format::TarGz, 1, digest)])))
}
