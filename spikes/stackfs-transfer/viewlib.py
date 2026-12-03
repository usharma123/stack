"""Helpers shared by test_acceptance.py and bench.py.

`expected_view` computes the logical file set a sync should materialise
directly from the live repo (index + disk), independently of the capture
code path, so tree-fidelity checks are not circular (they share only the
deny/include matchers, which the canary test checks separately).
"""
import hashlib
import os
import stat
import subprocess

from stackfs_spike import Includes, deny_rule

RO_ENV_EXTRA = {"GIT_OPTIONAL_LOCKS": "0"}


def ro_env():
    env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
    env.update(RO_ENV_EXTRA)
    return env


def rgit(repo, *args, input=None):
    """Read-only git query against `repo` (GIT_OPTIONAL_LOCKS=0)."""
    return subprocess.run(["git", "-C", repo, "-c", "core.fsmonitor=false", *args], env=ro_env(),
                          input=input, check=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE).stdout


def sha256_file(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 16), b""):
            h.update(chunk)
    return h.hexdigest()


def entry(path):
    st = os.lstat(path)
    if stat.S_ISLNK(st.st_mode):
        return ("link", os.readlink(path))
    if stat.S_ISREG(st.st_mode):
        return ("file", bool(st.st_mode & 0o100), sha256_file(path))
    return None


def tree_view(root, skip=(".git",)):
    """{relpath: (kind, exec, sha256) | ("link", target)} for files under root; dirs omitted."""
    out = {}
    for dirpath, dirnames, filenames in os.walk(root):
        rel = os.path.relpath(dirpath, root)
        if rel == ".":
            dirnames[:] = [d for d in dirnames if d not in skip]
            filenames = [f for f in filenames if f not in skip]
        for name in filenames + [d for d in dirnames if os.path.islink(os.path.join(dirpath, d))]:
            p = os.path.join(dirpath, name)
            r = os.path.normpath(os.path.join(rel, name))
            e = entry(p)
            if e:
                out[r] = e
    return out


def z(b):
    return [os.fsdecode(x) for x in b.split(b"\0") if x]


def expected_view(repo, includes=(), include_ignored=False):
    """Expected materialised view of a live worktree (see module docstring)."""
    inc = Includes(includes)
    staged = {}
    for rec in rgit(repo, "ls-files", "-s", "-z").split(b"\0"):
        if not rec:
            continue
        meta, path = rec.split(b"\t", 1)
        mode, oid, _ = meta.split(b" ")
        staged[os.fsdecode(path)] = (mode.decode(), oid.decode())
    tags = {}
    for rec in z(rgit(repo, "ls-files", "-t", "-z")):
        tags[rec[2:]] = rec[0]
    out = {}
    for p, (mode, oid) in staged.items():
        if mode == "160000" or deny_rule(p):
            continue
        full = os.path.join(repo, p)
        if tags.get(p) == "S":  # skip-worktree: the index version is what git commits
            blob = rgit(repo, "cat-file", "blob", oid)
            if mode == "120000":
                out[p] = ("link", os.fsdecode(blob))
            else:
                out[p] = ("file", mode == "100755", hashlib.sha256(blob).hexdigest())
            continue
        if os.path.lexists(full):
            e = entry(full)
            if e:
                out[p] = e
    args = ["ls-files", "--others", "-z"] + ([] if include_ignored else ["--exclude-standard"])
    for p in z(rgit(repo, *args)):
        if p.endswith("/") or deny_rule(p) or not inc.match(p):
            continue
        e = entry(os.path.join(repo, p))
        if e:
            out[p] = e
    return out


def inventory(root, contents=False, modes=False, skip_top=(), ctime=False):
    """Recursive (relpath -> (kind, size, mtime_ns[, mode][, ctime_ns][, sha256])) of everything under root.

    A before/after comparison, not continuous observation: a write that is
    undone between two inventories (same bytes, mode, mtime and ctime) is not seen."""
    out = {}
    if not os.path.lexists(root):
        return out
    for dirpath, dirnames, filenames in os.walk(root):
        rel = os.path.relpath(dirpath, root)
        if rel == ".":
            dirnames[:] = [d for d in dirnames if d not in skip_top]
            filenames = [f for f in filenames if f not in skip_top]
        st = os.lstat(dirpath)
        out[rel + "/"] = (("d", st.st_mtime_ns) + ((stat.S_IMODE(st.st_mode),) if modes else ())
                          + ((st.st_ctime_ns,) if ctime else ()))
        for name in filenames + [d for d in dirnames if os.path.islink(os.path.join(dirpath, d))]:
            p = os.path.join(dirpath, name)
            st = os.lstat(p)
            rec = ("l" if stat.S_ISLNK(st.st_mode) else "f", st.st_size, st.st_mtime_ns)
            if modes:
                rec += (stat.S_IMODE(st.st_mode),)
            if ctime:
                rec += (st.st_ctime_ns,)
            if contents:
                rec += (os.readlink(p) if stat.S_ISLNK(st.st_mode) else sha256_file(p),)
            out[os.path.normpath(os.path.join(rel, name))] = rec
    return out
