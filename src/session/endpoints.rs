//! Connection variables exposed by a verified service or withheld from a command.

use crate::manifest::Service;
use crate::runtime::env::service_urls;
use crate::runtime::preset::Preset;
use indexmap::IndexMap;
use percent_encoding::{percent_decode_str, percent_encode, AsciiSet, NON_ALPHANUMERIC};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

/// Recognize addresses of the local listener without doing DNS lookups.
fn local_host(host: &str) -> bool {
    let host = host.strip_suffix('.').unwrap_or(host);
    // URL schemes such as smtp leave their host opaque. Normalize those addresses
    // too, including abbreviated IPv4 and IPv4-mapped loopback literals.
    if matches!(host, "127.0.0.1" | "::1") {
        return true;
    }
    match url::Host::parse(host) {
        Ok(url::Host::Domain(name)) => name.eq_ignore_ascii_case("localhost"),
        Ok(url::Host::Ipv4(ip)) => ip == std::net::Ipv4Addr::LOCALHOST,
        Ok(url::Host::Ipv6(ip)) => ip.is_loopback() || ip.to_ipv4_mapped() == Some(std::net::Ipv4Addr::LOCALHOST),
        Err(_) => false,
    }
}

fn port_number(text: &str) -> Option<u16> {
    text.parse().ok().filter(|_| text.bytes().all(|b| b.is_ascii_digit()))
}

/// Ports selected by the connection string. Ignore numbers in userinfo, paths
/// and unrelated query parameters. One failover list can select several ports.
fn local_ports(value: &str) -> Vec<u16> {
    let value = value.trim();
    let url = value.strip_prefix("jdbc:").unwrap_or(value);
    let port = if let Some((scheme, rest)) = url.split_once("://") {
        if scheme.eq_ignore_ascii_case("postgres") || scheme.eq_ignore_ascii_case("postgresql") {
            return libpq_ports(&libpq_uri_fields(rest));
        }
        url::Url::parse(url).ok().and_then(|url| {
            let host = url.host_str()?;
            url.port_or_known_default().filter(|_| local_host(host))
        })
    } else if let Some(rest) = value.strip_prefix("tcp(").or_else(|| value.split_once("@tcp(").map(|(_, s)| s)) {
        rest.split_once(')').and_then(|(socket, _)| socket_port(socket))
    } else if value.contains('=') {
        return libpq_keywords(value).map(|pairs| libpq_ports(&pairs)).unwrap_or_default();
    } else {
        port_number(value).or_else(|| socket_port(value))
    };
    port.into_iter().collect()
}

fn socket_port(value: &str) -> Option<u16> {
    let (host, port) = value.rsplit_once(':')?;
    port_number(port).filter(|_| local_host(host))
}

/// libpq accepts several hosts and a query that can override the authority, even
/// after a literal '#' in the database name. Collect fields in application order.
fn libpq_uri_fields(rest: &str) -> Vec<(String, String)> {
    let decode = |s: &str| percent_decode_str(s).decode_utf8_lossy().into_owned();
    let (_, rest) = libpq_userinfo(rest);
    let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
    let authority = path.split('/').next().unwrap_or_default();
    let (hosts, ports): (Vec<_>, Vec<_>) = authority.split(',').map(|address| {
        let (host, port) = if address.ends_with(']') { (address, "") } else { address.rsplit_once(':').unwrap_or((address, "")) };
        (decode(host), decode(port))
    }).unzip();
    let mut fields = vec![("host".into(), hosts.join(",")), ("port".into(), ports.join(","))];
    fields.extend(query.split('&').filter_map(|pair| {
        let (key, val) = pair.split_once('=')?;
        Some((decode(key), decode(val)))
    }));
    fields
}

/// One port applies to all hosts. A list supplies a port per host, and each
/// nonempty hostaddr replaces the host at that position.
fn libpq_ports(pairs: &[(String, String)]) -> Vec<u16> {
    let last = |key| pairs.iter().rev().find(|(k, _)| k == key).map(|(_, v)| v.as_str());
    let hosts: Vec<_> = last("host").unwrap_or_default().split(',').collect();
    let addrs: Vec<_> = last("hostaddr").unwrap_or_default().split(',').collect();
    let ports: Vec<_> = last("port").unwrap_or_default().split(',').collect();
    (0..hosts.len().max(addrs.len())).filter_map(|i| {
        let host = addrs.get(i).filter(|s| !s.is_empty()).or_else(|| hosts.get(i))?;
        let port = ports.get(if ports.len() == 1 { 0 } else { i })?;
        if port.is_empty() {
            // Some clients take host=127.0.0.1:port instead of separate fields.
            return socket_port(host);
        }
        port_number(port).filter(|_| host.is_empty() || local_host(host))
    }).collect()
}

/// SMTP_URL is an independent way to configure a client. It says nothing
/// about the server selected by SMTP_HOST and SMTP_PORT together.
fn binding_ports(key: &str, value: &str, env: &IndexMap<String, String>) -> Vec<u16> {
    if matches!(key, "SMTP_HOST" | "SMTP_PORT") && env.contains_key("SMTP_HOST") {
        return env.get("SMTP_PORT").and_then(|p| port_number(p.trim()))
            .filter(|_| local_host(env["SMTP_HOST"].trim())).into_iter().collect();
    }
    local_ports(value)
}

/// All services in a stack share one command environment. A generic name (e.g.
/// MAILPIT_URL for a custom service named mailpit) must not override the actual
/// owner of the variable. Use exactly the same exports as the renderer.
#[derive(Default)]
pub(super) struct Bindings<'a> {
    ports: BTreeMap<u16, &'a str>,
    shared: BTreeSet<&'static str>,
}

impl<'a> Bindings<'a> {
    pub(super) fn new(report: &'a crate::project::Report) -> Self {
        let mut bindings = Self::default();
        for (name, entry) in &report.stack.services {
            let preset = entry.value.preset.as_deref().and_then(Preset::find);
            bindings.add(name, preset, report.ports.get(name).copied(), &report.secondary_ports);
        }
        bindings
    }

    fn add(&mut self, name: &'a str, preset: Option<Preset>, port: Option<u16>, reservations: &IndexMap<String, u16>) {
        if let Some(port) = port {
            self.ports.insert(port, name);
        }
        let Some(preset) = preset else { return };
        let secondary = preset.ports(name, reservations);
        self.ports.extend(secondary.values().map(|p| (*p, name)));
        if matches!(preset, Preset::Mailpit | Preset::Meilisearch | Preset::Qdrant | Preset::Temporal) {
            self.shared.extend(preset.exports(0, &secondary).into_iter().map(|(key, _)| key));
        }
    }

    pub(super) fn withheld(
        &self,
        name: &str,
        service: &Service,
        env: &IndexMap<String, String>,
        inherited: &IndexMap<String, String>,
    ) -> Vec<String> {
        let preset = service.preset.as_deref();
        let mut vars = indexmap::IndexSet::new();
        // The two built-in instance probes must fail closed even if the
        // project's own URL reaches a different host. Unsetting PGHOST alone
        // would let libpq fall back to a default socket.
        let strict: &[&str] = match preset {
            Some("postgres") => &["DATABASE_URL", "PGHOST", "PGHOSTADDR", "PGSERVICE", "PGPORT", "PGUSER", "PGDATABASE", "PGPASSWORD"],
            Some("redis") => &["REDIS_URL"],
            _ => &[],
        };
        vars.extend(strict.iter().map(|s| s.to_string()));
        let empty = IndexMap::new();
        vars.extend(service_urls(name, preset, 0, &empty).into_iter().map(|(k, _)| k));
        // Both spellings matter for non-ASCII names such as straße.
        for (key, _) in service_urls(name, None, 0, &empty) {
            if let Some(base) = key.strip_suffix("_URL") {
                vars.insert(format!("{base}_HOST"));
            }
            vars.insert(key);
        }
        let folded = name.to_uppercase().replace('-', "_");
        vars.extend(["HOST", "PORT", "URL"].map(|suffix| format!("{folded}_{suffix}")));

        let owners = |key: &str, value: &str| binding_ports(key, value, env).into_iter().filter_map(|p| self.ports.get(&p).copied());
        vars.retain(|key| {
            let Some(value) = env.get(key).or_else(|| inherited.get(key)) else {
                return key == "PGHOST" && preset == Some("postgres");
            };
            if strict.contains(&key.as_str()) {
                return true;
            }
            let mut services = owners(key, value);
            match services.next() {
                Some(service) => service == name || services.any(|other| other == name),
                None => !self.shared.contains(key.as_str()),
            }
        });
        // Project variables under other names can be aliases for any of the
        // service's listeners. Do not sweep unrelated caller variables.
        vars.extend(env.iter().filter(|(k, v)| owners(k, v).any(|s| s == name)).map(|(k, _)| k.clone()));
        vars.into_iter().collect()
    }
}

/// Compare each exported address with the reservation for that particular variable. Two
/// services can share a preset and export the same keys. Only the winning values are in env.
pub(super) fn verified(
    name: &str,
    service: &Service,
    port: u16,
    reservations: &IndexMap<String, u16>,
    env: &IndexMap<String, String>,
) -> BTreeMap<String, String> {
    service_urls(name, service.preset.as_deref(), port, reservations)
        .into_iter()
        .filter(|(key, _)| !is_sensitive_key(key))
        .filter_map(|(key, expected)| {
            let actual = env.get(&key)?;
            // Generated addresses already identify their own listener. A host or
            // port can still be overridden independently of its companion.
            let postgres = matches!(key.as_str(), "PGHOST" | "PGPORT" | "PGUSER" | "PGDATABASE");
            let smtp = matches!(key.as_str(), "SMTP_HOST" | "SMTP_PORT");
            if postgres && (port_number(env.get("PGPORT")?)? != port || !local_host(env.get("PGHOST")?)) {
                return None;
            }
            if smtp && binding_ports(&key, actual, env) != [port] {
                return None;
            }
            // The renderer only emits local addresses, port numbers and fixed postgres
            // defaults. Only overrides need parsing and credential redaction.
            if actual == &expected {
                return Some((key, expected));
            }
            let masked = sanitize_endpoint(&key, actual)?;
            if !postgres && !smtp {
                // libpq and URL parsers disagree about e.g. '#' in userinfo.
                // Never display a redacted URL that changed the destination.
                let reserved = local_ports(&expected);
                if reserved.len() != 1 || local_ports(actual) != reserved || local_ports(&masked) != reserved {
                    return None;
                }
            }
            Some((key, masked))
        })
        .collect()
}

fn is_sensitive_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    ["KEY", "TOKEN", "SECRET", "PASSWORD", "PASSWD", "AUTH", "CREDENTIAL"]
        .iter()
        .any(|word| upper.contains(word))
}

/// Sanitize an endpoint value for structured reports. Parses URLs via `url::Url` (masking
/// passwords, query credentials, and username-only tokens on non-SQL schemes) and libpq keyword
/// DSNs; omits values that cannot be safely parsed so credentials never leak.
fn sanitize_endpoint(key: &str, value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty() || value.chars().any(char::is_control) {
        return None;
    }
    if key.ends_with("_PORT") || key == "PGPORT" {
        return port_number(value).map(|_| value.to_string());
    }
    // JDBC and Go MySQL aliases can select a reservation, but neither has a
    // userinfo field that the URL or libpq sanitizer can reliably mask.
    if value.starts_with("jdbc:") || value.contains("@tcp(") {
        return None;
    }
    if value.contains("://") {
        return sanitize_url(value);
    }
    if value.contains('=') {
        return sanitize_kv_dsn(value);
    }
    // Plain host, host:port, user, or database name: never accept whitespace or `@`.
    (!value.contains(char::is_whitespace) && !value.contains('@')).then(|| value.to_string())
}

fn sanitize_url(value: &str) -> Option<String> {
    let mut parsed = url::Url::parse(value).ok()?;
    // These parameters can redirect libpq after the authority has been parsed.
    if matches!(parsed.scheme(), "postgres" | "postgresql") && (parsed.host_str()?.contains(',')
        || parsed.query_pairs().any(|(k, _)| matches!(k.as_ref(), "host" | "hostaddr" | "service" | "port"))) {
        return None;
    }
    // Fragments can contain bearer tokens and never select a service.
    parsed.set_fragment(None);
    let keep_bare_user = matches!(parsed.scheme(), "postgres" | "postgresql" | "cockroachdb" | "mysql");
    if parsed.password().is_some() {
        let _ = parsed.set_password(Some("***"));
    } else if !parsed.username().is_empty() && !keep_bare_user {
        // Schemes like nats://token@host:4222 carry a bearer token in the username slot.
        let _ = parsed.set_username("***");
    }
    if parsed.query().is_some() {
        let pairs: Vec<(String, String)> = parsed
            .query_pairs()
            .map(|(k, v)| {
                let k_str = k.into_owned();
                if is_sensitive_key(&k_str) || k_str.eq_ignore_ascii_case("pass") {
                    (k_str, "***".to_string())
                } else {
                    (k_str, v.into_owned())
                }
            })
            .collect();
        parsed.query_pairs_mut().clear().extend_pairs(pairs);
    }
    let mut out = parsed.to_string();
    if !value.ends_with('/') && parsed.path() == "/" && parsed.query().is_none() && parsed.fragment().is_none() {
        if let Some(stripped) = out.strip_suffix('/') {
            out = stripped.to_string();
        }
    }
    Some(out)
}

/// Sanitize a libpq-style `key=value` DSN using `libpq_keywords`; masks sensitive keys and
/// omits values that cannot be parsed cleanly.
fn sanitize_kv_dsn(value: &str) -> Option<String> {
    let pairs = libpq_keywords(value)?;
    if pairs.is_empty() || pairs.iter().any(|(key, val)| matches!(key.as_str(), "host" | "hostaddr" | "port") && val.contains(',')) {
        return None;
    }
    let out: Vec<String> = pairs
        .into_iter()
        .map(|(k, v)| {
            if is_sensitive_key(&k) || k.eq_ignore_ascii_case("pass") {
                format!("{k}=***")
            } else {
                format!("{k}={}", libpq_quote(&v))
            }
        })
        .collect();
    Some(out.join(" "))
}

/// Host that can never resolve (RFC 2606), so a poisoned endpoint fails loudly and says why.
pub const UNVERIFIED_HOST: &str = "unverified.stack.invalid";

/// Withheld value for a connection variable of a service with `preset`. `None` only for
/// bindings that name no host (ports, users, databases, passwords), which are removed. Anything
/// that may select a host keeps a value that cannot resolve, whatever host it named: removing it
/// would let the app fall back to a default such as localhost.
pub(super) fn poison(preset: Option<&str>, var: &str, value: &str) -> Option<String> {
    let upper = var.to_ascii_uppercase();
    if ["PGHOST", "PGHOSTADDR", "PGSERVICE"].contains(&upper.as_str())
        || upper.ends_with("_HOST")
        || upper.ends_with("_HOSTNAME")
    {
        return Some(UNVERIFIED_HOST.into());
    }
    let endpoint = ["_URL", "_URI", "_DSN"].iter().any(|s| upper.ends_with(s));
    if !endpoint
        && (["PGPORT", "PGUSER", "PGDATABASE", "PGPASSWORD"].contains(&upper.as_str())
            || upper.ends_with("_PORT")
            || (!value.is_empty() && value.bytes().all(|b| b.is_ascii_digit())))
    {
        return None;
    }
    // A value no format below recognises becomes this, which names only the invalid host. A
    // bare host name would not do for Postgres: libpq clients such as psql read it as a
    // database name and connect to the default host.
    let fallback = |port: Option<&str>| {
        let port = port.map(|p| format!(":{p}")).unwrap_or_default();
        match preset {
            Some("postgres") => format!("postgresql://{UNVERIFIED_HOST}{port}"),
            Some("redis") => format!("redis://{UNVERIFIED_HOST}{port}"),
            _ => format!("{UNVERIFIED_HOST}{port}"),
        }
    };
    if let Some((scheme, rest)) = value.split_once("://") {
        if ["postgres", "postgresql"]
            .iter()
            .any(|s| scheme.eq_ignore_ascii_case(s))
        {
            return Some(poison_libpq_uri(scheme, rest));
        }
        let valid_scheme = scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            && scheme
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"+-.:".contains(&b));
        return Some(match poison_url(value) {
            Some(url) => url,
            None if valid_scheme => format!("{scheme}://{UNVERIFIED_HOST}"),
            None => fallback(None),
        });
    }
    if let Some(pairs) = libpq_keywords(value).filter(|p| !p.is_empty()) {
        let mut out = vec![format!("host={UNVERIFIED_HOST}")];
        out.extend(
            pairs
                .iter()
                .filter(|(k, _)| !LIBPQ_HOST_KEYS.contains(&k.as_str()))
                .map(|(k, v)| format!("{k}={}", libpq_quote(v))),
        );
        return Some(out.join(" "));
    }
    if let Some((host, port)) = value.rsplit_once(':') {
        let bracketed = host.starts_with('[') && host.ends_with(']');
        let plain = !host.is_empty()
            && host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-');
        if (bracketed || plain) && !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) {
            return Some(if endpoint {
                fallback(Some(port))
            } else {
                format!("{UNVERIFIED_HOST}:{port}")
            });
        }
    }
    // Unrecognised shape: the whole value is replaced rather than guessing where the host is.
    Some(fallback(None))
}

/// Parameters that let libpq connect somewhere other than the named host: `service` looks one
/// up in a service file, which may set `hostaddr`.
const LIBPQ_HOST_KEYS: [&str; 3] = ["host", "hostaddr", "service"];

/// Replace the host of a URL, keeping credentials, port, path and other query parameters.
/// The fragment is dropped: parsers disagree on whether `#` starts one, and text after it can
/// read as a query (`/db#x?host=...`). URLs without a host may name a socket path instead, so
/// only the scheme is kept.
fn poison_url(value: &str) -> Option<String> {
    let mut url = url::Url::parse(value).ok()?;
    if url.host_str().unwrap_or_default().is_empty() {
        return None;
    }
    url.set_host(Some(UNVERIFIED_HOST)).ok()?;
    url.set_fragment(None);
    if url.query().is_some() {
        let pairs: Vec<(String, String)> = url
            .query_pairs()
            .filter(|(k, _)| !LIBPQ_HOST_KEYS.iter().any(|h| k.eq_ignore_ascii_case(h)))
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        url.set_query(None);
        if !pairs.is_empty() {
            url.query_pairs_mut().extend_pairs(pairs);
        }
    }
    Some(url.into())
}

/// Rewrite a PostgreSQL URI as libpq reads it, which is not as a WHATWG URL: `#` has no
/// meaning, the user ends at the first `@` before a `/`, several comma-separated hosts may be
/// named, and `?host=`, `?hostaddr=` and `?service=` override them. The result names only the
/// invalid host, with every kept component percent-encoded so that libpq and URL parsers agree
/// on where each one ends. Credentials, the first port, the database and other parameters are
/// kept; anything libpq would reject is dropped.
fn poison_libpq_uri(scheme: &str, rest: &str) -> String {
    let mut out = format!("{scheme}://");
    let (userinfo, mut rest) = libpq_userinfo(rest);
    if let Some(info) = userinfo {
        let (user, password) = match info.split_once(':') {
            Some((user, password)) => (user, Some(password)),
            None => (info, None),
        };
        out.push_str(&component(user));
        if let Some(password) = password {
            out.push(':');
            out.push_str(&component(password));
        }
        out.push('@');
    }
    out.push_str(UNVERIFIED_HOST);

    // Hosts and ports, up to the database (`/`) or parameters (`?`).
    let mut port = None;
    let terminator = loop {
        if let Some(inner) = rest.strip_prefix('[') {
            let Some(end) = inner.find(']') else {
                return out;
            };
            rest = &inner[end + 1..];
        } else {
            rest = &rest[rest.find([':', '/', '?', ',']).unwrap_or(rest.len())..];
        }
        if let Some(after) = rest.strip_prefix(':') {
            let end = after.find(['/', '?', ',']).unwrap_or(after.len());
            if port.is_none() && !after[..end].is_empty() {
                port = Some(&after[..end]);
            }
            rest = &after[end..];
        }
        match rest.chars().next() {
            Some(',') => rest = &rest[1..],
            Some(c @ ('/' | '?')) => {
                rest = &rest[1..];
                break Some(c);
            }
            Some(_) => return out,
            None => break None,
        }
    };
    if let Some(port) = port.filter(|p| p.bytes().all(|b| b.is_ascii_digit())) {
        out.push(':');
        out.push_str(port);
    }
    let params = match terminator {
        Some('/') => {
            let (db, params) = match rest.split_once('?') {
                Some((db, params)) => (db, Some(params)),
                None => (rest, None),
            };
            out.push('/');
            out.push_str(&component(db));
            params
        }
        Some(_) => Some(rest),
        None => None,
    };
    let kept: Vec<String> = params
        .unwrap_or_default()
        .split('&')
        .filter_map(|param| {
            let (key, value) = param.split_once('=')?;
            let key: Cow<'_, [u8]> = percent_decode_str(key).into();
            (!value.contains('=') && !LIBPQ_HOST_KEYS.iter().any(|k| k.as_bytes() == key.as_ref()))
                .then(|| format!("{}={}", percent_encode(&key, COMPONENT), component(value)))
        })
        .collect();
    if !kept.is_empty() {
        out.push('?');
        out.push_str(&kept.join("&"));
    }
    out
}

/// libpq sees a user only when the first '@' precedes the database path.
fn libpq_userinfo(rest: &str) -> (Option<&str>, &str) {
    match rest.split_once('@') {
        Some((user, hosts)) if !user.contains('/') => (Some(user), hosts),
        _ => (None, rest),
    }
}

/// Parse a libpq keyword/value connection string (`host = h password='a b'`), or `None` if
/// libpq would reject it.
fn libpq_keywords(value: &str) -> Option<Vec<(String, String)>> {
    let mut chars = value.chars().peekable();
    let mut pairs = Vec::new();
    loop {
        while chars.next_if(libpq_space).is_some() {}
        if chars.peek().is_none() {
            return Some(pairs);
        }
        let mut key = String::new();
        while let Some(c) = chars.next_if(|c| *c != '=' && !libpq_space(c)) {
            key.push(c);
        }
        while chars.next_if(libpq_space).is_some() {}
        chars.next_if_eq(&'=')?;
        while chars.next_if(libpq_space).is_some() {}
        let mut val = String::new();
        if chars.next_if_eq(&'\'').is_some() {
            loop {
                match chars.next()? {
                    '\'' => break,
                    '\\' => val.push(chars.next()?),
                    c => val.push(c),
                }
            }
        } else {
            while let Some(c) = chars.next_if(|c| !libpq_space(c)) {
                if c == '\\' {
                    if let Some(escaped) = chars.next() {
                        val.push(escaped);
                    }
                } else {
                    val.push(c);
                }
            }
        }
        pairs.push((key, val));
    }
}

/// `isspace` in the C locale, which libpq uses to separate keywords.
fn libpq_space(c: &char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\x0b' | '\x0c' | '\r')
}

fn libpq_quote(value: &str) -> String {
    if !value.is_empty() && !value.contains(|c: char| c.is_whitespace() || c == '\'' || c == '\\') {
        return value.into();
    }
    format!("'{}'", value.replace('\\', "\\\\").replace('\'', "\\'"))
}

// Only RFC 3986 unreserved characters may survive a component rewrite.
const COMPONENT: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'.').remove(b'_').remove(b'~');

fn component(value: &str) -> String {
    let bytes: Cow<'_, [u8]> = percent_decode_str(value).into();
    percent_encode(&bytes, COMPONENT).to_string()
}

#[cfg(test)]
mod tests;
