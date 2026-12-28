"""Isolated sandboxes, command results and the case registry for the CLI evals."""
import contextlib
import dataclasses
import json
import os
from pathlib import Path
import re
import resource
import select
import shutil
import signal
import subprocess
import tempfile
import time

STORE = Path(os.environ.get("STACK_EVAL_STORE", Path.home() / ".cache/stack-evals/data"))
CASES = {}

PG = '[services.postgres]\npreset = "postgres"\nversion = "17"\n'
REDIS = '[services.redis]\npreset = "redis"\n'
WEB = '[services.web]\nrun = "exec /usr/bin/python3 -m http.server $PORT --bind 127.0.0.1"\nport = "auto"\n'
FULL_LOOP = PG + WEB + '[tasks.query]\nservices = ["postgres"]\nrun = "psql -At \\"$DATABASE_URL\\" -c \\"select 1\\""\n'
LOCK = '[lock]\nplatforms = ["current"]\n'


def case(name, points="contract"):
    """Register a case. `points` is "contract" for documented behaviour or "goal" for a target."""
    def register(function):
        if name in CASES:
            raise ValueError(f"duplicate case {name}")
        CASES[name] = (function, points, function.__doc__ or "")
        return function
    return register


def check(condition, message):
    """Fail the running case with `message` unless `condition` holds."""
    if not condition:
        raise AssertionError(message)


def cpu():
    """CPU seconds used so far by finished children and every descendant they waited for."""
    usage = resource.getrusage(resource.RUSAGE_CHILDREN)
    return usage.ru_utime + usage.ru_stime


@dataclasses.dataclass
class Result:
    """One finished command: exit code, captured text, wall seconds and instructions retired."""
    args: tuple
    code: int
    out: str
    err: str
    wall: float
    instructions: int | None = None
    cpu: float | None = None

    @property
    def json(self):
        """The single JSON object the command printed on stdout."""
        lines = [line for line in self.out.splitlines() if line.strip()]
        check(len(lines) == 1, f"{self.args}: expected one JSON line, got {len(lines)}: {self.brief}")
        return json.loads(lines[0])

    @property
    def data(self):
        """The `data` of a successful result."""
        self.ok()
        return self.json["data"]

    @property
    def brief(self):
        """The command and the ends of its output, for failure messages."""
        return f"`stack {' '.join(self.args)}` exit {self.code}; out={self.out[-700:]!r} err={self.err[-700:]!r}"

    def ok(self):
        """Require exit 0."""
        check(self.code == 0, f"expected success: {self.brief}")
        return self

    def fails(self, code=None, exit_code=None):
        """Require a failure, optionally with a Stack error code and an exit code."""
        check(self.code != 0, f"expected a failure: {self.brief}")
        if exit_code is not None:
            check(self.code == exit_code, f"expected exit {exit_code}: {self.brief}")
        if code is not None:
            found = [self.json["error"]["code"]] if "--json" in self.args else re.findall(r"error\[(\w+)\]", self.err)
            check(code in found, f"expected error {code}: {self.brief}")
        return self


class Sandbox:
    """A private HOME, Stack state directory and set of checkouts for one binary."""

    def __init__(self, binary):
        self.binary = str(Path(binary).resolve())
        self.root = Path(tempfile.mkdtemp(prefix="sev.", dir="/tmp")).resolve()
        self.home = self.root / "h"
        self.home.mkdir()
        self.checkouts = []
        self.children = []
        STORE.mkdir(parents=True, exist_ok=True)
        self.env = {
            "PATH": "/usr/bin:/bin:/usr/sbin:/sbin", "HOME": str(self.home), "TERM": "dumb", "LANG": "C.UTF-8",
            "STACK_STATE_DIR": str(self.root / "s"), "STACK_DATA_DIR": str(STORE),
            "STACK_CACHE_DIR": str(self.root / "c"), "GIT_CONFIG_GLOBAL": "/dev/null",
            "GIT_AUTHOR_NAME": "e", "GIT_AUTHOR_EMAIL": "e@example.invalid",
            "GIT_COMMITTER_NAME": "e", "GIT_COMMITTER_EMAIL": "e@example.invalid",
        }

    def project(self, name="p", toml="", files=None, git=True):
        """Create a checkout with `stack.toml` (when given) and `files`, committed when `git`."""
        path = self.root / name
        path.mkdir(parents=True)
        self.checkouts.append(path)
        if toml:
            (path / "stack.toml").write_text(LOCK + toml if "[lock]" not in toml else toml)
        self.write(path, files or {})
        if git:
            self.git(path, "init", "-q", "-b", "main")
            self.git(path, "add", "-A")
            self.git(path, "commit", "-q", "--allow-empty", "-m", "base")
        return path

    def write(self, path, files):
        """Write `{relative path: text}` under `path`; a name ending in .sh becomes executable."""
        for relative, text in files.items():
            target = path / relative
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text(text)
            if relative.endswith(".sh"):
                target.chmod(0o755)

    def commit(self, path):
        """Commit everything in a checkout, including stack.lock."""
        self.git(path, "add", "-A")
        self.git(path, "commit", "-q", "--allow-empty", "-m", "next")

    def worktree(self, project, name):
        """Add a linked Git worktree of `project` at its current commit."""
        path = self.root / name
        self.git(project, "worktree", "add", "-q", "--detach", str(path))
        self.checkouts.append(path)
        return path

    def git(self, path, *args):
        """Run git in `path` and return its output."""
        return subprocess.run(["git", *args], cwd=path, env=self.env, check=True, capture_output=True, text=True).stdout

    def popen(self, *args, cwd=None, env=None, **options):
        """Start `stack` in the background in its own process group."""
        child = subprocess.Popen([self.binary, *map(str, args)], cwd=cwd or self.root, env={**self.env, **(env or {})},
                                 start_new_session=True, **options)
        self.children.append(child)
        return child

    def stack(self, *args, cwd=None, input=None, env=None, timeout=120, measure=False):
        """Run `stack` to completion and return its Result."""
        command = [self.binary, *map(str, args)]
        report = self.root / "time"
        if measure:
            command = ["/usr/bin/time", "-l", "-o", str(report), *command]
        spent, began = cpu(), time.monotonic()
        child = subprocess.Popen(command, cwd=cwd or self.root, env={**self.env, **(env or {})}, text=True,
                                 stdin=subprocess.PIPE if input is not None else subprocess.DEVNULL,
                                 stdout=subprocess.PIPE, stderr=subprocess.PIPE, start_new_session=True)
        try:
            out, err = child.communicate(input, timeout=timeout)
        except subprocess.TimeoutExpired:
            os.killpg(child.pid, signal.SIGKILL)
            out, err = child.communicate()
            raise AssertionError(f"`stack {' '.join(map(str, args))}` still ran after {timeout}s; out={out[-500:]!r} err={err[-500:]!r}")
        wall = time.monotonic() - began
        found = re.search(r"(\d+)\s+instructions retired", report.read_text()) if measure else None
        return Result(tuple(map(str, args)), child.returncode, out, err, wall, int(found[1]) if found else None, cpu() - spent)

    def mcp(self, *args, roots=None):
        """Open an MCP session with this binary."""
        return Mcp(self, args, roots)

    def processes(self):
        """PIDs whose command line or working directory is inside this sandbox, with their commands."""
        listing = subprocess.run(["ps", "-axo", "pid=,command="], capture_output=True, text=True).stdout
        commands = dict(line.strip().split(None, 1) for line in listing.splitlines() if " " in line.strip())
        found = {pid for pid, command in commands.items() if self.root.name in command}
        pid = ""
        open_directories = ["lsof", "-nPbw", "-a", "-u", str(os.getuid()), "-d", "cwd", "-Fpn"]
        for line in subprocess.run(open_directories, capture_output=True, text=True).stdout.splitlines():
            if line.startswith("p"):
                pid = line[1:]
            elif line.startswith("n") and self.root.name in line:
                found.add(pid)
        found.discard(str(os.getpid()))
        return [f"{pid} {commands[pid]}" for pid in sorted(found) if pid in commands]

    def close(self):
        """Stop everything, remove the sandbox and return processes that survived `down`.

        A survivor gets time to exit by itself: a killed Postgres keeps one of the few shared-memory segments.
        """
        for child in self.children:
            if child.poll() is None:
                with contextlib.suppress(ProcessLookupError):
                    os.killpg(child.pid, signal.SIGKILL)
                child.wait()
        for path in self.checkouts:
            if (path / "stack.toml").exists():
                with contextlib.suppress(AssertionError):
                    self.stack("down", "--purge", "--json", "-C", path, timeout=60)
        left = running = self.processes()
        survivors = {line.split()[0] for line in left}
        for stop, patience in ((signal.SIGINT, 5), (signal.SIGKILL, 0)):
            for line in running:
                with contextlib.suppress(ProcessLookupError, PermissionError):
                    os.kill(int(line.split()[0]), stop)
            deadline = time.monotonic() + patience
            while (running := [line for line in self.processes() if line.split()[0] in survivors] if running else []) and time.monotonic() < deadline:
                time.sleep(0.05)
        subprocess.run(["chmod", "-R", "u+w", str(self.root)], capture_output=True)
        shutil.rmtree(self.root, ignore_errors=True)
        return left


class Mcp:
    """A JSON-RPC client for `stack mcp` that accepts one answer to each open request and nothing else."""

    def __init__(self, sandbox, args, roots, revision="2025-11-25"):
        self.child = sandbox.popen("mcp", *args, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                   stderr=subprocess.DEVNULL, bufsize=0)
        self.roots, self.serial, self.pending = roots, 0, b""
        self.open, self.answers, self.notices = set(), {}, []
        self.info = self.request("initialize", {
            "protocolVersion": revision, "capabilities": {"roots": {}} if roots is not None else {},
            "clientInfo": {"name": "evals", "version": "1"}})
        self.notify("notifications/initialized")

    def send(self, message):
        """Write one message."""
        self.child.stdin.write((json.dumps(message) + "\n").encode())

    def notify(self, method, params=None):
        """Send a notification."""
        self.send({"jsonrpc": "2.0", "method": method, "params": params or {}})

    def begin(self, method, params=None):
        """Send a request without waiting and return its id."""
        self.serial += 1
        self.open.add(self.serial)
        self.send({"jsonrpc": "2.0", "id": self.serial, "method": method, "params": params or {}})
        return self.serial

    def cancel(self, serial):
        """Cancel a request; from now on an answer to it fails the case."""
        self.open.discard(serial)
        self.notify("notifications/cancelled", {"requestId": serial})

    def read(self, timeout=60, end=False):
        """Read one message, or None at the end of the output when `end` allows that."""
        deadline = time.monotonic() + timeout
        while b"\n" not in self.pending:
            ready, _, _ = select.select([self.child.stdout], [], [], max(0, deadline - time.monotonic()))
            check(ready, "MCP server sent nothing in time")
            chunk = os.read(self.child.stdout.fileno(), 65536)
            if end and not chunk and not self.pending:
                return None
            check(chunk, "MCP server closed its output")
            self.pending += chunk
        line, self.pending = self.pending.split(b"\n", 1)
        return json.loads(line)

    def take(self, message):
        """File an answer under its id, answer a roots query, and keep any other message as a notice."""
        if message.get("method") == "roots/list":
            self.send({"jsonrpc": "2.0", "id": message["id"],
                       "result": {"roots": [{"uri": f"file://{root}"} for root in self.roots or []]}})
        elif "method" in message:
            self.notices.append(message)
        else:
            check(message.get("id") in self.open and ("result" in message) != ("error" in message), f"an answer nobody waits for: {message}")
            self.open.remove(message["id"])
            self.answers[message["id"]] = message

    def answer(self, serial, timeout=60):
        """The answer to one request, which must arrive within `timeout` seconds."""
        deadline = time.monotonic() + timeout
        while serial not in self.answers:
            self.take(self.read(deadline - time.monotonic()))
        return self.answers.pop(serial)

    def request(self, method, params=None, timeout=60):
        """Send a request and return its answer."""
        return self.answer(self.begin(method, params), timeout)

    def finish(self, timeout=20):
        """Close the input, file every answer still sent, and return the exit code."""
        deadline = time.monotonic() + timeout
        if not self.child.stdin.closed:
            self.child.stdin.close()
        while (message := self.read(deadline - time.monotonic(), end=True)) is not None:
            self.take(message)
        return self.child.wait(timeout)

    def call(self, tool, /, **arguments):
        """Call a tool and return Stack's result envelope."""
        response = self.request("tools/call", {"name": tool, "arguments": arguments}, 120)
        check("result" in response, f"{tool}: {response}")
        return response["result"].get("structuredContent") or json.loads(response["result"]["content"][0]["text"])


def wait_until(probe, timeout=15, message="condition never held"):
    """Poll `probe` until it returns a truthy value and return it."""
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        value = probe()
        if value:
            return value
        time.sleep(0.02)
    raise AssertionError(message)
