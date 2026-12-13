//! Environment shared by command planning, local probes, fnox and execution.
//! Never edit the server's environment. MCP calls may use different policies.

pub(crate) mod auth;
pub(crate) mod socket;

use std::ffi::OsStr;
use std::process::Command;

// PATH is composed by the native runtime from project tools and the caller's
// search path. It is always supplied by the plan, never inherited implicitly.
const CLEAN_KEYS: &[&str] = &[
    "HOME",
    "TMPDIR",
    "USER",
    "LOGNAME",
    "SHELL",
    "TERM",
    "COLORTERM",
    "NO_COLOR",
    "CI",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "LC_COLLATE",
    "TZ",
    "XDG_CACHE_HOME",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
    "XDG_CONFIG_HOME",
    "STACK_STATE_DIR",
    "STACK_CACHE_DIR",
    "STACK_DATA_DIR",
];

pub(crate) fn inherit(key: &OsStr, clean: bool) -> bool {
    !clean || key.to_str().is_some_and(|k| CLEAN_KEYS.contains(&k))
}

/// Apply before removing withheld keys or adding the project's environment.
/// Preserve Unix bytes even when the caller's values are not UTF-8.
pub(crate) fn base(command: &mut Command, clean: bool) {
    if clean {
        command.env_clear();
    }
    for (key, value) in std::env::vars_os() {
        // An earlier shell export is never an implicit grant, including
        // in a checkout with legacy endpoints. Keep raw Unix bytes.
        if auth::contains_password(&value.to_string_lossy()) {
            command.env_remove(&key);
        } else if clean && inherit(&key, true) {
            command.env(key, value);
        }
    }
}

use crate::compose::Composed;
use crate::error::{Result, StackError};
use crate::manifest::{LocalEndpoints, Security, Service};
use crate::project::VersionReport;
use serde::{Deserialize, Serialize};

#[derive(Debug, Copy, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Kind {
    Postgres,
    Redis,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub(crate) struct Managed {
    pub kind: Kind,
    pub mode: LocalEndpoints,
}

impl Security {
    pub(crate) fn is_default(&self) -> bool {
        !self.clean_env && self.local_endpoints == LocalEndpoints::Legacy
    }

    pub fn transport(&self, service: &Service) -> Option<&'static str> {
        match self.endpoint(service)?.mode {
            LocalEndpoints::Auth => Some("authenticated loopback TCP"),
            LocalEndpoints::Uds => Some("authenticated Unix socket, TCP disabled"),
            LocalEndpoints::Legacy => None,
        }
    }

    pub(crate) fn endpoint(&self, service: &Service) -> Option<Managed> {
        if self.local_endpoints == LocalEndpoints::Legacy {
            return None;
        }
        let kind = match service.preset.as_deref()? {
            "postgres" => Kind::Postgres,
            "redis" => Kind::Redis,
            _ => return None,
        };
        Some(Managed { kind, mode: self.local_endpoints })
    }

    pub(crate) fn owns(&self, stack: &Composed, key: &str) -> bool {
        self.local_endpoints != LocalEndpoints::Legacy
            && stack.services.values().any(|e| self.endpoint(&e.value).is_some_and(|m| m.kind.owns(key)))
    }

    pub(crate) fn uds(&self, service: &Service) -> bool {
        self.local_endpoints == LocalEndpoints::Uds && self.endpoint(service).is_some()
    }
}

impl Kind {
    /// These settings can redirect an otherwise verified client or leave a
    /// password from a different checkout in the new process.
    pub(crate) fn owns(self, key: &str) -> bool {
        match self {
            Self::Postgres => key == "DATABASE_URL" || key.starts_with("PG"),
            Self::Redis => matches!(key, "REDIS_URL" | "REDIS_SOCKET") || key.starts_with("REDISCLI_") || key.starts_with("VALKEYCLI_"),
        }
    }

    pub(crate) fn preset(self) -> &'static str {
        match self {
            Self::Postgres => "postgres",
            Self::Redis => "redis",
        }
    }

    fn version(self, name: &str, v: &str, resolved: bool) -> Result<()> {
        // The native "7" request also resolves to Valkey 8.1. Check
        // the actual pin independently, including on frozen operations.
        let ok = !resolved && v == "latest"
            || match self {
                Self::Postgres => v.split('.').next().is_some_and(|n| matches!(n, "17" | "18")),
                Self::Redis => (!resolved && matches!(v, "7" | "8")) || v.starts_with("8.1."),
            };
        if !ok {
            let supported = match self {
                Self::Postgres => "PostgreSQL 17 or 18",
                Self::Redis => "Valkey 8.1",
            };
            return Err(StackError::new("invalid_service", format!("services.{name}: local authentication requires {supported}, got {v:?}")));
        }
        Ok(())
    }
}

/// Reject incompatible definitions before resolving pins or changing a session.
pub(crate) fn validate(policy: Security, stack: &Composed) -> Result<()> {
    if policy.local_endpoints == LocalEndpoints::Legacy {
        return Ok(());
    }
    let mut managed = false;
    for (name, e) in &stack.services {
        let service = &e.value;
        let Some(endpoint) = policy.endpoint(service) else {
            if let Some(preset) = &service.preset {
                return Err(StackError::new(
                    "invalid_service",
                    format!("services.{name}: {preset} cannot use security.local_endpoints. Only the postgres and redis presets support it"),
                ));
            }
            continue;
        };
        managed = true;
        if let Some(v) = &service.version {
            endpoint.kind.version(name, v, false)?;
        }
        if endpoint.mode == LocalEndpoints::Uds && service.ready_port.is_some() {
            return Err(StackError::new(
                "invalid_service",
                format!("services.{name}.ready_port requires TCP, disabled by security.local_endpoints = \"uds\""),
            ));
        }
        for (other, _) in stack.services.iter().filter(|(_, e)| e.value.run.is_some()) {
            let vars = crate::runtime::env::service_urls(other, None, 0, &Default::default());
            if let Some((key, _)) = vars.into_iter().find(|(key, _)| endpoint.kind.owns(key)) {
                return Err(StackError::new(
                    "invalid_service",
                    format!("services.{other} would set {key}, reserved by the managed {} endpoint of '{name}'", endpoint.kind.preset()),
                )
                .hint("choose a different name for the custom service"));
            }
        }
        if let Some((key, binding)) = stack.env.iter().find(|(k, _)| endpoint.kind.owns(k)) {
            return Err(StackError::new(
                "invalid_env",
                format!("env.{key} ({}) conflicts with the managed {} endpoint of '{name}'", binding.origin, endpoint.kind.preset()),
            )
            .hint("remove the override and use the verified connection variables inside the task or command"));
        }
    }
    if !managed {
        return Err(StackError::new(
            "invalid_service",
            "security.local_endpoints requires a postgres or redis preset. Custom run services keep their own listeners",
        ));
    }
    Ok(())
}

pub(crate) fn validate_pins(policy: Security, stack: &Composed, versions: &[VersionReport]) -> Result<()> {
    for (name, e) in &stack.services {
        if let Some(endpoint) = policy.endpoint(&e.value) {
            let pin = versions.iter().find(|v| v.kind == "service" && *name == v.name).and_then(|v| v.resolved.as_deref());
            endpoint.kind.version(name, pin.unwrap_or("no pin"), true)?;
        }
    }
    Ok(())
}
