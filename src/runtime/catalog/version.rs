//! Version requests and how a list of releases answers them.
//!
//! A request is `latest`, a dotted numeric prefix (`3`, `3.13`, `3.13.16`), or an exact
//! version with a suffix (`1.2.0-rc.1`), which only ever means itself. A numeric request of
//! three or more components names exactly that release. A shorter one is a prefix: the newest
//! stable release (all-numeric components) whose components start with it, so Go's `1.20` is
//! `1.20.14`, not the release once named `go1.20`. The selector forms 0.1.x took (`prefix:`, `ref:`,
//! `sub-1:`) are unsupported. Only Node accepts npm ranges, from `engines.node` or a tool pin.

use crate::error::shown_archive_text as shown;
use std::cmp::Ordering;

#[derive(Debug, Clone)]
pub(crate) enum Spec {
    Latest,
    /// Numeric components, as written (`3.13` is `[3, 13]`); `text` is the request itself.
    Numeric { parts: Vec<u64>, text: String },
    /// Anything else that may name a release: only that release.
    Exact(String),
    NodeRange { text: String, range: js_semver::Range },
}

impl Spec {
    /// Check the spelling without building a selector on the locked path.
    pub(super) fn validate(text: &str) -> Result<(), String> {
        if text == "latest" {
            return Ok(());
        }
        if text.is_empty() || text.contains(':') || !text.starts_with(|c: char| c.is_ascii_digit()) {
            return Err(format!("\"{}\" is not a version: write an exact version, a prefix such as 3.13, or latest", shown(text)));
        }
        if !text.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+' | '_')) {
            return Err(format!("\"{}\" is not a version", shown(text)));
        }
        Ok(())
    }

    pub(crate) fn parse(text: &str) -> Result<Spec, String> {
        Self::validate(text)?;
        if text == "latest" {
            return Ok(Spec::Latest);
        }
        match numeric(text) {
            Some(parts) => Ok(Spec::Numeric { parts, text: text.to_string() }),
            None => Ok(Spec::Exact(text.to_string())),
        }
    }

    /// Keep the requested range in the lock. Only stable Node releases compete for it.
    pub(crate) fn node(text: &str) -> Result<Spec, String> {
        if text.trim().is_empty() || text.len() > 512 || text.chars().any(char::is_control) {
            return Err("expected a Node version or npm range".into());
        }
        if text == "latest" || text.bytes().all(|b| b.is_ascii_digit() || b == b'.')
            || text.starts_with(|c: char| c.is_ascii_digit()) && js_semver::Version::parse(text).is_ok()
        {
            return Self::parse(text);
        }
        let range = js_semver::Range::parse(text).map_err(|_| format!("\"{}\" is not a Node version or npm range", shown(text)))?;
        Ok(Self::NodeRange { text: text.to_string(), range })
    }

    pub(crate) fn text(&self) -> &str {
        match self {
            Self::Latest => "latest",
            Self::Numeric { text, .. } | Self::Exact(text) | Self::NodeRange { text, .. } => text,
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
            Spec::Numeric { parts, text } if parts.len() >= 3 => version == text,
            Spec::Numeric { parts, .. } => numeric(version).is_some_and(|v| v.starts_with(parts)),
            Spec::Exact(v) => version == v,
            Spec::NodeRange { range, .. } => js_semver::Version::parse(version).is_ok_and(|v| range.satisfies(&v)),
        }
    }

    /// The release of `versions` this request means: the one it names exactly (see
    /// [`Spec::exact`]), else the newest stable one it admits.
    pub(crate) fn pick<'a>(&self, versions: impl IntoIterator<Item = &'a str>) -> Option<&'a str> {
        if let Some(exact) = self.exact(3) {
            return versions.into_iter().find(|v| *v == exact);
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
