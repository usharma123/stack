"""Regression tests for review round 2 (R1-R7, T1).  T2 strengthens Base.snapshot
in test_acceptance.py.  Run with the rest:  python3 -m unittest -v
"""
import json
import os
import subprocess
import sys
import unittest
import uuid
from unittest import mock

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)

import stackfs_spike  # noqa: E402
from test_acceptance import WORKER, Base, read, write  # noqa: E402
from test_hardening import RawWorker, all_files_contain  # noqa: E402
from viewlib import expected_view, inventory, tree_view  # noqa: E402

COMMANDS = ("dry-run", "seed", "sync")


class Cmds(Base):
    def run_cmd(self, which, repo, expect=0, extra=()):
        if which == "dry-run":
            return self.cli("capture", "--dry-run", "--repo", repo, *extra, expect=expect)
        if which == "seed":
            return self.cli("seed-base", "--repo", repo, "--worker-root", self.worker, expect=expect)
        return self.cli("sync", "--repo", repo, "--worker-root", self.worker, *extra, expect=expect)


class TestR1HooksAndConfigWriters(Cmds):
    HOOKS = ("post-index-change", "reference-transaction", "post-checkout", "pre-commit", "post-commit",
             "fsmonitor-watchman", "pre-auto-gc", "post-rewrite")

    def install_hooks(self, common, marker):
        d = os.path.join(common, "hooks")
        os.makedirs(d, exist_ok=True)
        for h in self.HOOKS:
            write(os.path.join(d, h), "#!/bin/sh\necho %s >> %s\n" % (h, marker), 0o755)

    def _check(self, wt, common):
        marker = os.path.join(self.tmp, "hook-marker")
        self.install_hooks(common, marker)
        before = self.snapshot(wt)
        for which in COMMANDS:
            self.run_cmd(which, wt)
        self.assertFalse(os.path.exists(marker), read(marker) if os.path.exists(marker) else "")
        self.assertSnapshotsEqual(before, self.snapshot(wt))

    def test_hooks_never_run_normal_clone(self):
        repo = self.make_repo()
        self.rich_base(repo)
        self.rich_mutate(repo)
        self._check(repo, os.path.join(repo, ".git"))

    def test_hooks_never_run_linked_worktree(self):
        main = self.make_repo("main")
        self.rich_base(main)
        wt = os.path.join(self.tmp, "linked")
        self.git(main, "worktree", "add", "-q", "-b", "feature", wt)
        self.rich_mutate(wt)
        self._check(wt, os.path.join(main, ".git"))

    def test_repo_config_writers_are_inert(self):
        repo = self.make_repo()
        self.rich_base(repo)
        self.rich_mutate(repo)
        marker = os.path.join(self.tmp, "fsmonitor-marker")
        fsm = os.path.join(self.tmp, "fsmonitor.sh")
        write(fsm, "#!/bin/sh\necho ran >> %s\n" % marker, 0o755)
        for k, v in (("core.fsmonitor", fsm), ("core.untrackedCache", "true"), ("feature.manyFiles", "true"),
                     ("index.version", "4"), ("index.skipHash", "true"), ("index.threads", "4"),
                     ("core.commitGraph", "true"), ("gc.writeCommitGraph", "true"), ("fetch.writeCommitGraph", "true"),
                     ("core.multiPackIndex", "true"), ("maintenance.auto", "true"), ("maintenance.strategy", "incremental"),
                     ("gc.auto", "1"), ("gc.autoPackLimit", "1"), ("pack.writeBitmaps", "true"),
                     ("repack.writeBitmaps", "true"), ("core.splitIndex", "true"), ("core.preloadIndex", "true")):
            self.git(repo, "config", k, v)
        before = self.snapshot(repo)
        for which in COMMANDS:
            self.run_cmd(which, repo, extra=self.INCLUDES if which != "seed" else ())
        self.assertFalse(os.path.exists(marker))
        self.assertSnapshotsEqual(before, self.snapshot(repo))


class TestR2TempPlacement(Cmds):
    def test_tmpdir_inside_repo_refused_before_any_write(self):
        repo = self.make_repo()
        write(os.path.join(repo, "a.txt"), "a\n")
        self.commit_all(repo)
        write(os.path.join(repo, "a.txt"), "a2\n")
        gitdir = os.path.join(repo, ".git")
        link = os.path.join(self.tmp, "link-to-git")
        os.symlink(gitdir, link)
        for tmpdir in (gitdir, repo, os.path.join(gitdir, "objects"), link):
            before = (inventory(gitdir, contents=True, modes=True, ctime=True),
                      inventory(repo, contents=True, modes=True, ctime=True, skip_top=(".git",)))
            for which in COMMANDS:
                old = self.cap_tmp
                self.cap_tmp = tmpdir  # cli() exports TMPDIR=self.cap_tmp
                try:
                    rc, _, err = self.run_cmd(which, repo, expect=None)
                finally:
                    self.cap_tmp = old
                self.assertEqual(rc, stackfs_spike.EXIT_CAPTURE, (tmpdir, which, err))
                self.assertIn("temp", err.lower(), (tmpdir, which))
            after = (inventory(gitdir, contents=True, modes=True, ctime=True),
                     inventory(repo, contents=True, modes=True, ctime=True, skip_top=(".git",)))
            self.assertEqual(before, after, tmpdir)
        self.assertFalse(os.path.exists(self.worker))


class TestR3ConcurrentChange(Base):
    def capture_inprocess(self, repo, includes, hook):
        with mock.patch.dict(os.environ, {"TMPDIR": self.cap_tmp}), mock.patch.object(stackfs_spike, "READ_HOOK", hook):
            return stackfs_spike.capture(repo, includes)

    def test_symlinked_parent_dir_kept_as_symlink(self):
        repo = self.make_repo()
        canary = "CANARY_R3_" + uuid.uuid4().hex
        write(os.path.join(repo, "a.txt"), "a\n")
        self.commit_all(repo)
        outside = os.path.join(self.tmp, "outside")
        write(os.path.join(outside, "notes.txt"), canary)
        os.symlink(outside, os.path.join(repo, "linkdir"))
        self.seed(repo)
        _, res, _ = self.sync(repo, "--include", "**")
        run = res["run_dir"]
        self.assertTrue(os.path.islink(os.path.join(run, "linkdir")))
        self.assertEqual(all_files_contain(run, canary.encode()), [])

    def test_parent_swapped_for_symlink_is_refused(self):
        repo = self.make_repo()
        write(os.path.join(repo, "sub/f.txt"), "tracked\n")
        self.commit_all(repo)
        write(os.path.join(repo, "sub/f.txt"), "edited\n")
        evil = os.path.join(self.tmp, "evil")
        write(os.path.join(evil, "f.txt"), "SWAPPED " + uuid.uuid4().hex)

        def hook(stage, rel):
            if stage == "before_open" and rel == "sub/f.txt":
                os.rename(os.path.join(repo, "sub"), os.path.join(self.tmp, "sub-moved"))
                os.symlink(evil, os.path.join(repo, "sub"))

        with self.assertRaises(stackfs_spike.StackfsError) as cm:
            self.capture_inprocess(repo, (), hook)
        self.assertIn("symlink", str(cm.exception))
        self.assertNoTempLeak()

    def test_file_changed_during_read_is_refused(self):
        repo = self.make_repo()
        write(os.path.join(repo, "f.txt"), "tracked\n")
        self.commit_all(repo)
        write(os.path.join(repo, "f.txt"), "edited\n")

        def hook(stage, rel):
            if stage == "after_read" and rel == "f.txt":
                with open(os.path.join(repo, "f.txt"), "a") as f:
                    f.write("more\n")

        with self.assertRaises(stackfs_spike.StackfsError) as cm:
            self.capture_inprocess(repo, (), hook)
        self.assertIn("changed during capture", str(cm.exception))
        self.assertNoTempLeak()


class TestR4R6Worker(RawWorker):
    def test_dir_component_case_collision_refused_by_worker(self):
        repo, base = self.seeded_repo()
        probe = os.path.join(self.tmp, "CaseProbe")
        write(probe, "x")
        if not os.path.exists(os.path.join(self.tmp, "caseprobe")):
            self.skipTest("case-sensitive filesystem")
        ta = self.tree(repo, [("100644", "a", self.blob(repo, b"a\n"))])
        tb = self.tree(repo, [("100644", "b", self.blob(repo, b"b\n"))])
        tip = self.commit(repo, self.tree(repo, [("40000", "Dir", ta), ("40000", "dir", tb)]), base)
        packs = self.mirror_packs()
        pack = self.pack(repo, revs="%s\n^%s\n" % (tip, base))
        rc, msgs, _ = self.talk(self.hs(base=base, commit=tip, run_id="dircase") + self.framed(pack))
        self.assertEqual(rc, 1, msgs)
        self.assertIn("does not match", msgs[-1]["error"])
        self.assertFalse(os.path.exists(os.path.join(self.worker, "runs", "dircase")))
        # R6: a failure after migration leaves nothing new behind
        self.assertEqual(self.mirror_packs(), packs)
        self.assertNotEqual(subprocess.run(["git", "--git-dir", os.path.join(self.worker, "mirror.git"),
                                            "cat-file", "-e", tip]).returncode, 0)

    def test_run_id_must_be_a_valid_ref_component_before_any_pack(self):
        repo, base = self.seeded_repo()
        write(os.path.join(repo, "a.txt"), "a2\n")
        tip = self.commit_all(repo, "tip")
        pack = self.pack(repo, revs="%s\n^%s\n" % (tip, base))
        for rid in ("release.lock", "a.lock", "x.", "a@{b"):
            packs = self.mirror_packs()
            rc, msgs, _ = self.talk(self.hs(base=base, commit=tip, run_id=rid) + self.framed(pack))
            self.assertEqual(rc, 1, rid)
            self.assertEqual(len(msgs), 1, rid)  # refused at the handshake: no ack, no pack accepted
            self.assertFalse(msgs[0]["ok"], rid)
            self.assertEqual(self.mirror_packs(), packs, rid)
        self.assertIsNone(stackfs_spike.validate_run_id("release.lock"))

    def test_client_refuses_ref_invalid_run_id(self):
        repo = self.make_repo()
        write(os.path.join(repo, "a.txt"), "a\n")
        self.commit_all(repo)
        rc, _, err = self.sync(repo, "--run-id", "release.lock", expect=None)
        self.assertNotEqual(rc, 0)
        self.assertIn("run-id", err)
        self.assertFalse(os.path.exists(self.worker))

    def test_invalid_handshake_creates_no_worker_root(self):
        root = os.path.join(self.tmp, "never")
        p = subprocess.run([sys.executable, WORKER, "--root", root], input=b"not json\n",
                           stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=self.env)
        self.assertEqual(p.returncode, 1)
        self.assertFalse(os.path.exists(root))


class TestR4ClientCollisions(Base):
    def _collide(self, entries):
        repo = self.make_repo()
        write(os.path.join(repo, "base.txt"), "b\n")
        self.commit_all(repo)
        blob = self.git(repo, "hash-object", "-w", "--stdin", input=b"x\n").strip()
        info = "".join("100644 %s\t%s\0" % (blob, p) for p in entries).encode()
        subprocess.run(["git", "-C", repo, "-c", "core.ignoreCase=false", "update-index", "--add", "-z",
                        "--index-info"], input=info, env=self.env, check=True)
        # e.g. a commit made on Linux; on this machine the names land on the same disk entry
        self.git(repo, "-c", "core.ignoreCase=false", "commit", "-q", "-m", "colliding names")
        for p in entries:
            write(os.path.join(repo, p), "x\n")
        write(os.path.join(repo, "base.txt"), "edited\n")
        rc, _, err = self.cli("capture", "--dry-run", "--repo", repo, expect=None)
        self.assertEqual(rc, stackfs_spike.EXIT_CAPTURE, err)
        self.assertIn("collide", err)
        self.assertNoTempLeak()

    def test_client_refuses_case_collision_file(self):
        self._collide(["SAME", "same"])

    def test_client_refuses_case_collision_dir(self):
        self._collide(["Dir/a", "dir/b"])

    def test_client_refuses_nfc_collision(self):
        self._collide(["café", "café"])


class TestR5Conversion(Base):
    def test_autocrlf_refused(self):
        for value in ("true", "input"):
            repo = self.make_repo("r-" + value)
            write(os.path.join(repo, "f.txt"), "one\n")
            self.commit_all(repo)
            self.git(repo, "config", "core.autocrlf", value)
            write(os.path.join(repo, "f.txt"), b"new\r\n")
            before = self.snapshot(repo)
            rc, _, err = self.cli("capture", "--dry-run", "--repo", repo, expect=None)
            self.assertEqual(rc, stackfs_spike.EXIT_CAPTURE, err)
            self.assertIn("autocrlf", err)
            self.assertSnapshotsEqual(before, self.snapshot(repo))
        self.assertNoTempLeak()

    def test_ident_and_working_tree_encoding_refused(self):
        for attr in ("ident", "working-tree-encoding=ISO-8859-1"):
            repo = self.make_repo("r-" + attr.split("=")[0])
            write(os.path.join(repo, ".gitattributes"), "*.txt %s\n" % attr)
            write(os.path.join(repo, "f.txt"), "one\n")
            self.commit_all(repo)
            write(os.path.join(repo, "f.txt"), "two\n")
            before = self.snapshot(repo)
            rc, _, err = self.cli("capture", "--dry-run", "--repo", repo, expect=None)
            self.assertEqual(rc, stackfs_spike.EXIT_CAPTURE, err)
            self.assertIn("conversion is not supported", err)
            self.assertIn(attr.split("=")[0], err)
            self.assertSnapshotsEqual(before, self.snapshot(repo))
        self.assertNoTempLeak()

    def test_autocrlf_false_and_attribute_route_match_git(self):
        repo = self.make_repo()
        self.git(repo, "config", "core.autocrlf", "false")
        write(os.path.join(repo, ".gitattributes"), "*.txt text eol=lf\n")
        write(os.path.join(repo, "f.txt"), "one\n")
        write(os.path.join(repo, "g.bin"), "raw\n")
        self.commit_all(repo)
        write(os.path.join(repo, "f.txt"), b"one\r\ntwo\r\n")
        write(os.path.join(repo, "g.bin"), b"raw\r\n")
        self.seed(repo)
        _, res, _ = self.sync(repo)
        mirror = os.path.join(self.worker, "mirror.git")
        for n in ("f.txt", "g.bin"):
            want = self.git(repo, "hash-object", "--path=" + n, n).strip()
            got = subprocess.run(["git", "--git-dir", mirror, "rev-parse", "%s:%s" % (res["commit"], n)],
                                 stdout=subprocess.PIPE, check=True).stdout.decode().strip()
            self.assertEqual(got, want, n)


class TestR7Minor(RawWorker, Cmds):
    def test_split_index_refused_for_every_command(self):
        repo = self.make_repo()
        write(os.path.join(repo, "a.txt"), "a\n")
        self.commit_all(repo)
        self.git(repo, "update-index", "--split-index")
        write(os.path.join(repo, "b.txt"), "b\n")
        self.git(repo, "add", "b.txt")
        gitdir = os.path.join(repo, ".git")
        before = inventory(gitdir, contents=True, modes=True, ctime=True)
        for which in COMMANDS:
            rc, _, err = self.run_cmd(which, repo, expect=None)
            self.assertEqual(rc, stackfs_spike.EXIT_CAPTURE, (which, err))
            self.assertIn("split index", err)
        self.assertEqual(inventory(gitdir, contents=True, modes=True, ctime=True), before)
        self.assertFalse(os.path.exists(self.worker))

    def test_valueless_promisor_refused(self):
        repo = self.make_repo()
        write(os.path.join(repo, "a.txt"), "a\n")
        self.commit_all(repo)
        with open(os.path.join(repo, ".git", "config"), "a") as f:
            f.write('[remote "origin"]\n\turl = /nonexistent\n\tpromisor\n')
        for which in COMMANDS:
            rc, _, err = self.run_cmd(which, repo, expect=None)
            self.assertEqual(rc, stackfs_spike.EXIT_CAPTURE, (which, err))
            self.assertIn("partial clone", err)

    def test_sha256_refused_cleanly(self):
        repo = os.path.join(self.tmp, "r256")
        subprocess.run(["git", "init", "-q", "--object-format=sha256", repo], env=self.env, check=True)
        write(os.path.join(repo, "a.txt"), "a\n")
        self.commit_all(repo)
        write(os.path.join(repo, "a.txt"), "a2\n")
        for which in COMMANDS:
            rc, _, err = self.run_cmd(which, repo, expect=None)
            self.assertEqual(rc, stackfs_spike.EXIT_CAPTURE, (which, err))
            self.assertIn("sha256", err)
            self.assertNotIn("Traceback", err)
        hs = json.dumps({"op": "seed", "v": 1, "object_format": "sha256", "base": "a" * 64}).encode() + b"\n"
        root = os.path.join(self.tmp, "w256")
        rc, msgs, err = self.talk(hs, root)
        self.assertEqual(rc, 1)
        self.assertIn("sha256", msgs[-1]["error"])
        self.assertFalse(os.path.exists(os.path.join(root, "mirror.git")))

    def test_newline_names_include_deny_round_trip(self):
        repo = self.make_repo()
        canary = "CANARY_NL_" + uuid.uuid4().hex
        write(os.path.join(repo, "line1\nline2.txt"), "v1\n")
        self.commit_all(repo)
        write(os.path.join(repo, "line1\nline2.txt"), "v2\n")
        write(os.path.join(repo, "notes"), "notes\n")
        write(os.path.join(repo, "notes\n"), "notes with newline\n")
        write(os.path.join(repo, "new\nfile.txt"), "new\n")
        write(os.path.join(repo, ".env\n"), canary)
        write(os.path.join(repo, "d\nir/.env"), canary)
        self.seed(repo)
        _, res, _ = self.sync(repo, "--include", "notes", "--include", "new*", "--include", "**/.env*",
                              "--include", ".env*")
        run = res["run_dir"]
        self.assertEqual(read(os.path.join(run, "line1\nline2.txt")), b"v2\n")
        self.assertEqual(read(os.path.join(run, "new\nfile.txt")), b"new\n")
        self.assertEqual(read(os.path.join(run, "notes")), b"notes\n")
        self.assertFalse(os.path.lexists(os.path.join(run, "notes\n")))  # --include notes is a full match
        self.assertIn("notes\n", res["skipped_untracked"])
        self.assertEqual(all_files_contain(run, canary.encode()), [])
        denied = {e["path"] for e in res["excluded_by_deny"]}
        self.assertEqual(denied, {".env\n", "d\nir/.env"})
        self.assertIsNone(stackfs_spike.Includes(["notes"]).match("notes\n") or None)

    def test_skip_worktree_symlink_drift_warns(self):
        repo = self.make_repo()
        write(os.path.join(repo, "t.txt"), "t\n")
        os.symlink("t.txt", os.path.join(repo, "ln"))
        self.commit_all(repo)
        self.git(repo, "update-index", "--skip-worktree", "ln")
        os.unlink(os.path.join(repo, "ln"))
        os.symlink("elsewhere", os.path.join(repo, "ln"))
        self.seed(repo)
        _, res, _ = self.sync(repo)
        self.assertEqual(os.readlink(os.path.join(res["run_dir"], "ln")), "t.txt")
        self.assertTrue(any("skip-worktree" in w and "ln" in w for w in res["warnings"]))


class TestT1FinalDenyInvariant(Base):
    def test_final_invariant_aborts_if_early_pass_misses(self):
        repo = self.make_repo()
        write(os.path.join(repo, ".env"), "OLD\n")
        write(os.path.join(repo, "a.txt"), "a\n")
        self.commit_all(repo)
        write(os.path.join(repo, ".env"), "NEW " + uuid.uuid4().hex)
        real = stackfs_spike.deny_rule
        seen = set()

        def flaky(path):  # simulate an early-pass miss: first look at each path says "allowed"
            if path not in seen:
                seen.add(path)
                return None
            return real(path)

        with mock.patch.dict(os.environ, {"TMPDIR": self.cap_tmp}), mock.patch.object(stackfs_spike, "deny_rule", flaky):
            with self.assertRaises(stackfs_spike.StackfsError) as cm:
                stackfs_spike.capture(repo)
        self.assertIn("deny", str(cm.exception).lower())
        self.assertNoTempLeak()


if __name__ == "__main__":
    unittest.main()
