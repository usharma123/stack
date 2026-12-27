"""Checks and helpers the case files share; it registers no cases."""
import hashlib
import os
import signal
import subprocess
import time

from harness import STORE, check, wait_until

FIELDS = {"ok": bool, "passed": bool, "command": str, "stack_version": str, "schema": int, "duration_ms": int}
POISON = "unverified.stack.invalid"
SLOW_PY = """import os, signal, time
def stop(*_):
    open("stopping", "w").close()
    time.sleep(1)
    os._exit(0)
signal.signal(signal.SIGTERM, stop)
import http.server
http.server.HTTPServer(("127.0.0.1", int(os.environ["PORT"])), http.server.SimpleHTTPRequestHandler).serve_forever()
"""


def envelope(value):
    """Require one well-formed result object whose parts agree, and return it."""
    wrong = [name for name, kind in FIELDS.items() if type(value.get(name)) is not kind]
    check(not wrong and value["schema"] == 1 and value["duration_ms"] >= 0, f"wrong fields {wrong}: {value}")
    check(("data" in value, "error" in value) == (value["ok"], not value["ok"]), f"`ok` does not match the content: {value}")
    if not value["ok"]:
        error = value["error"]
        check(not value["passed"] and type(error.get("retryable")) is bool, f"a failure that passed or has no `retryable`: {value}")
        check(all(type(error.get(name)) is str and error[name] for name in ("code", "message", "hint")), f"an incomplete error: {error}")
    return value


def said(result):
    """The envelope of a --json command: one newline-terminated line whose verdict is the exit code."""
    check(result.out.endswith("\n") and result.out.count("\n") == 1, f"not one line: {result.brief}")
    value = envelope(result.json)
    check(value["passed"] == (result.code == 0), f"`passed` and the exit code disagree: {result.brief}")
    return value


def compiled(box, path):
    """Compile a checkout, reusing the lock this very binary once resolved for the same stack.toml, and return it."""
    made = os.stat(box.binary)
    known = f"{box.binary} {made.st_size} {made.st_mtime_ns} {(path / 'stack.toml').read_text()}"
    saved = STORE.parent / "locks" / hashlib.sha256(known.encode()).hexdigest()
    lock = path / "stack.lock"
    if saved.exists() and not lock.exists():
        lock.write_bytes(saved.read_bytes())
    box.stack("compile", cwd=path).ok()
    saved.parent.mkdir(exist_ok=True)
    draft = saved.with_name(box.root.name)
    draft.write_bytes(lock.read_bytes())
    draft.rename(saved)
    return path


def up(box, path, *args):
    """The data of a successful `up`."""
    result = box.stack("up", "--json", *args, cwd=path).ok()
    return said(result)["data"]


def status(box, path):
    """The data of `status`, which passes exactly when nothing is started or everything is healthy."""
    value = said(box.stack("status", "--json", cwd=path))
    check(value["ok"] and value["passed"] == (value["data"]["healthy"] or not value["data"]["started"]), f"status: {value}")
    return value["data"]


def ports(result):
    """The port of every service a result checked."""
    return {entry["service"]: entry["port"] for entry in result["checks"]}


def alive(pid):
    """Whether a process exists and is not a zombie."""
    check(int(pid) > 1, f"{pid} is not a process id")
    state = subprocess.run(["ps", "-o", "stat=", "-p", str(pid)], capture_output=True, text=True).stdout.strip()
    return bool(state) and not state.startswith("Z")


def parent(pid):
    """The parent of a live process."""
    check(alive(pid), f"{pid} is not running")
    return int(subprocess.run(["ps", "-o", "ppid=", "-p", str(pid)], capture_output=True, text=True).stdout)


def kill(box, pid):
    """Kill a process of this sandbox, never any other, and wait until it is gone."""
    check(alive(pid) and any(line.startswith(f"{pid} ") for line in box.processes()), f"{pid} is not a process of this sandbox")
    os.kill(pid, signal.SIGKILL)
    wait_until(lambda: not alive(pid), message=f"{pid} survived SIGKILL")


def blocked(child):
    """Wait until a running child uses no processor time, so it is waiting for something."""
    def used():
        clock = subprocess.run(["ps", "-o", "time=", "-p", str(child.pid)], capture_output=True, text=True).stdout
        check(clock.strip() and child.poll() is None, "it ended instead of waiting")
        return float(clock.split(":")[-1])

    before = used()
    while time.sleep(0.3) or (now := used()) - before > 0.01:
        before = now


def written(path):
    """The text of a file once it has any."""
    return wait_until(lambda: path.exists() and path.read_text().strip(), message=f"{path.name} was never written")
