//! Recipes for the services Stack builds itself: PostgreSQL and Valkey, published as release
//! assets of `usharma123/stack-binaries`.
//!
//! That repository releases several tools, so its `releases/latest` names whichever shipped last
//! and is never asked. Versions come only from its tags as Git serves them (`info/refs`), each
//! tool under its own prefix, and an exact request is checked against them too, so a version
//! that was never published fails instead of locking a build that does not exist. Each asset
//! has a `.sha256` file beside it (`<digest>  <asset>`).
//!
//! The archives hold one top-level directory (`<name>-<version>-<platform>/`) with `bin/`,
//! `lib/`, `share/` (licences under `share/licenses/`) and a build record; everything is kept,
//! Valkey's `redis-*` compatibility symlinks among it.
//!
//! Only tags of a release's shape count: `postgres-<major>.<minor>` and `valkey-8.1.<patch>`.
//! The `redis` preset runs Valkey 8.1: a request of `latest`, `7` or `8` means the newest 8.1
//! release. Which requests the preset accepts is `compile`'s rule; this recipe only answers.

use super::github::{tags, tags_url};
use super::version::{numeric, Spec};
use super::{Digest, Download, Plan, Planned, Platform, Recipe, Release};
use crate::runtime::lock::Format;
use crate::runtime::resolve::{Error, Session};

/// The repository both recipes are published from.
pub(crate) const REPO: &str = "usharma123/stack-binaries";

/// The Valkey release line the `redis` preset runs.
pub(crate) const VALKEY_LINE: &str = "8.1";

/// The release tag and asset file name of `recipe` at `version` on `platform` (a canonical
/// platform name). All naming of `stack-binaries` releases is here.
pub(crate) fn naming(recipe: Recipe, version: &str, platform: &str) -> (String, String) {
    match recipe {
        Recipe::Postgres => (format!("postgres-{version}"), format!("postgresql-{version}-{platform}.tar.gz")),
        Recipe::Valkey => (format!("valkey-{version}"), format!("valkey-{version}-{platform}.tar.gz")),
        other => unreachable!("{} is not published to {REPO}", other.name()),
    }
}

/// The components of a published version of `recipe`, when `version` has that shape: two
/// numeric components for PostgreSQL (`17.12`), three in the 8.1 line for Valkey (`8.1.12`).
/// Tags of any other shape (`postgres-18beta1`, `valkey-8.1.12.1`) are not releases Stack uses.
fn release_parts(recipe: Recipe, version: &str) -> Option<Vec<u64>> {
    let parts = numeric(version)?;
    let ok = match recipe {
        Recipe::Postgres => parts.len() == 2,
        Recipe::Valkey => parts.len() == 3 && parts.starts_with(&valkey_line()),
        _ => false,
    };
    ok.then_some(parts)
}

fn valkey_line() -> Vec<u64> {
    numeric(VALKEY_LINE).expect("a numeric line")
}

/// What a request of `recipe` asks for, checked before any request is made.
enum Wants {
    /// The newest published release whose components start with these (none: any).
    Newest(Vec<u64>),
    /// Exactly this release.
    Exactly(String),
}

/// The requests `recipe` answers: for PostgreSQL `latest`, a major (`17`) or an exact release
/// (`17.12`); for Valkey `latest`, `7` or `8` (each the newest 8.1 release) or an exact 8.1
/// release (a pin). Anything else is refused, saying why.
fn wants(recipe: Recipe, spec: &Spec) -> Result<Wants, String> {
    let exact = |v: &str| release_parts(recipe, v).map(|_| Wants::Exactly(v.to_string()));
    let found = match (recipe, spec) {
        (_, Spec::Latest) if recipe == Recipe::Postgres => Some(Wants::Newest(Vec::new())),
        (_, Spec::Latest) => Some(Wants::Newest(valkey_line())),
        (Recipe::Postgres, Spec::Numeric { parts, .. }) if parts.len() == 1 => Some(Wants::Newest(parts.clone())),
        (Recipe::Valkey, Spec::Numeric { parts, .. }) if parts[..] == [7] || parts[..] == [8] => Some(Wants::Newest(valkey_line())),
        _ => exact(spec.text()),
    };
    found.ok_or_else(|| match recipe {
        Recipe::Postgres => "Stack's PostgreSQL builds answer latest, a major (17) or an exact major.minor release (17.12)".to_string(),
        _ => format!("Stack provides Valkey {VALKEY_LINE}.x; request latest, 7, 8 or an exact {VALKEY_LINE}.x release"),
    })
}

/// Checks a request of `recipe` without the network (see [`wants`]).
pub(crate) fn check_request(recipe: Recipe, spec: &Spec) -> Result<(), String> {
    wants(recipe, spec).map(drop)
}

/// The release `spec` means: refused before any request unless [`wants`] accepts it, then
/// chosen from the published tags of the right shape only.
fn release(recipe: Recipe, spec: &Spec, s: &mut Session) -> Result<Release, Error> {
    let wanted = wants(recipe, spec).map_err(|why| Error::version(recipe.name(), spec, why))?;
    let (prefix, _) = naming(recipe, "", "");
    let text = s.text(&tags_url(REPO))?;
    let published: Vec<(Vec<u64>, String)> =
        tags(&text).into_iter().filter_map(|t| t.strip_prefix(&prefix).map(String::from)).filter_map(|v| Some((release_parts(recipe, &v)?, v))).collect();
    let chosen = match &wanted {
        Wants::Exactly(v) => published.iter().find(|(_, p)| p == v),
        Wants::Newest(start) => published.iter().filter(|(parts, _)| parts.starts_with(start)).max_by(|a, b| a.0.cmp(&b.0)),
    };
    chosen.map(|(_, v)| Release::plain(v.clone())).ok_or_else(|| {
        let mut offered: Vec<_> = published.iter().map(|(parts, _)| parts[0]).collect();
        offered.sort_unstable();
        offered.dedup();
        let mut why = format!("{REPO} publishes no matching {} release", recipe.name());
        if !offered.is_empty() {
            why.push_str(&format!(" (published majors: {})", offered.iter().map(u64::to_string).collect::<Vec<_>>().join(", ")));
        }
        Error::version(recipe.name(), spec, why)
    })
}

pub(super) fn postgres_release(spec: &Spec, s: &mut Session) -> Result<Release, Error> {
    release(Recipe::Postgres, spec, s)
}

pub(super) fn valkey_release(spec: &Spec, s: &mut Session) -> Result<Release, Error> {
    release(Recipe::Valkey, spec, s)
}

/// See `catalog::check_pin`: a row of `recipe` resolves to a release of the published shape
/// that its own request admits, and every target is that release's asset for its platform.
pub(crate) fn check_pin(recipe: Recipe, pin: &crate::runtime::lock::Pin) -> Result<(), String> {
    let requested = Spec::parse(&pin.requested)?;
    let admitted = match wants(recipe, &requested)? {
        Wants::Exactly(v) => v == pin.resolved,
        Wants::Newest(start) => release_parts(recipe, &pin.resolved).is_some_and(|parts| parts.starts_with(&start)),
    };
    if !admitted || release_parts(recipe, &pin.resolved).is_none() {
        return Err(format!("{} {} is not a release that {:?} selects", recipe.name(), pin.resolved, pin.requested));
    }
    for t in &pin.targets {
        let (tag, asset) = naming(recipe, &pin.resolved, &t.platform);
        let want = format!("https://github.com/{REPO}/releases/download/{tag}/{asset}");
        if t.artifacts.iter().map(|a| a.url.as_str()).ne([want.as_str()]) {
            return Err(format!("target {} is not {want}", t.platform));
        }
    }
    Ok(())
}

pub(super) fn plan(recipe: Recipe, release: &Release, p: Platform, platform: &str) -> Result<Planned, Error> {
    if p.musl {
        let what = if recipe == Recipe::Postgres { "PostgreSQL" } else { "Valkey" };
        return Ok(Planned::Unsupported(format!("Stack's {what} Linux builds are linked against glibc")));
    }
    // Intel macOS is not built yet: its URL is still planned, so it is a recorded miss until
    // a build is published, which then needs no change here.
    let (tag, asset) = naming(recipe, &release.version, platform);
    let url = format!("https://github.com/{REPO}/releases/download/{tag}/{asset}");
    let digest = Digest::Listed { url: format!("{url}.sha256"), file: asset };
    Ok(Planned::Plan(Plan::new(&["bin"], vec![Download::archive(url, Format::TarGz, 1, digest)])))
}
