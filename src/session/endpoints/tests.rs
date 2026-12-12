use super::*;

#[test]
fn addresses_select_a_local_port_by_number() {
    for value in [
        "2412", "02412", "localhost:02412", "http://[::1]:2412/", "host=127.0.0.1 port=2412",
        "smtp://127.1:02412", "smtp://LOCALHOST.:2412", "smtp://[::ffff:127.0.0.1]:2412",
        "tcp(127.0.0.1:2412)/db", "u:p@tcp(localhost:2412)/db?option=x", "jdbc:postgresql://localhost:2412/db",
    ] {
        assert_eq!(local_ports(value), [2412], "{value}");
    }
    for value in [
        "24123", "http://h:2412/", "12412", "port=24120", "host=remote.test port=2412", "http://localhost:24123/?port=2412",
        "smtp://127.0.0.1:2412@relay.example:2412", "smtp://127.0.0.2:2412", "smtp://localhost.example:2412", "",
    ] {
        assert!(!local_ports(value).contains(&2412), "{value}");
    }
}

const PG: Option<&str> = Some("postgres");

/// A poisoned URL must name only the invalid host to WHATWG parsers too.
fn assert_url_host(value: &str) {
    let url = url::Url::parse(value).unwrap();
    assert_eq!(url.host_str(), Some(UNVERIFIED_HOST), "{value}");
    assert!(url.fragment().is_none(), "{value}");
    assert!(
        !url.query_pairs()
            .any(|(k, _)| LIBPQ_HOST_KEYS.contains(&k.as_ref())),
        "{value}"
    );
}

#[test]
fn poison_replaces_every_url_host_and_keeps_the_rest() {
    for (preset, input, expected) in [
        (
            PG,
            "postgresql://postgres@127.0.0.1:41234/postgres",
            "postgresql://postgres@unverified.stack.invalid:41234/postgres",
        ),
        (
            PG,
            "postgresql://user@[::1]:5432/db",
            "postgresql://user@unverified.stack.invalid:5432/db",
        ),
        (
            PG,
            "postgresql://user@db.internal:5432/db",
            "postgresql://user@unverified.stack.invalid:5432/db",
        ),
        (
            // Credentials and paths that merely contain a host name are left alone.
            PG,
            "postgres://localhost:p%40ss-127.0.0.1@localhost:5432/localhost?sslmode=disable",
            "postgres://localhost:p%40ss-127.0.0.1@unverified.stack.invalid:5432/localhost?sslmode=disable",
        ),
        (
            Some("redis"),
            "redis://localhost:6379",
            "redis://unverified.stack.invalid:6379",
        ),
        (
            Some("redis"),
            "redis://:secret@[::1]:6379/0",
            "redis://:secret@unverified.stack.invalid:6379/0",
        ),
        (
            Some("redis"),
            "rediss://cache.example.internal:6380",
            "rediss://unverified.stack.invalid:6380",
        ),
        (
            // libpq lets query parameters override the authority; they are dropped.
            PG,
            "postgresql://u@127.0.0.1/db?host=10.0.0.5&sslmode=disable",
            "postgresql://u@unverified.stack.invalid/db?sslmode=disable",
        ),
        (
            PG,
            "postgresql:///db?host=/var/run/postgresql",
            "postgresql://unverified.stack.invalid/db",
        ),
        (
            PG,
            "postgresql://u@h/db?ho%73t=127.0.0.1&service=prod&application_name=a%20b",
            "postgresql://u@unverified.stack.invalid/db?application_name=a%20b",
        ),
        (
            // libpq has no fragments: the database is `db#x` and `host` is a parameter.
            PG,
            "postgresql://u@localhost/db#x?host=127.0.0.1",
            "postgresql://u@unverified.stack.invalid/db%23x",
        ),
        (
            PG,
            "postgresql://u@localhost/db#x?hostaddr=127.0.0.1",
            "postgresql://u@unverified.stack.invalid/db%23x",
        ),
        (
            // libpq's user ends at the first `@`; a URL parser's at the last before `/?#`.
            PG,
            "postgresql://localhost#@127.0.0.1/db",
            "postgresql://localhost%23@unverified.stack.invalid/db",
        ),
        (
            PG,
            "postgresql://a@b@localhost:5432/db",
            "postgresql://a@unverified.stack.invalid:5432/db",
        ),
        (
            PG,
            "postgresql://h1:5432,[::1]:5433/db",
            "postgresql://unverified.stack.invalid:5432/db",
        ),
        (
            PG,
            "postgresql://u@[::1:5432/db",
            "postgresql://u@unverified.stack.invalid",
        ),
        (
            // Other URL schemes have fragments; they are dropped so no parser reads a query.
            PG,
            "postgresql+asyncpg://u@localhost/db#x?host=127.0.0.1",
            "postgresql+asyncpg://u@unverified.stack.invalid/db",
        ),
        (
            // No host: the path may be a socket.
            Some("redis"),
            "unix:///tmp/redis.sock",
            "unix://unverified.stack.invalid",
        ),
        (
            PG,
            "jdbc:postgresql://localhost:5432/db",
            "jdbc:postgresql://unverified.stack.invalid",
        ),
    ] {
        assert_eq!(
            poison(preset, "DATABASE_URL", input).as_deref(),
            Some(expected),
            "{input}"
        );
        if !expected.starts_with("jdbc:") {
            assert_url_host(expected);
        }
    }
}

#[test]
fn poison_fails_closed_for_hosts_and_malformed_endpoints() {
    for host in ["127.0.0.1", "localhost", "::1", "db.internal", "/tmp", ""] {
        for var in ["PGHOST", "PGHOSTADDR", "PGSERVICE", "CACHE_HOST"] {
            assert_eq!(poison(PG, var, host).as_deref(), Some(UNVERIFIED_HOST));
        }
    }
    for (preset, var, input, expected) in [
        // Malformed or empty endpoints keep a value that names the invalid host: removal,
        // or a bare word that libpq reads as a database name, would reach the default host.
        (
            PG,
            "DATABASE_URL",
            "",
            "postgresql://unverified.stack.invalid",
        ),
        (
            PG,
            "DATABASE_URL",
            "41234",
            "postgresql://unverified.stack.invalid",
        ),
        (
            PG,
            "DATABASE_URL",
            "localhost:5432",
            "postgresql://unverified.stack.invalid:5432",
        ),
        (
            PG,
            "DATABASE_URL",
            "dbname='unterminated",
            "postgresql://unverified.stack.invalid",
        ),
        (
            Some("redis"),
            "REDIS_URL",
            "",
            "redis://unverified.stack.invalid",
        ),
        (
            PG,
            "DATABASE_URL",
            "host=::1 port=5432 dbname=app",
            "host=unverified.stack.invalid port=5432 dbname=app",
        ),
        (
            PG,
            "DATABASE_URL",
            "port=5432 dbname=app",
            "host=unverified.stack.invalid port=5432 dbname=app",
        ),
        (
            // libpq allows spaces around `=` and quoted values.
            PG,
            "DATABASE_URL",
            "host = localhost dbname = app",
            "host=unverified.stack.invalid dbname=app",
        ),
        (
            PG,
            "DATABASE_URL",
            "host=localhost password='has space\\' q' dbname=app",
            "host=unverified.stack.invalid password='has space\\' q' dbname=app",
        ),
        (
            PG,
            "DATABASE_URL",
            "hostaddr=127.0.0.1\tservice=prod dbname=''",
            "host=unverified.stack.invalid dbname=''",
        ),
        (None, "APP_DB", "tcp(127.0.0.1:41234)/db", UNVERIFIED_HOST),
    ] {
        assert_eq!(
            poison(preset, var, input).as_deref(),
            Some(expected),
            "{input}"
        );
    }
    for authority in ["127.0.0.1:41234", "[::1]:41234", "db.internal:41234"] {
        assert_eq!(
            poison(PG, "APP_DB", authority).as_deref(),
            Some("unverified.stack.invalid:41234")
        );
    }
}

#[test]
fn libpq_keywords_follow_libpq_quoting() {
    assert_eq!(
        libpq_keywords(" a=1  b = 'x y' c=\\'d e='' f=g\\").unwrap(),
        [("a", "1"), ("b", "x y"), ("c", "'d"), ("e", ""), ("f", "g")]
            .map(|(k, v)| (k.to_string(), v.to_string()))
    );
    for rejected in ["a", "a=1 b", "a='open", "a='open\\'"] {
        assert!(libpq_keywords(rejected).is_none(), "{rejected}");
    }
    for value in ["", "x", "a b", "it's", "back\\slash", "tab\tbed"] {
        let quoted = format!("k={}", libpq_quote(value));
        assert_eq!(libpq_keywords(&quoted).unwrap()[0].1, value, "{quoted}");
    }
}

#[test]
fn poison_removes_bindings_that_name_no_host() {
    for (var, value) in [
        ("PGPORT", "41234"),
        ("PGUSER", "postgres"),
        ("PGDATABASE", "app"),
        ("PGPASSWORD", "secret"),
        ("POSTGRES_PORT", "41234"),
        ("ANYTHING", "41234"),
    ] {
        assert_eq!(poison(PG, var, value), None, "{var}");
    }
}

#[test]
fn endpoints_list_a_verified_services_own_addresses_as_commands_get_them() {
    let preset = |p: &str| Service { preset: Some(p.into()), ..Service::default() };
    // The provider's environment, as compile renders it, beside unrelated variables.
    let mut env: IndexMap<String, String> = IndexMap::new();
    let ports = IndexMap::from([
        ("crdb.http".into(), 41012), ("nats.monitor".into(), 41013),
        ("authz.http".into(), 41014), ("authz.metrics".into(), 41024),
    ]);
    for (name, svc, port) in [
        ("postgres", Some("postgres"), 41000),
        ("cache", Some("redis"), 41001),
        ("crdb", Some("cockroachdb"), 41002),
        ("nats", Some("nats"), 41003),
        ("authz", Some("spicedb"), 41004),
        ("api-gw", None, 41005),
    ] {
        env.extend(service_urls(name, svc, port, &ports));
    }
    env.insert("PATH".into(), "/usr/bin".into());
    env.insert("API_TOKEN".into(), "hunter2-hunter2".into());
    env.insert("PGPASSWORD".into(), "sekret".into());
    let pairs = |m: BTreeMap<String, String>| m.into_iter().collect::<Vec<_>>();
    let owned = |pairs: &[(&str, &str)]| pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<Vec<_>>();

    assert_eq!(
        pairs(verified("postgres", &preset("postgres"), 41000, &ports, &env)),
        owned(&[
            ("DATABASE_URL", "postgresql://postgres@127.0.0.1:41000/postgres"),
            ("PGDATABASE", "postgres"),
            ("PGHOST", "127.0.0.1"),
            ("PGPORT", "41000"),
            ("PGUSER", "postgres"),
        ])
    );
    assert_eq!(pairs(verified("cache", &preset("redis"), 41001, &ports, &env)), owned(&[("REDIS_URL", "redis://127.0.0.1:41001")]));
    let crdb = verified("crdb", &preset("cockroachdb"), 41002, &ports, &env);
    assert_eq!(crdb["COCKROACH_URL"], "postgresql://root@127.0.0.1:41002/defaultdb?sslmode=disable");
    assert_eq!(crdb["CRDB_HTTP_PORT"], "41012");
    let nats = verified("nats", &preset("nats"), 41003, &ports, &env);
    assert_eq!((nats["NATS_URL"].as_str(), nats["NATS_MONITOR_PORT"].as_str()), ("nats://127.0.0.1:41003", "41013"));
    // SpiceDB's preshared key is a credential, not an address: never listed.
    let spicedb = verified("authz", &preset("spicedb"), 41004, &ports, &env);
    assert_eq!(spicedb.keys().collect::<Vec<_>>(), ["SPICEDB_ENDPOINT", "SPICEDB_HTTP_PORT", "SPICEDB_METRICS_PORT"]);
    assert!(!spicedb.values().any(|v| v.contains("-dev-key")), "{spicedb:?}");
    let custom = Service { run: Some("serve".into()), ..Service::default() };
    assert_eq!(
        pairs(verified("api-gw", &custom, 41005, &ports, &env)),
        owned(&[("API_GW_PORT", "41005"), ("API_GW_URL", "http://127.0.0.1:41005")])
    );

    // What commands get wins: a project's [env] value, with any password in it masked. A
    // variable commands do not get is not listed.
    env.insert("DATABASE_URL".into(), "postgresql://app:s3cret@127.0.0.1:41000/app?sslmode=disable".into());
    env.shift_remove("PGUSER");
    let pg = verified("postgres", &preset("postgres"), 41000, &ports, &env);
    assert_eq!(pg["DATABASE_URL"], "postgresql://app:***@127.0.0.1:41000/app?sslmode=disable");
    assert!(!pg.contains_key("PGUSER") && !pg.contains_key("PGPASSWORD"), "{pg:?}");
    assert!(!pg.values().any(|v| v.contains("s3cret") || v.contains("sekret")), "{pg:?}");
}

#[test]
fn reports_redact_credentials_and_omit_malformed_addresses() {
    for (key, value, masked) in [
        ("DATABASE_URL", "postgresql://u:p@h:5432/db", Some("postgresql://u:***@h:5432/db")),
        ("REDIS_URL", "redis://:pw@127.0.0.1:6379", Some("redis://:***@127.0.0.1:6379")),
        ("DATABASE_URL", "postgresql://u:p:q@h/db", Some("postgresql://u:***@h/db")),
        ("DATABASE_URL", "postgresql://u@h/db", Some("postgresql://u@h/db")),
        ("DATABASE_URL", "postgresql://u@h:5432/db?password=s3cr3t&sslmode=disable", Some("postgresql://u@h:5432/db?password=***&sslmode=disable")),
        ("DATABASE_URL", "host=127.0.0.1 port=5432 password='my secret' dbname=app", Some("host=127.0.0.1 port=5432 password=*** dbname=app")),
        ("NATS_URL", "nats://secret-token@127.0.0.1:4222", Some("nats://***@127.0.0.1:4222")),
        ("API_URL", "http://127.0.0.1:8080/a:b@c", Some("http://127.0.0.1:8080/a:b@c")),
        ("SPICEDB_ENDPOINT", "127.0.0.1:50051", Some("127.0.0.1:50051")),
        ("API_PORT", "41000", Some("41000")),
        ("API_URL", "http://127.0.0.1:8080/#token=secret", Some("http://127.0.0.1:8080")),
        ("PGPORT", "postgresql://127.0.0.1:5432/db", None),
        ("DATABASE_URL", "postgresql://[::bad", None),
        ("DATABASE_URL", "host=127.0.0.1 password='unterminated", None),
        ("DATABASE_URL", "jdbc:postgresql://user:private@localhost:2412/db", None),
        ("DATABASE_URL", "user:private@tcp(localhost:2412)/db?option=x", None),
    ] {
        assert_eq!(sanitize_endpoint(key, value).as_deref(), masked, "{key}={value}");
    }
}

#[test]
fn binding_vars_cover_preset_and_port_references() {
    let map = |pairs: &[(&str, &str)]| -> IndexMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    };
    let env = map(&[
        (
            "DATABASE_URL",
            "postgresql://postgres@127.0.0.1:41234/postgres",
        ),
        ("PGPORT", "41234"),
        ("PGHOSTADDR", "127.0.0.1"),
        ("APP_DB", "host=127.0.0.1:41234"),
        ("REDIS_URL", "redis://127.0.0.1:45555"),
        ("PATH", "/usr/bin"),
    ]);
    // Inherited by commands even though the provider does not set them.
    let inherited = map(&[
        ("PGSERVICE", "prod"),
        ("POSTGRES_HOST", "db.internal"),
        ("HOME", "/home/u"),
    ]);
    let mut service = Service {
        preset: Some("postgres".into()),
        version: None,
        run: None,
        ready_cmd: None,
        ready_port: None,
        port: None,
        identity: None,
        watch: Vec::new(),
        depends_on: Vec::new(),
        secrets: Vec::new(),
        setup: None,
        init: None,
    };
    let mut bindings = Bindings::default();
    bindings.add("postgres", Some(Preset::Postgres), Some(41234), &Default::default());
    let vars = bindings.withheld("postgres", &service, &env, &inherited);
    for v in [
        "DATABASE_URL",
        "PGPORT",
        "PGHOST",
        "PGHOSTADDR",
        "PGSERVICE",
        "POSTGRES_HOST",
        "APP_DB",
    ] {
        assert!(vars.contains(&v.to_string()), "{v} not withheld: {vars:?}");
    }
    for v in ["REDIS_URL", "PATH", "HOME", "PGUSER"] {
        assert!(!vars.contains(&v.to_string()), "{v} withheld: {vars:?}");
    }

    service.preset = Some("redis".into());
    let vars = bindings.withheld("cache", &service, &env, &map(&[("CACHE_URL", "x")]));
    assert_eq!(vars, ["REDIS_URL", "CACHE_URL"]);

    // Both spellings of a name whose upper case differs from the renderer's.
    service.preset = None;
    let set = map(&[("STRASSE_HOST", "127.0.0.1"), ("STRA_E_HOST", "127.0.0.1")]);
    let vars = bindings.withheld("straße", &service, &set, &IndexMap::new());
    assert_eq!(vars, ["STRA_E_HOST", "STRASSE_HOST"]);
}

#[test]
fn failover_lists_and_libpq_overrides_withhold_only_their_effective_local_targets() {
    let mut owners = Bindings::default();
    let db = Service::default();
    owners.add("first", None, Some(2412), &IndexMap::new());
    owners.add("second", None, Some(24123), &IndexMap::new());
    let aliases = IndexMap::from([
        ("BOTH".into(), "postgresql://app@127.0.0.1:02412,localhost:24123/db".into()),
        ("FAILOVER".into(), "postgresql://other.example:2412,[::1]:24123/db".into()),
        ("OVERRIDE".into(), "postgresql://remote.example/db?ho%73t=127.0.0.1&port=2412".into()),
        ("KEYWORDS".into(), "host=localhost,remote.example port=2412,24123".into()),
        ("SHARED".into(), "host=other.example,127.0.0.1 port=24123".into()),
        ("REMOTE".into(), "postgresql://localhost:2412/db?hostaddr=192.0.2.1".into()),
        ("QUERY".into(), "postgresql://localhost:24123/db?port=2412".into()),
    ]);
    let vars = |name| owners.withheld(name, &db, &aliases, &IndexMap::new());
    assert_eq!(vars("first"), ["BOTH", "OVERRIDE", "KEYWORDS", "QUERY"]);
    assert_eq!(vars("second"), ["BOTH", "FAILOVER", "SHARED"]);
}

#[test]
fn a_substring_or_an_unrelated_companion_cannot_claim_another_services_address() {
    let service = Service { preset: Some("postgres".into()), ..Service::default() };
    let mut env = IndexMap::from([
        ("PGHOST".into(), "127.0.0.1".into()),
        ("PGUSER".into(), "postgres".into()),
        ("PGDATABASE".into(), "postgres".into()),
        ("PGPORT".into(), "41001".into()),
    ]);
    for url in [
        "postgresql://app@127.0.0.1:41001/db",
        "postgresql://app@127.0.0.1:5432/db?label=port=4100",
        "postgresql://app@127.0.0.1:4100/db?port=41001",
        "postgresql://localhost#@127.0.0.1:4100/db",
        "postgresql://remote.example,127.0.0.1:4100/db",
        "host=127.0.0.1 port=41001 dbname=app",
        "host=127.0.0.1 port=4100 port=41001",
    ] {
        env.insert("DATABASE_URL".into(), url.into());
        let reported = verified("db", &service, 4100, &IndexMap::new(), &env);
        assert!(reported.is_empty(), "{url} gave {reported:?}");
    }
    env.insert("DATABASE_URL".into(), "host=127.0.0.1 port=4100 user=app password=hidden".into());
    let reported = verified("db", &service, 4100, &IndexMap::new(), &env);
    assert_eq!(reported["DATABASE_URL"], "host=127.0.0.1 port=4100 user=app password=***");
    assert!(!reported.contains_key("PGPORT"));
    env.insert("PGPORT".into(), "4100".into());
    env.insert("PGHOST".into(), "remote.example".into());
    assert_eq!(verified("db", &service, 4100, &IndexMap::new(), &env), reported);
}

#[test]
fn services_of_one_preset_report_only_their_own_reserved_ports() {
    let service = Service { preset: Some("nats".into()), ..Service::default() };
    let ports = IndexMap::from([("bus.monitor".into(), 42000), ("queue.monitor".into(), 42001)]);
    let mut env: IndexMap<_, _> = service_urls("bus", Some("nats"), 41000, &ports).into_iter().collect();
    env.extend(service_urls("queue", Some("nats"), 41001, &ports));
    let reported = verified("bus", &service, 41000, &ports, &env);
    assert!(reported.is_empty(), "{reported:?}");
    let queue = verified("queue", &service, 41001, &ports, &env);
    assert_eq!(queue.get("NATS_MONITORING_URL").map(String::as_str), Some("http://127.0.0.1:42001"));
    env.insert("NATS_MONITOR_PORT".into(), "42000".into());
    let queue = verified("queue", &service, 41001, &ports, &env);
    assert!(!queue.contains_key("NATS_MONITOR_PORT"));
}

#[test]
fn mailpit_owns_each_address_even_with_overlapping_names_and_decimal_ports() {
    let mail = Service { preset: Some("mailpit".into()), ..Service::default() };
    let custom = Service { run: Some("serve".into()), ..Service::default() };
    let reservations = IndexMap::from([("first.http".into(), 8123), ("second.http".into(), 18123)]);
    let mut owners = Bindings::default();
    owners.add("first", Some(Preset::Mailpit), Some(2525), &reservations);
    owners.add("second", Some(Preset::Mailpit), Some(25250), &reservations);
    owners.add("mailpit", None, Some(3000), &reservations);
    let mut env: IndexMap<_, _> = service_urls("mailpit", None, 3000, &reservations).into_iter().collect();
    env.extend(service_urls("second", Some("mailpit"), 25250, &reservations));
    let withheld = |name, service, env: &IndexMap<String, String>| owners.withheld(name, service, env, &IndexMap::new());
    assert!(withheld("first", &mail, &env).is_empty());
    assert_eq!(withheld("mailpit", &custom, &env), ["MAILPIT_PORT"]);
    assert_eq!(withheld("second", &mail, &env).len(), 5);
    assert!(verified("first", &mail, 2525, &reservations, &env).is_empty());
    assert_eq!(verified("second", &mail, 25250, &reservations, &env).len(), 5);

    // A URL can select one SMTP server while HOST and PORT select another.
    env.insert("SMTP_URL".into(), "smtp://user:private@127.0.0.1:02525".into());
    env.insert("ALT_RELAY".into(), "smtp://localhost:02525".into());
    env.insert("REMOTE".into(), "smtp://remote.example:2525".into());
    env.insert("REDIRECT".into(), "http://localhost:9999/2525?port=2525".into());
    assert_eq!(withheld("first", &mail, &env), ["SMTP_URL", "ALT_RELAY"]);
    assert_eq!(verified("first", &mail, 2525, &reservations, &env), BTreeMap::from([
        ("SMTP_URL".into(), "smtp://user:***@127.0.0.1:2525".into()),
    ]));
    assert_eq!(withheld("second", &mail, &env), ["SMTP_HOST", "SMTP_PORT", "MAILPIT_URL", "MAILPIT_HTTP_PORT"]);
    env.insert("SMTP_HOST".into(), "relay.example".into());
    assert_eq!(withheld("second", &mail, &env), ["MAILPIT_URL", "MAILPIT_HTTP_PORT"]);
    let reported = verified("second", &mail, 25250, &reservations, &env);
    assert!(!reported.contains_key("SMTP_HOST") && !reported.contains_key("SMTP_PORT"), "{reported:?}");
}

#[test]
fn explicit_relay_and_ui_settings_do_not_belong_to_a_preset_named_mailpit() {
    let mail = Service { preset: Some("mailpit".into()), ..Service::default() };
    let reservations = IndexMap::from([("mailpit.http".into(), 21000)]);
    let mut owners = Bindings::default();
    owners.add("mailpit", Some(Preset::Mailpit), Some(2525), &reservations);
    let mut env: IndexMap<_, _> = service_urls("mailpit", Some("mailpit"), 2525, &reservations).into_iter().collect();
    let withheld = |env: &IndexMap<String, String>| owners.withheld("mailpit", &mail, env, &IndexMap::new());
    let reported = |env: &IndexMap<String, String>| verified("mailpit", &mail, 2525, &reservations, env);
    env.insert("MAILPIT_URL".into(), "https://ui.example:21000".into());
    env.insert("SMTP_PORT".into(), "25250".into());
    assert_eq!(withheld(&env), ["SMTP_URL", "MAILPIT_HTTP_PORT"]);
    assert_eq!(reported(&env).keys().collect::<Vec<_>>(), ["MAILPIT_HTTP_PORT", "SMTP_URL"]);
    env.insert("SMTP_HOST".into(), "relay.example".into());
    env.insert("SMTP_PORT".into(), "2525".into());
    assert_eq!(withheld(&env), ["SMTP_URL", "MAILPIT_HTTP_PORT"]);
    assert_eq!(reported(&env).keys().collect::<Vec<_>>(), ["MAILPIT_HTTP_PORT", "SMTP_URL"]);
    env.insert("SMTP_URL".into(), "smtp://relay.example:2525".into());
    env.insert("MAILPIT_HTTP_PORT".into(), "29999".into());
    assert!(reported(&env).is_empty());
    assert!(withheld(&env).is_empty());
}
