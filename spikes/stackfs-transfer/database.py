"""Real Stack and Postgres in a single disposable Linux account."""
import hashlib
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
from pathlib import Path
import platform
import shutil
import subprocess
import tempfile
import threading
import time

from capture import ENV, git, require

ARCHIVE = Path("/lab/postgres.tar.gz")
PLATFORM = {"x86_64": "linux-x64", "aarch64": "linux-arm64"}.get(platform.machine())
ASSET = f"/usharma123/stack-binaries/releases/download/postgres-17.12/postgresql-17.12-{PLATFORM}.tar.gz"
MANIFEST = b"""[lock]
platforms = ["current"]
[services.postgres]
preset = "postgres"
version = "17"
init = ["seed"]
[tasks.seed]
run = "psql -X -v ON_ERROR_STOP=1 -f seed.sql"
services = ["postgres"]
[tasks.test]
run = "python3 -B check.py"
services = ["postgres"]
"""
CHECK = b"""from pathlib import Path
import subprocess

marker = Path('marker').read_text()
if marker not in ('a', 'b') or Path('new/expected').read_text() != marker or Path('old').exists():
    raise RuntimeError('wrong captured working tree')
cmd = ['psql', '-XAtq', '-v', 'ON_ERROR_STOP=1', '-c']
if subprocess.check_output(cmd + ['select value from evidence']) != b'seed\\n':
    raise RuntimeError('expected only the seed')
subprocess.run(cmd + [f"insert into evidence values ('{marker}')"], check=True)
"""


def project():
    # As in tests/support/native.rs, pin one real archive and install it over loopback.
    lock = f"""version = 4
[[service]]
name = "postgres"
tool = "postgres"
requested = "17"
resolved = "17.12"
platforms = ["{PLATFORM}"]
[[service.target]]
platform = "{PLATFORM}"
bin = ["bin"]
[[service.target.artifact]]
role = "main"
url = "https://github.com{ASSET}"
sha256 = "{hashlib.sha256(ARCHIVE.read_bytes()).hexdigest()}"
size = {ARCHIVE.stat().st_size}
format = "tar.gz"
strip = 1
checksum = "computed"
"""
    return {"stack.toml": MANIFEST, "stack.lock": lock.encode(), "marker": b"base", "old": b"delete",
            "seed.sql": b"CREATE TABLE evidence (value text PRIMARY KEY);\nINSERT INTO evidence VALUES ('seed');\n",
            "check.py": CHECK}


def run_stack(run, *args, extra=None):
    home = run.parent
    env = ENV | {"HOME": str(home), "STACK_STATE_DIR": str(home / "state"),
                 "STACK_CACHE_DIR": str(home / "cache"), "STACK_DATA_DIR": str(home / "store")}
    p = subprocess.run(["/lab/stack", *args], cwd=run, env=env | (extra or {}), stdin=subprocess.DEVNULL,
                       capture_output=True, text=True, timeout=100)
    require(p.returncode == 0, f"stack {args} failed: {p.stdout[-1600:]} {p.stderr[-800:]}")
    return p.stdout.strip()


def stack(run, *args, **kwargs):
    return json.loads(run_stack(run, "--json", *args, **kwargs))["data"]


class Release(BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path != ASSET:
            return self.send_error(404)
        self.send_response(200)
        self.send_header("Content-Length", str(ARCHIVE.stat().st_size))
        self.end_headers()
        with ARCHIVE.open("rb") as f:
            shutil.copyfileobj(f, self.wfile)


def install(run):
    with HTTPServer(("127.0.0.1", 0), Release) as server:
        thread = threading.Thread(target=server.serve_forever, args=(0.05,))
        thread.start()
        try:
            origin = "http://127.0.0.1:" + str(server.server_port)
            stack(run, "install", extra={"STACK_TEST_ARTIFACT_ORIGIN": origin})
        finally:
            server.shutdown()
            thread.join()


def sql(run, query):
    return run_stack(run, "exec", "--", "psql", "-XAtq", "-v", "ON_ERROR_STOP=1", "-c", query)


def restore_step(up):
    step, = [s for s in up["steps"] if s["step"] == "restore_snapshot"]
    require(step["status"] == "ok" and step["detail"]["snapshot"] == "seeded", "missing restore")
    return step["detail"]


def exercise(home, run, op, stream):
    seed = op == "pg-seed"
    stack(run, "compile", "--locked")
    if seed:
        install(run)
    args = () if seed else ("--from-snapshot", "seeded")
    try:
        start = time.perf_counter()
        up = stack(run, "up", *args)
        elapsed = round((time.perf_counter() - start) * 1000, 2)
        check, = up["checks"]
        require(check["ready"] and check["identity"] == "instance", "unverified service")
        init = up["init"]["postgres"]
        require(init["status"] == "done" and init.get("ran", []) == (["seed"] if seed else []),
                "unexpected init tasks")
        data = sql(run, "show data_directory")
        require(sql(run, "select inet_server_addr(), inet_server_port(), current_setting('server_version_num')")
                == f'127.0.0.1|{check["port"]}|170012', "wrong Postgres instance")
        if seed:
            require(sql(run, "select value from evidence") == "seed", "seed missing")
            stack(run, "snapshot", "save", "seeded")
        listing = stack(run, "snapshot", "list")
        project_id = listing["project"]
        snapshot, = listing["snapshots"]
        require(project_id["kind"] == "git" and project_id["subdir"] == ""
                and project_id["git_common_dir"] == str(home / "postgres.git")
                and snapshot["name"] == "seeded" and snapshot["project"] == project_id["id"]
                and snapshot["services"]["postgres"]["init"] == "done", "wrong snapshot identity")
        result = dict(op=op, up_ms=elapsed, project=project_id["id"], data=data, port=check["port"],
                      initialized=init.get("ran", []), snapshot_bytes=snapshot["services"]["postgres"]["bytes"])
        if seed:
            # Same files and Stack state, different Git common directory.
            with tempfile.TemporaryDirectory(dir=home) as tmp:
                other = Path(tmp)
                git(other, "init", "-q", "--template=")
                for name in ("stack.toml", "stack.lock"):
                    shutil.copyfile(run / name, other / name)
                control = stack(other, "snapshot", "list")
                require(control["project"]["kind"] == "git" and control["project"]["id"] != result["project"]
                        and control["snapshots"] == [], "another repository saw the seed")
                result["other_repo_snapshots"] = 0
        if not seed:
            restored = restore_step(up)
            item, = restored["restored"]
            require(not restored["skipped"] and item["data_dir"] == data, "data was not restored")
            run_stack(run, "run", "test")
            values = "select value from evidence order by value"
            expected = op[-1] + "\nseed"
            require(sql(run, values) == expected, "wrong test mutation")
            # A second up must not overwrite a checkout's own writes.
            again = restore_step(stack(run, "up", *args))
            require(not again["restored"] and [s["data_dir"] for s in again["skipped"]] == [data],
                    "existing data was replaced")
            if op == "pg-a":
                print(json.dumps({"ready": True}), flush=True)
                require(stream.readline(10) == b"done\n", "second checkout did not finish")
            require(sql(run, values) == expected, "checkout data leaked or was lost")
            result.update(copy=item["copy"], rows=expected.splitlines(), repeat_skipped=True)
        return result
    finally:
        purge = stack(run, "down", "--purge")["purge"]
        require(purge["complete"] and not any(Path(s["dir"]).exists() for s in purge["data"]),
                "incomplete database cleanup")


def cleanup(home, checkout):
    mirror = home / "postgres.git"
    with checkout(mirror, git(mirror, "rev-parse", "base").decode().strip()) as run:
        stack(run, "snapshot", "rm", "seeded")
        require(not stack(run, "snapshot", "list")["snapshots"], "snapshot leaked")
    require(not list((home / "state/data").rglob("PG_VERSION")), "Postgres data leaked")
