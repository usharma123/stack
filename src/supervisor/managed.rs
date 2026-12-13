//! Private runtime inputs for one spawn. The persisted service definition
//! contains just the policy and the verified generations of its direct dependencies.
use super::{Live, Server, ServiceSpec};
use crate::process::Redactor;
use crate::security::auth;
use crate::security::Kind;
use indexmap::IndexMap;
use std::io::{self, Write};
use std::path::Path;
use std::process::{Command, Stdio};

pub(super) const ARG: &str = "auth-record=";

/// What the supervisor needs after launch. The probe environment is
/// discarded at readiness. Restarts never reuse plaintext or a verifier.
pub(super) struct Owner {
    pub generation: String,
    pub socket: Option<crate::security::socket::Directory>,
}

pub(super) struct Launch {
    pub spec: ServiceSpec,
    pub probe_env: IndexMap<String, String>,
    pub own: Option<Owner>,
    pub redactor: Redactor,
}

pub(super) fn prepare(dir: &Path, name: &str, s: &ServiceSpec, live: &IndexMap<String, Live>) -> io::Result<Launch> {
    let mut spec = s.clone();
    let mut probe_env = s.env.clone();
    let mut redactor = Redactor::default();
    for (dependency, generation) in &s.endpoint_grants {
        let service = live
            .get(dependency)
            .filter(|l| l.status == "running" && l.stopping.is_none())
            .ok_or_else(|| io::Error::other("managed dependency stopped before launch"))?;
        if service.own.as_ref().map(|owner| owner.generation.as_str()) != Some(generation.as_str()) {
            return Err(io::Error::other("managed dependency changed before launch"));
        }
        let binding = auth::for_process(dir, dependency, generation, &service.process)?;
        binding.redact(&mut redactor);
        probe_env.extend(binding.bindings(true));
        // A preset server needs no client credentials. Its declared check
        // can use its verified dependencies and the preset's own binding.
        if s.managed.is_none() {
            spec.env.extend(binding.bindings(true));
        }
    }
    let own = if let Some(endpoint) = s.managed {
        auth::clear(dir, name)?;
        let creds = auth::create(dir, name, endpoint, s.port)?;
        let path = creds.file.to_str().ok_or_else(|| io::Error::other("authentication needs a UTF-8 state directory"))?;
        spec.argv.push(format!("{ARG}{path}"));
        creds.redact(&mut redactor);
        probe_env.extend(creds.bindings(true));
        Some(Owner { generation: creds.generation().into(), socket: creds.socket })
    } else {
        None
    };
    Ok(Launch { spec, probe_env, own, redactor })
}

pub(super) fn args(server: &Server, dir: &Path, port: u16, record: &Path) -> Result<Vec<String>, String> {
    let creds = auth::load(record).map_err(|_| "missing or invalid local credentials for this launch")?;
    if creds.endpoint.kind.preset() != server.preset.name() || creds.port != port {
        return Err("local credential binding does not match this preset".into());
    }
    let data = dir.to_str().ok_or("managed data directory is not UTF-8")?;
    let access = creds.access_path();
    let access = access.to_str().ok_or("managed access path is not UTF-8")?;
    let port = port.to_string();
    let args: Vec<String> = match creds.endpoint.kind {
        Kind::Postgres => {
            let keys = creds.scram.as_ref().ok_or("missing SCRAM keys")?;
            install_verifier(server, data, &keys.verifier(), creds.generation())?;
            let (host, sockets) = match &creds.socket {
                Some(socket) => ("", socket.path.to_str().ok_or("socket directory is not UTF-8")?),
                None => ("127.0.0.1", ""),
            };
            [
                "-D",
                data,
                "-p",
                &port,
                "-h",
                host,
                "-k",
                sockets,
                "-c",
                "unix_socket_permissions=0700",
                "-c",
                "password_encryption=scram-sha-256",
                "-c",
                &format!("hba_file={access}"),
            ]
            .into_iter()
            .map(str::to_owned)
            .collect()
        }
        Kind::Redis => {
            let mut args: Vec<String> = ["--dir", data, "--appendonly", "yes", "--aclfile", access].into_iter().map(str::to_owned).collect();
            if let Some(socket) = &creds.socket {
                args.extend(
                    ["--port", "0", "--unixsocket", socket.socket().to_str().ok_or("socket path is not UTF-8")?, "--unixsocketperm", "700"]
                        .map(str::to_owned),
                );
            } else {
                args.extend(["--bind", "127.0.0.1", "--port", &port].map(str::to_owned));
            }
            args
        }
    };
    Ok(args)
}

/// Single-user mode takes the cluster lock and opens no listener. Never
/// trust its exit code alone: require a row proving the new verifier was
/// committed. The proof string is not present verbatim in the input, and
/// neither SQL nor the standalone backend's transcript goes into logs.
fn install_verifier(server: &Server, data: &str, verifier: &str, generation: &str) -> Result<(), String> {
    let sql = format!(
        "ALTER ROLE postgres PASSWORD '{verifier}';\n\
         SELECT 'stack-' || '{generation}' FROM pg_catalog.pg_authid WHERE rolname = 'postgres' AND rolpassword = '{verifier}';\n"
    );
    let mut backend = Command::new(&server.binary)
        .args(["--single", "-D", data, "-c", "exit_on_error=on", "-c", "log_statement=none", "postgres"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("cannot start PostgreSQL for credential installation: {e}"))?;
    let wrote = backend.stdin.take().is_some_and(|mut stdin| stdin.write_all(sql.as_bytes()).is_ok());
    let output = backend.wait_with_output().map_err(|e| format!("cannot wait for PostgreSQL credential installation: {e}"))?;
    let marker = format!("stack-{generation}");
    if !wrote || !output.status.success() || !output.stdout.windows(marker.len()).any(|bytes| bytes == marker.as_bytes()) {
        return Err("PostgreSQL did not confirm the SCRAM verifier for this launch. Check the cluster and retry".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::preset::Preset;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn a_successful_exit_or_echoed_sql_is_not_a_confirmed_scram_verifier() {
        let tmp = tempfile::tempdir().unwrap();
        let server = Server { preset: Preset::Postgres, binary: tmp.path().join("backend") };
        let verify = |script: &str| {
            fs::write(&server.binary, format!("#!/bin/sh\n{script}\n")).unwrap();
            fs::set_permissions(&server.binary, fs::Permissions::from_mode(0o700)).unwrap();
            install_verifier(&server, "/unused", "fixture-only", "current-generation")
        };
        for script in [
            "cat",
            "cat >/dev/null; echo 'stack-previous-generation'",
            "cat >/dev/null; echo 'stack-current-generation' >&2",
            "cat >/dev/null; echo 'stack-current-generation'; exit 1",
        ] {
            let error = verify(script).unwrap_err();
            assert!(!error.contains("fixture-only"));
        }
        // Verify that the query and verifier arrived on stdin, never argv.
        verify(
            r#"case "$*" in *fixture-only*|*current-generation*) exit 3 ;; esac
input=$(cat)
case "$input" in *'ALTER ROLE postgres'*'fixture-only'*'pg_catalog.pg_authid'*'fixture-only'*) echo stack-current-generation ;; esac"#,
        )
        .unwrap();
    }
}
