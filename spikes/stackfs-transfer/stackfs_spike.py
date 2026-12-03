#!/usr/bin/env python3
"""StackFS transfer spike: capture a live worktree and ship it to a worker.

Subcommands:
  capture --dry-run   report what a sync would send; opens no transport
  seed-base           one-time full pack of HEAD into the worker's mirror
  sync                capture + thin pack + materialise a detached worktree

Zero-mutation design (see README.md for the evidence behind each point):
  * every git call uses GIT_OPTIONAL_LOCKS=0 and a fixed set of -c overrides;
  * the real index is never read by git: its bytes are parsed in Python
    (split-index detection) and copied to a private temp index;
  * git never *writes* an object that might already exist.  Blob ids are
    computed without writing, existence is checked read-only, and only
    missing objects are written -- into a private GIT_OBJECT_DIRECTORY.
    Trees are built and written in Python.  (``git add``/``write-tree``
    against an alternate object store "freshen" (utime) the real pack or
    loose object when an object already exists there -- verified, so they
    are not used.)
"""
import argparse
import errno
import hashlib
import json
import os
import re
import shlex
import shutil
import stat
import struct
import subprocess
import sys
import tempfile
import time
import unicodedata
import uuid
import zlib
from fnmatch import fnmatchcase

HERE = os.path.dirname(os.path.abspath(__file__))

GIT_CFG = ["-c", "core.hooksPath=/dev/null", "-c", "core.fsmonitor=false", "-c", "core.untrackedCache=false", "-c", "gc.auto=0",
           "-c", "maintenance.auto=false", "-c", "core.autocrlf=false", "-c", "core.splitIndex=false"]

# Environment passed to every source-side git process: an allow-list, never
# the caller's GIT_* variables (GIT_TRACE*, GIT_DIR, GIT_INDEX_FILE, ... can
# make git write into the source repo or read another one).  GIT_CONFIG_GLOBAL /
# GIT_CONFIG_SYSTEM / GIT_CONFIG_NOSYSTEM are honoured on purpose: they only
# select which config files git reads (core.excludesFile, core.attributesFile
# must match what the user's own git sees); config keys that could write
# (fsmonitor, untrackedCache, trace2 targets, gc/maintenance) are neutralised.
ENV_ALLOW = ("PATH", "HOME", "USER", "LOGNAME", "SHELL", "TMPDIR", "TZ", "LANG", "XDG_CONFIG_HOME",
             "GIT_CONFIG_GLOBAL", "GIT_CONFIG_SYSTEM", "GIT_CONFIG_NOSYSTEM")
ENV_FORCED = {
    "GIT_OPTIONAL_LOCKS": "0", "GIT_LITERAL_PATHSPECS": "1", "GIT_TERMINAL_PROMPT": "0",
    "GIT_NO_LAZY_FETCH": "1",        # never fetch missing objects into the source repo
    "GIT_NO_REPLACE_OBJECTS": "1",   # capture real objects, not replace refs
    # trace2 targets can be set in system/global config, which `-c` cannot
    # override (trace2 reads "very early" config); the env vars take precedence.
    "GIT_TRACE2": "0", "GIT_TRACE2_EVENT": "0", "GIT_TRACE2_PERF": "0",
}

SYNTH_IDENT = {"GIT_AUTHOR_NAME": "stackfs", "GIT_AUTHOR_EMAIL": "stackfs@invalid",
               "GIT_AUTHOR_DATE": "1700000000 +0000", "GIT_COMMITTER_NAME": "stackfs",
               "GIT_COMMITTER_EMAIL": "stackfs@invalid", "GIT_COMMITTER_DATE": "1700000000 +0000"}

# Deny rules are matched case-insensitively against every NFC-normalised path
# component.  `.stack` covers both a `.stack` file and anything under `.stack/`.
DENY_RULES = (".env", ".env.*", "*.pem", "*.key", "*.p12", "*.pfx", "id_rsa*", "id_ed25519*",
              "id_ecdsa*", "id_dsa*", ".stack")

RUN_ID_RE = re.compile(r"[A-Za-z0-9][A-Za-z0-9._-]{0,63}")
READ_HOOK = None  # test injection point: called as READ_HOOK(stage, relpath)
EMPTY_BLOB = {"sha1": "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391",
              "sha256": "473a0f4c3be8a93681a267e3b1e9a7dcda1185436fe141f7749120a303721813"}
EXIT_CAPTURE, EXIT_TRANSFER = 2, 3


class StackfsError(Exception):
    def __init__(self, msg, code=EXIT_CAPTURE):
        super().__init__(msg)
        self.code = code


def now():
    return time.monotonic()


def ms(t0):
    return round((now() - t0) * 1000, 3)


# ---------------------------------------------------------------------------
# path rules
# ---------------------------------------------------------------------------

def deny_rule(path):
    """Return the deny rule matching `path` (repo-relative, '/'-separated) or None."""
    comps = unicodedata.normalize("NFC", unicodedata.normalize("NFC", path).lower()).split("/")
    for i, comp in enumerate(comps):
        for rule in DENY_RULES:
            # fail closed: `.env\n` or ` .env ` count as `.env`
            if fnmatchcase(comp, rule) or fnmatchcase(comp.strip(), rule):
                return rule + "/" if i < len(comps) - 1 else rule
    return None


def glob_to_regex(pat):
    """Glob over full repo-relative paths: `**` crosses '/', `*`/`?` do not."""
    out, i = [], 0
    while i < len(pat):
        if pat.startswith("**/", i):
            out.append("(?:.*/)?")
            i += 3
        elif pat.startswith("**", i):
            out.append(".*")
            i += 2
        elif pat[i] == "*":
            out.append("[^/]*")
            i += 1
        elif pat[i] == "?":
            out.append("[^/]")
            i += 1
        elif pat[i] == "[":
            j = i + 1
            if j < len(pat) and pat[j] in "!^":
                j += 1
            if j < len(pat) and pat[j] == "]":
                j += 1
            j = pat.find("]", j)
            if j < 0:
                out.append(re.escape("["))
                i += 1
            else:
                body = pat[i + 1:j]
                neg = body[:1] in ("!", "^")
                if neg:
                    body = body[1:]
                body = body.replace("\\", "\\\\")
                out.append("[" + ("^/" if neg else "") + body + "]")
                i = j + 1
        else:
            out.append(re.escape(pat[i]))
            i += 1
    return re.compile("".join(out), re.S)  # always used with fullmatch()


class Includes:
    def __init__(self, patterns):
        self.patterns = list(patterns or [])
        self.res = [glob_to_regex(p) for p in self.patterns]

    def match(self, path):
        return any(r.fullmatch(path) for r in self.res)


# ---------------------------------------------------------------------------
# git plumbing
# ---------------------------------------------------------------------------

def base_env():
    env = {k: v for k, v in os.environ.items() if k in ENV_ALLOW or k.startswith("LC_")}
    env.update(ENV_FORCED)
    return env


def transport_env():
    """Env for the transport/worker command: the caller's env minus every GIT_* variable."""
    return {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}


def git(args, env, cwd=None, input=None, check=True):
    p = subprocess.run(["git", *GIT_CFG, *args], env=env, cwd=cwd, input=input,
                       stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    if check and p.returncode != 0:
        raise StackfsError("git %s failed: %s" % (" ".join(args[:3]), p.stderr.decode(errors="replace").strip()))
    return p.stdout


def z_split(b):
    return [x for x in b.split(b"\0") if x]


def fs(b):
    return os.fsdecode(b)


def fsb(s):
    return os.fsencode(s)


def index_extensions(data, hashsz):
    """Parse a git index file's bytes (v2/v3/v4) and return its extension signatures."""
    if data[:4] != b"DIRC":
        raise StackfsError("index has unknown signature; refusing to continue")
    ver, n = struct.unpack(">II", data[4:12])
    if ver not in (2, 3, 4):
        raise StackfsError("unsupported index version %d" % ver)
    off = 12
    for _ in range(n):
        start = off
        flags = struct.unpack(">H", data[off + 40 + hashsz:off + 42 + hashsz])[0]
        hdr = 40 + hashsz + 2 + (2 if (flags & 0x4000 and ver >= 3) else 0)
        off += hdr
        if ver == 4:
            while data[off] & 0x80:
                off += 1
            off += 1
            off = data.index(b"\0", off) + 1
        else:
            end = data.index(b"\0", off)
            off = start + ((hdr + (end - off) + 8) & ~7)
    exts, limit = [], len(data) - hashsz
    while off + 8 <= limit:
        sig = data[off:off + 4]
        size = struct.unpack(">I", data[off + 4:off + 8])[0]
        exts.append(sig.decode("latin1"))
        off += 8 + size
    if off != limit:
        raise StackfsError("could not parse index extensions; refusing to continue")
    return exts


def write_loose(objdir, kind, data, algo):
    full = b"%s %d\0" % (kind, len(data)) + data
    oid = hashlib.new(algo, full).hexdigest()
    d = os.path.join(objdir, oid[:2])
    path = os.path.join(d, oid[2:])
    if not os.path.exists(path):
        os.makedirs(d, exist_ok=True)
        tmp = path + ".tmp"
        with open(tmp, "wb") as f:
            f.write(zlib.compress(full, 1))
        os.replace(tmp, path)
    return oid


def object_hash(kind, data, algo):
    return hashlib.new(algo, b"%s %d\0" % (kind, len(data)) + data).hexdigest()


def synthetic_commit(tree, parent, algo):
    """Deterministic synthetic commit, byte-identical to
    `commit-tree --no-gpg-sign -p <parent> -m 'stackfs capture' <tree>` with SYNTH_IDENT."""
    ident = lambda who: "%s %s <%s> %s" % (who, SYNTH_IDENT["GIT_AUTHOR_NAME"],  # noqa: E731
                                           SYNTH_IDENT["GIT_AUTHOR_EMAIL"], SYNTH_IDENT["GIT_AUTHOR_DATE"])
    data = ("tree %s\nparent %s\n%s\n%s\n\nstackfs capture\n"
            % (tree, parent, ident("author"), ident("committer"))).encode()
    return object_hash(b"commit", data, algo), data


class Beneath:
    """Resolve a repo-relative path one component at a time from an open
    worktree directory fd, refusing any symlinked intermediate component."""

    def __init__(self, top, rel, hook=False):
        self.rel = rel
        if hook and READ_HOOK:
            READ_HOOK("before_open", rel)
        parts = rel.split("/")
        self.leaf = parts[-1]
        fd = os.open(top, os.O_RDONLY | os.O_DIRECTORY)
        try:
            for comp in parts[:-1]:
                try:
                    nfd = os.open(comp, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=fd)
                except OSError as e:
                    if e.errno in (errno.ELOOP, errno.ENOTDIR):
                        raise StackfsError("path component is a symlink or not a directory (changed during "
                                           "capture?): %s" % rel)
                    raise
                os.close(fd)
                fd = nfd
        except BaseException:
            os.close(fd)
            raise
        self.dfd = fd

    def close(self):
        os.close(self.dfd)

    def lstat(self):
        return os.stat(self.leaf, dir_fd=self.dfd, follow_symlinks=False)

    def readlink(self):
        return os.fsencode(os.readlink(self.leaf, dir_fd=self.dfd))

    def read(self):
        fd = os.open(self.leaf, os.O_RDONLY | os.O_NOFOLLOW, dir_fd=self.dfd)
        try:
            key = lambda st: (st.st_dev, st.st_ino, st.st_size, st.st_mtime_ns)  # noqa: E731
            before = os.fstat(fd)
            if not stat.S_ISREG(before.st_mode):
                raise StackfsError("not a regular file any more: %s" % self.rel)
            chunks = []
            while True:
                b = os.read(fd, 1 << 20)
                if not b:
                    break
                chunks.append(b)
            data = b"".join(chunks)
            if READ_HOOK:
                READ_HOOK("after_read", self.rel)
            if key(os.fstat(fd)) != key(before) or len(data) != before.st_size:
                raise StackfsError("file changed during capture: %s (capture needs a worktree that is not being "
                                   "modified)" % self.rel)
            return data
        finally:
            os.close(fd)


def beneath(top, rel, op, hook=False):
    b = Beneath(top, rel, hook)
    try:
        return op(b)
    finally:
        b.close()


CONV_ATTRS = ("filter", "text", "eol", "ident", "working-tree-encoding")


def needs_git_conversion(a):
    """True when a `text`/`eol` attribute asks for eol normalisation (hashed by git itself,
    tested to match `git hash-object`).  core.autocrlf, ident and working-tree-encoding are refused."""
    return a.get("text") not in ("unspecified", "unset") or a.get("eol") != "unspecified"


def refused_conversion(a):
    if a.get("filter") not in ("unspecified", "unset"):
        return "filter"
    if a.get("ident") not in ("unspecified", "unset"):
        return "ident"
    if a.get("working-tree-encoding") not in ("unspecified", "unset"):
        return "working-tree-encoding"
    return None


def collisions(paths):
    """Paths (and their directory prefixes) that collide case-insensitively or under NFC."""
    seen, bad = {}, set()
    for p in paths:
        parts = p.split("/")
        for i in range(1, len(parts) + 1):
            pre = "/".join(parts[:i])
            key = unicodedata.normalize("NFC", unicodedata.normalize("NFC", pre).casefold())
            other = seen.setdefault(key, pre)
            if other != pre:
                bad.add(tuple(sorted((other, pre))))
    return sorted(bad)


def check_run_id(run_id):
    """Strict charset AND a valid ref component (`git check-ref-format`)."""
    if not isinstance(run_id, str) or not RUN_ID_RE.fullmatch(run_id) or ".." in run_id:
        return None
    if run_id.endswith(".") or run_id.endswith(".lock"):
        return None
    p = subprocess.run(["git", "check-ref-format", "refs/stackfs/runs/" + run_id], env=base_env(),
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    return run_id if p.returncode == 0 else None


validate_run_id = check_run_id


def missing_objects(g, oids):
    oids = sorted(set(oids))
    if not oids:
        return set()
    out = g(["cat-file", "--batch-check"], input="".join(o + "\n" for o in oids).encode()).decode()
    return {ln.split()[0] for ln in out.splitlines() if ln.endswith(" missing")}


def build_trees(entries, algo):
    """entries: [(mode_bytes, oid_hex, path_bytes)] at stage 0.  Returns (root_oid, {oid: data})."""
    root = {}
    for mode, oid, path in entries:
        parts = path.split(b"/")
        node = root
        for p in parts[:-1]:
            nxt = node.setdefault(p, {})
            if not isinstance(nxt, dict):
                raise StackfsError("index has both file and directory at %s" % fs(path))
            node = nxt
        if isinstance(node.get(parts[-1]), dict):
            raise StackfsError("index has both file and directory at %s" % fs(path))
        node[parts[-1]] = (mode, oid)
    objects = {}

    def emit(node):
        items = []
        for name, val in node.items():
            if isinstance(val, dict):
                items.append((name + b"/", b"40000", name, emit(val)))
            else:
                items.append((name, val[0], name, val[1]))
        items.sort(key=lambda t: t[0])
        data = b"".join(m + b" " + nm + b"\0" + bytes.fromhex(o) for _, m, nm, o in items)
        oid = object_hash(b"tree", data, algo)
        objects[oid] = data
        return oid

    return emit(root), objects


# ---------------------------------------------------------------------------
# capture
# ---------------------------------------------------------------------------

class Capture:
    def __init__(self):
        self.tmp = None
        self.warnings = []

    def cleanup(self):
        if self.tmp and os.path.isdir(self.tmp):
            shutil.rmtree(self.tmp, ignore_errors=True)
        self.tmp = None

    def report(self):
        return {
            "repo": self.top, "git_dir": self.git_dir, "base": self.base, "base_tree": self.base_tree,
            "tree": self.tree, "commit": self.commit, "need_pack": self.need_pack,
            "would_send": self.would_send, "excluded_by_deny": self.excluded_by_deny,
            "tracked_excluded_by_deny": self.tracked_excluded_by_deny,
            "included_untracked": self.included_untracked, "skipped_untracked": self.skipped_untracked,
            "warnings": self.warnings, "timings": self.timings,
        }


def _inside(child, parent):
    child, parent = os.path.realpath(child), os.path.realpath(parent)
    return child == parent or child.startswith(parent.rstrip(os.sep) + os.sep)


def resolve(repo):
    env = base_env()
    cwd = os.path.abspath(repo)
    if not os.path.isdir(cwd):
        raise StackfsError("not a directory: %s" % repo)

    def rp(*a):
        return git(["rev-parse", *a], env, cwd=cwd).decode().strip()

    info = {}
    info["top"] = rp("--show-toplevel")
    info["git_dir"] = rp("--absolute-git-dir")
    info["common_dir"] = rp("--path-format=absolute", "--git-common-dir")
    info["index"] = rp("--path-format=absolute", "--git-path", "index")
    info["objects"] = rp("--path-format=absolute", "--git-path", "objects")
    info["format"] = rp("--show-object-format")
    if info["format"] != "sha1":
        raise StackfsError("object format %s is not supported by this spike (sha1 only); refusing" % info["format"])
    # Partial clone: any object read could lazily fetch packs INTO the source repo.
    # Refuse before anything reads objects (GIT_NO_LAZY_FETCH=1 is the second guard).
    promisor = git(["config", "--get-regexp", r"^extensions\.partialclone$"], env, cwd=cwd,
                   check=False).decode().splitlines()
    # --type=bool: a valueless `promisor` key is boolean true
    promisor += [ln for ln in git(["config", "--type=bool", "--get-regexp", r"^remote\..*\.promisor$"], env,
                                  cwd=cwd, check=False).decode().splitlines() if ln.endswith(" true")]
    pack_dir = os.path.join(info["objects"], "pack")
    if os.path.isdir(pack_dir):
        promisor += [f for f in os.listdir(pack_dir) if f.endswith(".promisor")]
    if promisor:
        raise StackfsError("partial clone (promisor remote) detected (%s): refusing, because git would lazily "
                           "fetch missing objects into this repository" % ", ".join(promisor[:3]))
    head = git(["rev-parse", "-q", "--verify", "HEAD^{commit}"], env, cwd=cwd, check=False).decode().strip()
    if not head:
        raise StackfsError("HEAD is unborn (no commits yet): stackfs needs a base commit to diff against")
    info["base"] = head
    info["base_tree"] = rp(head + "^{tree}")
    info["tmp_parent"] = safe_tmp_parent(info)

    # Read the real index bytes ONCE, in Python.  No git process reads it.
    # Every command refuses a split index (seed-base too, for uniformity).
    info["index_bytes"] = info["index_stat"] = None
    if os.path.exists(info["index"]):
        st1 = os.stat(info["index"])
        with open(info["index"], "rb") as f:
            data = f.read()
        st2 = os.stat(info["index"])
        key = lambda s: (s.st_ino, s.st_size, s.st_mtime_ns)  # noqa: E731
        if key(st1) != key(st2) or len(data) != st1.st_size:
            raise StackfsError("index changed while it was being read; retry")
        if "link" in index_extensions(data, 20):
            raise StackfsError(
                "split index detected (index has a 'link' extension). Aborting: any git read of a split "
                "index refreshes the mtime of $GIT_DIR/sharedindex.* in the live repo, so stackfs cannot "
                "be zero-mutation. Run `git update-index --no-split-index` yourself if you want to use stackfs.")
        info["index_bytes"], info["index_stat"] = data, st1
    return info


def safe_tmp_parent(info):
    """Pick the temp parent WITHOUT creating or probing anything (tempfile.gettempdir()
    would write a probe file), and refuse one inside the worktree, git dir or common dir."""
    cand = next((os.environ[k] for k in ("TMPDIR", "TEMP", "TMP") if os.environ.get(k)), "/tmp")
    real = os.path.realpath(cand)
    for p in (info["top"], info["git_dir"], info["common_dir"]):
        if _inside(real, p):
            raise StackfsError("temp dir parent %s resolves inside the repository (%s); set TMPDIR to a "
                               "directory outside it" % (cand, p))
    if not os.path.isdir(real):
        raise StackfsError("temp dir parent %s is not a directory" % cand)
    return real


def capture(repo, includes=(), include_ignored=False):
    t_all = now()
    cap = Capture()
    cap.timings = {}
    info = resolve(repo)
    cap.top, cap.git_dir, cap.common_dir = info["top"], info["git_dir"], info["common_dir"]
    cap.base, cap.base_tree, cap.format = info["base"], info["base_tree"], info["format"]
    algo = cap.format
    hashsz = 20 if algo == "sha1" else 32
    inc = Includes(includes)

    index_bytes, index_stat = info["index_bytes"], info["index_stat"]

    alts = [info["objects"]]
    alt_file = os.path.join(info["objects"], "info", "alternates")
    if os.path.exists(alt_file):
        with open(alt_file) as f:
            for ln in f:
                ln = ln.strip()
                if ln and not ln.startswith("#"):
                    alts.append(os.path.normpath(os.path.join(info["objects"], ln)))
    for a in alts:
        if ":" in a:
            raise StackfsError("object directory path contains ':' (unsupported in spike): %s" % a)

    cap.tmp = tempfile.mkdtemp(prefix="stackfs-capture-", dir=info["tmp_parent"])
    try:
        objdir = os.path.join(cap.tmp, "objects")
        os.makedirs(os.path.join(objdir, "pack"))
        tmp_index = os.path.join(cap.tmp, "index")
        env = base_env()
        env.update(GIT_DIR=cap.git_dir, GIT_WORK_TREE=cap.top, GIT_INDEX_FILE=tmp_index,
                   GIT_OBJECT_DIRECTORY=objdir, GIT_ALTERNATE_OBJECT_DIRECTORIES=":".join(alts))
        cap.env, cap.objdir = env, objdir

        def g(args, input=None, check=True):
            return git(args, env, cwd=cap.top, input=input, check=check)

        t = now()
        if index_bytes is not None:
            with open(tmp_index, "wb") as f:
                f.write(index_bytes)
            # Keep the real index's mtime so git's racy-clean detection behaves
            # exactly as it would against the real index.
            os.utime(tmp_index, ns=(index_stat.st_atime_ns, index_stat.st_mtime_ns))
        else:
            g(["read-tree", cap.base])

        # -- preflight (all reads go to the temp index copy) ---------------
        unmerged = z_split(g(["ls-files", "-u", "-z"]))
        if unmerged:
            paths = sorted({fs(x.split(b"\t", 1)[1]) for x in unmerged})
            raise StackfsError("unmerged entries (resolve the conflict first): %s" % ", ".join(paths))

        # assume-unchanged is a performance promise, not content: clear it on the
        # TEMP index so edits under it are captured.  skip-worktree keeps git's
        # semantics (the index version is committed).
        assume, skipwt = [], set()
        for rec in z_split(g(["ls-files", "-v", "-z"])):
            tag, path = rec[:1].decode(), fs(rec[2:])
            if tag.islower():
                assume.append(path)
            if tag in ("S", "s"):
                skipwt.add(path)
        if assume:
            g(["update-index", "--no-assume-unchanged", "-z", "--stdin"],
              input=b"".join(fsb(p) + b"\0" for p in assume if p not in skipwt))

        staged = {}  # path -> (mode, oid)
        for rec in z_split(g(["ls-files", "-s", "-z"])):
            meta, path = rec.split(b"\t", 1)
            mode, oid, _stage = meta.split(b" ")
            staged[fs(path)] = (mode, oid.decode())
        for p, (mode, oid) in staged.items():
            if mode == b"160000":
                cap.warnings.append("gitlink %s: only the recorded commit %s is captured, not the "
                                    "submodule's contents or local changes" % (p, oid))

        others_args = ["ls-files", "--others", "-z"] + ([] if include_ignored else ["--exclude-standard"])
        untracked = [fs(x) for x in z_split(g(others_args))]
        base_paths = set(fs(x) for x in z_split(g(["ls-tree", "-r", "-z", "--name-only", cap.base])))

        # -- deny pass 1: strip denied tracked paths BEFORE hashing anything --
        cap.tracked_excluded_by_deny, cap.excluded_by_deny = [], []
        denied_tracked = []
        for p in sorted(staged):
            rule = deny_rule(p)
            if rule:
                denied_tracked.append(p)
                cap.tracked_excluded_by_deny.append({"path": p, "rule": rule, "in_base": p in base_paths})
        if denied_tracked:
            g(["update-index", "--force-remove", "-z", "--stdin"],
              input=b"".join(fsb(p) + b"\0" for p in denied_tracked))
            for p in denied_tracked:
                del staged[p]
            cap.warnings.append(
                "WARNING: %d TRACKED path(s) match the deny list and were stripped from the captured tree "
                "(the worker will see them as deleted): %s" % (len(denied_tracked), ", ".join(denied_tracked)))
        for p in sorted(set(base_paths) - set(staged) - set(denied_tracked)):
            rule = deny_rule(p)
            if rule:  # committed in base, already deleted/unstaged locally
                cap.tracked_excluded_by_deny.append({"path": p, "rule": rule, "in_base": True})

        # -- partition untracked ---------------------------------------------
        included, cap.skipped_untracked = [], []
        for p in sorted(untracked):
            rule = deny_rule(p)
            if rule:
                cap.excluded_by_deny.append({"path": p, "rule": rule, "opted_in": inc.match(p)})
            elif p.endswith("/"):
                cap.skipped_untracked.append(p)  # nested repository; never captured
            elif inc.match(p):
                included.append(p)
            else:
                cap.skipped_untracked.append(p)
        cap.included_untracked = included

        # -- tracked changes vs the temp index ---------------------------------
        changed = z_split(g(["diff-files", "-z", "--name-status", "--no-renames",
                             "--ignore-submodules=all"]))
        removals, candidates = [], []  # candidates: (path, is_untracked)
        for st, path in zip(changed[0::2], changed[1::2]):
            p = fs(path)
            if p not in staged:
                continue
            if staged[p][0] == b"160000":
                continue
            if st == b"D":
                removals.append(p)
            else:
                candidates.append(p)
        candidates += included

        if candidates:
            v = subprocess.run(["git", "config", "--get", "core.autocrlf"], env=env, cwd=cap.top,
                               stdout=subprocess.PIPE, stderr=subprocess.DEVNULL).stdout.decode().strip().lower()
            if v in ("true", "input", "yes", "on", "1"):
                raise StackfsError("core.autocrlf=%s is in effect: stackfs does not emulate it and refuses "
                                   "rather than capture content that differs from `git add`" % v)

        # classify on disk (the path string checked against the deny list is the
        # exact string used to open the file; no path is ever given to git on a
        # line-oriented stdin, so git's C-quoting can never redirect a read)
        regular, links, file_modes = [], {}, {}
        filemode = g(["config", "--type=bool", "--default=true", "core.fileMode"]).strip() == b"true"

        def mode_for(p, st):
            if filemode:
                return b"100755" if st.st_mode & 0o100 else b"100644"
            return staged[p][0] if p in staged and staged[p][0] in (b"100644", b"100755") else b"100644"

        def lstat_rel(p):
            try:
                return beneath(cap.top, p, lambda b: b.lstat())
            except FileNotFoundError:
                return None

        for p in candidates:
            st = lstat_rel(p)
            if st is None:
                if p in staged:
                    removals.append(p)
                continue
            if stat.S_ISLNK(st.st_mode):
                links[p] = beneath(cap.top, p, lambda b: b.readlink())
                file_modes[p] = b"120000"
            elif stat.S_ISREG(st.st_mode):
                regular.append(p)
                file_modes[p] = mode_for(p, st)
            else:
                if p in staged:
                    removals.append(p)  # e.g. replaced by a directory
        # skip-worktree entries that are present on disk: compared only, to warn
        sw_present, sw_links, drift = [], {}, []
        for p in sorted(skipwt):
            if p not in staged or staged[p][0] == b"160000":
                continue
            st = lstat_rel(p)
            if st is None:
                continue
            if stat.S_ISLNK(st.st_mode):
                sw_links[p] = beneath(cap.top, p, lambda b: b.readlink())
            elif stat.S_ISREG(st.st_mode):
                sw_present.append(p)
                file_modes.setdefault(p, mode_for(p, st))
            else:
                drift.append(p)
        for p, target in sw_links.items():
            if (b"120000", object_hash(b"blob", target, algo)) != staged[p]:
                drift.append(p)

        attrs = {}
        to_check = regular + [p for p in sw_present if p not in regular]
        if to_check:
            out = z_split(g(["check-attr", "-z", "--stdin", *CONV_ATTRS],
                            input=b"".join(fsb(p) + b"\0" for p in to_check)))
            for i in range(0, len(out), 3):
                attrs.setdefault(fs(out[i]), {})[out[i + 1].decode()] = out[i + 2].decode()
        # clean filters may write into .git/ (e.g. git-lfs); ident and working-tree-encoding are not
        # emulated -> refuse, read-only check
        refused = ["%s (%s)" % (p, refused_conversion(attrs[p])) for p in regular if refused_conversion(attrs[p])]
        if refused:
            if any(r.endswith("(filter)") for r in refused):
                raise StackfsError("path(s) with a clean filter (e.g. git-lfs) are dirty or opted in; clean "
                                   "filters may write into .git, aborting: %s" % ", ".join(refused))
            raise StackfsError("content conversion is not supported by this spike, refusing: %s" % ", ".join(refused))
        cap.timings["preflight_ms"] = ms(t)

        # -- hash without writing, write only missing objects ----------------
        # Blob ids are computed in Python from the bytes read here.  Files whose
        # attributes ask for eol normalisation (text/eol; ident, encoding refused) are
        # hashed by `git hash-object --path=<p> --stdin` with those same bytes
        # on stdin (the path is an argv value, used only for attribute lookup).
        t = now()
        oids, data, conv = {}, {}, set()

        def hash_regular(p):
            content = beneath(cap.top, p, lambda b: b.read(), hook=True)
            if needs_git_conversion(attrs[p]):
                conv.add(p)
                return g(["hash-object", "--path=" + p, "--stdin"], input=content).decode().strip(), content
            return object_hash(b"blob", content, algo), content

        for p in regular:
            oids[p], data[p] = hash_regular(p)
        for p, target in links.items():
            oids[p], data[p] = object_hash(b"blob", target, algo), target
        updates = [p for p in candidates if p in oids and not (p in staged and staged[p] == (file_modes[p], oids[p]))]
        missing = missing_objects(g, [oids[p] for p in updates])
        for p in updates:
            if oids[p] == EMPTY_BLOB[algo]:
                write_loose(objdir, b"blob", b"", algo)  # 'virtual' in git; never ask git to write it
            elif oids[p] in missing:
                if p in conv:
                    o = g(["hash-object", "-w", "--path=" + p, "--stdin"], input=data[p]).decode().strip()
                    if o != oids[p]:
                        raise StackfsError("conversion was not deterministic for %s" % p)
                else:
                    write_loose(objdir, b"blob", data[p], algo)
                missing.discard(oids[p])
        data.clear()
        for p in sw_present:
            if refused_conversion(attrs[p]):
                continue  # never run a clean filter just to warn
            o = hash_regular(p)[0] if p not in oids else oids[p]
            if (file_modes[p], o) != staged[p]:
                drift.append(p)
        if drift:
            cap.warnings.append("WARNING: skip-worktree path(s) differ on disk; the INDEX version is captured "
                                "(as git would commit it), not the working-tree file: %s" % ", ".join(drift))
        au_changed = [p for p in assume if p in updates or p in removals]
        if au_changed:
            cap.warnings.append("WARNING: assume-unchanged was ignored for %d path(s); their working-tree content "
                                "is captured (git status would hide these edits): %s"
                                % (len(au_changed), ", ".join(au_changed)))
        cap.timings["hash_ms"] = ms(t)

        # -- fold into the temp index ------------------------------------------
        t = now()
        if removals:
            g(["update-index", "--force-remove", "-z", "--stdin"],
              input=b"".join(fsb(p) + b"\0" for p in sorted(set(removals))))
        if updates:
            g(["update-index", "--add", "-z", "--index-info"],
              input=b"".join(file_modes[p] + b" " + oids[p].encode() + b"\t" + fsb(p) + b"\0" for p in updates))
        # -- deny pass 2 (final, defensive) --------------------------------------
        final = []
        for rec in z_split(g(["ls-files", "-s", "-z"])):
            meta, path = rec.split(b"\t", 1)
            mode, oid, stage = meta.split(b" ")
            final.append((mode, oid.decode(), path, stage))
        # Invariant (cannot trigger by construction: denied paths are stripped before
        # hashing and never added): abort, never silently fix up, if one is present.
        late = [fs(e[2]) for e in final if deny_rule(fs(e[2]))]
        if late:
            raise StackfsError("internal invariant violated: path(s) matching the deny list reached the captured tree: %s"
                               % ", ".join(late))
        # R4: refuse trees a case-insensitive / normalising filesystem cannot materialise
        bad = collisions([fs(e[2]) for e in final])
        if bad:
            raise StackfsError("paths collide case-insensitively or under Unicode NFC normalisation (a worker "
                               "filesystem may not materialise both), refusing: %s"
                               % ", ".join(" vs ".join(map(repr, b)) for b in bad[:5]))
        if any(e[3] != b"0" for e in final):
            raise StackfsError("temp index has unmerged entries after folding")

        # -- trees in Python; write only trees absent from every object store ---
        cap.tree, trees = build_trees([(m, o, p) for m, o, p, _ in final], algo)
        tree_ids = sorted(trees)
        absent = missing_objects(g, tree_ids)
        for oid in tree_ids:
            if oid in absent or not trees[oid]:  # empty tree is 'virtual' in git; materialise it
                write_loose(objdir, b"tree", trees[oid], algo)
        cap.timings["tree_ms"] = ms(t)

        t = now()
        if cap.tree == cap.base_tree:
            cap.commit, cap.need_pack = cap.base, False
        else:
            # Built in Python and written only if absent: `commit-tree` would
            # freshen an identical commit that already exists in the source store.
            cap.commit, cdata = synthetic_commit(cap.tree, cap.base, algo)
            if missing_objects(g, [cap.commit]):
                write_loose(objdir, b"commit", cdata, algo)
            cap.need_pack = True
        out = z_split(g(["diff-tree", "-r", "--no-renames", "--name-status", "-z", cap.base_tree, cap.tree]))
        cap.would_send = [{"status": fs(s), "path": fs(p)} for s, p in zip(out[0::2], out[1::2])]
        cap.timings["commit_ms"] = ms(t)
        cap.timings["capture_ms"] = ms(t_all)
        return cap
    except BaseException:
        cap.cleanup()
        raise


# ---------------------------------------------------------------------------
# transport
# ---------------------------------------------------------------------------

class Conn:
    def __init__(self, args, meter_path):
        if args.worker_cmd:
            remote = shlex.split(args.worker_cmd)
        else:
            if not args.worker_root:
                raise StackfsError("need --worker-root (local stand-in) or --worker-cmd", EXIT_TRANSFER)
            remote = [sys.executable, os.path.join(HERE, "worker.py"), "--root", os.path.abspath(args.worker_root)]
        cmd = [sys.executable, os.path.join(HERE, "transport.py"), "--meter", meter_path]
        if getattr(args, "tap_dir", None):
            cmd += ["--tap-dir", args.tap_dir]
        cmd += ["--"] + remote
        self.meter_path = meter_path
        self.p = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, env=transport_env())

    def send(self, obj):
        self.p.stdin.write(json.dumps(obj, sort_keys=True).encode() + b"\n")
        self.p.stdin.flush()

    def recv(self):
        line = self.p.stdout.readline(1 << 16)
        if not line:
            raise StackfsError("worker closed the connection", EXIT_TRANSFER)
        return json.loads(line)

    def frame(self, data):
        self.p.stdin.write(struct.pack(">I", len(data)) + data)

    def close(self):
        try:
            self.p.stdin.close()
        except (BrokenPipeError, OSError):
            pass
        rest = self.p.stdout.read()
        self.p.wait()
        meter = None
        if os.path.exists(self.meter_path):
            with open(self.meter_path) as f:
                meter = json.load(f)
        return rest, meter


def stream_pack(conn, env, cwd, revs, flags, tmpdir):
    errf = tempfile.TemporaryFile(dir=tmpdir)
    pk = subprocess.Popen(["git", *GIT_CFG, "pack-objects", *flags, "--stdout", "-q"], env=env, cwd=cwd,
                          stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=errf)
    pk.stdin.write(revs.encode())
    pk.stdin.close()
    sent = 0
    fd = pk.stdout.fileno()
    try:
        while True:
            chunk = os.read(fd, 1 << 16)
            if not chunk:
                break
            conn.frame(chunk)
            sent += len(chunk)
        conn.frame(b"")
        conn.p.stdin.flush()
    except BrokenPipeError:
        pk.kill()
        pk.wait()
        return sent, False
    if pk.wait() != 0:
        errf.seek(0)
        raise StackfsError("pack-objects failed: %s" % errf.read().decode(errors="replace"), EXIT_TRANSFER)
    return sent, True


def check_exit(conn, metered):
    """A worker that acked but then exited non-zero is a failure (the ack may be a lie)."""
    rc = conn.p.returncode
    child = metered.get("exit") if metered else None
    if rc != 0 or child != 0:
        raise StackfsError("worker command did not exit cleanly (transport exit %s, worker exit %s)" % (rc, child),
                           EXIT_TRANSFER)


def new_run_id():
    return time.strftime("r%Y%m%d%H%M%S-") + uuid.uuid4().hex[:8]


def do_sync(args):
    t_all = now()
    run_id = args.run_id or new_run_id()
    if not check_run_id(run_id):
        raise StackfsError("bad --run-id %r (charset [A-Za-z0-9._-], max 64, and must be a valid ref component, "
                           "e.g. not ending in .lock)" % run_id)
    cap = capture(args.repo, args.include, args.include_ignored)
    try:
        meter = args.meter or os.path.join(cap.tmp, "meter.json")
        t = now()
        conn = Conn(args, meter)
        res = {"op": "sync", "run_id": run_id}
        try:
            conn.send({"op": "sync", "v": 1, "object_format": cap.format, "run_id": run_id, "base": cap.base,
                       "commit": cap.commit, "need_pack": cap.need_pack, "allow_full_pack": args.allow_full_pack})
            reply = conn.recv()
            res["handshake_ms"] = ms(t)
            if not reply.get("ok"):
                raise StackfsError("worker refused: %s" % reply.get("error"), EXIT_TRANSFER)
            pack_bytes, mode = 0, "none"
            t = now()
            if reply["expect_pack"]:
                if reply["have_base"]:
                    mode = args.pack_mode
                    flags = (["--thin"] if mode == "thin" else []) + ["--revs", "--delta-base-offset"]
                    revs = "%s\n^%s\n" % (cap.commit, cap.base)
                else:
                    mode = "full"
                    flags, revs = ["--revs", "--delta-base-offset"], "%s\n" % cap.commit
                pack_bytes, ok = stream_pack(conn, cap.env, cap.top, revs, flags, cap.tmp)
            res["pack_tx_ms"] = ms(t)
            t = now()
            ack = conn.recv()
            res["ack_wait_ms"] = ms(t)
        finally:
            _, metered = conn.close()
        if not ack.get("ok"):
            raise StackfsError("worker failed: %s" % ack.get("error"), EXIT_TRANSFER)
        check_exit(conn, metered)
        res.update(cap.report())
        res.update(pack_mode=mode, pack_bytes=pack_bytes, worker=ack, run_dir=ack["run_dir"])
        res["bytes"] = {k: metered.get(k) for k in ("tx", "rx", "stderr", "total")} if metered else None
        res["timings"]["total_ms"] = ms(t_all)
        return res
    finally:
        cap.cleanup()


def do_seed(args):
    t_all = now()
    info = resolve(args.repo)
    tmp = tempfile.mkdtemp(prefix="stackfs-seed-", dir=info["tmp_parent"])
    try:
        meter = args.meter or os.path.join(tmp, "meter.json")
        conn = Conn(args, meter)
        try:
            conn.send({"op": "seed", "v": 1, "object_format": info["format"], "base": info["base"]})
            reply = conn.recv()
            if not reply.get("ok"):
                raise StackfsError("worker refused: %s" % reply.get("error"), EXIT_TRANSFER)
            sent = 0
            if reply["expect_pack"]:
                sent, _ = stream_pack(conn, base_env(), info["top"], info["base"] + "\n",
                                      ["--revs", "--delta-base-offset"], tmp)
            ack = conn.recv()
        finally:
            _, metered = conn.close()
        if not ack.get("ok"):
            raise StackfsError("worker failed: %s" % ack.get("error"), EXIT_TRANSFER)
        check_exit(conn, metered)
        return {"op": "seed", "base": info["base"], "pack_bytes": sent, "worker": ack,
                "bytes": {k: metered.get(k) for k in ("tx", "rx", "stderr", "total")} if metered else None,
                "timings": {"total_ms": ms(t_all)}}
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


def do_dry_run(args):
    cap = capture(args.repo, args.include, args.include_ignored)
    try:
        res = cap.report()
        res.update(op="capture", dry_run=True, bytes_sent=0)
        return res
    finally:
        cap.cleanup()


def emit(res, as_json):
    if as_json:
        print(json.dumps(res, indent=2, sort_keys=True))
        return
    for w in res.get("warnings", []):
        print("!! " + w, file=sys.stderr)
    for k in ("op", "base", "tree", "commit", "run_dir", "pack_mode", "pack_bytes", "bytes_sent", "bytes"):
        if k in res:
            print("%-10s %s" % (k, res[k]))
    for key in ("would_send", "excluded_by_deny", "tracked_excluded_by_deny"):
        if res.get(key):
            print(key + ":")
            for e in res[key]:
                print("   ", json.dumps(e, sort_keys=True))
    if res.get("skipped_untracked"):
        print("skipped_untracked: %d path(s)" % len(res["skipped_untracked"]))


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    sub = ap.add_subparsers(dest="cmd", required=True)

    def common(sp, transfer):
        sp.add_argument("--repo", default=".")
        sp.add_argument("--json", action="store_true")
        if transfer:
            sp.add_argument("--worker-root", help="local stand-in worker directory")
            sp.add_argument("--worker-cmd", help="remote command, e.g. 'ssh host python3 worker.py --root DIR'")
            sp.add_argument("--meter", help="write exact wire byte counts here (JSON)")
            sp.add_argument("--tap-dir", help="record raw wire bytes (tx.bin/rx.bin) here")

    def capture_opts(sp):
        sp.add_argument("--include", action="append", default=[], metavar="GLOB",
                        help="opt in untracked paths matching GLOB (repeatable; ** crosses dirs)")
        sp.add_argument("--include-ignored", action="store_true",
                        help="let --include also match gitignored untracked files")

    c = sub.add_parser("capture")
    common(c, False)
    capture_opts(c)
    c.add_argument("--dry-run", action="store_true", required=True)
    s = sub.add_parser("seed-base")
    common(s, True)
    y = sub.add_parser("sync")
    common(y, True)
    capture_opts(y)
    y.add_argument("--run-id")
    y.add_argument("--allow-full-pack", action="store_true",
                   help="if the worker lacks the base, send a full (non-thin) pack instead of failing")
    y.add_argument("--pack-mode", choices=("thin", "nonthin"), default="thin")
    args = ap.parse_args(argv)
    try:
        if args.cmd == "capture":
            res = do_dry_run(args)
        elif args.cmd == "seed-base":
            res = do_seed(args)
        else:
            res = do_sync(args)
    except StackfsError as e:
        if getattr(args, "json", False):
            print(json.dumps({"ok": False, "error": str(e)}))
        print("stackfs: error: %s" % e, file=sys.stderr)
        return e.code
    res["ok"] = True
    emit(res, args.json)
    return 0


if __name__ == "__main__":
    sys.exit(main())
