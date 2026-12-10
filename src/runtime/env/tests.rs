use super::*;
use crate::compose::Entry;
use crate::manifest::Service;
use crate::tool::ToolSpec;

fn catalog(name: &str, resolved: &str) -> Pin {
    Pin {
        name: name.into(),
        kind: Some(Kind::Catalog),
        tool: None,
        spec: None,
        tag: None,
        path: None,
        requested: resolved.into(),
        resolved: resolved.into(),
        platforms: vec!["linux-x64".into()],
        targets: Vec::new(),
    }
}

fn local(name: &str, kind: Kind, path: Option<&str>) -> Pin {
    Pin { kind: Some(kind), path: path.map(String::from), requested: String::new(), resolved: String::new(), platforms: Vec::new(), ..catalog(name, "") }
}

fn service(name: &str, tool: &str, resolved: &str) -> Pin {
    Pin { kind: None, tool: Some(tool.into()), ..catalog(name, resolved) }
}

fn located(dir: &str, bin: &[&str], env: &[(&str, &str)]) -> Located {
    let dir = PathBuf::from(dir);
    Located { bin: bin.iter().map(|b| dir.join(b)).collect(), dir, env: env.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect() }
}

fn entry<T>(value: T) -> Entry<T> {
    Entry { value, origin: "project".into() }
}

struct Fixture {
    root: PathBuf,
    state: PathBuf,
    stack: Composed,
    lock: Lock,
    tools: BTreeMap<String, Located>,
    services: BTreeMap<String, Located>,
    ports: IndexMap<String, u16>,
    secondary: IndexMap<String, u16>,
    identities: IndexMap<String, String>,
    caller: Option<OsString>,
}

impl Fixture {
    fn new(root: &Path) -> Fixture {
        Fixture {
            root: root.to_path_buf(),
            state: PathBuf::from("/state"),
            stack: Composed::default(),
            lock: Lock::default(),
            tools: BTreeMap::new(),
            services: BTreeMap::new(),
            ports: IndexMap::new(),
            secondary: IndexMap::new(),
            identities: IndexMap::new(),
            caller: None,
        }
    }

    fn tool(&mut self, name: &str, version: &str, pin: Pin, located: Option<Located>) {
        self.stack.tools.insert(name.into(), entry(ToolSpec::new(version)));
        self.lock.tools.push(pin);
        if let Some(l) = located {
            self.tools.insert(name.into(), l);
        }
    }

    fn compose(&self) -> Result<IndexMap<String, String>> {
        compose_env(&Input {
            root: &self.root,
            state: &self.state,
            stack: &self.stack,
            lock: &self.lock,
            tools: &self.tools,
            services: &self.services,
            ports: &self.ports,
            secondary_ports: &self.secondary,
            identities: &self.identities,
            caller_path: self.caller.as_deref(),
        })
    }

    fn path(&self) -> Vec<String> {
        self.compose().unwrap()["PATH"].split(':').map(String::from).collect()
    }
}

#[test]
fn path_follows_the_composed_manifest_not_the_sorted_lock() {
    let dir = tempfile::tempdir().unwrap();
    let mut f = Fixture::new(dir.path());
    f.stack.bin_paths = vec![PathBuf::from("/bundle/a/bin"), PathBuf::from("/bundle/b/bin")];
    // Composed order: `uv`, `node`, `bun`; the lock sorts them by name.
    f.tool("uv", "0.9", catalog("uv", "0.9.1"), Some(located("/store/uv", &["."], &[])));
    f.tool("node", "24", catalog("node", "24.1.0"), Some(located("/store/node", &["bin"], &[])));
    f.tool("bun", "1", catalog("bun", "1.3.0"), Some(located("/store/bun", &["bin", "extra"], &[])));
    f.lock.tools.sort_by(|a, b| a.name.cmp(&b.name));
    assert_eq!(f.lock.tools.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), ["bun", "node", "uv"]);
    assert_eq!(f.path(), ["/bundle/a/bin", "/bundle/b/bin", "/store/uv", "/store/node/bin", "/store/bun/bin", "/store/bun/extra"]);
}

#[test]
fn preset_service_tools_follow_the_tools_once_per_release_unless_the_stack_names_the_tool() {
    let dir = tempfile::tempdir().unwrap();
    let mut f = Fixture::new(dir.path());
    f.tool("jq", "1.7", catalog("jq", "1.7.1"), Some(located("/store/jq", &["bin"], &[])));
    for (name, preset, tool, version) in [("bus", "nats", "nats-server", "2.11.0"), ("bus2", "nats", "nats-server", "2.11.0"), ("authz", "spicedb", "spicedb", "1.40.0")] {
        f.stack.services.insert(name.into(), entry(Service { preset: Some(preset.into()), ..Default::default() }));
        f.lock.services.push(service(name, tool, version));
        f.services.insert(name.into(), located(&format!("/store/{tool}/{version}/{name}"), &["bin"], &[]));
    }
    // `bus2` runs the release `bus` already put on PATH.
    assert_eq!(f.path(), ["/store/jq/bin", "/store/nats-server/2.11.0/bus/bin", "/store/spicedb/1.40.0/authz/bin"]);
    // A stack that names spicedb itself puts that one first and adds no service copy.
    f.tool("spicedb", "1.41", catalog("spicedb", "1.41.0"), Some(located("/store/spicedb/1.41.0", &["bin"], &[])));
    assert_eq!(f.path(), ["/store/jq/bin", "/store/spicedb/1.41.0/bin", "/store/nats-server/2.11.0/bus/bin"]);
}

#[test]
fn path_tools_use_bin_when_present_and_must_exist() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("tools/with/bin")).unwrap();
    std::fs::create_dir_all(dir.path().join("tools/plain")).unwrap();
    let mut f = Fixture::new(dir.path());
    f.tool("with", "path:tools/with", local("with", Kind::Path, Some("tools/with")), None);
    f.tool("plain", "path:tools/plain", local("plain", Kind::Path, Some("tools/plain")), None);
    let abs = dir.path().join("tools/plain");
    f.tool("abs", "path:", local("abs", Kind::Path, Some(abs.to_str().unwrap())), None);
    let root = dir.path().display().to_string();
    assert_eq!(f.path(), [format!("{root}/tools/with/bin"), format!("{root}/tools/plain")]);

    f.tool("gone", "path:tools/gone", local("gone", Kind::Path, Some("tools/gone")), None);
    let e = f.compose().unwrap_err();
    assert_eq!(e.code, "missing_path", "{e:?}");
    assert!(e.message.contains("tools.gone"), "{}", e.message);
}

#[test]
fn system_tools_add_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let mut f = Fixture::new(dir.path());
    f.tool("git", "system", local("git", Kind::System, None), None);
    let env = f.compose().unwrap();
    assert_eq!(env.len(), 1, "{env:?}");
    assert_eq!(env["PATH"], "");
}

#[test]
fn tool_env_expands_entry_and_state() {
    let dir = tempfile::tempdir().unwrap();
    let mut f = Fixture::new(dir.path());
    let go = located("/store/go/{state}", &["bin"], &[("GOROOT", "{entry}"), ("GOFLAGS", "-mod=mod")]);
    f.tool("go", "1.25", catalog("go", "1.25.0"), Some(go));
    f.tool("rust", "1.90", catalog("rust", "1.90.0"), Some(located("/store/rust", &["bin"], &[("CARGO_HOME", "{state}"), ("RUSTUP_X", "{entry}/lib:{state}/x")])));
    let env = f.compose().unwrap();
    // An entry path that itself contains `{state}` is not expanded again.
    assert_eq!(env["GOROOT"], "/store/go/{state}");
    assert_eq!(env["GOFLAGS"], "-mod=mod");
    assert_eq!(env["CARGO_HOME"], "/state/tool-state/rust");
    assert_eq!(env["RUSTUP_X"], "/store/rust/lib:/state/tool-state/rust/x");
}

#[test]
fn path_tools_export_only_what_the_catalog_names() {
    let dir = tempfile::tempdir().unwrap();
    for name in ["go", "rust", "java"] {
        std::fs::create_dir_all(dir.path().join(name)).unwrap();
    }
    let mut f = Fixture::new(dir.path());
    for name in ["go", "rust", "java"] {
        f.tool(name, &format!("path:{name}"), local(name, Kind::Path, Some(name)), None);
    }
    let env = f.compose().unwrap();
    assert_eq!(env["GOROOT"], dir.path().join("go").display().to_string());
    assert_eq!(env["CARGO_HOME"], "/state/tool-state/rust");
    assert_eq!(env.keys().filter(|k| *k != "PATH").count(), 2, "{env:?}");
}

#[test]
fn explicit_env_wins_over_tool_implicit_and_service_values() {
    let dir = tempfile::tempdir().unwrap();
    let mut f = Fixture::new(dir.path());
    f.tool("python", "3.13", catalog("python", "3.13.7"), Some(located("/store/python", &["bin"], &[("PYTHONHOME", "{entry}")])));
    f.tool("go", "1.25", catalog("go", "1.25.0"), Some(located("/store/go", &["bin"], &[("GOROOT", "{entry}")])));
    f.stack.services.insert("api".into(), entry(Service { run: Some("serve".into()), ..Default::default() }));
    f.ports.insert("api".into(), 4100);
    f.identities.insert("api".into(), "tok".into());
    let before = f.compose().unwrap();
    assert_eq!(before["UV_PYTHON_PREFERENCE"], "only-system");
    assert_eq!(before["UV_PYTHON"], "3.13.7");
    assert_eq!(before["API_URL"], "http://127.0.0.1:4100");
    assert_eq!(before["API_PORT"], "4100");
    assert_eq!(before["STACK_IDENTITY_API"], "tok");
    assert_eq!(before["GOROOT"], "/store/go");
    for (k, v) in [("GOROOT", "/mine"), ("UV_PYTHON", "3.12"), ("API_URL", "http://elsewhere"), ("LITERAL", "$HOME/{x}")] {
        f.stack.env.insert(k.into(), entry(v.into()));
    }
    let after = f.compose().unwrap();
    assert_eq!(after["GOROOT"], "/mine");
    assert_eq!(after["UV_PYTHON"], "3.12");
    assert_eq!(after["API_URL"], "http://elsewhere");
    assert_eq!(after["LITERAL"], "$HOME/{x}", "no shell expansion");
    assert_eq!(after["PYTHONHOME"], "/store/python");

    // Each variable is overridden on its own: the project choosing uv's preference keeps the
    // pin of the locked release.
    f.stack.env.shift_remove("UV_PYTHON");
    f.stack.env.insert("UV_PYTHON_PREFERENCE".into(), entry("managed".into()));
    let preference = f.compose().unwrap();
    assert_eq!(preference["UV_PYTHON_PREFERENCE"], "managed");
    assert_eq!(preference["UV_PYTHON"], "3.13.7");
}

#[test]
fn caller_path_comes_last_without_duplicates() {
    let dir = tempfile::tempdir().unwrap();
    let mut f = Fixture::new(dir.path());
    f.stack.bin_paths = vec![PathBuf::from("/bundle/bin")];
    f.tool("jq", "1.7", catalog("jq", "1.7.1"), Some(located("/store/jq", &["bin"], &[])));
    f.caller = Some(OsString::from("/usr/bin:/store/jq/bin:/bin:/usr/bin:/bundle/bin"));
    assert_eq!(f.path(), ["/bundle/bin", "/store/jq/bin", "/usr/bin", "/bin"]);
}

#[test]
fn a_tool_without_a_pin_or_an_entry_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let mut f = Fixture::new(dir.path());
    f.tool("jq", "1.7", catalog("jq", "1.7.1"), None);
    assert_eq!(f.compose().unwrap_err().code, "tools_not_installed");
    f.lock.tools.clear();
    assert_eq!(f.compose().unwrap_err().code, "lock_outdated");
}

#[test]
fn service_path_puts_its_release_first_and_drops_the_others() {
    let mine = located("/store/pg/17", &["bin"], &[]);
    let other = located("/store/pg/16", &["bin"], &[]);
    let base = OsString::from("/store/pg/16/bin:/usr/bin:/store/pg/17/bin");
    assert_eq!(service_path(&base, &mine, &[&other, &mine]).unwrap(), "/store/pg/17/bin:/usr/bin");
}

#[test]
fn a_store_entry_and_its_target_locate_a_tool() {
    let dir = PathBuf::from("/store/uv/0.9.1/linux-x64-0123456789abcdef");
    let identity = store::Identity { tool: "uv".into(), version: "0.9.1".into(), platform: "linux-x64".into(), bin: vec![".".into()], skills_dir: None, artifacts: Vec::new() };
    let receipt = store::Receipt {
        format: store::FORMAT.into(),
        key: "0123456789abcdef".into(),
        identity,
        manifest: store::ManifestRef { sha256: "0".repeat(64), size: 0, entries: 0 },
    };
    let entry = store::Entry { bin: vec![dir.join(".")], dir: dir.clone(), receipt };
    let target = Target { platform: "linux-x64".into(), bin: vec![".".into()], skills_dir: None, env: [("UV_X".to_string(), "{entry}".to_string())].into(), artifacts: Vec::new() };
    let tmp = tempfile::tempdir().unwrap();
    let mut f = Fixture::new(tmp.path());
    f.tool("uv", "0.9", catalog("uv", "0.9.1"), Some(Located::new(&entry, &target)));
    let env = f.compose().unwrap();
    assert_eq!(env["PATH"], dir.display().to_string(), "`<entry>/.` is spelled `<entry>`");
    assert_eq!(env["UV_X"], dir.display().to_string());
}
