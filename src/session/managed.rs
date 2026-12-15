//! Match one process and its private record before using its credentials.
//! The command plan keeps the successful check's binding in memory, never
//! re-reads a later generation to build the environment, and serializes only
//! the password-free variables.
use super::{same_path, Check, DaemonStatus, Identity, ReasonCode, Report, VerifiedService};
use crate::manifest::{LocalEndpoints, Service};
use crate::process::Redactor;
use crate::security::{auth, Kind};
use crate::supervisor::{self, Proc};
use indexmap::IndexMap;
use std::path::Path;
use std::process::Command;

#[derive(Clone, Debug)]
pub(crate) struct Binding {
    pub creds: auth::Credentials,
    pub process: Proc,
}

impl super::ExecPlan {
    /// Protect managed passwords on plain CLI stdout and stderr. Other
    /// commands keep their direct terminal and stream semantics.
    pub fn start_cli<T>(
        &self,
        root: &Path,
        timeout: Option<std::time::Duration>,
        mut run: impl FnMut(&mut Command, Option<std::time::Duration>) -> std::io::Result<T>,
    ) -> crate::error::Result<std::io::Result<T>> {
        let mut mask = Redactor::default();
        for binding in self.checks.iter().filter_map(|c| c.binding.as_ref()) {
            binding.creds.redact(&mut mask);
        }
        if mask.is_empty() {
            return self.start(root, timeout, "raise --timeout", run);
        }
        self.start(root, timeout, "raise --timeout", |command, left| {
            crate::process::filter_output(command, &mask, |cmd| run(cmd, left.map(crate::process::bounded)))
        })
    }
}

type Failure = (ReasonCode, String);

fn failed(why: impl std::fmt::Display) -> Failure {
    (ReasonCode::ProbeFailed, format!("cannot verify the managed endpoint: {why}. Run `stack restart <service>` to renew it"))
}

fn binding(dir: &Path, report: &Report, name: &str, expected: Option<&DaemonStatus>, allow_starting: bool) -> Result<Binding, Failure> {
    let endpoint = report.security.endpoint(&report.stack.services[name].value).ok_or_else(|| failed("no endpoint policy"))?;
    let port = report.ports.get(name).copied().ok_or_else(|| failed("no port assigned"))?;
    let state =
        supervisor::read_state(dir).map_err(|_| failed("unreadable supervisor state"))?.ok_or_else(|| failed("missing supervisor state"))?;
    let i = state.services.get(name).ok_or_else(|| failed("missing service record"))?;
    if i.status != "running" && !(allow_starting && i.status == "starting") {
        return Err(failed("service is not running"));
    }
    let process = i.live().ok_or_else(|| failed("supervised process is gone"))?;
    if i.port != port || expected.is_some_and(|s| s.pid != Some(process.pid) || s.port != Some(port)) {
        return Err(failed("supervised process or port changed"));
    }
    let generation = i.generation.as_deref().ok_or_else(|| failed("no authenticated generation"))?;
    let creds = auth::for_process(dir, name, generation, &process).map_err(|_| failed("missing, unsafe or mismatched credentials"))?;
    if !creds.matches(name, endpoint, port) {
        return Err(failed("credential binding does not match this service, port or transport"));
    }
    let data = i.data_dir.as_deref().and_then(Path::to_str).ok_or_else(|| failed("no data directory"))?;
    let reported = crate::wire::managed::data_dir(&creds, &process).map_err(failed)?;
    if !same_path(&reported, data) || expected.is_some_and(|s| s.data_dir.as_deref() != Some(data)) {
        return Err((ReasonCode::WrongInstance, "authenticated server reported a different data directory".into()));
    }
    Ok(Binding { creds, process })
}

pub(super) fn verify(
    root: &Path,
    dir: Option<&Path>,
    report: &Report,
    name: &str,
    status: Option<&DaemonStatus>,
    env: &IndexMap<String, String>,
    declared: &indexmap::IndexSet<&str>,
) -> Result<VerifiedService, Failure> {
    let service = &report.stack.services[name].value;
    let port = report.ports.get(name).copied();
    if report.security.endpoint(service).is_some() {
        let status = super::running(port, status)?;
        let b = binding(dir.ok_or_else(|| failed("no native supervisor"))?, report, name, Some(status), false)?;
        return Ok(VerifiedService { identity: Identity::Instance, binding: Some(b), server_encoding: None });
    }
    let token = report.identities.get(name).map(String::as_str);
    let access = if service.identity.is_some() { Some(Access::for_service(dir, report, name, false)?) } else { None };
    super::verify_one_in(root, dir.map(|p| (p, name)), service, port, status, env, token, declared, report.clean_env, access.as_ref())
        .map(|(identity, server_encoding)| VerifiedService { identity, binding: None, server_encoding })
}

fn restricted(report: &Report, key: &str, value: &str) -> bool {
    report.security.owns(&report.stack, key) || auth::contains_password(value)
}

/// Persistent service environments never include our generated passwords,
/// including an inherited shell export from a different checkout.
pub(super) fn strip_spec(report: &Report, env: &mut IndexMap<String, String>) {
    env.retain(|k, v| !restricted(report, k, v));
}

#[derive(Default)]
pub(super) struct Access {
    grants: Vec<Binding>,
    pub redactor: Redactor,
    removed: Vec<String>,
}

impl Access {
    /// Server, setup and probes inherit only *direct*, verified connections.
    /// Only a readiness probe can additionally use the service's own binding.
    pub(super) fn for_service(dir: Option<&Path>, report: &Report, name: &str, ready: bool) -> Result<Self, Failure> {
        let mut access = Self::default();
        if report.security.local_endpoints == LocalEndpoints::Legacy {
            return Ok(access);
        }
        let dir = dir.ok_or_else(|| failed("missing native supervisor"))?;
        let service = &report.stack.services[name].value;
        for dependency in service.depends_on.iter().map(String::as_str).chain(ready.then_some(name)) {
            if report.security.endpoint(&report.stack.services[dependency].value).is_some() {
                let b = binding(dir, report, dependency, None, dependency == name)?;
                b.creds.redact(&mut access.redactor);
                access.grants.push(b);
            }
        }
        access.removed = super::inherited_env(report.clean_env).into_iter().filter(|(k, v)| restricted(report, k, v)).map(|(k, _)| k).collect();
        // Native composition renders the legacy client variables even if
        // absent in the caller. Remove those before overlaying any grants.
        for e in report.stack.services.values() {
            if let Some(m) = report.security.endpoint(&e.value) {
                access.removed.extend(keys(m.kind).iter().map(|k| k.to_string()));
            }
        }
        Ok(access)
    }

    pub(super) fn apply(&self, command: &mut Command) {
        for key in &self.removed {
            command.env_remove(key);
        }
        for b in &self.grants {
            command.envs(b.creds.bindings(true));
        }
    }

    pub(super) fn generations(&self) -> IndexMap<String, String> {
        self.grants.iter().map(|b| (b.creds.name.clone(), b.creds.generation().to_owned())).collect()
    }
}

fn keys(kind: Kind) -> &'static [&'static str] {
    match kind {
        Kind::Postgres => &["PGPASSWORD", "PGHOST", "PGPORT", "PGUSER", "PGDATABASE", "DATABASE_URL"],
        Kind::Redis => &["REDIS_URL", "REDISCLI_AUTH", "REDIS_SOCKET"],
    }
}

pub(super) fn withhold(check: &mut Check, report: &Report, service: &Service) {
    if let Some(m) = report.security.endpoint(service) {
        for &key in keys(m.kind) {
            if !check.withheld.iter().any(|k| k == key) {
                check.withheld.push(key.into());
            }
        }
    }
}

/// Remove inherited routing options even for a healthy managed service.
/// Poisoning of non-secret withheld keys is shared with legacy commands.
pub(super) fn plan(
    report: &Report,
    checks: &[Check],
    inherited: &IndexMap<String, String>,
    env: &mut IndexMap<String, String>,
    removed: &mut Vec<String>,
) {
    for (k, v) in inherited.iter().chain(env.iter()) {
        if restricted(report, k, v) && !removed.contains(k) {
            removed.push(k.clone());
        }
    }
    env.retain(|_, value| !auth::contains_password(value));
    // Keep generated, password-free legacy URLs for the normal poisoning
    // pass. All live endpoints below come from an authenticated check.
    for c in checks.iter().filter(|c| c.ready) {
        if let Some(b) = &c.binding {
            env.retain(|k, _| !b.creds.endpoint.kind.owns(k));
            env.extend(b.creds.bindings(true));
        }
    }
    removed.retain(|k| !env.contains_key(k));
}
