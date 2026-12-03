"""Acceptance tests for the StackFS transfer spike.

Run from this directory:  python3 -m unittest -v

Every test builds throwaway repos under its own temp dir; nothing here
touches the repository this file lives in, except the read-only packaging
checks at the bottom (TestPackaging), which only read files / list packages.
"""
import hashlib
import json
import os
import shutil
import stat
import struct
import subprocess
import sys
import tempfile
import unittest
import uuid
import zlib
from unittest import mock

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)

import stackfs_spike  # noqa: E402
from viewlib import expected_view, inventory, rgit, sha256_file, tree_view  # noqa: E402

SPIKE = os.path.join(HERE, "stackfs_spike.py")
WORKER = os.path.join(HERE, "worker.py")
REPO_ROOT = os.path.dirname(os.path.dirname(HERE))


def setup_env():
    env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
    env.update(GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1", GIT_AUTHOR_NAME="t",
               GIT_AUTHOR_EMAIL="t@example.invalid", GIT_COMMITTER_NAME="t",
               GIT_COMMITTER_EMAIL="t@example.invalid")
    return env


def write(path, data, mode=None):
    os.makedirs(os.path.dirname(path) or ".", exist_ok=True)
    with open(path, "wb" if isinstance(data, bytes) else "w") as f:
        f.write(data)
    if mode is not None:
        os.chmod(path, mode)


def read(path):
    with open(path, "rb") as f:
        return f.read()


def inflate_pack(pack):
    """Parse a raw pack and return the inflated payload of every object
    (full objects and delta instruction streams, whose literal inserts are
    plain bytes)."""
    assert pack[:4] == b"PACK", pack[:8]
    _ver, n = struct.unpack(">II", pack[4:12])
    off, out = 12, []
    for _ in range(n):
        c = pack[off]
        off += 1
        typ = (c >> 4) & 7
        while c & 0x80:
            c = pack[off]
            off += 1
        if typ == 6:  # OFS_DELTA: varint base offset
            c = pack[off]
            off += 1
            while c & 0x80:
                c = pack[off]
                off += 1
        elif typ == 7:  # REF_DELTA: raw base oid (sha1 in these tests)
            off += 20
        d = zlib.decompressobj()
        data = d.decompress(pack[off:])
        out.append(data)
        off = len(pack) - len(d.unused_data)
    return out


def frames_after_handshake(tx):
    """Extract pack bytes from the client->worker wire capture of a sync."""
    nl = tx.index(b"\n")
    off, pack = nl + 1, b""
    while off < len(tx):
        n = struct.unpack(">I", tx[off:off + 4])[0]
        off += 4
        if n == 0:
            break
        pack += tx[off:off + n]
        off += n
    return pack


class Base(unittest.TestCase):
    maxDiff = None

    def setUp(self):
        self.tmp = os.path.realpath(tempfile.mkdtemp(prefix="stackfs-test-"))
        self.cap_tmp = os.path.join(self.tmp, "captmp")
        os.makedirs(self.cap_tmp)
        self.worker = os.path.join(self.tmp, "worker")
        self.env = setup_env()

    def tearDown(self):
        shutil.rmtree(self.tmp, ignore_errors=True)

    # -- helpers ------------------------------------------------------------
    def git(self, repo, *args, check=True, input=None):
        p = subprocess.run(["git", "-C", repo, *args], env=self.env, input=input,
                           stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        if check and p.returncode != 0:
            raise AssertionError("git %s: %s" % (args, p.stderr.decode()))
        return p.stdout.decode()

    def make_repo(self, name="repo"):
        repo = os.path.join(self.tmp, name)
        subprocess.run(["git", "init", "-q", "-b", "main", repo], env=self.env, check=True)
        return repo

    def commit_all(self, repo, msg="base"):
        self.git(repo, "add", "-A")
        self.git(repo, "commit", "-q", "-m", msg)
        return self.git(repo, "rev-parse", "HEAD").strip()

    def cli(self, *args, expect=0):
        env = dict(self.env, TMPDIR=self.cap_tmp)
        p = subprocess.run([sys.executable, SPIKE, *args, "--json"], env=env,
                           stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        out = p.stdout.decode()
        try:
            data = json.loads(out) if out.strip() else None
        except ValueError:
            data = None
        if expect is not None:
            self.assertEqual(p.returncode, expect, "rc=%d\nstdout=%s\nstderr=%s" % (p.returncode, out, p.stderr.decode()))
        return p.returncode, data, p.stderr.decode()

    def seed(self, repo, worker=None):
        return self.cli("seed-base", "--repo", repo, "--worker-root", worker or self.worker)[1]

    def sync(self, repo, *extra, expect=0, worker=None):
        return self.cli("sync", "--repo", repo, "--worker-root", worker or self.worker, *extra, expect=expect)

    def snapshot(self, wt):
        git_dir = rgit(wt, "rev-parse", "--absolute-git-dir").decode().strip()
        common = rgit(wt, "rev-parse", "--path-format=absolute", "--git-common-dir").decode().strip()
        index = rgit(wt, "rev-parse", "--path-format=absolute", "--git-path", "index").decode().strip()
        snap = {
            # T2: content hash, mode and ctime too (ctime verified stable under pure reads on APFS)
            "inv_git_dir": inventory(git_dir, contents=True, modes=True, ctime=True),
            "inv_common_dir": inventory(common, contents=True, modes=True, ctime=True),
            "inv_worktree": inventory(wt, contents=True, modes=True,
                                      skip_top=(".git",) if os.path.isdir(os.path.join(wt, ".git")) else ()),
            "index_sha256": sha256_file(index),
        }
        snap["status"] = rgit(wt, "status", "--porcelain=v2", "--untracked-files=all", "--ignored", "-z")
        snap["head"] = rgit(wt, "rev-parse", "HEAD")
        snap["symref"] = subprocess.run(["git", "-C", wt, "symbolic-ref", "-q", "HEAD"], env=dict(self.env, GIT_OPTIONAL_LOCKS="0"),
                                        stdout=subprocess.PIPE).stdout
        snap["refs"] = rgit(wt, "for-each-ref")
        snap["count_objects"] = rgit(wt, "count-objects", "-v")
        return snap

    def assertSnapshotsEqual(self, a, b):
        for k in a:
            self.assertEqual(a[k], b[k], "live repo changed: %s" % k)

    def assertNoTempLeak(self):
        self.assertEqual(os.listdir(self.cap_tmp), [], "capture temp dir leaked")

    # -- the rich fixture ---------------------------------------------------
    INCLUDES = ["--include", "opt/**"]

    def rich_base(self, repo):
        write(os.path.join(repo, ".gitignore"), "*.log\nignored/\n")
        for n in "abcde":
            write(os.path.join(repo, "src/%s.txt" % n), "base %s\n" % n * 3)
        write(os.path.join(repo, "bin/run.sh"), "#!/bin/sh\necho hi\n", 0o755)
        write(os.path.join(repo, "keep.txt"), "keep me\n")
        write(os.path.join(repo, "docs/readme.md"), "# readme\n")
        os.symlink("src/b.txt", os.path.join(repo, "link"))
        return self.commit_all(repo)

    def rich_mutate(self, wt):
        j = lambda *p: os.path.join(wt, *p)  # noqa: E731
        write(j("src/a.txt"), "staged edit a\n")
        self.git(wt, "add", "src/a.txt")
        write(j("src/b.txt"), "unstaged edit b\n")
        write(j("src/c.txt"), "staged c\n")
        self.git(wt, "add", "src/c.txt")
        write(j("src/c.txt"), "unstaged c wins\n")
        self.git(wt, "rm", "-q", "src/d.txt")
        os.unlink(j("src/e.txt"))
        write(j("new_ita.txt"), "intent to add content\n")
        self.git(wt, "add", "-N", "new_ita.txt")
        write(j("opt/in.txt"), "opted in\n")
        write(j("opt/copy.txt"), "keep me\n")          # content == an existing blob (freshen trap)
        write(j("opt/empty.txt"), "")                   # empty blob
        os.symlink("../keep.txt", j("opt/link2"))      # untracked symlink, opted in
        write(j("opt/ignored.log"), "ignored but matches --include\n")
        write(j("notopt.txt"), "not opted in\n")
        write(j("debug.log"), "gitignored\n")
        write(j("ignored/big.bin"), b"\0" * 4096)
        os.chmod(j("keep.txt"), 0o755)                  # unstaged mode change
        st = os.stat(j("docs/readme.md"))               # stat-dirty, content unchanged
        os.utime(j("docs/readme.md"), ns=(st.st_atime_ns, st.st_mtime_ns + 5_000_000_000))


class TestZeroMutation(Base):
    def _run(self, wt):
        before = self.snapshot(wt)
        self.seed(wt)
        _, res, _ = self.sync(wt, *self.INCLUDES)
        after = self.snapshot(wt)
        self.assertSnapshotsEqual(before, after)
        self.assertNoTempLeak()
        self.assertTrue(os.path.isdir(res["run_dir"]))
        return res

    def test_zero_mutation_normal_clone(self):
        origin = self.make_repo("origin")
        self.rich_base(origin)
        wt = os.path.join(self.tmp, "clone")
        subprocess.run(["git", "clone", "-q", origin, wt], env=self.env, check=True)
        self.git(wt, "gc", "-q")  # objects packed: a freshened pack would show up as an mtime change
        self.rich_mutate(wt)
        self._run(wt)

    def test_zero_mutation_linked_worktree(self):
        main = self.make_repo("main")
        self.rich_base(main)
        self.git(main, "gc", "-q")
        wt = os.path.join(self.tmp, "linked")
        self.git(main, "worktree", "add", "-q", "-b", "feature", wt)
        self.rich_mutate(wt)
        main_before = inventory(main, contents=True, modes=True, skip_top=(".git",))
        self._run(wt)
        self.assertEqual(main_before, inventory(main, contents=True, modes=True, skip_top=(".git",)))


class TestFidelity(Base):
    def test_materialised_tree_matches_local_view(self):
        repo = self.make_repo()
        self.rich_base(repo)
        self.rich_mutate(repo)
        self.seed(repo)
        _, res, _ = self.sync(repo, *self.INCLUDES)
        run = res["run_dir"]
        got = tree_view(run)
        want = expected_view(repo, ["opt/**"])
        self.assertEqual(got, want)
        # explicit spot checks
        self.assertEqual(read(os.path.join(run, "src/c.txt")), b"unstaged c wins\n")
        self.assertEqual(read(os.path.join(run, "src/a.txt")), b"staged edit a\n")
        self.assertEqual(read(os.path.join(run, "src/b.txt")), b"unstaged edit b\n")
        self.assertFalse(os.path.lexists(os.path.join(run, "src/d.txt")))
        self.assertFalse(os.path.lexists(os.path.join(run, "src/e.txt")))
        self.assertEqual(read(os.path.join(run, "new_ita.txt")), b"intent to add content\n")
        self.assertTrue(os.stat(os.path.join(run, "bin/run.sh")).st_mode & 0o100)
        self.assertTrue(os.stat(os.path.join(run, "keep.txt")).st_mode & 0o100)
        self.assertTrue(os.path.islink(os.path.join(run, "link")))
        self.assertEqual(os.readlink(os.path.join(run, "link")), "src/b.txt")
        self.assertTrue(os.path.islink(os.path.join(run, "opt/link2")))
        self.assertEqual(os.readlink(os.path.join(run, "opt/link2")), "../keep.txt")
        self.assertEqual(read(os.path.join(run, "opt/empty.txt")), b"")
        for absent in ("opt/ignored.log", "notopt.txt", "debug.log", "ignored/big.bin"):
            self.assertFalse(os.path.lexists(os.path.join(run, absent)), absent)

    def test_include_ignored_opts_in_gitignored(self):
        repo = self.make_repo()
        self.rich_base(repo)
        self.rich_mutate(repo)
        self.seed(repo)
        _, res, _ = self.sync(repo, *self.INCLUDES, "--include-ignored")
        self.assertTrue(os.path.exists(os.path.join(res["run_dir"], "opt/ignored.log")))
        self.assertEqual(tree_view(res["run_dir"]), expected_view(repo, ["opt/**"], include_ignored=True))

    def test_tree_builder_matches_git_write_tree(self):
        # Throwaway repo: here git may freshen/write freely.
        repo = self.make_repo()
        self.rich_base(repo)
        self.rich_mutate(repo)
        self.git(repo, "add", "-A")
        want = self.git(repo, "write-tree").strip()
        entries = []
        for rec in subprocess.run(["git", "-C", repo, "ls-files", "-s", "-z"], env=self.env, check=True,
                                  stdout=subprocess.PIPE).stdout.split(b"\0"):
            if rec:
                meta, path = rec.split(b"\t", 1)
                mode, oid, _ = meta.split(b" ")
                entries.append((mode, oid.decode(), path))
        got, _ = stackfs_spike.build_trees(entries, "sha1")
        self.assertEqual(got, want)

    def test_skip_worktree_entry_survives(self):
        repo = self.make_repo()
        self.rich_base(repo)
        self.git(repo, "update-index", "--skip-worktree", "keep.txt")
        write(os.path.join(repo, "keep.txt"), "local edit hidden by skip-worktree\n")
        write(os.path.join(repo, "src/a.txt"), "edit\n")
        self.seed(repo)
        _, res, _ = self.sync(repo)
        self.assertEqual(read(os.path.join(res["run_dir"], "keep.txt")), b"keep me\n")
        self.assertEqual(tree_view(res["run_dir"]), expected_view(repo))


class TestDenyCanaries(Base):
    def test_deny_list_and_canaries(self):
        repo = self.make_repo()
        old = "CANARY_OLD_" + uuid.uuid4().hex
        new = {k: "CANARY_%s_%s" % (k, uuid.uuid4().hex) for k in
               ("tracked_env", "sub_env_local", "env_upper", "pem", "stack", "key")}
        write(os.path.join(repo, ".gitignore"), "*.key\n")
        write(os.path.join(repo, ".env"), "TOKEN=%s\n" % old)
        write(os.path.join(repo, "app.txt"), "app\n")
        base = self.commit_all(repo)
        write(os.path.join(repo, ".env"), "TOKEN=%s\n" % new["tracked_env"])
        write(os.path.join(repo, "sub/.env.local"), new["sub_env_local"])
        write(os.path.join(repo, ".ENV.UPPER"), new["env_upper"])
        write(os.path.join(repo, "secrets/prod.pem"), new["pem"])
        write(os.path.join(repo, "secrets/readme.txt"), "not secret\n")
        write(os.path.join(repo, ".stack/state.json"), new["stack"])
        write(os.path.join(repo, "certs/dev.key"), new["key"])
        self.git(repo, "add", "-f", "certs/dev.key")
        write(os.path.join(repo, "app.txt"), "app changed\n")
        includes = ["--include", "**/.env*", "--include", ".ENV*", "--include", "secrets/**",
                    "--include", ".stack/**", "--include", "certs/**"]
        self.seed(repo)
        tap = os.path.join(self.tmp, "tap")
        _, res, _ = self.sync(repo, *includes, "--tap-dir", tap)
        mirror = os.path.join(self.worker, "mirror.git")
        run = res["run_dir"]
        canaries = [v.encode() for v in new.values()]

        # (a) raw wire bytes, both directions
        tx, rx = read(os.path.join(tap, "tx.bin")), read(os.path.join(tap, "rx.bin"))
        self.assertGreater(len(tx), 0)
        for c in canaries + [old.encode()]:
            self.assertNotIn(c, tx)
            self.assertNotIn(c, rx)
        # (b) every inflated object of the transferred pack: parsed from the wire...
        wire_objs = inflate_pack(frames_after_handshake(tx))
        self.assertGreater(len(wire_objs), 0)
        for obj in wire_objs:
            for c in canaries + [old.encode()]:
                self.assertNotIn(c, obj)
        # ...and as stored by the worker (after --fix-thin)
        idx = os.path.join(mirror, "objects/pack/pack-%s.idx" % res["worker"]["pack"])
        with open(idx, "rb") as f:
            listing = subprocess.run(["git", "show-index"], stdin=f, stdout=subprocess.PIPE, check=True).stdout
        oids = [ln.split()[1] for ln in listing.decode().splitlines()]
        blob = subprocess.run(["git", "--git-dir", mirror, "cat-file", "--batch"], input="\n".join(oids).encode() + b"\n",
                              stdout=subprocess.PIPE, check=True).stdout
        for c in canaries:
            self.assertNotIn(c, blob)
        # (c) target commit's tree in the mirror
        names = subprocess.run(["git", "--git-dir", mirror, "ls-tree", "-r", "--name-only", res["commit"]],
                               stdout=subprocess.PIPE, check=True).stdout.decode().splitlines()
        self.assertEqual(sorted(names), [".gitignore", "app.txt", "secrets/readme.txt"])
        # (d) every file in the run dir
        for dirpath, _, files in os.walk(run):
            for f in files:
                p = os.path.join(dirpath, f)
                if os.path.islink(p):
                    continue
                data = read(p)
                for c in canaries + [old.encode()]:
                    self.assertNotIn(c, data, p)
        self.assertFalse(os.path.lexists(os.path.join(run, ".env")))
        # reporting, with the matching rule
        ex = {e["path"]: e["rule"] for e in res["excluded_by_deny"]}
        self.assertEqual(ex, {"sub/.env.local": ".env.*", ".ENV.UPPER": ".env.*",
                              "secrets/prod.pem": "*.pem", ".stack/state.json": ".stack/"})
        tr = {e["path"]: (e["rule"], e["in_base"]) for e in res["tracked_excluded_by_deny"]}
        self.assertEqual(tr, {".env": (".env", True), "certs/dev.key": ("*.key", False)})
        self.assertTrue(any("TRACKED" in w for w in res["warnings"]))
        # Documented caveat, asserted rather than hidden: the OLD canary is
        # committed in base, so it IS in the mirror's base objects.
        old_blob = subprocess.run(["git", "--git-dir", mirror, "cat-file", "-p", base + ":.env"],
                                  stdout=subprocess.PIPE, check=True).stdout
        self.assertIn(old.encode(), old_blob)
        # ...and the worker tree shows the stripped tracked file as deleted
        st = subprocess.run(["git", "-C", run, "diff", "--name-status", base, "HEAD"], stdout=subprocess.PIPE,
                            check=True, env=setup_env()).stdout.decode()
        self.assertIn("D\t.env", st)

    def test_deny_rule_matching(self):
        d = stackfs_spike.deny_rule
        self.assertEqual(d("a/.ENV.local"), ".env.*")
        self.assertEqual(d("x/.stack/y"), ".stack/")
        self.assertEqual(d(".stack"), ".stack")
        self.assertEqual(d("deep/er/ID_RSA.pub"), "id_rsa*")
        self.assertEqual(d("k/server.PFX"), "*.pfx")
        self.assertEqual(d("cert́s/x.KEY"), "*.key")
        self.assertIsNone(d("environment.txt"))
        self.assertIsNone(d("src/env.rs"))


class TestDryRun(Base):
    def test_dry_run_opens_nothing(self):
        repo = self.make_repo()
        self.rich_base(repo)
        self.rich_mutate(repo)
        write(os.path.join(repo, ".env.local"), "S=1\n")
        self.seed(repo)
        worker_before = inventory(self.worker, contents=True, modes=True)
        before = self.snapshot(repo)
        # in-process with the transport and every subprocess spawn watched
        spawned = []
        real_popen = subprocess.Popen

        def watch(cmd, *a, **kw):
            spawned.append(cmd)
            return real_popen(cmd, *a, **kw)

        old_tmp = tempfile.tempdir
        tempfile.tempdir = self.cap_tmp
        try:
            with mock.patch.object(stackfs_spike, "Conn", side_effect=AssertionError("transport opened")), \
                    mock.patch("subprocess.Popen", side_effect=watch), \
                    mock.patch("sys.stdout", new_callable=lambda: __import__("io").StringIO()) as out:
                rc = stackfs_spike.main(["capture", "--dry-run", "--repo", repo, "--include", "opt/**", "--json"])
        finally:
            tempfile.tempdir = old_tmp
        self.assertEqual(rc, 0)
        res = json.loads(out.getvalue())
        for cmd in spawned:
            flat = " ".join(map(str, cmd))
            self.assertNotIn("transport.py", flat)
            self.assertNotIn("worker.py", flat)
            self.assertNotIn("pack-objects", flat)
        self.assertEqual(res["bytes_sent"], 0)
        self.assertEqual(inventory(self.worker, contents=True, modes=True), worker_before)
        self.assertSnapshotsEqual(before, self.snapshot(repo))
        self.assertNoTempLeak()
        ws = {(e["status"], e["path"]) for e in res["would_send"]}
        self.assertEqual(ws, {("M", "src/a.txt"), ("M", "src/b.txt"), ("M", "src/c.txt"), ("D", "src/d.txt"),
                              ("D", "src/e.txt"), ("A", "new_ita.txt"), ("A", "opt/in.txt"), ("A", "opt/copy.txt"),
                              ("A", "opt/empty.txt"), ("A", "opt/link2"), ("M", "keep.txt")})
        self.assertEqual({e["path"]: e["rule"] for e in res["excluded_by_deny"]}, {".env.local": ".env.*"})
        self.assertEqual(sorted(res["skipped_untracked"]), ["notopt.txt"])
        # and via the real CLI: no meter file is ever written
        _, res2, _ = self.cli("capture", "--dry-run", "--repo", repo, "--include", "opt/**")
        self.assertEqual(res2["tree"], res["tree"])
        self.assertEqual(inventory(self.worker, contents=True, modes=True), worker_before)
        self.assertNoTempLeak()


class TestCleanTree(Base):
    def test_clean_tree_short_circuit(self):
        repo = self.make_repo()
        base = self.rich_base(repo)
        self.seed(repo)
        meter = os.path.join(self.tmp, "m.json")
        _, res, _ = self.sync(repo, "--meter", meter)
        self.assertFalse(res["need_pack"])
        self.assertEqual(res["commit"], base)
        self.assertEqual(res["pack_bytes"], 0)
        self.assertEqual(res["worker"]["pack_bytes"], 0)
        self.assertIsNone(res["worker"]["pack"])
        with open(meter) as f:
            m = json.load(f)
        self.assertLess(m["tx"], 400)  # handshake line only
        self.assertEqual(tree_view(res["run_dir"]), expected_view(repo))

    def test_same_capture_twice_sends_no_pack(self):
        repo = self.make_repo()
        self.rich_base(repo)
        write(os.path.join(repo, "src/a.txt"), "x\n")
        self.seed(repo)
        _, r1, _ = self.sync(repo)
        _, r2, _ = self.sync(repo)
        self.assertGreater(r1["pack_bytes"], 0)
        self.assertEqual(r1["commit"], r2["commit"])  # deterministic synthetic commit
        self.assertEqual(r2["pack_bytes"], 0)


class TestNegative(Base):
    def test_merge_conflict_aborts(self):
        repo = self.make_repo()
        write(os.path.join(repo, "f.txt"), "base\n")
        self.commit_all(repo)
        self.git(repo, "checkout", "-q", "-b", "other")
        write(os.path.join(repo, "f.txt"), "other\n")
        self.commit_all(repo, "other")
        self.git(repo, "checkout", "-q", "main")
        write(os.path.join(repo, "f.txt"), "main\n")
        self.commit_all(repo, "main")
        self.git(repo, "merge", "other", check=False)
        self.assertIn("UU", self.git(repo, "status", "--porcelain"))
        before = self.snapshot(repo)
        meter = os.path.join(self.tmp, "m.json")
        rc, res, err = self.sync(repo, "--meter", meter, expect=None)
        self.assertNotEqual(rc, 0)
        self.assertIn("unmerged", err)
        self.assertFalse(os.path.exists(meter), "transport was opened")
        self.assertFalse(os.path.exists(self.worker))
        self.assertSnapshotsEqual(before, self.snapshot(repo))
        self.assertNoTempLeak()

    def test_unborn_head(self):
        repo = self.make_repo()
        write(os.path.join(repo, "a.txt"), "a\n")
        rc, _, err = self.sync(repo, expect=None)
        self.assertEqual(rc, stackfs_spike.EXIT_CAPTURE)
        self.assertIn("unborn", err)
        self.assertNotIn("Traceback", err)
        self.assertNoTempLeak()

    def test_gitlink_warning(self):
        repo = self.make_repo()
        write(os.path.join(repo, "a.txt"), "a\n")
        c = self.commit_all(repo)
        os.makedirs(os.path.join(repo, "sub"))
        self.git(repo, "update-index", "--add", "--cacheinfo", "160000,%s,sub" % c)
        self.git(repo, "commit", "-q", "-m", "gitlink")
        write(os.path.join(repo, "a.txt"), "changed\n")
        self.seed(repo)
        _, res, _ = self.sync(repo)
        self.assertTrue(any("gitlink sub" in w for w in res["warnings"]))
        tree = subprocess.run(["git", "--git-dir", os.path.join(self.worker, "mirror.git"), "ls-tree",
                               res["commit"], "sub"], stdout=subprocess.PIPE, check=True).stdout.decode()
        self.assertIn("160000 commit %s" % c, tree)

    def test_sparse_checkout_out_of_cone_present(self):
        repo = self.make_repo()
        write(os.path.join(repo, "in/x.txt"), "x\n")
        write(os.path.join(repo, "out/y.txt"), "y\n")
        write(os.path.join(repo, "top.txt"), "t\n")
        self.commit_all(repo)
        self.git(repo, "sparse-checkout", "set", "--cone", "in")
        self.assertFalse(os.path.exists(os.path.join(repo, "out/y.txt")))
        write(os.path.join(repo, "in/x.txt"), "x changed\n")
        self.seed(repo)
        _, res, _ = self.sync(repo)
        self.assertEqual(read(os.path.join(res["run_dir"], "out/y.txt")), b"y\n")
        self.assertEqual(read(os.path.join(res["run_dir"], "in/x.txt")), b"x changed\n")
        self.assertEqual(tree_view(res["run_dir"]), expected_view(repo))

    def test_funny_file_names_round_trip(self):
        repo = self.make_repo()
        write(os.path.join(repo, "[x].txt"), "bracket\n")
        write(os.path.join(repo, "a*b"), "star\n")
        self.commit_all(repo)
        write(os.path.join(repo, "[x].txt"), "bracket changed\n")
        write(os.path.join(repo, "a*b"), "star changed\n")
        write(os.path.join(repo, "x.txt"), "would match the [x].txt glob\n")   # not opted in
        write(os.path.join(repo, "aXb"), "would match the a*b glob\n")         # not opted in
        write(os.path.join(repo, "with space.txt"), "space\n")
        write(os.path.join(repo, "ünïcödé.txt"), "unicode\n")
        write(os.path.join(repo, "q?.md"), "question\n")
        self.seed(repo)
        inc = ["with space.txt", "ünï*", "q[?].md"]
        _, res, _ = self.sync(repo, *sum((["--include", i] for i in inc), []))
        run = res["run_dir"]
        self.assertEqual(read(os.path.join(run, "[x].txt")), b"bracket changed\n")
        self.assertEqual(read(os.path.join(run, "a*b")), b"star changed\n")
        self.assertFalse(os.path.exists(os.path.join(run, "x.txt")))
        self.assertFalse(os.path.exists(os.path.join(run, "aXb")))
        self.assertEqual(tree_view(run), expected_view(repo, inc))
        self.assertEqual(len(tree_view(run)), 5)

    def test_clean_filter_aborts(self):
        repo = self.make_repo()
        write(os.path.join(repo, ".gitattributes"), "*.bin filter=lfs diff=lfs merge=lfs -text\n")
        write(os.path.join(repo, "a.txt"), "a\n")
        self.commit_all(repo)
        write(os.path.join(repo, "data.bin"), b"\1\2\3")
        before = self.snapshot(repo)
        rc, _, err = self.sync(repo, "--include", "*.bin", expect=None)
        self.assertEqual(rc, stackfs_spike.EXIT_CAPTURE)
        self.assertIn("clean filter", err)
        self.assertSnapshotsEqual(before, self.snapshot(repo))
        self.assertNoTempLeak()

    def test_missing_base_and_full_pack_fallback(self):
        repo = self.make_repo()
        self.rich_base(repo)
        write(os.path.join(repo, "src/a.txt"), "x\n")
        rc, _, err = self.sync(repo, expect=None)
        self.assertEqual(rc, stackfs_spike.EXIT_TRANSFER)
        self.assertIn("seed-base", err)
        _, res, _ = self.sync(repo, "--allow-full-pack")
        self.assertTrue(res["worker"]["used_full_pack"])
        self.assertEqual(res["pack_mode"], "full")
        self.assertEqual(tree_view(res["run_dir"]), expected_view(repo))

    def test_split_index_aborts_without_writing(self):
        repo = self.make_repo()
        write(os.path.join(repo, "a.txt"), "a\n")
        self.commit_all(repo)
        self.git(repo, "update-index", "--split-index")
        write(os.path.join(repo, "b.txt"), "b\n")
        self.git(repo, "add", "b.txt")
        self.assertTrue([f for f in os.listdir(os.path.join(repo, ".git")) if f.startswith("sharedindex.")])
        # filesystem-only snapshot: a git read of a split index would itself touch sharedindex.*
        before = (inventory(os.path.join(repo, ".git")), inventory(repo, contents=True, modes=True, skip_top=(".git",)))
        rc, _, err = self.sync(repo, expect=None)
        self.assertEqual(rc, stackfs_spike.EXIT_CAPTURE)
        self.assertIn("split index", err)
        after = (inventory(os.path.join(repo, ".git")), inventory(repo, contents=True, modes=True, skip_top=(".git",)))
        self.assertEqual(before, after)
        self.assertFalse(os.path.exists(self.worker))
        self.assertNoTempLeak()


class TestWorkerValidation(Base):
    def talk(self, payload, root=None):
        root = root or self.worker
        os.makedirs(root, exist_ok=True)
        p = subprocess.run([sys.executable, WORKER, "--root", root], input=payload,
                           stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=self.env)
        return p.returncode, [json.loads(x) for x in p.stdout.splitlines() if x.strip()]

    def hs(self, **kw):
        d = {"op": "sync", "v": 1, "object_format": "sha1", "base": "a" * 40, "commit": "b" * 40,
             "run_id": "ok-1", "need_pack": True}
        d.update(kw)
        return json.dumps(d).encode() + b"\n"

    def test_rejects_bad_input(self):
        cases = {
            "dotdot": self.hs(run_id="../x"), "slash": self.hs(run_id="a/b"), "dash": self.hs(run_id="-x"),
            "empty": self.hs(run_id=""), "long": self.hs(run_id="a" * 65), "dots": self.hs(run_id="a..b"),
            "nul": self.hs(run_id="a\u0000b"), "short_base": self.hs(base="abc"),
            "upper_base": self.hs(base="A" * 40), "bad_commit": self.hs(commit="z" * 40),
            "bad_format": self.hs(object_format="md5"), "bad_op": self.hs(op="rm"),
            "need_pack_lie": self.hs(need_pack=False), "too_long": b"{" + b" " * 5000 + b"}\n",
            "not_json": b"hello\n", "unterminated": b'{"op":"sync"', "not_object": b"[1,2]\n",
        }
        for name, payload in cases.items():
            root = os.path.join(self.tmp, "w-" + name)
            rc, msgs = self.talk(payload, root)
            self.assertEqual(rc, 1, name)
            self.assertFalse(msgs[-1]["ok"], name)
            self.assertEqual(os.listdir(root), [], "%s: worker created %s" % (name, os.listdir(root)))

    def test_rejects_commit_whose_parent_is_not_base(self):
        repo = self.make_repo()
        write(os.path.join(repo, "a.txt"), "a\n")
        base = self.commit_all(repo)
        self.seed(repo)
        write(os.path.join(repo, "a.txt"), "mid\n")
        self.commit_all(repo, "mid")
        write(os.path.join(repo, "a.txt"), "tip\n")
        tip = self.commit_all(repo, "tip")  # parent is `mid`, not base
        pack = subprocess.run(["git", "-C", repo, "pack-objects", "--thin", "--revs", "--stdout", "-q"],
                              input=("%s\n^%s\n" % (tip, base)).encode(), stdout=subprocess.PIPE, check=True).stdout
        payload = self.hs(base=base, commit=tip, run_id="evil")
        payload += struct.pack(">I", len(pack)) + pack + struct.pack(">I", 0)
        rc, msgs = self.talk(payload)
        self.assertEqual(rc, 1)
        self.assertIn("not the claimed base", msgs[-1]["error"])
        self.assertFalse(os.path.exists(os.path.join(self.worker, "runs", "evil")))

    def test_rejects_existing_run_id(self):
        repo = self.make_repo()
        write(os.path.join(repo, "a.txt"), "a\n")
        self.commit_all(repo)
        self.seed(repo)
        self.sync(repo, "--run-id", "dup")
        rc, _, err = self.sync(repo, "--run-id", "dup", expect=None)
        self.assertEqual(rc, stackfs_spike.EXIT_TRANSFER)
        self.assertIn("already exists", err)


class TestGitBehaviourEvidence(Base):
    """Pin down the git behaviours the design works around.  If one of these
    starts failing, git changed and the corresponding workaround can be
    revisited (see README "Findings")."""

    def test_write_tree_via_alternates_freshens_real_pack(self):
        repo = self.make_repo()
        write(os.path.join(repo, "a.txt"), "a\n")
        self.commit_all(repo)
        self.git(repo, "gc", "-q")
        pack = [os.path.join(repo, ".git/objects/pack", f) for f in os.listdir(os.path.join(repo, ".git/objects/pack"))
                if f.endswith(".pack")][0]
        old = os.stat(pack).st_mtime_ns
        os.utime(pack, ns=(old - 10**10, old - 10**10))
        old = os.stat(pack).st_mtime_ns
        priv = os.path.join(self.tmp, "priv")
        os.makedirs(priv)
        idx = os.path.join(self.tmp, "idx")
        env = dict(self.env, GIT_INDEX_FILE=idx, GIT_OBJECT_DIRECTORY=priv,
                   GIT_ALTERNATE_OBJECT_DIRECTORIES=os.path.join(repo, ".git/objects"))
        subprocess.run(["git", "-C", repo, "read-tree", "HEAD"], env=env, check=True)
        subprocess.run(["git", "-C", repo, "update-index", "--force-remove", "a.txt"], env=env, check=True)
        subprocess.run(["git", "-C", repo, "add", "a.txt"], env=env, check=True)  # blob already exists in pack
        self.assertNotEqual(os.stat(pack).st_mtime_ns, old, "git no longer freshens alternates on write")

    def test_reading_split_index_touches_sharedindex(self):
        repo = self.make_repo()
        write(os.path.join(repo, "a.txt"), "a\n")
        self.commit_all(repo)
        self.git(repo, "update-index", "--split-index")
        shared = [os.path.join(repo, ".git", f) for f in os.listdir(os.path.join(repo, ".git"))
                  if f.startswith("sharedindex.")]
        for s in shared:
            os.utime(s, ns=(10**18, 10**18))
        before = {s: os.stat(s).st_mtime_ns for s in shared}
        copy = os.path.join(self.tmp, "idx")
        shutil.copyfile(os.path.join(repo, ".git/index"), copy)
        subprocess.run(["git", "-C", repo, "-c", "core.splitIndex=false", "ls-files"],
                       env=dict(self.env, GIT_INDEX_FILE=copy, GIT_OPTIONAL_LOCKS="0"), check=True,
                       stdout=subprocess.DEVNULL)
        after = {s: os.stat(s).st_mtime_ns for s in shared}
        self.assertNotEqual(before, after, "git no longer freshens sharedindex.* on read")


class TestPackaging(unittest.TestCase):
    """Read-only checks against the real repo's packaging metadata."""

    def test_npm_package_cannot_contain_spikes(self):
        with open(os.path.join(REPO_ROOT, "npm", "package.json")) as f:
            pkg = json.load(f)
        self.assertIn("files", pkg)
        for f in pkg["files"]:
            self.assertFalse(f.startswith("spikes") or f.startswith(".."), f)
        # the npm package root is npm/, a sibling of spikes/: it cannot reach it
        self.assertFalse(os.path.exists(os.path.join(REPO_ROOT, "npm", "spikes")))
        npm = shutil.which("npm")
        if npm:
            p = subprocess.run([npm, "pack", "--dry-run", "--json", "--ignore-scripts", "--offline"],
                               cwd=os.path.join(REPO_ROOT, "npm"), stdout=subprocess.PIPE, stderr=subprocess.PIPE)
            if p.returncode == 0:
                files = [f["path"] for f in json.loads(p.stdout)[0]["files"]]
                self.assertFalse([f for f in files if "spikes" in f], files)

    def test_cargo_publish_false(self):
        with open(os.path.join(REPO_ROOT, "Cargo.toml")) as f:
            toml = f.read()
        self.assertRegex(toml, r"(?m)^publish\s*=\s*false\s*$")

    @unittest.expectedFailure
    def test_cargo_package_list_excludes_spikes(self):
        """KNOWN FAILURE until Cargo.toml gains `exclude = ["spikes/"]` (owned by another PR).
        `publish = false` stops crates.io uploads, but `cargo package` still lists spikes/."""
        cargo = shutil.which("cargo")
        if not cargo:
            self.skipTest("cargo not installed")
        # Lists files only (no build); kept low-priority and narrow on a shared machine.
        p = subprocess.run(["nice", "-n", "10", cargo, "package", "--list", "--allow-dirty", "--offline", "--locked"],
                           cwd=REPO_ROOT, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                           env=dict(os.environ, CARGO_BUILD_JOBS="2"))
        if p.returncode != 0:
            self.skipTest("cargo package --list failed offline: %s" % p.stderr.decode()[-300:])
        listed = [ln for ln in p.stdout.decode().splitlines() if ln.startswith("spikes/")]
        sys.stderr.write("\n[packaging] cargo package --list includes %d spikes/ path(s), e.g. %s\n"
                         % (len(listed), listed[:3]))
        self.assertEqual(listed, [])


if __name__ == "__main__":
    unittest.main()
