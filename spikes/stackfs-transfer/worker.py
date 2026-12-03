#!/usr/bin/env python3
"""StackFS transfer spike: receiver ("worker").

Speaks one bidirectional byte stream on stdin/stdout -- exactly what
``ssh host python3 worker.py --root DIR`` would carry.  Layout under
``--root``::

    mirror.git/           bare mirror (validated objects only)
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

All input is untrusted:
  * the handshake line is bounded; every field is type-checked (bool is not
    an int) and regex fields are matched with fullmatch;
  * a pack is received into a QUARANTINE object directory with
    `index-pack --strict` (fsck: `.git`/`..` entries, duplicate entries,
    malformed objects are refused) and only migrated into the mirror after:
    the target commit's single parent is the claimed base, the target (or,
    for a seed, the base) is fully connected, and the pack holds no object
    that is neither reachable from the target nor already in the mirror;
  * a base is reported as present only if it was pinned after a full
    connectivity check (refs/stackfs/bases/<oid>);
  * after `worktree add`, the checkout must match the commit (clean status,
    file count == tree entry count); otherwise the run is removed and
    refused (e.g. case-colliding names on a case-insensitive filesystem).
"""
import argparse
import json
import os
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import time

MAX_LINE = 4096
MAX_FRAME = 1 << 20
RUN_ID_RE = re.compile(r"[A-Za-z0-9][A-Za-z0-9._-]{0,63}")
OID_RE = {"sha1": re.compile(r"[0-9a-f]{40}")}  # sha256 is refused (not supported by this spike)
GIT_CFG = ["-c", "gc.auto=0", "-c", "maintenance.auto=false", "-c", "core.autocrlf=false",
           "-c", "core.fsmonitor=false"]


class Reject(Exception):
    pass


def stat_islnk(st):
    return stat.S_ISLNK(st.st_mode)


def stat_isreg(st):
    return stat.S_ISREG(st.st_mode)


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
    env["GIT_NO_LAZY_FETCH"] = "1"
    return env


def field(hs, key, kind, pattern=None, default=None, required=True):
    if key not in hs:
        if required:
            raise Reject("missing field %s" % key)
        return default
    v = hs[key]
    if type(v) is not kind:  # exact type: bool is not accepted where int is expected
        raise Reject("bad type for %s" % key)
    if pattern is not None and not pattern.fullmatch(v):
        raise Reject("bad value for %s" % key)
    return v


class Worker:
    def __init__(self, root):
        self.root = os.path.abspath(root)
        self.mirror = os.path.join(self.root, "mirror.git")
        self.objects = os.path.join(self.mirror, "objects")
        self.runs = os.path.join(self.root, "runs")
        self.env = worker_env()
        self.new_files = []  # files migrated into the mirror by this connection (for rollback)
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
    def git(self, *args, check=True, input=None, quarantine=None):
        env = self.env
        if quarantine:
            env = dict(env, GIT_OBJECT_DIRECTORY=quarantine, GIT_ALTERNATE_OBJECT_DIRECTORIES=self.objects)
        p = subprocess.run(["git", "--git-dir", self.mirror, *GIT_CFG, *args], env=env, input=input,
                           stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        if check and p.returncode != 0:
            raise Reject("git %s failed: %s" % (args[0], p.stderr.decode(errors="replace").strip()[-500:]))
        return p

    def ensure_mirror(self, fmt):
        os.makedirs(self.runs, exist_ok=True)
        if not os.path.isdir(self.mirror):
            tmp = tempfile.mkdtemp(prefix=".mirror-init-", dir=self.root)
            subprocess.run(["git", "init", "-q", "--bare", "--template=", "--object-format=" + fmt, tmp],
                           env=self.env, check=True, stdout=subprocess.DEVNULL)
            for k, v in (("gc.auto", "0"), ("maintenance.auto", "false"), ("core.autocrlf", "false")):
                subprocess.run(["git", "--git-dir", tmp, "config", k, v], env=self.env, check=True)
            os.rename(tmp, self.mirror)
        got = self.git("rev-parse", "--show-object-format").stdout.decode().strip()
        if got != fmt:
            raise Reject("mirror object format %s != client %s" % (got, fmt))

    def obj_type(self, oid, quarantine=None):
        p = self.git("cat-file", "-t", oid, check=False, quarantine=quarantine)
        return p.stdout.decode().strip() if p.returncode == 0 else None

    def pinned(self, base):
        p = self.git("rev-parse", "-q", "--verify", "refs/stackfs/bases/" + base, check=False)
        return p.returncode == 0 and p.stdout.decode().strip() == base

    # -- quarantine -------------------------------------------------------
    def receive_pack(self, fix_thin):
        """Frames -> `index-pack --stdin --strict` into a quarantine object dir."""
        # outside objects/ (same filesystem, so migration is a rename): a refused
        # pack leaves no trace in the mirror, not even a directory mtime
        q = tempfile.mkdtemp(prefix=".incoming-", dir=self.root)
        os.makedirs(os.path.join(q, "pack"))
        args = ["index-pack", "--stdin", "--strict"] + (["--fix-thin"] if fix_thin else [])
        env = dict(self.env, GIT_OBJECT_DIRECTORY=q, GIT_ALTERNATE_OBJECT_DIRECTORIES=self.objects)
        errf = tempfile.TemporaryFile()
        p = subprocess.Popen(["git", "--git-dir", self.mirror, *GIT_CFG, *args], env=env,
                             stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=errf)
        received, broken, ok = 0, False, False
        try:
            while True:
                n = int.from_bytes(self.read_exact(4), "big")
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
            ok = True
        finally:
            if not ok:
                p.kill()
            try:
                p.stdin.close()
            except BrokenPipeError:
                pass
            out = p.stdout.read()
            rc = p.wait()
            if not ok or rc != 0:
                shutil.rmtree(q, ignore_errors=True)
        if rc != 0:
            errf.seek(0)
            raise Reject("index-pack refused the pack: %s" % errf.read().decode(errors="replace").strip()[-500:])
        name = out.decode().strip().split("\t")[-1] if out.strip() else None
        return received, name, q

    def check_contained(self, q, name, revs):
        """Every object in the quarantined pack must be reachable from `revs`
        or already be in the mirror (e.g. bases appended by --fix-thin)."""
        with open(os.path.join(q, "pack", "pack-%s.idx" % name), "rb") as f:
            listing = subprocess.run(["git", "show-index"], stdin=f, stdout=subprocess.PIPE, check=True,
                                     env=self.env).stdout.decode()
        in_pack = {ln.split()[1] for ln in listing.splitlines()}
        reach = self.git("rev-list", "--objects", *revs, quarantine=q).stdout.decode()
        reachable = {ln.split()[0] for ln in reach.splitlines() if ln}
        extra = sorted(in_pack - reachable)
        if extra:
            out = self.git("cat-file", "--batch-check", input="".join(o + "\n" for o in extra).encode()).stdout.decode()
            stray = [ln.split()[0] for ln in out.splitlines() if ln.endswith(" missing")]
            if stray:
                raise Reject("pack contains %d object(s) not reachable from the target (e.g. %s)" % (len(stray), stray[0]))

    def migrate(self, q):
        dst = os.path.join(self.objects, "pack")
        os.makedirs(dst, exist_ok=True)
        files = sorted(os.listdir(os.path.join(q, "pack")), key=lambda f: f.endswith(".idx"))  # .idx last
        for f in files:
            target = os.path.join(dst, f)
            if not os.path.exists(target):
                self.new_files.append(target)
            os.rename(os.path.join(q, "pack", f), target)
        for d in os.listdir(q):  # loose objects, if any (index-pack writes none)
            if len(d) == 2 and os.path.isdir(os.path.join(q, d)):
                os.makedirs(os.path.join(self.objects, d), exist_ok=True)
                for f in os.listdir(os.path.join(q, d)):
                    target = os.path.join(self.objects, d, f)
                    if not os.path.exists(target):
                        self.new_files.append(target)
                    os.replace(os.path.join(q, d, f), target)
        shutil.rmtree(q, ignore_errors=True)

    def verify_target(self, commit, base, revs, quarantine=None):
        if self.obj_type(commit, quarantine) != "commit":
            raise Reject("commit %s missing after receive" % commit)
        if commit != base:
            body = self.git("cat-file", "commit", commit, quarantine=quarantine).stdout.decode(errors="replace")
            header = body.split("\n\n", 1)[0].splitlines()
            parents = [ln.split()[1] for ln in header if ln.startswith("parent ")]
            if parents != [base]:
                raise Reject("commit parent %r is not the claimed base %s" % (parents, base))
        # connectivity: rev-list errors on any missing object
        self.git("rev-list", "--objects", "--quiet", *revs, quarantine=quarantine)

    def verify_checkout(self, run_dir, commit):
        """The checkout must match the commit exactly: clean status AND the same set of
        byte-exact relative paths with the same kind, exec bit and symlink target."""
        st = subprocess.run(["git", "-C", run_dir, *GIT_CFG, "status", "--porcelain", "-z", "--untracked-files=all"],
                            env=self.env, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        if st.returncode != 0 or st.stdout:
            return "status not clean: %r" % st.stdout[:200]
        want, links = {}, {}
        for rec in self.git("ls-tree", "-r", "-z", commit).stdout.split(b"\0"):
            if not rec:
                continue
            meta, path = rec.split(b"\t", 1)
            mode, _typ, oid = meta.split(b" ")
            kind = {b"100644": ("file", False), b"100755": ("file", True), b"120000": ("link", None),
                    b"160000": ("dir", None)}.get(mode)
            if kind is None:
                return "unexpected mode %r for %r" % (mode, path)
            want[path] = kind
            if mode == b"120000":
                links[path] = oid.decode()
        targets = {}
        if links:
            out = self.git("cat-file", "--batch", input="".join(o + "\n" for o in links.values()).encode()).stdout
            off = 0
            for path, oid in links.items():
                hdr_end = out.index(b"\n", off)
                size = int(out[off:hdr_end].split()[2])
                targets[path] = out[hdr_end + 1:hdr_end + 1 + size]
                off = hdr_end + 1 + size + 1
        got = {}
        root = os.fsencode(run_dir)
        for dirpath, dirnames, files in os.walk(root):
            rel = os.path.relpath(dirpath, root)
            if dirpath == root:
                files = [f for f in files if f != b".git"]
                dirnames[:] = [d for d in dirnames if d != b".git"]
            for name in files + list(dirnames):
                full = os.path.join(dirpath, name)
                r = name if rel == b"." else rel + b"/" + name
                lst = os.lstat(full)
                if stat_islnk(lst):
                    got[r] = ("link", None)
                    if r in targets and os.readlink(full) != targets[r]:
                        return "symlink target differs for %r" % r
                elif stat_isreg(lst):
                    got[r] = ("file", bool(lst.st_mode & 0o100))
                elif r in want and want[r][0] == "dir":
                    got[r] = ("dir", None)  # gitlink placeholder directory
            dirnames[:] = [d for d in dirnames if not os.path.islink(os.path.join(dirpath, d))]
        if got != want:
            diff = sorted(set(got) ^ set(want))[:3] or sorted(k for k in want if got.get(k) != want[k])[:3]
            return "materialised paths differ from the commit, e.g. %r" % diff
        return None

    # -- ops --------------------------------------------------------------
    def validate_common(self, hs):
        if field(hs, "v", int) != 1:
            raise Reject("unsupported protocol version")
        fmt = field(hs, "object_format", str)
        if fmt == "sha256":
            raise Reject("object_format sha256 is not supported by this spike (sha1 only)")
        if fmt not in OID_RE:
            raise Reject("bad object_format")
        base = field(hs, "base", str, OID_RE[fmt])
        return fmt, base

    def op_seed(self, hs):
        fmt, base = self.validate_common(hs)
        self.ensure_mirror(fmt)
        have_base = self.pinned(base)
        self.send({"ok": True, "have_base": have_base, "have_commit": have_base, "expect_pack": not have_base})
        timings, received, pack = {}, 0, None
        if not have_base:
            t = now()
            received, pack, q = self.receive_pack(fix_thin=False)
            timings["index_pack_ms"] = ms(t)
            t = now()
            try:
                if self.obj_type(base, q) != "commit":
                    raise Reject("seed pack did not contain base commit")
                self.git("rev-list", "--objects", "--quiet", base, quarantine=q)  # full connectivity
                self.check_contained(q, pack, [base])
                self.migrate(q)
            finally:
                shutil.rmtree(q, ignore_errors=True)
            timings["verify_ms"] = ms(t)
            t = now()
            self.git("update-ref", "refs/stackfs/bases/" + base, base)
            timings["update_ref_ms"] = ms(t)
        self.send({"ok": True, "op": "seed", "base": base, "pack": pack, "pack_bytes": received,
                   "timings": timings})

    def op_sync(self, hs):
        fmt, base = self.validate_common(hs)
        commit = field(hs, "commit", str, OID_RE[fmt])
        run_id = field(hs, "run_id", str, RUN_ID_RE)
        need_pack = field(hs, "need_pack", bool)
        allow_full = field(hs, "allow_full_pack", bool, default=False, required=False)
        if ".." in run_id or run_id.endswith(".") or run_id.endswith(".lock") or subprocess.run(
                ["git", "check-ref-format", "refs/stackfs/runs/" + run_id], env=self.env,
                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL).returncode != 0:
            raise Reject("bad value for run_id (not a valid ref component)")
        if not need_pack and commit != base:
            raise Reject("need_pack=false requires commit == base")
        self.ensure_mirror(fmt)
        run_dir = os.path.join(self.runs, run_id)
        run_ref = "refs/stackfs/runs/" + run_id
        if os.path.lexists(run_dir) or self.git("rev-parse", "-q", "--verify", run_ref, check=False).returncode == 0:
            raise Reject("run_id already exists")
        have_base = self.pinned(base)
        # Every object in the mirror arrived through a validated pack, so an
        # existing commit is fully connected.
        have_commit = self.obj_type(commit) == "commit"
        expect_pack = not have_commit
        if expect_pack and not have_base and not allow_full:
            raise Reject("worker does not have base %s; run seed-base first (or pass --allow-full-pack)" % base)
        self.send({"ok": True, "have_base": have_base, "have_commit": have_commit, "expect_pack": expect_pack})
        timings, received, pack = {}, 0, None
        t_all = now()
        revs = [commit] + (["^" + base] if have_base and commit != base else [])
        if expect_pack:
            t = now()
            received, pack, q = self.receive_pack(fix_thin=have_base)
            timings["index_pack_ms"] = ms(t)
            t = now()
            try:
                self.verify_target(commit, base, revs, quarantine=q)
                self.check_contained(q, pack, revs)
                self.migrate(q)
            finally:
                shutil.rmtree(q, ignore_errors=True)
        else:
            t = now()
            self.verify_target(commit, base, revs)
        timings["verify_ms"] = ms(t)
        # From here on, any failure removes everything this connection added:
        # the run worktree, the run ref and the migrated pack files.
        t = now()
        problem = None
        try:
            self.git("update-ref", run_ref, commit)
            timings["update_ref_ms"] = ms(t)
            t = now()
            self.git("worktree", "add", "-q", "--detach", run_dir, commit)
            problem = self.verify_checkout(run_dir, commit)
            if problem:
                problem = ("materialised checkout does not match commit %s (%s); a case-insensitive or "
                           "otherwise lossy worker filesystem?" % (commit, problem))
            elif not have_base:
                self.git("update-ref", "refs/stackfs/bases/" + base, base)  # connectivity of commit covers base
        except Reject as e:
            problem = str(e)
        timings["worktree_ms"] = ms(t)
        if problem:
            self.git("worktree", "remove", "--force", run_dir, check=False)
            shutil.rmtree(run_dir, ignore_errors=True)
            self.git("worktree", "prune", check=False)
            self.git("update-ref", "-d", run_ref, check=False)
            for f in sorted(self.new_files, key=lambda f: not f.endswith(".idx")):  # .idx first
                try:
                    os.unlink(f)
                except FileNotFoundError:
                    pass
            raise Reject(problem)
        timings["worker_total_ms"] = ms(t_all)
        self.send({"ok": True, "op": "sync", "run_id": run_id, "commit": commit, "run_dir": run_dir,
                   "pack": pack, "pack_bytes": received, "used_full_pack": expect_pack and not have_base,
                   "timings": timings})

    def serve(self):
        hs = self.read_line()
        op = field(hs, "op", str)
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
    w = Worker(a.root)  # the root is created only once a handshake has been validated
    try:
        w.serve()
    except Exception as e:  # never a traceback on the wire or stderr
        msg = str(e) if isinstance(e, Reject) else "internal error: %s" % type(e).__name__
        try:
            w.send({"ok": False, "error": msg})
        except (BrokenPipeError, OSError):
            pass
        sys.stderr.write("worker: %s\n" % msg)
        sys.exit(1)


if __name__ == "__main__":
    main()
