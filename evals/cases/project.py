"""Project commands: init, compile, inspect, install, env, doctor, bundles, and behaviour every command shares."""
from concurrent.futures import ThreadPoolExecutor
import contextlib
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import plistlib
import pty
import re
import select
import subprocess
import threading
import tomllib
from urllib.parse import parse_qs, urlparse

from cases.common import POISON, kill, said
from harness import LOCK, PG, REDIS, STORE, WEB, case, check

CATALOGUE = Path(__file__).resolve().parents[2] / "docs/user/errors.md"
LOCAL = '[tools]\ngit = "system"\n'
TASK = '[tasks.hello]\nrun = "echo hello"\nservices = []\n'
DUMP = "import json, os; print(json.dumps(dict(os.environ)))"
PING = """import os, socket, urllib.parse
url = urllib.parse.urlparse(os.environ["REDIS_URL"])
words = [word for word in (url.username, url.password) if word]
with socket.create_connection((url.hostname, url.port), 5) as link:
    link.sendall((" ".join(["AUTH", *words]) + "\\r\\nPING\\r\\n").encode())
    print(link.makefile("rb").read(12))
"""
TEAM = """[bundle]
name = "team"
version = "1.0.0"
[env]
LEVEL = "debug"
HERE = "{{bundle_dir}}/data"
[tasks.greet]
run = "team-cli"
services = []
[paths]
bin = ["bin"]
"""


def tree(path):
    """Every path under `path` outside .git with its content, so any write shows."""
    found = {}
    for entry in sorted(path.rglob("*")):
        relative = entry.relative_to(path)
        if ".git" not in relative.parts:
            found[str(relative)] = os.readlink(entry) if entry.is_symlink() else entry.read_bytes() if entry.is_file() else None
    return found


def use(*sources):
    """`[[use]]` tables for bundle sources."""
    return "".join(f'[[use]]\nbundle = "{source}"\n' for source in sources)


def bundle(box, name, toml, files=None):
    """Write a bundle directory beside the checkouts."""
    path = box.root / name
    box.write(path, {"bundle.toml": toml, **(files or {})})
    return path


def team(box):
    """The `team` bundle with its command."""
    return bundle(box, "team", TEAM, {"bin/team-cli": "", "bin/tool.sh": "#!/bin/sh\necho tool\n"})


def shell(box, name, path, script, **extra):
    """Run `script` in a real shell with the tested binary as `stack` on PATH and return the process."""
    tools = box.root / "bin"
    tools.mkdir(exist_ok=True)
    with contextlib.suppress(FileExistsError):
        (tools / "stack").symlink_to(box.binary)
    options = {"bash": ["--noprofile", "--norc"], "zsh": ["-f"]}[name]
    return subprocess.run([f"/bin/{name}", *options, "-c", script], cwd=path, capture_output=True, text=True, timeout=60,
                          env={**box.env, "PATH": f"{tools}:{box.env['PATH']}", **extra})


def loaded(box, name, path, **extra):
    """The environment a program sees after `eval "$(stack env)"` in a real shell."""
    done = shell(box, name, path, f"eval \"$(stack env --shell {name})\" && exec /usr/bin/python3 -c '{DUMP}'", **extra)
    check(done.returncode == 0, f"{name} could not load the environment: {done.stderr[-500:]}")
    return json.loads(done.stdout)


def fish(script):
    """The variables a fish script leaves set; anything but a comment, `set -gx NAME VALUE` or `set -e NAME...` fails."""
    word = r"""(?:'(?:[^'\\]|\\.)*'|"(?:[^"\\$]|\\.)*"|[\w/.:,=@%+-]|\\.)+"""
    found = {}
    for match in re.finditer(rf"[ \t]*(?:#[^\n]*|set -gx (\w+) (?:\(string split : -- )?({word})\)?|set -e ([\w ]+)|([^\s#][^\n]*))?(?:\n|;|$)", script, re.S):
        name, value, erased, other = match.groups()
        check(not other, f"not a plain assignment: {other}")
        for gone in (erased or "").split():
            found.pop(gone, None)
        if name:
            parts = re.findall(r"""'((?:[^'\\]|\\.)*)'|"((?:[^"\\]|\\.)*)"|([^'"\\]|\\.)""", value, re.S)
            found[name] = "".join(re.sub(r"\\(['\\])", r"\1", a) if a else re.sub(r'\\(["\\$])', r"\1", b) if b else c[-1:] for a, b, c in parts)
    return found


def catalogue(markdown):
    """The rows of an error table as (code, retryable, next command)."""
    cells = [line.strip("| ").split(" | ") for line in markdown.splitlines() if line.startswith("| `")]
    return [(row[0].strip("`"), row[-2] == "yes", row[-1].strip("`").replace("-", "", row[-1] == "-")) for row in cells]


def singled_out(hint, word, *others):
    """Whether a hint names `word`, and before any other candidate."""
    return word in hint and all(other not in hint.split(word)[0] for other in others)


def terminal(box, *args, cwd):
    """Run `stack` with a terminal as stderr and return its exit code and what the terminal showed."""
    master, slave = pty.openpty()
    try:
        child = subprocess.run([box.binary, *args], cwd=cwd, env=box.env, stdin=subprocess.DEVNULL,
                               stdout=subprocess.DEVNULL, stderr=slave, timeout=60)
        shown = b""
        while select.select([master], [], [], 0.2)[0]:
            shown += os.read(master, 65536)
        return child.returncode, shown.decode()
    finally:
        os.close(master)
        os.close(slave)


def plist(text):
    """Parse a property list with the system's own parser, as launchd does."""
    done = subprocess.run(["/usr/bin/plutil", "-convert", "binary1", "-o", "-", "-"], input=text.encode(), capture_output=True)
    check(done.returncode == 0, f"not a property list: {done.stdout} {done.stderr}")
    return plistlib.loads(done.stdout)


def compiled_error(box, toml, name):
    """Compile `toml` in a project of its own and return the error object."""
    path = box.project(name, toml, git=False)
    return box.stack("compile", "--json", cwd=path).fails(exit_code=70).json["error"]


def follow(box, error, path):
    """Run the first command an error offers in `next`, from another directory."""
    command = error["next"][0]["command"]
    check(command[:3] == ["stack", "-C", str(path)], f"next does not name this checkout: {command}")
    return box.stack(*command[1:], cwd=box.home)


@contextlib.contextmanager
def registry():
    """An in-memory OCI registry on a loopback port: yields its host and its blobs and tags."""
    blobs, tags = {}, {}

    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, *_):
            pass

        def reply(self, status, body=b"", **headers):
            self.send_response(status)
            for key, value in headers.items():
                self.send_header(key.replace("_", "-"), value)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            if self.command != "HEAD":
                self.wfile.write(body)

        def body(self):
            return self.rfile.read(int(self.headers.get("Content-Length") or 0))

        def do_GET(self):
            _, kind, name = self.path.rsplit("/", 2)
            if kind == "blobs" and name in blobs:
                return self.reply(200, blobs[name], Docker_Content_Digest=name)
            if kind == "manifests" and name in tags:
                media, body = tags[name]
                return self.reply(200, body, Content_Type=media, Docker_Content_Digest="sha256:" + hashlib.sha256(body).hexdigest())
            return self.reply(200 if self.path == "/v2/" else 404)

        do_HEAD = do_GET

        def do_POST(self):
            self.body()
            self.reply(202, Location=self.path.rstrip("/") + "/one")

        def do_PUT(self):
            body, url = self.body(), urlparse(self.path)
            digest = "sha256:" + hashlib.sha256(body).hexdigest()
            if "/blobs/uploads/" in url.path:
                if parse_qs(url.query).get("digest") != [digest]:
                    return self.reply(400)
                blobs[digest] = body
            else:
                tags[url.path.rsplit("/", 1)[1]] = tags[digest] = (self.headers["Content-Type"], body)
            return self.reply(201, Docker_Content_Digest=digest)

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    server.daemon_threads = True
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        yield f"127.0.0.1:{server.server_port}", blobs, tags
    finally:
        server.shutdown()
        server.server_close()


@case("project.init.writes_the_named_tools_and_services")
def _(box):
    """`init` writes exactly what was named, nothing else, and the result compiles."""
    path = box.project()
    box.stack("init", "--tool", "git=system", "--tool", "uv", "--tool", "python=3.13", "--service", "db=postgres@17",
              "--service", "redis", "--json", cwd=path).ok()
    check(set(tree(path)) == {"stack.toml"}, f"init wrote {set(tree(path))}")
    written = tomllib.loads((path / "stack.toml").read_text())
    check(written["tools"] == {"git": "system", "uv": "latest", "python": "3.13"}, f"tools: {written['tools']}")
    check(written["services"] == {"db": {"preset": "postgres", "version": "17"}, "redis": {"preset": "redis"}}, f"services: {written['services']}")
    other = box.project("q")
    box.stack("init", "--tool", "git=system", "--service", "db=postgres@17", "--service", "redis", cwd=other).ok()
    (other / "stack.toml").write_text(LOCK + (other / "stack.toml").read_text())
    check(set(box.stack("compile", "--json", cwd=other).data["ports"]) == {"db", "redis"}, "the services init wrote do not compile")
    box.stack("compile", "--locked", cwd=other).ok()


@case("project.init.never_replaces_a_manifest")
def _(box):
    """An existing stack.toml, even an invalid one or a dangling link, survives `init` untouched."""
    path = box.project(files={"stack.toml": "mine ["})
    for flags in ([], ["--detect"], ["--tool", "git=system"]):
        box.stack("init", *flags, "--json", cwd=path).fails("project_exists", 70)
    check((path / "stack.toml").read_text() == "mine [", "init changed an existing file")
    linked = box.project("q")
    (linked / "stack.toml").symlink_to(box.root / "elsewhere")
    box.stack("init", "--json", cwd=linked).fails("project_exists", 70)
    check((linked / "stack.toml").is_symlink() and not (box.root / "elsewhere").exists(), "init followed a dangling link")
    below = path / "sub"
    below.mkdir()
    box.stack("init", "--json", "-C", below).ok()
    check((below / "stack.toml").is_file(), "-C did not choose the directory init writes in")


@case("project.init.concurrent_calls_have_one_winner")
def _(box):
    """Of several simultaneous `init`s exactly one writes, and the file is that one's in full."""
    path = box.project()
    with ThreadPoolExecutor(8) as pool:
        results = list(pool.map(lambda n: box.stack("init", "--tool", f"tool{n}=1.{n}", "--json", cwd=path), range(8)))
    winners = [n for n, result in enumerate(results) if result.code == 0]
    check(len(winners) == 1, f"{len(winners)} inits succeeded")
    for n, result in enumerate(results):
        if n not in winners:
            result.fails("project_exists", 70)
    check(tomllib.loads((path / "stack.toml").read_text())["tools"] == {f"tool{winners[0]}": f"1.{winners[0]}"}, "the file is not the winner's")
    check(set(tree(path)) == {"stack.toml"}, f"init left {set(tree(path))}")


@case("project.init.bad_requests_write_nothing")
def _(box):
    """A malformed --tool or an unknown preset is a usage error and leaves no file."""
    path = box.project()
    for flags in (["--tool", "=3"], ["--tool", "python="], ["--service", "=redis"], ["--service", "db=nosuch"], ["--service", "nosuch@1"]):
        box.stack("init", *flags, "--json", cwd=path).fails("usage", 2)
        check(not tree(path), f"init {flags} left {set(tree(path))}")


@case("project.init.never_writes_what_compile_refuses", "goal")
def _(box):
    """`init` refuses or warns about a request the next `compile` is certain to reject."""
    silent = []
    for n, flags in enumerate((["--tool", "pyhton=3.13"], ["--service", "postgres", "--service", "db=postgres"])):
        result = box.stack("init", *flags, "--json", cwd=box.project(f"p{n}"))
        value = said(result)
        check(value["ok"] or not (box.root / f"p{n}/stack.toml").exists(), f"a refusal left a file: {result.brief}")
        told = json.dumps(value["data"].get("warnings") if value["ok"] else value["error"])
        if not all(name in told for name in (["pyhton"], ["postgres", "db"])[n]):
            silent.append(flags)
    check(not silent, f"init accepted without a word: {silent}")


@case("project.init.detects_tools")
def _(box):
    """`--detect` reads version files, manifests and mise pins with the documented precedence and names each source."""
    path = box.project(files={
        ".python-version": "3.12.4\n", "pyproject.toml": '[project]\nname = "x"\nrequires-python = ">=3.11"\n[tool.uv]\n',
        "package.json": '{"engines": {"node": ">=20 <23"}, "packageManager": "pnpm@9.15.9+sha512.abc"}',
        "go.mod": "module x\ngo 1.22.3\n", "rust-toolchain.toml": '[toolchain]\nchannel = "1.80.1"\n',
        ".tool-versions": "jq 1.7.1\nruby system\n"})
    found = {d["name"]: (d["kind"], d["value"], d["source"]) for d in box.stack("init", "--detect", "--json", cwd=path).data["detected"]}
    expected = {"python": ("tool", "3.12.4", ".python-version"), "uv": ("tool", "latest", "pyproject.toml"),
                "node": ("tool", ">=20 <23", "package.json"), "pnpm": ("tool", "9.15.9", "package.json"),
                "go": ("tool", "1.22.3", "go.mod"), "rust": ("tool", "1.80.1", "rust-toolchain.toml"),
                "jq": ("tool", "1.7.1", ".tool-versions")}
    check(found == expected, f"detected {found}")
    check(tomllib.loads((path / "stack.toml").read_text())["tools"] == {k: v[1] for k, v in expected.items()}, "stack.toml differs from `detected`")
    bound = box.project("q", files={"pyproject.toml": '[project]\nname = "x"\nrequires-python = ">=3.12"\n', ".nvmrc": "22.11.0\n",
                                    "package.json": '{"engines": {"node": ">=18"}}', "bun.lock": "{}"})
    found = {d["name"]: d["value"] for d in box.stack("init", "--detect", "--json", cwd=bound).data["detected"]}
    check(found == {"python": "3.12", "node": "22.11.0", "bun": "latest"}, f"detected {found}")


@case("project.init.detects_services")
def _(box):
    """`--detect` turns compose images and example URLs into presets and reports what it cannot supply."""
    path = box.project(files={
        "compose.yaml": "services:\n  db:\n    image: pgvector/pgvector:0.8.1-pg17\n  cache:\n    image: redis:7.2\n  mq:\n    image: rabbitmq:3\n",
        ".env.example": "NATS_URL=nats://localhost\nMEILI_URL=http://localhost:7700\nSMTP_URL=smtp://localhost\n"})
    data = box.stack("init", "--detect", "--json", cwd=path).data
    services = tomllib.loads((path / "stack.toml").read_text())["services"]
    check(services == {"postgres": {"preset": "postgres", "version": "17"}, "redis": {"preset": "redis", "version": "7"},
                       "nats": {"preset": "nats"}, "meilisearch": {"preset": "meilisearch"}}, f"services: {services}")
    found = {(d["kind"], d["name"], d["value"], d["source"]) for d in data["detected"]}
    check(found == {("service", "postgres", "postgres@17", "compose.yaml"), ("service", "redis", "redis@7", "compose.yaml"),
                    ("service", "nats", "nats", ".env.example"), ("service", "meilisearch", "meilisearch", ".env.example")}, f"detected {found}")
    images = {i["image"]: i for i in data["images"]}
    check(images["pgvector/pgvector:0.8.1-pg17"]["proposed"] == "postgres@17" and images["pgvector/pgvector:0.8.1-pg17"]["unsupported"], "the pgvector gap is not reported")
    check(images["redis:7.2"]["replacement"], "the Redis replacement is not reported")
    check(images["rabbitmq:3"]["proposed"] is None, "an unknown image got a preset")


@case("project.init.flags_win_over_detection")
def _(box):
    """--tool and --service replace a detected entry, and mise content that was not imported is a warning."""
    mise = '[tools]\njq = "1.7.1"\n"npm:prettier" = "3"\n[env]\nTOKEN = "x"\n[tasks.build]\nrun = "touch ran"\n'
    path = box.project(files={".mise.toml": mise, ".python-version": "3.12\n", ".env.example": "DATABASE_URL=postgres://localhost/x\n"})
    data = box.stack("init", "--detect", "--tool", "python=3.13", "--service", "postgres@17", "--json", cwd=path).data
    written = tomllib.loads((path / "stack.toml").read_text())
    check(written["tools"] == {"python": "3.13", "jq": "1.7.1"}, f"tools: {written['tools']}")
    check(written["services"] == {"postgres": {"preset": "postgres", "version": "17"}}, f"services: {written['services']}")
    check([d["name"] for d in data["detected"]] == ["jq"], f"detected {data['detected']}")
    warned = " ".join(data["warnings"])
    check(all(name in warned for name in ("npm:prettier", "TOKEN", "build")), f"warnings: {data['warnings']}")
    check((path / ".mise.toml").read_text() == mise and not (path / "ran").exists(), "init changed or ran the project's mise file")


@case("project.init.detection_stays_inside_the_directory")
def _(box):
    """Detection ignores links leading out, leaves oversized files unread, and reads nothing unless asked."""
    box.write(box.root, {"outside": "3.11.1\n"})
    path = box.project(files={"package.json": '{"engines": {"node": "20"}, "pad": "' + "x" * (257 * 1024) + '"}', "sub/go.mod": "module x\ngo 1.22\n"})
    (path / ".python-version").symlink_to(box.root / "outside")
    data = box.stack("init", "--detect", "--json", cwd=path).data
    check([(d["name"], d["value"]) for d in data["detected"]] == [("node", "latest")], f"detected {data['detected']}")
    (path / "stack.toml").unlink()
    data = box.stack("init", "--json", cwd=path).data
    check("detected" not in data and not data["tools"], f"init without --detect: {data}")


@case("project.compile.lock_is_deterministic")
def _(box):
    """Two unrelated checkouts with the same stack.toml get byte-identical locks, and recompiling changes nothing."""
    paths = [box.project(name, PG + REDIS + LOCAL + TASK) for name in ("a", "b")]
    for path in paths:
        check(box.stack("compile", "--json", cwd=path).data["lock_changed"], "the first compile reports no change")
    locks = [(path / "stack.lock").read_bytes() for path in paths]
    check(locks[0] == locks[1], "the same stack.toml gave different locks")
    check(not box.stack("compile", "--json", cwd=paths[0]).data["lock_changed"], "an unchanged compile reports a change")
    check((paths[0] / "stack.lock").read_bytes() == locks[0], "an unchanged compile rewrote stack.lock")
    pins = {s["name"]: s for s in tomllib.loads(locks[0].decode())["service"]}
    check(set(pins) == {"postgres", "redis"} and re.fullmatch(r"17(\.\d+)+", pins["postgres"]["resolved"]), f"pins: {pins}")
    for name, pin in pins.items():
        artifacts = [artifact for target in pin["target"] for artifact in target["artifact"]]
        check(artifacts and all(target["artifact"] for target in pin["target"]), f"{name} has no artifact: {pin}")
        check(all(a["url"].startswith("https://") and a["size"] > 0 and re.fullmatch("[0-9a-f]{64}", a["sha256"]) for a in artifacts), f"{name}: {artifacts}")
    clean = box.project("c", PG + REDIS + LOCAL + TASK, {"stack.lock": locks[0].decode()})
    box.stack("install", cwd=clean).ok()
    check("17." in box.stack("exec", "--", "postgres", "--version", cwd=clean).ok().out, "the lock alone does not install")


@case("project.compile.worktrees_share_the_lock_not_the_ports")
def _(box):
    """A new worktree accepts the committed lock unchanged and gets ports of its own that stay the same."""
    main = box.project(toml=PG + WEB)
    first = box.stack("compile", "--json", cwd=main).data["ports"]
    box.commit(main)
    trees = [box.worktree(main, name) for name in ("w1", "w2")]
    ports = [first] + [box.stack("compile", "--locked", "--json", cwd=path).data["ports"] for path in trees]
    numbers = [number for assigned in ports for number in assigned.values()]
    check(len(set(numbers)) == 6, f"checkouts share ports: {ports}")
    check(all(20000 <= number <= 29999 for number in numbers), f"ports outside the automatic range: {ports}")
    for path, assigned in zip([main, *trees], ports):
        check(box.stack("compile", "--json", cwd=path).data["ports"] == assigned, "ports moved on recompiling")
        check(box.git(path, "status", "--porcelain") == "", f"compile dirtied {path.name}: {box.git(path, 'status', '--porcelain')}")


@case("project.compile.locked_never_writes")
def _(box):
    """--locked refuses a missing or stale lock without writing, and the command it offers fixes it."""
    path = box.project(toml=LOCAL)
    error = box.stack("compile", "--locked", "--json", cwd=path).fails("lock_outdated", 70).json["error"]
    check(not (path / "stack.lock").exists(), "--locked wrote stack.lock")
    follow(box, error, path).ok()
    box.stack("compile", "--locked", cwd=path).ok()
    before = (path / "stack.lock").read_bytes()
    (path / "stack.toml").write_text(LOCK + LOCAL + 'tar = "system"\n')
    for command in ("compile --locked", "inspect", "install", "up", "exec -- true", "env"):
        verb, *rest = command.split()
        error = box.stack(verb, "--json", *rest, cwd=path).fails("lock_outdated", 70).json["error"]
    check((path / "stack.lock").read_bytes() == before, "a refusal changed stack.lock")
    follow(box, error, path).ok()
    box.stack("compile", "--locked", cwd=path).ok()
    box.stack("compile", "--locked", "--update", "--json", cwd=path).fails("usage", 2)


@case("project.compile.reassign_ports")
def _(box):
    """--reassign-ports gives fresh, lasting numbers to automatic ports, leaves pinned ones, and needs no lock change."""
    path = box.project(toml=WEB + '[services.fixed]\nrun = "sleep 60"\nport = 23456\n')
    before = box.stack("compile", "--json", cwd=path).data["ports"]
    lock = (path / "stack.lock").read_bytes()
    after = box.stack("compile", "--reassign-ports", "--json", cwd=path).data["ports"]
    check(after["web"] != before["web"], "the automatic port did not move")
    check(before["fixed"] == after["fixed"] == 23456, "the pinned port moved")
    check(box.stack("inspect", "--json", cwd=path).data["ports"] == after, "the new port did not last")
    check((path / "stack.lock").read_bytes() == lock, "ports leaked into stack.lock")


@case("project.compile.update_moves_a_branch")
def _(box):
    """A plain compile keeps the locked commit of a moved branch; only --update moves it, and says from where."""
    source = box.project("bundles", files={"node/bundle.toml": '[bundle]\nname = "n"\nversion = "1"\n[env]\nV = "1"\n'})
    first = box.git(source, "rev-parse", "HEAD").strip()
    path = box.project(toml=use(f"git+file://{source}?ref=main&dir=node"))
    data = box.stack("compile", "--json", cwd=path).data
    check(data["bundles"][0]["commit"] == first and data["stack"]["env"]["V"]["value"] == "1", f"bundles: {data['bundles']}")
    lock = (path / "stack.lock").read_bytes()
    box.write(source, {"node/bundle.toml": '[bundle]\nname = "n"\nversion = "1"\n[env]\nV = "2"\n'})
    box.commit(source)
    check(box.stack("compile", "--json", cwd=path).data["stack"]["env"]["V"]["value"] == "1", "a plain compile followed the branch")
    check((path / "stack.lock").read_bytes() == lock, "a plain compile rewrote the lock")
    data = box.stack("compile", "--update", "--json", cwd=path).data
    check(data["stack"]["env"]["V"]["value"] == "2" and data["bundles"][0]["moved_from"] == first, f"--update: {data['bundles']}")
    (path / "stack.toml").write_text(LOCK + use(f"git+file://{source}?ref=gone&dir=node"))
    box.stack("compile", "--json", cwd=path).fails("ref_not_found", 70)


@case("project.compile.failure_keeps_the_old_lock")
def _(box):
    """An unavailable release fails without touching stack.lock."""
    path = box.project(toml=LOCAL)
    box.stack("compile", cwd=path).ok()
    before = tree(path)
    (path / "stack.toml").write_text(LOCK + '[services.db]\npreset = "postgres"\nversion = "99"\n')
    error = box.stack("compile", "--json", cwd=path).fails("resolve_failed", 70).json["error"]
    check("99" in error["message"] and "postgres" in error["message"], f"the error does not name the request: {error}")
    check({**tree(path), "stack.toml": None} == {**before, "stack.toml": None}, "a failed compile wrote files")


@case("project.compile.lists_every_bad_request")
def _(box):
    """Several bad tool and preset requests are reported together, each with its own code and fix."""
    path = box.project(toml='[tools]\nnope = "1"\npython = "ref:abc"\nfmt = "npm:prettier"\n[services.cache]\npreset = "redis"\nversion = "5"\n')
    error = box.stack("compile", "--json", cwd=path).fails(exit_code=70).json["error"]
    codes = sorted(d["code"] for d in error["details"])
    check(codes == ["invalid_tool", "tool_unsupported", "tool_unsupported", "version_unavailable"], f"codes: {codes}")
    check(error["code"] in codes and all(d["hint"] for d in error["details"]), f"details: {error['details']}")
    text = box.stack("compile", cwd=path).fails(exit_code=70).err
    check(all(name in text for name in ("nope", "python", "fmt", "cache")), f"text output lists only some: {text}")
    check(not (path / "stack.lock").exists(), "a failed compile wrote stack.lock")


@case("project.compile.old_new_and_broken_locks")
def _(box):
    """Old locks are migrated by compile only, newer and malformed ones are refused, and --update repairs the latter."""
    path = box.project(toml=LOCAL)
    (path / "stack.lock").write_text("version = 3\n")
    for command in (["inspect"], ["compile", "--locked"], ["install"], ["status"]):
        box.stack(*command, "--json", cwd=path).fails("lock_outdated", 70)
    box.stack("compile", cwd=path).ok()
    check(tomllib.loads((path / "stack.lock").read_text())["version"] == 4, "compile did not migrate the lock")
    for text in ("version = 99\n", "version = [\n"):
        (path / "stack.lock").write_text(text)
        box.stack("compile", "--json", cwd=path).fails("lock_invalid", 70)
        box.stack("inspect", "--json", cwd=path).fails("lock_invalid", 70)
        check((path / "stack.lock").read_text() == text, "a refused lock was rewritten")
    box.stack("compile", "--update", cwd=path).ok()
    box.stack("compile", "--locked", cwd=path).ok()


@case("project.compile.platform_policy")
def _(box):
    """A platform without a build is one warning under best-effort and a refusal under required."""
    listed = '[lock]\nplatforms = ["macos-arm64", "macos-x64"]\nartifacts = "{}"\n' + REDIS
    path = box.project(toml=listed.format("required"))
    error = box.stack("compile", "--json", cwd=path).fails("artifact_unlocked", 70).json["error"]
    check([(d["name"], d["platform"]) for d in error["details"]] == [("redis", "macos-x64")], f"details: {error['details']}")
    check(not (path / "stack.lock").exists(), "a refused policy wrote stack.lock")
    (path / "stack.toml").write_text(listed.format("best-effort"))
    check(any("macos-x64" in w for w in box.stack("compile", "--json", cwd=path).data["warnings"]), "the missing build is not reported")
    check(not any("macos-x64" in w for w in box.stack("compile", "--json", cwd=path).data.get("warnings", [])), "the missing build is reported again")


@case("project.compile.compose_conflicts")
def _(box):
    """A pin that disagrees with the project's compose file warns in compile and inspect and fails doctor."""
    path = box.project(toml=PG, files={"compose.yaml": "services:\n  db:\n    image: postgres:16\n"})
    for command in ("compile", "inspect"):
        check(any("postgres:16" in w for w in box.stack(command, "--json", cwd=path).data.get("warnings", [])), f"{command} does not warn")
    details = box.stack("doctor", "--json", cwd=path).fails("doctor_failed", 70).json["error"]["details"]
    check(any("postgres:16" in d["detail"] for d in details if not d["ok"]), "doctor does not name the image")


@case("project.compile.refuses_an_unknown_preset", "goal")
def _(box):
    """An unknown preset fails at compile, not at the first `up`."""
    path = box.project(toml='[services.db]\npreset = "postgress"\n')
    box.stack("compile", "--json", cwd=path).fails("unlocked_service", 70)


@case("project.compile.mentions_a_missing_path_tool", "goal")
def _(box):
    """A `path:` tool whose directory is missing is named by compile, in a warning or a refusal."""
    path = box.project(toml='[tools]\nmine = "path:nowhere"\n')
    value = said(box.stack("compile", "--json", cwd=path))
    told = json.dumps(value["data"].get("warnings") if value["ok"] else value["error"])
    check("mine" in told and "nowhere" in told, f"compile says {told}")


@case("project.inspect.previews_and_checks_without_writing")
def _(box):
    """inspect previews an uncompiled project, agrees with compile afterwards, reports drift, and never writes."""
    path = box.project(toml=PG + WEB + TASK)
    before = tree(path)
    data = box.stack("inspect", "--json", cwd=path).data
    pin = next(v for v in data["versions"] if v["name"] == "postgres")
    check(pin["requested"] == "17" and pin["resolved"] is None and not data["written"], f"preview: {pin}")
    check(tree(path) == before, "inspect wrote into the checkout")
    written = box.stack("compile", "--json", cwd=path).data
    data = box.stack("inspect", "--json", "--all-skills", cwd=path).data
    check(all(data[key] == written[key] for key in ("stack", "ports", "versions")), "inspect and compile disagree")
    check(set(data["stack"]["tasks"]) == {"hello"} and set(data["ports"]) == {"postgres", "web"}, f"inspect: {data}")
    (path / "stack.toml").write_text(LOCK + REDIS)
    before = tree(path)
    box.stack("inspect", "--json", cwd=path).fails("lock_outdated", 70)
    check(tree(path) == before, "inspect wrote into the checkout")


@case("project.skill.reports_what_is_available")
def _(box):
    """Skills are listed per pinned tool with a status, and asking for one that is not available is skill_not_found."""
    path = box.project(toml=LOCAL + REDIS)
    data = box.stack("inspect", "--json", cwd=path).data
    check({s["status"] for s in data["skills"]} == {"unavailable"}, f"without a lock: {data['skills']}")
    check(any("skills_unavailable" in w for w in data["warnings"]), f"warnings: {data['warnings']}")
    box.stack("compile", cwd=path).ok()
    box.stack("install", cwd=path).ok()
    git, server = sorted(box.stack("inspect", "--json", cwd=path).data["skills"], key=lambda s: s["version"] is not None)
    check((git["tool"], git["status"], git["version"]) == ("git", "no_skill", None) and git["reason"], f"system tool: {git}")
    check(server["services"] == ["redis"] and server["status"] == "no_skill", f"service tool: {server}")
    for tool in ("git", "nosuch"):
        box.stack("skill", tool, "--json", cwd=path).fails("skill_not_found", 70)


@case("project.install.prepares_without_starting")
def _(box):
    """install needs a current lock, builds the Postgres template once, makes the tools usable and starts nothing."""
    path = box.project(toml=PG)
    box.stack("install", "--json", cwd=path).fails("lock_outdated", 70)
    box.stack("compile", cwd=path).ok()
    outcomes = []
    for _ in range(2):
        steps = {s["step"]: s for s in box.stack("install", "--json", cwd=path).data["steps"]}
        outcomes.append(steps["install"]["detail"]["postgres_template"]["postgres"]["status"])
    check(outcomes == ["built", "cached"], f"templates: {outcomes}")
    check("17." in box.stack("exec", "--", "postgres", "--version", cwd=path).ok().out, "the pinned server is not on PATH")
    check(not box.stack("status", "--json", cwd=path).data["started"], "install started the checkout")
    check(not box.processes(), f"install left {box.processes()}")


@case("project.install.missing_release_is_never_replaced")
def _(box):
    """With nothing installed, exec and env refuse and name `stack install`; doctor only reminds and downloads nothing."""
    path = box.project(toml=REDIS)
    box.stack("compile", cwd=path).ok()
    empty = box.root / "empty"
    empty.mkdir()
    bare = {"STACK_DATA_DIR": str(empty)}
    for command in (["exec", "--json", "--", "true"], ["env", "--json"]):
        error = box.stack(*command, cwd=path, env=bare).fails("tools_not_installed", 70).json["error"]
        check(error["next"][0]["command"] == ["stack", "-C", str(path), "install"], f"next: {error.get('next')}")
    checks = {c["name"]: c for c in box.stack("doctor", "--json", cwd=path, env=bare).data}
    check(checks["store"]["ok"] and "stack install" in json.dumps(checks["store"]), f"store check: {checks['store']}")
    check(sum(f.stat().st_size for f in empty.rglob("*") if f.is_file()) < 65536, "a check downloaded a release")


@case("project.env.shells_load_exactly_what_json_reports")
def _(box):
    """bash and zsh end up with the JSON's values byte for byte, fish gets the same text, and exec agrees."""
    values = {"QUOTE": "it's \"q\" $HOME `id` \\ $(id)", "MULTI": "a\nb", "EMPTY": "", "WIDE": "é\t!*~"}
    toml = "[env]\n" + "".join(f"{k} = {json.dumps(v, ensure_ascii=False)}\n" for k, v in values.items()) + '"BAD-NAME" = "v"\n'
    path = box.project(toml=toml + LOCAL)
    box.stack("compile", cwd=path).ok()
    data = box.stack("env", "--json", cwd=path).data
    check({k: data["env"].get(k) for k in values} == values, f"json: {data['env']}")
    check(data["skipped"] == ["BAD-NAME"], f"skipped: {data['skipped']}")
    for name in ("bash", "zsh"):
        found = loaded(box, name, path)
        check({k: found.get(k) for k in values} == values, f"{name}: { {k: found.get(k) for k in values} }")
        check(found["STACK_PROJECT"] == str(path) and "BAD-NAME" not in found, f"{name} loaded something else")
    found = fish(box.stack("env", "--shell", "fish", cwd=path).ok().out)
    check({k: found.get(k) for k in values} == values and found["STACK_PROJECT"] == str(path), f"fish: {found}")
    seen = json.loads(box.stack("exec", "--", "/usr/bin/python3", "-c", DUMP, cwd=path).ok().out)
    check({k: seen.get(k) for k in values} == values, "exec gives other values than env")


@case("project.env.withholds_unverified_addresses")
def _(box):
    """Before `up` and after `down` a shell loses a service's address, stale or not; while it runs it gets the real one."""
    path = box.project(toml=WEB)
    port = box.stack("compile", "--json", cwd=path).data["ports"]["web"]
    stale = {"WEB_URL": "http://127.0.0.1:1", "WEB_PORT": "1", "STACK_SESSION": "old"}

    def withheld():
        result = box.stack("env", "--json", cwd=path)
        given = result.data["env"]
        check(urlparse(given.get("WEB_URL", f"//{POISON}")).hostname == POISON and "WEB_PORT" not in given, f"json: {given}")
        check([(w["service"], set(w["vars"])) for w in result.data["withheld"]] == [("web", {"WEB_URL", "WEB_PORT"})], f"withheld: {result.data['withheld']}")
        check("web" in box.stack("env", cwd=path).ok().err, "stderr does not name the unverified service")
        for name in ("bash", "zsh"):
            found = loaded(box, name, path, **stale)
            check("WEB_PORT" not in found and "STACK_SESSION" not in found, f"{name}: stale values survived: {found}")
            check(found.get("WEB_URL") == given.get("WEB_URL"), f"{name}: an unverified address was handed out: {found.get('WEB_URL')}")

    withheld()
    session = box.stack("up", "--json", cwd=path).data["session"]["id"]
    check(box.stack("env", "--json", cwd=path).data["withheld"] == [], "a verified service is withheld")
    for name in ("bash", "zsh"):
        found = loaded(box, name, path, **stale)
        check((found["WEB_URL"], found["WEB_PORT"], found["STACK_SESSION"]) == (f"http://127.0.0.1:{port}", str(port), session), f"{name}: {found}")
    box.stack("down", cwd=path).ok()
    withheld()


@case("project.env.managed_password_reaches_only_the_shell")
def _(box):
    """With authenticated endpoints a shell can connect, while the JSON and the printed script never show the password."""
    path = box.project(toml='[security]\nlocal_endpoints = "auth"\n' + REDIS)
    box.stack("compile", cwd=path).ok()
    box.stack("up", cwd=path).ok()
    environment = loaded(box, "bash", path)
    password = environment["REDISCLI_AUTH"]
    driver = subprocess.run(["/usr/bin/python3", "-c", PING], env=environment, capture_output=True, text=True)
    check("+PONG" in driver.stdout, f"a client cannot connect with REDIS_URL alone: {driver}")
    shown = box.stack("env", "--json", cwd=path)
    check("REDISCLI_AUTH" in shown.data["unset"], f"unset: {shown.data['unset']}")
    script = box.stack("env", "--shell", "bash", cwd=path).ok()
    check(password and password not in shown.out + shown.err + script.out + script.err, "the password was printed")
    ping = 'redis-cli -h 127.0.0.1 -p "${REDIS_URL##*:}" ping'
    done = shell(box, "bash", path, f'eval "$(stack env --shell bash)"; {ping}; unset REDISCLI_AUTH; {ping}')
    replies = done.stdout.split("\n")
    check(replies[0] == "PONG", f"the loaded password does not work: {replies} {done.stderr}")
    check("NOAUTH" in "".join(replies[1:]) + done.stderr, f"the server accepts anonymous clients: {replies} {done.stderr}")


@case("project.env.default_shell_follows_SHELL")
def _(box):
    """Without --shell the syntax follows $SHELL and falls back to bash; an unknown one is a usage error."""
    path = box.project(toml=LOCAL)
    box.stack("compile", cwd=path).ok()
    fish = box.stack("env", "--shell", "fish", cwd=path).ok().out
    bash, zsh = (box.stack("env", "--shell", name, cwd=path).ok().out for name in ("bash", "zsh"))
    check("set -gx " in fish and "export " in bash and "export " not in fish, "the two syntaxes are not distinct")
    for value, expected in (("/opt/x/fish", fish), ("/bin/zsh", zsh), ("/bin/tcsh", bash), ("", bash)):
        check(box.stack("env", cwd=path, env={"SHELL": value}).ok().out == expected, f"wrong syntax for SHELL={value!r}")
    box.stack("env", "--shell", "tcsh", "--json", cwd=path).fails("usage", 2)


@case("project.hook.direnv_loads_and_watches")
def _(box):
    """The direnv snippet loads the environment and watches the manifest, the lock and a file `up` and `down` change."""
    path = box.project(toml=WEB)
    box.stack("compile", cwd=path).ok()
    (path / ".envrc").write_text(box.stack("hook", "direnv", cwd=path).ok().out)
    script = "watch_file() { printf '%s\\n' \"$@\" >> watched; }; log_error() { exit 9; }; . ./.envrc && exec /usr/bin/python3 -c '" + DUMP + "'"
    port = next(c["port"] for c in box.stack("up", "--json", cwd=path).data["checks"])
    done = shell(box, "bash", path, script)
    check(done.returncode == 0 and json.loads(done.stdout)["WEB_PORT"] == str(port), f"the snippet did not load: {done.stderr}")
    watched = (path / "watched").read_text().split()
    check({"stack.toml", "stack.lock"} <= set(watched), f"watched: {watched}")

    def state():
        return [(path / name).read_bytes() if (path / name).exists() else None for name in watched]

    running = state()
    box.stack("down", cwd=path).ok()
    check(state() != running, "nothing the snippet watches changed when the session ended")


@case("project.completions.scripts_work")
def _(box):
    """Every shell gets a script naming the commands; bash completes commands and flags with it and zsh accepts it."""
    scripts = {name: box.stack("completions", name).ok().out for name in ("bash", "zsh", "fish", "elvish", "powershell")}
    check(len(set(scripts.values())) == 5, "two shells got the same script")
    for name, text in scripts.items():
        check(all(word in text for word in ("compile", "snapshot", "reassign-ports")), f"{name} misses commands or flags")
    box.write(box.root, scripts)
    script = """source ./bash; f=$(complete -p stack | sed 's/.*-F \\([^ ]*\\).*/\\1/')
    COMP_WORDS=(stack comp); COMP_CWORD=1; $f stack comp stack; echo "${COMPREPLY[@]}"
    COMP_WORDS=(stack compile --lo); COMP_CWORD=2; $f stack --lo compile; echo "${COMPREPLY[@]}\""""
    done = shell(box, "bash", box.root, script)
    lines = done.stdout.splitlines()
    check(len(lines) == 2 and set(lines[0].split()) == {"compile", "completions"} and lines[1].split() == ["--locked"], f"bash offered {lines} {done.stderr[-300:]}")
    check(shell(box, "zsh", box.root, "zsh -n ./zsh").returncode == 0, "zsh cannot parse its script")
    box.stack("completions", "tcsh", "--json").fails("usage", 2)


@case("project.doctor.passes_outside_and_inside_a_project")
def _(box):
    """doctor needs no project, checks the machine there, and adds the project's checks inside one without writing."""
    box.home.joinpath("empty").mkdir()
    outside = {c["name"]: c["ok"] for c in box.stack("doctor", "--json", cwd=box.home / "empty").data}
    check({"git", "tar", "state_dir"} <= set(outside) and all(outside.values()), f"outside: {outside}")
    path = box.project(toml=LOCAL + WEB)
    box.stack("compile", cwd=path).ok()
    before = tree(path)
    inside = {c["name"]: c for c in box.stack("doctor", "--json", cwd=path).data}
    check(inside["project"]["ok"] and "project" not in outside, f"inside: {inside['project']}")
    check(inside["storage"]["storage"]["cow"] in ("yes", "no", "unknown") and inside["security"]["security"]["stack_enforcing"] is False, "the advisory reports are missing")
    check(tree(path) == before, "doctor wrote into the checkout")


@case("project.doctor.names_what_is_wrong")
def _(box):
    """doctor fails and marks the right check for a broken manifest, an old lock and a missing secret."""
    broken = [("project", LOCAL + "[", None), ("project", LOCAL, "version = 3\n"), ("secrets", TASK + 'secrets = ["API_KEY"]\n', None)]
    for n, (name, toml, lock) in enumerate(broken):
        path = box.project(f"p{n}", toml, {"stack.lock": lock} if lock else {})
        if name == "secrets":
            box.stack("compile", cwd=path).ok()
        details = box.stack("doctor", "--json", cwd=path).fails("doctor_failed", 70).json["error"]["details"]
        check([d["name"] for d in details if not d["ok"]] == [name], f"{toml!r}: {[d for d in details if not d['ok']]}")
    box.stack("secrets", "set", "API_KEY", cwd=path, input="value-0001").ok()
    box.stack("doctor", cwd=path).ok()


@case("project.doctor.detects_a_damaged_release")
def _(box):
    """A changed file in an installed release fails doctor's store check and is refused by install."""
    path = box.project(toml=REDIS)
    box.stack("compile", cwd=path).ok()
    box.stack("install", cwd=path).ok()
    private = box.root / "d"
    subprocess.run(["cp", "-Rc", str(STORE), str(private)], capture_output=True)
    box.env["STACK_DATA_DIR"] = str(private)
    check(all(c["ok"] for c in box.stack("doctor", "--json", cwd=path).data), "a copied store does not verify")
    tools = Path(box.stack("env", "--json", cwd=path).data["env"]["PATH"].split(":")[0])
    check(private in tools.parents, f"the release is not in the store: {tools}")
    target = max((f for f in tools.iterdir() if f.is_file() and not f.is_symlink()), key=lambda f: f.stat().st_size)
    mode = target.stat().st_mode
    target.chmod(0o755)
    content = bytearray(target.read_bytes())
    content[-1] ^= 1
    target.write_bytes(content)
    target.chmod(mode)
    details = box.stack("doctor", "--json", cwd=path).fails("doctor_failed", 70).json["error"]["details"]
    check([d["name"] for d in details if not d["ok"]] == ["store"], f"details: {details}")
    error = box.stack("install", "--json", cwd=path).fails("artifact_mismatch", 70).json["error"]
    check("store_corrupted" in json.dumps(error["details"]), f"install: {error}")


@case("project.doctor.failures_carry_a_hint_and_come_first", "goal")
def _(box):
    """Every failing check has a `hint` of its own, and people see the failing check before the passing ones."""
    path = box.project(toml=PG, files={"compose.yaml": "services:\n  db:\n    image: postgres:16\n"})
    details = box.stack("doctor", "--json", cwd=path).fails("doctor_failed", 70).json["error"]["details"]
    failing = [d for d in details if not d["ok"]]
    check(failing and all(d.get("hint") for d in failing), f"without a hint: {[d['name'] for d in failing if not d.get('hint')]}")
    text = box.stack("doctor", cwd=path).fails(exit_code=70)
    shown = text.out + text.err
    check(shown.index(failing[0]["name"]) < shown.index("state_dir"), "the failing check is buried among passing ones")


@case("project.errors.catalogue_is_complete")
def _(box):
    """Every documented code keeps its retry advice and next command, and the three catalogues list the same codes once each."""
    rows = box.stack("errors", "--json").data
    check(all(row["meaning"] and row["hint"] for row in rows), "a row is incomplete")
    listed = sorted((row["code"], row["retryable"], " ".join(step["command"])) for row in rows for step in row["next"] or [{"command": []}])
    check(len({row["code"] for row in rows}) == len(rows), "a code is listed twice")
    check(sorted(catalogue(box.stack("errors", "--markdown").ok().out)) == listed, "Markdown and JSON disagree")
    lost = set(catalogue(CATALOGUE.read_text())) - set(listed)
    check(not lost, f"documented but missing or changed: {lost}")
    text = box.stack("errors").ok().out
    check(sorted(re.findall(r"^(\w+) ", text, re.M)) == sorted(row["code"] for row in rows), "the text list differs")


@case("project.errors.real_failures_match_the_catalogue")
def _(box):
    """Failures from many commands use catalogued codes, their retryable flag, a hint, and the catalogued next command."""
    rows = {row["code"]: row for row in box.stack("errors", "--json").data}
    path = box.project(toml=LOCAL + WEB + TASK)
    bare = box.project("bare")
    stale = box.project("stale", LOCAL)
    broken = box.project("broken", LOCAL)
    (broken / "stack.lock").write_text("version = [\n")
    box.stack("compile", cwd=path).ok()
    failures = [
        (path, "project_exists", ["init"]), (bare, "manifest_missing", ["compile"]), (stale, "lock_outdated", ["install"]),
        (broken, "lock_invalid", ["inspect"]), (path, "no_session", ["restart"]), (path, "no_session", ["renew"]),
        (path, "unknown_task", ["run", "nosuch"]), (path, "unknown_service", ["exec", "--require", "nosuch", "--", "true"]),
        (path, "service_unavailable", ["exec", "--require", "web", "--", "true"]), (path, "command_not_found", ["exec", "--", "nosuch-program"]),
        (path, "skill_not_found", ["skill", "git"]), (path, "snapshot_not_found", ["snapshot", "restore", "nosuch"]),
        (path, "secret_missing", ["secrets", "rm", "NOSUCH"]), (path, "bundle_not_found", ["publish", "nosuch", "oci:127.0.0.1:1/x:1"]),
        (path, "mv_target_missing", ["mv", str(box.root / "gone"), str(box.root / "gone2")]), (path, "usage", ["up", "--ttl", "banana"])]
    wrong = []
    for where, code, command in failures:
        error = box.stack(command[0], "--json", *command[1:], cwd=where).fails().json["error"]
        row = rows.get(error["code"], {})
        offered = [" ".join(["stack", *step["command"][3:]]) for step in error.get("next", [])]
        listed = [step if isinstance(step, str) else " ".join(step["command"]) for step in row.get("next", [])]
        if error["code"] != code or error["retryable"] != row["retryable"] or not error["hint"] or not error["message"]:
            wrong.append((command, error))
        elif offered != listed or any(step["command"][:3] != ["stack", "-C", str(where)] or step["args"]["dir"] != str(where)
                                      or step["tool"] != f"stack_{step['command'][3]}" for step in error.get("next", [])):
            wrong.append((command, offered, listed))
    check(not wrong, f"{len(wrong)} disagree: {wrong}")


@case("project.setup.gc_agent_print_only_shows")
def _(box):
    """--print shows a valid agent running `gc --watch` with this Stack's directories and writes nothing."""
    before = tree(box.home)
    data = box.stack("setup", "--gc-agent", "--print", "--json").data
    check(data["written"] is False and data["ran"] is False and tree(box.home) == before, "--print wrote or ran something")
    text = box.stack("setup", "--gc-agent", "--print").ok().out
    check(text.strip() == data["content"].strip(), "text and JSON show different files")
    agent = plist(text)
    check(agent["ProgramArguments"] == [box.binary, "gc", "--watch"], f"runs {agent['ProgramArguments']}")
    expected = {k: box.env[k] for k in ("PATH", "STACK_STATE_DIR", "STACK_DATA_DIR", "STACK_CACHE_DIR")}
    check(agent["EnvironmentVariables"] == expected, f"environment: {agent['EnvironmentVariables']}")
    onpath = shell(box, "bash", box.root, "stack setup --gc-agent --print").stdout
    check(plist(onpath)["ProgramArguments"][0] == str(box.root / "bin/stack"), "the `stack` on PATH is not preferred")
    box.stack("setup", "--print", "--json").fails("usage", 2)


@case("project.setup.gc_agent_file_comes_and_goes")
def _(box):
    """Plain setup changes nothing; --gc-agent writes the printed file without loading it and --remove deletes it."""
    data = box.stack("setup", "--force", "--json").data
    check(data["runtime"] == "native" and data["installed"] is False and not tree(box.home), "setup did something")
    shown = box.stack("setup", "--gc-agent", "--print", "--json").data
    for _ in range(2):
        data = box.stack("setup", "--gc-agent", "--json").data
        check(data["written"] and not data["ran"] and Path(data["path"]).read_text() == shown["content"], "the written file differs from --print")
    check(box.home in Path(data["path"]).parents and data["command"], f"path: {data['path']}")
    data = box.stack("setup", "--gc-agent", "--remove", "--json").data
    check(data["removed"] and not Path(shown["path"]).exists(), "--remove left the file")
    check(box.stack("setup", "--gc-agent", "--remove", "--json").data["removed"] is False, "a second --remove claims a removal")


@case("project.bundle.local_directory")
def _(box):
    """A path: bundle supplies env, tasks and commands; editing it needs a compile, while .git and .stack never count."""
    source = team(box)
    (source / "bin/team-cli").write_text('#!/bin/sh\necho "$LEVEL $HERE"\n')
    (source / "bin/team-cli").chmod(0o755)
    path = box.project(toml=use("path:../team"))
    data = box.stack("compile", "--json", cwd=path).data
    check(data["bundles"][0]["name"] == "team" and data["stack"]["env"]["LEVEL"] == {"value": "debug", "origin": "bundle:team"}, f"composed: {data['stack']['env']}")
    check(box.stack("run", "greet", cwd=path).ok().out.strip() == f"debug {source}/data", "the bundle's task or command is wrong")
    box.write(source, {".git/HEAD": "x", ".stack/y": "z"})
    box.stack("compile", "--locked", cwd=path).ok()
    (source / "bundle.toml").write_text(TEAM.replace("debug", "info"))
    for command in (["compile", "--locked"], ["run", "greet"], ["inspect"]):
        box.stack(command[0], "--json", *command[1:], cwd=path).fails("lock_outdated", 70)
    box.stack("compile", cwd=path).ok()
    check(box.stack("run", "greet", cwd=path).ok().out.startswith("info "), "the edit did not arrive")


@case("project.bundle.conflicts_need_an_override")
def _(box):
    """Layers that disagree fail together without touching the lock; an override decides and is reported; equal ones agree."""
    team(box)
    bundle(box, "two", '[bundle]\nname = "two"\nversion = "1"\n[env]\nLEVEL = "warn"\nHERE = "x"\n[tools]\ngit = "system"\n')
    path = box.project(toml=use("path:../team") + LOCAL)
    box.stack("compile", cwd=path).ok()
    lock = (path / "stack.lock").read_bytes()
    both = LOCK + use("path:../team", "path:../two") + LOCAL
    (path / "stack.toml").write_text(both)
    details = box.stack("compile", "--json", cwd=path).fails("conflict", 70).json["error"]["details"]
    check({(d["kind"], d["key"]) for d in details} == {("env", "LEVEL"), ("env", "HERE")}, f"conflicts: {details}")
    check(all(set(d["defined_by"]) == {"bundle:team", "bundle:two"} for d in details), f"layers: {details}")
    check((path / "stack.lock").read_bytes() == lock, "a conflict changed stack.lock")
    (path / "stack.toml").write_text(both + '[override.env]\nLEVEL = "mine"\nHERE = "here"\n')
    stack = box.stack("compile", "--json", cwd=path).data["stack"]
    check({k: stack["env"][k] for k in ("LEVEL", "HERE")} == {"LEVEL": {"value": "mine", "origin": "override"}, "HERE": {"value": "here", "origin": "override"}}, f"env: {stack['env']}")
    replaced = {o["key"]: set(o["replaced"]) for o in stack["overrides"]}
    check(replaced == {k: {"bundle:team", "bundle:two"} for k in ("LEVEL", "HERE")}, f"overrides: {stack['overrides']}")


@case("project.bundle.refuses_unsafe_content")
def _(box):
    """Links, fixed ports, project-only tables, escaping paths, bad names and duplicate bundles each get their code."""
    head = '[bundle]\nname = "b"\nversion = "1"\n'
    refused = {
        "bundle_fixed_port": head + '[services.w]\nrun = "x"\nport = 5000\n', "missing_path": head + '[paths]\nbin = ["none"]\n',
        "bundle_invalid": head + '[lock]\nplatforms = ["current"]\n'}
    invalid = [head + '[session]\ndefault_ttl = "1h"\n', head + '[paths]\nbin = ["../team"]\n', head + '[tasks."a\\tb"]\nrun = "x"\n',
               head + '[tools]\n"\\u202e" = "1"\n', head.replace('"b"', '" "'), head + "[env\n"]
    team(box)
    wrong = []
    for n, (code, toml) in enumerate([*refused.items(), *(("bundle_invalid", toml) for toml in invalid)]):
        bundle(box, f"b{n}", toml)
        error = compiled_error(box, use(f"path:../b{n}"), f"p{n}")
        if error["code"] != code:
            wrong.append((toml, error["code"]))
    linked = bundle(box, "linked", head)
    (linked / "hosts").symlink_to("/etc/hosts")
    bundle(box, "same", TEAM.replace('bin = ["bin"]', ""))
    for n, (code, sources) in enumerate((("bundle_invalid", ["path:../linked"]), ("duplicate_bundle", ["path:../team", "path:../same"]),
                                         ("source_invalid", ["../team"]), ("source_invalid", ["git+https://example.invalid/x?rev=1"]))):
        found = compiled_error(box, use(*sources), f"q{n}")["code"]
        if found != code:
            wrong.append((sources, found))
    check(not wrong, f"wrong codes: {wrong}")


@case("project.publish.round_trip")
def _(box):
    """A published directory is consumed with the same content; a tag moves only with --force, a locked project only with --update."""
    source = team(box)
    with registry() as (host, _, tags):
        target = f"oci:{host}/acme/team:1.0.0"
        box.stack("publish", source, target, "--json").ok()
        manifest = tags["1.0.0"]
        local = box.project("local", use("path:../team"))
        path = box.project(toml=use(target))
        hashes = [box.stack("compile", "--json", cwd=p).data["bundles"][0]["content_hash"] for p in (local, path)]
        check(hashes[0] == hashes[1], f"the published content differs: {hashes}")
        box.stack("publish", source, target).ok()
        (source / "bundle.toml").write_text(TEAM.replace("debug", "info"))
        box.stack("publish", source, target, "--json").fails("tag_exists", 70)
        check(tags["1.0.0"] == manifest, "a refused publish moved the tag")
        box.stack("publish", source, target, "--force").ok()
        check(tags["1.0.0"] != manifest, "--force did not move the tag")

        def level(*flags):
            return box.stack("compile", "--json", *flags, cwd=path).data["stack"]["env"]["LEVEL"]["value"]

        check(level() == "debug", "a plain compile followed the moved tag")
        check(level("--update") == "info", "--update did not follow the moved tag")
    box.stack("compile", "--locked", cwd=path).ok()


@case("project.publish.refusals_upload_nothing")
def _(box):
    """Bad directories, targets and bundles are refused by code before anything reaches the registry."""
    source = team(box)
    (box.root / "hollow").mkdir()
    pinned = bundle(box, "linked", '[bundle]\nname = "l"\nversion = "1"\n')
    (pinned / "link").symlink_to("bundle.toml")
    with registry() as (host, blobs, tags):
        good = f"oci:{host}/acme/team:1"
        for directory, target, code in ((box.root / "gone", good, "bundle_not_found"), (box.root / "hollow", good, "bundle_invalid"),
                                        (pinned, good, "bundle_invalid"), (source, "acme/team:1", "source_invalid"),
                                        (source, f"oci:{host}/Acme/team:1", "source_invalid"), (source, f"oci:{host}/acme/team", "ref_required")):
            box.stack("publish", directory, target, "--json").fails(code, 70)
        check(not blobs and not tags, "a refused publish uploaded something")
    error = box.stack("publish", source, good, "--json").fails("oci_unreachable", 70).json["error"]
    check(error["retryable"], "an unreachable registry is not retryable")


@case("project.discovery.nearest_manifest_up_to_the_worktree")
def _(box):
    """From a subdirectory Stack finds the nearest stack.toml but never one beyond the Git worktree root."""
    path = box.project(files={"a/b/f": "", "a/inner/stack.toml": LOCK, "a/inner/deep/f": ""})
    linked = path / "linked"
    box.git(path, "worktree", "add", "-q", "--detach", str(linked))
    (path / "stack.toml").write_text(LOCK + LOCAL)
    nested = box.project("p/nested", files={"sub/f": ""})
    for start, expected in ((path, path), (path / "a/b", path), (path / "a/inner/deep", path / "a/inner")):
        found = box.stack("inspect", "--json", cwd=start).ok().json["project"]
        check(found == str(expected), f"from {start}: {found}")
    for start in (nested / "sub", linked / "a/b"):
        error = box.stack("inspect", "--json", cwd=start).fails("manifest_missing", 70).json["error"]
        check("stack init" in error["hint"], f"the hint does not mention init: {error['hint']}")


@case("project.discovery.outside_git_stops_at_home")
def _(box):
    """Outside Git the search ends at $HOME, or at the filesystem root for a directory not under it."""
    (box.root / "stack.toml").write_text(LOCK)
    below, beside = box.home / "x/y", box.root / "x/y"
    for path in (below, beside):
        path.mkdir(parents=True)
    box.stack("inspect", "--json", cwd=below).fails("manifest_missing", 70)
    check(box.stack("inspect", "--json", cwd=beside).ok().json["project"] == str(box.root), "a manifest above was not found")
    (box.home / "stack.toml").write_text(LOCK)
    check(box.stack("inspect", "--json", cwd=below).ok().json["project"] == str(box.home), "$HOME itself was not searched")


@case("project.discovery.dir_flag_is_exact")
def _(box):
    """-C names one directory, before or after the command and relative or not, and searches nothing."""
    path = box.project(toml=LOCAL, files={"sub/f": ""})
    for args in (["-C", path, "inspect"], ["inspect", "--dir", path], ["-C", "p", "inspect"]):
        check(box.stack(*args, "--json").ok().json["project"] == str(path), f"{args} chose another project")
    box.stack("-C", path / "sub", "inspect", "--json", cwd=path).fails("manifest_missing", 70)
    box.stack("-C", path / "gone", "inspect", "--json", cwd=path).fails("dir_not_found", 70)


@case("project.json.every_command_prints_one_envelope")
def _(box):
    """With --json every result, good or bad, is one line with the documented fields and the right command and project."""
    path = box.project(toml=LOCAL + WEB + TASK)
    version = box.stack("--version").ok().out.split()[-1]
    failures = {"init": "project_exists", "skill git": "skill_not_found", "renew": "no_lease", "publish x y": "bundle_not_found", "mv x y": "mv_target_missing"}
    commands = ["init", "compile", "inspect", "skill git", "install", "up", "status", "env", "logs", "restart", "renew", "exec -- true", "exec -- false",
                "run hello", "ps", "gc --dry-run", "doctor", "errors", "setup", "snapshot list", "secrets list", "publish x y", "mv x y", "down"]
    for command in commands:
        verb, *rest = command.split()
        value = said(box.stack(verb, "--json", *rest, cwd=path))
        check(value["command"] == verb and value["stack_version"] == version, f"{command}: wrong identity: {value}")
        check(value.get("error", {}).get("code") == failures.get(command), f"{command}: {value}")
        check(value["passed"] == (command not in failures and command != "exec -- false"), f"{command}: {value}")
        check(verb in ("ps", "gc", "errors", "setup", "publish", "mv") or value["project"] == str(path), f"{command}: wrong project: {value}")


@case("project.json.argument_errors_are_usage")
def _(box):
    """A bad argument to any command is a `usage` envelope naming that command, with a hint and exit 2, and does nothing."""
    path = box.project(toml=LOCAL)
    commands = ["init --nope", "compile x", "inspect x", "skill", "install x", "env --shell csh", "hook nope", "completions", "doctor x",
                "errors x", "setup --remove", "publish a", "up --ttl banana", "restart --nope", "status --nope", "exec", "run", "down x",
                "renew --ttl 0x", "gc x", "ps x", "mv a", "logs --tail x", "mcp --nope", "snapshot nope", "secrets set", "compile --update --locked"]
    wrong = []
    for command in commands:
        verb, *rest = command.split()
        result = box.stack(verb, "--json", *rest, cwd=path)
        error = result.json.get("error", {})
        if (result.code, error.get("code"), result.json["command"], error.get("retryable")) != (2, "usage", verb, False) or not error.get("hint"):
            wrong.append(result.brief)
    check(not wrong, f"{wrong}")
    for args in (["nope", "--json"], ["--json"]):
        box.stack(*args, cwd=path).fails("usage", 2)
    check(set(tree(path)) == {"stack.toml"}, f"a usage error wrote {set(tree(path))}")


@case("project.global.quiet_silences_progress")
def _(box):
    """On a terminal compile and up show progress; --quiet, --json and a plain pipe do not, and errors still show."""
    path = box.project(toml=WEB)
    code, shown = terminal(box, "compile", cwd=path)
    check(code == 0 and "stack: " in shown, f"no progress on a terminal: {shown!r}")
    code, shown = terminal(box, "up", cwd=path)
    check(code == 0 and "stack: " in shown, f"`up` shows no progress on a terminal: {shown!r}")
    box.stack("down", cwd=path).ok()
    for flags in (["compile", "--quiet"], ["-q", "up"], ["compile", "--json"]):
        code, shown = terminal(box, *flags, cwd=path)
        check(code == 0 and shown == "", f"{flags} showed {shown!r}")
    check(box.stack("compile", cwd=path).ok().err == "", "progress reached a pipe")
    (path / "stack.toml").write_text("[")
    code, shown = terminal(box, "compile", "--quiet", cwd=path)
    check(code == 70 and "manifest_invalid" in shown, f"--quiet hid the error: {shown!r}")


@case("project.global.exit_codes")
def _(box):
    """Exit codes separate an unhealthy status, a usage error, a passed deadline and any other failure of Stack's own."""
    path = box.project(toml=WEB)
    box.stack("compile", cwd=path).ok()
    pid = box.stack("up", "--json", cwd=path).data["checks"][0]["pid"]
    expected = [(["exec", "--json", "--timeout", "1s", "--", "sleep", "20"], 124), (["restart", "nosuch", "--json"], 70),
                (["exec", "--json", "--timeout", "soon", "--", "true"], 2)]
    for args, code in expected:
        result = box.stack(*args, cwd=path)
        check((result.code, result.json["ok"], result.json["passed"]) == (code, False, False), f"expected {code}: {result.brief}")
    kill(box, pid)
    check(box.stack("status", cwd=path).code == 1, "status does not exit 1 for a dead service")
    result = box.stack("status", "--json", cwd=path)
    check(result.code == 1 and result.json["ok"] and not result.json["passed"], f"status: {result.brief}")


@case("project.global.text_errors_go_to_stderr")
def _(box):
    """Without --json a failure prints its code and hint on stderr, nothing on stdout, and exits as with --json."""
    path = box.project(toml="[")
    for args in (["compile"], ["up", "--ttl", "banana"], ["-C", "/nonexistent", "status"], ["publish", "x", "y"]):
        text, data = box.stack(*args, cwd=path), box.stack(*args, "--json", cwd=path)
        error = data.fails().json["error"]
        text.fails(error["code"], data.code)
        check(text.out == "" and "hint:" in text.err, f"{text.brief}")
        check(data.err == "", f"--json also wrote to stderr: {data.brief}")


@case("project.global.closed_reader")
def _(box):
    """A reader that went away keeps a text command's status but never lets an undelivered JSON result exit 0."""
    codes = {}
    for args in (["errors"], ["errors", "--json"], ["completions", "bash"], ["ps", "--json"], ["nope", "--json"]):
        read, write = os.pipe()
        os.close(read)
        with os.fdopen(write, "wb") as closed:
            codes[" ".join(args)] = subprocess.run([box.binary, *args], cwd=box.root, env=box.env, stdout=closed, stderr=subprocess.DEVNULL, timeout=30).returncode
    check(codes == {"errors": 0, "errors --json": 70, "completions bash": 0, "ps --json": 70, "nope --json": 2}, f"exit codes: {codes}")


@case("project.manifest.syntax_errors_have_positions")
def _(box):
    """Syntax errors, unknown keys, wrong types and duplicates name file, line and column, with a caret for people."""
    broken = [('[tools\ngit = "system"\n', 1, 7), ('[tols]\ngit = "system"\n', 1, 2), ('[env]\n\nA = 3\n', 3, 5),
              ('[tasks.t]\nrun = "a"\nrun = "b"\n', 3, 1), ('[services.web]\nrunn = "x"\n', 2, 1), ('[env]\nA = "é" B\n', 2, None)]
    for n, (toml, line, column) in enumerate(broken):
        path = box.project(f"p{n}", files={"stack.toml": toml}, git=False)
        error = box.stack("compile", "--json", cwd=path).fails("manifest_invalid", 70).json["error"]
        place = error["details"][0]
        check((place["file"], place["line"]) == (str(path / "stack.toml"), line) and column in (None, place["column"]), f"{toml!r}: {place}")
        text = box.stack("compile", cwd=path).fails("manifest_invalid", 70).err.splitlines()
        source = next((i for i, shown in enumerate(text) if toml.splitlines()[line - 1] in shown), None)
        check(source is not None and text[source + 1].strip(" |") == "^", f"{toml!r}: no caret under the line: {text}")
        check(not (path / "stack.lock").exists(), "a broken manifest was locked")


@case("project.manifest.rules_have_their_own_codes")
def _(box):
    """Every kind of impossible stack is refused at compile with its code, a hint and no lock."""
    rules = [
        ("invalid_service", '[services.a]\nrun = "x"\npreset = "redis"\n'), ("invalid_service", "[services.a]\n"),
        ("invalid_service", '[services.a]\nrun = "x"\nport = 99999\n'), ("invalid_service", '[services."a/b"]\nrun = "x"\n'),
        ("invalid_service", '[services.a]\npreset = "redis"\n[services.b]\npreset = "redis"\n'),
        ("unknown_service", '[services.a]\nrun = "x"\ndepends_on = ["b"]\n'), ("unknown_service", '[tasks.t]\nrun = "x"\nservices = ["b"]\n'),
        ("dependency_cycle", '[services.a]\nrun = "x"\ndepends_on = ["b"]\n[services.b]\nrun = "x"\ndepends_on = ["a"]\n'),
        ("init_invalid", '[services.redis]\npreset = "redis"\ninit = ["nosuch"]\n'),
        ("invalid_secret", '[tasks.t]\nrun = "x"\nsecrets = ["lower"]\n'), ("invalid_secret", '[env]\nKEY = "x"\n[tasks.t]\nrun = "x"\nsecrets = ["KEY"]\n'),
        ("invalid_env", '[env]\nSTACK_SESSION = "x"\n'), ("manifest_invalid", '[env]\nA = "{{home}}"\n'),
        ("manifest_invalid", '[session]\ndefault_ttl = "soon"\n'), ("manifest_invalid", '[lock]\nplatforms = ["amiga"]\n'),
        ("tool_unsupported", '[tools]\nx = "npm:prettier"\n'), ("invalid_tool", '[tools]\npython = "prefix:3"\n'),
        ("invalid_tool", '[tools]\npython = { version = "3.13", pubkey = "x" }\n'), ("version_unavailable", '[services.a]\npreset = "redis"\nversion = "5"\n')]
    wrong = []
    for n, (code, toml) in enumerate(rules):
        error = compiled_error(box, toml, f"p{n}")
        if error["code"] != code or not error["hint"] or (box.root / f"p{n}/stack.lock").exists():
            wrong.append((toml, error["code"], error["hint"]))
    check(not wrong, f"wrong: {wrong}")


@case("project.manifest.env_is_literal")
def _(box):
    """[env] values expand only {{project_root}}; dollar signs and backquotes reach programs as written."""
    path = box.project(toml='[env]\nROOT = "{{project_root}}/x"\nRAW = "$HOME `id` $(id) %d"\n')
    box.stack("compile", cwd=path).ok()
    seen = json.loads(box.stack("exec", "--", "/usr/bin/python3", "-c", DUMP, cwd=path).ok().out)
    check((seen["ROOT"], seen["RAW"]) == (f"{path}/x", "$HOME `id` $(id) %d"), f"env: {seen['ROOT']!r} {seen['RAW']!r}")


@case("project.hints.command_typos_suggest_the_right_word", "goal")
def _(box):
    """A misspelt command, flag, task or service gets a hint naming the real one before any other."""
    path = box.project(toml=WEB.replace("web", "api") + WEB + TASK + '[tasks.migrate]\nrun = "x"\nservices = []\n')
    box.stack("compile", cwd=path).ok()
    typos = [(["compil"], "compile", "completions", "mcp"), (["compile", "--lokced"], "--locked", "--update"), (["run", "migrat"], "migrate", "hello"),
             (["logs", "wbe"], "web", "api"), (["exec", "--require", "wbe", "--", "true"], "web", "api")]
    hints = [(words, box.stack(args[0], "--json", *args[1:], cwd=path).fails().json["error"]["hint"]) for args, *words in typos]
    missed = [(words[0], hint) for words, hint in hints if not singled_out(hint, *words)]
    check(not missed, f"no suggestion: {missed}")


@case("project.hints.manifest_typos_suggest_the_right_key", "goal")
def _(box):
    """A misspelt table, key, preset or tool in stack.toml gets a hint naming the intended word before any other."""
    typos = [('[tols]\ngit = "system"\n', "tools", "tasks", "services"), ('[services.a]\nprest = "redis"\n', "preset", "version", "run"),
             ('[tasks.t]\nrun = "x"\nservces = []\n', "services", "inputs", "secrets"), ('[tools]\npyhton = "3.13"\n', "python", "bun", "cockroach")]
    hints = [(words, compiled_error(box, toml, f"p{n}")["hint"]) for n, (toml, *words) in enumerate(typos)]
    missed = [(words[0], hint) for words, hint in hints if not singled_out(hint, *words)]
    check(not missed, f"no suggestion: {missed}")


@case("project.hints.rule_errors_have_positions", "goal")
def _(box):
    """An error about one entry of a valid stack.toml gives the file and the line of that entry or its table."""
    before = '[services.ok]\nrun = "x"\n'
    wrong = []
    for n, (toml, lines) in enumerate((('[services.a]\nrun = "x"\nport = "none"\n', (5, 7)), ('[services.a]\nrun = "x"\ndepends_on = ["b"]\n', (5, 7)), ('[tools]\nnope = "1"\n', (6,)))):
        place = (compiled_error(box, before + toml, f"p{n}").get("details") or [{}])[0]
        if type(place.get("line")) is not int or place["line"] not in lines or place.get("file") != str(box.root / f"p{n}/stack.toml"):
            wrong.append((toml, place))
    check(not wrong, f"no or wrong position: {wrong}")


@case("project.hints.all_manifest_mistakes_at_once", "goal")
def _(box):
    """Two unrelated unknown keys are both reported by one compile."""
    error = compiled_error(box, '[services.web]\nzzone = "x"\n[tasks.t]\nzztwo = "y"\n', "p")
    check(all(word in json.dumps(error) for word in ("zzone", "zztwo")), f"only one is reported: {error['message']}")


@case("project.hints.missing_project_offers_init", "goal")
def _(box):
    """Without a stack.toml the error offers `stack init` for that directory as a runnable next step, with -C too."""
    path = box.project()
    for args in (["compile"], ["compile", "-C", path]):
        error = box.stack(*args, "--json", cwd=path).fails("manifest_missing", 70).json["error"]
        check("stack init" in error["hint"], f"{args}: {error['hint']}")
        check(error.get("next"), f"{args}: no next step")
    follow(box, error, path).ok()
    check((path / "stack.toml").exists(), "the offered command did not create a manifest")


@case("project.hints.newer_lock_is_not_offered_for_overwrite", "goal")
def _(box):
    """A lock from a newer Stack says to upgrade Stack and offers no command that replaces it; a malformed one still offers the repair."""
    path = box.project(toml=LOCAL)
    offers = {}
    for name, text in (("newer", "version = 99\n"), ("malformed", "version = [\n")):
        (path / "stack.lock").write_text(text)
        error = box.stack("inspect", "--json", cwd=path).fails("lock_invalid", 70).json["error"]
        offers[name] = error["hint"], json.dumps(error.get("next") or [])
    check("upgrade stack" in offers["newer"][0].lower(), f"no advice to upgrade: {offers['newer'][0]}")
    check("--update" not in "".join(offers["newer"]), f"the advice would discard the lock: {offers['newer']}")
    check("--update" in offers["malformed"][1], f"a malformed lock lost its repair: {offers['malformed']}")
