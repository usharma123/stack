//! Stack's own service supervisor: one small process per checkout that runs the checkout's
//! services and nothing else.
//!
//! It is the `stack` binary re-executed as `stack __supervise <dir>`, detached in a session of
//! its own, so it outlives the command that started it and no terminal signal reaches it.
//! Everything it knows is in `<dir>` (under Stack's state directory, keyed by the checkout's
//! path, see [`dir`]):
//!
//! - `spec.json`, what should run: each service's command, environment, port, readiness check
//!   and stop signal, whether it is wanted, and whether the supervisor should stop everything and
//!   exit. Written only by Stack commands holding the checkout's project lock, atomically, with a
//!   revision that increases on every write.
//! - `state.json`, what runs: the supervisor's own pid and process start time, the revision it
//!   last applied, and for each service its status, pid, process start time, process group,
//!   port and data directory. Written only by the supervisor (or, once it is gone, by the command
//!   that cleaned up after it), atomically.
//! - Both records carry `schema_version` ([`SCHEMA_VERSION`]). One without it was written by
//!   Stack 0.1.24 or earlier, or by a supervisor of such a release still running after Stack was
//!   upgraded: the same layout, read as it is. One of a later version is refused (`state_invalid`),
//!   never read as empty, and nothing is written over it or stopped on its word.
//! - `lock`, held exclusively by the live supervisor, so two never run for one checkout.
//! - `logs/<service>.log`, each line of the service's output prefixed with when it was read
//!   (Unix milliseconds), which `stack logs` reads (see the section on reading logs). One writer
//!   thread per service writes it, from a queue bounded in bytes ([`LogQueue`]): output that
//!   finds no room waits briefly, then is dropped and the drop noted in the log.
//!
//! A command changes `spec.json` and sends the supervisor `SIGHUP` (bound to the pid and start
//! time `state.json` records), or starts one when none runs, then waits until `state.json` says
//! the revision was applied. Nothing is shared between checkouts: no machine-wide daemon, no
//! socket, no lock another worktree takes.
//!
//! Each service runs in a session and process group of its own, with its output on a pipe the
//! supervisor drains. Stopping signals the whole group (`SIGINT`, Postgres's fast shutdown, for
//! Postgres; `SIGTERM` otherwise), then `SIGKILL`s the group after [`STOP_GRACE`]. Listing what
//! runs is a read of `state.json` and a pid start-time check: no process is started for it.
//!
//! When the supervisor itself is killed, its services keep running (on Linux the main process of
//! each gets its stop signal from the kernel, `PR_SET_PDEATHSIG`); the next command finds them
//! in `state.json` by pid, start time and group, and stops them before anything else.

use crate::error::{io_error, Result, StackError};
use crate::procinfo;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{BufRead, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The hidden argument that runs the supervisor: `stack __supervise <dir>`.
pub const SUPERVISE: &str = "__supervise";
/// The hidden argument that initialises a preset's data and runs its server:
/// `stack __preset <preset> <data dir> <port> [<pinned version>] [<role>=<port>...] [templates=<dir>]`.
pub const PRESET: &str = "__preset";
/// The hidden argument that runs a preset's HTTP readiness check: `stack __http-probe <port>
/// <path>` (see [`main_http_probe`]).
pub const HTTP_PROBE: &str = "__http-probe";

/// How long a service may take to stop after its stop signal before its group is killed.
pub const STOP_GRACE: Duration = Duration::from_secs(10);
/// How long a command waits for the supervisor to apply a change.
const APPLY_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a command waits for stopped services to be gone: past [`STOP_GRACE`], the kill.
const STOP_WAIT: Duration = Duration::from_secs(15);
/// A `ready_cmd` (or a preset's readiness command) run longer than this has failed once.
const READY_CMD_TIMEOUT: Duration = Duration::from_secs(5);
/// Log files are rotated (one older file kept) once they pass this size.
const LOG_ROTATE_BYTES: u64 = 16 * 1024 * 1024;
/// Bytes of log `stack logs` reads at most.
pub const LOGS_LIMIT: u64 = 1024 * 1024;
// Not temporary: read-only data compatibility, kept as long as data directories Stack 0.1.x
// initialised can be opened (a reader of old on-disk data).
/// The file data directories of Stack 0.1.x (and the presets it took over) record their preset
/// and major version in: read (see [`read_version_marker`]), never written.
pub const VERSION_FILE: &str = ".mise-daemon-version";
/// The file a fresh data directory records its preset and major version in.
pub const STACK_VERSION_FILE: &str = ".stack-daemon-version";

/// The version recorded in the data directory `dir`, read from [`STACK_VERSION_FILE`] and
/// [`VERSION_FILE`] (never written here): `None` when neither is there. Both there must agree,
/// or the data is refused: which one a server would trust cannot be told.
pub fn read_version_marker(dir: &Path) -> std::result::Result<Option<String>, String> {
    let read = |name: &str| match fs::read_to_string(dir.join(name)) {
        Ok(text) => Ok(Some(text.trim().to_string())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("cannot read {}: {e}", dir.join(name).display())),
    };
    match (read(STACK_VERSION_FILE)?, read(VERSION_FILE)?) {
        (Some(stack), Some(legacy)) if stack != legacy => Err(format!(
            "conflicting version markers in {} ({STACK_VERSION_FILE} says {stack}, {VERSION_FILE} says {legacy}); inspect the data, then remove the one that is wrong",
            dir.display()
        )),
        (Some(stack), _) => Ok(Some(stack)),
        (None, legacy) => Ok(legacy),
    }
}

/// The supervisor directory of the checkout at `root` in the Stack state `state`.
pub fn dir(state: &Path, root: &Path) -> PathBuf {
    state.join("supervisors").join(crate::state::project_key(root))
}

/// What is a command, never to be signalled, for the checkout whose supervisor directory (see
/// [`dir`]) this is: its Stack state's registries and the checkout the spec names.
fn exempt_for(dir: &Path) -> crate::commands::Exempt {
    let state = dir.parent().and_then(Path::parent).unwrap_or(dir);
    let project = read_spec(dir).ok().flatten().and_then(|s| s.project);
    crate::commands::Exempt::load(state, project.as_deref())
}

/// The highest layout of `spec.json` and `state.json` this Stack reads, as their
/// `schema_version`; a record of a higher version is refused (see [`check_schema`]). Records
/// without one (Stack 0.1.24 and earlier) have the layout of version 1. Raise it only for a
/// change older readers would misread: an added field with a default is not one (every reader
/// ignores unknown fields), unless ignoring it would do harm, as with [`LEASES_SCHEMA_VERSION`].
/// Each record is written with the lowest version that reads it right ([`Versioned`]).
pub const SCHEMA_VERSION: u64 = LEASES_SCHEMA_VERSION;

/// The version of a spec whose services carry store leases ([`ServiceSpec::store_leases`]): a
/// supervisor of version 1 would ignore them and run the services unleased, so it must refuse
/// the spec (and never acknowledge it) instead. Every other record stays at version 1, written
/// byte for byte as before.
const LEASES_SCHEMA_VERSION: u64 = 2;

/// The `schema_version` a record is written with.
trait Versioned {
    fn schema_version(&self) -> u64 {
        1
    }
}

impl Versioned for State {}

impl Versioned for Spec {
    fn schema_version(&self) -> u64 {
        if self.services.values().any(|s| !s.store_leases.is_empty()) {
            LEASES_SCHEMA_VERSION
        } else {
            1
        }
    }
}

fn spec_path(dir: &Path) -> PathBuf {
    dir.join("spec.json")
}

fn state_path(dir: &Path) -> PathBuf {
    dir.join("state.json")
}

/// Where the supervisor keeps `service`'s output.
pub fn log_path(dir: &Path, service: &str) -> PathBuf {
    dir.join("logs").join(format!("{service}.log"))
}

/// The name of `service`'s log file in the log directory (`older`: the rotated one), when the
/// service has a name that is one (see [`crate::manifest::valid_service_name`]).
fn log_name(service: &str, older: bool) -> std::io::Result<std::ffi::CString> {
    if !crate::manifest::valid_service_name(service) {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, format!("{service:?} names no service log")));
    }
    let name = if older { format!("{service}.log.1") } else { format!("{service}.log") };
    std::ffi::CString::new(name).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))
}

/// The log directory of the supervisor in `dir`, itself and never a link in its place: what is
/// opened in it is in this checkout's directory, whatever a link would point at.
fn logs_dir(dir: &Path) -> std::io::Result<std::os::fd::OwnedFd> {
    use std::os::unix::fs::OpenOptionsExt;
    let logs = dir.join("logs");
    let file = fs::OpenOptions::new().read(true).custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC).open(&logs).map_err(|e| unfollowed(&logs, e))?;
    Ok(file.into())
}

/// A log file `name` in the log directory `logs`, opened with `flags`: the file itself, never a
/// link in its place, and only a regular file (a FIFO there would hold a reader forever).
fn log_file(logs: &std::os::fd::OwnedFd, name: &std::ffi::CStr, flags: libc::c_int) -> std::io::Result<fs::File> {
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;
    let shown = Path::new(std::ffi::OsStr::from_bytes(name.to_bytes()));
    // SAFETY: openat on a descriptor this function borrows, with a NUL-terminated name; the
    // mode is read only with O_CREAT.
    let fd = unsafe { libc::openat(logs.as_raw_fd(), name.as_ptr(), flags | libc::O_NOFOLLOW | libc::O_CLOEXEC, 0o666 as libc::c_uint) };
    if fd < 0 {
        return Err(unfollowed(shown, std::io::Error::last_os_error()));
    }
    // SAFETY: a descriptor just opened, owned by nothing else.
    let file = unsafe { fs::File::from_raw_fd(fd) };
    if !file.metadata()?.file_type().is_file() {
        return Err(std::io::Error::other(format!("{} is not a regular file", shown.display())));
    }
    Ok(file)
}

/// `e`, saying so when it is a link Stack would not follow.
fn unfollowed(path: &Path, e: std::io::Error) -> std::io::Error {
    if e.raw_os_error() == Some(libc::ELOOP) || (e.raw_os_error() == Some(libc::ENOTDIR) && path.is_symlink()) {
        return std::io::Error::other(format!("{} is a symbolic link; Stack reads and writes service logs only in the checkout's own log directory", path.display()));
    }
    e
}

// ---- records -------------------------------------------------------------------------------

/// What should run. Written by commands under the project lock.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Spec {
    /// Increases on every write; the supervisor reports the last it applied.
    pub revision: u64,
    /// Stop every service and exit.
    #[serde(default)]
    pub shutdown: bool,
    /// The checkout the services are of, so `gc` can tell when it is gone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<PathBuf>,
    /// Where the checkout was, so `gc` takes it to be gone only when that can be shown (see
    /// [`crate::checkout::Recorded`]).
    #[serde(flatten)]
    pub project_at: crate::checkout::Recorded,
    /// The checkout's token, which every process of its services carries: how what a dead
    /// supervisor left is told from other processes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    pub services: IndexMap<String, ServiceSpec>,
}

/// How to run one service, and whether it should run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ServiceSpec {
    /// Program and arguments, run directly (a `run` command is `sh -c <run>`).
    pub argv: Vec<String>,
    /// The whole environment: nothing else is inherited.
    pub env: IndexMap<String, String>,
    pub cwd: PathBuf,
    pub port: u16,
    pub ready: Ready,
    /// Sent to the service's process group to stop it.
    pub stop_signal: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_dir: Option<PathBuf>,
    /// Times a service that exits on its own is started again (with a growing delay) before it
    /// is left `failed`. Zero, as no manifest field sets it yet: a service that exits stays down.
    #[serde(default)]
    pub retries: u32,
    pub want: bool,
    /// Raised by a command each time it asks for the service to run: one that ended on its own
    /// is started again only when this rose since it was started (or on a retry).
    #[serde(default)]
    pub start_seq: u64,
    /// The store entries the service runs from: the supervisor leases each before starting it
    /// and holds the leases until it has exited, so `stack gc` never removes one while it runs
    /// (see [`crate::runtime::store::Store::lease_entry`]). Empty on the default path.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) store_leases: Vec<crate::runtime::store::LeaseTarget>,
}

/// When a started service counts as running.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Ready {
    /// As soon as it was spawned.
    Spawned,
    /// Once a TCP connection to 127.0.0.1 on this port succeeds.
    Port { port: u16 },
    /// Once this command, run through `sh -c` with the service's environment, exits 0.
    Command { command: String },
}

/// What runs. Written by the supervisor.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct State {
    /// The supervisor writing this, while it runs; `None` once it exited.
    #[serde(default)]
    pub supervisor: Option<Proc>,
    /// The last revision of `spec.json` it acted on.
    #[serde(default)]
    pub applied: u64,
    #[serde(default)]
    pub services: IndexMap<String, Instance>,
    /// The checkout this record is of, as the spec it acted on named it (path and token), so a
    /// read of this one file says whose processes it names (see [`shutdown_accounted`]).
    /// Absent in records Stack 0.1.23's supervisor wrote, which are then no evidence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
}

/// A process by pid, start time (see [`procinfo::Process::started`]) and boot (see
/// [`procinfo::boot_id`]), so neither a reused pid nor a record from before a reboot is taken
/// for it. A record without a boot names nothing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Proc {
    pub pid: u32,
    pub started: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot: Option<String>,
}

impl Proc {
    /// The process `pid` now, as a record.
    pub fn observe(pid: u32) -> Option<Proc> {
        let p = procinfo::process(pid)?;
        Some(Proc { pid, started: p.started, boot: procinfo::boot_id() })
    }

    /// Recorded in this boot of the machine.
    pub fn this_boot(&self) -> bool {
        self.boot.is_some() && self.boot == procinfo::boot_id()
    }

    /// Still running: recorded in this boot, and the pid names a process with the recorded
    /// start time.
    pub fn alive(&self) -> bool {
        self.current().is_some()
    }

    /// The process the record names, observed now, when it still runs.
    pub fn current(&self) -> Option<procinfo::Process> {
        if !self.this_boot() {
            return None;
        }
        procinfo::process(self.pid).filter(|p| p.started == self.started)
    }
}

/// One service as the supervisor last saw it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Instance {
    /// `starting`, `running`, `stopping`, `stopped` or `failed`.
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process: Option<Proc>,
    /// The service's process group (its pid: each service leads its own).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<u32>,
    pub port: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_dir: Option<PathBuf>,
    pub stop_signal: i32,
    /// When it was about to be spawned, Unix milliseconds: every process of it started later.
    #[serde(default)]
    pub started_at_ms: u64,
    /// How its last process ended (`exit code 1`, `signal 9`), once it did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit: Option<String>,
    #[serde(default)]
    pub restarts: u32,
}

impl Instance {
    /// The process, when it still runs.
    pub fn live(&self) -> Option<Proc> {
        self.process.clone().filter(Proc::alive)
    }
}

/// One supervised service as commands see it: what Stack's checks and records are made from.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
pub struct DaemonStatus {
    /// The supervisor's id for the service, where it has one (the retired supervisor's qualified
    /// id for a session an older Stack started; none for Stack's own supervisor).
    #[serde(default)]
    pub id: Option<String>,
    pub name: String,
    pub status: String,
    /// Its process, only while one with the recorded start time runs (whatever `status` says).
    #[serde(default)]
    pub pid: Option<u32>,
    #[serde(default)]
    pub port: Option<u16>,
    #[serde(default)]
    pub data_dir: Option<String>,
}

fn invalid(path: &Path, e: impl std::fmt::Display) -> StackError {
    let hint = if path.file_name().is_some_and(|n| n == "spec.json") {
        "Stack cannot tell what this checkout's supervisor was asked to run. Deleting the file tells a supervisor still running to stop every service of the checkout and exit (then `stack down` confirms they are gone, and `stack up` starts them again)"
    } else {
        "Stack cannot tell what this checkout's supervisor runs. Check that nothing of the checkout still runs (`stack ps`), stop what does yourself, then delete the file"
    };
    StackError::new("state_invalid", format!("{}: {e}", path.display())).hint(hint)
}

/// A record whose `schema_version` is above [`SCHEMA_VERSION`]: written by a newer Stack, its
/// meaning unknown, so neither read as nothing nor replaced.
fn unsupported(path: &Path, version: u64) -> StackError {
    StackError::new(
        "state_invalid",
        format!("{}: written by a newer Stack (schema_version {version}; this Stack reads {SCHEMA_VERSION} and unversioned records)", path.display()),
    )
    .hint("use the Stack release that wrote it, or a newer one, for this checkout: this one stops, starts, writes and removes nothing on the strength of a record it cannot read")
    .with_detail(serde_json::json!({ "record": path, "schema_version": version, "supported": SCHEMA_VERSION }))
}

/// Whether this Stack reads a record of `value`'s `schema_version`: none (written before it
/// existed) or one up to [`SCHEMA_VERSION`].
fn check_schema(path: &Path, value: &serde_json::Value) -> Result<()> {
    check_schema_upto(path, value, SCHEMA_VERSION)
}

/// [`check_schema`] for a reader of versions up to `highest`: this Stack's is
/// [`SCHEMA_VERSION`], an older release's lower.
fn check_schema_upto(path: &Path, value: &serde_json::Value, highest: u64) -> Result<()> {
    let Some(version) = value.get("schema_version") else { return Ok(()) };
    match version.as_u64() {
        Some(n) if (1..=highest).contains(&n) => Ok(()),
        Some(n) if n > highest => Err(unsupported(path, n)),
        _ => Err(invalid(path, format!("schema_version must be a positive integer, not {version}"))),
    }
}

/// A record read from `path`, checked for its schema before anything else is made of it.
fn parse_record<T: serde::de::DeserializeOwned>(path: &Path, bytes: &[u8]) -> Result<T> {
    let value: serde_json::Value = serde_json::from_slice(bytes).map_err(|e| invalid(path, e))?;
    if !value.is_object() {
        return Err(invalid(path, "not a JSON object"));
    }
    check_schema(path, &value)?;
    serde_json::from_value(value).map_err(|e| invalid(path, e))
}

/// `record` as written: its fields after its `schema_version` ([`Versioned`]).
fn record_bytes<T: Serialize + Versioned>(record: &T) -> Vec<u8> {
    let mut map = serde_json::Map::new();
    map.insert("schema_version".into(), record.schema_version().into());
    if let serde_json::Value::Object(fields) = serde_json::to_value(record).expect("record serializes") {
        map.extend(fields.into_iter().filter(|(k, _)| k != "schema_version"));
    }
    serde_json::to_vec_pretty(&serde_json::Value::Object(map)).expect("record serializes")
}

const SYMLINK: &str = "a symbolic link, which Stack does not follow";

/// What a file of `kind` is, for an error saying a record path holds one instead of a file.
fn kind_name(kind: fs::FileType) -> &'static str {
    use std::os::unix::fs::FileTypeExt;
    match kind {
        k if k.is_dir() => "a directory",
        k if k.is_symlink() => SYMLINK,
        k if k.is_fifo() => "a FIFO",
        k if k.is_socket() => "a socket",
        k if k.is_block_device() || k.is_char_device() => "a device",
        _ => "a file of another kind",
    }
}

/// The error for a record path holding `kind` instead of a regular file: `InvalidData`, which
/// only this gives (reading bytes never does), so a caller can tell it from a failed read.
fn not_a_file(kind: &str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, format!("not a regular file: {kind}"))
}

/// The regular file at `path`, open for reading, with what its descriptor names; `None` when
/// nothing is there. Anything else there (a symbolic link, never followed; a directory, a FIFO,
/// a socket, a device) is a [`not_a_file`] error, found without blocking and before a byte is
/// read: the path is looked at first, so what is not a file is normally not even opened, then
/// opened non-blocking, without following a link or taking a terminal, and what the descriptor
/// names is checked again (the path may have been replaced between the look and the open).
/// Only the last component is not followed: the directories above it are Stack's own.
fn open_regular(path: &Path) -> std::io::Result<Option<(fs::File, fs::Metadata)>> {
    use std::os::unix::fs::OpenOptionsExt;
    let absent = |e: &std::io::Error| e.kind() == std::io::ErrorKind::NotFound;
    match fs::symlink_metadata(path) {
        Ok(meta) if !meta.file_type().is_file() => return Err(not_a_file(kind_name(meta.file_type()))),
        Ok(_) => {}
        Err(e) if absent(&e) => return Ok(None),
        Err(e) => return Err(e),
    }
    let file = match fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_NOCTTY | libc::O_CLOEXEC).open(path) {
        Ok(file) => file,
        Err(e) if absent(&e) => return Ok(None),
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => return Err(not_a_file(SYMLINK)),
        Err(e) => return Err(e),
    };
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(not_a_file(kind_name(meta.file_type())));
    }
    Ok(Some((file, meta)))
}

/// The bytes of the regular file at `path` (see [`open_regular`]); `None` when nothing is there.
fn read_regular(path: &Path) -> std::io::Result<Option<Vec<u8>>> {
    let Some((mut file, _)) = open_regular(path)? else { return Ok(None) };
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(Some(bytes))
}

/// A record's error for a failure to read `path`: one that is not a regular file is a record
/// that cannot be read ([`invalid`]); any other failure (no permission, an I/O error) is `io`.
fn read_failed(path: &Path, e: std::io::Error) -> StackError {
    if e.kind() == std::io::ErrorKind::InvalidData {
        invalid(path, e)
    } else {
        io_error(path.display(), e)
    }
}

/// The record at `path`: `None` when nothing is there; an error for anything there that is not
/// a regular file holding a record this Stack reads (see [`open_regular`] and [`parse_record`]).
fn read_record<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match read_regular(path).map_err(|e| read_failed(path, e))? {
        Some(bytes) => parse_record(path, &bytes).map(Some),
        None => Ok(None),
    }
}

/// `spec.json`: `None` when there is none; an error when one exists that cannot be read.
pub fn read_spec(dir: &Path) -> Result<Option<Spec>> {
    read_record(&spec_path(dir))
}

/// `state.json`: `None` when there is none; an error when one exists that cannot be read.
pub fn read_state(dir: &Path) -> Result<Option<State>> {
    read_record(&state_path(dir))
}

/// Both records, when they exist, can be read: before anything is stopped or started on what
/// the listing ([`daemons`], which takes an unreadable record for nothing) says.
pub fn readable(dir: &Path) -> Result<()> {
    read_spec(dir)?;
    read_state(dir)?;
    Ok(())
}

/// `state.json` for listing only: one that cannot be read lists as nothing.
pub fn state_lossy(dir: &Path) -> State {
    read_state(dir).ok().flatten().unwrap_or_default()
}

/// Whether the supervisor `state` names still runs.
pub fn alive(state: &State) -> bool {
    state.supervisor.as_ref().is_some_and(Proc::alive)
}

/// Replace `path` with `bytes` in one rename. Not synced: a crash loses at most the last write
/// of a file that describes processes, which a crash ends anyway.
fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    stage(path, bytes)?.persist(path).map_err(|e| e.error)?;
    Ok(())
}

/// A temporary file beside `path` holding all of `bytes`, readable by its owner only (the mode
/// set on the file itself, never on `path` after it is published), ready to rename over it.
fn stage(path: &Path, bytes: &[u8]) -> std::io::Result<tempfile::NamedTempFile> {
    use std::os::unix::fs::PermissionsExt;
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    tmp.write_all(bytes)?;
    tmp.as_file().set_permissions(fs::Permissions::from_mode(0o600))?;
    Ok(tmp)
}

/// What the supervisor in `dir` reports for each service, with a status for every service of
/// `configured` (name and port) it has no record of (`available`). A process that is gone is
/// reported without its pid; one that runs while no supervisor does is `orphaned`. Only files
/// are read, and each pid's start time.
pub fn daemons(dir: &Path, configured: &[(String, u16, Option<PathBuf>)]) -> Vec<DaemonStatus> {
    let state = state_lossy(dir);
    let supervised = alive(&state);
    let mut out: Vec<DaemonStatus> = state
        .services
        .iter()
        .map(|(name, i)| {
            let live = i.live();
            let status = match (&live, i.status.as_str()) {
                (Some(_), _) if !supervised => "orphaned".to_string(),
                (Some(_), s) => s.to_string(),
                (None, "stopping" | "stopped") => "stopped".to_string(),
                (None, _) if !supervised && i.status != "failed" => "stopped".to_string(),
                (None, "starting" | "running") => "failed".to_string(),
                (None, s) => s.to_string(),
            };
            DaemonStatus {
                id: None,
                name: name.clone(),
                status,
                pid: live.map(|p| p.pid),
                port: Some(i.port),
                data_dir: i.data_dir.as_ref().map(|d| d.to_string_lossy().into_owned()),
            }
        })
        .collect();
    for (name, port, data_dir) in configured {
        if !out.iter().any(|d| d.name == *name) {
            out.push(DaemonStatus {
                id: None,
                name: name.clone(),
                status: "available".into(),
                pid: None,
                port: Some(*port),
                data_dir: data_dir.as_ref().map(|d| d.to_string_lossy().into_owned()),
            });
        } else if let Some(d) = out.iter_mut().find(|d| d.name == *name && d.data_dir.is_none()) {
            d.data_dir = data_dir.as_ref().map(|d| d.to_string_lossy().into_owned());
        }
    }
    out
}

// ---- commands ------------------------------------------------------------------------------

fn failed(code: &'static str, message: String, dir: &Path) -> StackError {
    let log = read_regular(&dir.join("supervisor.log")).ok().flatten().map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
    let tail: Vec<&str> = log.lines().rev().take(10).collect::<Vec<_>>().into_iter().rev().collect();
    let mut e = StackError::new(code, message).hint("retry; `stack down` stops whatever the supervisor started");
    if !tail.is_empty() {
        e = e.with_detail(serde_json::json!({ "supervisor_log": tail.join("\n") }));
    }
    e
}

/// `stop_unconfirmed` for what recovery could not show stopped: nothing new is started while it
/// may run.
fn unconfirmed(left: Vec<serde_json::Value>) -> StackError {
    StackError::new("stop_unconfirmed", "processes a stopped supervisor left could not be confirmed stopped, so nothing new was started")
        .hint("Stack signals only processes it can show are this checkout's (its token, started after the service, in this boot); stop the listed pids yourself if they are, then retry")
        .details(left)
}

/// Send `signal` to the supervisor `state` names, when it still runs. Whether it was sent.
fn signal_supervisor(state: &State, signal: i32) -> bool {
    let Some(p) = state.supervisor.as_ref().filter(|p| p.alive()) else { return false };
    // SAFETY: kill only sends a signal, to the process just confirmed to be the supervisor (a
    // pid observed again right before; see `crate::stopping` on the gap this leaves).
    unsafe { libc::kill(p.pid as libc::pid_t, signal) == 0 }
}

/// Most bytes `supervisor.log` keeps; past this it is cut to its last [`SUPERVISOR_LOG_KEEP`].
const SUPERVISOR_LOG_MAX: u64 = 1024 * 1024;
const SUPERVISOR_LOG_KEEP: u64 = 256 * 1024;

/// Cut `path` to its last [`SUPERVISOR_LOG_KEEP`] bytes, from a line boundary, once it is past
/// [`SUPERVISOR_LOG_MAX`].
fn cap_log(path: &Path) {
    let Ok(meta) = fs::metadata(path) else { return };
    if meta.len() <= SUPERVISOR_LOG_MAX {
        return;
    }
    let Ok(mut f) = fs::File::open(path) else { return };
    let mut tail = Vec::new();
    if f.seek(std::io::SeekFrom::Start(meta.len() - SUPERVISOR_LOG_KEEP)).is_err() || f.read_to_end(&mut tail).is_err() {
        return;
    }
    let start = tail.iter().position(|b| *b == b'\n').map_or(0, |i| i + 1);
    let _ = write_atomic(path, &tail[start..]);
}

/// [`cap_log`] for the running supervisor's own `supervisor.log`, which is its stderr (opened
/// for appending, so what it writes after the cut goes after the kept tail): checked every pass,
/// a `fstat` only, so a supervisor that runs for long cannot grow it without bound.
fn cap_own_log(dir: &Path) {
    use std::os::unix::fs::MetadataExt;
    let path = dir.join("supervisor.log");
    // SAFETY: fstat writes into the zeroed struct.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(2, &mut st) } != 0 || st.st_size as u64 <= SUPERVISOR_LOG_MAX {
        return;
    }
    // Only when stderr is that file (not when started some other way).
    let Ok(meta) = fs::metadata(&path) else { return };
    #[allow(clippy::unnecessary_cast)]
    if meta.ino() != st.st_ino as u64 || meta.dev() != st.st_dev as u64 {
        return;
    }
    let Ok(mut f) = fs::File::open(&path) else { return };
    let mut tail = Vec::new();
    if f.seek(std::io::SeekFrom::Start((st.st_size as u64).saturating_sub(SUPERVISOR_LOG_KEEP))).is_err() || f.read_to_end(&mut tail).is_err() {
        return;
    }
    let start = tail.iter().position(|b| *b == b'\n').map_or(0, |i| i + 1);
    let tail = &tail[start..];
    // SAFETY: ftruncate and write on this process's own stderr, with a buffer it owns.
    unsafe {
        if libc::ftruncate(2, 0) == 0 {
            let _ = libc::write(2, tail.as_ptr().cast(), tail.len());
        }
    }
}

/// Start a supervisor for `dir`, detached in a session of its own. Returns once it is forked
/// (the process started here forks it and exits at once, so nothing is left to reap).
fn spawn(dir: &Path) -> Result<()> {
    use std::os::unix::process::CommandExt;
    let exe = std::env::current_exe().map_err(|e| StackError::new("start_failed", format!("cannot find the stack executable: {e}")))?;
    fs::create_dir_all(dir.join("logs")).map_err(|e| io_error(dir.display(), e))?;
    let log_path = dir.join("supervisor.log");
    cap_log(&log_path);
    let log = fs::OpenOptions::new().create(true).append(true).open(&log_path).map_err(|e| io_error(dir.display(), e))?;
    let mut command = std::process::Command::new(exe);
    command
        .arg(SUPERVISE)
        .arg(dir)
        .env_clear()
        .envs(store_root().map(|root| (STORE_VAR, root)))
        .current_dir("/")
        .stdin(std::process::Stdio::null())
        .stdout(log.try_clone().map_err(|e| io_error(dir.display(), e))?)
        .stderr(log);
    // SAFETY: setsid is async-signal-safe, as pre_exec requires.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let status = command
        .status()
        .map_err(|e| StackError::new("start_failed", format!("cannot start the service supervisor: {e}")))?;
    if !status.success() {
        return Err(failed("start_failed", format!("the service supervisor did not start ({status})"), dir));
    }
    Ok(())
}

/// Write `spec.json` with `change` applied, have the supervisor apply it (starting one when none
/// runs, after stopping what a dead one left running), and return its state once it did.
///
/// The revision written is above both the spec's and the last one the state acknowledges, so
/// an acknowledgment can only come from a supervisor that read this request. A spec or state
/// that exists but cannot be read is an error, never a fresh start.
pub fn apply(dir: &Path, change: impl FnOnce(&mut Spec)) -> Result<State> {
    let mut spec = read_spec(dir)?.unwrap_or_default();
    let state = read_state(dir)?.unwrap_or_default();
    change(&mut spec);
    spec.revision = spec.revision.max(state.applied) + 1;
    let bytes = record_bytes(&spec);
    write_atomic(&spec_path(dir), &bytes).map_err(|e| io_error(spec_path(dir).display(), e))?;
    let mut spawned_at = None;
    if !signal_supervisor(&state, libc::SIGHUP) {
        let left = recover(dir, &state, spec.token.as_deref());
        if !left.is_empty() {
            return Err(unconfirmed(left));
        }
        if spec.shutdown {
            // Nothing to start: record that the dead supervisor's services are gone.
            let done = State { supervisor: None, applied: spec.revision, services: settled(&state.services), project: spec.project.clone(), token: spec.token.clone() };
            replace_state(dir, &done)?;
            return Ok(done);
        }
        spawn(dir)?;
        spawned_at = Some(Instant::now());
    }
    let deadline = Instant::now() + crate::process::bounded(APPLY_TIMEOUT);
    let mut respawned = false;
    let mut pause = Duration::from_millis(1);
    loop {
        seam("apply_poll");
        // A state that exists but cannot be read (damaged, a newer Stack's, not a file) says
        // nothing of what runs: never a dead supervisor to replace, nor one to settle.
        let now = read_state(dir)?.unwrap_or_default();
        if now.applied >= spec.revision && (alive(&now) || spec.shutdown) {
            return Ok(now);
        }
        // A supervisor exiting as the change was written never sees it: start another once.
        if !alive(&now) && !respawned && spawned_at.is_none_or(|at| at.elapsed() > Duration::from_millis(500)) {
            if now.applied >= spec.revision {
                return Ok(now);
            }
            let left = recover(dir, &now, spec.token.as_deref());
            if !left.is_empty() {
                return Err(unconfirmed(left));
            }
            if spec.shutdown {
                let done = State { supervisor: None, applied: spec.revision, services: settled(&now.services), project: spec.project.clone(), token: spec.token.clone() };
                replace_state(dir, &done)?;
                return Ok(done);
            }
            respawned = true;
            spawn(dir)?;
            spawned_at = Some(Instant::now());
        }
        if crate::process::expired() {
            return Err(StackError::new("timed_out", "the deadline passed while the service supervisor applied a change"));
        }
        if Instant::now() >= deadline {
            return Err(failed("start_failed", format!("the service supervisor in {} did not answer within {}s", dir.display(), APPLY_TIMEOUT.as_secs()), dir));
        }
        std::thread::sleep(pause);
        pause = (pause * 2).min(Duration::from_millis(10));
    }
}

/// Every instance recorded as stopped (what remains after everything was stopped).
fn settled(services: &IndexMap<String, Instance>) -> IndexMap<String, Instance> {
    services
        .iter()
        .map(|(n, i)| {
            let mut i = i.clone();
            if i.live().is_none() {
                i.process = None;
                i.group = None;
                if i.status != "failed" {
                    i.status = "stopped".into();
                }
            }
            (n.clone(), i)
        })
        .collect()
}

/// Never creates `dir`: a supervisor whose directory was removed must not bring it back (with
/// every parent the removal took) by writing its last record.
fn write_state(dir: &Path, state: &State) -> std::io::Result<()> {
    let bytes = record_bytes(state);
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(&bytes)?;
    tmp.persist(state_path(dir)).map_err(|e| e.error)?;
    Ok(())
}

/// [`write_state`] by a command, over the record it read: staged completely first, then the
/// record about to be replaced read again, and replaced only when it is still one this Stack
/// can read (or gone). One that became unreadable meanwhile (damaged, a newer Stack's) is kept.
fn replace_state(dir: &Path, state: &State) -> Result<()> {
    let path = state_path(dir);
    let bytes = record_bytes(state);
    let mut tmp = tempfile::NamedTempFile::new_in(dir).map_err(|e| io_error(path.display(), e))?;
    tmp.write_all(&bytes).map_err(|e| io_error(path.display(), e))?;
    seam("state_replace");
    read_state(dir)?;
    tmp.persist(&path).map_err(|e| io_error(path.display(), e.error))?;
    Ok(())
}


/// Make `specs` the services' definitions and run `names` (others keep running, or not, as they
/// were). Returns once the supervisor spawned them.
pub fn start(dir: &Path, project: &Path, specs: &IndexMap<String, ServiceSpec>, names: &[String]) -> Result<State> {
    apply(dir, |spec| {
        spec.shutdown = false;
        spec.project = Some(project.to_path_buf());
        // Started for the checkout at `project`, which adopts the record (see
        // [`crate::checkout::Recorded`]).
        spec.project_at = crate::checkout::Recorded::adopted(project, &spec.project_at);
        spec.token = specs.values().find_map(|s| s.env.get(crate::checkout::TOKEN_VAR).cloned()).or(spec.token.take());
        let previous = std::mem::take(&mut spec.services);
        for (name, def) in specs {
            let mut def = def.clone();
            let before = previous.get(name);
            def.want = names.contains(name) || before.is_some_and(|p| p.want);
            def.start_seq = before.map_or(0, |p| p.start_seq) + u64::from(names.contains(name));
            spec.services.insert(name.clone(), def);
        }
    })
}

/// Stop `names` and wait until their processes are gone (`stop_unconfirmed` otherwise).
pub fn stop(dir: &Path, names: &[String]) -> Result<()> {
    if read_spec(dir)?.is_none() && read_state(dir)?.is_none() {
        return Ok(());
    }
    apply(dir, |spec| {
        for name in names {
            if let Some(s) = spec.services.get_mut(name) {
                s.want = false;
            }
        }
    })?;
    wait_gone(dir, Some(names))
}

/// The services `spec` ever asked to run (wanted now, or started at some point): what a
/// `state.json` must give an account of (see [`accounts_for`]).
pub fn asked_to_run(spec: &Spec) -> Vec<String> {
    spec.services.iter().filter(|(_, s)| s.want || s.start_seq > 0).map(|(n, _)| n.clone()).collect()
}

/// Whether `state` is affirmative evidence of what became of every service in `asked` (see
/// [`asked_to_run`]) under `spec`: it acknowledged a request (`applied` at least 1) and none
/// the spec never made (`applied` at most its revision), it records each of those services,
/// and every process it names (the supervisor's and each service's) carries the boot it ran
/// in. A `state.json` that only parses (`{}`, every field defaulted) is not evidence. Why not,
/// when it is not.
pub fn accounts_for(spec: &Spec, state: &State, asked: &[String]) -> std::result::Result<(), String> {
    if state.applied == 0 {
        return Err("its state.json records no request the supervisor acted on".into());
    }
    if state.applied > spec.revision {
        return Err(format!("its state.json acknowledges request {} of a spec that made {}", state.applied, spec.revision));
    }
    let missing: Vec<&str> = asked.iter().filter(|n| !state.services.contains_key(*n)).map(String::as_str).collect();
    if !missing.is_empty() {
        return Err(format!("its state.json records nothing of {}", missing.join(", ")));
    }
    let processes = state.supervisor.iter().chain(state.services.values().filter_map(|i| i.process.as_ref()));
    if processes.into_iter().any(|p| p.boot.is_none()) {
        return Err("its state.json names a process without the boot it ran in".into());
    }
    Ok(())
}

/// The checkout a recovering `down` expects a supervisor record to be of, and the services that
/// record must account for (see [`accounts_for`]).
#[derive(Debug, Clone)]
pub struct Expected<'a> {
    pub project: &'a Path,
    pub token: &'a str,
    pub asked: &'a [String],
}

/// [`shutdown`] for a checkout whose own session record is lost (`stack down` recovering it):
/// only on the evidence of [`accounts_for`] in a record of exactly the `expected` checkout (its
/// `spec.json` naming that path and token), before the shutdown is written, when it is written,
/// and on every look while waiting; strays are looked for by the expected token, never by one
/// read back. A `spec.json` or `state.json` that goes missing, cannot be read, names another
/// checkout or stops being that evidence is `state_invalid`: an empty list of live processes
/// then proves nothing.
pub fn shutdown_accounted(dir: &Path, expected: &Expected) -> Result<()> {
    // Neither a check and the write after it nor a check and the signal after it can be made
    // atomic against a program that replaces files in Stack's own state directory. What this
    // does instead: every state it acts on identifies itself (its own `project` and `token`)
    // in the same read that is acted on; every write is staged completely, mode included, in a
    // temporary file, and only then is the file it replaces read again (the spec must still be
    // the very file checked, the state must name this checkout), with nothing but the rename
    // after that check; nothing is chmod'ed by name after publishing; and nothing is ever
    // signalled or written on the strength of a state that does not name this checkout. The
    // window left is exactly the instant between that check and the rename.
    seam("evidence");
    evidence(dir, expected)?;
    let (mut spec, checked) = read_spec_identified(dir)?;
    ours(dir, &spec, expected).map_err(|why| not_evidence(dir, why))?;
    seam("after_spec_check");
    // The state the shutdown and the signal are decided from, read once and checked.
    let state = identified_state(dir, expected)?;
    accounts_for(&spec, &state, expected.asked).map_err(|why| not_evidence(dir, why))?;
    spec.shutdown = true;
    spec.services.values_mut().for_each(|s| s.want = false);
    spec.revision = spec.revision.max(state.applied) + 1;
    // Staged completely first (mode included); then the spec about to be replaced is read
    // again, and must be the same file and still this checkout's; then only the rename.
    let path = spec_path(dir);
    let bytes = record_bytes(&spec);
    let staged = stage(&path, &bytes).map_err(|e| io_error(path.display(), e))?;
    seam("spec_staged");
    let (again, now) = read_spec_identified(dir)?;
    if now != checked {
        return Err(not_evidence(dir, "its spec.json was replaced".into()));
    }
    ours(dir, &again, expected).map_err(|why| not_evidence(dir, why))?;
    staged.persist(&path).map_err(|e| io_error(path.display(), e.error))?;
    // The pid signalled is the one the checked state names.
    if !signal_supervisor(&state, libc::SIGHUP) {
        settle_dead(dir, expected, &state, spec.revision)?;
    } else {
        let deadline = Instant::now() + crate::process::bounded(APPLY_TIMEOUT);
        let mut pause = Duration::from_millis(1);
        loop {
            seam("ack_poll");
            let now = identified_state(dir, expected)?;
            if now.applied >= spec.revision {
                break;
            }
            if !alive(&now) {
                settle_dead(dir, expected, &now, spec.revision)?;
                break;
            }
            if crate::process::expired() {
                return Err(StackError::new("timed_out", "the deadline passed while the service supervisor applied a change"));
            }
            if Instant::now() >= deadline {
                return Err(failed("stop_unconfirmed", format!("the service supervisor in {} did not answer within {}s", dir.display(), APPLY_TIMEOUT.as_secs()), dir));
            }
            std::thread::sleep(pause);
            pause = (pause * 2).min(Duration::from_millis(10));
        }
    }
    wait_gone_with(dir, None, Some(expected))
}

/// For a recovering shutdown whose supervisor is dead (`state`, read and identified): stop what
/// it left by the expected token, then record its services gone at `revision`, after reading
/// the state about to be replaced again and finding it still this checkout's.
fn settle_dead(dir: &Path, expected: &Expected, state: &State, revision: u64) -> Result<()> {
    let left = recover(dir, state, Some(expected.token));
    if !left.is_empty() {
        return Err(unconfirmed(left));
    }
    let done = State { supervisor: None, applied: revision, services: settled(&state.services), ..state.clone() };
    publish_state_checked(dir, expected, &done)
}

/// Write `state` in a recovering shutdown: staged completely (mode included), then the state
/// about to be replaced read again and required to name this checkout, then only the rename.
fn publish_state_checked(dir: &Path, expected: &Expected, state: &State) -> Result<()> {
    let path = state_path(dir);
    let bytes = record_bytes(state);
    let staged = stage(&path, &bytes).map_err(|e| io_error(path.display(), e))?;
    seam("state_staged");
    identified_state(dir, expected)?;
    staged.persist(&path).map_err(|e| io_error(path.display(), e.error))?;
    Ok(())
}

/// `spec.json` and the device and inode of the file it was read from.
fn read_spec_identified(dir: &Path) -> Result<(Spec, (u64, u64))> {
    use std::os::unix::fs::MetadataExt;
    let path = spec_path(dir);
    let gone = || not_evidence(dir, "its spec.json is gone".into());
    let (mut file, meta) = open_regular(&path).map_err(|e| read_failed(&path, e))?.ok_or_else(gone)?;
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut file, &mut bytes).map_err(|e| io_error(path.display(), e))?;
    let spec = parse_record(&path, &bytes)?;
    Ok((spec, (meta.dev(), meta.ino())))
}

/// `state.json`, only when it names the `expected` checkout itself.
fn identified_state(dir: &Path, expected: &Expected) -> Result<State> {
    let state = read_state(dir)?.ok_or_else(|| not_evidence(dir, "its state.json is gone".into()))?;
    if state.project.as_deref() != Some(expected.project) || state.token.as_deref() != Some(expected.token) {
        return Err(not_evidence(dir, format!("its state.json in {} does not name this checkout", dir.display())));
    }
    Ok(state)
}

/// What a recovering shutdown checks at each named point; a test can act there.
fn seam(_at: &'static str) {
    #[cfg(test)]
    tests::at_evidence_seam(_at);
}

fn not_evidence(dir: &Path, why: String) -> StackError {
    StackError::new("state_invalid", format!("the supervisor record in {} is not evidence of what runs: {why}", dir.display()))
        .hint("nothing was stopped on its word and every record was kept: check what may still run for this checkout and stop it yourself")
}

/// Whether `spec` is of the `expected` checkout: its path and its token.
fn ours(dir: &Path, spec: &Spec, expected: &Expected) -> std::result::Result<(), String> {
    if spec.project.as_deref() != Some(expected.project) || spec.token.as_deref() != Some(expected.token) {
        return Err(format!("its spec.json in {} is not this checkout's", dir.display()));
    }
    Ok(())
}

/// The state `dir` records, when it is [`accounts_for`] evidence in a record of the `expected`
/// checkout; `state_invalid` otherwise.
fn evidence(dir: &Path, expected: &Expected) -> Result<State> {
    let lost = |why: String| not_evidence(dir, why);
    let spec = read_spec(dir)?.ok_or_else(|| lost("its spec.json is gone".into()))?;
    ours(dir, &spec, expected).map_err(lost)?;
    let state = read_state(dir)?.ok_or_else(|| lost("its state.json is gone".into()))?;
    accounts_for(&spec, &state, expected.asked).map_err(lost)?;
    if state.project.as_deref() != Some(expected.project) || state.token.as_deref() != Some(expected.token) {
        return Err(lost(format!("its state.json in {} does not name this checkout", dir.display())));
    }
    Ok(state)
}

/// Stop every service and the supervisor, and wait until all of them are gone.
pub fn shutdown(dir: &Path) -> Result<()> {
    if read_spec(dir)?.is_none() && read_state(dir)?.is_none() {
        return Ok(());
    }
    apply(dir, |spec| {
        spec.shutdown = true;
        spec.services.values_mut().for_each(|s| s.want = false);
    })?;
    wait_gone(dir, None)
}

/// Wait until the named services' processes (every one's, and the supervisor, with `None`)
/// are gone. What a supervisor that died meanwhile left is stopped here.
fn wait_gone(dir: &Path, names: Option<&[String]>) -> Result<()> {
    wait_gone_with(dir, names, None)
}

/// [`wait_gone`]; with `accounted`, each look at the state must be evidence of the expected
/// checkout (see [`shutdown_accounted`]).
fn wait_gone_with(dir: &Path, names: Option<&[String]>, accounted: Option<&Expected>) -> Result<()> {
    let deadline = Instant::now() + crate::process::bounded(STOP_WAIT);
    let mut pause = Duration::from_millis(2);
    loop {
        seam("wait_poll");
        // One that cannot be read is no evidence that anything stopped.
        let state = match accounted {
            Some(expected) => evidence(dir, expected)?,
            None => read_state(dir)?.unwrap_or_default(),
        };
        let left: Vec<serde_json::Value> = state
            .services
            .iter()
            .filter(|(n, _)| names.is_none_or(|names| names.contains(n)))
            .filter_map(|(n, i)| i.live().map(|p| serde_json::json!({ "service": n, "pid": p.pid })))
            .collect();
        let supervisor = names.is_none() && alive(&state);
        if left.is_empty() && !supervisor {
            return Ok(());
        }
        if !alive(&state) {
            // Recovering: the expected token, never what the spec says now.
            let token = match accounted {
                Some(expected) => Some(expected.token.to_string()),
                None => read_spec(dir)?.and_then(|s| s.token),
            };
            let survivors = recover(dir, &state, token.as_deref());
            if !survivors.is_empty() {
                return Err(unconfirmed(survivors));
            }
            if names.is_none() {
                let settled_state = State { supervisor: None, applied: state.applied, services: settled(&state.services), ..state.clone() };
                match accounted {
                    Some(expected) => publish_state_checked(dir, expected, &settled_state)?,
                    None => replace_state(dir, &settled_state)?,
                }
            }
            return Ok(());
        }
        if Instant::now() >= deadline {
            let mut details = left;
            if supervisor {
                details.push(serde_json::json!({ "supervisor": state.supervisor.as_ref().map(|p| p.pid) }));
            }
            return Err(StackError::new("stop_unconfirmed", "services did not stop")
                .hint("retry `stack down`; stopping is safe to repeat")
                .details(details));
        }
        std::thread::sleep(pause);
        pause = (pause * 2).min(Duration::from_millis(20));
    }
}

/// Remove the supervisor directory `dir` (its spec, state and the services' logs) once nothing
/// it recorded runs. Whether it was removed (or was not there).
pub fn forget(dir: &Path) -> bool {
    // A record that cannot be read (damaged, or of a newer Stack) is no evidence nothing runs.
    let Ok(state) = read_state(dir).map(Option::unwrap_or_default) else { return false };
    if read_spec(dir).is_err() || alive(&state) || !unresolved(dir).is_empty() {
        return false;
    }
    match fs::remove_dir_all(dir) {
        Ok(()) => true,
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
    }
}

/// Supervisor directories in the Stack state `state` whose checkout is shown to be gone (see
/// [`crate::checkout::presence`]), with that checkout's path and where it was recorded.
pub fn orphaned_dirs(state: &Path) -> Vec<(PathBuf, PathBuf, crate::checkout::Recorded)> {
    let Ok(entries) = fs::read_dir(state.join("supervisors")) else { return Vec::new() };
    entries
        .flatten()
        .filter_map(|e| {
            let spec = read_spec(&e.path()).ok()??;
            let project = spec.project?;
            crate::checkout::gone(&project, &spec.project_at).then(|| (e.path(), project, spec.project_at))
        })
        .collect()
}

// ---- recovery ------------------------------------------------------------------------------

/// How long before a service's recorded start one of its processes may appear to have started:
/// Linux reports start times from a boot time in whole seconds.
const START_SLACK_MS: u64 = 2000;

/// Whether `p`, observed, is a process of this checkout started for a service recorded as
/// started at `started_at_ms`: it carries the checkout's token (read between two observations
/// of it) and started no earlier than that, and is no command Stack started (a service may run
/// `stack exec`, whose processes inherit the token; see [`crate::commands::Exempt`]).
fn owned(p: &procinfo::Process, token: Option<&str>, started_at_ms: u64, exempt: &crate::commands::Exempt) -> bool {
    let Some(token) = token else { return false };
    procinfo::environ_has(p.pid, crate::checkout::TOKEN_VAR, token) == Some(true)
        && !exempt.covers(p)
        && p.current().is_some()
        && p.started_unix_ms().is_some_and(|ms| ms + START_SLACK_MS >= started_at_ms)
}

/// What a supervisor that is no longer running left, from its `state`: each service whose
/// recorded leader still runs (by pid, start time and boot), to be stopped with the group it
/// still leads; every process of a recorded group whose leader is gone, and every process
/// carrying the checkout's token outside those groups, that is shown to be the checkout's
/// (see [`owned`]); and, not to be signalled, what is in a recorded group but cannot be shown
/// to be the checkout's.
///
/// A record from another boot names nothing. A leader pid in use by a process with another
/// start time means the recorded group has no member left (a pid is not handed out while a
/// group of that number has members). A descendant that left its group and dropped the token
/// is not found.
fn scan(state: &State, token: Option<&str>, exempt: &crate::commands::Exempt) -> (Vec<crate::stopping::Stray>, Vec<procinfo::Process>, Vec<serde_json::Value>) {
    let (mut strays, mut others, mut unverified) = (Vec::new(), Vec::<procinfo::Process>::new(), Vec::new());
    let mut earliest: Option<u64> = None;
    let mut any = false;
    for (name, i) in &state.services {
        let Some(record) = i.process.as_ref().filter(|r| r.this_boot()) else { continue };
        any = true;
        earliest = Some(earliest.map_or(i.started_at_ms, |e| e.min(i.started_at_ms)));
        let group = i.group.unwrap_or(record.pid);
        match procinfo::process(record.pid) {
            Some(leader) if leader.started == record.started => {
                // A group with a command in it (see `owned`) is not signalled as a group: its
                // leader is, and what stays is looked at member by member once it is gone.
                let leads = leader.group == group && group == leader.pid && !procinfo::in_group(group).iter().any(|m| exempt.covers(m));
                strays.push(crate::stopping::Stray {
                    service: name.clone(),
                    port: None,
                    chain: vec![leader],
                    group: leads.then_some(group),
                    members: Vec::new(),
                    unproven: Vec::new(),
                    signal: i.stop_signal,
                });
            }
            Some(_) => {}
            None => {
                for member in procinfo::in_group(group) {
                    if owned(&member, token, i.started_at_ms, exempt) {
                        others.push(member);
                    } else {
                        unverified.push(serde_json::json!({
                            "service": name,
                            "pid": member.pid,
                            "reason": "in the service's recorded process group, but not shown to be this checkout's (no token for it, or started before the service); not signalled",
                        }));
                    }
                }
            }
        }
    }
    // Beyond the recorded groups only while it is known what is a command.
    if let (true, Some(token), None) = (any, token, &exempt.blind) {
        let covered = |p: &procinfo::Process, strays: &[crate::stopping::Stray], others: &[procinfo::Process]| {
            strays.iter().any(|s| s.chain.iter().any(|c| c.same(p)) || s.group == Some(p.group)) || others.iter().any(|o| o.same(p))
        };
        for p in procinfo::carrying(crate::checkout::TOKEN_VAR, token) {
            if !covered(&p, &strays, &others) && owned(&p, Some(token), earliest.unwrap_or(0), exempt) {
                others.push(p);
            }
        }
    }
    (strays, others, unverified)
}

/// Stop what a supervisor that is no longer running left (see [`scan`]): each verified leader's
/// group with its service's stop signal, each other verified process by pid, `SIGKILL` after
/// [`STOP_GRACE`], every signal bound to the process observed as `crate::stopping` describes.
/// Returns what is still alive, and what could not be shown to be the checkout's (never
/// signalled): nothing new may start while either remains.
///
/// `dir` is the supervisor's directory, inside the Stack state whose command registries name
/// commands never to signal.
pub fn recover(dir: &Path, state: &State, token: Option<&str>) -> Vec<serde_json::Value> {
    let exempt = exempt_for(dir);
    let earliest = state.services.values().filter(|i| i.process.as_ref().is_some_and(Proc::this_boot)).map(|i| i.started_at_ms).min().unwrap_or(0);
    let rescan = |t: &str| {
        if exempt.blind.is_some() {
            return Vec::new();
        }
        crate::stopping::independent(procinfo::carrying(crate::checkout::TOKEN_VAR, t).into_iter().filter(|p| owned(p, Some(t), earliest, &exempt)).collect())
    };
    let rescan_token = token.map(|t| move || rescan(t));
    let rescan_ref: Option<&dyn Fn() -> Vec<crate::stopping::Found>> = rescan_token.as_ref().map(|r| r as &dyn Fn() -> Vec<crate::stopping::Found>);
    // Once a leader is gone its group is looked at member by member, so a second pass stops
    // what stayed in a group whose leader exited during the first; a third finds nothing new.
    for _ in 0..3 {
        let (strays, others, unverified) = scan(state, token, &exempt);
        if strays.is_empty() && others.is_empty() {
            return unverified;
        }
        let left = crate::stopping::stop(&strays, &others, rescan_ref, STOP_GRACE);
        if !left.is_empty() || !unverified.is_empty() {
            return left.into_iter().chain(unverified).collect();
        }
    }
    let (strays, others, unverified) = scan(state, token, &exempt);
    strays.iter().map(|s| serde_json::json!({ "service": s.service, "pid": s.chain[0].pid })).chain(others.iter().map(|p| serde_json::json!({ "pid": p.pid }))).chain(unverified).collect()
}

/// What may still run of the services the supervisor in `dir` recorded while no supervisor
/// runs it (see [`scan`]), nothing signalled: their verified processes and what cannot be shown
/// to be the checkout's. Empty while the supervisor runs (it accounts for its services) and
/// once nothing recorded remains. Data operations refuse while this is not empty.
pub fn unresolved(dir: &Path) -> Vec<serde_json::Value> {
    // One that cannot be read says nothing of what runs: that is not "nothing".
    let state = match read_state(dir) {
        Ok(state) => state.unwrap_or_default(),
        Err(e) => return vec![serde_json::json!({ "record": state_path(dir), "reason": format!("cannot be read: {}", e.message) })],
    };
    if alive(&state) {
        return Vec::new();
    }
    // Nor one whose spec cannot be read: its token is how the services' processes are found.
    let token = match read_spec(dir) {
        Ok(spec) => spec.and_then(|s| s.token),
        Err(e) => return vec![serde_json::json!({ "record": spec_path(dir), "reason": format!("cannot be read: {}", e.message) })],
    };
    let (strays, others, mut unverified) = scan(&state, token.as_deref(), &exempt_for(dir));
    let mut found: Vec<serde_json::Value> = strays.iter().map(|s| serde_json::json!({ "service": s.service, "pid": s.chain[0].pid })).collect();
    found.extend(others.iter().map(|p| serde_json::json!({ "pid": p.pid })));
    found.append(&mut unverified);
    found
}

// ---- reading logs ----------------------------------------------------------------------------
//
// A log is a sequence of records, each `<unix ms> <line>\n`, written whole by the service's one
// writer (see [`write_log`]), which renames the file to `<service>.log.1` (replacing the one
// before) once it passes [`LOG_ROTATE_BYTES`]. Every file that writer makes begins with a header
// line naming its generation, a number drawn at random when the file is made (see
// [`log_header`]); files an older Stack's writer made have none. A reader names where it got to
// by a cursor ([`LogPos`]): which file (device and inode, its generation, and a check of the
// record before the offset, so a rotation, a recreated file or a recycled inode is told apart
// from more output) and the byte offset after the last whole record it read. Reading from a
// cursor reads only what was written since: the rest of the rotated file if the cursor is in
// it, then the current one, and says what it could not return ([`Gap`]). Only whole records are
// returned: one still being written (no newline yet) is left for the next read, except at the
// end of a rotated file, which no one writes again, where it is returned as it is.

/// What a log file this Stack's writer makes begins with, before the generation (32 lowercase
/// hex digits) and a newline. Every record the writer stores begins with a digit, so no record
/// can be taken for it; readers skip it.
const HEADER_PREFIX: &[u8] = b"# stack log ";
/// The header's length: its prefix, the generation and the newline.
const HEADER_LEN: usize = HEADER_PREFIX.len() + 32 + 1;

/// The header line of a log file of generation `gen`.
pub(crate) fn log_header(gen: u128) -> Vec<u8> {
    format!("# stack log {gen:032x}\n").into_bytes()
}

/// The generation a file beginning with `bytes` names in its header, if it has one.
fn header_generation(bytes: &[u8]) -> Option<u128> {
    let rest = bytes.strip_prefix(HEADER_PREFIX)?;
    let hex = rest.get(..32)?;
    (rest.get(32) == Some(&b'\n') && hex.iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
        .then(|| u128::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok())
        .flatten()
}

/// A new file's generation: 128 random bits, so no two files of a log (nor a file and the one a
/// recycled inode held before) share one, whatever crashes, restarts or clocks did between them.
fn new_generation() -> u128 {
    // `/dev/urandom` on every platform Stack builds for (glibc, musl, macOS), where libc's
    // `getentropy` is not declared for all of them.
    let mut bytes = [0u8; 16];
    if fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut bytes)).is_ok() {
        return u128::from_le_bytes(bytes);
    }
    // No entropy to be had (never seen): what this process has made distinct, hashed.
    static MADE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let seed = format!("{} {nanos} {}", std::process::id(), MADE.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
    u128::from_str_radix(&crate::hash::sha256_hex(seed.as_bytes())[..32], 16).unwrap_or(nanos)
}

/// Bytes of a record, from its start, a position's check covers (with the record's length).
const CHECK_BYTES: u64 = 64;

/// The check of a position after a record of `len` bytes beginning with `start` (at most
/// [`CHECK_BYTES`] of them): FNV-1a over the length and those bytes.
fn digest(len: u64, start: &[u8]) -> u64 {
    len.to_le_bytes().iter().chain(start).fold(0xcbf2_9ce4_8422_2325, |h, b| (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3))
}

/// The check of the position `offset` in `log` (at most its length): [`digest`] of the record
/// that ends there, which begins after the last newline before its last byte (no more than
/// [`LOGS_LIMIT`] back). A log file is only ever appended to, so the check of a position in it
/// never changes; a file that is not the one a cursor was taken in has another record there.
fn check_at(log: &Opened, offset: u64) -> std::io::Result<u64> {
    use std::os::unix::fs::FileExt;
    let floor = offset.saturating_sub(LOGS_LIMIT);
    let mut begin = floor;
    let mut end = offset.saturating_sub(1);
    while end > floor {
        let from = end.saturating_sub(4096).max(floor);
        let mut bytes = vec![0; (end - from) as usize];
        log.file.read_exact_at(&mut bytes, from)?;
        if let Some(i) = bytes.iter().rposition(|b| *b == b'\n') {
            begin = from + i as u64 + 1;
            break;
        }
        end = from;
    }
    let mut start = vec![0; (offset - begin).min(CHECK_BYTES) as usize];
    log.file.read_exact_at(&mut start, begin)?;
    Ok(digest(offset - begin, &start))
}

/// One line of a service's output: when the supervisor read it (Unix ms; 0 for a line that
/// carries no stamp) and the line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub at_ms: u64,
    pub line: String,
}

impl Record {
    fn parse(line: &str) -> Record {
        match line.split_once(' ') {
            Some((ms, rest)) if !ms.is_empty() && ms.bytes().all(|b| b.is_ascii_digit()) => Record { at_ms: ms.parse().unwrap_or(0), line: rest.to_string() },
            _ => Record { at_ms: 0, line: line.to_string() },
        }
    }
}

/// Where a reader of one service's log got to: the file (device, inode, generation) and the
/// offset just past the last whole record read, with a check of that record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogPos {
    pub dev: u64,
    pub ino: u64,
    pub offset: u64,
    /// The file's generation (its header: see [`log_header`]); `None` for a file without one,
    /// which an older Stack's writer made.
    pub gen: Option<u128>,
    /// [`check_at`] the offset when the position was taken; `None` for a cursor an older Stack
    /// gave (`v1`), which names its file by device and inode alone.
    pub check: Option<u64>,
}

/// Output a read from a cursor could not return.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Gap {
    /// The file the cursor is in is now shorter than the cursor (it was truncated): what it held
    /// past the cut is gone, and it is read again from its start. (Stack's writer never
    /// truncates; a file cut by hand and written past the cursor again cannot be told from one
    /// that grew.)
    Truncated,
    /// The file the cursor was in is no longer kept (rotated out, or removed and recreated,
    /// whether or not the new file has its inode), or cannot be shown to be (a cursor an older
    /// Stack gave, or a position in a file without a header whose record there differs): output
    /// between the cursor and the oldest file kept is gone, and that file is read from its start.
    Rotated,
}

/// What a read from a cursor returned.
#[derive(Debug, Default)]
pub struct LogRead {
    pub records: Vec<Record>,
    /// The cursor just past each record, for a caller that keeps only some of them.
    pub ends: Vec<LogPos>,
    /// The cursor after them; `None` when the service has no log yet.
    pub pos: Option<LogPos>,
    pub gap: Option<Gap>,
    /// It stopped at a limit with whole records left: read again from `pos` for them.
    pub more: bool,
}

/// A log file, open, with what it was when opened (from the descriptor, so a rotation after the
/// open changes nothing read).
struct Opened {
    file: fs::File,
    dev: u64,
    ino: u64,
    len: u64,
    /// Its generation, when it begins with a header.
    gen: Option<u128>,
    /// Where its first record begins: after its header, or 0.
    head: u64,
}

impl Opened {
    /// The position `offset` in this file.
    fn pos(&self, offset: u64) -> std::io::Result<LogPos> {
        Ok(LogPos { dev: self.dev, ino: self.ino, offset, gen: self.gen, check: Some(check_at(self, offset)?) })
    }
}

/// How a kept log file stands to a cursor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kept {
    /// The cursor's file, as it was: read on from the cursor.
    Same,
    /// The cursor's file, cut by hand since (shorter than the cursor, its header gone, or another
    /// record before the cursor): read again from its start.
    Cut,
    /// Not shown to be the cursor's file.
    Other,
}

/// How `log` stands to the cursor `pos`. A file of the same device and inode is the cursor's only
/// when it shows it: of the same generation (or both without one) with the cursor's record still
/// before the offset. A recycled inode holds a file of another generation (Stack's writer heads
/// every file it makes), or, among files an older writer made, another record there. Of those
/// older files, one shorter than the cursor is taken for the cursor's file cut, as before
/// generations; a cursor from before generations (`v1`) shows nothing.
fn kept(log: &Opened, pos: &LogPos) -> std::io::Result<Kept> {
    if (log.dev, log.ino) != (pos.dev, pos.ino) {
        return Ok(Kept::Other);
    }
    let Some(check) = pos.check else { return Ok(Kept::Other) };
    Ok(match (pos.gen, log.gen) {
        (Some(a), Some(b)) if a == b => {
            if pos.offset < log.head || log.len < pos.offset || check_at(log, pos.offset)? != check {
                Kept::Cut
            } else {
                Kept::Same
            }
        }
        // The header is gone: only a cut by hand takes it.
        (Some(_), None) => Kept::Cut,
        (None, None) if log.len < pos.offset => Kept::Cut,
        (None, None) if check_at(log, pos.offset)? == check => Kept::Same,
        _ => Kept::Other,
    })
}

/// `service`'s log in the supervisor directory `dir` (`older`: the rotated one), `None` when there
/// is none. One that cannot be opened as the checkout's own regular file is an error, never
/// taken for no output.
fn open_log(dir: &Path, service: &str, older: bool) -> std::io::Result<Option<Opened>> {
    use std::os::unix::fs::MetadataExt;
    let absent = |e: &std::io::Error| e.kind() == std::io::ErrorKind::NotFound;
    let name = log_name(service, older)?;
    let logs = match logs_dir(dir) {
        Err(e) if absent(&e) => return Ok(None),
        logs => logs?,
    };
    let file = match log_file(&logs, &name, libc::O_RDONLY | libc::O_NONBLOCK) {
        Err(e) if absent(&e) => return Ok(None),
        file => file?,
    };
    let meta = file.metadata()?;
    let mut header = [0u8; HEADER_LEN];
    let gen = if meta.len() >= HEADER_LEN as u64 {
        use std::os::unix::fs::FileExt;
        file.read_exact_at(&mut header, 0)?;
        header_generation(&header)
    } else {
        None
    };
    let head = if gen.is_some() { HEADER_LEN as u64 } else { 0 };
    Ok(Some(Opened { dev: meta.dev(), ino: meta.ino(), len: meta.len(), gen, head, file }))
}

/// Where a cursor read of `service`'s whole log begins: the start of the oldest file kept (the
/// rotated one, else the current one); `None` while there is no log.
pub fn log_start(dir: &Path, service: &str) -> std::io::Result<Option<LogPos>> {
    let Some(log) = (match open_log(dir, service, true)? {
        Some(older) => Some(older),
        None => open_log(dir, service, false)?,
    }) else {
        return Ok(None);
    };
    log.pos(log.head).map(Some)
}

/// Records with the offset just past each and its check, the offset after the last, and whether
/// a limit stopped the read with whole records left.
type Chunk = (Vec<(Record, u64, u64)>, u64, bool);

/// Whether a read of `log` from `offset` with `full` bytes would return a record: a whole one
/// starts there, the trailing one of a `finished` (rotated) file, or one longer than any read
/// allows (taken cut). A record still being written (no newline yet) is not one.
fn record_at(log: &Opened, offset: u64, full: u64, finished: bool) -> std::io::Result<bool> {
    use std::os::unix::fs::FileExt;
    let left = log.len.saturating_sub(offset);
    if left == 0 || left > full || finished {
        return Ok(left > 0);
    }
    let mut bytes = vec![0; left as usize];
    log.file.read_exact_at(&mut bytes, offset)?;
    Ok(bytes.contains(&b'\n'))
}

/// Whole records of `log` from `offset`, at most `max_records` of them in at most `max_bytes`:
/// the records, the offset after the last, and whether a limit stopped it with whole records
/// left. `finished` (a rotated file) returns a trailing record without its newline too. `full`
/// is all a read allows; only when `max_bytes` is that, not what an earlier file of the read
/// left, is a record longer than `max_bytes` taken cut (it could never be read otherwise); a
/// record that only the rest of a budget cannot hold is left whole for the next read.
fn records_from(log: &mut Opened, offset: u64, max_records: usize, max_bytes: u64, full: u64, finished: bool) -> std::io::Result<Chunk> {
    let whole = max_bytes == full;
    let available = log.len.saturating_sub(offset);
    let want = available.min(max_bytes);
    if want == 0 || max_records == 0 {
        return Ok((Vec::new(), offset, max_records == 0 && record_at(log, offset, full, finished)?));
    }
    log.file.seek(std::io::SeekFrom::Start(offset))?;
    let mut bytes = Vec::with_capacity(want as usize);
    (&mut log.file).take(want).read_to_end(&mut bytes)?;
    let mut records = Vec::new();
    let mut consumed = 0;
    // The check of the position after the record `bytes[begin..end]`: the first record's from
    // the file (it may begin before `offset`, in the middle of a record cut by an earlier read),
    // each later one's from what was read (it begins where the one before ended).
    let check = |begin: usize, end: usize| -> std::io::Result<u64> {
        let len = (end - begin) as u64;
        if begin == 0 || len > LOGS_LIMIT {
            return check_at(log, offset + end as u64);
        }
        Ok(digest(len, &bytes[begin..end.min(begin + CHECK_BYTES as usize)]))
    };
    while records.len() < max_records {
        let rest = &bytes[consumed..];
        let Some(end) = rest.iter().position(|b| *b == b'\n') else {
            // A record still being written waits for its newline; at the end of a finished file,
            // or one longer than any read allows (never written by Stack), it is taken as it is.
            let complete = !rest.is_empty() && ((finished && want == available) || (whole && consumed == 0 && want == max_bytes && want < available));
            if complete {
                let begin = consumed;
                consumed = bytes.len();
                records.push((Record::parse(&String::from_utf8_lossy(rest)), offset + consumed as u64, check(begin, consumed)?));
            }
            break;
        };
        let begin = consumed;
        consumed += end + 1;
        records.push((Record::parse(&String::from_utf8_lossy(&rest[..end])), offset + consumed as u64, check(begin, consumed)?));
    }
    let next = offset + consumed as u64;
    // Stopped by a limit with a whole record beyond it (a partial one at the end is not "more"):
    // one already read, or else, past what was read, one the next read would return.
    let stopped = records.len() == max_records || want < available;
    let more = stopped
        && log.len > next
        && (bytes[consumed..].contains(&b'\n') || if want == available { finished } else { record_at(log, next, full, finished)? });
    Ok((records, next, more))
}

/// Records of `service`'s log written after `pos`, oldest first, at most `max_records` in at most
/// `max_bytes` (see the section above).
pub fn read_after(dir: &Path, service: &str, pos: LogPos, max_records: usize, max_bytes: u64) -> std::io::Result<LogRead> {
    let (current, older) = (open_log(dir, service, false)?, open_log(dir, service, true)?);
    if current.is_none() && older.is_none() {
        return Ok(LogRead { pos: Some(pos), ..LogRead::default() });
    }
    // The files to read, oldest first, with whether each is finished, where to begin, and what
    // was lost: the cursor's file read on (or again, cut) and those after it, or, the cursor's
    // file not shown to be kept, every file kept from its start.
    let current_is = current.as_ref().map(|c| kept(c, &pos)).transpose()?.unwrap_or(Kept::Other);
    let older_is = match current_is {
        Kept::Other => older.as_ref().map(|o| kept(o, &pos)).transpose()?.unwrap_or(Kept::Other),
        _ => Kept::Other,
    };
    let (is, files): (Kept, Vec<(Opened, bool)>) = match current_is {
        Kept::Same | Kept::Cut => (current_is, current.into_iter().map(|c| (c, false)).collect()),
        Kept::Other => (older_is, older.map(|o| (o, true)).into_iter().chain(current.map(|c| (c, false))).collect()),
    };
    let (start, gap) = match is {
        Kept::Same => (pos.offset, None),
        Kept::Cut => (files[0].0.head, Some(Gap::Truncated)),
        Kept::Other => (files[0].0.head, Some(Gap::Rotated)),
    };
    let mut read = LogRead { gap, ..LogRead::default() };
    let mut files = files;
    let mut budget = max_bytes;
    for i in 0..files.len() {
        let from = if i == 0 { start } else { files[i].0.head };
        let (log, finished) = &mut files[i];
        let finished = *finished;
        let (records, next, more) = records_from(log, from, max_records - read.records.len(), budget, max_bytes, finished)?;
        let log = &files[i].0;
        budget = budget.saturating_sub(next - from);
        let last = records.last().map(|(_, _, check)| *check);
        for (record, end, check) in records {
            read.records.push(record);
            read.ends.push(LogPos { dev: log.dev, ino: log.ino, offset: end, gen: log.gen, check: Some(check) });
        }
        read.pos = Some(match last {
            Some(check) => LogPos { dev: log.dev, ino: log.ino, offset: next, gen: log.gen, check: Some(check) },
            None if is == Kept::Same && i == 0 => pos,
            None => log.pos(next)?,
        });
        // On to the newer file only once this one is read to its end; stopped there, the newer
        // one is what the next read returns, if it holds a record yet.
        if more || next < log.len || budget == 0 || read.records.len() == max_records {
            let newer = files.get(i + 1).map(|(newer, _)| newer).filter(|_| next == log.len);
            read.more = more || newer.map(|newer| record_at(newer, newer.head, max_bytes, false)).transpose()?.unwrap_or(false);
            // At the end of the rotated file is at the start of the newer one: named by that file,
            // which the next rotation keeps, so a read after it loses (and reports) nothing.
            if let Some(newer) = newer {
                read.pos = Some(newer.pos(newer.head)?);
            }
            break;
        }
    }
    Ok(read)
}

/// The last `tail` records `service` wrote, oldest first, keeping only those read at or after
/// `since` (Unix milliseconds) when given; whether older output was left unread; and the cursor
/// just past the last whole record of the current file (`None` when there is none yet).
pub fn tail(dir: &Path, service: &str, tail: usize, since: Option<u64>) -> std::io::Result<(Vec<Record>, bool, Option<LogPos>)> {
    tail_within(dir, service, tail, since, LOGS_LIMIT)
}

/// [`tail`] reading at most `limit` bytes of the files.
fn tail_within(dir: &Path, service: &str, tail: usize, since: Option<u64>, limit: u64) -> std::io::Result<(Vec<Record>, bool, Option<LogPos>)> {
    use std::os::unix::fs::FileExt;
    let mut chunks: Vec<(String, bool)> = Vec::new();
    let mut budget = limit;
    let mut pos = None;
    for (n, older) in [false, true].into_iter().enumerate() {
        let Some(mut log) = open_log(dir, service, older)? else { continue };
        // The window of its records (its header is none): the last `budget` bytes of them.
        let start = log.len.saturating_sub(budget).max(log.head);
        log.file.seek(std::io::SeekFrom::Start(start))?;
        let mut bytes = Vec::new();
        (&mut log.file).take(budget).read_to_end(&mut bytes)?;
        budget -= bytes.len() as u64;
        if n == 0 {
            // The current file: a record still being written is left for the next read.
            let whole = bytes.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
            bytes.truncate(whole);
            pos = Some(log.pos(start + whole as u64)?);
        }
        let mut text = String::from_utf8_lossy(&bytes).into_owned();
        // Begin at a whole record: one the window begins with (the byte before it ends the one
        // before, or the header) is kept; only the part of one the window cuts is dropped.
        let partial = start > log.head && {
            let mut before = [0u8; 1];
            log.file.read_exact_at(&mut before, start - 1)?;
            before[0] != b'\n'
        };
        if partial {
            text = text.split_once('\n').map(|(_, rest)| rest.to_string()).unwrap_or_default();
        }
        chunks.push((text, start > log.head));
        if budget == 0 || start > log.head {
            break;
        }
    }
    let cut = chunks.last().is_some_and(|(_, cut)| *cut) || (budget == 0 && chunks.len() == 1);
    let mut records: Vec<Record> = Vec::new();
    for (text, _) in chunks.iter().rev() {
        records.extend(text.lines().map(Record::parse).filter(|r| since.is_none_or(|at| r.at_ms >= at)));
    }
    let truncated = cut && records.len() <= tail;
    let skip = records.len().saturating_sub(tail);
    Ok((records.split_off(skip), truncated, pos))
}

/// [`tail`]'s lines alone, and whether older output was left unread.
pub fn logs(dir: &Path, service: &str, lines: usize, since: Option<u64>) -> std::io::Result<(Vec<String>, bool)> {
    let (records, truncated, _) = tail(dir, service, lines, since)?;
    Ok((records.into_iter().map(|r| r.line).collect(), truncated))
}

// ---- the supervisor ------------------------------------------------------------------------

static WAKE: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);
static TERM: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

extern "C" fn on_signal(signal: libc::c_int) {
    if signal == libc::SIGTERM {
        TERM.store(true, std::sync::atomic::Ordering::SeqCst);
    }
    let fd = WAKE.load(std::sync::atomic::Ordering::SeqCst);
    if fd >= 0 {
        // SAFETY: write is async-signal-safe; a full pipe already holds a wake-up.
        unsafe { libc::write(fd, b"x".as_ptr().cast(), 1) };
    }
}

/// How long the supervisor may run services without publishing their record before it stops
/// them: nothing may run that no record names.
const PUBLISH_BOUND: Duration = Duration::from_secs(5);
/// How long shutdown waits, in all, for the service log writers to finish after every service
/// has exited: comfortably above the slowest single write (the debug-build delay hook tests use),
/// and bounded so an escaped descendant holding stdout open cannot hang shutdown.
const LOG_DRAIN_BOUND: Duration = Duration::from_secs(2);
/// Readiness is checked this often at first, then less often (up to [`READY_INTERVAL_MAX`]) for
/// a service still not ready after [`READY_PATIENCE`].
const READY_INTERVAL: Duration = Duration::from_millis(10);
const READY_INTERVAL_MAX: Duration = Duration::from_secs(1);
const READY_PATIENCE: Duration = Duration::from_secs(2);

/// How the command starting a supervisor tells it where Stack's store is: an absolute path, set
/// once in its otherwise empty environment ([`spawn`]). Leases are taken only in that store.
const STORE_VAR: &str = "STACK_SUPERVISOR_STORE";

/// Stack's store as this command finds it, absolute, for the supervisor it starts.
fn store_root() -> Option<PathBuf> {
    std::path::absolute(crate::runtime::data_dir().join("store")).ok()
}

/// The store a supervisor was told of at its start ([`STORE_VAR`]): only an absolute path.
fn told_store(value: Option<std::ffi::OsString>) -> Option<PathBuf> {
    value.map(PathBuf::from).filter(|p| p.is_absolute())
}

/// Leases on every store entry `targets` names, all in `store` (this supervisor's store, as it
/// was told at its start), for a service about to start; why not, naming the entry, when one
/// cannot be taken (the leases already taken are dropped). A target naming another store, or a
/// relative path, is refused before anything is opened: the spec does not choose the store.
fn take_leases(store: Option<&Path>, targets: &[crate::runtime::store::LeaseTarget]) -> std::result::Result<Vec<crate::runtime::store::Lease>, String> {
    targets
        .iter()
        .map(|t| {
            let entry = format!("{}/{}/{} in {}", t.tool, t.version, t.name, t.store.display());
            let Some(root) = store else {
                return Err(format!("its store entry {entry} cannot be leased: this supervisor was not told where Stack's store is; run `stack down`, then `stack up`"));
            };
            if !t.store.is_absolute() || t.store.components().collect::<PathBuf>() != root.components().collect::<PathBuf>() {
                return Err(format!("its store entry {entry} names a store that is not this supervisor's ({}); run `stack down`, then `stack up`", root.display()));
            }
            match crate::runtime::store::Store::open(root.to_path_buf()).lease_entry(t) {
                Ok(Some(lease)) => Ok(lease),
                Ok(None) => Err(format!("its store entry {entry} is not installed; run `stack install`, then `stack up`")),
                Err(e) => Err(format!("its store entry {entry} cannot be leased: {}; run `stack install`, then `stack up`", e.message)),
            }
        })
        .collect()
}

/// Leases `s`'s store entries in `store` ([`take_leases`]), then spawns it: a lease that cannot
/// be taken starts nothing, and a spawn that fails drops the leases.
fn launch(name: &str, s: &ServiceSpec, log: LogSender, store: Option<&Path>) -> std::result::Result<(Proc, std::sync::mpsc::Receiver<()>, Vec<crate::runtime::store::Lease>), String> {
    let leases = take_leases(store, &s.store_leases)?;
    let (process, output) = spawn_service(name, s, log).map_err(|e| e.to_string())?;
    Ok((process, output, leases))
}

/// One service process the supervisor runs.
struct Live {
    process: Proc,
    /// Told once its log holds all of its output.
    output: std::sync::mpsc::Receiver<()>,
    status: &'static str,
    port: u16,
    data_dir: Option<PathBuf>,
    stop_signal: i32,
    ready: Ready,
    env: IndexMap<String, String>,
    cwd: PathBuf,
    started_at_ms: u64,
    spawned: Instant,
    restarts: u32,
    /// When the stop signal was sent, and whether the group was killed since.
    stopping: Option<(Instant, bool)>,
    /// A readiness command running now, by pid and when it must end.
    probe: Option<(u32, Instant)>,
    /// When readiness is next checked, and how long after that the one after.
    next_check: Instant,
    interval: Duration,
    /// Its leases on the store entries it runs from ([`ServiceSpec::store_leases`]), released
    /// when it is reaped and this is dropped.
    #[allow(dead_code, reason = "held, never read: dropping them releases the leases")]
    leases: Vec<crate::runtime::store::Lease>,
}

impl Live {
    /// Wait longer before the next readiness check once the service has been starting a while.
    fn checked(&mut self, now: Instant) {
        if now.duration_since(self.spawned) >= READY_PATIENCE {
            self.interval = (self.interval * 2).min(READY_INTERVAL_MAX);
        }
        self.next_check = now + self.interval;
    }
}

/// `stack __supervise <dir>`: run the supervisor of `dir` until it is told to shut down.
pub fn main_supervise(dir: &Path) -> i32 {
    // Forked once more, so the command that started this has nothing to wait for. Nothing else
    // runs in this process yet, so forking is safe.
    // SAFETY: fork in a single-threaded process.
    match unsafe { libc::fork() } {
        -1 => return 1,
        0 => {}
        _ => return 0,
    }
    match supervise(dir) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("stack supervisor {}: {e}", dir.display());
            1
        }
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// What identifies the spec file's content without reading it: size and modification time.
fn spec_stamp(dir: &Path) -> Option<(u64, std::time::SystemTime)> {
    let meta = fs::metadata(spec_path(dir)).ok()?;
    Some((meta.len(), meta.modified().ok()?))
}

fn supervise(dir: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dir.join("logs"))?;
    let lock = fs::OpenOptions::new().create(true).truncate(false).read(true).write(true).open(dir.join("lock"))?;
    {
        use std::os::fd::AsRawFd;
        // Another supervisor of this checkout holds it for life; a reader probing it holds it
        // for an instant, so try for a while before concluding the former.
        let until = Instant::now() + Duration::from_secs(2);
        // SAFETY: flock on a descriptor this function owns.
        while unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            if Instant::now() >= until {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    let store = told_store(std::env::var_os(STORE_VAR));
    let (wake_read, wake_write) = wake_pipe()?;
    WAKE.store(wake_write, std::sync::atomic::Ordering::SeqCst);
    // SAFETY: plain signal disposition changes at startup, before any thread exists.
    unsafe {
        for sig in [libc::SIGCHLD, libc::SIGHUP, libc::SIGTERM] {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = on_signal as *const () as libc::sighandler_t;
            action.sa_flags = libc::SA_RESTART;
            libc::sigaction(sig, &action, std::ptr::null_mut());
        }
        for sig in [libc::SIGINT, libc::SIGQUIT, libc::SIGPIPE] {
            libc::signal(sig, libc::SIG_IGN);
        }
    }
    let me = Proc::observe(std::process::id());
    // What a supervisor before this one left running is stopped first: this one cannot wait
    // for processes it did not start. What cannot be shown stopped keeps everything as it is.
    // Only a record that is missing is a fresh start. One that is there but cannot be made sense
    // of (damaged, a newer Stack's, not a regular file, or unreadable) may name what runs, which
    // this supervisor would write over: it starts, stops and writes nothing, and exits.
    let refused = |e: StackError| std::io::Error::other(format!("{}; nothing was started", e.message));
    let previous = read_state(dir).map_err(refused)?.unwrap_or_default();
    let mut spec = read_spec(dir).map_err(refused)?.unwrap_or_default();
    let left = recover(dir, &previous, spec.token.as_deref());
    if !left.is_empty() {
        return Err(std::io::Error::other(format!("processes an earlier supervisor left could not be confirmed stopped, so nothing was started: {}", serde_json::Value::Array(left))));
    }
    let mut stopped: IndexMap<String, Instance> = settled(&previous.services);
    let mut live: IndexMap<String, Live> = IndexMap::new();
    let mut retry_at: IndexMap<String, Instant> = IndexMap::new();
    let mut started_seq: IndexMap<String, u64> = IndexMap::new();
    // Readiness probes of services that stopped or exited, killed with their groups until reaped.
    let mut orphan_probes: Vec<u32> = Vec::new();
    let mut writers = LogWriters::default();
    let mut applied = previous.applied;
    let mut stamp = spec_stamp(dir);
    let mut last_written: Option<State> = None;
    let mut unpublished: Option<Instant> = None;
    let mut forced = false;
    let mut first = true;
    // The deadline for the output of what a stop in progress reaps (see the exits below).
    let mut stop_output_until: Option<Instant> = None;
    loop {
        let woken = drain(wake_read) || first;
        first = false;
        cap_own_log(dir);
        // The spec is read again only when a command asked (a wake-up) or the file changed.
        let now_stamp = spec_stamp(dir);
        if woken || now_stamp != stamp {
            stamp = now_stamp;
            match read_spec(dir) {
                Ok(Some(read)) => spec = read,
                Ok(None) => spec.shutdown = true,
                Err(e) => eprintln!("stack supervisor: {}; keeping the last spec read", e.message),
            }
        }
        let shutting = spec.shutdown || forced || TERM.load(std::sync::atomic::Ordering::SeqCst);
        let now = Instant::now();
        // Exits first, so a stop or start below sees them. A leader that exited is killed with
        // its group while it is still unreaped, and only then reaped.
        let exited: Vec<String> = live.iter().filter(|(_, l)| has_exited(l.process.pid)).map(|(n, _)| n.clone()).collect();
        // A service's output is in its log before its exit is in the state, so whoever reads the
        // exit reads why with it (why it failed to start, what it said when asked to stop).
        // Reaping kills its group, so its output is closed unless a process of another session
        // holds it. Every exit of this pass is reaped first, then all their output is waited for
        // against one deadline: each whose output ended by then is complete, and one held open
        // costs the others nothing. While anything is being stopped (a shutdown included) that
        // deadline is the stop's own, set at its first exit, so a stop is held up by at most
        // [`OUTPUT_WRITTEN_WAIT`] in all, however many services it stops.
        let stopping = shutting || live.values().any(|l| l.stopping.is_some());
        if !stopping {
            stop_output_until = None;
        }
        let reaped: Vec<(String, Live, String)> = exited
            .into_iter()
            .map(|name| {
                let l = live.shift_remove(&name).expect("listed");
                let how = finish(l.process.pid);
                (name, l, how)
            })
            .collect();
        if !reaped.is_empty() {
            let until = if stopping { *stop_output_until.get_or_insert(now + OUTPUT_WRITTEN_WAIT) } else { now + OUTPUT_WRITTEN_WAIT };
            for (_, l, _) in &reaped {
                let _ = l.output.recv_timeout(until.saturating_duration_since(Instant::now()));
            }
        }
        for (name, l, how) in reaped {
            let was_stopping = l.stopping.is_some();
            orphan_probes.extend(l.probe.map(|(pid, _)| pid));
            let retries = spec.services.get(&name).map_or(0, |s| s.retries);
            let wanted = !shutting && spec.services.get(&name).is_some_and(|s| s.want);
            if !was_stopping && wanted && l.restarts < retries {
                let delay = Duration::from_secs(1u64 << l.restarts.min(5));
                retry_at.insert(name.clone(), now + delay);
                eprintln!("stack supervisor: {name} exited ({how}); starting it again in {}s", delay.as_secs());
            }
            stopped.insert(
                name.clone(),
                Instance {
                    status: if was_stopping { "stopped" } else { "failed" }.into(),
                    process: None,
                    group: None,
                    port: l.port,
                    data_dir: l.data_dir,
                    stop_signal: l.stop_signal,
                    started_at_ms: l.started_at_ms,
                    exit: Some(how),
                    restarts: l.restarts,
                },
            );
        }
        // Probes nobody waits for any more: their groups are killed while they are unreaped.
        orphan_probes.retain(|pid| {
            if has_exited(*pid) {
                finish(*pid);
                return false;
            }
            signal_group(*pid, libc::SIGKILL);
            true
        });
        // Stops, and escalation, while each leader is still unreaped.
        for (name, l) in live.iter_mut() {
            let wanted = !shutting && spec.services.get(name).is_some_and(|s| s.want);
            match l.stopping {
                None if !wanted => {
                    signal_group(l.process.pid, l.stop_signal);
                    l.stopping = Some((now, false));
                    l.status = "stopping";
                    if let Some((pid, _)) = l.probe.take() {
                        signal_group(pid, libc::SIGKILL);
                        orphan_probes.push(pid);
                    }
                }
                Some((since, false)) if since.elapsed() >= STOP_GRACE => {
                    signal_group(l.process.pid, libc::SIGKILL);
                    l.stopping = Some((since, true));
                }
                _ => {}
            }
        }
        // Starts.
        if !shutting {
            for (name, s) in &spec.services {
                if !s.want {
                    retry_at.shift_remove(name);
                    continue;
                }
                // A request a running instance satisfies is consumed by it: when it later ends
                // on its own, nothing asked for another. One that is stopping satisfies nothing:
                // the request stays, and starts the service once the stop completed.
                if let Some(l) = live.get(name) {
                    if l.stopping.is_none() {
                        started_seq.insert(name.clone(), s.start_seq);
                    }
                    continue;
                }
                if retry_at.get(name).is_some_and(|at| now < *at) {
                    continue;
                }
                // A service that ended on its own starts again only on a retry that is due, or
                // when a command asks for it again (see `ServiceSpec::start_seq`).
                let restarts = match retry_at.shift_remove(name) {
                    Some(_) => stopped.get(name).map_or(0, |i| i.restarts + 1),
                    None if started_seq.get(name).is_some_and(|n| *n >= s.start_seq) => continue,
                    None => 0,
                };
                started_seq.insert(name.clone(), s.start_seq);
                let started_at_ms = now_ms();
                match launch(name, s, writers.sender(dir, name), store.as_deref()) {
                    Ok((process, output, leases)) => {
                        stopped.shift_remove(name);
                        live.insert(
                            name.clone(),
                            Live {
                                process,
                                output,
                                status: if s.ready == Ready::Spawned { "running" } else { "starting" },
                                port: s.port,
                                data_dir: s.data_dir.clone(),
                                stop_signal: s.stop_signal,
                                ready: s.ready.clone(),
                                env: s.env.clone(),
                                cwd: s.cwd.clone(),
                                started_at_ms,
                                spawned: now,
                                restarts,
                                stopping: None,
                                probe: None,
                                next_check: now,
                                interval: READY_INTERVAL,
                                leases,
                            },
                        );
                    }
                    Err(e) => {
                        writers.line(dir, name, &format!("stack: cannot start {name}: {e}"));
                        stopped.insert(
                            name.clone(),
                            Instance {
                                status: "failed".into(),
                                process: None,
                                group: None,
                                port: s.port,
                                data_dir: s.data_dir.clone(),
                                stop_signal: s.stop_signal,
                                started_at_ms,
                                exit: Some(format!("not started: {e}")),
                                restarts,
                            },
                        );
                    }
                }
            }
        }
        // Readiness, each service at its own pace.
        let now = Instant::now();
        for l in live.values_mut().filter(|l| l.status == "starting") {
            match l.ready.clone() {
                Ready::Spawned => l.status = "running",
                Ready::Port { port } => {
                    if now >= l.next_check {
                        if std::net::TcpStream::connect_timeout(&std::net::SocketAddr::from(([127, 0, 0, 1], port)), Duration::from_millis(50)).is_ok() {
                            l.status = "running";
                        } else {
                            l.checked(now);
                        }
                    }
                }
                Ready::Command { command } => match l.probe {
                    Some((pid, until)) if has_exited(pid) => {
                        l.probe = None;
                        if finish_status(pid) == Some(0) {
                            l.status = "running";
                        } else {
                            l.checked(now);
                        }
                        let _ = until;
                    }
                    Some((pid, until)) if now >= until => {
                        signal_group(pid, libc::SIGKILL);
                        orphan_probes.push(pid);
                        l.probe = None;
                        l.checked(now);
                    }
                    Some(_) => {}
                    None if now >= l.next_check => match spawn_probe(&command, &l.env, &l.cwd) {
                        Ok(pid) => l.probe = Some((pid, now + READY_CMD_TIMEOUT)),
                        Err(_) => l.checked(now),
                    },
                    None => {}
                },
            }
        }
        applied = applied.max(spec.revision);
        let done = shutting && live.is_empty() && orphan_probes.is_empty();
        if done {
            writers.drain(LOG_DRAIN_BOUND);
        }
        let mut services = stopped.clone();
        for (name, l) in &live {
            services.insert(
                name.clone(),
                Instance {
                    status: l.status.into(),
                    process: Some(l.process.clone()),
                    group: Some(l.process.pid),
                    port: l.port,
                    data_dir: l.data_dir.clone(),
                    stop_signal: l.stop_signal,
                    started_at_ms: l.started_at_ms,
                    exit: None,
                    restarts: l.restarts,
                },
            );
        }
        // Manifest order, as commands list them.
        let order: Vec<&String> = spec.services.keys().collect();
        services.sort_by_key(|name, _| order.iter().position(|n| *n == name).unwrap_or(usize::MAX));
        let state = State { supervisor: if done { None } else { me.clone() }, applied, services, project: spec.project.clone(), token: spec.token.clone() };
        if last_written.as_ref() != Some(&state) {
            match write_state(dir, &state) {
                Ok(()) => {
                    last_written = Some(state);
                    unpublished = None;
                }
                Err(e) => {
                    if unpublished.is_none() {
                        eprintln!("stack supervisor: cannot write {}: {e}", state_path(dir).display());
                    }
                    let since = *unpublished.get_or_insert(now);
                    // Running what no record names is not allowed for long: stop everything.
                    if !forced && !live.is_empty() && since.elapsed() >= PUBLISH_BOUND {
                        eprintln!("stack supervisor: {} is still not written after {}s; stopping every service", state_path(dir).display(), PUBLISH_BOUND.as_secs());
                        forced = true;
                    }
                }
            }
        }
        if done {
            return match unpublished {
                Some(_) => Err(std::io::Error::other(format!("could not write {}", state_path(dir).display()))),
                None => Ok(()),
            };
        }
        // Sleep until the next thing due, at most a second: readiness checks, probes, retries,
        // escalations, an unpublished record.
        let mut due = Duration::from_secs(1);
        let at = |t: Instant| t.saturating_duration_since(Instant::now());
        for l in live.values() {
            if l.status == "starting" {
                due = due.min(match l.probe {
                    Some(_) => Duration::from_millis(10),
                    None => at(l.next_check),
                });
            }
            if let Some((since, false)) = l.stopping {
                due = due.min(at(since + STOP_GRACE)).min(Duration::from_millis(50));
            }
        }
        for t in retry_at.values() {
            due = due.min(at(*t));
        }
        if !orphan_probes.is_empty() {
            due = due.min(Duration::from_millis(10));
        }
        if unpublished.is_some() {
            due = due.min(Duration::from_millis(100));
        }
        wait(wake_read, due.as_millis().max(1) as i32);
    }
}

fn wake_pipe() -> std::io::Result<(i32, i32)> {
    let mut fds = [0; 2];
    // SAFETY: pipe writes two descriptors into the array.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    for fd in fds {
        // SAFETY: fcntl on descriptors just created.
        unsafe {
            libc::fcntl(fd, libc::F_SETFL, libc::fcntl(fd, libc::F_GETFL) | libc::O_NONBLOCK);
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
        }
    }
    Ok((fds[0], fds[1]))
}

/// Empty the wake-up pipe. Whether anything was in it.
fn drain(fd: i32) -> bool {
    let mut buf = [0u8; 64];
    let mut any = false;
    // SAFETY: reads into a local buffer from a nonblocking descriptor.
    while unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) } > 0 {
        any = true;
    }
    any
}

fn wait(fd: i32, timeout_ms: i32) {
    let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
    // SAFETY: poll on one valid descriptor.
    unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
}

/// Whether child `pid` has exited, without reaping it (`WNOWAIT`): until it is reaped its pid,
/// and so its group's number, cannot be handed to another process. A pid that is not a child
/// any more (never expected: only [`finish`] reaps) counts as exited too.
fn has_exited(pid: u32) -> bool {
    !matches!(child_state(pid), ChildState::Running)
}

enum ChildState {
    Running,
    /// Exited, not reaped: its pid is still held.
    Exited,
    /// Not a child of this process.
    Gone,
}

fn child_state(pid: u32) -> ChildState {
    // SAFETY: waitid writes only the provided struct.
    unsafe {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        let r = libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, libc::WEXITED | libc::WNOHANG | libc::WNOWAIT);
        match (r, info.si_pid()) {
            (0, 0) => ChildState::Running,
            (0, _) => ChildState::Exited,
            _ => ChildState::Gone,
        }
    }
}

/// Kill what child `pid` left in its process group while its exited leader still holds the
/// group's number, then reap it. How it ended.
fn finish(pid: u32) -> String {
    if !matches!(child_state(pid), ChildState::Exited) {
        return "gone".into();
    }
    signal_group(pid, libc::SIGKILL);
    let mut status = 0;
    // SAFETY: waitpid on a child of this process that has exited.
    let r = unsafe { libc::waitpid(pid as libc::pid_t, &mut status, 0) };
    if r < 0 {
        return "gone".into();
    }
    if libc::WIFEXITED(status) {
        format!("exit code {}", libc::WEXITSTATUS(status))
    } else if libc::WIFSIGNALED(status) {
        format!("signal {}", libc::WTERMSIG(status))
    } else {
        "ended".into()
    }
}

/// [`finish`], as an exit code (`None` for anything but a normal exit).
fn finish_status(pid: u32) -> Option<i32> {
    if !matches!(child_state(pid), ChildState::Exited) {
        return None;
    }
    signal_group(pid, libc::SIGKILL);
    let mut status = 0;
    // SAFETY: waitpid on a child of this process that has exited.
    let r = unsafe { libc::waitpid(pid as libc::pid_t, &mut status, 0) };
    (r > 0 && libc::WIFEXITED(status)).then(|| libc::WEXITSTATUS(status))
}

/// Signal the process group `leader` leads. Only called while the leader is an unreaped child
/// of this process (running, or exited and not yet reaped), so the group's number cannot be
/// another's.
fn signal_group(leader: u32, signal: i32) {
    // SAFETY: kill only sends a signal.
    unsafe { libc::kill(-(leader as libc::pid_t), signal) };
}

/// Reset in a child before it runs its program: what the supervisor ignores or handles must
/// not be ignored by a service. On Linux the child gets `stop_signal` when the supervisor
/// (`parent`) dies; a supervisor that died before that was registered is noticed at once.
fn child_setup(stop_signal: i32, parent: libc::pid_t) -> std::io::Result<()> {
    // SAFETY: only async-signal-safe calls, in a forked child before exec.
    unsafe {
        if libc::setsid() < 0 {
            return Err(std::io::Error::last_os_error());
        }
        for sig in [libc::SIGINT, libc::SIGQUIT, libc::SIGPIPE, libc::SIGHUP, libc::SIGTERM, libc::SIGCHLD] {
            libc::signal(sig, libc::SIG_DFL);
        }
        #[cfg(target_os = "linux")]
        if libc::prctl(
            libc::PR_SET_PDEATHSIG,
            stop_signal as libc::c_ulong,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
        ) != 0
        {
            return Err(std::io::Error::last_os_error());
        }
        #[cfg(not(target_os = "linux"))]
        let _ = stop_signal;
        if libc::getppid() != parent {
            return Err(std::io::Error::other("the supervisor exited before the service started"));
        }
    }
    Ok(())
}

/// A pipe whose ends are closed on exec: the read end for the supervisor, the write end for the
/// child's output (which `Command` duplicates onto its stdout and stderr).
fn output_pipe() -> std::io::Result<(fs::File, fs::File)> {
    use std::os::fd::FromRawFd;
    let mut fds = [0; 2];
    // SAFETY: pipe writes two descriptors into the array.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    for fd in fds {
        // SAFETY: fcntl on descriptors just created.
        unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    }
    // SAFETY: both descriptors were just created and are owned by nothing else.
    Ok(unsafe { (fs::File::from_raw_fd(fds[0]), fs::File::from_raw_fd(fds[1])) })
}

/// Spawn `s`, its output pumped to `log`. Returns the process and what is told once the log
/// holds all of its output (see [`OUTPUT_WRITTEN_WAIT`]).
fn spawn_service(name: &str, s: &ServiceSpec, log: LogSender) -> std::io::Result<(Proc, std::sync::mpsc::Receiver<()>)> {
    use std::os::unix::process::CommandExt;
    let (program, args) = s.argv.split_first().ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "no command"))?;
    // Looked up on the service's PATH, not the supervisor's (which is empty).
    let program = match program.contains('/') {
        true => PathBuf::from(program),
        false => s
            .env
            .get("PATH")
            .and_then(|p| std::env::split_paths(p).map(|d| d.join(program)).find(|p| p.is_file()))
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, format!("{program} is not on the service's PATH")))?,
    };
    let (reader, writer) = output_pipe()?;
    let mut command = std::process::Command::new(program);
    let stop_signal = s.stop_signal;
    let parent = std::process::id() as libc::pid_t;
    command
        .args(args)
        .env_clear()
        .envs(&s.env)
        .current_dir(&s.cwd)
        .stdin(std::process::Stdio::null())
        .stdout(writer.try_clone()?)
        .stderr(writer);
    // SAFETY: child_setup makes only async-signal-safe calls.
    unsafe { command.pre_exec(move || child_setup(stop_signal, parent)) };
    let child = command.spawn()?;
    // The write ends are the child's now.
    drop(command);
    let pid = child.id();
    // Reaped by pid in the loop; the handle has nothing more to do.
    drop(child);
    let process = Proc::observe(pid).unwrap_or(Proc { pid, started: 0, boot: procinfo::boot_id() });
    let _ = name;
    let (written, output) = std::sync::mpsc::sync_channel(1);
    std::thread::spawn(move || pump(reader, log, Some(written)));
    Ok((process, output))
}

/// Bytes of records one service's log queue holds at most; past it a pump waits (up to
/// [`LOG_PUMP_WAIT`]) and the supervisor's own lines do not, and what does not fit is dropped and
/// counted (see [`LogQueue`]).
const LOG_QUEUE_BYTES: usize = 1024 * 1024;
/// The longest record: a line longer than this is stored as several records.
const LOG_RECORD_BYTES: usize = 64 * 1024;
/// How long a pump waits for room in its service's queue before it drops a record: the
/// service's own writes block meanwhile (its pipe fills), as they would on a slow terminal.
const LOG_PUMP_WAIT: Duration = Duration::from_secs(1);

/// One item of a [`LogQueue`]: a record, how many records were dropped at that point, or a
/// process's end of output, acknowledged once everything queued before it is in the log.
#[derive(Debug, PartialEq, Eq)]
enum Queued {
    Record(Vec<u8>),
    Dropped { records: u64, bytes: u64 },
    Written(Written),
}

/// Told when the log holds every record a process's output queued (see [`pump`]).
struct Written(std::sync::mpsc::SyncSender<()>);

impl std::fmt::Debug for Written {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Written")
    }
}

/// Any two are alike: a marker carries no record, only whom to tell.
impl PartialEq for Written {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for Written {}

/// How long the supervisor waits, once service processes are reaped, for the log to hold their
/// output before it records how they ended: once for all reaped together, and once for a whole
/// stop (see [`supervise`]). A command that
/// finds the exit recorded then reads the output with it (`stack up`'s report of a service that
/// exited at once). Bounded, because a process the service started in a session of its own can
/// keep the output open.
const OUTPUT_WRITTEN_WAIT: Duration = Duration::from_secs(1);

#[derive(Default)]
struct QueueState {
    items: std::collections::VecDeque<Queued>,
    /// Bytes of the records in `items`, at most the queue's capacity (a drop marker counts 0).
    bytes: usize,
    /// Live [`LogSender`]s: the writer ends once none is left and `items` is empty.
    senders: usize,
    /// Senders waiting for room now.
    waiting: usize,
}

/// The records waiting for one service's log writer: at most `capacity` bytes, in chunks of at
/// most [`LOG_RECORD_BYTES`] and a timestamp, so neither a flood of output nor a stalled disk
/// grows the supervisor without bound. A record that finds no room within its wait is dropped,
/// and the drop is queued in its place (consecutive drops merged), for the writer to note in
/// the log: nothing is lost silently.
struct LogQueue {
    capacity: usize,
    state: std::sync::Mutex<QueueState>,
    /// Signalled when records are taken (room) and when records or the last sender's end
    /// arrive (work).
    room: std::sync::Condvar,
    work: std::sync::Condvar,
}

impl LogQueue {
    fn new(capacity: usize) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self { capacity, state: Default::default(), room: Default::default(), work: Default::default() })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, QueueState> {
        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Queue `record`, waiting up to `wait` for room; `false` when it was dropped.
    fn push(&self, record: Vec<u8>, wait: Duration) -> bool {
        let deadline = Instant::now() + wait;
        let mut state = self.lock();
        // A record larger than the queue (never one of ours) is taken once the queue is empty.
        while state.bytes > 0 && state.bytes + record.len() > self.capacity {
            let Some(left) = deadline.checked_duration_since(Instant::now()).filter(|d| !d.is_zero()) else {
                let bytes = record.len() as u64;
                match state.items.back_mut() {
                    Some(Queued::Dropped { records: r, bytes: b }) => {
                        *r += 1;
                        *b += bytes;
                    }
                    _ => state.items.push_back(Queued::Dropped { records: 1, bytes }),
                }
                self.work.notify_one();
                return false;
            };
            state.waiting += 1;
            state = self.room.wait_timeout(state, left).unwrap_or_else(std::sync::PoisonError::into_inner).0;
            state.waiting -= 1;
        }
        state.bytes += record.len();
        state.items.push_back(Queued::Record(record));
        self.work.notify_one();
        true
    }

    /// The next item, waiting for one; `None` once every sender is gone and nothing is left.
    fn pop(&self) -> Option<Queued> {
        let mut state = self.lock();
        loop {
            if let Some(item) = state.items.pop_front() {
                if let Queued::Record(r) = &item {
                    state.bytes -= r.len();
                    self.room.notify_all();
                }
                return Some(item);
            }
            if state.senders == 0 {
                return None;
            }
            state = self.work.wait(state).unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    /// Senders waiting for room now.
    #[cfg(test)]
    fn room_waiters(&self) -> usize {
        self.lock().waiting
    }

    fn sender(self: &std::sync::Arc<Self>) -> LogSender {
        self.lock().senders += 1;
        LogSender(self.clone())
    }
}

/// A producer of one service's log records: a pump, or the supervisor itself.
struct LogSender(std::sync::Arc<LogQueue>);

impl Clone for LogSender {
    fn clone(&self) -> Self {
        self.0.sender()
    }
}

impl Drop for LogSender {
    fn drop(&mut self) {
        let mut state = self.0.lock();
        state.senders -= 1;
        if state.senders == 0 {
            self.0.work.notify_all();
        }
    }
}

impl LogSender {
    fn send(&self, record: Vec<u8>, wait: Duration) -> bool {
        self.0.push(record, wait)
    }

    /// Queue a marker the writer acknowledges through `done` once everything queued before it
    /// is in the log. Never waits and is never dropped: it holds no bytes.
    fn written(&self, done: std::sync::mpsc::SyncSender<()>) {
        let mut state = self.0.lock();
        state.items.push_back(Queued::Written(Written(done)));
        self.0.work.notify_one();
    }
}

/// One writer per service log, for the supervisor's life: every process of the service (old
/// generations still draining included) queues its records here, so only one thread writes the
/// file and rotates it.
struct LogWriters {
    senders: IndexMap<String, LogSender>,
    done_tx: std::sync::mpsc::Sender<()>,
    done_rx: std::sync::mpsc::Receiver<()>,
    spawned: usize,
}

impl Default for LogWriters {
    fn default() -> Self {
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        Self { senders: IndexMap::new(), done_tx, done_rx, spawned: 0 }
    }
}

impl LogWriters {
    fn sender(&mut self, dir: &Path, service: &str) -> LogSender {
        let done = self.done_tx.clone();
        let spawned = &mut self.spawned;
        self.senders
            .entry(service.to_string())
            .or_insert_with(|| {
                let queue = LogQueue::new(LOG_QUEUE_BYTES);
                let sender = queue.sender();
                let (dir, service) = (dir.to_path_buf(), service.to_string());
                *spawned += 1;
                std::thread::spawn(move || {
                    write_log(&queue, &dir, &service);
                    let _ = done.send(());
                });
                sender
            })
            .clone()
    }

    /// A line of the supervisor's own about `service`, in its log. Never waits: the
    /// supervisor's loop must stay responsive, so a full queue drops it (and counts it).
    fn line(&mut self, dir: &Path, service: &str, line: &str) {
        self.sender(dir, service).send(format!("{} {line}\n", now_ms()).into_bytes(), Duration::ZERO);
    }

    /// Close the supervisor's senders and wait up to `bound` for every writer thread to finish
    /// (each ends once every pump for its service reaches EOF and queued lines are written).
    fn drain(&mut self, bound: Duration) {
        self.senders.clear();
        let remaining = std::mem::take(&mut self.spawned);
        if remaining == 0 {
            return;
        }
        let deadline = Instant::now() + bound;
        for _ in 0..remaining {
            let Some(left) = deadline.checked_duration_since(Instant::now()) else { break };
            if self.done_rx.recv_timeout(left).is_err() {
                break;
            }
        }
    }
}

/// Copy a service's output to its log, one record per line: the line prefixed with when it was
/// read (Unix ms) and a space. A line longer than [`LOG_RECORD_BYTES`] becomes several records,
/// and output that ends without a newline (the process exited mid-line) is completed with one,
/// so the log holds only whole records. Ends when every process of the service closed its
/// output; `written` is then told once the log holds all of it.
fn pump(reader: fs::File, log: LogSender, written: Option<std::sync::mpsc::SyncSender<()>>) {
    let mut reader = std::io::BufReader::with_capacity(LOG_RECORD_BYTES, reader);
    let mut line = Vec::new();
    let mut dropping = false;
    loop {
        line.clear();
        match reader.by_ref().take(LOG_RECORD_BYTES as u64).read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => {
                if let Some(done) = written {
                    log.written(done);
                }
                return;
            }
            Ok(_) => {}
        }
        if line.last() != Some(&b'\n') {
            line.push(b'\n');
        }
        let mut out = format!("{} ", now_ms()).into_bytes();
        out.extend_from_slice(&line);
        // A record that finds no room is counted by the queue. Once one is dropped the pump
        // stops waiting until a record fits again, so a stalled writer blocks the service's
        // output once, for the wait, not for every line.
        dropping = !log.send(out, if dropping { Duration::ZERO } else { LOG_PUMP_WAIT });
    }
}

/// The record noting `records` records (`bytes` bytes) the queue dropped at this point.
fn dropped_note(records: u64, bytes: u64) -> Vec<u8> {
    format!("{} [stack] {records} line(s) of output ({bytes} bytes) dropped: the log writer fell behind\n", now_ms()).into_bytes()
}

/// One service's log, open for its writer, with the log directory it is in (for rotating it).
struct LogOut {
    logs: std::os::fd::OwnedFd,
    file: fs::File,
    /// Its length: only its writer appends to it.
    len: u64,
    /// It ends inside a record (one a crash or a failed write cut): the next write first ends
    /// that line, so nothing written after is read as part of it.
    cut: bool,
}

impl LogOut {
    /// Open `service`'s log to append to it. A new file is made under another name, its header
    /// (a new generation: see [`log_header`]) written, and only then renamed into place, so no
    /// reader ever finds a file of this writer without one, a crash at any point included (what
    /// a crash leaves under the other name is replaced by the next file made). A file that is
    /// there but empty (cut by hand, or made by an older writer) is given a header first.
    fn open(dir: &Path, service: &str) -> std::io::Result<LogOut> {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::FileExt;
        let logs = logs_dir(dir)?;
        let name = log_name(service, false)?;
        let mut file = match log_file(&logs, &name, libc::O_RDWR | libc::O_APPEND) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let fresh = std::ffi::CString::new(format!("{service}.log.new")).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
                let mut file = log_file(&logs, &fresh, libc::O_RDWR | libc::O_APPEND | libc::O_CREAT | libc::O_TRUNC)?;
                file.write_all(&log_header(new_generation()))?;
                // SAFETY: renameat within a directory descriptor this function owns, NUL-terminated names.
                if unsafe { libc::renameat(logs.as_raw_fd(), fresh.as_ptr(), logs.as_raw_fd(), name.as_ptr()) } != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                file
            }
            file => file?,
        };
        if file.metadata()?.len() == 0 {
            file.write_all(&log_header(new_generation()))?;
        }
        let len = file.metadata()?.len();
        let mut last = [b'\n'];
        if len > 0 {
            file.read_exact_at(&mut last, len - 1)?;
        }
        Ok(LogOut { logs, file, len, cut: last[0] != b'\n' })
    }

    /// Append `chunk` (whole records). A write that fails is undone where the file can be cut
    /// back to where it was; where it cannot, the cut record stays, and the writer opens the
    /// file again, which finds it and ends its line before the next write (see `cut`).
    fn append(&mut self, chunk: &[u8]) -> std::io::Result<()> {
        let mut bytes = Vec::with_capacity(chunk.len() + 1);
        if self.cut {
            bytes.push(b'\n');
        }
        bytes.extend_from_slice(chunk);
        let before = self.len;
        if let Err(e) = self.file.write_all(&bytes) {
            // What part of it went in is cut back off, where the file allows; what stays is
            // found by the next open (see `cut`).
            if self.file.metadata().is_ok_and(|m| m.len() > before) {
                let _ = self.file.set_len(before);
            }
            return Err(e);
        }
        self.len = before + bytes.len() as u64;
        self.cut = false;
        Ok(())
    }

    /// Rename it to `<service>.log.1` (replacing the one before), in its own directory, and open
    /// a new one in its place.
    fn rotate(self, dir: &Path, service: &str) -> std::io::Result<LogOut> {
        use std::os::fd::AsRawFd;
        let (from, to) = (log_name(service, false)?, log_name(service, true)?);
        // SAFETY: renameat within a directory descriptor this function owns, NUL-terminated names.
        if unsafe { libc::renameat(self.logs.as_raw_fd(), from.as_ptr(), self.logs.as_raw_fd(), to.as_ptr()) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        LogOut::open(dir, service)
    }
}

/// The only writer of one service's log: appends what the queue holds, notes what it dropped,
/// and rotates the file (one older file kept) once it passes [`LOG_ROTATE_BYTES`]. A file that
/// cannot be opened or written still has its queue drained, so no producer waits on it; what
/// could not be written is counted and noted once a write succeeds again. The file is opened
/// in the checkout's log directory only (neither it nor the directory a link to elsewhere).
///
/// Every record is written whole or not at all as far as the file allows: a write that fails
/// part way is cut back off. Where even that fails (the file shrinks only if the filesystem
/// lets it), the cut record is kept and its line ended before anything else is written, so the
/// dropped-output note after it is always a record of its own; that cut record is then the only
/// one in the log not as it was read.
/// Debug builds only: `STACK_TEST_LOG_WRITE_DELAY_MS` in the supervisor's environment delays
/// every record its log writers write, so a test can show what a reader finds while output is
/// still on its way. Stack never sets it (it starts its supervisor with a cleared environment).
#[cfg(debug_assertions)]
fn test_write_delay() {
    static DELAY: std::sync::OnceLock<Option<Duration>> = std::sync::OnceLock::new();
    let delay = DELAY.get_or_init(|| std::env::var("STACK_TEST_LOG_WRITE_DELAY_MS").ok().and_then(|v| v.parse().ok()).map(Duration::from_millis));
    if let Some(delay) = delay {
        std::thread::sleep(*delay);
    }
}

fn write_log(queue: &LogQueue, dir: &Path, service: &str) {
    let open = || LogOut::open(dir, service).ok();
    let mut log = open();
    // Records (and bytes) dropped by the queue or lost to a failed write, not yet noted.
    let mut lost = (0u64, 0u64);
    while let Some(item) = queue.pop() {
        let chunk = match item {
            Queued::Record(r) => r,
            Queued::Dropped { records, bytes } => {
                lost = (lost.0 + records, lost.1 + bytes);
                continue;
            }
            Queued::Written(Written(done)) => {
                // Everything before it was appended above (or counted lost, and noted with the
                // next record).
                let _ = done.try_send(());
                continue;
            }
        };
        #[cfg(debug_assertions)]
        test_write_delay();
        if log.is_none() {
            log = open();
        }
        let record_len = chunk.len() as u64;
        let mut chunk = chunk;
        if lost.0 > 0 {
            let mut noted = dropped_note(lost.0, lost.1);
            noted.extend_from_slice(&chunk);
            chunk = noted;
        }
        let Some(out) = log.as_mut() else {
            lost = (lost.0 + 1, lost.1 + record_len);
            continue;
        };
        if out.append(&chunk).is_err() {
            // Opened again for the next record (a file replaced meanwhile is written fresh), and
            // whether it ends inside a record found again then.
            log = None;
            lost = (lost.0 + 1, lost.1 + record_len);
            continue;
        }
        lost = (0, 0);
        if out.len > LOG_ROTATE_BYTES {
            log = log.take().and_then(|out| out.rotate(dir, service).ok()).or_else(open);
        }
    }
    // Drops after the last record: noted before the writer ends.
    if lost.0 > 0 {
        if log.is_none() {
            log = open();
        }
        if let Some(out) = log.as_mut() {
            let _ = out.append(&dropped_note(lost.0, lost.1));
        }
    }
}

/// Run a readiness command as Stack's own check runs it: `sh` from the service's PATH (none
/// there, and the check cannot run, so the service is not ready).
fn spawn_probe(command: &str, env: &IndexMap<String, String>, cwd: &Path) -> std::io::Result<u32> {
    use std::os::unix::process::CommandExt;
    let shell = match env.get("PATH") {
        Some(path) => std::env::split_paths(path).map(|d| d.join("sh")).find(|p| p.is_file()).ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "no sh on the service's PATH"))?,
        None => PathBuf::from("/bin/sh"),
    };
    let mut sh = std::process::Command::new(shell);
    let parent = std::process::id() as libc::pid_t;
    sh.args(["-c", command])
        .env_clear()
        .envs(env)
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    // SAFETY: child_setup makes only async-signal-safe calls.
    unsafe { sh.pre_exec(move || child_setup(libc::SIGKILL, parent)) };
    let child = sh.spawn()?;
    Ok(child.id())
}

// ---- presets -------------------------------------------------------------------------------

/// What Stack runs for each service preset (as the presets Stack 0.1.x used did, so data they
/// initialised keeps working): the server, its readiness check, the signal that stops it, and
/// whether it keeps data.
pub struct Preset {
    pub name: &'static str,
    /// Its server binary, found on the service's PATH.
    pub server: &'static str,
    pub stop_signal: i32,
    pub keeps_data: bool,
}

pub fn preset(name: &str) -> Option<Preset> {
    let (server, stop_signal, keeps_data) = match name {
        "postgres" => ("postgres", libc::SIGINT, true),
        "redis" => ("redis-server", libc::SIGTERM, true),
        "cockroachdb" => ("cockroach", libc::SIGTERM, true),
        "nats" => ("nats-server", libc::SIGTERM, true),
        "spicedb" => ("spicedb", libc::SIGTERM, true),
        _ => return None,
    };
    let name = match name {
        "postgres" => "postgres",
        "redis" => "redis",
        "cockroachdb" => "cockroachdb",
        "nats" => "nats",
        _ => "spicedb",
    };
    Some(Preset { name, server, stop_signal, keeps_data })
}

/// The ports the 0.1.x presets fixed besides the service's own, by role, which Stack now reserves
/// per checkout (as `<service>.<role>`, see [`secondary_roles`]); these are only the defaults
/// for a service whose reservation is missing.
fn default_secondary(role: &str) -> u16 {
    match role {
        "http" => 8080,
        "monitor" => 8222,
        "spicedb_http" => 8443,
        _ => 9090,
    }
}

const SPICEDB_KEY: &str = "stack-dev-key";

/// The further ports a preset listens on besides its own, by role: each is reserved per
/// checkout, so two checkouts can run the preset at once and a readiness check reaches the
/// checkout's own server.
pub fn secondary_roles(preset: &str) -> &'static [&'static str] {
    match preset {
        "cockroachdb" => &["http"],
        "nats" => &["monitor"],
        "spicedb" => &["http", "metrics"],
        _ => &[],
    }
}

/// A preset service's further ports, by role.
pub type Secondary = IndexMap<String, u16>;

fn role(secondary: &Secondary, preset: &str, role: &str) -> u16 {
    secondary.get(role).copied().unwrap_or_else(|| default_secondary(if preset == "spicedb" && role == "http" { "spicedb_http" } else { role }))
}

/// The connection variables a preset exports for its ports, as the 0.1.x presets did. A project's
/// own `[env]` value for one of them wins.
pub fn preset_exports(preset: &str, port: u16, secondary: &Secondary) -> Vec<(&'static str, String)> {
    let r = |name: &str| role(secondary, preset, name);
    match preset {
        "postgres" => vec![
            ("DATABASE_URL", format!("postgresql://postgres@127.0.0.1:{port}/postgres")),
            ("PGDATABASE", "postgres".into()),
            ("PGHOST", "127.0.0.1".into()),
            ("PGPORT", port.to_string()),
            ("PGUSER", "postgres".into()),
        ],
        "redis" => vec![("REDIS_URL", format!("redis://127.0.0.1:{port}"))],
        "cockroachdb" => vec![
            ("COCKROACH_HOST", format!("127.0.0.1:{port}")),
            ("COCKROACH_URL", format!("postgresql://root@127.0.0.1:{port}/defaultdb?sslmode=disable")),
            ("CRDB_HTTP_PORT", r("http").to_string()),
        ],
        "nats" => vec![
            ("NATS_URL", format!("nats://127.0.0.1:{port}")),
            ("NATS_MONITOR_PORT", r("monitor").to_string()),
            ("NATS_MONITORING_URL", format!("http://127.0.0.1:{}", r("monitor"))),
        ],
        "spicedb" => vec![
            ("SPICEDB_ENDPOINT", format!("127.0.0.1:{port}")),
            ("SPICEDB_HTTP_PORT", r("http").to_string()),
            ("SPICEDB_METRICS_PORT", r("metrics").to_string()),
            ("SPICEDB_PRESHARED_KEY", SPICEDB_KEY.into()),
        ],
        _ => Vec::new(),
    }
}

/// How the supervisor tells a preset's server is ready. Postgres and Redis: their port, since
/// Stack then verifies each through its protocol; the others: the check the 0.1.x presets ran,
/// against this checkout's own ports. NATS's and SpiceDB's `curl -fsS` of their health
/// endpoint is this executable's [`HTTP_PROBE`] mode, so no `curl` is needed; it stays a
/// command run as a probe, so the spec keeps its layout and the check its bound.
pub fn preset_ready(preset: &str, port: u16, secondary: &Secondary) -> Result<Ready> {
    let r = |name: &str| role(secondary, preset, name);
    let healthz = |port: u16| -> Result<Ready> {
        let exe = std::env::current_exe().map_err(|e| StackError::new("start_failed", format!("cannot find the stack executable: {e}")))?;
        Ok(Ready::Command { command: http_probe_command(&exe, port, "/healthz") })
    };
    Ok(match preset {
        "cockroachdb" => Ready::Command { command: format!("cockroach sql --insecure --host=127.0.0.1:{port} -e 'SELECT 1'") },
        "nats" => healthz(r("monitor"))?,
        "spicedb" => healthz(r("http"))?,
        _ => Ready::Port { port },
    })
}

/// The `sh -c` command that runs `exe`'s [`HTTP_PROBE`] mode for `port` and `path`.
fn http_probe_command(exe: &Path, port: u16, path: &str) -> String {
    format!("'{}' {HTTP_PROBE} {port} {path}", exe.to_string_lossy().replace('\'', r"'\''"))
}

/// Whether `GET http://127.0.0.1:<port><path>` answers within `timeout` with a status below 400
/// (a redirect is an answer, never followed, as `curl -fsS` without `-L`) and a body that ended,
/// read to its end as ureq frames it and dropped (memory stays bounded; time is bounded by
/// `timeout`). Loopback only, no proxy whatever the environment names, and no compression asked
/// for. It replaces `curl -fsS` of that URL but is not the same check: ureq 3.5 reads the
/// response, and where ureq gives up or accepts, so does this (a response head over ureq's
/// size limit fails, for one, where curl took it). These are the known body-handling
/// differences, accepted, each pinned by a test whose name ends in `_known_difference`; the list
/// is not a complete account of how the two differ:
///
/// - a body labelled `Content-Encoding: gzip` unasked, complete but not gzip, fails here and
///   passed curl: ureq decodes such a body whatever was asked, and has no setting to stop it;
/// - a chunked body that closes after its final `0` chunk line but before the blank line that
///   ends it passes here and failed curl (exit 18): ureq takes the chunk terminator as complete;
/// - a body framed by the connection's close that ends in a reset passes here and failed curl
///   (exit 56): ureq takes a reset for the close.
fn http_ready(port: u16, path: &str, timeout: Duration) -> std::result::Result<(), String> {
    if !path.starts_with('/') {
        return Err(format!("{path:?} is not an absolute path"));
    }
    let url = format!("http://127.0.0.1:{port}{path}");
    let timed_out = || format!("{url}: no complete answer within {}ms", timeout.as_millis());
    // As for registry requests (see `oci::Client`): no proxy, no redirects, statuses read here.
    let config = ureq::Agent::config_builder()
        .max_redirects(0)
        .http_status_as_error(false)
        .proxy(None)
        .accept_encoding(ureq::config::AutoHeaderValue::None)
        .timeout_global(Some(timeout))
        .build();
    let agent = ureq::Agent::new_with_config(config);
    let response = agent.get(&url).call().map_err(|e| match e {
        ureq::Error::Timeout(_) => timed_out(),
        e => format!("{url}: {e}"),
    })?;
    let status = response.status().as_u16();
    if status >= 400 {
        return Err(format!("{url}: the server answered HTTP {status}"));
    }
    std::io::copy(&mut response.into_body().into_reader(), &mut std::io::sink()).map_err(|e| match e.get_ref().and_then(|e| e.downcast_ref::<ureq::Error>()) {
        Some(ureq::Error::Timeout(_)) => timed_out(),
        _ => format!("{url}: {e}"),
    })?;
    Ok(())
}

/// `stack __http-probe <port> <path>`: exits 0 when [`http_ready`] passes, else 1 with why on
/// stderr (2 for a usage error).
pub fn main_http_probe(args: &[std::ffi::OsString]) -> i32 {
    let [port, path] = args else {
        eprintln!("usage: stack {HTTP_PROBE} <port> <path>");
        return 2;
    };
    let (Some(port), Some(path)) = (port.to_str().and_then(|p| p.parse::<u16>().ok()), path.to_str()) else {
        eprintln!("usage: stack {HTTP_PROBE} <port> <path>");
        return 2;
    };
    // The bound the supervisor gives the check (it kills the probe then), as curl had.
    match http_ready(port, path, READY_CMD_TIMEOUT) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("stack: {e}");
            1
        }
    }
}

/// The server's arguments for `data_dir` and its ports, as the 0.1.x presets ran it.
fn server_args(preset: &str, data_dir: &str, port: u16, secondary: &Secondary) -> Vec<String> {
    let s = |v: &[&str]| v.iter().map(|a| a.to_string()).collect::<Vec<_>>();
    let r = |name: &str| role(secondary, preset, name);
    let port_s = port.to_string();
    match preset {
        // `-k ""`: no Unix socket, only TCP on loopback.
        "postgres" => s(&["-D", data_dir, "-p", &port_s, "-h", "127.0.0.1", "-k", ""]),
        "redis" => s(&["--bind", "127.0.0.1", "--port", &port_s, "--dir", data_dir, "--appendonly", "yes"]),
        "cockroachdb" => vec![
            "start-single-node".into(),
            "--insecure".into(),
            format!("--store={data_dir}"),
            format!("--listen-addr=127.0.0.1:{port}"),
            format!("--http-addr=127.0.0.1:{}", r("http")),
        ],
        "nats" => s(&["--addr", "127.0.0.1", "--port", &port_s, "--http_port", &r("monitor").to_string(), "--jetstream", "--store_dir", data_dir]),
        _ => vec![
            "serve".into(),
            "--grpc-addr".into(),
            format!("127.0.0.1:{port}"),
            "--http-addr".into(),
            format!("127.0.0.1:{}", r("http")),
            "--http-enabled".into(),
            "--metrics-addr".into(),
            format!("127.0.0.1:{}", r("metrics")),
            "--grpc-preshared-key".into(),
            SPICEDB_KEY.into(),
            "--datastore-engine".into(),
            "memory".into(),
        ],
    }
}

/// The version of the preset's server first on PATH, from its version output
/// (`postgres (PostgreSQL) 17.12`, `Redis server v=8.10.3`, `Valkey server v=8.1.12`,
/// `Build Tag: v25.4.20`, `nats-server: v2.15.3`, `spicedb v1.57.1`), and whether that output
/// names Valkey (the redis preset's server in the native runtime).
fn server_version(p: &Preset) -> std::result::Result<(String, bool), String> {
    let args: &[&str] = match p.name {
        "cockroachdb" | "spicedb" => &["version"],
        _ => &["--version"],
    };
    // Bounded by this thread's deadline and cancellation, which only a warm has (see `WARM_ARG`).
    let out = crate::process::output(std::process::Command::new(p.server).args(args))
        .map_err(|e| format!("cannot run {}: {e}", p.server))?;
    let text = String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    let version = parse_version(&text).ok_or_else(|| format!("cannot read a version from `{} {}`: {:?}", p.server, args.join(" "), text.trim()))?;
    Ok((version, is_valkey(&text)))
}

/// Whether a server's version output is Valkey's (`Valkey server v=8.1.12 sha=...`).
fn is_valkey(text: &str) -> bool {
    text.contains("Valkey server")
}

/// The first dotted version number in `text` (`17.12`, `8.10.3`), without a leading `v`.
pub fn parse_version(text: &str) -> Option<String> {
    text.split(|c: char| c.is_whitespace() || c == '=' || c == ',').map(|w| w.trim_start_matches('v')).find_map(|word| {
        let mut parts = word.split('.');
        let major = parts.next()?;
        let numeric = |p: &str| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit());
        let rest: Vec<&str> = parts.collect();
        (numeric(major) && !rest.is_empty() && rest.iter().all(|p| numeric(p))).then(|| word.to_string())
    })
}

/// The major component of the first version number in `text`.
pub fn parse_major(text: &str) -> Option<String> {
    parse_version(text).and_then(|v| v.split('.').next().map(str::to_string))
}

/// What a fresh data directory of `p` records, `<preset>:<major>`, by the version of the server
/// on PATH; for the redis preset run by Valkey, `redis:valkey-<major>`, so data Redis wrote is
/// never taken for Valkey's. A server whose version is not exactly the pinned one is an error
/// (see [`init_data`]).
fn preset_marker(p: &Preset, pinned: Option<&str>) -> std::result::Result<String, String> {
    let (version, valkey) = server_version(p)?;
    if let Some(pinned) = pinned.filter(|v| parse_version(v).as_deref() == Some(*v)) {
        if version != pinned {
            return Err(format!(
                "the {} this service found is version {version}, but stack.lock pins {pinned}: the pinned release is not first on the service's PATH, so another release was found. Run `stack install`, then `stack up`",
                p.server
            ));
        }
    }
    Ok(marker_for(p.name, &version, valkey))
}

/// The marker of preset `name`'s data for a server of `version` (Valkey's when `valkey`).
fn marker_for(name: &str, version: &str, valkey: bool) -> String {
    let major = version.split('.').next().unwrap_or_default();
    if name == "redis" && valkey {
        format!("redis:valkey-{major}")
    } else {
        format!("{name}:{major}")
    }
}

/// Why `stored`, the marker of existing data, is data Redis wrote that the Valkey whose marker is
/// `marker` must not open, with what to do about it; `None` for anything else.
fn written_by_redis(data_dir: &Path, stored: &str, marker: &str) -> Option<String> {
    let redis_major = stored.strip_prefix("redis:").filter(|m| !m.is_empty() && m.bytes().all(|b| b.is_ascii_digit()))?;
    let valkey_major = marker.strip_prefix("redis:valkey-")?;
    Some(format!(
        "the redis data in {dir} was written by Redis {redis_major} (stored {stored}). The redis preset now runs Valkey {valkey_major}, which cannot read data files written by Redis 7.4 and later, so it was not started. Your data has not been changed. If it is disposable (a cache, test data), reset it: run `stack down --purge`, then `stack up`. To keep it, convert it by hand: start the Redis release that wrote it on this directory, run `CONFIG SET aof-use-rdb-preamble no` and then `BGREWRITEAOF` so its append-only file holds plain commands, stop it, and replace {stored} with {marker} in the version marker in {dir} (hash-field expiry and vector sets cannot be converted)",
        dir = data_dir.display()
    ))
}

/// Make `data_dir` hold `p`'s data for the server on PATH, as the 0.1.x presets did: a fresh
/// directory is initialised (Postgres: a copy of the template for this server and environment
/// under `templates`, see [`crate::pgtemplate`], else `initdb -U postgres --auth=trust`, into a
/// sibling directory renamed into place, so a failed one leaves nothing half made) and records
/// the preset and major version; existing data must record the same, or it is refused, kept as
/// it is. A server whose version is not exactly the pinned one (the pinned release's install
/// was not found on the service's PATH, so another release was) initialises and opens nothing.
/// The version is read from either marker file ([`read_version_marker`]) and a fresh one written
/// to [`STACK_VERSION_FILE`]. Redis data refused by Valkey (see [`written_by_redis`]) is left as
/// it is.
pub fn init_data(p: &Preset, data_dir: &Path, pinned: Option<&str>, templates: Option<&Path>) -> std::result::Result<(), String> {
    let marker = preset_marker(p, pinned)?;
    let fresh = match fs::read_dir(data_dir) {
        Ok(mut entries) => entries.next().is_none(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
        Err(e) => return Err(format!("cannot read {}: {e}", data_dir.display())),
    };
    if !fresh {
        return match read_version_marker(data_dir)? {
            Some(stored) if stored == marker => Ok(()),
            Some(stored) => Err(written_by_redis(data_dir, &stored, &marker).unwrap_or_else(|| {
                format!("incompatible {} data in {} (stored {stored}, current {marker}); migrate or reset it explicitly", p.name, data_dir.display())
            })),
            None => Err(format!("data in {} was not initialized completely; inspect it and migrate or reset it explicitly", data_dir.display())),
        };
    }
    let parent = data_dir.parent().ok_or_else(|| format!("{} has no parent directory", data_dir.display()))?;
    fs::create_dir_all(parent).map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
    if p.name != "postgres" {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new().recursive(true).mode(0o700).create(data_dir).map_err(|e| format!("cannot create {}: {e}", data_dir.display()))?;
        return fs::write(data_dir.join(STACK_VERSION_FILE), &marker).map_err(|e| format!("cannot write {}: {e}", data_dir.display()));
    }
    let staging = tempfile::Builder::new().prefix(".stack-init-").tempdir_in(parent).map_err(|e| format!("cannot create a directory in {}: {e}", parent.display()))?;
    let target = staging.path().join("data");
    let env = crate::pgtemplate::process_env();
    for note in crate::pgtemplate::make(templates, &marker, &target, &env)? {
        eprintln!("stack: {note}");
    }
    if data_dir.exists() {
        // Empty, as checked above.
        fs::remove_dir(data_dir).map_err(|e| format!("cannot replace {}: {e}", data_dir.display()))?;
    }
    fs::rename(&target, data_dir).map_err(|e| format!("cannot move the new cluster to {}: {e}", data_dir.display()))
}

/// `stack __preset <preset> <data dir> <port> [<pinned version>|-] [<role>=<port>...]`:
/// initialise the data if needed and become the preset's server. Errors go to stderr, which is
/// the service's log.
pub fn main_preset(args: &[std::ffi::OsString]) -> i32 {
    use std::os::unix::process::CommandExt;
    let usage = || {
        eprintln!("usage: stack {PRESET} <preset> <data dir> <port> [<pinned version>|-] [<role>=<port>...] [{TEMPLATES_ARG}<dir>] [{MARKER_ARG}] [{BIN_ARG}<dir>] [{WARM_ARG}<ms>,<parent pid>]");
        2
    };
    let [preset_name, data_dir, port, rest @ ..] = args else { return usage() };
    // The warm argument never stands where a pin may: one there would be dropped, and the
    // service started.
    if rest.first().is_some_and(|p| std::os::unix::ffi::OsStrExt::as_bytes(p.as_os_str()).starts_with(WARM_ARG.as_bytes())) {
        return usage();
    }
    let pinned = rest.first().and_then(|p| p.to_str()).filter(|p| *p != "-" && !p.contains('='));
    let mut secondary = Secondary::new();
    let mut templates = None;
    let mut warm = None;
    let mut bin = None;
    for arg in rest.iter().skip(1) {
        // TEMPORARY: accepted and ignored until 0.3.0, for a supervisor spec Stack 0.1.x wrote.
        if arg == MARKER_ARG {
            continue;
        }
        if let Some(dir) = arg.to_str().and_then(|a| a.strip_prefix(BIN_ARG)) {
            bin = Some(PathBuf::from(dir));
            continue;
        }
        if let Some(dir) = arg.to_str().and_then(|a| a.strip_prefix(TEMPLATES_ARG)) {
            templates = Some(PathBuf::from(dir));
            continue;
        }
        if let Some(value) = arg.to_str().and_then(|a| a.strip_prefix(WARM_ARG)) {
            match (warm, parse_warm(value)) {
                (None, Ok(parsed)) => warm = Some(parsed),
                (Some(_), _) => {
                    eprintln!("stack: {WARM_ARG} given twice");
                    return 2;
                }
                (None, Err(e)) => {
                    eprintln!("stack: {WARM_ARG}{value}: {e}");
                    return 2;
                }
            }
            continue;
        }
        let Some((role, port)) = arg.to_str().and_then(|a| a.split_once('=')) else { return usage() };
        let Ok(port) = port.parse::<u16>() else { return usage() };
        secondary.insert(role.to_string(), port);
    }
    let Some(p) = preset_name.to_str().and_then(preset) else {
        eprintln!("stack: unknown preset {preset_name:?}");
        return 2;
    };
    let Some(port) = port.to_str().and_then(|p| p.parse::<u16>().ok()) else {
        eprintln!("stack: invalid port {port:?}");
        return 2;
    };
    let p = match bin.as_deref() {
        None => p,
        Some(bin) => match from_entry(p, bin, std::env::var_os("PATH").as_deref()) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("stack: {e}");
                return 1;
            }
        },
    };
    if let Some((budget, parent)) = warm {
        return warm_template(&p, pinned, templates.as_deref(), budget, parent);
    }
    let dir = PathBuf::from(data_dir);
    if let Err(e) = init_data(&p, &dir, pinned, templates.as_deref()) {
        eprintln!("stack: {e}");
        return 1;
    }
    let err = std::process::Command::new(p.server).args(server_args(p.name, &dir.to_string_lossy(), port, &secondary)).exec();
    eprintln!("stack: cannot run {}: {err}", p.server);
    127
}

/// How `stack __preset` is told where Postgres templates are kept (see [`crate::pgtemplate`]).
pub const TEMPLATES_ARG: &str = "templates=";
/// Appended to a preset's argv ([`preset_argv`] with `bin`): the
/// absolute `bin` directory of the store entry the service runs, which the preset's programs
/// are run from and nowhere else (see [`from_entry`]).
pub const BIN_ARG: &str = "bin=";

/// The programs a preset runs besides its server: Postgres's `initdb`, found beside it.
fn helpers(preset: &str) -> &'static [&'static str] {
    match preset {
        "postgres" => &["initdb"],
        _ => &[],
    }
}

/// `p` running its server from the store entry directory `bin` by absolute path, once `bin`
/// holds the server and each of its [`helpers`], and is first on `path` (the service's `PATH`,
/// where a helper is looked up, so it is found there and nowhere else). A program missing from
/// the entry is refused, naming the entry and the file: nothing is looked up elsewhere.
fn from_entry(p: Preset, bin: &Path, path: Option<&std::ffi::OsStr>) -> std::result::Result<Preset, String> {
    if !bin.is_absolute() {
        return Err(format!("{BIN_ARG}{} is not an absolute directory", bin.display()));
    }
    for program in std::iter::once(p.server).chain(helpers(p.name).iter().copied()) {
        let file = bin.join(program);
        if !fs::metadata(&file).is_ok_and(|m| m.is_file()) {
            return Err(format!(
                "the store entry {} has no bin/{program}, which the {} preset runs, so the service was not started; run `stack install` (an entry that still lacks it is not a build Stack can run)",
                bin.parent().unwrap_or(bin).display(),
                p.name
            ));
        }
        // A file without an execute bit is not found by a lookup on `path`, which would go on
        // to the next directory: refuse it here, so another install's program is never run.
        if !crate::hash::is_executable(&file) {
            return Err(format!(
                "bin/{program} in the store entry {} is not executable, so the {} preset cannot run it and the service was not started; run `stack install` (an entry that still has it so is not a build Stack can run)",
                bin.parent().unwrap_or(bin).display(),
                p.name
            ));
        }
    }
    let first = path.and_then(|path| std::env::split_paths(path).next());
    if first.as_deref() != Some(bin) {
        return Err(format!("the service's PATH does not start with {}, the store entry it runs; run `stack up` again", bin.display()));
    }
    // This process execs the server soon after: the name lives as long as it needs to.
    let server: &'static str = Box::leak(bin.join(p.server).to_string_lossy().into_owned().into_boxed_str());
    Ok(Preset { server, ..p })
}
// TEMPORARY: removed in 0.3.0, once no supervisor spec Stack 0.1.x wrote can still be run.
/// What Stack 0.1.x appended to a preset's argv on its native runtime, when a fresh data
/// directory could record its version in either file. [`STACK_VERSION_FILE`] is now the only
/// one written: the argument is accepted and ignored, and never written.
pub const MARKER_ARG: &str = "marker=stack";
/// Appended to a Postgres service's [`preset_argv`] (`stack install`) as `warm=<ms>,<pid>`: a
/// budget in milliseconds and the pid of the install that runs it. Build the template the
/// service's first start would clone, in the environment and working directory it starts with,
/// and print what became of it ([`crate::pgtemplate::Warmed`], one JSON line) instead of
/// starting it. The data directory is not touched. The helper bounds itself: by the budget, and
/// by its parent: a parent that is not that install, before any work or at any check after (it
/// died, and another adopted the helper), stops it as a cancellation does. Either kills the
/// version probe or `initdb` with its process group, and nothing is published after the check
/// before the rename that publishes. A build that had passed that check may still be renamed
/// into place as its install dies: a complete template, which a start checks before cloning.
pub const WARM_ARG: &str = "warm=";

/// The longest budget a warm accepts (install gives at most 60 seconds).
const WARM_MAX: Duration = Duration::from_secs(600);

/// How often a warm checks that its parent is still the install that started it.
const WARM_PARENT_CHECK: Duration = Duration::from_millis(50);

/// `<ms>,<pid>` of [`WARM_ARG`]: a budget between 1 ms and [`WARM_MAX`], and a pid. Pid 1 is an
/// install that is its PID namespace's init (a container's entrypoint): the helper cannot see it
/// end, and need not, as everything in the namespace is killed when its init exits. No other
/// install is told pid 1, so a helper adopted by init still sees its parent change.
fn parse_warm(value: &str) -> std::result::Result<(Duration, libc::pid_t), String> {
    let (ms, pid) = value.split_once(',').ok_or("expected <ms>,<parent pid>")?;
    let ms: u64 = ms.parse().map_err(|_| format!("the budget {ms:?} is not a number of milliseconds"))?;
    let budget = Duration::from_millis(ms);
    if budget.is_zero() || budget > WARM_MAX {
        return Err(format!("the budget must be between 1 ms and {} s", WARM_MAX.as_secs()));
    }
    let pid: libc::pid_t = pid.parse().ok().filter(|p| *p > 0).ok_or_else(|| format!("{pid:?} is not a parent pid"))?;
    Ok((budget, pid))
}

/// `stack __preset postgres ... warm=<ms>,<pid>`: see [`WARM_ARG`].
fn warm_template(p: &Preset, pinned: Option<&str>, templates: Option<&Path>, budget: Duration, parent: libc::pid_t) -> i32 {
    let Some(templates) = templates.filter(|_| p.name == "postgres") else {
        eprintln!("stack: {WARM_ARG} builds a Postgres template and needs {TEMPLATES_ARG}<dir>");
        return 2;
    };
    // SAFETY: getppid has no preconditions.
    if unsafe { libc::getppid() } != parent {
        eprintln!("stack: the install that started this warm (pid {parent}) has ended; nothing was built");
        return 1;
    }
    let cancel = crate::process::Cancel::new();
    let orphaned = cancel.clone();
    std::thread::spawn(move || loop {
        std::thread::sleep(WARM_PARENT_CHECK);
        // SAFETY: as above.
        if unsafe { libc::getppid() } != parent {
            orphaned.cancel();
            return;
        }
    });
    let _deadline = crate::process::deadline_scope(Some(Instant::now() + budget));
    let _cancel = crate::process::cancellation_scope(Some(cancel));
    let env = crate::pgtemplate::process_env();
    // A version probe its deadline or its parent's exit killed is said as stopped, whatever it
    // wrote first: a version it printed before it hung is no reason to go on past the budget.
    let marker = preset_marker(p, pinned);
    let marker = crate::pgtemplate::stopped().map_or(marker, Err);
    match marker.and_then(|marker| crate::pgtemplate::warm(templates, &marker, &env)) {
        Ok(warmed) => {
            println!("{}", serde_json::to_string(&warmed).expect("the outcome serializes"));
            0
        }
        Err(e) => {
            eprintln!("stack: {e}");
            1
        }
    }
}

/// The argv the supervisor runs for a preset service. `templates`: where Stack keeps Postgres
/// templates, passed to a Postgres service; `bin`: the store entry directory the preset's
/// programs are run from, and only from ([`BIN_ARG`]), when given.
pub fn preset_argv(preset: &str, data_dir: &Path, port: u16, pinned: Option<&str>, secondary: &Secondary, templates: Option<&Path>, bin: Option<&Path>) -> Result<Vec<String>> {
    let exe = std::env::current_exe().map_err(|e| StackError::new("start_failed", format!("cannot find the stack executable: {e}")))?;
    let mut argv = vec![exe.to_string_lossy().into_owned(), PRESET.into(), preset.into(), data_dir.to_string_lossy().into_owned(), port.to_string()];
    argv.push(pinned.unwrap_or("-").to_string());
    argv.extend(secondary.iter().map(|(role, port)| format!("{role}={port}")));
    if let Some(dir) = templates.filter(|_| preset == "postgres") {
        argv.push(format!("{TEMPLATES_ARG}{}", dir.display()));
    }
    if let Some(bin) = bin {
        argv.push(format!("{BIN_ARG}{}", bin.display()));
    }
    Ok(argv)
}

// ---- data directories ----------------------------------------------------------------------

/// Where a preset service of the checkout at `root` keeps its data when nothing recorded one:
/// `<state>/data/<checkout key>/<service>`, keyed by the path as 0.1.x's were, so a checkout
/// recreated at a path finds (and moves aside) its predecessor's data.
pub fn new_data_dir(state: &Path, root: &Path, service: &str) -> PathBuf {
    state.join("data").join(crate::state::project_key(root)).join(service)
}

/// mise's state directory, as mise finds it.
pub(crate) fn mise_state_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("MISE_STATE_DIR").filter(|d| !d.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    if let Some(xdg) = std::env::var_os("XDG_STATE_HOME").map(PathBuf::from).filter(|p| p.is_absolute()) {
        return Some(xdg.join("mise"));
    }
    std::env::var_os("HOME").filter(|h| !h.is_empty()).map(|h| PathBuf::from(h).join(".local/state/mise"))
}

/// The data directory mise's preset kept for `service` of the checkout at `root`, when it
/// exists: `<mise state>/daemons/<hash>/data/<service>`, where `<hash>/state.json` names `root`.
pub fn legacy_data_dir(root: &Path, service: &str) -> Option<PathBuf> {
    let daemons = mise_state_dir()?.join("daemons");
    let wanted = root.to_string_lossy();
    for entry in fs::read_dir(&daemons).ok()?.flatten() {
        let Ok(Some(bytes)) = read_regular(&entry.path().join("state.json")) else { continue };
        let Ok(v) = serde_json::from_slice::<serde_json::Value>(&bytes) else { continue };
        if v["root"].as_str() == Some(wanted.as_ref()) {
            let dir = entry.path().join("data").join(service);
            if dir.exists() {
                return Some(dir);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::os::unix::process::CommandExt;

    #[test]
    fn a_warm_argument_in_the_pin_slot_is_refused_however_it_is_encoded() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        for first in [OsString::from("warm=60000,4242"), OsString::from_vec(b"warm=\xff".to_vec())] {
            let args = [OsString::from("postgres"), OsString::from("/nonexistent/data"), OsString::from("5432"), first];
            assert_eq!(main_preset(&args), 2, "usage, before any probe or data directory");
        }
        assert!(!Path::new("/nonexistent/data").exists());
    }

    #[test]
    fn a_warm_argument_needs_a_bounded_budget_and_a_parent() {
        assert_eq!(parse_warm("60000,4242"), Ok((Duration::from_secs(60), 4242)));
        assert_eq!(parse_warm("600000,4242").map(|w| w.0), Ok(WARM_MAX));
        // An install that is its namespace's init.
        assert_eq!(parse_warm("60000,1"), Ok((Duration::from_secs(60), 1)));
        for bad in ["", "60000", "x,4242", "-1,4242", "0,4242", "600001,4242", "18446744073709551616,4242", "60000,", "60000,0", "60000,-5", "60000,x"] {
            assert!(parse_warm(bad).is_err(), "{bad:?} is refused");
        }
    }

    type SeamHook = Box<dyn FnMut(&str)>;

    thread_local! {
        /// Run at each named point of a recovering shutdown (see `seam`).
        static EVIDENCE_SEAM: RefCell<Option<SeamHook>> = RefCell::new(None);
    }

    pub(super) fn at_evidence_seam(at: &'static str) {
        EVIDENCE_SEAM.with(|seam| {
            if let Some(hook) = seam.borrow_mut().as_mut() {
                hook(at);
            }
        });
    }

    /// A spec and state of the checkout at `project` with `token`: `web` asked to run, its
    /// process (if any) and the supervisor's as given, and the state naming its checkout.
    fn record(project: &str, token: &str, process: Option<Proc>, supervisor: Option<Proc>, applied: u64) -> (Spec, State) {
        let service = ServiceSpec {
            argv: vec!["true".into()],
            env: IndexMap::new(),
            cwd: PathBuf::from("/"),
            port: 20001,
            ready: Ready::Spawned,
            stop_signal: libc::SIGTERM,
            data_dir: None,
            retries: 0,
            want: true,
            start_seq: 1,
            store_leases: Vec::new(),
        };
        let spec = Spec { revision: applied.max(1), shutdown: false, project: Some(project.into()), project_at: Default::default(), token: Some(token.into()), services: IndexMap::from([("web".to_string(), service)]) };
        let instance = Instance {
            status: if process.is_some() { "running" } else { "stopped" }.into(),
            group: process.as_ref().map(|p| p.pid),
            process,
            port: 20001,
            data_dir: None,
            stop_signal: libc::SIGTERM,
            started_at_ms: 0,
            exit: None,
            restarts: 0,
        };
        let state = State {
            supervisor,
            applied,
            services: IndexMap::from([("web".to_string(), instance)]),
            project: Some(project.into()),
            token: Some(token.into()),
        };
        (spec, state)
    }

    fn write(dir: &Path, (spec, state): &(Spec, State)) {
        fs::write(spec_path(dir), serde_json::to_vec(spec).unwrap()).unwrap();
        fs::write(state_path(dir), serde_json::to_vec(state).unwrap()).unwrap();
    }

    fn files(dir: &Path) -> (Vec<u8>, Vec<u8>) {
        (fs::read(spec_path(dir)).unwrap(), fs::read(state_path(dir)).unwrap())
    }

    /// A child in a process group of its own: `sleep`, or one that ignores SIGHUP.
    fn child(ignore_hup: bool) -> std::process::Child {
        let script = if ignore_hup { "trap '' HUP; exec sleep 30" } else { "exec sleep 30" };
        let child = std::process::Command::new("sh").args(["-c", script]).process_group(0).spawn().unwrap();
        std::thread::sleep(Duration::from_millis(50));
        child
    }

    fn stop(mut child: std::process::Child) -> bool {
        let alive = child.try_wait().unwrap().is_none();
        let _ = child.kill();
        let _ = child.wait();
        alive
    }

    fn mine() -> (Vec<String>, PathBuf) {
        (vec!["web".to_string()], PathBuf::from("/checkouts/mine"))
    }

    /// Run a recovering shutdown of `/checkouts/mine` with `at` swapping in `foreign`.
    fn recover_swapping(dir: &Path, at: &'static str, foreign: (Spec, State)) -> Result<()> {
        let target = dir.to_path_buf();
        let mut foreign = Some(foreign);
        EVIDENCE_SEAM.with(|seam| {
            *seam.borrow_mut() = Some(Box::new(move |point| {
                if point == at {
                    if let Some(foreign) = foreign.take() {
                        write(&target, &foreign);
                    }
                }
            }))
        });
        let (asked, project) = mine();
        let result = shutdown_accounted(dir, &Expected { project: &project, token: "mine-token", asked: &asked });
        EVIDENCE_SEAM.with(|seam| *seam.borrow_mut() = None);
        result
    }

    fn refused(result: Result<()>, at: &str) {
        let e = result.expect_err(at);
        assert_eq!(e.code, "state_invalid", "{at}: {e:?}");
        assert!(e.message.contains("not this checkout's") || e.message.contains("does not name this checkout") || e.message.contains("was replaced"), "{at}: {e:?}");
    }

    #[test]
    fn records_are_written_versioned_and_unversioned_ones_read_as_before() {
        let dir = tempfile::tempdir().unwrap();
        let (spec, state) = record("/checkouts/mine", "mine-token", None, None, 3);
        // Unversioned, as Stack 0.1.24 and its supervisors (still running after an upgrade) write.
        write(dir.path(), &(spec.clone(), state.clone()));
        assert_eq!(read_spec(dir.path()).unwrap(), Some(spec.clone()));
        assert_eq!(read_state(dir.path()).unwrap(), Some(state.clone()));
        assert_eq!(read_spec_identified(dir.path()).unwrap().0, spec);
        // What this Stack writes says its version first, and reads back as it was.
        write_state(dir.path(), &state).unwrap();
        let written: serde_json::Value = serde_json::from_slice(&fs::read(state_path(dir.path())).unwrap()).unwrap();
        assert_eq!(written.as_object().unwrap().keys().next().map(String::as_str), Some("schema_version"));
        assert_eq!(written["schema_version"], 1);
        assert_eq!(read_state(dir.path()).unwrap(), Some(state.clone()));
        let bytes = record_bytes(&spec);
        assert_eq!(parse_record::<Spec>(&spec_path(dir.path()), &bytes).unwrap(), spec);
        // A field this Stack does not know, at its version, is ignored, as a reader of an older
        // release ignores `schema_version` and any field added since.
        let mut extra: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        extra["added_later"] = serde_json::json!({ "x": 1 });
        assert_eq!(parse_record::<Spec>(&spec_path(dir.path()), extra.to_string().as_bytes()).unwrap(), spec);
    }

    #[test]
    fn a_spec_with_store_leases_is_never_read_by_a_supervisor_that_would_ignore_them() {
        let dir = tempfile::tempdir().unwrap();
        let (mut spec, state) = record("/checkouts/mine", "mine-token", None, None, 3);
        // Without leases (every default-path spec): written exactly as before.
        let plain: serde_json::Value = serde_json::from_slice(&record_bytes(&spec)).unwrap();
        assert_eq!(plain["schema_version"], 1);
        assert!(plain["services"]["web"].get("store_leases").is_none());
        let state_written: serde_json::Value = serde_json::from_slice(&record_bytes(&state)).unwrap();
        assert_eq!(state_written["schema_version"], 1, "a state never needs more");
        // With leases: a version a reader of version 1 (Stack 0.1.25 to 0.1.28, and this one before
        // leases) refuses, so its supervisor never applies, or acknowledges, the change.
        spec.services["web"].store_leases = vec![crate::runtime::store::LeaseTarget {
            store: PathBuf::from("/store"),
            tool: "tool".into(),
            version: "1.0.0".into(),
            name: format!("macos-arm64-{}", "a".repeat(16)),
            key: "a".repeat(64),
        }];
        let bytes = record_bytes(&spec);
        let leased: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(leased["schema_version"], 2);
        let path = spec_path(dir.path());
        let e = check_schema_upto(&path, &leased, 1).unwrap_err();
        assert!(e.code == "state_invalid" && e.message.contains("written by a newer Stack"), "{e:?}");
        check_schema_upto(&path, &plain, 1).unwrap();
        // This Stack reads both.
        assert_eq!(parse_record::<Spec>(&path, &bytes).unwrap(), spec);
    }

    #[test]
    fn a_record_of_a_newer_schema_is_refused_and_nothing_is_written_over_it_or_forgotten() {
        let dir = tempfile::tempdir().unwrap();
        let (spec, state) = record("/checkouts/mine", "mine-token", None, None, 3);
        let newer = |bytes: Vec<u8>| {
            let mut v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            v["schema_version"] = serde_json::json!(SCHEMA_VERSION + 1);
            serde_json::to_vec(&v).unwrap()
        };
        let (spec_bytes, state_bytes) = (newer(record_bytes(&spec)), newer(record_bytes(&state)));
        fs::write(spec_path(dir.path()), &spec_bytes).unwrap();
        fs::write(state_path(dir.path()), record_bytes(&state)).unwrap();
        let e = read_spec(dir.path()).unwrap_err();
        assert_eq!(e.code, "state_invalid");
        assert!(e.message.contains("written by a newer Stack") && e.message.contains(&format!("schema_version {}", SCHEMA_VERSION + 1)), "{e:?}");
        assert!(read_spec_identified(dir.path()).is_err());
        // A change is refused before anything is written; nothing is forgotten either.
        assert_eq!(apply(dir.path(), |s| s.shutdown = true).unwrap_err().code, "state_invalid");
        assert_eq!(fs::read(spec_path(dir.path())).unwrap(), spec_bytes);
        assert!(!forget(dir.path()) && dir.path().exists());

        // The same for a newer state: never read as "nothing runs".
        fs::write(spec_path(dir.path()), record_bytes(&spec)).unwrap();
        fs::write(state_path(dir.path()), &state_bytes).unwrap();
        assert_eq!(read_state(dir.path()).unwrap_err().code, "state_invalid");
        assert_eq!(apply(dir.path(), |s| s.shutdown = true).unwrap_err().code, "state_invalid");
        assert_eq!(super::stop(dir.path(), &["web".to_string()]).unwrap_err().code, "state_invalid");
        assert_eq!(fs::read(state_path(dir.path())).unwrap(), state_bytes);
        let unresolved = unresolved(dir.path());
        assert!(unresolved.len() == 1 && unresolved[0]["reason"].as_str().unwrap().contains("newer Stack"), "{unresolved:?}");
        assert!(!forget(dir.path()) && dir.path().exists());

        // A version that is no version at all is refused too.
        for bad in [serde_json::json!(0), serde_json::json!("1"), serde_json::json!(-1), serde_json::json!(1.5)] {
            let mut v: serde_json::Value = serde_json::from_slice(&record_bytes(&state)).unwrap();
            v["schema_version"] = bad.clone();
            let e = parse_record::<State>(&state_path(dir.path()), v.to_string().as_bytes()).unwrap_err();
            assert!(e.code == "state_invalid" && e.message.contains("schema_version must be a positive integer"), "{bad}: {e:?}");
        }
        assert_eq!(parse_record::<State>(&state_path(dir.path()), b"[]").unwrap_err().code, "state_invalid");
    }

    #[test]
    fn a_recovering_shutdown_never_acts_on_a_record_swapped_in_after_its_spec_check() {
        // Swapped in after the spec was checked and before the state is read: the other
        // checkout's live supervisor must not be signalled, nor its files touched.
        for point in ["evidence", "after_spec_check"] {
            let dir = tempfile::tempdir().unwrap();
            write(dir.path(), &record("/checkouts/mine", "mine-token", None, None, 1));
            let theirs = child(false);
            let foreign = record("/checkouts/theirs", "their-token", None, Proc::observe(theirs.id()), 1);
            let result = recover_swapping(dir.path(), point, foreign.clone());
            let after = files(dir.path());
            refused(result, point);
            assert!(stop(theirs), "{point}: the other checkout's supervisor was signalled");
            write(tempfile::tempdir().unwrap().path(), &foreign);
            assert_eq!(after, (serde_json::to_vec(&foreign.0).unwrap(), serde_json::to_vec(&foreign.1).unwrap()), "{point}: its files changed");
        }
    }

    #[test]
    fn a_recovering_shutdown_never_writes_over_a_record_swapped_in_while_it_waits_for_the_acknowledgement() {
        // This checkout's supervisor is alive (it ignores the SIGHUP, so it never acknowledges);
        // while it is waited for, another checkout's record is put in place: a dead supervisor,
        // no services running and an older revision, which a settle would overwrite.
        let dir = tempfile::tempdir().unwrap();
        let ours = child(true);
        write(dir.path(), &record("/checkouts/mine", "mine-token", None, Proc::observe(ours.id()), 1));
        let foreign = record("/checkouts/theirs", "their-token", None, None, 1);
        let result = recover_swapping(dir.path(), "ack_poll", foreign.clone());
        let after = files(dir.path());
        stop(ours);
        refused(result, "ack_poll");
        assert_eq!(after, (serde_json::to_vec(&foreign.0).unwrap(), serde_json::to_vec(&foreign.1).unwrap()), "its files changed");
    }

    #[test]
    fn a_recovering_shutdown_never_signals_another_checkouts_process_found_while_waiting() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), &record("/checkouts/mine", "mine-token", Some(Proc { pid: 1, started: 1, boot: Some("an-earlier-boot".into()) }), None, 1));
        let theirs = child(false);
        let foreign = record("/checkouts/theirs", "their-token", Proc::observe(theirs.id()), None, 1);
        let result = recover_swapping(dir.path(), "wait_poll", foreign.clone());
        let after = files(dir.path());
        refused(result, "wait_poll");
        assert!(stop(theirs), "the other checkout's process was signalled");
        assert_eq!(after, (serde_json::to_vec(&foreign.0).unwrap(), serde_json::to_vec(&foreign.1).unwrap()));
    }

    /// Replace `path` (a new file, by rename) with `bytes`, mode 0644.
    fn replace(path: &Path, bytes: &[u8]) {
        use std::os::unix::fs::PermissionsExt;
        let fresh = path.with_extension("foreign");
        fs::write(&fresh, bytes).unwrap();
        fs::set_permissions(&fresh, fs::Permissions::from_mode(0o644)).unwrap();
        fs::rename(&fresh, path).unwrap();
    }

    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    /// A recovering shutdown whose `point` replaces the file at `path` (`spec.json` or
    /// `state.json`) with another checkout's while the write is staged.
    fn replaced_while_staging(point: &'static str, path_of: fn(&Path) -> PathBuf, foreign: Vec<u8>) {
        let dir = tempfile::tempdir().unwrap();
        // A dead supervisor and a service from an earlier boot: the state write is reached too.
        write(dir.path(), &record("/checkouts/mine", "mine-token", Some(Proc { pid: 1, started: 1, boot: Some("an-earlier-boot".into()) }), None, 1));
        let path = path_of(dir.path());
        let (target, bytes) = (path.clone(), foreign.clone());
        EVIDENCE_SEAM.with(|seam| *seam.borrow_mut() = Some(Box::new(move |at| if at == point { replace(&target, &bytes) })));
        let (asked, project) = mine();
        let result = shutdown_accounted(dir.path(), &Expected { project: &project, token: "mine-token", asked: &asked });
        EVIDENCE_SEAM.with(|seam| *seam.borrow_mut() = None);
        refused(result, point);
        assert_eq!(fs::read(&path).unwrap(), foreign, "{point}: the replacement was overwritten");
        assert_eq!(mode(&path), 0o644, "{point}: the replacement's mode was changed");
        // Nothing staged is left behind as a record.
        assert!(fs::read_dir(dir.path()).unwrap().flatten().all(|e| !e.file_name().to_string_lossy().starts_with(".tmp")));
    }

    #[test]
    fn a_destination_replaced_while_the_write_is_staged_is_never_overwritten() {
        let (spec, state) = record("/checkouts/theirs", "their-token", None, None, 1);
        replaced_while_staging("spec_staged", spec_path, serde_json::to_vec(&spec).unwrap());
        replaced_while_staging("state_staged", state_path, serde_json::to_vec(&state).unwrap());
    }

    #[test]
    fn a_state_without_the_checkouts_identity_is_no_evidence() {
        // What Stack 0.1.23's supervisor wrote: everything but the identity.
        let dir = tempfile::tempdir().unwrap();
        let (spec, mut state) = record("/checkouts/mine", "mine-token", None, None, 1);
        state.project = None;
        state.token = None;
        write(dir.path(), &(spec, state));
        let before = files(dir.path());
        let (asked, project) = mine();
        let e = shutdown_accounted(dir.path(), &Expected { project: &project, token: "mine-token", asked: &asked }).unwrap_err();
        assert!(e.code == "state_invalid" && e.message.contains("does not name this checkout"), "{e:?}");
        assert_eq!(files(dir.path()), before, "a refused recovery wrote");
    }

    #[test]
    fn a_recovering_shutdown_of_this_checkouts_record_settles_it() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), &record("/checkouts/mine", "mine-token", Some(Proc { pid: 1, started: 1, boot: Some("an-earlier-boot".into()) }), None, 1));
        let (asked, project) = mine();
        shutdown_accounted(dir.path(), &Expected { project: &project, token: "mine-token", asked: &asked }).unwrap();
        let state = read_state(dir.path()).unwrap().unwrap();
        assert_eq!((state.project.as_deref(), state.token.as_deref()), (Some(Path::new("/checkouts/mine")), Some("mine-token")));
        assert!(state.services["web"].process.is_none() && read_spec(dir.path()).unwrap().unwrap().shutdown);
    }

    /// Run `f` with `action` done the `nth` (from 1) time the seam `at` is reached.
    fn at_seam<T>(at: &'static str, nth: usize, action: impl FnOnce() + 'static, f: impl FnOnce() -> T) -> T {
        let mut action = Some(action);
        let mut seen = 0;
        EVIDENCE_SEAM.with(|seam| {
            *seam.borrow_mut() = Some(Box::new(move |point| {
                if point == at {
                    seen += 1;
                    if seen == nth {
                        if let Some(action) = action.take() {
                            action();
                        }
                    }
                }
            }))
        });
        let result = f();
        EVIDENCE_SEAM.with(|seam| *seam.borrow_mut() = None);
        result
    }

    /// What is at a record path, as a test puts it there and finds it after.
    #[derive(Debug, Clone, PartialEq)]
    enum Bad {
        /// A regular file holding these bytes.
        Bytes(Vec<u8>),
        Dir,
        Fifo,
        /// A symbolic link to a copy of the record that was there: readable, were it followed.
        Link,
        /// The record that was there, mode 000.
        Hidden,
    }

    /// Ways a record stops being one this Stack can read, with the code a read of it gives:
    /// damaged, a newer Stack's, not a regular file, or one this user may not read (not shown
    /// as root, who reads it whatever its mode).
    fn unreadable() -> Vec<(&'static str, Bad, &'static str)> {
        let mut all = vec![
            ("damaged", Bad::Bytes(b"{\"applied\": ".to_vec()), "state_invalid"),
            ("newer", Bad::Bytes(serde_json::json!({ "schema_version": SCHEMA_VERSION + 1, "applied": 99 }).to_string().into_bytes()), "state_invalid"),
            ("a directory", Bad::Dir, "state_invalid"),
            ("a FIFO", Bad::Fifo, "state_invalid"),
            ("a link to a readable record", Bad::Link, "state_invalid"),
        ];
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } != 0 {
            all.push(("unreadable", Bad::Hidden, "io"));
        }
        all
    }

    /// Remove whatever is at `path`, if anything.
    fn clear(path: &Path) {
        match fs::symlink_metadata(path) {
            Ok(meta) if meta.is_dir() => fs::remove_dir(path).unwrap(),
            Ok(_) => fs::remove_file(path).unwrap(),
            Err(_) => {}
        }
    }

    /// Put `bad` where `path` (a record) is.
    fn spoil(path: &Path, bad: &Bad) {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::PermissionsExt;
        match bad {
            Bad::Bytes(bytes) => replace(path, bytes),
            Bad::Dir => {
                clear(path);
                fs::create_dir(path).unwrap();
            }
            Bad::Fifo => {
                clear(path);
                let c = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
                // SAFETY: mkfifo with a NUL-terminated path.
                assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0, "{}", std::io::Error::last_os_error());
            }
            Bad::Link => {
                let target = path.with_extension("elsewhere");
                fs::copy(path, &target).unwrap();
                clear(path);
                std::os::unix::fs::symlink(&target, path).unwrap();
            }
            Bad::Hidden => {
                let fresh = path.with_extension("hidden");
                fs::copy(path, &fresh).unwrap();
                fs::set_permissions(&fresh, fs::Permissions::from_mode(0o000)).unwrap();
                fs::rename(&fresh, path).unwrap();
            }
        }
    }

    /// What is at `path`, found without following a link or opening a FIFO.
    fn found(path: &Path) -> Bad {
        use std::os::unix::fs::{FileTypeExt, PermissionsExt};
        let meta = fs::symlink_metadata(path).unwrap();
        match meta.file_type() {
            t if t.is_dir() => Bad::Dir,
            t if t.is_fifo() => Bad::Fifo,
            t if t.is_symlink() => Bad::Link,
            _ if meta.permissions().mode() & 0o777 == 0 => Bad::Hidden,
            _ => Bad::Bytes(fs::read(path).unwrap()),
        }
    }

    #[test]
    fn a_state_that_becomes_unreadable_while_a_change_is_applied_is_never_taken_for_a_dead_supervisor() {
        for (kind, bad, code) in unreadable() {
            // A live supervisor that never acknowledges (it ignores the SIGHUP), so the change is
            // waited for; the state goes bad on the second look.
            let dir = tempfile::tempdir().unwrap();
            let supervisor = child(true);
            write(dir.path(), &record("/checkouts/mine", "mine-token", None, Proc::observe(supervisor.id()), 1));
            let path = state_path(dir.path());
            let (target, spoiled) = (path.clone(), bad.clone());
            let result = at_seam("apply_poll", 2, move || spoil(&target, &spoiled), || apply(dir.path(), |s| s.shutdown = true));
            let after = found(&path);
            assert!(stop(supervisor), "{kind}: the supervisor did not outlive the wait");
            let e = result.expect_err(kind);
            assert_eq!(e.code, code, "{kind}: {e:?}");
            assert_eq!(after, bad, "{kind}: the record was settled over");
        }
    }

    #[test]
    fn an_unversioned_state_acknowledging_a_change_is_read_as_before_while_it_is_waited_for() {
        // As a supervisor of Stack 0.1.24, still running after an upgrade, acknowledges.
        let dir = tempfile::tempdir().unwrap();
        let supervisor = child(true);
        let live = Proc::observe(supervisor.id());
        write(dir.path(), &record("/checkouts/mine", "mine-token", None, live.clone(), 1));
        let target = dir.path().to_path_buf();
        let acknowledged = move || {
            let mut state = record("/checkouts/mine", "mine-token", None, live, 2).1;
            state.services.clear();
            replace(&state_path(&target), &serde_json::to_vec(&state).unwrap());
        };
        let state = at_seam("apply_poll", 2, acknowledged, || apply(dir.path(), |s| s.services.clear()));
        stop(supervisor);
        assert_eq!(state.unwrap().applied, 2);
    }

    #[test]
    fn a_state_that_becomes_unreadable_while_services_are_waited_for_is_no_evidence_they_stopped() {
        for names in [Some(vec!["web".to_string()]), None] {
            for (kind, bad, code) in unreadable() {
                // A service still running under a live supervisor: the wait goes on until the
                // state goes bad on its second look.
                let dir = tempfile::tempdir().unwrap();
                let (supervisor, service) = (child(true), child(false));
                write(dir.path(), &record("/checkouts/mine", "mine-token", Proc::observe(service.id()), Proc::observe(supervisor.id()), 1));
                let path = state_path(dir.path());
                let (target, spoiled) = (path.clone(), bad.clone());
                let result = at_seam("wait_poll", 2, move || spoil(&target, &spoiled), || wait_gone(dir.path(), names.as_deref()));
                let after = found(&path);
                assert!(stop(service) && stop(supervisor), "{kind}: a process was signalled");
                let e = result.expect_err(kind);
                assert_eq!(e.code, code, "{kind} ({names:?}): {e:?}");
                assert_eq!(after, bad, "{kind}: the record was settled over");
            }
        }
    }

    #[test]
    fn a_dead_supervisors_state_that_becomes_unreadable_before_it_is_settled_is_kept() {
        for (kind, bad, code) in unreadable() {
            // The supervisor is gone and left a service running: it is stopped, and the record
            // goes bad just before it would be settled.
            let dir = tempfile::tempdir().unwrap();
            let service = child(false);
            write(dir.path(), &record("/checkouts/mine", "mine-token", Proc::observe(service.id()), None, 1));
            let path = state_path(dir.path());
            let (target, spoiled) = (path.clone(), bad.clone());
            let result = at_seam("state_replace", 1, move || spoil(&target, &spoiled), || wait_gone(dir.path(), None));
            stop(service);
            assert_eq!(result.expect_err(kind).code, code, "{kind}");
            assert_eq!(found(&path), bad, "{kind}: the record was settled over");
        }
    }

    #[test]
    fn what_may_run_is_unresolved_while_the_spec_naming_its_token_cannot_be_read() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), &record("/checkouts/mine", "mine-token", None, None, 1));
        assert!(unresolved(dir.path()).is_empty());
        for (kind, bad, _) in unreadable() {
            spoil(&spec_path(dir.path()), &bad);
            let left = unresolved(dir.path());
            assert!(left.len() == 1 && left[0]["record"] == serde_json::json!(spec_path(dir.path())), "{kind}: {left:?}");
            assert!(!forget(dir.path()), "{kind}: forgotten");
            assert_eq!(found(&spec_path(dir.path())), bad, "{kind}: the record changed");
            clear(&spec_path(dir.path()));
            write(dir.path(), &record("/checkouts/mine", "mine-token", None, None, 1));
        }
    }

    /// Every record in `dir` other than the two, the copies [`spoil`] made aside: a staged
    /// write left behind, or one published under another name.
    fn strays(dir: &Path) -> Vec<String> {
        fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| !["spec.json", "state.json", "spec.elsewhere", "state.elsewhere"].contains(&n.as_str()))
            .collect()
    }

    #[test]
    fn a_record_that_is_not_one_this_stack_can_read_is_refused_before_anything_is_written() {
        for path_of in [spec_path as fn(&Path) -> PathBuf, state_path] {
            for (kind, bad, code) in unreadable() {
                let dir = tempfile::tempdir().unwrap();
                write(dir.path(), &record("/checkouts/mine", "mine-token", None, None, 1));
                let path = path_of(dir.path());
                spoil(&path, &bad);
                let other = if path == spec_path(dir.path()) { state_path(dir.path()) } else { spec_path(dir.path()) };
                let other_before = found(&other);
                let read = if path == spec_path(dir.path()) { read_spec(dir.path()).map(drop) } else { read_state(dir.path()).map(drop) };
                assert_eq!(read.unwrap_err().code, code, "{kind}");
                assert_eq!(readable(dir.path()).unwrap_err().code, code, "{kind}");
                // A change is refused before its spec is written, a recovering shutdown before
                // anything is signalled or written, and nothing is forgotten.
                assert_eq!(apply(dir.path(), |s| s.shutdown = true).unwrap_err().code, code, "{kind}");
                let (asked, project) = mine();
                assert!(shutdown_accounted(dir.path(), &Expected { project: &project, token: "mine-token", asked: &asked }).is_err(), "{kind}");
                assert!(!forget(dir.path()), "{kind}: forgotten");
                assert_eq!(found(&path), bad, "{kind}: the record changed");
                assert_eq!(found(&other), other_before, "{kind}: the other record changed");
                assert_eq!(strays(dir.path()), Vec::<String>::new(), "{kind}: something was written");
            }
        }
    }

    #[test]
    fn a_missing_record_is_nothing_and_a_regular_one_is_read() {
        let dir = tempfile::tempdir().unwrap();
        assert!(read_spec(dir.path()).unwrap().is_none() && read_state(dir.path()).unwrap().is_none());
        readable(dir.path()).unwrap();
        let (spec, state) = record("/checkouts/mine", "mine-token", None, None, 1);
        write(dir.path(), &(spec.clone(), state.clone()));
        assert_eq!(read_state(dir.path()).unwrap(), Some(state));
        assert_eq!(read_spec(dir.path()).unwrap().map(|s| s.revision), Some(spec.revision));
        assert!(read_spec_identified(dir.path()).is_ok());
    }

    #[test]
    fn versions_are_read_by_their_major_component() {
        assert_eq!(parse_major("postgres (PostgreSQL) 17.12").as_deref(), Some("17"));
        assert_eq!(parse_major("Redis server v=8.10.3 sha=00000000:0 malloc=libc").as_deref(), Some("8"));
        assert_eq!(parse_major("Build Tag:        v25.4.20\nBuild Time: 2026/11/03").as_deref(), Some("25"));
        assert_eq!(parse_major("nats-server: v2.15.3").as_deref(), Some("2"));
        assert_eq!(parse_major("spicedb v1.57.1").as_deref(), Some("1"));
        assert_eq!(parse_major("no version here"), None);
        assert_eq!(parse_version("postgres (PostgreSQL) 17.12").as_deref(), Some("17.12"));
        assert_eq!(parse_version("Redis server v=8.10.3 sha=00000000:0").as_deref(), Some("8.10.3"));
    }

    #[test]
    fn a_preset_helper_without_an_execute_bit_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().canonicalize().unwrap().join("entry/bin");
        fs::create_dir_all(&bin).unwrap();
        for (program, mode) in [("postgres", 0o755), ("initdb", 0o644)] {
            fs::write(bin.join(program), "#!/bin/sh\n").unwrap();
            fs::set_permissions(bin.join(program), fs::Permissions::from_mode(mode)).unwrap();
        }
        let path = std::env::join_paths([bin.clone(), PathBuf::from("/usr/bin")]).unwrap();
        let refused = from_entry(preset("postgres").unwrap(), &bin, Some(&path)).map(|p| p.server).unwrap_err();
        assert!(refused.contains("bin/initdb") && refused.contains("is not executable"), "{refused}");
        fs::set_permissions(bin.join("initdb"), fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(from_entry(preset("postgres").unwrap(), &bin, Some(&path)).map(|p| p.server).unwrap(), bin.join("postgres").to_str().unwrap());
    }

    #[test]
    fn presets_export_what_the_0_1_presets_exported() {
        let none = Secondary::new();
        let pg: IndexMap<_, _> = preset_exports("postgres", 25085, &none).into_iter().collect();
        assert_eq!(pg["DATABASE_URL"], "postgresql://postgres@127.0.0.1:25085/postgres");
        assert_eq!((pg["PGHOST"].as_str(), pg["PGPORT"].as_str(), pg["PGUSER"].as_str()), ("127.0.0.1", "25085", "postgres"));
        assert_eq!(preset_exports("redis", 25282, &none), vec![("REDIS_URL", "redis://127.0.0.1:25282".to_string())]);
        assert!(preset_exports("custom", 1, &none).is_empty());
        assert_eq!(preset_ready("redis", 9, &none).unwrap(), Ready::Port { port: 9 });
        assert!(matches!(preset_ready("nats", 9, &none).unwrap(), Ready::Command { .. }));
        assert_eq!(server_args("postgres", "/d", 5, &none), vec!["-D", "/d", "-p", "5", "-h", "127.0.0.1", "-k", ""]);
        // The further ports are the checkout's own.
        let own: Secondary = [("monitor".to_string(), 21001), ("http".to_string(), 21002), ("metrics".to_string(), 21003)].into_iter().collect();
        let exe = std::env::current_exe().unwrap();
        let probe = |port: u16| Ready::Command { command: http_probe_command(&exe, port, "/healthz") };
        assert_eq!(preset_ready("nats", 9, &own).unwrap(), probe(21001));
        assert_eq!(preset_ready("spicedb", 9, &own).unwrap(), probe(21002));
        assert!(server_args("nats", "/d", 9, &own).contains(&"21001".to_string()));
        let spice = server_args("spicedb", "/d", 9, &own);
        assert!(spice.contains(&"127.0.0.1:21002".to_string()) && spice.contains(&"127.0.0.1:21003".to_string()), "{spice:?}");
        assert!(server_args("cockroachdb", "/d", 9, &own).contains(&"--http-addr=127.0.0.1:21002".to_string()));
        assert!(preset_exports("nats", 9, &own).contains(&("NATS_MONITORING_URL", "http://127.0.0.1:21001".to_string())));
    }

    #[test]
    fn existing_data_is_kept_only_for_the_same_major_version() {
        let root = tempfile::tempdir().unwrap();
        // A preset whose "server" is a script printing a version.
        let bin = root.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        let script = bin.join("nats-server");
        fs::write(&script, "#!/bin/sh\necho 'nats-server: v2.15.3'\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        let p = Preset { name: "nats", server: "placeholder", stop_signal: libc::SIGTERM, keeps_data: true };
        let p = Preset { server: Box::leak(script.to_string_lossy().into_owned().into_boxed_str()), ..p };
        let data = root.path().join("data/nats");
        let e = init_data(&p, &data, Some("3.0.1"), None).unwrap_err();
        assert!(e.contains("is version 2.15.3, but stack.lock pins 3.0.1") && !e.contains(VERSION_FILE), "{e}");
        // The same major, another release: refused too.
        let e = init_data(&p, &data, Some("2.15.4"), None).unwrap_err();
        assert!(e.contains("is version 2.15.3, but stack.lock pins 2.15.4"), "{e}");
        assert!(!data.exists(), "nothing initialised by the wrong server");
        init_data(&p, &data, Some("2.15.3"), None).unwrap();
        assert_eq!(fs::read_to_string(data.join(STACK_VERSION_FILE)).unwrap(), "nats:2");
        assert!(!data.join(VERSION_FILE).exists(), "the old provider's marker is no longer written");
        init_data(&p, &data, None, None).unwrap();
        fs::write(data.join(STACK_VERSION_FILE), "nats:1").unwrap();
        let e = init_data(&p, &data, None, None).unwrap_err();
        assert!(e.contains("incompatible nats data") && e.contains("stored nats:1, current nats:2"), "{e}");
        fs::remove_file(data.join(STACK_VERSION_FILE)).unwrap();
        fs::write(data.join("x"), "").unwrap();
        assert!(init_data(&p, &data, None, None).unwrap_err().contains("not initialized completely"));
    }

    /// The preset `name` with a "server" that prints `version_output`, in `dir`.
    fn fake_server(dir: &Path, name: &'static str, server: &str, version_output: &str) -> Preset {
        use std::os::unix::fs::PermissionsExt;
        fs::create_dir_all(dir).unwrap();
        let script = dir.join(server);
        fs::write(&script, format!("#!/bin/sh\necho '{version_output}'\n")).unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        let p = preset(name).unwrap();
        Preset { server: Box::leak(script.to_string_lossy().into_owned().into_boxed_str()), ..p }
    }

    /// What is in `dir` with each file's contents (a directory's are empty), to show nothing
    /// there changed.
    fn contents(dir: &Path) -> Vec<(String, Vec<u8>)> {
        let read = |p: &Path| if p.is_dir() { Vec::new() } else { fs::read(p).unwrap() };
        let mut out: Vec<_> = fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).map(|p| (p.file_name().unwrap().to_string_lossy().into_owned(), read(&p))).collect();
        out.sort();
        out
    }

    #[test]
    fn valkey_marks_redis_data_as_its_own_and_only_the_stack_marker_is_written() {
        assert_eq!(marker_for("redis", "8.1.12", true), "redis:valkey-8");
        assert_eq!(marker_for("redis", "8.2.1", false), "redis:8");
        assert_eq!(marker_for("postgres", "17.12", false), "postgres:17");
        assert!(is_valkey("Valkey server v=8.1.12 sha=00000000:0 malloc=libc bits=64 build=0") && !is_valkey("Redis server v=8.2.1 sha=00000000:0"));

        let root = tempfile::tempdir().unwrap();
        let p = fake_server(&root.path().join("bin"), "redis", "redis-server", "Valkey server v=8.1.12 sha=00000000:0 malloc=libc bits=64 build=0");
        let data = root.path().join("data/cache");
        init_data(&p, &data, Some("8.1.12"), None).unwrap();
        assert_eq!(contents(&data), vec![(STACK_VERSION_FILE.to_string(), b"redis:valkey-8".to_vec())], "the stack marker alone");
        // Opened again: the same data.
        init_data(&p, &data, None, None).unwrap();
        assert_eq!(read_version_marker(&data), Ok(Some("redis:valkey-8".into())));

        // A pin the server is not: the hint names no provider command.
        let e = init_data(&p, &root.path().join("data/other"), Some("8.1.13"), None).unwrap_err();
        assert!(e.contains("is version 8.1.12, but stack.lock pins 8.1.13") && e.contains("Run `stack install`, then `stack up`") && !e.contains(" where "), "{e}");
        assert!(!root.path().join("data/other").exists());

        // The argv names no marker: there is one marker file, and 0.1.x's argument is no longer written.
        let argv = preset_argv("redis", &data, 6379, Some("8.1.12"), &Secondary::new(), None, None).unwrap();
        assert!(!argv.iter().any(|a| a.starts_with("marker=")), "{argv:?}");
        // Any other marker argument is a usage error, before a data directory is touched.
        let args: Vec<std::ffi::OsString> = ["redis", "/nonexistent/data", "6379", "-", "marker=other"].iter().map(Into::into).collect();
        assert_eq!(main_preset(&args), 2);
        assert!(!Path::new("/nonexistent/data").exists());
    }

    #[test]
    fn data_redis_wrote_is_refused_by_valkey_and_left_exactly_as_it_was() {
        let root = tempfile::tempdir().unwrap();
        let valkey = fake_server(&root.path().join("bin"), "redis", "redis-server", "Valkey server v=8.1.12 sha=00000000:0");
        for stored in ["redis:7", "redis:8"] {
            let data = root.path().join(format!("data/{stored}"));
            fs::create_dir_all(data.join("appendonlydir")).unwrap();
            fs::write(data.join(VERSION_FILE), stored).unwrap();
            fs::write(data.join("dump.rdb"), b"REDIS0012").unwrap();
            let before = contents(&data);
            let e = init_data(&valkey, &data, Some("8.1.12"), None).unwrap_err();
            assert!(e.contains(&format!("written by Redis {}", &stored[6..])) && e.contains(&format!("stored {stored}")), "{e}");
            assert!(e.contains("Your data has not been changed") && e.contains("`stack down --purge`, then `stack up`"), "{e}");
            assert!(e.contains("BGREWRITEAOF") && e.contains("redis:valkey-8"), "the manual conversion, in a sentence: {e}");
            assert!(!e.contains("migrate-redis"), "{e}");
            assert_eq!(contents(&data), before, "nothing converted, moved, written or deleted");
        }
        // A real Redis server (not one Stack installs) refuses Valkey's data.
        let redis = fake_server(&root.path().join("redis-bin"), "redis", "redis-server", "Redis server v=8.2.1 sha=00000000:0");
        let theirs = root.path().join("data/valkey");
        init_data(&valkey, &theirs, None, None).unwrap();
        let e = init_data(&redis, &theirs, None, None).unwrap_err();
        assert!(e.contains("incompatible redis data") && e.contains("stored redis:valkey-8, current redis:8"), "{e}");
    }

    #[test]
    fn either_marker_is_read_and_two_that_disagree_are_refused() {
        let root = tempfile::tempdir().unwrap();
        let p = fake_server(&root.path().join("bin"), "nats", "nats-server", "nats-server: v2.15.3");
        let data = root.path().join("data/bus");
        assert_eq!(read_version_marker(&data), Ok(None));
        // Data an older Stack initialised under the old provider's marker: reused as it is.
        fs::create_dir_all(&data).unwrap();
        fs::write(data.join(VERSION_FILE), "nats:2\n").unwrap();
        init_data(&p, &data, None, None).unwrap();
        assert_eq!(contents(&data), vec![(VERSION_FILE.to_string(), b"nats:2\n".to_vec())], "no marker added, the old one untouched");
        // Both, agreeing: read as one.
        fs::write(data.join(STACK_VERSION_FILE), "nats:2").unwrap();
        init_data(&p, &data, None, None).unwrap();
        // Disagreeing: refused, both kept.
        fs::write(data.join(STACK_VERSION_FILE), "nats:3").unwrap();
        let before = contents(&data);
        let e = init_data(&p, &data, None, None).unwrap_err();
        assert!(e.contains("conflicting version markers") && e.contains("says nats:3") && e.contains("says nats:2"), "{e}");
        assert_eq!(contents(&data), before);
        // The stack marker alone, from an older major: refused as before.
        fs::remove_file(data.join(VERSION_FILE)).unwrap();
        let e = init_data(&p, &data, None, None).unwrap_err();
        assert!(e.contains("stored nats:3, current nats:2"), "{e}");
        // No marker in data that is there: not initialized completely, left alone.
        fs::remove_file(data.join(STACK_VERSION_FILE)).unwrap();
        fs::write(data.join("x"), "").unwrap();
        assert!(init_data(&p, &data, None, None).unwrap_err().contains("not initialized completely"));
        assert_eq!(contents(&data), vec![("x".to_string(), Vec::new())]);
    }

    /// A store at `root` holding one installed entry of a tool, and where it is.
    fn store_entry(root: &Path) -> crate::runtime::store::LeaseTarget {
        use crate::runtime::store::{Artifact, Check, Request, Role, Store};
        let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast()));
        let mut header = tar::Header::new_gnu();
        header.set_size(10);
        header.set_mode(0o755);
        header.set_cksum();
        builder.append_data(&mut header, "pkg/bin/tool", &b"#!/bin/sh\n"[..]).unwrap();
        let body = builder.into_inner().unwrap().finish().unwrap();
        let fixture = crate::runtime::testutil::serve(crate::runtime::testutil::ok(&body));
        let artifact = Artifact {
            url: format!("http://{}/tool.tar.gz", fixture.addr),
            sha256: crate::hash::sha256_hex(&body),
            size: body.len() as u64,
            format: crate::runtime::archive::Format::TarGz,
            role: Role::Main,
            strip: 1,
            include: Vec::new(),
            name: None,
        };
        let req = Request { tool: "tool".into(), version: "1.0.0".into(), platform: "macos-arm64".into(), bin: vec!["bin".into()], skills_dir: None, artifacts: vec![artifact] };
        let store = Store::open(root.to_path_buf()).with_download_config(crate::runtime::testutil::plain_http());
        let entry = store.install(&req, Check::Lookup).unwrap();
        store.lease_target(&entry)
    }

    /// Whether anyone holds `target`'s lease: a collection could not take it exclusively.
    fn leased(target: &crate::runtime::store::LeaseTarget) -> bool {
        use fs2::FileExt;
        let file = fs::OpenOptions::new().read(true).write(true).open(target.store.join(&target.tool).join(&target.version).join(format!(".lease-{}", target.name))).unwrap();
        file.try_lock_exclusive().is_err()
    }

    /// Whether the lease on `target` is let go, waiting a little: a test running beside this
    /// one may have forked a child that holds a copy of the lease's descriptor until it execs.
    fn released(target: &crate::runtime::store::LeaseTarget) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while leased(target) {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        true
    }

    /// Makes everything under `root` writable again, so it can be removed.
    fn unseal(root: &Path) {
        assert!(std::process::Command::new("chmod").args(["-R", "u+w"]).arg(root).status().unwrap().success());
    }

    #[test]
    fn a_service_holds_its_store_leases_until_it_is_reaped_and_starts_without_none() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("store");
        let target = store_entry(&store);
        let started = tmp.path().join("started");
        let spec = |leases: Vec<crate::runtime::store::LeaseTarget>| ServiceSpec {
            argv: vec!["sh".into(), "-c".into(), format!("touch '{}'; exec sleep 30", started.display())],
            env: IndexMap::from([("PATH".to_string(), "/bin:/usr/bin".to_string())]),
            cwd: tmp.path().to_path_buf(),
            port: 0,
            ready: Ready::Spawned,
            stop_signal: libc::SIGTERM,
            data_dir: None,
            retries: 0,
            want: true,
            start_seq: 1,
            store_leases: leases,
        };
        let logs = tmp.path().join("sup");
        let mut writers = LogWriters::default();

        // An entry that is not installed: nothing is started, and why names it.
        let mut missing = target.clone();
        missing.version = "9.9.9".into();
        let e = launch("web", &spec(vec![target.clone(), missing]), writers.sender(&logs, "web"), Some(&store)).map(|_| ()).unwrap_err();
        assert!(e.contains("tool/9.9.9/") && e.contains("is not installed") && e.contains("run `stack install`"), "{e}");
        assert!(released(&target), "the lease taken before the refusal is dropped");
        // A target naming another store, or a relative one: refused, and no lease file is made
        // there.
        let other_store = tmp.path().join("other-store");
        assert!(std::process::Command::new("cp").arg("-Rp").arg(&store).arg(&other_store).status().unwrap().success());
        let other_lease = other_store.join(format!("tool/1.0.0/.lease-{}", target.name));
        fs::remove_file(&other_lease).unwrap();
        let foreign = crate::runtime::store::LeaseTarget { store: other_store.clone(), ..target.clone() };
        let e = launch("web", &spec(vec![foreign.clone()]), writers.sender(&logs, "web"), Some(&store)).map(|_| ()).unwrap_err();
        assert!(e.contains("not this supervisor's"), "{e}");
        assert!(!other_lease.exists(), "nothing made in the other store");
        let relative = crate::runtime::store::LeaseTarget { store: PathBuf::from("store"), ..target.clone() };
        let e = launch("web", &spec(vec![relative]), writers.sender(&logs, "web"), Some(&store)).map(|_| ()).unwrap_err();
        assert!(e.contains("not this supervisor's"), "{e}");
        // A supervisor not told its store leases nothing.
        let e = launch("web", &spec(vec![target.clone()]), writers.sender(&logs, "web"), None).map(|_| ()).unwrap_err();
        assert!(e.contains("not told where Stack's store is"), "{e}");
        assert!(released(&target));
        // Told only an absolute path, once, at its start.
        assert_eq!(told_store(Some(store.clone().into_os_string())), Some(store.clone()));
        assert_eq!(told_store(Some("relative/store".into())), None);
        assert_eq!(told_store(None), None);
        assert!(store_root().is_some_and(|root| root.is_absolute() && root.ends_with("store")));
        // A target that is not a store entry's name: refused, nothing started.
        let mut traversal = target.clone();
        traversal.name = "../../etc".into();
        let e = launch("web", &spec(vec![traversal]), writers.sender(&logs, "web"), Some(&store)).map(|_| ()).unwrap_err();
        assert!(e.contains("cannot be leased"), "{e}");
        std::thread::sleep(Duration::from_millis(100));
        assert!(!started.exists(), "no process was spawned");

        // Leased before it runs, held while it runs, released once it is reaped and dropped.
        let (process, _output, leases) = launch("web", &spec(vec![target.clone()]), writers.sender(&logs, "web"), Some(&store)).unwrap();
        assert_eq!(leases.len(), 1);
        assert!(leased(&target), "a collection cannot take the lease while the service runs");
        signal_group(process.pid, libc::SIGKILL);
        let deadline = Instant::now() + Duration::from_secs(10);
        while !has_exited(process.pid) {
            assert!(Instant::now() < deadline, "the service did not exit");
            std::thread::sleep(Duration::from_millis(10));
        }
        finish(process.pid);
        assert!(leased(&target), "held until the supervisor lets go, not when the process ends");
        drop(leases);
        assert!(released(&target));

        // A spec without leases starts as before, and one from an older Stack reads with none.
        let (process, _output, leases) = launch("web", &spec(Vec::new()), writers.sender(&logs, "web"), Some(&store)).unwrap();
        assert!(leases.is_empty());
        signal_group(process.pid, libc::SIGKILL);
        while !has_exited(process.pid) {
            std::thread::sleep(Duration::from_millis(10));
        }
        finish(process.pid);
        let json = serde_json::to_value(spec(Vec::new())).unwrap();
        assert!(json.get("store_leases").is_none());
        let with = serde_json::to_value(spec(vec![target.clone()])).unwrap();
        assert_eq!(serde_json::from_value::<ServiceSpec>(with).unwrap().store_leases, vec![target]);
        writers.drain(Duration::from_secs(1));
        unseal(&store);
        unseal(&other_store);
    }

    #[test]
    fn a_listing_reads_only_files_and_start_times() {
        let dir = tempfile::tempdir().unwrap();
        let me = procinfo::process(std::process::id()).unwrap();
        let instance = |status: &str, process: Option<Proc>| Instance {
            status: status.into(),
            process,
            group: None,
            port: 20001,
            data_dir: None,
            stop_signal: libc::SIGTERM,
            started_at_ms: 0,
            exit: None,
            restarts: 0,
        };
        let live = Proc { pid: me.pid, started: me.started, boot: procinfo::boot_id() };
        let reused = Proc { pid: me.pid, started: me.started + 1, boot: procinfo::boot_id() };
        let state = State {
            supervisor: Some(live.clone()),
            applied: 1,
            services: [("a".to_string(), instance("running", Some(live.clone()))), ("b".to_string(), instance("running", Some(reused.clone())))].into_iter().collect(),
            project: None,
            token: None,
        };
        write_state(dir.path(), &state).unwrap();
        let listed = daemons(dir.path(), &[("c".into(), 20003, None)]);
        assert_eq!((listed[0].status.as_str(), listed[0].pid), ("running", Some(me.pid)));
        assert_eq!((listed[1].status.as_str(), listed[1].pid), ("failed", None), "a reused pid is not the service");
        assert_eq!((listed[2].name.as_str(), listed[2].status.as_str()), ("c", "available"));
        // Without a live supervisor, a live service is an orphan.
        write_state(dir.path(), &State { supervisor: Some(reused), ..state.clone() }).unwrap();
        assert_eq!(daemons(dir.path(), &[])[0].status, "orphaned");
        // A record written with this boot's id, as another command reads it, names the process.
        #[cfg(target_os = "macos")]
        {
            let out = std::process::Command::new("/usr/sbin/sysctl").args(["-n", "kern.bootsessionuuid"]).output().unwrap();
            let same = Proc { boot: Some(String::from_utf8(out.stdout).unwrap().trim().to_string()), ..live.clone() };
            assert!(same.alive(), "{same:?}");
        }
        // A record from another boot, or one without a boot, names nothing.
        for boot in [Some("another-boot".to_string()), None] {
            let elsewhere = Proc { boot, ..live.clone() };
            assert!(!elsewhere.alive());
            let state = State { supervisor: Some(elsewhere.clone()), applied: 1, services: [("a".to_string(), instance("running", Some(elsewhere)))].into_iter().collect(), project: None, token: None };
            write_state(dir.path(), &state).unwrap();
            assert_eq!((daemons(dir.path(), &[])[0].status.as_str(), daemons(dir.path(), &[])[0].pid), ("stopped", None));
            assert!(unresolved(dir.path()).is_empty(), "nothing of another boot is a candidate");
        }
    }

    #[test]
    fn logs_keep_the_last_lines_since_a_second() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("logs")).unwrap();
        fs::write(log_path(dir.path(), "db"), "100 one\n200 two\n300 three\nstray\n").unwrap();
        assert_eq!(logs(dir.path(), "db", 2, None).unwrap(), (vec!["three".to_string(), "stray".to_string()], false));
        assert_eq!(logs(dir.path(), "db", 10, Some(200)).unwrap().0, vec!["two", "three"]);
        assert!(logs(dir.path(), "none", 10, None).unwrap().0.is_empty());
    }

    /// `count` records from `first`, each `<1000 + n> rec-<nn>\n` (12 bytes), stamped apart.
    fn numbered(first: u64, count: u64) -> String {
        (first..first + count).map(|n| format!("{} rec-{n:02}\n", 1000 + n)).collect()
    }

    fn stamped(records: &[Record]) -> Vec<(u64, String)> {
        records.iter().map(|r| (r.at_ms, r.line.clone())).collect()
    }

    fn expect(range: std::ops::Range<u64>) -> Vec<(u64, String)> {
        range.map(|n| (1000 + n, format!("rec-{n:02}"))).collect()
    }

    #[test]
    fn a_tail_window_beginning_at_a_record_keeps_it_and_drops_only_a_record_it_cuts() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("logs")).unwrap();
        let path = log_path(dir.path(), "db");
        // One file of records 0..5 (60 bytes).
        fs::write(&path, numbered(0, 5)).unwrap();
        let cursor = Some(at(dir.path(), "db", false, 60));
        // A window of 36 bytes begins exactly at record 2: it is kept whole.
        let (records, truncated, pos) = tail_within(dir.path(), "db", 10, None, 36).unwrap();
        assert_eq!(stamped(&records), expect(2..5));
        assert!(truncated);
        assert_eq!(pos, cursor);
        // One of 30 begins inside record 2: only that part is dropped.
        let (records, truncated, pos) = tail_within(dir.path(), "db", 10, None, 30).unwrap();
        assert_eq!(stamped(&records), expect(3..5));
        assert!(truncated);
        assert_eq!(pos, cursor);
        // The whole file: nothing cut.
        assert_eq!(tail_within(dir.path(), "db", 10, None, 60).unwrap().0, records_of(0..5));
        assert_eq!(tail_within(dir.path(), "db", 10, None, 61).unwrap(), (records_of(0..5), false, cursor));

        // Rotated: records 0..5 in the older file, 5..7 (24 bytes) in the current one.
        fs::rename(&path, older_log(&path)).unwrap();
        fs::write(&path, numbered(5, 2)).unwrap();
        let cursor = Some(at(dir.path(), "db", false, 24));
        // The current file whole, then 36 bytes of the older one, beginning at its record 2.
        let (records, truncated, pos) = tail_within(dir.path(), "db", 10, None, 24 + 36).unwrap();
        assert_eq!(stamped(&records), expect(2..7));
        assert!(truncated);
        assert_eq!(pos, cursor);
        // 30 bytes of the older one, beginning inside its record 2.
        let (records, truncated, pos) = tail_within(dir.path(), "db", 10, None, 24 + 30).unwrap();
        assert_eq!(stamped(&records), expect(3..7));
        assert!(truncated);
        assert_eq!(pos, cursor);
        // A window of the current file alone, beginning at its record 6 or inside its record 5.
        assert_eq!(stamped(&tail_within(dir.path(), "db", 10, None, 12).unwrap().0), expect(6..7));
        assert_eq!(stamped(&tail_within(dir.path(), "db", 10, None, 18).unwrap().0), expect(6..7));
        // A record still being written in the current file is left for the next read, and the
        // window is measured from the end of what is there.
        append(&path, "1007 rec-07 still bei");
        let (records, _, pos) = tail_within(dir.path(), "db", 10, None, 21 + 24 + 36).unwrap();
        assert_eq!(stamped(&records), expect(2..7));
        assert_eq!(pos, cursor);
        // `since` and `tail` apply to the records the window kept.
        let (records, truncated, _) = tail_within(dir.path(), "db", 2, Some(1003), 21 + 24 + 36).unwrap();
        assert_eq!(stamped(&records), expect(5..7));
        assert!(!truncated, "more records than asked were kept: none of what was left unread is missing");
    }

    fn records_of(range: std::ops::Range<u64>) -> Vec<Record> {
        expect(range).into_iter().map(|(at_ms, line)| Record { at_ms, line }).collect()
    }

    fn items(q: &LogQueue) -> Vec<Queued> {
        let mut out = Vec::new();
        let mut state = q.lock();
        while let Some(item) = state.items.pop_front() {
            out.push(item);
        }
        state.bytes = 0;
        out
    }

    #[test]
    fn a_log_queue_holds_bounded_bytes_and_counts_what_it_drops() {
        let q = LogQueue::new(10);
        let s = q.sender();
        assert!(s.send(b"aaaaaa".to_vec(), Duration::ZERO));
        // No room: dropped at once (the supervisor's own lines never wait), and counted.
        assert!(!s.send(b"bbbbbb".to_vec(), Duration::ZERO));
        assert!(s.send(b"ccc".to_vec(), Duration::ZERO), "a record that fits is taken");
        assert!(!s.send(b"dd".to_vec(), Duration::ZERO));
        assert!(!s.send(b"eee".to_vec(), Duration::ZERO), "consecutive drops are one marker");
        assert!(s.send(b"f".to_vec(), Duration::ZERO));
        assert_eq!(q.lock().bytes, 10, "never more than the capacity");
        assert_eq!(
            items(&q),
            [
                Queued::Record(b"aaaaaa".to_vec()),
                Queued::Dropped { records: 1, bytes: 6 },
                Queued::Record(b"ccc".to_vec()),
                Queued::Dropped { records: 2, bytes: 5 },
                Queued::Record(b"f".to_vec()),
            ]
        );
        // The writer's end: once every sender is gone and nothing is left.
        let other = s.clone();
        drop(s);
        assert!(other.send(b"g".to_vec(), Duration::ZERO));
        drop(other);
        assert_eq!(q.pop(), Some(Queued::Record(b"g".to_vec())));
        assert_eq!(q.pop(), None);
    }

    #[test]
    fn a_waiting_pump_gets_room_as_the_writer_drains() {
        let q = LogQueue::new(10);
        let s = q.sender();
        assert!(s.send(vec![b'x'; 8], Duration::ZERO));
        let waiting = {
            let s = s.clone();
            std::thread::spawn(move || s.send(vec![b'y'; 8], Duration::from_secs(30)))
        };
        // The pump waits (backpressure) rather than dropping while the writer catches up.
        while q.room_waiters() == 0 {
            std::thread::yield_now();
        }
        assert_eq!(q.pop(), Some(Queued::Record(vec![b'x'; 8])));
        assert!(waiting.join().unwrap(), "taken once there was room");
        assert_eq!(q.pop(), Some(Queued::Record(vec![b'y'; 8])));
        // Past its wait it drops instead, so a stalled writer never stalls the pump for longer.
        assert!(s.send(vec![b'z'; 8], Duration::ZERO));
        let started = Instant::now();
        assert!(!s.send(vec![b'w'; 8], Duration::from_millis(50)));
        assert!(started.elapsed() >= Duration::from_millis(50));
    }

    #[test]
    fn the_writer_notes_dropped_output_in_the_log() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("logs")).unwrap();
        let path = log_path(dir.path(), "svc");
        let q = LogQueue::new(32);
        let s = q.sender();
        assert!(s.send(b"1 first\n".to_vec(), Duration::ZERO));
        assert!(s.send(b"1 ................\n".to_vec(), Duration::ZERO));
        assert!(!s.send(b"2 lost one\n".to_vec(), Duration::ZERO));
        drop(s);
        write_log(&q, dir.path(), "svc");
        let text = fs::read_to_string(&path).unwrap();
        // A file the writer made begins with its header, then the records.
        assert!(header_generation(text.as_bytes()).is_some(), "{text}");
        let lines: Vec<&str> = text.lines().skip(1).collect();
        assert_eq!(lines[0], "1 first");
        assert!(lines[2].ends_with(" [stack] 1 line(s) of output (11 bytes) dropped: the log writer fell behind"), "{text}");
        assert!(lines[2].split(' ').next().unwrap().parse::<u64>().is_ok(), "the note is a stamped record: {text}");
    }

    #[test]
    fn the_end_of_a_process_output_is_acknowledged_only_once_the_log_holds_it() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("logs")).unwrap();
        let (reader, mut writer) = output_pipe().unwrap();
        let q = LogQueue::new(LOG_QUEUE_BYTES);
        let (written, output) = std::sync::mpsc::sync_channel(1);
        let pumping = {
            let s = q.sender();
            std::thread::spawn(move || pump(reader, s, Some(written)))
        };
        writer.write_all(b"why it failed\nlast words").unwrap();
        drop(writer);
        pumping.join().unwrap();
        // Read and queued, but no writer has written it: not acknowledged.
        assert!(output.recv_timeout(Duration::from_millis(100)).is_err());
        let log = dir.path().join("logs/web.log");
        assert!(!log.exists());
        let writing = {
            let (q, dir) = (q.clone(), dir.path().to_path_buf());
            std::thread::spawn(move || write_log(&q, &dir, "web"))
        };
        output.recv_timeout(Duration::from_secs(10)).expect("acknowledged once written");
        let text = fs::read_to_string(&log).unwrap();
        let bodies: Vec<&str> = text.lines().skip(1).map(|l| l.split_once(' ').unwrap().1).collect();
        assert_eq!(bodies, ["why it failed", "last words"], "{text}");
        writing.join().unwrap();
    }

    #[test]
    fn a_long_line_is_stored_as_bounded_records_and_a_last_partial_line_completed() {
        let (reader, mut writer) = output_pipe().unwrap();
        let q = LogQueue::new(LOG_QUEUE_BYTES);
        let pumping = {
            let s = q.sender();
            std::thread::spawn(move || pump(reader, s, None))
        };
        let long = vec![b'a'; LOG_RECORD_BYTES + 10];
        writer.write_all(&long).unwrap();
        writer.write_all(b"\nend without newline").unwrap();
        drop(writer);
        pumping.join().unwrap();
        let records: Vec<Vec<u8>> = std::iter::from_fn(|| q.pop()).map(|i| match i {
            Queued::Record(r) => r,
            other => panic!("{other:?}"),
        }).collect();
        assert_eq!(records.len(), 3, "the long line in two records, then the partial one");
        assert!(records.iter().all(|r| r.len() <= LOG_RECORD_BYTES + 20 && r.ends_with(b"\n")));
        let body = |r: &[u8]| r.splitn(2, |b| *b == b' ').nth(1).unwrap().to_vec();
        assert_eq!(body(&records[0]).len(), LOG_RECORD_BYTES + 1);
        assert_eq!(body(&records[1]), b"aaaaaaaaaa\n");
        assert_eq!(body(&records[2]), b"end without newline\n");
    }

    /// The position `offset` in `service`'s current (or, `older`, rotated) log, as a read gives it.
    fn at(dir: &Path, service: &str, older: bool, offset: u64) -> LogPos {
        open_log(dir, service, older).unwrap().unwrap().pos(offset).unwrap()
    }

    fn older_log(path: &Path) -> PathBuf {
        let mut older = path.as_os_str().to_owned();
        older.push(".1");
        PathBuf::from(older)
    }

    fn append(path: &Path, text: &str) {
        let mut f = fs::OpenOptions::new().create(true).append(true).open(path).unwrap();
        f.write_all(text.as_bytes()).unwrap();
    }

    fn lines(read: &LogRead) -> Vec<(u64, &str)> {
        read.records.iter().map(|r| (r.at_ms, r.line.as_str())).collect()
    }

    #[test]
    fn a_record_the_rest_of_a_rotated_reads_budget_cannot_hold_is_left_whole_for_the_next_read() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("logs")).unwrap();
        let path = log_path(dir.path(), "db");
        append(&path, "100 a\n");
        let pos = tail(dir.path(), "db", 10, None).unwrap().2.unwrap();
        // Rotated, with a record and a repeat of it in the new file, each 15 bytes: the 16 a read
        // allows hold one of them, but not what the rest of the old file leaves of it.
        append(&path, "200 bb\n");
        fs::rename(&path, older_log(&path)).unwrap();
        append(&path, "300 cccccccccc\n300 cccccccccc\n");
        let first = read_after(dir.path(), "db", pos, 100, 16).unwrap();
        assert_eq!((lines(&first), first.more, first.gap), (vec![(200, "bb")], true, None));
        let second = read_after(dir.path(), "db", first.pos.unwrap(), 100, 16).unwrap();
        assert_eq!((lines(&second), second.more), (vec![(300, "cccccccccc")], true));
        let third = read_after(dir.path(), "db", second.pos.unwrap(), 100, 16).unwrap();
        assert_eq!((lines(&third), third.more), (vec![(300, "cccccccccc")], false));
        // A record longer than any read allows is still taken cut, rather than never.
        let long = read_after(dir.path(), "db", first.pos.unwrap(), 100, 8).unwrap();
        assert_eq!(lines(&long), [(300, "cccc")]);
    }

    #[test]
    fn a_log_is_read_and_written_only_as_a_file_of_the_checkouts_own_log_directory() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let logs = dir.path().join("logs");
        fs::create_dir_all(&logs).unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let outside = elsewhere.path().join("other.log");
        fs::write(&outside, "1 dummy line of another checkout\n").unwrap();
        let pos = LogPos { dev: 0, ino: 0, offset: 0, gen: None, check: None };
        let refused = |service: &str, why: &str| {
            let e = tail(dir.path(), service, 10, None).expect_err(service);
            assert!(e.to_string().contains(why), "{service}: {e}");
            let e = read_after(dir.path(), service, pos, 10, LOGS_LIMIT).expect_err(service);
            assert!(e.to_string().contains(why), "{service}: {e}");
        };
        // A name that is no service's (a path out of the directory) opens nothing.
        fs::write(dir.path().join("spec.log"), "1 dummy\n").unwrap();
        for name in ["../spec", "a/b", "..", "", "nul\0"] {
            assert_eq!(tail(dir.path(), name, 10, None).unwrap_err().kind(), std::io::ErrorKind::InvalidInput, "{name:?}");
            assert_eq!(read_after(dir.path(), name, pos, 10, LOGS_LIMIT).unwrap_err().kind(), std::io::ErrorKind::InvalidInput, "{name:?}");
        }
        // A link in a log's place, current or rotated, is not followed, for reading or writing.
        symlink(&outside, logs.join("web.log")).unwrap();
        refused("web", "symbolic link");
        let q = LogQueue::new(1024);
        let s = q.sender();
        assert!(s.send(b"2 a dummy record\n".to_vec(), Duration::ZERO));
        drop(s);
        write_log(&q, dir.path(), "web");
        assert_eq!(fs::read_to_string(&outside).unwrap(), "1 dummy line of another checkout\n", "written through the link");
        fs::remove_file(logs.join("web.log")).unwrap();
        symlink(&outside, logs.join("web.log.1")).unwrap();
        refused("web", "symbolic link");
        fs::remove_file(logs.join("web.log.1")).unwrap();
        // Nor is a link in the log directory's place.
        let moved = dir.path().join("logs-elsewhere");
        fs::rename(&logs, &moved).unwrap();
        fs::write(elsewhere.path().join("web.log"), "1 dummy\n").unwrap();
        symlink(elsewhere.path(), &logs).unwrap();
        refused("web", "symbolic link");
        fs::remove_file(&logs).unwrap();
        fs::rename(&moved, &logs).unwrap();
        // A FIFO in a log's place is refused at once, never waited on.
        let fifo = std::ffi::CString::new(logs.join("pipe.log").into_os_string().into_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        refused("pipe", "not a regular file");
        // Ordinary names read as before; no log yet is no output, not an error.
        for name in ["api.v2", "My Service", "...", "web"] {
            append(&log_path(dir.path(), name), "5 dummy\n");
            let (records, _, at) = tail(dir.path(), name, 10, None).unwrap();
            assert_eq!(records, [Record { at_ms: 5, line: "dummy".into() }], "{name}");
            assert!(read_after(dir.path(), name, at.unwrap(), 10, LOGS_LIMIT).unwrap().records.is_empty());
        }
        assert!(tail(dir.path(), "quiet", 10, None).unwrap().2.is_none());
        fs::remove_dir_all(&logs).unwrap();
        assert!(tail(dir.path(), "web", 10, None).unwrap().2.is_none());
    }

    #[test]
    fn a_record_left_cut_in_the_log_is_ended_before_the_note_of_what_was_dropped() {
        // What a crash, or a failed write the filesystem would not cut back, leaves: a record
        // without its newline. The writer ends that line before anything else.
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("logs")).unwrap();
        let path = log_path(dir.path(), "svc");
        fs::write(&path, "1 first\n2 cut sho").unwrap();
        let q = LogQueue::new(8);
        let s = q.sender();
        assert!(s.send(b"3 kept\n".to_vec(), Duration::ZERO));
        assert!(!s.send(b"4 dropped\n".to_vec(), Duration::ZERO));
        drop(s);
        // The record that was kept is written; the one dropped after it is noted at the end.
        write_log(&q, dir.path(), "svc");
        let text = fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[..3], ["1 first", "2 cut sho", "3 kept"], "{text}");
        assert!(lines[3].ends_with(" [stack] 1 line(s) of output (10 bytes) dropped: the log writer fell behind"), "{text}");
        assert!(text.ends_with('\n') && lines.len() == 4, "{text}");
        let (records, _, _) = tail(dir.path(), "svc", 10, None).unwrap();
        assert!(records[3].at_ms > 0 && records[3].line.starts_with("[stack] "), "the note is a record of its own: {records:?}");

        // A write that fails with nothing written leaves the file as it was: no line is ended
        // that was not cut.
        let mut out = LogOut::open(dir.path(), "svc").unwrap();
        assert!(!out.cut);
        out.file = fs::File::open(&path).unwrap();
        assert!(out.append(b"5 never\n").is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
        let mut again = LogOut::open(dir.path(), "svc").unwrap();
        again.append(b"6 after\n").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), format!("{text}6 after\n"));
    }

    #[test]
    fn a_cursor_returns_each_record_once_with_its_stamp_repeats_included() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("logs")).unwrap();
        let path = log_path(dir.path(), "db");
        append(&path, "100 same\n200 same\n300 part");
        // A tail leaves a record still being written for the next read.
        let (records, _, pos) = tail(dir.path(), "db", 10, None).unwrap();
        assert_eq!(records.iter().map(|r| (r.at_ms, r.line.as_str())).collect::<Vec<_>>(), [(100, "same"), (200, "same")]);
        let pos = pos.unwrap();
        assert_eq!(pos.offset, 18);
        let read = read_after(dir.path(), "db", pos, 100, LOGS_LIMIT).unwrap();
        assert!(read.records.is_empty() && read.pos == Some(pos) && read.gap.is_none() && !read.more);
        append(&path, "ial\n400 same\nunstamped\n");
        let read = read_after(dir.path(), "db", pos, 100, LOGS_LIMIT).unwrap();
        assert_eq!(lines(&read), [(300, "partial"), (400, "same"), (0, "unstamped")]);
        // Nothing new: nothing read again.
        let again = read_after(dir.path(), "db", read.pos.unwrap(), 100, LOGS_LIMIT).unwrap();
        assert!(again.records.is_empty() && again.pos == read.pos);
        // Limits: a record count and a byte count, each resumed from where it stopped.
        append(&path, "500 a\n600 b\n700 c\n");
        let first = read_after(dir.path(), "db", read.pos.unwrap(), 2, LOGS_LIMIT).unwrap();
        assert_eq!((lines(&first), first.more), (vec![(500, "a"), (600, "b")], true));
        let rest = read_after(dir.path(), "db", first.pos.unwrap(), 2, LOGS_LIMIT).unwrap();
        assert_eq!((lines(&rest), rest.more), (vec![(700, "c")], false));
        let bytes = read_after(dir.path(), "db", read.pos.unwrap(), 100, 8).unwrap();
        assert_eq!((lines(&bytes), bytes.more), (vec![(500, "a")], true));
    }

    #[test]
    fn a_read_says_more_only_while_whole_records_are_left_never_for_one_still_being_written() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("logs")).unwrap();
        let path = log_path(dir.path(), "db");
        append(&path, "100 a\n200 b\n300 par");
        let start = log_start(dir.path(), "db").unwrap().unwrap();
        // Stopped by the record limit with only a record still being written after it.
        let read = read_after(dir.path(), "db", start, 2, LOGS_LIMIT).unwrap();
        assert_eq!((lines(&read), read.more), (vec![(100, "a"), (200, "b")], false));
        // Stopped by the byte limit, likewise; and with a whole record left, more.
        let read = read_after(dir.path(), "db", start, 100, 12).unwrap();
        assert_eq!((lines(&read), read.more), (vec![(100, "a"), (200, "b")], false));
        let read = read_after(dir.path(), "db", start, 1, LOGS_LIMIT).unwrap();
        assert_eq!((lines(&read), read.more), (vec![(100, "a")], true));
        // A limit of no records says more only for a whole one.
        let end = read_after(dir.path(), "db", start, 2, LOGS_LIMIT).unwrap().pos.unwrap();
        assert!(!read_after(dir.path(), "db", end, 0, LOGS_LIMIT).unwrap().more);
        // The rotated file read to its end at the limit: more only if the newer file holds a
        // whole record.
        fs::rename(&path, older_log(&path)).unwrap();
        append(&path, "400 c");
        let read = read_after(dir.path(), "db", end, 1, LOGS_LIMIT).unwrap();
        assert_eq!((lines(&read), read.more), (vec![(300, "par")], false));
        append(&path, "\n");
        let read = read_after(dir.path(), "db", end, 1, LOGS_LIMIT).unwrap();
        assert_eq!((lines(&read), read.more), (vec![(300, "par")], true));
        let rest = read_after(dir.path(), "db", read.pos.unwrap(), 1, LOGS_LIMIT).unwrap();
        assert_eq!((lines(&rest), rest.more), (vec![(400, "c")], false));
    }

    /// `service`'s log rotated twice since a cursor was taken at the end of its file `A`: once as
    /// the writer does (`A` becomes the rotated file, `B` the current one), then again with the
    /// new current file recycling `A`'s inode, as ext4 may once `A` is replaced: `B` is rotated
    /// and `A`'s inode holds `text`, under the header of generation `gen` (none: an older
    /// writer's file).
    fn rotate_twice_recycling(dir: &Path, service: &str, b: &str, gen: Option<u128>, text: &str) {
        let path = log_path(dir, service);
        let (older, spare) = (older_log(&path), dir.join("spare"));
        fs::rename(&path, &older).unwrap();
        fs::write(&path, b).unwrap();
        // `A`, replaced by the second rotation, kept open by its inode alone ...
        fs::rename(&older, &spare).unwrap();
        fs::rename(&path, &older).unwrap();
        // ... and reused for the new current file.
        let mut file = fs::OpenOptions::new().write(true).truncate(true).open(&spare).unwrap();
        file.write_all(&gen.map(log_header).unwrap_or_default()).unwrap();
        file.write_all(text.as_bytes()).unwrap();
        fs::rename(&spare, &path).unwrap();
    }

    #[test]
    fn a_cursor_two_rotations_behind_is_never_taken_for_a_new_file_on_its_recycled_inode() {
        use std::os::unix::fs::MetadataExt;
        let a = "100 a1\n200 a2\n";
        // The new file on `A`'s inode: as long as `A` was when the cursor was taken, longer, or
        // holding the very records `A` did; and shorter.
        let equal = "400 c1\n500 c2\n";
        let grown = "400 c1\n500 c2\n600 c3\n";
        let shorter = "4 c\n";
        let b = |gen: Option<u128>| format!("{}300 b\n", gen.map(|g| String::from_utf8(log_header(g)).unwrap()).unwrap_or_default());
        let records = |text: &str| -> Vec<(u64, String)> { text.lines().map(Record::parse).map(|r| (r.at_ms, r.line)).collect() };
        let got = |read: &LogRead| -> Vec<(u64, String)> { read.records.iter().map(|r| (r.at_ms, r.line.clone())).collect() };
        // Files Stack's writer made (each with its header): whatever the new file holds, the
        // cursor's file is gone, and every file kept is read from its start.
        for (case, text) in [("equal", equal), ("grown", grown), ("the same records", a), ("shorter", shorter)] {
            let dir = tempfile::tempdir().unwrap();
            fs::create_dir_all(dir.path().join("logs")).unwrap();
            let path = log_path(dir.path(), "db");
            fs::write(&path, [log_header(1), a.as_bytes().to_vec()].concat()).unwrap();
            let pos = tail(dir.path(), "db", 10, None).unwrap().2.unwrap();
            assert_eq!((pos.gen, pos.offset), (Some(1), (HEADER_LEN + a.len()) as u64));
            rotate_twice_recycling(dir.path(), "db", &b(Some(2)), Some(3), text);
            assert_eq!((fs::metadata(&path).unwrap().dev(), fs::metadata(&path).unwrap().ino()), (pos.dev, pos.ino), "{case}: the inode was recycled");
            let read = read_after(dir.path(), "db", pos, 100, LOGS_LIMIT).unwrap();
            assert_eq!((got(&read), read.gap), ([records("300 b\n"), records(text)].concat(), Some(Gap::Rotated)), "{case}");
            // And the cursor it gave reads on from there.
            append(&path, "700 next\n");
            let next = read_after(dir.path(), "db", read.pos.unwrap(), 100, LOGS_LIMIT).unwrap();
            assert_eq!((got(&next), next.gap), (records("700 next\n"), None), "{case}");
        }
        // Files an older writer made (no header): another record before the cursor's offset shows
        // another file. Within what headerless files can show: the same record there is taken
        // for the cursor's file, and a file shorter than the cursor for it cut.
        for (case, text, expected, gap) in [
            ("equal", equal, [records("300 b\n"), records(equal)].concat(), Some(Gap::Rotated)),
            ("grown", grown, [records("300 b\n"), records(grown)].concat(), Some(Gap::Rotated)),
            ("the same records", a, Vec::new(), None),
            ("shorter", shorter, records(shorter), Some(Gap::Truncated)),
        ] {
            let dir = tempfile::tempdir().unwrap();
            fs::create_dir_all(dir.path().join("logs")).unwrap();
            let path = log_path(dir.path(), "db");
            fs::write(&path, a).unwrap();
            let pos = tail(dir.path(), "db", 10, None).unwrap().2.unwrap();
            assert_eq!((pos.gen, pos.offset), (None, a.len() as u64));
            rotate_twice_recycling(dir.path(), "db", &b(None), None, text);
            assert_eq!(fs::metadata(&path).unwrap().ino(), pos.ino, "{case}: the inode was recycled");
            let read = read_after(dir.path(), "db", pos, 100, LOGS_LIMIT).unwrap();
            assert_eq!((got(&read), read.gap), (expected, gap), "{case}, without headers");
        }
    }

    #[test]
    fn a_cursor_an_older_stack_gave_or_one_in_a_file_cut_by_hand_rereads_rather_than_skips() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("logs")).unwrap();
        let path = log_path(dir.path(), "db");
        fs::write(&path, [log_header(7), b"100 a\n200 b\n".to_vec()].concat()).unwrap();
        let pos = tail(dir.path(), "db", 10, None).unwrap().2.unwrap();
        // A `v1` cursor names the file by device and inode alone: never trusted, the oldest file
        // kept is read again from its start, said as a gap.
        let v1 = LogPos { gen: None, check: None, ..pos };
        let read = read_after(dir.path(), "db", v1, 100, LOGS_LIMIT).unwrap();
        assert_eq!((lines(&read), read.gap), (vec![(100, "a"), (200, "b")], Some(Gap::Rotated)));
        assert_eq!(read.pos, Some(pos), "the cursor it gives is a checked one");
        fs::rename(&path, older_log(&path)).unwrap();
        fs::write(&path, [log_header(8), b"300 c\n".to_vec()].concat()).unwrap();
        let read = read_after(dir.path(), "db", v1, 100, LOGS_LIMIT).unwrap();
        assert_eq!((lines(&read), read.gap), (vec![(100, "a"), (200, "b"), (300, "c")], Some(Gap::Rotated)));
        let at_c = read.pos.unwrap();
        // Cut by hand below the cursor, its header kept, and written past the cursor again:
        // another record before the cursor's offset, so it is read again from its start.
        fs::OpenOptions::new().write(true).open(&path).unwrap().set_len(HEADER_LEN as u64).unwrap();
        append(&path, "4 xxxxxxx\n5 y\n");
        let read = read_after(dir.path(), "db", at_c, 100, LOGS_LIMIT).unwrap();
        assert_eq!((lines(&read), read.gap), (vec![(4, "xxxxxxx"), (5, "y")], Some(Gap::Truncated)));
        // Cut to nothing (its header gone) and written again by the writer that has it open.
        let at_y = read.pos.unwrap();
        fs::OpenOptions::new().write(true).open(&path).unwrap().set_len(0).unwrap();
        append(&path, "6 zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz\n");
        let read = read_after(dir.path(), "db", at_y, 100, LOGS_LIMIT).unwrap();
        assert_eq!((lines(&read), read.gap), (vec![(6, "z".repeat(61).as_str())], Some(Gap::Truncated)));
        // From there, the headerless file is read on by its records.
        append(&path, "7 w\n");
        let read = read_after(dir.path(), "db", read.pos.unwrap(), 100, LOGS_LIMIT).unwrap();
        assert_eq!((lines(&read), read.gap), (vec![(7, "w")], None));
    }

    #[test]
    fn the_writer_heads_every_file_it_makes_with_a_generation_of_its_own() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("logs")).unwrap();
        let path = log_path(dir.path(), "svc");
        let generation = |path: &Path| header_generation(&fs::read(path).unwrap());
        // What a crash between making a file and renaming it into place leaves is replaced.
        fs::write(dir.path().join("logs/svc.log.new"), "junk").unwrap();
        let mut out = LogOut::open(dir.path(), "svc").unwrap();
        let first = generation(&path).expect("a header");
        assert!(!dir.path().join("logs/svc.log.new").exists());
        assert_eq!((out.len, out.cut), (HEADER_LEN as u64, false));
        out.append(b"1 a\n").unwrap();
        let out = out.rotate(dir.path(), "svc").unwrap();
        let second = generation(&path).expect("a header");
        assert_eq!(generation(&older_log(&path)), Some(first));
        assert_ne!(first, second);
        drop(out);
        // Opened again (a restart): the file is kept, header and all.
        let mut again = LogOut::open(dir.path(), "svc").unwrap();
        again.append(b"2 b\n").unwrap();
        assert_eq!(generation(&path), Some(second));
        // An empty file in its place (cut by hand, or an older writer's) is given one.
        fs::write(&path, "").unwrap();
        LogOut::open(dir.path(), "svc").unwrap();
        assert!(generation(&path).is_some_and(|g| g != second));
        // Readers never see a header as a record, at the start of a window or of a read.
        fs::write(&path, [log_header(9), b"3 c\n4 d\n".to_vec()].concat()).unwrap();
        let (records, truncated, pos) = tail(dir.path(), "svc", 10, None).unwrap();
        assert_eq!(records.iter().map(|r| r.line.as_str()).collect::<Vec<_>>(), ["a", "c", "d"]);
        assert!(!truncated);
        let start = log_start(dir.path(), "svc").unwrap().unwrap();
        assert_eq!((start.gen, start.offset), (Some(first), HEADER_LEN as u64));
        let read = read_after(dir.path(), "svc", start, 100, LOGS_LIMIT).unwrap();
        assert_eq!((lines(&read), read.gap, read.pos), (vec![(1, "a"), (3, "c"), (4, "d")], None, pos));
        for limit in [4, HEADER_LEN as u64 + 4, HEADER_LEN as u64 + 8] {
            let (records, _, _) = tail_within(dir.path(), "svc", 10, None, limit).unwrap();
            assert!(records.iter().all(|r| r.at_ms > 0), "{limit}: {records:?}");
        }
    }

    #[test]
    fn a_cursor_follows_a_rotation_and_reports_what_it_could_not_return() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("logs")).unwrap();
        let path = log_path(dir.path(), "db");
        let older = older_log(&path);
        append(&path, "100 a\n");
        let (_, _, pos) = tail(dir.path(), "db", 10, None).unwrap();
        let pos = pos.unwrap();
        // Rotated once: the rest of the old file, then the new one.
        append(&path, "200 b\n");
        fs::rename(&path, &older).unwrap();
        append(&path, "300 c\n");
        let read = read_after(dir.path(), "db", pos, 100, LOGS_LIMIT).unwrap();
        assert_eq!((lines(&read), read.gap), (vec![(200, "b"), (300, "c")], None));
        let at_c = read.pos.unwrap();
        // A limit inside the rotated file resumes in it.
        let one = read_after(dir.path(), "db", pos, 1, LOGS_LIMIT).unwrap();
        assert_eq!((lines(&one), one.more), (vec![(200, "b")], true));
        let next = read_after(dir.path(), "db", one.pos.unwrap(), 1, LOGS_LIMIT).unwrap();
        assert_eq!(lines(&next), [(300, "c")]);
        // Rotated twice since: what was between is gone, and said so.
        fs::rename(&path, &older).unwrap();
        append(&path, "400 d\n");
        fs::rename(&path, &older).unwrap();
        append(&path, "500 e\n");
        let read = read_after(dir.path(), "db", pos, 100, LOGS_LIMIT).unwrap();
        assert_eq!((lines(&read), read.gap), (vec![(400, "d"), (500, "e")], Some(Gap::Rotated)));
        // A rotated file cut mid-record (a crash) gives that record as it is.
        let cursor = read.pos.unwrap();
        append(&path, "600 cut");
        fs::rename(&path, &older).unwrap();
        append(&path, "700 f\n");
        let read = read_after(dir.path(), "db", cursor, 100, LOGS_LIMIT).unwrap();
        assert_eq!((lines(&read), read.gap), (vec![(600, "cut"), (700, "f")], None));
        // Truncated under the cursor: read again from its start.
        let cursor = read.pos.unwrap();
        fs::OpenOptions::new().write(true).truncate(true).open(&path).unwrap();
        append(&path, "8 g\n");
        let read = read_after(dir.path(), "db", cursor, 100, LOGS_LIMIT).unwrap();
        assert_eq!((lines(&read), read.gap), (vec![(8, "g")], Some(Gap::Truncated)));
        // No log at all: nothing, and the cursor kept.
        fs::remove_file(&path).unwrap();
        fs::remove_file(&older).unwrap();
        let read = read_after(dir.path(), "db", at_c, 100, LOGS_LIMIT).unwrap();
        assert!(read.records.is_empty() && read.pos == Some(at_c) && read.gap.is_none());
    }

    // ---- the preset HTTP readiness check ([`http_ready`]) ----

    /// The path the checks below ask for, which nothing else asks a port: a connection asking
    /// for another (from a process that kept a port number this test's listener was then given)
    /// is not the check's.
    const PROBE_PATH: &str = "/stack-http-probe-test";
    /// How long a test's server waits for the check, and the check's timeout where that is not
    /// what is tested: long enough for a loaded machine, and a test fails rather than hangs.
    const BOUND: Duration = Duration::from_secs(30);

    /// The first connection on `listener` whose request line asks for [`PROBE_PATH`] (directly
    /// or as a proxy's absolute URL), found by `until` or `None`: with what it sent, its whole
    /// request head when `whole_head`, else at least that line. No one peer is waited on: every
    /// connection is read as its bytes come, and one asking for another path, or closing, is
    /// dropped (a stray connection to a port number this listener was given is not the check).
    fn find_check(listener: &std::net::TcpListener, until: Instant, whole_head: bool) -> Option<(std::net::TcpStream, String)> {
        listener.set_nonblocking(true).unwrap();
        let mut peers: Vec<(std::net::TcpStream, Vec<u8>)> = Vec::new();
        while Instant::now() < until {
            while let Ok((conn, _)) = listener.accept() {
                conn.set_nonblocking(true).unwrap();
                peers.push((conn, Vec::new()));
            }
            let mut i = 0;
            while i < peers.len() {
                let (conn, got) = &mut peers[i];
                let mut buf = [0u8; 4096];
                let open = match conn.read(&mut buf) {
                    Ok(0) => false,
                    Ok(n) => {
                        got.extend_from_slice(&buf[..n]);
                        true
                    }
                    Err(e) => e.kind() == std::io::ErrorKind::WouldBlock,
                };
                let line = got.windows(2).position(|w| w == b"\r\n").map(|end| String::from_utf8_lossy(&got[..end]).into_owned());
                let asks = line.map(|l| l.split(' ').nth(1).is_some_and(|target| target.ends_with(PROBE_PATH)));
                let found = asks == Some(true) && (!whole_head || got.windows(4).any(|w| w == b"\r\n\r\n"));
                if found {
                    let (conn, got) = peers.swap_remove(i);
                    conn.set_nonblocking(false).unwrap();
                    return Some((conn, String::from_utf8_lossy(&got).into_owned()));
                }
                if asks == Some(false) || !open || got.len() > 65_536 {
                    peers.swap_remove(i);
                } else {
                    i += 1;
                }
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        None
    }

    /// Whether a connection to `listener` asked for [`PROBE_PATH`], directly or through it as a
    /// proxy: what reached it is looked at for a second.
    fn asked_for_the_check(listener: &std::net::TcpListener) -> bool {
        find_check(listener, Instant::now() + Duration::from_secs(1), false).is_some()
    }

    /// A loopback server that answers the check with `answer`, then closes the connection; the
    /// request head it read. Its thread ends by [`BOUND`] whatever the check does.
    fn http_server(answer: impl Into<String>) -> (u16, std::thread::JoinHandle<String>) {
        http_server_then(answer, |_| {})
    }

    /// [`http_server`], with `end` given the connection once the answer is written.
    fn http_server_then(answer: impl Into<String>, end: impl FnOnce(std::net::TcpStream) + Send + 'static) -> (u16, std::thread::JoinHandle<String>) {
        let answer = answer.into();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let until = Instant::now() + BOUND;
        let server = std::thread::spawn(move || {
            let (mut conn, head) = find_check(&listener, until, true).expect("the check never came");
            let _ = conn.write_all(answer.as_bytes());
            end(conn);
            head
        });
        (port, server)
    }

    /// The test server answers the check while an earlier connection, part of a request sent,
    /// stays open and silent.
    #[test]
    fn http_probe_test_server_serves_the_check_past_an_idle_connection() {
        let (port, server) = http_server("HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n");
        let mut idle = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        idle.write_all(b"GET ").unwrap();
        assert_eq!(http_ready(port, PROBE_PATH, BOUND), Ok(()));
        server.join().unwrap();
        drop(idle);
    }

    #[test]
    fn http_probe_passes_on_a_success_status() {
        let (port, server) = http_server("HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok");
        assert_eq!(http_ready(port, PROBE_PATH, BOUND), Ok(()));
        let head = server.join().unwrap().to_ascii_lowercase();
        assert!(head.starts_with(&format!("get {PROBE_PATH} http/1.1\r\n")), "{head:?}");
        assert!(head.contains(&format!("host: 127.0.0.1:{port}\r\n")), "{head:?}");
        // No compression asked for, as curl without `--compressed`.
        assert!(!head.contains("accept-encoding"), "{head:?}");
    }

    #[test]
    fn http_probe_fails_when_nothing_listens() {
        // Port 0, which nothing can listen on, whatever runs alongside: the connection fails at
        // once (macOS: EADDRNOTAVAIL; Linux: ECONNREFUSED), rather than waiting for an answer.
        let e = http_ready(0, PROBE_PATH, BOUND).unwrap_err();
        assert!(e.starts_with("http://127.0.0.1:0/") && !e.contains("no complete answer"), "{e}");
        assert_eq!(main_http_probe(&["0".into(), PROBE_PATH.into()]), 1);
        assert_eq!(main_http_probe(&["0".into()]), 2);
        assert_eq!(main_http_probe(&["port".into(), PROBE_PATH.into()]), 2);
    }

    #[test]
    fn http_probe_fails_on_an_error_status_and_takes_a_redirect_as_an_answer() {
        // As `curl -f`: 400 and above fail.
        for (answer, code) in [("HTTP/1.1 503 Service Unavailable\r\ncontent-length: 0\r\n\r\n", 503), ("HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n", 404)] {
            let (port, server) = http_server(answer);
            let e = http_ready(port, PROBE_PATH, BOUND).unwrap_err();
            assert!(e.ends_with(&format!("the server answered HTTP {code}")), "{e}");
            server.join().unwrap();
        }
        // As `curl` without `-L`: a redirect is an answer, and where it points is never asked.
        let elsewhere = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let answer = format!("HTTP/1.1 302 Found\r\nlocation: http://127.0.0.1:{}{PROBE_PATH}\r\ncontent-length: 0\r\n\r\n", elsewhere.local_addr().unwrap().port());
        let (port, server) = http_server(answer);
        assert_eq!(http_ready(port, PROBE_PATH, BOUND), Ok(()));
        server.join().unwrap();
        assert!(!asked_for_the_check(&elsewhere));
    }

    #[test]
    fn http_probe_needs_the_whole_body_however_long() {
        // A body one byte short of its length, the connection closed: curl's exit 18.
        let body = "a".repeat(65_536);
        let (port, server) = http_server(format!("HTTP/1.1 200 OK\r\ncontent-length: 65537\r\n\r\n{body}"));
        let e = http_ready(port, PROBE_PATH, BOUND).unwrap_err();
        assert!(!e.contains("no complete answer") && !e.contains("answered HTTP"), "{e}");
        server.join().unwrap();
        // A complete one passes, whatever its length.
        let body = "a".repeat(300_000);
        let (port, server) = http_server(format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n{body}", body.len()));
        assert_eq!(http_ready(port, PROBE_PATH, BOUND), Ok(()));
        server.join().unwrap();
    }

    #[test]
    fn http_probe_gives_up_at_its_timeout() {
        // Listening but never accepting: the connection queues and nothing ever answers.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let e = http_ready(port, PROBE_PATH, Duration::from_millis(300)).unwrap_err();
        assert_eq!(e, format!("http://127.0.0.1:{port}{PROBE_PATH}: no complete answer within 300ms"));
        drop(listener);
    }

    /// A known body-handling difference from `curl -fsS`, accepted (see [`http_ready`]): a
    /// complete body labelled gzip, unasked, that is not gzip fails (curl passed it).
    #[test]
    fn http_probe_rejects_an_unasked_invalid_gzip_body_known_difference() {
        let (port, server) = http_server("HTTP/1.1 200 OK\r\ncontent-encoding: gzip\r\ncontent-length: 4\r\n\r\nnope");
        let e = http_ready(port, PROBE_PATH, BOUND).unwrap_err();
        assert!(e.contains("gzip decompression failed"), "{e}");
        server.join().unwrap();
    }

    /// A known body-handling difference from `curl -fsS`, accepted (see [`http_ready`]): a
    /// chunked body closed after its final `0` chunk line, before the blank line that ends it,
    /// passes (curl: exit 18).
    #[test]
    fn http_probe_accepts_an_unterminated_final_chunk_known_difference() {
        let (port, server) = http_server("HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n2\r\nok\r\n0\r\n");
        assert_eq!(http_ready(port, PROBE_PATH, BOUND), Ok(()));
        server.join().unwrap();
    }

    /// A known body-handling difference from `curl -fsS`, accepted (see [`http_ready`]): a body
    /// framed by the connection's close that ends in a reset passes (curl: exit 56).
    #[test]
    fn http_probe_accepts_a_reset_ending_a_close_delimited_body_known_difference() {
        // Far more body than the socket buffers between the two ends can hold (some MiB each on
        // macOS and Linux), so every write completes only while the check reads the body: a
        // check that stopped at the head would close the connection and fail a write. Only then
        // is the connection reset (SO_LINGER 0), so the reset ends a body being read.
        const BODY: usize = 64 * 1024 * 1024;
        let (port, server) = http_server_then("HTTP/1.1 200 OK\r\nconnection: close\r\n\r\n", |mut conn| {
            use std::os::fd::AsRawFd;
            conn.set_write_timeout(Some(BOUND)).unwrap();
            let chunk = vec![b'a'; 64 * 1024];
            for written in (0..BODY).step_by(chunk.len()) {
                conn.write_all(&chunk).unwrap_or_else(|e| panic!("the check stopped reading the body after {written} bytes: {e}"));
            }
            let linger = libc::linger { l_onoff: 1, l_linger: 0 };
            // SAFETY: a valid socket and a `linger` of the size given.
            let set = unsafe { libc::setsockopt(conn.as_raw_fd(), libc::SOL_SOCKET, libc::SO_LINGER, (&linger as *const libc::linger).cast(), std::mem::size_of::<libc::linger>() as libc::socklen_t) };
            assert_eq!(set, 0, "{}", std::io::Error::last_os_error());
        });
        assert_eq!(http_ready(port, PROBE_PATH, BOUND), Ok(()));
        server.join().unwrap();
    }

    /// The command [`preset_ready`] gives reaches the executable whole through `sh`, whatever
    /// its path holds.
    #[test]
    fn http_probe_command_reaches_its_executable_through_sh() {
        let dir = tempfile::tempdir().unwrap();
        let odd = dir.path().join("it's a $HOME dir");
        fs::create_dir(&odd).unwrap();
        let exe = odd.join("stack");
        fs::write(&exe, "#!/bin/sh\nprintf '%s\\n' \"$0\" \"$@\"\n").unwrap();
        fs::set_permissions(&exe, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let out = std::process::Command::new("/bin/sh").args(["-c", &http_probe_command(&exe, 21001, PROBE_PATH)]).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(String::from_utf8(out.stdout).unwrap(), format!("{}\n{HTTP_PROBE}\n21001\n{PROBE_PATH}\n", exe.display()));
    }

    /// Run again as a child with every proxy variable naming a server of its own: the check
    /// still goes straight to the port, and the proxy is never contacted.
    #[test]
    fn http_probe_ignores_proxy_variables() {
        const CHILD: &str = "STACK_TEST_HTTP_PROBE_PORT";
        if let Some(port) = std::env::var_os(CHILD) {
            let port: u16 = port.to_str().unwrap().parse().unwrap();
            assert_eq!(http_ready(port, PROBE_PATH, BOUND), Ok(()));
            return;
        }
        let proxy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy_url = format!("http://127.0.0.1:{}", proxy.local_addr().unwrap().port());
        let (port, server) = http_server("HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n");
        let name = format!("{}::http_probe_ignores_proxy_variables", module_path!().split_once("::").unwrap().1);
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child.args([name.as_str(), "--exact", "--test-threads=1"]).env(CHILD, port.to_string());
        for var in ["http_proxy", "HTTP_PROXY", "https_proxy", "HTTPS_PROXY", "all_proxy", "ALL_PROXY"] {
            child.env(var, &proxy_url);
        }
        child.env_remove("no_proxy").env_remove("NO_PROXY");
        let out = child.output().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success() && stdout.contains("1 passed"), "{stdout}\n{}", String::from_utf8_lossy(&out.stderr));
        server.join().unwrap();
        assert!(!asked_for_the_check(&proxy));
    }
}
