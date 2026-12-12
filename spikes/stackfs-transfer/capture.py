"""A deliberately narrow capture experiment. There is no caller-supplied repository."""
import argparse
from contextlib import contextmanager
from dataclasses import dataclass
from fnmatch import fnmatchcase
import hashlib
import json
import os
from pathlib import Path
import re
import stat
import subprocess
import tempfile
import unicodedata

DENY = (".env*", ".stack", ".ssh", "*.pem", "*.key", "*.p12", "*.pfx", "*.ppk",
        "id_rsa*", "id_ed25519*", "id_ecdsa*", "id_dsa*")
ENV = {
    "PATH": "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin", "LC_ALL": "C",
    "GIT_CONFIG_GLOBAL": os.devnull, "GIT_CONFIG_NOSYSTEM": "1", "GIT_ATTR_NOSYSTEM": "1",
    "GIT_TERMINAL_PROMPT": "0", "GIT_NO_LAZY_FETCH": "1", "GIT_NO_REPLACE_OBJECTS": "1",
    "GIT_LITERAL_PATHSPECS": "1", "GIT_ALLOW_PROTOCOL": "", "TMPDIR": "/tmp",
}
for role in ("AUTHOR", "COMMITTER"):
    ENV.update({f"GIT_{role}_NAME": "Fixture", f"GIT_{role}_EMAIL": "fixture@example.invalid",
                f"GIT_{role}_DATE": "1700000000 +0000"})


def require(condition, reason):
    if not condition:
        raise ValueError(reason)


def git(root, *args, data=b"", env=None, codes=(0,)):
    cmd = ["git", "-c", "core.hooksPath=/dev/null", "-c", "core.fsmonitor=false",
           "-c", "gc.auto=0", "-c", "pack.threads=2", *args]
    p = subprocess.run(cmd, cwd=root, env=ENV | (env or {}), input=data,
                       capture_output=True, timeout=60)
    require(p.returncode in codes, f"git {args[0]} failed: {p.stderr[-400:]!r}")
    return p.stdout


def fold(name):
    return unicodedata.normalize("NFC", name.casefold())


def denied(name):
    return any(fnmatchcase(fold(part).strip(), rule)
               for part in name.split("/") for rule in DENY)


def check_path(name):
    for component in name.split("/"):
        require(fold(component) not in ("", ".", "..", ".git", ".gitmodules", ".gitattributes"),
                f"unsupported path {name!r}")


def nul(items):
    return b"".join(item.encode() + b"\0" for item in items)


def records(output):
    return output.decode().split("\0")[:-1]


def tree_files(root, tree, env=None):
    names = set()
    for item in records(git(root, "ls-tree", "-rz", tree, env=env)):
        fields, path = item.split("\t", 1)
        check_path(path)
        require(fields.split()[0] in ("100644", "100755"), "regular files only")
        require(not denied(path), f"denied path in tree: {path!r}")
        names.add(path)
    return names


def view(root):
    """Compare the actual bytes, executable bits and exact names, independently of Git."""
    entries = []
    for directory, dirs, files in os.walk(root):
        parent = Path(directory)
        if parent == root:
            dirs[:] = [d for d in dirs if d != ".git"]
            files = [f for f in files if f != ".git"]
        require(not any((parent / d).is_symlink() for d in dirs), "linked directory")
        for name in files:
            path = parent / name
            mode = path.lstat().st_mode
            require(stat.S_ISREG(mode), "unexpected file type")
            entries.append((path.relative_to(root).as_posix(), bool(mode & 0o100),
                            hashlib.sha256(path.read_bytes()).hexdigest()))
    return digest(entries)


def digest(entries):
    return hashlib.sha256(json.dumps(sorted(entries)).encode()).hexdigest()


@dataclass(frozen=True)
class Fixture:
    root: Path
    base: str
    config: bytes


@contextmanager
def fixture(files):
    # Never place scratch space via TMPDIR, a caller-selected path or a Git alternate.
    with tempfile.TemporaryDirectory(prefix="stackfs-", dir="/tmp") as tmp:
        root = Path(tmp).resolve() / "source"
        root.mkdir()
        git(root, "init", "-q", "-b", "main", "--template=", "--object-format=sha1")
        for name, data in files.items():
            check_path(name)
            path = root / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(data)
            os.utime(path, (1700000000, 1700000000))
        git(root, "add", "-f", "--all")
        git(root, "commit", "-qm", "synthetic root")
        git(root, "repack", "-adqn")
        yield Fixture(root, git(root, "rev-parse", "HEAD").decode().strip(),
                      (root / ".git/config").read_bytes())


def read_file(directory, name, before):
    fd = os.open(name, os.O_NOFOLLOW | os.O_RDONLY | os.O_NONBLOCK, dir_fd=directory)
    with os.fdopen(fd, "rb") as f:
        data = f.read()
        after = os.fstat(fd)
    require((before.st_dev, before.st_ino, before.st_size, before.st_mtime_ns, before.st_ctime_ns)
            == (after.st_dev, after.st_ino, len(data), after.st_mtime_ns, after.st_ctime_ns),
            "fixture changed during capture")
    return data


def fail(error):
    raise error


def inspect_source(source, dest):
    """Copy only the fixture index and packed base. Inventory the worktree without opening files."""
    original = {".git/config": source.config, ".git/HEAD": b"ref: refs/heads/main\n",
                ".git/refs/heads/main": source.base.encode() + b"\n"}
    available, excluded = {}, {}
    aliases = {}
    for parent, dirs, files, fd in os.fwalk(source.root, onerror=fail):
        relative = Path(parent).relative_to(source.root)
        for name in dirs + files:
            path = (relative / name).as_posix()
            path.encode("utf-8")  # reject undecodable names
            require(aliases.setdefault(fold(path), path) == path, "case or normalization alias")
            info = os.stat(name, dir_fd=fd, follow_symlinks=False)
            require(not stat.S_ISLNK(info.st_mode), "no symlinks in fixtures")
            meta = path == ".git" or path.startswith(".git/")
            if not meta:
                check_path(path)
            if stat.S_ISDIR(info.st_mode):
                continue
            require(stat.S_ISREG(info.st_mode) and info.st_nlink == 1, "single-link files only")
            if path in original:
                require(read_file(fd, name, info) == original.pop(path), "unexpected Git settings or HEAD")
                continue
            if not meta:
                if denied(path):
                    excluded[path] = "denied"
                else:
                    available[path] = info
                continue
            # Staging may have written loose blobs, including excluded content. Never copy
            # those. Only the index's path set and flags are needed for this capture.
            if (path == ".git/COMMIT_EDITMSG" or path.startswith(".git/logs/")
                    or re.fullmatch(r"\.git/objects/[a-f0-9]{2}/[a-f0-9]{38}", path)):
                continue
            require(path == ".git/index" or re.fullmatch(
                r"\.git/objects/pack/pack-[a-f0-9]{40}\.(pack|idx|rev)", path),
                f"unsupported Git metadata {path!r}")
            target = dest / path
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_bytes(read_file(fd, name, info))
    require(not original and (dest / ".git/index").is_file(), "incomplete fixture")
    return available, excluded


def materialize(root, dest, available, paths):
    missing = set(paths)
    if not missing:
        return
    for parent, dirs, files, fd in os.fwalk(root, onerror=fail):
        relative = Path(parent).relative_to(root)
        if Path(parent) == root:
            dirs.remove(".git")
        for name in files:
            path = (relative / name).as_posix()
            if path not in missing:
                continue
            info = available[path]
            target = dest / path
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_bytes(read_file(fd, name, info))
            target.chmod(stat.S_IMODE(info.st_mode) & 0o755)
            os.utime(target, ns=(info.st_mtime_ns, info.st_mtime_ns))
            missing.remove(path)
    require(not missing, "files disappeared during capture")


@dataclass(frozen=True)
class Capture:
    root: Path
    base: str
    tree: str
    commit: str
    included: list
    deleted: list
    excluded: dict

    def pack(self, mode):
        require(mode in ("seed", "full", "thin", "nonthin"), "bad pack mode")
        revs = self.base if mode == "seed" else self.commit
        if mode in ("thin", "nonthin"):
            if self.commit == self.base:
                return b""
            revs += "\n^" + self.base
        flags = ["--thin"] if mode == "thin" else []
        return git(self.root, "pack-objects", "--stdout", "--revs", "--delta-base-offset",
                   *flags, data=(revs + "\n").encode())


@contextmanager
def capture(source, include=()):
    with tempfile.TemporaryDirectory(prefix="private-", dir=source.root.parent) as tmp:
        dest = Path(tmp)
        git(dest, "init", "-q", "-b", "main", "--template=", "--object-format=sha1")
        available, excluded = inspect_source(source, dest)
        # There must be exactly one known synthetic root. Never seed arbitrary history.
        require(git(dest, "rev-list", "--parents", source.base).decode().split() == [source.base],
                "base must be a root commit")
        base_names = tree_files(dest, source.base)
        tracked = set()
        for entry in records(git(dest, "ls-files", "-v", "--stage", "-z")):
            metadata, name = entry.split("\t", 1)
            tag, mode, _, stage = metadata.split()
            require(tag == "H" and stage == "0" and mode in ("100644", "100755"),
                    "unsupported index entry")
            check_path(name)
            tracked.add(name)
            if denied(name):
                excluded[name] = "denied"
        materialize(source.root, dest, available, tracked & available.keys())
        untracked = available.keys() - tracked
        require(not any(Path(p).name == ".gitignore" for p in untracked), "untracked ignore rules")
        # check-ignore rejects literal pathspec mode. Prefix every name with ./ to prevent
        # ':' names being parsed as pathspec magic and keep the stream NUL-delimited.
        matches = git(dest, "check-ignore", "--no-index", "--stdin", "-z", codes=(0, 1),
                      env={"GIT_LITERAL_PATHSPECS": "0"}, data=nul("./" + p for p in untracked))
        ignored = {p.removeprefix("./") for p in records(matches)}
        selected = set()
        for name in untracked:
            if name in ignored:
                excluded[name] = "ignored"
            elif not any(fnmatchcase(name, pattern) for pattern in include):
                excluded[name] = "not selected"
            else:
                selected.add(name)
        materialize(source.root, dest, available, selected)
        # Rebuild even when size and timestamps match. Git hashes the private working files.
        git(dest, "read-tree", "--empty")
        git(dest, "add", "-f", "--all")
        tree = git(dest, "write-tree").decode().strip()
        names = tree_files(dest, tree)
        wanted = selected | (tracked & available.keys())
        require(names == wanted, "capture changed the selected paths")
        commit = source.base
        if git(dest, "rev-parse", source.base + "^{tree}").decode().strip() != tree:
            commit = git(dest, "commit-tree", tree, "-p", source.base,
                         data=b"synthetic worktree\n").decode().strip()
        yield Capture(dest, source.base, tree, commit, sorted(names),
                      sorted(base_names - names), dict(sorted(excluded.items())))


def demo(include):
    with fixture({"app": b"base", "old": b"old", ".gitignore": b"target/\n"}) as source:
        (source.root / "app").write_bytes(b"staged")
        git(source.root, "add", "app")
        (source.root / "app").write_bytes(b"working")
        (source.root / "old").unlink()
        for name in ("new/note", "local", ".env.dev", "key.pem", ".stack/data", "target/build"):
            path = source.root / name
            path.parent.mkdir(exist_ok=True)
            path.write_bytes(b"synthetic")
        with capture(source, include) as result:
            return dict(base=result.base, tree=result.tree, commit=result.commit, bytes_sent=0,
                        included=result.included, deleted=result.deleted, excluded=result.excluded)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--dry-run", required=True, action="store_true")
    parser.add_argument("--include", action="append", default=[])
    print(json.dumps(demo(parser.parse_args().include), indent=2))
