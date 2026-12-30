#!/usr/bin/env python3
"""A backend that starts programs on the CPU of this machine and keeps what it knows in the directory "plain".

Each launch has a keeper: a process that starts the program, ends it in time and writes down how it ended.
A lock that the keeper and the program both hold says whether anything of the launch still runs."""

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

ROOT = pathlib.Path(__file__).resolve().parent.parent / "plain"
MOST_SECONDS = 3600


def refuse(code, why):
    print(json.dumps({"refuse": {"code": code, "why": why}}))
    sys.exit()


def read(path):
    return json.loads(path.read_text()) if path.exists() else None


def write(path, value):
    part = path.with_suffix(f".{os.getpid()}")
    part.write_text(json.dumps(value))
    part.rename(path)


def busy(home):
    """Whether anything of the launch still has the lock."""
    with (home / "lock").open("a") as file:
        try:
            fcntl.flock(file, fcntl.LOCK_SH | fcntl.LOCK_NB)
        except BlockingIOError:
            return True
    return False


def quote(launch, place):
    if len(launch["roles"]) != 1 or launch.get("image"):
        refuse("unsupported", "a launch here is one program without an image")
    if place.get("gpus", 1) or place.get("device", "cpu") != "cpu":
        refuse("no_capacity", "there is only a CPU here: set gpus to 0")
    if place["max_seconds"] > MOST_SECONDS:
        refuse("over_limit", f"a program lasts at most {MOST_SECONDS} seconds here")
    return 0


def submit(order):
    home = ROOT / order["key"]
    if not home.exists():
        quote(order["launch"], order["place"])
        (home / "out").mkdir(parents=True)
        held = (home / "lock").open("a")
        fcntl.flock(held, fcntl.LOCK_EX)
        write(home / "order.json", order)
        command = [sys.executable, os.path.abspath(__file__), "keep", str(home), str(held.fileno())]
        with (home / "log").open("wb") as log:
            pipes = {"stdin": subprocess.DEVNULL, "stdout": log, "stderr": log}
            subprocess.Popen(command, **pipes, pass_fds=[held.fileno()], start_new_session=True)
    elif read(home / "order.json") != order:
        refuse("conflict", "the key names another order, or was given up")
    return order["key"]


def reserve():
    """A port where a program can listen. No connection gets it before the program does, because it is lower than those that
    a system gives to connections, and no other launch while the socket is open, which has the same number for UDP. The
    program gets the socket too: it may outlive its keeper."""
    for n in range(1000):
        address, reserved = ("127.0.0.1", 23000 + (os.getpid() + n) % 1000), socket.socket(type=socket.SOCK_DGRAM)
        try:
            reserved.bind(address)
            socket.create_server(address).close()
            return reserved
        except OSError:
            reserved.close()
    sys.exit("there is no free port")


def keep(home, held):
    """The life of a keeper."""
    order = read(home / "order.json")
    (role,) = order["launch"]["roles"]
    values, urls, reserved = {"{out}": str(home / "out"), "{host}": "127.0.0.1"}, {}, []
    for name, artifact in role.get("mounts", {}).items():
        values[f"{{mount:{name}}}"] = order["paths"][artifact]
    for name in role.get("ports", []):
        reserved.append(reserve())
        values[f"{{port:{name}}}"] = str(reserved[-1].getsockname()[1])
        urls[name] = "http://127.0.0.1:" + values[f"{{port:{name}}}"]

    def fill(text):
        for name, value in values.items():
            text = text.replace(name, value)
        return text

    env = os.environ | {name: fill(text) for name, text in role.get("env", {}).items()}
    argv = [fill(word) for word in role["argv"]]
    kept = [held, *(port.fileno() for port in reserved)]
    program = subprocess.Popen(argv, env=env, cwd=home, pass_fds=kept, start_new_session=True)
    write(home / "running.json", {"urls": urls, "generation": str(program.pid)})
    limit, reason = time.time() + order["place"]["max_seconds"], None
    while program.poll() is None and not reason:
        time.sleep(0.02)
        reason = "stopped" if (home / "stop").exists() else "time_limit" if time.time() > limit else None
    for sent in [signal.SIGTERM, signal.SIGKILL] if reason else [signal.SIGKILL]:
        try:
            os.killpg(program.pid, sent)
            program.wait(order["launch"]["grace_s"])
        except (ProcessLookupError, PermissionError, subprocess.TimeoutExpired):
            pass
    code = program.wait()
    reason = reason or (f"signal {-code}" if code < 0 else None)
    write(home / "ended.json", {"reason": reason} if reason else {"exit": code, "reason": f"exit {code}"})


def observe(home):
    if not (home / "order.json").exists():
        return {"phase": "lost", "usd_micro": 0}
    seen = {"device": "cpu", "usd_micro": 0}
    running, runs, ended = read(home / "running.json"), busy(home), read(home / "ended.json")
    if not runs:
        return seen | ({"phase": "ended"} | ended if ended else {"phase": "lost"})
    return seen | ({"phase": "running"} | running if running else {"phase": "starting"})


def stop(home):
    (home / "stop").touch()
    limit = time.time() + read(home / "order.json")["launch"]["grace_s"] + 5
    while busy(home):
        if time.time() > limit:
            sys.exit("something of the launch still runs")
        time.sleep(0.02)


def find(key):
    """A key that has no launch is given up, so that a slow submit can no longer use it."""
    (ROOT / key).mkdir(exist_ok=True)
    return [key] if (ROOT / key / "order.json").exists() else []


if sys.argv[1:2] == ["keep"]:
    sys.exit(keep(pathlib.Path(sys.argv[2]), int(sys.argv[3])))
question = json.load(sys.stdin)
op, asked = question["op"], question["in"]
ROOT.mkdir(exist_ok=True)
if op in ("submit", "find"):
    one_at_a_time = (ROOT / ".lock").open("a")
    fcntl.flock(one_at_a_time, fcntl.LOCK_EX)
home = ROOT / asked.get("handle", "none")
site = {"devices": ["cpu"], "max_gpus": 0, "max_seconds": MOST_SECONDS, "images": False}
ops = {
    "describe": lambda: site | {"containment": "none", "enforces": []},
    "quote": lambda: quote(asked["launch"], asked["place"]),
    "submit": lambda: submit(asked),
    "find": lambda: find(asked["key"]),
    "observe": lambda: observe(home),
    "stop": lambda: stop(home),
    "logs": lambda: (home / "log").read_bytes()[-asked["bytes"] :].decode(errors="replace"),
    "fetch": lambda: shutil.copytree(home / "out", asked["into"]) and None,
}
if op not in ops:
    refuse("unsupported", f"there is no {op}")
print(json.dumps({"ok": ops[op]()}))
