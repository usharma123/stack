//! The generic verified artifact: a tool the catalog does not know, declared in `stack.toml`
//! by where its release lives (`github = "owner/repo"` and an `asset` name, or a `url`), an exact
//! version, and how its archive unpacks (`strip`, `bin`).
//!
//! Templates may use `{version}`, `{os}` (`darwin`, `linux`), `{arch}` (`amd64`, `arm64`) and
//! `{triple}` (`aarch64-apple-darwin`, `x86_64-unknown-linux-gnu`, `...-musl`). The format comes
//! from the file name: `.tar.gz` or `.tgz`, `.zip`, and anything else is a raw executable written
//! as the first `bin` entry (or the tool's name). Nothing upstream publishes a checksum Stack
//! knows how to find, so every artifact is downloaded and hashed (`checksum = "computed"`), and a
//! download that does not exist means the platform is not supported.
//!
//! A `github` release's tag is found once, from the repository's tags: `v<version>` if it
//! exists, else `<version>`. Every platform's asset is under that one tag, and the pin records
//! it. Asset names are placed in the URL as one percent-encoded path segment, and may not hold
//! `/`, `?`, `#` or control characters; a `url` template may not hold `#`, a user, or control
//! characters.

use super::github;
use super::version::Spec;
use super::{Digest, Download, Plan, Planned, Platform};
use crate::runtime::lock::{rel_path, ArtifactSpec, Format};
use crate::runtime::resolve::{Error, Session};

const PLACEHOLDERS: [&str; 4] = ["{version}", "{os}", "{arch}", "{triple}"];

/// Refuses a declaration that could never resolve, or could reach a different file than it
/// names.
pub(crate) fn validate(name: &str, spec: &ArtifactSpec) -> Result<(), Error> {
    let bad = |why: String| Err(Error::Invalid(format!("tools.{name}: {why}")));
    match (&spec.github, &spec.url) {
        (Some(repo), None) => {
            let ok = repo.split('/').count() == 2
                && repo.split('/').all(|p| !p.is_empty() && p != "." && p != ".." && p.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')));
            if !ok {
                return bad(format!("github = {repo:?} is not owner/repo"));
            }
            match &spec.asset {
                None => return bad("github needs an asset".into()),
                Some(a) if a.is_empty() || a.contains(['/', '?', '#', '\\']) || a.chars().any(char::is_control) => {
                    return bad(format!("asset = {a:?} is not a file name (no /, ?, # or control characters)"))
                }
                Some(_) => {}
            }
        }
        (None, Some(url)) => {
            if url.contains('#') || url.chars().any(|c| c.is_control() || c == ' ') {
                return bad(format!("url = {url:?} may not hold #, spaces or control characters"));
            }
            if let Some(a) = &spec.asset {
                if a.is_empty() || a.contains(['/', '?', '#', '\\']) || a.chars().any(char::is_control) {
                    return bad(format!("asset = {a:?} is not a file name (no /, ?, # or control characters)"));
                }
            }
            // With every placeholder filled, it must be an https URL with a host and no user.
            let probe = url.replace("{version}", "1.0.0").replace("{os}", "linux").replace("{arch}", "amd64").replace("{triple}", "x86_64-unknown-linux-gnu");
            match url::Url::parse(&probe) {
                Ok(u) if u.scheme() == "https" && u.host_str().is_some() && u.username().is_empty() && u.password().is_none() => {}
                _ => return bad(format!("url = {url:?} is not an https URL")),
            }
        }
        _ => return bad("declare exactly one of github and url".into()),
    }
    for t in [&spec.url, &spec.asset].into_iter().flatten() {
        placeholders(t).map_err(|why| Error::Invalid(format!("tools.{name}: {why}")))?;
    }
    for b in &spec.bin {
        rel_path(b, true).map_err(|why| Error::Invalid(format!("tools.{name}: bin {b:?} {why}")))?;
    }
    format_of(&file_name(spec)).map_err(|why| Error::Invalid(format!("tools.{name}: {why}")))?;
    Ok(())
}

fn placeholders(template: &str) -> Result<(), String> {
    let mut rest = template;
    while let Some(i) = rest.find(['{', '}']) {
        let tail = &rest[i..];
        let Some(p) = PLACEHOLDERS.iter().find(|p| tail.starts_with(**p)) else {
            return Err(format!("{template:?} uses a placeholder other than {}", PLACEHOLDERS.join(", ")));
        };
        rest = &tail[p.len()..];
    }
    Ok(())
}

/// The exact version a generic artifact names: it is never looked up.
pub(crate) fn version(name: &str, requested: &str) -> Result<String, Error> {
    match Spec::parse(requested).map_err(|why| Error::Invalid(format!("tools.{name}: {why}")))? {
        Spec::Latest | Spec::NodeRange { .. } => Err(Error::Invalid(format!("tools.{name}: a verified artifact needs an exact version, not {requested}"))),
        Spec::Numeric { text, .. } | Spec::Exact(text) => Ok(text),
    }
}

/// The release tag of a `github` artifact at `version`: `v<version>`, else `<version>`, as the
/// repository's tags have it. `None` for a `url` artifact.
pub(crate) fn tag(name: &str, spec: &ArtifactSpec, version: &str, s: &mut Session) -> Result<Option<String>, Error> {
    let Some(repo) = &spec.github else { return Ok(None) };
    let text = s.text(&github::tags_url(repo))?;
    let tags = github::tags(&text);
    [format!("v{version}"), version.to_string()]
        .into_iter()
        .find(|t| tags.contains(t))
        .map(Some)
        .ok_or_else(|| Error::Version { tool: name.to_string(), requested: version.to_string(), why: format!("{repo} has no tag v{version} or {version}") })
}

/// The file name template: the asset, else the last path segment of the URL as parsed, so a
/// query (`?download=1`) or anything after it plays no part in the format.
fn file_name(spec: &ArtifactSpec) -> String {
    match (&spec.asset, &spec.url) {
        (Some(a), _) => a.clone(),
        (None, Some(u)) => url_file(u),
        (None, None) => String::new(),
    }
}

/// The last path segment of `url` (placeholders kept as written): empty when the URL has no
/// path, so a host name (`download.example.zip?v=1`) is never read as a file name.
fn url_file(url: &str) -> String {
    let before = url.split(['?', '#']).next().unwrap_or_default();
    let rest = before.split_once("://").map_or(before, |(_, rest)| rest);
    match rest.split_once('/') {
        Some((_, path)) => path.rsplit('/').next().unwrap_or_default().to_string(),
        None => String::new(),
    }
}

/// The URL `spec`'s artifact has on `platform` at `version` (under `tag` for `github`), or why
/// there is none.
fn artifact_url(spec: &ArtifactSpec, version: &str, tag: Option<&str>, p: Platform) -> Result<String, String> {
    let file = fill(&file_name(spec), version, p);
    match (&spec.github, &spec.url, tag) {
        (Some(repo), _, Some(tag)) => Ok(release_url(repo, tag, &file)),
        (None, Some(url), None) => {
            let filled = fill(url, version, p);
            match &spec.asset {
                // The URL names a directory; the asset is its file, encoded as one segment.
                Some(_) => {
                    let mut u = url::Url::parse(&filled).map_err(|e| e.to_string())?;
                    u.path_segments_mut().map_err(|_| "url has no path".to_string())?.pop_if_empty().push(&file);
                    Ok(u.to_string())
                }
                None => Ok(filled),
            }
        }
        _ => Err("a github artifact needs its tag, a url artifact none".into()),
    }
}

/// See `catalog::check_pin`.
pub(crate) fn check_pin(pin: &crate::runtime::lock::Pin, spec: &ArtifactSpec, tag: Option<&str>) -> Result<(), String> {
    match (&spec.github, tag) {
        (Some(_), Some(tag)) if tag == pin.resolved || tag == format!("v{}", pin.resolved) => {}
        (Some(_), Some(tag)) => return Err(format!("tag {tag:?} is not {0} or v{0}", pin.resolved)),
        (Some(_), None) => return Err("a github artifact needs its release tag".into()),
        (None, Some(_)) => return Err("only a github artifact takes a release tag".into()),
        (None, None) => {}
    }
    for t in &pin.targets {
        let p = Platform::parse(&t.platform)?;
        let want = artifact_url(spec, &pin.resolved, tag, p)?;
        if t.artifacts.iter().map(|a| a.url.as_str()).ne([want.as_str()]) {
            return Err(format!("target {} is not {want}", t.platform));
        }
    }
    Ok(())
}

fn format_of(file: &str) -> Result<Format, String> {
    let lower = file.to_ascii_lowercase();
    if lower.ends_with(".tar.gz") || lower.ends_with(".tgz") {
        Ok(Format::TarGz)
    } else if lower.ends_with(".zip") {
        Ok(Format::Zip)
    } else if [".tar.xz", ".txz", ".tar.bz2", ".tbz2", ".tar.zst", ".tar", ".7z", ".gz", ".xz"].iter().any(|ext| lower.ends_with(ext)) {
        Err(format!("{file:?} is packed in a format Stack does not unpack (use .tar.gz, .zip or a raw executable)"))
    } else {
        Ok(Format::Bin)
    }
}

fn fill(template: &str, version: &str, p: Platform) -> String {
    template.replace("{version}", version).replace("{os}", p.go_os()).replace("{arch}", p.go_arch()).replace("{triple}", p.triple())
}

/// `https://github.com/<owner>/<repo>/releases/download/<tag>/<file>`, every part one
/// percent-encoded path segment.
pub(crate) fn release_url(repo: &str, tag: &str, file: &str) -> String {
    let mut u = url::Url::parse("https://github.com/").expect("a valid base");
    u.path_segments_mut().expect("a base with a path").pop_if_empty().extend(repo.split('/')).extend(["releases", "download", tag, file]);
    u.to_string()
}

/// `spec` at `version` (under `tag` for `github`) on `platform`: finds the download and hashes
/// it.
pub(crate) fn plan(name: &str, spec: &ArtifactSpec, version: &str, tag: Option<&str>, platform: &str, s: &mut Session) -> Result<Planned, Error> {
    validate(name, spec)?;
    let p = match Platform::parse(platform) {
        Ok(p) if !p.baseline => p,
        Ok(_) => return Ok(Planned::Unsupported(format!("{platform} is a Bun build variant"))),
        Err(why) => return Ok(Planned::Unsupported(why)),
    };
    let file = fill(&file_name(spec), version, p);
    let format = format_of(&file).map_err(|why| Error::Invalid(format!("tools.{name}: {why}")))?;
    let url = artifact_url(spec, version, tag, p).map_err(|why| Error::Invalid(format!("tools.{name}: {why}")))?;
    let Some((sha256, size)) = s.digest(&url)? else {
        return Ok(Planned::Unsupported(format!("{url} does not exist")));
    };
    let digest = Digest::Hashed { sha256, size };
    let download = match format {
        Format::Bin => {
            let exe = spec.bin.first().filter(|b| !b.contains('/') && b.as_str() != ".").cloned().unwrap_or_else(|| name.to_string());
            Download::bin(url, &exe, digest)
        }
        _ => Download::archive(url, format, spec.strip, digest),
    };
    let bin: Vec<&str> = if format == Format::Bin || spec.bin.is_empty() { vec!["."] } else { spec.bin.iter().map(String::as_str).collect() };
    Ok(Planned::Plan(Plan::new(&bin, vec![download])))
}
