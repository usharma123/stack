//! The Postgres and Redis identity questions, asked over the wire instead of through `psql` and
//! `redis-cli`.
//!
//! Each asks exactly what the client program is asked (`psql <url> -Atc <query>`, `redis-cli -u
//! <url> --no-auth-warning config get dir`) and returns the text that program prints on
//! success, so the caller compares it exactly as before. Only a connection this module can
//! make exactly as the client would is made here: an IP address and port written in the URL
//! (no host name, socket directory, password, query parameters or several hosts), no client
//! variable that could change where the client connects or how (`PG*` other than the four the
//! URL overrides and `PGCONNECT_TIMEOUT`; any `REDISCLI_*`), and no authentication. Anything
//! else, and a server that asks for a password or another authentication method, is
//! [`Asked::Fallback`]: the caller runs the client program as before. Never "verified".
//!
//! A Postgres that refuses the connection at startup is left to psql too (it may have wanted
//! the SSL or GSS encryption psql tries first), unless it is starting up or shutting down,
//! which psql would be told as well. Everything else that goes wrong once a conversation
//! started fails: no answer, an error reply, a malformed or partial reply, a message or reply larger than a client probe
//! would read, or no complete answer within the deadline (5 seconds, or the caller's earlier
//! one; connecting gets at most 3, as `PGCONNECT_TIMEOUT=3` gives psql).

use indexmap::IndexMap;
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// What asking over the wire found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Asked {
    /// What the client program would have printed.
    Answer(String),
    /// The question cannot be asked here exactly as the client would; run the client.
    Fallback(String),
    /// The question was asked and got no acceptable answer.
    Failed(String),
}

/// The whole conversation, at most (the client probe's limit).
pub const TIMEOUT: Duration = Duration::from_secs(5);
/// Connecting, at most (what `PGCONNECT_TIMEOUT=3` gives psql).
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
/// Bytes of one message (Postgres) or one reply element (Redis); the client probes keep 16 KiB
/// of output.
const MESSAGE_LIMIT: usize = 16 * 1024;
/// Bytes read in one conversation, at most.
const READ_LIMIT: usize = 64 * 1024;
/// Messages read in one conversation, at most.
const MESSAGE_COUNT_LIMIT: usize = 256;

/// The variables a client run with `env` (the provider's environment) over Stack's own would
/// see, by name.
fn client_vars(env: &IndexMap<String, String>) -> Vec<String> {
    let mut names: Vec<String> = std::env::vars_os().filter_map(|(k, _)| k.into_string().ok()).collect();
    names.extend(env.keys().cloned());
    names
}

/// `psql <url> -Atc <query>` over the wire: each row's fields joined by `|`, one row per line.
pub fn postgres(url: &str, env: &IndexMap<String, String>, query: &str) -> Asked {
    postgres_seeing(url, &client_vars(env), query)
}

/// [`postgres`] for an authenticated or UDS session endpoint (`[security] local_endpoints =
/// "auth" | "uds"`). Performs SCRAM-SHA-256 authentication and, on Unix domain sockets, checks
/// the peer's UID (and PID when `expected_pid` is known).
pub fn postgres_auth(
    url: &str,
    env: &IndexMap<String, String>,
    query: &str,
    expected_pid: Option<u32>,
) -> Asked {
    postgres_auth_seeing(url, &client_vars(env), env.get("PGPASSWORD").map(String::as_str), query, expected_pid)
}

/// [`postgres`] for a client that would see the variables named `vars`.
fn postgres_seeing(url: &str, vars: &[String], query: &str) -> Asked {
    // The URL names host, port, user and database, which win over PGHOST, PGPORT, PGUSER and
    // PGDATABASE; every other libpq variable could change the connection (PGHOSTADDR,
    // PGSSLMODE, PGPASSWORD, PGOPTIONS, PGSERVICE, ...) and is left to psql.
    let allowed = ["PGHOST", "PGPORT", "PGUSER", "PGDATABASE", "PGCONNECT_TIMEOUT"];
    if let Some(var) = vars.iter().find(|k| k.starts_with("PG") && !allowed.contains(&k.as_str())) {
        return Asked::Fallback(format!("{var} is set"));
    }
    let Some(target) = postgres_target(url) else { return Asked::Fallback("the URL is not one Stack reads itself".into()) };
    let mut conn = match Conn::open(target.addr) {
        Ok(conn) => conn,
        Err(why) => return Asked::Failed(format!("cannot connect to {}: {why}", target.addr)),
    };
    let auth_target = PostgresAuthTarget {
        endpoint: Endpoint::Tcp(target.addr),
        user: target.user,
        password: None,
        database: target.database,
    };
    match postgres_conversation(&mut conn, &auth_target, query, false) {
        Ok(answer) => answer,
        Err(why) => Asked::Failed(format!("postgres at {}: {why}", target.addr)),
    }
}

fn postgres_auth_seeing(
    url: &str,
    vars: &[String],
    env_password: Option<&str>,
    query: &str,
    expected_pid: Option<u32>,
) -> Asked {
    let allowed = ["PGHOST", "PGPORT", "PGUSER", "PGDATABASE", "PGCONNECT_TIMEOUT", "PGPASSWORD"];
    if let Some(var) = vars.iter().find(|k| k.starts_with("PG") && !allowed.contains(&k.as_str())) {
        return Asked::Fallback(format!("{var} is set"));
    }
    let Some(mut target) = postgres_auth_target(url) else {
        return Asked::Fallback("the URL is not one Stack reads itself".into());
    };
    if target.password.is_none() {
        target.password = env_password.map(str::to_string);
    }
    let mut conn = match Conn::open_endpoint(&target.endpoint, expected_pid) {
        Ok(conn) => conn,
        Err(why) => return Asked::Failed(format!("cannot connect to {}: {why}", target.endpoint)),
    };
    match postgres_conversation(&mut conn, &target, query, true) {
        Ok(answer) => answer,
        Err(why) => Asked::Failed(format!("postgres at {}: {why}", target.endpoint)),
    }
}

/// `redis-cli -u <url> --no-auth-warning config get dir` over the wire: the reply's elements,
/// one per line.
pub fn redis_dir(url: &str, env: &IndexMap<String, String>) -> Asked {
    redis_dir_seeing(url, &client_vars(env))
}

/// [`redis_dir`] for an authenticated or UDS session endpoint (`[security] local_endpoints =
/// "auth" | "uds"`). Authenticates with `AUTH` and verifies peer credentials on UDS.
pub fn redis_dir_auth(
    url: &str,
    env: &IndexMap<String, String>,
    expected_pid: Option<u32>,
) -> Asked {
    redis_dir_auth_seeing(url, &client_vars(env), env.get("REDISCLI_AUTH").map(String::as_str), expected_pid)
}

/// [`redis_dir`] for a client that would see the variables named `vars`.
fn redis_dir_seeing(url: &str, vars: &[String]) -> Asked {
    // REDISCLI_AUTH gives redis-cli a password; the others are left to it too.
    if let Some(var) = vars.iter().find(|k| k.starts_with("REDISCLI_")) {
        return Asked::Fallback(format!("{var} is set"));
    }
    let Some(addr) = redis_target(url) else { return Asked::Fallback("the URL is not one Stack reads itself".into()) };
    let mut conn = match Conn::open(addr) {
        Ok(conn) => conn,
        Err(why) => return Asked::Failed(format!("cannot connect to {addr}: {why}")),
    };
    match redis_conversation(&mut conn, None) {
        Ok(answer) => answer,
        Err(why) => Asked::Failed(format!("redis at {addr}: {why}")),
    }
}

fn redis_dir_auth_seeing(
    url: &str,
    vars: &[String],
    env_password: Option<&str>,
    expected_pid: Option<u32>,
) -> Asked {
    if let Some(var) = vars.iter().find(|k| k.starts_with("REDISCLI_") && *k != "REDISCLI_AUTH") {
        return Asked::Fallback(format!("{var} is set"));
    }
    let Some(mut target) = redis_auth_target(url) else {
        return Asked::Fallback("the URL is not one Stack reads itself".into());
    };
    if target.password.is_none() {
        target.password = env_password.map(str::to_string);
    }
    let mut conn = match Conn::open_endpoint(&target.endpoint, expected_pid) {
        Ok(conn) => conn,
        Err(why) => return Asked::Failed(format!("cannot connect to {}: {why}", target.endpoint)),
    };
    match redis_conversation(&mut conn, target.password.as_deref()) {
        Ok(answer) => answer,
        Err(why) => Asked::Failed(format!("redis at {}: {why}", target.endpoint)),
    }
}

// ---- targets -------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
enum Endpoint {
    Tcp(SocketAddr),
    #[cfg(unix)]
    Unix(PathBuf),
}

impl std::fmt::Display for Endpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Endpoint::Tcp(addr) => write!(f, "{addr}"),
            #[cfg(unix)]
            Endpoint::Unix(path) => write!(f, "{}", path.display()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PostgresTarget {
    addr: SocketAddr,
    user: String,
    database: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PostgresAuthTarget {
    endpoint: Endpoint,
    user: String,
    password: Option<String>,
    database: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RedisAuthTarget {
    endpoint: Endpoint,
    password: Option<String>,
}

/// `postgres[ql]://<user>@<ip>:<port>/<database>` and nothing more: no password, query,
/// fragment, several hosts or host name; user and database present and percent-decoded.
fn postgres_target(url: &str) -> Option<PostgresTarget> {
    let rest = url.strip_prefix("postgresql://").or_else(|| url.strip_prefix("postgres://"))?;
    if rest.contains(['?', '#']) {
        return None;
    }
    let (authority, database) = rest.split_once('/')?;
    let (user, hostport) = authority.rsplit_once('@')?;
    if user.contains(':') {
        return None;
    }
    let (user, database) = (decode(user)?, decode(database)?);
    if user.is_empty() || database.is_empty() || user.contains('\0') || database.contains('\0') {
        return None;
    }
    Some(PostgresTarget { addr: socket_addr(hostport)?, user, database })
}

/// Parse an authenticated or UDS PostgreSQL URL:
/// - `postgres[ql]://<user>[:<pw>]@<ip>:<port>/<database>`
/// - `postgres[ql]://<user>[:<pw>]@/<database>?host=<socket_dir>&port=<port>`
fn postgres_auth_target(url: &str) -> Option<PostgresAuthTarget> {
    let rest = url.strip_prefix("postgresql://").or_else(|| url.strip_prefix("postgres://"))?;
    if rest.contains('#') {
        return None;
    }
    let (before_query, query) = match rest.split_once('?') {
        Some((b, q)) => (b, Some(q)),
        None => (rest, None),
    };
    let (authority, database) = before_query.split_once('/')?;
    let (userinfo, hostport) = authority.rsplit_once('@')?;
    let (user_raw, pw_raw) = match userinfo.split_once(':') {
        Some((u, p)) => (u, Some(p)),
        None => (userinfo, None),
    };
    let user = decode(user_raw)?;
    let password = match pw_raw {
        Some(p) => Some(decode(p)?),
        None => None,
    };
    let database = decode(database)?;
    if user.is_empty() || database.is_empty() || user.contains('\0') || database.contains('\0') {
        return None;
    }
    if let Some(q) = query {
        #[cfg(unix)]
        {
            if !hostport.is_empty() {
                return None;
            }
            let mut host_dir: Option<String> = None;
            let mut port: Option<u16> = None;
            for pair in q.split('&') {
                let (k, v) = pair.split_once('=')?;
                match k {
                    "host" => host_dir = Some(decode(v)?),
                    "port" => port = v.parse::<u16>().ok().filter(|p| *p != 0),
                    _ => return None,
                }
            }
            let dir = host_dir.filter(|d| d.starts_with('/') && !d.contains('\0'))?;
            let port = port?;
            let sock = PathBuf::from(dir).join(format!(".s.PGSQL.{port}"));
            return Some(PostgresAuthTarget {
                endpoint: Endpoint::Unix(sock),
                user,
                password,
                database,
            });
        }
        #[cfg(not(unix))]
        {
            let _ = q;
            return None;
        }
    }
    Some(PostgresAuthTarget {
        endpoint: Endpoint::Tcp(socket_addr(hostport)?),
        user,
        password,
        database,
    })
}

/// `redis://<ip>:<port>` with nothing after but an optional `/`.
fn redis_target(url: &str) -> Option<SocketAddr> {
    let rest = url.strip_prefix("redis://")?;
    let hostport = rest.strip_suffix('/').unwrap_or(rest);
    if hostport.contains(['@', '/', '?', '#']) {
        return None;
    }
    socket_addr(hostport)
}

/// Parse an authenticated or UDS Redis URL:
/// - `redis://[:<pw>@]<ip>:<port>[/]`
/// - `unix://[:<pw>@]</path/to/redis.sock>`
fn redis_auth_target(url: &str) -> Option<RedisAuthTarget> {
    if let Some(rest) = url.strip_prefix("redis://") {
        let rest = rest.strip_suffix('/').unwrap_or(rest);
        if rest.contains(['/', '?', '#']) {
            return None;
        }
        let (password, hostport) = match rest.rsplit_once('@') {
            Some((userinfo, hp)) => {
                let pw = match userinfo.split_once(':') {
                    Some(("", p)) => decode(p)?,
                    Some(("default", p)) => decode(p)?,
                    _ => return None,
                };
                (Some(pw), hp)
            }
            None => (None, rest),
        };
        return Some(RedisAuthTarget { endpoint: Endpoint::Tcp(socket_addr(hostport)?), password });
    }
    #[cfg(unix)]
    if let Some(rest) = url.strip_prefix("unix://") {
        if rest.contains(['?', '#']) {
            return None;
        }
        let (password, path) = match rest.split_once('@') {
            Some((userinfo, p)) if !userinfo.contains('/') => {
                let pw = match userinfo.split_once(':') {
                    Some(("", pw)) | Some(("default", pw)) => decode(pw)?,
                    _ => return None,
                };
                (Some(pw), p)
            }
            _ => (None, rest),
        };
        if !path.starts_with('/') || path.contains('\0') {
            return None;
        }
        return Some(RedisAuthTarget { endpoint: Endpoint::Unix(PathBuf::from(path)), password });
    }
    None
}

/// `<ipv4>:<port>` or `[<ipv6>]:<port>`, with an explicit nonzero port. An IPv6 address must be
/// bracketed, as libpq and redis-cli require.
fn socket_addr(hostport: &str) -> Option<SocketAddr> {
    let (host, port) = hostport.rsplit_once(':')?;
    let host = match host.strip_prefix('[') {
        Some(bracketed) => bracketed.strip_suffix(']').filter(|h| h.contains(':'))?,
        None if host.contains(':') => return None,
        None => host,
    };
    if host.contains(',') || port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let ip: IpAddr = host.parse().ok()?;
    let port: u16 = port.parse().ok().filter(|p| *p != 0)?;
    Some(SocketAddr::new(ip, port))
}

/// Percent-decoding of a URL component, as UTF-8.
fn decode(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = std::str::from_utf8(bytes.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

// ---- connection ----------------------------------------------------------------------------

enum Transport {
    Tcp(TcpStream),
    #[cfg(unix)]
    Unix(std::os::unix::net::UnixStream),
}

impl Transport {
    fn set_write_timeout(&self, dur: Option<Duration>) -> std::io::Result<()> {
        match self {
            Transport::Tcp(s) => s.set_write_timeout(dur),
            #[cfg(unix)]
            Transport::Unix(s) => match s.set_write_timeout(dur) {
                // macOS returns EINVAL from setsockopt(SO_SNDTIMEO) on an AF_UNIX socket once
                // the peer has closed its end; ignore it here so write/read reports cleanly.
                Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => Ok(()),
                other => other,
            },
        }
    }

    fn set_read_timeout(&self, dur: Option<Duration>) -> std::io::Result<()> {
        match self {
            Transport::Tcp(s) => s.set_read_timeout(dur),
            #[cfg(unix)]
            Transport::Unix(s) => match s.set_read_timeout(dur) {
                // macOS returns EINVAL from setsockopt(SO_RCVTIMEO) on an AF_UNIX socket once
                // the peer closed after writing its reply, even while unread bytes remain buffered.
                Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => Ok(()),
                other => other,
            },
        }
    }

    fn write_all(&mut self, buf: &[u8]) -> std::io::Result<()> {
        match self {
            Transport::Tcp(s) => s.write_all(buf),
            #[cfg(unix)]
            Transport::Unix(s) => s.write_all(buf),
        }
    }

    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Transport::Tcp(s) => s.read(buf),
            #[cfg(unix)]
            Transport::Unix(s) => s.read(buf),
        }
    }
}

/// A connection bounded by one deadline and a read budget.
struct Conn {
    stream: Transport,
    deadline: Instant,
    read: usize,
}

impl Conn {
    fn open(addr: SocketAddr) -> Result<Self, String> {
        let total = crate::process::bounded(TIMEOUT);
        let deadline = Instant::now() + total;
        if total.is_zero() {
            return Err("no time is left".into());
        }
        let stream = TcpStream::connect_timeout(&addr, total.min(CONNECT_TIMEOUT)).map_err(|e| e.to_string())?;
        let _ = stream.set_nodelay(true);
        Ok(Self { stream: Transport::Tcp(stream), deadline, read: 0 })
    }

    fn open_endpoint(endpoint: &Endpoint, expected_pid: Option<u32>) -> Result<Self, String> {
        match endpoint {
            Endpoint::Tcp(addr) => Self::open(*addr),
            #[cfg(unix)]
            Endpoint::Unix(path) => Self::open_unix(path, expected_pid),
        }
    }

    #[cfg(unix)]
    fn open_unix(path: &Path, expected_pid: Option<u32>) -> Result<Self, String> {
        let total = crate::process::bounded(TIMEOUT);
        let deadline = Instant::now() + total;
        if total.is_zero() {
            return Err("no time is left".into());
        }
        let stream = std::os::unix::net::UnixStream::connect(path).map_err(|e| e.to_string())?;
        let _ = stream.set_read_timeout(Some(total));
        let _ = stream.set_write_timeout(Some(total));
        verify_unix_peer(&stream, expected_pid)?;
        Ok(Self { stream: Transport::Unix(stream), deadline, read: 0 })
    }

    fn left(&self) -> Result<Duration, String> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(format!("no complete answer within {}s", TIMEOUT.as_secs()));
        }
        Ok(left)
    }

    fn send(&mut self, bytes: &[u8]) -> Result<(), String> {
        let left = self.left()?;
        self.stream.set_write_timeout(Some(left)).map_err(|e| e.to_string())?;
        self.stream.write_all(bytes).map_err(|e| format!("cannot send: {e}"))
    }

    fn fill(&mut self, buf: &mut [u8]) -> Result<(), String> {
        self.read += buf.len();
        if self.read > READ_LIMIT {
            return Err(format!("answered more than {READ_LIMIT} bytes"));
        }
        let mut at = 0;
        while at < buf.len() {
            let left = self.left()?;
            self.stream.set_read_timeout(Some(left)).map_err(|e| e.to_string())?;
            match self.stream.read(&mut buf[at..]) {
                Ok(0) => return Err("closed the connection before a complete answer".into()),
                Ok(n) => at += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
                    return Err(format!("no complete answer within {}s", TIMEOUT.as_secs()))
                }
                Err(e) => return Err(format!("cannot read: {e}")),
            }
        }
        Ok(())
    }

    fn byte(&mut self) -> Result<u8, String> {
        let mut b = [0u8; 1];
        self.fill(&mut b)?;
        Ok(b[0])
    }
}

/// Verify the peer of a connected Unix domain socket belongs to our effective UID and (when
/// known) matches `expected_pid` or is a direct child of `expected_pid`.
#[cfg(unix)]
fn verify_unix_peer(stream: &std::os::unix::net::UnixStream, expected_pid: Option<u32>) -> Result<(), String> {
    use std::os::unix::io::AsRawFd;
    let fd = stream.as_raw_fd();
    // SAFETY: geteuid cannot fail.
    let me = unsafe { libc::geteuid() };

    #[cfg(target_os = "linux")]
    let (peer_uid, peer_pid) = {
        let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        let rc = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&mut cred as *mut libc::ucred).cast(),
                &mut len,
            )
        };
        if rc != 0 {
            return Err(format!("cannot read Unix socket peer credentials: {}", std::io::Error::last_os_error()));
        }
        (cred.uid, (cred.pid > 0).then_some(cred.pid as u32))
    };

    #[cfg(target_os = "macos")]
    let (peer_uid, peer_pid) = {
        let mut euid: libc::uid_t = 0;
        let mut egid: libc::gid_t = 0;
        if unsafe { libc::getpeereid(fd, &mut euid, &mut egid) } != 0 {
            return Err(format!("cannot read Unix socket peer credentials: {}", std::io::Error::last_os_error()));
        }
        let mut pid: libc::pid_t = 0;
        let mut len = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
        let rc = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_LOCAL,
                libc::LOCAL_PEERPID,
                (&mut pid as *mut libc::pid_t).cast(),
                &mut len,
            )
        };
        (euid, (rc == 0 && pid > 0).then_some(pid as u32))
    };

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let (peer_uid, peer_pid): (libc::uid_t, Option<u32>) = (me, None);

    if peer_uid != me {
        return Err(format!("Unix socket peer uid {peer_uid} does not match current uid {me}"));
    }
    if let (Some(expected), Some(actual)) = (expected_pid, peer_pid) {
        if actual != expected && crate::procinfo::process(actual).is_none_or(|p| p.parent != expected) {
            return Err(format!("Unix socket peer pid {actual} does not match supervised pid {expected}"));
        }
    }
    Ok(())
}

// ---- Postgres (protocol 3.0) ----------------------------------------------------------------

fn postgres_conversation(
    conn: &mut Conn,
    target: &PostgresAuthTarget,
    query: &str,
    require_auth: bool,
) -> Result<Asked, String> {
    let mut body = Vec::new();
    body.extend(196_608u32.to_be_bytes()); // 3.0
    // No `client_encoding`: like psql on a pipe, the text comes in the server's encoding, so the
    // bytes are the ones psql would print.
    for (key, value) in [("user", target.user.as_str()), ("database", target.database.as_str()), ("application_name", "stack")] {
        body.extend(key.as_bytes());
        body.push(0);
        body.extend(value.as_bytes());
        body.push(0);
    }
    body.push(0);
    let mut startup = ((body.len() + 4) as u32).to_be_bytes().to_vec();
    startup.extend(body);
    conn.send(&startup)?;

    let mut count = 0;
    let mut next = |conn: &mut Conn| -> Result<(u8, Vec<u8>), String> {
        count += 1;
        if count > MESSAGE_COUNT_LIMIT {
            return Err(format!("sent more than {MESSAGE_COUNT_LIMIT} messages"));
        }
        let kind = conn.byte()?;
        let mut len = [0u8; 4];
        conn.fill(&mut len)?;
        let len = u32::from_be_bytes(len) as usize;
        if !(4..=MESSAGE_LIMIT + 4).contains(&len) {
            return Err(format!("sent a message of {len} bytes"));
        }
        let mut body = vec![0u8; len - 4];
        conn.fill(&mut body)?;
        Ok((kind, body))
    };

    let mut authenticated = false;
    let mut scram_state: Option<ScramState> = None;
    let mut scram_verified = false;
    loop {
        let (kind, body) = next(conn)?;
        match kind {
            b'R' => {
                let code = be_i32(&body, 0).ok_or("sent a malformed authentication request")?;
                match code {
                    0 => {
                        if body.len() != 4 || authenticated {
                            return Err("sent a malformed authentication message".into());
                        }
                        if require_auth && !scram_verified {
                            return Err("server accepted connection without SCRAM-SHA-256 authentication".into());
                        }
                        authenticated = true;
                    }
                    10 => {
                        // AuthenticationSASL: mechanism list is NUL-terminated strings ending in empty string.
                        let Some(password) = target.password.as_deref() else {
                            return Ok(Asked::Fallback(format!("the server asks for authentication (method {code})")));
                        };
                        if authenticated || scram_state.is_some() {
                            return Err("sent an unexpected SASL authentication request".into());
                        }
                        let offered: Vec<&[u8]> = body[4..].split(|b| *b == 0).filter(|m| !m.is_empty()).collect();
                        if !offered.iter().any(|m| *m == b"SCRAM-SHA-256") {
                            return Ok(Asked::Fallback("the server does not offer SCRAM-SHA-256".into()));
                        }
                        let nonce_bytes = crate::security::random_bytes::<18>().map_err(|e| e.to_string())?;
                        let client_nonce = crate::security::base64_encode(&nonce_bytes);
                        let client_first_bare = format!("n=,r={client_nonce}");
                        let client_first = format!("n,,{client_first_bare}");
                        let mut resp_body = Vec::new();
                        resp_body.extend_from_slice(b"SCRAM-SHA-256\0");
                        resp_body.extend((client_first.len() as i32).to_be_bytes());
                        resp_body.extend_from_slice(client_first.as_bytes());
                        let mut packet = vec![b'p'];
                        packet.extend(((resp_body.len() + 4) as u32).to_be_bytes());
                        packet.extend(resp_body);
                        conn.send(&packet)?;
                        scram_state = Some(ScramState::FirstSent {
                            password: password.to_string(),
                            client_nonce,
                            client_first_bare,
                        });
                    }
                    11 => {
                        // AuthenticationSASLContinue: server-first-message.
                        let Some(ScramState::FirstSent { password, client_nonce, client_first_bare }) = scram_state.take() else {
                            return Err("sent unexpected SASL continue".into());
                        };
                        let server_first = std::str::from_utf8(&body[4..]).map_err(|_| "sent non-UTF-8 SASL continue")?;
                        let (server_nonce, salt_b64, iterations) = parse_scram_server_first(server_first)?;
                        if !server_nonce.starts_with(&client_nonce) || server_nonce.len() <= client_nonce.len() {
                            return Err("server SCRAM nonce does not extend client nonce".into());
                        }
                        if !(4096..=1_000_000).contains(&iterations) {
                            return Err(format!("server SCRAM iteration count {iterations} out of bounds"));
                        }
                        let salt = crate::security::base64_decode(salt_b64).ok_or("malformed SCRAM salt")?;
                        let salted = crate::security::pbkdf2_hmac_sha256(password.as_bytes(), &salt, iterations);
                        let client_key = crate::security::hmac_sha256(&salted, b"Client Key");
                        let stored_key = Sha256::digest(client_key);
                        let client_final_without_proof = format!("c=biws,r={server_nonce}");
                        let auth_message = format!("{client_first_bare},{server_first},{client_final_without_proof}");
                        let client_sig = crate::security::hmac_sha256(&stored_key, auth_message.as_bytes());
                        let mut proof = [0u8; 32];
                        for i in 0..32 {
                            proof[i] = client_key[i] ^ client_sig[i];
                        }
                        let server_key = crate::security::hmac_sha256(&salted, b"Server Key");
                        let expected_server_sig = crate::security::base64_encode(&crate::security::hmac_sha256(
                            &server_key,
                            auth_message.as_bytes(),
                        ));
                        let client_final = format!("{client_final_without_proof},p={}", crate::security::base64_encode(&proof));
                        let mut packet = vec![b'p'];
                        packet.extend(((client_final.len() + 4) as u32).to_be_bytes());
                        packet.extend_from_slice(client_final.as_bytes());
                        conn.send(&packet)?;
                        scram_state = Some(ScramState::FinalSent { expected_server_sig });
                    }
                    12 => {
                        // AuthenticationSASLFinal: verify ServerSignature.
                        let Some(ScramState::FinalSent { expected_server_sig }) = scram_state.take() else {
                            return Err("sent unexpected SASL final".into());
                        };
                        let server_final = std::str::from_utf8(&body[4..]).map_err(|_| "sent non-UTF-8 SASL final")?;
                        let server_sig = server_final
                            .split(',')
                            .find_map(|part| part.strip_prefix("v="))
                            .ok_or("server SCRAM final message missing verifier")?;
                        if !constant_time_eq(server_sig.as_bytes(), expected_server_sig.as_bytes()) {
                            return Err("server SCRAM-SHA-256 signature verification failed".into());
                        }
                        scram_verified = true;
                    }
                    _ => {
                        return Ok(Asked::Fallback(format!("the server asks for authentication (method {code})")));
                    }
                }
            }
            // Starting up, shutting down or recovering: psql is refused the same way. Any
            // other refusal (no such role or database, a pg_hba.conf line that wants SSL or
            // GSS encryption, which psql would try first) is psql's to answer.
            b'E' if field(&body, b'C').as_deref() == Some("57P03") => return Err(format!("refused the connection: {}", error_text(&body))),
            b'E' if require_auth => return Err(format!("authentication refused: {}", error_text(&body))),
            b'E' => return Ok(Asked::Fallback(format!("the server refused a plain connection: {}", error_text(&body)))),
            b'N' => notice(&body)?,
            b'S' if authenticated && parameter_status(&body) => {}
            b'K' if authenticated && body.len() == 8 => {}
            b'Z' if authenticated => {
                ready_status(&body)?;
                break;
            }
            other => return Err(format!("sent an unexpected message ({}) while connecting", printable(other))),
        }
    }

    let mut q = vec![b'Q'];
    q.extend(((query.len() + 5) as u32).to_be_bytes());
    q.extend(query.as_bytes());
    q.push(0);
    conn.send(&q)?;
    // The answer as psql accepts it: one RowDescription of one column, rows of that width, the
    // command's completion, then ReadyForQuery. Notices, parameter changes and notifications may
    // come between; anything else, or anything out of that order, fails.
    let mut described = false;
    let mut completed = false;
    let mut printed = Vec::new();
    loop {
        let (kind, body) = next(conn)?;
        match kind {
            b'N' => notice(&body)?,
            b'A' => notification(&body)?,
            b'S' if parameter_status(&body) => {}
            b'T' if completed => return Err("sent a row description after the command completed".into()),
            b'T' if described => return Err("sent a second row description".into()),
            b'T' => {
                let columns = row_description(&body).ok_or("sent a malformed row description")?;
                if columns != 1 {
                    return Err(format!("described {columns} columns for a one-column query"));
                }
                described = true;
            }
            b'D' if completed => return Err("sent a row after the command completed".into()),
            b'D' if !described => return Err("sent a row before a row description".into()),
            b'D' => {
                if be_i16(&body, 0) != Some(1) {
                    return Err("sent a malformed row".into());
                }
                let len = be_i32(&body, 2).ok_or("sent a malformed row")?;
                let value: &[u8] = match len {
                    -1 if body.len() == 6 => &[],
                    _ => {
                        let len = usize::try_from(len).map_err(|_| "sent a malformed row")?;
                        body.get(6..).filter(|v| v.len() == len).ok_or("sent a malformed row")?
                    }
                };
                printed.extend(value);
                printed.push(b'\n');
                if printed.len() > MESSAGE_LIMIT {
                    return Err(format!("answered more than {MESSAGE_LIMIT} bytes"));
                }
            }
            b'C' if completed => return Err("completed the command twice".into()),
            b'C' if !described => return Err("completed the command before a row description".into()),
            b'C' => {
                // One tag, NUL-terminated.
                if body.last() != Some(&0) || body.iter().filter(|b| **b == 0).count() != 1 {
                    return Err("sent a malformed CommandComplete".into());
                }
                completed = true;
            }
            b'E' => return Err(format!("answered an error: {}", error_text(&body))),
            b'Z' => {
                ready_status(&body)?;
                if !completed {
                    return Err("was ready before the command completed".into());
                }
                break;
            }
            other => return Err(format!("sent an unexpected message ({}) in its answer", printable(other))),
        }
    }
    let _ = conn.send(&[b'X', 0, 0, 0, 4]);
    // In the server's encoding, as psql prints it: what is not UTF-8 is psql's to print.
    match String::from_utf8(printed) {
        Ok(printed) => Ok(Asked::Answer(printed)),
        Err(_) => Ok(Asked::Fallback("the server answered text that is not UTF-8".into())),
    }
}

/// ReadyForQuery's one status byte: idle, in a transaction, or in a failed one.
fn ready_status(body: &[u8]) -> Result<(), String> {
    match body {
        [b'I' | b'T' | b'E'] => Ok(()),
        _ => Err("sent a malformed ReadyForQuery".into()),
    }
}

/// ParameterStatus: a name (not empty) and a value, each NUL-terminated.
fn parameter_status(body: &[u8]) -> bool {
    body.first().is_some_and(|b| *b != 0) && body.last() == Some(&0) && body.iter().filter(|b| **b == 0).count() == 2
}

/// NoticeResponse: fields of a type byte and a NUL-terminated value, then a NUL; severity,
/// code and message, which every server sends, among them.
fn notice(body: &[u8]) -> Result<(), String> {
    let malformed = || "sent a malformed NoticeResponse".to_string();
    let mut types = Vec::new();
    let mut at = 0;
    loop {
        let kind = *body.get(at).ok_or_else(malformed)?;
        if kind == 0 {
            break;
        }
        let end = body.get(at + 1..).and_then(|rest| rest.iter().position(|b| *b == 0)).ok_or_else(malformed)?;
        types.push(kind);
        at += 1 + end + 1;
    }
    if at + 1 != body.len() || !(types.contains(&b'S') && types.contains(&b'C') && types.contains(&b'M')) {
        return Err(malformed());
    }
    Ok(())
}

/// NotificationResponse: a process id, then a channel and a payload, each NUL-terminated.
fn notification(body: &[u8]) -> Result<(), String> {
    let rest = body.get(4..).filter(|r| !r.is_empty() && r.last() == Some(&0) && r[0] != 0);
    match rest {
        Some(rest) if rest.iter().filter(|b| **b == 0).count() == 2 => Ok(()),
        _ => Err("sent a malformed NotificationResponse".into()),
    }
}

/// The number of columns a RowDescription describes, when it is well formed: for each, a
/// NUL-terminated name and 18 bytes, and nothing after.
fn row_description(body: &[u8]) -> Option<i16> {
    let columns = be_i16(body, 0).filter(|n| *n >= 0)?;
    let mut at = 2;
    for _ in 0..columns {
        let name = body.get(at..)?.iter().position(|b| *b == 0)?;
        at += name + 1 + 18;
        if at > body.len() {
            return None;
        }
    }
    (at == body.len()).then_some(columns)
}

fn be_i32(body: &[u8], at: usize) -> Option<i32> {
    Some(i32::from_be_bytes(body.get(at..at + 4)?.try_into().ok()?))
}

fn be_i16(body: &[u8], at: usize) -> Option<i16> {
    Some(i16::from_be_bytes(body.get(at..at + 2)?.try_into().ok()?))
}

/// The message (`M`) of an ErrorResponse, shortened.
fn error_text(body: &[u8]) -> String {
    let message = field(body, b'M').unwrap_or_else(|| "no message".into());
    message.chars().take(200).collect()
}

/// One field of an ErrorResponse or NoticeResponse.
fn field(body: &[u8], code: u8) -> Option<String> {
    body.split(|b| *b == 0).find_map(|f| f.strip_prefix(&[code])).map(|v| String::from_utf8_lossy(v).into_owned())
}

fn printable(byte: u8) -> String {
    if byte.is_ascii_graphic() {
        format!("'{}'", byte as char)
    } else {
        format!("0x{byte:02x}")
    }
}

enum ScramState {
    FirstSent {
        password: String,
        client_nonce: String,
        client_first_bare: String,
    },
    FinalSent {
        expected_server_sig: String,
    },
}

fn parse_scram_server_first(msg: &str) -> Result<(&str, &str, u32), String> {
    let (mut nonce, mut salt, mut iter) = (None, None, None);
    for attr in msg.split(',') {
        if let Some(v) = attr.strip_prefix("r=") {
            nonce = Some(v);
        } else if let Some(v) = attr.strip_prefix("s=") {
            salt = Some(v);
        } else if let Some(v) = attr.strip_prefix("i=") {
            iter = v.parse::<u32>().ok();
        }
    }
    match (nonce, salt, iter) {
        (Some(r), Some(s), Some(i)) => Ok((r, s, i)),
        _ => Err("malformed SCRAM server-first message".into()),
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

// ---- Redis (RESP2) --------------------------------------------------------------------------

/// Elements a `CONFIG GET` reply may have; one parameter has two.
const REDIS_ELEMENTS: usize = 16;

fn redis_conversation(conn: &mut Conn, password: Option<&str>) -> Result<Asked, String> {
    if let Some(pw) = password {
        let auth_cmd = format!("*2\r\n$4\r\nAUTH\r\n${}\r\n{pw}\r\n", pw.len());
        conn.send(auth_cmd.as_bytes())?;
        let reply = redis_line(conn)?;
        if reply != "+OK" {
            let reason = reply.strip_prefix('-').unwrap_or("unexpected AUTH reply");
            return Err(format!("AUTH failed: {}", reason.chars().take(200).collect::<String>()));
        }
    }
    conn.send(b"*3\r\n$6\r\nCONFIG\r\n$3\r\nGET\r\n$3\r\ndir\r\n")?;
    let line = redis_line(conn)?;
    let (kind, rest) = (line.as_bytes()[0], line.get(1..).unwrap_or_default());
    match kind {
        b'-' => {
            // A server that wants credentials: redis-cli has none either (no password in the
            // URL, no REDISCLI_AUTH), but it is the one to say so.
            let code = rest.split_whitespace().next().unwrap_or_default();
            if password.is_none() && matches!(code, "NOAUTH" | "WRONGPASS" | "NOPERM") {
                return Ok(Asked::Fallback(format!("the server asks for authentication ({code})")));
            }
            Err(format!("answered an error: {}", rest.chars().take(200).collect::<String>()))
        }
        b'*' => {
            let n = digits(rest).ok_or("sent a malformed reply")?;
            if n > REDIS_ELEMENTS {
                return Err(format!("answered {n} elements"));
            }
            let mut printed = String::new();
            for _ in 0..n {
                let header = redis_line(conn)?;
                let len = header.strip_prefix('$').and_then(digits).ok_or("sent an unexpected reply")?;
                if len > MESSAGE_LIMIT {
                    return Err(format!("answered an element of {len} bytes"));
                }
                let mut value = vec![0u8; len + 2];
                conn.fill(&mut value)?;
                if !value.ends_with(b"\r\n") {
                    return Err("sent a malformed reply".into());
                }
                value.truncate(len);
                printed.push_str(&String::from_utf8(value).map_err(|_| "answered text that is not UTF-8")?);
                printed.push('\n');
            }
            Ok(Asked::Answer(printed))
        }
        _ => Err("sent an unexpected reply".into()),
    }
}

/// A RESP length: decimal digits only, as Redis writes them (no sign, no leading zero).
fn digits(text: &str) -> Option<usize> {
    let canonical = !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()) && (text == "0" || !text.starts_with('0'));
    canonical.then(|| text.parse().ok()).flatten()
}

/// One `\r\n`-terminated header line, without it.
fn redis_line(conn: &mut Conn) -> Result<String, String> {
    let mut line = Vec::new();
    loop {
        let b = conn.byte()?;
        if b == b'\n' && line.last() == Some(&b'\r') {
            line.pop();
            break;
        }
        line.push(b);
        if line.len() > 512 {
            return Err("sent a reply line that is too long".into());
        }
    }
    if line.is_empty() {
        return Err("sent a malformed reply".into());
    }
    String::from_utf8(line).map_err(|_| "sent a malformed reply".into())
}

#[cfg(test)]
mod tests;
