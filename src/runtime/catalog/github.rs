//! Recipes for tools released on GitHub: uv, pnpm, bun, jq, fnox, nats-server and SpiceDB.
//!
//! None of this calls the GitHub API (60 unauthenticated requests an hour, shared per address).
//! `latest` is the target of the `releases/latest` redirect, a prefix is answered from the
//! repository's tags as Git serves them (`info/refs`), and an exact version needs neither.
//! Assets and checksum files come from `releases/download/<tag>/`.

use super::version::{numeric, Spec};
use super::{base64_decode, Arch, Digest, Download, Os, Plan, Planned, Platform, Recipe, Release, ReleaseData};
use crate::runtime::lock::{rel_path, Format, Role};
use crate::runtime::resolve::{Error, Session};
use std::collections::BTreeMap;

/// The repository and how its tags name versions.
fn repo(recipe: Recipe) -> (&'static str, &'static str) {
    match recipe {
        Recipe::Uv => ("astral-sh/uv", ""),
        Recipe::Pnpm => ("pnpm/pnpm", "v"),
        Recipe::Bun => ("oven-sh/bun", "bun-v"),
        Recipe::Jq => ("jqlang/jq", "jq-"),
        Recipe::Fnox => ("jdx/fnox", "v"),
        Recipe::Nats => ("nats-io/nats-server", "v"),
        Recipe::Spicedb => ("authzed/spicedb", "v"),
        other => unreachable!("{} is not released on GitHub", other.name()),
    }
}

pub(crate) fn tags_url(repo: &str) -> String {
    format!("https://github.com/{repo}.git/info/refs?service=git-upload-pack")
}

pub(crate) fn latest_url(repo: &str) -> String {
    format!("https://github.com/{repo}/releases/latest")
}

fn download_url(repo: &str, tag: &str, file: &str) -> String {
    format!("https://github.com/{repo}/releases/download/{tag}/{file}")
}

/// Tag names in a Git smart-HTTP ref advertisement (peeled `^{}` entries folded in).
pub(crate) fn tags(advertisement: &str) -> Vec<String> {
    let mut out: Vec<String> = advertisement
        .split('\n')
        .filter_map(|line| line.split_once(" refs/tags/").map(|(_, rest)| rest))
        .map(|rest| rest.split('\0').next().unwrap_or_default())
        .map(|tag| tag.strip_suffix("^{}").unwrap_or(tag).to_string())
        .filter(|tag| !tag.is_empty())
        .collect();
    out.sort();
    out.dedup();
    out
}

/// The exact version `spec` means for a GitHub-released tool.
pub(crate) fn version(recipe: Recipe, spec: &Spec, s: &mut Session) -> Result<String, Error> {
    let (repo, prefix) = repo(recipe);
    if let Some(v) = spec.exact(3) {
        return Ok(v.to_string());
    }
    if *spec == Spec::Latest {
        let url = latest_url(repo);
        let location = s.location(&url)?;
        let tag = location
            .strip_prefix(&format!("https://github.com/{repo}/releases/tag/"))
            .ok_or_else(|| Error::upstream(&url, "does not redirect to a release tag"))?;
        let v = tag.strip_prefix(prefix).filter(|v| Spec::parse(v).is_ok()).ok_or_else(|| Error::upstream(&url, format!("latest release tag {tag:?} is not {prefix}<version>")))?;
        return Ok(v.to_string());
    }
    let text = s.text(&tags_url(repo))?;
    let versions: Vec<String> = tags(&text).into_iter().filter_map(|t| t.strip_prefix(prefix).map(String::from)).collect();
    spec.pick(versions.iter().map(String::as_str))
        .map(String::from)
        .ok_or_else(|| Error::version(recipe.name(), spec, format!("{repo} has no matching release tag")))
}

pub(super) fn release(recipe: Recipe, spec: &Spec, s: &mut Session) -> Result<Release, Error> {
    Ok(Release::plain(version(recipe, spec, s)?))
}

pub(super) fn plan(recipe: Recipe, release: &Release, p: Platform) -> Result<Planned, Error> {
    let (repo, prefix) = repo(recipe);
    let v = &release.version;
    let tag = format!("{prefix}{v}");
    let listed = |sums: &str, file: &str| Digest::Listed { url: download_url(repo, &tag, sums), file: file.to_string() };
    let (go_os, go_arch) = (p.go_os(), p.go_arch());
    let plan = match recipe {
        Recipe::Uv => {
            let asset = format!("uv-{}.tar.gz", p.triple());
            Plan::new(&["."], vec![Download::archive(download_url(repo, &tag, &asset), Format::TarGz, 1, listed("sha256.sum", &asset))])
        }
        Recipe::Bun => {
            let arch = match p.arch {
                Arch::X64 => "x64",
                Arch::Arm64 => "aarch64",
            };
            let musl = if p.musl { "-musl" } else { "" };
            let baseline = if p.baseline { "-baseline" } else { "" };
            let asset = format!("bun-{go_os}-{arch}{musl}{baseline}.zip");
            Plan::new(&["."], vec![Download::archive(download_url(repo, &tag, &asset), Format::Zip, 1, listed("SHASUMS256.txt", &asset))])
        }
        // Static binaries: the Linux build serves musl too.
        Recipe::Jq => {
            let os = match p.os {
                Os::Macos => "macos",
                Os::Linux => "linux",
            };
            let asset = format!("jq-{os}-{go_arch}");
            Plan::new(&["."], vec![Download::bin(download_url(repo, &tag, &asset), "jq", listed("sha256sum.txt", &asset))])
        }
        Recipe::Nats => {
            let asset = format!("nats-server-v{v}-{go_os}-{go_arch}.tar.gz");
            Plan::new(&["."], vec![Download::archive(download_url(repo, &tag, &asset), Format::TarGz, 1, listed("SHA256SUMS", &asset))])
        }
        Recipe::Spicedb => {
            let asset = format!("spicedb_{v}_{go_os}_{go_arch}.tar.gz");
            Plan::new(&["."], vec![Download::archive(download_url(repo, &tag, &asset), Format::TarGz, 0, listed("checksums.txt", &asset))])
        }
        Recipe::Pnpm => return Ok(pnpm_plan(repo, &tag, v, p)),
        other => unreachable!("{} has its own plan", other.name()),
    };
    Ok(Planned::Plan(plan))
}

/// pnpm publishes no checksums, and its asset names changed at 11: raw executables before,
/// `.tar.gz` archives (the executable and its `dist/`) from then on.
fn pnpm_plan(repo: &str, tag: &str, v: &str, p: Platform) -> Planned {
    let major = numeric(v).and_then(|parts| parts.first().copied());
    let arch = match p.arch {
        Arch::X64 => "x64",
        Arch::Arm64 => "arm64",
    };
    match major {
        Some(m) if m >= 11 => {
            let musl = if p.musl { "-musl" } else { "" };
            let asset = format!("pnpm-{}-{arch}{musl}.tar.gz", p.go_os());
            Planned::Plan(Plan::new(&["."], vec![Download::archive(download_url(repo, tag, &asset), Format::TarGz, 0, Digest::Computed)]))
        }
        Some(10) => {
            let os = match (p.os, p.musl) {
                (Os::Macos, _) => "macos",
                (Os::Linux, false) => "linux",
                (Os::Linux, true) => "linuxstatic",
            };
            let asset = format!("pnpm-{os}-{arch}");
            Planned::Plan(Plan::new(&["."], vec![Download::bin(download_url(repo, tag, &asset), "pnpm", Digest::Computed)]))
        }
        _ => Planned::Unsupported(format!("Stack's catalog has standalone pnpm builds from pnpm 10 on, not {v}")),
    }
}

// ---- fnox ----

/// What fnox's release attestation (`packslip.sigstore.json`) says: the digest and size of
/// every release asset, the commit the release was built from, and the skills it ships.
///
/// The attestation's signature is not checked here; like a checksum file, it is trusted as
/// served over HTTPS by the release, and its digests are what the lock commits to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Packslip {
    pub commit: String,
    /// Source-tree paths of the skills (`skills/fnox`).
    pub skills: Vec<String>,
    /// Asset name to (SHA-256, size).
    pub assets: BTreeMap<String, (String, u64)>,
}

pub(crate) fn packslip_url(version: &str) -> String {
    download_url("jdx/fnox", &format!("v{version}"), "packslip.sigstore.json")
}

pub(super) fn fnox_release(spec: &Spec, s: &mut Session) -> Result<Release, Error> {
    let version = version(Recipe::Fnox, spec, s)?;
    let url = packslip_url(&version);
    let text = s.text(&url)?;
    let packslip = parse_packslip(&text, &version).map_err(|why| Error::upstream(&url, why))?;
    Ok(Release { version, data: ReleaseData::Fnox(packslip) })
}

pub(crate) fn parse_packslip(text: &str, version: &str) -> Result<Packslip, String> {
    let bundle: serde_json::Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    let envelope = bundle.get("dsseEnvelope").ok_or("no dsseEnvelope")?;
    if envelope.get("payloadType").and_then(|t| t.as_str()) != Some("application/vnd.in-toto+json") {
        return Err("the envelope's payload is not an in-toto statement".into());
    }
    let payload = envelope.get("payload").and_then(|p| p.as_str()).and_then(base64_decode).ok_or("the envelope's payload is not base64")?;
    let statement: serde_json::Value = serde_json::from_slice(&payload).map_err(|e| format!("statement: {e}"))?;
    if statement.get("predicateType").and_then(|t| t.as_str()) != Some("https://packslip.dev/release/v1") {
        return Err("the statement is not a packslip release".into());
    }
    let predicate = statement.get("predicate").ok_or("the statement has no predicate")?;
    let field = |v: &serde_json::Value, k: &str| v.get(k).and_then(|x| x.as_str()).map(String::from);
    if field(predicate, "version").as_deref() != Some(version) {
        return Err(format!("the attestation is not for fnox {version}"));
    }
    let source = predicate.get("source").ok_or("the predicate has no source")?;
    if field(source, "tag").as_deref() != Some(&format!("v{version}")) {
        return Err(format!("the attestation's source is not tag v{version}"));
    }
    let commit = field(source, "commit").filter(|c| c.len() == 40 && c.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())).ok_or("the source commit is not a full lowercase SHA-1")?;
    let mut digests = BTreeMap::new();
    for subject in statement.get("subject").and_then(|s| s.as_array()).into_iter().flatten() {
        let name = field(subject, "name").ok_or("a subject has no name")?;
        let sha = subject.get("digest").and_then(|d| field(d, "sha256")).ok_or_else(|| format!("{name} has no sha256"))?;
        let sha = super::checksum::sha256(&sha).map_err(|why| format!("{name}: {why}"))?;
        if digests.insert(name.clone(), sha).is_some() {
            return Err(format!("{name} is attested twice"));
        }
    }
    let mut assets = BTreeMap::new();
    for a in predicate.get("artifacts").and_then(|a| a.as_array()).into_iter().flatten() {
        let name = field(a, "name").ok_or("an artifact has no name")?;
        let size = a.get("size").and_then(|s| s.as_u64()).filter(|s| *s > 0).ok_or_else(|| format!("{name} has no size"))?;
        if field(a, "url").as_deref() != Some(&download_url("jdx/fnox", &format!("v{version}"), &name)) {
            return Err(format!("{name} is not attested at its release download URL"));
        }
        let sha = digests.get(&name).ok_or_else(|| format!("{name} has no subject digest"))?;
        if assets.insert(name.clone(), (sha.clone(), size)).is_some() {
            return Err(format!("{name} is listed twice"));
        }
    }
    let mut skills = Vec::new();
    for r in predicate.get("resources").and_then(|r| r.as_array()).into_iter().flatten() {
        if field(r, "kind").as_deref() == Some("skill") {
            let path = field(r, "repo").ok_or("a skill resource has no repo path")?;
            if rel_path(&path, false).is_err() || !path.starts_with("skills/") {
                return Err(format!("skill path {path:?} is not under skills/"));
            }
            skills.push(path);
        }
    }
    skills.sort();
    skills.dedup();
    Ok(Packslip { commit, skills, assets })
}

pub(super) fn fnox_plan(release: &Release, p: Platform) -> Result<Planned, Error> {
    let ReleaseData::Fnox(packslip) = &release.data else { unreachable!("a fnox release carries its attestation") };
    let v = &release.version;
    let asset = format!("fnox-{}.tar.gz", p.triple());
    let Some((sha256, size)) = packslip.assets.get(&asset) else {
        return Ok(Planned::Unsupported(format!("fnox {v} attests no {asset}")));
    };
    let main = Download::archive(
        download_url("jdx/fnox", &format!("v{v}"), &asset),
        Format::TarGz,
        0,
        Digest::Known { sha256: sha256.clone(), size: Some(*size) },
    );
    let mut plan = Plan::new(&["."], vec![main]);
    if !packslip.skills.is_empty() {
        // The release archives hold only the binary; the skills are in the source tree. The
        // archive of the release commit is generated by GitHub and has no published digest.
        plan.downloads.push(Download {
            role: Role::Skills,
            url: format!("https://github.com/jdx/fnox/archive/{}.tar.gz", packslip.commit),
            format: Format::TarGz,
            strip: 1,
            include: packslip.skills.clone(),
            name: None,
            digest: Digest::Computed,
        });
        plan.skills_dir = Some("skills".into());
    }
    Ok(Planned::Plan(plan))
}
