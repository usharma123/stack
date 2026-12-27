"""Lifecycle cases: up, status, restart, run, exec, logs, down, renew, fleets and crash recovery."""
from concurrent.futures import ThreadPoolExecutor
import contextlib
import hashlib
import json
import os
import signal
import socket
import subprocess
import time
import urllib.parse
import urllib.request

from cases.common import POISON, alive, compiled, kill, parent, status, up as started, written
from harness import LOCK, PG, REDIS, case, check, wait_until

PY = "/usr/bin/python3"
ECHO_PY = """import http.server, os, socketserver, urllib.parse
class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        for line in urllib.parse.unquote(self.path[1:]).splitlines():
            print(line, flush=True)
        self.send_response(200)
        self.end_headers()
        self.wfile.write(os.environ.get("REPLY", "").encode())
    def log_message(self, *args):
        pass
class Server(socketserver.ThreadingTCPServer):
    allow_reuse_address = True
print("boot", flush=True)
Server(("127.0.0.1", int(os.environ["PORT"])), Handler).serve_forever()
"""
TREE_PY = """import os, subprocess, sys, time
kids = [subprocess.Popen(["/bin/sleep", "60"]), subprocess.Popen(["/bin/sleep", "60"], preexec_fn=lambda: os.setpgid(0, 0))]
with open(sys.argv[1] + ".tmp", "w") as out:
    out.write(" ".join(str(pid) for pid in [os.getpid(), *(kid.pid for kid in kids)]))
os.rename(sys.argv[1] + ".tmp", sys.argv[1])
time.sleep(60)
"""
TRAP_PY = """import os, signal, sys, time
def stop(number, frame):
    with open("got", "w") as out:
        out.write(str(number))
    time.sleep(0.3)
    with open("cleaned", "w") as out:
        out.write("yes")
    sys.exit(5)
signal.signal(signal.SIGTERM, stop)
with open("trap.tmp", "w") as out:
    out.write(str(os.getpid()))
os.rename("trap.tmp", "trap")
time.sleep(60)
"""
ARGV_PY = "import json, sys\nprint(json.dumps(sys.argv[1:]))\n"
FILES = {"echo.py": ECHO_PY, "tree.py": TREE_PY, "trap.py": TRAP_PY, "argv.py": ARGV_PY}
ODD = ["two words", "it's", 'say "hi"', "$HOME", "`id`", "*", "a;b|c&d", "back\\slash", "line\nbreak", "", "--json", "é"]


def service(name, extra="", before=""):
    """A `stack.toml` table for an echo server that logs each path it is asked for."""
    return f'[services.{name}]\nrun = "{before}exec {PY} $PWD/echo.py"\n{extra}'


def task(name, run, extra=""):
    """A `stack.toml` table for a task."""
    return f"[tasks.{name}]\nrun = {json.dumps(run)}\n{extra}"


def ready(box, toml, name="p", files=None):
    """A compiled, committed checkout with the helper scripts."""
    path = compiled(box, box.project(name, toml, {**FILES, **(files or {})}))
    box.commit(path)
    return path


def up(box, path, *args):
    """Run `up` and return its checks by service."""
    return by_service(started(box, path, *args))


def by_service(data):
    """The checks of a result by service name."""
    return {item["service"]: item for item in data["checks"]}


def listening(port):
    """Whether anything accepts connections on a loopback port."""
    with socket.socket() as probe:
        probe.settimeout(1)
        return probe.connect_ex(("127.0.0.1", port)) == 0


@contextlib.contextmanager
def held(port=0):
    """Hold a loopback listener on `port`, or on a free one, and yield its number."""
    with socket.socket() as listener:
        listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        listener.bind(("127.0.0.1", port))
        listener.listen(16)
        yield listener.getsockname()[1]


def ask(port, *lines):
    """Make an echo server log `lines` and return its reply."""
    path = urllib.parse.quote("\n".join(lines))
    return urllib.request.urlopen(f"http://127.0.0.1:{port}/{path}", timeout=10).read().decode()


def lines(box, path, *args):
    """The lines `logs --json` returns for the echo service `a`."""
    return box.stack("logs", "a", "--json", *args, cwd=path).data["lines"]


def environment(box, path, *args, env=None):
    """The environment `exec` gives a command."""
    out = box.stack("exec", *args, "--", "/usr/bin/env", "-0", cwd=path, env=env).ok().out
    return dict(item.split("=", 1) for item in out.split("\0") if item)


def sql(box, path, statement):
    """Run SQL through the checkout's own environment."""
    return box.stack("exec", "--require", "postgres", "--", "psql", "-XAtqc", statement, cwd=path).ok().out.strip()


@case("lifecycle.up.repeat_keeps_running_services")
def _(box):
    """Plain `up` starts every service, declared by a task or not, and keeps them when repeated; ports outlive `down`."""
    path = ready(box, service("a") + service("b") + task("t", "true", 'services = ["a"]\n'))
    ports = None
    for _ in range(2):
        idle = box.stack("status", "--json", cwd=path).ok().json
        check(idle["passed"] and not idle["data"]["started"] and not idle["data"]["healthy"], f"status: {idle}")
        check(by_service(idle["data"])["a"]["reason_code"] == "not_launched", f"status: {idle}")
        first, again = (started(box, path) for _ in range(2))
        check(first["session"]["id"] == again["session"]["id"], "a repeated `up` replaced the session")
        old, new = by_service(first), by_service(again)
        check(set(old) == {"a", "b"} and all(item["ready"] and listening(item["port"]) for item in old.values()), f"not all started: {old}")
        check(all(old[name]["pid"] == new[name]["pid"] for name in old), "a repeated `up` restarted a service")
        found = {name: item["port"] for name, item in old.items()}
        check(ports in (None, found), f"ports changed across `down`: {ports} then {found}")
        ports = found
        running = box.stack("status", "--json", cwd=path).data
        check(running["started"] and running["healthy"], f"status: {running}")
        box.stack("down", cwd=path).ok()


@case("lifecycle.up.waits_for_ready_cmd")
def _(box):
    """A dependent service's setup, and `up` itself, wait until the dependency's `ready_cmd` passes."""
    probe = "test -f warm && /usr/bin/curl -fsS http://127.0.0.1:$A_PORT/ > seen"
    slow = service("a", 'ready_cmd = "test -f warm"\n', before="(sleep 1; touch warm) & REPLY=pong ")
    path = ready(box, service("b", f'depends_on = ["a"]\nsetup = "{probe}"\n') + slow)
    checks = up(box, path)
    check((path / "seen").read_text() == "pong", "setup ran before its dependency was ready")
    check(checks["a"]["ready"] and checks["b"]["ready"], f"checks: {checks}")


@case("lifecycle.up.timeout")
def _(box):
    """A service that never gets ready ends `up` and `restart` with exit 124, a diagnosis and a stoppable record."""
    path = ready(box, service("a", 'ready_cmd = "test -f ok || { echo still-cold; exit 9; }"\n'))

    def late(*args):
        result = box.stack(*args, "--json", "--timeout", "1s", cwd=path).fails("timed_out", 124)
        details = json.dumps(result.json["error"]["details"])
        check("still-cold" in details and '"exit_code": 9' in details, f"no readiness diagnosis: {result.brief}")
        seen = box.stack("status", "--json", cwd=path)
        check(seen.code == 1 and seen.json["data"]["started"], f"the launch was not kept: {seen.brief}")

    late("up")
    (path / "ok").touch()
    port = up(box, path)["a"]["port"]
    (path / "ok").unlink()
    late("restart", "a")
    check(listening(port), "the launched service is not running")
    check(box.stack("down", "--json", cwd=path).data["confirmed"] and not listening(port), "`down` left the launch running")


@case("lifecycle.up.usage_errors")
def _(box):
    """Bad durations, labels and contradictory flags are usage errors with exit 2 and start nothing."""
    path = ready(box, service("a"))
    for args in (["--ttl", "banana"], ["--timeout", "0s"], ["--label", "novalue"], ["--no-init", "--reinit", "a"], ["--owner-pid", "x"]):
        box.stack("up", "--json", *args, cwd=path).fails("usage", 2)
    check(not status(box, path)["started"], "a usage error started something")


@case("lifecycle.up.start_failure_diagnostics")
def _(box):
    """A failing setup, then a service that exits, are each named with exit status and output; fixing them lets `up` finish."""
    setup = 'setup = "echo no-schema; test -f schema || exit 4"\n'
    path = ready(box, service("a") + service("b", setup, before="touch ran; test -f fixed || { echo why-out; echo why-err >&2; exit 3; }; "))
    failed = box.stack("up", "--json", cwd=path).fails("setup_failed", 70)
    detail = next(d for d in failed.json["error"]["details"] if d.get("service") == "b")
    check(detail["exit_code"] == 4 and "no-schema" in detail["stdout"], f"details: {failed.brief}")
    check(not (path / "ran").exists(), "the service ran after its setup failed")
    (path / "schema").touch()
    failed = box.stack("up", "--json", cwd=path).fails("start_failed", 70)
    error = failed.json["error"]
    detail = next(d for d in error["details"] if d.get("service") == "b")
    check("why-out" in detail["output"] and "why-err" in detail["output"] and "3" in detail["exit"], f"details: {failed.brief}")
    check(error["retryable"] and any("steps" in d for d in error["details"]), f"no progress record: {failed.brief}")
    check("why-err" in box.stack("logs", "b", "--json", cwd=path).data["lines"], "the failed run is not in the logs")
    check(box.stack("status", "--json", cwd=path).code == 1, "status passed after a failed start")
    (path / "fixed").touch()
    check(all(item["ready"] for item in up(box, path).values()), "`up` did not recover")


@case("lifecycle.up.port_conflict")
def _(box):
    """A held port fails `up` untouched; --reassign-ports moves only that port, and never a pinned one."""
    with held() as pin:
        pinned = ready(box, service("a", f"port = {pin}\n"), "q")
        failed = box.stack("up", "--json", "--reassign-ports", cwd=pinned).fails("port_conflict", 70)
        check(not failed.json["error"].get("next"), f"a next step for a pinned port: {failed.brief}")
        check(listening(pin), "the other program was stopped")
    path = ready(box, service("a") + service("b"))
    ports = {name: item["port"] for name, item in by_service(status(box, path)).items()}
    with held(ports["a"]):
        failed = box.stack("up", "--json", cwd=path).fails("port_conflict", 70)
        check(str(ports["a"]) in json.dumps(failed.json["error"]), f"the port is not named: {failed.brief}")
        check("--reassign-ports" in failed.json["error"]["next"][0]["command"], f"no next step: {failed.brief}")
        check(by_service(status(box, path))["a"]["port"] == ports["a"], "plain `up` moved the port")
        moved = box.stack("up", "--json", "--reassign-ports", cwd=path).data
        checks = by_service(moved)
        check(moved["reassigned_ports"] == [{"service": "a", "old": ports["a"], "new": checks["a"]["port"]}], f"moves: {moved.get('reassigned_ports')}")
        check(checks["a"]["port"] != ports["a"] and checks["b"]["port"] == ports["b"], f"checks: {checks}")
        check(listening(ports["a"]), "the other program lost its port")
        check(environment(box, path)["A_PORT"] == str(checks["a"]["port"]), "commands still get the old port")


@case("lifecycle.up.config_change")
def _(box):
    """A changed service is unverified until `up` applies it; `restart` refuses, and a task edit needs neither."""
    path = ready(box, service("a"))
    old = up(box, path)
    (path / "stack.toml").write_text(LOCK + service("a") + task("t", "echo hi"))
    compiled(box, path)
    check(box.stack("run", "t", cwd=path).ok().out == "hi\n", "a new task needed a restart")
    (path / "stack.toml").write_text(LOCK + service("a", before="REPLY=new ") + task("t", "echo hi"))
    compiled(box, path)
    stale = box.stack("status", "--json", cwd=path)
    check(stale.code == 1 and stale.json["data"]["stale"], f"status: {stale.brief}")
    check(by_service(stale.json["data"])["a"]["reason_code"] == "config_changed", f"status: {stale.brief}")
    box.stack("restart", "a", "--json", cwd=path).fails("session_stale", 70)
    check(ask(up(box, path)["a"]["port"]) == "new", "`up` kept the old configuration")
    check(not alive(old["a"]["pid"]), "the old process still runs")


@case("lifecycle.up.unchanged_services_keep_running", "goal")
def _(box):
    """When one service's configuration changes, `up` leaves an unrelated, unchanged service running."""
    path = ready(box, service("a") + service("b"))
    old = up(box, path)
    (path / "stack.toml").write_text(LOCK + service("a", before="REPLY=new ") + service("b"))
    compiled(box, path)
    new = up(box, path)
    check(ask(new["a"]["port"]) == "new", "`up` kept the old configuration")
    check(new["b"]["pid"] == old["b"]["pid"], "`up` restarted a service whose configuration did not change")


@case("lifecycle.up.concurrent_in_one_checkout")
def _(box):
    """Four simultaneous `up` calls all succeed on one session and start the service once."""
    path = ready(box, service("a", before="echo x >> starts; sleep 0.3; "))
    with ThreadPoolExecutor(4) as pool:
        results = list(pool.map(lambda _: box.stack("up", "--json", cwd=path).data, range(4)))
    check(len({r["session"]["id"] for r in results}) == 1, "concurrent `up` calls made several sessions")
    check(len({by_service(r)["a"]["pid"] for r in results}) == 1, "concurrent `up` calls saw several processes")
    check((path / "starts").read_text() == "x\n", "the service was started more than once")


@case("lifecycle.lease.ttl_expiry_and_reclaim")
def _(box):
    """An expired session is reported, not revived by `status`, and reclaimed by `up` in another checkout."""
    path, other = ready(box, service("a")), ready(box, service("a"), "q")
    started = box.stack("up", "--json", "--ttl", "1s", cwd=path).data
    check(started["lease"]["kind"] == "ttl" and started["lease"]["ttl_secs"] == 1, f"lease: {started['lease']}")
    pid = by_service(started)["a"]["pid"]
    time.sleep(2.2)
    for _ in range(2):
        late = box.stack("status", "--json", cwd=path)
        check(late.code == 1 and late.json["data"]["lease"]["expired"] and late.json["data"]["lease_expired"], f"status: {late.brief}")
    check(alive(pid), "the service stopped before anything reclaimed it")
    up(box, other)
    check(not alive(pid), "`up` elsewhere did not reclaim the expired session")
    check(not status(box, path)["started"], "the reclaimed checkout still counts as started")


@case("lifecycle.lease.activity_renews")
def _(box):
    """`exec`, `run`, `status` and `renew` each extend a TTL lease."""
    path = ready(box, service("a") + task("t", "true"))
    lease = box.stack("up", "--json", "--ttl", "5m", cwd=path).data["lease"]
    for args in (["exec", "--", "/usr/bin/true"], ["run", "t"], ["status"], ["renew"]):
        time.sleep(1.05)
        box.stack(*args, cwd=path).ok()
        seen = next(c for c in box.stack("ps", "--json", cwd=path).data["checkouts"])["lease"]
        check(seen["expires_at"] > lease["expires_at"] and seen["ttl_secs"] == 300, f"{args[0]} did not renew: {seen}")
        lease = seen


@case("lifecycle.lease.owner_pid")
def _(box):
    """A session lives as long as its owner process, given by PID or as an ancestor, and is then reclaimed."""
    path, other = ready(box, service("a")), ready(box, service("a"), "q")
    box.stack("up", "--json", "--owner-pid", "ancestor:no-such-program", cwd=path).fails("owner_not_found", 70)
    check(not status(box, path)["started"], "a failed owner lookup started something")
    script = f"echo $$; '{box.binary}' up --json --owner-pid ancestor:sh; exit $?"
    shell = subprocess.run(["/bin/sh", "-c", script], cwd=other, env=box.env, capture_output=True, text=True, timeout=60)
    pid, result = shell.stdout.splitlines()
    check(json.loads(result)["data"]["lease"]["owner_pid"] == int(pid), f"owner is not {pid}: {result[:700]}")
    owner = subprocess.Popen(["/bin/sleep", "60"])
    try:
        started = box.stack("up", "--json", "--owner-pid", owner.pid, cwd=path).data
        lease = started["lease"]
        check(lease["kind"] == "owner_pid" and lease["owner_pid"] == owner.pid and lease["owner_alive"], f"lease: {lease}")
        box.stack("status", cwd=path).ok()
    finally:
        owner.kill()
        owner.wait()
    dead = box.stack("status", "--json", cwd=path)
    check(dead.code == 1 and dead.json["data"]["lease"]["expired"] and not dead.json["data"]["lease"]["owner_alive"], f"status: {dead.brief}")
    up(box, other)
    check(not alive(by_service(started)["a"]["pid"]), "the ownerless service still runs")


@case("lifecycle.status.impostor_on_port")
def _(box):
    """Another program answering on a dead service's port is never used, and `down` reports it and leaves it."""
    path = ready(box, service("a"))
    item = up(box, path)["a"]
    kill(box, item["pid"])
    with held(item["port"]) as port:
        seen = box.stack("status", "--json", cwd=path)
        check(seen.code == 1 and not by_service(seen.json["data"])["a"]["ready"], f"status: {seen.brief}")
        url = environment(box, path)["A_URL"]
        check(POISON in url, f"exec handed out the impostor's address: {url}")
        data = box.stack("down", "--json", cwd=path).data
        check(data["confirmed"] and str(port) in json.dumps(data["conflicts"]), f"down: {data}")
        check(listening(port), "`down` stopped another program")


@case("lifecycle.status.wrong_instance")
def _(box):
    """A live service whose identity probe answers for another checkout is withheld and refused to tasks; probes never see tokens."""
    probe = 'env > seen; /usr/bin/curl -s http://127.0.0.1:$(cat target 2>/dev/null || echo $A_PORT)/'
    toml = service("a", before="REPLY=$STACK_IDENTITY_A ") + f"[services.a.identity]\ncommand = {json.dumps(probe)}\n"
    path = ready(box, toml + task("t", "touch ran", 'services = ["a"]\n'))
    tree = box.worktree(path, "w")
    sibling = up(box, path)["a"]
    check(up(box, tree)["a"]["identity"] == "instance" and "STACK_IDENTITY" not in (tree / "seen").read_text(), "the probe was not used or saw a token")
    (tree / "target").write_text(str(sibling["port"]))
    item = by_service(status(box, tree))["a"]
    check(item["reason_code"] == "wrong_instance" and set(item["withheld"]) == {"A_URL", "A_PORT"} and "endpoints" not in item, f"status: {item}")
    seen = environment(box, tree)
    check(POISON in seen["A_URL"] and seen["STACK_UNVERIFIED"] == "a", f"the wrong instance was handed out: {seen}")
    box.stack("run", "--json", "t", cwd=tree).fails("service_unavailable", 70)
    check(not (tree / "ran").exists() and alive(sibling["pid"]), "a refused task ran or the sibling was stopped")


@case("lifecycle.status.wrong_database")
def _(box):
    """When `DATABASE_URL` selects a sibling's server nothing runs against it, and neither database is written."""
    write = task("write", 'psql "$DATABASE_URL" -XqAtc "create table intruder (n int)"', 'services = ["postgres"]\n')
    path = ready(box, PG + write)
    tree = box.worktree(path, "w")
    port = up(box, path)["postgres"]["port"]
    good = (tree / "stack.toml").read_text()
    (tree / "stack.toml").write_text(f'{good}[env]\nDATABASE_URL = "postgresql://postgres@127.0.0.1:{port}/postgres"\n')
    compiled(box, tree)
    box.stack("up", "--timeout", "2s", "--json", cwd=tree).fails()
    item = by_service(status(box, tree))["postgres"]
    check(not item["ready"] and "DATABASE_URL" in item["withheld"], f"status: {item}")
    check(POISON in environment(box, tree)["DATABASE_URL"], "the sibling's address was handed out")
    box.stack("run", "--json", "write", cwd=tree).fails("service_unavailable", 70)
    (tree / "stack.toml").write_text(good)
    compiled(box, tree)
    up(box, tree)
    check([sql(box, where, "select to_regclass('intruder') is null") for where in (path, tree)] == ["t", "t"], "a database was written")


@case("lifecycle.endpoints.password_generations")
def _(box):
    """`up` keeps a managed password, `restart` replaces it, an old script loads nothing, and a lost record withholds the service."""
    path = ready(box, '[security]\nlocal_endpoints = "auth"\n' + REDIS)

    def load(script):
        shown = subprocess.run(["/bin/bash", "-c", script + '\nprintf %s "$REDISCLI_AUTH"'], cwd=path, env=box.env, capture_output=True, text=True)
        return shown.stdout

    def script():
        return box.stack("env", "--shell", "bash", cwd=path).ok().out

    up(box, path)
    old, first = script(), load(script())
    up(box, path)
    check(first and load(script()) == first, "a repeated `up` changed the password")
    box.stack("restart", "redis", cwd=path).ok()
    second = load(script())
    check(second and second != first and load(old) == "", "`restart` kept the password or an old script still loads one")
    record = next(f for f in (box.root / "s").rglob("*") if f.is_file() and "auth" in f.parts and second in f.read_text().split())
    check(record.stat().st_mode & 0o777 == 0o600, "the password file is not private")
    record.unlink()
    check(not by_service(status(box, path))["redis"]["ready"] and load(script()) == "", "a service without its record is trusted")
    box.stack("exec", "--require", "redis", "--json", "--", "/usr/bin/touch", "ran", cwd=path).fails("service_unavailable", 70)
    check(not (path / "ran").exists(), "a refused command ran")


@case("lifecycle.endpoints.unix_sockets")
def _(box):
    """With `uds` another program may hold the reserved port: it is left alone, and never contacted."""
    path = ready(box, '[security]\nlocal_endpoints = "uds"\n' + REDIS)
    with socket.socket() as other:
        other.bind(("127.0.0.1", by_service(status(box, path))["redis"]["port"]))
        other.listen()
        item = up(box, path)["redis"]
        check(item["ready"] and item["uds"], f"up: {item}")
        reply = box.stack("exec", "--require", "redis", "--", "sh", "-c", 'valkey-cli -s "$REDIS_SOCKET" ping', cwd=path).ok().out
        check(reply == "PONG\n", f"the socket does not work: {reply!r}")
        box.stack("restart", cwd=path).ok()
        check(box.stack("down", "--json", cwd=path).data["confirmed"], "`down` was not confirmed")
        other.settimeout(0)
        with contextlib.suppress(BlockingIOError):
            check(not other.accept(), "Stack connected to another program's port")


@case("lifecycle.restart.scope")
def _(box):
    """`restart` replaces the named service and all that depends on it, nothing else; plain `restart` replaces all."""
    path = ready(box, service("a") + service("b", 'depends_on = ["a"]\n') + service("c", 'depends_on = ["b"]\n') + service("d"))
    box.stack("restart", "--json", cwd=path).fails("no_session", 70)
    old = up(box, path)
    box.stack("restart", "zzz", "--json", cwd=path).fails("unknown_service", 70)
    for args, want in ((["c"], "c"), (["b"], "bc"), (["a"], "abc"), ([], "abcd")):
        data = box.stack("restart", *args, "--json", cwd=path).data
        new = by_service(data)
        changed = "".join(sorted(name for name in new if new[name]["pid"] != old[name]["pid"]))
        check(changed == want and sorted(data["restarted"]) == list(want), f"restart {args} replaced {changed}, reported {data['restarted']}")
        check(not any(alive(old[name]["pid"]) for name in want), "an old process survived")
        check(all(new[name]["ready"] and new[name]["port"] == old[name]["port"] for name in new), f"checks: {new}")
        old = new


@case("lifecycle.restart.dependency_down")
def _(box):
    """Restarting a service whose dependency is down is refused before anything is stopped."""
    path = ready(box, service("origin") + service("b", 'depends_on = ["origin"]\n'))
    first = up(box, path)
    kill(box, first["origin"]["pid"])
    refused = box.stack("restart", "b", "--json", cwd=path).fails("dependency_not_ready", 70)
    check("origin" in json.dumps(refused.json["error"]), f"the dependency is not named: {refused.brief}")
    check(alive(first["b"]["pid"]), "a refused restart stopped the service")
    after = by_service(box.stack("restart", "origin", "--json", cwd=path).data)
    check(after["origin"]["ready"] and after["b"]["ready"] and after["b"]["pid"] != first["b"]["pid"], f"checks: {after}")


@case("lifecycle.restart.changed_watch")
def _(box):
    """An edited `watch` file is reported and never acted on until `restart --changed` restarts just that service."""
    files = {"src/one.txt": "1", "b.txt": "1"}
    path = ready(box, service("a", 'watch = ["src"]\n') + service("b", 'watch = ["b.txt"]\n'), files=files)
    first = up(box, path)
    check(box.stack("restart", "--changed", "--json", cwd=path).data["restarted"] == [], "restarted with nothing changed")
    time.sleep(0.05)
    (path / "src/one.txt").write_text("22")
    noted = by_service(box.stack("status", "--json", cwd=path).data)
    check(noted["a"]["changed_since_start"] == ["src/one.txt"] and not noted["b"].get("changed_since_start"), f"status: {noted}")
    for args in (["status"], ["exec", "--", "/usr/bin/true"]):
        told = box.stack(*args, cwd=path).ok()
        check("stack restart" in told.out + told.err, f"no restart hint: {told.brief}")
    check(alive(first["a"]["pid"]), "a watched change restarted the service by itself")
    done = box.stack("restart", "--changed", "--json", cwd=path).data
    check(done["restarted"] == ["a"], f"restarted: {done['restarted']}")
    now = by_service(started(box, path))
    check(alive(now["a"]["pid"]) and not alive(first["a"]["pid"]), "the changed service kept its old process")
    check(now["b"]["pid"] == first["b"]["pid"] and alive(now["b"]["pid"]), "an unchanged service restarted")
    check(not by_service(status(box, path))["a"].get("changed_since_start"), "the change is still reported")
    check(box.stack("restart", "--changed", "--json", cwd=path).data["restarted"] == [], "the change was not consumed")


@case("lifecycle.restart.busy_session")
def _(box):
    """`restart` refuses while a command runs, naming its Stack process, and works once it ends."""
    path = ready(box, service("a"))
    first = up(box, path)
    child = box.popen("exec", "--", PY, path / "trap.py", cwd=path)
    written(path / "trap")
    busy = box.stack("restart", "--json", cwd=path).fails("session_busy", 70)
    check(child.pid in [d.get("pid") for d in busy.json["error"]["details"]], f"details: {busy.brief}")
    check(busy.json["error"]["retryable"] and alive(first["a"]["pid"]), "the refused restart touched the service")
    child.terminate()
    child.wait(20)
    box.stack("restart", "--json", cwd=path).ok()


@case("lifecycle.exec.exit_codes")
def _(box):
    """`exec` and `run` exit with the command's code, or 128 plus its signal; --json tells that from a Stack failure."""
    path = ready(box, task("t", "sh leave.sh") + task("dies", "kill -KILL $$"), files={"leave.sh": "exit $CODE\n"})
    for code in (0, 1, 2, 7, 70, 124, 255):
        env = {"CODE": str(code)}
        for args in (["exec", "--", "/bin/sh", "leave.sh"], ["run", "t"]):
            plain = box.stack(*args, cwd=path, env=env)
            check(plain.code == code, f"code {code}: {plain.brief}")
        said = box.stack("run", "--json", "t", cwd=path, env=env)
        value = said.json
        check(said.code == code and value["ok"] and value["passed"] == (code == 0) and value["data"]["exit_code"] == code, f"code {code}: {said.brief}")
    for number in (9, 15):
        plain = box.stack("exec", "--", "/bin/sh", "-c", f"kill -{number} $$", cwd=path)
        check(plain.code == 128 + number, f"signal {number}: {plain.brief}")
    said = box.stack("run", "--json", "dies", cwd=path)
    data = said.json["data"]
    check(said.code == 137 and data["exit_code"] is None and data["signal"] == 9 and not said.json["passed"], f"run: {said.brief}")
    box.stack("exec", "--json", "--", "no-such-program", cwd=path).fails("command_not_found", 70)
    box.stack("run", "--json", "nope", cwd=path).fails("unknown_task", 70)


@case("lifecycle.exec.signals_forwarded")
def _(box):
    """SIGTERM sent to Stack reaches the command, and Stack waits for its cleanup and keeps its exit code."""
    path = ready(box, task("t", f"exec {PY} $PWD/trap.py"))
    for args in (["exec", "--", PY, path / "trap.py"], ["run", "t"]):
        for name in ("trap", "got", "cleaned"):
            (path / name).unlink(missing_ok=True)
        child = box.popen(*args, cwd=path)
        pid = int(written(path / "trap"))
        os.kill(child.pid, signal.SIGTERM)
        code = child.wait(20)
        check((path / "got").exists() and (path / "got").read_text() == "15", f"{args[0]}: the command never saw SIGTERM")
        check((path / "cleaned").exists() and not alive(pid), f"{args[0]}: Stack left before the command finished")
        check(code == 5, f"{args[0]}: exit {code}, not the command's 5")


@case("lifecycle.exec.arguments_verbatim")
def _(box):
    """Arguments reach `exec` commands, plain tasks and script tasks byte for byte."""
    script = '#!/bin/sh\nexec /usr/bin/python3 argv.py "$@"\n'
    path = ready(box, task("plain", f"{PY} argv.py") + task("script", script))
    for args in (["exec", "--", PY, "argv.py"], ["run", "plain", "--"], ["run", "script", "--"]):
        got = json.loads(box.stack(*args, *ODD, cwd=path).ok().out)
        check(got == ODD, f"{args}: {got}")
    late = json.loads(box.stack("run", "plain", "--timeout", "3", "--", "-x", cwd=path).ok().out)
    check(late == ["--timeout", "3", "--", "-x"], f"options after the task name were taken: {late}")


@case("lifecycle.exec.stdin")
def _(box):
    """A plain command reads all of the caller's stdin; a timed or captured one gets an empty one."""
    path = ready(box, task("sum", "/usr/bin/shasum -a 256"))
    text = "".join(f"row {n}\n" for n in range(120000))
    want = hashlib.sha256(text.encode()).hexdigest()
    for args in (["exec", "--", "/usr/bin/shasum", "-a", "256"], ["run", "sum"]):
        out = box.stack(*args, cwd=path, input=text).ok().out
        check(out.split()[0] == want, f"{args[0]} changed stdin: {out}")
    for args in (["exec", "--timeout", "20s", "--", "/bin/cat"], ["exec", "--json", "--", "/bin/cat"]):
        out = box.stack(*args, cwd=path, input="secret-in").ok().out
        check("secret-in" not in out, f"{args[1]} passed stdin: {out}")


@case("lifecycle.exec.working_directory")
def _(box):
    """`exec` runs where it was called, -C runs in the project, and tasks always run in the project root."""
    path = ready(box, task("t", "pwd -P; echo $STACK_PROJECT"), files={"sub/deep/x": ""})
    deep = path / "sub/deep"
    show = ["--", "/bin/sh", "-c", "pwd -P; echo $STACK_PROJECT"]
    check(box.stack("exec", *show, cwd=deep).ok().out.split() == [str(deep), str(path)], "exec left the caller's directory")
    check(box.stack("exec", "-C", path, *show, cwd=box.root).ok().out.split() == [str(path)] * 2, "exec -C ran elsewhere")
    check(box.stack("run", "t", cwd=deep).ok().out.split() == [str(path)] * 2, "the task did not run in the project root")
    box.stack("exec", "--json", "-C", deep, *show).fails("manifest_missing", 70)


@case("lifecycle.exec.service_down")
def _(box):
    """With one service down its address is withheld, and only commands that require it are refused, before running."""
    path = ready(box, service("a") + service("b"))
    checks = up(box, path)
    whole = environment(box, path)
    check(whole["B_URL"] == f"http://127.0.0.1:{checks['b']['port']}" and not whole.get("STACK_UNVERIFIED"), f"env: {whole}")
    kill(box, checks["b"]["pid"])
    seen = environment(box, path, env={"B_URL": whole["B_URL"], "B_PORT": whole["B_PORT"]})
    check(seen["A_URL"] == whole["A_URL"], "a healthy service was withheld")
    check(POISON in seen["B_URL"] and seen["STACK_UNVERIFIED"] == "b", f"b is not withheld: {seen}")
    mark = ["--", "/usr/bin/touch", "ran"]
    for flags in (["--require", "b"], ["--require", "a", "--require", "b"], ["--require-all"]):
        refused = box.stack("exec", "--json", *flags, *mark, cwd=path).fails("service_unavailable", 70)
        check("b" in [d.get("service") for d in refused.json["error"]["details"]], f"b is not named: {refused.brief}")
    check(not (path / "ran").exists(), "a refused command ran")
    done = box.stack("exec", "--json", "--require", "a", *mark, cwd=path).data
    check(done["unverified"] == ["b"] and (path / "ran").exists(), f"exec --require a: {done}")


@case("lifecycle.run.declared_services")
def _(box):
    """A task needs exactly the services it lists: all when omitted, none for an empty list."""
    listed = task("one", "echo ok", 'services = ["a"]\n') + task("two", "echo ok", 'services = ["b"]\n')
    path = ready(box, service("a") + service("b") + listed + task("every", "echo ok") + task("none", "echo ok", "services = []\n"))
    check(box.stack("run", "none", cwd=path).ok().out == "ok\n", "a task without services needed a session")
    box.stack("run", "--json", "one", cwd=path).fails("service_unavailable", 70)
    kill(box, up(box, path)["b"]["pid"])
    for name in ("one", "none"):
        check(box.stack("run", name, cwd=path).ok().out == "ok\n", f"task {name} was refused")
    for name in ("two", "every"):
        refused = box.stack("run", "--json", name, cwd=path).fails("service_unavailable", 70)
        named = [d["service"] for d in refused.json["error"]["details"] if "service" in d]
        check(named == ["b"], f"{name}: details name {named}")


@case("lifecycle.exec.timeout_kills_tree")
def _(box):
    """A deadline exits 124 and leaves no process of the command, not even one in its own process group."""
    path = ready(box, task("t", f"{PY} $PWD/tree.py run"))
    calls = (["exec", "--json", "--timeout", "2s", "--", PY, path / "tree.py", "exec"], ["run", "--timeout", "2s", "t"])
    with ThreadPoolExecutor(2) as pool:
        said, plain = pool.map(lambda args: box.stack(*args, cwd=path), calls)
    said.fails("timed_out", 124)
    check(said.json["error"]["details"][0]["cleanup"]["status"] == "confirmed", f"cleanup: {said.brief}")
    check(plain.code == 124, f"run: {plain.brief}")
    for name in ("exec", "run"):
        left = [pid for pid in (path / name).read_text().split() if alive(pid)]
        check(not left, f"{name} --timeout left {left}")
    check(box.stack("exec", "--timeout", "30s", "--", "/bin/sh", "-c", "exit 3", cwd=path).code == 3, "a command in time lost its exit code")


@case("lifecycle.exec.clean_env")
def _(box):
    """--clean-env and `[security] clean_env` drop ambient variables but keep HOME, `[env]` and endpoints."""
    ambient = {"CLOUD_TOKEN": "leak", "PGOPTIONS": "-c x=y", "SSH_AUTH_SOCK": "/nope", "TZ": "UTC"}
    path = ready(box, service("a") + '[env]\nAPP_MODE = "dev"\n')
    port = str(up(box, path)["a"]["port"])
    check(environment(box, path, env=ambient)["CLOUD_TOKEN"] == "leak", "ordinary exec dropped an ambient variable")
    clean = environment(box, path, "--clean-env", env=ambient)
    check(not {"CLOUD_TOKEN", "PGOPTIONS", "SSH_AUTH_SOCK"} & set(clean), f"ambient variables leaked: {sorted(clean)}")
    check((clean["HOME"], clean["TZ"], clean["APP_MODE"], clean["A_PORT"]) == (str(box.home), "UTC", "dev", port), f"env: {clean}")
    strict = ready(box, "[security]\nclean_env = true\n" + task("t", "/usr/bin/env"), "q")
    check("CLOUD_TOKEN" not in box.stack("run", "t", cwd=strict, env=ambient).ok().out, "clean_env = true leaked to a task")


@case("lifecycle.exec.up_when_needed")
def _(box):
    """--up starts a missing session for 30 minutes, repairs a dead service, does nothing when healthy, and stops on failure."""
    path = ready(box, service("a", before="test ! -f broken || exit 3; ") + task("t", "echo ran"))
    first = box.stack("run", "--up", "--json", "t", cwd=path).data
    check(first["stdout"] == "ran\n" and first["prepared"][0]["step"] == "up", f"run --up: {first}")
    check(first["prepared"][0]["lease"]["ttl_secs"] == 1800, f"lease: {first['prepared']}")
    pid = by_service(first)["a"]["pid"]
    again = box.stack("exec", "--up", "--json", "--", "/usr/bin/true", cwd=path).data
    check(not again.get("prepared") and by_service(again)["a"]["pid"] == pid, f"a healthy session was started again: {again}")
    kill(box, pid)
    (path / "broken").touch()
    failed = box.stack("exec", "--up", "--json", "--", "/usr/bin/touch", "ran", cwd=path).fails("start_failed", 70)
    check("a" in [d.get("service") for d in failed.json["error"]["details"]], f"a is not named: {failed.brief}")
    check(not (path / "ran").exists(), "the command ran though its stack did not start")
    (path / "broken").unlink()
    fixed = box.stack("exec", "--up", "--ttl", "1h", "--require-all", "--json", "--", "/usr/bin/true", cwd=path).data
    check(by_service(fixed)["a"]["ready"], f"--up did not repair: {fixed}")
    check(status(box, path)["lease"]["ttl_secs"] == 3600, "--ttl did not set the lease")


@case("lifecycle.exec.install")
def _(box):
    """A missing pinned tool is refused by `exec`, installed by --install, and installed by `run` unasked."""
    path = ready(box, '[tools]\njq = "1.7.1"\n' + task("t", "jq --version"))
    empty = {"STACK_DATA_DIR": str(box.root / "d")}
    version = ["--", "jq", "--version"]
    refused = box.stack("exec", "--json", *version, cwd=path, env=empty).fails("tools_not_installed", 70)
    check(refused.json["error"]["details"][0]["tool"] == "jq", f"details: {refused.brief}")
    done = box.stack("exec", "--install", "--json", *version, cwd=path, env=empty).data
    check(done["stdout"] == "jq-1.7.1\n" and [p["step"] for p in done["prepared"]] == ["install"], f"exec --install: {done}")
    again = box.stack("exec", "--install", "--json", *version, cwd=path, env=empty).data
    check(not again.get("prepared"), f"an installed tool was installed again: {again}")
    other = {"STACK_DATA_DIR": str(box.root / "e")}
    check(box.stack("run", "t", cwd=path, env=other).ok().out == "jq-1.7.1\n", "`run` did not install the missing pin")


@case("lifecycle.logs.selection")
def _(box):
    """--tail, --grep, -i, --since and --since-start each select exactly the lines they promise."""
    path = ready(box, service("a") + service("b"))
    box.stack("logs", "zzz", "--json", cwd=path).fails("unknown_service", 70)
    box.stack("logs", "a", "--json", cwd=path).fails("logs_failed", 70)
    checks = up(box, path)
    ask(checks["b"]["port"], "red b", "end")
    ask(checks["a"]["port"], "Red 1", "blue [2]", "red 3", "blue 4", "end")
    wait_until(lambda: "end" in lines(box, path) and "end" in box.stack("logs", "b", cwd=path).out, message="lines never logged")
    check(lines(box, path) == ["boot", "Red 1", "blue [2]", "red 3", "blue 4", "end"], f"all: {lines(box, path)}")
    check(lines(box, path, "--tail", 2) == ["blue 4", "end"], "--tail")
    check(lines(box, path, "--grep", "red") == ["red 3"], "--grep")
    check(lines(box, path, "--grep", "RED", "-i") == ["Red 1", "red 3"], "--grep -i")
    check(lines(box, path, "--grep", "[2]") == ["blue [2]"], "--grep took a regex")
    check(lines(box, path, "--grep", "blue", "--tail", 1) == ["blue 4"], "--tail does not count matching lines")
    every = box.stack("logs", "--grep", "red", cwd=path).ok().out.splitlines()
    check(sorted(every) == ["a | red 3", "b | red b"], f"every service: {every}")
    time.sleep(3.1)
    box.stack("restart", "a", cwd=path).ok()
    wait_until(lambda: lines(box, path).count("boot") == 2, message="the restart was never logged")
    recent = [line for line in lines(box, path, "--since", "2s") if not line.startswith("[stack]")]
    check(recent == ["boot"], f"--since 2s: {recent}")
    check("Red 1" in lines(box, path, "--since", "10m"), "--since 10m lost lines")
    check(lines(box, path, "--since-start") == ["boot"], "--since-start shows an earlier run")


@case("lifecycle.logs.cursor_exactly_once")
def _(box):
    """Reading on from each cursor returns every line once, in order, across small pages, a restart and `down`."""
    path = ready(box, service("a"))
    port = up(box, path)["a"]["port"]
    got, cursor = [], ""

    def drain(sentinel, *args):
        nonlocal cursor
        deadline = time.monotonic() + 10
        while sentinel not in got and time.monotonic() < deadline:
            page = box.stack("logs", "a", "--json", "--cursor", cursor, *args, cwd=path).data
            check(len(page["timestamps"]) == len(page["lines"]) and not page.get("gap"), f"page: {page}")
            check(not args or len(page["lines"]) <= args[1], f"page: {page}")
            got.extend(page["lines"])
            cursor = page["cursor"]

    ask(port, "one")
    drain("one")
    ask(port, *["same"] * 5, "two")
    drain("two", "--tail", 3)
    box.stack("restart", "a", cwd=path).ok()
    ask(port, "three")
    drain("three", "--tail", 3)
    wanted = ["boot", "one", *["same"] * 5, "two", "boot", "three"]
    check([line for line in got if not line.startswith("[stack]")] == wanted, f"lines: {got}")
    box.stack("down", cwd=path).ok()
    rest = box.stack("logs", "a", "--json", "--cursor", cursor, cwd=path).data["lines"]
    check(not set(rest) & set(wanted), f"lines came again after `down`: {rest}")
    box.stack("logs", "a", "--json", "--cursor", "../x", cwd=path).fails("usage", 2)


@case("lifecycle.logs.cursor_from_the_beginning")
def _(box):
    """Reading from the empty cursor in pages smaller than the log returns every line, or says some were left out."""
    path = ready(box, service("a"))
    ask(up(box, path)["a"]["port"], "1", "2", "3", "4", "5", "end")
    wait_until(lambda: "end" in lines(box, path), message="lines never logged")
    got, cursor = [], ""
    for _ in range(8):
        page = box.stack("logs", "a", "--json", "--tail", 3, "--cursor", cursor, cwd=path).data
        got += page["lines"]
        check(page["cursor"] != cursor, f"the cursor does not move: {page}")
        cursor = page["cursor"]
        if not page.get("more"):
            break
    check(got == ["boot", "1", "2", "3", "4", "5", "end"], f"no `more` and no `gap`, but only {got}")


@case("lifecycle.logs.follow")
def _(box):
    """--follow prints lines as they come, each once, across a restart, until interrupted."""
    path = ready(box, service("a"))
    port = up(box, path)["a"]["port"]
    target = box.root / "followed"
    with target.open("wb") as out:
        child = box.popen("logs", "a", "--follow", cwd=path, stdout=out)
    wait_until(lambda: "boot" in target.read_text(), message="--follow printed nothing")
    ask(port, "same", "same", "one")
    wait_until(lambda: "one" in target.read_text(), message="--follow missed a line")
    box.stack("restart", "a", cwd=path).ok()
    ask(port, "two")
    wait_until(lambda: "two" in target.read_text(), message="--follow stopped at the restart")
    check(child.poll() is None, "--follow ended by itself")
    child.send_signal(signal.SIGINT)
    child.wait(10)
    seen = [line for line in target.read_text().splitlines() if not line.startswith("[stack]")]
    check(seen == ["boot", "same", "same", "one", "boot", "two"], f"followed: {seen}")
    box.stack("logs", "a", "--follow", "--json", cwd=path).fails("usage", 2)


@case("lifecycle.down.confirms_and_keeps_data")
def _(box):
    """`down` ends every process and port, is safe to repeat, and keeps the database for the next `up`."""
    path = ready(box, PG + service("a", before="/bin/sleep 60 & echo $! > helper; "))
    checks = up(box, path)
    sql(box, path, "create table kept as select 7 as n")
    helper = int((path / "helper").read_text())
    check(box.stack("down", "--json", cwd=path).data["confirmed"], "`down` was not confirmed")
    left = [pid for pid in (*(c["pid"] for c in checks.values()), helper) if alive(pid)]
    check(not left and not any(listening(c["port"]) for c in checks.values()), f"`down` left {left} or a port")
    check(box.stack("down", "--json", cwd=path).data["confirmed"], "a second `down` was not confirmed")
    up(box, path)
    check(sql(box, path, "select n from kept") == "7", "`down` lost data")


@case("lifecycle.down.purge")
def _(box):
    """`down --purge` removes the data and releases the ports; the next `up` starts empty."""
    path = ready(box, PG)
    port = up(box, path)["postgres"]["port"]
    sql(box, path, "create table gone (n int)")
    folder = json.loads((path / ".stack/session.json").read_text())["services"]["postgres"]["data_dir"]
    check(os.path.isdir(folder), "the recorded data directory does not exist")
    purge = box.stack("down", "--purge", "--json", cwd=path).data["purge"]
    check(purge["complete"] and purge["released_ports"] == [{"service": "postgres", "port": port}], f"purge: {purge}")
    check(not os.path.exists(folder), "the data directory is still there")
    listed = [c for c in box.stack("ps", "--json", cwd=path).data["checkouts"] if c["path"] == str(path)]
    check(not listed, f"records remain: {listed}")
    up(box, path)
    check(sql(box, path, "select to_regclass('gone') is null") == "t", "purged data came back")


@case("lifecycle.down.running_command")
def _(box):
    """`down` stops services but stays unconfirmed, purging and signalling nothing, while a command runs."""
    path = ready(box, PG)
    pid = up(box, path)["postgres"]["pid"]
    folder = json.loads((path / ".stack/session.json").read_text())["services"]["postgres"]["data_dir"]
    child = box.popen("exec", "--", PY, path / "trap.py", cwd=path)
    command = int(written(path / "trap"))
    for _ in range(2):
        held_up = box.stack("down", "--purge", "--json", cwd=path).fails("stop_unconfirmed", 70)
        found = [d for d in held_up.json["error"]["details"] if d.get("kind") == "command"]
        check([(d["pid"], d["started_by"]) for d in found] == [(command, "exec")], f"details: {held_up.brief}")
    check(not alive(pid) and alive(command), "the service survived or the command was signalled")
    check(os.path.isdir(folder), "data was purged beside a running command")
    seen = box.stack("status", "--json", cwd=path)
    check(seen.json["data"]["started"] and command in [c["pid"] for c in seen.json["data"]["commands"]], f"status: {seen.brief}")
    child.terminate()
    child.wait(20)
    check(box.stack("down", "--purge", "--json", cwd=path).data["purge"]["complete"], "`down` did not finish after the command")
    check(not status(box, path)["started"], "status still says started")


@case("lifecycle.renew.lease_rules")
def _(box):
    """`renew` needs a session and a lease; --ttl gives one; `default_ttl` gives one to a plain `up`."""
    path = ready(box, service("a"))
    box.stack("renew", "--json", cwd=path).fails("no_session", 70)
    check(box.stack("up", "--json", cwd=path).data["lease"]["kind"] == "none", "plain `up` took a lease")
    box.stack("renew", "--json", cwd=path).fails("no_lease", 70)
    for args in (["--ttl", "40m"], []):
        box.stack("renew", *args, cwd=path).ok()
        lease = status(box, path)["lease"]
        check(lease["kind"] == "ttl" and lease["ttl_secs"] == 2400, f"lease: {lease}")
    timed = ready(box, '[session]\ndefault_ttl = "7m"\n' + service("a"), "q")
    check(box.stack("up", "--json", cwd=timed).data["lease"]["ttl_secs"] == 420, "default_ttl was not used")
    check(box.stack("up", "--json", "--ttl", "9m", cwd=timed).data["lease"]["ttl_secs"] == 540, "--ttl did not win")


@case("lifecycle.fleet.project")
def _(box):
    """--project covers every worktree of one repository and no other, and one failing `down` does not stop the rest."""
    main = ready(box, service("a"))
    tree, other = box.worktree(main, "w"), ready(box, service("a"), "q")
    pids = {path: up(box, path)["a"]["pid"] for path in (main, tree, other)}
    fleet = box.stack("status", "--project", "--json", cwd=tree).data
    check({c["path"] for c in fleet["checkouts"]} == {str(main), str(tree)}, f"status: {fleet}")
    check((fleet["total"], fleet["running"], fleet["healthy"], fleet["passed"]) == (2, 2, 2, True), f"status: {fleet}")
    logged = box.stack("logs", f"--project={main}", "--json", cwd=other).data["checkouts"]
    check({c["path"] for c in logged} == {str(main), str(tree)} and all("boot" in json.dumps(c["logs"]) for c in logged), f"logs: {logged}")
    kill(box, pids[tree])
    sick = box.stack("status", "--project", "--json", cwd=main)
    check(sick.code == 1 and sick.json["data"]["healthy"] == 1, f"status: {sick.brief}")
    box.stack("status", "--project", main, "--json", cwd=main).fails("usage", 2)
    up(box, tree)
    child = box.popen("exec", "--", PY, main / "trap.py", cwd=main)
    written(main / "trap")
    partly = box.stack("down", "--project", "--json", cwd=tree)
    found = {c["path"]: c for c in partly.json["data"]["checkouts"]}
    check(partly.code == 1 and found[str(main)]["error"]["code"] == "stop_unconfirmed", f"down: {partly.brief}")
    check(found[str(tree)]["down"]["confirmed"], f"down: {partly.brief}")
    child.terminate()
    child.wait(20)
    box.stack("down", "--project", "--json", cwd=main).ok()
    check(not status(box, tree)["started"] and not status(box, main)["started"], "a checkout is still started")
    check(alive(pids[other]), "`down --project` stopped another project")


@case("lifecycle.fleet.label")
def _(box):
    """--label acts on checkouts whose session has every label; labels accumulate by key and end with `down`."""
    paths = [ready(box, service("a"), name) for name in ("p", "q", "r")]
    labels = (["--label", "agent=x", "--label", "job=1"], ["--label", "agent=z", "--label", "kept=1"], ["--label", "agent=y", "--label", "job=1"])
    pids = [up(box, path, *flags)["a"]["pid"] for path, flags in zip(paths, labels)]
    up(box, paths[1], "--label", "agent=x")
    seen = box.stack("status", "--label", "agent=x", "--json").data["checkouts"]
    check({c["path"] for c in seen} == {str(paths[0]), str(paths[1])}, f"status: {seen}")
    seen = box.stack("status", "--label", "agent=x", "--label", "kept=1", "--json").data["checkouts"]
    check([c["path"] for c in seen] == [str(paths[1])], f"another key's label was lost: {seen}")
    both = box.stack("logs", "--label", "agent=x", "--label", "job=1", "--json").data["checkouts"]
    check([c["path"] for c in both] == [str(paths[0])], f"logs: {both}")
    box.stack("down", "--label", "agent=x", "--label", "job=1", "--json").ok()
    check([alive(pid) for pid in pids] == [False, True, True], "`down` needs every label")
    box.stack("down", "--label", "agent=x", "--json").ok()
    check([alive(pid) for pid in pids] == [False, False, True], "`down --label` stopped the wrong checkouts")
    fresh = box.stack("up", "--json", cwd=paths[0]).data["session"]
    check(not fresh.get("labels"), f"labels outlived `down`: {fresh}")


@case("lifecycle.crash.service_killed")
def _(box):
    """A killed database is reported with its reason, refused to tasks, and `up` brings its data back."""
    path = ready(box, PG + service("a", 'depends_on = ["postgres"]\n') + service("b") + task("t", "true", 'services = ["postgres"]\n'))
    first = up(box, path)
    sql(box, path, "create table kept as select 7 as n")
    kill(box, first["postgres"]["pid"])
    sick = box.stack("status", "--json", cwd=path)
    item = by_service(sick.json["data"])["postgres"]
    check(sick.code == 1 and item["reason_code"] in ("not_running", "process_dead"), f"status: {sick.brief}")
    check("DATABASE_URL" in item["withheld"] and "endpoints" not in item, f"status: {sick.brief}")
    box.stack("run", "--json", "t", cwd=path).fails("service_unavailable", 70)
    second = up(box, path)
    check(sql(box, path, "select n from kept") == "7", "the data did not survive the crash")
    check(second["a"]["pid"] != first["a"]["pid"], "a dependant kept its dead connection")
    check(second["b"]["pid"] == first["b"]["pid"], "`up` restarted an unrelated service")


@case("lifecycle.crash.supervisor_killed_then_up")
def _(box):
    """After the supervisor dies `status` fails and withholds endpoints; `up` replaces every process and keeps data."""
    path = ready(box, PG + service("a"))
    first = up(box, path)
    sql(box, path, "create table kept as select 7 as n")
    kill(box, parent(first["a"]["pid"]))
    sick = box.stack("status", "--json", cwd=path)
    check(sick.code == 1 and all(not c["ready"] for c in sick.json["data"]["checks"]), f"status: {sick.brief}")
    check(POISON in environment(box, path)["DATABASE_URL"], "exec handed out an orphan's address")
    second = up(box, path)
    check(not any(alive(c["pid"]) for c in first.values()), "`up` left orphans running")
    check(second["a"]["port"] == first["a"]["port"], "recovery changed the port")
    check(sql(box, path, "select n from kept") == "7", "the data did not survive")


@case("lifecycle.crash.supervisor_killed_then_down")
def _(box):
    """`down` alone stops and confirms every service a killed supervisor left."""
    path = ready(box, PG + service("a", before="/bin/sleep 60 & echo $! > helper; "))
    checks = up(box, path)
    kill(box, parent(checks["a"]["pid"]))
    check(box.stack("down", "--json", cwd=path).data["confirmed"], "`down` was not confirmed")
    pids = [*(c["pid"] for c in checks.values()), int((path / "helper").read_text())]
    check(not any(alive(pid) for pid in pids) and not listening(checks["postgres"]["port"]), "`down` left orphans")
    check(not status(box, path)["started"], "the checkout still counts as started")


@case("lifecycle.crash.cli_killed_mid_up")
def _(box):
    """After `up` is killed half way `status` is unhealthy, the next `up` ends with one process, and `down` leaves none."""
    path = ready(box, service("a", 'ready_cmd = "test -f go"\n', before="echo $$ >> pids; "))
    for number in (signal.SIGTERM, signal.SIGKILL):
        (path / "pids").unlink(missing_ok=True)
        child = box.popen("up", cwd=path, stderr=subprocess.DEVNULL)
        pids = wait_until(lambda: (path / "pids").exists() and (path / "pids").read_text().split(), message="never started")
        child.send_signal(number)
        code = child.wait(20)
        check(code in (-number, 128 + number), f"`up` exited {code} on signal {number}")
        half = box.stack("status", "--json", cwd=path)
        check(half.code == 1 and half.json["data"]["started"] and not half.json["data"]["healthy"], f"status: {half.brief}")
        box.stack("exec", "--json", "--require", "a", "--", "/usr/bin/true", cwd=path).fails("service_unavailable", 70)
        if number == signal.SIGTERM:
            check(box.stack("down", "--json", cwd=path).data["confirmed"], "`down` was not confirmed")
            check(not any(alive(pid) for pid in pids), f"`down` left {pids}")
    (path / "go").touch()
    pid = up(box, path)["a"]["pid"]
    running = [int(p) for p in (path / "pids").read_text().split() if alive(p)]
    check(running == [pid], f"running {running}, reported {pid}")
    box.stack("status", cwd=path).ok()


@case("lifecycle.crash.cli_killed_mid_exec")
def _(box):
    """A command whose Stack process was killed is still found, so `down` does not claim the checkout is clear."""
    path = ready(box, service("a"))
    up(box, path)
    child = box.popen("exec", "--", PY, path / "trap.py", cwd=path)
    command = int(written(path / "trap"))
    child.kill()
    child.wait()
    try:
        held_up = box.stack("down", "--json", cwd=path).fails("stop_unconfirmed", 70)
        check(command in [d.get("pid") for d in held_up.json["error"]["details"]], f"details: {held_up.brief}")
        check(alive(command), "`down` stopped the user's command")
    finally:
        kill(box, command)
    check(box.stack("down", "--json", cwd=path).data["confirmed"], "`down` stays unconfirmed after the command ended")


@case("lifecycle.worktrees.isolated_databases")
def _(box):
    """Two worktrees started together never reach each other's database, even with the other's address exported."""
    main = ready(box, PG)
    tree = box.worktree(main, "w")
    with ThreadPoolExecutor(2) as pool:
        first, second = pool.map(lambda path: up(box, path)["postgres"], (main, tree))
    check(first["port"] != second["port"] and first["pid"] != second["pid"], "the worktrees share a server")
    sql(box, main, "create table mine as select 'main' as who")
    check(sql(box, tree, "select to_regclass('mine') is null") == "t", "a worktree sees the other's table")
    for address in ("", '"$DATABASE_URL"'):
        script = f"psql {address} -XAtqc \"select to_regclass('mine') is null\""
        leaked = box.stack("exec", "--", "sh", "-c", script, cwd=tree, env=first["endpoints"]).ok()
        check(leaked.out.strip() == "t", "an exported address reached the other worktree's database")
    box.stack("down", "--purge", cwd=tree).ok()
    check(sql(box, main, "select who from mine") == "main", "purging one worktree touched the other")
    after = environment(box, tree, env=first["endpoints"])
    check(str(first["port"]) not in after.get("DATABASE_URL", "") and after.get("PGPORT") != str(first["port"]), f"a stopped worktree was given the other's address: {after}")


@case("lifecycle.run_up.only_declared", "goal")
def _(box):
    """`run --up` starts just the task's service, and a second run is satisfied with that."""
    path = ready(box, service("a") + service("b", before="touch b-ran; ") + task("t", "echo ok", 'services = ["a"]\n'))
    pids = set()
    for _ in range(2):
        data = box.stack("run", "--up", "--json", "t", cwd=path).data
        check(data["stdout"] == "ok\n" and by_service(data)["a"]["ready"], f"run: {data}")
        pids.add(by_service(data)["a"]["pid"])
    check(len(pids) == 1, "the second run restarted the service")
    check(not (path / "b-ran").exists(), "`run --up` started a service the task does not declare")


@case("lifecycle.run_up.with_dependencies", "goal")
def _(box):
    """`run --up` also starts what the declared service depends on, and still nothing else."""
    path = ready(box, service("a") + service("b", 'depends_on = ["a"]\n') + service("c", before="touch c-ran; ") + task("t", "echo ok", 'services = ["b"]\n'))
    data = box.stack("run", "--up", "--json", "t", cwd=path).data
    check(data["stdout"] == "ok\n" and by_service(data)["a"]["ready"] and by_service(data)["b"]["ready"], f"run: {data}")
    check(not (path / "c-ran").exists(), "`run --up` started an unrelated service")


@case("lifecycle.run_up.no_services", "goal")
def _(box):
    """`run --up` of a task that declares no services starts none."""
    path = ready(box, service("a", before="touch a-ran; ") + task("t", "echo ok", "services = []\n"))
    check(box.stack("run", "--up", "t", cwd=path).ok().out == "ok\n", "the task did not run")
    check(not (path / "a-ran").exists(), "`run --up` started a service for a task that needs none")


@case("lifecycle.run_up.unrelated_failure", "goal")
def _(box):
    """A broken service or a taken port the task does not need cannot stop `run --up`."""
    path = ready(box, service("a") + service("b", before="exit 3; ") + service("c") + task("t", "echo ok", 'services = ["a"]\n'))
    with held(by_service(status(box, path))["c"]["port"]):
        check(box.stack("run", "--up", "t", cwd=path).ok().out == "ok\n", "the task did not run")


@case("lifecycle.run_up.grows_later", "goal")
def _(box):
    """After a partial start, another task's `run --up` and then `up` add services and keep the running ones."""
    tasks = task("one", "true", 'services = ["a"]\n') + task("two", "true", 'services = ["b"]\n')
    path = ready(box, service("a") + service("b") + service("c", before="touch c-ran; ") + tasks)
    pid = by_service(box.stack("run", "--up", "--json", "one", cwd=path).data)["a"]["pid"]
    grown = by_service(box.stack("run", "--up", "--json", "two", cwd=path).data)
    check(grown["b"]["ready"] and grown["a"]["pid"] == pid, f"the second task replaced the first's service: {grown}")
    check(not (path / "c-ran").exists(), "an undeclared service was started")
    full = up(box, path)
    check({name for name, item in full.items() if item["ready"]} == {"a", "b", "c"} and (path / "c-ran").exists(), f"`up` did not complete the stack: {full}")
    check((full["a"]["pid"], full["b"]["pid"]) == (pid, grown["b"]["pid"]), "`up` replaced a running service")
