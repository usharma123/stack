use super::*;
use crate::error::shown_archive_chars_within;
use std::io::{BufRead, BufReader, Cursor, Write};
use std::sync::atomic::AtomicBool;

fn no_credentials() -> CredentialEnv {
    CredentialEnv { username: None, password: None, registry: None }
}

type Reply = (u16, Vec<(String, String)>, Vec<u8>);

/// Answers requests with `handler(addr, method, path, headers)`, keeping each connection open
/// for more until the client closes it, and counts the connections it accepts.
struct Registry {
    addr: SocketAddr,
    connections: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Registry {
    fn spawn(handler: impl Fn(SocketAddr, &str, &str, &str) -> Reply + Send + Sync + 'static) -> Self {
        Self::spawn_raw(move |addr, method, path, headers| {
            let (status, extra, body) = handler(addr, method, path, headers);
            assert!(status != 204 || body.is_empty(), "a 204 reply cannot have a body");
            let mut reply = format!("HTTP/1.1 {status} Fixture\r\n");
            if status != 204 {
                reply.push_str(&format!("Content-Length: {}\r\n", body.len()));
            }
            for (k, v) in extra {
                reply.push_str(&format!("{k}: {v}\r\n"));
            }
            reply.push_str("\r\n");
            let mut reply = reply.into_bytes();
            reply.extend_from_slice(&body);
            reply
        })
    }

    /// Like [`Registry::spawn`], with `respond` writing the whole response itself.
    fn spawn_raw(respond: impl Fn(SocketAddr, &str, &str, &str) -> Vec<u8> + Send + Sync + 'static) -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let connections = Arc::new(AtomicUsize::new(0));
        let accepted = connections.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let respond = Arc::new(respond);
        let handle = std::thread::spawn(move || {
            let mut workers = Vec::new();
            for stream in listener.incoming() {
                if stopped.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(mut stream) = stream else { break };
                accepted.fetch_add(1, Ordering::SeqCst);
                let respond = respond.clone();
                workers.push(std::thread::spawn(move || {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
                    let Ok(clone) = stream.try_clone() else { return };
                    let mut reader = BufReader::new(clone);
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 {
                            return;
                        }
                        let mut parts = line.split_whitespace();
                        let method = parts.next().unwrap_or_default().to_string();
                        let path = parts.next().unwrap_or_default().to_string();
                        let (mut length, mut headers, mut header) = (0usize, String::new(), String::new());
                        while reader.read_line(&mut header).unwrap_or(0) > 0 && header != "\r\n" {
                            if let Some((k, v)) = header.split_once(':') {
                                if k.eq_ignore_ascii_case("content-length") {
                                    length = v.trim().parse().unwrap_or(0);
                                }
                            }
                            headers.push_str(&header);
                            header.clear();
                        }
                        let _ = reader.read_exact(&mut vec![0u8; length]);
                        if stream.write_all(&respond(addr, &method, &path, &headers)).is_err() {
                            return;
                        }
                        let _ = stream.flush();
                    }
                }));
            }
            for worker in workers {
                let _ = worker.join();
            }
        });
        Self { addr, connections, stop, handle: Some(handle) }
    }

    fn connections(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }
}

impl Drop for Registry {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = std::net::TcpStream::connect_timeout(&self.addr, Duration::from_secs(1));
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn client() -> Client {
    Client::default().with_credentials(no_credentials())
}

/// Neither `err`'s message, its hint, nor what CLI JSON and MCP serialize contains a secret.
fn assert_hidden(err: &StackError, label: &str, hidden: &[&str]) {
    let shown = format!("{err}\n{}", serde_json::to_string(err).unwrap());
    for secret in hidden {
        assert!(!shown.contains(secret), "{label}: leaked {secret:?} in {shown}");
    }
}

#[test]
fn registry_errors_name_server_chosen_locations_by_origin_alone() {
    let garbage = Registry::spawn_raw(|_, _, _, _| b"NOT HTTP AT ALL\r\n\r\n".to_vec());
    let elsewhere = garbage.addr;
    let server = Registry::spawn(move |_, method, path, _| match (method, path) {
        ("GET", "/v2/x/manifests/signed") => (
            307,
            vec![("Location".into(), "/storage/secret-object-path?X-Amz-Signature=secret-signature".into())],
            Vec::new(),
        ),
        ("GET", "/v2/x/manifests/broken") => (
            302,
            vec![("Location".into(), format!("http://{elsewhere}/secret-broken-path?token=secret-broken"))],
            Vec::new(),
        ),
        ("POST", "/v2/x/blobs/uploads/") => (
            202,
            vec![("Location".into(), "/v2/x/blobs/uploads/secret-session?_state=secret-upload-state".into())],
            Vec::new(),
        ),
        ("HEAD", _) => (404, Vec::new(), Vec::new()),
        _ => (500, Vec::new(), b"storage failed".to_vec()),
    });

    let r = Reference::parse(&format!("{}/x:signed", server.addr)).unwrap();
    let err = client().resolve(&r).unwrap_err();
    assert_eq!(err.code, "oci_failed", "{err:?}");
    let origin = format!("http://{}", server.addr);
    assert_eq!(err.message, format!("GET {origin}/v2/x/manifests/signed (redirected to {origin}): HTTP 500"));
    assert_hidden(&err, "redirect status", &["secret-object-path", "secret-signature", "storage"]);

    let r = Reference::parse(&format!("{}/x:broken", server.addr)).unwrap();
    let err = client().resolve(&r).unwrap_err();
    assert_eq!(err.code, "oci_unreachable", "{err:?}");
    let prefix = format!("GET {origin}/v2/x/manifests/broken (redirected to http://{elsewhere}): ");
    assert!(err.message.starts_with(&prefix), "{}", err.message);
    assert_hidden(&err, "redirect transport", &["secret-broken", "token"]);

    let r = Reference::parse(&format!("{}/x:1", server.addr)).unwrap();
    let err = client().upload(&r, b"blob").unwrap_err();
    assert_eq!(err.code, "oci_failed", "{err:?}");
    assert_eq!(err.message, format!("PUT the upload location at {origin}: HTTP 500"));
    assert_hidden(&err, "upload", &["secret-session", "secret-upload-state", "_state", "digest=", "sha256"]);
    drop(server);
    drop(garbage);

    let url = Url::parse("https://registry.example/v2/x?sig=secret#secret-fragment").unwrap();
    assert_eq!(shown_url(&url), "https://registry.example/v2/x");
    let reason = transport_reason(ureq::Error::BadUri("https://registry.example/?sig=secret is missing host".into()));
    assert!(!reason.contains("secret"), "{reason}");
}

#[test]
fn oci_endpoints_reject_unexpected_2xx_status_codes() {
    let layer = b"layer-bytes".to_vec();
    let layer_digest = format!("sha256:{}", sha256_hex(&layer));
    let manifest = Client::manifest(&layer, b"{}", "t", None);
    let manifest_digest = format!("sha256:{}", sha256_hex(&manifest));
    let partial_manifest = manifest[..manifest.len() / 2].to_vec();
    let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let log = seen.clone();
    let (blob_path, manifest_path) =
        (format!("/v2/x/blobs/{layer_digest}"), format!("/v2/x/manifests/{manifest_digest}"));
    let (y_blob_path, y_manifest_path) =
        (format!("/v2/y/blobs/{layer_digest}"), format!("/v2/y/manifests/{manifest_digest}"));
    let (served_layer, head_path) = (layer.clone(), blob_path.clone());
    let server = Registry::spawn(move |_, method, path, _| {
        let (layer, blob_path) = (&served_layer, &head_path);
        log.lock().unwrap().push(format!("{method} {path}"));
        let upload = vec![("Location".to_string(), "/v2/x/blobs/uploads/session".to_string())];
        match (method, path) {
            ("GET", "/v2/x/manifests/t204") => (204, Vec::new(), Vec::new()),
            ("GET", "/v2/x/manifests/t202") => (202, Vec::new(), b"accepted".to_vec()),
            ("GET", "/v2/x/manifests/redirected") => {
                (302, vec![("Location".into(), "/storage/secret-path".into())], Vec::new())
            }
            ("GET", "/storage/secret-path") => (206, Vec::new(), b"secret-body".to_vec()),
            ("GET", p) if p == manifest_path => (206, Vec::new(), partial_manifest.clone()),
            ("GET", p) if p == y_manifest_path => (200, Vec::new(), manifest.clone()),
            ("GET", p) if p == y_blob_path => (206, Vec::new(), layer[..4].to_vec()),
            ("HEAD", p) if p == *blob_path => (204, Vec::new(), Vec::new()),
            ("POST", "/v2/x/blobs/uploads/") => (202, upload, Vec::new()),
            ("PUT", p) if p.starts_with("/v2/x/blobs/uploads/session?") => (201, Vec::new(), Vec::new()),
            ("GET" | "HEAD", p) if p.starts_with("/v2/w/") => (404, Vec::new(), Vec::new()),
            ("POST", "/v2/w/blobs/uploads/") => {
                (200, vec![("Location".into(), "/v2/w/blobs/uploads/session".into())], Vec::new())
            }
            ("PUT", p) if p.starts_with("/v2/w/") => (200, Vec::new(), Vec::new()),
            ("GET" | "HEAD", p) if p.starts_with("/v2/z/") => (404, Vec::new(), Vec::new()),
            ("POST", "/v2/z/blobs/uploads/") => {
                (202, vec![("Location".into(), "/v2/z/blobs/uploads/session".into())], Vec::new())
            }
            ("PUT", p) if p.starts_with("/v2/z/") => (201, Vec::new(), Vec::new()),
            _ => (500, Vec::new(), b"unexpected".to_vec()),
        }
    });
    let origin = format!("http://{}", server.addr);
    let reference = |name: &str| Reference::parse(&format!("{}/{name}", server.addr)).unwrap();

    for (tag, status, body) in [("t204", 204, ""), ("t202", 202, "accepted")] {
        let err = client().resolve(&reference(&format!("x:{tag}"))).unwrap_err();
        assert_eq!(err.code, "oci_failed", "{tag}: {err:?}");
        assert_eq!(err.message.trim_end(), format!("GET {origin}/v2/x/manifests/{tag}: HTTP {status} {body}").trim_end());
        assert!(!err.message.contains("sha256"), "{}", err.message);
    }

    let err = client().resolve(&reference("x:redirected")).unwrap_err();
    assert_eq!(err.code, "oci_failed", "{err:?}");
    assert_eq!(err.message, format!("GET {origin}/v2/x/manifests/redirected (redirected to {origin}): HTTP 206"));
    assert_hidden(&err, "redirected 206", &["secret-path", "secret-body"]);

    let err = client().layer(&reference("x:1"), &manifest_digest).unwrap_err();
    assert_eq!(err.code, "oci_failed", "{err:?}");
    assert!(err.message.starts_with(&format!("GET {origin}/v2/x/manifests/{manifest_digest}")), "{}", err.message);
    assert!(err.message.contains(": HTTP 206"), "{}", err.message);
    let err = client().layer(&reference("y:1"), &manifest_digest).unwrap_err();
    assert_eq!(err.code, "oci_failed", "{err:?}");
    assert!(err.message.starts_with(&format!("GET {origin}/v2/y/blobs/{layer_digest}")), "{}", err.message);
    assert!(err.message.contains(": HTTP 206"), "{}", err.message);

    seen.lock().unwrap().clear();
    assert_eq!(client().upload(&reference("x:1"), &layer).unwrap(), layer_digest);
    let requests = seen.lock().unwrap().clone();
    assert_eq!(requests.len(), 3, "{requests:?}");
    assert_eq!(requests[0], format!("HEAD {blob_path}"));
    assert_eq!(requests[1], "POST /v2/x/blobs/uploads/");
    assert!(requests[2].starts_with("PUT /v2/x/blobs/uploads/session?digest=sha256"), "{requests:?}");

    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("bundle.toml"), "[bundle]\nname='t'\n").unwrap();
    for repository in ["z", "w"] {
        seen.lock().unwrap().clear();
        let pushed = client().push(dir.path(), &reference(&format!("{repository}:1")), "t", None, false);
        assert!(pushed.is_ok(), "{repository}: {pushed:?}, {:?}", seen.lock().unwrap());
        let requests = seen.lock().unwrap().clone();
        assert_eq!(
            requests.iter().filter(|r| r.starts_with("PUT ")).count(),
            3,
            "{repository}: two blob uploads and the manifest: {requests:?}"
        );
        assert!(requests.last().unwrap().starts_with(&format!("PUT /v2/{repository}/manifests/1")), "{requests:?}");
    }
    drop(server);
}

#[test]
fn error_bodies_that_echo_a_signed_url_or_a_token_never_reach_the_error() {
    const TOKEN: &str = "secret-bearer-token";
    let server = Registry::spawn(|addr, method, path, headers| match (method, path) {
        ("GET", "/v2/x/manifests/signed") => (
            302,
            vec![("Location".into(), "/v2/x/storage?sig=secret-signature".into())],
            Vec::new(),
        ),
        ("GET", "/v2/x/storage?sig=secret-signature") => (
            403,
            Vec::new(),
            br#"{"errors":[{"code":"DENIED","message":"request GET /v2/x/storage?sig=secret-signature refused"}]}"#.to_vec(),
        ),
        ("GET", "/v2/x/manifests/opaque") => (302, vec![("Location".into(), "/v2/x/blobs/secret-capability-path".into())], Vec::new()),
        ("GET", "/v2/x/blobs/secret-capability-path") => (
            500,
            Vec::new(),
            br#"{"errors":[{"code":"BLOB_UNKNOWN","message":"no /v2/x/blobs/secret-capability-path"},{"code":"A1B2C3D4E5F6SECRET"}]}"#.to_vec(),
        ),
        ("GET", "/token?service=registry") => (200, Vec::new(), format!(r#"{{"token":"{TOKEN}"}}"#).into_bytes()),
        ("GET", "/v2/x/manifests/private") if headers.contains(&format!("Bearer {TOKEN}")) => (
            403,
            Vec::new(),
            format!(
                r#"{{"errors":[{{"code":"DENIED","message":"Authorization: Bearer {TOKEN} lacks pull"}},{{"code":"NAME_UNKNOWN"}},{{"code":"{TOKEN}"}},{{"code":"BAD\u001b[31m"}},{{"code":"{}"}}]}}"#,
                "A".repeat(33)
            )
            .into_bytes(),
        ),
        ("GET", "/v2/x/manifests/private") => (
            401,
            vec![("WWW-Authenticate".into(), format!(r#"Bearer realm="http://{addr}/token",service="registry""#))],
            Vec::new(),
        ),
        _ => (500, Vec::new(), b"unexpected".to_vec()),
    });

    let r = Reference::parse(&format!("{}/x:signed", server.addr)).unwrap();
    let err = client().resolve(&r).unwrap_err();
    assert_eq!(err.code, "oci_unauthorized", "{err:?}");
    assert!(err.message.ends_with("HTTP 403 (DENIED)"), "{}", err.message);
    assert_hidden(&err, "signed redirect", &["secret-signature", "sig=", "storage", "refused"]);

    let r = Reference::parse(&format!("{}/x:opaque", server.addr)).unwrap();
    let err = client().resolve(&r).unwrap_err();
    assert!(err.message.ends_with("HTTP 500 (BLOB_UNKNOWN)"), "{}", err.message);
    assert_hidden(&err, "same-origin redirect", &["secret-capability-path", "A1B2C3D4E5F6SECRET", "blobs"]);

    let r = Reference::parse(&format!("{}/x:private", server.addr)).unwrap();
    let err = client().resolve(&r).unwrap_err();
    drop(server);
    assert_eq!(err.code, "oci_unauthorized", "{err:?}");
    let origin = format!("http://{}", r.registry);
    assert_eq!(err.message, format!("GET {origin}/v2/x/manifests/private: HTTP 403 (DENIED, NAME_UNKNOWN)"));
    assert_hidden(&err, "bearer token", &[TOKEN, "Bearer", "Authorization", "lacks", "AAAA", "\u{1b}"]);

    assert_eq!(registry_error_codes(b"not json"), Vec::<&str>::new());
    assert_eq!(registry_error_codes(br#"{"errors":[{"code":"ABCDEF0123456789"},{"code":"denied"}]}"#), Vec::<&str>::new());
    assert_eq!(
        registry_error_codes(
            br#"{"errors":[{"code":"DENIED"},{"code":"DENIED"},{"code":"NAME_UNKNOWN"},{"code":"SECRET"},{"code":"UNAUTHORIZED"},{"code":"TOOMANYREQUESTS"},{"code":"UNSUPPORTED"}]}"#
        ),
        ["DENIED", "NAME_UNKNOWN", "UNAUTHORIZED", "TOOMANYREQUESTS"]
    );
}

/// Always has `fill` more bytes to deliver, like a socket with a sender that never stops.
#[derive(Debug)]
struct Firehose {
    buffers: LazyBuffers,
    delivered: usize,
}

impl Transport for Firehose {
    fn buffers(&mut self) -> &mut dyn Buffers {
        &mut self.buffers
    }

    fn transmit_output(&mut self, _: usize, _: NextTimeout) -> std::result::Result<(), ureq::Error> {
        Ok(())
    }

    fn await_input(&mut self, _: NextTimeout) -> std::result::Result<bool, ureq::Error> {
        let free = self.buffers.input_append_buf();
        free.fill(b'x');
        let n = free.len();
        self.buffers.input_appended(n);
        self.delivered += n;
        Ok(n > 0)
    }

    fn is_open(&mut self) -> bool {
        true
    }

    fn is_tls(&self) -> bool {
        false
    }
}

#[test]
fn the_wire_cap_hands_over_exactly_its_budget_however_large_the_refills() {
    const FILL: usize = 128 * 1024;
    let mut transport = WireCapTransport::new(Firehose { buffers: LazyBuffers::new(FILL, 64), delivered: 0 }, FILL);
    let drain = |t: &mut WireCapTransport<Firehose>| {
        let n = Buffers::input(t).len();
        t.input_consume(n);
        n
    };

    assert!(transport.await_input(NextTimeout::default()).unwrap());
    assert_eq!(drain(&mut transport), FILL);

    let mut handed = 0;
    {
        let _cap = WireCap::arm(MAX_ERROR_WIRE);
        loop {
            match transport.await_input(NextTimeout::default()) {
                Ok(_) => handed += drain(&mut transport),
                Err(e) => {
                    assert!(e.to_string().contains("error body read limit reached"), "{e}");
                    break;
                }
            }
        }
    }
    assert_eq!(handed as u64, MAX_ERROR_WIRE);
    assert!(transport.inner.delivered - FILL <= FILL, "read ahead at most one refill");
    assert!(Buffers::input(&transport).is_empty());
    assert!(!transport.is_open());

    assert_eq!(ERROR_WIRE_LEFT.get(), None);
    assert!(transport.await_input(NextTimeout::default()).unwrap());
    assert!(drain(&mut transport) > MAX_ERROR_WIRE as usize);
    assert!(transport.inner.buffers.input().is_empty());
    assert!(transport.is_open());
}

/// A gzip stream of one stored block holding `text` behind `empty` empty stored blocks, each
/// five bytes of input that decode to nothing.
fn gzip_with_empty_blocks(empty: usize, text: &[u8]) -> Vec<u8> {
    let mut gz = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff];
    for _ in 0..empty {
        gz.extend_from_slice(&[0x00, 0x00, 0x00, 0xff, 0xff]);
    }
    let len = text.len() as u16;
    gz.push(0x01);
    gz.extend_from_slice(&len.to_le_bytes());
    gz.extend_from_slice(&(!len).to_le_bytes());
    gz.extend_from_slice(text);
    let mut crc = flate2::Crc::new();
    crc.update(text);
    gz.extend_from_slice(&crc.sum().to_le_bytes());
    gz.extend_from_slice(&(text.len() as u32).to_le_bytes());
    gz
}

#[test]
fn compressed_registry_error_bodies_stop_at_the_wire_cap() {
    let oversized = gzip_with_empty_blocks(200_000, b"after-the-wire-cap");
    let small = gzip_with_empty_blocks(4, b"compressed \x1b[31mpreview");
    let server = Registry::spawn(move |_, _, path, _| {
        let body = if path.ends_with("/oversized") { oversized.clone() } else { small.clone() };
        (500, vec![("Content-Encoding".into(), "gzip".into())], body)
    });

    let r = Reference::parse(&format!("{}/x:small", server.addr)).unwrap();
    let err = client().resolve(&r).unwrap_err();
    assert!(err.message.ends_with("HTTP 500 compressed \\u{1b}[31mpreview"), "{}", err.message);

    let r = Reference::parse(&format!("{}/x:oversized", server.addr)).unwrap();
    let err = client().resolve(&r).unwrap_err();
    drop(server);
    assert_eq!(err.code, "oci_failed", "{err:?}");
    assert!(err.message.contains("HTTP 500"), "{}", err.message);
    assert!(!err.message.contains("after-the-wire-cap"), "{}", err.message);
    assert_eq!(ERROR_WIRE_LEFT.get(), None);
}

#[test]
fn the_wire_cap_never_reaches_a_later_response_on_the_same_client() {
    let manifest: Vec<u8> = (0..512 * 1024).map(|i| b"0123456789abcdef"[i % 16]).collect();
    let expected = format!("sha256:{}", sha256_hex(&manifest));
    let oversized = gzip_with_empty_blocks(200_000, b"after-the-wire-cap");
    let server = Registry::spawn(move |_, _, path, _| {
        if path.ends_with("/small-error") {
            (500, Vec::new(), b"small".to_vec())
        } else if path.ends_with("/capped-error") {
            (500, vec![("Content-Encoding".into(), "gzip".into())], oversized.clone())
        } else {
            (200, Vec::new(), manifest.clone())
        }
    });
    let reference = |tag: &str| Reference::parse(&format!("{}/x:{tag}", server.addr)).unwrap();

    let client = client();
    let err = client.resolve(&reference("small-error")).unwrap_err();
    assert!(err.message.ends_with("HTTP 500 small"), "{}", err.message);
    assert_eq!(client.resolve(&reference("ok")).unwrap(), expected);
    assert_eq!(server.connections(), 1, "the connection was reused");

    let err = client.resolve(&reference("capped-error")).unwrap_err();
    assert!(!err.message.contains("after-the-wire-cap"), "{}", err.message);
    assert_eq!(server.connections(), 1, "the capped error reused the pooled connection");
    assert_eq!(client.resolve(&reference("ok")).unwrap(), expected);
    assert_eq!(server.connections(), 2, "the capped connection was not reused");
    drop(client);
    drop(server);
}

fn preview_of(body: &[u8]) -> String {
    let resp = Response::builder()
        .status(500)
        .body(ureq::Body::builder().reader(Cursor::new(body.to_vec())))
        .unwrap();
    let err = oci_status_err("GET https://registry.example/v2/x", "https://registry.example", resp);
    err.message
        .strip_prefix("GET https://registry.example/v2/x: HTTP 500 ")
        .unwrap_or_else(|| panic!("{}", err.message))
        .to_string()
}

#[test]
fn registry_error_previews_replace_invalid_utf8_and_keep_whole_characters() {
    assert_eq!(preview_of(b"bad \xff \x80 \xe2\x82 end"), "bad \u{fffd} \u{fffd} \u{fffd} end");
    assert_eq!(preview_of("csi \u{9b}31m".as_bytes()), "csi \\u{9b}31m");
    let mut body = b"a".to_vec();
    body.extend("é".repeat(600).as_bytes());
    assert_eq!(body[MAX_ERROR_BODY as usize - 1], 0xc3, "the read limit cuts an é in half");
    assert_eq!(preview_of(&body), format!("a{}...", "é".repeat(196)));
    let wide = "😀".repeat(300);
    assert_eq!(preview_of(wide.as_bytes()), format!("{}...", "😀".repeat(197)));
}

#[test]
fn registry_error_previews_are_bounded_after_escaping() {
    let preview = preview_of(&[0x1b; 1000]);
    assert_eq!(preview, format!("{}...", "\\u{1b}".repeat((MAX_SHOWN_ARCHIVE_TEXT - 3) / 6)));
    let preview = preview_of(format!("{}\x1b[31m", "a".repeat(195)).as_bytes());
    assert_eq!(preview, format!("{}...", "a".repeat(195)));
    let preview = preview_of("\u{9b}\t\r\n".repeat(300).as_bytes());
    assert!(preview.chars().count() <= MAX_SHOWN_ARCHIVE_TEXT, "{preview}");
    assert!(!preview.contains(|c: char| c.is_control()), "{preview:?}");
    assert_eq!(preview_of(b"upstream connect error"), "upstream connect error");
    assert_eq!(preview_of(&[b'a'; MAX_SHOWN_ARCHIVE_TEXT]), "a".repeat(MAX_SHOWN_ARCHIVE_TEXT));
}

#[test]
fn a_registry_error_with_an_empty_body_ends_at_its_status() {
    let resp = Response::builder().status(502).body(ureq::Body::builder().reader(Cursor::new(Vec::new()))).unwrap();
    let err = oci_status_err("GET https://registry.example/v2/x", "https://registry.example", resp);
    assert_eq!(err.message, "GET https://registry.example/v2/x: HTTP 502");
}

#[test]
fn an_unreadable_file_from_a_pulled_layer_is_named_bounded_and_escaped() {
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("skipped: root reads a mode 000 file");
        return;
    }
    let name = format!("bad\n\x1b[31m{}/after-the-limit", "a".repeat(220));
    let mut tar = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(tar::EntryType::Regular);
    header.set_mode(0o000);
    header.set_size(1);
    tar.append_data(&mut header, &name, b"x".as_slice()).unwrap();
    let layer = gzip(tar.into_inner().unwrap());
    let config = b"{}".to_vec();
    let manifest = Client::manifest(&layer, &config, "hostile", None);
    let manifest_digest = format!("sha256:{}", sha256_hex(&manifest));
    let layer_digest = format!("sha256:{}", sha256_hex(&layer));
    let (served_manifest, served_layer) = (manifest.clone(), layer.clone());
    let server = Registry::spawn(move |_, _, path, _| {
        if path.ends_with(&format!("/blobs/{layer_digest}")) {
            (200, Vec::new(), served_layer.clone())
        } else {
            (200, Vec::new(), served_manifest.clone())
        }
    });
    let r = Reference::parse(&format!("{}/x:1", server.addr)).unwrap();
    let cache = tempfile::tempdir().unwrap();
    let err = client().pull(&r, &manifest_digest, &cache.path().join("oci-x")).unwrap_err();
    drop(server);
    assert_eq!(err.code, "io", "{err:?}");
    let json: Value = serde_json::from_str(&serde_json::to_string(&err).unwrap()).unwrap();
    assert_eq!(json["message"].as_str(), Some(err.message.as_str()));
    assert!(!err.message.chars().any(char::is_control), "{:?}", err.message);
    assert!(err.message.contains("/bad\\n\\u{1b}[31maaa"), "{}", err.message);
    assert!(err.message.contains("...: ") && !err.message.contains("after-the-limit"), "{}", err.message);
    assert!(!cache.path().join("oci-x").exists(), "nothing is published");
}

/// A gzip-compressed tar holding one file whose name is the raw `name`.
fn layer_named(name: &[u8]) -> Vec<u8> {
    let mut tar = tar::Builder::new(Vec::new());
    let mut long = tar::Header::new_gnu();
    long.as_gnu_mut().unwrap().name[..13].copy_from_slice(b"././@LongLink");
    long.set_entry_type(tar::EntryType::GNULongName);
    long.set_mode(0o644);
    long.set_size(name.len() as u64 + 1);
    long.set_cksum();
    let mut data = name.to_vec();
    data.push(0);
    tar.append(&long, data.as_slice()).unwrap();
    let mut file = tar::Header::new_gnu();
    file.as_gnu_mut().unwrap().name[0] = b'x';
    file.set_entry_type(tar::EntryType::Regular);
    file.set_mode(0o644);
    file.set_size(1);
    file.set_cksum();
    tar.append(&file, b"x".as_slice()).unwrap();
    gzip(tar.into_inner().unwrap())
}

fn gzip(bytes: Vec<u8>) -> Vec<u8> {
    let mut gz = GzBuilder::new().write(Vec::new(), Compression::default());
    gz.write_all(&bytes).unwrap();
    gz.finish().unwrap()
}

/// Escaped, and at most [`MAX_SHOWN_ARCHIVE_TEXT`] characters beyond `fixed`, the message's
/// own words.
fn assert_terminal_safe(err: &StackError, label: &str, fixed: usize) {
    assert_eq!(err.code, "bundle_invalid", "{label}: {err:?}");
    assert!(!err.message.chars().any(char::is_control), "{label}: {:?}", err.message);
    assert!(err.message.chars().count() <= fixed + MAX_SHOWN_ARCHIVE_TEXT, "{label}: {} characters", err.message.chars().count());
}

#[test]
fn gnu_file_paths_stop_before_unpack_at_4097_normalized_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let leaf = "é".repeat(2047);
    assert_eq!(format!("p/{leaf}").len(), 4096);
    let raw = format!("///./p//./{leaf}");
    let unpack = |name: &str| extract(&layer_named(name.as_bytes()), dir.path(), EXTRACT_LIMITS);

    let err = unpack(&format!("{raw}x")).unwrap_err();
    assert_terminal_safe(&err, "over limit", "layer entry  is longer than 4096 bytes".len());
    assert!(err.message.ends_with("... is longer than 4096 bytes"), "{err}");
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);

    let err = unpack(&raw).unwrap_err();
    assert_terminal_safe(&err, "at limit", "cannot extract layer: ".len());
    assert!(err.message.starts_with("cannot extract layer: "), "{err}");
    assert!(dir.path().join("p").is_dir());

    unpack(&format!("{}ok//./file", "./".repeat(4096))).unwrap();
    assert_eq!(fs::read(dir.path().join("ok/file")).unwrap(), b"x");
}

#[test]
fn pax_directory_paths_count_components_and_separators_before_creation() {
    let dir = tempfile::tempdir().unwrap();
    let unpack = |name: &str| {
        let mut tar = tar::Builder::new(Vec::new());
        tar.append_pax_extensions([("path", name.as_bytes())]).unwrap();
        let mut header = tar::Header::new_ustar();
        header.set_entry_type(tar::EntryType::Directory);
        header.set_size(0);
        header.set_mode(0o755);
        tar.append_data(&mut header, "short", io::empty()).unwrap();
        extract(&gzip(tar.into_inner().unwrap()), dir.path(), EXTRACT_LIMITS)
    };
    let component = "d".repeat(240);
    let path = [component.as_str(); 17].join("/");
    assert_eq!(path.len(), 4096);
    let err = unpack(&format!("{path}x/")).unwrap_err();
    assert_terminal_safe(&err, "long directory", "layer entry  is longer than 4096 bytes".len());
    assert!(err.message.ends_with("... is longer than 4096 bytes"), "{err}");
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    fs::write(dir.path().join(&component), b"file").unwrap();
    let err = unpack(&format!("{path}/")).unwrap_err();
    assert!(err.message.starts_with("cannot extract layer: "), "{err}");
    unpack("ordinary/dir/").unwrap();
    assert!(dir.path().join("ordinary/dir").is_dir());
}

#[test]
fn overlong_path_errors_escape_and_cut_the_name_before_the_explanation() {
    let dir = tempfile::tempdir().unwrap();
    let name = format!("\x1b[2J\n{}after-the-limit", "x".repeat(16 * 1024));
    let err = extract(&layer_named(name.as_bytes()), dir.path(), EXTRACT_LIMITS).unwrap_err();
    assert_terminal_safe(&err, "long name", "layer entry  is longer than 4096 bytes".len());
    assert!(err.message.starts_with(r"layer entry \u{1b}[2J\nxxx"), "{err}");
    assert!(err.message.ends_with("xxx... is longer than 4096 bytes"), "{err}");
}

#[test]
fn long_components_round_trip_where_the_file_system_supports_them() {
    let source = tempfile::tempdir().unwrap();
    fs::write(source.path().join("a".repeat(255)), b"ascii").unwrap();
    #[cfg(target_os = "macos")]
    fs::write(source.path().join("界".repeat(100)), b"wide").unwrap();
    let out = tempfile::tempdir().unwrap();
    extract(&archive(source.path()).unwrap(), out.path(), EXTRACT_LIMITS).unwrap();
    assert_eq!(crate::hash::hash_dir(out.path()).unwrap(), crate::hash::hash_dir(source.path()).unwrap());
}

#[test]
fn archive_names_and_tar_errors_in_bundle_errors_are_bounded_and_escaped() {
    let hostile = format!("\x1b]52;c;clipboard\x07\u{9b}31m\n{}after-the-limit", "a".repeat(1000));
    let dir = tempfile::tempdir().unwrap();
    let extract_err = |blob: Vec<u8>| extract(&blob, dir.path(), EXTRACT_LIMITS).unwrap_err();

    let err = extract_err(layer_named(format!("../{hostile}").as_bytes()));
    assert_terminal_safe(&err, "escape", "layer entry  escapes the bundle".len());
    assert!(err.message.starts_with("layer entry ../\\u{1b}]52;c;clipboard\\u{7}\\u{9b}31m\\n"), "{}", err.message);
    assert!(err.message.contains("aaa... escapes") && !err.message.contains("after-the-limit"), "{}", err.message);

    let mut name = b"\xff".to_vec();
    name.extend_from_slice(hostile.as_bytes());
    let err = extract_err(layer_named(&name));
    assert_terminal_safe(&err, "non-UTF-8", "layer entry  is not valid UTF-8".len());
    assert!(err.message.contains("\u{fffd}\\u{1b}]52;c;clipboard"), "{}", err.message);

    let padded = format!("{}.GIT", "\u{200c}".repeat(100));
    let err = extract_err(layer_named(format!("{padded}/{hostile}").as_bytes()));
    assert_terminal_safe(&err, "excluded", "layer entry  is inside , which bundles cannot contain".len());
    assert!(err.message.starts_with("layer entry \\u{200c}"), "{}", err.message);
    assert!(err.message.contains("... is inside \\u{200c}"), "{}", err.message);

    let mut header = tar::Header::new_old();
    header.as_old_mut().name[..8].copy_from_slice(b"\x1b[2J\x9bbad");
    header.as_old_mut().size = *b"not-a-size\0\0";
    header.set_cksum();
    let mut raw = header.as_bytes().to_vec();
    raw.extend_from_slice(&[0; 1024]);
    let err = extract_err(gzip(raw));
    assert_terminal_safe(&err, "tar error", "cannot extract layer: ".len());
    assert!(err.message.contains("\\u{1b}[2J"), "{}", err.message);

    let pulled = std::cell::Cell::new(0usize);
    let endless = std::iter::repeat_with(|| {
        pulled.set(pulled.get() + 1);
        '\u{1b}'
    });
    let shown = shown_archive_chars_within(endless, MAX_SHOWN_ARCHIVE_TEXT);
    assert_eq!(shown.chars().count(), 3 + (MAX_SHOWN_ARCHIVE_TEXT - 3) / 6 * 6);
    assert_eq!(pulled.get(), MAX_SHOWN_ARCHIVE_TEXT / 6 + 1);

    let shown = shown_archive_text(&"\u{1b}".repeat(500));
    assert_eq!(shown, format!("{}...", "\\u{1b}".repeat((MAX_SHOWN_ARCHIVE_TEXT - 3) / 6)));
    assert!(shown.chars().count() <= MAX_SHOWN_ARCHIVE_TEXT);
    assert_eq!(shown_archive_text(&"a".repeat(200)), "a".repeat(200));
    assert_eq!(shown_archive_text(&"a".repeat(201)), format!("{}...", "a".repeat(197)));
}
