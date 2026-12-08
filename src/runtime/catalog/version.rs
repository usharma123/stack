//! Version requests and how a list of releases answers them.
//!
//! A request is `latest`, a dotted numeric prefix (`3`, `3.13`, `3.13.16`), or an exact
//! version with a suffix (`1.2.0-rc.1`), which only ever means itself. A release list answers a
//! numeric request with the release of exactly that name if there is one, else the newest
//! stable release (all-numeric components) whose components start with the request's. mise's
//! selector forms (`prefix:`, `ref:`, `sub-1:`) and ranges are not version requests.

use std::cmp::Ordering;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Spec {
    Latest,
    /// Numeric components, as written (`3.13` is `[3, 13]`); `text` is the request itself.
    Numeric { parts: Vec<u64>, text: String },
    /// Anything else that may name a release: only that release.
    Exact(String),
}

impl Spec {
    pub(crate) fn parse(text: &str) -> Result<Spec, String> {
        if text == "latest" {
            return Ok(Spec::Latest);
        }
        if text.is_empty() || text.contains(':') || !text.starts_with(|c: char| c.is_ascii_digit()) {
            return Err(format!("{text:?} is not a version: write an exact version, a prefix such as 3.13, or latest"));
        }
        if !text.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+' | '_')) {
            return Err(format!("{text:?} is not a version"));
        }
        match numeric(text) {
            Some(parts) => Ok(Spec::Numeric { parts, text: text.to_string() }),
            None => Ok(Spec::Exact(text.to_string())),
        }
    }

    /// The one version this request names without looking anything up, when it names one:
    /// an exact version, or a numeric one with at least `full` components.
    pub(crate) fn exact(&self, full: usize) -> Option<&str> {
        match self {
            Spec::Exact(v) => Some(v),
            Spec::Numeric { parts, text } if parts.len() >= full => Some(text),
            _ => None,
        }
    }

    /// Whether `version` (a stable release) satisfies this request.
    pub(crate) fn admits(&self, version: &str) -> bool {
        match self {
            Spec::Latest => numeric(version).is_some(),
            Spec::Numeric { parts, text } => version == text || numeric(version).is_some_and(|v| v.starts_with(parts)),
            Spec::Exact(v) => version == v,
        }
    }

    /// The release of `versions` this request means: an exact name match, else the newest
    /// stable one it admits.
    pub(crate) fn pick<'a>(&self, versions: impl IntoIterator<Item = &'a str> + Clone) -> Option<&'a str> {
        let exact = match self {
            Spec::Numeric { text, .. } | Spec::Exact(text) => Some(text.as_str()),
            Spec::Latest => None,
        };
        if let Some(found) = exact.and_then(|e| versions.clone().into_iter().find(|v| *v == e)) {
            return Some(found);
        }
        if matches!(self, Spec::Exact(_)) {
            return None;
        }
        versions.into_iter().filter(|v| numeric(v).is_some() && self.admits(v)).max_by(|a, b| compare(a, b))
    }
}

/// The components of an all-numeric dotted version.
pub(crate) fn numeric(version: &str) -> Option<Vec<u64>> {
    version.split('.').map(|p| if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) { None } else { p.parse().ok() }).collect()
}

/// Numeric versions by component; anything else after them, by text.
pub(crate) fn compare(a: &str, b: &str) -> Ordering {
    match (numeric(a), numeric(b)) {
        (Some(x), Some(y)) => x.cmp(&y),
        (Some(_), None) => Ordering::Greater,
        (None, Some(_)) => Ordering::Less,
        (None, None) => a.cmp(b),
    }
}
