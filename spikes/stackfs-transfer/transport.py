#!/usr/bin/env python3
"""Byte-counting stdio proxy (StackFS transfer spike).

Spawns a child command and relays bytes between our stdin/stdout and the
child's stdin/stdout, counting every byte in each direction.  The counts
are written to a sideband JSON file (``--meter``) when the child exits, so
the metered stream itself is never modified.

Two invocation modes:

  transport.py --meter M.json [--tap-dir D] -- CMD ARGS...
      Plain proxy.  This is what the stackfs client uses in place of
      ``ssh host worker.py``.

  transport.py --meter M.json --rsh [-l USER] HOST CMD ARGS...
      Remote-shell mode for ``rsync -e "python3 transport.py --meter M --rsh"``.
      rsync appends HOST and the remote command; HOST (and ``-l USER``) are
      dropped and CMD is executed locally, so rsync's real wire protocol goes
      through the same counter.

``tx`` = bytes delivered from our stdin to the child (client -> worker),
``rx`` = bytes delivered from the child's stdout to our stdout
(worker -> client).  The child's stderr is relayed and counted separately
(``stderr``); over SSH it would share the channel, so it is reported, not
hidden.  ``--tap-dir`` additionally records the raw bytes of each direction
(``tx.bin``/``rx.bin``) for leak tests.
"""
import json
import os
import select
import subprocess
import sys
import threading
import time

BUF = 1 << 16


def parse(argv):
    meter = tap = None
    rsh = False
    i = 0
    while i < len(argv):
        a = argv[i]
        if a == "--meter":
            meter = argv[i + 1]
            i += 2
        elif a == "--tap-dir":
            tap = argv[i + 1]
            i += 2
        elif a == "--rsh":
            rsh = True
            i += 1
        elif a == "--":
            i += 1
            break
        else:
            break
    rest = argv[i:]
    if rsh:
        if rest[:1] == ["-l"]:
            rest = rest[2:]
        if not rest:
            sys.exit("transport.py --rsh: missing host")
        rest = rest[1:]  # drop HOST
    if not rest:
        sys.exit("transport.py: missing command")
    return meter, tap, rest


def pump(src, dst, counts, key, tap, close_dst):
    # rsync hands its remote shell a non-blocking stdout in some modes; an
    # EAGAIN must never silently drop bytes (that deadlocks the protocol),
    # so wait for readiness instead.
    try:
        while True:
            try:
                chunk = os.read(src, BUF)
            except BlockingIOError:
                select.select([src], [], [])
                continue
            except OSError:
                break
            if not chunk:
                break
            view = memoryview(chunk)
            try:
                while view:
                    try:
                        n = os.write(dst, view)
                    except BlockingIOError:
                        select.select([], [dst], [])
                        continue
                    if tap is not None:
                        tap.write(view[:n])
                    counts[key] += n
                    view = view[n:]
            except OSError as e:
                sys.stderr.write("transport.py: %s pump stopped: %s\n" % (key, e))
                break
    finally:
        if close_dst:
            try:
                os.close(dst)
            except OSError:
                pass


def main():
    meter, tap_dir, cmd = parse(sys.argv[1:])
    taps = {}
    if tap_dir:
        os.makedirs(tap_dir, exist_ok=True)
        for k in ("tx", "rx"):
            taps[k] = open(os.path.join(tap_dir, k + ".bin"), "wb")
    counts = {"tx": 0, "rx": 0, "stderr": 0}
    for fd in (0, 1, 2):
        try:
            os.set_blocking(fd, True)
        except OSError:
            pass
    t0 = time.monotonic()
    child = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                             stderr=subprocess.PIPE, bufsize=0)
    cin, cout, cerr = child.stdin.fileno(), child.stdout.fileno(), child.stderr.fileno()
    up = threading.Thread(target=pump, args=(0, cin, counts, "tx", taps.get("tx"), True), daemon=True)
    down = threading.Thread(target=pump, args=(cout, 1, counts, "rx", taps.get("rx"), False), daemon=True)
    err = threading.Thread(target=pump, args=(cerr, 2, counts, "stderr", None, False), daemon=True)
    for t in (up, down, err):
        t.start()
    rc = child.wait()
    down.join()
    err.join()
    # The upstream pump may still be blocked reading our stdin (the parent has
    # not closed it).  Give it a moment to drain anything already written.
    up.join(timeout=0.2)
    for f in taps.values():
        f.flush()
        f.close()
    if meter:
        rec = dict(counts, total=counts["tx"] + counts["rx"], exit=rc, cmd=cmd,
                   wall_ms=round((time.monotonic() - t0) * 1000, 3))
        tmp = meter + ".tmp"
        with open(tmp, "w") as f:
            json.dump(rec, f)
        os.replace(tmp, meter)
    try:
        sys.stdout.flush()
    except Exception:
        pass
    os._exit(rc if rc >= 0 else 128 - rc)


if __name__ == "__main__":
    main()
