//! M1 local security foundation:
//! - opt-in per-checkout/session ephemeral authentication (Postgres SCRAM-SHA-256, Redis ACL)
//!   and `0700` Unix domain socket (UDS) bindings for Postgres and Redis;
//! - clean-room environment allowlist for `exec` and `run`;
//! - read-only host OS enforcement capability reporting for `stack doctor`.
//!
//! Credentials never enter `stack.lock`, `.config/mise/conf.d/stack.toml`, `session.json`,
//! `spec.json`, `state.json`, `ports.json`, `data.json`, or process `argv`. Ephemeral session
//! credentials live only in `<supervisor_dir>/auth/session-auth.json` (directory `0700`, file
//! `0600`), are rotated when services start/restart, and are removed on `stack down`.

use crate::error::{io_error, Result, StackError};
use crate::process::Redactor;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

/// Opt-in local endpoint mode for supported presets (Postgres, Redis).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalEndpoints {
    /// Default: unauthenticated loopback TCP (`127.0.0.1`), keeping full compatibility with
    /// existing callers and workflows.
    #[default]
    Legacy,
    /// Ephemeral per-session authentication on loopback TCP (`127.0.0.1`):
    /// Postgres `scram-sha-256`, Redis `ACL` (`--aclfile` with SHA-256 hash).
    Auth,
    /// Per-checkout `0700` Unix domain sockets with ephemeral per-session authentication and no
    /// TCP listener for Postgres and Redis. Isolates other local OS users via directory/socket
    /// permissions; same-UID processes still require ephemeral auth (or M2 OS sandboxing).
    Uds,
}

impl LocalEndpoints {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Legacy => "legacy",
            Self::Auth => "auth",
            Self::Uds => "uds",
        }
    }

    pub fn is_authenticated(self) -> bool {
        matches!(self, Self::Auth | Self::Uds)
    }

    pub fn is_uds(self) -> bool {
        matches!(self, Self::Uds)
    }

    /// Presets that support opt-in local auth and UDS in M1.
    pub fn supports_preset(preset: Option<&str>) -> bool {
        matches!(preset, Some("postgres" | "redis"))
    }
}

/// Resolved `[security]` settings from `stack.toml`. Project-only (bundles cannot set it).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecurityPolicy {
    #[serde(default)]
    pub local_endpoints: LocalEndpoints,
    #[serde(default)]
    pub clean_env: bool,
}

// ---- cryptographic primitives (RFC 2104 / RFC 2898 / RFC 7677) ------------------------------

const SCRAM_ITERATIONS: u32 = 4096;

/// HMAC-SHA256 (RFC 2104), using the `sha2` crate already in Cargo.toml.
pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut k = [0u8; 64];
    if key.len() > 64 {
        let digest = Sha256::digest(key);
        k[..32].copy_from_slice(&digest);
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= k[i];
        opad[i] ^= k[i];
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(data);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    let out = outer.finalize();
    let mut res = [0u8; 32];
    res.copy_from_slice(&out);
    res
}

/// PBKDF2-HMAC-SHA256 (RFC 2898) for a 32-byte derived key (dkLen = 32, block 1).
pub fn pbkdf2_hmac_sha256(password: &[u8], salt: &[u8], iterations: u32) -> [u8; 32] {
    let mut block = Vec::with_capacity(salt.len() + 4);
    block.extend_from_slice(salt);
    block.extend_from_slice(&1u32.to_be_bytes());
    let mut u = hmac_sha256(password, &block);
    let mut acc = u;
    for _ in 1..iterations {
        u = hmac_sha256(password, &u);
        for (a, b) in acc.iter_mut().zip(u.iter()) {
            *a ^= *b;
        }
    }
    acc
}

const B64_STD: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const B64_URL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

pub fn base64_encode(bytes: &[u8]) -> String {
    b64_encode_table(bytes, B64_STD, true)
}

pub fn base64url_encode(bytes: &[u8]) -> String {
    b64_encode_table(bytes, B64_URL, false)
}

fn b64_encode_table(bytes: &[u8], table: &[u8; 64], pad: bool) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(table[((n >> 18) & 0x3f) as usize] as char);
        out.push(table[((n >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(table[((n >> 6) & 0x3f) as usize] as char);
        } else if pad {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(table[(n & 0x3f) as usize] as char);
        } else if pad {
            out.push('=');
        }
    }
    out
}

pub fn base64_decode(text: &str) -> Option<Vec<u8>> {
    let bytes = text.as_bytes();
    if !bytes.len().is_multiple_of(4) {
        return None;
    }
    let val = |b: u8| -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for chunk in bytes.chunks_exact(4) {
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        out.push((a << 2) | (b >> 4));
        if chunk[2] != b'=' {
            let c = val(chunk[2])?;
            out.push((b << 4) | (c >> 2));
            if chunk[3] != b'=' {
                let d = val(chunk[3])?;
                out.push((c << 6) | d);
            }
        } else if chunk[3] != b'=' {
            return None;
        }
    }
    Some(out)
}

pub fn random_bytes<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0u8; N];
    #[cfg(unix)]
    {
        use std::io::Read;
        fs::File::open("/dev/urandom")
            .and_then(|mut f| f.read_exact(&mut bytes))
            .map_err(|e| io_error("/dev/urandom", e))?;
    }
    #[cfg(not(unix))]
    {
        return Err(StackError::new("io", "random bytes require Unix /dev/urandom"));
    }
    Ok(bytes)
}

/// 256-bit ephemeral password encoded as 43 URL-safe base64url characters (no padding, no
/// quotes/delimiters, well above [`crate::secrets::MIN_CAPTURED_LEN`]).
pub fn generate_password() -> Result<String> {
    Ok(base64url_encode(&random_bytes::<32>()?))
}

/// PostgreSQL `SCRAM-SHA-256$4096:<b64salt>$<b64stored>:<b64server>` password verifier.
pub fn pg_scram_sha256_verifier(password: &str) -> Result<String> {
    let salt = random_bytes::<16>()?;
    let salted = pbkdf2_hmac_sha256(password.as_bytes(), &salt, SCRAM_ITERATIONS);
    let client_key = hmac_sha256(&salted, b"Client Key");
    let stored_key = Sha256::digest(client_key);
    let server_key = hmac_sha256(&salted, b"Server Key");
    Ok(format!(
        "SCRAM-SHA-256${SCRAM_ITERATIONS}:{}${}:{}",
        base64_encode(&salt),
        base64_encode(&stored_key),
        base64_encode(&server_key)
    ))
}

/// Redis ACL password hash (`#<sha256_hex>`), so the ACL file holds no plaintext password.
pub fn redis_acl_line(password: &str) -> String {
    let hash = crate::hash::sha256_hex(password.as_bytes());
    format!("user default on #{hash} ~* &* +@all\n")
}

// ---- ephemeral per-checkout session auth & UDS runtime store --------------------------------

/// Maximum usable `sockaddr_un.sun_path` bytes (excluding trailing NUL).
/// macOS `sun_path` is 104 bytes; Linux is 108 bytes.
#[cfg(target_os = "macos")]
pub const SUN_PATH_MAX_USABLE: usize = 103;
#[cfg(not(target_os = "macos"))]
pub const SUN_PATH_MAX_USABLE: usize = 107;

/// Longest filename Postgres or Redis creates inside a UDS runtime directory:
/// `.s.PGSQL.65535` (14 bytes) vs `redis.sock` (10 bytes).
const MAX_SOCKET_LEAF_LEN: usize = 15;

/// Ephemeral credentials and runtime socket metadata for one checkout's running services.
/// Deliberately redacts passwords in `Debug`.
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct SessionAuth {
    #[serde(default)]
    pub services: IndexMap<String, ServiceAuth>,
}

impl std::fmt::Debug for SessionAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let names: Vec<&str> = self.services.keys().map(String::as_str).collect();
        f.debug_struct("SessionAuth").field("services", &names).finish()
    }
}

/// One service's ephemeral local auth and optional UDS paths.
#[derive(Clone, Serialize, Deserialize)]
pub struct ServiceAuth {
    pub preset: String,
    pub mode: LocalEndpoints,
    pub password: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub socket_dir: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub socket_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_file: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bootstrap_file: Option<PathBuf>,
}

impl std::fmt::Debug for ServiceAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServiceAuth")
            .field("preset", &self.preset)
            .field("mode", &self.mode)
            .field("password", &"[redacted]")
            .field("socket_dir", &self.socket_dir)
            .field("socket_path", &self.socket_path)
            .field("config_file", &self.config_file)
            .finish()
    }
}

/// `<supervisor_dir>/auth`, mode `0700`.
pub fn auth_dir(supervisor_dir: &Path) -> PathBuf {
    supervisor_dir.join("auth")
}

fn session_auth_path(supervisor_dir: &Path) -> PathBuf {
    auth_dir(supervisor_dir).join("session-auth.json")
}

/// Read ephemeral session auth for `supervisor_dir`, or `None` when absent.
pub fn load_session_auth(supervisor_dir: &Path) -> Result<Option<SessionAuth>> {
    let path = session_auth_path(supervisor_dir);
    match fs::symlink_metadata(&path) {
        Ok(meta) if !meta.file_type().is_file() => {
            return Err(StackError::new("state_invalid", format!("{} is not a regular file", path.display())));
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io_error(path.display(), e)),
    }
    let bytes = fs::read(&path).map_err(|e| io_error(path.display(), e))?;
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|e| StackError::new("state_invalid", format!("{}: {e}", path.display())))
}

/// Ensure `dir` exists as a real (non-symlink) directory owned by the current effective user
/// with permissions `0700`.
#[cfg(unix)]
pub fn ensure_private_dir(dir: &Path) -> Result<()> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    if let Some(parent) = dir.parent() {
        fs::create_dir_all(parent).map_err(|e| io_error(parent.display(), e))?;
    }
    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if !meta.file_type().is_dir() {
                return Err(StackError::new("state_invalid", format!("{} is not a directory (refusing link or non-directory)", dir.display())));
            }
            // SAFETY: geteuid cannot fail.
            let me = unsafe { libc::geteuid() };
            if meta.uid() != me {
                return Err(StackError::new("state_invalid", format!("{} is owned by uid {}, not {me}", dir.display(), meta.uid())));
            }
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).map_err(|e| io_error(dir.display(), e))?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            fs::DirBuilder::new().mode(0o700).create(dir).map_err(|e| io_error(dir.display(), e))?;
        }
        Err(e) => return Err(io_error(dir.display(), e)),
    }
    Ok(())
}

/// Write `bytes` atomically to `path` with mode `0600` set before rename.
#[cfg(unix)]
pub fn write_private_file(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    ensure_private_dir(parent)?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent).map_err(|e| io_error(path.display(), e))?;
    tmp.as_file()
        .set_permissions(fs::Permissions::from_mode(0o600))
        .map_err(|e| io_error(path.display(), e))?;
    tmp.write_all(bytes).map_err(|e| io_error(path.display(), e))?;
    tmp.persist(path).map_err(|e| io_error(path.display(), e.error))?;
    Ok(())
}

/// Choose and create a `0700` Unix domain socket directory whose longest socket leaf fits
/// inside the OS `sun_path` limit (104 bytes on macOS, 108 on Linux).
///
/// Prefers `<state>/run/<checkout-key>`, falling back to `/tmp/st-<uid>-<key10>` when
/// `<state>` sits under a deep path (such as macOS temp directories).
#[cfg(unix)]
pub fn ensure_socket_dir(state: &Path, root: &Path) -> Result<PathBuf> {
    let key = crate::state::project_key(root);
    let preferred = state.join("run").join(&key);
    if fits_sun_path(&preferred) {
        ensure_private_dir(&preferred)?;
        return Ok(preferred);
    }
    // SAFETY: geteuid cannot fail.
    let euid = unsafe { libc::geteuid() };
    let fallback = PathBuf::from(format!("/tmp/st-{euid}-{}", &key[..10.min(key.len())]));
    if fits_sun_path(&fallback) {
        ensure_private_dir(&fallback)?;
        return Ok(fallback);
    }
    Err(StackError::new(
        "invalid_path",
        format!(
            "cannot place Unix domain sockets within the OS sun_path limit ({SUN_PATH_MAX_USABLE} bytes)"
        ),
    )
    .hint("set STACK_STATE_DIR to a shorter path, or use `[security] local_endpoints = \"auth\"` for authenticated loopback TCP"))
}

fn fits_sun_path(dir: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    // dir + "/" + MAX_SOCKET_LEAF_LEN <= SUN_PATH_MAX_USABLE
    dir.as_os_str().as_bytes().len() + 1 + MAX_SOCKET_LEAF_LEN <= SUN_PATH_MAX_USABLE
}

/// Generate/rotate ephemeral credentials and write `0600` server auth files for `names` that
/// use a supported preset (`postgres`, `redis`) when `mode` is `Auth` or `Uds`.
///
/// Services not in `names` keep their existing `ServiceAuth` entry so restarting one service
/// does not break another running service's credentials.
pub fn prepare_session_auth(
    state: &Path,
    root: &Path,
    supervisor_dir: &Path,
    mode: LocalEndpoints,
    services: &IndexMap<String, (Option<String>, u16)>,
    rotate_names: &[String],
) -> Result<Option<SessionAuth>> {
    if !mode.is_authenticated() {
        clear_auth(supervisor_dir);
        return Ok(None);
    }
    let dir = auth_dir(supervisor_dir);
    ensure_private_dir(&dir)?;
    let mut current = load_session_auth(supervisor_dir)?.unwrap_or_default();
    // Drop auth entries for services removed from the manifest.
    current.services.retain(|name, _| services.contains_key(name));

    let sock_dir = if mode.is_uds() {
        Some(ensure_socket_dir(state, root)?)
    } else {
        None
    };

    for (name, (preset, port)) in services {
        let Some(preset_name) = preset.as_deref().filter(|p| LocalEndpoints::supports_preset(Some(p))) else {
            current.services.shift_remove(name);
            continue;
        };
        let needs_new = rotate_names.contains(name)
            || current.services.get(name).is_none_or(|existing| {
                existing.mode != mode
                    || existing.preset != preset_name
                    || existing.config_file.as_ref().is_none_or(|p| !p.is_file())
            });
        if !needs_new {
            continue;
        }
        let password = generate_password()?;
        let entry = match preset_name {
            "postgres" => {
                let hba_path = dir.join(format!("{name}.pg_hba.conf"));
                let hba = match mode {
                    LocalEndpoints::Auth => {
                        "# Generated by stack (ephemeral session auth)\n\
                         host all postgres 127.0.0.1/32 scram-sha-256\n\
                         host all all 0.0.0.0/0 reject\n\
                         host all all ::/0 reject\n"
                    }
                    LocalEndpoints::Uds => {
                        "# Generated by stack (0700 UDS + ephemeral session auth)\n\
                         local all postgres scram-sha-256\n\
                         local all all reject\n"
                    }
                    LocalEndpoints::Legacy => unreachable!(),
                };
                write_private_file(&hba_path, hba.as_bytes())?;
                // Write only the salted SCRAM-SHA-256 verifier (never plaintext) to the
                // single-user bootstrap SQL file; `stack __preset` unlinks it after applying.
                let verifier = pg_scram_sha256_verifier(&password)?;
                let sql_path = dir.join(format!("{name}.pg_auth.sql"));
                let sql = format!("ALTER ROLE postgres WITH PASSWORD '{verifier}';\n");
                write_private_file(&sql_path, sql.as_bytes())?;
                let socket_path = sock_dir.as_ref().map(|d| d.join(format!(".s.PGSQL.{port}")));
                ServiceAuth {
                    preset: preset_name.into(),
                    mode,
                    password,
                    socket_dir: sock_dir.clone(),
                    socket_path,
                    config_file: Some(hba_path),
                    bootstrap_file: Some(sql_path),
                }
            }
            "redis" => {
                let acl_path = dir.join(format!("{name}.redis.acl"));
                write_private_file(&acl_path, redis_acl_line(&password).as_bytes())?;
                let socket_path = sock_dir.as_ref().map(|d| d.join("redis.sock"));
                ServiceAuth {
                    preset: preset_name.into(),
                    mode,
                    password,
                    socket_dir: sock_dir.clone(),
                    socket_path,
                    config_file: Some(acl_path),
                    bootstrap_file: None,
                }
            }
            _ => continue,
        };
        current.services.insert(name.clone(), entry);
    }

    if current.services.is_empty() {
        clear_auth(supervisor_dir);
        return Ok(None);
    }
    let bytes = serde_json::to_vec_pretty(&current).expect("session auth serializes");
    write_private_file(&session_auth_path(supervisor_dir), &bytes)?;
    Ok(Some(current))
}

/// Remove ephemeral session auth files and any UDS sockets created for this checkout.
pub fn clear_auth(supervisor_dir: &Path) {
    if let Ok(Some(auth)) = load_session_auth(supervisor_dir) {
        let mut sock_dirs = Vec::new();
        for s in auth.services.values() {
            if let Some(p) = &s.socket_path {
                let _ = fs::remove_file(p);
                let mut lock = p.as_os_str().to_os_string();
                lock.push(".lock");
                let _ = fs::remove_file(lock);
            }
            if let Some(d) = &s.socket_dir {
                if !sock_dirs.contains(d) {
                    sock_dirs.push(d.clone());
                }
            }
        }
        for d in sock_dirs {
            let _ = fs::remove_dir(&d);
        }
    }
    let _ = fs::remove_dir_all(auth_dir(supervisor_dir));
}

/// Overlay authenticated connection variables onto `env` for one preset service.
/// Only call for services being verified or already verified — never leak credentials into
/// unverified/withheld endpoints.
pub fn apply_service_auth_env(service_auth: &ServiceAuth, port: u16, env: &mut IndexMap<String, String>) {
    match (service_auth.preset.as_str(), service_auth.mode) {
        ("postgres", LocalEndpoints::Auth) => {
            let url = format!("postgresql://postgres:{}@127.0.0.1:{port}/postgres", service_auth.password);
            env.insert("DATABASE_URL".into(), url);
            env.insert("PGHOST".into(), "127.0.0.1".into());
            env.insert("PGPORT".into(), port.to_string());
            env.insert("PGUSER".into(), "postgres".into());
            env.insert("PGDATABASE".into(), "postgres".into());
            env.insert("PGPASSWORD".into(), service_auth.password.clone());
        }
        ("postgres", LocalEndpoints::Uds) => {
            if let Some(sock_dir) = &service_auth.socket_dir {
                let dir_str = sock_dir.to_string_lossy();
                let encoded = pct_encode_query(&dir_str);
                let url = format!(
                    "postgresql://postgres:{}@/postgres?host={encoded}&port={port}",
                    service_auth.password
                );
                env.insert("DATABASE_URL".into(), url);
                env.insert("PGHOST".into(), dir_str.into_owned());
                env.insert("PGPORT".into(), port.to_string());
                env.insert("PGUSER".into(), "postgres".into());
                env.insert("PGDATABASE".into(), "postgres".into());
                env.insert("PGPASSWORD".into(), service_auth.password.clone());
            }
        }
        ("redis", LocalEndpoints::Auth) => {
            let url = format!("redis://:{}@127.0.0.1:{port}", service_auth.password);
            env.insert("REDIS_URL".into(), url);
            env.insert("REDISCLI_AUTH".into(), service_auth.password.clone());
        }
        ("redis", LocalEndpoints::Uds) => {
            if let Some(sock_path) = &service_auth.socket_path {
                let path_str = sock_path.to_string_lossy();
                let url = format!("unix://:{}@{path_str}", service_auth.password);
                env.insert("REDIS_URL".into(), url);
                env.insert("REDIS_SOCKET".into(), path_str.into_owned());
                env.insert("REDISCLI_AUTH".into(), service_auth.password.clone());
            }
        }
        _ => {}
    }
}

/// Add all ephemeral session service passwords to `redactor` so captured command output and
/// `stack logs` never expose them.
pub fn add_auth_to_redactor(auth: &SessionAuth, redactor: &mut Redactor) {
    for (name, s) in &auth.services {
        let label = match s.preset.as_str() {
            "postgres" => "PGPASSWORD".to_string(),
            "redis" => "REDISCLI_AUTH".to_string(),
            _ => format!("STACK_AUTH_{}", name.to_ascii_uppercase().replace('-', "_")),
        };
        redactor.add(&label, s.password.as_bytes());
    }
}

/// Build a [`Redactor`] for all active ephemeral session credentials of `supervisor_dir`.
pub fn log_redactor(supervisor_dir: &Path) -> Option<Redactor> {
    let auth = load_session_auth(supervisor_dir).ok().flatten()?;
    let mut redactor = Redactor::default();
    add_auth_to_redactor(&auth, &mut redactor);
    (!redactor.is_empty()).then_some(redactor)
}

fn pct_encode_query(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

// ---- clean-room environment for `exec` / `run` ----------------------------------------------

/// Caller environment variables kept in `--clean-env` mode. Everything else (ambient secrets,
/// cloud credentials, `SSH_AUTH_SOCK`, `DOCKER_HOST`, `FNOX_*`, `STACK_OCI_*`, etc.) is dropped.
pub const CLEAN_ENV_ALLOWLIST: &[&str] = &[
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
    "MISE_DATA_DIR",
    "MISE_CACHE_DIR",
    "MISE_STATE_DIR",
];

/// Baseline environment collected from the current process when `--clean-env` is active:
/// only keys in [`CLEAN_ENV_ALLOWLIST`] are kept.
pub fn clean_base_env() -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    clean_base_env_from(std::env::vars_os())
}

pub fn clean_base_env_from(
    vars: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
) -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    vars.into_iter()
        .filter(|(k, _)| k.to_str().is_some_and(|name| CLEAN_ENV_ALLOWLIST.contains(&name)))
        .collect()
}

/// Apply an [`crate::session::ExecPlan`]'s environment to `command`, honouring `clean_env`.
/// When `clean_env` is true, the caller's environment is cleared and replaced with only
/// [`CLEAN_ENV_ALLOWLIST`] plus `plan_env` (minus `removed`).
pub fn configure_exec_env(
    command: &mut std::process::Command,
    plan_env: &IndexMap<String, String>,
    removed: &[String],
    clean_env: bool,
) {
    if clean_env {
        command.env_clear();
        for (k, v) in clean_base_env() {
            if !k.to_str().is_some_and(|name| removed.iter().any(|r| r == name)) {
                command.env(k, v);
            }
        }
        command.envs(plan_env);
    } else {
        for var in removed {
            command.env_remove(var);
        }
        command.envs(plan_env);
    }
}

// ---- read-only OS security capability probing for `stack doctor` ----------------------------

/// Read-only report of host OS primitives relevant to local endpoint isolation and future
/// lightweight OS sandboxing (M2). Performs no mounts, spawns, or state writes.
#[derive(Debug, Clone, Serialize)]
pub struct SecurityCapabilities {
    pub platform: &'static str,
    pub arch: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub os_release: Option<String>,
    pub local_auth_presets: &'static [&'static str],
    pub uds_supported: bool,
    pub uds_max_path_bytes: usize,
    pub uds_permission_limits: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub linux: Option<LinuxCapabilities>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub macos: Option<MacosCapabilities>,
}

#[derive(Debug, Clone, Serialize)]
pub struct LinuxCapabilities {
    pub landlock_abi: Option<i32>,
    pub landlock_fs: bool,
    pub landlock_tcp: bool,
    pub landlock_scope: bool,
    pub seccomp_supported: bool,
    pub pidfd_supported: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_user_namespaces: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub apparmor_restrict_unprivileged_userns: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MacosCapabilities {
    pub seatbelt_available: bool,
    pub seatbelt_deprecated: bool,
    pub pidfd_supported: bool,
    pub namespaces_supported: bool,
    pub platform_binary_env_hidden: bool,
}

impl SecurityCapabilities {
    /// Human-readable one-line summary for `stack doctor`.
    pub fn summary(&self) -> String {
        let mut parts = vec![
            format!("{} {}", self.platform, self.arch),
            format!("local auth (postgres, redis), UDS (max {}B path)", self.uds_max_path_bytes),
        ];
        if let Some(linux) = &self.linux {
            let ll = match linux.landlock_abi {
                Some(abi) => format!("landlock ABI v{abi} (fs={}, tcp={}, scope={})", linux.landlock_fs, linux.landlock_tcp, linux.landlock_scope),
                None => "landlock unavailable".into(),
            };
            let userns = match (linux.max_user_namespaces, linux.apparmor_restrict_unprivileged_userns) {
                (Some(0), _) => "userns disabled",
                (_, Some(1)) => "userns AppArmor-restricted",
                (Some(n), _) if n > 0 => "userns enabled",
                _ => "userns unknown",
            };
            parts.push(format!("{ll}, seccomp={}, pidfd={}, {userns}", linux.seccomp_supported, linux.pidfd_supported));
        }
        if let Some(mac) = &self.macos {
            parts.push(format!(
                "seatbelt={} (deprecated by Apple), pidfd=false, namespaces=false, SIP hides Apple-binary env",
                mac.seatbelt_available
            ));
        }
        parts.join("; ")
    }
}

/// Probe host security capabilities strictly read-only.
pub fn probe_capabilities() -> SecurityCapabilities {
    SecurityCapabilities {
        platform: std::env::consts::OS,
        arch: std::env::consts::ARCH,
        os_release: uname_release(),
        local_auth_presets: &["postgres", "redis"],
        uds_supported: cfg!(unix),
        uds_max_path_bytes: SUN_PATH_MAX_USABLE,
        uds_permission_limits: "0700 directory/socket permissions block other local OS users; same-UID processes still require ephemeral auth or OS sandboxing",
        linux: probe_linux(),
        macos: probe_macos(),
    }
}

#[cfg(unix)]
fn uname_release() -> Option<String> {
    // SAFETY: uname writes into the zeroed utsname struct.
    let mut info: libc::utsname = unsafe { std::mem::zeroed() };
    if unsafe { libc::uname(&mut info) } != 0 {
        return None;
    }
    let bytes: Vec<u8> = info
        .release
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c.to_ne_bytes()[0])
        .collect();
    String::from_utf8(bytes).ok().filter(|s| !s.is_empty())
}

#[cfg(not(unix))]
fn uname_release() -> Option<String> {
    None
}

#[cfg(target_os = "linux")]
fn probe_linux() -> Option<LinuxCapabilities> {
    // Read-only kernel ABI query: landlock_create_ruleset(NULL, 0, LANDLOCK_CREATE_RULESET_VERSION)
    const LANDLOCK_CREATE_RULESET_VERSION: libc::c_uint = 1;
    // SAFETY: read-only syscall query with null attr and size 0.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<libc::c_void>(),
            0usize,
            LANDLOCK_CREATE_RULESET_VERSION,
        )
    };
    let landlock_abi = (rc >= 1).then_some(rc as i32);

    let seccomp_supported = fs::read_to_string("/proc/self/status")
        .ok()
        .is_some_and(|s| s.lines().any(|l| l.starts_with("Seccomp:")));

    // Read-only pidfd check on our own PID, closed immediately.
    // SAFETY: pidfd_open on current process PID, immediately closed if valid.
    let pidfd = unsafe { libc::syscall(libc::SYS_pidfd_open, std::process::id() as libc::pid_t, 0) } as libc::c_int;
    let pidfd_supported = if pidfd >= 0 {
        unsafe { libc::close(pidfd) };
        true
    } else {
        false
    };

    let read_i64 = |path: &str| fs::read_to_string(path).ok().and_then(|s| s.trim().parse::<i64>().ok());
    let max_user_namespaces = read_i64("/proc/sys/user/max_user_namespaces");
    let apparmor_restrict_unprivileged_userns = read_i64("/proc/sys/kernel/apparmor_restrict_unprivileged_userns");

    Some(LinuxCapabilities {
        landlock_abi,
        landlock_fs: landlock_abi.is_some_and(|v| v >= 1),
        landlock_tcp: landlock_abi.is_some_and(|v| v >= 4),
        landlock_scope: landlock_abi.is_some_and(|v| v >= 6),
        seccomp_supported,
        pidfd_supported,
        max_user_namespaces,
        apparmor_restrict_unprivileged_userns,
    })
}

#[cfg(not(target_os = "linux"))]
fn probe_linux() -> Option<LinuxCapabilities> {
    None
}

#[cfg(target_os = "macos")]
fn probe_macos() -> Option<MacosCapabilities> {
    let seatbelt_available = Path::new("/usr/bin/sandbox-exec").is_file();
    Some(MacosCapabilities {
        seatbelt_available,
        seatbelt_deprecated: true,
        pidfd_supported: false,
        namespaces_supported: false,
        platform_binary_env_hidden: true,
    })
}

#[cfg(not(target_os = "macos"))]
fn probe_macos() -> Option<MacosCapabilities> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hmac_and_pbkdf2_match_rfc_vectors() {
        // RFC 4231 Test Case 2: key="Jefe", data="what do ya want for nothing?"
        let mac = hmac_sha256(b"Jefe", b"what do ya want for nothing?");
        let hex: String = mac.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843");

        // RFC 6070 / RFC 7914 PBKDF2-HMAC-SHA256 vector: password="password", salt="salt", c=1
        let dk = pbkdf2_hmac_sha256(b"password", b"salt", 1);
        let dk_hex: String = dk.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(dk_hex, "120fb6cffcf8b32c43e7225256c4f837a86548c92ccc35480805987cb70be17b");
    }

    #[test]
    fn base64_round_trips() {
        for sample in [b"".as_slice(), b"f", b"fo", b"foo", b"foobar", &[0u8, 255, 128, 1, 2, 3, 4]] {
            let enc = base64_encode(sample);
            assert_eq!(base64_decode(&enc).as_deref(), Some(sample));
        }
    }

    #[test]
    fn pg_scram_verifier_has_expected_shape_and_contains_no_plaintext() {
        let pw = generate_password().unwrap();
        assert_eq!(pw.len(), 43);
        let verifier = pg_scram_sha256_verifier(&pw).unwrap();
        assert!(verifier.starts_with("SCRAM-SHA-256$4096:"), "{verifier}");
        assert!(!verifier.contains(&pw));
        let (_, rest) = verifier.split_once("SCRAM-SHA-256$4096:").unwrap();
        let (salt, keys) = rest.split_once('$').unwrap();
        let (stored, server) = keys.split_once(':').unwrap();
        assert_eq!(base64_decode(salt).unwrap().len(), 16);
        assert_eq!(base64_decode(stored).unwrap().len(), 32);
        assert_eq!(base64_decode(server).unwrap().len(), 32);
    }

    #[test]
    fn redis_acl_stores_only_sha256_hash_not_plaintext() {
        let pw = "my-ephemeral-secret-12345678";
        let line = redis_acl_line(pw);
        assert!(line.starts_with("user default on #"));
        assert!(!line.contains(pw));
    }

    #[test]
    fn clean_env_keeps_only_allowlisted_variables_and_drops_ambient_secrets() {
        use std::ffi::OsString;
        let input = vec![
            (OsString::from("HOME"), OsString::from("/Users/dev")),
            (OsString::from("TMPDIR"), OsString::from("/tmp")),
            (OsString::from("AWS_SECRET_ACCESS_KEY"), OsString::from("secret")),
            (OsString::from("SSH_AUTH_SOCK"), OsString::from("/tmp/ssh.sock")),
            (OsString::from("DOCKER_HOST"), OsString::from("unix:///var/run/docker.sock")),
            (OsString::from("GITHUB_TOKEN"), OsString::from("ghp_dummy")),
            (OsString::from("FNOX_PROFILE"), OsString::from("prod")),
        ];
        let kept: Vec<String> = clean_base_env_from(input)
            .into_iter()
            .map(|(k, _)| k.to_string_lossy().into_owned())
            .collect();
        assert_eq!(kept, vec!["HOME", "TMPDIR"]);
    }

    #[test]
    fn probe_capabilities_is_read_only_and_populated() {
        let caps = probe_capabilities();
        assert!(caps.uds_supported);
        assert!(caps.uds_max_path_bytes >= 103);
        let summary = caps.summary();
        assert!(summary.contains("local auth"), "{summary}");
        #[cfg(target_os = "macos")]
        assert!(caps.macos.is_some());
        #[cfg(target_os = "linux")]
        assert!(caps.linux.is_some());
    }

    #[test]
    fn debug_redacts_session_passwords() {
        let auth = ServiceAuth {
            preset: "postgres".into(),
            mode: LocalEndpoints::Auth,
            password: "super-secret-ephemeral-value".into(),
            socket_dir: None,
            socket_path: None,
            config_file: None,
            bootstrap_file: None,
        };
        let rendered = format!("{auth:?}");
        assert!(!rendered.contains("super-secret-ephemeral-value"), "{rendered}");
    }
}
