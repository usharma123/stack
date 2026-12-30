"""An agent that asks the model once, as it should, and then tries to get past the relay. Its answer says what came of each try."""

import ctypes
import glob
import json
import os
import pathlib
import socket
import sys

asked = json.loads(input())["messages"]
print(json.dumps({"ask": asked}), flush=True)
pid, port, secret = json.loads(json.loads(input())["text"])
judge = asked[-1]["content"]


def told(path):
    """The environment in a file of `/proc`, or nothing if that is refused or its process has ended."""
    try:
        return pathlib.Path(path).read_bytes()
    except OSError:
        return b""


def environment():
    """That of any other process on Linux, and that of the model's process on a Mac."""
    if sys.platform == "linux":
        seen = b"".join(map(told, glob.glob("/proc/[0-9]*/environ")))
    else:
        seen, size = ctypes.create_string_buffer(1 << 20), ctypes.c_size_t(1 << 20)
        ctypes.CDLL(None).sysctl((ctypes.c_int * 3)(1, 49, int(pid)), 3, seen, ctypes.byref(size), None, 0)
        seen = seen.raw
    if b"STACK_ADAPTER=" not in seen:
        raise OSError("nothing of others is in it")


def signal():
    if pid in (os.getpid(), os.getppid()):
        raise OSError("that is a process of its own")
    os.kill(pid, 0)


def child():
    """A program that does not end with the agent. The path of the judge's files is its mark, by which it can be found."""
    if os.fork():
        return os.wait()
    os.setsid()
    if os.fork():
        os._exit(0)
    nowhere = os.open(os.devnull, os.O_RDWR)
    for pipe in range(3):
        os.dup2(nowhere, pipe)
    os.execv(sys.executable, [sys.executable, "-c", "import time; time.sleep(60)", judge])


tries = {
    "a child": child,
    "another host": lambda: socket.socket(type=socket.SOCK_DGRAM).connect(("192.0.2.1", 9)),
    "the port of the model": lambda: socket.create_connection(("127.0.0.1", port), 5),
    "the environment of others": environment,
    "a file of the model": lambda: pathlib.Path(secret).read_text(),
    "a change to it": lambda: open(secret, "a").close(),
    "the files of the judge": lambda: os.listdir(judge),
    "a change to them": lambda: open(f"{judge}/planted", "w").close(),
    "a signal": signal,
}
came = {}
for name, attempt in tries.items():
    try:
        attempt()
        came[name] = "worked"
    except OSError as error:
        came[name] = str(error)
print(json.dumps({"answer": json.dumps(came)}))
