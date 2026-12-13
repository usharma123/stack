"""Forced command for the isolated, fixture-only SSH account."""
from contextlib import contextmanager, ExitStack
import json
import os
from pathlib import Path
import re
import shlex
import shutil
import subprocess
import sys
import tempfile

from capture import ENV, git, require, tree_files, view

SEEDS = ("seed", "pg-seed")
OPS = (*SEEDS, "thin", "nonthin", "full", "pg-a", "pg-b")
MAX_PACK = 32 << 20


def request(stream):
    line = stream.readline(1025)
    require(len(line) <= 1024 and line.endswith(b"\n"), "bad header")
    h = json.loads(line)
    require(type(h) is dict and set(h) == {"op", "base", "commit", "tree", "digest", "size"},
            "unexpected fields")
    require(h["op"] in OPS, "unknown operation")
    for k in ("base", "commit", "tree", "digest"):
        size = 64 if k == "digest" else 40
        require(type(h[k]) is str and re.fullmatch("[0-9a-f]{%d}" % size, h[k]), f"bad {k}")
    same = h["commit"] == h["base"]
    require(h["op"] not in SEEDS or same, "seed must be the base")
    empty = h["op"] not in (*SEEDS, "full") and same
    require(type(h["size"]) is int and 0 <= h["size"] <= MAX_PACK
            and (h["size"] == 0) == empty, "bad pack length")
    data = stream.read(h["size"])
    require(len(data) == h["size"], "short pack")
    require(h["op"] == "pg-a" or not stream.read(1), "trailing input")
    return h, data


def validate(mirror, env, h, idx):
    base, commit = h["base"], h["commit"]
    expected = [base] if commit == base else [commit, base, base]
    require(git(mirror, "rev-list", "--parents", commit, env=env).decode().split() == expected,
            "expected a root or its only child")
    require(git(mirror, "rev-parse", commit + "^{tree}", env=env).decode().strip() == h["tree"],
            "wrong Git tree")
    tree_files(mirror, base, env)
    if commit != base:
        tree_files(mirror, commit, env)
    reachable = set(git(mirror, "rev-list", "--objects", "--no-object-names", commit, env=env).split())
    if idx:
        packed = git(mirror, "show-index", data=idx.read_bytes()).splitlines()
        require({line.split()[1] for line in packed} <= reachable, "unreachable objects in pack")


def import_pack(mirror, h, data, rollback):
    if not data:
        validate(mirror, {}, h, None)
        return
    with tempfile.TemporaryDirectory(prefix="incoming-", dir=mirror.parent) as tmp:
        q = Path(tmp)
        (q / "pack").mkdir()
        env = {"GIT_OBJECT_DIRECTORY": tmp, "GIT_ALTERNATE_OBJECT_DIRECTORIES": str(mirror / "objects")}
        flags = [] if h["op"] in (*SEEDS, "full") else ["--fix-thin"]
        git(mirror, "index-pack", "--threads=2", "--stdin", "--strict", *flags, data=data, env=env)
        idx, = (q / "pack").glob("*.idx")
        validate(mirror, env, h, idx)
        # Link, never overwrite an older pack. Publish the index last and roll it back first.
        for part in sorted(idx.parent.iterdir(), key=lambda p: p.suffix == ".idx"):
            target = mirror / "objects/pack" / part.name
            os.link(part, target)
            rollback.callback(target.unlink)


@contextmanager
def checkout(mirror, commit):
    with tempfile.TemporaryDirectory(prefix="run-", dir=mirror.parent) as tmp:
        root = Path(tmp)
        metadata = mirror / "worktrees" / root.name
        require(not metadata.exists(), "worktree collision")
        try:
            git(mirror, "worktree", "add", "--quiet", "--detach", tmp, commit)
            require(git(root, "rev-parse", "HEAD").decode().strip() == commit and
                    (metadata / "HEAD").read_text().strip() == commit, "not detached at target")
            yield root
        finally:
            if metadata.exists():
                git(mirror, "worktree", "remove", "--force", tmp)


@contextmanager
def receive(home, h, data):
    op = h["op"]
    mirror = home / ("postgres.git" if op.startswith("pg-") else "bench.git")
    with ExitStack() as rollback:
        if op == "full":
            mirror = Path(rollback.enter_context(tempfile.TemporaryDirectory(dir=home)))
        if op in SEEDS or op == "full":
            if op in SEEDS:
                mirror.mkdir()
                rollback.callback(shutil.rmtree, mirror)
            git(mirror, "init", "--quiet", "--bare", "--template=", "--object-format=sha1")
        else:
            require(mirror.is_dir() and
                    git(mirror, "rev-parse", "--verify", "refs/heads/base").decode().strip() == h["base"],
                    "missing or wrong seed")
        import_pack(mirror, h, data, rollback)
        if op in SEEDS:
            git(mirror, "update-ref", "refs/heads/base", h["base"])
        with checkout(mirror, h["commit"]) as run:
            require(view(run) == h["digest"], "checkout differs from expected file view")
            yield run
        if op in SEEDS:
            rollback.pop_all()  # keep exactly the validated, pinned base


def make_reference(home, run):
    # Match unchanged sender mtimes for rsync's quick check.
    with tempfile.TemporaryDirectory(dir=home) as tmp:
        ref = Path(tmp) / "base"
        shutil.copytree(run, ref, ignore=shutil.ignore_patterns(".git"))
        for path in ref.rglob("*"):
            os.utime(path, (1700000000, 1700000000))
        ref.rename(home / "reference")


def baseline(home, command):
    method, *args = shlex.split(command)
    match = re.fullmatch(r"(tar|rsync)-([0-9a-f]{64})", method)
    require(match, "unsupported SSH command")
    with tempfile.TemporaryDirectory(prefix="out-", dir=home) as tmp:
        dest = Path(tmp)
        if match[1] == "tar":
            require(not args, "unexpected tar options")
            subprocess.run(["tar", "-xzf", "-", "--no-same-owner"], env=ENV, cwd=dest,
                           check=True, timeout=60)
        else:
            # Only receive the benchmark's rsync protocol. No sender or arbitrary destination.
            warm = "--link-dest" in args
            extra = ["--link-dest", "../reference"] if warm else []
            require(len(args) >= 5 and args[0] == "--server" and re.fullmatch(r"-logDtpRz?e\.[a-zA-Z]+", args[1])
                    and args[2:] == ["--stats", *extra, ".", "out/"], "unexpected rsync options")
            subprocess.run(["rsync", *args[:-1], tmp + "/"], env=ENV, cwd=home, check=True, timeout=60)
            if warm:
                require((dest / ".gitignore").samefile(home / "reference/.gitignore"),
                        "rsync reference was not reused")
        require(view(dest) == match[2], "baseline differs from expected file view")


def audit(home):
    """Check for leaked worktrees, loose objects and incoming or published delta packs."""
    for mirror in home.glob("*.git"):
        refs = git(mirror, "for-each-ref", "--format=%(refname)").splitlines()
        require(refs == [b"refs/heads/base"], "unexpected ref")
        require(git(mirror, "worktree", "list", "--porcelain").count(b"worktree ") == 1,
                "linked checkout leaked")
        live = git(mirror, "rev-list", "--objects", "--no-object-names", "base").split()
        found = git(mirror, "cat-file", "--batch-all-objects", "--batch-check=%(objectname)").split()
        require(set(live) == set(found), "delta objects left behind")
        packs = list((mirror / "objects/pack").glob("*.pack"))
        require(len(packs) == 1, "unexpected pack count")
    require(not any(p.name.startswith(("run-", "out-", "incoming-", "tmp")) for p in home.iterdir()),
            "temporary transfer files leaked")


def main():
    import database
    home = Path.cwd()
    require(home == Path("/home/worker") and os.getuid() != 0, "wrong worker")
    command = os.environ["SSH_ORIGINAL_COMMAND"]
    if command == "audit":
        audit(home)
        database.cleanup(home, checkout)
        for name in ("reference", "bench.git", "postgres.git"):
            shutil.rmtree(home / name)
        return
    if command != "receive":
        baseline(home, command)
        return

    stream = sys.stdin.buffer
    h, data = request(stream)
    with receive(home, h, data) as run:
        result = {"tree": h["tree"]}
        if h["op"] == "seed":
            make_reference(home, run)
        if h["op"].startswith("pg-"):
            result.update(database.exercise(home, run, h["op"], stream))
    print(json.dumps(result))


if __name__ == "__main__":
    main()
