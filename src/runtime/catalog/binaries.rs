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
//! The `redis` preset runs Valkey 8.1: a request of `latest`, `7` or `8` means the newest 8.1
//! release. Which requests the preset accepts is `compile`'s rule; this recipe only answers.

use super::github::{tags, tags_url};
use super::version::Spec;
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

/// The versions `recipe` is published at: its tags, without the tag prefix.
fn published(recipe: Recipe, s: &mut Session) -> Result<Vec<String>, Error> {
    let (tag, _) = naming(recipe, "", "");
    let text = s.text(&tags_url(REPO))?;
    Ok(tags(&text).into_iter().filter_map(|t| t.strip_prefix(&tag).filter(|v| !v.is_empty()).map(String::from)).collect())
}

/// PostgreSQL versions have two components (`17.12`): two name one release exactly, one
/// (`17`) or `latest` the newest published release it admits.
pub(super) fn postgres_release(spec: &Spec, s: &mut Session) -> Result<Release, Error> {
    let versions = published(Recipe::Postgres, s)?;
    let chosen = match spec.exact(2) {
        Some(exact) => versions.iter().find(|v| *v == exact).map(String::as_str),
        None => spec.pick(versions.iter().map(String::as_str)),
    };
    chosen.map(Release::plain).ok_or_else(|| Error::version("postgres", spec, format!("{REPO} publishes no matching postgres release")))
}

/// `latest`, `7` and `8` mean the newest Valkey 8.1 release; an exact three-component version
/// (a pin) means itself. Anything else is not a Valkey request Stack answers.
pub(super) fn valkey_release(spec: &Spec, s: &mut Session) -> Result<Release, Error> {
    let line = match spec {
        Spec::Latest => Spec::parse(VALKEY_LINE).expect("a version prefix"),
        Spec::Numeric { parts, .. } if parts[..] == [7] || parts[..] == [8] => Spec::parse(VALKEY_LINE).expect("a version prefix"),
        _ if spec.exact(3).is_some() => spec.clone(),
        _ => return Err(Error::version("valkey", spec, format!("Stack provides Valkey {VALKEY_LINE}.x; request latest, 7, 8 or an exact release"))),
    };
    let versions = published(Recipe::Valkey, s)?;
    line.pick(versions.iter().map(String::as_str))
        .map(Release::plain)
        .ok_or_else(|| Error::version("valkey", spec, format!("{REPO} publishes no matching valkey release")))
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
