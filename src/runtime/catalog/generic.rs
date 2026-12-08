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
//! A `github` release is looked for under the tag `v<version>`, then `<version>`.

use super::version::Spec;
use super::{Digest, Download, Plan, Planned, Platform};
use crate::runtime::lock::{rel_path, ArtifactSpec, Format};
use crate::runtime::resolve::{Error, Session};

const PLACEHOLDERS: [&str; 4] = ["{version}", "{os}", "{arch}", "{triple}"];

/// Refuses a declaration that could never resolve.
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
                Some(a) if a.is_empty() || a.contains('/') => return bad(format!("asset = {a:?} is not a file name")),
                Some(_) => {}
            }
        }
        (None, Some(url)) => {
            if !url.starts_with("https://") {
                return bad(format!("url = {url:?} is not https"));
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
        Spec::Latest => Err(Error::Invalid(format!("tools.{name}: a verified artifact needs an exact version, not latest"))),
        Spec::Numeric { text, .. } | Spec::Exact(text) => Ok(text),
    }
}

/// The file name template: the asset, else the URL's last segment.
fn file_name(spec: &ArtifactSpec) -> String {
    match (&spec.asset, &spec.url) {
        (Some(a), _) => a.clone(),
        (None, Some(u)) => u.rsplit('/').next().unwrap_or_default().to_string(),
        (None, None) => String::new(),
    }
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

/// `spec` at `version` on `platform`: finds the download and hashes it.
pub(crate) fn plan(name: &str, spec: &ArtifactSpec, version: &str, platform: &str, s: &mut Session) -> Result<Planned, Error> {
    validate(name, spec)?;
    let p = match Platform::parse(platform) {
        Ok(p) if !p.baseline => p,
        Ok(_) => return Ok(Planned::Unsupported(format!("{platform} is a Bun build variant"))),
        Err(why) => return Ok(Planned::Unsupported(why)),
    };
    let file = fill(&file_name(spec), version, p);
    let format = format_of(&file).map_err(|why| Error::Invalid(format!("tools.{name}: {why}")))?;
    let candidates: Vec<String> = match (&spec.github, &spec.url) {
        (Some(repo), _) => {
            [format!("v{version}"), version.to_string()]
                .iter().map(|tag| format!("https://github.com/{repo}/releases/download/{tag}/{file}")).collect()
        }
        (None, Some(url)) => vec![fill(url, version, p)],
        (None, None) => unreachable!("validated"),
    };
    for url in &candidates {
        let Some((sha256, size)) = s.digest(url)? else { continue };
        let digest = Digest::Hashed { sha256, size };
        let download = match format {
            Format::Bin => {
                let exe = spec.bin.first().filter(|b| !b.contains('/') && b.as_str() != ".").cloned().unwrap_or_else(|| name.to_string());
                Download::bin(url.clone(), &exe, digest)
            }
            _ => Download::archive(url.clone(), format, spec.strip, digest),
        };
        let bin: Vec<&str> = if format == Format::Bin || spec.bin.is_empty() { vec!["."] } else { spec.bin.iter().map(String::as_str).collect() };
        return Ok(Planned::Plan(Plan::new(&bin, vec![download])));
    }
    Ok(Planned::Unsupported(format!("no download at {}", candidates.join(" or "))))
}
