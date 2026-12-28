use super::*;
use crate::runtime::testutil::{ok, plain_http, serve, OneShotFixture, ProxyFixture, RedirectFixture};
use std::io::Read;

const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(300);

/// Byte limit for the synthetic downloads below.
const LIMIT: u64 = 256 * 1024 * 1024;

/// Downloads `url` with `config` through the production connector and reads the file back.
fn download_with(url: &str, config: ureq::config::Config) -> Result<Vec<u8>, Error> {
    let dir = tempfile::tempdir().unwrap();
    let (mut file, fetched) = download(url, config, dir.path(), &Expect::limit(LIMIT))?;
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0, "the download has no name");
    let mut out = Vec::new();
    file.read_to_end(&mut out).unwrap();
    assert_eq!(fetched, Fetched { sha256: crate::hash::sha256_hex(&out), size: out.len() as u64 });
    Ok(out)
}

fn direct_download_config() -> ureq::config::Config {
    ureq::Agent::config_builder()
        .timeout_global(Some(DOWNLOAD_TIMEOUT))
        .timeout_connect(Some(std::time::Duration::from_secs(30)))
        .max_redirects(5)
        .proxy(None)
        .build()
}

fn download_through(url: &str, config: ureq::config::Config, connector: impl ureq::unversioned::transport::Connector<()>) -> Result<Vec<u8>, Error> {
    let dir = tempfile::tempdir().unwrap();
    let (mut file, _) = download_via(url, config, connector, dir.path(), &Expect::limit(LIMIT))?;
    let mut out = Vec::new();
    file.read_to_end(&mut out).unwrap();
    Ok(out)
}

#[test]
fn download_rejects_unsuccessful_status_codes_before_reading_the_body() {
    let fixture = OneShotFixture::spawn(
        b"HTTP/1.1 600 Fixture\r\nContent-Length: 1024\r\nConnection: close\r\n\r\n".to_vec(),
    );
    let err = download_with(&format!("http://{}/tool.tar.gz", fixture.addr), direct_download_config()).unwrap_err();
    drop(fixture);
    assert!(matches!(err, Error::Status(600)), "{err:?}");
    assert_eq!(err.to_string(), "http status: 600");

    for (status, body, expected_ok) in [
        (304u16, b"".as_slice(), false),
        (404, b"missing".as_slice(), false),
        (202, b"pending".as_slice(), false),
        (204, b"".as_slice(), false),
        (206, b"partial-archive".as_slice(), false),
        (200, b"archive-bytes".as_slice(), true),
    ] {
        let length = match status {
            204 | 304 => String::new(),
            _ => format!("Content-Length: {}\r\n", body.len() + if expected_ok { 0 } else { 1024 }),
        };
        let mut response =
            format!("HTTP/1.1 {status} Fixture\r\n{length}Connection: close\r\n\r\n").into_bytes();
        response.extend_from_slice(body);
        let fixture = OneShotFixture::spawn(response);
        let result = download_with(&format!("http://{}/tool.tar.gz", fixture.addr), direct_download_config());
        drop(fixture);
        if expected_ok {
            assert_eq!(result.unwrap(), body);
        } else {
            let err = result.unwrap_err();
            assert!(matches!(err, Error::Status(s) if s == status), "status {status}: {err:?}");
            assert_eq!(err.to_string(), format!("http status: {status}"));
        }
    }

    let target = OneShotFixture::spawn(
        b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-1023/4096\r\nContent-Length: 1024\r\nConnection: close\r\n\r\n".to_vec(),
    );
    let redirect = OneShotFixture::spawn(
        format!("HTTP/1.1 302 Found\r\nLocation: http://{}/tool.tar.gz\r\nContent-Length: 0\r\nConnection: close\r\n\r\n", target.addr)
            .into_bytes(),
    );
    let result = download_with(&format!("http://{}/tool.tar.gz", redirect.addr), direct_download_config());
    drop(redirect);
    drop(target);
    let err = result.unwrap_err();
    assert!(matches!(err, Error::Status(206)), "{err:?}");
}

#[test]
fn download_omits_malformed_redirect_location() {
    let cases: &[(&str, &[u8], &[&str])] = &[
        (
            "opaque-c1-control",
            b"HTTP/1.1 302 Found\r\nLocation: https://example.invalid/\xc2\x9b31m/file?token=secret-query\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            &["example.invalid", "31m", "secret-query"],
        ),
        (
            "ascii-tab",
            b"HTTP/1.1 307 Temporary Redirect\r\nLocation: http://example.invalid/bad\tpath?token=secret-tab\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            &["example.invalid", "bad", "secret-tab"],
        ),
        (
            "relative-escape",
            b"HTTP/1.1 302 Found\r\nLocation: ../../escape?token=secret-escape\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            &["escape", "secret-escape"],
        ),
        (
            "unknown-scheme",
            b"HTTP/1.1 302 Found\r\nLocation: evilscheme://example.invalid/file?token=secret-scheme\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            &["evilscheme", "example.invalid", "secret-scheme"],
        ),
    ];

    for &(label, response, hidden) in cases {
        let fixture = OneShotFixture::spawn(response.to_vec());
        let err = download_with(
            &format!("http://{}/tool.tar.gz", fixture.addr),
            direct_download_config(),
        )
        .unwrap_err();
        drop(fixture);
        assert!(matches!(err, Error::Download(_)), "{label}: {err:?}");
        assert!(
            err.to_string().contains("invalid download redirect location"),
            "{label}: {}",
            err
        );
        assert!(
            !err.to_string().contains(['\t', '\n', '\r', '\x1b', '\u{9b}']),
            "{label}: {}",
            err
        );
        for fragment in hidden {
            assert!(
                !err.to_string().contains(fragment),
                "{label}: leaked {fragment:?} in {}",
                err
            );
        }
    }
}

#[test]
fn require_https_only_maps_to_the_static_redirect_error() {
    let reason = download_err(ureq::Error::RequireHttpsOnly(
        "http://example.invalid/\u{1b}[31m?token=secret".into(),
    ));
    assert_eq!(reason, BAD_REDIRECT);
}

#[test]
fn download_follows_a_redirect_without_reading_its_body() {
    use std::io::Write;
    let target = OneShotFixture::spawn(
        b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\npayload".to_vec(),
    );
    let location = format!("http://{}/archive?X-Signature=secret", target.addr);
    let redirect = RedirectFixture::spawn(move |_, mut stream, stop_rx| {
        let head = format!(
            "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 1048576\r\n\r\n"
        );
        if stream.write_all(head.as_bytes()).is_ok() && stream.write_all(&[b'x'; 512]).is_ok() {
            let _ = stream.flush();
            let _ = stop_rx.recv_timeout(std::time::Duration::from_secs(30));
        }
    });
    let config = ureq::Agent::config_builder()
        .timeout_global(Some(std::time::Duration::from_secs(20)))
        .proxy(None)
        .build();
    let result = download_with(&format!("http://{}/tool.tar.gz", redirect.addr), config);
    assert_eq!(redirect.served(), 1);
    drop(redirect);
    drop(target);
    assert_eq!(result.unwrap(), b"payload");
}

#[test]
fn download_stops_after_five_redirects() {
    use std::io::Write;
    let fixture = RedirectFixture::spawn(|n, mut stream, _| {
        let head = format!(
            "HTTP/1.1 307 Temporary Redirect\r\nLocation: /hop{n}?token=secret-hop\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        let _ = stream.write_all(head.as_bytes());
    });
    let err = download_with(&format!("http://{}/tool.tar.gz", fixture.addr), direct_download_config()).unwrap_err();
    let served = fixture.served();
    drop(fixture);
    assert_eq!(served, 1 + MAX_REDIRECTS as usize, "{err:?}");
    assert!(matches!(err, Error::Download(_)), "{err:?}");
    assert!(err.to_string().contains("too many redirects"), "{}", err.to_string());
    assert!(!err.to_string().contains("secret-hop"), "{}", err.to_string());
}

#[test]
fn a_hop_uses_the_earlier_of_the_request_and_callers_deadlines() {
    let early = Instant::now() + Duration::from_secs(60);
    let late = early + Duration::from_secs(60);
    for (request, caller) in [
        (Some(early), Some(late)),
        (Some(late), Some(early)),
        (Some(early), None),
        (None, Some(early)),
    ] {
        let _scope = crate::process::deadline_scope(caller);
        let before = Instant::now();
        let left = hop_timeout(request).unwrap().unwrap();
        let after = Instant::now();
        assert!(before + left <= early && early <= after + left, "{request:?}, {caller:?}: {left:?}");
    }
    assert_eq!(hop_timeout(None), Ok(None));
}

#[test]
fn cancellation_during_a_download_stops_the_next_redirect_hop() {
    let cancel = crate::process::Cancel::new();
    let _scope = crate::process::cancellation_scope(Some(cancel.clone()));
    let fixture = RedirectFixture::spawn(move |n, mut stream, _| {
        if n == 0 {
            cancel.cancel();
            let _ = stream.write_all(b"HTTP/1.1 302 Found\r\nLocation: /next\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        } else {
            let _ = stream.write_all(&ok(b"too late"));
        }
    });
    let result = download_with(&format!("http://{}/tool", fixture.addr), plain_http());
    assert_eq!(fixture.served(), 1, "a cancelled call followed the redirect: {result:?}");
    assert!(matches!(result, Err(Error::Download(ref why)) if why == "timeout: global"), "{result:?}");
}

#[test]
fn one_deadline_covers_every_redirect_hop() {
    use std::io::Write;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;
    const HOP: Duration = Duration::from_millis(700);
    const TIMEOUT: Duration = Duration::from_secs(2);
    let final_served = std::sync::Arc::new(AtomicBool::new(false));
    let served_200 = final_served.clone();
    let fixture = RedirectFixture::spawn(move |n, mut stream, stop_rx| {
        if n > 0 {
            let _ = stop_rx.recv_timeout(HOP);
        }
        let response = if n < MAX_REDIRECTS as usize {
            format!("HTTP/1.1 302 Found\r\nLocation: /hop{n}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
        } else {
            served_200.store(true, Ordering::SeqCst);
            "HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\npayload".into()
        };
        let _ = stream.write_all(response.as_bytes());
    });
    let config = ureq::Agent::config_builder().timeout_global(Some(TIMEOUT)).proxy(None).build();
    let result = download_with(&format!("http://{}/tool.tar.gz", fixture.addr), config);
    let served = fixture.served();
    drop(fixture);
    let err = result.unwrap_err();
    assert!(matches!(err, Error::Download(_)), "{err:?}");
    assert!(err.to_string().contains("timeout: global"), "{}", err.to_string());
    assert!(!final_served.load(Ordering::SeqCst), "the final target was never answered");
    assert!(served >= 2, "{served} requests: no redirect was followed");
    assert!(served < 1 + MAX_REDIRECTS as usize, "{served} requests: the chain did not run out");
}

/// Reports every connection as TLS, so loopback fixtures can stand in for HTTPS servers.
#[derive(Debug)]
struct PretendTls;

impl<In: ureq::unversioned::transport::Transport> ureq::unversioned::transport::Connector<In> for PretendTls {
    type Out = PretendTlsTransport<In>;

    fn connect(
        &self,
        _: &ureq::unversioned::transport::ConnectionDetails,
        chained: Option<In>,
    ) -> std::result::Result<Option<Self::Out>, ureq::Error> {
        Ok(chained.map(PretendTlsTransport))
    }
}

#[derive(Debug)]
struct PretendTlsTransport<T>(T);

impl<T: ureq::unversioned::transport::Transport> ureq::unversioned::transport::Transport for PretendTlsTransport<T> {
    fn buffers(&mut self) -> &mut dyn ureq::unversioned::transport::Buffers {
        self.0.buffers()
    }

    fn transmit_output(
        &mut self,
        amount: usize,
        timeout: ureq::unversioned::transport::NextTimeout,
    ) -> std::result::Result<(), ureq::Error> {
        self.0.transmit_output(amount, timeout)
    }

    fn await_input(&mut self, timeout: ureq::unversioned::transport::NextTimeout) -> std::result::Result<bool, ureq::Error> {
        self.0.await_input(timeout)
    }

    fn is_open(&mut self) -> bool {
        self.0.is_open()
    }

    fn is_tls(&self) -> bool {
        true
    }
}

fn pretend_https() -> impl ureq::unversioned::transport::Connector<()> {
    use ureq::unversioned::transport::Connector;
    ().chain(ureq::unversioned::transport::TcpConnector::default()).chain(PretendTls)
}

#[test]
fn production_downloads_refuse_a_redirect_to_plain_http_before_requesting_it() {
    use std::io::Write;
    let plain = RedirectFixture::spawn(|_, mut stream, _| {
        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\npayload");
    });
    let location = format!("http://{}/tool.tar.gz?X-Amz-Signature=secret-signature", plain.addr);
    let https = RedirectFixture::spawn(move |_, mut stream, _| {
        let head = format!("HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        let _ = stream.write_all(head.as_bytes());
    });
    let config = config(DOWNLOAD_TIMEOUT).proxy(None).build();
    assert!(config.https_only());
    let result = download_through(&format!("https://{}/tool.tar.gz", https.addr), config, pretend_https());
    let (redirected, requested) = (https.served(), plain.served());
    drop(https);
    drop(plain);
    let err = result.unwrap_err();
    assert!(matches!(err, Error::Download(_)), "{err:?}");
    assert!(err.to_string().ends_with(BAD_REDIRECT), "{}", err.to_string());
    assert!(!err.to_string().contains("secret-signature"), "{}", err.to_string());
    assert_eq!(redirected, 1, "the HTTPS fixture answers once");
    assert_eq!(requested, 0, "the plain HTTP target is never asked");
}

#[test]
fn download_succeeds_at_exactly_five_redirects() {
    use std::io::Write;
    let fixture = RedirectFixture::spawn(|n, mut stream, _| {
        let response = if n < MAX_REDIRECTS as usize {
            format!("HTTP/1.1 302 Found\r\nLocation: /hop{n}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
        } else {
            "HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\npayload".into()
        };
        let _ = stream.write_all(response.as_bytes());
    });
    let result = download_with(&format!("http://{}/tool.tar.gz", fixture.addr), direct_download_config());
    let served = fixture.served();
    drop(fixture);
    assert_eq!(result.unwrap(), b"payload");
    assert_eq!(served, 1 + MAX_REDIRECTS as usize);
}

#[test]
fn redirect_targets_refuse_dot_segments_however_they_are_spelled() {
    let from = url::Url::parse("https://example.invalid/releases/tool.tar.gz").unwrap();
    for location in [
        "./asset",
        "../asset",
        "/a/../asset",
        "/a/%2e%2e/asset",
        "/a/%2E%2e/asset",
        "/a/.%2e/asset",
        "/a/%2e./asset",
        "/a/%2e/asset",
        "/a\\..\\asset",
        "/a\\asset",
        "\\\\evil.invalid/asset",
        "https://example.invalid/a/../asset",
        "https:..",
        "https:../asset",
        "https:./asset",
        "https:%2e%2e/asset",
        "https:.%2E/asset",
        "HTTPS:../asset",
        "https:/../asset",
        "https:asset",
        "http:../asset",
    ] {
        assert_eq!(redirect_target(&from, location.as_bytes()), None, "{location}");
    }
    for (location, expected) in [
        ("/a/asset?x=..", "https://example.invalid/a/asset?x=.."),
        ("asset.tar.gz", "https://example.invalid/releases/asset.tar.gz"),
        ("//cdn.invalid/a/..b", "https://cdn.invalid/a/..b"),
        ("/a/b:c", "https://example.invalid/a/b:c"),
        ("asset?at=12:00", "https://example.invalid/releases/asset?at=12:00"),
    ] {
        assert_eq!(redirect_target(&from, location.as_bytes()).map(String::from).as_deref(), Some(expected), "{location}");
    }
}

#[test]
fn download_through_connect_proxy_bounds_stalled_reply_and_succeeds_with_tunnel() {
    use std::io::{BufRead, BufReader, Write};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    for url in [
        "http://example.invalid/tool.tar.gz",
        "https://example.invalid/tool.tar.gz",
    ] {
        let fixture = ProxyFixture::spawn(move |mut stream, stop_rx| {
            if let Ok(clone) = stream.try_clone() {
                let mut reader = BufReader::new(clone);
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap_or(0) > 0 && line != "\r\n" {
                    line.clear();
                }
            }
            if stream
                .write_all(b"HTTP/1.1 200 Connection established\r\n")
                .is_ok()
            {
                let _ = stream.flush();
                let _ = stop_rx.recv_timeout(Duration::from_secs(30));
            }
        });

        let config = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(10)))
            .timeout_connect(Some(Duration::from_millis(200)))
            .max_redirects(5)
            .proxy(Some(ureq::Proxy::new(&format!("http://{}", fixture.addr)).unwrap()))
            .build();
        let result = download_with(url, config);
        drop(fixture);

        let err = result.unwrap_err();
        assert!(matches!(err, Error::Download(_)), "{url}: {err:?}");
        assert!(
            err.to_string().contains("timeout: connect"),
            "{url}: expected connect timeout, got: {}",
            err
        );
    }

    let connect_line = Arc::new(Mutex::new(String::new()));
    let seen_connect = connect_line.clone();
    let fixture = ProxyFixture::spawn(move |mut stream, _stop_rx| {
        let Ok(clone) = stream.try_clone() else {
            return;
        };
        let mut reader = BufReader::new(clone);
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        *seen_connect.lock().unwrap() = line.trim().to_string();
        line.clear();
        while reader.read_line(&mut line).unwrap_or(0) > 0 && line != "\r\n" {
            line.clear();
        }
        if stream
            .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
            .is_err()
        {
            return;
        }
        let _ = stream.flush();
        line.clear();
        while reader.read_line(&mut line).unwrap_or(0) > 0 && line != "\r\n" {
            line.clear();
        }
        if stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\n")
            .is_err()
        {
            return;
        }
        let _ = stream.flush();
        let _ = stream.write_all(b"payload");
        let _ = stream.flush();
    });

    let config = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(30)))
        .timeout_connect(Some(Duration::from_secs(10)))
        .max_redirects(5)
        .proxy(Some(ureq::Proxy::new(&format!("http://{}", fixture.addr)).unwrap()))
        .build();
    let result = download_with("http://example.invalid/tool.tar.gz", config);
    drop(fixture);

    assert_eq!(result.unwrap(), b"payload");
    assert!(
        connect_line.lock().unwrap().starts_with("CONNECT example.invalid:80 "),
        "proxy should have received CONNECT: {:?}",
        connect_line.lock().unwrap()
    );
}

/// A configuration that gives up on a connection after `connect`.
fn connecting_within(connect: Duration, proxy: Option<ureq::Proxy>) -> ureq::config::Config {
    ureq::Agent::config_builder().timeout_global(Some(DOWNLOAD_TIMEOUT)).timeout_connect(Some(connect)).proxy(proxy).build()
}

#[test]
fn a_request_that_found_no_connection_in_time_is_made_once_more() {
    let stalled = std::sync::OnceLock::new();
    let proxy = RedirectFixture::spawn(move |n, mut stream, _| {
        if n == 0 {
            let _ = stalled.set(stream);
            return;
        }
        let _ = stream.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n");
        let _ = stream.read(&mut [0; 1024]);
        let _ = stream.write_all(&ok(b"payload"));
    });
    let through = ureq::Proxy::new(&format!("http://{}", proxy.addr)).unwrap();
    let result = download_with("http://example.invalid/tool", connecting_within(Duration::from_secs(3), Some(through)));
    assert_eq!(result.unwrap(), b"payload");
    assert_eq!(proxy.served(), 2);
}

#[test]
fn a_server_that_cannot_answer_for_now_is_asked_again() {
    let busy = |status: &str| format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").into_bytes();
    for (first, times) in [("502 Bad Gateway", 1), ("503 Busy", 2), ("504 Gateway Timeout", 1), ("500 Broken", 0), ("404 Not Found", 0)] {
        let answer = busy(first);
        let server = RedirectFixture::spawn(move |n, mut stream, _| {
            let _ = stream.write_all(&if n < times.max(1) { answer.clone() } else { ok(b"payload") });
        });
        let result = download_with(&format!("http://{}/tool", server.addr), plain_http());
        assert_eq!((result.is_ok(), server.served()), (times > 0, 1 + times), "{first}: {result:?}");
    }
}

#[test]
fn a_busy_server_is_not_asked_again_without_the_time_for_it() {
    for scoped in [false, true] {
        let server = serve(b"HTTP/1.1 503 Busy\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec());
        let short = Duration::from_secs(7);
        let _deadline = crate::process::deadline_scope(scoped.then(|| Instant::now() + short));
        let config = if scoped { plain_http() } else { ureq::Agent::config_builder().timeout_global(Some(short)).build() };
        let began = Instant::now();
        let error = download_with(&format!("http://{}/tool", server.addr), config).unwrap_err().to_string();
        assert!(error.contains("503") && began.elapsed() < short, "scoped {scoped}: {error} after {:?}", began.elapsed());
        assert_eq!(server.served(), 4);
    }
}

#[test]
fn a_busy_server_is_not_asked_even_once_more_without_the_time_for_it() {
    let server = serve(b"HTTP/1.1 503 Busy\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec());
    let config = ureq::Agent::config_builder().timeout_global(Some(RETRY_PAUSES[0])).build();
    assert!(download_with(&format!("http://{}/tool", server.addr), config).is_err());
    assert!(server.served() < 2);
}

#[test]
fn a_busy_server_is_quoted_when_the_time_runs_out_on_the_next_request() {
    let server = RedirectFixture::spawn(|n, mut stream, _| {
        if n > 0 {
            std::thread::sleep(Duration::from_secs(4));
        }
        let _ = stream.write_all(b"HTTP/1.1 503 Busy\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    });
    let config = ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(3))).build();
    let error = download_with(&format!("http://{}/tool", server.addr), config).unwrap_err().to_string();
    assert!(error.contains("503"), "{error}");
}

#[test]
fn cancelling_ends_the_wait_for_a_busy_server() {
    let server = serve(b"HTTP/1.1 503 Busy\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec());
    let cancel = crate::process::Cancel::new();
    let _scope = crate::process::cancellation_scope(Some(cancel.clone()));
    let began = Instant::now();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            while server.served() < 4 && began.elapsed() < Duration::from_secs(30) {
                std::thread::sleep(Duration::from_millis(10));
            }
            cancel.cancel();
        });
        assert!(download_with(&format!("http://{}/tool", server.addr), plain_http()).is_err());
        assert!(began.elapsed() < Duration::from_secs(7), "waited {:?}", began.elapsed());
    });
    assert_eq!(server.served(), 4);
}

/// The error of a lookup that failed with `code`, as the system's resolver gives it.
fn failed_lookup(code: libc::c_int) -> ureq::Error {
    std::io::Error::other(format!("failed to lookup address information: {}", lookup_failure(code))).into()
}

/// Makes the error of one lookup; `None` for a lookup that finds the server.
type Failure = Option<fn() -> ureq::Error>;
const AGAIN: Failure = Some(|| failed_lookup(libc::EAI_AGAIN));
const NO_NAME: Failure = Some(|| failed_lookup(libc::EAI_NONAME));
const NO_TIME: Failure = Some(|| ureq::Error::Timeout(ureq::Timeout::Global));

/// Answers its lookups with `answers`, one after the other, and finds the server at `port` in any
/// later one.
#[derive(Debug)]
struct Lookups {
    port: u16,
    answers: &'static [Failure],
    asked: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl ureq::unversioned::resolver::Resolver for Lookups {
    fn resolve(
        &self,
        _: &ureq::http::Uri,
        _: &ureq::config::Config,
        _: ureq::unversioned::transport::NextTimeout,
    ) -> Result<ureq::unversioned::resolver::ResolvedSocketAddrs, ureq::Error> {
        if let Some(Some(failure)) = self.answers.get(self.asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst)) {
            return Err(failure());
        }
        let mut found = self.empty();
        found.push(([127, 0, 0, 1], self.port).into());
        Ok(found)
    }
}

/// The status, or the error, of a GET by `deadline` whose lookups are those of [`Lookups`], from a
/// server that is busy at first, on a machine that has a route or not, and how many lookups were
/// made.
fn get_with_lookups(answers: &'static [Failure], routed: bool, deadline: Option<Instant>) -> (Result<u16, String>, usize) {
    let server = RedirectFixture::spawn(move |n, mut stream, _| {
        let busy = b"HTTP/1.1 503 Busy\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec();
        let _ = stream.write_all(&if n == 0 { busy } else { ok(b"payload") });
    });
    let asked = std::sync::Arc::default();
    let lookups = Lookups { port: server.addr.port(), answers, asked: std::sync::Arc::clone(&asked) };
    let agent = ureq::Agent::with_parts(plain_http(), crate::oci::bounded_connector(), lookups);
    let result = follow(|url| agent.get(url), "http://tools.example/tool", deadline, 0, "no location", || routed);
    (result.map(|(resp, _)| resp.status().as_u16()), asked.load(std::sync::atomic::Ordering::SeqCst))
}

/// A lookup that failed for now is made again, on a machine that has a route; the error of the last
/// request is the one given, unless the server has answered: then its answer is.
#[test]
fn a_temporary_lookup_failure_is_tried_again_until_the_server_answered() {
    type Case = (&'static [Failure], bool, Result<u16, Failure>, usize);
    let cases: [Case; 7] = [
        (&[AGAIN], true, Ok(200), 3),
        (&[AGAIN], false, Err(AGAIN), 1),
        (&[None, AGAIN], true, Ok(503), 2),
        (&[AGAIN, None, AGAIN], true, Ok(503), 3),
        (&[NO_NAME], true, Err(NO_NAME), 1),
        (&[AGAIN, NO_NAME], true, Err(NO_NAME), 2),
        (&[AGAIN, NO_TIME], true, Err(NO_TIME), 2),
    ];
    let wrong: Vec<_> = cases
        .into_iter()
        .enumerate()
        .map(|(n, (answers, routed, expected, asked))| (n, get_with_lookups(answers, routed, None), (expected.map_err(|e| e.unwrap()().to_string()), asked)))
        .filter(|(_, got, expected)| got != expected)
        .collect();
    assert!(wrong.is_empty(), "(case, got, expected): {wrong:#?}");
}

/// The pause before the next request counts: none starts ten seconds after the first.
#[test]
fn a_failed_lookup_is_tried_again_only_within_ten_seconds_of_the_first_request() {
    let failed = failed_lookup(libc::EAI_AGAIN);
    for (passed, pause, again) in [(0, 500, true), (5_000, 500, true), (9_000, 500, true), (9_700, 500, false), (7_000, 4_000, false), (10_000, 0, false)] {
        let began = Instant::now().checked_sub(Duration::from_millis(passed)).unwrap();
        for routed in [false, true] {
            assert_eq!(unresolved(&failed, began, Duration::from_millis(pause), || routed), again && routed, "{passed} ms after the first request, a pause of {pause} ms, routed {routed}");
        }
    }
}

#[test]
fn a_failed_lookup_is_not_tried_again_without_the_time_for_it() {
    let began = Instant::now();
    let short = Duration::from_millis(400);
    let (result, asked) = get_with_lookups(&[AGAIN, AGAIN], true, Some(began + short));
    assert!(result.as_ref().is_err_and(|e| e.ends_with(&lookup_failure(libc::EAI_AGAIN))), "{result:?}");
    assert!(asked == 1 && began.elapsed() < short, "{asked} lookups in {:?}", began.elapsed());
}

/// Finds no connection in time, counting the attempts and firing `cancel` during each.
#[derive(Debug)]
struct NoConnection {
    attempts: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    cancel: Option<crate::process::Cancel>,
}

impl ureq::unversioned::transport::Connector<()> for NoConnection {
    type Out = Box<dyn ureq::unversioned::transport::Transport>;

    fn connect(&self, _: &ureq::unversioned::transport::ConnectionDetails, _: Option<()>) -> Result<Option<Self::Out>, ureq::Error> {
        self.attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if let Some(cancel) = &self.cancel {
            cancel.cancel();
        }
        Err(ureq::Error::Timeout(ureq::Timeout::Connect))
    }
}

#[test]
fn a_request_that_never_finds_a_connection_is_made_twice_and_once_when_cancelled() {
    for (cancelled, expected, error) in [(false, 2, "timeout: connect"), (true, 1, "timeout: global")] {
        let cancel = crate::process::Cancel::new();
        let _scope = crate::process::cancellation_scope(Some(cancel.clone()));
        let attempts = std::sync::Arc::default();
        let connector = NoConnection { attempts: std::sync::Arc::clone(&attempts), cancel: cancelled.then_some(cancel) };
        let result = stream_via("http://127.0.0.1/tool", direct_download_config(), connector, &mut Vec::new(), &Expect::limit(LIMIT));
        assert_eq!(result.unwrap_err().to_string(), error);
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), expected);
    }
}

/// A body no compressor shrinks, so its digest depends on every byte.
fn noise(len: usize) -> Vec<u8> {
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u8
        })
        .collect()
}

/// Downloads into `dir` with `expect`, returning the file's bytes.
fn fetch_into(url: &str, dir: &Path, expect: &Expect) -> Result<(Vec<u8>, Fetched), Error> {
    let (mut file, fetched) = download(url, plain_http(), dir, expect)?;
    let mut out = Vec::new();
    file.read_to_end(&mut out).unwrap();
    Ok((out, fetched))
}

fn names(dir: &Path) -> Vec<std::ffi::OsString> {
    std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name()).collect()
}

#[test]
fn a_streamed_download_is_hashed_and_counted_as_it_is_written() {
    let body = noise(3 * 1024 * 1024 + 17);
    let sha256 = crate::hash::sha256_hex(&body);
    let fixture = serve(ok(&body));
    let dir = tempfile::tempdir().unwrap();
    let expect = Expect { limit: LIMIT, size: Some(body.len() as u64), sha256: Some(&sha256) };
    let (bytes, fetched) = fetch_into(&format!("http://{}/tool.tar.gz", fixture.addr), dir.path(), &expect).unwrap();
    assert_eq!(fixture.served(), 1);
    assert!(bytes == body, "the file holds exactly what was sent");
    assert_eq!(fetched, Fetched { sha256: sha256.clone(), size: body.len() as u64 });
    assert!(names(dir.path()).is_empty(), "the download is an unnamed file");

    let mut close_delimited = b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n".to_vec();
    close_delimited.extend_from_slice(&body);
    let fixture = serve(close_delimited);
    let (bytes, fetched) = fetch_into(&format!("http://{}/tool.tar.gz", fixture.addr), dir.path(), &expect).unwrap();
    assert!(bytes == body);
    assert_eq!(fetched.sha256, sha256);
}

#[test]
fn an_over_limit_download_fails_and_leaves_nothing() {
    let body = noise(64 * 1024);
    let dir = tempfile::tempdir().unwrap();
    let limit = Expect::limit(32 * 1024);
    let fixture = serve(ok(&body));
    let err = fetch_into(&format!("http://{}/a", fixture.addr), dir.path(), &limit).unwrap_err();
    assert!(matches!(err, Error::TooLarge { limit: 32768 }), "{err:?}");
    let mut close_delimited = b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n".to_vec();
    close_delimited.extend_from_slice(&body);
    let fixture = serve(close_delimited);
    let err = fetch_into(&format!("http://{}/a", fixture.addr), dir.path(), &limit).unwrap_err();
    assert!(matches!(err, Error::TooLarge { limit: 32768 }), "{err:?}");
    assert_eq!(err.to_string(), "archive exceeds 32768 bytes");
    let fixture = serve(ok(&body));
    let expect = Expect { limit: 1024, size: Some(body.len() as u64), sha256: None };
    let err = fetch_into(&format!("http://{}/a", fixture.addr), dir.path(), &expect).unwrap_err();
    assert!(matches!(err, Error::TooLarge { limit: 1024 }), "{err:?}");
    assert_eq!(fixture.served(), 0);
    assert!(names(dir.path()).is_empty(), "nothing is left behind");
}

#[test]
fn a_download_of_the_wrong_size_or_digest_fails_and_leaves_nothing() {
    let body = noise(10_000);
    let sha256 = crate::hash::sha256_hex(&body);
    let dir = tempfile::tempdir().unwrap();
    let url = |fixture: &RedirectFixture| format!("http://{}/a", fixture.addr);
    let close_delimited = |body: &[u8]| {
        let mut response = b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n".to_vec();
        response.extend_from_slice(body);
        response
    };
    for (expected, response, actual) in [
        (10_001, ok(&body), 10_000),
        (9_999, ok(&body), 10_000),
        (10_001, close_delimited(&body), 10_000),
        (9_999, close_delimited(&body), 10_000),
    ] {
        let fixture = serve(response);
        let expect = Expect { limit: LIMIT, size: Some(expected), sha256: Some(&sha256) };
        let err = fetch_into(&url(&fixture), dir.path(), &expect).unwrap_err();
        match err {
            Error::Size { expected: e, actual: a } => {
                assert_eq!(e, expected);
                assert!(a == actual || (expected < actual && a > expected), "{a}");
            }
            other => panic!("expected a size mismatch for {expected}, got {other:?}"),
        }
    }
    let wrong = "0".repeat(64);
    let fixture = serve(ok(&body));
    let expect = Expect { limit: LIMIT, size: Some(body.len() as u64), sha256: Some(&wrong) };
    let err = fetch_into(&url(&fixture), dir.path(), &expect).unwrap_err();
    assert!(matches!(&err, Error::Digest { expected, actual } if *expected == wrong && *actual == sha256), "{err:?}");
    assert_eq!(err.to_string(), format!("download has SHA-256 {sha256}, expected {wrong}"));
    assert!(names(dir.path()).is_empty(), "nothing is left behind");
}
