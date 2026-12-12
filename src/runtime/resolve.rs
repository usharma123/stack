//! Resolution: a tool or service request and a set of platforms in, version 4 lock rows out.
//!
//! Every network access goes through [`Fetch`], so tests replay recorded upstream responses and
//! production uses [`Live`] (built on `runtime::fetch`). A [`Session`] in front of it fetches
//! each URL at most once per resolution and counts what it asked for.
//!
//! [`refresh`] is `stack compile` over an existing lock: a pin whose request is unchanged keeps
//! its row as it is, byte for byte, and only an update ([`Update`]) may move it to a newer
//! release. Which rows are kept, extended or resolved again is [`steps`], a pure function of
//! the lock and the requests.
//!
//! A platform a tool has no build for is reported for that target ([`Unsupported`]) and left out
//! of the row; it does not fail the request.

use crate::runtime::catalog::{self, generic, version::Spec, ChecksumError, Digest, Plan, Planned, Recipe};
use crate::runtime::lock::{Artifact, ArtifactSpec, Kind, Lock, Pin, Target};
use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap};
use std::rc::Rc;

/// Largest index, checksum file or attestation read into memory (go.dev's full index is about
/// 2.3 MiB, Bun's tag advertisement about 3.7 MiB).
pub(crate) const MAX_INDEX: u64 = 32 * 1024 * 1024;

/// The network, as resolution uses it.
pub(crate) trait Fetch {
    /// The body of `url` (redirects followed), at most `limit` bytes.
    fn get(&self, url: &str, limit: u64) -> Result<Vec<u8>, FetchError>;
    /// The size of `url`'s body (redirects followed), without downloading it.
    fn size(&self, url: &str) -> Result<u64, FetchError>;
    /// Where `url` redirects to, without following it.
    fn location(&self, url: &str) -> Result<String, FetchError>;
    /// The SHA-256 (lowercase hex) and size of `url`'s body, downloaded and discarded.
    fn digest(&self, url: &str) -> Result<(String, u64), FetchError>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FetchError {
    /// 404.
    NotFound,
    Failed(String),
}

/// Why a resolution failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Error {
    Fetch { url: String, why: String },
    NotFound { url: String },
    /// An upstream checksum file gives no single digest for a file.
    Checksum { url: String, file: String, why: ChecksumError },
    /// An upstream index or manifest is not what the recipe expects.
    Upstream { url: String, why: String },
    /// No release answers the request.
    Version { tool: String, requested: String, why: String },
    /// The request itself is wrong.
    Invalid(String),
    /// Independent requests that failed during the same refresh, in manifest order.
    Several(Vec<(Wanted, String)>),
}

impl Error {
    pub(crate) fn upstream(url: &str, why: impl Into<String>) -> Error {
        Error::Upstream { url: url.to_string(), why: why.into() }
    }

    pub(crate) fn version(tool: &str, spec: &Spec, why: impl Into<String>) -> Error {
        let requested = match spec {
            Spec::Latest => "latest".to_string(),
            Spec::Numeric { text, .. } | Spec::Exact(text) => text.clone(),
        };
        Error::Version { tool: tool.to_string(), requested, why: why.into() }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Fetch { url, why } => write!(f, "{url}: {why}"),
            Error::NotFound { url } => write!(f, "{url}: not found"),
            Error::Checksum { url, file, why } => write!(f, "{url} gives no checksum for {file}: {why}"),
            Error::Upstream { url, why } => write!(f, "{url}: {why}"),
            Error::Version { tool, requested, why } => write!(f, "{tool} {requested}: {why}"),
            Error::Invalid(why) => f.write_str(why),
            Error::Several(failures) => {
                for (i, (w, why)) in failures.iter().enumerate() {
                    if i > 0 {
                        writeln!(f)?;
                    }
                    let section = if w.service.is_some() { "services" } else { "tools" };
                    write!(f, "{section}.{}: {why}", w.name)?;
                }
                Ok(())
            }
        }
    }
}

/// One resolution's view of the network: each URL fetched once.
pub(crate) struct Session<'a> {
    fetch: &'a dyn Fetch,
    texts: HashMap<String, Option<Rc<str>>>,
    sizes: HashMap<String, Option<u64>>,
    digests: HashMap<String, Option<(String, u64)>>,
    locations: HashMap<String, String>,
    requests: usize,
}

impl<'a> Session<'a> {
    pub(crate) fn new(fetch: &'a dyn Fetch) -> Self {
        Session { fetch, texts: HashMap::new(), sizes: HashMap::new(), digests: HashMap::new(), locations: HashMap::new(), requests: 0 }
    }

    /// Requests made so far (repeats are answered from memory and not counted).
    #[cfg(test)]
    pub(crate) fn requests(&self) -> usize {
        self.requests
    }

    /// `url`'s body as text (bytes that are not UTF-8 replaced), `None` if it does not exist.
    pub(crate) fn text_opt(&mut self, url: &str) -> Result<Option<Rc<str>>, Error> {
        if let Some(found) = self.texts.get(url) {
            return Ok(found.clone());
        }
        self.requests += 1;
        let found = match self.fetch.get(url, MAX_INDEX) {
            Ok(bytes) => Some(Rc::from(String::from_utf8_lossy(&bytes).as_ref())),
            Err(FetchError::NotFound) => None,
            Err(FetchError::Failed(why)) => return Err(Error::Fetch { url: url.to_string(), why }),
        };
        self.texts.insert(url.to_string(), found.clone());
        Ok(found)
    }

    pub(crate) fn text(&mut self, url: &str) -> Result<Rc<str>, Error> {
        self.text_opt(url)?.ok_or_else(|| Error::NotFound { url: url.to_string() })
    }

    pub(crate) fn json(&mut self, url: &str) -> Result<serde_json::Value, Error> {
        let text = self.text(url)?;
        serde_json::from_str(&text).map_err(|e| Error::upstream(url, format!("not JSON: {e}")))
    }

    /// `None` if it does not exist.
    pub(crate) fn size(&mut self, url: &str) -> Result<Option<u64>, Error> {
        if let Some(found) = self.sizes.get(url) {
            return Ok(*found);
        }
        self.requests += 1;
        let found = match self.fetch.size(url) {
            Ok(n) => Some(n),
            Err(FetchError::NotFound) => None,
            Err(FetchError::Failed(why)) => return Err(Error::Fetch { url: url.to_string(), why }),
        };
        self.sizes.insert(url.to_string(), found);
        Ok(found)
    }

    /// `None` if it does not exist.
    pub(crate) fn digest(&mut self, url: &str) -> Result<Option<(String, u64)>, Error> {
        if let Some(found) = self.digests.get(url) {
            return Ok(found.clone());
        }
        self.requests += 1;
        let found = match self.fetch.digest(url) {
            Ok(d) => Some(d),
            Err(FetchError::NotFound) => None,
            Err(FetchError::Failed(why)) => return Err(Error::Fetch { url: url.to_string(), why }),
        };
        self.digests.insert(url.to_string(), found.clone());
        Ok(found)
    }

    pub(crate) fn location(&mut self, url: &str) -> Result<String, Error> {
        if let Some(found) = self.locations.get(url) {
            return Ok(found.clone());
        }
        self.requests += 1;
        let found = match self.fetch.location(url) {
            Ok(l) => l,
            Err(FetchError::NotFound) => return Err(Error::NotFound { url: url.to_string() }),
            Err(FetchError::Failed(why)) => return Err(Error::Fetch { url: url.to_string(), why }),
        };
        self.locations.insert(url.to_string(), found.clone());
        Ok(found)
    }
}

/// What a project asks for: one `[tools]` or preset service entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Wanted {
    /// The tool name, or the service's name.
    pub name: String,
    pub requested: String,
    /// For a service: the catalog tool it runs.
    pub service: Option<String>,
    /// For a generic verified artifact: its declaration.
    pub artifact: Option<ArtifactSpec>,
}

impl Wanted {
    pub(crate) fn tool(name: &str, requested: &str) -> Wanted {
        Wanted { name: name.into(), requested: requested.into(), service: None, artifact: None }
    }

    pub(crate) fn service(name: &str, tool: &str, requested: &str) -> Wanted {
        Wanted { name: name.into(), requested: requested.into(), service: Some(tool.into()), artifact: None }
    }

    pub(crate) fn artifact(name: &str, requested: &str, spec: ArtifactSpec) -> Wanted {
        Wanted { name: name.into(), requested: requested.into(), service: None, artifact: Some(spec) }
    }

    /// `tool = "system"` or `tool = "path:<dir>"`: nothing to resolve or verify.
    fn local(&self) -> Option<Kind> {
        if self.service.is_some() || self.artifact.is_some() {
            return None;
        }
        if self.requested == "system" {
            Some(Kind::System)
        } else if self.requested.starts_with("path:") {
            Some(Kind::Path)
        } else {
            None
        }
    }

    /// The catalog recipe, for a catalog tool or a service.
    fn recipe(&self) -> Result<Option<Recipe>, Error> {
        if self.artifact.is_some() {
            if self.service.is_some() {
                return Err(Error::Invalid(format!("service {} must run a catalog tool", self.name)));
            }
            return Ok(None);
        }
        if self.local().is_some() {
            return Ok(None);
        }
        let tool = self.service.as_deref().unwrap_or(&self.name);
        let recipe = catalog::find(tool).ok_or_else(|| Error::Invalid(format!("{tool} is not in Stack's catalog; declare it as a verified artifact (github or url)")))?;
        if self.service.is_some() && !recipe.is_service() {
            return Err(Error::Invalid(format!("service {}: {tool} is not a service", self.name)));
        }
        Ok(Some(recipe))
    }

    /// The platform keys a row for this request holds, sorted.
    fn lock_platforms(&self, platforms: &[String]) -> Result<Vec<String>, Error> {
        let mut out = match (self.local(), self.recipe()?) {
            (Some(_), _) => Vec::new(),
            (None, Some(r)) => r.lock_platforms(platforms),
            (None, None) => platforms.to_vec(),
        };
        out.sort();
        out.dedup();
        Ok(out)
    }

    fn kind(&self) -> Option<Kind> {
        match (&self.service, &self.artifact) {
            (Some(_), _) => None,
            (None, Some(_)) => Some(Kind::Artifact),
            (None, None) => Some(self.local().unwrap_or(Kind::Catalog)),
        }
    }

    /// Whether `pin` was resolved from exactly this request.
    pub(crate) fn answered_by(&self, pin: &Pin) -> bool {
        let same = pin.name == self.name && pin.tool == self.service && pin.kind == self.kind() && pin.spec == self.artifact;
        match self.local() {
            Some(Kind::Path) => same && pin.path.as_deref() == self.requested.strip_prefix("path:"),
            Some(_) => same,
            None => same && pin.requested == self.requested,
        }
    }
}

/// A platform left out of a row, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Unsupported {
    pub name: String,
    pub platform: String,
    pub reason: String,
}

/// One request, resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Resolved {
    pub pin: Pin,
    pub unsupported: Vec<Unsupported>,
}

/// Resolves `wanted` afresh for `platforms` (lock platform names).
pub(crate) fn resolve(s: &mut Session, wanted: &Wanted, platforms: &[String]) -> Result<Resolved, Error> {
    if let Some(kind) = wanted.local() {
        let path = wanted.requested.strip_prefix("path:").map(String::from);
        if path.as_deref() == Some("") {
            return Err(Error::Invalid(format!("tools.{} = \"path:\" names no directory", wanted.name)));
        }
        let pin = Pin {
            name: wanted.name.clone(),
            kind: Some(kind),
            tool: None,
            spec: None,
            tag: None,
            path,
            requested: String::new(),
            resolved: String::new(),
            platforms: Vec::new(),
            targets: Vec::new(),
        };
        return Ok(Resolved { pin, unsupported: Vec::new() });
    }
    let lock_platforms = wanted.lock_platforms(platforms)?;
    let source = match (wanted.recipe()?, &wanted.artifact) {
        (Some(recipe), _) => {
            let spec = Spec::parse(&wanted.requested).map_err(|why| Error::Invalid(format!("{} = {:?}: {why}", wanted.name, wanted.requested)))?;
            Source::Catalog(recipe, recipe.release(&spec, s)?)
        }
        (None, Some(spec)) => {
            generic::validate(&wanted.name, spec)?;
            let version = generic::version(&wanted.name, &wanted.requested)?;
            let tag = generic::tag(&wanted.name, spec, &version, s)?;
            Source::Generic { version, tag }
        }
        (None, None) => unreachable!("a request is local, catalog or artifact"),
    };
    complete(s, wanted, source, &lock_platforms, Vec::new(), Vec::new())
}

/// Adds `missing` platforms to `pin`, at its resolved version (and tag).
fn extend(s: &mut Session, wanted: &Wanted, pin: Pin, missing: &[String]) -> Result<Resolved, Error> {
    let source = match wanted.recipe()? {
        // A pinned version is exact whatever its component count, and keeps its build.
        Some(recipe) => Source::Catalog(recipe, recipe.pinned(&pin.resolved, pin.tag.as_deref(), s)?),
        None => Source::Generic { version: pin.resolved.clone(), tag: pin.tag.clone() },
    };
    complete(s, wanted, source, missing, pin.platforms, pin.targets)
}

enum Source {
    Catalog(Recipe, catalog::Release),
    Generic { version: String, tag: Option<String> },
}

/// Resolves `platforms` and adds them, with their targets where there are builds, to the
/// `listed` platforms and `targets` already pinned.
fn complete(s: &mut Session, wanted: &Wanted, source: Source, platforms: &[String], mut listed: Vec<String>, mut targets: Vec<Target>) -> Result<Resolved, Error> {
    let mut unsupported = Vec::new();
    for platform in platforms {
        let planned = match &source {
            Source::Catalog(recipe, release) => recipe.plan(release, platform)?,
            Source::Generic { version, tag } => generic::plan(&wanted.name, wanted.artifact.as_ref().expect("generic"), version, tag.as_deref(), platform, s)?,
        };
        let outcome = match planned {
            Planned::Plan(plan) => materialize(s, platform, plan)?,
            Planned::Unsupported(reason) => Err(reason),
        };
        listed.push(platform.clone());
        match outcome {
            Ok(target) => targets.push(target),
            Err(reason) => unsupported.push(Unsupported { name: wanted.name.clone(), platform: platform.clone(), reason }),
        }
    }
    listed.sort();
    listed.dedup();
    targets.sort_by(|a, b| a.platform.cmp(&b.platform));
    let (resolved, tag) = match source {
        Source::Catalog(_, release) => {
            let tag = release.tag().map(String::from);
            (release.version, tag)
        }
        Source::Generic { version, tag } => (version, tag),
    };
    let pin = Pin {
        name: wanted.name.clone(),
        kind: wanted.kind(),
        tool: wanted.service.clone(),
        spec: wanted.artifact.clone(),
        tag,
        path: None,
        requested: wanted.requested.clone(),
        resolved,
        platforms: listed,
        targets,
    };
    Ok(Resolved { pin, unsupported })
}

/// Fills in every digest and size of `plan`. The inner `Err` is a platform without a build: an
/// artifact the upstream does not serve (404).
fn materialize(s: &mut Session, platform: &str, plan: Plan) -> Result<Result<Target, String>, Error> {
    let gone = |url: &str| Ok(Err(format!("{url} does not exist")));
    let mut artifacts = Vec::new();
    for d in plan.downloads {
        let checksum = d.digest.checksum();
        let (sha256, size) = match d.digest {
            Digest::Known { sha256, size: Some(size) } | Digest::Hashed { sha256, size } => (sha256, size),
            Digest::Known { sha256, size: None } => match s.size(&d.url)? {
                Some(size) => (sha256, size),
                None => return gone(&d.url),
            },
            Digest::Listed { url, file } => {
                // A checksum file that does not exist is a missing line, as below.
                let found = match s.text_opt(&url)? {
                    Some(text) => catalog::find_checksum(&text, &file),
                    None => Err(ChecksumError::Missing),
                };
                match found {
                    Ok(sha256) => match s.size(&d.url)? {
                        Some(size) => (sha256, size),
                        None => return gone(&d.url),
                    },
                    // No line for it: a build the upstream does not publish is a miss, but one it
                    // serves without a digest fails closed.
                    Err(ChecksumError::Missing) => {
                        return match s.size(&d.url)? {
                            None => gone(&d.url),
                            Some(_) => Err(Error::Checksum { url, file, why: ChecksumError::Missing }),
                        };
                    }
                    Err(why) => return Err(Error::Checksum { url, file, why }),
                }
            }
            Digest::Computed => match s.digest(&d.url)? {
                Some(found) => found,
                None => return gone(&d.url),
            },
        };
        if size == 0 {
            return Err(Error::upstream(&d.url, "is empty"));
        }
        if size > crate::runtime::store::MAX_ARTIFACT {
            return Err(Error::upstream(&d.url, format!("is {size} bytes, more than the store downloads ({})", crate::runtime::store::MAX_ARTIFACT)));
        }
        artifacts.push(Artifact { role: d.role, url: d.url, sha256, size, format: d.format, strip: d.strip, include: d.include, name: d.name, checksum });
    }
    Ok(Ok(Target { platform: platform.to_string(), bin: plan.bin, skills_dir: plan.skills_dir, env: plan.env, artifacts }))
}

/// Which pins an update may move.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Update {
    /// None: unchanged requests keep their pins.
    None,
    /// Every pin.
    All,
    /// These tools and services, by name.
    #[cfg_attr(not(test), allow(dead_code, reason = "no command updates only some pins yet"))]
    Only(BTreeSet<String>),
}

impl Update {
    fn includes(&self, name: &str) -> bool {
        match self {
            Update::None => false,
            Update::All => true,
            Update::Only(names) => names.contains(name),
        }
    }
}

/// What [`refresh`] does with one request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Step<'a> {
    /// The existing row answers it and was resolved for every platform (whether or not each has
    /// a build): kept as it is, with platforms no longer locked dropped.
    Keep(Cow<'a, Pin>),
    /// The existing row answers it but was never resolved for these platforms: kept, with them
    /// added at the pinned version.
    Extend(Cow<'a, Pin>, Vec<String>),
    /// No row answers it, or it is being updated.
    Resolve,
}

/// What [`refresh`] will do with each of `wanted`, from the lock alone.
pub(crate) fn steps<'a>(existing: Option<&'a Lock>, wanted: &[Wanted], platforms: &[String], update: &Update) -> Result<Vec<Step<'a>>, Error> {
    if let Update::Only(names) = update {
        if let Some(stray) = names.iter().find(|n| !wanted.iter().any(|w| &w.name == *n)) {
            return Err(Error::Invalid(format!("nothing named {stray} is requested, so it cannot be updated")));
        }
    }
    let mut seen = BTreeSet::new();
    let mut out = Vec::with_capacity(wanted.len());
    for w in wanted {
        if !seen.insert((w.service.is_some(), w.name.as_str())) {
            return Err(Error::Invalid(format!("{} is requested twice", w.name)));
        }
        let rows = existing.map(|l| if w.service.is_some() { &l.services } else { &l.tools });
        let pin = rows.and_then(|rows| rows.iter().find(|p| p.name == w.name));
        let step = match pin {
            Some(pin) if !update.includes(&w.name) && w.answered_by(pin) => {
                let needed = w.lock_platforms(platforms)?;
                // Frozen plans borrow the artifact rows unless the policy drops a platform.
                let mut kept = Cow::Borrowed(pin);
                if pin.platforms.iter().any(|p| !needed.contains(p)) {
                    let trimmed = kept.to_mut();
                    trimmed.targets.retain(|t| needed.contains(&t.platform));
                    trimmed.platforms.retain(|p| needed.contains(p));
                }
                let missing: Vec<String> = needed.into_iter().filter(|p| !kept.platforms.contains(p)).collect();
                if missing.is_empty() {
                    Step::Keep(kept)
                } else {
                    Step::Extend(kept, missing)
                }
            }
            _ => Step::Resolve,
        };
        out.push(step);
    }
    Ok(out)
}

/// A lock brought up to date with the requests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Refreshed {
    pub lock: Lock,
    pub unsupported: Vec<Unsupported>,
}

/// `existing` (if any) brought up to date with `wanted` on `platforms`: rows for requests that
/// are gone are dropped, unchanged ones kept (see [`steps`]), and the rest resolved. Bundles and
/// `written_by` are carried over untouched.
pub(crate) fn refresh(s: &mut Session, existing: Option<&Lock>, wanted: &[Wanted], platforms: &[String], update: &Update) -> Result<Refreshed, Error> {
    let plan = steps(existing, wanted, platforms, update)?;
    let mut lock = Lock {
        written_by: existing.and_then(|l| l.written_by.clone()),
        bundles: existing.map(|l| l.bundles.clone()).unwrap_or_default(),
        tools: Vec::new(),
        services: Vec::new(),
    };
    let mut unsupported = Vec::new();
    let mut failures = Vec::new();
    for (w, step) in wanted.iter().zip(plan) {
        let result = match step {
            Step::Keep(pin) => Ok(Resolved { pin: pin.into_owned(), unsupported: Vec::new() }),
            Step::Extend(pin, missing) => extend(s, w, pin.into_owned(), &missing),
            Step::Resolve => resolve(s, w, platforms),
        };
        match result {
            Ok(row) => {
                unsupported.extend(row.unsupported);
                let rows = if w.service.is_some() { &mut lock.services } else { &mut lock.tools };
                rows.push(row.pin);
            }
            Err(error) => {
                // A bad version says nothing about the next request. Stop on transport,
                // integrity or upstream errors instead of making more calls to a failing host.
                let independent = matches!(error, Error::Version { .. } | Error::Invalid(_) | Error::NotFound { .. });
                failures.push((w, error));
                if !independent || crate::process::expired() {
                    break;
                }
            }
        }
    }
    if failures.len() == 1 {
        return Err(failures.pop().unwrap().1);
    }
    if !failures.is_empty() {
        return Err(Error::Several(failures.into_iter().map(|(w, e)| (w.clone(), e.to_string())).collect()));
    }
    crate::runtime::lock::validate(&lock).map_err(|e| Error::Invalid(e.0))?;
    Ok(Refreshed { lock, unsupported })
}

// ---- the network ----

/// [`Fetch`] over HTTPS, through `runtime::fetch`'s rules: HTTPS for every hop, redirects
/// checked by `fetch::redirect_target`, bodies bounded.
pub(crate) struct Live {
    /// For indexes, checksum files and size probes.
    pub timeout: std::time::Duration,
    /// For artifacts downloaded to be hashed.
    pub download_timeout: std::time::Duration,
}

impl Default for Live {
    fn default() -> Self {
        Live { timeout: std::time::Duration::from_secs(120), download_timeout: crate::runtime::store::DOWNLOAD_TIMEOUT }
    }
}

fn from_fetch(e: crate::runtime::fetch::Error) -> FetchError {
    match e {
        crate::runtime::fetch::Error::Status(404) => FetchError::NotFound,
        other => FetchError::Failed(other.to_string()),
    }
}

impl Live {
    fn agent(&self) -> ureq::Agent {
        let config = crate::runtime::fetch::config(self.timeout).build();
        ureq::Agent::with_parts(config, crate::oci::bounded_connector(), ureq::unversioned::resolver::DefaultResolver::default())
    }

    /// A HEAD request, following up to `follow` checked redirects, all within one overall
    /// timeout (as `fetch::stream_via` does for GET); the final response's status and headers.
    fn head(&self, url: &str, follow: u32) -> Result<(u16, ureq::http::HeaderMap, url::Url), FetchError> {
        use crate::runtime::fetch::{download_err, redirect_target, BAD_REDIRECT, MAX_REDIRECTS};
        use std::time::{Duration, Instant};
        let agent = self.agent();
        let deadline = Instant::now() + self.timeout;
        let mut target = url::Url::parse(url).map_err(|_| FetchError::Failed(BAD_REDIRECT.into()))?;
        for hop in 0..=MAX_REDIRECTS {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining == Duration::ZERO {
                return Err(FetchError::Failed(ureq::Error::Timeout(ureq::Timeout::Global).to_string()));
            }
            let resp = agent
                .head(target.as_str())
                .config()
                .max_redirects(0)
                .http_status_as_error(false)
                .timeout_global(Some(remaining))
                .build()
                .call()
                .map_err(|e| FetchError::Failed(download_err(e)))?;
            let status = resp.status();
            if status.is_redirection() && status != 304 && hop < follow {
                let location = resp.headers().get("Location").ok_or_else(|| FetchError::Failed("redirect has no location".into()))?;
                target = redirect_target(&target, location.as_bytes()).ok_or_else(|| FetchError::Failed(BAD_REDIRECT.into()))?;
                continue;
            }
            return Ok((status.as_u16(), resp.headers().clone(), target));
        }
        Err(FetchError::Failed(ureq::Error::TooManyRedirects.to_string()))
    }
}

impl Fetch for Live {
    fn get(&self, url: &str, limit: u64) -> Result<Vec<u8>, FetchError> {
        use crate::runtime::fetch::{config, stream_via, Expect};
        let mut body = Vec::new();
        stream_via(url, config(self.timeout).build(), crate::oci::bounded_connector(), &mut body, &Expect::limit(limit)).map_err(from_fetch)?;
        Ok(body)
    }

    fn size(&self, url: &str) -> Result<u64, FetchError> {
        let (status, headers, _) = self.head(url, crate::runtime::fetch::MAX_REDIRECTS)?;
        match status {
            200 => headers
                .get("Content-Length")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse().ok())
                .ok_or_else(|| FetchError::Failed("no Content-Length".into())),
            404 => Err(FetchError::NotFound),
            other => Err(FetchError::Failed(ureq::Error::StatusCode(other).to_string())),
        }
    }

    fn location(&self, url: &str) -> Result<String, FetchError> {
        let (status, headers, from) = self.head(url, 0)?;
        match status {
            301 | 302 | 303 | 307 | 308 => {
                let location = headers.get("Location").ok_or_else(|| FetchError::Failed("redirect has no location".into()))?;
                crate::runtime::fetch::redirect_target(&from, location.as_bytes())
                    .map(|u| u.to_string())
                    .ok_or_else(|| FetchError::Failed(crate::runtime::fetch::BAD_REDIRECT.into()))
            }
            404 => Err(FetchError::NotFound),
            other => Err(FetchError::Failed(format!("expected a redirect, got status {other}"))),
        }
    }

    fn digest(&self, url: &str) -> Result<(String, u64), FetchError> {
        use crate::runtime::fetch::{config, stream_via, Expect};
        let fetched = stream_via(url, config(self.download_timeout).build(), crate::oci::bounded_connector(), &mut std::io::sink(), &Expect::limit(crate::runtime::store::MAX_ARTIFACT))
            .map_err(from_fetch)?;
        Ok((fetched.sha256, fetched.size))
    }
}

#[cfg(test)]
pub(crate) mod tests;
