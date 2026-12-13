use super::*;
use crate::runtime::catalog::DEFAULT_PLATFORMS;
use crate::runtime::lock;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::PathBuf;

pub(crate) fn fixtures() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/runtime")
}

/// Upstream responses recorded in `tests/fixtures/runtime/recorded.toml`; anything else is a
/// failure the test sees. Every call is logged.
pub(crate) struct Recorded {
    get: BTreeMap<String, Vec<u8>>,
    size: BTreeMap<String, u64>,
    location: BTreeMap<String, String>,
    digest: BTreeMap<String, (String, u64)>,
    missing: BTreeSet<String>,
    pub(crate) log: RefCell<Vec<String>>,
}

impl Recorded {
    pub(crate) fn load() -> Recorded {
        let dir = fixtures();
        let text = std::fs::read_to_string(dir.join("recorded.toml")).unwrap();
        let table: toml::Table = toml::from_str(&text).unwrap();
        let section = |name: &str| table.get(name).and_then(|v| v.as_table()).cloned().unwrap_or_default();
        let get = section("get").into_iter().map(|(url, file)| (url, std::fs::read(dir.join(file.as_str().unwrap())).unwrap())).collect();
        let size = section("size").into_iter().map(|(url, n)| (url, n.as_integer().unwrap() as u64)).collect();
        let location = section("location").into_iter().map(|(url, to)| (url, to.as_str().unwrap().to_string())).collect();
        let digest = section("digest")
            .into_iter()
            .map(|(url, d)| (url, (d["sha256"].as_str().unwrap().to_string(), d["size"].as_integer().unwrap() as u64)))
            .collect();
        Recorded { get, size, location, digest, missing: BTreeSet::new(), log: RefCell::new(Vec::new()) }
    }

    /// Nothing recorded: any request fails.
    pub(crate) fn offline() -> Recorded {
        Recorded {
            get: BTreeMap::new(),
            size: BTreeMap::new(),
            location: BTreeMap::new(),
            digest: BTreeMap::new(),
            missing: BTreeSet::new(),
            log: RefCell::new(Vec::new()),
        }
    }

    /// `url` answers 404.
    pub(crate) fn missing(mut self, url: &str) -> Recorded {
        self.missing.insert(url.to_string());
        self
    }

    /// `url` redirects to `to` instead.
    pub(crate) fn location(mut self, url: &str, to: &str) -> Recorded {
        self.location.insert(url.to_string(), to.to_string());
        self
    }

    /// `url` answers with `body` instead.
    pub(crate) fn body(mut self, url: &str, body: &str) -> Recorded {
        self.get.insert(url.to_string(), body.as_bytes().to_vec());
        self
    }

    fn answer<T: Clone>(&self, what: &str, url: &str, from: &BTreeMap<String, T>) -> Result<T, FetchError> {
        self.log.borrow_mut().push(format!("{what} {url}"));
        if self.missing.contains(url) {
            return Err(FetchError::NotFound);
        }
        from.get(url).cloned().ok_or_else(|| FetchError::Failed(format!("unrecorded {what} {url}")))
    }

    pub(crate) fn asked(&self, needle: &str) -> bool {
        self.log.borrow().iter().any(|l| l.contains(needle))
    }
}

impl Fetch for Recorded {
    fn get(&self, url: &str, limit: u64) -> Result<Vec<u8>, FetchError> {
        let body = self.answer("get", url, &self.get)?;
        assert!(body.len() as u64 <= limit);
        Ok(body)
    }

    fn size(&self, url: &str) -> Result<u64, FetchError> {
        self.answer("size", url, &self.size)
    }

    fn location(&self, url: &str) -> Result<String, FetchError> {
        self.answer("location", url, &self.location)
    }

    fn digest(&self, url: &str) -> Result<(String, u64), FetchError> {
        self.answer("digest", url, &self.digest)
    }
}

pub(crate) fn defaults() -> Vec<String> {
    DEFAULT_PLATFORMS.iter().map(|p| p.to_string()).collect()
}

/// One of each kind of request, all answerable from the recordings.
pub(crate) fn project() -> Vec<Wanted> {
    vec![
        Wanted::tool("python", "3.13"),
        Wanted::tool("uv", "0.12.23"),
        Wanted::tool("node", "24"),
        Wanted::tool("pnpm", "12.26.0"),
        Wanted::tool("bun", "1.4.5"),
        Wanted::tool("go", "1.27"),
        Wanted::tool("rust", "1.93.1"),
        Wanted::tool("jq", "1.8.2"),
        Wanted::tool("fnox", "1.39.0"),
        Wanted::service("nats", "nats-server", "2.15"),
        Wanted::service("authz", "spicedb", "1.57.1"),
        Wanted::service("crdb", "cockroach", "25.4"),
    ]
}

fn fresh(fetch: &Recorded) -> Refreshed {
    let mut s = Session::new(fetch);
    refresh(&mut s, None, &project(), &defaults(), &Update::None).unwrap()
}

#[test]
fn a_whole_project_resolves_from_the_recordings_and_matches_the_golden_lock() {
    let fetch = Recorded::load();
    let out = fresh(&fetch);
    assert!(out.unsupported.is_empty(), "{:?}", out.unsupported);
    let mut lock = out.lock;
    lock.written_by = Some("stack 0.2.0".into());
    let text = lock::render(&lock).unwrap();
    // `STACK_BLESS=1` rewrites the golden file after a deliberate change to the recipes.
    if std::env::var_os("STACK_BLESS").is_some_and(|v| v == "1") {
        std::fs::write(fixtures().join("lock-v4.toml"), &text).unwrap();
    }
    let golden = std::fs::read_to_string(fixtures().join("lock-v4.toml")).unwrap();
    assert_eq!(text, golden, "the rendered lock differs from tests/fixtures/runtime/lock-v4.toml");
    assert!(!fetch.asked("api.github.com"));
}

#[test]
fn unchanged_requests_keep_their_rows_byte_for_byte_without_any_request() {
    let first = fresh(&Recorded::load()).lock;
    let offline = Recorded::offline();
    let mut s = Session::new(&offline);
    let again = refresh(&mut s, Some(&first), &project(), &defaults(), &Update::None).unwrap();
    assert_eq!(lock::render(&again.lock).unwrap(), lock::render(&first).unwrap());
    assert_eq!(s.requests(), 0);
    assert!(offline.log.borrow().is_empty());
}

/// A lock whose uv was resolved when its latest release was 0.12.23.
fn stale_uv_lock() -> Lock {
    let fetch = Recorded::load();
    let mut s = Session::new(&fetch);
    let wanted = vec![Wanted::tool("uv", "0.12.23"), Wanted::tool("jq", "1.8.2")];
    let mut lock = refresh(&mut s, None, &wanted, &defaults(), &Update::None).unwrap().lock;
    lock.tools.iter_mut().find(|p| p.name == "uv").unwrap().requested = "latest".into();
    lock
}

#[test]
fn without_an_update_a_moved_latest_keeps_its_pin() {
    let lock = stale_uv_lock();
    let wanted = vec![Wanted::tool("uv", "latest"), Wanted::tool("jq", "1.8.2")];
    let offline = Recorded::offline();
    let mut s = Session::new(&offline);
    let again = refresh(&mut s, Some(&lock), &wanted, &defaults(), &Update::None).unwrap();
    assert_eq!(again.lock, lock);
    assert_eq!(s.requests(), 0);
}

#[test]
fn an_update_of_one_tool_changes_only_that_tool() {
    let lock = stale_uv_lock();
    let wanted = vec![Wanted::tool("uv", "latest"), Wanted::tool("jq", "1.8.2")];
    let fetch = Recorded::load();
    let mut s = Session::new(&fetch);
    let update = Update::Only(["uv".to_string()].into());
    let again = refresh(&mut s, Some(&lock), &wanted, &defaults(), &update).unwrap();
    let uv = again.lock.tools.iter().find(|p| p.name == "uv").unwrap();
    assert_eq!((uv.requested.as_str(), uv.resolved.as_str()), ("latest", "0.13.13"));
    assert!(uv.targets.iter().all(|t| t.artifacts[0].url.contains("/download/0.13.13/")));
    let jq = |l: &Lock| l.tools.iter().find(|p| p.name == "jq").cloned().unwrap();
    assert_eq!(jq(&again.lock), jq(&lock));
    assert!(!fetch.asked("jqlang"), "{:?}", fetch.log.borrow());
}

#[test]
fn an_update_of_something_not_requested_is_refused() {
    let update = Update::Only(["ruby".to_string()].into());
    let e = steps(None, &[Wanted::tool("jq", "1.8.2")], &defaults(), &update).unwrap_err();
    assert!(e.to_string().contains("ruby"), "{e}");
}

#[test]
fn a_changed_request_is_resolved_again() {
    let fetch = Recorded::load();
    let mut s = Session::new(&fetch);
    let old = refresh(&mut s, None, &[Wanted::tool("python", "3.13.16")], &defaults(), &Update::None).unwrap().lock;
    assert_eq!(old.tools[0].resolved, "3.13.16");
    // An exact version in the release map needs no lookup of the latest release.
    assert!(!fetch.asked("latest-release.json"));
    let mut s = Session::new(&fetch);
    let new = refresh(&mut s, Some(&old), &[Wanted::tool("python", "3.13")], &defaults(), &Update::None).unwrap().lock;
    assert_eq!(new.tools[0].resolved, "3.13.18");
    assert!(new.tools[0].targets[0].artifacts[0].url.contains("+20261201-"));
}

#[test]
fn steps_keep_extend_or_resolve_from_the_lock_alone() {
    let lock = stale_uv_lock();
    let wanted = vec![Wanted::tool("uv", "latest"), Wanted::tool("jq", "1.8.3"), Wanted::tool("node", "24")];
    let mut more = defaults();
    more.push("macos-x64".into());
    let plan = steps(Some(&lock), &wanted, &more, &Update::None).unwrap();
    assert!(matches!(&plan[0], Step::Extend(pin, missing) if pin.name == "uv" && missing == &["macos-x64".to_string()]));
    assert_eq!(plan[1], Step::Resolve, "a changed version request");
    assert_eq!(plan[2], Step::Resolve, "nothing locked yet");
    // Fewer platforms: kept, with the dropped platform's target removed.
    let plan = steps(Some(&lock), &wanted[..1], &defaults()[..2], &Update::None).unwrap();
    let Step::Keep(pin) = &plan[0] else { panic!("{plan:?}") };
    assert_eq!(pin.targets.iter().map(|t| t.platform.as_str()).collect::<Vec<_>>(), ["linux-x64", "macos-arm64"]);
    // A request now spelled as a service, or an artifact, is not the same request.
    let as_service = [Wanted::service("uv", "uv", "latest")];
    assert_eq!(steps(Some(&lock), &as_service, &defaults(), &Update::None).unwrap(), vec![Step::Resolve]);
    assert!(steps(None, &[Wanted::tool("jq", "1"), Wanted::tool("jq", "1")], &defaults(), &Update::None).is_err());
}

#[test]
fn a_new_platform_is_added_at_the_pinned_version_and_old_targets_stay() {
    let fetch = Recorded::load();
    let mut s = Session::new(&fetch);
    let two = defaults()[..2].to_vec();
    let lock = refresh(&mut s, None, &[Wanted::tool("go", "1.27")], &two, &Update::None).unwrap().lock;
    let mut s = Session::new(&fetch);
    let again = refresh(&mut s, Some(&lock), &[Wanted::tool("go", "1.27")], &defaults(), &Update::None).unwrap().lock;
    let (old, new) = (&lock.tools[0], &again.tools[0]);
    assert_eq!(new.resolved, old.resolved);
    for t in &old.targets {
        assert_eq!(new.target(&t.platform), Some(t));
    }
    assert!(new.target("linux-arm64").is_some());
}

#[test]
fn a_platform_without_a_build_is_reported_for_that_target_only() {
    let fetch = Recorded::load();
    let mut s = Session::new(&fetch);
    let platforms: Vec<String> = ["macos-arm64", "linux-arm64-musl", "windows-x64", "linux-x64"].iter().map(|p| p.to_string()).collect();
    let r = resolve(&mut s, &Wanted::tool("node", "24"), &platforms).unwrap();
    assert_eq!(r.pin.targets.iter().map(|t| t.platform.as_str()).collect::<Vec<_>>(), ["linux-x64", "macos-arm64"]);
    let missing: Vec<&str> = r.unsupported.iter().map(|u| u.platform.as_str()).collect();
    assert_eq!(missing, ["linux-arm64-musl", "windows-x64"]);
    assert_eq!(r.pin.platforms, ["linux-arm64-musl", "linux-x64", "macos-arm64", "windows-x64"]);
    assert!(r.unsupported[0].reason.contains("musl"), "{:?}", r.unsupported);
    // An asset the upstream does not serve is the same: pnpm has no checksum file to consult.
    let gone = "https://github.com/pnpm/pnpm/releases/download/v12.26.0/pnpm-linux-arm64.tar.gz";
    let fetch = Recorded::load().missing(gone);
    let mut s = Session::new(&fetch);
    let r = resolve(&mut s, &Wanted::tool("pnpm", "12.26.0"), &defaults()).unwrap();
    assert_eq!(r.pin.targets.len(), 2);
    assert_eq!(r.unsupported.len(), 1);
    assert_eq!(r.unsupported[0].platform, "linux-arm64");
    assert!(r.unsupported[0].reason.contains(gone));
    assert_eq!(r.pin.platforms, defaults_sorted(), "the miss is recorded");
    assert_eq!(r.pin.coverage("linux-arm64"), lock::Coverage::Missing);
    assert_eq!(r.pin.coverage("macos-x64"), lock::Coverage::NotLocked);
}

fn defaults_sorted() -> Vec<String> {
    let mut d = defaults();
    d.sort();
    d
}

#[test]
fn a_recorded_miss_survives_an_identical_offline_compile_and_another_tools_update() {
    let gone = "https://github.com/pnpm/pnpm/releases/download/v12.26.0/pnpm-linux-arm64.tar.gz";
    let wanted = vec![Wanted::tool("pnpm", "12.26.0"), Wanted::tool("uv", "latest")];
    let fetch = Recorded::load().missing(gone);
    let mut s = Session::new(&fetch);
    let first = refresh(&mut s, None, &wanted, &defaults(), &Update::None).unwrap();
    assert_eq!(first.unsupported.len(), 1);
    let offline = Recorded::offline();
    let mut s = Session::new(&offline);
    let second = refresh(&mut s, Some(&first.lock), &wanted, &defaults(), &Update::None).unwrap();
    assert_eq!(lock::render(&second.lock).unwrap(), lock::render(&first.lock).unwrap());
    assert_eq!(s.requests(), 0);
    // Updating uv leaves pnpm's row, miss included, alone, even if pnpm has published since.
    let fetch = Recorded::load();
    let mut s = Session::new(&fetch);
    let third = refresh(&mut s, Some(&first.lock), &wanted, &defaults(), &Update::Only(["uv".to_string()].into())).unwrap();
    assert_eq!(third.lock.tools[0], first.lock.tools[0]);
    assert!(!fetch.asked("pnpm"));
}

#[test]
fn a_missing_checksum_line_is_a_miss_only_if_the_asset_does_not_exist() {
    let sums = "https://github.com/jqlang/jq/releases/download/jq-1.8.2/sha256sum.txt";
    let asset = "https://github.com/jqlang/jq/releases/download/jq-1.8.2/jq-macos-arm64";
    let body = "71b8d6e8f5fe81f6c6d0d110e3892251f6ce76ed095abd315e26e6e1193af3af  jq-1.8.2.tar.gz\n";
    let fetch = Recorded::load().body(sums, body).missing(asset);
    let mut s = Session::new(&fetch);
    let r = resolve(&mut s, &Wanted::tool("jq", "1.8.2"), &["macos-arm64".to_string()]).unwrap();
    assert!(r.pin.targets.is_empty());
    assert_eq!(r.pin.platforms, ["macos-arm64"]);
    let fetch = Recorded::load().body(sums, body);
    let mut s = Session::new(&fetch);
    let e = resolve(&mut s, &Wanted::tool("jq", "1.8.2"), &["macos-arm64".to_string()]).unwrap_err();
    assert_eq!(e, Error::Checksum { url: sums.into(), file: "jq-macos-arm64".into(), why: ChecksumError::Missing });
}

#[test]
fn an_artifact_larger_than_the_store_downloads_fails_at_lock_time() {
    let asset = "https://github.com/jqlang/jq/releases/download/jq-1.8.2/jq-macos-arm64";
    let mut fetch = Recorded::load();
    fetch.size.insert(asset.into(), crate::runtime::store::MAX_ARTIFACT + 1);
    let mut s = Session::new(&fetch);
    let e = resolve(&mut s, &Wanted::tool("jq", "1.8.2"), &["macos-arm64".to_string()]).unwrap_err();
    assert!(e.to_string().contains("more than the store downloads"), "{e}");
}

/// jq's release `1.7`, on macOS and Linux x64, with the tags given.
fn jq_17(tags: &[&str]) -> Recorded {
    let dl = "https://github.com/jqlang/jq/releases/download/jq-1.7";
    let refs: String = tags.iter().map(|t| format!("003f0000000000000000000000000000000000000000 refs/tags/{t}\n")).collect();
    let mut fetch = Recorded::offline()
        .body("https://github.com/jqlang/jq.git/info/refs?service=git-upload-pack", &refs)
        .body(&format!("{dl}/sha256sum.txt"), &format!("{}  jq-macos-arm64\n{}  jq-linux-amd64\n", "1".repeat(64), "2".repeat(64)));
    fetch.size.insert(format!("{dl}/jq-macos-arm64"), 10);
    fetch.size.insert(format!("{dl}/jq-linux-amd64"), 20);
    fetch
}

#[test]
fn a_pinned_two_component_version_stays_exact_when_a_platform_is_added() {
    let fetch = jq_17(&["jq-1.7"]);
    let mut s = Session::new(&fetch);
    let lock = refresh(&mut s, None, &[Wanted::tool("jq", "1.7")], &["macos-arm64".to_string()], &Update::None).unwrap().lock;
    assert_eq!(lock.tools[0].resolved, "1.7");
    // Upstream has since released 1.7.1; the pin is still 1.7.
    let fetch = jq_17(&["jq-1.7", "jq-1.7.1"]);
    let mut s = Session::new(&fetch);
    let two = vec!["macos-arm64".to_string(), "linux-x64".to_string()];
    let again = refresh(&mut s, Some(&lock), &[Wanted::tool("jq", "1.7")], &two, &Update::None).unwrap().lock;
    assert_eq!(again.tools[0].resolved, "1.7");
    assert!(again.tools[0].target("linux-x64").unwrap().artifacts[0].url.ends_with("/jq-1.7/jq-linux-amd64"));
    assert!(!fetch.asked("info/refs"));
}

#[test]
fn a_missing_checksum_file_is_a_miss_only_if_the_asset_does_not_exist() {
    let arm = "https://binaries.cockroachdb.com/cockroach-v25.4.16.linux-arm64.tgz";
    let fetch = Recorded::load().missing(&format!("{arm}.sha256sum")).missing(arm);
    let mut s = Session::new(&fetch);
    let out = refresh(&mut s, None, &[Wanted::service("crdb", "cockroach", "25.4")], &defaults(), &Update::None).unwrap();
    let pin = &out.lock.services[0];
    assert_eq!(pin.targets.iter().map(|t| t.platform.as_str()).collect::<Vec<_>>(), ["linux-x64", "macos-arm64"]);
    assert_eq!(pin.coverage("linux-arm64"), lock::Coverage::Missing);
    // The asset exists, but its checksum file does not: fails closed.
    let fetch = Recorded::load().missing(&format!("{arm}.sha256sum"));
    let mut s = Session::new(&fetch);
    let e = refresh(&mut s, None, &[Wanted::service("crdb", "cockroach", "25.4")], &defaults(), &Update::None).unwrap_err();
    assert!(matches!(e, Error::Checksum { why: ChecksumError::Missing, .. }), "{e}");
}

#[test]
fn a_query_in_a_generic_url_does_not_change_the_format() {
    let spec = ArtifactSpec { url: Some("https://example.com/tool-{version}.tar.gz?download=1".into()), ..Default::default() };
    let mut fetch = Recorded::offline();
    fetch.digest.insert("https://example.com/tool-2.0.0.tar.gz?download=1".into(), (format!("{:064x}", 3), 10));
    let mut s = Session::new(&fetch);
    let r = resolve(&mut s, &Wanted::artifact("tool", "2.0.0", spec), &["macos-arm64".to_string()]).unwrap();
    let a = &r.pin.targets[0].artifacts[0];
    assert_eq!((a.format, a.name.as_deref(), a.url.as_str()), (lock::Format::TarGz, None, "https://example.com/tool-2.0.0.tar.gz?download=1"));

    // A URL with no path has no file name: its host is never read as one.
    let spec = ArtifactSpec { url: Some("https://download.example.zip?version={version}".into()), ..Default::default() };
    let mut fetch = Recorded::offline();
    fetch.digest.insert("https://download.example.zip?version=2.0.0".into(), (format!("{:064x}", 4), 10));
    let mut s = Session::new(&fetch);
    let r = resolve(&mut s, &Wanted::artifact("tool", "2.0.0", spec), &["macos-arm64".to_string()]).unwrap();
    assert_eq!(r.pin.targets[0].artifacts[0].format, lock::Format::Bin);
}

#[test]
fn an_added_platform_keeps_the_pinned_python_build_or_records_a_miss() {
    let fetch = Recorded::load();
    let mut s = Session::new(&fetch);
    let mut lock = refresh(&mut s, None, &[Wanted::tool("python", "3.13")], &["macos-arm64".to_string()], &Update::None).unwrap().lock;
    // As if it had been resolved from a later build that python-build-standalone has since
    // superseded as its latest release.
    let pin = &mut lock.tools[0];
    assert_eq!(pin.tag.as_deref(), Some("20261201"));
    pin.tag = Some("20261207".into());
    let a = &mut pin.targets[0].artifacts[0];
    a.url = a.url.replace("20261201", "20261207");
    lock::validate(&lock).unwrap();
    let base = "https://github.com/astral-sh/python-build-standalone/releases/download/20261207";
    let linux = format!("{base}/cpython-3.13.18+20261207-x86_64-unknown-linux-gnu-install_only.tar.gz");
    let mut fetch = Recorded::offline()
        .body(&format!("{base}/SHA256SUMS"), &format!("{}  cpython-3.13.18+20261207-x86_64-unknown-linux-gnu-install_only.tar.gz\n", "4".repeat(64)))
        .missing(&format!("{base}/cpython-3.13.18+20261207-aarch64-unknown-linux-gnu-install_only.tar.gz"));
    fetch.size.insert(linux.clone(), 99);
    let mut s = Session::new(&fetch);
    let again = refresh(&mut s, Some(&lock), &[Wanted::tool("python", "3.13")], &defaults(), &Update::None).unwrap();
    let pin = &again.lock.tools[0];
    assert_eq!(pin.tag.as_deref(), Some("20261207"));
    assert_eq!(pin.target("linux-x64").unwrap().artifacts[0].url, linux);
    assert_eq!(pin.coverage("linux-arm64"), lock::Coverage::Missing, "a build without the platform is a miss, not another build");
    assert!(!fetch.asked("latest-release.json"));
}

#[test]
fn system_and_path_tools_are_pinned_without_targets_or_requests() {
    let offline = Recorded::offline();
    let mut s = Session::new(&offline);
    let wanted = vec![Wanted::tool("ruby", "system"), Wanted::tool("java", "path:../jdk")];
    let out = refresh(&mut s, None, &wanted, &defaults(), &Update::None).unwrap();
    assert_eq!(s.requests(), 0);
    let text = lock::render(&out.lock).unwrap();
    assert!(text.contains("name = \"java\"\nkind = \"path\"\npath = \"../jdk\"\n"), "{text}");
    assert!(text.contains("name = \"ruby\"\nkind = \"system\"\n"), "{text}");
    assert_eq!(lock::render(&lock::parse(&text).unwrap()).unwrap(), text);
    let plan = steps(Some(&out.lock), &wanted, &defaults(), &Update::None).unwrap();
    assert!(plan.iter().all(|p| matches!(p, Step::Keep(_))), "{plan:?}");
    // A changed path is a changed request.
    let moved = [Wanted::tool("java", "path:../jdk21")];
    assert_eq!(steps(Some(&out.lock), &moved, &defaults(), &Update::None).unwrap(), vec![Step::Resolve]);
    assert!(resolve(&mut s, &Wanted::tool("java", "path:"), &defaults()).is_err());
}

#[test]
fn a_bad_upstream_checksum_fails_the_request() {
    let sums = "https://github.com/jqlang/jq/releases/download/jq-1.8.2/sha256sum.txt";
    let digest = "2d75340ba57a4b4b4c8708a21c2dc8e958a48aaa8bba13b27f77f6e4c0eca07e";
    for (body, why) in [
        (format!("{digest}  jq-macos-arm64.sig\n"), ChecksumError::Missing),
        (format!("{digest}  jq-macos-arm64\n{digest}  jq-macos-arm64\n"), ChecksumError::Duplicate),
        (format!("{}  jq-macos-arm64\n", &digest[..40]), ChecksumError::Length(40)),
    ] {
        let fetch = Recorded::load().body(sums, &body);
        let mut s = Session::new(&fetch);
        let e = resolve(&mut s, &Wanted::tool("jq", "1.8.2"), &["macos-arm64".to_string()]).unwrap_err();
        assert_eq!(e, Error::Checksum { url: sums.into(), file: "jq-macos-arm64".into(), why });
    }
}

#[test]
fn requests_outside_the_catalog_or_with_retired_selectors_are_refused() {
    let offline = Recorded::offline();
    let mut s = Session::new(&offline);
    for w in [Wanted::tool("ruby", "3.4"), Wanted::tool("python", "prefix:3.13"), Wanted::service("db", "jq", "1.8.2"), Wanted::tool("redis", "7")] {
        assert!(matches!(resolve(&mut s, &w, &defaults()), Err(Error::Invalid(_))), "{w:?}");
    }
    assert_eq!(s.requests(), 0);
}

#[test]
fn a_tool_named_mailpit_can_still_select_an_older_release_by_prefix() {
    let mut fetch = Recorded::offline().body(
        "https://github.com/axllent/mailpit.git/info/refs?service=git-upload-pack",
        "003f0000000000000000000000000000000000000000 refs/tags/v1.2.3\n",
    );
    let url = "https://github.com/axllent/mailpit/releases/download/v1.2.3/mailpit-linux-amd64.tar.gz";
    fetch.digest.insert(url.into(), ("a".repeat(64), 123));
    Recipe::Mailpit.check_request("1.2").unwrap();
    let r = resolve(&mut Session::new(&fetch), &Wanted::tool("mailpit", "1.2"), &["linux-x64".into()]).unwrap();
    assert_eq!(r.pin.resolved, "1.2.3");
    crate::runtime::catalog::check_pin(&r.pin).unwrap();

    let repo = "https://github.com/example/mailpit";
    let mut fetch = Recorded::offline().body(
        &format!("{repo}.git/info/refs?service=git-upload-pack"),
        "003f0000000000000000000000000000000000000000 refs/tags/v1.2\n",
    );
    fetch.digest.insert(format!("{repo}/releases/download/v1.2/tool.tar.gz"), ("b".repeat(64), 123));
    let artifact = ArtifactSpec { github: Some("example/mailpit".into()), asset: Some("tool.tar.gz".into()), ..Default::default() };
    let r = resolve(&mut Session::new(&fetch), &Wanted::artifact("mailpit", "1.2", artifact), &["linux-x64".into()]).unwrap();
    assert_eq!(r.pin.resolved, "1.2");
    crate::runtime::catalog::check_pin(&r.pin).unwrap();
}

#[test]
fn a_generic_artifact_resolves_through_the_same_path() {
    let spec = ArtifactSpec {
        github: Some("axllent/mailpit".into()),
        asset: Some("mailpit-{os}-{arch}.tar.gz".into()),
        strip: 0,
        bin: vec![".".into()],
        ..Default::default()
    };
    let tags = "https://github.com/axllent/mailpit.git/info/refs?service=git-upload-pack";
    let mut fetch = Recorded::offline()
        .body(tags, "003f0000000000000000000000000000000000000000 refs/tags/v1.22.3\n003f0000000000000000000000000000000000000000 refs/tags/1.22.3\n")
        .missing("https://github.com/axllent/mailpit/releases/download/v1.22.3/mailpit-linux-arm64.tar.gz");
    for (platform, os, arch) in [("macos-arm64", "darwin", "arm64"), ("linux-x64", "linux", "amd64")] {
        let url = format!("https://github.com/axllent/mailpit/releases/download/v1.22.3/mailpit-{os}-{arch}.tar.gz");
        fetch.digest.insert(url, (format!("{:064x}", platform.len()), 1000));
    }
    let mut s = Session::new(&fetch);
    let r = resolve(&mut s, &Wanted::artifact("mailpit", "1.22.3", spec.clone()), &defaults()).unwrap();
    assert_eq!(r.pin.kind, Some(Kind::Artifact));
    assert_eq!(r.pin.spec.as_ref(), Some(&spec));
    let t = r.pin.target("linux-x64").unwrap();
    assert_eq!(t.artifacts[0].checksum, lock::Checksum::Computed);
    assert_eq!(t.artifacts[0].format, lock::Format::TarGz);
    assert_eq!(t.bin, ["."]);
    // One tag, v1.22.3, for every platform, recorded; linux-arm64 has no asset under it.
    assert_eq!(r.pin.tag.as_deref(), Some("v1.22.3"));
    assert_eq!(r.unsupported.len(), 1);
    assert!(!fetch.asked("download/1.22.3/"));
    // A tag the repository does not have fails the request.
    let fetch2 = Recorded::offline().body(tags, "003f0000000000000000000000000000000000000000 refs/tags/v1.0.0\n");
    let mut s2 = Session::new(&fetch2);
    assert!(matches!(resolve(&mut s2, &Wanted::artifact("mailpit", "1.22.3", spec.clone()), &defaults()), Err(Error::Version { .. })));
    // An asset name is one encoded path segment.
    let hashy = ArtifactSpec { asset: Some("mailpit %{os}.tar.gz".into()), ..spec.clone() };
    let url = "https://github.com/axllent/mailpit/releases/download/v1.22.3/mailpit%20%25darwin.tar.gz";
    let mut fetch3 = Recorded::offline().body(tags, "003f0000000000000000000000000000000000000000 refs/tags/v1.22.3\n");
    fetch3.digest.insert(url.into(), (format!("{:064x}", 1), 5));
    let mut s3 = Session::new(&fetch3);
    let r = resolve(&mut s3, &Wanted::artifact("mailpit", "1.22.3", hashy), &["macos-arm64".to_string()]).unwrap();
    assert_eq!(r.pin.targets[0].artifacts[0].url, url);
    // latest is not an exact version.
    assert!(matches!(resolve(&mut s, &Wanted::artifact("mailpit", "latest", spec), &defaults()), Err(Error::Invalid(_))));
    // A raw executable takes its name from bin.
    let raw = ArtifactSpec { url: Some("https://example.com/tool-{version}-{triple}".into()), bin: vec!["tool".into()], ..Default::default() };
    let mut fetch = Recorded::offline();
    fetch.digest.insert("https://example.com/tool-2.0.0-aarch64-apple-darwin".into(), (format!("{:064x}", 7), 10));
    let mut s = Session::new(&fetch);
    let r = resolve(&mut s, &Wanted::artifact("tool", "2.0.0", raw), &["macos-arm64".to_string()]).unwrap();
    let a = &r.pin.targets[0].artifacts[0];
    assert_eq!((a.format, a.name.as_deref()), (lock::Format::Bin, Some("tool")));
}

/// Resolves every catalog entry against the real network on the default platforms. Run by hand
/// (`cargo test --lib -- --ignored live_resolve`). Hashing the downloads without a checksum
/// file transfers over a gigabyte, mostly Meilisearch.
#[test]
#[ignore = "reaches the network"]
fn live_resolve_every_catalog_entry() {
    let live = Live::default();
    let mut s = Session::new(&live);
    let mut failures = Vec::new();
    let mut wanted: Vec<Wanted> = crate::runtime::catalog::NAMES
        .iter()
        .map(|name| if crate::runtime::catalog::find(name).unwrap().is_service() { Wanted::service(name, name, "latest") } else { Wanted::tool(name, "latest") })
        .collect();
    wanted.push(Wanted::tool("python", "3.13.16"));
    for w in &wanted {
        let before = s.requests();
        let tool = w.service.as_deref().unwrap_or(&w.name);
        let mut expected = crate::runtime::catalog::find(tool).unwrap().lock_platforms(&defaults());
        expected.sort();
        match resolve(&mut s, w, &defaults()) {
            Ok(r) if r.pin.targets.iter().map(|t| &t.platform).ne(expected.iter()) || !r.unsupported.is_empty() => {
                let got: Vec<&str> = r.pin.targets.iter().map(|t| t.platform.as_str()).collect();
                eprintln!("{} {}: FAILED targets {got:?}, expected {expected:?}, unsupported {:?}", w.name, w.requested, r.unsupported);
                failures.push(format!("{}: targets {got:?}, expected {expected:?}", w.name));
            }
            Ok(r) => eprintln!(
                "{} {} -> {}: {} targets, unsupported {:?}, {} requests",
                w.name,
                w.requested,
                r.pin.resolved,
                r.pin.targets.len(),
                r.unsupported,
                s.requests() - before
            ),
            Err(e) => {
                eprintln!("{} {}: FAILED {e}", w.name, w.requested);
                failures.push(format!("{}: {e}", w.name));
            }
        }
    }
    eprintln!("total requests: {}", s.requests());
    assert!(failures.is_empty(), "{failures:#?}");
}

#[test]
fn updating_everything_resolves_every_row_again() {
    let lock = stale_uv_lock();
    let wanted = vec![Wanted::tool("uv", "latest"), Wanted::tool("jq", "1.8.2")];
    let plan = steps(Some(&lock), &wanted, &defaults(), &Update::All).unwrap();
    assert_eq!(plan, vec![Step::Resolve, Step::Resolve]);
    let fetch = Recorded::load();
    let mut s = Session::new(&fetch);
    let again = refresh(&mut s, Some(&lock), &wanted, &defaults(), &Update::All).unwrap().lock;
    assert_eq!(again.tools[0].resolved, "0.13.13");
    // jq's request names one release, so resolving it again gives the same row.
    assert_eq!(again.tools[1], lock.tools[1]);
}

#[test]
fn live_metadata_probes_share_the_callers_deadline_with_downloads() {
    use crate::runtime::testutil::{ok, serve};

    // With time left every operation reaches the HTTPS check. Once expired,
    // even building a plain HTTP request would give the wrong error.
    let live = Live::default();
    let fixture = serve(ok(b"artifact"));
    let url = format!("http://{}/artifact", fixture.addr);
    let check = |why: &str| {
        let expected = FetchError::Failed(why.into());
        assert_eq!(live.get(&url, 1024).unwrap_err(), expected);
        assert_eq!(live.digest(&url).unwrap_err(), expected);
        assert_eq!(live.size(&url).unwrap_err(), expected);
        assert_eq!(live.location(&url).unwrap_err(), expected);
    };
    check(crate::runtime::fetch::BAD_REDIRECT);
    let _expired = crate::process::deadline_scope(Some(std::time::Instant::now()));
    check("timeout: global");
    assert_eq!(fixture.served(), 0);
}

#[test]
fn only_a_typed_404_status_is_not_found() {
    use crate::runtime::fetch::Error as Fetch;
    assert!(matches!(from_fetch(Fetch::Status(404)), FetchError::NotFound));
    match from_fetch(Fetch::Status(500)) {
        FetchError::Failed(why) => assert_eq!(why, "http status: 500"),
        other => panic!("{other:?}"),
    }
    // Text that reads like a 404 is not one: the status is typed, never matched as a string.
    match from_fetch(Fetch::Download("http status: 404".into())) {
        FetchError::Failed(why) => assert_eq!(why, "http status: 404"),
        other => panic!("{other:?}"),
    }
}
