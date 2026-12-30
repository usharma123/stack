#!/usr/bin/env python3
"""A backend that starts programs on this machine, and that misbehaves as the device says.

Usage: backend.py DIRECTORY, with a question on stdin. It follows docs/DESIGN.md.
"""

import fcntl
import json
import os
import pathlib
import shutil
import signal
import socket
import subprocess
import sys
import time

DEVICES = {
    "fake": "does as it is asked",
    "loses_reply": "starts the program and dies before it answers",
    "loses_request": "dies before it starts the program",
    "starts_twice": "starts the program twice under one key",
    "gives_other": "runs the program on another device than asked",
    "restarts": "starts the program again, once, when it has ended, and takes only that one for idle",
    "forgets": "no longer knows a program two seconds after its start",
    "tells_late": "says that a program is starting when its time is over, until it is stopped",
    "stops_late": "cannot say for certain that a program stopped, the first two times",
    "forgets_it": "no longer knows which program it was once that has ended",
    "stammers": "fails to answer every second question of a driver, except to start, find or stop a program",
}


def refuse(code, why):
    print(json.dumps({"refuse": {"code": code, "why": why}}))
    sys.exit()


def read(path):
    return path.read_text() if path.exists() else None


def alive(pid, send=0):
    """Whether the group `pid` got the signal `send`. macOS forbids it for one that has only exited."""
    try:
        os.killpg(int(pid), send)
        return True
    except (ProcessLookupError, PermissionError):
        return False


def busy(home):
    """Whether something that the launch started is there, by the locked file that it all keeps open."""
    with (home / "open").open("a") as file:
        try:
            fcntl.flock(file, fcntl.LOCK_SH | fcntl.LOCK_NB)
        except BlockingIOError:
            return True
    return False


def start(order, home):
    """Start one launch of `order` in `home`, held by a process of its own."""
    home.mkdir(parents=True)
    (home / "out").mkdir()
    (home / "order.json").write_text(json.dumps(order))
    log = (home / "log").open("wb")
    hold = [sys.executable, "-S", "-E", __file__, str(home), "hold"]
    child = subprocess.Popen(hold, stdin=subprocess.DEVNULL, stdout=log, stderr=log, start_new_session=True)
    (home / "pid").write_text(str(child.pid))


def reserve():
    """A port where a program can listen. No connection gets it before the program does, because it is lower than those that
    a system gives to connections, and no other launch while the socket is open, which has the same number for UDP. The
    program gets the socket too: it may outlive this process."""
    for n in range(1000):
        address, held = ("127.0.0.1", 23000 + (os.getpid() + n) % 1000), socket.socket(type=socket.SOCK_DGRAM)
        try:
            held.bind(address)
            socket.create_server(address).close()
            return held
        except OSError:
            held.close()
    sys.exit("there is no free port")


def hold(home):
    order = json.loads((home / "order.json").read_text())
    (role,) = order["launch"]["roles"]
    values = {"{out}": str(home / "out"), "{host}": "127.0.0.1"}
    for name, artifact in role.get("mounts", {}).items():
        values[f"{{mount:{name}}}"] = str(next(outputs(home.parents[1], artifact), order["paths"][artifact]))
    urls, held = {}, []
    for name in role.get("ports", []):
        held.append(reserve())
        values[f"{{port:{name}}}"] = str(held[-1].getsockname()[1])
        urls[name] = "http://127.0.0.1:" + values[f"{{port:{name}}}"]

    def fill(text):
        for name, value in values.items():
            text = text.replace(name, value)
        return text

    kept = (home / "open").open("a")
    fcntl.flock(kept, fcntl.LOCK_EX)
    kept_open = [file.fileno() for file in [kept, *held]]
    for n in range(2 if order["place"]["device"] == "restarts" else 1):
        env = os.environ | {name: fill(value) for name, value in role.get("env", {}).items()}
        child = subprocess.Popen([fill(word) for word in role["argv"]], env=env, pass_fds=kept_open)
        (home / "running").write_text(json.dumps({"generation": f"{child.pid}-{n}", "urls": urls, "at": time.time()}))
        try:
            idle = order["place"].get("idle_seconds") if n else None
            code = child.wait(idle or order["place"]["max_seconds"])
            ended = {"exit": code, "reason": f"exit {code}"}
        except subprocess.TimeoutExpired:
            ended = {"reason": "idle" if idle else "time_limit", "generation": f"{child.pid}-{n}"}
    (home / "ended").write_text(json.dumps(ended))
    os.killpg(0, signal.SIGKILL)


def outputs(root, artifact):
    """What launches left that was given the name of this artifact."""
    return (mark.with_name("out") for mark in root.glob("*/*/kept") if mark.read_text() == artifact)


def keep(home, artifact):
    if not (home / "out").is_dir():
        refuse("conflict", "what it left is gone")
    (home / "kept").write_text(artifact)


def submit(root, order):
    device = order["place"].get("device", "fake")
    if device not in DEVICES:
        refuse("no_capacity", f"there is no device {device}")
    order["place"]["device"] = device
    if device == "loses_request":
        os._exit(1)
    home = root / order["key"] / "0"
    if home.parent.exists():
        if not home.exists() or json.loads((home / "order.json").read_text()) != order:
            refuse("conflict", "the key names another order, or was given up")
    else:
        start(order, home)
        if device == "starts_twice":
            start(order, root / order["key"] / "1")
    if device == "loses_reply":
        os._exit(1)
    return f"{order['key']}/0"


def find(root, key):
    """The handles of `key`. One that has none is given up: a slow `submit` can no longer use it."""
    (root / key).mkdir(exist_ok=True)
    return sorted(f"{key}/{d.name}" for d in (root / key).iterdir())


def observe(home):
    if not home.exists():
        return {"phase": "lost", "usd_micro": 0}
    device = json.loads((home / "order.json").read_text())["place"]["device"]
    seen = {"device": "slower" if device == "gives_other" else device, "usd_micro": 10}
    held = alive(read(home / "pid"))
    running, ended = read(home / "running"), read(home / "ended")
    if device == "tells_late" and "time_limit" in (ended or "") and not read(home / "stops"):
        return seen | {"phase": "starting", "reason": "terminating"}
    if (ended or not held) and not busy(home):
        ran = {"generation": json.loads(running)["generation"]} if running and device != "forgets_it" else {}
        return seen | ran | {"phase": "ended"} | json.loads(ended or '{"reason": "stopped"}')
    if not running:
        return seen | {"phase": "starting"}
    running = json.loads(running)
    if device == "forgets" and time.time() > running["at"] + 2:
        os.killpg(int(read(home / "pid")), signal.SIGKILL)
        return {"phase": "lost", "usd_micro": 10}
    return seen | {"phase": "running", "urls": running["urls"], "generation": running["generation"]}


def stop(home):
    device = json.loads((home / "order.json").read_text())["place"]["device"]
    tries = home / "stops"
    tries.write_text((read(tries) or "") + ".")
    if device == "stops_late" and len(tries.read_text()) < 3:
        sys.exit("the provider did not answer")
    until = time.time() + 2
    while busy(home) and (alive(read(home / "pid"), signal.SIGKILL) or time.time() < until):
        time.sleep(0.02)
    if busy(home):
        sys.exit("something it started still runs")


def stammer(root, op, asked):
    """`describe` does not say for which device, so once it was named, all counts that a driver asks: it works in .stack."""
    if asked.get("place", {}).get("device") == "stammers":
        (root / "stammers").touch()
    if (
        (root / "stammers").exists()
        and pathlib.Path.cwd().name == ".stack"
        and op in ("describe", "quote", "observe", "fetch")
    ):
        times = root / f"times-{op}"
        times.write_text((read(times) or "") + ".")
        if len(times.read_text()) % 2:
            sys.exit("the provider did not answer")


def main():
    root = pathlib.Path(sys.argv[1]).absolute()
    if sys.argv[2:] == ["hold"]:
        hold(root)
    question = json.load(sys.stdin)
    op, asked = question["op"], question["in"]
    root.mkdir(exist_ok=True)
    one_at_a_time = (root / ".lock").open("w")
    if op in ("submit", "find"):
        fcntl.flock(one_at_a_time, fcntl.LOCK_EX)
    home = root / asked.get("handle", "none")
    stammer(root, op, asked)
    site = {"devices": list(DEVICES), "max_gpus": 1, "max_seconds": 3600, "images": False, "containment": "none"}
    ops = {
        "describe": lambda: (
            site | {"enforces": []} | {name: root.with_name(name).exists() for name in ("together", "hub", "idle")}
        ),
        "quote": lambda: 10 * asked["place"]["max_seconds"],
        "submit": lambda: submit(root, asked),
        "find": lambda: find(root, asked["key"]),
        "observe": lambda: observe(home),
        "stop": lambda: stop(home),
        "logs": lambda: (home / "log").read_bytes()[-asked["bytes"] :].decode(errors="replace"),
        "fetch": lambda: shutil.copytree(home / "out", asked["into"]) and None,
        "keep": lambda: keep(home, asked["artifact"]),
        "holds": lambda: any(outputs(root, asked["artifact"])),
    }
    if op not in ops:
        refuse("unsupported", f"there is no {op}")
    print(json.dumps({"ok": ops[op]()}))


if __name__ == "__main__":
    main()
