"""Regression tests for review round 1 (B1-B4, F1-F2, W1-W6).

Run from this directory together with the rest:  python3 -m unittest -v
"""
import json
import os
import shutil
import stat
import struct
import subprocess
import sys
import unittest
import uuid

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)

import stackfs_spike  # noqa: E402
from test_acceptance import WORKER, Base, frames_after_handshake, inflate_pack, read, write  # noqa: E402
from viewlib import expected_view, inventory, tree_view  # noqa: E402


def all_files_contain(root, needle):
    hits = []
    for dirpath, _, files in os.walk(root):
        for f in files:
            p = os.path.join(dirpath, f)
            if not os.path.islink(p) and needle in read(p):
                hits.append(p)
    return hits


class RawWorker(Base):
    """Helpers to speak the worker protocol directly with crafted packs."""

    def talk(self, payload, root=None):
        root = root or self.worker
        os.makedirs(root, exist_ok=True)
        p = subprocess.run([sys.executable, WORKER, "--root", root], input=payload,
                           stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=self.env)
        msgs = []
        for ln in p.stdout.splitlines():
            if ln.strip():
                msgs.append(json.loads(ln))
        return p.returncode, msgs, p.stderr.decode()

    def hs(self, **kw):
        d = {"op": "sync", "v": 1, "object_format": "sha1", "base": "a" * 40, "commit": "b" * 40,
             "run_id": "ok-1", "need_pack": True}
        d.update(kw)
        return json.dumps(d).encode() + b"\n"

    @staticmethod
    def framed(pack, terminate=True):
        out = b""
        for i in range(0, len(pack), 1 << 16):
            chunk = pack[i:i + (1 << 16)]
            out += struct.pack(">I", len(chunk)) + chunk
        return out + (struct.pack(">I", 0) if terminate else b"")

    def seeded_repo(self):
        repo = self.make_repo()
        write(os.path.join(repo, "a.txt"), "a\n")
        write(os.path.join(repo, "d/b.txt"), "b\n")
        base = self.commit_all(repo)
        self.seed(repo)
        return repo, base

    def blob(self, repo, data):
        return self.git(repo, "hash-object", "-w", "--stdin", input=data).strip()

    def tree(self, repo, entries):
        """entries: [(mode, name, oid)] written verbatim (no sorting/validation)."""
        data = b"".join(m.encode() + b" " + n.encode() + b"\0" + bytes.fromhex(o) for m, n, o in entries)
        return stackfs_spike.write_loose(os.path.join(repo, ".git/objects"), b"tree", data, "sha1")

    def commit(self, repo, tree, parent):
        return self.git(repo, "commit-tree", tree, "-p", parent, "-m", "crafted").strip()

    def pack(self, repo, revs=None, objects=None, thin=True):
        if revs is not None:
            args, inp = ["--revs"] + (["--thin"] if thin else []), revs
        else:
            args, inp = [], "\n".join(objects) + "\n"
        return subprocess.run(["git", "-C", repo, "pack-objects", "--stdout", "-q", *args], input=inp.encode(),
                              stdout=subprocess.PIPE, check=True, env=self.env).stdout

    def mirror_packs(self):
        d = os.path.join(self.worker, "mirror.git", "objects", "pack")
        return sorted(os.listdir(d)) if os.path.isdir(d) else []

    def mirror_objects_inventory(self):
        return inventory(os.path.join(self.worker, "mirror.git", "objects"))


class TestB1QuotedPaths(Base):
    NAMES = ['".env"', '"literal-start', 'back\\slash', 'tab\tname', '"lead', 'trail"', 'sub/"q"']

    def test_quoted_names_cannot_bypass_deny_or_break_capture(self):
        repo = self.make_repo()
        canary = "CANARY_B1_" + uuid.uuid4().hex
        write(os.path.join(repo, "base.txt"), "base\n")
        write(os.path.join(repo, '"tracked"'), "tracked v1\n")
        write(os.path.join(repo, "tab\ttracked"), "tab tracked v1\n")
        self.commit_all(repo)
        write(os.path.join(repo, '"tracked"'), "tracked v2\n")
        write(os.path.join(repo, "tab\ttracked"), "tab tracked v2\n")
        write(os.path.join(repo, ".env"), "TOKEN=%s\n" % canary)
        contents = {}
        for i, n in enumerate(self.NAMES):
            contents[n] = ("decoy %d for %r\n" % (i, n)).encode()
            write(os.path.join(repo, n), contents[n])
        self.seed(repo)
        tap = os.path.join(self.tmp, "tap")
        _, res, _ = self.sync(repo, "--include", "**", "--tap-dir", tap)
        run = res["run_dir"]
        for n, data in contents.items():
            self.assertEqual(read(os.path.join(run, n)), data, n)
        self.assertEqual(read(os.path.join(run, '"tracked"')), b"tracked v2\n")
        self.assertEqual(read(os.path.join(run, "tab\ttracked")), b"tab tracked v2\n")
        self.assertEqual({e["path"]: e["rule"] for e in res["excluded_by_deny"]}, {".env": ".env"})
        c = canary.encode()
        self.assertEqual(all_files_contain(run, c), [])
        tx = read(os.path.join(tap, "tx.bin"))
        self.assertNotIn(c, tx)
        self.assertNotIn(c, read(os.path.join(tap, "rx.bin")))
        objs = inflate_pack(frames_after_handshake(tx))
        self.assertGreater(len(objs), 0)
        self.assertEqual([o for o in objs if c in o], [])
        self.assertEqual(tree_view(run), expected_view(repo, ["**"]))


class TestB2NoFreshenOnRepeat(Base):
    def _freeze(self, objdir, ns):
        for dirpath, _, files in os.walk(objdir):
            for f in files:
                os.utime(os.path.join(dirpath, f), ns=(ns, ns))

    def test_repeat_capture_does_not_freshen_existing_objects(self):
        repo = self.make_repo()
        write(os.path.join(repo, "a.txt"), "a\n")
        write(os.path.join(repo, "d/b.txt"), "b\n")
        self.commit_all(repo)
        write(os.path.join(repo, "d/b.txt"), "b edited\n")
        self.seed(repo)
        _, res, _ = self.sync(repo)
        mirror = os.path.join(self.worker, "mirror.git")
        self.git(repo, "fetch", "-q", mirror, "refs/stackfs/runs/%s:refs/heads/synth" % res["run_id"])
        self.assertEqual(self.git(repo, "rev-parse", "synth").strip(), res["commit"])
        gitdir = os.path.join(repo, ".git")
        for phase in ("loose", "packed"):
            if phase == "packed":
                self.git(repo, "gc", "-q")
            self._freeze(os.path.join(gitdir, "objects"), 10**18)
            before = inventory(gitdir)
            _, dry, _ = self.cli("capture", "--dry-run", "--repo", repo)
            self.assertEqual(dry["commit"], res["commit"])  # blob, tree and commit all pre-exist
            self.assertEqual(inventory(gitdir), before, phase + ": dry-run freshened/wrote objects")
            self.sync(repo)
            self.assertEqual(inventory(gitdir), before, phase + ": sync freshened/wrote objects")
            self.assertNoTempLeak()

    def test_python_commit_matches_commit_tree(self):
        repo = self.make_repo()
        write(os.path.join(repo, "a.txt"), "a\n")
        base = self.commit_all(repo)
        tree = self.git(repo, "rev-parse", base + "^{tree}").strip()
        env = dict(self.env, **stackfs_spike.SYNTH_IDENT)
        want = subprocess.run(["git", "-C", repo, "commit-tree", "--no-gpg-sign", "-p", base, "-m",
                               "stackfs capture", tree], env=env, stdout=subprocess.PIPE, check=True).stdout.decode().strip()
        oid, _ = stackfs_spike.synthetic_commit(tree, base, "sha1")
        self.assertEqual(oid, want)


class TestB3CallerEnv(Base):
    def test_caller_trace_env_and_trace2_config_do_not_write(self):
        repo = self.make_repo()
        write(os.path.join(repo, "a.txt"), "a\n")
        self.commit_all(repo)
        write(os.path.join(repo, "a.txt"), "a2\n")
        gitdir = os.path.join(repo, ".git")
        gcfg = os.path.join(self.tmp, "gcfg")
        write(gcfg, "[trace2]\n\tnormalTarget = %s/t2cfg-normal\n\teventTarget = %s/t2cfg-event\n"
                    "\tperfTarget = %s/t2cfg-perf\n" % (gitdir, gitdir, gitdir))
        extra = {k: os.path.join(gitdir, k.lower()) for k in
                 ("GIT_TRACE", "GIT_TRACE2", "GIT_TRACE2_EVENT", "GIT_TRACE2_PERF", "GIT_TRACE_PACKET",
                  "GIT_TRACE_PERFORMANCE", "GIT_TRACE_SETUP", "GIT_TRACE_PACK_ACCESS")}
        extra["GIT_CONFIG_GLOBAL"] = gcfg
        before = self.snapshot(repo)
        old = self.env
        self.env = dict(old, **extra)
        try:
            self.cli("capture", "--dry-run", "--repo", repo)
            self.seed(repo)
            self.sync(repo)
        finally:
            self.env = old
        leaked = [f for f in os.listdir(gitdir) if f.startswith(("git_trace", "t2cfg"))]
        self.assertEqual(leaked, [])
        self.assertSnapshotsEqual(before, self.snapshot(repo))

    def test_caller_git_dir_and_index_are_ignored(self):
        repo = self.make_repo("repo")
        write(os.path.join(repo, "a.txt"), "a\n")
        base = self.commit_all(repo)
        write(os.path.join(repo, "a.txt"), "a2\n")
        other = self.make_repo("other")
        write(os.path.join(other, "o.txt"), "o\n")
        self.commit_all(other)
        write(os.path.join(other, "o.txt"), "o2\n")
        other_before = self.snapshot(other)
        before = self.snapshot(repo)
        old = self.env
        self.env = dict(old, GIT_DIR=os.path.join(other, ".git"), GIT_WORK_TREE=other,
                        GIT_INDEX_FILE=os.path.join(other, ".git", "index"),
                        GIT_OBJECT_DIRECTORY=os.path.join(other, ".git", "objects"))
        try:
            _, dry, _ = self.cli("capture", "--dry-run", "--repo", repo)
        finally:
            self.env = old
        self.assertEqual(dry["base"], base)
        self.assertEqual([(e["status"], e["path"]) for e in dry["would_send"]], [("M", "a.txt")])
        self.assertSnapshotsEqual(other_before, self.snapshot(other))
        self.assertSnapshotsEqual(before, self.snapshot(repo))


class TestB4PartialClone(Base):
    def test_partial_clone_refused_without_lazy_fetch(self):
        server = self.make_repo("server")
        write(os.path.join(server, "in/x.txt"), "x\n")
        write(os.path.join(server, "out/y.txt"), "y\n")
        self.commit_all(server)
        self.git(server, "config", "uploadpack.allowFilter", "true")
        pc = os.path.join(self.tmp, "pc")
        subprocess.run(["git", "clone", "-q", "--no-checkout", "--filter=blob:none", "file://" + server, pc],
                       env=self.env, check=True)
        self.git(pc, "sparse-checkout", "set", "--cone", "in")
        self.git(pc, "checkout", "-q", "main")
        gitdir = os.path.join(pc, ".git")
        before = inventory(gitdir)
        packs = sorted(os.listdir(os.path.join(gitdir, "objects", "pack")))
        for args in (("seed-base", "--repo", pc, "--worker-root", self.worker),
                     ("capture", "--dry-run", "--repo", pc),
                     ("sync", "--repo", pc, "--worker-root", self.worker)):
            rc, _, err = self.cli(*args, expect=None)
            self.assertEqual(rc, stackfs_spike.EXIT_CAPTURE, err)
            self.assertIn("partial clone", err)
            self.assertEqual(sorted(os.listdir(os.path.join(gitdir, "objects", "pack"))), packs)
        self.assertEqual(inventory(gitdir), before)
        self.assertFalse(os.path.exists(self.worker))
        self.assertNoTempLeak()


class TestF1IndexFlags(Base):
    def test_assume_unchanged_edit_is_captured_with_warning(self):
        repo = self.make_repo()
        write(os.path.join(repo, "f.txt"), "base\n")
        write(os.path.join(repo, "g.txt"), "g\n")
        self.commit_all(repo)
        self.git(repo, "update-index", "--assume-unchanged", "f.txt")
        write(os.path.join(repo, "f.txt"), "edited under assume-unchanged\n")
        self.assertEqual(self.git(repo, "status", "--porcelain"), "")  # git itself hides it
        before = self.snapshot(repo)
        self.seed(repo)
        _, res, _ = self.sync(repo)
        self.assertTrue(res["need_pack"])
        self.assertEqual(read(os.path.join(res["run_dir"], "f.txt")), b"edited under assume-unchanged\n")
        self.assertTrue(any("assume-unchanged" in w and "f.txt" in w for w in res["warnings"]))
        self.assertSnapshotsEqual(before, self.snapshot(repo))  # the real index keeps its bit

    def test_skip_worktree_present_and_modified_warns(self):
        repo = self.make_repo()
        write(os.path.join(repo, "f.txt"), "base\n")
        self.commit_all(repo)
        self.git(repo, "update-index", "--skip-worktree", "f.txt")
        write(os.path.join(repo, "f.txt"), "local edit\n")
        self.seed(repo)
        _, res, _ = self.sync(repo)
        self.assertEqual(read(os.path.join(res["run_dir"], "f.txt")), b"base\n")  # index wins (git semantics)
        self.assertTrue(any("skip-worktree" in w and "f.txt" in w for w in res["warnings"]))


class TestF2GitSemantics(Base):
    def test_filemode_false_drops_exec_bit(self):
        repo = self.make_repo()
        self.git(repo, "config", "core.fileMode", "false")
        write(os.path.join(repo, "run.sh"), "#!/bin/sh\n")
        self.commit_all(repo)
        os.chmod(os.path.join(repo, "run.sh"), 0o755)
        write(os.path.join(repo, "run.sh"), "#!/bin/sh\necho changed\n")
        write(os.path.join(repo, "new.sh"), "#!/bin/sh\n", 0o755)
        self.seed(repo)
        _, res, _ = self.sync(repo, "--include", "new.sh")
        for n in ("run.sh", "new.sh"):
            self.assertFalse(os.stat(os.path.join(res["run_dir"], n)).st_mode & 0o111, n)
        self.assertEqual(read(os.path.join(res["run_dir"], "run.sh")), b"#!/bin/sh\necho changed\n")

    def test_eol_attribute_normalises_crlf(self):
        repo = self.make_repo()
        write(os.path.join(repo, ".gitattributes"), "*.txt text eol=lf\n")
        write(os.path.join(repo, "a.txt"), "one\ntwo\n")
        write(os.path.join(repo, "raw.bin"), b"x\r\ny\r\n")
        self.commit_all(repo)
        write(os.path.join(repo, "a.txt"), b"one\r\ntwo\r\nthree\r\n")
        write(os.path.join(repo, "new.txt"), b"n\r\n")
        write(os.path.join(repo, "raw.bin"), b"x\r\ny\r\nz\r\n")  # no text attribute: bytes kept
        self.seed(repo)
        _, res, _ = self.sync(repo, "--include", "new.txt")
        run = res["run_dir"]
        self.assertEqual(read(os.path.join(run, "a.txt")), b"one\ntwo\nthree\n")
        self.assertEqual(read(os.path.join(run, "new.txt")), b"n\n")
        self.assertEqual(read(os.path.join(run, "raw.bin")), b"x\r\ny\r\nz\r\n")
        mirror = os.path.join(self.worker, "mirror.git")
        blob = subprocess.run(["git", "--git-dir", mirror, "cat-file", "blob", res["commit"] + ":a.txt"],
                              stdout=subprocess.PIPE, check=True).stdout
        self.assertEqual(blob, b"one\ntwo\nthree\n")
        # Same object ids git itself would compute for these files.
        for n in ("a.txt", "new.txt", "raw.bin"):
            want = self.git(repo, "hash-object", n).strip()
            got = subprocess.run(["git", "--git-dir", mirror, "rev-parse", "%s:%s" % (res["commit"], n)],
                                 stdout=subprocess.PIPE, check=True).stdout.decode().strip()
            self.assertEqual(got, want, n)


class TestWorkerHardening(RawWorker):
    def test_w1_wrong_field_types_rejected_cleanly(self):
        cases = {"fmt_list": self.hs(object_format=[]), "v_true": self.hs(v=True), "v_str": self.hs(v="1"),
                 "v_float": self.hs(v=1.0), "base_int": self.hs(base=123), "need_pack_str": self.hs(need_pack="yes"),
                 "full_int": self.hs(allow_full_pack=1), "run_id_int": self.hs(run_id=5),
                 "op_none": self.hs(op=None), "op_list": self.hs(op=["sync"])}
        for name, payload in cases.items():
            root = os.path.join(self.tmp, "w-" + name)
            rc, msgs, err = self.talk(payload, root)
            self.assertEqual(rc, 1, name)
            self.assertTrue(msgs and msgs[-1]["ok"] is False, name)
            self.assertNotIn("Traceback", err, name)
            self.assertEqual(os.listdir(root), [], name)

    def test_w2_trailing_newline_in_validated_fields(self):
        for name, payload in {"run_id": self.hs(run_id="trial2\n"), "base": self.hs(base="a" * 40 + "\n"),
                              "commit": self.hs(commit="b" * 40 + "\n")}.items():
            root = os.path.join(self.tmp, "w-" + name)
            rc, msgs, _ = self.talk(payload, root)
            self.assertEqual(rc, 1, name)
            self.assertEqual(os.listdir(root), [], name)
        self.assertIsNone(stackfs_spike.RUN_ID_RE.fullmatch("trial2\n"))

    def test_w3_seed_with_incomplete_pack_is_not_pinned(self):
        repo = self.make_repo()
        write(os.path.join(repo, "a.txt"), "a\n")
        base = self.commit_all(repo)
        pack = self.pack(repo, objects=[base])  # commit only, no tree
        hs = json.dumps({"op": "seed", "v": 1, "object_format": "sha1", "base": base}).encode() + b"\n"
        rc, msgs, _ = self.talk(hs + self.framed(pack))
        self.assertEqual(rc, 1)
        self.assertFalse(msgs[-1]["ok"])
        refs = subprocess.run(["git", "--git-dir", os.path.join(self.worker, "mirror.git"), "for-each-ref"],
                              stdout=subprocess.PIPE, check=True).stdout
        self.assertEqual(refs, b"")
        self.assertEqual(self.mirror_packs(), [])
        write(os.path.join(repo, "a.txt"), "a2\n")
        rc, _, err = self.sync(repo, expect=None)
        self.assertEqual(rc, stackfs_spike.EXIT_TRANSFER)
        self.assertIn("seed-base", err)

    def test_w4_missing_terminator_installs_nothing(self):
        repo, base = self.seeded_repo()
        write(os.path.join(repo, "a.txt"), "a2\n")
        tip = self.commit_all(repo, "tip")
        before = self.mirror_objects_inventory()
        pack = self.pack(repo, revs="%s\n^%s\n" % (tip, base))
        rc, msgs, _ = self.talk(self.hs(base=base, commit=tip, run_id="noterm") + self.framed(pack, terminate=False))
        self.assertEqual(rc, 1)
        self.assertEqual(self.mirror_objects_inventory(), before)

    def test_w4_extra_unreachable_object_rejected(self):
        repo, base = self.seeded_repo()
        write(os.path.join(repo, "a.txt"), "a2\n")
        tip = self.commit_all(repo, "tip")
        extra = self.blob(repo, b"unrelated blob " + uuid.uuid4().hex.encode())
        objs = self.git(repo, "rev-list", "--objects", tip, "^" + base).split()
        objs = [o for o in objs if len(o) == 40] + [extra]
        before = self.mirror_objects_inventory()
        rc, msgs, _ = self.talk(self.hs(base=base, commit=tip, run_id="extra") + self.framed(self.pack(repo, objects=objs)))
        self.assertEqual(rc, 1, msgs)
        self.assertIn("not reachable", msgs[-1]["error"])
        self.assertEqual(self.mirror_objects_inventory(), before)
        self.assertNotEqual(subprocess.run(["git", "--git-dir", os.path.join(self.worker, "mirror.git"), "cat-file",
                                            "-e", extra]).returncode, 0)

    def test_w4_malformed_trees_rejected(self):
        repo, base = self.seeded_repo()
        b1, b2 = self.blob(repo, b"one\n"), self.blob(repo, b"two\n")
        trees = {"dotgit": [("100644", ".git", b1), ("100644", "a.txt", b2)],
                 "dotdot": [("100644", "..", b1), ("100644", "a.txt", b2)],
                 "duplicate": [("100644", "a.txt", b1), ("100644", "a.txt", b2)]}
        for name, entries in trees.items():
            tip = self.commit(repo, self.tree(repo, entries), base)
            before = self.mirror_objects_inventory()
            pack = self.pack(repo, revs="%s\n^%s\n" % (tip, base))
            rc, msgs, _ = self.talk(self.hs(base=base, commit=tip, run_id="bad-" + name) + self.framed(pack))
            self.assertEqual(rc, 1, name)
            self.assertFalse(msgs[-1]["ok"], name)
            self.assertEqual(self.mirror_objects_inventory(), before, name)
            self.assertFalse(os.path.exists(os.path.join(self.worker, "runs", "bad-" + name)), name)

    def test_w5_case_colliding_names_fail_on_case_insensitive_worker(self):
        repo, base = self.seeded_repo()
        probe = os.path.join(self.tmp, "CaseProbe")
        write(probe, "x")
        if not os.path.exists(os.path.join(self.tmp, "caseprobe")):
            self.skipTest("worker filesystem is case-sensitive; collision cannot occur here")
        b1, b2 = self.blob(repo, b"upper\n"), self.blob(repo, b"lower\n")
        tip = self.commit(repo, self.tree(repo, [("100644", "CASE", b1), ("100644", "case", b2)]), base)
        pack = self.pack(repo, revs="%s\n^%s\n" % (tip, base))
        rc, msgs, _ = self.talk(self.hs(base=base, commit=tip, run_id="case") + self.framed(pack))
        self.assertEqual(rc, 1, msgs)
        self.assertIn("does not match", msgs[-1]["error"])
        self.assertFalse(os.path.exists(os.path.join(self.worker, "runs", "case")))
        refs = subprocess.run(["git", "--git-dir", os.path.join(self.worker, "mirror.git"), "for-each-ref",
                               "refs/stackfs/runs"], stdout=subprocess.PIPE, check=True).stdout
        self.assertEqual(refs, b"")

    def test_w6_nonzero_worker_exit_after_ack_is_failure(self):
        repo, _ = self.seeded_repo()
        write(os.path.join(repo, "a.txt"), "a2\n")
        cmd = "sh -c '%s %s --root %s; exit 9'" % (sys.executable, WORKER, self.worker)
        rc, _, err = self.cli("sync", "--repo", repo, "--worker-cmd", cmd, expect=None)
        self.assertEqual(rc, stackfs_spike.EXIT_TRANSFER, err)
        self.assertIn("exit", err)


if __name__ == "__main__":
    unittest.main()
