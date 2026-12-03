#!/usr/bin/env python3
"""StackFS transfer spike: receiver ("worker").

Speaks one bidirectional byte stream on stdin/stdout -- exactly what
``ssh host python3 worker.py --root DIR`` would carry.  Layout under
``--root``::

    mirror.git/           bare mirror (objects arrive here via index-pack)
    runs/<run_id>/        detached linked worktree per run

Protocol (all JSON lines are UTF-8, '\n'-terminated, <= 4096 bytes):

  client -> {"op": "seed"|"sync", "v": 1, "object_format": "sha1"|"sha256",
             "base": OID, ["commit": OID, "run_id": ID, "need_pack": bool,
             "allow_full_pack": bool]}
  worker -> {"ok": true, "have_base": bool, "have_commit": bool,
             "expect_pack": bool}            (or {"ok": false, "error": ...})
  client -> pack bytes in frames: 4-byte big-endian length + data; a
            zero-length frame terminates (only when expect_pack)
  worker -> {"ok": true, ...timings...}      (or {"ok": false, "error": ...})

All input is treated as untrusted: the handshake length is bounded, run_id
and object ids are validated against strict patterns, frames are bounded,
and after receiving a sync pack the commit's single parent must equal the
claimed base and the tree must be fully connected.
"""
import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time

MAX_LINE = 4096
MAX_FRAME = 1 << 20
RUN_ID_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$")
OID_RE = {"sha1": re.compile(r"^[0-9a-f]{40}$"), "sha256": re.compile(r"^[0-9a-f]{64}$")}
GIT_CFG = ["-c", "gc.auto=0", "-c", "maintenance.auto=false", "-c", "core.autocrlf=false",
           "-c", "core.fsmonitor=false"]


class Reject(Exception):
    pass


def now():
    return time.monotonic()


def ms(t0):
    return round((now() - t0) * 1000, 3)


def worker_env():
    env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
    # Behave like a clean remote box: ignore the local user's git config.
    env["GIT_CONFIG_GLOBAL"] = os.devnull
    env["GIT_CONFIG_NOSYSTEM"] = "1"
    env["GIT_TERMINAL_PROMPT"] = "0"
    return env


class Worker:
    def __init__(self, root):
        self.root = os.path.abspath(root)
        self.mirror = os.path.join(self.root, "mirror.git")
        self.runs = os.path.join(self.root, "runs")
        self.env = worker_env()
        self.inp = sys.stdin.buffer
        self.out = sys.stdout.buffer

    # -- io ---------------------------------------------------------------
    def send(self, obj):
        self.out.write(json.dumps(obj, sort_keys=True).encode() + b"\n")
        self.out.flush()

    def read_line(self):
        line = self.inp.readline(MAX_LINE + 1)
        if not line:
            raise Reject("unexpected EOF before handshake")
        if len(line) > MAX_LINE or not line.endswith(b"\n"):
            raise Reject("handshake line too long or unterminated")
        try:
            obj = json.loads(line)
        except ValueError:
            raise Reject("handshake is not valid JSON")
        if not isinstance(obj, dict):
            raise Reject("handshake must be a JSON object")
        return obj

    def read_exact(self, n):
        buf = self.inp.read(n)
        if buf is None or len(buf) != n:
            raise Reject("unexpected EOF in pack stream")
        return buf

    # -- git --------------------------------------------------------------
    def git(self, *args, check=True, input=None, cwd=None):
        p = subprocess.run(["git", "--git-dir", self.mirror, *GIT_CFG, *args], env=self.env,
                           input=input, cwd=cwd, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        if check and p.returncode != 0:
            raise Reject("git %s failed: %s" % (args[0], p.stderr.decode(errors="replace").strip()))
        return p

    def ensure_mirror(self, fmt):
        os.makedirs(self.runs, exist_ok=True)
        if not os.path.isdir(self.mirror):
            tmp = tempfile.mkdtemp(prefix=".mirror-init-", dir=self.root)
            subprocess.run(["git", "init", "-q", "--bare", "--template=", "--object-format=" + fmt, tmp],
                           env=self.env, check=True, stdout=subprocess.DEVNULL)
            for k, v in (("gc.auto", "0"), ("maintenance.auto", "false"), ("core.autocrlf", "false"),
                         ("receive.fsckObjects", "true")):
                subprocess.run(["git", "--git-dir", tmp, "config", k, v], env=self.env, check=True)
            os.rename(tmp, self.mirror)
        got = self.git("rev-parse", "--show-object-format").stdout.decode().strip()
        if got != fmt:
            raise Reject("mirror object format %s != client %s" % (got, fmt))

    def obj_type(self, oid):
        p = self.git("cat-file", "-t", oid, check=False)
        return p.stdout.decode().strip() if p.returncode == 0 else None

    def receive_pack(self, fix_thin):
        """Read frames from the stream into `index-pack --stdin`."""
        args = ["index-pack", "--stdin"] + (["--fix-thin"] if fix_thin else [])
        errf = tempfile.TemporaryFile()
        p = subprocess.Popen(["git", "--git-dir", self.mirror, *GIT_CFG, *args], env=self.env,
                             stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=errf)
        received = 0
        broken = False
        try:
            while True:
                hdr = self.read_exact(4)
                n = int.from_bytes(hdr, "big")
                if n == 0:
                    break
                if n > MAX_FRAME:
                    raise Reject("frame too large")
                data = self.read_exact(n)
                received += n
                if not broken:
                    try:
                        p.stdin.write(data)
                    except BrokenPipeError:
                        broken = True  # keep draining; report index-pack's error below
        finally:
            try:
                p.stdin.close()
            except BrokenPipeError:
                pass
            out = p.stdout.read()
            rc = p.wait()
        if rc != 0:
            errf.seek(0)
            raise Reject("index-pack failed: %s" % errf.read().decode(errors="replace").strip())
        # index-pack prints "pack\t<hash>" (or "keep\t<hash>")
        name = out.decode().strip().split("\t")[-1] if out.strip() else None
        return received, name

    # -- ops --------------------------------------------------------------
    def validate_common(self, hs):
        fmt = hs.get("object_format")
        if fmt not in OID_RE:
            raise Reject("bad object_format")
        if hs.get("v") != 1:
            raise Reject("unsupported protocol version")
        base = hs.get("base")
        if not isinstance(base, str) or not OID_RE[fmt].match(base):
            raise Reject("bad base object id")
        return fmt, base

    def op_seed(self, hs):
        fmt, base = self.validate_common(hs)
        self.ensure_mirror(fmt)
        have_base = self.obj_type(base) == "commit"
        self.send({"ok": True, "have_base": have_base, "have_commit": have_base,
                   "expect_pack": not have_base})
        timings = {}
        received, pack = 0, None
        if not have_base:
            t = now()
            received, pack = self.receive_pack(fix_thin=False)
            timings["index_pack_ms"] = ms(t)
            if self.obj_type(base) != "commit":
                raise Reject("seed pack did not contain base commit")
        t = now()
        self.git("update-ref", "refs/stackfs/bases/" + base, base)
        timings["update_ref_ms"] = ms(t)
        self.send({"ok": True, "op": "seed", "base": base, "pack": pack, "pack_bytes": received,
                   "timings": timings})

    def op_sync(self, hs):
        fmt, base = self.validate_common(hs)
        commit = hs.get("commit")
        run_id = hs.get("run_id")
        need_pack = hs.get("need_pack")
        allow_full = hs.get("allow_full_pack", False)
        if not isinstance(commit, str) or not OID_RE[fmt].match(commit):
            raise Reject("bad commit object id")
        if not isinstance(run_id, str) or not RUN_ID_RE.match(run_id) or ".." in run_id:
            raise Reject("bad run_id")
        if not isinstance(need_pack, bool) or not isinstance(allow_full, bool):
            raise Reject("bad flags")
        if not need_pack and commit != base:
            raise Reject("need_pack=false requires commit == base")
        self.ensure_mirror(fmt)
        run_dir = os.path.join(self.runs, run_id)
        if os.path.lexists(run_dir) or self.git("rev-parse", "-q", "--verify",
                                                "refs/stackfs/runs/" + run_id, check=False).returncode == 0:
            raise Reject("run_id already exists")
        have_base = self.obj_type(base) == "commit"
        have_commit = self.obj_type(commit) == "commit"
        expect_pack = not have_commit
        if expect_pack and not have_base and not allow_full:
            raise Reject("worker does not have base %s; run seed-base first (or pass --allow-full-pack)" % base)
        self.send({"ok": True, "have_base": have_base, "have_commit": have_commit,
                   "expect_pack": expect_pack})
        timings = {}
        received, pack = 0, None
        t_all = now()
        if expect_pack:
            t = now()
            received, pack = self.receive_pack(fix_thin=have_base)
            timings["index_pack_ms"] = ms(t)
        t = now()
        if self.obj_type(commit) != "commit":
            raise Reject("commit %s missing after receive" % commit)
        if commit != base:
            body = self.git("cat-file", "commit", commit).stdout.decode(errors="replace")
            header = body.split("\n\n", 1)[0].splitlines()
            parents = [ln.split()[1] for ln in header if ln.startswith("parent ")]
            if parents != [base]:
                raise Reject("commit parent %r is not the claimed base %s" % (parents, base))
        # Connectivity: every object reachable from commit (and not from base,
        # when we have it) must now exist; rev-list errors on a missing object.
        revs = [commit] + (["^" + base] if have_base and commit != base else [])
        self.git("rev-list", "--objects", "--quiet", *revs)
        timings["verify_ms"] = ms(t)
        t = now()
        self.git("update-ref", "refs/stackfs/runs/" + run_id, commit)
        if not have_base:
            self.git("update-ref", "refs/stackfs/bases/" + base, base)
        timings["update_ref_ms"] = ms(t)
        t = now()
        self.git("worktree", "add", "-q", "--detach", run_dir, commit)
        timings["worktree_ms"] = ms(t)
        timings["worker_total_ms"] = ms(t_all)
        self.send({"ok": True, "op": "sync", "run_id": run_id, "commit": commit, "run_dir": run_dir,
                   "pack": pack, "pack_bytes": received, "used_full_pack": expect_pack and not have_base,
                   "timings": timings})

    def serve(self):
        hs = self.read_line()
        op = hs.get("op")
        if op == "seed":
            self.op_seed(hs)
        elif op == "sync":
            self.op_sync(hs)
        else:
            raise Reject("unknown op")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--root", required=True)
    a = ap.parse_args()
    os.makedirs(a.root, exist_ok=True)
    w = Worker(a.root)
    try:
        w.serve()
    except Reject as e:
        try:
            w.send({"ok": False, "error": str(e)})
        except (BrokenPipeError, OSError):
            pass
        sys.exit(1)


if __name__ == "__main__":
    main()
