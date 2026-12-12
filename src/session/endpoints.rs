//! Connection variables exposed by a verified service or withheld from a command.

use crate::manifest::Service;
use crate::runtime::env::service_urls;
use crate::runtime::preset::Preset;
use indexmap::IndexMap;
use percent_encoding::{percent_decode_str, percent_encode, AsciiSet, NON_ALPHANUMERIC};
use std::borrow::Cow;
use std::collections::BTreeMap;

/// Whether `value` contains `digits` as a whole port number, with no digit
/// directly before or after them (`:2412/`, `port=2412`, `2412`, never `:24123`).
fn mentions_port(value: &str, digits: &str) -> bool {
    let bytes = value.as_bytes();
    value.match_indices(digits).any(|(at, _)| {
        let before = at.checked_sub(1).map(|i| bytes[i]);
        let after = bytes.get(at + digits.len()).copied();
        !before.is_some_and(|b| b.is_ascii_digit()) && !after.is_some_and(|b| b.is_ascii_digit())
    })
}

/// Variables that point a command at this service, whether set by the provider or inherited
/// from the caller: its preset's, the names Stack renders for it (spelled as
/// the renderer (`service_urls`) spells them, its further ports' included), `<NAME>_HOST`, and
/// provider values naming any port it owns (`port` and `secondary`).
pub(super) fn binding_vars(
    name: &str,
    service: &Service,
    port: Option<u16>,
    reservations: &IndexMap<String, u16>,
    env: &IndexMap<String, String>,
    inherited: &IndexMap<String, String>,
) -> Vec<String> {
    let preset = service.preset.as_deref();
    let mut vars: Vec<String> = match preset {
        Some("postgres") => [
            "DATABASE_URL",
            "PGHOST",
            "PGHOSTADDR",
            "PGSERVICE",
            "PGPORT",
            "PGUSER",
            "PGDATABASE",
            "PGPASSWORD",
        ]
        .map(String::from)
        .to_vec(),
        Some("redis") => vec!["REDIS_URL".into()],
        _ => Vec::new(),
    };
    let rendered = service_urls(name, preset, port.unwrap_or(0), reservations);
    vars.extend(rendered.into_iter().map(|(k, _)| k));
    // `<NAME>_URL`, `<NAME>_PORT` as a service without a preset gets them, preset or not, and
    // `<NAME>_HOST` with the same spelling.
    for (key, _) in service_urls(name, None, 0, reservations) {
        if let Some(base) = key.strip_suffix("_URL") {
            vars.push(format!("{base}_HOST"));
        }
        vars.push(key);
    }
    // The upper-cased spelling withheld before the renderer's was used. The two differ for a
    // name such as `straße` (`STRASSE_HOST` here, `STRA_E_HOST` rendered); both stay withheld.
    let folded = name.to_uppercase().replace('-', "_");
    vars.extend(["HOST", "PORT", "URL"].map(|suffix| format!("{folded}_{suffix}")));
    let secondary = preset.and_then(Preset::find).map(|p| p.ports(name, reservations)).unwrap_or_default();
    let owned: Vec<_> = port.iter().chain(secondary.values()).map(u16::to_string).collect();
    vars.extend(env.iter().filter(|(_, v)| owned.iter().any(|p| mentions_port(v, p))).map(|(k, _)| k.clone()));
    let mut out: Vec<String> = Vec::new();
    for v in vars {
        // libpq falls back to its default host when PGHOST is unset, so it is always poisoned.
        let set = env.contains_key(&v) || inherited.contains_key(&v);
        if (set || (v == "PGHOST" && preset == Some("postgres")))
            && !out.contains(&v)
        {
            out.push(v);
        }
    }
    out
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
            let companion = matches!(key.as_str(), "PGHOST" | "PGUSER" | "PGDATABASE");
            if companion && env.get("PGPORT")?.parse::<u16>().ok()? != port {
                return None;
            }
            // The renderer only emits local addresses, port numbers and fixed postgres
            // defaults. Only overrides need parsing and credential redaction.
            if actual == &expected {
                return Some((key, expected));
            }
            let reserved = if companion { None } else { Some(address_port(&expected)?) };
            let masked = sanitize_endpoint(&key, actual, reserved)?;
            Some((key, masked))
        })
        .collect()
}

fn address_port(value: &str) -> Option<u16> {
    if value.contains("://") {
        return url::Url::parse(value).ok()?.port_or_known_default();
    }
    value.rsplit(':').next()?.parse().ok()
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
fn sanitize_endpoint(key: &str, value: &str, reserved: Option<u16>) -> Option<String> {
    let value = value.trim();
    if value.is_empty() || value.chars().any(char::is_control) {
        return None;
    }
    if key.ends_with("_PORT") || key == "PGPORT" {
        let port = value.parse::<u16>().ok()?;
        return (reserved.is_none_or(|p| p == port) && value.bytes().all(|b| b.is_ascii_digit())).then(|| value.to_string());
    }
    if value.contains("://") {
        return sanitize_url(value, reserved);
    }
    if value.contains('=') {
        return sanitize_kv_dsn(value, reserved);
    }
    if reserved.is_some() && address_port(value) != reserved {
        return None;
    }
    // Plain host, host:port, user, or database name: never accept whitespace or `@`.
    (!value.contains(char::is_whitespace) && !value.contains('@')).then(|| value.to_string())
}

fn sanitize_url(value: &str, reserved: Option<u16>) -> Option<String> {
    let mut parsed = url::Url::parse(value).ok()?;
    if reserved.is_some() && parsed.port_or_known_default() != reserved {
        return None;
    }
    // These parameters can redirect libpq after the authority has been parsed.
    if matches!(parsed.scheme(), "postgres" | "postgresql") && parsed.query_pairs().any(|(k, _)| {
        matches!(k.as_ref(), "host" | "hostaddr" | "service" | "port")
    }) {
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
fn sanitize_kv_dsn(value: &str, reserved: Option<u16>) -> Option<String> {
    let pairs = libpq_keywords(value)?;
    let port = pairs.iter().rev().find(|(k, _)| k == "port").and_then(|(_, v)| v.parse().ok());
    if pairs.is_empty() || (reserved.is_some() && port != reserved) {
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
    let mut rest = rest;
    if let Some(at) = rest
        .find(['@', '/'])
        .filter(|i| rest.as_bytes()[*i] == b'@')
    {
        let (user, password) = match rest[..at].split_once(':') {
            Some((user, password)) => (user, Some(password)),
            None => (&rest[..at], None),
        };
        out.push_str(&component(user));
        if let Some(password) = password {
            out.push(':');
            out.push_str(&component(password));
        }
        out.push('@');
        rest = &rest[at + 1..];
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
