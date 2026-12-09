//! A sandbox for running the `stack` binary on Stack's own runtime (the only one since 0.2.0),
//! shared by the integration tests that are moving off the fake provider (`tests/fakes/mise.sh`).
//!
//! Include it with `#[path = "support/native.rs"] mod native;` (the name `native` is what
//! [`both_runtimes!`] expects).
//!
//! # What it gives a test
//!
//! - [`Sandbox`]: a temporary directory with `bin/` (first on `PATH`, holding a failing `mise`
//!   and `pitchfork` that log any run), `home/`, `state/`, `cache/` and `data/`, and a loopback
//!   HTTP server serving the [`Tool`]s it was made with. [`Sandbox::command_at`] runs the CLI with
//!   a cleared environment and `STACK_TEST_ARTIFACT_ORIGIN` pointing at
//!   that server; [`Sandbox::mcp`] runs one `stack mcp` session the same way.
//! - [`Tool`]: one pinned release built on the fly from a [`Payload`] (`tar.gz`, `zip` or a raw
//!   executable), with its sha256 and size. A tool is a catalog tool (`jq = "1.7.1"` in
//!   `stack.toml`), an artifact tool (declared with a `url` template, see
//!   [`Tool::declaration`]) or a preset service's tool (`[[service]]` in the lock).
//! - [`Sandbox::lock`] / [`Sandbox::write_lock`]: a version 4 `stack.lock` pinning every tool
//!   for this machine (every default platform is listed; only this machine's has a build). Run
//!   `stack compile` on it to add what the lock also records (bundles): that compile keeps the
//!   pins, so it reaches no network. A stack with no catalog, artifact or preset tool needs no
//!   hand-written lock: `stack compile` writes one offline.
//! - [`Sandbox::assert_untouched`]: no `mise` or `pitchfork` ran, and none of the default
//!   path's files (`mise.toml`, `mise.lock`, `.stack/provider-config`, `*.provider-env.json`,
//!   ...) exist anywhere in the sandbox. Call it at the end of every native scenario. It also
//!   rejects `.mise-daemon-version`: the native supervisor writes `.stack-daemon-version` for
//!   presets instead, so a native test that trips on it has found a preset writing the default
//!   path's file.
//! - [`Runtime`] and [`both_runtimes!`]: run one scenario function as two tests, one per
//!   runtime. Since 0.2.0 there is one runtime, and both arms run it: `Runtime::Default` stays so
//!   the tests written against two runtimes compile until they are rewritten (TEMPORARY: removed
//!   in 0.3.0 with the default arms).
//!
//! # Porting a test
//!
//! 1. Turn `#[test] fn scenario()` into `fn scenario(runtime: Runtime)`, and list it in
//!    `both_runtimes! { scenario }`: that makes `default_runtime::scenario` and
//!    `native_runtime::scenario`.
//! 2. Give the test's fixture a native arm built on a [`Sandbox`], keeping its default arm as it
//!    is. Its commands go through [`Sandbox::command_at`].
//! 3. Replace each part of the fake with its native counterpart:
//!
//!    | Fake provider                                   | Native                                      |
//!    |-------------------------------------------------|---------------------------------------------|
//!    | `bin/mise` (the fake), `REVIEW_PYTHON`          | the failing sentinel, nothing to set        |
//!    | `env.json` (the provider's environment)         | `[env]` in `stack.toml` (literal), and what Stack renders per service: `<NAME>_URL` (`http://127.0.0.1:<port>`), `<NAME>_PORT`, a preset's variables |
//!    | `ls.json` / `installs/<tool>/<version>` rows    | a [`Tool`] pinned in the lock and served by the sandbox |
//!    | `mise.log` install lines                        | [`Sandbox::served`] (downloads) and [`Sandbox::entries`] (the store) |
//!    | `mise.lock` / version 3 `stack.lock`            | [`Sandbox::write_lock`], then `stack compile` |
//!    | "mise was not asked" (`mise.log` empty)         | [`Sandbox::assert_untouched`]                |
//!    | `daemons.json`, a fake `pitchfork`              | nothing: the native supervisor runs services itself |
//!
//! 4. Assert the same behaviour on both runtimes. Where only a value's spelling differs (a
//!    rendered URL has no trailing `/`), derive the expectation from the runtime rather than
//!    loosening the assertion. A withheld URL is written back parsed on both runtimes
//!    (`http://127.0.0.1:5432` is withheld as `http://unverified.stack.invalid:5432/`). A real
//!    difference in behaviour is not ported: keep the test on the default path and record the
//!    difference in a comment.
//! 5. Artifact tests need a debug build: only a debug build reads `STACK_TEST_ARTIFACT_ORIGIN`,
//!    and a release build fetches the lock's own `https://fixture.invalid/...` URLs.
//! 6. A host outside `stack::artifacts::DEFAULT_PLATFORMS` (macOS x64, musl Linux) needs
//!    `[lock] platforms` listing it: prepend [`lock_table`] to the native `stack.toml`.
//!
//! Ported examples: `tests/task_services.rs` (rendered endpoints, tools pinned for a refused
//! task, a preset's tool pinned with [`Tool::service`]) and `tests/data_lifecycle.rs` (a Git
//! checkout). `tests/native_presets.rs` runs the `postgres` and `redis` presets from stand-in
//! servers it packs as their releases are published ([`Tool::published`]).
//!
//! # Not available natively yet
//!
//! - A working preset server: a preset compiles against a lock that pins its tool
//!   ([`Tool::service`]; a `postgres` or `redis` row names its `usharma123/stack-binaries`
//!   asset, see [`Tool::published`]), but nothing here serves a server that runs. A test that
//!   needs one packs it itself, as `tests/native_presets.rs` does for PostgreSQL and Valkey.
//! - Skills (`stack skills`, `[skills]`).
//! - Provider-only tool requests: a `<backend>:` tool name (`npm:x`), a `ref:` or `prefix:`
//!   version, tool options. A native stack pins catalog tools (the name must be in Stack's
//!   catalog), artifact tools, `system` or `path:<dir>`.
//! - `mise` templates in `[env]` (`{{ config_source }}`): native `[env]` is literal text.
//! - Resolution: native compile resolves a new catalog release over the network, and no test may
//!   reach it, so every catalog tool a test uses must be pinned by [`Sandbox::write_lock`].
#![allow(dead_code)]

use serde_json::{json, Value};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use tempfile::TempDir;

/// Which runtime a scenario runs on. `Native` is a [`Sandbox`]; `Default` was the provider path
/// before 0.2.0, and [`both_runtimes!`] no longer passes it (TEMPORARY: removed in 0.3.0).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Runtime {
    Default,
    Native,
}

impl Runtime {
    pub fn is_native(self) -> bool {
        self == Runtime::Native
    }

    // TEMPORARY: the switch goes at the 0.2.0 cutover, with the default path.
    /// The runtime a whole file runs on, read as `tests/runtime.rs` reads it:
    /// `STACK_TEST_RUNTIME=native` is [`Runtime::Native`], unset or empty the default path.
    pub fn from_test_env() -> Runtime {
        match std::env::var("STACK_TEST_RUNTIME").as_deref() {
            Err(_) | Ok("") => Runtime::Default,
            Ok("native") => Runtime::Native,
            Ok(other) => panic!("STACK_TEST_RUNTIME={other} is not a runtime; use `native` or leave it unset"),
        }
    }

    /// The library's value for it, for a test that compiles in process
    /// (`stack::project::compile_in`).
    pub fn mode(self) -> stack::runtime::Mode {
        match self {
            Runtime::Default => stack::runtime::Mode::Default,
            Runtime::Native => stack::runtime::Mode::Native,
        }
    }
}

/// `both_runtimes! { a, b }` runs each scenario `fn a(runtime: Runtime)` as two tests,
/// `default_runtime::a` and `native_runtime::a`, both on Stack's own runtime: the only one since
/// 0.2.0 (TEMPORARY: the `default_runtime` arm is removed in 0.3.0). The including file names
/// this module `native`.
#[macro_export]
macro_rules! both_runtimes {
    ($($name:ident),* $(,)?) => {
        mod default_runtime {
            $(#[test] fn $name() { super::$name(super::native::Runtime::Native) })*
        }
        mod native_runtime {
            $(#[test] fn $name() { super::$name(super::native::Runtime::Native) })*
        }
    };
}

/// The stand-in for a provider: any run is logged and fails.
const SENTINEL: &str = "#!/bin/sh\nprintf '%s %s\\n' \"${0##*/}\" \"$*\" >> \"$NATIVE_SENTINEL_LOG\"\necho \"sentinel: ${0##*/} was run\" >&2\nexit 87\n";

/// Files only the default path writes.
const DEFAULT_PATH_FILES: [&str; 5] = ["mise-version.json", "mise.first", ".mise-daemon-version", "mise.lock", "mise.toml"];

/// The platforms a stack locks when it lists none (`stack::artifacts::DEFAULT_PLATFORMS`).
pub fn default_platforms() -> &'static [&'static str] {
    stack::artifacts::DEFAULT_PLATFORMS
}

/// This machine's platform key, as the lock names its builds (`macos-arm64`, `linux-x64-musl`).
pub fn platform() -> String {
    stack::runtime::platform::Host::current().name()
}

/// `[lock] platforms` naming this machine, when the defaults do not; else nothing. Prepend it to
/// a native `stack.toml` that pins tools.
pub fn lock_table() -> String {
    let platform = platform();
    if default_platforms().contains(&platform.as_str()) {
        String::new()
    } else {
        format!("[lock]\nplatforms = [\"{platform}\"]\n\n")
    }
}

/// The artifact format of a [`Payload`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    TarGz,
    Zip,
    /// A single executable, stored as it is.
    Bin,
}

impl Format {
    fn as_str(self) -> &'static str {
        match self {
            Format::TarGz => "tar.gz",
            Format::Zip => "zip",
            Format::Bin => "bin",
        }
    }

    /// The URL suffix the fixture serves it under.
    fn suffix(self) -> &'static str {
        match self {
            Format::TarGz => ".tar.gz",
            Format::Zip => ".zip",
            Format::Bin => "",
        }
    }
}

/// What a tool's one artifact holds, and where its executables are once unpacked.
#[derive(Debug, Clone)]
pub struct Payload {
    pub format: Format,
    pub bytes: Vec<u8>,
    /// The directories, relative to the entry, that go on `PATH`.
    pub bin: Vec<String>,
    /// [`Format::Bin`] only: the file name it is written as.
    pub name: Option<String>,
}

impl Payload {
    /// `bin/<exe>` running `script`, as a `.tar.gz`.
    pub fn tar_gz(exe: &str, script: &str) -> Payload {
        Payload { format: Format::TarGz, bytes: tar_gz(&[(&format!("bin/{exe}"), script)]), bin: vec!["bin".into()], name: None }
    }

    /// `bin/<exe>` running `script`, as a `.zip`.
    pub fn zip(exe: &str, script: &str) -> Payload {
        Payload { format: Format::Zip, bytes: zip(&[(&format!("bin/{exe}"), script)]), bin: vec!["bin".into()], name: None }
    }

    /// `script` itself, written as `<exe>` at the entry's top.
    pub fn raw(exe: &str, script: &str) -> Payload {
        Payload { format: Format::Bin, bytes: script.as_bytes().to_vec(), bin: vec![".".into()], name: Some(exe.into()) }
    }

    pub fn sha256(&self) -> String {
        sha256(&self.bytes)
    }

    pub fn size(&self) -> usize {
        self.bytes.len()
    }
}

/// How a [`Tool`] is requested and locked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    /// `<name> = "<requested>"` under `[tools]`, from Stack's catalog.
    Catalog,
    /// Declared with a `url` template ([`Tool::declaration`]).
    Artifact,
    /// The tool a preset service runs: `[[service]]` in the lock, named after the service.
    Service { service: String },
}

/// One pinned release the sandbox serves.
#[derive(Debug, Clone)]
pub struct Tool {
    pub name: String,
    pub kind: Kind,
    /// What `stack.toml` asks for (the version, unless set with [`Tool::requested`]).
    pub requested: String,
    pub version: String,
    pub payload: Payload,
    /// The URL the lock names and the leading directories its archive strips, when it is not
    /// the fixture's own (see [`Tool::published`]).
    pub published: Option<(String, u32)>,
}

impl Tool {
    /// A catalog tool at `version`, requested as `version`.
    pub fn catalog(name: &str, version: &str, payload: Payload) -> Tool {
        Tool { name: name.into(), kind: Kind::Catalog, requested: version.into(), version: version.into(), payload, published: None }
    }

    /// An artifact tool at `version`; its `stack.toml` line is [`Tool::declaration`].
    pub fn artifact(name: &str, version: &str, payload: Payload) -> Tool {
        Tool { name: name.into(), kind: Kind::Artifact, requested: version.into(), version: version.into(), payload, published: None }
    }

    /// The catalog `tool` that preset service `service` runs, at `version` and requested as
    /// `latest` (a preset service with no `version`).
    pub fn service(service: &str, tool: &str, version: &str, payload: Payload) -> Tool {
        Tool { name: tool.into(), kind: Kind::Service { service: service.into() }, requested: "latest".into(), version: version.into(), payload, published: None }
    }

    /// The request `stack.toml` makes, when it is not the version (`17` for `17.11`).
    pub fn requested(mut self, requested: &str) -> Tool {
        self.requested = requested.into();
        self
    }

    /// Locked at `url` (an `https://` URL; the sandbox serves its path), its archive stripping
    /// `strip` leading directories: for a recipe whose lock rows must name the release's own
    /// asset (`usharma123/stack-binaries`' PostgreSQL and Valkey).
    pub fn published(mut self, url: &str, strip: u32) -> Tool {
        self.published = Some((url.into(), strip));
        self
    }

    /// The name of its row in the lock: the tool's, or the service's.
    pub fn row(&self) -> &str {
        match &self.kind {
            Kind::Service { service } => service,
            _ => &self.name,
        }
    }

    /// The path the sandbox serves it at.
    pub fn path(&self) -> String {
        if let Some((url, _)) = &self.published {
            let rest = url.split_once("://").map_or(url.as_str(), |(_, rest)| rest);
            return rest.find('/').map_or_else(|| "/".to_string(), |at| rest[at..].to_string());
        }
        let (_, os, arch) = artifact_os_arch();
        format!("/{}-{}-{os}-{arch}{}", self.name, self.version, self.payload.format.suffix())
    }

    /// The URL the lock names for it; the sandbox serves it in place of this origin.
    pub fn url(&self) -> String {
        if let Some((url, _)) = &self.published {
            return url.clone();
        }
        format!("https://fixture.invalid{}", self.path())
    }

    /// An artifact tool's `url` template.
    fn template(&self) -> String {
        format!("https://fixture.invalid/{}-{{version}}-{{os}}-{{arch}}{}", self.name, self.payload.format.suffix())
    }

    /// Its line under `[tools]` in `stack.toml` (nothing for a service's tool).
    pub fn declaration(&self) -> String {
        match &self.kind {
            Kind::Catalog => format!("{} = \"{}\"\n", self.name, self.requested),
            Kind::Artifact => format!("{} = {{ version = \"{}\", url = \"{}\", bin = {} }}\n", self.name, self.requested, self.template(), toml_list(&self.payload.bin)),
            Kind::Service { .. } => String::new(),
        }
    }

    /// Its version 4 lock row, built for this machine; every default platform is listed and
    /// the others are recorded misses.
    fn lock_row(&self) -> String {
        let platform = platform();
        let mut platforms: Vec<String> = default_platforms().iter().map(|p| p.to_string()).collect();
        if !platforms.contains(&platform) {
            platforms.push(platform.clone());
        }
        platforms.sort();
        let quoted: Vec<String> = platforms.iter().map(|p| format!("\"{p}\"")).collect();
        let p = &self.payload;
        let (table, head) = match &self.kind {
            Kind::Catalog => ("tool", format!("name = \"{}\"\nkind = \"catalog\"\n", self.name)),
            Kind::Artifact => (
                "tool",
                format!("name = \"{}\"\nkind = \"artifact\"\nurl = \"{}\"\nstrip = 0\nbin = {}\n", self.name, self.template(), toml_list(&p.bin)),
            ),
            Kind::Service { service } => ("service", format!("name = \"{service}\"\ntool = \"{}\"\n", self.name)),
        };
        let shape = match p.format {
            Format::Bin => format!("  name = \"{}\"\n", p.name.as_deref().unwrap()),
            _ => format!("  strip = {}\n", self.published.as_ref().map_or(0, |(_, strip)| *strip)),
        };
        format!(
            "\n[[{table}]]\n{head}requested = \"{}\"\nresolved = \"{}\"\nplatforms = [{}]\n\n[[{table}.target]]\nplatform = \"{platform}\"\nbin = {}\n\n  [[{table}.target.artifact]]\n  role = \"main\"\n  url = \"{}\"\n  sha256 = \"{}\"\n  size = {}\n  format = \"{}\"\n{shape}  checksum = \"computed\"\n",
            self.requested,
            self.version,
            quoted.join(", "),
            toml_list(&p.bin),
            self.url(),
            p.sha256(),
            p.size(),
            p.format.as_str(),
        )
    }
}

/// The OS and architecture names the fixture's URLs use (Go's), with this machine's platform.
fn artifact_os_arch() -> (String, &'static str, &'static str) {
    let os = if cfg!(target_os = "macos") { "darwin" } else { "linux" };
    let arch = if cfg!(target_arch = "aarch64") { "arm64" } else { "amd64" };
    (platform(), os, arch)
}

fn toml_list(items: &[String]) -> String {
    format!("[{}]", items.iter().map(|i| format!("\"{i}\"")).collect::<Vec<_>>().join(", "))
}

/// A `.tar.gz` of executable files (each `(path, script)`), with their directories.
pub fn tar_gz(files: &[(&str, &str)]) -> Vec<u8> {
    let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default()));
    let mut dirs = std::collections::BTreeSet::new();
    for (path, _) in files {
        let mut at = Path::new(path).parent();
        while let Some(dir) = at.filter(|d| !d.as_os_str().is_empty()) {
            dirs.insert(format!("{}/", dir.display()));
            at = dir.parent();
        }
    }
    for dir in dirs {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Directory);
        header.set_mode(0o755);
        header.set_size(0);
        tar.append_data(&mut header, dir, std::io::empty()).unwrap();
    }
    for (path, script) in files {
        let mut header = tar::Header::new_gnu();
        header.set_mode(0o755);
        header.set_size(script.len() as u64);
        tar.append_data(&mut header, path, script.as_bytes()).unwrap();
    }
    tar.into_inner().unwrap().finish().unwrap()
}

/// A `.zip` of executable files (each `(path, script)`), stored uncompressed with Unix mode
/// `0755`.
pub fn zip(files: &[(&str, &str)]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    for (path, script) in files {
        let body = script.as_bytes();
        let offset = out.len() as u32;
        let common = |v: &mut Vec<u8>| {
            v.extend_from_slice(&20u16.to_le_bytes()); // version needed
            v.extend_from_slice(&0u16.to_le_bytes()); // flags
            v.extend_from_slice(&0u16.to_le_bytes()); // stored
            v.extend_from_slice(&0u16.to_le_bytes()); // time
            v.extend_from_slice(&0x21u16.to_le_bytes()); // date
            v.extend_from_slice(&crc32(body).to_le_bytes());
            v.extend_from_slice(&(body.len() as u32).to_le_bytes());
            v.extend_from_slice(&(body.len() as u32).to_le_bytes());
            v.extend_from_slice(&(path.len() as u16).to_le_bytes());
            v.extend_from_slice(&0u16.to_le_bytes()); // extra
        };
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        common(&mut out);
        out.extend_from_slice(path.as_bytes());
        out.extend_from_slice(body);
        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&((3u16 << 8) | 20).to_le_bytes()); // made by Unix
        common(&mut central);
        central.extend_from_slice(&0u16.to_le_bytes()); // comment
        central.extend_from_slice(&0u16.to_le_bytes()); // disk
        central.extend_from_slice(&0u16.to_le_bytes()); // internal attributes
        central.extend_from_slice(&((0o100_755u32) << 16).to_le_bytes());
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(path.as_bytes());
    }
    let start = out.len() as u32;
    out.extend_from_slice(&central);
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&(files.len() as u16).to_le_bytes());
    out.extend_from_slice(&(files.len() as u16).to_le_bytes());
    out.extend_from_slice(&(central.len() as u32).to_le_bytes());
    out.extend_from_slice(&start.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for b in bytes {
        crc ^= u32::from(*b);
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xedb8_8320 } else { crc >> 1 };
        }
    }
    !crc
}

pub fn sha256(bytes: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// A loopback HTTP server for a few files, counting the requests it answers.
pub struct ArtifactServer {
    pub port: u16,
    served: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl ArtifactServer {
    /// Serves each body at its path; anything else is 404.
    pub fn start(files: BTreeMap<String, Vec<u8>>) -> ArtifactServer {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let served = Arc::new(AtomicUsize::new(0));
        let count = served.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        // The listener lives in the thread: it closes when the thread ends.
        let thread = thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                if stopping.load(Ordering::SeqCst) {
                    return;
                }
                count.fetch_add(1, Ordering::SeqCst);
                let _ = answer(stream, &files);
            }
        });
        ArtifactServer { port, served, stop, thread: Some(thread) }
    }

    /// `http://127.0.0.1:<port>`, as `STACK_TEST_ARTIFACT_ORIGIN` takes it.
    pub fn origin(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// Requests answered so far.
    pub fn served(&self) -> usize {
        self.served.load(Ordering::SeqCst)
    }
}

impl Drop for ArtifactServer {
    /// Stops the thread and closes the listener: the port refuses connections afterwards.
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Wake the blocked `accept`; the thread sees `stop` and returns.
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn answer(mut stream: TcpStream, files: &BTreeMap<String, Vec<u8>>) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request = String::new();
    reader.read_line(&mut request)?;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 || line == "\r\n" {
            break;
        }
    }
    let wanted = request.split_whitespace().nth(1).unwrap_or_default();
    if let Some(body) = files.get(wanted) {
        write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len())?;
        stream.write_all(body)
    } else {
        stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
    }
}

/// A temporary sandbox for native commands; see the module documentation.
pub struct Sandbox {
    dir: TempDir,
    work: PathBuf,
    server: ArtifactServer,
    tools: Vec<Tool>,
    /// The data directory commands get: a test may switch it to start from an empty store.
    data: RefCell<PathBuf>,
}

impl Sandbox {
    /// A sandbox serving no tools.
    pub fn new() -> Sandbox {
        Sandbox::serving(Vec::new())
    }

    /// A sandbox serving `tools`.
    pub fn serving(tools: Vec<Tool>) -> Sandbox {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().canonicalize().unwrap();
        for sub in ["bin", "home", "state", "cache", "data"] {
            fs::create_dir_all(work.join(sub)).unwrap();
        }
        for name in ["mise", "pitchfork"] {
            write_exe(&work.join("bin").join(name), SENTINEL);
        }
        let server = ArtifactServer::start(tools.iter().map(|t| (t.path(), t.payload.bytes.clone())).collect());
        Sandbox { data: RefCell::new(work.join("data")), dir, work, server, tools }
    }

    /// The sandbox's directory, canonical. Checkouts go anywhere under it.
    pub fn work(&self) -> &Path {
        &self.work
    }

    pub fn bin(&self) -> PathBuf {
        self.work.join("bin")
    }

    pub fn state(&self) -> PathBuf {
        self.work.join("state")
    }

    pub fn cache(&self) -> PathBuf {
        self.work.join("cache")
    }

    /// The data directory commands get now (the store is its `store/`).
    pub fn data(&self) -> PathBuf {
        self.data.borrow().clone()
    }

    /// Commands from now on use `data` (a fresh one starts from an empty store).
    pub fn set_data(&self, data: PathBuf) {
        *self.data.borrow_mut() = data;
    }

    pub fn server(&self) -> &ArtifactServer {
        &self.server
    }

    /// Downloads answered so far.
    pub fn served(&self) -> usize {
        self.server.served()
    }

    pub fn tools(&self) -> &[Tool] {
        &self.tools
    }

    /// The `[tools]` lines of every catalog and artifact tool served, in the order given.
    pub fn declarations(&self) -> String {
        self.tools.iter().map(Tool::declaration).collect()
    }

    /// A version 4 lock pinning every tool served (see [`Tool::lock_row`]) and nothing else.
    pub fn lock(&self) -> String {
        let mut rows: Vec<&Tool> = self.tools.iter().collect();
        rows.sort_by_key(|t| (matches!(t.kind, Kind::Service { .. }), t.row().to_string()));
        let mut out = "# Generated by `stack compile`. Commit this file.\nversion = 4\n".to_string();
        for tool in rows {
            out.push_str(&tool.lock_row());
        }
        out
    }

    /// Writes [`Sandbox::lock`] as `<dir>/stack.lock`.
    pub fn write_lock(&self, dir: &Path) {
        fs::write(dir.join("stack.lock"), self.lock()).unwrap();
    }

    /// [`Sandbox::lock`] with every row listing `platforms` and built for each of them but the
    /// `misses` (`(row, platform)`), recorded as misses: for a `[lock]` policy over several
    /// platforms. Each target is a copy of this machine's under the other platform's name, as
    /// is its URL where that names the platform (Stack's PostgreSQL and Valkey assets).
    pub fn lock_covering(&self, platforms: &[&str], misses: &[(&str, &str)]) -> String {
        let host = platform();
        let mut lock: toml::Table = self.lock().parse().unwrap();
        let mut listed = platforms.to_vec();
        listed.sort();
        for key in ["tool", "service"] {
            for row in lock.get_mut(key).and_then(toml::Value::as_array_mut).into_iter().flatten() {
                let row = row.as_table_mut().unwrap();
                let name = row["name"].as_str().unwrap().to_string();
                let built = row["target"][0].clone();
                let targets = listed
                    .iter()
                    .filter(|p| !misses.contains(&(name.as_str(), **p)))
                    .map(|p| {
                        let mut target = built.clone();
                        target["platform"] = toml::Value::from(*p);
                        for artifact in target["artifact"].as_array_mut().unwrap() {
                            let url = artifact["url"].as_str().unwrap().replace(&host, p);
                            artifact["url"] = toml::Value::from(url);
                        }
                        target
                    })
                    .collect();
                row.insert("platforms".into(), toml::Value::Array(listed.iter().map(|p| toml::Value::from(*p)).collect()));
                row.insert("target".into(), toml::Value::Array(targets));
            }
        }
        toml::to_string(&lock).unwrap()
    }

    /// The CLI at `dir` on the native runtime, with a cleared environment: `PATH` is the
    /// sandbox's `bin`, `/usr/bin` and `/bin`; `HOME`, `STACK_STATE_DIR`, `STACK_CACHE_DIR` and
    /// `STACK_DATA_DIR` are the sandbox's; `NATIVE_WORK` and `REVIEW_FIXTURE` name the sandbox.
    pub fn command_at(&self, dir: &Path, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_stack"));
        command
            .env_clear()
            .args(["-C", dir.to_str().unwrap()])
            .args(args)
            .env("PATH", format!("{}:/usr/bin:/bin", self.bin().display()))
            .env("HOME", self.work.join("home"))
            .env("STACK_STATE_DIR", self.state())
            .env("STACK_CACHE_DIR", self.cache())
            .env("STACK_DATA_DIR", self.data())
            .env("STACK_TEST_ARTIFACT_ORIGIN", self.server.origin())
            .env("NATIVE_SENTINEL_LOG", self.work.join("sentinel.log"))
            .env("NATIVE_WORK", &self.work)
            .env("REVIEW_FIXTURE", &self.work);
        command
    }

    /// [`Sandbox::command_at`], run; panics unless it succeeded. Its JSON, when it printed any.
    pub fn ok_at(&self, dir: &Path, args: &[&str]) -> Value {
        let out = self.command_at(dir, args).output().unwrap();
        assert!(out.status.success(), "{args:?}: {} {}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        serde_json::from_slice(&out.stdout).unwrap_or(Value::Null)
    }

    /// The error of a `--json` command at `dir` that failed.
    pub fn error_at(&self, dir: &Path, args: &[&str]) -> Value {
        let out = self.command_at(dir, args).output().unwrap();
        assert!(!out.status.success(), "{args:?} succeeded: {}", String::from_utf8_lossy(&out.stdout));
        json_of(&out)["error"].clone()
    }

    /// One `stack mcp` session on the native runtime, each call made with `dir`: each call's
    /// tool envelope, in order.
    pub fn mcp(&self, dir: &Path, calls: &[(&str, Value)]) -> Vec<Value> {
        mcp_session(self.command_at(dir, &["mcp"]), dir, calls)
    }

    /// The store's entries of `tool` at `version`.
    pub fn entries(&self, tool: &str, version: &str) -> Vec<PathBuf> {
        let dir = self.data().join("store").join(tool).join(version);
        let Ok(listed) = fs::read_dir(&dir) else { return Vec::new() };
        listed.flatten().map(|e| e.path()).filter(|p| !p.file_name().unwrap().to_string_lossy().starts_with('.')).collect()
    }

    /// What the sentinels logged, as bytes: one line per `mise` or `pitchfork` run. Empty when
    /// nothing ran; any read error but "not found" panics.
    pub fn sentinel_bytes(&self) -> Vec<u8> {
        match fs::read(self.work.join("sentinel.log")) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => panic!("the sentinel log cannot be read: {e}"),
        }
    }

    /// [`Sandbox::sentinel_bytes`] as text, any byte that is not UTF-8 replaced.
    pub fn sentinel_log(&self) -> String {
        String::from_utf8_lossy(&self.sentinel_bytes()).into_owned()
    }

    /// No provider ran, and nothing of the default path's was written anywhere in the sandbox.
    pub fn assert_untouched(&self) {
        let log = self.sentinel_bytes();
        assert!(log.is_empty(), "a provider ran: {}", String::from_utf8_lossy(&log));
        let mut found = Vec::new();
        walk(&self.work, &mut |path| {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            let s = path.to_string_lossy();
            if DEFAULT_PATH_FILES.contains(&name.as_ref())
                || name.ends_with(".provider-env.json")
                || (name == "mise" && !path.starts_with(self.bin()))
                || s.contains(".stack/provider-config")
                || s.contains(".config/mise")
            {
                found.push(path.to_path_buf());
            }
        });
        assert!(found.is_empty(), "the default path's files: {found:?}");
    }

    /// `program` with `args` as given (no `-C` added) in [`Sandbox::command_at`]'s environment:
    /// for a CLI run from a directory, another build of Stack, or a shell that runs one.
    pub fn command_of(&self, program: impl AsRef<std::ffi::OsStr>, args: &[&str]) -> Command {
        let mut command = Command::new(program);
        command.env_clear().args(args);
        for (key, value) in self.command_at(&self.work, &[]).get_envs() {
            command.env(key, value.expect("command_at only sets variables"));
        }
        command
    }
}

impl Default for Sandbox {
    fn default() -> Self {
        Sandbox::new()
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        // Stop every checkout's session, then make the sealed store entries removable.
        let mut sessions = Vec::new();
        walk(&self.work, &mut |path| {
            if path.ends_with(".stack/session.json") {
                sessions.push(path.parent().unwrap().parent().unwrap().to_path_buf());
            }
        });
        for checkout in sessions {
            let _ = self.command_at(&checkout, &["down"]).output();
        }
        walk(self.dir.path(), &mut |_| {});
    }
}

/// Visits `dir` and everything under it, making each directory writable on the way (store
/// entries are sealed read-only).
pub fn walk(dir: &Path, visit: &mut dyn FnMut(&Path)) {
    visit(dir);
    if !fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) {
        return;
    }
    let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o755));
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        walk(&entry.path(), visit);
    }
}

pub fn write_exe(path: &Path, script: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// A command's JSON output; panics with its output when there is none.
pub fn json_of(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {} {}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)))
}

/// One `stack mcp` session run by `command` (either runtime), each call made with `dir`: each
/// call's tool envelope, in order.
pub fn mcp_session(mut command: Command, dir: &Path, calls: &[(&str, Value)]) -> Vec<Value> {
    let mut input = json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{}}).to_string();
    input.push('\n');
    for (i, (name, args)) in calls.iter().enumerate() {
        let mut args = args.clone();
        args["dir"] = json!(dir);
        input.push_str(&format!("{}\n", json!({"jsonrpc":"2.0","id":i + 1,"method":"tools/call","params":{"name":name,"arguments":args}})));
    }
    let mut child = command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "MCP server failed: {}", String::from_utf8_lossy(&out.stderr));
    let responses: Vec<Value> = String::from_utf8_lossy(&out.stdout).lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    (1..=calls.len()).map(|id| responses.iter().find(|r| r["id"] == id).unwrap()["result"]["structuredContent"].clone()).collect()
}
