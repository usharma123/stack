//! Sessions: one running instance of a project on this machine.
//!
//! The session record says what stack started; it is never treated as proof of what is running.
//! Every `exec` and `status` re-checks each service against the supervisor and, where the service
//! type allows, confirms over the app's own connection settings that it reaches *this* instance.
//! Connection variables for a service that fails the check are withheld from commands.

use crate::error::{io_error, Result, StackError};
use crate::hash::sha256_hex;
use crate::compose::{Composed, Entry};
use crate::manifest::{Service, Task};
use crate::ports;
use crate::runtime::preset::Preset;
use crate::project::{self, Ctx, Report};
use crate::supervisor::{self, DaemonStatus, WARM_OUTPUT};
use crate::secrets::{self, Grant};
use crate::state::{now, pid_alive, project_key, project_lock, read_json, write_json};
use crate::timing::Timings;
use crate::lease::LeaseSummary;

mod endpoints;
mod gc_pass;
mod managed;
mod native;
mod prepare;
use crate::commands;
pub use crate::commands::RunningCommand;
use endpoints::{poison, Bindings};
pub use endpoints::UNVERIFIED_HOST;
pub use prepare::{up_with, Prepare, ReassignedPort, UpOptions};
pub(crate) use gc_pass::readable_session;
pub use native::StoreGc;
pub use gc_pass::{gc_plan, gc_with, DeletedPlan, GcDryRun, GcOptions, GcPass, GcPlanned, GcSkipped, PlannedData, PlannedPort, PlannedService};
use indexmap::{IndexMap, IndexSet};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::net::{SocketAddr, TcpStream};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread::sleep;
use std::time::{Duration, Instant};

const READY_TIMEOUT: Duration = Duration::from_secs(90);
const STOP_TIMEOUT: Duration = Duration::from_secs(20);
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// How long `up` and `restart` may take in all, unless the caller says otherwise.
pub const DEFAULT_STARTUP_TIMEOUT: Duration = Duration::from_secs(600);
/// Time allowed past an expired deadline to record what a cut-short start launched.
const RECORD_GRACE: Duration = Duration::from_secs(10);
/// How long a finished command waits for a project lock another command holds, with or
/// without a deadline, before leaving a completion record for the next lifecycle command.
const RELEASE_GRACE: Duration = Duration::from_secs(1);

impl Ctx {
    /// The locked, writing compile of `install` and `up`; its failure is the `compile` step's.
    fn compile_to_install(&self) -> std::result::Result<Report, (&'static str, StackError)> {
        self.compile_locked(true).map_err(|e| ("compile", e))
    }

    fn session_file(&self) -> PathBuf {
        self.root.join(".stack").join("session.json")
    }

    fn index_file(&self) -> PathBuf {
        index_path(&self.state, &self.root)
    }
}

pub(crate) fn index_path(state: &Path, root: &Path) -> PathBuf {
    state
        .join("sessions")
        .join(format!("{}.json", project_key(root)))
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Session {
    pub id: String,
    pub project: PathBuf,
    /// Hash of stack.lock at start. A different lock means the running services are stale.
    pub lock_digest: String,
    /// Compiled configuration and primary ports at launch, including project overrides.
    #[serde(default)]
    pub config_digest: String,
    /// Recorded separately so `up` can tell whether a moved preset port belongs
    /// to a running service or to one that still needs to start.
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub secondary_ports: IndexMap<String, u16>,
    /// Coordinators currently executing against this generation. The next lifecycle command
    /// forgets those that have exited.
    #[serde(default)]
    pub active_executions: IndexMap<String, u32>,
    pub started_at: u64,
    /// Written before services start, so a failed or interrupted `up` still records what it may
    /// have launched. Cleared once every service verifies.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub launching: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease: Option<Lease>,
    pub services: IndexMap<String, ServiceRecord>,
    /// How to reach the supervisor without the project directory, so services can still be
    /// stopped after the project is deleted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<ProviderRecord>,
    /// Device and inode of the project directory at launch. A directory recreated at the same
    /// path is a different project and never inherits this session's authority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_dir_id: Option<(u64, u64)>,
    /// Creation time distinguishes directories when the filesystem reuses an inode.
    /// Older records and filesystems without birth times retain device/inode checks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_dir_created: Option<std::time::SystemTime>,
    /// The mount the project directory was on at launch (see [`crate::checkout::Location`]), so
    /// a missing or replaced directory is told from that mount not being there right now.
    /// Absent in records an earlier Stack kept, and where it could not be learned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_location: Option<crate::checkout::Location>,
    /// `stack up --label KEY=VALUE`: what the caller said this session is for, which `ps`,
    /// `status`, `logs` and `down` select checkouts by (see [`crate::labels`]). Kept across
    /// `up`s of the same checkout; a later `up --label` adds or replaces keys.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
}

/// The supervisor that runs a session's services: Stack's own (`supervisor: "stack"`, its
/// directory in `state_dir`). A session Stack 0.1.23 or earlier started names the binary of a
/// supervisor Stack no longer runs; it is still read, and refused (see [`retired_supervisor`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderRecord {
    // TEMPORARY: read-only, removed in 0.3.0 with the refusal of records this old.
    /// The retired supervisor's binary (sessions of Stack 0.1.23 and earlier); empty for Stack's
    /// own supervisor, and still written empty because 0.1.24 to 0.1.28 require the field.
    #[serde(default, rename = "pitchfork", with = "crate::state::required_path")]
    pub retired_binary: Option<PathBuf>,
    /// Stack's supervisor directory, or the retired supervisor's state directory.
    pub state_dir: PathBuf,
    /// `stack` for Stack's own supervisor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supervisor: Option<String>,
}

impl ProviderRecord {
    pub fn native(dir: PathBuf) -> Self {
        Self { retired_binary: None, state_dir: dir, supervisor: Some("stack".into()) }
    }

    /// The retired supervisor's binary, for a session Stack 0.1.23 or earlier started.
    pub fn legacy(&self) -> Option<&Path> {
        self.retired_binary.as_deref()
    }
}

/// The session's services run under the retired supervisor, started by Stack 0.1.23 or earlier.
fn legacy_provider(session: Option<&Session>) -> Option<&ProviderRecord> {
    session.and_then(|s| s.provider.as_ref()).filter(|p| p.legacy().is_some())
}

// TEMPORARY: removed in 0.3.0, when a session record this old is no longer read at all.
/// The refusal for a session Stack 0.1.23 or earlier started under a supervisor this Stack no
/// longer runs: control of those processes ended at 0.2.0, so nothing is asked of that
/// supervisor and no program is run. The details name each recorded process, and the hint the
/// records to remove once they are stopped.
pub(crate) fn retired_supervisor(ctx: &Ctx, session: &Session) -> StackError {
    retired_supervisor_at(&[ctx.index_file(), ctx.session_file()], session)
}

/// [`retired_supervisor`] when this checkout's session (one that can be read) is one an older
/// Stack started under its retired supervisor: for a command that reads the lock before it
/// takes the session (`snapshot save` and `restore`), so that refusal still comes first.
pub(crate) fn refuse_retired(ctx: &Ctx) -> Result<()> {
    let _guard = project_lock(&ctx.state, &ctx.root)?;
    match load(ctx) {
        Ok(Some(session)) if legacy_provider(Some(&session)).is_some() => Err(retired_supervisor(ctx, &session)),
        _ => Ok(()),
    }
}

/// [`retired_supervisor`] for the records at `records`.
pub(crate) fn retired_supervisor_at(records: &[PathBuf], session: &Session) -> StackError {
    let processes: Vec<Value> = session
        .services
        .iter()
        .filter_map(|(name, r)| r.pid.map(|pid| json!({ "service": name, "pid": pid, "alive": pid_alive(pid) })))
        .collect();
    let records: Vec<String> = records.iter().map(|p| format!("'{}'", p.to_string_lossy().replace('\'', "'\\''"))).collect();
    StackError::new(
        "session_stale",
        format!("the session of {} was started by an older Stack under a retired supervisor, which this Stack does not control", session.project.display()),
    )
    .hint(format!(
        "stop its processes yourself (`stack down` of the Stack release that started them does, or end the processes in the details), then remove the record: `rm -f {}`",
        records.join(" ")
    ))
    .details(processes)
}

/// When a session may be reclaimed. With neither field set it lives until `stack down`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Lease {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_secs: Option<u64>,
    /// A long-lived runner process; the session expires when it exits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_pid: Option<u32>,
    /// Which process `owner_pid` was when the lease named it (start time, boot, PID namespace),
    /// so a later process reusing the PID does not keep the session. Absent in a lease an
    /// earlier Stack recorded, whose owner is a bare PID (see [`crate::lease::owner_state`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<crate::lease::OwnerIdentity>,
    pub renewed_at: u64,
}

impl Lease {
    pub fn expired(&self, now: u64) -> Option<String> {
        if let Some(ttl) = self.ttl_secs {
            let idle = now.saturating_sub(self.renewed_at);
            if idle > ttl {
                return Some(format!("lease expired: idle {idle}s > ttl {ttl}s"));
            }
        }
        match self.owner_state()? {
            crate::lease::OwnerState::Exited(why) => Some(why),
            _ => None,
        }
    }

    /// Whether the owner process still runs, when the lease has one.
    pub fn owner_state(&self) -> Option<crate::lease::OwnerState> {
        self.owner_pid.map(|pid| crate::lease::owner_state(pid, self.owner.as_ref()))
    }

    /// The lease has an owner, and it is shown to have exited.
    pub fn owner_exited(&self) -> bool {
        matches!(self.owner_state(), Some(crate::lease::OwnerState::Exited(_)))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServiceRecord {
    /// The port is a logical reservation only. Never probe TCP for this service.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub uds: bool,
    pub port: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_dir: Option<String>,
    pub identity: Identity,
    pub verified_at: u64,
    /// When stack last started this process, in Unix milliseconds (taken before the
    /// supervisor's start call). Records from before 0.1.18, and processes they describe, lack
    /// it: then nothing is known about the files it loaded or where its output begins.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<u64>,
    /// The supervisor's qualified id for this daemon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<String>,
}

/// How strongly a service was verified.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Identity {
    /// Connected using the app's own settings and confirmed the server's data directory.
    Instance,
    /// Supervisor reports it running and the port accepts connections. Identity not checked.
    Liveness,
}

/// A live check of one service. Never cached: an observation at `checked_at`.
#[derive(Debug, Clone, Serialize)]
pub struct Check {
    #[serde(skip)]
    pub(crate) binding: Option<managed::Binding>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub uds: bool,
    pub service: String,
    pub ready: bool,
    pub port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub identity: Option<Identity>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// `reason` as a stable code an agent can branch on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason_code: Option<ReasonCode>,
    /// Connection variables poisoned or removed for commands because the service is not verified.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub withheld: Vec<String>,
    /// The connection variables a verified service gives commands, as they get them (see
    /// [`endpoints`]). Empty unless `ready`: an unverified service's are `withheld`.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub endpoints: BTreeMap<String, String>,
    /// Files under the service's `watch` paths modified after it started: the process may be
    /// running older code. Reported, not a verification failure.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub changed_since_start: Vec<String>,
    /// The `watch` paths hold more entries than one check examines; changes may be missed.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub watch_incomplete: bool,
    pub checked_at: u64,
    #[serde(skip)]
    data_dir: Option<String>,
    #[serde(skip)]
    provider_id: Option<String>,
    /// `server_encoding` reported by Postgres during wire verification, avoiding a second
    /// connection in [`encoding_warnings`].
    #[serde(skip)]
    server_encoding: Option<String>,
}

impl Check {
    /// The port for people: `-` when the service has none assigned (never a made-up `0`).
    pub fn port_label(&self) -> String {
        if self.uds { "unix".to_string() } else { self.port.map_or_else(|| "-".to_string(), |p| p.to_string()) }
    }

    /// Show verified URLs and addresses as redacted `NAME=value` pairs. If there
    /// are none, show all verified endpoint variables.
    pub fn endpoint_lines(&self) -> Vec<String> {
        if !self.ready {
            return Vec::new();
        }
        let addresses: Vec<String> = self.endpoints.iter()
            .filter(|(k, _)| k.ends_with("_URL") || k.ends_with("_ADDRESS"))
            .map(|(k, v)| format!("{k}={v}")).collect();
        if !addresses.is_empty() {
            return addresses;
        }
        self.endpoints.iter().map(|(k, v)| format!("{k}={v}")).collect()
    }
}

/// Why a service check failed, as a stable code beside the free-text `reason`. The values and
/// the action each calls for are listed in docs/user/commands.md.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasonCode {
    /// Nothing in this checkout launched it (`up`).
    NotLaunched,
    /// The last `up` did not finish verifying this launch (`up`).
    LaunchIncomplete,
    /// The compiled configuration changed since `up` (`up`).
    ConfigChanged,
    /// The process differs from the one `up` verified, or is gone (`up`).
    ProcessChanged,
    /// No port assigned (`compile`).
    NoPort,
    /// No instance token assigned for its identity probe (`compile`).
    NoToken,
    /// The supervisor does not know it (`up`).
    NotStarted,
    /// The supervisor reports it stopped, failed or still starting (`logs`, then `restart`).
    NotRunning,
    /// Its process is gone (`restart`).
    ProcessDead,
    /// It runs on a port other than this checkout's (`down`, then `up`).
    WrongPort,
    /// Its port does not accept connections (`logs`, then `restart`).
    PortClosed,
    /// A connection variable it needs is not set (`compile`, then `up`).
    EnvMissing,
    /// The identity check could not run or gave no answer (`logs`).
    ProbeFailed,
    /// The app's settings reach a different instance (`down`, then `up`).
    WrongInstance,
}

// ---- verification --------------------------------------------------------------------------

/// Services verified at once. A check mostly waits on a socket or a client process, so a few
/// threads hide that latency; the bound keeps a large stack from spawning every client at once.
const VERIFY_CONCURRENCY: usize = 8;

/// Check every service now. Services are independent, so they are checked concurrently; the
/// result keeps manifest order.
/// `supervisor`: on the native runtime, the checkout's supervisor directory, whose spec says
/// which store entry each preset service runs (see [`own_program`]).
fn verify_all(
    root: &Path,
    supervisor: Option<&Path>,
    report: &Report,
    env: &IndexMap<String, String>,
    statuses: &[DaemonStatus],
    timings: &Timings,
) -> Vec<Check> {
    verify_some(root, supervisor, report, env, statuses, timings, None)
}

/// The supervisor directory [`verify_all`] is given: the checkout's, on the native runtime.
fn native_supervisor(ctx: &Ctx) -> Option<PathBuf> {
    Some(supervisor_dir(ctx))
}

/// [`verify_all`] for `only` those services (all when `None`), in manifest order.
fn verify_some(
    root: &Path,
    supervisor: Option<&Path>,
    report: &Report,
    env: &IndexMap<String, String>,
    statuses: &[DaemonStatus],
    timings: &Timings,
    only: Option<&[String]>,
) -> Vec<Check> {
    let inherited = inherited_env(report.clean_env);
    let bindings = Bindings::new(report);
    let declared = secrets::declared(&report.stack);
    let check = |&(name, service): &(&String, &Service)| {
        let port = report.ports.get(name).copied();
        let status = statuses.iter().find(|d| d.name == *name);
        let mut check = Check {
            binding: None,
            uds: report.security.uds(service),
            service: name.clone(),
            ready: false,
            port,
            pid: status.and_then(|s| s.pid),
            identity: None,
            reason: None,
            reason_code: None,
            withheld: Vec::new(),
            endpoints: BTreeMap::new(),
            changed_since_start: Vec::new(),
            watch_incomplete: false,
            checked_at: now(),
            data_dir: status.and_then(|s| s.data_dir.clone()),
            provider_id: status.and_then(|s| s.id.clone()),
            server_encoding: None,
        };
        let started = Instant::now();
        let verified = verify_service(root, supervisor, report, name, status, env, &declared);
        if timings.enabled() {
            timings.record(&format!("verify.{name}"), started.elapsed());
        }
        match verified {
            Ok(VerifiedService { identity, binding, server_encoding }) => {
                check.ready = true;
                check.identity = Some(identity);
                check.server_encoding = server_encoding;
                check.endpoints = match &binding {
                    Some(b) => b.creds.bindings(false).into_iter().collect(),
                    None => port.map(|port| endpoints::verified(name, service, port, &report.secondary_ports, env)).unwrap_or_default(),
                };
                check.binding = binding;
            }
            Err((code, reason)) => {
                check.reason = Some(reason);
                check.reason_code = Some(code);
                check.withheld = bindings.withheld(name, service, env, &inherited);
                managed::withhold(&mut check, report, service);
            }
        }
        check
    };
    let services: Vec<(&String, &Service)> = report
        .stack
        .services
        .iter()
        .filter(|(name, _)| only.is_none_or(|only| only.contains(name)))
        .map(|(name, entry)| (name, &entry.value))
        .collect();
    concurrently(&services, VERIFY_CONCURRENCY, check)
}

/// `items.iter().map(f).collect()`, run on up to `limit` scoped threads. Results keep the order
/// of `items`; a panic in `f` is propagated to the caller.
fn concurrently<T: Sync, R: Send>(items: &[T], limit: usize, f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let workers = items.len().min(limit);
    if workers <= 1 {
        return items.iter().map(f).collect();
    }
    let next = std::sync::atomic::AtomicUsize::new(0);
    let bound = crate::process::inherit();
    let mut done: Vec<(usize, R)> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                scope.spawn(|| {
                    let _deadline = bound.enter();
                    let mut mine = Vec::new();
                    loop {
                        let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let Some(item) = items.get(i) else { break mine };
                        mine.push((i, f(item)));
                    }
                })
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|h| {
                h.join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
            })
            .collect()
    });
    done.sort_unstable_by_key(|&(i, _)| i);
    done.into_iter().map(|(_, r)| r).collect()
}

struct VerifiedService {
    identity: Identity,
    binding: Option<managed::Binding>,
    server_encoding: Option<String>,
}

/// A live SMTP socket alone cannot tell us whether the inbox is reachable. Check each
/// additional listener before advertising the service to commands or its dependents.
fn verify_service(
    root: &Path,
    supervisor: Option<&Path>,
    report: &Report,
    name: &str,
    status: Option<&DaemonStatus>,
    env: &IndexMap<String, String>,
    declared: &IndexSet<&str>,
) -> std::result::Result<VerifiedService, (ReasonCode, String)> {
    let service = &report.stack.services[name].value;
    let identity = managed::verify(root, supervisor, report, name, status, env, declared)?;
    if let Some(preset) = service.preset.as_deref().and_then(Preset::find).filter(|p| p.requires_secondary_ports()) {
        for (role, _) in preset.roles() {
            let key = format!("{name}.{role}");
            let port = report.secondary_ports.get(&key)
                .ok_or_else(|| (ReasonCode::NoPort, format!("no port assigned for {key}; run `stack compile`")))?;
            let addr = SocketAddr::from(([127, 0, 0, 1], *port));
            TcpStream::connect_timeout(&addr, Duration::from_millis(500))
                .map_err(|_| (ReasonCode::PortClosed, format!("{key} port {port} is not accepting connections")))?;
        }
    }
    Ok(identity)
}

#[cfg(test)]
fn verify_one(
    root: &Path,
    service: &Service,
    port: Option<u16>,
    status: Option<&DaemonStatus>,
    env: &IndexMap<String, String>,
    token: Option<&str>,
) -> std::result::Result<Identity, (ReasonCode, String)> {
    verify_one_in(root, None, service, port, status, env, token, &IndexSet::new(), false, None).map(|(id, _)| id)
}

fn running(port: Option<u16>, status: Option<&DaemonStatus>) -> std::result::Result<&DaemonStatus, (ReasonCode, String)> {
    use ReasonCode as R;
    let port = port.ok_or((R::NoPort, "no port assigned; run `stack compile`".to_string()))?;
    let status = status.ok_or((R::NotStarted, "not started".to_string()))?;
    if status.status != "running" {
        return Err((R::NotRunning, format!("supervisor reports '{}'", status.status)));
    }
    if let Some(pid) = status.pid {
        if !pid_alive(pid) {
            return Err((R::ProcessDead, format!("process {pid} is not alive")));
        }
    }
    if let Some(actual) = status.port {
        if actual != port {
            return Err((R::WrongPort, format!("running on port {actual}, but this checkout is assigned {port}; run `stack down && stack up`")));
        }
    }
    Ok(status)
}

/// `own`: the checkout's supervisor directory and the service's name: a preset's client, asked when the wire cannot ask, is run from the store entry the
/// service runs ([`own_program`]).
#[allow(clippy::too_many_arguments)]
fn verify_one_in(
    root: &Path,
    own: Option<(&Path, &str)>,
    service: &Service,
    port: Option<u16>,
    status: Option<&DaemonStatus>,
    env: &IndexMap<String, String>,
    token: Option<&str>,
    declared: &IndexSet<&str>,
    clean: bool,
    access: Option<&managed::Access>,
) -> std::result::Result<(Identity, Option<String>), (ReasonCode, String)> {
    use ReasonCode as R;
    let status = running(port, status)?;
    let port = port.expect("checked above");
    let closed = || (R::PortClosed, format!("port {port} is not accepting connections"));
    let check_port = || {
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let budget = crate::process::bounded(crate::wire::PORT_TIMEOUT);
        // On Linux a zero timeout can still initiate a connection before returning an error.
        if budget.is_zero() {
            return Err(closed());
        }
        TcpStream::connect_timeout(&addr, budget).map_err(|_| closed())
    };

    let (var, bin) = match service.preset.as_deref() {
        Some("postgres") => ("DATABASE_URL", "psql"),
        Some("redis") => ("REDIS_URL", "redis-cli"),
        _ => {
            check_port()?;
            return match &service.identity {
                Some(probe) => {
                    let token = token.ok_or((R::NoToken, "no instance token assigned; run `stack compile`".to_string()))?;
                    let context = ProbeEnvironment { env, declared, clean, access };
                    run_identity_probe(root, probe, token, context, !service.secrets.is_empty()).map(|()| (Identity::Instance, None)).map_err(|why| {
                        // The one answer that is not a failure to probe.
                        let code = if why.starts_with("identity probe reached a different instance") { R::WrongInstance } else { R::ProbeFailed };
                        (code, why)
                    })
                }
                None => Ok((Identity::Liveness, None)),
            };
        }
    };
    let Some(url) = env.get(var) else {
        check_port()?;
        return Err((R::EnvMissing, format!("{var} is not set")));
    };
    let Some(expected) = status.data_dir.as_deref() else {
        check_port()?;
        return Err((R::ProbeFailed, "supervisor did not report a data directory".to_string()));
    };
    let query = "select current_setting('data_directory')";
    let args: Vec<&str> = match bin {
        // `-X`: no ~/.psqlrc, whose settings (`\timing`, say) would change what it prints.
        "psql" => vec!["-X", url, "-Atc", query],
        _ => vec!["-u", url, "--no-auth-warning", "config", "get", "dir"],
    };
    // Asked over the wire directly when that is exactly the client's question, avoiding a
    // throwaway TCP connect (which forces Postgres to fork a backend just to close it).
    let endpoint = SocketAddr::from(([127, 0, 0, 1], port));
    let direct = bin == "psql" && crate::wire::probes_endpoint(url, endpoint);
    if !direct {
        check_port()?;
    }
    let asked = if bin == "psql" {
        crate::wire::postgres_probe_in(url, env, query, clean, direct)
    } else {
        match crate::wire::redis_dir_in(url, env, clean) {
            crate::wire::Asked::Answer(output) => crate::wire::Probe::Answer { output, server_encoding: None },
            crate::wire::Asked::Fallback(why) => crate::wire::Probe::Fallback(why),
            crate::wire::Asked::Failed(why) => crate::wire::Probe::Failed(why),
        }
    };
    let probe_error = |why: String| {
        if service.secrets.is_empty() {
            (R::ProbeFailed, why)
        } else {
            (R::ProbeFailed, format!("{bin} identity query failed (output withheld)"))
        }
    };
    let (out, server_encoding) = match asked {
        crate::wire::Probe::Answer { output, server_encoding } => (output, server_encoding),
        crate::wire::Probe::Fallback(_) => {
            if direct { check_port()?; }
            let program = match own {
                Some((dir, name)) => own_program(dir, name, bin).map_err(|why| (R::ProbeFailed, why))?.to_string_lossy().into_owned(),
                None => bin.to_string(),
            };
            (run_probe(env, &program, &args, declared, clean).map_err(probe_error)?, None)
        }
        crate::wire::Probe::ConnectFailed(_) if direct => return Err(closed()),
        crate::wire::Probe::ConnectFailed(why) | crate::wire::Probe::Failed(why) => return Err(probe_error(why)),
    };
    let reported = out
        .lines()
        .map(str::trim)
        .rfind(|l| !l.is_empty())
        .unwrap_or_default();
    if same_path(reported, expected) {
        Ok((Identity::Instance, server_encoding))
    } else if !service.secrets.is_empty() {
        Err((R::WrongInstance, format!("{var} reaches a different server (output withheld)")))
    } else {
        Err((R::WrongInstance, format!(
            "{var} reaches a different server (data dir '{reported}', expected '{expected}')"
        )))
    }
}

/// Bytes of probe output kept; an identity is one short line, so more is malformed.
const IDENTITY_OUTPUT_LIMIT: usize = 4096;

struct ProbeEnvironment<'a> {
    env: &'a IndexMap<String, String>,
    declared: &'a IndexSet<&'a str>,
    clean: bool,
    access: Option<&'a managed::Access>,
}

/// Run a bundle's identity probe and require it to print exactly this instance's token.
/// The probe gets the app's environment without any instance token, so it can only learn the
/// token from the service. Its process group is killed at the deadline or on completion, and
/// its output is bounded.
fn run_identity_probe(
    root: &Path,
    probe: &crate::manifest::IdentityProbe,
    token: &str,
    ProbeEnvironment { env, declared, clean, access }: ProbeEnvironment<'_>,
    withhold_output: bool,
) -> std::result::Result<(), String> {
    let timeout = Duration::from_secs(probe.timeout_secs());
    let mut command = Command::new("sh");
    crate::security::base(&mut command, clean);
    command.args(["-c", &probe.command]).current_dir(root);
    omit_declared(&mut command, declared);
    command.envs(env.iter().filter(|(k, _)| !k.starts_with("STACK_IDENTITY_")));
    for (key, _) in std::env::vars_os() {
        if key.to_str().is_some_and(|k| k.starts_with("STACK_IDENTITY_")) {
            command.env_remove(&key);
        }
    }
    if let Some(a) = access {
        a.apply(&mut command);
    }
    let out = crate::process::capture_filtered(&mut command, timeout, IDENTITY_OUTPUT_LIMIT, access.map(|a| &a.redactor))
        .map_err(|e| format!("cannot run identity probe: {e}"))?;
    if out.timed_out {
        return Err(format!("identity probe did not answer within {}s", timeout.as_secs()));
    }
    if out.exit_code != Some(0) {
        let err = out.stderr.lines().map(str::trim).rfind(|l| !l.is_empty()).unwrap_or("");
        let code = out.exit_code.map_or("a signal".to_string(), |c| c.to_string());
        // An endpoint can return its own credentials. Probes do not receive the grant
        // or its redactor, and the running service may still have an older value.
        if withhold_output {
            return Err(format!("identity probe exited with {code} (output withheld)"));
        }
        return Err(format!("identity probe exited with {code}: {}", truncate(err, 200)));
    }
    if out.stdout_truncated {
        return Err(format!("identity probe printed more than {IDENTITY_OUTPUT_LIMIT} bytes"));
    }
    match out.stdout.trim() {
        "" => Err("identity probe printed no identity".into()),
        reported if reported == token => Ok(()),
        _ if withhold_output => Err("identity probe reached a different instance (output withheld)".into()),
        reported => Err(format!(
            "identity probe reached a different instance (reported '{}')",
            truncate(reported, 80)
        )),
    }
}

fn truncate(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s.to_string(),
    }
}

fn same_path(a: &str, b: &str) -> bool {
    let canon = |p: &str| fs::canonicalize(p).unwrap_or_else(|_| PathBuf::from(p));
    !a.is_empty() && canon(a) == canon(b)
}

/// `program` of the store entry preset service `service` runs, by absolute path: the first
/// directory of its `PATH` in the spec of the supervisor in `dir`, where the native runtime puts
/// that entry's `bin`. Missing there is an error naming the entry and the file; it is never
/// looked up elsewhere.
fn own_program(dir: &Path, service: &str, program: &str) -> std::result::Result<PathBuf, String> {
    let spec = supervisor::read_spec(dir).map_err(|e| e.message)?.ok_or_else(|| format!("no supervisor spec in {} says what {service} runs", dir.display()))?;
    let path = spec.services.get(service).and_then(|s| s.env.get("PATH")).ok_or_else(|| format!("the supervisor spec in {} has no PATH for {service}", dir.display()))?;
    let bin = std::env::split_paths(path).next().filter(|b| b.is_absolute()).ok_or_else(|| format!("{service}'s PATH does not start with its store entry"))?;
    let file = bin.join(program);
    if !file.is_file() {
        return Err(format!("the store entry {} that {service} runs has no bin/{program}, which checks it is this checkout's server", bin.parent().unwrap_or(&bin).display()));
    }
    Ok(file)
}

/// A setup or probe must not accidentally inherit a grant from the launching shell.
/// The native environment is applied on top, just as it is for the service spec.
fn omit_declared(command: &mut Command, declared: &IndexSet<&str>) {
    for key in declared {
        command.env_remove(key);
    }
}

/// Bytes of client output kept. The probes print one short line; more is not an answer.
const PROBE_OUTPUT_LIMIT: usize = 16 * 1024;

/// Run a client binary from the stack's PATH with a hard deadline. Like identity probes, it runs
/// in its own process group, which is killed at the deadline or on completion, and its output is
/// bounded.
fn run_probe(
    env: &IndexMap<String, String>,
    bin: &str,
    args: &[&str],
    declared: &IndexSet<&str>,
    clean: bool,
) -> std::result::Result<String, String> {
    let path = which_in(env.get("PATH").map(String::as_str), bin)
        .ok_or_else(|| format!("{bin} not found on the stack's PATH"))?;
    let mut command = Command::new(path);
    crate::security::base(&mut command, clean);
    omit_declared(&mut command, declared);
    command.args(args).envs(env).env("PGCONNECT_TIMEOUT", "3");
    let out = crate::process::capture(&mut command, PROBE_TIMEOUT, PROBE_OUTPUT_LIMIT)
        .map_err(|e| format!("cannot run {bin}: {e}"))?;
    if out.timed_out {
        return Err(format!(
            "{bin} did not answer within {}s",
            PROBE_TIMEOUT.as_secs()
        ));
    }
    if out.exit_code != Some(0) {
        return Err(format!(
            "{bin} failed: {}",
            out.stderr.lines().next().unwrap_or("").trim()
        ));
    }
    if out.stdout_truncated {
        return Err(format!(
            "{bin} printed more than {PROBE_OUTPUT_LIMIT} bytes"
        ));
    }
    Ok(out.stdout)
}

pub fn which_in(path: Option<&str>, bin: &str) -> Option<PathBuf> {
    if bin.contains('/') {
        return Some(PathBuf::from(bin));
    }
    std::env::split_paths(path?)
        .map(|d| d.join(bin))
        .find(|p| p.is_file())
}

/// The caller's environment, which commands inherit beneath the provider's. Used only to find
/// and poison connection variables; commands inherit the raw values of everything else. Unix
/// allows any bytes, so this must not panic like `std::env::vars`: a key that is not Unicode
/// cannot name a connection variable, and a value that is not is read lossily so it is still
/// withheld rather than passed through.
fn inherited_env(clean: bool) -> IndexMap<String, String> {
    std::env::vars_os()
        .filter(|(k, _)| crate::security::inherit(k, clean))
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.to_string_lossy().into_owned())))
        .collect()
}

// ---- supervision ---------------------------------------------------------------------------

/// Whether a listed service may be running: a process with its recorded start time runs
/// (whatever the status says: `orphaned` and `stopping` ones run too), or the supervisor says
/// it is running or starting.
pub(crate) fn may_run(d: &DaemonStatus) -> bool {
    d.pid.is_some() || matches!(d.status.as_str(), "running" | "starting" | "waiting" | "stopping" | "orphaned")
}

/// The directory of this checkout's supervisor (see [`crate::supervisor`]).
fn supervisor_dir(ctx: &Ctx) -> PathBuf {
    supervisor::dir(&ctx.state, &ctx.root)
}

/// Each configured service with its port and, for a known preset, its data directory.
fn configured(ctx: &Ctx, report: &Report) -> Vec<(String, u16, Option<PathBuf>)> {
    report
        .stack
        .services
        .iter()
        .filter_map(|(name, e)| {
            let port = *report.ports.get(name)?;
            let data = e.value.preset.as_deref().and_then(Preset::find).map(|_| data_dir_for(ctx, name));
            Some((name.clone(), port, data))
        })
        .collect()
}

/// Where `service`'s data is: the directory its supervisor last ran it with, else the one `up`
/// recorded for this path (`data.json`), else the one a session of an older Stack recorded,
/// else a new one (see [`supervisor::new_data_dir`]).
///
/// The old provider's state directory is never written to, so a directory there (recorded, or
/// the preset's own) is not used: a new one is, and `up` refuses to start the service while
/// data is only there ([`legacy_data`]).
fn data_dir_for(ctx: &Ctx, service: &str) -> PathBuf {
    recorded_data_dir(ctx, service).filter(|d| !in_legacy_state(d)).unwrap_or_else(|| supervisor::new_data_dir(&ctx.state, &ctx.root, service))
}

/// The data directory a record of this checkout names for `service` (see [`data_dir_for`]).
fn recorded_data_dir(ctx: &Ctx, service: &str) -> Option<PathBuf> {
    let dir = supervisor_dir(ctx);
    // A replacement builder can die while its supervisor still names scratch
    // data. A normal start must always return to the checkout's recorded data.
    let permanent = |d: &PathBuf| !crate::snapshot::prepared::staged(ctx, d);
    if let Some(d) = supervisor::state_lossy(&dir).services.get(service).and_then(|i| i.data_dir.clone()).filter(permanent) {
        return Some(d);
    }
    if let Some(d) = supervisor::read_spec(&dir).ok().flatten().and_then(|s| s.services.get(service).and_then(|i| i.data_dir.clone())).filter(permanent) {
        return Some(d);
    }
    if let Ok(entries) = crate::datadirs::entries(&ctx.state) {
        if let Some(e) = entries.iter().find(|e| e.project == ctx.root && e.service == service) {
            return Some(e.dir.clone());
        }
    }
    read_json::<Session>(&ctx.index_file()).ok().and_then(|s| s.services.get(service).and_then(|r| r.data_dir.clone())).map(PathBuf::from).filter(permanent)
}

/// Whether `dir`, wherever its links lead, is inside 0.1.x's preset state directory: both
/// are compared as their canonical paths (see [`canonical`]), never as spelled.
fn in_legacy_state(dir: &Path) -> bool {
    supervisor::mise_state_dir().is_some_and(|state| canonical(dir).starts_with(canonical(&state)))
}

/// `path` with every link resolved, as far as it exists: the canonical path of its longest
/// existing ancestor, followed by the components that do not exist yet.
fn canonical(path: &Path) -> PathBuf {
    let path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut rest = Vec::new();
    let mut at = path.as_path();
    loop {
        if let Ok(found) = fs::canonicalize(at) {
            return rest.iter().rev().fold(found, |p, c| p.join(c));
        }
        match (at.parent(), at.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_os_string());
                at = parent;
            }
            _ => return path,
        }
    }
}

/// The one rule every writer of a preset's data directory goes through (`up`, `restart`,
/// claiming, snapshot restores and their recovery, `up --from-snapshot`, `stack mv`): a directory inside the old provider's state directory ([`in_legacy_state`]) is never written,
/// moved or removed, and the command refuses with `code`, saying where the data is and how to
/// move it where Stack keeps it. `down --purge` and `gc --reclaim-data` keep such a directory
/// through [`legacy_kept`]. Reads are not refused.
pub(crate) fn writable_natively(ctx: &Ctx, code: &'static str, service: &str, dir: &Path, outcome: &str) -> Result<()> {
    if !in_legacy_state(dir) {
        return Ok(());
    }
    Err(legacy_refusal(code, service, dir, &supervisor::new_data_dir(&ctx.state, &ctx.root, service), outcome))
}

/// [`writable_natively`] for the checkout at `root` in the Stack state `state`, where no [`Ctx`]
/// is at hand (`stack mv`, restore recovery).
pub(crate) fn writable_natively_at(state: &Path, root: &Path, code: &'static str, service: &str, dir: &Path, outcome: &str) -> Result<()> {
    if !in_legacy_state(dir) {
        return Ok(());
    }
    Err(legacy_refusal(code, service, dir, &supervisor::new_data_dir(state, root, service), outcome))
}

/// Why `down --purge` or `gc --reclaim-data` keeps `dir`, when it is inside the old provider's
/// state directory (see [`writable_natively`]).
fn legacy_kept(dir: &Path) -> Option<String> {
    in_legacy_state(dir).then(|| {
        format!("data kept in {}: it is in the old provider's state directory, which Stack does not write to; remove it by hand if it is no longer needed", dir.display())
    })
}

/// The refusal for data in the old provider's state directory at `old`, where Stack would keep
/// it at `expected`. The hint's shell words are quoted, and moves the data to `expected` itself
/// (into an empty directory there, never under it); when `expected` resolves into the old
/// state directory too, it says so instead.
fn legacy_refusal(code: &'static str, service: &str, old: &Path, expected: &Path, outcome: &str) -> StackError {
    let quote = |p: &Path| format!("'{}'", p.to_string_lossy().replace('\'', "'\\''"));
    let error = StackError::new(
        code,
        format!("{service}: its existing data is in {}, the old provider's state directory, which Stack does not write to, so {outcome}", old.display()),
    )
    .with_detail(json!({ "service": service, "data": old, "expected": expected }));
    if in_legacy_state(expected) {
        return error.hint(format!(
            "{} resolves into the old provider's state directory; set STACK_STATE_DIR to a directory outside it, or replace the link that leads there, then retry",
            quote(expected)
        ));
    }
    let make_room = if expected.is_dir() && !holds_data(expected) {
        format!("rmdir {}", quote(expected))
    } else {
        format!("mkdir -p {}", quote(expected.parent().unwrap_or(expected)))
    };
    error.hint(format!(
        "to keep the data, move it to where Stack keeps it: `{make_room} && mv {} {}`, then retry; to start with empty data, move or remove {}",
        quote(old),
        quote(expected),
        quote(old)
    ))
}

/// Whether `dir` holds anything (an unreadable directory counts as holding something).
fn holds_data(dir: &Path) -> bool {
    match fs::read_dir(dir) {
        Ok(mut entries) => entries.next().is_some(),
        Err(e) => e.kind() != std::io::ErrorKind::NotFound,
    }
}

/// Native `up`, before anything is claimed or started: `start_failed` for the first preset
/// service whose data is only in the old provider's state directory (recorded there, or the
/// preset's own), naming where it is and where Stack looks. Nothing is read there but whether
/// the directory holds anything, and nothing is written anywhere.
fn legacy_data(ctx: &Ctx, report: &Report) -> Result<()> {
    for (name, _, dir) in configured(ctx, report) {
        let Some(dir) = dir.filter(|d| !holds_data(d)) else { continue };
        let old = recorded_data_dir(ctx, &name).filter(|d| in_legacy_state(d)).into_iter().chain(supervisor::legacy_data_dir(&ctx.root, &name)).find(|d| holds_data(d));
        if let Some(old) = old {
            return Err(legacy_refusal("start_failed", &name, &old, &dir, &format!("{name} was not started")));
        }
    }
    Ok(())
}

/// What Stack's supervisor runs for this checkout, and every other configured service as
/// `available`. Files only: no process is started.
fn listing(ctx: &Ctx, report: &Report) -> Vec<DaemonStatus> {
    let mut services = supervisor::daemons(&supervisor_dir(ctx), &configured(ctx, report));
    for d in &mut services {
        if !may_run(d) && d.data_dir.as_ref().is_some_and(|dir| crate::snapshot::prepared::staged(ctx, Path::new(dir)))
            && matches!(crate::snapshot::prepared::Pending::read(ctx), Ok(None)) {
            d.data_dir = Some(data_dir_for(ctx, &d.name).to_string_lossy().into_owned());
        }
    }
    services
}

/// [`listing`]. A session an older Stack started under its retired supervisor is not asked
/// about: none of its services is seen running, so none is verified.
fn observed(ctx: &Ctx, report: &Report, _session: Option<&Session>) -> Vec<DaemonStatus> {
    listing(ctx, report)
}

/// `start_failed` once one of `names` exited on its own since it was started: no wait for it
/// to verify can end otherwise. Carries the last lines it wrote, and how it ended once its
/// supervisor recorded that ([`recorded_exits`]).
fn exited_on_start(ctx: &Ctx, statuses: &[DaemonStatus], names: &[String]) -> Result<()> {
    let failed: Vec<&DaemonStatus> = statuses.iter().filter(|d| d.status == "failed" && names.contains(&d.name)).collect();
    let Some(first) = failed.first() else { return Ok(()) };
    let state = recorded_exits(&supervisor_dir(ctx), &failed.iter().map(|d| d.name.as_str()).collect::<Vec<_>>());
    let details: Vec<Value> = failed
        .iter()
        .map(|d| {
            let lines = supervisor::logs(&supervisor_dir(ctx), &d.name, 12, None).map(|(l, _)| l).unwrap_or_default();
            let exit = state.services.get(&d.name).and_then(|i| i.exit.clone());
            json!({ "service": d.name, "exit": exit, "output": lines.join("\n") })
        })
        .collect();
    let how = state.services.get(&first.name).and_then(|i| i.exit.clone()).unwrap_or_else(|| "it ended".into());
    Err(StackError::new("start_failed", format!("{} exited while starting ({how})", first.name))
        .hint(format!("`stack logs {}` shows why; fix it and run `stack up` again", first.name))
        .details(details))
}

/// How long a report of services that exited waits for their supervisor to record how they
/// ended.
const EXIT_RECORD_WAIT: Duration = Duration::from_secs(2);

/// The supervisor's state in `dir` once it records how each of `services` ended. A service
/// reported failed because its process is gone may still be recorded `starting` or `running`,
/// with no exit: its supervisor reaps it and then writes the state. Waited for at most
/// [`EXIT_RECORD_WAIT`] (within the call's deadline); the state then is returned as it is.
fn recorded_exits(dir: &Path, services: &[&str]) -> supervisor::State {
    let deadline = Instant::now() + crate::process::bounded(EXIT_RECORD_WAIT);
    loop {
        let state = supervisor::state_lossy(dir);
        let unrecorded = services.iter().any(|name| state.services.get(*name).is_some_and(|i| i.exit.is_none() && matches!(i.status.as_str(), "starting" | "running")));
        if !unrecorded || Instant::now() >= deadline {
            return state;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn service_pin<'a>(report: &'a Report, name: &str) -> Option<&'a str> {
    report.versions.iter().find(|v| v.kind == "service" && v.name == name).and_then(|v| v.resolved.as_deref())
}

/// Each preset runs its own release first on PATH. The supervisor leases every
/// store entry left on a service's final PATH, including tools from the project.
fn service_specs(ctx: &Ctx, report: &Report, tools: &native::ServiceEnv, stage: Option<&crate::snapshot::prepared::Stage>) -> Result<IndexMap<String, supervisor::ServiceSpec>> {
    let token = crate::checkout::token(&ctx.root);
    // The base environment is recorded in spec.json. Even if the invoking shell exported
    // a declared key, never persist it here or pass it on to a different service or probe.
    let declared = secrets::declared(&report.stack);
    let base: IndexMap<String, String> = inherited_env(report.clean_env).into_iter()
        .filter(|(k, _)| !k.starts_with("STACK_") && !declared.contains(k.as_str())).collect();
    let mut specs = IndexMap::new();
    for (name, entry) in &report.stack.services {
        let service = &entry.value;
        let Some(port) = report.ports.get(name).copied() else { continue };
        let mut service_env = base.clone();
        for &(key, value) in crate::runtime::preset::preset_env(service.preset.as_deref()) {
            service_env.insert(key.into(), value.into());
        }
        if let Some(token) = &token {
            service_env.insert(crate::checkout::TOKEN_VAR.into(), token.clone());
        }
        service_env.insert("PORT".into(), port.to_string());
        service_env.extend(tools.env.iter().map(|(k, v)| (k.clone(), v.clone())));
        // Never a command's mark, whatever the provider's environment holds: a service carrying
        // one would be taken for a command and never stopped (see `crate::commands`).
        service_env.shift_remove(crate::checkout::COMMAND_VAR);
        managed::strip_spec(report, &mut service_env);
        let declared = match (&service.ready_cmd, service.ready_port) {
            (Some(command), _) => Some(supervisor::Ready::Command { command: command.clone() }),
            (None, Some(port)) => Some(supervisor::Ready::Port { port }),
            _ => None,
        };
        let (argv, ready, stop_signal, data_dir) = match service.preset.as_deref() {
            Some(name_of) => {
                let preset = Preset::find(name_of).ok_or_else(|| {
                    StackError::new("start_failed", format!("services.{name} uses preset {name_of:?}, which Stack does not run"))
                        .hint(format!("use one of {}, or give the service a `run` command", Preset::names()))
                })?;
                let dir = match stage.filter(|s| s.targets.iter().any(|d| d.name == *name)) {
                    Some(stage) => stage.directory(name),
                    None => data_dir_for(ctx, name),
                };
                writable_natively(ctx, "start_failed", name, &dir, &format!("{name} was not started"))?;
                let pinned = service_pin(report, name);
                // Its own pin's server first on its PATH, whatever other releases of the preset
                // the stack installs.
                let path = tools.preset_path(name, service_env.get("PATH").map_or("", String::as_str))?;
                service_env.insert("PATH".into(), path);
                let secondary = preset.ports(name, &report.secondary_ports);
                let ready = match declared {
                    Some(ready) => ready,
                    None if report.security.uds(service) => supervisor::Ready::UnixSocket,
                    None => supervisor::preset_ready(preset, port, &secondary)?,
                };
                let bin = tools.own_bin(name);
                (supervisor::preset_argv(preset.name(), &dir, port, pinned, &secondary, Some(&crate::pgtemplate::root(&ctx.state)), bin.as_deref())?, ready, preset.stop_signal(), Some(dir))
            }
            None => {
                let run = service.run.clone().ok_or_else(|| StackError::new("start_failed", format!("services.{name} has neither a preset nor a run command")))?;
                (vec!["/bin/sh".into(), "-c".into(), run], declared.unwrap_or(supervisor::Ready::Spawned), libc::SIGTERM, None)
            }
        };
        let store_leases = tools.leases_on(service_env.get("PATH").map_or("", String::as_str));
        specs.insert(
            name.clone(),
            supervisor::ServiceSpec {
                argv, env: service_env, cwd: ctx.root.clone(), port, ready, stop_signal, data_dir, retries: 0, want: false, start_seq: 0, store_leases,
                managed: report.security.endpoint(service), endpoint_grants: IndexMap::new(),
                secrets: service.secrets.clone(), secret_socket: None,
            },
        );
    }
    Ok(specs)
}

/// Whether the service a data record names is confirmed not running by the supervisor recorded
/// with it: Stack's own (its state). Data an older Stack recorded under its retired supervisor
/// is never confirmed stopped: that supervisor is not asked, and no program is run.
pub(crate) fn service_stopped(supervisor: &crate::datadirs::Supervisor) -> std::result::Result<(), String> {
    match &supervisor.retired_binary {
        None => {
            let state = supervisor::state_lossy(&supervisor.state_dir);
            if let Some((i, p)) = state.services.get(&supervisor.id).and_then(|i| i.live().map(|p| (i, p))) {
                return Err(format!("Stack's supervisor reports {} {} (pid {})", supervisor.id, i.status, p.pid));
            }
            let unresolved = supervisor::unresolved(&supervisor.state_dir);
            if !unresolved.is_empty() {
                return Err(format!("processes of the checkout's services may still run and could not be confirmed stopped: {}", Value::Array(unresolved)));
            }
            Ok(())
        }
        // TEMPORARY: removed in 0.3.0 with the field of data records this old.
        Some(_) => Err(format!(
            "{} was recorded by an older Stack under a retired supervisor, which this Stack does not ask; stop its processes yourself and run `stack up` from that checkout",
            supervisor.id
        )),
    }
}

// ---- lifecycle -----------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize)]
struct Steps(Vec<Value>);

impl Steps {
    fn ok(&mut self, step: &str, detail: Value) {
        crate::progress::notify(crate::progress::Event { step, phase: crate::progress::Phase::Ok, code: None, detail: Some(&detail) });
        self.0
            .push(json!({ "step": step, "status": "ok", "detail": detail }));
    }

    /// A step that completed with warnings: the command still succeeds.
    fn warn(&mut self, step: &str, detail: Value) {
        crate::progress::notify(crate::progress::Event { step, phase: crate::progress::Phase::Warning, code: None, detail: Some(&detail) });
        self.0
            .push(json!({ "step": step, "status": "warning", "detail": detail }));
    }

    /// A step is starting: only observers hear of it (see `progress`); the record is unchanged.
    fn begin(&self, step: &str) {
        crate::progress::started(step);
    }

    /// `[skills] dir`: link the stack's skills after install. Every outcome is a warning at
    /// worst; the returned messages are the result's `warnings`.
    fn skills(&mut self, ctx: &Ctx, report: &Report) -> Vec<String> {
        let Some(dir) = report.skills_dir.as_deref() else { return Vec::new() };
        let sync = crate::skills::sync_discovered(&ctx.root, dir, || report.discover_skills());
        let mut warnings: Vec<String> = sync
            .warnings
            .iter()
            .map(|w| format!("skills: {}: {}", w["code"].as_str().unwrap_or_default(), w["message"].as_str().unwrap_or_default()))
            .collect();
        // The links just made or removed.
        warnings.extend(crate::ignore::update(&ctx.root, Some(dir)).map(|w| format!("skills: {w}")));
        let detail = serde_json::to_value(&sync).expect("sync report serializes");
        if warnings.is_empty() { self.ok("skills", detail) } else { self.warn("skills", detail) }
        warnings
    }

    /// Attach the steps that already ran, and whether repeating the command is safe.
    fn fail(mut self, step: &str, err: StackError, changed: bool) -> StackError {
        crate::progress::notify(crate::progress::Event { step, phase: crate::progress::Phase::Failed, code: Some(err.code), detail: None });
        self.0
            .push(json!({ "step": step, "status": "failed", "code": err.code }));
        let mut err =
            err.with_detail(json!({ "steps": self.0, "retry_safe": true, "changed": changed }));
        if changed && err.hint.is_none() {
            err.hint = Some(
                "services may be running; `stack status` shows them, `stack down` stops them"
                    .into(),
            );
        }
        err
    }
}

#[derive(Debug, Clone, Default)]
pub struct LeaseOptions {
    pub ttl_secs: Option<u64>,
    pub owner_pid: Option<u32>,
    /// The TTL when neither field above is set and the project's `[session] default_ttl` is
    /// not either: `None` gives a session that lives until `stack down` (`stack up`), `exec
    /// --up` and `run --up` give [`DEFAULT_PREPARED_TTL`] so a one-shot call never leaves a
    /// session behind forever.
    pub fallback_ttl_secs: Option<u64>,
    /// When true and neither `ttl_secs` nor `owner_pid` is given, preserve the current
    /// session's lease (TTL, or a still-alive owner PID) read under the project lock before
    /// falling back to `[session] default_ttl` / `fallback_ttl_secs`.
    pub keep_existing_lease: bool,
}

/// The TTL `exec --up` and `run --up` give a session they start with no lease named, when the
/// project sets no `[session] default_ttl`: 30 minutes.
pub const DEFAULT_PREPARED_TTL: u64 = 30 * 60;

impl LeaseOptions {
    /// The lease to record: as given, else (when `keep_existing_lease`) the session's current
    /// lease read under the project lock, else a TTL from `[session] default_ttl`, else the
    /// fallback.
    pub fn resolve(&self, default_ttl_secs: Option<u64>) -> (Option<u64>, Option<u32>) {
        self.resolve_with_previous(default_ttl_secs, None, pid_alive)
    }

    pub(crate) fn resolve_with_previous(
        &self,
        default_ttl_secs: Option<u64>,
        previous: Option<&Lease>,
        alive: impl Fn(u32) -> bool,
    ) -> (Option<u64>, Option<u32>) {
        if self.ttl_secs.is_some() || self.owner_pid.is_some() {
            return (self.ttl_secs, self.owner_pid);
        }
        if self.keep_existing_lease {
            if let Some(prev) = previous {
                let prev_ttl = prev.ttl_secs;
                let prev_owner = prev.owner_pid.filter(|p| alive(*p));
                if prev_ttl.is_some() || prev_owner.is_some() {
                    return (prev_ttl, prev_owner);
                }
            }
        }
        (default_ttl_secs.or(self.fallback_ttl_secs), None)
    }
}

/// Which process the lease's owner is: one `named` by this command is bound to the process it is
/// now (`observe`); one `kept` from the `previous` lease is bound as it was, and a lease an
/// earlier Stack recorded stays a bare PID, never bound to whatever has the PID now.
fn bind_owner(
    named: Option<u32>,
    kept: Option<u32>,
    previous: Option<&Lease>,
    observe: impl Fn(u32) -> crate::lease::OwnerIdentity,
) -> Option<crate::lease::OwnerIdentity> {
    match (named, kept) {
        (Some(pid), _) => Some(observe(pid)),
        (None, Some(pid)) => previous.filter(|l| l.owner_pid == Some(pid)).and_then(|l| l.owner.clone()),
        (None, None) => None,
    }
}

/// Largest owner PID a lease accepts. `pid_t` is a signed 32-bit integer on supported
/// platforms; 0 and larger values name a process group, every process, or nothing, so a
/// lease on them would never expire or would expire immediately depending on the platform.
pub const MAX_OWNER_PID: u32 = i32::MAX as u32;

/// Validate an owner PID from an untyped source (MCP) without truncation.
pub fn owner_pid(value: u64) -> Result<u32> {
    u32::try_from(value)
        .ok()
        .filter(|pid| (1..=MAX_OWNER_PID).contains(pid))
        .ok_or_else(|| {
            StackError::new(
                "usage",
                format!("owner_pid {value} is not a process ID (1-{MAX_OWNER_PID})"),
            )
        })
}

/// What `up` did. Serialized compactly (see [`StartedView`]): the session's full record stays in
/// `.stack/session.json`.
#[derive(Debug)]
pub struct UpReport {
    pub session: Session,
    pub checks: Vec<Check>,
    pub steps: Vec<Value>,
    pub reaped: Vec<GcEntry>,
    /// Problems that did not stop startup (the `gc` and `skills` steps).
    pub warnings: Vec<String>,
    /// Ports `--reassign-ports` moved after a port conflict.
    pub reassigned_ports: Vec<ReassignedPort>,
    /// What happened to each service's init tasks (see `init_tasks`).
    pub init: IndexMap<String, crate::init_tasks::Outcome>,
}

impl UpReport {
    pub fn prepared(&self) -> Option<&Value> {
        self.steps.iter().find(|s| s["step"] == "prepared").and_then(|s| s.get("detail"))
    }
}

impl Serialize for UpReport {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        StartedView {
            session: SessionView::of(&self.session),
            lease: Some(LeaseSummary::of(self.session.lease.as_ref())),
            restarted: None,
            checks: &self.checks,
            steps: compact_steps(&self.steps),
            reaped: &self.reaped,
            warnings: &self.warnings,
            reassigned_ports: &self.reassigned_ports,
            init: Some(&self.init).filter(|i| !i.is_empty()),
        }
        .serialize(s)
    }
}

/// The result of a successful `up` or `restart`, as agents read it: one check per service
/// (port, readiness, identity, anything withheld) and the session's id and lease. Internals
/// that only stack itself reads (digests, provider IDs, data directories, timestamps of each
/// service) are left to the session file, and steps keep only details that say something the
/// checks do not.
#[derive(Serialize)]
struct StartedView<'a> {
    session: SessionView<'a>,
    /// The session's lease, structured (`up` only).
    #[serde(skip_serializing_if = "Option::is_none")]
    lease: Option<LeaseSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    restarted: Option<&'a [String]>,
    checks: &'a [Check],
    steps: Vec<Value>,
    #[serde(skip_serializing_if = "<[GcEntry]>::is_empty")]
    reaped: &'a [GcEntry],
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    warnings: &'a [String],
    #[serde(skip_serializing_if = "<[ReassignedPort]>::is_empty")]
    reassigned_ports: &'a [ReassignedPort],
    /// What happened to each service's init tasks (`up` only; see `init_tasks`).
    #[serde(skip_serializing_if = "Option::is_none")]
    init: Option<&'a IndexMap<String, crate::init_tasks::Outcome>>,
}

#[derive(Serialize)]
struct SessionView<'a> {
    id: &'a str,
    started_at: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    lease: Option<&'a Lease>,
    /// The labels `up --label` recorded, so the caller sees what the session now carries.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    labels: &'a BTreeMap<String, String>,
}

impl<'a> SessionView<'a> {
    fn of(session: &'a Session) -> Self {
        Self { id: &session.id, started_at: session.started_at, lease: session.lease.as_ref(), labels: &session.labels }
    }
}

/// Successful steps without details the result already carries elsewhere (ports and identities
/// are in the checks) or that only matter when something fails (the socket, install coverage:
/// `stack install` reports it). What `stop_previous` and `ports` stopped without a record is kept,
/// and so are the other checkouts' sessions `gc` skipped because they were busy.
fn compact_steps(steps: &[Value]) -> Vec<Value> {
    const REDUNDANT: [&str; 7] = ["gc", "compile", "preflight", "install", "stop", "start", "verify"];
    let redundant = |step: &Value| REDUNDANT.contains(&step["step"].as_str().unwrap_or_default()) && step["detail"].get("skipped").is_none();
    steps
        .iter()
        .map(|step| match step.as_object() {
            Some(fields) if step["status"] == "ok" && (redundant(step) || step["detail"].is_null()) => {
                Value::Object(fields.iter().filter(|(k, _)| *k != "detail").map(|(k, v)| (k.clone(), v.clone())).collect())
            }
            _ => step.clone(),
        })
        .collect()
}

/// Save launch identities before the next supervisor request can fail.
fn record_launch_observations(ctx: &Ctx, statuses: &[DaemonStatus]) -> Result<()> {
    let Some(mut launch) = load(ctx)?.filter(|session| session.launching) else { return Ok(()) };
    let before = launch.clone();
    observe(&mut launch, statuses);
    // A launch record written with these observations already (see `up`) is not written again.
    if serde_json::to_value(&launch).ok() == serde_json::to_value(&before).ok() {
        return Ok(());
    }
    save(ctx, &launch)
}

/// What `statuses` show of `launch`'s services: the supervisor's id, pid and data directory of
/// each one on its recorded port.
fn observe(launch: &mut Session, statuses: &[DaemonStatus]) {
    for daemon in statuses {
        if let Some(record) = launch.services.get_mut(&daemon.name) {
            if daemon.port != Some(record.port) { continue; }
            record.provider_id = daemon.id.clone().or(record.provider_id.take());
            record.pid = daemon.pid.filter(|pid| (1..=MAX_OWNER_PID).contains(pid)).or(record.pid);
            record.data_dir = daemon.data_dir.clone().or(record.data_dir.take());
        }
    }
}

/// Start and verify every service, all within `timeout`: GC, waiting for the project lock,
/// compiling, installing, starting and verifying. When time runs out the current step is cut
/// short (its subprocesses killed with their process groups) and the result is `timed_out`;
/// ownership of anything launched stays recorded, as for any failed launch.
pub fn up(ctx: &Ctx, lease: LeaseOptions, timeout: Duration) -> Result<UpReport> {
    up_with(ctx, lease, timeout, UpOptions::default())
}

fn up_within(ctx: &Ctx, lease: LeaseOptions, opts: &UpOptions) -> Result<UpReport> {
    loop {
        if let Some(up) = up_attempt(ctx, &lease, opts)? {
            return Ok(up);
        }
        if crate::process::expired() {
            return Err(StackError::new("timed_out", "the project changed while waiting for prepared data"));
        }
    }
}

/// A changed prepared checkout must start again from compilation, with the
/// same absolute deadline and without holding the old project's locks.
fn up_attempt(ctx: &Ctx, lease: &LeaseOptions, opts: &UpOptions) -> Result<Option<UpReport>> {
    crate::snapshot::prepared::require_idle(ctx)?;
    if let Some(pid) = lease.owner_pid {
        owner_pid(pid.into())?;
    }
    let mut steps = Steps::default();
    let mut timings = Timings::new("up");
    let (reaped, gc_warnings) = if opts.checkout_only {
        (Vec::new(), Vec::new())
    } else {
        gc_pass::before_up(&ctx.state, &mut steps)
    };
    timings.mark("gc");

    // A prepared build spans launch, init and the stopped copy. Follow
    // snapshot's lock order even though init itself must release the project lock.
    let _run = opts.prepared.then(|| crate::init_tasks::run_lock(&ctx.state, &ctx.root)).transpose()?;
    let _guard = project_lock(&ctx.state, &ctx.root).map_err(|e| steps.clone().fail("lock", e, false))?;
    crate::snapshot::prepared::require_idle(ctx)?;
    timings.mark("lock");
    let mut previous = load(ctx)?;
    if let Some(session) = previous.as_mut() {
        settle_executions(ctx, session).map_err(|e| steps.clone().fail("session", e, false))?;
    }
    let previous = previous;
    if let Some(session) = previous.as_ref().filter(|s| has_active_executions(s)) {
        return Err(steps.fail("session", busy(session, "up"), false));
    }
    // A session an older Stack started under its retired supervisor is refused before anything
    // is compiled, installed, claimed or started.
    if let Some(session) = previous.as_ref().filter(|s| legacy_provider(Some(s)).is_some()) {
        return Err(steps.fail("session", retired_supervisor(ctx, session), false));
    }
    recover_preparation(ctx, previous.as_ref()).map_err(|e| steps.clone().fail("recover_prepared", e, false))?;
    // The artifact policy is checked against stack.lock before any install.
    steps.begin("compile");
    let mut report = match ctx.compile_to_install() {
        Ok(r) => r,
        Err((step, e)) => return Err(steps.fail(step, e, false)),
    };
    report.clean_env |= opts.clean_env;
    steps.ok("compile", json!({ "ports": report.ports }));
    timings.mark("compile");
    if let Err(e) = refuse_root(&report) {
        return Err(steps.fail("install", e, false));
    }
    if let Err(e) = crate::init_tasks::check_options(&report.stack, opts).and_then(|()| crate::snapshot::check_up(ctx, &report, opts)) {
        return Err(steps.fail("compile", e, false));
    }
    let mut digests = crate::init_tasks::Digests::read(&ctx.root, &report.stack, report.stack.services.keys())
        .map_err(|e| steps.clone().fail("compile", e, false))?;

    steps.begin("install");
    // Warm entries are used as sealed; `stack install` checks them in full.
    // Held until the services are started, and the supervisor holds its own.
    let releases = match native::install(ctx, &report, native::Trust::Lookup) {
        Ok((detail, releases)) => {
            steps.ok("install", detail);
            releases
        }
        Err(e) => return Err(steps.fail("install", e, false)),
    };
    timings.mark("install");
    // Compose before stopping a previous generation. A missing local tool or
    // unusable PATH must leave a running checkout intact.
    let services = if report.stack.services.is_empty() {
        None
    } else {
        Some(releases.service_env().map_err(|e| steps.clone().fail("start", e, false))?)
    };
    let mut warnings = steps.skills(ctx, &report);
    // Recorded before anything starts, so a deleted project's services can still be found.
    let provider = (!report.stack.services.is_empty()).then(|| ProviderRecord::native(supervisor_dir(ctx)));
    let project_dir_id = dir_id(&ctx.root);
    let project_dir_created = dir_created(&ctx.root);
    // Where nothing can be learned now, the mount the previous session recorded is kept when it
    // was this very directory (inode and birth time): evidence is never dropped for want of it.
    let project_location = crate::checkout::location(&ctx.root).or_else(|| {
        previous
            .as_ref()
            .filter(|p| project_dir_id.is_some() && p.project_dir_id == project_dir_id && p.project_dir_created == project_dir_created)
            .and_then(|p| p.project_location.clone())
    });

    let digest = config_digest(&report).to_owned();
    // What the supervisor's records say decides what is stopped below (the port check takes a
    // service it does not list for a stray): records that cannot be read (damaged, or a newer
    // Stack's) stop `up` before anything is.
    if !report.stack.services.is_empty() {
        if let Err(e) = supervisor::readable(&supervisor_dir(ctx)) {
            return Err(steps.fail("stop_previous", e, false));
        }
    }
    // `start` can reuse a daemon with an old definition. A change only to preset ports
    // of services still to start leaves running prerequisites in place, but still needs
    // a new launch record before starting anything.
    let changed_ports = previous.as_ref().filter(|s| s.secondary_ports != report.secondary_ports);
    let restart = previous.as_ref().is_some_and(|s| !same_digest(s, &report))
        || changed_ports.is_some_and(|s| running_ports_changed(ctx, s, &report));
    let changed = restart || changed_ports.is_some();
    let unrecorded = previous.is_none() && !report.stack.services.is_empty();
    // Installation may have taken long enough for another checkout to replace
    // the snapshot. Verify the generation we will use before stopping or claiming.
    let mut builder = None;
    let mut seed = match opts.from_snapshot.as_deref().map(|name| crate::snapshot::prepare_seed(ctx, &report, name)).transpose() {
        Ok(seed) => seed,
        Err(e) => return Err(steps.fail("restore_snapshot", e, false)),
    };
    // Resolve the replacement before stopping the previous generation or touching its
    // data. For a repeat of the same generation only services that need a start get a
    // fresh grant, below. A kept process continues with its original environment.
    let mut replacement = None;
    if restart || unrecorded {
        if let Some(tools) = &services {
            replacement = Some(service_grants(ctx, &report, report.stack.services.keys(), tools)
                .map_err(|e| steps.clone().fail("start", e, false))?);
        }
        match down_locked(ctx) {
            Err(e) => return Err(steps.fail("stop_previous", e, true)),
            // A fresh checkout still needs the stray check, but nothing was stopped.
            Ok(down) if !restart && down.stopped.is_empty() => {}
            // Processes no record accounted for are worth saying; the rest is routine.
            Ok(down) => {
                let unrecorded: Vec<&Value> = down.stopped.iter().filter(|s| s["unrecorded"] == true).collect();
                let detail = if unrecorded.is_empty() { json!(null) } else { json!({ "stopped": unrecorded }) };
                steps.ok("stop_previous", detail);
            }
        }
        timings.mark("stop_previous");
    }
    // Nothing can start on a port a foreign program holds, and the supervisor's own error
    // would come after the attempt. Stack's own daemons still running (an unchanged
    // generation) are not conflicts.
    // The supervisor's listing, asked once for the port check and the launch record: nothing
    // between them starts or stops a daemon it tracks.
    let mut listed = None;
    if !report.stack.services.is_empty() {
        let mut statuses = listing(ctx, &report);
        // This checkout's own service processes that no record accounts for are stopped, not
        // refused as another program's (see `Stray`).
        let token = crate::checkout::token(&ctx.root);
        let exempt = commands::Exempt::load(&ctx.state, Some(&ctx.root));
        let (mine, conflicts): (Vec<Stray>, Vec<PortConflict>) = port_conflicts(&report, &statuses).into_iter().fold(
            (Vec::new(), Vec::new()),
            |(mut mine, mut others), c| {
                match token.as_deref().and_then(|t| stray(&c.service, c.port, t, &exempt)) {
                    Some(s) => mine.push(s),
                    None => others.push(c),
                }
                (mine, others)
            },
        );
        let survivors = stop_strays(&mine, &[], None);
        if !survivors.is_empty() {
            let e = StackError::new("stop_unconfirmed", "a service process the supervisor no longer tracks did not stop")
                .hint("run `stack down`, then `stack up`")
                .details(survivors);
            return Err(steps.fail("ports", e, false));
        }
        if !conflicts.is_empty() {
            return Err(steps.fail("ports", port_conflict_error(conflicts), false));
        }
        steps.ok("ports", if mine.is_empty() { json!(null) } else { json!({ "stopped": mine.iter().map(Stray::json).collect::<Vec<_>>() }) });
        timings.mark("ports");
        if let Err(e) = legacy_data(ctx, &report) {
            return Err(steps.fail("data", e, false));
        }
        // A snapshot restore interrupted here is finished before anything claims or starts on
        // its data.
        match crate::snapshot::recover_before_start(ctx, &statuses) {
            Ok(Some(detail)) => steps.ok("recover_restore", detail),
            Ok(None) => {}
            Err(e) => return Err(steps.fail("recover_restore", e, false)),
        }
        let mut replace = false;
        if opts.prepared {
            use crate::snapshot::prepared::{begin, Decision};
            steps.begin("prepared");
            let decision = begin(ctx, &report, &mut digests, &statuses, opts.replace_stale)
                .map_err(|e| steps.clone().fail("prepared", e, false))?;
            match decision {
                Decision::Restart => return Ok(None),
                Decision::Existing => steps.ok("prepared", json!({ "outcome": "existing" })),
                Decision::Build(build) => {
                    stop_for_preparation(ctx, &report, previous.as_ref(), &mut statuses)
                        .map_err(|e| steps.clone().fail("stop", e, true))?;
                    builder = Some(build);
                }
                Decision::Hit { seed: found, replace: replacing } => {
                    replace = replacing;
                    if replace {
                        stop_for_preparation(ctx, &report, previous.as_ref(), &mut statuses)
                            .map_err(|e| steps.clone().fail("stop", e, true))?;
                    }
                    seed = Some(*found);
                }
            }
        }
        match claim_data(ctx, &report, &statuses, provider.as_ref()) {
            Ok(moved) => warnings.extend(moved),
            Err(e) => return Err(steps.fail("data", e, false)),
        }
        // Stopping and claiming can invalidate the last stale marker. Never
        // swap the set on the strength of a marker ordinary startup discarded.
        let replacing = replace || builder.as_ref().is_some_and(|b| b.stage.is_some());
        if replacing && crate::snapshot::prepared::stale(ctx, &digests, &statuses)
            .map_err(|e| steps.clone().fail("prepared", e, false))?.is_none() {
            return Ok(None);
        }
        if let Some((names, stage)) = builder.as_mut().and_then(|b| b.stage.as_mut().map(|stage| (&b.services, stage))) {
            stage.targets = statuses.iter().filter(|d| names.contains(&d.name)).cloned().collect();
            let mut scratch = stage.targets.clone();
            for d in &mut scratch {
                d.data_dir = Some(stage.directory(&d.name).to_string_lossy().into_owned());
            }
            claim_data(&stage.data, &report, &scratch, provider.as_ref()).map_err(|e| steps.clone().fail("data", e, false))?;
        }
        timings.mark("data");
        // After the claim: each data directory is recorded for this checkout and marked as its.
        if let Some(seed) = seed {
            if opts.prepared && !crate::snapshot::prepared::still_matches(ctx, &report, &digests)
                .map_err(|e| steps.clone().fail("prepared", e, false))? {
                return Ok(None);
            }
            let mode = opts.prepared.then_some(crate::snapshot::PreparedRestore { replace, clean_env: report.clean_env });
            match crate::snapshot::restore_seed(ctx, &statuses, seed, mode) {
                Ok((detail, copied_in_full)) => {
                    warnings.extend(copied_in_full);
                    if opts.prepared {
                        steps.ok("prepared", json!({ "outcome": "hit", "snapshot": detail["snapshot"], "replaced_stale": replace }));
                    }
                    steps.ok("restore_snapshot", detail);
                }
                Err(e) => return Err(steps.fail("restore_snapshot", e, false)),
            }
        }
        // Stopping this checkout's untracked processes can change what the supervisor says
        // about the daemons they belonged to: asked again then.
        if mine.is_empty() {
            listed = Some(statuses);
        }
    }

    let stamp = now();
    let launched_at = now_ms();
    // The labels this checkout's session had, with those given now added or replacing them.
    let mut labels = previous.as_ref().map(|p| p.labels.clone()).unwrap_or_default();
    labels.extend(opts.labels.iter().map(|(k, v)| (k.clone(), v.clone())));
    let previous_lease = previous.as_ref().and_then(|p| p.lease.as_ref());
    // A previous owner is kept unless it is shown to have exited (one whose state cannot be told
    // is kept, as the lease it is part of would be).
    let (ttl_secs, owner_pid) = lease.resolve_with_previous(report.default_ttl_secs, previous_lease, |_| previous_lease.is_some_and(|l| !l.owner_exited()));
    let owner = bind_owner(lease.owner_pid, owner_pid, previous_lease, crate::lease::OwnerIdentity::observe);
    let lease = (ttl_secs.is_some() || owner_pid.is_some()).then_some(Lease { ttl_secs, owner_pid, owner, renewed_at: stamp });
    let stage = builder.as_ref().and_then(|b| b.stage.as_ref());
    let data = stage.map_or(ctx, |stage| &stage.data);
    let mut checks = Vec::new();
    if let Some(mut tools) = services {
        // Ownership is recorded before anything starts. If start or verification fails, or the
        // service is later removed from the configuration, `down` still knows what to reconcile.
        let unverified = changed || previous.as_ref().is_none_or(|p| p.launching);
        // Retrying an incomplete launch without stopping its services means whatever it
        // recorded (a process an interrupted `up` or `restart` observed) may still run. Those
        // identifiers are kept until observations replace them or `down` confirms them gone.
        let carried = previous.as_ref().filter(|p| p.launching && !restart);
        // Capture what runs before launch, including interrupted starts.
        let before = listed.take().unwrap_or_else(|| listing(ctx, &report));
        if unverified {
            let mut launch = Session {
                id: new_session_id(ctx),
                project: ctx.root.clone(),
                lock_digest: report.lock_digest.clone(),
                config_digest: digest.clone(),
                secondary_ports: report.secondary_ports.clone(),
                active_executions: IndexMap::new(),
                started_at: stamp,
                launching: true,
                lease: lease.clone(),
                services: report
                    .ports
                    .iter()
                    .map(|(name, port)| {
                        let record = carried
                            .and_then(|p| p.services.get(name))
                            .filter(|r| r.port == *port)
                            .map(|r| ServiceRecord { identity: Identity::Liveness, verified_at: 0, ..r.clone() })
                            .unwrap_or(ServiceRecord { uds: report.security.uds(&report.stack.services[name].value), port: *port, pid: None, data_dir: None, identity: Identity::Liveness, verified_at: 0, started_at_ms: None, provider_id: None });
                        (name.clone(), record)
                    })
                    .collect(),
                provider: provider.clone(),
                project_dir_id,
                project_dir_created,
                project_location: project_location.clone(),
                labels: labels.clone(),
            };
            // Written once, with what the supervisor already shows (one synced write fewer).
            observe(&mut launch, &before);
            save(ctx, &launch).map_err(|e| steps.clone().fail("record_launch", e, false))?;
        } else if let Some(previous) = previous.as_ref().filter(|p| p.provider != provider) {
            // The same generation, started again through the supervisor this environment
            // reaches now: the record names it before anything starts there.
            let moved = Session { provider: provider.clone(), ..previous.clone() };
            save(ctx, &moved).map_err(|e| steps.clone().fail("record_launch", e, false))?;
        }
        record_launch_observations(ctx, &before).map_err(|e| steps.clone().fail("record_launch", e, false))?;
        timings.mark("record_launch");
        // Defer application setup and processes until after the prepared copy.
        let names: Vec<String> = builder.as_ref().map_or_else(|| report.stack.services.keys().cloned().collect(), |b| b.services.clone());
        // A service still running whose dependency is about to start again (it died, or never
        // ran) would keep its connections to the old one: stopped first, so it starts after it.
        let running = |name: &String| before.iter().any(|d| d.name == *name && matches!(d.status.as_str(), "running" | "starting") && d.pid.is_some_and(pid_alive));
        let starting: Vec<String> = names.iter().filter(|n| !running(n)).cloned().collect();
        let stale: Vec<String> = dependents_of(&report.stack.services, &starting).into_iter().filter(|n| running(n)).collect();
        let grants = match replacement {
            Some(grants) => grants,
            None => service_grants(ctx, &report, starting.iter().chain(&stale), &tools)
                .map_err(|e| steps.clone().fail("start", e, false))?,
        };
        if !stale.is_empty() {
            match stop_and_wait(ctx, &stale, previous.as_ref()) {
                Ok(()) => steps.ok("stop_dependents", json!(stale)),
                Err(e) => return Err(steps.fail("stop_dependents", e, true)),
            }
        }
        // A verified session of this same generation, reached through the supervisor it
        // recorded, whose services that supervisor all reports running, each with a live
        // process, has nothing to start: a request would return without doing anything, after
        // a round trip to the provider for every service. A start of no services still does
        // what comes before the first request (the supervisor is started if it is not running,
        // watched as any start is, so one that hangs holds nothing back). Whether each service
        // is still this checkout's instance is for the verification below, as after a start.
        // Anything else (a service that died, is still starting, or was never verified, or a
        // session moving to another supervisor) is requested as before, and so is every stack
        // whose services depend on one another: starting those in order checks that each
        // dependency still passes its declared readiness, which nothing here does.
        let settled = !unverified
            && dependency_waves(&report.stack.services, &names).len() <= 1
            && previous.as_ref().is_some_and(|p| p.provider == provider)
            && names.iter().all(|n| before.iter().any(|d| d.name == *n && d.status == "running" && d.pid.is_some_and(pid_alive)));
        steps.begin("start");
        let started = if settled { Ok(()) } else { start_in_order(ctx, &report, &names, &mut tools, grants, stage) };
        if let Err(start_error) = started {
            let observed = record_after_failed_start(ctx, &report);
            if let Err(error) = observed {
                return Err(steps.fail("record_partial_start", error.with_detail(json!({ "start_error": start_error })), true));
            }
            return Err(steps.fail("start", with_readiness_unless_cancelled(ctx, &report, &names, start_error), true));
        }
        steps.ok("start", json!(null));
        timings.mark("start");

        steps.begin("verify");
        checks = verify_launch(ctx, &report, &tools.env, builder.as_ref().map(|b| b.services.as_slice()), "up_verify")
            .map_err(|(step, e)| steps.clone().fail(step, with_readiness(ctx, &report, &names, e), true))?;
        steps.ok(
            "verify",
            json!(checks
                .iter()
                .map(|c| (c.service.clone(), c.identity))
                .collect::<IndexMap<_, _>>()),
        );
        timings.mark("verify");
        warnings.extend(encoding_warnings(&report, &tools.env, &checks));
        bind_data(data, &checks);
        timings.mark("encoding_bind");
    }

    // Startup and verification are not idle time: the lease starts once services are verified.
    let stamp = now();
    let lease = lease.map(|l| Lease { renewed_at: stamp, ..l });
    // The same verified generation, still running: keep its identity so earlier callers'
    // records stay valid.
    let reused = previous
        .as_ref()
        .filter(|p| !p.launching && !changed && checks_match(p, &checks))
        .map(|p| (p.id.clone(), p.started_at));
    let session = Session {
        id: reused.as_ref().map_or_else(|| new_session_id(ctx), |(id, _)| id.clone()),
        project: ctx.root.clone(),
        lock_digest: report.lock_digest.clone(),
        config_digest: digest,
        secondary_ports: report.secondary_ports.clone(),
        active_executions: IndexMap::new(),
        started_at: reused.map_or(stamp, |(_, started)| started),
        launching: false,
        lease,
        services: checks
            .iter()
            .map(|c| {
                // A process the previous record already knew keeps its start time, unknown for
                // records older than start times; anything else was started by this call.
                let started = match previous.as_ref().and_then(|p| p.services.get(&c.service)) {
                    Some(r) if r.pid.is_some() && r.pid == c.pid => r.started_at_ms,
                    _ => Some(launched_at),
                };
                (c.service.clone(), record_of(c, started))
            })
            .collect(),
        provider: if report.stack.services.is_empty() { None } else { provider },
        project_dir_id,
        project_dir_created,
        project_location,
        labels,
    };
    // The same verified instance found running again changes only when it was last verified
    // and renewed: the durable record before this one describes it as well, so this one is not
    // waited for on disk (as `exec` and `status` renew). Anything else is.
    let durable = !previous.as_ref().is_some_and(|p| same_instance(p, &session));
    save_with(ctx, &session, durable).map_err(|e| steps.clone().fail("record_session", e, true))?;
    timings.mark("record_session");
    let mut up = UpReport {
        session,
        checks,
        steps: steps.0,
        reaped,
        warnings: gc_warnings.into_iter().chain(warnings).chain(unconfirmed_down(ctx).map(|_| {
            "the last `stack down` here was not confirmed: what it reported may still run beside these services, holding their ports or data; `stack down` checks again".to_string()
        })).collect(),
        reassigned_ports: Vec::new(),
        init: IndexMap::new(),
    };
    // Init tasks run like `stack run`, which takes the project lock itself.
    drop(_guard);
    let explain = |error| digests.explain_changes(&ctx.root, &report.stack, error);
    let init = crate::init_tasks::run(ctx, &mut up, &report.stack, opts, &digests, &data.state, builder.as_deref());
    if let Some(build) = builder {
        if let Err(error) = init {
            let error = explain(error);
            return Err(if build.stage.is_some() {
                error.hint("the original data is intact. Run `stack up` to recover it, or retry `stack up --prepared --replace-stale` to build from empty")
            } else {
                error
            });
        }
        let result = build.finish(ctx, &mut up).map_err(explain);
        let mut steps = Steps(up.steps);
        match result {
            Ok(detail) => steps.ok("prepared", detail),
            Err(e) => return Err(steps.fail("prepared", e, true)),
        }
        up.steps = steps.0;
    } else {
        init?;
        if let Some((service, _)) = up.init.iter().find(|(_, outcome)| opts.prepared && outcome.status == crate::init_tasks::InitState::Stale) {
            return Err(Steps(up.steps).fail("prepared", crate::init_tasks::stale_error(service), true));
        }
    }
    Ok(Some(up))
}

/// Whether `new` records the same finished launch as `previous`, apart from when its services
/// were last verified and its lease renewed.
fn same_instance(previous: &Session, new: &Session) -> bool {
    let without_times = |session: &Session| {
        let mut v = serde_json::to_value(session).unwrap_or_default();
        if let Some(services) = v.get_mut("services").and_then(Value::as_object_mut) {
            for record in services.values_mut().filter_map(Value::as_object_mut) {
                record.remove("verified_at");
            }
        }
        if let Some(lease) = v.get_mut("lease").and_then(Value::as_object_mut) {
            lease.remove("renewed_at");
        }
        v
    };
    !previous.launching && !new.launching && without_times(previous) == without_times(new)
}

/// A warning for each verified Postgres preset whose cluster is not `UTF8`: one created under
/// a non-UTF-8 locale before Stack fixed the locale of new clusters (see
/// [`crate::runtime::preset::preset_env`]). Its data is kept as it is, never reinitialized; the warning says
/// how to move to a `UTF8` cluster. Best effort: nothing is asked when no Postgres verified,
/// and a query that fails warns about nothing.
///
/// `env` is the environment the checks were verified with, so the provider is not asked again.
fn encoding_warnings(report: &Report, env: &IndexMap<String, String>, checks: &[Check]) -> Vec<String> {
    let declared = secrets::declared(&report.stack);
    checks
        .iter()
        .filter(|c| c.ready && report.stack.services.get(&c.service).is_some_and(|s| s.value.preset.as_deref() == Some("postgres")))
        .filter_map(|check| encoding_warning(env, check, &declared, !report.stack.services[&check.service].value.secrets.is_empty(), report.clean_env))
        .collect()
}

/// [`encoding_warnings`] for one verified Postgres, asked over the app's `DATABASE_URL`.
fn encoding_warning(env: &IndexMap<String, String>, check: &Check, declared: &IndexSet<&str>, withhold_output: bool, clean: bool) -> Option<String> {
    let url = env.get("DATABASE_URL")?;
    let query = "show server_encoding";
    let encoding = if let Some(b) = &check.binding {
        let value = crate::wire::managed::encoding(&b.creds, &b.process).ok()?;
        if value.len() > 32 || !value.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            return None;
        }
        value
    } else if let Some(enc) = &check.server_encoding {
        enc.clone()
    } else {
        match crate::wire::postgres_in(url, env, query, clean) {
            crate::wire::Asked::Answer(out) => out,
            crate::wire::Asked::Fallback(_) => run_probe(env, "psql", &["-X", url, "-Atc", query], declared, clean).ok()?,
            crate::wire::Asked::Failed(_) => return None,
        }
    };
    let encoding = encoding.lines().map(str::trim).rfind(|l| !l.is_empty())?;
    if encoding == "UTF8" {
        return None;
    }
    let encoding = if withhold_output { "[output withheld]" } else { encoding };
    let dir = check.data_dir.as_deref().unwrap_or("its data directory");
    let (dump, restore) = if check.binding.is_some() {
        ("pg_dumpall -w", "psql -X -w")
    } else {
        (r#"pg_dumpall -d "$DATABASE_URL""#, r#"psql "$DATABASE_URL""#)
    };
    Some(format!(
        "{}: the cluster in {dir} uses encoding {encoding}, so text is not checked as UTF-8 and clients such as psycopg return bytes; \
         it was created under a non-UTF-8 locale and is kept as it is. New clusters are UTF8 (locale {}). To move this one: \
         `stack exec -- sh -c '{dump} > dump.sql'`, `stack down`, move {dir} aside, `stack up`, \
         then `stack exec -- sh -c '{restore} -f dump.sql'`",
        check.service,
        crate::runtime::preset::POSTGRES_LOCALE
    ))
}

/// What [`data_marker`] adds to the data directory's name.
pub(crate) const MARKER_SUFFIX: &str = ".stack-checkout";

/// The file beside a service's data directory naming the checkout (by token, see
/// [`crate::checkout`]) whose data it is.
pub(crate) fn data_marker(dir: &Path) -> PathBuf {
    let mut name = dir.file_name().unwrap_or_default().to_os_string();
    name.push(MARKER_SUFFIX);
    dir.with_file_name(name)
}

/// Make the data directories of the services about to start this checkout's. A preset's data
/// directory is keyed by the project's path alone, so a checkout deleted
/// and recreated at the same path would find its predecessor's databases. Data marked for
/// another checkout is moved aside, never deleted, to `<dir>.replaced-<unix time>` with its
/// marker, and reported; this checkout then starts with empty data. Data of this checkout stays.
/// Data from before markers existed (or with an unreadable marker) cannot be told apart and is
/// adopted. Running services are
/// left alone: their data is in use.
fn claim_data(ctx: &Ctx, report: &Report, statuses: &[DaemonStatus], provider: Option<&ProviderRecord>) -> Result<Vec<String>> {
    let Some(token) = crate::checkout::token(&ctx.root) else { return Ok(Vec::new()) };
    let mut moved = Vec::new();
    // Recorded together, with one write of the machine-wide record; what was claimed before a
    // failure is recorded all the same.
    let mut claimed = Vec::new();
    let result = claim_each(ctx, report, statuses, provider, &token, &mut moved, &mut claimed);
    let recorded = crate::datadirs::record_all(&ctx.state, claimed);
    result.and(recorded).map(|()| moved)
}

pub(crate) fn data_in_use(daemon: &DaemonStatus) -> bool {
    matches!(daemon.status.as_str(), "running" | "starting") || daemon.pid.is_some_and(pid_alive)
}

/// [`claim_data`] for each daemon, collecting the entries to record in `claimed`.
fn claim_each(
    ctx: &Ctx,
    report: &Report,
    statuses: &[DaemonStatus],
    provider: Option<&ProviderRecord>,
    token: &str,
    moved: &mut Vec<String>,
    claimed: &mut Vec<crate::datadirs::Entry>,
) -> Result<()> {
    let token = token.to_string();
    let project_at = crate::checkout::Recorded::of(&ctx.root);
    for daemon in statuses {
        let Some(dir) = daemon.data_dir.as_deref().map(PathBuf::from) else { continue };
        if !report.stack.services.contains_key(&daemon.name) {
            continue;
        }
        // A record naming the old provider's state directory is not this checkout's data
        // directory: the one its service runs with is (see [`data_dir_for`]).
        let dir = if in_legacy_state(&dir) { data_dir_for(ctx, &daemon.name) } else { dir };
        writable_natively(ctx, "start_failed", &daemon.name, &dir, &format!("{} was not started", daemon.name))?;
        let running = data_in_use(daemon);
        let marker = data_marker(&dir);
        let owner = data_owner(&dir);
        // Where this checkout's data is, so `gc` can find it once the checkout is deleted.
        let supervisor = provider.map(|p| crate::datadirs::Supervisor { retired_binary: p.retired_binary.clone(), state_dir: p.state_dir.clone(), id: daemon.id.clone().unwrap_or_else(|| daemon.name.clone()) });
        let (location, identity) = crate::datadirs::locate(&dir);
        if !running && supervisor::fresh_data_dir(&dir).unwrap_or(false) {
            if let Some(location) = &location {
                crate::init_tasks::forget_reset(&ctx.state, &ctx.root, &daemon.name, location)?;
            }
        }
        let entry = crate::datadirs::Entry {
            project: ctx.root.clone(),
            service: daemon.name.clone(),
            dir: dir.clone(),
            checkout: token.clone(),
            supervisor,
            location,
            identity,
            project_at: project_at.clone(),
        };
        if running || owner.as_deref() == Some(token.as_str()) {
            if owner.as_deref() == Some(token.as_str()) {
                claimed.push(entry);
            }
            continue;
        }
        if owner.is_some() && dir.exists() {
            let stamp = now();
            let aside = (0..)
                .map(|n| {
                    let suffix = if n == 0 { format!(".replaced-{stamp}") } else { format!(".replaced-{stamp}-{n}") };
                    let mut name = dir.file_name().unwrap_or_default().to_os_string();
                    name.push(suffix);
                    dir.with_file_name(name)
                })
                .find(|p| !p.exists())
                .expect("an unused name");
            fs::rename(&dir, &aside).map_err(|e| io_error(dir.display(), e))?;
            fs::rename(&marker, data_marker(&aside)).map_err(|e| io_error(marker.display(), e))?;
            moved.push(format!(
                "{}: data an earlier checkout at this path left in {} was moved to {}; this checkout starts with empty data",
                daemon.name,
                dir.display(),
                aside.display()
            ));
        }
        crate::state::write_json(&marker, &json!({ "checkout": token }))?;
        claimed.push(entry);
    }
    Ok(())
}

/// The checkout token a data directory's marker names. An unreadable marker says no more than
/// a missing one.
fn data_owner(dir: &Path) -> Option<String> {
    fs::read(data_marker(dir)).ok().and_then(|bytes| marker_owner(&bytes))
}

pub(crate) fn marker_owner(bytes: &[u8]) -> Option<String> {
    serde_json::from_slice::<Value>(bytes).ok().and_then(|v| v["checkout"].as_str().map(String::from))
}

/// Bind the data directories of verified services, which a first start may only now have
/// created, to where they resolve and which directories they are (see
/// [`crate::datadirs::bind`]), when their markers name this checkout. Best effort: data whose
/// directory was never bound is kept by `gc`, never removed.
fn bind_data(ctx: &Ctx, checks: &[Check]) {
    let Some(token) = crate::checkout::token(&ctx.root) else { return };
    let dirs: Vec<&Path> = checks
        .iter()
        .filter(|c| c.ready)
        .filter_map(|c| c.data_dir.as_deref().map(Path::new))
        .filter(|dir| data_owner(dir).as_deref() == Some(token.as_str()))
        .collect();
    let _ = crate::datadirs::bind_all(&ctx.state, &dirs, &token);
}

/// Resolve all requested services before starting a wave or stopping anything for a restart.
/// No value is inserted in the shared environment, supervisor spec, setup or probe environment.
fn service_grants<'a>(
    ctx: &Ctx, report: &Report, names: impl IntoIterator<Item = &'a String>, tools: &native::ServiceEnv,
) -> Result<IndexMap<String, secrets::Resolved>> {
    let mut grants = IndexMap::new();
    let mut stored = None;
    for name in names {
        let service = &report.stack.services[name].value;
        if service.secrets.is_empty() {
            continue;
        }
        if stored.is_none() {
            stored = Some(secrets::store::Store::new(&ctx.state, &ctx.root)?.read()?.unwrap_or_default());
        }
        let protected = |key: &str| {
            report.security.owns(&report.stack, key) || secrets::protected(key, &report.stack).is_some() || key == "PORT" || tools.env.contains_key(key)
                || crate::runtime::preset::preset_env(service.preset.as_deref()).iter().any(|(var, _)| *var == key)
        };
        let grant = Grant { keys: service.secrets.clone(), captured: true, refuse_store: false };
        let fnox = || fnox_request(ctx, report, &tools.env, &[], tools.tool_bins(secrets::FNOX));
        let resolved = secrets::resolve(stored.as_ref(), &grant, fnox, protected)
            .map_err(|e| StackError { message: format!("service '{name}': {}", e.message), ..e })?;
        grants.insert(name.clone(), resolved);
    }
    Ok(grants)
}

/// Start `names` in the order [`dependency_waves`] gives: each wave of services is started
/// together, and waited for until it is ready, before the next, so a service starts only once
/// the services it `depends_on` run. A stack without dependencies among `names` is one wave.
///
/// A signal stack passed on to a setup (see [`cancelled`]) ends it there: no later setup runs
/// and nothing more is started, however the setup itself exited.
fn start_in_order(
    ctx: &Ctx, report: &Report, names: &[String], tools: &mut native::ServiceEnv,
    mut grants: IndexMap<String, secrets::Resolved>,
    stage: Option<&crate::snapshot::prepared::Stage>,
) -> Result<()> {
    let waves = dependency_waves(&report.stack.services, names);
    let last = waves.len().saturating_sub(1);
    for (i, wave) in waves.iter().enumerate() {
        // Once the spec is published this wave may run, even if the supervisor never
        // acknowledges it. Before publication this wave belongs in not_started too.
        let skipped = |from: usize| json!({ "not_started": waves[from..].iter().flatten().collect::<Vec<_>>() });
        let unpublished = |e: StackError| e.with_detail(skipped(i));
        let later = |e: StackError| if i < last { e.with_detail(skipped(i + 1)) } else { e };
        if crate::process::expired() {
            return Err(unpublished(StackError::new("timed_out", format!("the deadline passed before starting {}", wave.join(", ")))));
        }
        // Dependency and signal errors already name the current wave in not_started.
        prerequisites_ready(ctx, report, &tools.env, wave, names).map_err(later)?;
        let ran_setup = run_setups(ctx, report, &tools.env, wave)
            .and_then(|ran| cancelled(wave).map(|()| ran))
            .map_err(|e| if e.code == "cancelled" { later(e) } else { unpublished(e) })?;
        if ran_setup {
            tools.refresh_local().map_err(unpublished)?;
        }
        let mut specs = service_specs(ctx, report, tools, stage).map_err(unpublished)?;
        for name in wave {
            let access = managed::Access::for_service(Some(&supervisor_dir(ctx)), report, name, false)
                .map_err(|(_, why)| unpublished(StackError::new("dependency_not_ready", format!("{name}: {why}"))))?;
            specs[name].endpoint_grants = access.generations();
        }
        let mut timings = Timings::new("start");
        let dir = supervisor_dir(ctx);
        let starting = wave.iter().filter_map(|name| grants.shift_remove(name).map(|grant| (name.clone(), grant))).collect();
        let request = supervisor::publish_start(&dir, &ctx.root, specs, wave, starting).map_err(unpublished)?;
        supervisor::apply_published(request).map_err(later)?;
        timings.mark("spawn");
        // What depends on this wave starts only once Stack verified it and its declared
        // readiness passes.
        if i < last {
            await_readiness(ctx, report, &tools.env, wave).map_err(later)?;
            tools.refresh_local().map_err(later)?;
        }
    }
    Ok(())
}

/// `cancelled` once stack passed an interrupt, terminate or hangup signal on to a command it ran
/// (a setup) instead of ending: the caller cancelled this start, so `names`, not yet requested,
/// must not be. The signal is stack's to honour whatever the command did with it (a setup may
/// handle it and exit 0); the CLI then exits 128 + the signal, and the MCP server ends once it
/// answered.
fn cancelled(names: &[String]) -> Result<()> {
    match crate::process::passed_on() {
        None => Ok(()),
        Some(signal) => Err(cancellation(signal, None, names)),
    }
}

fn cancellation(signal: i32, setup: Option<&str>, names: &[String]) -> StackError {
    let which = match signal {
        1 => "SIGHUP".to_string(),
        2 => "SIGINT".into(),
        15 => "SIGTERM".into(),
        n => format!("signal {n}"),
    };
    let during = setup.map(|s| format!(" during {s}'s setup")).unwrap_or_default();
    StackError::new("cancelled", format!("stack received {which}{during}, so the start was cancelled: {} not started", names.join(", ")))
        .hint("nothing more was started; anything launched before stays recorded: `stack status` shows it, `stack down` stops it, `stack up` starts again")
        .with_detail(json!({ "signal": signal, "setup": setup, "not_started": names }))
}

/// Most a service's `setup` may take, within the startup deadline.
const SETUP_TIMEOUT: Duration = Duration::from_secs(600);
/// Bytes of each output stream a failed `setup` keeps.
const SETUP_OUTPUT_LIMIT: usize = 64 * 1024;

fn attach_setup_cleanup(detail: &mut Value, out: &crate::process::Captured) {
    if !out.cleanup.confirmed() {
        detail["cleanup"] = out.cleanup.json();
    }
    if let Some(reap_err) = &out.reap_error {
        detail["reap_error"] = json!(reap_err);
    }
}

fn setup_capture_error(name: &str, err: std::io::Error) -> StackError {
    if err.get_ref().is_some_and(|e| e.is::<crate::process::LaunchExpired>()) {
        return StackError::new("timed_out", format!("{name}'s setup did not start before the deadline"));
    }
    let mut error = StackError::new("setup_failed", format!("cannot run {name}'s setup: {err}"));
    if let Some(detail) = crate::process::wait_error_detail(&err) {
        let mut info = json!({});
        if let Some(cleanup) = detail.cleanup.as_ref().filter(|c| !c.confirmed()) {
            info["cleanup"] = cleanup.json();
        }
        if let Some(code) = detail.exit_code {
            info["exit_code"] = json!(code);
        }
        if let Some(signal) = detail.signal {
            info["signal"] = json!(signal);
        }
        if let Some(reap_err) = &detail.reap_error {
            info["reap_error"] = json!(reap_err);
        }
        if info.as_object().is_some_and(|m| !m.is_empty()) {
            error = error.with_detail(info);
        }
    }
    error
}

fn setup_outcome(
    name: &str,
    setup: &str,
    names: &[String],
    out: &crate::process::Captured,
    passed_on: Option<i32>,
    expired: bool,
    is_cancelled: bool,
) -> Result<()> {
    // Before its exit status: a setup that handled the signal and exited 0 did not succeed.
    if let Some(signal) = passed_on {
        let mut detail = json!({ "exit_code": out.exit_code, "signal_ended_setup": out.signal });
        attach_setup_cleanup(&mut detail, out);
        return Err(cancellation(signal, Some(name), names).with_detail(detail));
    }
    if out.exit_code == Some(0) && !out.timed_out && !is_cancelled {
        return Ok(());
    }
    if (out.timed_out && expired) || is_cancelled {
        let mut err = StackError::new("timed_out", format!("{name}'s setup was cut short by the deadline"));
        let mut detail = json!({});
        attach_setup_cleanup(&mut detail, out);
        if detail.as_object().is_some_and(|m| !m.is_empty()) {
            err = err.with_detail(detail);
        }
        return Err(err);
    }
    let tail = |text: &str| -> String {
        let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
        truncate(&lines[lines.len().saturating_sub(12)..].join("\n"), 2000)
    };
    let how = match (out.timed_out, out.exit_code) {
        (true, _) => format!("did not finish within {}s", SETUP_TIMEOUT.as_secs()),
        (false, Some(code)) => format!("exited {code}"),
        (false, None) => "was ended by a signal".to_string(),
    };
    let mut detail = json!({
        "service": name,
        "setup": setup,
        "exit_code": out.exit_code,
        "timed_out": out.timed_out,
        "stdout": tail(&out.stdout),
        "stderr": tail(&out.stderr),
    });
    attach_setup_cleanup(&mut detail, out);
    Err(StackError::new("setup_failed", format!("{name}'s setup {how}, so {name} was not started"))
        .hint(format!("fix it and run `stack up` again; `stack exec -- sh -c {}` runs it by hand", shell_quote(setup)))
        .with_detail(detail))
}

/// Run the `setup` of each of `names` that is about to start (the supervisor does not report it
/// running): through `sh -c` in the project, with the stack's tools and environment and the
/// service's `$PORT`, as `stack exec` would, bounded by the startup deadline. The services
/// it depends on were started and verified before it. A failing setup is `setup_failed`
/// with its exit status and last lines. Returns whether any setup ran.
fn run_setups(ctx: &Ctx, report: &Report, env: &IndexMap<String, String>, names: &[String]) -> Result<bool> {
    let wanted: Vec<(&String, &String)> = names
        .iter()
        .filter_map(|n| Some((n, report.stack.services.get(n)?.value.setup.as_ref()?)))
        .collect();
    if wanted.is_empty() {
        return Ok(false);
    }
    let statuses = listing(ctx, report);
    let running = |name: &String| statuses.iter().any(|d| d.name == *name && matches!(d.status.as_str(), "running" | "starting") && d.pid.is_some_and(pid_alive));
    let wanted: Vec<_> = wanted.into_iter().filter(|(n, _)| !running(n)).collect();
    if wanted.is_empty() {
        return Ok(false);
    }
    for (name, setup) in wanted {
        let mut sh = Command::new("sh");
        sh.args(["-c", setup]).current_dir(&ctx.root);
        crate::security::base(&mut sh, report.clean_env);
        omit_declared(&mut sh, &secrets::declared(&report.stack));
        sh.envs(env);
        if let Some(port) = report.ports.get(name) {
            sh.env("PORT", port.to_string());
        }
        cancelled(names)?;
        let access = managed::Access::for_service(Some(&supervisor_dir(ctx)), report, name, false)
            .map_err(|(_, why)| StackError::new("dependency_not_ready", format!("{name}: {why}")))?;
        access.apply(&mut sh);
        let timeout = crate::process::bounded(SETUP_TIMEOUT);
        if timeout.is_zero() {
            return Err(StackError::new("timed_out", format!("the deadline passed before {name}'s setup")));
        }
        let out = crate::process::capture_redacted(&mut sh, timeout, SETUP_OUTPUT_LIMIT, Some(&access.redactor))
            .map_err(|e| setup_capture_error(name, e))?;
        setup_outcome(name, setup, names, &out, crate::process::passed_on(), crate::process::expired(), crate::process::cancelled())?;
    }
    Ok(true)
}

/// `names` grouped by dependency depth among themselves (no dependency on another of `names`
/// first), each group in declaration order.
fn dependency_waves(services: &IndexMap<String, Entry<Service>>, names: &[String]) -> Vec<Vec<String>> {
    fn depth(services: &IndexMap<String, Entry<Service>>, names: &[String], name: &str, seen: &mut Vec<String>) -> usize {
        if seen.iter().any(|s| s == name) {
            return 0; // compile refuses cycles; never loop
        }
        seen.push(name.to_string());
        let deps = services.get(name).map(|e| e.value.depends_on.clone()).unwrap_or_default();
        let d = deps.iter().filter(|d| names.contains(d)).map(|d| 1 + depth(services, names, d, seen)).max().unwrap_or(0);
        seen.pop();
        d
    }
    let mut waves: Vec<Vec<String>> = Vec::new();
    for name in services.keys().filter(|n| names.contains(n)) {
        let d = depth(services, names, name, &mut Vec::new());
        if waves.len() <= d {
            waves.resize(d + 1, Vec::new());
        }
        waves[d].push(name.clone());
    }
    waves.retain(|w| !w.is_empty());
    waves
}

/// Every service one of `names` depends on, directly or through others, not in `names`.
fn prerequisites_of(services: &IndexMap<String, Entry<Service>>, names: &[String]) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    let mut next: Vec<String> = names.to_vec();
    while let Some(name) = next.pop() {
        for dep in services.get(&name).map(|e| e.value.depends_on.clone()).unwrap_or_default() {
            if !names.contains(&dep) && !found.contains(&dep) {
                found.push(dep.clone());
                next.push(dep);
            }
        }
    }
    services.keys().filter(|n| found.contains(n)).cloned().collect()
}

/// Fail, before anything of `starting` is set up or started, unless every service it depends
/// on that is not among `names` (whose own starts come first, in waves) runs, verifies and
/// passes its declared readiness. Such a service is never started here: `restart` starts only
/// the services it was given and their dependents, so a prerequisite it was not given must
/// already be up. `stack restart <it>` (which restarts its dependents too) or `stack up`
/// recovers it. Nothing is asked of the supervisor when there is no such service.
fn prerequisites_ready(ctx: &Ctx, report: &Report, env: &IndexMap<String, String>, starting: &[String], names: &[String]) -> Result<()> {
    let outside: Vec<String> = prerequisites_of(&report.stack.services, starting).into_iter().filter(|p| !names.contains(p)).collect();
    if outside.is_empty() {
        return Ok(());
    }
    let statuses = listing(ctx, report);
    let mut unready = Vec::new();
    let declared = secrets::declared(&report.stack);
    for name in &outside {
        let Some(entry) = report.stack.services.get(name) else { continue };
        let status = statuses.iter().find(|d| d.name == *name);
        let own = native_supervisor(ctx);
        let reason = match (verify_service(&ctx.root, own.as_deref(), report, name, status, env, &declared), &entry.value.ready_cmd) {
            (Err((_, reason)), _) => Some((reason, None)),
            // A declared ready_cmd runs once, kept with what it answered when it fails. One that
            // cannot be run says nothing of readiness, so it does not pass either.
            (Ok(_), Some(command)) => match check_ready_cmd(ctx, report, env, name, command) {
                Ok(()) => None,
                Err(failure) => {
                    let reason = match failure["error"].as_str() {
                        Some(error) => format!("its ready_cmd could not be run, so its readiness is unknown ({command}: {error})"),
                        None => format!("its ready_cmd does not pass ({command})"),
                    };
                    Some((reason, Some(failure)))
                }
            },
            (Ok(_), None) => (declared_ready(ctx, report, env, name) == Some(false)).then(|| ("its ready_port is not accepting connections".to_string(), None)),
        };
        if let Some((reason, readiness)) = reason {
            let needed_by: Vec<&String> = starting.iter().filter(|s| prerequisites_of(&report.stack.services, &[(*s).clone()]).contains(name)).collect();
            unready.push(json!({ "service": name, "needed_by": needed_by, "reason": reason, "readiness": readiness }));
        }
    }
    let Some(first) = unready.first() else { return Ok(()) };
    let (dep, reason) = (first["service"].as_str().unwrap_or_default(), first["reason"].as_str().unwrap_or_default());
    let needers: Vec<&str> = first["needed_by"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    Err(StackError::new(
        "dependency_not_ready",
        format!("{} depends on {dep}, which is not ready: {reason}; nothing was stopped, set up or started", needers.join(", ")),
    )
    .hint(format!("start it first: `stack restart {dep}` restarts it and what depends on it, `stack up` starts every service that is not running"))
    .with_detail(json!({ "not_ready": unready, "not_started": starting })))
}

/// Every service that depends on one of `names`, directly or through others, not in `names`.
fn dependents_of(services: &IndexMap<String, Entry<Service>>, names: &[String]) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    loop {
        let more: Vec<String> = services
            .iter()
            .filter(|(name, e)| !names.contains(name) && !found.contains(name) && e.value.depends_on.iter().any(|d| names.contains(d) || found.contains(d)))
            .map(|(name, _)| name.clone())
            .collect();
        if more.is_empty() {
            return found;
        }
        found.extend(more);
    }
}

/// A prepared replacement swaps all covered databases. Quiesce the entire
/// launch, including applications which could reconnect to the builder.
fn stop_for_preparation(ctx: &Ctx, report: &Report, session: Option<&Session>, statuses: &mut Vec<DaemonStatus>) -> Result<()> {
    let stopping: Vec<_> = statuses.iter().filter(|d| may_run(d)).map(|d| d.name.clone()).collect();
    if stopping.is_empty() {
        return Ok(());
    }
    stop_and_wait(ctx, &stopping, session)?;
    *statuses = listing(ctx, report);
    confirm_preparation_stopped(ctx, statuses, &stopping)
}

fn confirm_preparation_stopped(ctx: &Ctx, statuses: &[DaemonStatus], names: &[String]) -> Result<()> {
    let unresolved = supervisor::unresolved(&supervisor_dir(ctx));
    if !unresolved.is_empty() || statuses.iter().any(|d| names.contains(&d.name) && may_run(d)) {
        return Err(StackError::new("stop_unconfirmed", "a service may still be using prepared data")
            .hint("run `stack down`, then retry").details(unresolved));
    }
    Ok(())
}

/// The checkout lock is free, so this builder died or failed before the
/// stopped copy. Its supervisor may still be serving the temporary data.
fn recover_preparation(ctx: &Ctx, session: Option<&Session>) -> Result<()> {
    let Some(pending) = crate::snapshot::prepared::Pending::read(ctx)? else { return Ok(()) };
    stop_and_wait(ctx, &pending.services, session)?;
    let statuses = supervisor::daemons(&supervisor_dir(ctx), &[]);
    confirm_preparation_stopped(ctx, &statuses, &pending.services)?;
    pending.clear(ctx)
}

/// Stop `names` through the supervisor and wait until the processes `session` recorded for them
/// are gone and their ports closed (`stop_unconfirmed` otherwise).
fn stop_and_wait(ctx: &Ctx, names: &[String], session: Option<&Session>) -> Result<()> {
    supervisor::stop(&supervisor_dir(ctx), names)?;
    let deadline = Instant::now() + crate::process::bounded(STOP_TIMEOUT);
    loop {
        let alive: Vec<Value> = names
            .iter()
            .filter_map(|n| session?.services.get(n).map(|r| (n, r)))
            .filter(|(_, r)| r.pid.is_some_and(pid_alive) || (!r.uds && accepting(r.port)))
            .map(|(n, r)| json!({ "service": n, "pid": r.pid, "port": r.port }))
            .collect();
        if alive.is_empty() {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(StackError::new("stop_unconfirmed", "services did not stop")
                .hint("retry `stack restart`, or `stack down` and `stack up`")
                .details(alive));
        }
        sleep(Duration::from_millis(200));
    }
}

/// Wait, as verification does, for `names` to verify and pass their declared readiness.
fn await_readiness(ctx: &Ctx, report: &Report, env: &IndexMap<String, String>, names: &[String]) -> Result<()> {
    let window = Instant::now() + READY_TIMEOUT;
    let timings = Timings::new("start_watch");
    let mut seen: Option<Vec<DaemonStatus>> = None;
    let mut pause = Pause::new();
    let mut last_pending = None;
    loop {
        let statuses = listing(ctx, report);
        if seen.as_ref() != Some(&statuses) {
            let _ = record_launch_observations(ctx, &statuses);
            seen = Some(statuses.clone());
        }
        exited_on_start(ctx, &statuses, names)?;
        let starting = statuses.iter().any(|d| names.contains(&d.name) && d.status == "starting");
        let expired = crate::process::expired();
        let out_of_time = Instant::now() >= window || expired;
        // Keep the last observed failure when there is no time for another probe.
        // On the first observation an already-running service is still unverified.
        let pending: Vec<String> = if expired {
            match last_pending.take() {
                Some(pending) => pending,
                None if starting => names.to_vec(),
                None => return Err(StackError::new("start_failed", format!("{} not verified before the deadline", names.join(", ")))),
            }
        } else if starting && !out_of_time {
            names.to_vec()
        } else {
            let checks = verify_some(&ctx.root, native_supervisor(ctx).as_deref(), report, env, &statuses, &timings, Some(names));
            names
                .iter()
                .filter(|n| {
                    !checks.iter().any(|c| c.service == **n && c.ready)
                        || match declared_ready(ctx, report, env, n) {
                            Some(ready) => !ready,
                            // The preset's own check, which the supervisor runs: it reports the
                            // service starting until that check passes.
                            None => statuses.iter().any(|d| d.name == **n && d.status == "starting"),
                        }
                })
                .cloned()
                .collect()
        };
        if pending.is_empty() {
            // The last listing or readiness check can itself run past the caller's deadline.
            if crate::process::expired() {
                return Err(StackError::new("start_failed", format!("{} verified ready only after the deadline", names.join(", "))));
            }
            return Ok(());
        }
        if out_of_time {
            return Err(StackError::new("start_failed", format!("{} did not become ready", pending.join(", ")))
                .hint("`stack logs <service>` shows why; services may be running, `stack down` stops them"));
        }
        last_pending = Some(pending);
        sleep(crate::process::bounded(pause.next(starting)));
    }
}

/// `name`'s `ready_cmd` once, as the supervisor runs it: through `sh` in the project, with the
/// stack's environment and `$PORT`, bounded at 5 seconds and 4 KiB of output. An error is a
/// check that could not be run or read: it answered nothing, so it never counts as passing.
fn run_ready_cmd(ctx: &Ctx, report: &Report, env: &IndexMap<String, String>, name: &str, command: &str) -> std::io::Result<crate::process::Captured> {
    let mut sh = Command::new("sh");
    sh.args(["-c", command]).current_dir(&ctx.root);
    crate::security::base(&mut sh, report.clean_env);
    omit_declared(&mut sh, &secrets::declared(&report.stack));
    sh.envs(env);
    if let Some(port) = report.ports.get(name) {
        sh.env("PORT", port.to_string());
    }
    let access = managed::Access::for_service(Some(&supervisor_dir(ctx)), report, name, true)
        .map_err(|(_, why)| std::io::Error::other(why))?;
    access.apply(&mut sh);
    crate::process::capture_filtered(&mut sh, crate::process::bounded(Duration::from_secs(5)), 4096, Some(&access.redactor))
}

/// Whether `name` passes the readiness check its definition declares, as the supervisor would
/// run it (`sh -c` in the project, with the app's environment and `$PORT`). Postgres and
/// Redis without one are checked by verification itself, through their protocol; a declared
/// `ready_port`, of any service, by connecting to it now. `None` when stack cannot tell: another
/// preset with neither is checked by the supervisor, with the preset's own check. A `ready_cmd`
/// that cannot be run does not pass.
fn declared_ready(ctx: &Ctx, report: &Report, env: &IndexMap<String, String>, name: &str) -> Option<bool> {
    let service = &report.stack.services.get(name)?.value;
    if let Some(command) = &service.ready_cmd {
        return Some(run_ready_cmd(ctx, report, env, name, command).is_ok_and(|out| !out.timed_out && out.exit_code == Some(0)));
    }
    match (service.preset.as_deref(), service.ready_port) {
        (_, Some(port)) => Some(accepting(port)),
        (Some("postgres" | "redis") | None, None) => Some(true),
        (Some(_), None) => None,
    }
}

/// Every service's passing check with the environment they were verified with, or the step
/// that failed and its error.
type Verified = std::result::Result<Vec<Check>, (&'static str, StackError)>;

/// Verify what a start launched, recording each supervisor listing as it is seen. Should the
/// deadline end verification before any listing was seen, what launched is recorded anyway.
fn verify_launch(ctx: &Ctx, report: &Report, env: &IndexMap<String, String>, names: Option<&[String]>, timings: &'static str) -> Verified {
    verify_until_ready(ctx, report, env, names, timings, |statuses| record_launch_observations(ctx, statuses)).inspect_err(|_| {
        if crate::process::expired() {
            // Best effort: the launch record already names the provider that can stop them.
            let _ = record_after_failed_start(ctx, report);
        }
    })
}

/// Record whatever a failed or cut-short start launched. A start the deadline ended gets a
/// short grace period for this: losing track of a launched service is worse than overrunning.
fn record_after_failed_start(ctx: &Ctx, report: &Report) -> Result<()> {
    let _grace = crate::process::grace_scope(RECORD_GRACE);
    record_launch_observations(ctx, &listing(ctx, report))
}

/// When a startup given `timeout` must end. A timeout too long to fix as a point in time is
/// refused before any work, rather than leaving the startup unbounded.
fn startup_deadline(timeout: Duration) -> Result<Instant> {
    Instant::now().checked_add(timeout).ok_or_else(|| {
        StackError::new("usage", format!("a startup timeout of {}s is too long", timeout.as_secs()))
            .hint("give the time startup may take, e.g. 10m or 2h")
    })
}

/// `timed_out` for a startup whose deadline passed, else `error` unchanged. What was cut short
/// is the `cause`; the progress record, if any, stays last as on every failure of `up`.
fn startup_timed_out(mut error: StackError, command: &str, timeout: Duration) -> StackError {
    if !crate::process::expired() {
        return error;
    }
    let progress = error
        .details
        .last()
        .is_some_and(|d| d.get("steps").is_some())
        .then(|| error.details.pop())
        .flatten();
    let changed = progress.as_ref().is_some_and(|p| p["changed"] == true);
    let unready = unready_hint(&error);
    let mut details = vec![json!({ "cause": error })];
    details.extend(progress);
    let hint = match unready {
        Some(unready) => format!(
            "{unready}. Waiting longer helps only if the service is still starting: `stack logs <service>` shows it; \
             fix the service or its ready_cmd, then `stack down` and `stack up`"
        ),
        None if changed => "what it launched stays recorded: `stack status` shows it, `stack up` again keeps waiting for \
             services still starting (give it a longer timeout if startup needs one), and `stack down` stops them"
            .into(),
        None => "nothing was started; retry, with a longer timeout if this step needs it".into(),
    };
    StackError::new("timed_out", format!("`stack {command}` did not finish within {}s", timeout.as_secs()))
        .hint(hint)
        .details(details)
}

/// `error` with what each started service's declared `ready_cmd` answers now, for the services
/// that do not pass it: its exit status (or that it did not answer) and the last lines it
/// printed. Each runs once, bounded, also when the deadline already passed. Nothing is added
/// when every declared check passes or none is declared.
fn with_readiness(ctx: &Ctx, report: &Report, names: &[String], error: StackError) -> StackError {
    let _grace = crate::process::grace_scope(READINESS_GRACE);
    let Ok(env) = native::environment(ctx, report) else { return error };
    let failing: Vec<Value> = names.iter().filter_map(|name| ready_failure(ctx, report, &env, name)).collect();
    if failing.is_empty() {
        return error;
    }
    error.with_detail(json!({ "readiness": failing }))
}

/// Diagnose only the services this start requested. A skipped dependent's ready_cmd
/// could run before its setup and report a failure unrelated to the timeout.
fn with_readiness_unless_cancelled(ctx: &Ctx, report: &Report, names: &[String], error: StackError) -> StackError {
    if error.code == "cancelled" || crate::process::cancelled() {
        return error;
    }
    let skipped: std::collections::BTreeSet<_> = error.details.iter()
        .filter_map(|d| d["not_started"].as_array())
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let requested: Vec<_> = names.iter().filter(|n| !skipped.contains(n.as_str())).cloned().collect();
    if requested.is_empty() {
        return error;
    }
    with_readiness(ctx, report, &requested, error)
}

/// Time a failed or cut-short start may take to run each `ready_cmd` once more for its report.
const READINESS_GRACE: Duration = Duration::from_secs(6);

/// What `name`'s declared `ready_cmd` answers, when it does not succeed (see
/// [`check_ready_cmd`]). `None` for a service that declares none.
fn ready_failure(ctx: &Ctx, report: &Report, env: &IndexMap<String, String>, name: &str) -> Option<Value> {
    let command = report.stack.services.get(name)?.value.ready_cmd.as_deref()?;
    check_ready_cmd(ctx, report, env, name, command).err()
}

/// Run `name`'s `command` (its `ready_cmd`) once. `Ok` only when it ran and exited 0 in time;
/// otherwise its exit status and last lines, or, when it could not be run or read, why
/// (`error`): a check that answered nothing never passes.
fn check_ready_cmd(ctx: &Ctx, report: &Report, env: &IndexMap<String, String>, name: &str, command: &str) -> std::result::Result<(), Value> {
    let out = match run_ready_cmd(ctx, report, env, name, command) {
        Ok(out) => out,
        Err(e) => return Err(json!({ "service": name, "ready_cmd": command, "error": format!("cannot run it through sh: {e}") })),
    };
    if !out.timed_out && out.exit_code == Some(0) {
        return Ok(());
    }
    if !report.stack.services[name].value.secrets.is_empty() {
        // The response could contain the service's original (since rotated) credentials.
        return Err(json!({
            "service": name, "ready_cmd": command, "exit_code": out.exit_code,
            "timed_out": out.timed_out, "output_withheld": true,
        }));
    }
    let tail = |text: &str| -> String {
        let lines: Vec<&str> = text.lines().map(str::trim_end).filter(|l| !l.is_empty()).collect();
        truncate(&lines[lines.len().saturating_sub(3)..].join("\n"), 400)
    };
    Err(json!({
        "service": name,
        "ready_cmd": command,
        "exit_code": out.exit_code,
        "timed_out": out.timed_out,
        "stdout": tail(&out.stdout),
        "stderr": tail(&out.stderr),
    }))
}

/// One line naming the services whose `ready_cmd` fails, from an error [`with_readiness`]
/// annotated (the detail may sit in a nested cause).
fn unready_hint(error: &StackError) -> Option<String> {
    let failing = error.details.iter().find_map(|d| d.get("readiness")?.as_array().cloned())?;
    let parts: Vec<String> = failing
        .iter()
        .map(|f| {
            let service = f["service"].as_str().unwrap_or_default();
            if let Some(error) = f["error"].as_str() {
                return format!("{service}'s ready_cmd could not be run ({error})");
            }
            let how = match f["exit_code"].as_i64() {
                _ if f["timed_out"] == true => "does not answer".to_string(),
                Some(code) => format!("exits {code}"),
                None => "ends by a signal".to_string(),
            };
            let said = f["stderr"].as_str().filter(|s| !s.is_empty()).or(f["stdout"].as_str().filter(|s| !s.is_empty()));
            match said {
                Some(said) => format!("{service}'s ready_cmd {how} ({})", said.lines().last().unwrap_or(said)),
                None => format!("{service}'s ready_cmd {how}"),
            }
        })
        .collect();
    (!parts.is_empty()).then(|| parts.join("; "))
}

/// Verify every service until all pass, or fail with `not_ready` after READY_TIMEOUT (or
/// earlier, at the caller's deadline). `observe` sees each supervisor listing before it is
/// checked. Errors name their step.
fn verify_until_ready(
    ctx: &Ctx,
    report: &Report,
    env: &IndexMap<String, String>,
    preparing: Option<&[String]>,
    timings: &'static str,
    mut observe: impl FnMut(&[DaemonStatus]) -> Result<()>,
) -> Verified {
    let window = Instant::now() + READY_TIMEOUT;
    let deadline = crate::process::deadline().map_or(window, |d| d.min(window));
    let timings = Timings::new(timings);
    let names: Vec<String> = preparing.map_or_else(|| report.stack.services.keys().cloned().collect(), <[String]>::to_vec);
    let mut seen: Option<Vec<DaemonStatus>> = None;
    // Each service's last real check: a service the supervisor still reports starting is not
    // checked (it cannot pass), one that passed is kept (a service that exits after is caught
    // by `exited_on_start`), the others are checked every pass, and at the deadline each is
    // reported as last seen rather than checked again with no time left.
    let mut last: IndexMap<String, Check> = IndexMap::new();
    let mut pause = Pause::new();
    loop {
        let statuses = listing(ctx, report);
        if seen.as_ref() != Some(&statuses) {
            observe(&statuses).map_err(|e| ("record_observed", e))?;
            seen = Some(statuses.clone());
        }
        exited_on_start(ctx, &statuses, &names).map_err(|e| ("verify", e))?;
        let starting: Vec<String> = statuses.iter().filter(|d| d.status == "starting" && names.contains(&d.name)).map(|d| d.name.clone()).collect();
        let due: Vec<String> = names.iter().filter(|n| !starting.contains(n) && !last.get(*n).is_some_and(|c| c.ready)).cloned().collect();
        if !due.is_empty() && !crate::process::expired() {
            for check in verify_some(&ctx.root, native_supervisor(ctx).as_deref(), report, env, &statuses, &timings, Some(&due)) {
                last.insert(check.service.clone(), check);
            }
        }
        for name in &starting {
            last.shift_remove(name);
        }
        if starting.is_empty() && names.iter().all(|n| last.get(n).is_some_and(|c| c.ready)) {
            let checks = names.iter().filter_map(|n| last.shift_remove(n)).collect();
            return Ok(checks);
        }
        let now = Instant::now();
        if now >= deadline || crate::process::expired() {
            let checks: Vec<Check> = names.iter().map(|n| last.shift_remove(n).unwrap_or_else(|| not_verified_in_time(report, n))).collect();
            return Err(("verify", not_ready(&checks)));
        }
        sleep(pause.next(!starting.is_empty()).min(deadline - now));
    }
}

/// How long a wait for services sleeps between looks: briefly while they just started, longer
/// once the wait drags on, so a quick start stays quick and a slow one costs little.
struct Pause {
    since: Instant,
    slow: Duration,
}

impl Pause {
    fn new() -> Self {
        Self { since: Instant::now(), slow: Duration::from_millis(25) }
    }

    /// Poll closely during a fast local start. Slow services back off to a
    /// half second between checks after the first two seconds.
    fn next(&mut self, starting: bool) -> Duration {
        let elapsed = self.since.elapsed();
        if elapsed < Duration::from_millis(80) {
            return Duration::from_millis(if starting { 1 } else { 4 });
        }
        if elapsed < Duration::from_secs(2) {
            return Duration::from_millis(if starting { 5 } else { 25 });
        }
        self.slow = (self.slow * 3 / 2).min(Duration::from_millis(500));
        self.slow
    }
}

/// The check of a service the deadline came before Stack could verify: the supervisor still
/// reported it starting.
fn not_verified_in_time(report: &Report, name: &str) -> Check {
    Check {
        binding: None,
        uds: report.security.uds(&report.stack.services[name].value),
        service: name.to_string(),
        ready: false,
        port: report.ports.get(name).copied(),
        pid: None,
        identity: None,
        reason: Some("not verified before the deadline: the supervisor still reported it starting".into()),
        reason_code: Some(ReasonCode::NotRunning),
        withheld: Vec::new(),
        endpoints: BTreeMap::new(),
        changed_since_start: Vec::new(),
        watch_incomplete: false,
        checked_at: now(),
        data_dir: None,
        provider_id: None,
        server_encoding: None,
    }
}

fn not_ready(checks: &[Check]) -> StackError {
    let failed: Vec<Value> = checks
        .iter()
        .filter(|c| !c.ready)
        .map(|c| json!({ "service": c.service, "reason": c.reason }))
        .collect();
    StackError::new("not_ready", format!("{} service(s) failed verification", failed.len())).details(failed)
}

/// What `restart` did, serialized like [`UpReport`].
#[derive(Debug)]
pub struct RestartReport {
    pub session: Session,
    pub restarted: Vec<String>,
    pub checks: Vec<Check>,
    pub steps: Vec<Value>,
}

impl Serialize for RestartReport {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        StartedView {
            session: SessionView::of(&self.session),
            lease: None,
            restarted: Some(&self.restarted),
            checks: &self.checks,
            steps: compact_steps(&self.steps),
            reaped: &[],
            warnings: &[],
            reassigned_ports: &[],
            init: None,
        }
        .serialize(s)
    }
}

/// Stop and start the named services (every service when none are named) of the running,
/// current session, then verify the whole stack again. Other services keep running. The
/// session keeps its id: the configuration is unchanged, only processes are new.
///
/// Everything happens within `timeout`, as for [`up`]. When it passes, services not named keep
/// running and the session is left incomplete (unverified) with what was launched recorded.
pub fn restart(ctx: &Ctx, services: &[String], timeout: Duration) -> Result<RestartReport> {
    let _deadline = crate::process::deadline_scope(Some(startup_deadline(timeout)?));
    restart_within(ctx, services, false).map_err(|e| startup_timed_out(e, "restart", timeout))
}

/// [`restart`] of exactly the services whose `watch` paths changed after they started (what
/// `status`, `exec` and `run` report as `changed_since_start`). With none changed nothing is
/// restarted, and the result is the stack verified as it runs.
pub fn restart_changed(ctx: &Ctx, timeout: Duration) -> Result<RestartReport> {
    let _deadline = crate::process::deadline_scope(Some(startup_deadline(timeout)?));
    restart_within(ctx, &[], true).map_err(|e| startup_timed_out(e, "restart", timeout))
}

fn restart_within(ctx: &Ctx, services: &[String], changed_only: bool) -> Result<RestartReport> {
    let mut steps = Steps::default();
    crate::snapshot::prepared::require_idle(ctx)?;
    let _guard = project_lock(&ctx.state, &ctx.root)?;
    crate::snapshot::prepared::require_idle(ctx)?;
    crate::snapshot::prepared::refuse_pending(ctx)?;
    let mut session = load(ctx)?.ok_or_else(|| {
        StackError::new("no_session", "no session for this project").hint("run `stack up`")
    })?;
    settle_executions(ctx, &mut session)?;
    if has_active_executions(&session) {
        return Err(busy(&session, "restart"));
    }
    // A session an older Stack started under its retired supervisor is refused first, before
    // the lock is read, as `up` and `status` refuse it.
    if legacy_provider(Some(&session)).is_some() {
        return Err(retired_supervisor(ctx, &session));
    }
    // Data a snapshot restore left to finish or undo is never started on or rebound here: that
    // is for `up` or the snapshot command, which confirm every service it touched stopped.
    crate::snapshot::refuse_pending(&ctx.state, &ctx.root, "restart")?;
    let report = ctx.compile_locked(true)?;
    refuse_root(&report)?;
    if session.launching {
        return Err(StackError::new("session_stale", "the last start or restart of this session did not finish verifying")
            .hint("run `stack up`; it starts and verifies every service"));
    }
    if !same_config(&session, &report) {
        return Err(StackError::new(
            "session_stale",
            "the running services were started from a different configuration",
        )
        .hint("run `stack up`; it restarts and verifies every service"));
    }
    let mut names: Vec<String> = Vec::new();
    for name in services {
        if !report.stack.services.contains_key(name) {
            return Err(unknown_service(&report, name));
        }
        if !names.contains(name) {
            names.push(name.clone());
        }
    }
    if changed_only {
        names = report
            .stack
            .services
            .iter()
            .filter(|(_, e)| !e.value.watch.is_empty())
            .filter_map(|(name, e)| {
                let started = session.services.get(name)?.started_at_ms?;
                (!changed_since(&ctx.root, &e.value.watch, started).0.is_empty()).then(|| name.clone())
            })
            .collect();
        if names.is_empty() {
            let (env, statuses) = (native::environment(ctx, &report)?, listing(ctx, &report));
            let checks = verify_session(ctx, &report, &env, &statuses, Some(&session), &Timings::new("restart"));
            steps.ok("changed", json!([]));
            return Ok(RestartReport { session, restarted: Vec::new(), checks, steps: steps.0 });
        }
        steps.ok("changed", json!(names));
    }
    if names.is_empty() {
        names = report.stack.services.keys().cloned().collect();
    }
    if names.is_empty() {
        return Err(StackError::new("unknown_service", "this project defines no services"));
    }
    // Services that depend on one being restarted restart after it, so they reconnect.
    let dependents = dependents_of(&report.stack.services, &names);
    if !dependents.is_empty() {
        steps.ok("dependents", json!(dependents));
        names.extend(dependents);
    }

    // Check the entire release set and hold its leases across the stop. A missing
    // executable must not cost the checkout its healthy service.
    let preflight = |e| steps.clone().fail("stop", e, false);
    let releases = native::Releases::lookup(ctx, &report, native::Trust::Lookup).map_err(preflight)?;
    let mut tools = releases.service_env().map_err(preflight)?;
    if let Err(e) = prerequisites_ready(ctx, &report, &tools.env, &names, &names) {
        return Err(steps.fail("dependencies", e, false));
    }
    let grants = service_grants(ctx, &report, &names, &tools).map_err(preflight)?;
    // Confirm the old processes are gone before starting new ones on the same ports.
    steps.begin("stop");
    if let Err(e) = stop_and_wait(ctx, &names, Some(&session)) {
        return Err(steps.fail("stop", e, true));
    }
    steps.ok("stop", json!(names));
    // The supervisor stamps output with milliseconds, so `logs --since-start` keeps only what
    // the new processes wrote.
    let started_at = now_ms();

    // Like `up`, an incomplete launch is recorded before anything starts, and every replacement
    // the supervisor reports is recorded as it is observed: if starting or verification fails,
    // `down`, `up` and GC still know what this restart may have launched.
    for name in &names {
        if let Some(record) = session.services.get_mut(name) {
            record.pid = None;
            record.started_at_ms = None;
        }
    }
    session.launching = true;
    session.provider = Some(ProviderRecord::native(supervisor_dir(ctx)));
    save(ctx, &session).map_err(|e| steps.clone().fail("record_launch", e, true))?;
    steps.begin("start");
    if let Err(start_error) = start_in_order(ctx, &report, &names, &mut tools, grants, None) {
        let observed = record_after_failed_start(ctx, &report);
        if let Err(error) = observed {
            return Err(steps.fail("record_partial_start", error.with_detail(json!({ "start_error": start_error })), true));
        }
        return Err(steps.fail("start", with_readiness_unless_cancelled(ctx, &report, &names, start_error), true));
    }
    steps.ok("start", json!(names));
    steps.begin("verify");
    let checks = verify_launch(ctx, &report, &tools.env, None, "restart_verify").map_err(|(step, e)| steps.clone().fail(step, with_readiness(ctx, &report, &names, e), true))?;
    steps.ok("verify", json!(checks.iter().map(|c| (c.service.clone(), c.identity)).collect::<IndexMap<_, _>>()));
    bind_data(ctx, &checks);

    for check in &checks {
        // Untouched services keep their start time while they are the same process.
        let started = match session.services.get(&check.service) {
            Some(r) if !names.contains(&check.service) && r.pid.is_some() && r.pid == check.pid => r.started_at_ms,
            _ => Some(started_at),
        };
        session.services.insert(check.service.clone(), record_of(check, started));
    }
    session.launching = false;
    if let Some(lease) = session.lease.as_mut() {
        lease.renewed_at = now();
    }
    save(ctx, &session).map_err(|e| steps.clone().fail("record_session", e, true))?;
    Ok(RestartReport { session, restarted: names, checks, steps: steps.0 })
}

/// What [`with_stopped`] did around its operation.
#[derive(Debug, Serialize)]
pub struct StoppedReport {
    pub steps: Vec<Value>,
    /// Services that were running, stopped for the operation (with those that depend on them)
    /// and started and verified again.
    pub restarted: Vec<String>,
    pub checks: Vec<Check>,
    /// What the operation returned.
    pub result: Value,
}

/// Run `operation` with the named services confirmed stopped, under the project lock, then
/// start and verify again those that were running (for snapshots, which copy data
/// directories). The services an interrupted snapshot restore of this checkout names (see
/// [`crate::snapshot::journaled`]) are confirmed stopped with them, since the operation finishes
/// that restore first; one the configuration no longer defines cannot be stopped from here, and
/// must already be shown not to run. `operation` gets every service confirmed stopped. Stopping and starting are `restart`'s: services that depend on a stopped one
/// are stopped first and started after it, each service's `setup` runs before it starts, and
/// the supervisor this environment names is the one addressed. `operation` gets the compiled
/// report and the supervisor listing taken once they stopped. Services that run must belong to
/// the current, verified session; a stale or incomplete one is refused (`session_stale`). If
/// the operation fails after stopping, the services are started again before the error is
/// returned, unless a restore remains incomplete. Restart and verification have a
/// fresh startup deadline after the copy.
pub fn with_stopped(
    ctx: &Ctx,
    names: &[String],
    operation: impl FnOnce(&Report, &[DaemonStatus], &[String]) -> Result<Value>,
) -> Result<StoppedReport> {
    with_stopped_for(ctx, names, None, operation)
}

/// A prepared save is still part of the original up. Respect its absolute
/// deadline and environment and return the PIDs verified after the copy.
pub(crate) fn with_stopped_for(
    ctx: &Ctx,
    names: &[String],
    startup: Option<(&mut UpReport, &crate::snapshot::prepared::Build)>,
    operation: impl FnOnce(&Report, &[DaemonStatus], &[String]) -> Result<Value>,
) -> Result<StoppedReport> {
    let outer = startup.as_ref().and_then(|_| crate::process::deadline());
    let deadline = || outer.map_or_else(|| startup_deadline(DEFAULT_STARTUP_TIMEOUT), Ok);
    let _deadline = crate::process::deadline_scope(Some(deadline()?));
    let mut steps = Steps::default();
    let _guard = project_lock(&ctx.state, &ctx.root)?;
    if startup.is_none() {
        crate::snapshot::prepared::require_idle(ctx)?;
        crate::snapshot::prepared::refuse_pending(ctx)?;
    }
    let mut session = load(ctx)?;
    if let Some(s) = session.as_mut() {
        settle_executions(ctx, s)?;
        if has_active_executions(s) {
            return Err(busy(s, "snapshot"));
        }
    }
    if let Some(session) = session.as_ref().filter(|s| legacy_provider(Some(s)).is_some()) {
        return Err(retired_supervisor(ctx, session));
    }
    let mut report = ctx.compile_locked(true)?;
    if let Some((up, build)) = &startup {
        if session.as_ref().is_none_or(|s| s.id != up.session.id || s.launching) {
            return Err(StackError::new("session_stale", "the session changed while preparing data"));
        }
        report.clean_env |= build.clean_env;
    }
    for name in names {
        if !report.stack.services.contains_key(name) {
            return Err(unknown_service(&report, name));
        }
    }
    refuse_root(&report)?;
    // Read under the project lock, which every restore holds while it writes its journal.
    let mut confirm: Vec<String> = names.to_vec();
    for service in crate::snapshot::journaled(&ctx.state, &ctx.root)?.unwrap_or_default() {
        if !confirm.contains(&service) {
            confirm.push(service);
        }
    }
    let statuses = listing(ctx, &report);
    let live = |n: &String| {
        statuses.iter().any(|d| d.name == *n && may_run(d))
            || session.as_ref().and_then(|s| s.services.get(n)).is_some_and(|r| r.pid.is_some_and(pid_alive))
    };
    if startup.is_some() && !names.iter().all(live) {
        return Err(StackError::new("session_stale", "a service stopped while preparing data"));
    }
    let undefined: Vec<&str> = confirm.iter().filter(|n| !report.stack.services.contains_key(*n) && live(n)).map(String::as_str).collect();
    if !undefined.is_empty() {
        return Err(StackError::new(
            "stop_unconfirmed",
            format!("an interrupted snapshot restore covers {}, which stack.toml no longer defines and which may still run; no data was touched", undefined.join(", ")),
        )
        .hint("run `stack down`, which stops what it can show is this checkout's, then retry"));
    }
    let releases;
    let mut resume = None;
    let mut stopping: Vec<String> = confirm.iter().filter(|n| report.stack.services.contains_key(*n) && live(n)).cloned().collect();
    if !stopping.is_empty() {
        let current = session.as_ref().is_some_and(|s| !s.launching && same_config(s, &report));
        if !current {
            return Err(StackError::new(
                "session_stale",
                format!("{} running from a configuration or launch this checkout has not verified", stopping.join(", ")),
            )
            .hint("run `stack up` (or `stack down`) first, then retry"));
        }
        // What holds connections to a stopped service is stopped with it and started after it.
        let dependents: Vec<String> = dependents_of(&report.stack.services, &stopping).into_iter().filter(|n| live(n)).collect();
        stopping.extend(dependents);
        let preflight = |e| steps.clone().fail("stop", e, false);
        releases = native::Releases::lookup(ctx, &report, native::Trust::Lookup).map_err(preflight)?;
        let tools = releases.service_env().map_err(preflight)?;
        let grants = service_grants(ctx, &report, &stopping, &tools).map_err(preflight)?;
        resume = Some((tools, grants));
        steps.begin("stop");
        if let Err(e) = stop_and_wait(ctx, &stopping, session.as_ref()) {
            return Err(steps.fail("stop", e, true));
        }
        steps.ok("stop", json!(stopping));
    }
    // The supervisor must agree that nothing named still runs before any data is touched.
    let stopped = listing(ctx, &report);
    let still: Vec<&str> = confirm
        .iter()
        .filter(|n| stopped.iter().any(|d| d.name == **n && may_run(d)))
        .map(String::as_str)
        .collect();
    if !still.is_empty() {
        let err = StackError::new("stop_unconfirmed", format!("the supervisor still reports {} running; no data was touched", still.join(", ")))
            .hint("run `stack down`, then retry");
        return Err(steps.fail("confirm_stopped", err, !stopping.is_empty()));
    }
    // What a dead supervisor left that may still run, or cannot be shown not to, keeps the data
    // as it is.
    let unresolved = supervisor::unresolved(&supervisor_dir(ctx));
    if !unresolved.is_empty() {
        let err = StackError::new("stop_unconfirmed", "processes of this checkout's services may still run; no data was touched")
            .hint("run `stack down`, which stops what it can show is this checkout's and names the rest, then retry")
            .details(unresolved);
        return Err(steps.fail("confirm_stopped", err, !stopping.is_empty()));
    }
    let outcome = operation(&report, &stopped, &confirm);
    let result = match &outcome {
        Ok(v) => {
            steps.ok("copy", v.clone());
            v.clone()
        }
        Err(e) => {
            steps.0.push(json!({ "step": "copy", "status": "failed", "code": e.code }));
            Value::Null
        }
    };
    let mut checks = Vec::new();
    // Data a restore could not finish (or put back) is not started on: the services stay
    // stopped until the restore is finished or undone (see `snapshot::recover_restore`).
    // The final snapshot check can also fail before an earlier journal was recovered.
    // A failed prepared copy must never launch deferred applications on uncertain data.
    let left_stopped = matches!(&outcome, Err(e) if startup.is_some() || e.code == "restore_incomplete"
        || crate::snapshot::refuse_pending(&ctx.state, &ctx.root, "restart").is_err()
        || crate::snapshot::prepared::refuse_pending(ctx).is_err());
    if left_stopped {
        if let Some(mut session) = session.take().filter(|_| !stopping.is_empty()) {
            for name in &stopping {
                if let Some(record) = session.services.get_mut(name) {
                    record.pid = None;
                    record.started_at_ms = None;
                }
            }
            let _ = save(ctx, &session);
        }
    }
    if let (Some(mut session), Some((mut tools, grants))) = (session, resume) {
        if startup.is_some() && outcome.is_ok() {
            // The database copy is complete. Only now may setup and application
            // processes receive its endpoints. Prepared launches grant no secrets.
            for name in report.stack.services.keys() {
                if !stopping.contains(name) && !stopped.iter().any(|d| d.name == *name && may_run(d)) {
                    stopping.push(name.clone());
                    session.services.entry(name.clone()).or_insert_with(|| ServiceRecord {
                        uds: report.security.uds(&report.stack.services[name].value), port: report.ports[name],
                        pid: None, data_dir: None, identity: Identity::Liveness, verified_at: 0, started_at_ms: None, provider_id: None,
                    });
                }
            }
        }
        // Named snapshot commands get a fresh restart budget after a large copy.
        let _restart_deadline = crate::process::deadline_scope(Some(deadline()?));
        let started_at = now_ms();
        for name in &stopping {
            if let Some(record) = session.services.get_mut(name) {
                record.pid = None;
                record.started_at_ms = None;
            }
        }
        session.launching = true;
        session.provider = Some(ProviderRecord::native(supervisor_dir(ctx)));
        let restarted = save(ctx, &session)
            .map_err(|e| ("record_launch", e))
            .and_then(|()| {
                start_in_order(ctx, &report, &stopping, &mut tools, grants, None).map_err(|e| {
                    let _ = record_after_failed_start(ctx, &report);
                    ("start", with_readiness_unless_cancelled(ctx, &report, &stopping, e))
                })
            })
            .and_then(|()| verify_launch(ctx, &report, &tools.env, None, "snapshot_verify"));
        match restarted {
            Ok(verified) => {
                steps.ok("start", json!(stopping));
                steps.ok("verify", json!(verified.iter().map(|c| (c.service.clone(), c.identity)).collect::<IndexMap<_, _>>()));
                bind_data(ctx, &verified);
                for check in &verified {
                    let started = match session.services.get(&check.service) {
                        Some(r) if !stopping.contains(&check.service) && r.pid.is_some() && r.pid == check.pid => r.started_at_ms,
                        _ => Some(started_at),
                    };
                    session.services.insert(check.service.clone(), record_of(check, started));
                }
                session.launching = false;
                save(ctx, &session).map_err(|e| steps.clone().fail("record_session", e, true))?;
                if let Some((up, _)) = startup {
                    up.session = session;
                    up.checks = verified.clone();
                }
                checks = verified;
            }
            Err((step, e)) => {
                let e = match outcome {
                    Err(first) => first.with_detail(json!({ "restart_error": e })),
                    Ok(_) => e,
                };
                return Err(steps.fail(step, e, true));
            }
        }
    }
    match outcome {
        Ok(_) => Ok(StoppedReport { steps: steps.0, restarted: stopping, checks, result }),
        Err(e) => {
            let changed = !stopping.is_empty();
            // The failed copy step is already recorded; attach the progress record.
            let mut progress = json!({ "steps": steps.0, "retry_safe": true, "changed": changed });
            if left_stopped {
                progress["left_stopped"] = json!(stopping);
            }
            Err(e.with_detail(progress))
        }
    }
}

#[derive(Debug, Serialize)]
pub struct InstallReport {
    pub steps: Vec<Value>,
    pub ports: IndexMap<String, u16>,
    pub versions: Vec<project::VersionReport>,
    /// Problems that did not stop installation (the `skills` step).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// Install every locked tool and service binary without starting anything or recording a
/// session: the compile, trust, socket preflight and install steps of `up`, and nothing after
/// but the Postgres templates its first start would build ([`warm_templates`]).
/// Locked like `up`: a missing or stale pin is `lock_outdated`, never resolved here.
pub fn install(ctx: &Ctx) -> Result<InstallReport> {
    install_for(ctx, false)
}

/// An install requested by a command warms the same template its clean
/// start would use. A plain install honors the project setting alone.
fn install_for(ctx: &Ctx, clean_env: bool) -> Result<InstallReport> {
    let mut steps = Steps::default();
    crate::snapshot::prepared::require_idle(ctx)?;
    let _guard = project_lock(&ctx.state, &ctx.root)?;
    crate::snapshot::prepared::require_idle(ctx)?;
    steps.begin("compile");
    let mut report = match ctx.compile_to_install() {
        Ok(r) => r,
        Err((step, e)) => return Err(steps.fail(step, e, false)),
    };
    report.clean_env |= clean_env;
    steps.ok("compile", json!({ "ports": report.ports }));
    steps.begin("install");
    // Hold the entries through template warming and skill discovery.
    let (mut detail, releases) = match native::install(ctx, &report, native::Trust::Verify) {
        Ok(installed) => installed,
        Err(e) => return Err(steps.fail("install", e, false)),
    };
    let (templates, mut warnings) = warm_templates(ctx, &report, &releases);
    if !templates.is_empty() {
        detail["postgres_template"] = json!(templates);
    }
    steps.ok("install", detail);
    warm_interrupted(steps.clone(), crate::process::passed_on(), &warnings)?;
    warnings.extend(steps.skills(ctx, &report));
    Ok(InstallReport { steps: steps.0, ports: report.ports, versions: report.versions, warnings })
}

/// `cancelled` when stack passed `signal` on to a Postgres template warm: the install step,
/// recorded in `steps` with what it installed, completed; the warm (its own failed
/// `postgres_template` step) was interrupted, and nothing after it runs. The warm's `warnings`
/// (a cleanup it could not confirm among them) go with it.
fn warm_interrupted(steps: Steps, signal: Option<i32>, warnings: &[String]) -> Result<()> {
    let Some(signal) = signal else { return Ok(()) };
    let mut e = StackError::new("cancelled", format!("stack received signal {signal} while building the Postgres template, so install stopped there; the install step completed"))
        .hint("`stack install` again builds the template, or the first `stack up` does");
    // What the interrupted warm left unconfirmed, among others.
    if !warnings.is_empty() {
        e = e.with_detail(json!({ "warnings": warnings }));
    }
    Err(steps.fail("postgres_template", e, false))
}

/// How long `stack install` gives the lookup and build of one Postgres template.
/// The helper receives what is left after any lookup (see [`supervisor::WARM_ARG`]).
const WARM_TIMEOUT: Duration = Duration::from_secs(60);
/// How much longer than its budget install waits for the helper to report before killing it.
const WARM_GRACE: Duration = Duration::from_secs(5);
/// How much of the helper's standard error a warning carries: its end.
const WARM_STDERR: usize = 1024;

/// Look up the Postgres template each Postgres preset service of `report` will be made from,
/// and build it on a miss with the service's own `stack __preset` command. Both use the
/// environment and working directory `up` gives the supervisor ([`service_specs`]), so the
/// template is keyed and built exactly as that start would key and build it
/// (see [`crate::pgtemplate::warm`]). Bounded by [`WARM_TIMEOUT`]
/// and by the call's deadline and cancellation (an MCP cancel): the command's process group is
/// killed and its build, never renamed into place, published nothing. Best effort: by service,
/// what became of its template (`built`, `cached` or `skipped` with the reason), and a warning
/// for each that failed. Nothing is looked up for a stack without a Postgres preset whose
/// release has a verified layout.
fn warm_templates(ctx: &Ctx, report: &Report, releases: &native::Releases<'_>) -> (IndexMap<String, Value>, Vec<String>) {
    let mut out = IndexMap::new();
    let mut warnings = Vec::new();
    let wanted: Vec<&String> = report
        .stack
        .services
        .iter()
        .filter(|(_, entry)| entry.value.preset.as_deref() == Some("postgres"))
        .map(|(name, _)| name)
        .filter(|name| service_pin(report, name).and_then(supervisor::parse_major).is_none_or(|major| crate::pgtemplate::verified_major(&major)))
        .collect();
    if wanted.is_empty() {
        return (out, warnings);
    }
    let _timings = Timings::new("postgres_template");
    // `up` refuses to start Postgres as root (`refuse_root`), and initdb refuses to run.
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } == 0 {
        for name in wanted {
            out.insert(name.clone(), json!({ "status": "skipped", "reason": "Stack is running as root, and PostgreSQL refuses to" }));
        }
        return (out, warnings);
    }
    let templates = crate::pgtemplate::root(&ctx.state);
    // A cold install needs only the helper's probe. The template path must be
    // representable exactly as the supervisor passes it in the preset's argv.
    let lookup = templates.is_absolute() && templates.to_str().is_some() && templates.is_dir();
    let environment = releases.service_env();
    let specs = match &environment {
        Ok(tools) => service_specs(ctx, report, tools, None).map(|specs| (tools, specs)).map_err(|e| e.message),
        Err(e) => Err(e.message.clone()),
    };
    for name in wanted {
        // Stack was signalled while an earlier one ran: nothing more is started.
        if crate::process::passed_on().is_some() {
            break;
        }
        let (warmed, cleanup) = match &specs {
            Err(why) => (Err(Unwarmed::Failed(why.clone())), None),
            Ok((tools, specs)) => match specs.get(name) {
                None => (Err(Unwarmed::Failed("it has no port".to_string())), None),
                Some(spec) => {
                    let probe_bin = tools.own_bin(name).filter(|bin| lookup && can_probe_directly(spec, bin));
                    warm_template(spec, &templates, probe_bin.as_deref(), service_pin(report, name))
                }
            },
        };
        let (entry, said) = warm_entry(name, warmed, cleanup.as_ref());
        warnings.extend(said);
        out.insert(name.clone(), entry);
    }
    (out, warnings)
}

/// One service's `postgres_template` entry and its warnings: what became of its template, and,
/// when the warm's processes were not confirmed stopped, that cleanup (as a setup's is
/// reported: `cleanup`, `reap_error`).
fn warm_entry(name: &str, warmed: std::result::Result<crate::pgtemplate::Warmed, Unwarmed>, cleanup: Option<&WarmCleanup>) -> (Value, Vec<String>) {
    let mut warnings = Vec::new();
    let mut entry = match warmed {
        Ok(warmed) => serde_json::to_value(warmed).expect("the outcome serializes"),
        Err(Unwarmed::Failed(why)) => {
            warnings.push(format!("postgres template for {name}: not built ({why}); the first `stack up` that makes its data directory uses a template already there or builds one if it can, and otherwise initialises the directory with initdb"));
            json!({ "status": "skipped", "reason": why })
        }
        Err(Unwarmed::Unknown(why)) => {
            warnings.push(format!(
                "postgres template for {name}: outcome unknown ({why}); it may or may not have been built, and the first `stack up` that makes its data directory checks it or builds it if it can, and otherwise initialises the directory with initdb"
            ));
            json!({ "status": "skipped", "reason": why })
        }
    };
    if let Some(cleanup) = cleanup {
        if let Some(summary) = cleanup.cleanup.unconfirmed_summary() {
            entry["cleanup"] = cleanup.cleanup.json();
            let program = match cleanup.job {
                WarmJob::Probe => "version probe",
                WarmJob::Helper => "initdb",
            };
            warnings.push(format!("postgres template for {name}: its warm's {summary}; its {program} may still be running"));
        }
        if let Some(reap_err) = &cleanup.reap_error {
            entry["reap_error"] = json!(reap_err);
            warnings.push(format!("postgres template for {name}: its warm could not be reaped ({reap_err})"));
        }
    }
    (entry, warnings)
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum WarmJob {
    Probe,
    Helper,
}

/// How the warm's processes were stopped, from the capture.
#[derive(Debug, Clone, PartialEq)]
struct WarmCleanup {
    job: WarmJob,
    cleanup: crate::process::Cleanup,
    reap_error: Option<String>,
}

/// Why [`warm_template`] has no outcome to report.
#[derive(Debug, PartialEq)]
enum Unwarmed {
    /// The helper ended without building the template, and why.
    Failed(String),
    /// The helper was stopped, or its report could not be read: it may have published the
    /// template (a build is published by one rename, which may come just before the stop).
    Unknown(String),
}

type WarmResult<T> = (std::result::Result<T, Unwarmed>, Option<WarmCleanup>);

/// On Linux the kernel's parent-death signal stops the native server, whose
/// --version runs in one process. It does not reach a script's workers. Keep
/// the preset's group cleanup for wrappers and injected code. On macOS the
/// existing session helper can stop the whole group when install dies.
#[cfg(target_os = "linux")]
fn can_probe_directly(spec: &supervisor::ServiceSpec, bin: &Path) -> bool {
    use std::io::Read;
    if ["LD_PRELOAD", "LD_AUDIT"].iter().any(|&k| spec.env.get(k).is_some_and(|v| !v.is_empty())) {
        return false;
    }
    let Ok(Some((mut server, _))) = supervisor::open_regular(&bin.join(Preset::Postgres.server())) else { return false };
    let mut magic = [0; 4];
    server.read_exact(&mut magic).is_ok() && &magic == b"\x7fELF"
}

#[cfg(not(target_os = "linux"))]
fn can_probe_directly(_spec: &supervisor::ServiceSpec, _bin: &Path) -> bool {
    cfg!(target_os = "macos")
}

/// Probe the service's own server before keying, just as the preset does. Only a
/// complete hit can bypass the helper. A miss gives the helper the remaining budget
/// to recheck in its own process, settle, take the lock and build if still needed.
fn warm_template(
    spec: &supervisor::ServiceSpec, templates: &Path, probe_bin: Option<&Path>, pinned: Option<&str>,
) -> WarmResult<crate::pgtemplate::Warmed> {
    let Some((program, args)) = spec.argv.split_first() else { return (Err(Unwarmed::Failed("the service has no command".into())), None) };
    let limit = Instant::now() + WARM_TIMEOUT;
    let deadline = crate::process::deadline().map_or(limit, |at| at.min(limit));
    if let Some(bin) = probe_bin {
        let _deadline = crate::process::deadline_scope(Some(deadline));
        let mut lookup = Timings::new("postgres_template.lookup");
        let (marker, cleanup) = probe_postgres(spec, bin, pinned);
        let marker = match marker {
            Ok(marker) => marker,
            Err(why) => return (Err(why), cleanup),
        };
        let env = spec.env.iter().map(|(k, v)| (k.into(), v.into())).collect();
        let cached = crate::pgtemplate::cached(templates, &marker, &env);
        if let Some(why) = crate::pgtemplate::stopped() {
            return (Err(Unwarmed::Failed(why)), cleanup);
        }
        if let Some(hit) = cached {
            lookup.mark("hit");
            return (Ok(hit), cleanup);
        }
        if cleanup.as_ref().is_some_and(|c| !c.cleanup.confirmed() || c.reap_error.is_some()) {
            return (Err(Unwarmed::Failed("could not confirm cleanup of the Postgres version probe".into())), cleanup);
        }
    }
    let budget = crate::process::bounded(deadline.saturating_duration_since(Instant::now()));
    if budget.as_millis() == 0 || crate::process::cancelled() || crate::process::passed_on().is_some() {
        return (Err(Unwarmed::Failed("stopped before the template helper could start".into())), None);
    }
    let mut helper = spec.command(Path::new(program));
    helper.args(args).arg(format!("{}{},{}", supervisor::WARM_ARG, budget.as_millis(), std::process::id()));
    capture_warm(WarmJob::Helper, &mut helper, budget + WARM_GRACE, warm_outcome)
}

/// Check the same release directory and PATH as `__preset ... bin=<dir>`. A
/// version printed before the probe failed or stalled cannot authorize a hit.
fn probe_postgres(spec: &supervisor::ServiceSpec, bin: &Path, pinned: Option<&str>) -> WarmResult<String> {
    let path = spec.env.get("PATH").map(std::ffi::OsStr::new);
    let binary = match supervisor::from_entry(Preset::Postgres, bin, path) {
        Ok(binary) => binary,
        Err(why) => return (Err(Unwarmed::Failed(warm_stderr(&why))), None),
    };
    if let Some(why) = crate::pgtemplate::stopped() {
        return (Err(Unwarmed::Failed(why)), None);
    }
    let server = supervisor::Server { preset: Preset::Postgres, binary };
    let mut probe = spec.command(&server.binary);
    capture_warm(WarmJob::Probe, probe.args(server.version_args()), WARM_TIMEOUT, |ran| {
        let failed = |why: String| {
            let said = warm_stderr(&ran.stderr);
            let how = format!("the Postgres version probe {why}");
            Unwarmed::Failed(if said.is_empty() { how } else { format!("{how}: {said}") })
        };
        if ran.timed_out || crate::pgtemplate::stopped().is_some() || crate::process::passed_on().is_some() {
            return Err(failed("was stopped by the deadline or a cancellation".into()));
        }
        match (ran.exit_code, ran.signal) {
            (Some(0), _) if ran.stdout_truncated || ran.stderr_truncated => Err(failed(format!("wrote more than {WARM_OUTPUT} bytes"))),
            (Some(0), _) => supervisor::marker_from_output(&server, pinned, &format!("{}{}", ran.stdout, ran.stderr)).map_err(|e| Unwarmed::Failed(warm_stderr(&e))),
            (Some(code), _) => Err(failed(format!("exited with status {code}"))),
            (None, Some(signal)) => Err(failed(format!("ended by signal {signal}"))),
            (None, None) => Err(failed("returned no exit status".into())),
        }
    })
}

/// A signal is passed on to the command, as to a setup. Sweep its session however it
/// ends, including a probe or initdb in a process group of its own.
fn capture_warm<T>(
    job: WarmJob, command: &mut Command, timeout: Duration, read: impl FnOnce(&crate::process::Captured) -> std::result::Result<T, Unwarmed>,
) -> WarmResult<T> {
    let capture = match job {
        WarmJob::Probe => crate::process::capture_probe,
        WarmJob::Helper => crate::process::capture_swept,
    };
    match capture(command, timeout, WARM_OUTPUT) {
        Ok(ran) => (read(&ran), Some(WarmCleanup { job, cleanup: ran.cleanup, reap_error: ran.reap_error })),
        Err(e) => {
            // It ran, and its wait failed: what its teardown confirmed, as for a setup.
            let cleanup = crate::process::wait_error_detail(&e).map(|d| WarmCleanup { job, cleanup: d.cleanup.clone().unwrap_or_default(), reap_error: d.reap_error.clone() });
            let outcome = match (job, &cleanup) {
                (_, None) => Unwarmed::Failed(format!("cannot run {}: {e}", command.get_program().to_string_lossy())),
                (WarmJob::Helper, _) => Unwarmed::Unknown(format!("waiting for it failed: {e}")),
                (WarmJob::Probe, _) => Unwarmed::Failed(format!("waiting for the version probe failed: {e}")),
            };
            (Err(outcome), cleanup)
        }
    }
}

fn warm_stderr(text: &str) -> String {
    let mut start = text.trim_end().len().saturating_sub(WARM_STDERR);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    text.trim_end()[start..].trim_start().escape_debug().collect()
}

/// What the helper's run says: its report, or why there is none, with the end of its standard
/// error (at most [`WARM_STDERR`] bytes, escaped).
fn warm_outcome(ran: &crate::process::Captured) -> std::result::Result<crate::pgtemplate::Warmed, Unwarmed> {
    let said = warm_stderr(&ran.stderr);
    let with = |how: String| if said.is_empty() { how } else { format!("{how}: {said}") };
    if ran.timed_out {
        return Err(Unwarmed::Unknown(with("stopped by install's deadline or a cancellation before it reported".into())));
    }
    match (ran.exit_code, ran.signal) {
        (Some(0), _) if ran.stdout_truncated => Err(Unwarmed::Unknown(with(format!("its report was longer than {WARM_OUTPUT} bytes")))),
        (Some(0), _) => {
            let line = ran.stdout.lines().rfind(|l| !l.trim().is_empty()).unwrap_or_default();
            serde_json::from_str(line).map_err(|e| Unwarmed::Unknown(with(format!("its report could not be read ({e})"))))
        }
        (Some(code), _) => Err(Unwarmed::Failed(with(format!("exit status {code}")))),
        // Killed by someone else: its build may have been renamed into place first.
        (None, Some(signal)) => Err(Unwarmed::Unknown(with(format!("ended by signal {signal}")))),
        (None, None) => Err(Unwarmed::Unknown(with("no exit status".into()))),
    }
}

#[derive(Debug, Serialize)]
pub struct LogsReport {
    pub service: String,
    /// The last lines the supervisor kept for this service, oldest first.
    pub lines: Vec<String>,
    /// The supervisor returned more than stack's capture limit; `lines` holds the tail.
    pub truncated: bool,
    /// When stack last started the service's current process, if recorded. Lines before it
    /// came from an earlier process.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<u64>,
    /// Only lines since `started_at` were requested.
    pub since_start: bool,
    /// Where this read got to in the service's log: passed back as `cursor`, the next read
    /// returns only what was written since (see [`crate::logs::Cursor`]). Absent for output an
    /// older Stack's provider kept.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    /// When the supervisor read each line (Unix ms; 0 for a line it did not stamp), on reads
    /// given a cursor.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamps: Option<Vec<u64>>,
    /// Output a read from a cursor could not return.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gap: Option<supervisor::Gap>,
    /// A read from a cursor stopped at its limit: read again from `cursor` for the rest.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub more: bool,
    /// Each line's stamp, and the position in the log after the last line, for the caller.
    #[serde(skip)]
    pub stamps: Vec<u64>,
    #[serde(skip)]
    pub pos: Option<supervisor::LogPos>,
}

/// Every service the project defines, in order.
pub fn service_names(ctx: &Ctx) -> Result<Vec<String>> {
    Ok(ctx.compile_locked(false)?.stack.services.keys().cloned().collect())
}

/// The last `tail` lines of a service's output, as the supervisor stored them. Bounded in
/// time and size; never follows. With `since_start`, only output from the current process's
/// recorded start on, at the precision of the supervisor's timestamps; with `since` (Unix
/// seconds), only output written at or after it.
pub fn logs_since(ctx: &Ctx, service: &str, tail: usize, since_start: bool, since: Option<u64>) -> Result<LogsReport> {
    logs_since_with_project(ctx, service, tail, since_start, since).map(|(logs, _)| logs)
}

/// The same read with its compiled project, so a follower can finish validating a
/// selection without another compile or log read if the reader goes away.
pub(crate) fn logs_since_with_project(ctx: &Ctx, service: &str, tail: usize, since_start: bool, since: Option<u64>) -> Result<(LogsReport, Report)> {
    let (session, started_ms) = {
        let _guard = project_lock(&ctx.state, &ctx.root)?;
        let session = load(ctx)?;
        let started_ms = session.as_ref().and_then(|s| s.services.get(service)).and_then(|r| r.started_at_ms);
        (session, started_ms)
    };
    // A session under the retired supervisor is refused first, before the lock is read.
    if let Some(session) = session.as_ref().filter(|s| legacy_provider(Some(s)).is_some()) {
        return Err(retired_supervisor(ctx, session));
    }
    let report = ctx.compile_locked(false)?;
    check_service(&report, service)?;
    let started_at = started_ms.map(|ms| ms / 1000);
    let dir = supervisor_dir(ctx);
    if session.is_none() && !supervisor::log_path(&dir, service).exists() {
        return Err(StackError::new("logs_failed", format!("no launch record for {service} in this checkout"))
            .hint("run `stack up` first"));
    }
    if since_start && started_ms.is_none() {
        return Err(StackError::new("logs_failed", format!("no recorded start time for {service}"))
            .hint("sessions started before stack 0.1.18 lack one; `stack restart` records it"));
    }
    // Stack's supervisor stamps each line in milliseconds: since the start is exact.
    let since_ms = match (since_start, started_ms) {
        (true, Some(at)) => Some(since.map_or(at, |s| (s * 1000).max(at))),
        _ => since.map(|s| s * 1000),
    };
    let (records, truncated, pos) = supervisor::tail(&dir, service, tail, since_ms).map_err(|e| StackError::new("logs_failed", format!("cannot read {service}'s output: {e}")))?;
    let (stamps, lines): (Vec<u64>, Vec<String>) = records.into_iter().map(|r| (r.at_ms, r.line)).unzip();
    let skip = lines.len().saturating_sub(tail);
    let logs = LogsReport {
        service: service.to_string(),
        lines: lines[skip..].to_vec(),
        truncated,
        started_at,
        since_start,
        cursor: None,
        timestamps: None,
        gap: None,
        more: false,
        stamps: stamps[skip..].to_vec(),
        pos,
    };
    Ok((logs, report))
}

pub(crate) fn check_service(report: &Report, name: &str) -> Result<()> {
    if report.stack.services.contains_key(name) {
        Ok(())
    } else {
        Err(unknown_service(report, name))
    }
}

/// When Stack last started `service`'s current process (Unix ms), if recorded.
pub fn started_ms(ctx: &Ctx, service: &str) -> Result<Option<u64>> {
    let _guard = project_lock(&ctx.state, &ctx.root)?;
    Ok(load(ctx)?.as_ref().and_then(|s| s.services.get(service)).and_then(|r| r.started_at_ms))
}

/// `unknown_service`, naming the services the project does define.
fn unknown_service(report: &Report, name: &str) -> StackError {
    let known: Vec<&str> = report.stack.services.keys().map(String::as_str).collect();
    let listed = name.contains(',') && name.split(',').all(|n| known.contains(&n.trim()));
    StackError::new("unknown_service", format!("no service named '{name}'")).hint(if known.is_empty() {
        "this project defines no services".to_string()
    } else if listed {
        // `--require postgres,redis`: one name per flag.
        let flags: Vec<String> = name.split(',').map(|n| format!("--require {}", n.trim())).collect();
        format!("name one service per flag: {} (services: {})", flags.join(" "), known.join(", "))
    } else {
        format!("services: {}", known.join(", "))
    })
}

/// Device and inode of a directory, identifying it beyond its path.
pub fn dir_id(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    fs::metadata(path).ok().map(|m| (m.dev(), m.ino()))
}

pub(crate) fn dir_created(path: &Path) -> Option<std::time::SystemTime> {
    fs::metadata(path).ok()?.created().ok()
}

/// Whether the directory at `path` is not shown to be the one `session` recorded, so `up` there
/// must not adopt (or stop) its services: another inode, or (once recorded) another birth time
/// or none. A device number alone is not compared: a reboot can renumber a filesystem
/// (removable and network volumes, btrfs subvolumes), and the same inode with the same birth
/// time is the same directory. Under another device, though, only a birth time recorded and
/// matching shows that: every volume's root has the same few inodes, so the same inode alone
/// may be another volume mounted where the checkout was. (Whether the old checkout is gone is
/// [`checkout_state`]'s to say.)
fn project_replaced(session: &Session, path: &Path) -> bool {
    if let (Some((dev, recorded)), Some((now_dev, current))) = (session.project_dir_id, dir_id(path)) {
        if recorded != current || (dev != now_dev && session.project_dir_created.is_none()) {
            return true;
        }
    }
    // Once recorded, losing the birth time also prevents adoption of the old session.
    session.project_dir_created.is_some_and(|recorded| Some(recorded) != dir_created(path))
}

fn new_session_id(ctx: &Ctx) -> String {
    sha256_hex(format!("{}{:?}{}", ctx.root.display(), Instant::now(), std::process::id()).as_bytes())[..12]
        .to_string()
}

/// Every service is the same process the previous record verified.
fn checks_match(previous: &Session, checks: &[Check]) -> bool {
    previous.services.len() == checks.len()
        && checks.iter().all(|c| {
            previous
                .services
                .get(&c.service)
                .is_some_and(|r| r.pid == c.pid && Some(r.port) == c.port)
        })
}

/// The session record of a verified check.
fn record_of(check: &Check, started_at_ms: Option<u64>) -> ServiceRecord {
    ServiceRecord {
        uds: check.uds,
        port: check.port.unwrap_or_default(),
        pid: check.pid,
        data_dir: check.data_dir.clone(),
        identity: check.identity.unwrap_or(Identity::Liveness),
        verified_at: check.checked_at,
        started_at_ms,
        provider_id: check.provider_id.clone(),
    }
}

#[derive(Debug, Serialize)]
pub struct DownReport {
    pub stopped: Vec<Value>,
    pub confirmed: bool,
    /// Reserved ports a program stack does not own is listening on. Not a failure of `down`:
    /// nothing stack started is behind them, and `up` refuses to start over them.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub conflicts: Vec<PortConflict>,
    /// What happened to the supervisor that ran this checkout's services: `{stopped, state_dir}`
    /// (Stack's own exits with the last of its services). Absent for a checkout without
    /// services.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supervisor: Option<Value>,
    /// What `down --purge` removed and released (see [`purge_locked`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub purge: Option<PurgeReport>,
    /// Session records that could not be read, removed once what the supervisor recorded was
    /// confirmed stopped (see [`session_record`]).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub removed_unreadable: Vec<PathBuf>,
    /// For an unreadable record cleared with no supervisor record: what was checked, and what
    /// could not be (see [`TOOLS_ONLY_CHECKED`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recovery_checked: Option<String>,
    /// Unrecorded command registry entries `--forget-unrecorded` removed.
    #[serde(skip_serializing_if = "is_zero")]
    pub forgotten_unrecorded: usize,
    /// What did not keep `down` from confirming but needs attention (a marker of an earlier
    /// unconfirmed `down` that could not be removed).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

/// What `down --purge` did with this checkout's recorded data, ports and identity tokens.
#[derive(Debug, Serialize)]
pub struct PurgeReport {
    /// Each data directory `up` recorded for this checkout, and what became of it.
    pub data: Vec<PurgedData>,
    /// Every recorded data directory was removed, or found no longer to be this checkout's.
    /// When false, `data` says what was kept and why.
    pub complete: bool,
    pub released_ports: Vec<Value>,
    pub released_identities: usize,
}

#[derive(Debug, Serialize)]
pub struct PurgedData {
    pub service: String,
    pub dir: PathBuf,
    pub outcome: String,
    /// Kept because Stack could not confirm it is safe to remove; `outcome` says why.
    pub kept: bool,
}

/// A port reserved for one of this checkout's services that a foreign program holds.
#[derive(Debug, Clone, Serialize)]
pub struct PortConflict {
    /// The reservation key: the service name or `<service>.<role>` for a preset's further port.
    pub service: String,
    pub port: u16,
    /// The project pinned this port in `[override.services]`; stack cannot move it.
    pub pinned: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub holder: Option<ports::Holder>,
}

/// Stop this checkout's services and wait for the supervisor to exit.
/// With `purge`, once every service is confirmed stopped, also remove the data
/// directories `up` recorded for this checkout and release its ports and identity tokens (see
/// [`purge_locked`]), under the same project lock.
pub fn down_purging(ctx: &Ctx, stop_supervisor: bool, purge: bool) -> Result<DownReport> {
    down_forgetting(ctx, stop_supervisor, purge, false)
}

/// [`down_purging`]; with `forget_unrecorded`, first remove the checkout's command registry
/// entries whose process was never recorded and whose Stack process is gone (see
/// `crate::commands`), which otherwise keep every `down` unconfirmed. Nothing else in the
/// registry is touched.
///
/// A `down` that ends without confirming (for any reason, once it holds the lock) leaves a
/// marker for the checkout (see [`unconfirmed_marker`]), which only `status` reads: without a
/// session it keeps the checkout started until a `down` confirms, which removes it.
pub fn down_forgetting(ctx: &Ctx, stop_supervisor: bool, purge: bool, forget_unrecorded: bool) -> Result<DownReport> {
    down_inner(ctx, stop_supervisor, purge, forget_unrecorded, None, None)
}

/// Like [`down_purging`], but re-verifies under the project lock that the checkout's current
/// session (or unconfirmed-down marker) still matches `required_labels` and `expected_session_id`
/// before stopping or purging anything, preventing a concurrent `up --label` from being stopped
/// under a stale fleet selection.
pub(crate) fn down_matching(
    ctx: &Ctx,
    stop_supervisor: bool,
    purge: bool,
    required_labels: &crate::labels::Labels,
    expected_session_id: Option<&str>,
) -> Result<DownReport> {
    down_inner(ctx, stop_supervisor, purge, false, Some(required_labels), expected_session_id)
}

fn down_inner(
    ctx: &Ctx,
    _stop_supervisor: bool,
    purge: bool,
    forget_unrecorded: bool,
    required_labels: Option<&crate::labels::Labels>,
    expected_session_id: Option<&str>,
) -> Result<DownReport> {
    crate::snapshot::prepared::require_idle(ctx)?;
    let _guard = project_lock(&ctx.state, &ctx.root)?;
    crate::snapshot::prepared::require_idle(ctx)?;
    let existing = load(ctx).ok().flatten();
    let existing_labels = existing
        .as_ref()
        .map(|s| s.labels.clone())
        .or_else(|| unconfirmed_labels(&ctx.state, &ctx.root))
        .unwrap_or_default();
    if let Some(expected) = expected_session_id {
        if let Some(current) = existing.as_ref() {
            if current.id != expected {
                return Err(StackError::new(
                    "session_conflict",
                    format!("checkout session changed from {expected} to {} while waiting to stop", current.id),
                )
                .hint("re-run the fleet `stack down` command so selection reflects the current session"));
            }
        }
    }
    if let Some(required) = required_labels.filter(|l| !l.is_empty()) {
        if !crate::labels::matches(&existing_labels, required) {
            return Err(StackError::new(
                "session_conflict",
                "checkout labels changed while waiting to stop; refusing to stop a non-matching session",
            )
            .hint("re-run `stack down` with the labels you want to stop"));
        }
    }
    let result = (|| {
        let forgotten = if forget_unrecorded { commands::forget_unrecorded(&ctx.state, &ctx.root)? } else { 0 };
        let mut report = down_unforgetting(ctx, purge)?;
        report.forgotten_unrecorded = forgotten;
        Ok(report)
    })();
    match result {
        Ok(mut report) => {
            // The stop is confirmed (and any purge done) whatever becomes of the marker.
            if let Err(e) = clear_unconfirmed(ctx) {
                let path = unconfirmed_marker(ctx).map_or_else(String::new, |p| format!(" {}", p.display()));
                report.warnings.push(format!(
                    "the marker of an earlier unconfirmed `stack down`{path} could not be removed ({}); `stack status` keeps reporting that `down` as unconfirmed until it is: delete it",
                    e.message
                ));
            }
            Ok(report)
        }
        Err(mut e) => {
            if let Err(why) = mark_unconfirmed(ctx, &e, existing_labels) {
                e.message.push_str(&format!("; this unconfirmed `stack down` could not be recorded, so `stack status` may not show it ({})", why.message));
                e.details.push(json!({ "kind": "marker", "error": why.message }));
            }
            Err(e)
        }
    }
}

/// Where a `down` that did not confirm leaves its marker for the checkout at `ctx.root` (keyed
/// by the directory's identity, as the command registry is), when that identity can be computed.
fn unconfirmed_marker(ctx: &Ctx) -> Option<PathBuf> {
    unconfirmed_marker_at(&ctx.state, &ctx.root)
}

fn unconfirmed_marker_at(state: &Path, root: &Path) -> Option<PathBuf> {
    crate::checkout::identity(root).map(|id| state.join("unconfirmed").join(format!("{id}.json")))
}

/// The marker a `down` that did not confirm leaves: when, its error, and the labels the session
/// carried before services were stopped so a label-filtered retry still finds it.
#[derive(Debug, Serialize, Deserialize)]
struct UnconfirmedDown {
    at_ms: u64,
    code: String,
    message: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    labels: crate::labels::Labels,
}

fn mark_unconfirmed(ctx: &Ctx, e: &StackError, labels: crate::labels::Labels) -> Result<()> {
    let path = unconfirmed_marker(ctx).ok_or_else(|| StackError::new("state_invalid", "this directory's identity cannot be computed"))?;
    write_json(&path, &UnconfirmedDown { at_ms: now_ms(), code: e.code.to_string(), message: e.message.clone(), labels })
}

/// Labels persisted by an unconfirmed `stack down` for `root`, if a marker exists.
pub(crate) fn unconfirmed_labels(state: &Path, root: &Path) -> Option<crate::labels::Labels> {
    let path = unconfirmed_marker_at(state, root)?;
    let bytes = fs::read(path).ok()?;
    let m: UnconfirmedDown = serde_json::from_slice(&bytes).ok()?;
    Some(m.labels)
}

fn clear_unconfirmed(ctx: &Ctx) -> Result<()> {
    match unconfirmed_marker(ctx) {
        Some(path) => remove_if_exists(&path),
        None => Ok(()),
    }
}

/// What `status` says of the marker a `down` that did not confirm left, if there is one (or one
/// that cannot be read).
fn unconfirmed_down(ctx: &Ctx) -> Option<String> {
    let path = unconfirmed_marker(ctx)?;
    let unknown = |why: String| format!("cannot tell whether the last `stack down` here was confirmed ({}: {why}); run `stack down` again", path.display());
    match fs::read(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => Some(unknown(e.to_string())),
        Ok(bytes) => Some(match serde_json::from_slice::<UnconfirmedDown>(&bytes) {
            Ok(m) => format!(
                "the last `stack down` here ({}s ago) was not confirmed ({}: {}); what it reported may still run: run `stack down` again",
                now_ms().saturating_sub(m.at_ms) / 1000,
                m.code,
                m.message
            ),
            Err(e) => unknown(e.to_string()),
        }),
    }
}

/// [`down_forgetting`] under the project lock, without forgetting anything.
fn down_unforgetting(ctx: &Ctx, purge: bool) -> Result<DownReport> {
    // Both copies are read once, under the lock: what decides that one is unreadable is also
    // what any removal is compared with.
    let copies = [RecordCopy::capture(&ctx.index_file()), RecordCopy::capture(&ctx.session_file())];
    if copies.iter().any(RecordCopy::unreadable) {
        return recover_unreadable(ctx, &copies, purge);
    }
    let session = load(ctx)?;
    // As in `down_locked`: a checkout with neither owns no services, and has no supervisor.
    let owns_services = !ports::lookup(&ctx.state, &ctx.root)?.is_empty() || session.as_ref().is_some_and(|s| !s.services.is_empty());
    let recorded = session.as_ref().and_then(|s| s.provider.clone());
    // Stack processes an older Stack recorded as running commands, known from the session only.
    let executing: Vec<u32> = session.as_ref().map(|s| s.active_executions.values().copied().collect()).unwrap_or_default();
    // One decision per process on what is a command, for stopping and for reporting alike.
    let exempt = commands::Exempt::load(&ctx.state, Some(&ctx.root));
    let mut report = down_stopping(ctx, session, None, &exempt)?;
    // Not confirmed while a command Stack started for this checkout still runs, or that cannot
    // be known (and nothing purged): the services are stopped all the same.
    let running = commands::after_down(&ctx.state, &ctx.root, &executing, &exempt);
    if purge && matches!(&running, Ok(r) if r.is_empty()) {
        report.purge = Some(purge_locked(ctx)?);
    }
    // Stack's own supervisor exits with the last of its services.
    if owns_services || recorded.is_some() {
        report.supervisor = Some(json!({ "stopped": true, "state_dir": supervisor_dir(ctx) }));
    }
    commands::confirm(report.stopped.len(), running)?;
    Ok(report)
}

/// Stop this checkout's services: everything Stack's supervisor runs for it (and the
/// supervisor). A session an older Stack started under its retired supervisor is refused (see
/// [`retired_supervisor`]).
fn down_locked(ctx: &Ctx) -> Result<DownReport> {
    let session = load(ctx)?;
    down_stopping(ctx, session, None, &commands::Exempt::load(&ctx.state, Some(&ctx.root)))
}

/// What `down` recovering an unreadable record (see [`recover_unreadable`]) works from.
struct RecordRecovery<'a> {
    /// Both session records as read once under the lock.
    copies: &'a [RecordCopy; 2],
    /// The services the supervisor's spec asked to run, which its state must account for.
    asked: Vec<String>,
}

/// [`down_locked`] for `session` (what this checkout recorded, if anything). With `recovery`,
/// the supervisor stops only on the evidence of its own record (see
/// [`supervisor::shutdown_accounted`]), and each session record is removed only while it is
/// still what was read.
///
/// `exempt` says what is a command, never to be signalled (see [`commands::Exempt`]); when this
/// checkout's command registry cannot be read, nothing but the services' recorded processes and
/// groups is stopped.
fn down_stopping(ctx: &Ctx, session: Option<Session>, recovery: Option<&RecordRecovery>, exempt: &commands::Exempt) -> Result<DownReport> {
    let reservations: Vec<_> = ports::all(&ctx.state)?.into_iter().filter(|r| r.project == ctx.root).collect();
    // Services always hold a port reservation from compile, and a launch record names any
    // process stack started. With neither, stack owns nothing and the supervisor has nothing to
    // report.
    let owns_services = !reservations.is_empty() || session.as_ref().is_some_and(|s| !s.services.is_empty());
    if let Some(session) = session.as_ref().filter(|s| legacy_provider(Some(s)).is_some()) {
        return Err(retired_supervisor(ctx, session));
    }
    let dir = supervisor_dir(ctx);
    let before = if owns_services { supervisor::daemons(&dir, &[]) } else { Vec::new() };
    let mut pids: Vec<(String, u32)> = before
        .iter()
        .filter_map(|d| d.pid.map(|p| (d.name.clone(), p)))
        .collect();
    if let Some(session) = &session {
        pids.extend(
            session
                .services
                .iter()
                .filter_map(|(name, s)| s.pid.map(|p| (name.clone(), p))),
        );
    }
    pids.sort_unstable();
    pids.dedup();

    // These numbers identify Unix sockets, even when a different program
    // happens to own the corresponding TCP port. Prefer launch state over
    // the manifest, which may have changed or disappeared since startup.
    let spec = if session.is_none() && owns_services { supervisor::read_spec(&dir)? } else { None };
    let unix = |name: &str| {
        if let Some(record) = session.as_ref().and_then(|s| s.services.get(name)) {
            return record.uds;
        }
        if let Some(s) = spec.as_ref().and_then(|s| s.services.get(name)) {
            return s.managed.is_some_and(|m| m.mode == crate::manifest::LocalEndpoints::Uds);
        }
        reservations.iter().any(|r| r.service == name && r.uds)
    };
    let reserved: IndexMap<_, _> = reservations.iter().filter(|r| !unix(&r.service)).map(|r| (r.service.clone(), r.port)).collect();
    let before: Vec<_> = before.into_iter().filter(|d| !unix(&d.name)).collect();
    let mut ports = owned_ports(session.as_ref(), &before);
    ports.sort_unstable();
    ports.dedup();
    ports.retain(|p| *p != 0);

    // Everything Stack's supervisor runs for this checkout, and the supervisor; nothing when it
    // never ran here.
    match recovery {
        Some(recovery) => {
            let token = crate::checkout::token(&ctx.root)
                .ok_or_else(|| StackError::new("state_invalid", "this directory's checkout token cannot be computed; every record was kept"))?;
            supervisor::shutdown_accounted(&dir, &supervisor::Expected { project: &ctx.root, token: &token, asked: &recovery.asked })?
        }
        None => supervisor::shutdown(&dir)?,
    }
    crate::snapshot::prepared::Pending::clear_stopped(ctx)?;

    // A port still open once every recorded process is gone is held by something else: when
    // that is this checkout's own service process (see `Stray`), it is stopped here, before
    // anything is confirmed.
    let mut candidates: IndexMap<String, u16> = reserved.clone();
    for port in &ports {
        if !candidates.values().any(|p| p == port) {
            candidates.insert(format!("port {port}"), *port);
        }
    }
    let mut strays: Vec<Stray> = Vec::new();
    let mut others: Vec<crate::procinfo::Process> = Vec::new();
    let mut looked = false;
    let token = crate::checkout::token(&ctx.root);
    // A command carrying the token (a service ran `stack exec`) is never stopped here: `down`
    // reports it as a running command instead (see `crate::commands`).
    // A process whose environment cannot be read is not seen: on macOS, a descendant that left
    // its service's process group and runs one of the system's own binaries is missed (see
    // `token_carriers`, which shares the limit).
    let carriers = || {
        if exempt.blind.is_some() {
            return Vec::new();
        }
        let found = token.as_deref().map(|t| crate::procinfo::carrying(crate::checkout::TOKEN_VAR, t)).unwrap_or_default();
        found.into_iter().filter(|p| !exempt.covers(p)).collect::<Vec<_>>()
    };
    let deadline = Instant::now() + crate::process::bounded(STOP_TIMEOUT);
    let leftovers = loop {
        let pids_alive = pids.iter().any(|(_, pid)| pid_alive(*pid));
        if !pids_alive && !looked && exempt.blind.is_none() {
            looked = true;
            strays = self::strays(&ctx.root, &candidates, exempt);
            // With every recorded process gone, anything else still carrying this checkout's
            // token is a service process left behind too, listening or not.
            others = carriers()
                .into_iter()
                .filter(|p| !strays.iter().any(|s| s.chain.iter().chain(&s.members).any(|q| q.same(p))))
                .collect();
            // A group not signalled as one (it holds a command) is looked at again while its
            // members are stopped one by one: a worker a member started since is stopped too,
            // only while it is still in the group, and only while a process identified in that
            // group still holds its number (see `stopping::group_members`).
            let mixed: Vec<(u32, std::cell::RefCell<Vec<crate::procinfo::Process>>)> = strays
                .iter()
                .filter(|s| s.group.is_none())
                .filter_map(|s| {
                    let top = s.chain.last()?;
                    if top.group != top.pid {
                        return None;
                    }
                    // Every process in the group now, commands included, is identified in it
                    // while its leader is seen leading it before and after the look.
                    let leads = || top.current().is_some_and(|now| now.group == top.group);
                    let mut identified: Vec<crate::procinfo::Process> = s.chain.iter().chain(&s.members).filter(|p| p.group == top.group).cloned().collect();
                    if leads() {
                        let members = crate::procinfo::in_group(top.group);
                        if leads() {
                            identified.extend(members.into_iter().filter(|p| !identified.iter().any(|q| q.same(p))).collect::<Vec<_>>());
                        }
                    }
                    Some((top.group, std::cell::RefCell::new(identified)))
                })
                .collect();
            let rescan = || {
                let mut found = crate::stopping::independent(carriers());
                for (p, known) in crate::stopping::group_members(&mixed, &crate::procinfo::in_group, &|p: &crate::procinfo::Process| p.current(), &|p| exempt.covers(p)) {
                    if !found.iter().any(|(q, _)| q.same(&p)) {
                        found.push((p, known));
                    }
                }
                found
            };
            let survivors = stop_strays(&strays, &others, Some(&rescan));
            if !survivors.is_empty() {
                return Err(crate::stopping::unconfirmed(survivors));
            }
        }
        let alive: Vec<Value> = pids
            .iter()
            .filter(|(_, pid)| pid_alive(*pid))
            .map(|(name, pid)| json!({ "service": name, "pid": pid }))
            .chain(
                ports
                    .iter()
                    .filter(|p| accepting(**p))
                    .map(|p| json!({ "port": p })),
            )
            .collect();
        if alive.is_empty() || Instant::now() >= deadline {
            break alive;
        }
        sleep(Duration::from_millis(200));
    };
    if !leftovers.is_empty() {
        return Err(StackError::new("stop_unconfirmed", "services did not stop")
            .hint("retry `stack down`; stopping is safe to repeat")
            .details(leftovers));
    }
    // Nothing is confirmed while a process of this checkout's services lives, including one
    // started since the processes above were found.
    let late = carriers();
    if !late.is_empty() {
        let survivors = stop_strays(&[], &late, Some(&|| crate::stopping::independent(carriers())));
        if !survivors.is_empty() {
            return Err(StackError::new("stop_unconfirmed", "a service process the supervisor no longer tracks did not stop")
                .hint("retry `stack down`; stopping is safe to repeat")
                .details(survivors));
        }
        others.extend(late);
    }

    match recovery {
        Some(recovery) => remove_unchanged(recovery.copies)?,
        None => {
            remove_if_exists(&ctx.session_file())?;
            remove_if_exists(&ctx.index_file())?;
        }
    }
    forget_project_completions(&ctx.state, &ctx.root);
    // Everything stack owned is gone, so whatever still answers on a reserved port is foreign.
    let pinned = pinned_ports(ctx);
    let conflicts = reserved
        .iter()
        .filter(|(_, port)| accepting(**port))
        .map(|(service, port)| conflict(service, *port, pinned.contains(service)))
        .collect();
    Ok(DownReport {
        stopped: pids
            .iter()
            .map(|(name, pid)| json!({ "service": name, "pid": pid }))
            .chain(strays.iter().map(Stray::json))
            .chain(strays.iter().flat_map(|s| &s.members).chain(&others).map(|p| json!({ "pid": p.pid, "unrecorded": true })))
            .collect(),
        confirmed: true,
        conflicts,
        supervisor: None,
        purge: None,
        removed_unreadable: Vec::new(),
        recovery_checked: None,
        forgotten_unrecorded: 0,
        warnings: Vec::new(),
    })
}

/// Ports stack owns, and must therefore see closed: where a running or starting supervisor
/// daemon listens, and the recorded port of a process stack started that is still alive,
/// including an older generation's. A daemon whose configured port differs from its recorded
/// one keeps its recorded port (else the configured one): waiting on a port stack may own is a
/// refusal to confirm, never a stop of something foreign. A reserved port nobody stack knows
/// about listens on is a foreign program's, and stack must not try to end it, so it is reported
/// as a conflict instead of being waited for.
fn owned_ports(session: Option<&Session>, statuses: &[DaemonStatus]) -> Vec<u16> {
    let mut ports = Vec::new();
    for d in statuses {
        if !supervised(d) || session.and_then(|s| s.services.get(&d.name)).is_some_and(|r| r.uds) {
            continue;
        }
        let recorded = session.and_then(|s| s.services.get(&d.name)).map(|r| r.port).filter(|p| *p != 0);
        ports.extend(recorded.or(d.port));
    }
    if let Some(session) = session {
        ports.extend(session.services.values().filter(|s| !s.uds && s.pid.is_some_and(pid_alive)).map(|s| s.port));
    }
    ports
}

fn supervised(d: &DaemonStatus) -> bool {
    matches!(d.status.as_str(), "running" | "starting") || d.pid.is_some_and(pid_alive)
}

fn conflict(service: &str, port: u16, pinned: bool) -> PortConflict {
    PortConflict { service: service.to_string(), port, pinned, holder: ports::holder(port) }
}

/// Services whose port the project pinned, read without resolving anything. Unreadable
/// configuration means no pins: the hint then names `--reassign-ports`, which such a project
/// would reject anyway.
fn pinned_ports(ctx: &Ctx) -> Vec<String> {
    ctx.compile_locked(false)
        .map(|r| r.stack.services.iter().filter(|(_, e)| e.value.fixed_port().is_some()).map(|(n, _)| n.clone()).collect())
        .unwrap_or_default()
}

/// Reserved ports with listeners outside the supervisor. `up` checks these after
/// `stop_previous`, before recording a launch or starting any service.
fn port_conflicts(report: &Report, statuses: &[DaemonStatus]) -> Vec<PortConflict> {
    report.ports.keys().flat_map(|name| service_port_conflicts(report, statuses, name)).collect()
}

/// The supervisor tracks the service by its primary port. A kept daemon also owns
/// its preset's listeners. Otherwise each reservation can conflict independently,
/// and only the primary can be pinned.
fn service_port_conflicts(report: &Report, statuses: &[DaemonStatus], name: &str) -> Vec<PortConflict> {
    let mut conflicts = Vec::new();
    let Some(&port) = report.ports.get(name) else { return conflicts };
    if statuses.iter().any(|d| d.name == name && d.port == Some(port) && supervised(d)) {
        return conflicts;
    }
    let service = &report.stack.services[name].value;
    if report.security.uds(service) {
        return conflicts;
    }
    if accepting(port) {
        conflicts.push(conflict(name, port, service.fixed_port().is_some()));
    }
    if let Some(preset) = service.preset.as_deref().and_then(Preset::find) {
        for (role, _) in preset.roles() {
            let key = format!("{name}.{role}");
            let Some(&port) = report.secondary_ports.get(&key) else { continue };
            if accepting(port) {
                conflicts.push(conflict(&key, port, false));
            }
        }
    }
    conflicts
}

/// What listens on the port reserved for `service` when it is neither a daemon of that service
/// the supervisor has (as in [`port_conflicts`]) nor a process of this checkout that nothing
/// recorded (see [`stray`]), which `up` stops itself: the program `up` would refuse to start
/// beside.
fn foreign_listener(ctx: &Ctx, report: &Report, statuses: &[DaemonStatus], service: &str) -> Option<PortConflict> {
    service_port_conflicts(report, statuses, service).into_iter().find(|c| {
        crate::checkout::token(&ctx.root).is_none_or(|token| {
            let exempt = commands::Exempt::load(&ctx.state, Some(&ctx.root));
            stray(&c.service, c.port, &token, &exempt).is_none()
        })
    })
}

/// `port_conflict`: which service, which port, who holds it, and what frees this checkout.
fn port_conflict_error(conflicts: Vec<PortConflict>) -> StackError {
    let names: Vec<String> = conflicts
        .iter()
        .map(|c| match &c.holder {
            Some(h) => format!("{} (port {}, held by pid {} `{}`)", c.service, c.port, h.pid, h.command),
            None => format!("{} (port {})", c.service, c.port),
        })
        .collect();
    let pinned: Vec<_> = conflicts.iter().filter(|c| c.pinned).collect();
    let mut hints = Vec::new();
    if pinned.is_empty() {
        hints.push("run `stack up --reassign-ports` to move only the conflicting ports and carry on (or `stack compile --reassign-ports` to replace all unpinned ports, then `stack up`)".to_string());
    }
    for c in pinned {
        hints.push(format!(
            "service '{}' pins port {} in [override.services]; change or remove the pin, or free the port",
            c.service, c.port
        ));
    }
    StackError::new(
        "port_conflict",
        format!("another program is listening on this checkout's port for {}", names.join(", ")),
    )
    .hint(hints.join("; "))
    .details(conflicts.iter().map(|c| serde_json::to_value(c).expect("conflict serializes")).collect())
}

use crate::stopping::{accepting, Stray};

/// This checkout's service listening on `port` though nothing recorded it, if that can be
/// established. Anything else, including a listener whose environment cannot be read, is not.
/// Each process is observed before and after its environment is read, so the token is never
/// credited to a process that replaced it under the same PID.
///
/// A command (see [`commands::Exempt`]) is never part of a stray, whatever its environment
/// holds: a listener that is one is no stray, and an ancestor that is one ends the chain. A
/// group with any member that is one (whatever that member carries) is not signalled as a
/// group: every other member is signalled one by one, while still in the group, and any that
/// survives makes the stop unconfirmed.
fn stray(service: &str, port: u16, token: &str, exempt: &commands::Exempt) -> Option<Stray> {
    use crate::procinfo::{environ_has, process};
    let owned = |pid: u32| {
        let before = process(pid)?;
        let carries = environ_has(pid, crate::checkout::TOKEN_VAR, token) == Some(true);
        (carries && before.current().is_some() && !exempt.covers(&before)).then_some(before)
    };
    let mut chain = vec![owned(ports::holder(port)?.pid)?];
    while let Some(parent) = Some(chain.last()?.parent).filter(|p| *p > 1).and_then(owned) {
        chain.push(parent);
    }
    let top = chain.last()?;
    let leads = top.group == top.pid;
    // The group is listed only while its leader is seen holding it before and after the look;
    // what the number lists otherwise may be another group's: unproven, never signalled.
    let (in_group, unproven) = match leads.then(|| crate::stopping::bracketed(top, &crate::procinfo::in_group, &|p| p.current())) {
        Some(Ok(members)) => (members, Vec::new()),
        Some(Err(listed)) => (Vec::new(), listed.into_iter().filter(|p| !chain.iter().any(|c| c.same(p)) && !exempt.covers(p)).collect()),
        None => (Vec::new(), Vec::new()),
    };
    let leads = leads && unproven.is_empty() && !in_group.is_empty();
    let mixed = in_group.iter().any(|p| exempt.covers(p));
    let group = (leads && !mixed).then_some(top.group);
    let members = if mixed {
        // Every member but the commands, each signalled while still in the group.
        in_group.into_iter().filter(|p| !chain.iter().any(|c| c.same(p)) && !exempt.covers(p)).collect()
    } else if leads {
        crate::procinfo::carrying(crate::checkout::TOKEN_VAR, token).into_iter().filter(|p| p.group == top.group && !chain.iter().any(|c| c.same(p)) && !exempt.covers(p)).collect()
    } else {
        Vec::new()
    };
    Some(Stray { service: service.to_string(), port: Some(port), chain, group, members, unproven, signal: libc::SIGTERM })
}

/// Strays on `ports` (service, port) of the checkout at `root`.
fn strays(root: &Path, ports: &IndexMap<String, u16>, exempt: &commands::Exempt) -> Vec<Stray> {
    let Some(token) = crate::checkout::token(root) else { return Vec::new() };
    ports.iter().filter(|(_, port)| accepting(**port)).filter_map(|(service, port)| stray(service, *port, &token, exempt)).collect()
}

/// Stop strays and `others` (more processes of this checkout, observed): see
/// [`crate::stopping::stop`], with [`STOP_TIMEOUT`] before the kill.
fn stop_strays(strays: &[Stray], others: &[crate::procinfo::Process], rescan: Option<&dyn Fn() -> Vec<crate::stopping::Found>>) -> Vec<Value> {
    crate::stopping::stop(strays, others, rescan, STOP_TIMEOUT)
}

#[derive(Debug, Serialize)]
pub struct StatusReport {
    pub session: Option<Session>,
    pub checks: Vec<Check>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lease_expired: Option<String>,
    /// The session's lease, structured (kind `none` without a session or lease).
    pub lease: LeaseSummary,
    /// The complete compiled configuration changed since the session started.
    pub stale: bool,
    /// Every service verified and the session is current. `stack status` exits 1 when this is
    /// false and the checkout is `started`.
    pub healthy: bool,
    /// Whether anything of this checkout is started or may still run: a session, a service
    /// process the supervisor runs for it, a command Stack started for it still running, a
    /// command registry that cannot be read, or anything in `found`. False only when all of
    /// that was looked for and none is there (a checkout never started, or stopped by a
    /// confirmed `down`): `healthy` is then false (no service was verified) unless the stack
    /// declares no services, and `stack status` exits 0.
    pub started: bool,
    /// Without a session: that the last `down` was not confirmed (its marker), always; and, with
    /// no registered command or service process the supervisor reports either, what the look
    /// `down` relies on found of this checkout anyway (a process carrying its service
    /// token or command mark, a service in its supervisor's record still running), or why that
    /// look could not be made (a supervisor record that cannot be read, no checkout token). Any
    /// entry makes the checkout `started`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub found: Vec<String>,
    /// Without a session: what the supervisor record at this checkout's path still runs for
    /// another checkout (another token: one moved away, or one that was here before this one).
    /// It does not make this checkout `started`; `stack up` here stops it before starting this
    /// checkout's services, and `stack down` here stops it too.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub other_checkout: Vec<String>,
    /// Init state of each service, when any declares init tasks (see `init_tasks`).
    #[serde(skip_serializing_if = "IndexMap::is_empty")]
    pub init: IndexMap<String, crate::init_tasks::InitState>,
    /// Commands Stack registered for this checkout (`exec`, `run`, MCP) still running, from
    /// the command registry alone (see `crate::commands`; `down` also finds what they left
    /// running). They do not make it unhealthy; `down` is not confirmed while one runs.
    pub commands: Vec<RunningCommand>,
    /// Why the command registry could not be read, when it could not: `commands` is then
    /// unknown, and `down` is not confirmed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commands_error: Option<String>,
}

/// Always answers, even for a broken session: diagnosing that state is the point.
pub fn status(ctx: &Ctx) -> Result<StatusReport> {
    status_with(ctx, true)
}

/// `status` refusing a lock an older Stack wrote (version 1 to 3) while this checkout has a
/// session: what it started still runs, and `down` stops it without the lock.
fn older_lock_with_session(e: StackError, session: Option<&Session>) -> StackError {
    let older = e.code == "lock_outdated" && e.details.iter().any(|d| d.get("lock_version").is_some());
    if !older || session.is_none() {
        return e;
    }
    e.hint(
        "this checkout has a session whose services may still run: `stack down` still stops them; \
         `stack compile` migrates stack.lock to version 4 (bundle and pinned versions are preserved where supported), \
         then commit stack.lock",
    )
}

/// Like [`status`], without renewing TTL leases: used by fleet `status` so polling every
/// checkout on the machine does not keep idle sessions alive indefinitely.
pub(crate) fn status_readonly(ctx: &Ctx) -> Result<StatusReport> {
    status_with(ctx, false)
}

fn init_states<'a>(ctx: &Ctx, report: &Report, checks: impl IntoIterator<Item = &'a Check>) -> Result<IndexMap<String, crate::init_tasks::InitState>> {
    if report.stack.init.is_empty() {
        return Ok(IndexMap::new());
    }
    let dirs = checks.into_iter().map(|c| (c.service.clone(), c.data_dir.clone())).collect();
    crate::init_tasks::statuses(&ctx.state, &ctx.root, &report.stack, &dirs)
}

fn status_with(ctx: &Ctx, renew: bool) -> Result<StatusReport> {
    let _guard = project_lock(&ctx.state, &ctx.root)?;
    let mut session = load(ctx)?;
    if let Some(session) = session.as_ref().filter(|s| legacy_provider(Some(s)).is_some()) {
        return Err(retired_supervisor(ctx, session));
    }
    let report = ctx.compile_locked(false).map_err(|e| older_lock_with_session(e, session.as_ref()))?;
    let checks = if report.stack.services.is_empty() {
        Vec::new()
    } else if !has_compiled_output(ctx, &report, session.is_some())? {
        not_launched(&report)
    } else {
        let (env, statuses) = (native::environment(ctx, &report)?, observed(ctx, &report, session.as_ref()));
        verify_session(
            ctx,
            &report,
            &env,
            &statuses,
            session.as_ref(),
            &Timings::new("status"),
        )
    };
    let stale = session
        .as_ref()
        .is_some_and(|s| !same_config(s, &report));
    // Services of an expired lease still answer, but the next `gc` or `up` stops them: not
    // something to rely on, so not healthy.
    let lease_expired = session
        .as_ref()
        .and_then(|s| s.lease.as_ref())
        .and_then(|l| l.expired(now()))
        .map(|why| format!("{why}; the next `stack gc` or `stack up` stops these services; `stack renew` (or any `stack exec`) renews a TTL lease"));
    // Checking on a session is using it, as `exec` is: a lease that has not run out is
    // renewed. An expired one is left for GC rather than revived, and a session that is stale
    // or did not finish starting is not one to keep alive.
    if renew {
        if let Some(session) = session.as_mut().filter(|s| !s.launching && !stale && lease_expired.is_none()) {
            renew_in_status(ctx, session)?;
        }
    }
    let init = init_states(ctx, &report, &checks)?;
    let (commands, commands_error) = match commands::listed(&ctx.state, &ctx.root) {
        Ok(listed) => listed,
        Err(e) => (Vec::new(), Some(e.message)),
    };
    // The cheap evidence first; only when it says nothing runs is that proven, with the look
    // `down` relies on, before the checkout is called not started.
    // The supervisor's record at this path names the checkout it ran for (its token). One of
    // another checkout (moved away, or here before this one) makes nothing of this one started.
    let record = if session.is_some() { Ok(None) } else { supervisor::read_state(&supervisor_dir(ctx)) };
    let mine = crate::checkout::token(&ctx.root);
    let foreign = match &record {
        Ok(Some(state)) => state.token.is_some() && state.token != mine,
        _ => false,
    };
    let cheap = session.is_some() || (!foreign && checks.iter().any(|c| c.pid.is_some())) || !commands.is_empty() || commands_error.is_some();
    // Without a session, a `down` that did not confirm is always said (what it reported may
    // still run, found by nothing else); the search runs only when nothing else says started.
    let mut found: Vec<String> = if session.is_none() { unconfirmed_down(ctx).into_iter().collect() } else { Vec::new() };
    if !cheap {
        found.extend(still_running(ctx, &record, foreign));
    }
    let other_checkout = match &record {
        Ok(Some(state)) if foreign => other_checkout(state),
        _ => Vec::new(),
    };
    Ok(StatusReport {
        started: cheap || !found.is_empty(),
        found,
        other_checkout,
        commands,
        commands_error,
        init,
        healthy: !stale && lease_expired.is_none() && checks.iter().all(|c| c.ready),
        stale,
        lease: LeaseSummary::of(session.as_ref().and_then(|s| s.lease.as_ref())),
        lease_expired,
        session,
        checks,
    })
}

/// What of the checkout at `ctx.root` may still run although no session, registered command or
/// supervised service says so, by the evidence `down` confirms a stop with: every service in
/// its supervisor's record (whatever the manifest calls its services now) and that supervisor,
/// and every process carrying the checkout's service token or command mark. A record that
/// cannot be read, or a token that cannot be computed, is reported too: then nothing is proven.
/// Each process environment is read once (`down` searches again while it stops processes, which
/// may start others; a status only reports).
fn still_running(ctx: &Ctx, record: &Result<Option<supervisor::State>>, foreign: bool) -> Vec<String> {
    let mut found = Vec::new();
    let mut seen: Vec<u32> = Vec::new();
    let dir = supervisor_dir(ctx);
    match record {
        // Another checkout's (see `StatusReport::other_checkout`), not this one's.
        Ok(Some(_)) if foreign => {}
        Ok(Some(state)) => {
            if let Some(p) = state.supervisor.as_ref().filter(|p| p.alive()) {
                seen.push(p.pid);
                found.push(format!("this checkout's supervisor (pid {}) still runs", p.pid));
            }
            for (service, instance) in &state.services {
                if let Some(p) = instance.live() {
                    seen.push(p.pid);
                    found.push(format!("service {service} (pid {}) still runs under this checkout's supervisor", p.pid));
                }
            }
        }
        Ok(None) => {}
        Err(e) => found.push(format!("cannot tell what this checkout's supervisor runs: {}", e.message)),
    }
    if let Err(e) = supervisor::read_spec(&dir) {
        found.push(format!("cannot tell what this checkout's supervisor was asked to run: {}", e.message));
    }
    let token = crate::checkout::token(&ctx.root);
    let mark = crate::checkout::command_mark(&ctx.root);
    let Some(token) = token else {
        found.push("this directory's checkout token cannot be computed, so its processes cannot be looked for".into());
        return found;
    };
    let mut keys = vec![(crate::checkout::TOKEN_VAR, token.as_str())];
    if let Some(mark) = &mark {
        keys.push((crate::checkout::COMMAND_VAR, mark.as_str()));
    }
    for p in crate::procinfo::carrying_any(&keys) {
        if seen.contains(&p.pid) {
            continue;
        }
        // The kernel's command name, never the process's own argv[0], which may carry anything.
        let what = crate::procinfo::named(p.pid).map_or_else(String::new, |n| format!(" `{}`", n.comm));
        found.push(format!("process {}{what} carries this checkout's environment (a service or a command it started); `stack down` stops or reports it", p.pid));
    }
    found
}

/// What the supervisor record at this checkout's path, written for another checkout (another
/// token: a checkout moved away, or one that was here before), still runs.
fn other_checkout(state: &supervisor::State) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    if let Some(p) = state.supervisor.as_ref().filter(|p| p.alive()) {
        lines.push(format!(
            "the supervisor at this path (pid {}) runs for another checkout that was here (another directory, another token); `stack up` here stops what it runs before starting this checkout's services, and `stack down` here stops it",
            p.pid
        ));
    }
    for (service, instance) in &state.services {
        if let Some(p) = instance.live() {
            lines.push(format!("service {service} (pid {}) runs for that other checkout, not this one", p.pid));
        }
    }
    lines
}

/// Whether this checkout's services can be observed: its compile output exists. Without it and
/// without a launch record, nothing was started from here. With a launch record, the output is
/// only missing (deleted, say) and is written again.
fn has_compiled_output(ctx: &Ctx, report: &Report, launched: bool) -> Result<bool> {
    if report.output.exists() {
        return Ok(true);
    }
    if !launched {
        return Ok(false);
    }
    ctx.compile_locked(true)?;
    Ok(true)
}

/// The reason of a service no session launched, with the provider asked about it.
const NO_LAUNCH_RECORD: &str = "no launch record; run `stack up`";
/// The same, for a checkout whose provider configuration was never generated.
const NO_LAUNCH_RECORD_HERE: &str = "no launch record in this checkout; run `stack up`";

/// What the check of a service no session launched says beyond that (another program on its
/// port, say), if anything: what `stack status` of a checkout that is not started still shows.
pub fn beyond_not_launched(check: &Check) -> Option<&str> {
    let reason = check.reason.as_deref()?;
    if check.reason_code != Some(ReasonCode::NotLaunched) {
        return Some(reason);
    }
    let rest = [NO_LAUNCH_RECORD, NO_LAUNCH_RECORD_HERE].iter().find_map(|base| reason.strip_prefix(base)).unwrap_or(reason);
    let rest = rest.trim_start_matches("; ");
    (!rest.is_empty()).then_some(rest)
}

fn not_launched(report: &Report) -> Vec<Check> {
    report
        .stack
        .services
        .keys()
        .map(|service| Check {
            binding: None,
            uds: report.security.uds(&report.stack.services[service].value),
            service: service.clone(),
            ready: false,
            port: report.ports.get(service).copied(),
            pid: None,
            identity: None,
            reason: Some(NO_LAUNCH_RECORD_HERE.into()),
            reason_code: Some(ReasonCode::NotLaunched),
            withheld: Vec::new(),
            endpoints: BTreeMap::new(),
            changed_since_start: Vec::new(),
            watch_incomplete: false,
            checked_at: now(),
            data_dir: None,
            provider_id: None,
            server_encoding: None,
        })
        .collect()
}

pub struct ExecPlan {
    /// What `--up` (and `--install`) did before planning, reported with the result.
    pub prepared: Vec<Value>,
    pub program: PathBuf,
    pub args: Vec<String>,
    /// Complete environment for the command, including poisoned endpoints.
    pub env: IndexMap<String, String>,
    /// Variables that must not be inherited from the caller either.
    pub removed: Vec<String>,
    pub(crate) clean_env: bool,
    pub checks: Vec<Check>,
    /// Keeps TTL collection from stopping services until the command finishes.
    pub execution: Option<ExecutionGuard>,
    /// Names of the secrets granted to the command (values are only in `env`).
    pub secrets: Vec<String>,
    /// Requests a grant made that stack declined, such as removing a protected variable.
    pub secret_warnings: Vec<String>,
    /// Stale initialization of services the command needs.
    pub init_warnings: Vec<String>,
    /// Replaces granted values in captured output; empty without grants.
    pub redactor: crate::process::Redactor,
    /// A task's shebang body, written to a private file the plan runs (see
    /// [`crate::runtime::task::Script`]). Removed when the plan is dropped, after the command
    /// finishes.
    pub task_script: Option<crate::runtime::task::Script>,
    /// Where the command runs; the project root when `None`.
    pub dir: Option<PathBuf>,
    /// The command's entry in the checkout's command registry (see `crate::commands`), removed
    /// when the plan is dropped or finished, after the command ends. `None` for `stack env`.
    pub command: Option<commands::Registration>,
    /// Leases on the store entries the command runs from (Stack's own runtime), held until it
    /// ends so `stack gc` leaves them in place.
    #[allow(dead_code, reason = "held, never read: dropping the plan releases the leases")]
    pub(crate) store_leases: Vec<crate::runtime::store::Lease>,
}

/// Which services a command needs. Unverified services are always withheld; required ones
/// also make the command fail instead of running.
pub enum Require {
    Nothing,
    All,
    Only(Vec<String>),
}

/// Prepare a command: verify services, withhold unverified endpoints, renew the lease.
pub fn plan_exec(ctx: &Ctx, cmd: &[String], require: &Require) -> Result<ExecPlan> {
    plan_exec_with(ctx, cmd, require, &Grant::default())
}

/// [`plan_exec`], resolving `grant`'s secrets once services
/// are verified and endpoints withheld. The names are checked before any provider call.
pub fn plan_exec_with(ctx: &Ctx, cmd: &[String], require: &Require, grant: &Grant) -> Result<ExecPlan> {
    Prepare::default().exec(ctx, cmd, require, grant)
}

/// The environment a command would get now (`stack env`), planned as [`plan_exec`] plans one
/// but with no command to run: nothing is registered as running, and a lease is renewed as
/// `status` renews it.
pub fn plan_env(ctx: &Ctx) -> Result<ExecPlan> {
    Prepare::default().plan(ctx, Target::Command { cmd: &["sh".to_string()], require: &Require::Nothing, grant: &Grant::default(), register: false })
}

/// A declared task, planned with the services its `services` list requires: every service when
/// the list is omitted, none when it is `[]`, exactly those listed otherwise (a listed service's
/// `depends_on` is not added). A required service that does not verify refuses the task before
/// anything is installed; any other unverified service has its endpoints withheld. Its body runs as Stack's task runner builds it (see [`crate::runtime::task`]): in `sh` or as a
/// shebang script, never through the provider.
///
/// The task is granted exactly the secrets it declares, read from the same compile, under the
/// same project lock, as the command and environment: a task edited while this invocation
/// waits for the lock runs with its new definition's grant, never its old one.
///
/// The lock is released before the task runs, and an ordinary compile may then publish a new
/// definition. Nothing the task runs is read after that: its body is in the plan's command (or
/// its script file), its environment in the plan, and pins that were not installed are
/// installed under the lock against the lockfile that compile validated, before any
/// grant resolves. The plan runs the body, env, tool pins
/// and grant it was planned with, whatever is compiled while it waits or runs. What the task
/// itself reads is its own: a file of the project it opens is read as it is then.
pub fn plan_task(ctx: &Ctx, name: &str, args: &[String], captured: bool) -> Result<ExecPlan> {
    Prepare::default().task(ctx, name, args, captured)
}

/// Start the budget for planning and running an exec or task here, after admission and
/// checkout discovery. It covers waiting for the project lock, compiling, reading the environment,
/// verifying, installing a task's missing pins and resolving grants, then the command. Keep
/// the returned scope alive while the command runs so it gets only the time left.
/// Each subprocess planning starts is bounded by it and killed with its process
/// group when it passes, the project lock is released and a task's copy removed. Planning cut
/// short, or finished with no time left for the command, is `timed_out` with nothing run and
/// what was cut short as the `cause`. Without a timeout this is `plan()` with no deadline.
pub fn plan_within(
    timeout: Option<Duration>,
    raise: &str,
    plan: impl FnOnce() -> Result<ExecPlan>,
) -> Result<(ExecPlan, crate::process::DeadlineScope)> {
    // A timeout too long to fix as a point in time cannot pass: no deadline, as without one.
    let at = timeout.and_then(|t| Instant::now().checked_add(t));
    let scope = crate::process::deadline_scope(at);
    let planned = plan();
    let Some(timeout) = timeout.filter(|_| crate::process::expired()) else {
        return planned.map(|plan| (plan, scope));
    };
    let details = match planned {
        Ok(_) => Vec::new(),
        Err(cause) => vec![json!({ "cause": cause })],
    };
    Err(not_started(timeout, raise).details(details))
}

/// `timed_out` for a command whose deadline passed before it was launched.
pub fn not_started(timeout: Duration, raise: &str) -> StackError {
    StackError::new("timed_out", format!("the command did not start within {}s; nothing ran", timeout.as_secs()))
        .hint(format!("{raise}: the budget starts with planning, after any queueing and checkout discovery, and includes waiting for the project lock, compiling and installing missing pins"))
}

/// What [`plan_locked`] prepares: an explicit command with its own grant, or a declared task whose
/// command and grant come from the compile that plans it.
#[derive(Clone, Copy)]
enum Target<'a> {
    /// `register`: the command runs once planned, and is recorded as running until it ends.
    Command { cmd: &'a [String], require: &'a Require, grant: &'a Grant, register: bool },
    Task { name: &'a str, args: &'a [String], captured: bool, init: Option<crate::init_tasks::Invocation<'a>> },
}

fn declared_task<'a>(stack: &'a Composed, name: &str) -> Result<&'a Entry<Task>> {
    stack.tasks.get(name).ok_or_else(|| {
        let known: Vec<&str> = stack.tasks.keys().map(String::as_str).collect();
        StackError::new("unknown_task", format!("no task named '{name}'")).hint(if known.is_empty() {
            "this project defines no tasks; add one under [tasks.<name>] in stack.toml".to_string()
        } else {
            format!("tasks: {}", known.join(", "))
        })
    })
}

fn plan_locked(ctx: &Ctx, target: Target<'_>, mut prepare: Prepare) -> Result<ControlFlow<prepare::Step, ExecPlan>> {
    let mut timings = Timings::new("exec");
    const INIT_EXECUTION: &str = "STACK_PREPARED_INIT";
    let internal = matches!(target, Target::Task { init: Some(_), .. });
    // Return session_busy even while the builder owns the project lock for
    // a slow setup. Recheck under that lock to close the admission race.
    if !internal && std::env::var_os(INIT_EXECUTION).is_none() {
        crate::snapshot::prepared::require_idle(ctx)?;
    }
    // Planning a command writes only what it writes holding the project's write lock (the
    // compiled configuration and its trust, then the session's record of this execution), so
    // commands in one checkout plan side by side while nothing that changes the project runs.
    // A task can install missing pins under this lock, so it plans alone.
    let shared = matches!(target, Target::Command { .. });
    let (_alone, _sharing) = if shared {
        (None, Some(crate::state::project_lock_shared(&ctx.state, &ctx.root, true)?))
    } else {
        (Some(project_lock(&ctx.state, &ctx.root)?), None)
    };
    let write_lock = || -> Result<Option<crate::state::FileLock>> {
        if shared { crate::state::project_write_lock(&ctx.state, &ctx.root).map(Some) } else { Ok(None) }
    };
    let mut writing = write_lock()?;
    timings.mark("lock");
    let mut session = load(ctx)?;
    // A nested Stack must both inherit the init execution token and descend
    // from its still-registered coordinator. A copied environment or a parallel
    // MCP call is insufficient.
    let building = crate::snapshot::prepared::active(ctx)?;
    let mut scope = None;
    if !building {
        if let Err(e) = crate::snapshot::prepared::refuse_pending(ctx) {
            if prepare.up && e.code == "session_stale" {
                return Ok(ControlFlow::Break(prepare::Step::Up("interrupted prepared startup".into())));
            }
            return Err(e);
        }
    } else if let Target::Task { name, init: Some(init), .. } = target {
        scope = Some(init.build.ok_or_else(crate::snapshot::prepared::busy)?.scope(name));
    } else {
        let inherited = std::env::var(INIT_EXECUTION).map_err(|_| crate::snapshot::prepared::busy())?;
        let nested = session.as_ref()
            .and_then(|s| s.active_executions.get(&sha256_hex(inherited.as_bytes())))
            .is_some_and(|pid| crate::procinfo::ancestors().iter().any(|p| p.pid == *pid));
        if !nested {
            return Err(crate::snapshot::prepared::busy());
        }
        let (_, parent) = serde_json::from_str::<(String, crate::snapshot::prepared::InitScope)>(&inherited)
            .map_err(|_| crate::snapshot::prepared::busy())?;
        scope = Some(parent);
        // Re-enter the verified session, never recursively start its pending init.
        prepare.up = false;
    }
    if let Some(legacy) = session.as_ref().filter(|s| prepare.up && legacy_provider(Some(s)).is_some()) {
        return Err(retired_supervisor(ctx, legacy));
    }
    let mut report = match target {
        Target::Command { .. } => ctx.compile_locked(true),
        // An unknown task is refused before the compile writes anything.
        Target::Task { name, init, .. } => ctx.compile_locked_with(true, &|stack, _| {
            declared_task(stack, name)?;
            if let Some(init) = init {
                init.check(name, stack)?;
            }
            Ok(())
        }),
    }.map_err(|e| older_lock_with_session(e, session.as_ref()))?;
    if let (Some(parent), Target::Task { name, init: None, .. }) = (&scope, target) {
        parent.check(ctx, &mut report, name)?;
    }
    // A shell export cannot clear its caller. Always verify that surface
    // with the caller's environment. A command flag may only tighten policy.
    report.clean_env = !matches!(target, Target::Command { register: false, .. })
        && (prepare.clean_env || report.clean_env);
    timings.mark("compile");
    let task_require;
    let task_grant;
    let task_args: Vec<String>;
    let mut task_program = None;
    let mut task_script = None;
    let (cmd, require, grant, origin) = match target {
        Target::Command { cmd, require, grant, .. } => (cmd, require, grant, secrets::Origin::Command),
        Target::Task { name, args, captured, init } => {
            let task = declared_task(&report.stack, name)?;
            // Built from this compile's definition, under the lock: a shebang body is written
            // to its private file now, and removed with the plan.
            let command = crate::runtime::task::command(&task.value.run, args, &ctx.cache)?;
            task_program = Some(command.program);
            task_args = command.args;
            task_script = command.script;
            task_grant = Grant { keys: task.value.secrets.clone(), captured, refuse_store: false };
            task_require = match &task.value.services {
                None => init.map_or(Require::All, |init| Require::Only(init.services.to_vec())),
                Some(services) if services.is_empty() => Require::Nothing,
                Some(services) => Require::Only(services.clone()),
            };
            (task_args.as_slice(), &task_require, &task_grant, secrets::Origin::Task(name))
        }
    };
    secrets::validate_for(&grant.keys, &report.stack, origin, report.security)?;
    let required: Vec<&String> = match require {
        Require::Nothing => Vec::new(),
        Require::All => report.stack.services.keys().collect(),
        Require::Only(names) => names.iter().collect(),
    };
    for name in &required {
        if !report.stack.services.contains_key(*name) {
            return Err(unknown_service(&report, name));
        }
    }
    drop(writing.take());

    let prepare::Environment { mut env, checks, releases, init_warnings } = match prepare.environment(ctx, &report, session.as_ref(), target, &required, &mut timings)? {
        ControlFlow::Break(step) => return Ok(ControlFlow::Break(step)),
        ControlFlow::Continue(ready) => ready,
    };
    let (store_leases, store_bins) = releases.into_command();

    // Unsetting is not enough: apps often fall back to a default like localhost:5432, which may
    // be some other server. Poison host-bearing values so connections fail loudly instead.
    // A variable only the caller set is still inherited by the command, so it is withheld too.
    let inherited = inherited_env(report.clean_env);
    let mut removed = Vec::new();
    managed::plan(&report, &checks, &inherited, &mut env, &mut removed);
    let mut seen: Vec<&String> = Vec::new();
    for check in &checks {
        let preset = report
            .stack
            .services
            .get(&check.service)
            .and_then(|s| s.value.preset.as_deref());
        for var in &check.withheld {
            if seen.contains(&var) {
                continue;
            }
            seen.push(var);
            if report.security.owns(&report.stack, var) && matches!(var.as_str(), "REDIS_SOCKET" | "REDISCLI_AUTH" | "PGPASSWORD") {
                env.shift_remove(var);
                if !removed.contains(var) { removed.push(var.clone()); }
                continue;
            }
            let value = env.get(var).or_else(|| inherited.get(var));
            match poison(preset, var, value.map_or("", String::as_str)) {
                Some(bad) => {
                    env.insert(var.clone(), bad);
                }
                None => {
                    env.shift_remove(var);
                    removed.push(var.clone());
                }
            }
        }
    }
    let unverified: Vec<&str> = checks
        .iter()
        .filter(|c| !c.ready)
        .map(|c| c.service.as_str())
        .collect();
    // Stack's own list, never the caller's: a shell that loaded `stack env` while a service was
    // unverified still carries the list it got, which no longer holds once every one verifies.
    if unverified.is_empty() {
        env.shift_remove("STACK_UNVERIFIED");
        removed.push("STACK_UNVERIFIED".into());
    } else {
        env.insert("STACK_UNVERIFIED".into(), unverified.join(","));
    }
    let granted = if grant.keys.is_empty() {
        None
    } else {
        let resolved = resolve_secrets(ctx, &report, &env, &removed, &checks, grant, &store_bins)?;
        timings.mark("secrets");
        Some(resolved)
    };
    if let Some(resolved) = &granted {
        for var in &resolved.remove {
            env.shift_remove(var);
            removed.push(var.clone());
        }
        for (key, value) in &resolved.set {
            env.insert(key.clone(), value.clone());
        }
    }
    // A value exported under another task or service's declared name must not
    // circumvent the grant. Preserve the native environment and this command's grant.
    for key in secrets::declared(&report.stack) {
        if inherited.contains_key(key) && !env.contains_key(key) && !removed.iter().any(|k| k == key) {
            removed.push(key.to_owned());
        }
    }
    let (program, args) = match &task_program {
        // A task runs in the project root: its shell is found from there.
        Some(task) => (task.resolve(env.get("PATH").map(String::as_str), &ctx.root)?, cmd),
        None => {
            let (head, args) = cmd
                .split_first()
                .ok_or_else(|| StackError::new("usage", "no command given"))?;
            let program = which_in(env.get("PATH").map(String::as_str), head).ok_or_else(|| {
                StackError::new(
                    "command_not_found",
                    format!("'{head}' is not on the stack's PATH"),
                )
            })?;
            (program, args)
        }
    };

    // Reserve execution before releasing the same lock used by GC. This closes the
    // verify/start race without holding an exclusive lock throughout a long command.
    let mut execution = None;
    let _writing = write_lock()?;
    if shared {
        // Other commands may have planned meanwhile: this one is recorded in the session as it
        // is now. The shared lock kept it the generation verified above; nothing else is.
        let verified = session.as_ref().map(|s| s.id.clone());
        session = load(ctx)?.filter(|fresh| verified.as_ref() == Some(&fresh.id));
    }
    let register = !matches!(target, Target::Command { register: false, .. });
    if let Some(session) = session.as_mut().filter(|s| !s.launching && same_config(s, &report) && !register) {
        renew_in_status(ctx, session)?;
        env.insert("STACK_SESSION".into(), session.id.clone());
    } else if let Some(session) = session
        .as_mut()
        .filter(|s| !s.launching && same_config(s, &report))
    {
        if let Some(lease) = session.lease.as_mut() {
            lease.renewed_at = now();
        }
        let mut token = sha256_hex(format!("{:?}{}", Instant::now(), std::process::id()).as_bytes());
        if let Some(scope) = scope {
            // Bind the caller and original key to the execution. Editing the
            // inherited scope must invalidate the existing identity check.
            let inherited = json!([token, scope]).to_string();
            token = sha256_hex(inherited.as_bytes());
            env.insert(INIT_EXECUTION.into(), inherited);
        }
        let consumed = reconcile_executions(&ctx.state, &ctx.root, session);
        session
            .active_executions
            .insert(token.clone(), std::process::id());
        if let Err(e) = save_executions(ctx, session) {
            // A failed project-mirror write must not leave a phantom execution attached
            // to a long-lived MCP coordinator in the authoritative machine index.
            session.active_executions.shift_remove(&token);
            let _ = write_json(&ctx.index_file(), session);
            return Err(e);
        }
        forget_completions(&consumed);
        execution = Some(ExecutionGuard {
            root: ctx.root.clone(),
            state: ctx.state.clone(),
            session_id: session.id.clone(),
            token,
            released: false,
        });
        env.insert("STACK_SESSION".into(), session.id.clone());
    } else {
        env.shift_remove("STACK_SESSION");
        removed.push("STACK_SESSION".into());
    }
    env.insert("STACK_PROJECT".into(), ctx.root.to_string_lossy().into());
    // Every command started for this checkout is registered, whatever its session, under the
    // project lock `down` holds (see `crate::commands`), and carries the checkout's mark; `stack
    // env` is no command, and a shell that loads it is neither.
    // Whatever the provider's environment says: only Stack sets the mark.
    env.shift_remove(crate::checkout::COMMAND_VAR);
    let command = if register {
        if let Some(mark) = crate::checkout::command_mark(&ctx.root) {
            env.insert(crate::checkout::COMMAND_VAR.into(), mark);
        }
        let started_by = match &target {
            Target::Task { name, .. } => commands::StartedBy::Run(name),
            Target::Command { .. } => commands::StartedBy::Exec,
        };
        Some(commands::register(&ctx.state, &ctx.root, started_by, &program)?)
    } else {
        None
    };
    timings.mark("reserve");

    let (secrets, secret_warnings, mut redactor) = match granted {
        Some(r) => (r.keys, r.warnings, r.redactor),
        None => Default::default(),
    };
    for binding in checks.iter().filter_map(|c| c.binding.as_ref()) {
        binding.creds.redact(&mut redactor);
    }
    Ok(ControlFlow::Continue(ExecPlan {
        prepared: Vec::new(),
        program,
        args: args.to_vec(),
        clean_env: report.clean_env,
        env,
        removed,
        checks,
        execution,
        secrets,
        secret_warnings,
        init_warnings,
        redactor,
        task_script,
        dir: None,
        command,
        store_leases,
    }))
}

/// `service_unavailable` naming each service in `required` that did not verify, if any.
fn unavailable_error(checks: &[Check], required: &[&String]) -> Option<StackError> {
    let unavailable: Vec<Value> = checks
        .iter()
        .filter(|c| !c.ready && required.contains(&&c.service))
        .map(|c| json!({ "service": c.service, "reason": c.reason }))
        .collect();
    (!unavailable.is_empty()).then(|| {
        StackError::new("service_unavailable", format!("{} required service(s) not verified", unavailable.len()))
            .hint("run `stack up`, or `stack status` to see why")
            .details(unavailable)
    })
}

/// Refuse to start services that never run as root when Stack runs as root, before anything is
/// downloaded: PostgreSQL's `initdb` and server exit at once for root, after every install.
fn refuse_root(report: &Report) -> Result<()> {
    // SAFETY: geteuid only reads the process's credentials.
    let euid = unsafe { libc::geteuid() };
    refused_as_root(euid, &report.stack.services)
}

/// [`refuse_root`] for a given effective user id.
fn refused_as_root(euid: u32, services: &IndexMap<String, Entry<Service>>) -> Result<()> {
    if euid != 0 {
        return Ok(());
    }
    let refusing: Vec<&str> = services.iter().filter(|(_, e)| e.value.preset.as_deref() == Some("postgres")).map(|(n, _)| n.as_str()).collect();
    if refusing.is_empty() {
        return Ok(());
    }
    Err(StackError::new("root_unsupported", format!("PostgreSQL ({}) refuses to run as root, and Stack is running as root", refusing.join(", ")))
        .hint("run Stack as an unprivileged user that owns the checkout, e.g. `useradd -m dev && chown -R dev <checkout> && su dev -c 'stack up'`; installs and tools-only commands work as root")
        .with_detail(json!({ "services": refusing, "euid": 0 })))
}

/// The grant's values from the store and pinned fnox, validated against everything this
/// command's environment sets or withholds: compile-time protected names, every service's
/// withheld variables, every variable the provider set, and every variable removed.
fn resolve_secrets(
    ctx: &Ctx,
    report: &Report,
    env: &IndexMap<String, String>,
    removed: &[String],
    checks: &[Check],
    grant: &Grant,
    store_bins: &BTreeMap<String, Vec<PathBuf>>,
) -> Result<secrets::Resolved> {
    let stored = secrets::store::Store::new(&ctx.state, &ctx.root)?.read()?;
    let fnox = || fnox_request(ctx, report, env, removed, store_bins.get(secrets::FNOX).map(Vec::as_slice));
    let protected = |key: &str| {
        report.security.owns(&report.stack, key)
            || secrets::protected(key, &report.stack).is_some()
            || env.contains_key(key)
            || removed.iter().any(|r| r == key)
            || checks.iter().any(|c| c.withheld.iter().any(|w| w == key))
    };
    secrets::resolve(stored.as_ref(), grant, fnox, protected)
}

/// Only called for the part of a grant not already satisfied by the built-in store.
fn fnox_request<'a>(
    ctx: &'a Ctx,
    report: &Report,
    env: &'a IndexMap<String, String>,
    removed: &'a [String],
    bins: Option<&[PathBuf]>,
) -> Result<Option<secrets::Request<'a>>> {
    let Some(entry) = report.stack.tools.get(secrets::FNOX) else { return Ok(None) };
    let resolved = report
        .versions
        .iter()
        .find(|v| v.kind == "tool" && v.name == secrets::FNOX)
        .and_then(|v| v.resolved.clone())
        .ok_or_else(|| {
            StackError::new("secret_unavailable", "stack.lock pins no fnox release")
                .hint("run `stack compile`")
                .with_detail(json!({ "step": "locate", "kind": "not_locked", "timed_out": false }))
        })?;
    let spec = entry.value.at(&resolved);
    // fnox is the executable in its leased store entry: run by that path, found without asking
    // anything and without the command's PATH.
    let resolved = spec.version.clone();
    let exe = {
        // Absolute: the data directory is (see `runtime::data_dir`), and fnox runs in the
        // project root.
        let in_entry = bins.map(secrets::in_entry);
        match in_entry {
            Some(Some(exe)) => exe,
            Some(None) => {
                return Err(StackError::new("secret_unavailable", format!("fnox {resolved} in Stack's store has no fnox executable in its bin directories"))
                    .hint("check the fnox pin's `bin` in stack.toml")
                    .with_detail(json!({ "step": "locate", "kind": "not_in_entry", "timed_out": false })))
            }
            None => {
                return Err(StackError::new("secret_unavailable", format!("fnox {resolved} (pinned by stack.lock) is not installed in Stack's store"))
                    .hint("run `stack install`")
                    .with_detail(json!({ "step": "locate", "kind": "not_installed", "timed_out": false })))
            }
        }
    };
    Ok(Some(secrets::Request { root: &ctx.root, cache: &ctx.cache, pin: spec, env, removed, clean_env: report.clean_env, exe }))
}

/// Renew this project's session lease, setting its TTL to `ttl_secs` when given (giving a
/// session without a lease one; an owner process, if any, is kept).
pub fn renew_with(ctx: &Ctx, ttl_secs: Option<u64>) -> Result<Session> {
    let _guard = project_lock(&ctx.state, &ctx.root)?;
    let mut session = load(ctx)?.ok_or_else(|| {
        StackError::new("no_session", "no session for this project").hint("run `stack up`")
    })?;
    if let (None, Some(ttl)) = (&session.lease, ttl_secs) {
        session.lease = Some(Lease { ttl_secs: Some(ttl), owner_pid: None, owner: None, renewed_at: now() });
    }
    let lease = session.lease.as_mut().ok_or_else(|| {
        StackError::new(
            "no_lease",
            "this session has no lease; it lives until `stack down`",
        )
        .hint("run `stack renew --ttl 30m` to give it one, or `stack up --ttl 30m`")
    })?;
    if ttl_secs.is_some() {
        lease.ttl_secs = ttl_secs;
    }
    lease.renewed_at = now();
    save(ctx, &session)?;
    Ok(session)
}

/// `status`'s renewal, under its lock: completion records are applied first, as `exec` applies
/// them, so the renewal is never older than one they hold.
fn renew_in_status(ctx: &Ctx, session: &mut Session) -> Result<()> {
    if session.lease.is_none() {
        return Ok(());
    }
    let consumed = reconcile_executions(&ctx.state, &ctx.root, session);
    if let Some(lease) = session.lease.as_mut() {
        lease.renewed_at = lease.renewed_at.max(now());
    }
    // Only the renewal and the executions in progress change, as when `exec` registers one.
    save_executions(ctx, session)?;
    forget_completions(&consumed);
    Ok(())
}

#[derive(Debug, Default, Serialize)]
pub struct GcEntry {
    pub project: PathBuf,
    pub reason: String,
    /// Every service of the session was confirmed stopped. False for an entry `left_alone`,
    /// where nothing was stopped (and that is no failure).
    pub stopped: bool,
    /// Whether the checkout is still there cannot be shown (`reason` says why): nothing of it was
    /// stopped, reclaimed or released, and nothing needs to be until it can.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub left_alone: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Per-service outcomes for a gone project.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub services: Vec<GcService>,
}

#[derive(Debug, Serialize)]
pub struct GcService {
    pub service: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recovery: Option<Recovery>,
}

/// Commands a person runs to finish what GC refused to do itself. They are POSIX shell
/// commands with every recorded value quoted, so they can be copied as they are.
#[derive(Debug, Clone, Serialize)]
pub struct Recovery {
    /// Shows what runs now: under the recorded supervisor id, or as the recorded pid.
    pub inspect: String,
    /// Offered only while the supervisor still reports the recorded pid and port. Run it only
    /// after `inspect` shows the same pid: nothing makes the check and the stop atomic.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recorded_pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recorded_port: Option<u16>,
}

/// Why a gone project's service keeps its record, and what a person can do about it.
struct Unconfirmed {
    why: String,
    recovery: Option<Recovery>,
}

impl From<String> for Unconfirmed {
    fn from(why: String) -> Self {
        Self { why, recovery: None }
    }
}

/// Reclaim sessions whose lease expired or whose project directory is gone.
pub fn gc(state: &Path) -> Result<Vec<GcEntry>> {
    gc_pass::gc_with(state, &GcOptions::default()).map(|pass| pass.reclaimed)
}

/// The locked part of GC for one indexed session at `path`: re-read it, settle executions,
/// and reclaim it if it is still expired or its project gone. The caller holds the lock.
fn gc_locked(state: &Path, path: &Path) -> Result<Option<GcEntry>> {
    // Re-read after locking: another command may have renewed or replaced this generation.
    if !path.exists() {
        return Ok(None);
    }
    let Some(mut session) = session_record(path)? else { return Ok(None) };
    let ctx = Ctx {
        root: session.project.clone(),
        cache: PathBuf::new(),
        state: state.to_path_buf(),
        data: crate::runtime::data_dir(),
    };
    if crate::snapshot::prepared::active(&ctx)? {
        return Ok(None);
    }
    let consumed = reconcile_executions(state, &ctx.root, &mut session);
    let checkout = checkout_state(&session);
    // A checkout whose presence cannot be shown is neither reclaimed as gone nor stopped as
    // expired: both would act on a directory that may only be out of reach for now.
    if let CheckoutState::Unavailable(_) = checkout {
        return Ok(None);
    }
    // Saved only for a project still there: a save would recreate a deleted checkout's
    // `.stack/`. A gone project's completion records go with its index.
    if !consumed.is_empty() && checkout == CheckoutState::Present {
        save(&ctx, &session)?;
        forget_completions(&consumed);
    }
    // TTL describes idle time; an executing command is not idle. Owner death still
    // follows the explicit runner policy even if one of its commands has survived.
    let owner_dead = session.lease.as_ref().is_some_and(Lease::owner_exited);
    let busy = !owner_dead && has_active_executions(&session);
    if let Some(reason) = checkout.gone() {
        if busy {
            return Ok(None);
        }
        return Ok(Some(reclaim_gone(&ctx, path, session, reason)));
    }
    let Some(reason) = session.lease.as_ref().and_then(|l| l.expired(now())) else {
        return Ok(None);
    };
    if busy {
        return Ok(None);
    }
    let result = down_locked(&ctx);
    Ok(Some(GcEntry {
        project: session.project,
        reason,
        stopped: result.is_ok(),
        error: result.err().map(|e| e.to_string()),
        services: Vec::new(),
        left_alone: false,
    }))
}

/// What a deleted checkout leaves once no session record of it is left (after `down`, or once
/// GC confirmed its services stopped): its port reservations, released here, and its services'
/// data, which nothing else removes. Data is
/// reported, and removed only with `remove_data`, and only data `up` recorded for that checkout
/// (see [`crate::datadirs`]) whose marker still names it, while no process carrying the
/// checkout's token runs. A checkout whose session record is kept (`gc_incomplete`), and a
/// path that holds a directory again, keep everything.
fn reclaim_deleted(state: &Path, remove_data: bool) -> Result<Vec<GcEntry>> {
    let recorded = |project: &Path| index_path(state, project).exists();
    let mut found: IndexMap<PathBuf, Vec<GcService>> = IndexMap::new();
    let mut note = |project: &Path, service: &str, outcome: String| {
        found.entry(project.to_path_buf()).or_default().push(GcService { service: service.into(), outcome: Some(outcome), error: None, recovery: None });
    };
    for reservation in crate::ports::release_gone(state, recorded)? {
        note(&reservation.project, &reservation.service, format!("port {} released", reservation.port));
    }
    // Data records of checkouts still there record where they are now (best effort: a record
    // that cannot be completed now is judged as it is).
    let _ = crate::datadirs::refresh_checkouts(state);
    let mut settled = Vec::new();
    for entry in crate::datadirs::entries(state)? {
        // Only a checkout shown to be gone: one out of reach for now (its volume not mounted, a
        // lookup refused) keeps its data.
        if recorded(&entry.project) || !entry.checkout_gone() {
            continue;
        }
        // A checkout created at the path meanwhile takes this lock for `up`; checked again under it.
        let _guard = project_lock(state, &entry.project)?;
        if !entry.checkout_gone() {
            continue;
        }
        let (outcome, done) = match legacy_kept(&entry.dir) {
            Some(kept) => (kept, false),
            None => reclaim_data(&entry, remove_data),
        };
        if done {
            settled.push(entry.clone());
        }
        note(&entry.project, &entry.service, outcome);
    }
    crate::datadirs::forget(state, |e| settled.contains(e))?;
    // A deleted checkout's supervisor directory (its logs), once nothing it recorded runs and
    // no session of it is left.
    // A supervisor still running for it (every service stopped one by one, then the checkout
    // removed) is shut down first, under the checkout's lock, as `down` would.
    let mut failed: Vec<(PathBuf, String)> = Vec::new();
    for (dir, project, at) in supervisor::orphaned_dirs(state) {
        if recorded(&project) {
            continue;
        }
        let _guard = project_lock(state, &project)?;
        if !crate::checkout::gone(&project, &at) || recorded(&project) {
            continue;
        }
        match supervisor::shutdown(&dir) {
            Ok(()) if supervisor::forget(&dir) => note(&project, "supervisor", format!("Stack's supervisor records and logs in {} removed", dir.display())),
            Ok(()) => {}
            Err(e) => failed.push((project, format!("Stack's supervisor in {} was kept: {e}", dir.display()))),
        }
    }
    // A deleted checkout's init markers go with its data; those of data still recorded stay.
    if !settled.is_empty() {
        let left = crate::datadirs::entries(state)?;
        let mut projects: Vec<&Path> = settled.iter().map(|e| e.project.as_path()).collect();
        projects.dedup();
        for project in projects {
            let kept: Vec<String> = left.iter().filter(|e| e.project == project).map(|e| e.service.clone()).collect();
            let _ = crate::init_tasks::forget(state, project, &kept);
        }
    }
    for (project, why) in failed {
        found.entry(project).or_default().push(GcService { service: "supervisor".into(), outcome: None, error: Some(why), recovery: None });
    }
    Ok(found
        .into_iter()
        .map(|(project, services)| {
            let errors: Vec<String> = services.iter().filter_map(|s| s.error.clone()).collect();
            GcEntry { project, reason: "project directory deleted".into(), stopped: errors.is_empty(), error: (!errors.is_empty()).then(|| errors.join("; ")), services, left_alone: false }
        })
        .collect())
}

/// `down --purge`, once `down` confirmed every service of this checkout stopped: remove each
/// data directory `up` recorded for this very directory (by its checkout token; data of an
/// earlier directory at the path is not its own), each only as `gc --reclaim-data` removes a
/// deleted checkout's (see [`reclaim_data`]: the recorded directory, reached with no link
/// followed, its marker naming the checkout, the recorded supervisor confirming the service is
/// not running and no process carrying the token), then release its port reservations and
/// identity tokens. Data Stack never recorded is not touched.
fn purge_locked(ctx: &Ctx) -> Result<PurgeReport> {
    // The swap may have committed before its new directory identities were
    // recorded. Recovery needs the ledger that purge is about to forget.
    if crate::snapshot::recover_before_start(ctx, &[])?.is_some() {
        crate::snapshot::refuse_pending(&ctx.state, &ctx.root, "down --purge")?;
    }
    let token = crate::checkout::token(&ctx.root);
    let mut data = Vec::new();
    let mut settled = Vec::new();
    for entry in crate::datadirs::entries(&ctx.state)? {
        if entry.project != ctx.root || token.as_deref() != Some(entry.checkout.as_str()) {
            continue;
        }
        let (outcome, done) = match legacy_kept(&entry.dir) {
            Some(kept) => (kept, false),
            None => reclaim_data(&entry, true),
        };
        data.push(PurgedData { service: entry.service.clone(), dir: entry.dir.clone(), outcome, kept: !done });
        if done {
            settled.push(entry);
        }
    }
    crate::datadirs::forget(&ctx.state, |e| settled.contains(e))?;
    // Data removed was never initialised as far as the next `up` is concerned; kept data was.
    let kept: Vec<String> = data.iter().filter(|d| d.kept).map(|d| d.service.clone()).collect();
    crate::init_tasks::forget(&ctx.state, &ctx.root, &kept)?;
    // The supervisor's own record and the services' logs go with the checkout's data.
    supervisor::forget(&supervisor_dir(ctx));
    let released_ports = ports::release(&ctx.state, &ctx.root)?
        .into_iter()
        .map(|r| json!({ "service": r.service, "port": r.port }))
        .collect();
    Ok(PurgeReport {
        complete: data.iter().all(|d| !d.kept),
        data,
        released_ports,
        released_identities: crate::identity::release(&ctx.state, &ctx.root)?,
    })
}

/// One deleted checkout's recorded data directory: what happened to it, and whether its record
/// is settled (removed now, gone already, or no longer that checkout's).
///
/// The directory is only ever the one `up` recorded, reached by its recorded location with no
/// link followed (see [`crate::datadirs::hold`]); its marker is read, and it is removed, through
/// the handles that check opened, never by looking a path up again.
///
/// Nothing on another mount is removed: a data directory that is a mount point, or holds one, is
/// kept and reported (see [`crate::datadirs::Held::remove`]).
fn reclaim_data(entry: &crate::datadirs::Entry, remove: bool) -> (String, bool) {
    reclaim_data_with(entry, remove, |held| held.remove(MARKER_SUFFIX))
}

fn reclaim_data_with(entry: &crate::datadirs::Entry, remove: bool, removal: impl FnOnce(crate::datadirs::Held) -> std::io::Result<u64>) -> (String, bool) {
    use crate::datadirs::Found;
    let dir = &entry.dir;
    let shown = dir.display();
    let held = match crate::datadirs::hold(entry) {
        Found::Held(held) => held,
        Found::Gone => return (format!("data directory {shown} is already gone"), true),
        Found::Other(why) => return (format!("data in {shown} left alone: {why}"), true),
        Found::Unbound(why) => {
            return (format!("data kept in {shown}: {why}; check it and remove it by hand if it is no longer needed"), false);
        }
    };
    if held.beside(MARKER_SUFFIX).as_deref().and_then(marker_owner).as_deref() != Some(entry.checkout.as_str()) {
        return (format!("data in {shown} no longer carries this checkout's marker; left alone"), true);
    }
    // Whatever the supervisor says first: a process whose environment cannot be read (another
    // user's, a macOS platform binary's) does not show up as carrying the token.
    let Some(supervisor) = &entry.supervisor else {
        return (format!("data kept in {shown}: no supervisor identity was recorded to confirm its service stopped"), false);
    };
    if let Err(why) = service_stopped(supervisor) {
        return (format!("data kept in {shown}: {why}"), false);
    }
    let running: Vec<u32> = crate::procinfo::carrying(crate::checkout::TOKEN_VAR, &entry.checkout).iter().map(|p| p.pid).collect();
    if !running.is_empty() {
        return (format!("data kept in {shown}: process {running:?} of the deleted checkout still runs; stop it, then run `stack gc` again"), false);
    }
    if !remove {
        return (format!("data kept in {shown} ({} bytes); `stack gc --reclaim-data` removes it", held.size()), false);
    }
    match removal(held) {
        Ok(bytes) => (format!("data in {shown} removed ({bytes} bytes)"), true),
        Err(e) => (format!("data in {shown} could not be removed: {e}"), false),
    }
}

/// Whether a session's checkout is still the directory at its path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckoutState {
    Present,
    /// Deleted, or replaced by another directory at the same path (which must never inherit the
    /// authority to stop this session's services): why.
    Gone(&'static str),
    /// Neither can be shown (a lookup refused or failing, a volume that may not be mounted):
    /// why. Nothing is reclaimed for it, and it is not taken to be there either.
    Unavailable(String),
}

impl CheckoutState {
    /// The reason, when the checkout is gone.
    pub fn gone(&self) -> Option<&'static str> {
        match self {
            Self::Gone(reason) => Some(reason),
            _ => None,
        }
    }
}

/// [`checkout_state`], for the machine-wide commands (see [`crate::fleet`]).
pub fn checkout_gone(session: &Session) -> Option<&'static str> {
    checkout_state(session).gone()
}

/// Whether `session`'s checkout is still there (see [`CheckoutState`]). Deleted only when
/// [`crate::checkout::presence`] can show it, judged by the mount the directory was on at
/// launch. What is at the path is:
/// - the checkout, when it is the very directory: the same device and inode (and birth time
///   where one was recorded), or the same inode and recorded birth time under a renumbered
///   device;
/// - unavailable when that cannot be told: its birth time, recorded, cannot be read now; the
///   same inode under another device with no birth time recorded (every volume's root has the
///   same few inodes); another device and inode (a mount point whose volume is not mounted, or
///   the volume mounted again);
/// - replaced only when it is another directory on the same filesystem that is on the very mount
///   the checkout was on (see [`crate::checkout::on_mount`]: the mount's root, its birth time and,
///   on Linux, its id). Another directory on another mount is what a checkout that was itself a
///   mount point (a bind mount of the same filesystem included) leaves while that is not
///   mounted: unavailable. A session that recorded no mount is replaced on the device alone only
///   where every mount has a device of its own (not Linux).
pub fn checkout_state(session: &Session) -> CheckoutState {
    use crate::checkout::Presence;
    let path = &session.project;
    let recorded = session.project_dir_id;
    let at = crate::checkout::Recorded { device: recorded.map(|(dev, _)| dev), location: session.project_location.clone() };
    match crate::checkout::presence(path, &at) {
        Presence::Absent => return CheckoutState::Gone("project directory deleted"),
        Presence::Unknown(why) => return CheckoutState::Unavailable(why),
        Presence::Present => {}
    }
    let Some((dev, ino)) = recorded else { return CheckoutState::Present };
    let Some((now_dev, now_ino)) = dir_id(path) else {
        return CheckoutState::Unavailable(format!("{} cannot be looked up", path.display()));
    };
    let shown = path.display();
    if now_ino == ino {
        match (session.project_dir_created, dir_created(path)) {
            (Some(was), Some(now)) if was == now => return CheckoutState::Present,
            // Recorded without a birth time: the device and inode are all there is to go by.
            (None, _) if now_dev == dev => return CheckoutState::Present,
            (Some(_), None) => {
                return CheckoutState::Unavailable(format!(
                    "{shown} has the inode its session recorded, but no birth time to compare with the one recorded: whether \
                     it is the same directory cannot be told"
                ));
            }
            (None, _) => {
                return CheckoutState::Unavailable(format!(
                    "{shown} has the inode its session recorded, on another filesystem (device {now_dev}, not {dev}), and no \
                     birth time was recorded to tell that directory renumbered from another volume mounted there"
                ));
            }
            // Another birth time: another directory that was given the inode.
            (Some(_), Some(_)) => {}
        }
    }
    if now_dev != dev {
        return CheckoutState::Unavailable(format!(
            "{shown} is on another filesystem (device {now_dev}) than when its session started (device {dev}): a mount point \
             whose volume is not mounted, or the volume mounted again"
        ));
    }
    match &session.project_location {
        Some(was) => match crate::checkout::on_mount(path, was) {
            Ok(()) => CheckoutState::Gone("project directory replaced"),
            Err(why) => CheckoutState::Unavailable(format!(
                "{shown} is another directory than when its session started, but {why} (the checkout may have been a mount \
                 point that is not mounted right now)"
            )),
        },
        None if crate::mounts::BINDS => CheckoutState::Unavailable(format!(
            "{shown} is another directory than when its session started, on the same filesystem, but its session (an earlier \
             Stack's) recorded no mount: a bind mount of that filesystem at the path, not mounted right now, leaves the same \
             behind. If it is mounted again, it is found as it was; if it was deleted, see records an earlier Stack kept \
             under `stack gc` in the commands reference"
        )),
        None => CheckoutState::Gone("project directory replaced"),
    }
}


/// Reconcile a gone project without signalling a process whose identity can be replaced: live
/// or uncertain services retain their ownership record, and only confirmed terminal state
/// permits releasing it.
fn reclaim_gone(ctx: &Ctx, index: &Path, session: Session, reason: &str) -> GcEntry {
    let state = &ctx.state;
    let mut services = Vec::new();
    let mut problems = Vec::new();
    // Stack's own supervisor stops exactly the processes it recorded (pid and start time), so
    // a gone checkout's services are stopped through it, not left running. What it recorded
    // before stopping them is what shows a recorded pid to be another process now.
    let mut before = None;
    if let Some(provider) = session.provider.as_ref().filter(|p| p.legacy().is_none()) {
        before = Some(supervisor::state_lossy(&provider.state_dir));
        if let Err(e) = supervisor::shutdown(&provider.state_dir) {
            problems.push(e.to_string());
        }
        // What the supervisor stopped is what it recorded; a process a service started that
        // left its group (a session of its own) outlives that record. As `down` does, anything
        // still carrying the checkout's token, a command aside, is taken to be the services':
        // never signalled here, and every record stays while it runs.
        if let Some(why) = token_carriers(state, &session.project, &provider.state_dir) {
            problems.push(why);
        }
    }
    for (name, record) in &session.services {
        let service = name.clone();
        match reconcile_gone(session.provider.as_ref(), before.as_ref(), record, session.launching) {
            Ok(outcome) => services.push(GcService { service, outcome: Some(outcome), error: None, recovery: None }),
            Err(Unconfirmed { why, recovery }) => {
                problems.push(format!("{name}: {why}"));
                services.push(GcService { service, outcome: None, error: Some(why), recovery });
            }
        }
    }
    // Recorded as reclaimed, durably, before its index goes: a copy of it the checkout's
    // directory kept is then known to be a leftover (see [`reclaimed_leftover`]), however the
    // evidence used here is gone later. Nothing inside the checkout's directory is touched.
    if problems.is_empty() {
        // A deleted checkout will never run startup recovery. Retain the
        // index for another pass if its private stage cannot be removed.
        if let Err(e) = crate::snapshot::prepared::Pending::clear_stopped(ctx).and_then(|()| record_reclaimed(state, &session)) {
            problems.push(e.to_string());
        }
    }
    if problems.is_empty() {
        match remove_if_exists(index) {
            Ok(()) => forget_project_completions(state, &session.project),
            Err(e) => problems.push(e.to_string()),
        }
    }
    GcEntry {
        project: session.project,
        reason: reason.into(),
        stopped: problems.is_empty(),
        error: (!problems.is_empty()).then(|| problems.join("; ")),
        services,
        left_alone: false,
    }
}

/// GC's record that it reclaimed a session, having confirmed every service of it gone: the
/// session's id and the checkout it recorded. Kept in the Stack state, one file per session.
#[derive(Debug, Serialize, Deserialize)]
struct Reclaimed {
    id: String,
    project: PathBuf,
    /// Unix seconds; a record is pruned by GC once [`RECLAIMED_KEPT_SECS`] old.
    reclaimed_at: u64,
}

/// How long GC keeps a record of a session it reclaimed whose leftover copy no command has met.
const RECLAIMED_KEPT_SECS: u64 = 30 * 24 * 60 * 60;

fn reclaimed_dir(state: &Path) -> PathBuf {
    state.join("reclaimed")
}

/// Where the record of the session `id` is: `None` for an id that is no plain name (Stack writes
/// hexadecimal ones), which is then never recorded, so a copy of it keeps being refused.
fn reclaimed_path(state: &Path, id: &str) -> Option<PathBuf> {
    (!id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric())).then(|| reclaimed_dir(state).join(format!("{id}.json")))
}

/// Record `session` as reclaimed (see [`Reclaimed`]), synced before it returns.
fn record_reclaimed(state: &Path, session: &Session) -> Result<()> {
    let Some(path) = reclaimed_path(state, &session.id) else { return Ok(()) };
    write_json(&path, &Reclaimed { id: session.id.clone(), project: session.project.clone(), reclaimed_at: crate::state::now() })
}

/// The checkout's own copy of `session`, which the index does not hold, is a leftover of a
/// session GC reclaimed: this Stack state recorded that session (its id and its checkout both)
/// as reclaimed. The copy is then removed, while it is still that session's, then the record;
/// the caller holds the checkout's lock and goes on as with no session. Another Stack state has
/// no such record, and its commands keep refusing the copy.
fn reclaimed_leftover(ctx: &Ctx, session: &Session) -> Result<bool> {
    let Some(path) = reclaimed_path(&ctx.state, &session.id) else { return Ok(false) };
    let Some(record) = fs::read(&path).ok().and_then(|b| serde_json::from_slice::<Reclaimed>(&b).ok()) else { return Ok(false) };
    if record.id != session.id || record.project != session.project {
        return Ok(false);
    }
    match session_record(&ctx.session_file()) {
        Ok(Some(now)) if now.id == session.id && now.project == session.project => remove_if_exists(&ctx.session_file())?,
        _ => return Ok(false),
    }
    let _ = fs::remove_file(&path);
    Ok(true)
}

/// Remove GC's records of reclaimed sessions older than [`RECLAIMED_KEPT_SECS`].
fn prune_reclaimed(state: &Path) {
    let Ok(entries) = fs::read_dir(reclaimed_dir(state)) else { return };
    let oldest = crate::state::now().saturating_sub(RECLAIMED_KEPT_SECS);
    for entry in entries.flatten() {
        let path = entry.path();
        let old = fs::read(&path).ok().and_then(|b| serde_json::from_slice::<Reclaimed>(&b).ok()).is_some_and(|r| r.reclaimed_at < oldest);
        if old {
            let _ = fs::remove_file(&path);
        }
    }
}

/// Why a gone checkout's records stay: the live processes, not a command's, that carry the
/// token its supervisor in `dir` recorded (see [`reclaim_gone`]). `None` when there are none,
/// or no token was recorded.
///
/// Limit, shared with `down`'s scan: a process whose environment cannot be read is not seen.
/// macOS shows nobody the environment of its own binaries, so a descendant that left its
/// service's process group and then runs one (`setsid`, then `exec /bin/sleep`) is missed, and
/// the records go while it lives.
fn token_carriers(state: &Path, project: &Path, dir: &Path) -> Option<String> {
    let token = match supervisor::read_spec(dir) {
        Ok(spec) => spec.and_then(|s| s.token)?,
        Err(e) => return Some(format!("Stack's supervisor record cannot be read to find this checkout's processes ({}); records retained", e.message)),
    };
    let exempt = commands::Exempt::load(state, Some(project));
    let pids: Vec<String> =
        crate::procinfo::carrying(crate::checkout::TOKEN_VAR, &token).iter().filter(|p| !exempt.covers(p)).map(|p| p.pid.to_string()).collect();
    match pids.as_slice() {
        [] => None,
        [pid] => Some(format!("pid {pid} carries this checkout's token and is still running (a process its services started); not signalled; records retained")),
        _ => Some(format!("pids {} carry this checkout's token and are still running (processes its services started); not signalled; records retained", pids.join(", "))),
    }
}

/// `before` is what Stack's supervisor recorded before [`reclaim_gone`] stopped what it runs.
fn reconcile_gone(provider: Option<&ProviderRecord>, before: Option<&supervisor::State>, record: &ServiceRecord, launching: bool) -> std::result::Result<String, Unconfirmed> {
    let alive = record.pid.is_some_and(pid_alive);
    let listening = !record.uds && record.port != 0 && accepting(record.port);
    // Stack's own supervisor records each process by pid and start time: what it says is
    // proof, and what it left running is stopped through it (see [`reclaim_gone`]).
    if let Some(provider) = provider.filter(|p| p.legacy().is_none()) {
        let state = supervisor::state_lossy(&provider.state_dir);
        let live: Vec<u32> = state.services.values().filter_map(|i| i.live()).map(|p| p.pid).collect();
        if !live.is_empty() || (launching && supervisor::alive(&state)) {
            return Err(String::from("Stack's supervisor still runs this checkout's services; record retained").into());
        }
        let unresolved = supervisor::unresolved(&provider.state_dir);
        if !unresolved.is_empty() {
            return Err(format!("processes of this checkout's services may still run and could not be confirmed stopped ({}); record retained", Value::Array(unresolved)).into());
        }
        // A recorded pid still alive is this service until the supervisor's record shows it is
        // another process (the pid recorded with another start time, or in an earlier boot):
        // without that, the record is kept, as `down` keeps it, and nothing is signalled.
        let shown_other = |pid: u32| {
            before.into_iter().chain([&state]).flat_map(|s| s.services.values()).filter_map(|i| i.process.as_ref()).any(|p| p.pid == pid && !p.alive())
        };
        return match record.pid {
            Some(pid) if alive && shown_other(pid) => Ok(format!("not running (pid {pid} is now another process)")),
            Some(pid) if alive => Err(Unconfirmed {
                why: format!("pid {pid} is alive, and Stack's supervisor has no record showing it is another process; not signalled"),
                recovery: Some(process_recovery(pid, record)),
            }),
            _ if listening => Ok(format!("port {} is held by a process Stack's supervisor does not run; left alone", record.port)),
            _ => Ok("not running".into()),
        };
    }
    // TEMPORARY: removed in 0.3.0 with the field of session records this old.
    // A session Stack 0.1.23 or earlier started under its retired supervisor: that supervisor is
    // not asked and no program is run, so nothing about these processes is confirmed.
    if provider.is_some_and(|p| p.legacy().is_some()) {
        return Err(match record.pid {
            Some(pid) if alive => Unconfirmed {
                why: format!("pid {pid} is alive, and this session was started by an older Stack under a retired supervisor, which this Stack does not ask; not signalled"),
                recovery: Some(process_recovery(pid, record)),
            },
            _ if listening => format!("port {} is open, and this session was started by an older Stack under a retired supervisor, which this Stack does not ask; record retained", record.port).into(),
            _ if launching => String::from("startup under an older Stack's retired supervisor was interrupted or failed; record retained").into(),
            _ => String::from("started by an older Stack under a retired supervisor; terminal state cannot be confirmed; record retained").into(),
        });
    }
    Err(match record.pid {
        Some(pid) if alive => Unconfirmed {
            why: format!("pid {pid} is alive, but no supervisor was recorded to confirm it is this service; not signalled"),
            recovery: Some(process_recovery(pid, record)),
        },
        _ => String::from("no supervisor identity was recorded; terminal state cannot be confirmed; record retained").into(),
    })
}

/// Without a supervisor that vouches for the pid, a person can only look at it.
fn process_recovery(pid: u32, record: &ServiceRecord) -> Recovery {
    Recovery {
        inspect: format!("ps -o pid,lstart,command -p {pid}"),
        stop: None,
        recorded_pid: Some(pid),
        recorded_port: (record.port != 0).then_some(record.port),
    }
}

/// One POSIX shell word for `value`. Words that cannot be misread are left bare for legibility.
fn shell_quote(value: &str) -> String {
    let bare = |c: char| c.is_ascii_alphanumeric() || "_-./,:@+".contains(c);
    if !value.is_empty() && value.chars().all(bare) {
        return value.to_string();
    }
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// What a person runs to finish the cleanup GC refused, one service per paragraph.
fn recovery_steps(entries: &[GcEntry]) -> Vec<String> {
    entries
        .iter()
        .flat_map(|e| e.services.iter())
        .filter_map(|s| {
            let recovery = s.recovery.as_ref()?;
            let recorded = match (recovery.recorded_pid, recovery.recorded_port) {
                (Some(pid), Some(port)) => format!(" (recorded pid {pid}, port {port})"),
                (Some(pid), None) => format!(" (recorded pid {pid})"),
                _ => String::new(),
            };
            let mut step = format!("  {}{recorded}:\n    {}", s.service, recovery.inspect);
            if let Some(stop) = &recovery.stop {
                step.push_str(&format!("\n    {stop}"));
            }
            Some(step)
        })
        .collect()
}

/// Like [`gc`], but fails when any session it tried to reclaim is still running or could not
/// be confirmed stopped. Ownership records are kept for a retry. Then what deleted checkouts
/// with no session record left behind (see [`reclaim_deleted`]): their port reservations are
/// released, and their data reported, or removed with `remove_data`.
/// With `stop_orphans`, a deleted checkout's service is stopped when every recorded fact still
/// matches it (see [`gc_pass::stop_orphan`]).
pub fn gc_checked(state: &Path, remove_data: bool, stop_orphans: bool) -> Result<Vec<GcEntry>> {
    prune_reclaimed(state);
    let pass = gc_with(state, &GcOptions { stop_orphans, ..GcOptions::default() })?;
    let mut entries = pass.reclaimed;
    entries.extend(pass.unreadable);
    // A checkout whose presence cannot be shown is left alone: nothing of it was stopped, so
    // `stopped` is false, and `left_alone` says that is not a failure (Stack 0.1.24 and earlier
    // reported `stopped: true` for these).
    entries.extend(pass.skipped.into_iter().filter(|s| s.skipped == "unavailable").map(|s| GcEntry {
        project: s.project,
        reason: format!("checkout unavailable: {}", s.reason),
        stopped: false,
        left_alone: true,
        ..GcEntry::default()
    }));
    entries.extend(reclaim_deleted(state, remove_data)?);
    // Postgres templates nothing can use any more (see `pgtemplate`): a cache, removed quietly;
    // `gc --dry-run` lists them.
    crate::pgtemplate::collect(state, false);
    let failed = entries.iter().filter(|e| !e.stopped && !e.left_alone).count();
    if failed == 0 {
        return Ok(entries);
    }
    Err(StackError::new(
        "gc_incomplete",
        format!("{failed} session(s) could not be confirmed stopped"),
    )
    .hint(gc_hint(&entries))
    .details(entries.iter().map(|e| serde_json::to_value(e).expect("gc entry serializes")).collect()))
}

/// What `stack gc` did: the sessions it reclaimed (or left alone), and on Stack's own runtime
/// what it did with the store. Without a store pass it is the list of sessions alone, as it
/// always was.
#[derive(Debug)]
pub struct GcReport {
    pub entries: Vec<GcEntry>,
    pub store: Option<StoreGc>,
}

impl Serialize for GcReport {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        match &self.store {
            None => self.entries.serialize(serializer),
            Some(store) => json!({ "reclaimed": self.entries, "store": store }).serialize(serializer),
        }
    }
}

/// [`gc_checked`], then a pass over the store in `data` (see `native::collect`).
pub fn gc_checked_in(state: &Path, data: &Path, remove_data: bool, stop_orphans: bool) -> Result<GcReport> {
    let entries = gc_checked(state, remove_data, stop_orphans)?;
    let store = Some(native::collect(state, data, false)?);
    Ok(GcReport { entries, store })
}

/// [`gc_plan`], with the store entries a pass would remove.
pub fn gc_plan_in(state: &Path, data: &Path, reclaim_data: bool) -> Result<GcDryRun> {
    let mut plan = gc_plan(state, reclaim_data)?;
    plan.store = Some(native::collect(state, data, true)?);
    Ok(plan)
}

fn gc_hint(entries: &[GcEntry]) -> String {
    if entries.iter().any(|e| e.reason == gc_pass::UNREADABLE) {
        return "a checkout's session record cannot be read: nothing of it was stopped, reclaimed or released; run `stack down` in that checkout, then `stack gc` again".into();
    }
    let steps = recovery_steps(entries);
    if steps.is_empty() {
        return "retry `stack gc`; for a live project, `stack down` in it. Records are kept until cleanup is confirmed".into();
    }
    format!(
        "services of a deleted or replaced checkout are never stopped by name. For each service below, run \
         the inspect command; run the stop command, where offered, only if inspect shows the recorded pid. \
         Then retry `stack gc`. Records are kept until cleanup is confirmed\n{}",
        steps.join("\n")
    )
}

/// A session record, the machine index's or the project copy: `None` when there is none. One
/// that exists but cannot be read or parsed (left empty or partial by a machine crash, say) is
/// unreadable, a state of its own: never taken as no session, an expired or a stale one, and
/// never overridden by the other copy. Every command that would use it fails `state_invalid`;
/// `gc` reports it and leaves that checkout alone; only `stack down` recovers it (see
/// [`recover_unreadable`]).
pub(crate) fn session_record(path: &Path) -> Result<Option<Session>> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(unreadable_record(path, &e.to_string())),
    };
    serde_json::from_slice(&bytes).map(Some).map_err(|e| unreadable_record(path, &e.to_string()))
}

/// One session record as `down` read it, once, under the checkout's lock.
#[derive(Debug, Clone, PartialEq)]
enum Captured {
    Absent,
    /// Its bytes, and the file's device and inode.
    Read(Vec<u8>, u64, u64),
    /// It exists but could not be read.
    Failed(String),
}

#[derive(Debug, Clone)]
struct RecordCopy {
    path: PathBuf,
    captured: Captured,
}

impl RecordCopy {
    /// Read `path` once: its bytes and, from the same open file, its identity.
    fn capture(path: &Path) -> Self {
        let read = || -> std::io::Result<Captured> {
            let mut file = fs::File::open(path)?;
            let identity = file_identity(&file.metadata()?);
            let mut bytes = Vec::new();
            std::io::Read::read_to_end(&mut file, &mut bytes)?;
            Ok(Captured::Read(bytes, identity.0, identity.1))
        };
        let captured = match read() {
            Ok(captured) => captured,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Captured::Absent,
            Err(e) => Captured::Failed(e.to_string()),
        };
        Self { path: path.to_path_buf(), captured }
    }

    /// Whether what was read is an unreadable record (see [`session_record`]).
    fn unreadable(&self) -> bool {
        match &self.captured {
            Captured::Absent => false,
            Captured::Read(bytes, ..) => serde_json::from_slice::<Session>(bytes).is_err(),
            Captured::Failed(_) => true,
        }
    }
}

fn file_identity(meta: &fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (meta.dev(), meta.ino())
}

/// Remove each of `copies` that is still exactly what was read (same file, same bytes); keep any
/// that changed, appeared or could not be read, and fail naming them.
///
/// A record is never removed by its name: it is first renamed, within its directory, to a
/// private name Stack never reads as a record (see [`private_name`]), and only the file that
/// move took is checked (device, inode, bytes) and unlinked. A file that is not what was read
/// is put back without replacing anything now at the path (a hard link, then the private name
/// unlinked); if something took the path meanwhile, both files stay and both are named.
fn remove_unchanged(copies: &[RecordCopy; 2]) -> Result<()> {
    #[cfg(test)]
    tests::before_unchanged_records_are_removed();
    let mut kept: Vec<String> = Vec::new();
    for copy in copies {
        match &copy.captured {
            Captured::Absent => {
                if !matches!(RecordCopy::capture(&copy.path).captured, Captured::Absent) {
                    kept.push(format!("{} (appeared while `down` ran)", copy.path.display()));
                }
                continue;
            }
            Captured::Failed(_) => {
                kept.push(format!("{} (could not be read)", copy.path.display()));
                continue;
            }
            Captured::Read(..) => {}
        }
        let private = private_name(&copy.path);
        match fs::rename(&copy.path, &private) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                kept.push(format!("{} (removed by something else while `down` ran)", copy.path.display()));
                continue;
            }
            Err(e) => return Err(crate::error::io_error(copy.path.display(), e)),
        }
        if RecordCopy::capture(&private).captured == copy.captured {
            remove_if_exists(&private)?;
            continue;
        }
        #[cfg(test)]
        tests::before_a_record_is_put_back(&copy.path);
        match fs::hard_link(&private, &copy.path) {
            Ok(()) => {
                remove_if_exists(&private)?;
                kept.push(format!("{} (changed while `down` ran)", copy.path.display()));
            }
            Err(_) => kept.push(format!(
                "{} (changed while `down` ran; it is now at {}, and something else took its path, so both were kept)",
                copy.path.display(),
                private.display()
            )),
        }
    }
    if kept.is_empty() {
        return Ok(());
    }
    Err(StackError::new("state_invalid", format!("this checkout's services are stopped, but these records were kept: {}", kept.join("; ")))
        .hint("look at the files named, keep the one that is right, then run `stack down` again: it acts on the records as they are now")
        .details(kept.into_iter().map(|p| json!({ "record": p, "kept": true })).collect()))
}

/// A name beside `path` for a record being removed, which nothing reads as a record: not
/// `*.json` (what the session index lists) and not `session.json` (the project copy).
fn private_name(path: &Path) -> PathBuf {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let unique = format!("{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0));
    path.with_file_name(format!(".{name}.removing-{unique}"))
}

/// The checkout an index record (`sessions/<key>.json`) is of, when another record names it:
/// the supervisor's `spec.json` of that key, or the port registry.
pub(crate) fn checkout_of_record(state: &Path, record: &Path) -> Option<PathBuf> {
    let key = record.file_stem()?.to_str()?;
    if let Some(project) = supervisor::read_spec(&state.join("supervisors").join(key)).ok().flatten().and_then(|s| s.project) {
        return Some(project);
    }
    ports::all(state).ok()?.into_iter().map(|r| r.project).find(|p| project_key(p) == key)
}

/// [`session_record`] of the checkout at `checkout` (named in the error, when known).
pub(crate) fn session_record_of(path: &Path, checkout: Option<&Path>) -> Result<Option<Session>> {
    session_record(path).map_err(|e| match checkout {
        Some(checkout) if is_unreadable(&e) => {
            let mut e = e;
            e.message = format!("{} (checkout {})", e.message, checkout.display());
            e.with_detail(json!({ "checkout": checkout }))
        }
        _ => e,
    })
}

fn unreadable_record(path: &Path, why: &str) -> StackError {
    StackError::new("state_invalid", format!("the session record {} cannot be read ({why})", path.display()))
        .hint(
            "this checkout's services may still run: run `stack down` in it, which stops what its supervisor recorded \
             (each process only while its pid, start time and boot match) and removes the record once that is confirmed; \
             until then nothing is started, stopped or reclaimed for it",
        )
        .with_detail(json!({ "record": path, "unreadable": true }))
}

/// Whether `error` is [`session_record`]'s for an unreadable record.
pub(crate) fn is_unreadable(error: &StackError) -> bool {
    error.code == "state_invalid" && error.details.iter().any(|d| d["unreadable"] == true)
}

/// What clearing an unreadable record with no supervisor directory rests on (see
/// [`recover_unreadable`]): reported as it is, not as proof that nothing runs.
pub const TOOLS_ONLY_CHECKED: &str = "no supervisor record, no port reserved for this checkout, no process seen carrying its token \
    (a process whose environment cannot be read is not seen); commands Stack started for it are looked for as in every `down` \
    (the command registry, and their mark)";

/// `down` for a checkout whose session record is unreadable (see [`session_record`]).
///
/// With a supervisor record of exactly this checkout (its `spec.json` naming this path and this
/// directory's token, and a `state.json` that accounts for every service the spec asked to run,
/// see [`supervisor::accounts_for`]), what that record shows is stopped as `down` stops
/// anything, each process only while its pid, start time and boot match (a record from an
/// earlier boot names nothing alive), and only on that evidence throughout the wait.
///
/// Without any supervisor directory there is nothing to stop, and the record is cleared when
/// what can be checked holds: no supervisor record, no port reserved for this checkout, no
/// process seen carrying its token (a process whose environment cannot be read is not seen).
/// That is not proof that nothing of the checkout runs. Commands Stack started (which never
/// carry the token, only services get it) are looked for as in every `down`, through the
/// command registry and their mark (see `crate::commands`), and one found makes it
/// unconfirmed. The report says what was checked ([`TOOLS_ONLY_CHECKED`]).
///
/// Either way each record is then removed only while it is still what was read; anything else
/// (no evidence, evidence that is not this checkout's, a stop that is not confirmed) fails
/// `state_invalid` and keeps every record, reservation and data directory.
fn recover_unreadable(ctx: &Ctx, copies: &[RecordCopy; 2], purge: bool) -> Result<DownReport> {
    let records: Vec<String> = copies.iter().filter(|c| c.unreadable()).map(|c| c.path.display().to_string()).collect();
    let refuse = |why: String| {
        Err(StackError::new("state_invalid", format!("{} cannot be read, and {why}: nothing was stopped and every record was kept", records.join(" and ")))
            .hint("check what may still run for this checkout (`stack ps`, the processes on its ports) and stop it yourself; then delete the unreadable record by hand")
            .details(records.iter().map(|p| json!({ "record": p, "unreadable": true, "checkout": ctx.root })).collect()))
    };
    let removed = || copies.iter().filter(|c| c.captured != Captured::Absent).map(|c| c.path.clone()).collect();
    let dir = supervisor_dir(ctx);
    let token = crate::checkout::token(&ctx.root);
    let spec = match supervisor::read_spec(&dir) {
        Ok(Some(spec)) => spec,
        Ok(None) if !dir.exists() => {
            let reserved = ports::lookup(&ctx.state, &ctx.root)?;
            let exempt = commands::Exempt::load(&ctx.state, Some(&ctx.root));
            let carriers: Vec<_> = token.as_deref().map(|t| crate::procinfo::carrying(crate::checkout::TOKEN_VAR, t)).unwrap_or_default().into_iter().filter(|p| !exempt.covers(p)).collect();
            if !reserved.is_empty() || token.is_none() || !carriers.is_empty() {
                return refuse(format!(
                    "Stack's supervisor never recorded anything for it, but {}",
                    if !reserved.is_empty() { "ports are reserved for its services" } else { "processes of it may run" }
                ));
            }
            remove_unchanged(copies)?;
            forget_project_completions(&ctx.state, &ctx.root);
            commands::confirm(0, commands::after_down(&ctx.state, &ctx.root, &[], &exempt))?;
            let mut report = DownReport {
                stopped: Vec::new(),
                confirmed: true,
                conflicts: Vec::new(),
                supervisor: None,
                purge: None,
                removed_unreadable: removed(),
                recovery_checked: Some(TOOLS_ONLY_CHECKED.into()),
                forgotten_unrecorded: 0,
                warnings: Vec::new(),
            };
            if purge {
                report.purge = Some(purge_locked(ctx)?);
            }
            return Ok(report);
        }
        Ok(None) => return refuse(format!("no supervisor record of this checkout is in {}", dir.display())),
        Err(e) => return refuse(format!("its supervisor's record cannot be read either ({})", e.message)),
    };
    match supervisor::read_state(&dir) {
        Ok(Some(_)) => {}
        Ok(None) => return refuse(format!("its supervisor never recorded what runs ({} has no state.json)", dir.display())),
        Err(e) => return refuse(format!("its supervisor's record cannot be read either ({})", e.message)),
    }
    if spec.project.as_deref() != Some(ctx.root.as_path()) || token.is_none() || spec.token != token {
        return refuse(format!("the supervisor record in {} is not this checkout's", dir.display()));
    }
    let asked = supervisor::asked_to_run(&spec);
    if let Some(state) = supervisor::read_state(&dir).ok().flatten() {
        if let Err(why) = supervisor::accounts_for(&spec, &state, &asked) {
            return refuse(format!("the supervisor record in {} is not evidence of what runs ({why})", dir.display()));
        }
    }
    let recovery = RecordRecovery { copies, asked };
    let exempt = commands::Exempt::load(&ctx.state, Some(&ctx.root));
    let mut report = down_stopping(ctx, None, Some(&recovery), &exempt).map_err(|e| {
        if e.code == "state_invalid" {
            return e;
        }
        // Not confirmed: the records stay, as the recovery rule requires.
        StackError::new("state_invalid", format!("{} cannot be read, and stopping what its supervisor recorded was not confirmed: every record was kept", records.join(" and ")))
            .hint("retry `stack down`; stopping is safe to repeat")
            .with_detail(json!({ "cause": e }))
    })?;
    commands::confirm(report.stopped.len(), commands::after_down(&ctx.state, &ctx.root, &[], &exempt))?;
    if purge {
        report.purge = Some(purge_locked(ctx)?);
    }
    report.supervisor = Some(json!({ "stopped": true, "state_dir": dir }));
    report.removed_unreadable = removed();
    Ok(report)
}

fn load(ctx: &Ctx) -> Result<Option<Session>> {
    // The machine index is authoritative. A crash between the two atomic writes can
    // leave the project copy behind; lifecycle operations always use the indexed generation.
    // Either one unreadable is a state of its own, whatever the other says (see
    // `session_record`).
    let index = session_record_of(&ctx.index_file(), Some(&ctx.root))?;
    let copy = session_record_of(&ctx.session_file(), Some(&ctx.root))?;
    let (indexed, session) = match (index, copy) {
        (Some(session), _) => (true, session),
        (None, Some(session)) => (false, session),
        (None, None) => return Ok(None),
    };
    // The project copy mirrors the record for this path only. One naming another directory
    // was either copied in with the files (committed to Git, a cloned or duplicated checkout)
    // or came along when this very directory was moved. A copy's services belong to the other
    // directory, whose own record is in the machine index. A move's are this directory's, and
    // that copy may be the last record of them. Either way the copy is discarded only when it
    // cannot be the last record of anything running: it came from another directory, the
    // index of its path still holds it, or the supervisor confirms nothing it names runs.
    if !indexed && session.project != ctx.root {
        let same_directory = session.project_dir_id.is_some() && session.project_dir_id == dir_id(&ctx.root);
        let copied = session.project_dir_id.is_some() && !same_directory;
        if copied || owned_elsewhere(ctx, &session) || confirmed_gone(&session) || reclaimed_leftover(ctx, &session)? {
            return Ok(None);
        }
        return Err(StackError::new(
            "session_conflict",
            format!(
                "{} records services started at {}, and this directory may have been moved from there",
                ctx.session_file().display(),
                session.project.display()
            ),
        )
        .hint(format!(
            "if this directory was moved from there, run `stack mv {} {}` to carry its records \
             here (it refuses while services may still run: then move the directory back, run \
             `stack down` there, and move it again); if this file was only copied from that \
             checkout, delete it",
            session.project.display(),
            ctx.root.display()
        )));
    }
    // A different directory now at this path must not adopt (or stop) the old one's services.
    // A copy the index no longer holds is discarded on the same terms as a moved one: once the
    // supervisor confirms nothing it names runs (GC reclaimed the indexed record), it records
    // nothing, as GC then says.
    if project_replaced(&session, &ctx.root) {
        if !indexed && (confirmed_gone(&session) || reclaimed_leftover(ctx, &session)?) {
            return Ok(None);
        }
        let err = StackError::new(
            "session_conflict",
            "a session recorded for a previous directory at this path still owns services",
        );
        return Err(if indexed {
            err.hint("run `stack gc` to reclaim them through the supervisor; it reports anything it cannot confirm")
        } else {
            err.hint(format!(
                "{} came with this directory from an earlier one at the same path; stop that \
                 directory's services if any still run, then delete the file",
                ctx.session_file().display()
            ))
        });
    }
    Ok(Some(session))
}

/// The machine index of the copy's own path still holds this session, so GC and that
/// checkout keep its ownership whether this directory is a copy or was moved from there.
fn owned_elsewhere(ctx: &Ctx, session: &Session) -> bool {
    read_json::<Session>(&index_path(&ctx.state, &session.project)).is_ok_and(|indexed| indexed.id == session.id)
}

/// GC would reclaim this record without stopping anything: no launch is in progress and the
/// supervisor confirms each service it names is gone. Otherwise discarding the record could
/// leave a service nobody can stop.
fn confirmed_gone(session: &Session) -> bool {
    !session.launching
        && session.services.values().all(|r| reconcile_gone(session.provider.as_ref(), None, r, false).is_ok())
}

/// Record `session` for the checkout at `root`, in the machine index and the checkout's own
/// copy, as every lifecycle command does: for `stack mv` (see [`crate::fleet`]).
pub(crate) fn save_at(state: &Path, root: &Path, session: &Session) -> Result<()> {
    save(&Ctx { root: root.to_path_buf(), cache: PathBuf::new(), state: state.to_path_buf(), data: PathBuf::new() }, session)
}

fn save(ctx: &Ctx, session: &Session) -> Result<()> {
    save_with(ctx, session, true)
}

/// [`save`] without waiting for the disk, for what changes only the executions in progress
/// (registering one, forgetting it) and when the session was last renewed or verified: a
/// machine crash ends those executions and the services too, and the record it may leave is the
/// one before.
fn save_executions(ctx: &Ctx, session: &Session) -> Result<()> {
    save_with(ctx, session, false)
}

fn save_with(ctx: &Ctx, session: &Session, sync: bool) -> Result<()> {
    let write = if sync { write_json::<Session> } else { crate::state::write_json_unsynced::<Session> };
    write(&ctx.index_file(), session)?;
    write(&ctx.session_file(), session)?;
    // The project copy describes this checkout only; keep it out of version control so clones
    // and worktrees never carry it.
    let ignore = ctx.root.join(".stack").join(".gitignore");
    if !ignore.exists() {
        fs::write(&ignore, "*\n").map_err(|e| crate::error::io_error(ignore.display(), e))?;
    }
    Ok(())
}

fn remove_if_exists(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(crate::error::io_error(path.display(), e)),
    }
}

/// Remove a project's completion records with its session. Best effort: one left behind
/// names a generation that is gone, so it never applies and the next reconcile removes it.
fn forget_project_completions(state: &Path, root: &Path) {
    let _ = fs::remove_dir_all(completions_dir(state, root));
}

/// A command that finished while another command held the project lock, so it could not
/// remove its execution itself. Written without the lock; applied under it by the next
/// lifecycle command, to this execution of this session only.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Completion {
    session: String,
    token: String,
    pid: u32,
    completed_at: u64,
}

/// Where a project's completion records are: `<state>/completed/<project key>/<token>.json`.
pub(crate) fn completions_dir(state: &Path, root: &Path) -> PathBuf {
    state.join("completed").join(project_key(root))
}

/// An execution token as [`plan_locked`] makes it: a SHA-256 in lowercase hex.
fn is_token(name: &str) -> bool {
    name.len() == 64 && name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Under the project lock: forget executions whose completion record names this session, the
/// token and the PID recorded for it, renewing the lease to when each finished, then those
/// whose coordinator had exited before the records were read. Returns the records applied;
/// the caller removes them only once a record without those executions is saved, so a crash
/// in between applies them again. A record that can never apply (another generation's, or for
/// a token no longer recorded) is removed; one stack did not write (another name, unreadable,
/// naming another token) is left alone and never applied.
///
/// Records are written without the lock, so the order matters. A coordinator writes its
/// record before it exits: one seen exited before the read has left any record it ever will,
/// and the read finds it. One seen running may write its record and exit after the read; it
/// stays recorded, and the session busy, until the next reconcile applies that record. A
/// liveness check after the read would forget it with its renewal unapplied.
fn reconcile_executions(state: &Path, root: &Path, session: &mut Session) -> Vec<PathBuf> {
    let exited: Vec<String> = session
        .active_executions
        .iter()
        .filter(|(_, pid)| !pid_alive(**pid))
        .map(|(token, _)| token.clone())
        .collect();
    let consumed = apply_completions(state, root, session);
    for token in &exited {
        session.active_executions.shift_remove(token);
    }
    consumed
}

fn apply_completions(state: &Path, root: &Path, session: &mut Session) -> Vec<PathBuf> {
    let entries = fs::read_dir(completions_dir(state, root));
    #[cfg(test)]
    tests::after_completions_read();
    let Ok(entries) = entries else { return Vec::new() };
    let mut consumed = Vec::new();
    for path in entries.flatten().map(|e| e.path()) {
        let Some(token) = path.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_suffix(".json")).filter(|t| is_token(t)) else {
            continue;
        };
        let Ok(completion) = fs::read(&path).map_err(drop).and_then(|b| serde_json::from_slice::<Completion>(&b).map_err(drop)) else {
            continue;
        };
        if completion.token != token {
            continue;
        }
        let recorded = session.active_executions.get(token).copied();
        if completion.session == session.id && recorded == Some(completion.pid) {
            session.active_executions.shift_remove(token);
            if let Some(lease) = session.lease.as_mut() {
                lease.renewed_at = lease.renewed_at.max(completion.completed_at);
            }
            consumed.push(path);
        } else if completion.session != session.id || recorded.is_none() {
            let _ = fs::remove_file(&path);
        }
    }
    consumed
}

fn forget_completions(consumed: &[PathBuf]) {
    for path in consumed {
        let _ = fs::remove_file(path);
    }
}

/// [`reconcile_executions`] for a decision that may not save otherwise: the record is saved
/// when a completion applied, then the completions are removed.
fn settle_executions(ctx: &Ctx, session: &mut Session) -> Result<()> {
    let consumed = reconcile_executions(&ctx.state, &ctx.root, session);
    if !consumed.is_empty() {
        save(ctx, session)?;
        forget_completions(&consumed);
    }
    Ok(())
}

/// After [`reconcile_executions`], whose liveness observation this keeps: every execution
/// still recorded was running when its records were read. Checking its PID again here could
/// find it exited after writing a record that read missed.
fn has_active_executions(session: &Session) -> bool {
    !session.active_executions.is_empty()
}

/// `session_busy` for `operation`, naming each Stack process that is running a command in the
/// session (its PID and command line) and what to do.
fn busy(session: &Session, operation: &str) -> StackError {
    let running: Vec<Value> = session
        .active_executions
        .values()
        .map(|pid| {
            let command = Command::new("ps")
                .args(["-o", "args=", "-p", &pid.to_string()])
                .output()
                .ok()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .filter(|c| !c.is_empty());
            json!({ "pid": pid, "command": command })
        })
        .collect();
    let pids: Vec<String> = session.active_executions.values().map(u32::to_string).collect();
    StackError::new(
        "session_busy",
        format!("{} command(s) are still executing in this session, so `{operation}` would stop services under them", running.len()),
    )
    .hint(format!(
        "wait for the stack process(es) running them (pid {}) to finish, then retry `stack {operation}`; `stack down` stops the services anyway, and those commands lose them",
        pids.join(", ")
    ))
    .details(running)
}

/// A note when this checkout's running session was started from a configuration other than
/// `report` (such as an edited `[env]`). `inspect` reads the record without taking a lock.
pub fn stale_session(ctx: &Ctx, report: &Report) -> Option<String> {
    let session = load(ctx).ok()??;
    (!same_config(&session, report)).then(|| {
        "the running services were started from a different configuration; `stack up` restarts them with this one".to_string()
    })
}

/// A kept service must still have every port it launched with, even when its
/// primary is pinned. Older sessions without a record of a preset's further
/// ports cannot establish that match.
fn same_config(session: &Session, report: &Report) -> bool {
    session.secondary_ports == report.secondary_ports && same_digest(session, report)
}

/// When only preset ports changed, determine whether any live service owns one of them.
fn running_ports_changed(ctx: &Ctx, session: &Session, report: &Report) -> bool {
    listing(ctx, report).iter().filter(|d| supervised(d)).any(|d| {
        let Some(service) = report.stack.services.get(&d.name) else { return true };
        if d.port != report.ports.get(&d.name).copied() {
            return true;
        }
        let Some(preset) = service.value.preset.as_deref().and_then(Preset::find) else { return false };
        preset.ports(&d.name, &session.secondary_ports) != preset.ports(&d.name, &report.secondary_ports)
    })
}

/// Whether the configuration and primary ports match. Tasks are no part
/// of it: they change what `stack run` runs, never a service. A session recorded by an earlier
/// release, whose digest included the tasks, still counts while nothing else changed.
///
/// The lock counts without what is the old supervisor's alone (the pin Stack 0.1.23 and earlier
/// added for it) and without who last wrote it, so `stack compile` dropping that pin leaves a
/// running session current. Records whose digest
/// was taken over the lock file as it was (before this) are accepted too.
fn same_digest(session: &Session, report: &Report) -> bool {
    session.config_digest == config_digest(report)
        || [(true, true), (false, false), (true, false)]
            .into_iter()
            .any(|(with_tasks, normalized)| session.config_digest == digest_of(report, with_tasks, normalized))
}

/// A launch and every verification use the lock snapshot that selected their binaries,
/// even if an editor replaces stack.lock between planning and recording the session.
fn config_digest(report: &Report) -> &str {
    report.config_digest.get_or_init(|| digest_of(report, false, true))
}

fn digest_of(report: &Report, with_tasks: bool, normalized: bool) -> String {
    let mut stack = serde_json::to_value(&report.stack).expect("composed stack serializes");
    if !with_tasks {
        if let Some(stack) = stack.as_object_mut() {
            stack.remove("tasks");
            if let Some(Value::Array(overrides)) = stack.get_mut("overrides") {
                overrides.retain(|o| o["kind"] != "tasks");
            }
        }
    } else if let Some(Value::Object(tasks)) = stack.get_mut("tasks") {
        // As Stack 0.1.22 wrote them: an empty `services` was left out.
        for task in tasks.values_mut() {
            if let Some(value) = task.get_mut("value").and_then(Value::as_object_mut) {
                if value.get("services").is_some_and(|s| s.as_array().is_some_and(Vec::is_empty)) {
                    value.remove("services");
                }
            }
        }
    }
    let mut config =
        json!({ "lock": if normalized { normalized_lock_digest(report.native_lock.as_ref()) } else { report.lock_digest.clone() }, "stack": stack, "ports": report.ports });
    // Changing project policy needs fresh services. Invocation-only
    // filters don't change the digest. Keep the legacy digest byte for byte.
    if !report.security.is_default() {
        config["security"] = json!(report.security);
    }
    // Only when a service has a probe, so records written before probes existed stay current.
    if !report.identities.is_empty() {
        config["identities"] = json!(report.identities);
    }
    // Likewise only when present: stacks without implicit provider env keep their sessions.
    let python = report
        .versions
        .iter()
        .find(|v| v.kind == "tool" && v.name == "python")
        .and_then(|v| v.resolved.as_deref());
    let implicit = crate::runtime::env::implicit_env(&report.stack, python);
    if !implicit.is_empty() {
        config["implicit_env"] = json!(implicit);
    }
    sha256_hex(config.to_string().as_bytes())
}

fn verify_session(
    ctx: &Ctx,
    report: &Report,
    env: &IndexMap<String, String>,
    statuses: &[DaemonStatus],
    session: Option<&Session>,
    timings: &Timings,
) -> Vec<Check> {
    let mut checks = verify_all(&ctx.root, native_supervisor(ctx).as_deref(), report, env, statuses, timings);
    let mut bindings = None;
    let reason = match session {
        None => Some((ReasonCode::NotLaunched, NO_LAUNCH_RECORD)),
        Some(s) if s.launching => Some((
            ReasonCode::LaunchIncomplete,
            "`stack up` did not finish verifying this launch (its error says why); run `stack up` to keep waiting, or `stack down`",
        )),
        Some(s) if !same_config(s, report) => {
            Some((ReasonCode::ConfigChanged, "session configuration changed; run `stack up` to restart and verify it"))
        }
        _ => None,
    };
    for check in &mut checks {
        let changed_process = session
            .and_then(|s| s.services.get(&check.service))
            .is_some_and(|r| r.pid != check.pid);
        // A service that failed its own check says why (its process is gone, its port closed);
        // that the launched process is no longer there only adds to it. One that passed with a
        // process other than the launched one is the changed process.
        let process = match (&check.reason, changed_process) {
            (Some(own), true) => Some((
                check.reason_code.unwrap_or(ReasonCode::ProcessChanged),
                format!("{own}; the process `stack up` started is gone; run `stack up` to start it again"),
            )),
            (None, true) => Some((ReasonCode::ProcessChanged, "service process changed since launch; run `stack up`".into())),
            _ => None,
        };
        if let Some((code, reason)) = reason.map(|(code, why)| (code, String::from(why))).or(process) {
            check.ready = false;
            check.binding = None;
            check.identity = None;
            check.endpoints.clear();
            check.reason = Some(reason);
            check.reason_code = Some(code);
            let service = &report.stack.services[&check.service].value;
            let (bindings, inherited) = bindings.get_or_insert_with(|| (Bindings::new(report), inherited_env(report.clean_env)));
            check.withheld = bindings.withheld(&check.service, service, env, inherited);
            managed::withhold(check, report, service);
        }
        // A service that is not running leaves its port to whoever takes it. Said here, where
        // the reader is deciding what to do, rather than only when `stack up` is refused.
        if let Some(conflict) = (!check.ready).then(|| foreign_listener(ctx, report, statuses, &check.service)).flatten() {
            let holder = conflict.holder.map_or_else(|| "another program".to_string(), |h| format!("another program (pid {} `{}`)", h.pid, h.command));
            let way_out = if conflict.pinned { "stop that program first" } else { "stop that program first, or run `stack up --reassign-ports`" };
            let note = format!("{holder} is now listening on its port {}: {way_out}", conflict.port);
            check.reason = Some(match check.reason.take() {
                Some(reason) => format!("{reason}; {note}"),
                None => note,
            });
        }
        let watch = &report.stack.services[&check.service].value.watch;
        let started = session.and_then(|s| s.services.get(&check.service)).and_then(|r| r.started_at_ms);
        if let (false, Some(started)) = (watch.is_empty(), started) {
            (check.changed_since_start, check.watch_incomplete) = changed_since(&ctx.root, watch, started);
        }
    }
    checks
}

/// Most changed files a check names; the first are enough to act on.
const CHANGED_LIMIT: usize = 5;
/// Most directory entries examined per check, so a huge tree cannot stall every command
/// (checks run under the lifecycle lock).
const WATCH_SCAN_LIMIT: usize = 20_000;

/// Files under `watch` (relative to `root`) modified after `started_at_ms`, in the order
/// found, and whether the scan stopped at WATCH_SCAN_LIMIT entries before seeing everything.
/// Directories are walked recursively, skipping hidden entries and common build and
/// dependency directories, and never following symbolic links into directories.
pub(crate) fn changed_since(root: &Path, watch: &[String], started_at_ms: u64) -> (Vec<String>, bool) {
    let modified_after = |meta: &fs::Metadata| {
        meta.modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .is_some_and(|d| d.as_millis() > u128::from(started_at_ms))
    };
    let mut changed = Vec::new();
    let mut pending: Vec<PathBuf> = watch.iter().rev().map(|w| root.join(w)).collect();
    // Every entry seen counts, including skipped ones, so one wide directory cannot run long.
    let mut budget = WATCH_SCAN_LIMIT;
    while let Some(path) = pending.pop() {
        if changed.len() >= CHANGED_LIMIT {
            return (changed, false);
        }
        let Ok(meta) = fs::metadata(&path) else { continue };
        if !meta.is_dir() {
            if modified_after(&meta) {
                let shown = path.strip_prefix(root).unwrap_or(&path);
                changed.push(shown.display().to_string());
            }
            continue;
        }
        let Ok(entries) = fs::read_dir(&path) else { continue };
        let mut children = Vec::new();
        for entry in entries {
            if budget == 0 {
                return (changed, true);
            }
            budget -= 1;
            let Ok(entry) = entry else { continue };
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with('.') || matches!(name.as_ref(), "node_modules" | "target" | "__pycache__") {
                continue;
            }
            // A link to a directory could loop; a link to a file is checked like a file.
            if entry.file_type().is_ok_and(|t| t.is_symlink()) && entry.path().is_dir() {
                continue;
            }
            children.push(entry.path());
        }
        children.sort();
        pending.extend(children.into_iter().rev());
    }
    (changed, false)
}

/// An execution is registered under the lifecycle lock and removed at command completion.
/// A crashed coordinator is ignored by GC through its PID, without a background heartbeat.
/// One whose removal cannot have the lock in time leaves a [`Completion`] instead.
pub struct ExecutionGuard {
    root: PathBuf,
    state: PathBuf,
    session_id: String,
    token: String,
    released: bool,
}

impl ExecutionGuard {
    /// Forget this execution: in its session under the project lock, or, when another command
    /// holds the lock, by a completion record for the next lifecycle command. An error means
    /// the execution may still be recorded, keeping the session busy while this process lives.
    fn release(&mut self) -> Result<()> {
        if std::mem::replace(&mut self.released, true) {
            return Ok(());
        }
        let _timings = Timings::new("release");
        let _grace = crate::process::grace_scope(RECORD_GRACE);
        let ctx = Ctx {
            root: self.root.clone(),
            cache: PathBuf::new(),
            state: self.state.clone(),
            data: PathBuf::new(),
        };
        let completed_at = now();
        // The lock is waited for briefly whatever the call's deadline: an expired one still
        // gets the chance, and none (a CLI `exec` without `--timeout`) never waits unbounded.
        // Shared, without passing the gate, and with the write lock: other commands may be
        // planning or finishing too, and one waiting to change the project waits for this.
        let locked = {
            let _bound = crate::process::deadline_scope(Some(Instant::now() + RELEASE_GRACE));
            crate::state::project_lock_shared(&ctx.state, &ctx.root, false)
                .and_then(|project| crate::state::project_write_lock(&ctx.state, &ctx.root).map(|write| (project, write)))
        };
        let _guard = match locked {
            Ok(guard) => guard,
            // Another command holds the lock past RELEASE_GRACE: the next lifecycle command
            // applies this record.
            Err(e) if e.code == "lock_busy" => {
                let completion = Completion { session: self.session_id.clone(), token: self.token.clone(), pid: std::process::id(), completed_at };
                let path = completions_dir(&ctx.state, &ctx.root).join(format!("{}.json", self.token));
                return write_json(&path, &completion);
            }
            Err(e) => return Err(e),
        };
        // No session, or another generation's: nothing of this execution is recorded.
        let Some(mut session) = load(&ctx)? else {
            return Ok(());
        };
        if session.id != self.session_id {
            return Ok(());
        }
        session.active_executions.shift_remove(&self.token);
        // A `renew` that took the lock while this waited for it may have renewed later.
        if let Some(lease) = session.lease.as_mut() {
            lease.renewed_at = lease.renewed_at.max(completed_at);
        }
        save_executions(&ctx, &session)
    }
}

impl Drop for ExecutionGuard {
    fn drop(&mut self) {
        if let Err(e) = self.release() {
            crate::diagnostic!("stack: {}", unreleased(&e));
        }
    }
}

/// What a failed release means for the caller.
pub fn unreleased(e: &StackError) -> String {
    format!("this command is still recorded as running ({e}); `up` and `restart` report session_busy while this process lives, and `stack down` clears it")
}

impl ExecPlan {
    /// Forget the execution now, before reporting the command's result: an error says the
    /// session may still record it.
    pub fn finish(&mut self) -> Result<()> {
        let released = self.execution.as_mut().map_or(Ok(()), ExecutionGuard::release);
        let unregistered = self.command.as_mut().map_or(Ok(()), commands::Registration::finish);
        released.and(unregistered)
    }

    /// Have the next process this thread spawns recorded as this plan's command.
    pub fn record_spawn(&self) -> Option<crate::process::SpawnHook> {
        self.command.as_ref().map(commands::Registration::record_next_spawn)
    }

    /// Start the planned command (run in `root` unless the plan names its own directory) with
    /// `run`, given a command built from the plan and what is left of `timeout` (counted from
    /// the start of planning, as this thread's deadline counts it). A task's script the kernel calls busy is
    /// started again, with a command built anew (see [`crate::runtime::task::retry_busy`]):
    /// when the time runs out, or the call is cancelled, before it could be, that is
    /// `timed_out` (`cancelled` without a timeout) and nothing ran (`raise` says how to give it
    /// more time). Otherwise the outcome is `run`'s.
    pub fn start<T>(
        &self,
        root: &Path,
        timeout: Option<Duration>,
        raise: &str,
        mut run: impl FnMut(&mut Command, Option<Duration>) -> std::io::Result<T>,
    ) -> Result<std::io::Result<T>> {
        let budget = timeout.map(crate::process::bounded);
        let outcome = if budget.is_some_and(|left| left.is_zero()) {
            None
        } else if self.task_script.is_some() {
            crate::runtime::task::retry_busy(budget, |left| run(&mut self.command_in(root), left))
        } else {
            Some(run(&mut self.command_in(root), budget))
        };
        match outcome {
            // The deadline passed during admission, or while waiting to retry a busy script.
            Some(Err(e)) if e.get_ref().is_some_and(|e| e.is::<crate::process::LaunchExpired>()) => {}
            Some(result) => return Ok(result),
            None => {}
        }
        Err(match timeout {
            Some(timeout) => not_started(timeout, raise),
            None => StackError::new("cancelled", "stack was cancelled before the task's script could start; nothing ran"),
        })
    }

    /// The planned command, not yet started. Stack's own environment is inherited as raw
    /// bytes (`std::env::vars` panics on values that are not Unicode), less what the plan
    /// removes, with the plan's on top.
    fn command_in(&self, root: &Path) -> Command {
        let mut command = Command::new(&self.program);
        crate::security::base(&mut command, self.clean_env);
        for var in &self.removed {
            command.env_remove(var);
        }
        command.args(&self.args).envs(&self.env).current_dir(self.dir.as_deref().unwrap_or(root));
        command
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

pub(crate) fn normalized_lock_digest(lock: Option<&crate::runtime::lock::Lock>) -> String {
    lock.map(|lock| sha256_hex(crate::runtime::lock::content(lock).as_bytes())).unwrap_or_default()
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod native_records;
