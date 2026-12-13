use super::*;
use flate2::read::GzDecoder;
use std::sync::atomic::AtomicBool;

#[test]
fn parses_references() {
    let r = Reference::parse("ghcr.io/acme/pybase:1.0.0").unwrap();
    assert_eq!(
        (
            r.registry.as_str(),
            r.repository.as_str(),
            r.reference.as_str()
        ),
        ("ghcr.io", "acme/pybase", "1.0.0")
    );
    let pinned = format!("sha256:{}", "ab".repeat(32));
    let r = Reference::parse(&format!("localhost:5000/pybase@{pinned}")).unwrap();
    assert_eq!(
        (r.registry.as_str(), r.reference.as_str()),
        ("localhost:5000", pinned.as_str())
    );
    assert_eq!(
        Reference::parse("ghcr.io/acme/pybase").unwrap_err().code,
        "ref_required"
    );
    assert_eq!(
        Reference::parse("pybase:1").unwrap_err().code,
        "source_invalid"
    );
}

/// Only a digest may name a cache directory or a registry path; a tag, repository and
/// registry only what their grammars allow, so nothing in a reference adds a path, query,
/// fragment or userinfo to a request.
#[test]
fn references_carry_only_digests_tags_and_names_their_grammars_allow() {
    let hex = "0123456789abcdef".repeat(4);
    assert!(is_digest(&format!("sha256:{hex}")));
    for bad in [
        "sha256:abc".to_string(),
        format!("sha256:{}", hex.to_uppercase()),
        format!("sha512:{hex}"),
        format!("sha256:{hex}0"),
        format!("sha256:{}/..", &hex[..61]),
        format!("sha256:../../{}", &hex[..58]),
        format!(" sha256:{hex}"),
        String::new(),
    ] {
        assert!(!is_digest(&bad), "{bad}");
        let err = digest(&bad, "lock_invalid", "the digest").unwrap_err();
        assert_eq!(err.code, "lock_invalid");
    }
    // A value is shown bounded and escaped.
    let err = digest(&format!("x\u{1b}[31m{}", "y".repeat(500)), "oci_failed", "it").unwrap_err();
    let shown = err.message.strip_prefix("it is not a sha256 digest: \"").and_then(|m| m.strip_suffix('"')).unwrap();
    assert!(!shown.contains('\u{1b}') && shown.chars().count() <= MAX_SHOWN_ARCHIVE_TEXT && shown.ends_with("..."), "{shown}");
    // The limit counts escaped characters: 80 DEL characters, 480 once escaped, are cut.
    let err = digest(&"\u{7f}".repeat(80), "bundle_invalid", "the layer").unwrap_err();
    let shown = err.message.strip_prefix("the layer is not a sha256 digest: \"").and_then(|m| m.strip_suffix('"')).unwrap();
    assert_eq!(shown, format!("{}...", "\\u{7f}".repeat((MAX_SHOWN_ARCHIVE_TEXT - 3) / 6)));
    // A short value reads as before.
    let err = digest("sha256:abc\"", "lock_invalid", "the digest").unwrap_err();
    assert_eq!(err.message, "the digest is not a sha256 digest: \"sha256:abc\\\"\"");
    for good in ["ghcr.io/acme/pybase:1.0.0", "localhost:5000/a/b-c/d__e:v_1.2-rc", "127.0.0.1:5000/x:Latest", "[::1]:5000/x:1"] {
        assert!(Reference::parse(good).is_ok(), "{good}");
    }
    for bad in [
        "ghcr.io/acme/pybase@sha256:abc",
        "ghcr.io/acme/pybase@sha256:../../../../etc/x",
        "ghcr.io/acme/pybase@latest",
        "ghcr.io/acme/../pybase:1",
        "ghcr.io/Acme/pybase:1",
        "ghcr.io/acme//pybase:1",
        "ghcr.io/acme/pybase-:1",
        "ghcr.io/acme/pybase:.hidden",
        "ghcr.io/acme/pybase:1?x=y",
        "ghcr.io/acme/pybase:1#f",
        "user@ghcr.io/acme/pybase:1",
        "ghcr.io?x/acme/pybase:1",
    ] {
        assert_eq!(Reference::parse(bad).unwrap_err().code, "source_invalid", "{bad}");
    }
    assert_eq!(Reference::parse(&format!("ghcr.io/a:{}", "t".repeat(129))).unwrap_err().code, "source_invalid");
}

/// A token service's failure is told by its origin alone: its realm's path and query come
/// from the registry's challenge, and its reply from the service, and neither is echoed.
#[test]
fn token_service_failures_never_echo_the_realm_or_the_reply() {
    let realm = Url::parse("https://auth.example/realm-path/x?service=s&scope=dummy-scope").unwrap();
    let status = ureq::Error::StatusCode(403);
    let err = auth_err(&realm, "https://registry.example", status);
    assert_eq!(err.code, "oci_unauthorized");
    assert!(err.message.contains("https://auth.example") && err.message.contains("HTTP 403"), "{}", err.message);
    for hidden in ["realm-path", "dummy-scope", "dummy-reply-body"] {
        assert!(!err.message.contains(hidden), "{hidden}: {}", err.message);
    }
    // A connection refused names its kind, never the URL tried. The error is constructed
    // rather than provoked: a released ephemeral port can be rebound before it is dialed.
    let realm = Url::parse("http://127.0.0.1:9/realm-path?scope=dummy-scope").unwrap();
    let refused = ureq::Error::Io(io::Error::new(
        io::ErrorKind::ConnectionRefused,
        "http://127.0.0.1:9/realm-path?scope=dummy-scope refused",
    ));
    let err = auth_err(&realm, "http://127.0.0.1", refused);
    assert_eq!(err.code, "oci_unreachable");
    assert!(
        err.message.contains("http://127.0.0.1:9")
            && err.message.contains(&io::ErrorKind::ConnectionRefused.to_string()),
        "{}",
        err.message
    );
    assert!(!err.message.contains("realm-path") && !err.message.contains("dummy-scope"), "{}", err.message);
}

#[test]
fn registry_errors_show_only_a_bounded_terminal_safe_preview() {
    use std::io::{BufRead, BufReader, Cursor, Write};

    let payload = format!(
        "bad\n\x1b]52;c;clipboard\x07{}hidden-after-limit",
        "x".repeat(2048)
    );

    // 1. Direct proof that `oci_status_err` reads at most MAX_ERROR_BODY (1 KiB) from the
    // response body reader and escapes terminal control characters in the 200-char preview.
    struct CountingReader {
        inner: Cursor<Vec<u8>>,
        read: Arc<AtomicUsize>,
    }

    impl Read for CountingReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = self.inner.read(buf)?;
            self.read.fetch_add(n, Ordering::SeqCst);
            Ok(n)
        }
    }

    let bytes_read = Arc::new(AtomicUsize::new(0));
    let resp = Response::builder()
        .status(500)
        .body(
            ureq::Body::builder().reader(CountingReader {
                inner: Cursor::new(payload.as_bytes().to_vec()),
                read: bytes_read.clone(),
            }),
        )
        .unwrap();
    let err = oci_status_err(
        "GET https://registry.example/v2/x",
        "https://registry.example",
        resp,
    );
    assert_eq!(err.code, "oci_failed");
    assert_eq!(bytes_read.load(Ordering::SeqCst), MAX_ERROR_BODY as usize);
    assert!(
        err.message
            .contains("HTTP 500 bad\\n\\u{1b}]52;c;clipboard\\u{7}"),
        "{}",
        err.message
    );
    assert!(!err.message.contains(['\n', '\x1b', '\x07']));
    assert!(!err.message.contains("hidden-after-limit"));
    assert!(!err.message.contains(&"x".repeat(180)));

    // 2. End-to-end loopback HTTP fixtures (proxy disabled by Client, credentials isolated via
    // `with_credentials`) declaring a 10 MiB error body and stalling after the first ~2 KiB:
    // an unbounded reader would block until the stall ends and lose the preview. No caller
    // deadline is set, so a slow scheduler cannot turn a routing case into a timeout.
    // The stall ends when the server is dropped, which also joins every thread it started.
    fn stalled_server(
        handler: impl Fn(SocketAddr, &str) -> (u16, Vec<(String, String)>, Option<usize>, Vec<u8>)
            + Send
            + Sync
            + 'static,
    ) -> Loopback {
        Loopback::serve(move |mut stream, stopped| {
            let Ok(addr) = stream.local_addr() else { return };
            let Ok(clone) = stream.try_clone() else { return };
            let mut reader = BufReader::new(clone);
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                return;
            }
            let path = line.split_whitespace().nth(1).unwrap_or_default().to_string();
            let mut header = String::new();
            while reader.read_line(&mut header).unwrap_or(0) > 0 && header != "\r\n" {
                header.clear();
            }
            let (status, headers, declared_len, body) = handler(addr, &path);
            let content_len = declared_len.unwrap_or(body.len());
            let mut head = format!(
                "HTTP/1.1 {status} Fixture\r\nConnection: close\r\nContent-Length: {content_len}\r\n"
            );
            for (k, v) in headers {
                head.push_str(&format!("{k}: {v}\r\n"));
            }
            head.push_str("\r\n");
            if stream.write_all(head.as_bytes()).is_ok() && stream.write_all(&body).is_ok() {
                let _ = stream.flush();
                let until = std::time::Instant::now() + Duration::from_secs(30);
                while declared_len.is_some() && !stopped.load(Ordering::SeqCst) && std::time::Instant::now() < until {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        })
    }

    let declared = Some(10 * 1024 * 1024);
    let body_bytes = payload.as_bytes().to_vec();

    // 2a. Manifest GET returning 500 and 403, plus PR #48's status > 599 (600) on a redirect
    // target, all route through `oci_status_err` with bounded reads and escaped previews.
    for (tag, expected_code, expected_status, expect_hint) in [
        ("err500", "oci_failed", 500u16, false),
        ("err403", "oci_unauthorized", 403, true),
        ("redir600", "oci_failed", 600, false),
    ] {
        let body_bytes = body_bytes.clone();
        let server = stalled_server(move |_, path| {
            if path.ends_with("/err500") {
                (500, Vec::new(), declared, body_bytes.clone())
            } else if path.ends_with("/err403") {
                (403, Vec::new(), declared, body_bytes.clone())
            } else if path.ends_with("/redir600") {
                (
                    307,
                    vec![("Location".into(), "/v2/x/manifests/target600".into())],
                    None,
                    Vec::new(),
                )
            } else {
                (600, Vec::new(), declared, body_bytes.clone())
            }
        });
        let r = Reference::parse(&format!("{}/x:{tag}", server.addr)).unwrap();
        let err = Client::default()
            .with_credentials(env(None, None, None))
            .resolve(&r)
            .unwrap_err();
        drop(server);
        assert_eq!(err.code, expected_code, "{tag}: {err:?}");
        assert_eq!(err.hint.is_some(), expect_hint, "{tag}: {err:?}");
        // A followed redirect's reply is never previewed, nor its target path shown.
        let expected = if tag == "redir600" {
            format!("(redirected to http://{}): HTTP 600", r.registry)
        } else {
            format!("HTTP {expected_status} bad\\n\\u{{1b}}]52;c;clipboard\\u{{7}}")
        };
        assert!(err.message.contains(&expected) && !err.message.contains("target600"), "{tag}: {}", err.message);
        assert!(!err.message.contains(['\n', '\x1b', '\x07']), "{tag}: {}", err.message);
        assert!(!err.message.contains("hidden-after-limit"), "{tag}: {}", err.message);
    }

    // 2b. PR #48's token error path (status > 599 with stalled 10 MiB OSC-52 body) maps
    // through `auth_err` without reading or echoing the response body.
    let token_body = body_bytes.clone();
    let server = stalled_server(move |addr, path| {
        if path.starts_with("/secret-token-path") {
            (600, Vec::new(), declared, token_body.clone())
        } else {
            (
                401,
                vec![(
                    "WWW-Authenticate".into(),
                    format!(
                        "Bearer realm=\"http://{addr}/secret-token-path?scope=secret-scope\""
                    ),
                )],
                None,
                Vec::new(),
            )
        }
    });
    let r = Reference::parse(&format!("{}/x:1", server.addr)).unwrap();
    let err = Client::default()
        .with_credentials(env(None, None, None))
        .resolve(&r)
        .unwrap_err();
    drop(server);
    assert_eq!(err.code, "oci_failed", "{err:?}");
    assert!(err.message.contains("HTTP 600"), "{}", err.message);
    assert!(!err.message.contains(['\n', '\x1b', '\x07']), "{}", err.message);
    for hidden in ["secret-token-path", "secret-scope", "bad", "clipboard", "hidden-after-limit"] {
        assert!(!err.message.contains(hidden), "{hidden}: {}", err.message);
    }

    // 2c. Blob GET returning HTTP 600 with the same stalled 10 MiB OSC-52 body also routes
    // through `oci_status_err` with bounded reads and escaped previews.
    let layer_bytes = files(&[4]);
    let layer_digest = format!("sha256:{}", sha256_hex(&layer_bytes));
    let manifest = serde_json::to_vec(&json!({
        "schemaVersion": 2,
        "mediaType": MANIFEST_TYPE,
        "layers": [{ "mediaType": LAYER_TYPE, "digest": layer_digest, "size": layer_bytes.len() }],
    }))
    .unwrap();
    let manifest_digest = format!("sha256:{}", sha256_hex(&manifest));
    let blob_body = body_bytes;
    let server = stalled_server(move |_, path| {
        if path.contains("/manifests/") {
            (200, Vec::new(), None, manifest.clone())
        } else {
            (600, Vec::new(), declared, blob_body.clone())
        }
    });
    let r = Reference::parse(&format!("{}/x@{manifest_digest}", server.addr)).unwrap();
    let dest = tempfile::tempdir().unwrap();
    let err = Client::default()
        .with_credentials(env(None, None, None))
        .pull(&r, &manifest_digest, &dest.path().join("oci-x"))
        .unwrap_err();
    drop(server);
    assert_eq!(err.code, "oci_failed", "{err:?}");
    assert!(
        err.message
            .contains("HTTP 600 bad\\n\\u{1b}]52;c;clipboard\\u{7}"),
        "{}",
        err.message
    );
    assert!(!err.message.contains(['\n', '\x1b', '\x07']), "{}", err.message);
    assert!(!err.message.contains("hidden-after-limit"), "{}", err.message);
}

#[test]
fn transport_checks_reject_downgrades_and_prefix_lookalikes() {
    assert!(!loopback(
        &Url::parse("http://localhost.attacker.example").unwrap()
    ));
    assert!(!loopback(
        &Url::parse("http://127.0.0.1.attacker.example").unwrap()
    ));
    assert!(loopback(&Url::parse("http://127.0.0.1:5000").unwrap()));
    assert!(validate_transport(
        &Url::parse("http://127.0.0.1/token").unwrap(),
        "https://registry.example"
    )
    .is_err());
    assert!(parse_url("https://user:secret@registry.example").is_err());
    assert!(parse_url("file:///tmp/token").is_err());
}

#[test]
fn plain_http_requires_exactly_one() {
    use std::ffi::OsStr;
    assert!(parse_plain_http(Some(OsStr::new("1"))));
    for value in ["", "0", "false", "no", "true", "yes", " 1", "01"] {
        assert!(!parse_plain_http(Some(OsStr::new(value))), "{value:?}");
    }
    assert!(!parse_plain_http(None));
}

#[test]
fn plain_http_opt_in_governs_references_and_every_transport_check() {
    let remote = Reference::parse("registry.example/acme/b:1").unwrap();
    assert_eq!(
        remote.base_with(false),
        "https://registry.example/v2/acme/b"
    );
    assert_eq!(remote.base_with(true), "http://registry.example/v2/acme/b");
    for registry in ["localhost:5000", "127.0.0.1:5000", "[::1]:5000"] {
        let local = Reference::parse(&format!("{registry}/b:1")).unwrap();
        assert_eq!(local.base_with(false), format!("http://{registry}/v2/b"));
    }
    for lookalike in ["localhost.attacker.example", "127.0.0.1.attacker.example"] {
        let r = Reference::parse(&format!("{lookalike}/b:1")).unwrap();
        assert!(r.base_with(false).starts_with("https://"), "{lookalike}");
    }

    let plain_registry = "http://127.0.0.1:5000";
    let remote_http = Url::parse("http://registry.example/token").unwrap();
    assert_eq!(
        validate_transport_with(&remote_http, plain_registry, false)
            .unwrap_err()
            .code,
        "oci_auth_untrusted"
    );
    assert!(validate_transport_with(&remote_http, plain_registry, true).is_ok());
    let local_http = Url::parse("http://localhost:5000/upload").unwrap();
    assert!(validate_transport_with(&local_http, plain_registry, false).is_ok());
    let lookalike = Url::parse("http://localhost.attacker.example/token").unwrap();
    assert!(validate_transport_with(&lookalike, plain_registry, false).is_err());
    // The opt-in never permits downgrading an HTTPS registry.
    for target in [&remote_http, &local_http] {
        assert!(validate_transport_with(target, "https://registry.example", true).is_err());
    }
}

fn env(user: Option<&str>, pass: Option<&str>, registry: Option<&str>) -> CredentialEnv {
    CredentialEnv {
        username: user.map(String::from),
        password: pass.map(String::from),
        registry: registry.map(String::from),
    }
}

#[test]
fn registry_origins_include_scheme_and_effective_port_and_nothing_else() {
    for (value, origin) in [
        ("https://ghcr.io", "https://ghcr.io"),
        ("https://ghcr.io/", "https://ghcr.io"),
        ("https://GHCR.io:443", "https://ghcr.io"),
        ("http://localhost:5000", "http://localhost:5000"),
        ("http://127.0.0.1:80/", "http://127.0.0.1"),
        ("https://registry.example:8443", "https://registry.example:8443"),
        (" https://ghcr.io".trim(), "https://ghcr.io"),
    ] {
        assert_eq!(registry_origin(value).as_deref(), Some(origin), "{value}");
    }
    for value in [
        "ghcr.io",
        "ghcr.io:443",
        "https:ghcr.io",
        "https://ghcr.io/v2",
        "https://ghcr.io/acme/",
        "https://ghcr.io?x=1",
        "https://ghcr.io#x",
        "https://user@ghcr.io",
        "https://user:pw@ghcr.io",
        "ftp://ghcr.io",
        "file:///tmp",
        "",
    ] {
        assert_eq!(registry_origin(value), None, "{value}");
    }
}

#[test]
fn credentials_are_granted_only_to_the_configured_origin() {
    let bound = env(Some("u"), Some("p"), Some("https://registry.example"));
    assert_eq!(bound.grant("https://registry.example").unwrap(), Grant::Credentials("u".into(), "p".into()));
    // A default port written out is the same origin; anything else is not.
    let explicit_port = env(Some("u"), Some("p"), Some("https://registry.example:443/"));
    assert_eq!(explicit_port.grant("https://registry.example").unwrap(), Grant::Credentials("u".into(), "p".into()));
    for other in [
        "http://registry.example",
        "https://registry.example:8443",
        "https://registry.example.attacker.test",
        "https://attacker.test",
        "https://sub.registry.example",
    ] {
        assert_eq!(bound.grant(other).unwrap(), Grant::Elsewhere("https://registry.example".into()), "{other}");
    }
}

#[test]
fn missing_credentials_stay_anonymous_and_broken_ones_fail_closed() {
    for registry in [None, Some(""), Some("https://registry.example"), Some("not an origin")] {
        assert_eq!(env(None, None, registry).grant("https://registry.example").unwrap(), Grant::Anonymous, "{registry:?}");
    }
    for (case, credentials) in [
        ("unbound", env(Some("u"), Some("p"), None)),
        ("empty binding", env(Some("u"), Some("p"), Some("  "))),
        ("host only", env(Some("u"), Some("p"), Some("registry.example"))),
        ("path", env(Some("u"), Some("p"), Some("https://registry.example/v2/acme"))),
        ("userinfo", env(Some("u"), Some("p"), Some("https://u:dummy-secret@registry.example"))),
        ("no password", env(Some("u"), None, Some("https://registry.example"))),
        ("no username", env(None, Some("p"), Some("https://registry.example"))),
    ] {
        let err = credentials.grant("https://registry.example").unwrap_err();
        assert_eq!(err.code, "oci_credentials_unbound", "{case}");
        assert!(err.message.contains("sent no credentials"), "{case}: {}", err.message);
        assert!(!err.message.contains("dummy-secret"), "{case}: {}", err.message);
    }
}

#[test]
fn token_realms_are_the_registry_origin_or_explicitly_approved_origins() {
    let realm = |s: &str| Url::parse(s).unwrap();
    let registry = "https://registry.example";
    assert!(trusted_realm(&realm("https://registry.example/token"), registry, "").unwrap());
    assert!(!trusted_realm(&realm("https://auth.example/token"), registry, "").unwrap());
    for approved in ["https://auth.example", " https://auth.example/ ", "https://AUTH.example:443", "https://x.example, https://auth.example"] {
        assert!(trusted_realm(&realm("https://auth.example/token"), registry, approved).unwrap(), "{approved}");
    }
    for approved in ["http://auth.example", "https://auth.example:8443", "https://auth.example.attacker.test", "https://example"] {
        assert!(!trusted_realm(&realm("https://auth.example/token"), registry, approved).unwrap(), "{approved}");
    }
    // A listed value that is not an origin is reported, never loosely matched.
    for approved in ["auth.example", "https://auth.example/token"] {
        assert_eq!(trusted_realm(&realm("https://auth.example/token"), registry, approved).unwrap_err().code, "oci_auth_untrusted", "{approved}");
    }
}

#[test]
fn basic_challenges_receive_credentials_only_at_the_configured_origin() {
    let challenged = Url::parse("https://registry.example/v2/b/manifests/1").unwrap();
    let registry = "https://registry.example";
    let client = Client::default();
    client
        .authenticate_with("Basic realm=\"r\"", &challenged, registry, &env(Some("u"), Some("p"), Some(registry)))
        .unwrap();
    assert_eq!(client.token.borrow().as_ref().unwrap(), &(registry.to_string(), basic("u", "p")));

    for (credentials, code) in [
        (env(Some("u"), Some("p"), Some("https://other.example")), "oci_unauthorized"),
        (env(None, None, None), "oci_unauthorized"),
        (env(Some("u"), Some("p"), None), "oci_credentials_unbound"),
    ] {
        let client = Client::default();
        let err = client.authenticate_with("Basic realm=\"r\"", &challenged, registry, &credentials).unwrap_err();
        assert_eq!(err.code, code, "{credentials:?}");
        assert!(client.token.borrow().is_none());
    }
    // A challenge from anywhere but the request's own registry is never answered.
    let redirected = Url::parse("https://other.example/v2/b/manifests/1").unwrap();
    let client = Client::default();
    let err = client
        .authenticate_with("Basic realm=\"r\"", &redirected, registry, &env(Some("u"), Some("p"), Some("https://other.example")))
        .unwrap_err();
    assert_eq!(err.code, "oci_auth_untrusted");
    assert!(client.token.borrow().is_none());
}

#[test]
fn basic_auth_encodes() {
    assert_eq!(basic("user", "pass"), "Basic dXNlcjpwYXNz");
    assert_eq!(basic("a", "b"), "Basic YTpi");
}

fn tar_gz(build: impl FnOnce(&mut tar::Builder<Vec<u8>>)) -> Vec<u8> {
    let mut tar = tar::Builder::new(Vec::new());
    build(&mut tar);
    let raw = tar.into_inner().unwrap();
    let mut gz = GzBuilder::new().write(Vec::new(), Compression::best());
    std::io::Write::write_all(&mut gz, &raw).unwrap();
    gz.finish().unwrap()
}

fn files(sizes: &[usize]) -> Vec<u8> {
    tar_gz(|tar| {
        for (i, size) in sizes.iter().enumerate() {
            let mut header = tar::Header::new_gnu();
            header.set_size(*size as u64);
            header.set_mode(0o644);
            header.set_entry_type(tar::EntryType::Regular);
            tar.append_data(&mut header, format!("f{i}"), vec![0u8; *size].as_slice())
                .unwrap();
        }
    })
}

/// Install into a fresh cache directory; return the result and what the directory holds.
fn install_into(blob: &[u8], limits: ExtractLimits) -> (Result<()>, Vec<String>) {
    let cache = tempfile::tempdir().unwrap();
    let result = install(blob, &cache.path().join("oci-x"), limits);
    let mut names: Vec<String> = fs::read_dir(cache.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    (result, names)
}

fn bundle_dir() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("bin")).unwrap();
    fs::write(dir.path().join("bundle.toml"), "[bundle]\nname='x'\n").unwrap();
    fs::write(dir.path().join("bin/tool"), "#!/bin/sh\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(
            dir.path().join("bin/tool"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
    }
    dir
}

#[test]
fn install_publishes_only_complete_trees_and_cleans_up_on_failure() {
    let source = bundle_dir();
    let blob = archive(source.path()).unwrap();
    let cache = tempfile::tempdir().unwrap();
    let dest = cache.path().join("oci-x");
    // Residue of a crashed installer, including a directory without owner access; staging
    // only exists while the lock is held.
    let crashed = cache.path().join(".oci-x.staging-crashed");
    fs::create_dir_all(crashed.join("z")).unwrap();
    fs::write(crashed.join("z/partial"), "x").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(crashed.join("z"), fs::Permissions::from_mode(0o000)).unwrap();
    }
    let leftovers = || {
        let mut names: Vec<String> = fs::read_dir(cache.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    };

    let truncated = &blob[..blob.len() / 2];
    assert_eq!(
        install(truncated, &dest, EXTRACT_LIMITS).unwrap_err().code,
        "bundle_invalid"
    );
    assert_eq!(leftovers(), [".oci-x.lock"], "failure left residue");

    install(&blob, &dest, EXTRACT_LIMITS).unwrap();
    assert_eq!(leftovers(), [".oci-x.lock", "oci-x"]);
    let hash = crate::hash::hash_dir(&dest).unwrap();
    assert_eq!(hash, crate::hash::hash_dir(source.path()).unwrap());
    assert!(is_executable(&dest.join("bin/tool")));

    // A published tree is never replaced or written into by a later installer.
    install(&files(&[10]), &dest, EXTRACT_LIMITS).unwrap();
    assert_eq!(crate::hash::hash_dir(&dest).unwrap(), hash);
    assert_eq!(leftovers(), [".oci-x.lock", "oci-x"]);
}

#[test]
fn expansion_is_bounded_in_bytes_at_the_exact_limit() {
    let limits = ExtractLimits {
        bytes: 64 * 1024,
        entries: 100,
    };
    // Highly compressible: kilobytes download, the limit is on what they expand to.
    let at_limit = files(&[64 * 1024]);
    let over = files(&[64 * 1024 + 1]);
    assert!(over.len() < 1024);
    assert_eq!(install_into(&at_limit, limits).1, [".oci-x.lock", "oci-x"]);
    let (result, left) = install_into(&over, limits);
    assert_eq!(result.unwrap_err().code, "bundle_too_large");
    assert_eq!(left, [".oci-x.lock"]);

    // Aggregate across files.
    let limits = ExtractLimits {
        bytes: 1200,
        entries: 100,
    };
    assert!(install_into(&files(&[400, 400, 400]), limits).0.is_ok());
    let (result, left) = install_into(&files(&[400, 400, 401]), limits);
    assert_eq!(result.unwrap_err().code, "bundle_too_large");
    assert_eq!(left, [".oci-x.lock"]);
}

#[test]
fn expansion_is_bounded_in_entries_at_the_exact_limit() {
    let limits = ExtractLimits {
        bytes: 1024,
        entries: 3,
    };
    assert!(install_into(&files(&[1, 1, 1]), limits).0.is_ok());
    let (result, left) = install_into(&files(&[1, 1, 1, 1]), limits);
    assert_eq!(result.unwrap_err().code, "bundle_too_large");
    assert_eq!(left, [".oci-x.lock"]);
    let empty_files = files(&[0; 4]);
    assert_eq!(
        install_into(&empty_files, limits).0.unwrap_err().code,
        "bundle_too_large"
    );
}

#[test]
fn oversized_tar_metadata_is_bounded_before_it_is_buffered() {
    // A GNU long name is read into memory before any entry is returned.
    let blob = tar_gz(|tar| {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::GNULongName);
        header.set_size(200_000);
        header.set_cksum();
        tar.append(&header, vec![b'a'; 200_000].as_slice()).unwrap();
        let mut file = tar::Header::new_gnu();
        file.set_size(0);
        file.set_entry_type(tar::EntryType::Regular);
        tar.append_data(&mut file, "f", &[][..]).unwrap();
    });
    let (result, left) = install_into(
        &blob,
        ExtractLimits {
            bytes: 1024,
            entries: 4,
        },
    );
    assert_eq!(result.unwrap_err().code, "bundle_too_large");
    assert_eq!(left, [".oci-x.lock"]);
}

#[test]
fn links_devices_and_escaping_paths_are_rejected_without_residue() {
    let symlink = tar_gz(|tar| {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_size(0);
        tar.append_link(&mut header, "link", "/etc/passwd").unwrap();
    });
    let escaping = tar_gz(|tar| {
        let mut header = tar::Header::new_old();
        header.as_old_mut().name[..9].copy_from_slice(b"../escape");
        header.set_size(1);
        header.set_entry_type(tar::EntryType::Regular);
        header.set_cksum();
        tar.append(&header, &b"x"[..]).unwrap();
    });
    for (blob, reason) in [
        (symlink, "unsupported layer entry type"),
        (escaping, "escapes the bundle"),
        (b"not a gzip stream".to_vec(), "cannot extract layer"),
    ] {
        let (result, left) = install_into(&blob, EXTRACT_LIMITS);
        let err = result.unwrap_err();
        assert_eq!(err.code, "bundle_invalid");
        assert!(err.message.contains(reason), "{}", err.message);
        assert_eq!(left, [".oci-x.lock"]);
    }
}

#[test]
fn layers_cannot_carry_content_the_hash_would_skip() {
    let raw_name = |name: &[u8]| {
        gzip(&tar(|t| {
            let mut header = tar::Header::new_old();
            header.as_old_mut().name[..name.len()].copy_from_slice(name);
            header.set_size(1);
            header.set_entry_type(tar::EntryType::Regular);
            header.set_cksum();
            t.append(&header, &b"x"[..]).unwrap();
        }))
    };
    for (blob, reason) in [
        (gzip(&tar(|t| file_entry(t, ".git/config", b"x"))), "inside .git"),
        (gzip(&tar(|t| file_entry(t, "bin/.stack/tool", b"x"))), "inside .stack"),
        (gzip(&tar(|t| dir_entry(t, ".stack", 0o755))), "inside .stack"),
        // However a case-insensitive filesystem would spell them.
        (gzip(&tar(|t| file_entry(t, ".GIT/config", b"x"))), "inside .GIT"),
        (gzip(&tar(|t| file_entry(t, "bin/.Stack/tool", b"x"))), "inside .Stack"),
        (gzip(&tar(|t| dir_entry(t, ".sTaCk", 0o755))), "inside .sTaCk"),
        (raw_name(b"bin/\xff"), "not valid UTF-8"),
    ] {
        let (result, left) = install_into(&blob, EXTRACT_LIMITS);
        let err = result.unwrap_err();
        assert_eq!(err.code, "bundle_invalid", "{}", err.message);
        assert!(err.message.contains(reason), "{}", err.message);
        assert_eq!(left, [".oci-x.lock"]);
    }
    // Names that merely resemble them are ordinary content.
    let lookalikes = gzip(&tar(|t| {
        file_entry(t, ".gitignore", b"x");
        file_entry(t, ".GitHub/workflow", b"x");
        file_entry(t, "bin/.stackrc", b"x");
    }));
    assert!(install_into(&lookalikes, EXTRACT_LIMITS).0.is_ok());
}

#[cfg(unix)]
#[test]
fn publishing_refuses_links_instead_of_dropping_them() {
    let source = bundle_dir();
    std::os::unix::fs::symlink("/etc/hosts", source.path().join("bin/hosts")).unwrap();
    let err = archive(source.path()).unwrap_err();
    assert_eq!(err.code, "bundle_invalid");
    assert!(err.message.contains("symbolic link"), "{}", err.message);
}

fn gzip(raw: &[u8]) -> Vec<u8> {
    let mut gz = GzBuilder::new().write(Vec::new(), Compression::best());
    std::io::Write::write_all(&mut gz, raw).unwrap();
    gz.finish().unwrap()
}

fn tar(build: impl FnOnce(&mut tar::Builder<Vec<u8>>)) -> Vec<u8> {
    let mut tar = tar::Builder::new(Vec::new());
    build(&mut tar);
    tar.into_inner().unwrap()
}

fn file_entry(tar: &mut tar::Builder<Vec<u8>>, path: &str, data: &[u8]) {
    let mut header = tar::Header::new_gnu();
    header.set_size(data.len() as u64);
    header.set_mode(0o644);
    header.set_entry_type(tar::EntryType::Regular);
    tar.append_data(&mut header, path, data).unwrap();
}

/// A directory entry with `mode`, written raw so any path, including `..`, is kept.
fn dir_entry(tar: &mut tar::Builder<Vec<u8>>, path: &str, mode: u32) {
    let mut header = tar::Header::new_old();
    header.as_old_mut().name[..path.len()].copy_from_slice(path.as_bytes());
    header.set_size(0);
    header.set_mode(mode);
    header.set_entry_type(tar::EntryType::Directory);
    header.set_cksum();
    tar.append(&header, &[][..]).unwrap();
}

#[test]
fn the_gzip_trailer_is_verified_before_publication() {
    let blob = files(&[10]);
    let mut bad_crc = blob.clone();
    let at = bad_crc.len() - 8;
    bad_crc[at] ^= 0xff;
    let mut bad_length = blob.clone();
    let at = bad_length.len() - 1;
    bad_length[at] ^= 0xff;
    let mut two_members = blob.clone();
    two_members.extend(files(&[10]));
    let mut trailing = blob.clone();
    trailing.extend(b"junk");
    for (blob, reason) in [
        (blob[..blob.len() - 8].to_vec(), "cannot extract layer"),
        (blob[..blob.len() - 1].to_vec(), "cannot extract layer"),
        (bad_crc, "cannot extract layer"),
        (bad_length, "cannot extract layer"),
        (two_members, "after the gzip stream"),
        (trailing, "after the gzip stream"),
    ] {
        let (result, left) = install_into(&blob, EXTRACT_LIMITS);
        let err = result.unwrap_err();
        assert_eq!(err.code, "bundle_invalid", "{}", err.message);
        assert!(err.message.contains(reason), "{}", err.message);
        assert_eq!(left, [".oci-x.lock"]);
    }
}

#[test]
fn data_after_the_tar_end_marker_is_bounded_and_must_be_padding() {
    let limits = ExtractLimits {
        bytes: 1024,
        entries: 2,
    };
    let archive = tar(|t| file_entry(t, "f", b"x"));
    let mut padded = archive.clone();
    padded.extend(vec![0u8; 8192]);
    assert!(install_into(&gzip(&padded), limits).0.is_ok());

    // Expands far beyond the stream budget after the end marker.
    let mut expanding = archive.clone();
    expanding.extend(vec![0u8; 100_000]);
    let (result, left) = install_into(&gzip(&expanding), limits);
    assert_eq!(result.unwrap_err().code, "bundle_too_large");
    assert_eq!(left, [".oci-x.lock"]);

    let mut junk = archive;
    junk.extend(b"not padding");
    let (result, left) = install_into(&gzip(&junk), limits);
    let err = result.unwrap_err();
    assert!(
        err.message.contains("after the end of the archive"),
        "{}",
        err.message
    );
    assert_eq!(left, [".oci-x.lock"]);
}

#[test]
fn restrictive_directory_modes_cannot_block_cleanup_or_reuse() {
    let cache = tempfile::tempdir().unwrap();
    let dest = cache.path().join("oci-x");
    let leftovers = || {
        let mut names: Vec<String> = fs::read_dir(cache.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    };
    // An unreadable directory, then a path that is rejected after it was seen.
    let escaping = gzip(&tar(|t| {
        file_entry(t, "z/f", b"x");
        dir_entry(t, "z", 0o000);
        dir_entry(t, "../escape", 0o755);
    }));
    let err = install(&escaping, &dest, EXTRACT_LIMITS).unwrap_err();
    assert!(
        err.message.contains("escapes the bundle"),
        "{}",
        err.message
    );
    assert_eq!(leftovers(), [".oci-x.lock"]);

    // The same directory, then a failure while reading the gzip trailer.
    let mut late = gzip(&tar(|t| {
        file_entry(t, "z/f", b"x");
        dir_entry(t, "z", 0o000);
    }));
    let at = late.len() - 8;
    late[at] ^= 0xff;
    assert_eq!(
        install(&late, &dest, EXTRACT_LIMITS).unwrap_err().code,
        "bundle_invalid"
    );
    assert_eq!(leftovers(), [".oci-x.lock"]);

    // A published tree stays readable whatever modes its directories were archived with.
    let valid = gzip(&tar(|t| {
        file_entry(t, "z/f", b"x");
        dir_entry(t, "z", 0o000);
    }));
    install(&valid, &dest, EXTRACT_LIMITS).unwrap();
    assert_eq!(leftovers(), [".oci-x.lock", "oci-x"]);
    assert_eq!(fs::read(dest.join("z/f")).unwrap(), b"x");
    crate::hash::hash_dir(&dest).unwrap();
}

#[test]
fn archive_is_deterministic_and_round_trips() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("bin")).unwrap();
    fs::write(dir.path().join("bundle.toml"), "[bundle]\nname='x'\n").unwrap();
    fs::write(dir.path().join("bin/tool"), "#!/bin/sh\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(
            dir.path().join("bin/tool"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
    }
    let a = archive(dir.path()).unwrap();
    assert_eq!(a, archive(dir.path()).unwrap());

    let out = tempfile::tempdir().unwrap();
    tar::Archive::new(GzDecoder::new(a.as_slice()))
        .unpack(out.path())
        .unwrap();
    assert_eq!(
        crate::hash::hash_dir(out.path()).unwrap(),
        crate::hash::hash_dir(dir.path()).unwrap()
    );
}

/// How long a stalled lookup or fixture body waits before giving up on its own. It is only
/// a failsafe for a broken fixture: timing assertions use the deadline under test.
const STALL: Duration = Duration::from_secs(60);

/// How far past its deadline a wait cut short may return on a loaded machine.
const SCHEDULING_SLACK: Duration = Duration::from_millis(1500);

/// Lookups that stall like an unresponsive resolver until `open` is called, or until they
/// are dropped, so a failed assertion leaves no lookup thread parked.
struct StalledLookups {
    open: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
    calls: Arc<AtomicUsize>,
    running: &'static AtomicUsize,
}

impl Drop for StalledLookups {
    fn drop(&mut self) {
        self.open();
    }
}

impl StalledLookups {
    fn new() -> Self {
        Self {
            open: Arc::default(),
            calls: Arc::default(),
            running: Box::leak(Box::new(AtomicUsize::new(0))),
        }
    }

    /// A resolver answering `answered` lookups with `addr` at once, then stalling.
    fn resolver(&self, answered: usize, addr: SocketAddr, max: usize) -> Resolver {
        let (open, calls) = (self.open.clone(), self.calls.clone());
        Resolver {
            lookup: Arc::new(move |_| {
                if calls.fetch_add(1, Ordering::SeqCst) >= answered {
                    let (lock, cvar) = &*open;
                    let guard = lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    drop(cvar.wait_timeout_while(guard, STALL, |open| !*open));
                }
                Ok(vec![addr])
            }),
            running: self.running,
            max,
        }
    }

    fn open(&self) {
        *self.open.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = true;
        self.open.1.notify_all();
    }

    fn wait_until_finished(&self) {
        let until = std::time::Instant::now() + Duration::from_secs(30);
        while self.running.load(Ordering::SeqCst) > 0 {
            assert!(std::time::Instant::now() < until, "abandoned lookups never finished");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Waits until `n` lookups have begun: an abandoned lookup's thread may start after
    /// its caller has already given up on it.
    fn wait_for_calls(&self, n: usize) {
        let until = std::time::Instant::now() + Duration::from_secs(30);
        while self.calls.load(Ordering::SeqCst) < n {
            assert!(std::time::Instant::now() < until, "{n} lookups never began");
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

#[test]
fn lookups_end_in_time_and_never_outnumber_their_limit() {
    let lookups = StalledLookups::new();
    let addr: SocketAddr = "127.0.0.1:9".parse().unwrap();
    let resolver = lookups.resolver(0, addr, 2);
    // A stalled lookup holds its caller only as long as the caller allows.
    let limit = Duration::from_millis(200);
    for _ in 0..2 {
        let start = std::time::Instant::now();
        let err = resolver.resolve_within("stalled.test:443", limit).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut, "{err}");
        assert!(start.elapsed() < limit + SCHEDULING_SLACK, "{:?}", start.elapsed());
    }
    lookups.wait_for_calls(2);
    // Both abandoned lookups still run; a third is refused rather than add a thread. Being
    // refused waits for nothing, so it must not take anywhere near its own limit, which
    // is only long enough to tell a refusal from a lookup that began and timed out.
    let start = std::time::Instant::now();
    let err = resolver.resolve_within("stalled.test:443", Duration::from_secs(5)).unwrap_err();
    assert!(err.to_string().contains("have not finished"), "{err}");
    assert!(start.elapsed() < Duration::from_secs(1), "{:?}", start.elapsed());
    assert_eq!(lookups.calls.load(Ordering::SeqCst), 2);
    assert_eq!(lookups.running.load(Ordering::SeqCst), 2);
    // Addresses need no lookup, and an exhausted deadline starts none.
    assert_eq!(resolver.resolve_within("127.0.0.1:5000", Duration::ZERO).unwrap(), ["127.0.0.1:5000".parse().unwrap()]);
    assert_eq!(resolver.resolve_within("[::1]:5000", Duration::ZERO).unwrap(), ["[::1]:5000".parse().unwrap()]);
    assert_eq!(resolver.resolve_within("later.test:443", Duration::ZERO).unwrap_err().kind(), io::ErrorKind::TimedOut);

    // Once the resolver answers, the abandoned lookups end and free their places.
    lookups.open();
    lookups.wait_until_finished();
    assert_eq!(resolver.resolve_within("stalled.test:443", STALL).unwrap(), [addr]);
    assert_eq!(lookups.running.load(Ordering::SeqCst), 0);
}

/// A loopback listener for fixtures, shown as its address. Its accept loop polls a stop
/// flag rather than waiting for a wake-up connection, and dropping it joins that loop and
/// every connection it served (each given the flag), so no fixture outlives its test.
///
/// Whatever a fixture records about its connections is complete only once its listener
/// has been dropped: a connection is recorded by its own thread, some time after the
/// client was answered or gave up. Stopping therefore first serves every connection
/// already queued, so one the client had made is never lost unrecorded.
struct Loopback {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Loopback {
    fn serve(serve: impl Fn(std::net::TcpStream, &AtomicBool) + Send + Sync + 'static) -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let serve = Arc::new(serve);
        let handle = std::thread::spawn(move || {
            let mut workers = Vec::new();
            loop {
                // Read before accepting: an empty queue ends the loop only if it was
                // empty after the stop was asked for.
                let stopping = stopped.load(Ordering::SeqCst);
                match listener.accept() {
                    Ok((stream, _)) => {
                        // Bounds the join should a client connect and never finish its request.
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
                        let (serve, stopped) = (serve.clone(), stopped.clone());
                        workers.push(std::thread::spawn(move || serve(stream, &stopped)));
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock && !stopping => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
            for worker in workers {
                let _ = worker.join();
            }
        });
        Self { addr, stop, handle: Some(handle) }
    }
}

impl std::fmt::Display for Loopback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.addr.fmt(f)
    }
}

impl Drop for Loopback {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// A registry at `127.0.0.1:<port>`, reached as `localhost:<port>`. `<repo>/manifests/auth`
/// is challenged by a token service at `<repo>/token` on the same origin, `/redirect` moves
/// to `moved`, and every 200 (the `/body` case) never sends its body until the registry is
/// dropped. Returns the registry and every request path received, which is every request
/// made only once the registry has been dropped.
fn registry() -> (Loopback, Arc<std::sync::Mutex<Vec<String>>>) {
    use std::io::{BufRead, BufReader, Write};
    let seen: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
    let log = seen.clone();
    let server = Loopback::serve(move |mut stream, stopped| {
        let port = stream.local_addr().unwrap().port();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let path = line.split_whitespace().nth(1).unwrap_or_default().to_string();
        let mut header = String::new();
        while reader.read_line(&mut header).unwrap_or(0) > 0 && header != "\r\n" {
            header.clear();
        }
        log.lock().unwrap().push(path.clone());
        let (head, stall) = if let Some(repo) = path.strip_suffix("/manifests/auth") {
            (format!("401 Unauthorized\r\nWWW-Authenticate: Bearer realm=\"http://localhost:{port}{repo}/token\"\r\nContent-Length: 0"), false)
        } else if path.ends_with("/redirect") {
            ("307 Moved\r\nLocation: moved\r\nContent-Length: 0".into(), false)
        } else {
            ("200 OK\r\nContent-Length: 100".into(), true)
        };
        let _ = write!(stream, "HTTP/1.1 {head}\r\nConnection: close\r\n\r\n");
        // The body is never sent; the connection stays open well past any deadline.
        let until = std::time::Instant::now() + STALL;
        while stall && !stopped.load(Ordering::SeqCst) && std::time::Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
    });
    (server, seen)
}

#[test]
fn registry_requests_end_at_the_deadline_whatever_they_wait_for() {
    let (registry, seen) = registry();
    let (addr, port) = (registry.addr, registry.addr.port());
    // Each attempt: its name, its repository, whether its phase began, and the requests it
    // makes before that phase. They are compared with the registry's log after the loop,
    // once the registry is closed: only then has every request made been logged.
    let mut attempts = Vec::new();
    // (path, lookups answered before the resolver stalls, what was cut short). The stalled
    // lookup's answer would lead to a request for `manifests/latest`, `token` and
    // `manifests/moved` in turn.
    for (path, answered, cut_short) in [
        ("latest", 0, "did not finish in time"),
        ("auth", 1, "did not finish in time"),
        ("redirect", 1, "did not finish in time"),
        ("body", 1, "timeout: global"),
    ] {
        // The deadline must pass inside the phase under test. Whether a slow scheduler
        // spent it before that phase began is told by the phase's entry (its stalled lookup
        // began, or the response head arrived), never by the clock, and only that case is
        // retried, with a longer deadline. Every attempt, retried or not, must still end
        // within its own deadline plus scheduling slack.
        let mut deadline = Duration::from_millis(300);
        for attempt in 0.. {
            let lookups = StalledLookups::new();
            let client = Client::with_resolver(lookups.resolver(answered, addr, MAX_LOOKUPS))
                .with_credentials(env(None, None, None));
            // Each attempt names its own repository, and its token service lives under
            // it, so every request is told apart by attempt.
            let repo = format!("/v2/{path}-{attempt}/");
            let url = format!("http://localhost:{port}{repo}manifests/{path}");
            let start = std::time::Instant::now();
            let (headed, result) = {
                let _deadline = crate::process::deadline_scope(Some(start + deadline));
                match client.send("GET", &url, None, None) {
                    Ok(resp) => (true, Client::read_limited(resp)),
                    Err(err) => (false, Err(err)),
                }
            };
            let took = start.elapsed();
            assert!(took < deadline + SCHEDULING_SLACK, "{path}: took {took:?} for a {deadline:?} deadline: {result:?}");

            // The stalled lookup now answers, late. Phase entry is counted once every
            // lookup thread has run, however late it started: a thread only starts for a
            // caller with time left.
            lookups.open();
            lookups.wait_until_finished();
            let entered = headed || lookups.calls.load(Ordering::SeqCst) > answered;
            let before: Vec<String> = (answered > 0).then(|| format!("{repo}manifests/{path}")).into_iter().collect();
            attempts.push((format!("{path}-{attempt}"), repo, entered, before));

            if !entered {
                assert!(deadline < Duration::from_secs(10), "{path}: phase never began: {result:?}");
                deadline *= 2;
                continue;
            }
            let err = result.unwrap_err();
            assert!(err.message.contains(cut_short), "{path}: {err:?}");
            assert_eq!(lookups.calls.load(Ordering::SeqCst), answered + usize::from(path != "body"), "{path}");
            break;
        }
    }
    // A lookup answering late makes no request with what it found, then or later: every
    // attempt, retried ones included, made the requests before its phase and no other.
    // Closing the registry first serves every connection made and joins every thread
    // that logs one, so no request already made is still to be logged.
    drop(registry);
    let all = seen.lock().unwrap().clone();
    for (name, repo, entered, before) in &attempts {
        let made: Vec<String> = all.iter().filter(|p| p.starts_with(repo.as_str())).cloned().collect();
        assert!(before.starts_with(&made), "{name}: a late lookup made a request: {made:?}");
        assert!(!entered || made == *before, "{name}: its phase began without {before:?}: {made:?}");
    }
    assert!(all.iter().all(|p| attempts.iter().any(|a| p.starts_with(a.1.as_str()))), "a request for no attempt: {all:?}");
}

type RequestLog = Arc<std::sync::Mutex<Vec<(String, String)>>>;

/// Minimal loopback HTTP server for status-handling tests: returns `(server, requests)`.
fn status_server(
    handler: impl Fn(SocketAddr, &str, &str) -> (u16, Vec<(String, String)>, Vec<u8>)
        + Send
        + Sync
        + 'static,
) -> (Loopback, RequestLog) {
    use std::io::{BufRead, BufReader, Write};
    let seen: RequestLog = Arc::default();
    let log = seen.clone();
    let server = Loopback::serve(move |mut stream, _| {
        let addr = stream.local_addr().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let mut parts = line.split_whitespace();
        let method = parts.next().unwrap_or_default().to_string();
        let path = parts.next().unwrap_or_default().to_string();
        let mut content_length = 0usize;
        let mut header = String::new();
        while reader.read_line(&mut header).unwrap_or(0) > 0 && header != "\r\n" {
            if let Some((k, v)) = header.split_once(':') {
                if k.eq_ignore_ascii_case("content-length") {
                    content_length = v.trim().parse().unwrap_or(0);
                }
            }
            header.clear();
        }
        if content_length > 0 {
            let mut discard = vec![0u8; content_length];
            let _ = reader.read_exact(&mut discard);
        }
        log.lock().unwrap().push((method.clone(), path.clone()));
        let (status, headers, body) = handler(addr, &method, &path);
        let mut head = format!(
            "HTTP/1.1 {status} Fixture\r\nConnection: close\r\nContent-Length: {}\r\n",
            body.len()
        );
        for (k, v) in headers {
            head.push_str(&format!("{k}: {v}\r\n"));
        }
        head.push_str("\r\n");
        let _ = stream.write_all(head.as_bytes());
        if method != "HEAD" {
            let _ = stream.write_all(&body);
        }
    });
    (server, seen)
}

#[test]
fn non_success_status_codes_including_above_599_fail_all_registry_paths() {
    // 1. Manifest GET returning 600 (and 304) must fail with oci_failed, not produce a digest.
    for status in [600u16, 304] {
        let (addr, _) = status_server(move |_, _, _| (status, Vec::new(), b"bad status".to_vec()));
        let r = Reference::parse(&format!("{addr}/bundle:1")).unwrap();
        let err = Client::default().resolve(&r).unwrap_err();
        assert_eq!(err.code, "oci_failed", "status {status}: {err:?}");
        assert!(err.message.contains(&format!("HTTP {status}")), "status {status}: {}", err.message);
    }

    // Normal 403, 404 and 500 mappings stay intact.
    for (status, expected_code) in [(403u16, "oci_unauthorized"), (404, "oci_not_found"), (500, "oci_failed")] {
        let (addr, _) = status_server(move |_, _, _| (status, Vec::new(), b"reply".to_vec()));
        let r = Reference::parse(&format!("{addr}/bundle:1")).unwrap();
        let err = Client::default().resolve(&r).unwrap_err();
        assert_eq!(err.code, expected_code, "status {status}: {err:?}");
        assert!(err.message.contains(&format!("HTTP {status}")), "status {status}: {}", err.message);
        if status == 403 {
            assert!(err.hint.is_some(), "403 should keep its credential hint");
        }
    }

    // 2. Blob GET returning 600 must fail with oci_failed before digest verification.
    let blob_bytes = files(&[4]);
    let layer_digest = format!("sha256:{}", sha256_hex(&blob_bytes));
    let manifest = serde_json::to_vec(&json!({
        "schemaVersion": 2,
        "mediaType": MANIFEST_TYPE,
        "layers": [{ "mediaType": LAYER_TYPE, "digest": layer_digest, "size": blob_bytes.len() }],
    }))
    .unwrap();
    let manifest_digest = format!("sha256:{}", sha256_hex(&manifest));
    let manifest_body = manifest.clone();
    let (addr, _) = status_server(move |_, _, path| {
        if path.contains("/manifests/") {
            (200, Vec::new(), manifest_body.clone())
        } else {
            (600, Vec::new(), b"blob error".to_vec())
        }
    });
    let r = Reference::parse(&format!("{addr}/bundle@{manifest_digest}")).unwrap();
    let dest = tempfile::tempdir().unwrap();
    let err = Client::default()
        .pull(&r, &manifest_digest, &dest.path().join("oci-x"))
        .unwrap_err();
    assert_eq!(err.code, "oci_failed", "{err:?}");
    assert!(err.message.contains("HTTP 600"), "{}", err.message);

    // 3. Blob HEAD returning 600 must not mark the blob present; manifest PUT returning 600
    // must fail publish instead of reporting success.
    let (server, seen) = status_server(move |_, method, path| match (method, path) {
        ("HEAD", p) if p.contains("/blobs/") => (600, Vec::new(), Vec::new()),
        ("POST", p) if p.contains("/blobs/uploads/") => (
            202,
            vec![("Location".into(), "/v2/bundle/blobs/uploads/1".into())],
            Vec::new(),
        ),
        ("PUT", p) if p.contains("/blobs/uploads/") => (201, Vec::new(), Vec::new()),
        ("PUT", p) if p.contains("/manifests/") => (600, Vec::new(), b"manifest rejected".to_vec()),
        _ => (404, Vec::new(), Vec::new()),
    });
    let dir = bundle_dir();
    let r = Reference::parse(&format!("{server}/bundle:1")).unwrap();
    let err = Client::default().push(dir.path(), &r, "x", None, true).unwrap_err();
    assert_eq!(err.code, "oci_failed", "{err:?}");
    assert!(err.message.contains("HTTP 600"), "{}", err.message);
    // The log is read once the server is closed, when every request made is in it.
    drop(server);
    let requests = seen.lock().unwrap().clone();
    assert!(
        requests.iter().any(|(m, p)| m == "POST" && p.contains("/blobs/uploads/")),
        "HEAD 600 wrongly treated blob as already present: {requests:?}"
    );
    assert!(
        requests.iter().any(|(m, p)| m == "PUT" && p.contains("/manifests/")),
        "expected manifest PUT to be attempted: {requests:?}"
    );

    // 4. A token GET has its own status check. Even a parseable token in a
    // non-200 response must stay out of both the client and the diagnostic.
    for status in [202, 206, 600] {
        let (addr, _) = status_server(move |addr, _, path| {
            if path.starts_with("/secret-token-path") {
                (status, Vec::new(), br#"{"token":"secret-token-body"}"#.to_vec())
            } else {
                (
                    401,
                    vec![(
                        "WWW-Authenticate".into(),
                        format!("Bearer realm=\"http://{addr}/secret-token-path?scope=secret-scope\""),
                    )],
                    Vec::new(),
                )
            }
        });
        let r = Reference::parse(&format!("{addr}/bundle:1")).unwrap();
        let client = Client::default().with_credentials(env(None, None, None));
        let err = client.resolve(&r).unwrap_err();
        assert!(client.token.borrow().is_none());
        assert_eq!(err.code, "oci_failed", "{err:?}");
        assert!(err.message.contains(&format!("HTTP {status}")), "{}", err.message);
        for hidden in ["secret-token-path", "secret-scope", "secret-token-body"] {
            assert!(!err.message.contains(hidden), "{hidden}: {}", err.message);
        }
    }

    let (addr, _) = status_server(move |addr, _, path| {
        if path.starts_with("/token") {
            (302, vec![("Location".into(), "/elsewhere".into())], Vec::new())
        } else {
            (
                401,
                vec![(
                    "WWW-Authenticate".into(),
                    format!("Bearer realm=\"http://{addr}/token\""),
                )],
                Vec::new(),
            )
        }
    });
    let r = Reference::parse(&format!("{addr}/bundle:1")).unwrap();
    let err = Client::default()
        .with_credentials(env(None, None, None))
        .resolve(&r)
        .unwrap_err();
    assert_eq!(err.code, "oci_auth_untrusted", "{err:?}");
}

/// Use the real connector and refuse a plaintext answer on an HTTPS connection.
/// A missing rustls provider would panic here before sending a ClientHello.
#[test]
fn registries_and_artifact_downloads_initiate_tls() {
    use crate::runtime::fetch;
    use std::io::Write;

    let hellos = Arc::new(AtomicUsize::new(0));
    let received = hellos.clone();
    let server = Loopback::serve(move |mut stream, _| {
        let mut header = [0u8; 6];
        if stream.read_exact(&mut header).is_ok() && matches!(header, [22, 3, _, _, _, 1]) {
            received.fetch_add(1, Ordering::SeqCst);
        }
        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
    });
    let url = format!("https://{server}/artifact");
    let timeout = Duration::from_secs(10);
    let client = Client::default();
    assert!(client.agent.get(&url).config().timeout_global(Some(timeout)).build().call().is_err());
    let dir = tempfile::tempdir().unwrap();
    let config = fetch::config(timeout).proxy(None).build();
    let download = fetch::download(&url, config, dir.path(), &fetch::Expect::limit(1024));
    assert!(matches!(download, Err(fetch::Error::Download(_))), "{download:?}");
    drop(server);
    assert_eq!(hellos.load(Ordering::SeqCst), 2);
}

#[test]
fn expired_budget_after_dns_starts_no_tcp_connect() {
    use ureq::unversioned::resolver::Resolver as UreqResolver;

    let listeners = [
        std::net::TcpListener::bind("127.0.0.1:0").unwrap(),
        std::net::TcpListener::bind("127.0.0.1:0").unwrap(),
    ];
    for listener in &listeners {
        listener.set_nonblocking(true).unwrap();
    }
    let addrs: Vec<SocketAddr> = listeners
        .iter()
        .map(|listener| listener.local_addr().unwrap())
        .collect();
    let uri: Uri = format!("http://localhost:{}/v2/x/manifests/1", addrs[0].port())
        .parse()
        .unwrap();
    let config = ureq::Agent::config_builder().proxy(None).build();
    let resolver = DefaultResolver::default();
    let connector = bounded_connector();

    // Exercise the production `bounded_connector()` (wrapping real `TcpConnector`) with an
    // injected clock and resolved loopback listeners so the test has zero wall-clock or
    // scheduler dependence: both zero initial budgets and budgets spent between resolution
    // and connector entry must return the original timeout reason and open zero sockets.
    for (label, budget, elapsed, reason) in [
        ("zero global budget", Duration::ZERO, Duration::ZERO, ureq::Timeout::Global),
        ("zero connect budget", Duration::ZERO, Duration::ZERO, ureq::Timeout::Connect),
        (
            "global budget elapsed at connector entry",
            Duration::from_millis(500),
            Duration::from_millis(500),
            ureq::Timeout::Global,
        ),
        (
            "connect budget overrun after resolution",
            Duration::from_millis(500),
            Duration::from_millis(520),
            ureq::Timeout::Connect,
        ),
    ] {
        let start = UreqInstant::now();
        let current = start + UreqDuration::from(elapsed);
        let mut resolved = resolver.empty();
        for addr in &addrs {
            resolved.push(*addr);
        }
        let details = ConnectionDetails {
            uri: &uri,
            addrs: resolved,
            config: &config,
            request_level: false,
            resolver: &resolver,
            now: start,
            timeout: NextTimeout {
                after: budget.into(),
                reason,
                ..NextTimeout::default()
            },
            current_time: Arc::new(move || current),
            run_connector: Arc::new(|_| Err(ureq::Error::ConnectionFailed)),
            register_shutdown: Arc::new(|_| Ok(())),
        };
        let res = connector.connect(&details, None);
        assert!(
            matches!(res, Err(ureq::Error::Timeout(actual)) if actual == reason),
            "{label}: expected Timeout({reason:?}), got {res:?}"
        );
        for (idx, listener) in listeners.iter().enumerate() {
            let accepted = match listener.accept() {
                Ok(_) => true,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => false,
                Err(e) => panic!("{label}: accept on listener {idx}: {e}"),
            };
            assert!(
                !accepted,
                "{label}: TCP connector started a connection on listener {idx} after budget expired"
            );
        }
    }
}

#[derive(Debug)]
struct RecordingConnector {
    clock: Arc<std::sync::Mutex<UreqInstant>>,
    attempts: Arc<std::sync::Mutex<Vec<(SocketAddr, UreqDuration)>>>,
    outcomes: std::sync::Mutex<
        std::collections::VecDeque<(Duration, std::result::Result<(), ureq::Error>)>,
    >,
}

impl Connector<()> for RecordingConnector {
    type Out = ();

    fn connect(
        &self,
        details: &ConnectionDetails,
        _chained: Option<()>,
    ) -> std::result::Result<Option<Self::Out>, ureq::Error> {
        assert_eq!(details.addrs.len(), 1, "each attempt tries one address");
        self.attempts
            .lock()
            .unwrap()
            .push((details.addrs[0], details.timeout.after));
        let (advance, outcome) = self.outcomes.lock().unwrap().pop_front().unwrap();
        let mut now = self.clock.lock().unwrap();
        *now = *now + UreqDuration::from(advance);
        drop(now);
        outcome.map(|()| Some(()))
    }
}

#[test]
fn bounded_tcp_connector_rejects_exhausted_budgets_and_caps_each_address_by_remaining_time() {
    use std::collections::VecDeque;
    use ureq::unversioned::resolver::Resolver as UreqResolver;

    let run_script = |addrs: &[SocketAddr],
                      budget: Duration,
                      pre_elapsed: Duration,
                      outcomes: Vec<(Duration, std::result::Result<(), ureq::Error>)>| {
        let start = UreqInstant::now();
        let clock = Arc::new(std::sync::Mutex::new(start + UreqDuration::from(pre_elapsed)));
        let attempts = Arc::new(std::sync::Mutex::new(Vec::new()));
        let connector = BoundedTcpConnector::new(RecordingConnector {
            clock: clock.clone(),
            attempts: attempts.clone(),
            outcomes: std::sync::Mutex::new(VecDeque::from(outcomes)),
        });
        let resolver = DefaultResolver::default();
        let mut resolved = resolver.empty();
        for addr in addrs {
            resolved.push(*addr);
        }
        let uri: Uri = "http://registry.example/v2/x/manifests/1".parse().unwrap();
        let config = ureq::Agent::config_builder().build();
        let current_time = {
            let clock = clock.clone();
            Arc::new(move || *clock.lock().unwrap())
        };
        let details = ConnectionDetails {
            uri: &uri,
            addrs: resolved,
            config: &config,
            request_level: false,
            resolver: &resolver,
            now: start,
            timeout: NextTimeout {
                after: budget.into(),
                reason: ureq::Timeout::Global,
                ..NextTimeout::default()
            },
            current_time,
            run_connector: Arc::new(|_| Err(ureq::Error::ConnectionFailed)),
            register_shutdown: Arc::new(|_| Ok(())),
        };
        let result = connector.connect(&details, None::<()>);
        let seen = attempts.lock().unwrap().clone();
        (result, seen)
    };

    let a1: SocketAddr = "127.0.0.1:10001".parse().unwrap();
    let a2: SocketAddr = "127.0.0.1:10002".parse().unwrap();
    let a3: SocketAddr = "127.0.0.1:10003".parse().unwrap();

    // 1. Zero budget is rejected before any connect attempt starts.
    let (res, seen) = run_script(&[a1, a2], Duration::ZERO, Duration::ZERO, vec![]);
    assert!(matches!(res, Err(ureq::Error::Timeout(ureq::Timeout::Global))), "{res:?}");
    assert!(seen.is_empty(), "zero budget started attempts: {seen:?}");

    // 2. Budget already elapsed between details.now and connect() starts no attempt.
    let (res, seen) = run_script(
        &[a1, a2],
        Duration::from_millis(100),
        Duration::from_millis(100),
        vec![],
    );
    assert!(matches!(res, Err(ureq::Error::Timeout(ureq::Timeout::Global))), "{res:?}");
    assert!(seen.is_empty(), "elapsed budget started attempts: {seen:?}");

    // 3. Multi-address timeouts cap the next attempt by remaining time and stop once spent.
    let (res, seen) = run_script(
        &[a1, a2, a3],
        Duration::from_millis(500),
        Duration::ZERO,
        vec![
            (Duration::from_millis(450), Err(ureq::Error::Timeout(ureq::Timeout::Connect))),
            (Duration::from_millis(50), Err(ureq::Error::Timeout(ureq::Timeout::Connect))),
        ],
    );
    assert!(matches!(res, Err(ureq::Error::Timeout(ureq::Timeout::Global))), "{res:?}");
    assert_eq!(seen.len(), 2, "third address must not be tried after budget spent: {seen:?}");
    assert_eq!(seen[0].0, a1);
    assert_eq!(seen[1].0, a2);
    assert!(*seen[0].1 <= Duration::from_millis(500), "{:?}", seen[0].1);
    assert!(*seen[1].1 <= Duration::from_millis(50), "attempt 2 exceeded remaining 50ms: {:?}", seen[1].1);

    // 4. An address-specific error after budget exhaustion stops instead of trying next addr.
    let (res, seen) = run_script(
        &[a1, a2],
        Duration::from_millis(100),
        Duration::ZERO,
        vec![(
            Duration::from_millis(100),
            Err(ureq::Error::Io(io::Error::from(io::ErrorKind::ConnectionRefused))),
        )],
    );
    assert!(matches!(res, Err(ureq::Error::Timeout(ureq::Timeout::Global))), "{res:?}");
    assert_eq!(seen.len(), 1, "second address must not run after budget spent: {seen:?}");

    // 5. After a refusal, the next address can use all but 1 ms of the remaining time.
    let (res, seen) = run_script(
        &[a1, a2],
        Duration::from_millis(100),
        Duration::ZERO,
        vec![
            (
                Duration::from_millis(20),
                Err(ureq::Error::Io(io::Error::from(io::ErrorKind::ConnectionRefused))),
            ),
            (Duration::from_millis(79), Ok(())),
        ],
    );
    assert!(matches!(res, Ok(Some(Either::B(())))), "{res:?}");
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[1], (a2, UreqDuration::from_millis(80)));

    // 6. The socket can return late even on success. Its share limits how long we ask it
    // to wait. Only the shared deadline decides whether we can use the connection.
    let (res, seen) = run_script(
        &[a1, a2],
        Duration::from_millis(100),
        Duration::ZERO,
        vec![(Duration::from_millis(90), Ok(()))],
    );
    assert!(matches!(res, Ok(Some(Either::B(())))), "{res:?}");
    assert_eq!(seen.len(), 1);
    assert!(*seen[0].1 < Duration::from_millis(90));

    // 7. The final address has no next attempt to check the clock. Neither a late
    // success nor a late refusal may escape as the result of an expired request.
    for (delay, outcome) in [
        (80, Ok(())),
        (81, Ok(())),
        (81, Err(ureq::Error::Io(io::ErrorKind::ConnectionRefused.into()))),
    ] {
        let (res, seen) = run_script(
            &[a1, a2],
            Duration::from_millis(100),
            Duration::ZERO,
            vec![
                (Duration::from_millis(20), Err(ureq::Error::Io(io::ErrorKind::ConnectionRefused.into()))),
                (Duration::from_millis(delay), outcome),
            ],
        );
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[1], (a2, UreqDuration::from_millis(80)));
        assert!(matches!(res, Err(ureq::Error::Timeout(ureq::Timeout::Global))), "{res:?}");
    }
}

/// Single-address socket budget in ureq 3.6. The 10 ms minimum never
/// increases the time left, even on the last attempt.
fn socket_budget(cap: Duration) -> Duration {
    Duration::from_millis((cap.as_secs_f64() * 1000.0) as u64)
        .max(Duration::from_millis(10))
        .min(cap)
}

#[derive(Debug)]
struct CappedConnector {
    clock: Arc<std::sync::Mutex<UreqInstant>>,
    attempts: Arc<std::sync::Mutex<Vec<(SocketAddr, UreqDuration)>>>,
    outcomes: std::sync::Mutex<
        std::collections::VecDeque<(Duration, std::result::Result<(), ureq::Error>)>,
    >,
}

impl Connector<()> for CappedConnector {
    type Out = ();

    fn connect(
        &self,
        details: &ConnectionDetails,
        _chained: Option<()>,
    ) -> std::result::Result<Option<Self::Out>, ureq::Error> {
        assert_eq!(details.addrs.len(), 1, "each attempt tries one address");
        self.attempts
            .lock()
            .unwrap()
            .push((details.addrs[0], details.timeout.after));
        let (needed, outcome) = self.outcomes.lock().unwrap().pop_front().unwrap();
        let mut now = self.clock.lock().unwrap();
        if let UreqDuration::Exact(cap) = details.timeout.after {
            let effective = socket_budget(cap);
            if needed > effective {
                *now = *now + UreqDuration::from(effective);
                return Err(ureq::Error::Timeout(ureq::Timeout::Connect));
            }
        }
        *now = *now + UreqDuration::from(needed);
        drop(now);
        outcome.map(|()| Some(()))
    }
}

#[test]
fn bounded_tcp_connector_preserves_address_fallback_shares_within_budget() {
    use std::collections::VecDeque;
    use ureq::unversioned::resolver::Resolver as UreqResolver;

    let run = |addrs: &[SocketAddr],
               budget: Duration,
               outcomes: Vec<(Duration, std::result::Result<(), ureq::Error>)>| {
        let start = UreqInstant::now();
        let clock = Arc::new(std::sync::Mutex::new(start));
        let attempts = Arc::new(std::sync::Mutex::new(Vec::new()));
        let connector = BoundedTcpConnector::new(CappedConnector {
            clock: clock.clone(),
            attempts: attempts.clone(),
            outcomes: std::sync::Mutex::new(VecDeque::from(outcomes)),
        });
        let resolver = DefaultResolver::default();
        let mut resolved = resolver.empty();
        for addr in addrs {
            resolved.push(*addr);
        }
        let uri: Uri = "http://registry.example/v2/x/manifests/1".parse().unwrap();
        let config = ureq::Agent::config_builder().build();
        let current_time = {
            let clock = clock.clone();
            Arc::new(move || *clock.lock().unwrap())
        };
        let details = ConnectionDetails {
            uri: &uri,
            addrs: resolved,
            config: &config,
            request_level: false,
            resolver: &resolver,
            now: start,
            timeout: NextTimeout {
                after: budget.into(),
                reason: ureq::Timeout::Global,
                ..NextTimeout::default()
            },
            current_time,
            run_connector: Arc::new(|_| Err(ureq::Error::ConnectionFailed)),
            register_shutdown: Arc::new(|_| Ok(())),
        };
        let result = connector.connect(&details, None::<()>);
        let seen = attempts.lock().unwrap().clone();
        let elapsed = match (*clock.lock().unwrap(), start) {
            (UreqInstant::Exact(end), UreqInstant::Exact(begin)) => {
                end.saturating_duration_since(begin)
            }
            _ => Duration::ZERO,
        };
        (result, seen, elapsed)
    };

    let a1: SocketAddr = "127.0.0.1:10101".parse().unwrap();
    let a2: SocketAddr = "127.0.0.1:10102".parse().unwrap();
    let a3: SocketAddr = "127.0.0.1:10103".parse().unwrap();
    let a4: SocketAddr = "127.0.0.1:10104".parse().unwrap();
    let a5: SocketAddr = "127.0.0.1:10105".parse().unwrap();
    let refused = || Err(ureq::Error::Io(io::Error::from(io::ErrorKind::ConnectionRefused)));

    // 0. A single address still receives the full remaining budget.
    let (res, seen, elapsed) = run(
        &[a1],
        Duration::from_millis(100),
        vec![(Duration::from_millis(95), Ok(()))],
    );
    assert!(res.is_ok(), "single address should get full budget: {res:?}, seen={seen:?}");
    assert_eq!(seen, vec![(a1, UreqDuration::from_millis(100))]);
    assert_eq!(elapsed, Duration::from_millis(95));

    // 1. After an address-specific refusal at 30 ms of a 100 ms budget across 3 addresses,
    // the second address retains enough of its nominal share (>= 50 ms) to connect at 80 ms
    // while still reserving a usable slice for the third address.
    let (res, seen, elapsed) = run(
        &[a1, a2, a3],
        Duration::from_millis(100),
        vec![
            (Duration::from_millis(30), refused()),
            (Duration::from_millis(50), Ok(())),
            (Duration::ZERO, refused()),
        ],
    );
    assert!(res.is_ok(), "second viable address should connect: {res:?}, seen={seen:?}");
    assert_eq!(seen.len(), 2, "third address should not be tried after second connects: {seen:?}");
    assert_eq!(seen[1].0, a2);
    assert!(*seen[1].1 >= Duration::from_millis(50), "a2 cap too small: {:?}", seen[1].1);
    assert!(*seen[1].1 <= Duration::from_millis(60), "a2 must leave a reserve for a3: {:?}", seen[1].1);
    assert_eq!(elapsed, Duration::from_millis(80));

    // 2. When the first address times out at its share (~57 ms), the second still gets its
    // halved nominal share (~28.5 ms) and connects if viable within remaining budget.
    let (res, seen, elapsed) = run(
        &[a1, a2, a3],
        Duration::from_millis(100),
        vec![
            (Duration::from_millis(200), Ok(())),
            (Duration::from_millis(25), Ok(())),
            (Duration::ZERO, refused()),
        ],
    );
    assert!(res.is_ok(), "fallback after timeout should connect: {res:?}, seen={seen:?}");
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert_eq!(seen[1].0, a2);
    assert!(elapsed <= Duration::from_millis(100), "overran budget: {elapsed:?}");

    // 3. A non-final address cannot consume the entire remaining budget and starve a viable
    // third address: after a 50 ms refusal, a2 (needing 55 ms) is capped to leave >= 10 ms
    // (the allocator's floor) for a3, which connects within the 100 ms budget.
    let (res, seen, elapsed) = run(
        &[a1, a2, a3],
        Duration::from_millis(100),
        vec![
            (Duration::from_millis(50), refused()),
            (Duration::from_millis(55), Ok(())),
            (Duration::from_millis(5), Ok(())),
        ],
    );
    assert!(res.is_ok(), "third viable address should connect: {res:?}, seen={seen:?}");
    assert_eq!(seen.len(), 3, "all three addresses should be tried: {seen:?}");
    assert_eq!(seen[2].0, a3);
    assert!(*seen[1].1 <= Duration::from_millis(40), "a2 starved a3: {:?}", seen[1].1);
    assert!(*seen[2].1 >= Duration::from_millis(10), "a3 reserve below the 10 ms floor: {:?}", seen[2].1);
    assert!(elapsed <= Duration::from_millis(100), "overran budget: {elapsed:?}");

    // 4. If all three addresses fail/stall, the third is still attempted and the overall
    // 100 ms deadline is not exceeded.
    let (res, seen, elapsed) = run(
        &[a1, a2, a3],
        Duration::from_millis(100),
        vec![
            (Duration::from_millis(50), refused()),
            (Duration::from_millis(55), Ok(())),
            (Duration::from_millis(20), Ok(())),
        ],
    );
    assert!(matches!(res, Err(ureq::Error::Timeout(ureq::Timeout::Global))), "{res:?}");
    assert_eq!(seen.len(), 3, "third address should have been tried before timing out: {seen:?}");
    assert_eq!(elapsed, Duration::from_millis(100));

    // 5. A refusal at 15 s is within a1's 16 s cap. Reserving a fraction of the
    // remaining time instead of the original budget left only 819 ms for a4 (#76).
    let (res, seen, elapsed) = run(
        &[a1, a2, a3, a4],
        Duration::from_secs(30),
        vec![
            (Duration::from_secs(15), refused()),
            (Duration::from_secs(30), Ok(())),
            (Duration::from_secs(30), Ok(())),
            (Duration::from_millis(1500), Ok(())),
        ],
    );
    assert!(matches!(res, Ok(Some(Either::B(())))), "a4 should connect: {res:?}, seen={seen:?}");
    assert_eq!(seen, [
        (a1, UreqDuration::from_secs(16)),
        (a2, UreqDuration::from_secs(9)),
        (a3, UreqDuration::from_secs(4)),
        (a4, UreqDuration::from_secs(2)),
    ]);
    assert_eq!(elapsed, Duration::from_millis(29_500));

    // 6. Five addresses with 100 ms budget: even when a1 refuses at 30 ms and a2..a4 stall,
    // reserving at least a 10 ms slot per remaining address lets a5 connect in 5 ms.
    let (res, seen, elapsed) = run(
        &[a1, a2, a3, a4, a5],
        Duration::from_millis(100),
        vec![
            (Duration::from_millis(30), refused()),
            (Duration::from_millis(100), Ok(())),
            (Duration::from_millis(100), Ok(())),
            (Duration::from_millis(100), Ok(())),
            (Duration::from_millis(5), Ok(())),
        ],
    );
    assert!(res.is_ok(), "fifth viable address should connect: {res:?}, seen={seen:?}");
    assert_eq!(seen.len(), 5, "{seen:?}");
    for (addr, cap) in &seen[1..] {
        assert!(**cap >= Duration::from_millis(10), "{addr} cap below 10 ms floor: {cap:?}");
    }
    assert!(elapsed <= Duration::from_millis(100), "overran budget: {elapsed:?}");

    // 7. Full ureq resolver capacity (16 addresses) with a 100 ms budget where every attempt
    // stalls: the 10 ms allocation funds at most 10 stalled attempts, so the allocator
    // gives each of the first 10 addresses 10 ms, exhausts the 100 ms budget, and stops
    // without trying the remaining 6 unfunded addresses.
    let sixteen: Vec<SocketAddr> = (0..16u16)
        .map(|i| SocketAddr::from(([127, 0, 0, 1], 10200 + i)))
        .collect();
    let stalled_16 = || {
        let mut outcomes: Vec<_> = (0..15)
            .map(|_| (Duration::from_millis(100), Ok(())))
            .collect();
        outcomes.push((Duration::from_millis(1), Ok(())));
        outcomes
    };
    let (res, seen, elapsed) = run(&sixteen, Duration::from_millis(100), stalled_16());
    assert!(
        matches!(res, Err(ureq::Error::Timeout(ureq::Timeout::Global))),
        "100 ms funds at most 10 stalled 10 ms attempts: {res:?}, seen={seen:?}"
    );
    assert_eq!(seen.len(), 10, "expected exactly 10 funded stalled attempts: {seen:?}");
    for (addr, cap) in &seen {
        assert_eq!(*cap, UreqDuration::from_millis(10), "{addr} cap should match 10 ms floor");
    }
    assert_eq!(elapsed, Duration::from_millis(100));

    // 8. When earlier addresses fail fast (0 ms refusal) within 100 ms, they do not consume
    // funded 10 ms slots, so all 16 addresses are tried and the 16th connects within 100 ms.
    let mut fast_then_stalled: Vec<_> = (0..6).map(|_| (Duration::ZERO, refused())).collect();
    fast_then_stalled.extend((0..9).map(|_| (Duration::from_millis(100), Ok(()))));
    fast_then_stalled.push((Duration::from_millis(1), Ok(())));
    let (res, seen, elapsed) = run(&sixteen, Duration::from_millis(100), fast_then_stalled);
    assert!(res.is_ok(), "fast refusals should leave slots to reach 16th address: {res:?}, seen={seen:?}");
    assert_eq!(seen.len(), 16, "all 16 addresses should be tried: {seen:?}");
    assert_eq!(seen[15].0, sixteen[15]);
    assert_eq!(elapsed, Duration::from_millis(91));

    // 9. With a 200 ms budget that funds 16 effective 10 ms socket attempts, all 16 addresses
    // are tried, every passed cap is >= 10 ms (never fictional sub-10 ms caps), and the 16th
    // connects at 191 ms within the 200 ms budget.
    let (res, seen, elapsed) = run(&sixteen, Duration::from_millis(200), stalled_16());
    assert!(res.is_ok(), "16th viable address should connect within 200 ms: {res:?}, seen={seen:?}");
    assert_eq!(seen.len(), 16, "all 16 addresses should be tried: {seen:?}");
    assert_eq!(seen[15].0, sixteen[15]);
    for (addr, cap) in &seen {
        assert!(**cap >= Duration::from_millis(10), "{addr} cap below 10 ms floor: {cap:?}");
    }
    assert_eq!(elapsed, Duration::from_millis(191));

    // 10. With two stalled addresses and 15 ms overall, only one stalled 10 ms attempt fits
    // (`fundable_after == 0`), so a1 gets the full 15 ms and exhausts the deadline cleanly at
    // 15 ms without starting an unfunded second stalled attempt.
    let (res, seen, elapsed) = run(
        &[a1, a2],
        Duration::from_millis(15),
        vec![
            (Duration::from_millis(50), Ok(())),
            (Duration::from_millis(50), Ok(())),
        ],
    );
    assert!(matches!(res, Err(ureq::Error::Timeout(ureq::Timeout::Global))), "{res:?}");
    assert_eq!(seen, vec![(a1, UreqDuration::from_millis(15))]);
    assert_eq!(elapsed, Duration::from_millis(15));

    // 11. After a refusal leaves only 5 ms, a fast peer can still connect.
    // A stalled one gets the same 5 ms, without rounding up to 10 ms.
    let (res, seen, elapsed) = run(
        &[a1, a2],
        Duration::from_millis(15),
        vec![
            (Duration::from_millis(10), refused()),
            (Duration::from_millis(3), Ok(())),
        ],
    );
    assert!(res.is_ok(), "fast peer within sub-10 ms remainder should connect: {res:?}");
    assert_eq!(seen[1], (a2, UreqDuration::from_millis(5)));
    assert_eq!(elapsed, Duration::from_millis(13));

    let (res, seen, elapsed) = run(
        &[a1, a2],
        Duration::from_millis(15),
        vec![
            (Duration::from_millis(10), refused()),
            (Duration::from_millis(20), Ok(())),
        ],
    );
    assert!(matches!(res, Err(ureq::Error::Timeout(ureq::Timeout::Global))), "{res:?}");
    assert_eq!(seen[1], (a2, UreqDuration::from_millis(5)));
    assert_eq!(elapsed, Duration::from_millis(15));
}

/// Protect later fallbacks when a socket returns after its share (#76).
#[test]
fn bounded_tcp_connector_overrun_shortfall_falls_on_the_next_address() {
    use std::collections::VecDeque;
    use ureq::unversioned::resolver::Resolver as UreqResolver;

    /// a1 takes `first` whatever its cap and times out. Later addresses connect
    /// if their `needs` fit in the socket budget (absent = stall).
    #[derive(Debug)]
    struct LateFirst {
        first: Duration,
        clock: Arc<std::sync::Mutex<UreqInstant>>,
        caps: Arc<std::sync::Mutex<Vec<Duration>>>,
        needs: std::sync::Mutex<VecDeque<Duration>>,
    }

    impl Connector<()> for LateFirst {
        type Out = ();

        fn connect(
            &self,
            details: &ConnectionDetails,
            _chained: Option<()>,
        ) -> std::result::Result<Option<Self::Out>, ureq::Error> {
            let UreqDuration::Exact(cap) = details.timeout.after else { panic!("inexact cap") };
            let mut caps = self.caps.lock().unwrap();
            assert_eq!(details.addrs.len(), 1);
            assert_eq!(details.addrs[0], SocketAddr::from(([127, 0, 0, 1], 10300 + caps.len() as u16)));
            caps.push(cap);
            let waits = if caps.len() == 1 {
                self.first
            } else {
                socket_budget(cap)
            };
            let needed = if caps.len() == 1 {
                Duration::MAX
            } else {
                self.needs.lock().unwrap().pop_front().unwrap_or(Duration::MAX)
            };
            let mut now = self.clock.lock().unwrap();
            if needed <= waits {
                *now = *now + UreqDuration::from(needed);
                return Ok(Some(()));
            }
            *now = *now + UreqDuration::from(waits);
            Err(ureq::Error::Timeout(ureq::Timeout::Connect))
        }
    }

    let run = |first: Duration, needs: Vec<Duration>| {
        let start = UreqInstant::now();
        let clock = Arc::new(std::sync::Mutex::new(start));
        let caps = Arc::new(std::sync::Mutex::new(Vec::new()));
        let connector = BoundedTcpConnector::new(LateFirst {
            first,
            clock: clock.clone(),
            caps: caps.clone(),
            needs: std::sync::Mutex::new(VecDeque::from(needs)),
        });
        let resolver = DefaultResolver::default();
        let mut resolved = resolver.empty();
        for i in 0..4u16 {
            resolved.push(SocketAddr::from(([127, 0, 0, 1], 10300 + i)));
        }
        let uri: Uri = "http://registry.example/v2/x/manifests/1".parse().unwrap();
        let config = ureq::Agent::config_builder().build();
        let current_time = {
            let clock = clock.clone();
            Arc::new(move || *clock.lock().unwrap())
        };
        let details = ConnectionDetails {
            uri: &uri,
            addrs: resolved,
            config: &config,
            request_level: false,
            resolver: &resolver,
            now: start,
            timeout: NextTimeout {
                after: Duration::from_secs(1).into(),
                reason: ureq::Timeout::Global,
                ..NextTimeout::default()
            },
            current_time,
            run_connector: Arc::new(|_| Err(ureq::Error::ConnectionFailed)),
            register_shutdown: Arc::new(|_| Ok(())),
        };
        let result = connector.connect(&details, None::<()>);
        let caps = caps.lock().unwrap().clone();
        let elapsed = match (*clock.lock().unwrap(), start) {
            (UreqInstant::Exact(end), UreqInstant::Exact(begin)) => end.saturating_duration_since(begin),
            _ => Duration::ZERO,
        };
        (result, caps, elapsed)
    };
    let ms = |caps: &[Duration]| caps.iter().map(|c| (c.as_secs_f64() * 1000.0).round() as u64).collect::<Vec<_>>();

    // Four addresses, 1 s. a1 comes back 216.7 ms late, so a2 absorbs the shortfall.
    // Leveling the two largest remaining shares gave a3 about 92 ms and lost this
    // connection. With its original share a3 can take 120 ms and still finish in time.
    let (res, caps, elapsed) = run(Duration::from_millis(750), vec![Duration::MAX, Duration::from_millis(120)]);
    assert!(matches!(res, Ok(Some(Either::B(())))), "{res:?}, caps {caps:?}");
    assert_eq!(ms(&caps), vec![533, 50, 133], "{caps:?}");
    assert_eq!(elapsed, Duration::from_millis(920));

    // The tradeoff is deliberate. A viable a2 needing 60 ms gets only 50 ms,
    // even when the later fallbacks turn out to stall.
    let (res, caps, elapsed) = run(Duration::from_millis(750), vec![Duration::from_millis(60)]);
    assert!(matches!(res, Err(ureq::Error::Timeout(ureq::Timeout::Global))), "{res:?}");
    assert_eq!(ms(&caps), vec![533, 50, 133, 67], "{caps:?}");
    assert_eq!(elapsed, Duration::from_secs(1));

    // A larger overrun reaches past the next address: a1 back at 900 ms leaves a2 the 10 ms
    // floor (90 ms reserved), and after a2 stalls a3 gets 90 - 66.7 = 23.3 ms.
    let (_, caps, _) = run(Duration::from_millis(900), vec![]);
    assert_eq!(ms(&caps[..3]), vec![533, 10, 23], "{caps:?}");
}

#[derive(Debug)]
struct ScriptedProxyState {
    writes: Vec<NextTimeout>,
    reads: Vec<NextTimeout>,
    chunks: std::collections::VecDeque<(Duration, Vec<u8>)>,
}

struct ScriptedProxyTransport {
    buffers: ureq::unversioned::transport::LazyBuffers,
    clock: Arc<std::sync::Mutex<UreqInstant>>,
    state: Arc<std::sync::Mutex<ScriptedProxyState>>,
}

impl std::fmt::Debug for ScriptedProxyTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScriptedProxyTransport").finish_non_exhaustive()
    }
}

impl Transport for ScriptedProxyTransport {
    fn buffers(&mut self) -> &mut dyn ureq::unversioned::transport::Buffers {
        &mut self.buffers
    }

    fn transmit_output(
        &mut self,
        _amount: usize,
        timeout: NextTimeout,
    ) -> std::result::Result<(), ureq::Error> {
        self.state.lock().unwrap().writes.push(timeout);
        if timeout.after.is_zero() {
            return Err(ureq::Error::Timeout(timeout.reason));
        }
        Ok(())
    }

    fn await_input(&mut self, timeout: NextTimeout) -> std::result::Result<bool, ureq::Error> {
        use ureq::unversioned::transport::Buffers as _;
        self.state.lock().unwrap().reads.push(timeout);
        if timeout.after.is_zero() {
            return Err(ureq::Error::Timeout(timeout.reason));
        }
        let Some((delay, bytes)) = self.state.lock().unwrap().chunks.pop_front() else {
            return Ok(false);
        };
        let mut now = self.clock.lock().unwrap();
        if let UreqDuration::Exact(cap) = timeout.after {
            if delay > cap {
                *now = *now + UreqDuration::from(cap);
                return Err(ureq::Error::Timeout(timeout.reason));
            }
        }
        *now = *now + UreqDuration::from(delay);
        drop(now);
        let dst = self.buffers.input_append_buf();
        dst[..bytes.len()].copy_from_slice(&bytes);
        self.buffers.input_appended(bytes.len());
        Ok(!bytes.is_empty())
    }

    fn is_open(&mut self) -> bool {
        true
    }
}

#[test]
fn bounded_connector_bounds_connect_proxy_writes_and_fragmented_replies_then_releases_limit() {
    use std::collections::VecDeque;
    use ureq::unversioned::resolver::Resolver as UreqResolver;

    #[derive(Debug)]
    struct FixedResolver(SocketAddr);

    impl UreqResolver for FixedResolver {
        fn resolve(
            &self,
            _uri: &Uri,
            _config: &ureq::config::Config,
            _timeout: NextTimeout,
        ) -> std::result::Result<ResolvedSocketAddrs, ureq::Error> {
            let mut resolved = self.empty();
            resolved.push(self.0);
            Ok(resolved)
        }
    }

    let proxy_addr: SocketAddr = "127.0.0.1:8080".parse().unwrap();

    let run_connect = |budget: Duration,
                       reason: ureq::Timeout,
                       proxy_connect_delay: Duration,
                       chunks: Vec<(Duration, Vec<u8>)>| {
        let start = UreqInstant::now();
        let clock = Arc::new(std::sync::Mutex::new(start));
        let state = Arc::new(std::sync::Mutex::new(ScriptedProxyState {
            writes: Vec::new(),
            reads: Vec::new(),
            chunks: VecDeque::from(chunks),
        }));
        let config = ureq::Agent::config_builder()
            .proxy(Some(ureq::Proxy::new(&format!("http://{proxy_addr}")).unwrap()))
            .build();
        // Resolve the proxy address synchronously so this controlled-clock test does not
        // depend on ureq's `DefaultResolver` thread scheduling or real `recv_timeout`.
        let resolver = FixedResolver(proxy_addr);
        let uri: Uri = "http://target.example/archive.tar.gz".parse().unwrap();
        let current_time = {
            let clock = clock.clone();
            Arc::new(move || *clock.lock().unwrap())
        };
        let run_connector = {
            let clock = clock.clone();
            let state = state.clone();
            Arc::new(move |proxy_details: &ConnectionDetails| {
                assert_eq!(proxy_details.addrs.len(), 1);
                assert_eq!(proxy_details.addrs[0], proxy_addr);
                let mut now = clock.lock().unwrap();
                *now = *now + UreqDuration::from(proxy_connect_delay);
                drop(now);
                Ok(Box::new(ScriptedProxyTransport {
                    buffers: ureq::unversioned::transport::LazyBuffers::new(1024, 1024),
                    clock: clock.clone(),
                    state: state.clone(),
                }) as Box<dyn Transport>)
            })
        };
        let details = ConnectionDetails {
            uri: &uri,
            addrs: resolver.empty(),
            config: &config,
            request_level: false,
            resolver: &resolver,
            now: start,
            timeout: NextTimeout {
                after: budget.into(),
                reason,
                ..NextTimeout::default()
            },
            current_time,
            run_connector,
            register_shutdown: Arc::new(|_| Ok(())),
        };
        let result = bounded_connector().connect(&details, None);
        let elapsed = match (*clock.lock().unwrap(), start) {
            (UreqInstant::Exact(end), UreqInstant::Exact(begin)) => {
                end.saturating_duration_since(begin)
            }
            _ => Duration::ZERO,
        };
        (result, state, clock, start, elapsed)
    };

    // 1. A fragmented CONNECT reply spaced at 120 ms intervals cannot exceed a 300 ms
    // connect budget even though each individual fragment is shorter than 300 ms.
    let fragments = vec![
        (Duration::from_millis(120), b"HTTP/1.1 200 OK\r\n".to_vec()),
        (Duration::from_millis(120), b"X-1: a\r\n".to_vec()),
        (Duration::from_millis(120), b"X-2: b\r\n".to_vec()),
        (Duration::from_millis(120), b"X-3: c\r\n".to_vec()),
        (Duration::from_millis(120), b"X-4: d\r\n".to_vec()),
        (Duration::from_millis(120), b"X-5: e\r\n\r\n".to_vec()),
    ];
    let (res, state, _, _, elapsed) = run_connect(
        Duration::from_millis(300),
        ureq::Timeout::Connect,
        Duration::ZERO,
        fragments.clone(),
    );
    assert!(
        matches!(res, Err(ureq::Error::Timeout(ureq::Timeout::Connect))),
        "fragmented CONNECT should time out at connect budget: {res:?}"
    );
    assert_eq!(elapsed, Duration::from_millis(300));
    let state = state.lock().unwrap();
    assert_eq!(state.reads.len(), 3, "only 3 reads fit in 300 ms: {:?}", state.reads);
    assert_eq!(*state.reads[0].after, Duration::from_millis(300));
    assert_eq!(*state.reads[1].after, Duration::from_millis(180));
    assert_eq!(*state.reads[2].after, Duration::from_millis(60));
    drop(state);

    // 1b. When the global deadline is the limiting budget, the same fragmented CONNECT reply
    // stops at the global deadline and reports Timeout::Global.
    let (res, state, _, _, elapsed) = run_connect(
        Duration::from_millis(300),
        ureq::Timeout::Global,
        Duration::ZERO,
        fragments,
    );
    assert!(
        matches!(res, Err(ureq::Error::Timeout(ureq::Timeout::Global))),
        "fragmented CONNECT should report global timeout when global is shorter: {res:?}"
    );
    assert_eq!(elapsed, Duration::from_millis(300));
    assert_eq!(state.lock().unwrap().reads.len(), 3);

    // 2. Time spent connecting to the proxy is deducted before writing CONNECT; once spent,
    // no CONNECT write is attempted.
    let (res, state, _, _, elapsed) = run_connect(
        Duration::from_millis(300),
        ureq::Timeout::Connect,
        Duration::from_millis(300),
        vec![(Duration::ZERO, b"HTTP/1.1 200 OK\r\n\r\n".to_vec())],
    );
    assert!(
        matches!(res, Err(ureq::Error::Timeout(ureq::Timeout::Connect))),
        "exhausted budget after proxy connect should stop before CONNECT write: {res:?}"
    );
    assert_eq!(elapsed, Duration::from_millis(300));
    assert!(
        state.lock().unwrap().writes.is_empty(),
        "CONNECT write ran after connect budget expired"
    );

    // The last read can complete a valid tunnel just as the shared deadline expires.
    // There will be no further CONNECT read on which to discover that it is too late.
    for reason in [ureq::Timeout::Connect, ureq::Timeout::Global] {
        let (res, state, _, _, elapsed) = run_connect(
            Duration::from_millis(300),
            reason,
            Duration::from_millis(100),
            vec![(Duration::from_millis(200), b"HTTP/1.1 200 OK\r\n\r\n".to_vec())],
        );
        assert_eq!(elapsed, Duration::from_millis(300));
        assert_eq!(state.lock().unwrap().reads.len(), 1);
        assert!(matches!(res, Err(ureq::Error::Timeout(actual)) if actual == reason), "{res:?}");
    }

    // 3. After CONNECT succeeds within budget, the connect deadline is released so later
    // HTTP request/body I/O uses ureq's request/global timeout instead of the connect limit.
    let (res, state, clock, start, elapsed) = run_connect(
        Duration::from_millis(300),
        ureq::Timeout::Connect,
        Duration::from_millis(100),
        vec![
            (Duration::from_millis(50), b"HTTP/1.1 200 OK\r\n\r\n".to_vec()),
            (Duration::from_millis(10), b"HTTP/1.1 200 OK\r\n\r\n".to_vec()),
        ],
    );
    let mut transport = res.expect("CONNECT should succeed").expect("tunnel transport");
    assert_eq!(elapsed, Duration::from_millis(150));
    {
        let st = state.lock().unwrap();
        assert!(!st.writes.is_empty());
        for write_timeout in &st.writes {
            assert!(
                *write_timeout.after <= Duration::from_millis(200),
                "CONNECT write did not deduct proxy connect delay: {write_timeout:?}"
            );
        }
        assert_eq!(*st.reads[0].after, Duration::from_millis(200));
    }
    // Advance well past the original 300 ms connect deadline; subsequent request I/O must
    // pass ureq's global timeout through untouched.
    *clock.lock().unwrap() = start + UreqDuration::from(Duration::from_secs(1));
    let global_timeout = NextTimeout {
        after: Duration::from_secs(10).into(),
        reason: ureq::Timeout::Global,
        ..NextTimeout::default()
    };
    transport.transmit_output(0, global_timeout).unwrap();
    assert!(transport.await_input(global_timeout).unwrap());
    let st = state.lock().unwrap();
    assert_eq!(*st.writes.last().unwrap(), global_timeout);
    assert_eq!(*st.reads.last().unwrap(), global_timeout);
}
