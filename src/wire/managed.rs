//! The two queries Stack asks of servers it configured itself. No fallback,
//! client settings, URLs or untrusted reply text in diagnostics.
use super::{digits, postgres_conversation, redis_line, Asked, Conn, PostgresTarget, Stream, MESSAGE_LIMIT, TIMEOUT};
use crate::security::auth::{random, Credentials, Scram, ITERATIONS};
use crate::security::{socket, Kind};
use crate::supervisor::Proc;
use base64::{engine::general_purpose::STANDARD, Engine};
use aws_lc_rs::{digest, hmac};
use std::net::SocketAddr;
use std::time::Instant;

pub(crate) fn data_dir(creds: &Credentials, process: &Proc) -> Result<String, String> {
    query(creds, process, "select current_setting('data_directory')")
}

pub(crate) fn encoding(creds: &Credentials, process: &Proc) -> Result<String, String> {
    query(creds, process, "show server_encoding")
}

fn query(creds: &Credentials, process: &Proc, query: &str) -> Result<String, String> {
    let addr = SocketAddr::from(([127, 0, 0, 1], creds.port));
    if !process.alive() {
        return Err("supervised process changed".into());
    }
    let mut conn = match &creds.socket {
        None => Conn::open(addr).map_err(|_| "cannot reach the managed loopback listener")?,
        Some(dir) => {
            let deadline = Instant::now() + crate::process::bounded(TIMEOUT);
            let stream = socket::connect(dir, process).map_err(|e| format!("cannot confirm the managed Unix socket: {e}"))?;
            Conn { stream: Stream::Unix(stream), deadline, read: 0 }
        }
    };
    let result = match creds.endpoint.kind {
        Kind::Postgres => {
            let target = PostgresTarget { addr, user: "postgres".into(), database: "postgres".into() };
            let keys = creds.scram.as_ref().ok_or("missing Postgres SCRAM keys")?;
            match postgres_conversation(&mut conn, &target, query, Some(keys)) {
                Ok((Asked::Answer(text), _)) => {
                    text.strip_suffix('\n').filter(|s| !s.is_empty() && !s.contains(['\n', '\r', '\0'])).map(str::to_owned)
                }
                _ => None,
            }
            .ok_or("Postgres SCRAM authentication or identity query failed")?
        }
        Kind::Redis => redis(&mut conn, &creds.password).map_err(|_| "Valkey authentication or identity query failed")?,
    };
    conn.left()?;
    if !process.alive() {
        return Err("supervised process changed during verification".into());
    }
    Ok(result)
}

pub(super) fn redis(conn: &mut Conn, password: &str) -> Result<String, String> {
    if password.is_empty() {
        return Err("missing password".into());
    }
    conn.send(format!("*2\r\n$4\r\nAUTH\r\n${}\r\n{password}\r\n", password.len()).as_bytes())?;
    if redis_line(conn)? != "+OK" {
        return Err("AUTH failed".into());
    }
    conn.send(b"*3\r\n$6\r\nCONFIG\r\n$3\r\nGET\r\n$3\r\ndir\r\n")?;
    if redis_line(conn)? != "*2" || redis_line(conn)? != "$3" || redis_line(conn)? != "dir" {
        return Err("unexpected CONFIG response".into());
    }
    let len =
        redis_line(conn)?.strip_prefix('$').and_then(digits).filter(|len| (1..=MESSAGE_LIMIT).contains(len)).ok_or("invalid dir length")?;
    let mut value = vec![0; len + 2];
    conn.fill(&mut value)?;
    if !value.ends_with(b"\r\n") || value[..len].iter().any(|b| matches!(b, 0 | b'\r' | b'\n')) {
        return Err("malformed dir".into());
    }
    value.truncate(len);
    String::from_utf8(value).map_err(|_| "invalid dir".into())
}

fn request((kind, body): (u8, Vec<u8>), code: u32) -> Result<Vec<u8>, String> {
    if kind != b'R' || !body.starts_with(&code.to_be_bytes()) {
        return Err("unexpected SCRAM authentication state".into());
    }
    Ok(body[4..].to_vec())
}

fn password_message(conn: &mut Conn, data: &[u8]) -> Result<(), String> {
    let mut out = vec![b'p'];
    out.extend(((data.len() + 4) as u32).to_be_bytes());
    out.extend(data);
    conn.send(&out)
}

const MECHANISM: &[u8] = b"SCRAM-SHA-256\0";

/// RFC 5802 / 7677 with exactly the challenge the owned preset generates.
/// No negotiation, mandatory extensions or optional attributes are needed.
pub(super) fn authenticate(
    conn: &mut Conn,
    next: &mut impl FnMut(&mut Conn) -> Result<(u8, Vec<u8>), String>,
    keys: &Scram,
) -> Result<(), String> {
    if request(next(conn)?, 10)? != b"SCRAM-SHA-256\0\0" {
        return Err("unexpected SASL mechanisms".into());
    }
    let nonce = STANDARD.encode(random::<18>().map_err(|_| "cannot generate SCRAM nonce")?);
    let first = format!("n=,r={nonce}");
    let mut init = MECHANISM.to_vec();
    init.extend(((first.len() + 3) as u32).to_be_bytes());
    init.extend(b"n,,");
    init.extend(first.as_bytes());
    password_message(conn, &init)?;

    let challenge = request(next(conn)?, 11)?;
    let challenge = std::str::from_utf8(&challenge).map_err(|_| "invalid SCRAM challenge")?;
    let full = challenge_nonce(challenge, &nonce, keys)?;
    conn.left()?;
    let last = format!("c=biws,r={full}");
    let auth = format!("{first},{challenge},{last}");
    let client = keys.client();
    let stored = digest::digest(&digest::SHA256, client.as_ref());
    let sig = hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, stored.as_ref()), auth.as_bytes());
    let proof: Vec<u8> = client.as_ref().iter().zip(sig.as_ref()).map(|(a, b)| a ^ b).collect();
    password_message(conn, format!("{last},p={}", STANDARD.encode(proof)).as_bytes())?;

    let final_message = request(next(conn)?, 12)?;
    let server = hmac::Key::new(hmac::HMAC_SHA256, keys.server().as_ref());
    check_final(&final_message, &server, auth.as_bytes())
}

fn challenge_nonce<'a>(challenge: &'a str, nonce: &str, keys: &Scram) -> Result<&'a str, String> {
    let suffix = format!(",s={},i={ITERATIONS}", STANDARD.encode(keys.salt));
    let full = challenge.strip_prefix("r=").and_then(|s| s.strip_suffix(&suffix)).ok_or("unexpected SCRAM challenge")?;
    let extra = full.strip_prefix(nonce).ok_or("mismatched SCRAM nonce")?;
    if extra.is_empty() || extra.len() > 128 || !extra.bytes().all(|b| b.is_ascii_graphic() && b != b',') {
        return Err("invalid SCRAM nonce".into());
    }
    Ok(full)
}

fn check_final(message: &[u8], server: &hmac::Key, auth: &[u8]) -> Result<(), String> {
    let value = message.strip_prefix(b"v=").filter(|s| s.len() == 44).ok_or("invalid SCRAM final message")?;
    let proof = STANDARD.decode(value).map_err(|_| "invalid SCRAM proof")?;
    hmac::verify(server, auth, &proof).map_err(|_| "server SCRAM signature did not verify".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_prescribed_challenge_and_exact_generation_are_accepted() {
        let keys = Scram::new("synthetic-only").unwrap();
        let salt = STANDARD.encode(keys.salt);
        let suffix = format!(",s={salt},i=4096");
        let good = format!("r=prefix-extra{suffix}");
        assert_eq!(challenge_nonce(&good, "prefix", &keys).unwrap(), "prefix-extra");
        let other = Scram::new("synthetic-only").unwrap();
        assert!(challenge_nonce(&good, "prefix", &other).is_err());
        for invalid in [
            format!("m=req,{good}"),
            format!("r=prefix{suffix}"),
            format!("r=prefix \t{suffix}"),
            format!("r=prefix,r=prefix-extra{suffix}"),
            format!("r=prefix-extra,s={salt}{suffix}"),
            format!("{good},i=4096"),
            format!("{good},m=more"),
            good.replace("4096", "999999999"),
            good.replace("4096", "04096"),
            good.replace(&salt, salt.trim_end_matches('=')),
            good.replace(&salt, &format!("{salt}=")),
        ] {
            assert!(challenge_nonce(&invalid, "prefix", &keys).is_err());
        }
    }

    #[test]
    fn a_verifier_must_be_the_only_field_and_cover_this_exchange() {
        let key = hmac::Key::new(hmac::HMAC_SHA256, b"fixture-server");
        let valid = format!("v={}", STANDARD.encode(hmac::sign(&key, b"test exchange")));
        check_final(valid.as_bytes(), &key, b"test exchange").unwrap();
        assert!(check_final(valid.as_bytes(), &key, b"other exchange").is_err());
        for invalid in [format!("{valid},e=unknown"), format!("{valid},{valid}"), format!("e=test,{valid}"), valid.trim_end_matches('=').into()]
        {
            assert!(check_final(invalid.as_bytes(), &key, b"test exchange").is_err());
        }
    }
}
