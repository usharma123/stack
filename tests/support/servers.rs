//! Stand-ins for the preset servers Stack's supervisor runs (`postgres`, `initdb`,
//! `redis-server`) and the clients Stack verifies them with (`psql`, `redis-cli`), for tests
//! that put them first on PATH. Each server listens on its port until stopped and records its
//! data directory in `$REVIEW_FIXTURE/<server>-<port>` while it runs; each server, asked over
//! the wire, and each client answer with that directory, as a real server reports the
//! `-D`/`--dir` it was started with.
#![allow(dead_code)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

/// A server listening on `port` until SIGINT or SIGTERM, recording `dir` while it runs. It
/// answers the identity question Stack asks over the wire as a real server would: a Postgres
/// startup without authentication and `select current_setting('data_directory')` (or `show
/// server_encoding`), or Redis `CONFIG GET dir`. Anything else gets an error, or the connection
/// is closed.
const LISTENER: &str = r#"import os, signal, socket, struct, subprocess, sys, threading
kind, port, data = sys.argv[1], int(sys.argv[2]), sys.argv[3]
record = os.path.join(os.environ["REVIEW_FIXTURE"], "%s-%d" % (kind, port))
def stop(*_):
    if os.path.exists(os.path.join(os.environ["REVIEW_FIXTURE"], "ignore-signals")):
        return
    try: os.remove(record)
    except FileNotFoundError: pass
    os._exit(0)
signal.signal(signal.SIGINT, stop)
signal.signal(signal.SIGTERM, stop)
def exact(c, n):
    b = b""
    while len(b) < n:
        chunk = c.recv(n - len(b))
        if not chunk: raise EOFError
        b += chunk
    return b
def msg(kind, body): return kind + struct.pack("!I", len(body) + 4) + body
def postgres(c):
    n = struct.unpack("!I", exact(c, 4))[0]; exact(c, n - 4)
    c.sendall(msg(b"R", struct.pack("!I", 0)) + msg(b"S", b"server_encoding\0UTF8\0") + msg(b"Z", b"I"))
    while True:
        k = exact(c, 1); n = struct.unpack("!I", exact(c, 4))[0]; body = exact(c, n - 4)
        if k == b"X": return
        if k != b"Q": return
        value = b"UTF8" if b"server_encoding" in body else data.encode()
        c.sendall(msg(b"T", struct.pack("!H", 1) + b"v\0" + struct.pack("!IHIhih", 0, 0, 25, -1, -1, 0))
                  + msg(b"D", struct.pack("!HI", 1, len(value)) + value) + msg(b"C", b"SELECT 1\0") + msg(b"Z", b"I"))
def line(c):
    b = b""
    while not b.endswith(b"\r\n"): b += exact(c, 1)
    return b[:-2]
def redis(c):
    while True:
        n = int(line(c)[1:]); args = []
        for _ in range(n):
            size = int(line(c)[1:]); args.append(exact(c, size + 2)[:-2])
        if [a.upper() for a in args[:2]] == [b"CONFIG", b"GET"] and args[2:] == [b"dir"]:
            c.sendall(b"*2\r\n$3\r\ndir\r\n$%d\r\n%s\r\n" % (len(data.encode()), data.encode()))
        elif args[:1] and args[0].upper() == b"PING":
            c.sendall(b"+PONG\r\n")
        else:
            c.sendall(b"-ERR unknown command\r\n")
def serve(c):
    c.settimeout(10)
    try: (postgres if kind == "postgres" else redis)(c)
    except Exception: pass
    finally: c.close()
s = socket.socket(); s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
try: s.bind(("127.0.0.1", port))
except OSError:
    ask = ["lsof", "-nP", "-iTCP:%d" % port] if sys.platform == "darwin" else ["ss", "-tanp", "sport = :%d" % port]
    subprocess.run(ask, stdout=2, env={"PATH": "/usr/sbin:/usr/bin:/sbin:/bin"})
    raise
s.listen()
open(record, "w").write(data)
while True:
    c, _ = s.accept()
    threading.Thread(target=serve, args=(c,), daemon=True).start()
"#;

fn script(bin: &Path, name: &str, body: &str) {
    let path = bin.join(name);
    fs::write(&path, body).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// Write the stand-ins into `bin`. `postgres` reports `FAKE_PG_VERSION` (default 17.11) and
/// `redis-server` `FAKE_REDIS_VERSION` (default 8.2.1). Asked for its version while
/// `$REVIEW_FIXTURE/hold-postgres` (or `hold-redis`) exists, each makes `holding-postgres` (or
/// `holding-redis`) there and answers once the first is gone.
pub fn install(bin: &Path) {
    fs::write(bin.join("listener.py"), LISTENER).unwrap();
    script(bin, "initdb", "#!/bin/sh\n# initdb -D <dir> -U postgres --auth=trust\necho \"LC_ALL=$LC_ALL ${FAKE_PG_VERSION:-17.11} $*\" >>\"$REVIEW_FIXTURE/initdb.log\"\nmkdir -p \"$2\" && chmod 700 \"$2\" && echo 17 >\"$2/PG_VERSION\"\n");
    script(
        bin,
        "postgres",
        r#"#!/bin/sh
held() {
  test -f "${REVIEW_FIXTURE:-/nonexistent}/hold-$1" || return 0
  : >"$REVIEW_FIXTURE/holding-$1"
  n=0; while test -f "$REVIEW_FIXTURE/hold-$1" && test $n -lt 1000; do sleep .03; n=$((n+1)); done
}
case "$1" in --version) held postgres; echo "postgres (PostgreSQL) ${FAKE_PG_VERSION:-17.11}"; exit 0 ;; esac
while test $# -gt 0; do case "$1" in -D) dir=$2; shift 2 ;; -p) port=$2; shift 2 ;; *) shift ;; esac; done
printf 'postgres "-D" "%s"\n' "$dir" >"$dir/postmaster.opts"
echo "${FAKE_PG_VERSION:-17.11}" >"$REVIEW_FIXTURE/postgres-$port.version"
exec "${REVIEW_PYTHON:-python3}" "$(dirname "$0")/listener.py" postgres "$port" "$dir"
"#,
    );
    script(
        bin,
        "redis-server",
        r#"#!/bin/sh
held() {
  test -f "${REVIEW_FIXTURE:-/nonexistent}/hold-$1" || return 0
  : >"$REVIEW_FIXTURE/holding-$1"
  n=0; while test -f "$REVIEW_FIXTURE/hold-$1" && test $n -lt 1000; do sleep .03; n=$((n+1)); done
}
case "$1" in --version) held redis; echo "Redis server v=${FAKE_REDIS_VERSION:-8.2.1} sha=00000000:0"; exit 0 ;; esac
while test $# -gt 0; do case "$1" in --dir) dir=$2; shift 2 ;; --port) port=$2; shift 2 ;; *) shift ;; esac; done
exec "${REVIEW_PYTHON:-python3}" "$(dirname "$0")/listener.py" redis "$port" "$dir"
"#,
    );
    script(
        bin,
        "psql",
        r#"#!/bin/sh
for a in "$@"; do case "$a" in *://*) url=$a ;; esac; done
port=${url##*:}; port=${port%%/*}
record="$REVIEW_FIXTURE/postgres-$port"
test -f "$record" || { echo "psql: error: connection to server on port $port failed: Connection refused" >&2; exit 2; }
case "$*" in *server_encoding*) echo UTF8 ;; *) cat "$record"; echo ;; esac
"#,
    );
    script(
        bin,
        "redis-cli",
        r#"#!/bin/sh
port=${2##*:}; port=${port%%/*}
record="$REVIEW_FIXTURE/redis-$port"
test -f "$record" || { echo "Could not connect to Redis at 127.0.0.1:$port: Connection refused" >&2; exit 1; }
echo dir; cat "$record"; echo
"#,
    );
}

/// A release of Postgres in a directory of its own (`<root>/releases/postgres/<version>/bin`), running the stand-ins of [`install`] (which must
/// be in `bin`) as that version. Returns its bin directory.
pub fn postgres_release(root: &Path, bin: &Path, version: &str) -> std::path::PathBuf {
    let dir = root.join("releases/postgres").join(version).join("bin");
    fs::create_dir_all(&dir).unwrap();
    for tool in ["postgres", "initdb"] {
        script(&dir, tool, &format!("#!/bin/sh\nFAKE_PG_VERSION={version} exec \"{}\" \"$@\"\n", bin.join(tool).display()));
    }
    dir
}

/// `nats-server`: its client port and its monitoring port, which answers `GET /healthz` (with
/// 503 while `$REVIEW_FIXTURE/nats-unhealthy` exists, recording that it did in
/// `$REVIEW_FIXTURE/nats-503-served`). Every status it answered is appended to
/// `$REVIEW_FIXTURE/nats-healthz`, and `$REVIEW_FIXTURE/nats-monitor-listening` is made once the
/// monitoring port listens. It says on stderr (its log) how far it got, and how long the reverse
/// lookup of 127.0.0.1 takes, which it does aside (also in `$REVIEW_FIXTURE/nats-getfqdn`).
pub fn install_nats(bin: &Path) {
    script(
        bin,
        "nats-server",
        r#"#!/bin/sh
case "$1" in --version) echo "nats-server: v2.10.1"; exit 0 ;; esac
while test $# -gt 0; do case "$1" in --port) port=$2; shift 2 ;; --http_port) monitor=$2; shift 2 ;; --store_dir) dir=$2; shift 2 ;; *) shift ;; esac; done
echo "fake nats: running ${REVIEW_PYTHON:-python3} with REVIEW_FIXTURE=${REVIEW_FIXTURE-unset}" >&2
exec "${REVIEW_PYTHON:-python3}" -c '
import http.server, os, signal, socket, socketserver, sys, threading, time
def say(what):
    sys.stderr.write("fake nats: %s\n" % what); sys.stderr.flush()
say("python started")
port, monitor = int(sys.argv[1]), int(sys.argv[2])
signal.signal(signal.SIGTERM, lambda *_: os._exit(0))
s = socket.socket(); s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1); s.bind(("127.0.0.1", port)); s.listen()
threading.Thread(target=lambda: [s.accept()[0].close() for _ in iter(int, 1)], daemon=True).start()
say("client port %d listens" % port)
fixture = os.environ.get("REVIEW_FIXTURE", "/nonexistent")
def note(name, text="", mode="w"):
    if os.path.isdir(fixture):
        with open(os.path.join(fixture, name), mode) as f: f.write(text)
class H(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        sick = os.path.exists(os.path.join(fixture, "nats-unhealthy"))
        code = 503 if sick else 200
        self.send_response(code); self.end_headers(); self.wfile.write(b"ok")
        note("nats-healthz", "%d\n" % code, "a")
        if sick: note("nats-503-served")
        global answered
        if code != answered: say("health check answered %d" % code); answered = code
    def log_message(self, *a): pass
answered = None
def lookup():
    started = time.time(); name = socket.getfqdn("127.0.0.1"); took = time.time() - started
    say("getfqdn(127.0.0.1) = %s took %.2fs" % (name, took)); note("nats-getfqdn", "%.2fs" % took)
class S(http.server.ThreadingHTTPServer):
    daemon_threads = True
    # Without the reverse lookup of its address HTTPServer makes before it listens, which a
    # runner with a slow resolver can spend seconds on, so the port answers once bound.
    def server_bind(self):
        socketserver.TCPServer.server_bind(self)
        self.server_name, self.server_port = "127.0.0.1", monitor
server = S(("127.0.0.1", monitor), H)
note("nats-monitor-listening")
say("monitoring port %d listens" % monitor)
# Only once the port listens, and never in its way: the lookup is timed for the log alone.
try: threading.Thread(target=lookup, daemon=True).start()
except Exception as e: say("getfqdn not timed: %s" % e)
server.serve_forever()
' "$port" "$monitor"
"#,
    );
}

/// `usharma123/stack-binaries`' PostgreSQL release `version` for `platform`, as it lays a
/// release out (one top-level directory, stripped; `bin/`, the `lib/` and `share/` files a
/// template is keyed by, licences), its programs the stand-ins of [`install`] reporting
/// `version` and run by `python`. For a native test that serves it as the `postgres` preset's
/// tool (`Tool::service(..).published(<release URL>, 1)` in `support/native.rs`).
pub fn postgres_archive(version: &str, platform: &str, python: &Path) -> Vec<u8> {
    postgres_archive_without(version, platform, python, &[])
}

/// [`postgres_archive`] without the files at `missing` (paths under the top directory).
pub fn postgres_archive_without(version: &str, platform: &str, python: &Path, missing: &[&str]) -> Vec<u8> {
    let bin = stand_ins(python);
    let read = |name: &str| fs::read_to_string(bin.path().join(name)).unwrap().replace("${FAKE_PG_VERSION:-17.11}", &format!("${{FAKE_PG_VERSION:-{version}}}"));
    let files = vec![
        ("bin/postgres", read("postgres"), 0o755),
        ("bin/initdb", read("initdb"), 0o755),
        ("bin/psql", read("psql"), 0o755),
        ("bin/listener.py", LISTENER.to_string(), 0o644),
        ("lib/plpgsql.so", "not a library\n".to_string(), 0o644),
        ("share/postgres.bki", "# bki\n".to_string(), 0o644),
        ("share/extension/plpgsql.control", "# plpgsql\n".to_string(), 0o644),
        ("share/licenses/postgresql/COPYRIGHT", "PostgreSQL licence\n".to_string(), 0o644),
        ("BUILD-INFO.txt", format!("postgresql {version}\n"), 0o644),
    ];
    let files: Vec<_> = files.into_iter().filter(|f| !missing.contains(&f.0)).collect();
    release(&format!("postgresql-{version}-{platform}"), &files, &[])
}

/// `usharma123/stack-binaries`' Valkey release `version` for `platform` (see
/// [`postgres_archive`]), with its `redis-*` links: `valkey-server` is the `redis-server`
/// stand-in of [`install`], reporting itself as Valkey `version`.
pub fn valkey_archive(version: &str, platform: &str, python: &Path) -> Vec<u8> {
    let bin = stand_ins(python);
    let read = |name: &str| fs::read_to_string(bin.path().join(name)).unwrap();
    let server = read("redis-server").replace("Redis server v=${FAKE_REDIS_VERSION:-8.2.1}", &format!("Valkey server v=${{FAKE_REDIS_VERSION:-{version}}}"));
    let files = vec![
        ("bin/valkey-server", server, 0o755),
        ("bin/valkey-cli", read("redis-cli"), 0o755),
        ("bin/listener.py", LISTENER.to_string(), 0o644),
        ("share/licenses/valkey/COPYING", "Valkey licence\n".to_string(), 0o644),
        ("BUILD-INFO.txt", format!("valkey {version}\n"), 0o644),
    ];
    release(&format!("valkey-{version}-{platform}"), &files, &[("bin/redis-server", "valkey-server"), ("bin/redis-cli", "valkey-cli")])
}

/// The stand-ins of [`install`] in a directory of their own, run by `python`.
fn stand_ins(python: &Path) -> tempfile::TempDir {
    let bin = tempfile::tempdir().unwrap();
    install(bin.path());
    for name in ["postgres", "redis-server"] {
        let path = bin.path().join(name);
        let script = fs::read_to_string(&path).unwrap().replace("\"${REVIEW_PYTHON:-python3}\"", &format!("'{}'", python.display()));
        fs::write(&path, script).unwrap();
    }
    bin
}

/// A `.tar.gz` of `files` (each `(path, contents, mode)`) and `links` (each `(path, target)`),
/// every path under `top/`, with its directories.
fn release(top: &str, files: &[(&str, String, u32)], links: &[(&str, &str)]) -> Vec<u8> {
    let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default()));
    let mut dirs = std::collections::BTreeSet::new();
    dirs.insert(format!("{top}/"));
    for path in files.iter().map(|f| f.0).chain(links.iter().map(|l| l.0)) {
        let mut at = Path::new(path).parent();
        while let Some(dir) = at.filter(|d| !d.as_os_str().is_empty()) {
            dirs.insert(format!("{top}/{}/", dir.display()));
            at = dir.parent();
        }
    }
    for dir in dirs {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Directory);
        header.set_mode(0o755);
        header.set_size(0);
        tar.append_data(&mut header, dir, std::io::empty()).unwrap();
    }
    for (path, contents, mode) in files {
        let mut header = tar::Header::new_gnu();
        header.set_mode(*mode);
        header.set_size(contents.len() as u64);
        tar.append_data(&mut header, format!("{top}/{path}"), contents.as_bytes()).unwrap();
    }
    for (path, target) in links {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_mode(0o777);
        header.set_size(0);
        tar.append_link(&mut header, format!("{top}/{path}"), target).unwrap();
    }
    tar.into_inner().unwrap().finish().unwrap()
}
