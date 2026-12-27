use super::*;
use crate::runtime::platform::Libc;
use crate::runtime::resolve::tests::Recorded;
use std::fs;

const JQ: &str = "https://github.com/jqlang/jq/releases/download/jq-1.8.2";

struct Checkout {
    _dir: tempfile::TempDir,
    root: PathBuf,
    base: PathBuf,
}

impl Checkout {
    fn new(manifest: &str) -> Checkout {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().to_path_buf();
        let root = base.join("app");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("stack.toml"), manifest).unwrap();
        Checkout { _dir: dir, root, base }
    }

    fn opts(&self, mode: Mode, write: bool) -> Options {
        Options {
            root: self.root.clone(),
            mode,
            write,
            cache: self.base.join("cache"),
            state: self.base.join("state"),
            reassign_ports: false,
        }
    }

    fn run(&self, mode: Mode, write: bool, fetch: &dyn Fetch, host: &Host) -> Result<Report> {
        compile(&self.opts(mode, write), &Native { fetch, host: host.clone(), data: self.base.join("data") })
    }

    fn lock(&self) -> String {
        fs::read_to_string(self.root.join(LOCK_FILE)).unwrap()
    }

    fn write_lock(&self, text: &str) {
        fs::write(self.root.join(LOCK_FILE), text).unwrap();
    }
}

fn host(os: &str, arch: &str) -> Host {
    Host { os: os.into(), arch: arch.into(), libc: (os == "linux").then_some(Libc::Gnu), avx2: true }
}

fn linux() -> Host {
    host("linux", "x64")
}

const JQ_ONLY: &str = "[tools]\njq = \"1.8.2\"\n";

#[test]
fn preview_matches_the_written_order_after_reordering_probed_services() {
    let service = |name: &str| format!("[services.{name}]\nrun='true'\n[services.{name}.identity]\ncommand='true'\n");
    let c = Checkout::new(&(service("one") + &service("two")));
    let fetch = Recorded::load();
    c.run(Mode::UseLock, true, &fetch, &linux()).unwrap();
    fs::write(c.root.join("stack.toml"), service("two") + &service("one")).unwrap();
    let written = c.run(Mode::Frozen, true, &fetch, &linux()).unwrap();
    let preview = c.run(Mode::Frozen, false, &fetch, &linux()).unwrap();
    assert!(written.identities.iter().eq(preview.identities.iter()), "token order changed");
    assert!(written.ports.iter().eq(preview.ports.iter()), "port order changed");
}

#[test]
fn node_range_pins_are_checked_even_without_the_network() {
    let c = Checkout::new("[tools]\nnode = '>=20 <25'\npnpm = '10.34.9'\n");
    let fetch = Recorded::load();
    c.run(Mode::UseLock, true, &fetch, &linux()).unwrap();
    let lock = c.lock();
    assert!(lock.contains("requested = \">=20 <25\""));
    let package = c.root.join("package.json");
    fs::write(&package, r#"{"engines":{"node":"^24"},"packageManager":"pnpm@10.34.9"}"#).unwrap();
    let report = c.run(Mode::Frozen, false, &fetch, &linux()).unwrap();
    assert!(crate::init::conflicts(&c.root, &report).is_empty());
    fs::write(&package, r#"{"engines":{"node":"20.x || 22.x"},"packageManager":"pnpm@9.15.9"}"#).unwrap();
    let issues = crate::init::conflicts(&c.root, &report);
    assert_eq!(issues.len(), 2);
    assert!(issues[0].contains("24.23.0") && issues[1].contains("pnpm@9.15.9"));
    c.write_lock(&lock.replace("resolved = \"24.23.0\"", "resolved = \"26.14.0\""));
    let err = c.run(Mode::Frozen, false, &fetch, &linux()).unwrap_err();
    assert!(err.message.contains("does not satisfy"), "{err}");
}

#[test]
fn a_fresh_compile_writes_a_version_4_lock_and_nothing_for_a_provider() {
    let c = Checkout::new(JQ_ONLY);
    let fetch = Recorded::load();
    let r = c.run(Mode::UseLock, true, &fetch, &linux()).unwrap();
    assert_eq!((r.provider, r.lock_changed, r.written), ("native", true, true));
    assert_eq!(r.output, c.root.join("stack.lock"));
    let text = c.lock();
    assert!(text.starts_with(v4::HEADER) && text.contains("version = 4\n"), "{text}");
    let lock = v4::parse(&text).unwrap();
    assert_eq!(lock.written_by.as_deref(), Some(crate::lock::writer().as_str()));
    let jq = &lock.tools[0];
    assert_eq!((jq.name.as_str(), jq.resolved.as_str(), jq.kind), ("jq", "1.8.2", Some(Kind::Catalog)));
    assert_eq!(jq.platforms, ["linux-arm64", "linux-x64", "macos-arm64"]);
    assert_eq!(r.versions[0].resolved.as_deref(), Some("1.8.2"));
    assert!(!c.root.join(".config").exists(), "no provider configuration");
    assert!(fetch.asked(JQ));
}

#[test]
fn an_unchanged_recompile_makes_no_request_and_keeps_the_file() {
    let c = Checkout::new(JQ_ONLY);
    c.run(Mode::UseLock, true, &Recorded::load(), &linux()).unwrap();
    let before = c.lock();
    let offline = Recorded::offline();
    let r = c.run(Mode::UseLock, true, &offline, &linux()).unwrap();
    assert!(!r.lock_changed);
    assert!(offline.log.borrow().is_empty(), "{:?}", offline.log.borrow());
    assert_eq!(c.lock(), before);
    c.run(Mode::Frozen, true, &offline, &linux()).unwrap();
    let inspected = c.run(project::inspect_mode(&c.root), false, &offline, &linux()).unwrap();
    assert_eq!(inspected.versions[0].resolved.as_deref(), Some("1.8.2"));
    assert!(offline.log.borrow().is_empty());
    assert_eq!(c.lock(), before);
}

#[test]
fn inspect_without_a_lock_resolves_nothing_and_writes_nothing() {
    let c = Checkout::new(JQ_ONLY);
    let offline = Recorded::offline();
    let r = c.run(project::inspect_mode(&c.root), false, &offline, &linux()).unwrap();
    assert_eq!(r.versions[0].resolved, None);
    assert!(!r.written && !c.root.join(LOCK_FILE).exists());
    assert!(offline.log.borrow().is_empty());
}

/// With no stack.lock on disk a compile would write one, so inspect says the lock would change,
/// still offline and writing nothing; once compiled, it says it would not.
#[test]
fn inspect_before_the_first_compile_says_the_lock_would_change() {
    let c = Checkout::new(JQ_ONLY);
    let offline = Recorded::offline();
    let r = c.run(project::inspect_mode(&c.root), false, &offline, &linux()).unwrap();
    assert!(r.lock_changed, "a compile now would write stack.lock");
    assert!(!r.written && !c.root.join(LOCK_FILE).exists());
    assert!(offline.log.borrow().is_empty(), "{:?}", offline.log.borrow());
    c.run(Mode::UseLock, true, &Recorded::load(), &linux()).unwrap();
    assert!(!c.run(project::inspect_mode(&c.root), false, &offline, &linux()).unwrap().lock_changed);
    assert!(offline.log.borrow().is_empty(), "{:?}", offline.log.borrow());
}

#[test]
fn locked_operations_refuse_a_missing_older_or_unreadable_lock() {
    let c = Checkout::new(JQ_ONLY);
    let offline = Recorded::offline();
    let e = c.run(Mode::Frozen, true, &offline, &linux()).unwrap_err();
    assert_eq!((e.code, e.message.as_str()), ("lock_outdated", "stack.lock does not exist"));
    for version in 1..=3 {
        let tools = if version == 1 { "" } else { "[[tool]]\nname = \"jq\"\nrequested = \"1.8.2\"\nresolved = \"1.8.2\"\n" };
        c.write_lock(&format!("version = {version}\n{tools}"));
        for (mode, write) in [(Mode::Frozen, true), (project::inspect_mode(&c.root), false)] {
            let e = c.run(mode, write, &offline, &linux()).unwrap_err();
            assert_eq!(e.code, "lock_outdated", "v{version}");
            assert_eq!(e.details[0], json!({ "lock_version": version, "required_version": 4 }));
            assert!(e.hint.as_deref().unwrap().contains("migrate stack.lock to version 4"), "{e:?}");
        }
    }
    assert!(offline.log.borrow().is_empty());
    for (text, why) in [("version = 5\n", "unsupported stack.lock version 5"), ("version = 4\n[[tool]]\nname = 1\n", "stack.lock"), ("not toml", "stack.lock:1"), ("[x]\n", "no supported")] {
        c.write_lock(text);
        let e = c.run(Mode::Frozen, true, &offline, &linux()).unwrap_err();
        assert_eq!(e.code, "lock_invalid", "{text}");
        assert!(e.message.contains(why), "{text}: {}", e.message);
        assert_eq!(c.lock(), text, "never rewritten");
    }
}

#[test]
fn a_lock_a_newer_stack_wrote_is_never_offered_for_replacement() {
    let c = Checkout::new(JQ_ONLY);
    let offline = Recorded::offline();
    for (writer, offered) in [("stack 99.3.0", false), ("stack 99.0.0-rc.1", false), ("something else", false), ("stack 0.1.27", true)] {
        for rest in ["novel = true\n", "[[tool]]\nname = \"jq\"\nkind = \"novel\"\n", "novel syntax\n"] {
            c.write_lock(&format!("version = 4\nwritten_by = \"{writer}\"\n{rest}"));
            let e = c.run(Mode::Frozen, false, &offline, &linux()).unwrap_err();
            assert_eq!((e.code, !e.next(None).is_empty()), ("lock_invalid", offered), "{writer} {rest}: {e}");
            assert_eq!(e.effective_hint().unwrap().contains("--update"), offered, "{e}");
        }
    }
}

#[test]
fn update_replaces_an_unreadable_lock() {
    let c = Checkout::new(JQ_ONLY);
    c.write_lock("version = 4\n[[tool]]\nname = 1\n");
    c.run(Mode::Update, true, &Recorded::load(), &linux()).unwrap();
    assert_eq!(v4::parse(&c.lock()).unwrap().tools[0].resolved, "1.8.2");
}

/// A version 3 lock with a local bundle and jq requested as `1.8`, pinned at 1.8.2.
fn v3_checkout(resolved: &str) -> Checkout {
    let c = Checkout::new("[[use]]\nbundle = \"path:../b\"\n\n[tools]\njq = \"1.8\"\n");
    let bundle = c.base.join("b");
    fs::create_dir_all(&bundle).unwrap();
    fs::write(bundle.join("bundle.toml"), "[bundle]\nname = \"b\"\n\n[env]\nFROM_B = \"{{bundle_dir}}\"\n").unwrap();
    c
        .write_lock(&format!("version = 3\n\n[[bundle]]\nsource = \"path:../b\"\nname = \"b\"\ncontent_hash = \"{}\"\n\n[[tool]]\nname = \"jq\"\nrequested = \"1.8\"\nresolved = \"{resolved}\"\n\n[[tool]]\nname = \"pitchfork\"\nrequested = \"1\"\nresolved = \"1.0.0\"\n\n[provider_lock]\nprovider = \"x\"\n", bundle_hash(&c)));
    c
}

fn bundle_hash(c: &Checkout) -> String {
    let source = Source::parse("path:../b", &c.root).unwrap();
    source.fetch("path:../b", None, Mode::UseLock, &c.base.join("cache")).unwrap().content_hash
}

#[test]
fn a_version_3_lock_migrates_once_keeping_bundle_pins_and_exact_versions() {
    let c = v3_checkout("1.8.2");
    let fetch = Recorded::load();
    let r = c.run(Mode::UseLock, true, &fetch, &linux()).unwrap();
    assert!(r.lock_changed);
    assert!(!fetch.asked("info/refs"), "{:?}", fetch.log.borrow());
    let lock = v4::parse(&c.lock()).unwrap();
    assert_eq!(lock.bundles.len(), 1);
    assert_eq!((lock.bundles[0].source.as_str(), lock.bundles[0].name.as_str()), ("path:../b", "b"));
    assert_eq!(lock.tools.len(), 1, "the pin Stack added for its provider is dropped");
    assert_eq!((lock.tools[0].requested.as_str(), lock.tools[0].resolved.as_str()), ("1.8", "1.8.2"));
    assert_eq!(lock.tools[0].targets.len(), 3);
    assert!(!c.lock().contains("provider"), "the embedded provider lock is discarded");
    assert_eq!(r.versions[0].moved_from, None);
    let offline = Recorded::offline();
    assert!(!c.run(Mode::UseLock, true, &offline, &linux()).unwrap().lock_changed);
    assert!(offline.log.borrow().is_empty());
}

/// The directory Stack 0.1.x generated its old provider's files in, under a checkout.
const OLD_DIR: &str = ".config/mise";
/// The rendered artifact lock among them.
const OLD_LOCK: &str = super::GENERATED_PROVIDER_FILES[1].0;

/// What Stack 0.1.x generated in [`OLD_DIR`], each file with the header it wrote.
fn write_generated_provider_files(root: &Path) {
    let dir = root.join(OLD_DIR);
    fs::create_dir_all(dir.join("conf.d")).unwrap();
    let header = |i: usize| match super::GENERATED_PROVIDER_FILES[i].1 {
        Generated::FirstLine(line) => line,
        Generated::Exactly(_) => unreachable!("only the ignore file is matched whole"),
    };
    fs::write(dir.join("conf.d/stack.toml"), format!("{}\n[tools]\njq = \"1.8.2\"\n", header(0))).unwrap();
    fs::write(dir.join(OLD_LOCK), format!("{}\n[[tools.jq]]\nversion = \"1.8.2\"\n", header(1))).unwrap();
    fs::write(dir.join(".gitignore"), GENERATED_PROVIDER_IGNORE).unwrap();
}

#[test]
fn every_older_lock_migrates_to_version_4_and_only_stacks_generated_provider_files_go() {
    for version in 1..=3 {
        let c = Checkout::new(JQ_ONLY);
        let tools = if version == 1 { "" } else { "[[tool]]\nname = \"jq\"\nrequested = \"1.8.2\"\nresolved = \"1.8.2\"\n" };
        c.write_lock(&format!("version = {version}\n{tools}"));
        write_generated_provider_files(&c.root);
        let old = c.root.join(OLD_DIR);
        fs::write(old.join("config.toml"), "[tools]\nnode = \"22\"\n").unwrap();
        fs::write(old.join("conf.d/mine.toml"), "[env]\nX = \"1\"\n").unwrap();
        let not_first = format!("# mine\n{}", fs::read_to_string(old.join(OLD_LOCK)).unwrap());

        let r = c.run(Mode::UseLock, true, &Recorded::load(), &linux()).unwrap();
        assert!(r.lock_changed, "v{version}");
        let text = c.lock();
        assert!(text.starts_with(v4::HEADER) && text.contains("version = 4\n"), "v{version}: {text}");
        assert_eq!(v4::parse(&text).unwrap().tools[0].resolved, "1.8.2", "v{version}");
        for (gone, _) in super::GENERATED_PROVIDER_FILES {
            assert!(!old.join(gone).exists(), "v{version}: {gone} is still there");
        }
        assert_eq!(fs::read_to_string(old.join("config.toml")).unwrap(), "[tools]\nnode = \"22\"\n");
        assert_eq!(fs::read_to_string(old.join("conf.d/mine.toml")).unwrap(), "[env]\nX = \"1\"\n");
        let removed = r.warnings.iter().find(|w| w.contains("retired provider")).unwrap_or_else(|| panic!("v{version}: {:?}", r.warnings));
        for (name, _) in super::GENERATED_PROVIDER_FILES {
            assert!(removed.contains(&format!("{OLD_DIR}/{name}")), "{removed}");
        }

        fs::write(old.join(OLD_LOCK), &not_first).unwrap();
        let r = c.run(Mode::UseLock, true, &Recorded::offline(), &linux()).unwrap();
        assert_eq!(fs::read_to_string(old.join(OLD_LOCK)).unwrap(), not_first);
        assert!(r.warnings.iter().all(|w| !w.contains("retired provider")), "{:?}", r.warnings);
    }
}

#[test]
fn generated_provider_files_alone_leave_no_config_directory_and_a_link_is_never_followed() {
    let c = Checkout::new(JQ_ONLY);
    c.write_lock("version = 3\n[[tool]]\nname = \"jq\"\nrequested = \"1.8.2\"\nresolved = \"1.8.2\"\n");
    write_generated_provider_files(&c.root);
    c.run(Mode::UseLock, true, &Recorded::load(), &linux()).unwrap();
    assert!(!c.root.join(".config").exists(), "the directories it emptied are gone");

    let other = c.base.join("other");
    write_generated_provider_files(&other);
    fs::create_dir_all(c.root.join(".config")).unwrap();
    std::os::unix::fs::symlink(other.join(OLD_DIR), c.root.join(OLD_DIR)).unwrap();
    let r = c.run(Mode::UseLock, true, &Recorded::offline(), &linux()).unwrap();
    for (name, _) in super::GENERATED_PROVIDER_FILES {
        assert!(other.join(OLD_DIR).join(name).exists(), "{name}");
    }
    assert!(r.warnings.iter().all(|w| !w.contains("retired provider")), "{:?}", r.warnings);

    fs::remove_file(c.root.join(OLD_DIR)).unwrap();
    write_generated_provider_files(&c.root);
    c.run(project::inspect_mode(&c.root), false, &Recorded::offline(), &linux()).unwrap();
    assert!(c.root.join(OLD_DIR).join(OLD_LOCK).exists(), "inspect removed a file");
}

/// Only the directories the cleanup emptied go, the warning naming them; the skills
/// directory's ignore file is never removed, even with the generated text; and an ignore file
/// that only shares the header is not the generated one.
#[test]
fn the_cleanup_removes_only_what_it_generated_and_directories_it_emptied() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let old = root.join(OLD_DIR);
    assert!(GENERATED_PROVIDER_IGNORE.starts_with(crate::ignore::HEADER));

    fs::create_dir_all(old.join("conf.d")).unwrap();
    fs::write(old.join(".gitignore"), GENERATED_PROVIDER_IGNORE).unwrap();
    let warning = remove_generated_provider_files(root, None).unwrap();
    assert!(!old.join(".gitignore").exists());
    assert!(old.join("conf.d").is_dir());
    assert_eq!(warning, format!("removed {OLD_DIR}/.gitignore, which an older Stack generated for its retired provider and this Stack does not use"));

    fs::remove_dir(old.join("conf.d")).unwrap();
    write_generated_provider_files(root);
    let warning = remove_generated_provider_files(root, None).unwrap();
    assert!(!root.join(".config").exists());
    for path in ["conf.d/stack.toml", OLD_LOCK, ".gitignore", "conf.d/", ""].map(|p| format!("{OLD_DIR}/{p}")).into_iter().chain([".config/".to_string()]) {
        assert!(warning.contains(&path), "{path}: {warning}");
    }

    for skills in [OLD_DIR.to_string(), format!("./{}", OLD_DIR.replace('/', "//"))] {
        write_generated_provider_files(root);
        let warning = remove_generated_provider_files(root, Some(&skills)).unwrap();
        assert_eq!(fs::read_to_string(old.join(".gitignore")).unwrap(), GENERATED_PROVIDER_IGNORE, "{skills}");
        assert!(!warning.contains(".gitignore") && !warning.contains(&format!("{OLD_DIR}/,")), "{warning}");
        fs::remove_file(old.join(".gitignore")).unwrap();
    }

    let shared = format!("{}\n/.gitignore\n/.stack-skills.json\n", crate::ignore::HEADER);
    fs::write(old.join(".gitignore"), &shared).unwrap();
    assert_eq!(remove_generated_provider_files(root, None), None);
    assert_eq!(fs::read_to_string(old.join(".gitignore")).unwrap(), shared);
}

#[test]
fn a_release_the_catalog_cannot_provide_fails_the_migration_and_keeps_the_file() {
    let c = v3_checkout("1.8.0");
    let before = c.lock();
    let e = c.run(Mode::UseLock, true, &Recorded::load(), &linux()).unwrap_err();
    assert_eq!(e.code, "resolve_failed");
    assert!(e.message.contains("pins jq 1.8.0"), "{}", e.message);
    assert!(e.hint.as_deref().unwrap().contains("stack compile --update"), "{e:?}");
    assert_eq!(c.lock(), before);
}

#[test]
fn a_platform_never_resolved_is_lock_outdated_and_a_recorded_miss_is_not() {
    let gone = "https://github.com/pnpm/pnpm/releases/download/v12.26.0/pnpm-linux-arm64.tar.gz";
    let c = Checkout::new("[tools]\npnpm = \"12.26.0\"\n");
    c.run(Mode::UseLock, true, &Recorded::load().missing(gone), &linux()).unwrap();
    let offline = Recorded::offline();
    c.run(Mode::Frozen, true, &offline, &host("linux", "arm64")).unwrap();
    let e = c.run(Mode::Frozen, true, &offline, &host("macos", "x64")).unwrap_err();
    assert_eq!(e.code, "lock_outdated");
    assert_eq!(e.details[0], json!({ "name": "pnpm", "platforms": ["macos-x64"] }));
    assert!(e.hint.as_deref().unwrap().contains("add macos-x64 to `[lock] platforms`"), "{e:?}");

    let strict = "[tools]\npnpm = \"12.26.0\"\n\n[lock]\nartifacts = \"required\"\n";
    fs::write(c.root.join("stack.toml"), strict).unwrap();
    let before = c.lock();
    let e = c.run(Mode::Update, true, &Recorded::load().missing(gone), &linux()).unwrap_err();
    assert_eq!(e.code, "artifact_unlocked");
    assert_eq!(e.details[0]["platform"], "linux-arm64");
    assert_eq!(c.lock(), before);
    let e = c.run(Mode::Frozen, true, &offline, &linux()).unwrap_err();
    assert_eq!(e.code, "artifact_unlocked");
    assert!(offline.log.borrow().is_empty());
}

#[test]
fn an_unlisted_machine_is_refused_before_any_bundle_is_fetched() {
    let c = Checkout::new("[[use]]\nbundle = \"git+https://example.invalid/never.git#main\"\n\n[lock]\nartifacts = \"required\"\nplatforms = [\"linux-x64\"]\n");
    c.write_lock("version = 4\n");
    let e = c.run(Mode::Frozen, true, &Recorded::offline(), &host("macos", "arm64")).unwrap_err();
    assert_eq!(e.code, "artifact_unlocked", "{e:?}");
    assert_eq!(e.details[0]["state"], "unlisted");
}

#[test]
fn drift_between_the_manifest_and_the_lock_is_lock_outdated() {
    let c = Checkout::new(JQ_ONLY);
    c.run(Mode::UseLock, true, &Recorded::load(), &linux()).unwrap();
    let offline = Recorded::offline();
    fs::write(c.root.join("stack.toml"), "[tools]\njq = \"1.8\"\n").unwrap();
    let e = c.run(Mode::Frozen, true, &offline, &linux()).unwrap_err();
    assert_eq!(e.code, "lock_outdated");
    assert_eq!(e.details[0]["locked"], "1.8.2");
    fs::write(c.root.join("stack.toml"), "").unwrap();
    let e = c.run(Mode::Frozen, true, &offline, &linux()).unwrap_err();
    assert_eq!((e.code, &e.details[0]["name"]), ("lock_outdated", &json!("jq")));
    fs::write(c.root.join("stack.toml"), "[tools]\njq = \"1.8.2\"\ngit = \"system\"\n").unwrap();
    assert_eq!(c.run(Mode::Frozen, true, &offline, &linux()).unwrap_err().code, "lock_outdated");
}

#[test]
fn errors_about_an_entry_name_its_line_in_stack_toml() {
    for (code, line, manifest) in [
        ("invalid_service", 2, "[env]\n[services.a]\nrun = 'x'\nport = 'none'\n"),
        ("unknown_service", 1, "[services.a]\nrun = 'x'\ndepends_on = ['b']\n"),
        ("dependency_cycle", 1, "[services.a]\nrun = 'x'\ndepends_on = ['b']\n[services.b]\nrun = 'x'\ndepends_on = ['a']\n"),
        ("unknown_service", 2, "\n[tasks.t]\nrun = 'x'\nservices = ['b']\n"),
        ("tool_unsupported", 3, "[tools]\ngit = 'system'\nnope = '1'\n"),
        ("tool_unsupported", 4, "[tools]\nnope = 'system'\n[override.tools]\nnope = '1'\n"),
        ("unlocked_service", 3, "[security]\nlocal_endpoints = 'auth'\n[services.db]\npreset = 'postgress'\n"),
        ("invalid_env", 2, "[env]\nSTACK_SESSION = 'x'\n"),
        ("invalid_service", 1, "[services.a]\npreset = 'redis'\n[services.b]\npreset = 'redis'\n"),
    ] {
        let c = Checkout::new(manifest);
        let e = c.run(Mode::UseLock, true, &Recorded::offline(), &linux()).unwrap_err();
        assert_eq!((e.code, e.details[0]["line"].as_u64()), (code, Some(line)), "{manifest}: {e:?}");
        assert_eq!(e.details[0]["file"], json!(c.root.join("stack.toml")));
    }
}

#[test]
fn local_tools_are_pinned_without_a_request() {
    let c = Checkout::new("[tools]\ngit = \"system\"\njava = \"path:../jdk\"\n");
    let offline = Recorded::offline();
    let r = c.run(Mode::UseLock, true, &offline, &linux()).unwrap();
    assert!(offline.log.borrow().is_empty());
    let lock = v4::parse(&c.lock()).unwrap();
    assert!(lock.tools.iter().all(Pin::is_local));
    assert_eq!(r.versions.iter().map(|v| v.resolved.as_deref()).collect::<Vec<_>>(), [Some("system"), Some("path:../jdk")]);
    assert!(r.warnings.len() == 1 && r.warnings[0].contains("tools.java") && r.warnings[0].contains("is not a directory"), "{:?}", r.warnings);
    fs::create_dir(c.base.join("jdk")).unwrap();
    assert!(c.run(Mode::UseLock, true, &offline, &linux()).unwrap().warnings.is_empty());
    c.run(Mode::Frozen, true, &offline, &host("macos", "x64")).unwrap();
}

#[test]
fn compile_reports_independent_release_failures_from_one_catalog_snapshot() {
    let c = Checkout::new(JQ_ONLY);
    c.run(Mode::UseLock, true, &Recorded::load(), &linux()).unwrap();
    let before = c.lock();
    fs::write(c.root.join("stack.toml"), "[tools]\npostgres='16'\n[services.db]\npreset='postgres'\nversion='17.6'\n").unwrap();
    let fetch = Recorded::load();
    let error = c.run(Mode::UseLock, true, &fetch, &linux()).unwrap_err();
    assert_eq!(error.code, "resolve_failed", "{error:?}");
    assert_eq!(error.details.len(), 2, "{error:?}");
    assert_eq!(error.details[0]["tool"], "postgres");
    assert_eq!(error.details[1]["service"], "db");
    assert_eq!(error.details[1]["requested"], "17.6");
    assert!(error.message.contains("postgres") && error.message.contains("services.db"), "{error}");
    assert_eq!(fetch.log.borrow().len(), 1, "reuse the release index");
    assert_eq!(c.lock(), before);
}

#[test]
fn malformed_tool_requests_are_reported_together_before_fetching_a_valid_sibling() {
    let c = Checkout::new("[tools]\npython='3.13'\nnode='nightly'\ncustom='path:'\npostgres='17.1.2'\n");
    let offline = Recorded::offline();
    for mode in [Mode::UseLock, Mode::Update] {
        let error = c.run(mode, true, &offline, &linux()).unwrap_err();
        assert!(offline.log.borrow().is_empty(), "{error:?}");
        assert_eq!(error.code, "resolve_failed");
        let tools: Vec<_> = error.details.iter().map(|d| d["tool"].as_str().unwrap()).collect();
        assert_eq!(tools, ["node", "custom", "postgres"]);
        assert!(!c.root.join(LOCK_FILE).exists());
    }
}

#[test]
fn a_transport_failure_stops_catalog_requests() {
    let c = Checkout::new("[tools]\npython='3.13'\nnode='24'\n");
    let offline = Recorded::offline();
    let error = c.run(Mode::UseLock, true, &offline, &linux()).unwrap_err();
    assert_eq!(error.code, "resolve_failed", "{error:?}");
    assert_eq!(offline.log.borrow().len(), 1);
    assert!(!c.root.join(LOCK_FILE).exists());
}

#[test]
fn what_the_native_runtime_cannot_honour_is_refused_before_resolving() {
    let offline = Recorded::offline();
    for (manifest, code) in [
        ("[tools]\n\"npm:prettier\" = \"3\"\n", "tool_unsupported"),
        ("[tools]\nruby = \"3.4\"\n", "tool_unsupported"),
        ("[tools]\npython = \"ref:main\"\n", "invalid_tool"),
        ("[services.cache]\npreset = \"redis\"\nversion = \"7.4.7\"\n", "version_unavailable"),
        ("[env]\nX = \"{{ config_root }}\"\n", "manifest_invalid"),
        ("[tools]\nt = { version = \"1\", github = \"a/b\" }\n", "invalid_tool"),
    ] {
        let c = Checkout::new(manifest);
        let e = c.run(Mode::UseLock, true, &offline, &linux()).unwrap_err();
        assert_eq!(e.code, code, "{manifest}: {e:?}");
        assert!(!c.root.join(LOCK_FILE).exists());
    }
    assert!(offline.log.borrow().is_empty());
}

#[test]
fn env_values_get_the_project_root_and_stay_literal() {
    let c = Checkout::new("[env]\nDATA = \"{{project_root}}/data\"\nRAW = \"$HOME\"\n");
    let r = c.run(Mode::UseLock, true, &Recorded::offline(), &linux()).unwrap();
    assert_eq!(r.stack.env["DATA"].value, format!("{}/data", c.root.display()));
    assert_eq!(r.stack.env["RAW"].value, "$HOME");
}

#[test]
fn verified_artifacts_compose_like_the_rest_of_the_request() {
    let spec = |repo: &str| Some(ArtifactSpec { github: Some(repo.into()), asset: Some("t.tar.gz".into()), bin: vec![".".into()], ..Default::default() });
    let mut stack = Composed::default();
    stack.tools.insert("t".into(), crate::compose::Entry { value: crate::tool::ToolSpec::new("1"), origin: "project".into() });
    let layer = |origin: &str, s: Option<ArtifactSpec>| (origin.to_string(), IndexMap::from([("t".to_string(), s)]));
    let none = IndexMap::new();
    assert_eq!(artifact_specs(&mut stack, &[layer("bundle:a", spec("a/t")), layer("project", spec("a/t"))], &none).unwrap()["t"], spec("a/t").unwrap());
    for layers in [vec![layer("bundle:a", spec("a/t")), layer("project", spec("b/t"))], vec![layer("bundle:a", spec("a/t")), layer("project", None)]] {
        let e = artifact_specs(&mut stack, &layers, &none).unwrap_err();
        assert_eq!(e.code, "conflict");
        assert!(e.hint.unwrap().contains("[override.tools]"));
    }
    let layers = [layer("bundle:a", spec("a/t")), layer("project", spec("b/t"))];
    assert_eq!(artifact_specs(&mut stack, &layers, &IndexMap::from([("t".to_string(), spec("c/t"))])).unwrap()["t"], spec("c/t").unwrap());
    assert!(artifact_specs(&mut stack, &layers, &IndexMap::from([("t".to_string(), None)])).unwrap().is_empty());
}

#[test]
fn skill_discovery_starts_no_subprocess_and_reads_the_store() {
    let c = Checkout::new("[tools]\njq = \"1.8.2\"\ngit = \"system\"\n");
    let r = c.run(Mode::UseLock, true, &Recorded::load(), &linux()).unwrap();
    let found = r.discover_skills();
    let statuses: Vec<(&str, crate::skills::Status)> = found.skills.iter().map(|s| (s.tool.as_str(), s.status)).collect();
    assert_eq!(statuses, [("jq", crate::skills::Status::NotInstalled), ("git", crate::skills::Status::NoSkill)]);
    assert_eq!(found.skills[0].version.as_deref(), Some("1.8.2"));
    assert_eq!(found.unsettled, ["jq@1.8.2"]);
    assert!(found.warnings.is_empty());
}

#[test]
fn a_migrated_release_without_a_build_on_any_listed_platform_fails() {
    let c = Checkout::new("[tools]\npnpm = \"8\"\n");
    let v3 = "version = 3\n\n[[tool]]\nname = \"pnpm\"\nrequested = \"8\"\nresolved = \"8.15.9\"\n";
    c.write_lock(v3);
    let e = c.run(Mode::UseLock, true, &Recorded::load(), &linux()).unwrap_err();
    assert_eq!(e.code, "resolve_failed", "{e:?}");
    assert!(e.message.contains("pins pnpm 8.15.9"), "{}", e.message);
    assert!(e.hint.as_deref().unwrap().contains("stack compile --update"));
    assert_eq!(c.lock(), v3);
}

#[test]
fn a_compile_that_fails_after_resolving_leaves_the_lock_as_it_was() {
    let c = Checkout::new("");
    let v3 = "version = 3\n";
    c.write_lock(v3);
    fs::create_dir_all(c.base.join("state")).unwrap();
    fs::write(c.base.join("state/identities.json"), "{").unwrap();
    let e = c.run(Mode::UseLock, true, &Recorded::offline(), &linux()).unwrap_err();
    assert_eq!(e.code, "state_invalid", "{e:?}");
    assert_eq!(c.lock(), v3);
}

#[test]
fn a_machine_removed_from_lock_platforms_is_lock_outdated() {
    let c = Checkout::new(JQ_ONLY);
    c.run(Mode::UseLock, true, &Recorded::load(), &linux()).unwrap();
    let mac = host("macos", "arm64");
    c.run(project::inspect_mode(&c.root), false, &Recorded::offline(), &mac).unwrap();
    fs::write(c.root.join("stack.toml"), format!("{JQ_ONLY}\n[lock]\nplatforms = [\"linux-x64\"]\n")).unwrap();
    let e = c.run(project::inspect_mode(&c.root), false, &Recorded::offline(), &mac).unwrap_err();
    assert_eq!(e.code, "lock_outdated", "{e:?}");
    assert_eq!(e.details[0], json!({ "name": "jq", "platforms": ["macos-arm64"] }));
}

#[test]
fn a_lock_that_is_not_utf8_is_invalid_and_update_replaces_it() {
    let c = Checkout::new(JQ_ONLY);
    fs::write(c.root.join(LOCK_FILE), [0xff]).unwrap();
    let e = c.run(project::inspect_mode(&c.root), false, &Recorded::offline(), &linux()).unwrap_err();
    assert_eq!(e.code, "lock_invalid", "{e:?}");
    c.run(Mode::Update, true, &Recorded::load(), &linux()).unwrap();
    assert_eq!(v4::parse(&c.lock()).unwrap().tools[0].resolved, "1.8.2");
}

#[test]
fn a_verified_artifact_needs_an_exact_version_in_inspect_and_compile() {
    let c = Checkout::new("[tools]\nt = { version = \"latest\", github = \"a/t\", asset = \"t.tar.gz\", bin = [\".\"] }\n");
    let offline = Recorded::offline();
    for (mode, write) in [(project::inspect_mode(&c.root), false), (Mode::UseLock, true)] {
        let e = c.run(mode, write, &offline, &linux()).unwrap_err();
        assert_eq!(e.code, "invalid_tool", "{e:?}");
        assert!(e.message.contains("exact version"), "{}", e.message);
    }
    assert!(offline.log.borrow().is_empty());
}

#[test]
fn a_verified_artifact_named_like_a_catalog_tool_uses_the_machine_platform() {
    let manifest = "[tools]\nbun = { version = \"1.0.0\", url = \"https://example.com/bun-{version}-{os}-{arch}\", bin = [\"bun\"] }\n\n[lock]\nplatforms = [\"linux-x64\"]\n";
    let c = Checkout::new(manifest);
    let spec = ArtifactSpec { url: Some("https://example.com/bun-{version}-{os}-{arch}".into()), bin: vec!["bun".into()], ..Default::default() };
    let artifact = v4::Artifact {
        role: v4::Role::Main,
        url: "https://example.com/bun-1.0.0-linux-amd64".into(),
        sha256: "a".repeat(64),
        size: 10,
        format: v4::Format::Bin,
        strip: 0,
        include: Vec::new(),
        name: Some("bun".into()),
        checksum: v4::Checksum::Computed,
    };
    let pin = Pin {
        name: "bun".into(),
        kind: Some(Kind::Artifact),
        tool: None,
        spec: Some(spec),
        tag: None,
        path: None,
        requested: "1.0.0".into(),
        resolved: "1.0.0".into(),
        platforms: vec!["linux-x64".into()],
        targets: vec![v4::Target { platform: "linux-x64".into(), bin: vec![".".into()], skills_dir: None, env: Default::default(), artifacts: vec![artifact] }],
    };
    c.write_lock(&v4::render(&Lock { written_by: Some(crate::lock::writer()), tools: vec![pin], ..Lock::default() }).unwrap());
    let old_cpu = Host { avx2: false, ..linux() };
    let r = c.run(project::inspect_mode(&c.root), false, &Recorded::offline(), &old_cpu).unwrap();
    let found = r.discover_skills();
    assert_eq!(found.skills[0].status, crate::skills::Status::NotInstalled, "{:?}", found.skills[0]);
}

#[test]
fn an_override_of_disagreeing_artifacts_records_every_layer_it_replaced() {
    let artifact = |repo: &str| format!("{{ version = \"1.0.0\", github = \"{repo}\", asset = \"t.tar.gz\", bin = [\".\"] }}");
    let c = Checkout::new(&format!("[[use]]\nbundle = \"path:../b\"\n\n[tools]\nt = {}\n\n[override.tools]\nt = {}\n", artifact("p/t"), artifact("o/t")));
    let bundle = c.base.join("b");
    fs::create_dir_all(&bundle).unwrap();
    fs::write(bundle.join("bundle.toml"), format!("[bundle]\nname = \"b\"\n\n[tools]\nt = {}\n", artifact("b/t"))).unwrap();
    let r = c.run(project::inspect_mode(&c.root), false, &Recorded::offline(), &linux()).unwrap();
    let record = r.stack.overrides.iter().find(|o| o.kind == "tools" && o.key == "t").unwrap();
    assert_eq!(record.replaced, ["bundle:b", "project"]);
}

#[test]
fn a_linux_machine_whose_c_library_cannot_be_told_is_lock_outdated_naming_both_keys() {
    let c = Checkout::new(JQ_ONLY);
    c.run(Mode::UseLock, true, &Recorded::load(), &linux()).unwrap();
    let unknown = Host { libc: Some(Libc::Undetected), ..linux() };
    let e = c.run(Mode::Frozen, true, &Recorded::offline(), &unknown).unwrap_err();
    assert_eq!(e.code, "lock_outdated", "{e:?}");
    let hint = e.hint.as_deref().unwrap();
    assert!(hint.contains("linux-x64 or linux-x64-musl"), "{hint}");
    assert_eq!(e.details[0]["candidates"], json!(["linux-x64", "linux-x64-musl"]));
    let local = Checkout::new("[tools]\nsh = \"system\"\n");
    local.run(Mode::UseLock, true, &Recorded::offline(), &linux()).unwrap();
    local.run(Mode::Frozen, true, &Recorded::offline(), &unknown).unwrap();
}

fn redis(version: Option<&str>) -> String {
    let version = version.map(|v| format!("version = \"{v}\"\n")).unwrap_or_default();
    format!("[services.cache]\npreset = \"redis\"\n{version}")
}

fn notice(r: &Report) -> Vec<&String> {
    r.warnings.iter().filter(|w| w.contains("the redis preset runs Valkey")).collect()
}

#[test]
fn the_redis_preset_runs_valkey_8_1_for_no_version_latest_7_and_8() {
    for (version, requested) in [(None, "latest"), (Some("latest"), "latest"), (Some("7"), "7"), (Some("8"), "8")] {
        let c = Checkout::new(&redis(version));
        let fetch = Recorded::load();
        let r = c.run(Mode::UseLock, true, &fetch, &linux()).unwrap();
        let lock = v4::parse(&c.lock()).unwrap();
        let pin = &lock.services[0];
        assert_eq!((pin.name.as_str(), pin.tool.as_deref(), pin.requested.as_str(), pin.resolved.as_str()), ("cache", Some("valkey"), requested, "8.1.12"), "{version:?}");
        assert_eq!(pin.targets.len(), 3);
        assert_eq!(r.versions[0].tool.as_deref(), Some("valkey"));
        assert!(!fetch.asked("releases/latest"), "{:?}", fetch.log.borrow());
        c.run(Mode::Frozen, true, &Recorded::offline(), &linux()).unwrap();
    }
}

#[test]
fn a_redis_version_other_than_7_8_or_latest_is_refused_before_resolving() {
    let offline = Recorded::offline();
    for version in ["7.4.7", "8.0.2", "8.1.12", "8.12.1", "7.2", "8.1", "6", "9", "7.0", "", " 7", "v8", "redis-7"] {
        let c = Checkout::new(&redis(Some(version)));
        for (mode, write) in [(Mode::UseLock, true), (Mode::Update, true), (project::inspect_mode(&c.root), false)] {
            let e = c.run(mode, write, &offline, &linux()).unwrap_err();
            assert_eq!(e.code, "version_unavailable", "{version:?} {mode:?}: {e:?}");
            assert!(e.message.contains(&format!("version = {version:?} is not available")), "{}", e.message);
            let hint = e.hint.as_deref().unwrap();
            assert!(hint.contains("Valkey 8.1.x") && hint.contains("\"7\", \"8\", \"latest\" or no version"), "{hint}");
            assert!(!hint.contains("migrate"), "names no command that does not exist: {hint}");
            assert_eq!(e.details[0]["requested"], version);
        }
        assert!(!c.root.join(LOCK_FILE).exists());
    }
    assert!(offline.log.borrow().is_empty());
    assert!(!crate::error::lookup("version_unavailable").unwrap().retryable);
}

#[test]
fn the_valkey_notice_is_given_once_by_a_writing_compile_and_kept_outside_the_checkout() {
    let c = Checkout::new(&redis(Some("7")));
    let marker = c.base.join("state/notices").join(format!("{}.json", crate::state::project_key(&c.root)));
    let r = c.run(project::inspect_mode(&c.root), false, &Recorded::offline(), &linux()).unwrap();
    assert!(notice(&r).is_empty() && !marker.exists());
    let r = c.run(Mode::UseLock, true, &Recorded::load(), &linux()).unwrap();
    let given = notice(&r);
    assert_eq!(given.len(), 1, "{:?}", r.warnings);
    assert!(given[0].starts_with("services.cache: the redis preset runs Valkey 8.1.x (BSD-3-Clause)"), "{}", given[0]);
    assert!(fs::read_to_string(&marker).unwrap().contains("\"valkey_redis\": true"));
    let mut files: Vec<String> = fs::read_dir(&c.root).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    files.sort();
    assert_eq!(files, ["stack.lock", "stack.toml"], "nothing recorded in the checkout");
    let offline = Recorded::offline();
    for (mode, write) in [(Mode::UseLock, true), (Mode::Frozen, true), (project::inspect_mode(&c.root), false)] {
        assert!(notice(&c.run(mode, write, &offline, &linux()).unwrap()).is_empty(), "{mode:?}");
    }
    assert!(notice(&c.run(Mode::Update, true, &Recorded::load(), &linux()).unwrap()).is_empty());
}

#[test]
fn a_locked_compile_neither_gives_nor_records_the_valkey_notice() {
    let c = Checkout::new(&redis(None));
    c.run(Mode::UseLock, true, &Recorded::load(), &linux()).unwrap();
    let marker = c.base.join("state/notices").join(format!("{}.json", crate::state::project_key(&c.root)));
    fs::remove_file(&marker).unwrap();
    let r = c.run(Mode::Frozen, true, &Recorded::offline(), &linux()).unwrap();
    assert!(notice(&r).is_empty() && !marker.exists());
    fs::write(c.root.join("stack.toml"), redis(Some("6"))).unwrap();
    c.run(Mode::UseLock, true, &Recorded::offline(), &linux()).unwrap_err();
    assert!(!marker.exists());
}

#[test]
fn postgres_locks_the_release_stack_binaries_publishes() {
    for requested in ["17", "17.12", "latest"] {
        let c = Checkout::new(&format!("[services.db]\npreset = \"postgres\"\nversion = \"{requested}\"\n"));
        let r = c.run(Mode::UseLock, true, &Recorded::load(), &linux()).unwrap();
        let pin = &v4::parse(&c.lock()).unwrap().services[0];
        assert_eq!((pin.tool.as_deref(), pin.resolved.as_str()), (Some("postgres"), "17.12"), "{requested}");
        assert!(notice(&r).is_empty());
    }
    for requested in ["17.6", "16"] {
        let c = Checkout::new(&format!("[services.db]\npreset = \"postgres\"\nversion = \"{requested}\"\n"));
        let e = c.run(Mode::UseLock, true, &Recorded::load(), &linux()).unwrap_err();
        assert_eq!(e.code, "resolve_failed", "{requested}: {e:?}");
        assert!(!c.root.join(LOCK_FILE).exists());
    }
}

/// A version 3 lock with a local bundle, jq, and postgres and redis pinned at releases from
/// before Stack built its own.
fn v3_services(manifest_postgres: &str, pinned_postgres: &str) -> Checkout {
    let c = Checkout::new(&format!(
        "[[use]]\nbundle = \"path:../b\"\n\n[tools]\njq = \"1.8\"\n\n[services.db]\npreset = \"postgres\"\nversion = \"{manifest_postgres}\"\n\n[services.cache]\npreset = \"redis\"\nversion = \"7\"\n"
    ));
    let bundle = c.base.join("b");
    fs::create_dir_all(&bundle).unwrap();
    fs::write(bundle.join("bundle.toml"), "[bundle]\nname = \"b\"\n").unwrap();
    c.write_lock(&format!(
        "version = 3\n\n[[bundle]]\nsource = \"path:../b\"\nname = \"b\"\ncontent_hash = \"{}\"\n\n[[tool]]\nname = \"jq\"\nrequested = \"1.8\"\nresolved = \"1.8.2\"\n\n[[service]]\nname = \"cache\"\ntool = \"redis\"\nrequested = \"7\"\nresolved = \"7.4.7\"\n\n[[service]]\nname = \"db\"\ntool = \"postgres\"\nrequested = \"{manifest_postgres}\"\nresolved = \"{pinned_postgres}\"\n",
        bundle_hash(&c)
    ));
    c
}

#[test]
fn migration_relocks_postgres_and_redis_to_stack_binaries_and_reports_the_move() {
    let c = v3_services("17", "17.6");
    let r = c.run(Mode::UseLock, true, &Recorded::load(), &linux()).unwrap();
    let lock = v4::parse(&c.lock()).unwrap();
    assert_eq!(lock.bundles.len(), 1, "bundle pins are kept");
    assert_eq!((lock.tools[0].name.as_str(), lock.tools[0].resolved.as_str()), ("jq", "1.8.2"), "an unchanged tool keeps its release");
    let pins: Vec<(&str, Option<&str>, &str, &str)> = lock.services.iter().map(|p| (p.name.as_str(), p.tool.as_deref(), p.requested.as_str(), p.resolved.as_str())).collect();
    assert_eq!(pins, [("cache", Some("valkey"), "7", "8.1.12"), ("db", Some("postgres"), "17", "17.12")]);
    let moved = |name: &str| r.versions.iter().find(|v| v.name == name).and_then(|v| v.moved_from.clone());
    assert_eq!((moved("cache").as_deref(), moved("db").as_deref(), moved("jq")), (Some("7.4.7"), Some("17.6"), None));
    let warned: Vec<&String> = r.warnings.iter().filter(|w| w.contains("from another source")).collect();
    assert_eq!(warned.len(), 2, "{:?}", r.warnings);
    assert!(warned.contains(&&"services.db: stack.lock version 3 pinned postgres 17.6 from another source; locked Stack's own build of postgres 17.12 instead".to_string()), "{warned:?}");
    assert!(warned.contains(&&"services.cache: stack.lock version 3 pinned redis 7.4.7 from another source; locked Stack's own build of valkey 8.1.12 instead".to_string()), "{warned:?}");
    let again = c.run(Mode::UseLock, true, &Recorded::offline(), &linux()).unwrap();
    assert!(!again.lock_changed && again.warnings.iter().all(|w| !w.contains("from another source")));
}

#[test]
fn migration_still_fails_for_an_explicit_postgres_release_stack_binaries_does_not_publish() {
    let c = v3_services("17.6", "17.6");
    let before = c.lock();
    let e = c.run(Mode::UseLock, true, &Recorded::load(), &linux()).unwrap_err();
    assert_eq!(e.code, "resolve_failed", "{e:?}");
    assert!(e.message.contains("postgres 17.6"), "{}", e.message);
    assert_eq!(c.lock(), before);
}

#[test]
fn migration_reports_a_postgres_pin_rebuilt_from_stack_binaries_at_the_same_version() {
    let c = v3_services("17", "17.12");
    let r = c.run(Mode::UseLock, true, &Recorded::load(), &linux()).unwrap();
    let db = r.versions.iter().find(|v| v.name == "db").unwrap();
    assert_eq!((db.resolved.as_deref(), db.moved_from.as_deref()), (Some("17.12"), None));
    assert!(
        r.warnings.iter().any(|w| w == "services.db: stack.lock version 3 pinned postgres 17.12 from another source; locked Stack's own build of postgres 17.12 instead"),
        "{:?}",
        r.warnings
    );
}

#[test]
fn a_postgres_release_without_any_asset_is_an_error_not_a_row_without_targets() {
    let c = Checkout::new("[services.db]\npreset = \"postgres\"\nversion = \"17\"\n");
    let mut fetch = Recorded::load();
    for platform in ["linux-arm64", "linux-x64", "macos-arm64"] {
        let asset = format!("https://github.com/usharma123/stack-binaries/releases/download/postgres-17.12/postgresql-17.12-{platform}.tar.gz");
        fetch = fetch.missing(&format!("{asset}.sha256")).missing(&asset);
    }
    let e = c.run(Mode::UseLock, true, &fetch, &linux()).unwrap_err();
    assert_eq!(e.code, "resolve_failed", "{e:?}");
    assert!(e.message.contains("postgres 17.12 has no build"), "{}", e.message);
    assert!(!c.root.join(LOCK_FILE).exists());
}

#[test]
fn a_lock_row_outside_what_its_request_selects_is_invalid() {
    for (manifest, from, to) in [(redis(Some("8")), "8.1.12", "9.0.1"), (redis(None), "8.1.12", "8.1.12.1"), ("[services.db]\npreset = \"postgres\"\nversion = \"17\"\n".to_string(), "17.12", "17.12.1")] {
        let c = Checkout::new(&manifest);
        c.run(Mode::UseLock, true, &Recorded::load(), &linux()).unwrap();
        c.write_lock(&c.lock().replace(from, to));
        let offline = Recorded::offline();
        for (mode, write) in [(Mode::Frozen, true), (project::inspect_mode(&c.root), false), (Mode::UseLock, true)] {
            let e = c.run(mode, write, &offline, &linux()).unwrap_err();
            assert_eq!(e.code, "lock_invalid", "{to} {mode:?}: {e:?}");
            assert!(e.message.contains(to), "{}", e.message);
        }
        assert!(offline.log.borrow().is_empty());
        c.run(Mode::Update, true, &Recorded::load(), &linux()).unwrap();
        assert_eq!(v4::parse(&c.lock()).unwrap().services[0].resolved, from);
    }
}

#[test]
fn a_task_or_service_cannot_claim_any_preset_export_as_a_secret() {
    let offline = Recorded::offline();
    for preset in Preset::ALL {
        let ports = preset.roles().iter().enumerate()
            .map(|(i, (role, _))| (format!("my-service.{role}"), 24001 + i as u16)).collect();
        let keys: Vec<_> = crate::runtime::env::service_urls("my-service", Some(preset.name()), 24000, &ports)
            .into_iter().map(|(key, _)| key).collect();
        for (kind, grant) in [
            ("task", "[tasks.deploy]\nrun = 'true'\nservices = []"),
            ("service", "[services.deploy]\nrun = 'true'"),
        ] {
            let c = Checkout::new(&format!(
                "[services.my-service]\npreset = '{}'\n{grant}\nsecrets = {keys:?}\n", preset.name()
            ));
            let e = c.run(Mode::UseLock, true, &offline, &linux()).unwrap_err();
            assert_eq!(e.code, "invalid_secret", "{preset:?}: {e:?}");
            assert_eq!(e.details.len(), keys.len(), "{preset:?}: {e:?}");
            for (detail, key) in e.details.iter().zip(&keys) {
                assert_eq!(detail["key"], *key, "{preset:?}: {detail}");
                assert_eq!(detail["operation"], "declare");
                assert_eq!(detail[kind], "deploy");
                assert!(detail["reason"].as_str().unwrap().starts_with("protected:"), "{detail}");
            }
            assert!(!c.root.join(LOCK_FILE).exists());
        }
    }
    assert!(offline.log.borrow().is_empty());
}

#[test]
fn a_preset_version_is_checked_alike_by_every_mode() {
    let offline = Recorded::offline();
    for (preset, bad, good) in [("postgres", "prefix:17", "17"), ("postgres", "18beta1", "17"), ("postgres", "17.12.1", "17"), ("nats", "ref:main", "2.15"), ("redis", "8.1.12", "8")] {
        let manifest = |v: &str| format!("[services.s]\npreset = \"{preset}\"\nversion = \"{v}\"\n");
        let c = Checkout::new(&manifest(bad));
        for (mode, write) in [(project::inspect_mode(&c.root), false), (Mode::UseLock, true), (Mode::Update, true)] {
            let e = c.run(mode, write, &offline, &linux()).unwrap_err();
            assert_eq!(e.code, "version_unavailable", "{preset} {bad:?} {mode:?}: {e:?}");
            assert!(e.message.contains(&format!("version = {bad:?} is not available")), "{}", e.message);
        }
        fs::write(c.root.join("stack.toml"), manifest(good)).unwrap();
        c.run(Mode::UseLock, true, &Recorded::load(), &linux()).unwrap();
        fs::write(c.root.join("stack.toml"), manifest(bad)).unwrap();
        for (mode, write) in [(Mode::Frozen, true), (project::inspect_mode(&c.root), false)] {
            assert_eq!(c.run(mode, write, &offline, &linux()).unwrap_err().code, "version_unavailable", "{preset} {bad:?} {mode:?}");
        }
    }
    assert!(offline.log.borrow().is_empty());
}

#[test]
fn an_aliased_postgres_with_setup_still_lacks_pgvector() {
    let c = Checkout::new("[services.db]\npreset = 'postgres'\nversion = '17'\nsetup = 'true'\n");
    fs::write(c.root.join("compose.yaml"), "services:\n  db: {image: pgvector/pgvector:0.8.1-pg17, environment: {POSTGRES_DB: test}}\n").unwrap();
    let report = c.run(Mode::UseLock, true, &Recorded::load(), &linux()).unwrap();
    let issues = crate::init::conflicts(&c.root, &report);
    assert_eq!(issues.len(), 1, "{issues:?}");
    assert!(issues[0].contains("services.db") && issues[0].contains("lacks the pgvector extension"));
    let c = Checkout::new("[services.db]\npreset = 'pgvector'\n");
    let e = c.run(Mode::UseLock, true, &Recorded::offline(), &linux()).unwrap_err();
    assert_eq!(e.code, "unlocked_service");
    assert!(e.effective_hint().unwrap().contains("custom service"));
    assert!(!c.root.join(LOCK_FILE).exists());
}

#[test]
fn mailpit_rejects_unsupported_requests_and_pins_before_any_download() {
    let offline = Recorded::offline();
    for version in ["1.26", "1.27.5", "v1.27.5", "1.27.5-rc.1"] {
        let c = Checkout::new(&format!("[tools]\njq = '1.8.2'\n[services.inbox]\npreset = 'mailpit'\nversion = '{version}'\n"));
        c.write_lock("version = 4\n");
        for mode in [Mode::UseLock, Mode::Update, Mode::Frozen] {
            let e = c.run(mode, false, &offline, &linux()).unwrap_err();
            assert_eq!(e.code, "version_unavailable", "{e:?}");
            assert!(e.message.contains("services.inbox") && e.message.contains("1.27.6"), "{e}");
        }
    }

    let c = Checkout::new("[services.inbox]\npreset = 'mailpit'\n");
    let fresh = Recorded::load();
    c.run(Mode::UseLock, true, &fresh, &linux()).unwrap();
    let lock = c.lock();
    c.run(Mode::Frozen, false, &offline, &linux()).unwrap();
    for version in ["1.27.5", "v1.27.5", "1.27.5-rc.1", "1.28"] {
        let old = format!("version = 3\n[[service]]\nname = 'inbox'\ntool = 'mailpit'\nrequested = 'latest'\nresolved = '{version}'\n");
        for stale in [lock.replace("1.35.0", version), old] {
            c.write_lock(&stale);
            let e = c.run(Mode::UseLock, true, &offline, &linux()).unwrap_err();
            assert!(e.message.contains("1.27.6") && e.effective_hint().unwrap().contains("stack compile --update"), "{e:?}");
            assert_eq!(c.lock(), stale);
            c.run(Mode::Update, true, &fresh, &linux()).unwrap();
            assert_eq!(c.lock(), lock);
        }
    }
    assert!(offline.log.borrow().is_empty());
}
