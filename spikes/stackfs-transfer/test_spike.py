"""No service, checkout, key or network required. All inputs are disposable."""
import hashlib
import io
import json
import os
from pathlib import Path
import random
import stat
import subprocess
import tempfile
import unittest
from unittest.mock import patch

from bench import message
from capture import capture, demo, fixture, git, read_file, view
from worker import audit, receive, request


def inventory(root):
    result = {}
    for path in [root, *root.rglob("*")]:
        s = path.lstat()
        digest = hashlib.sha256(path.read_bytes()).digest() if stat.S_ISREG(s.st_mode) else None
        result[path.relative_to(root)] = (s.st_ino, s.st_mode, s.st_mtime_ns, s.st_ctime_ns, digest)
    return result


def encode(c, op):
    return request(io.BytesIO(message(c, op, view(c.root))))


class CaptureTests(unittest.TestCase):
    def test_never_read_excluded_working_files_or_staged_loose_blobs(self):
        with fixture({".gitignore": b"ignored\n", "kept": b"base"}) as src:
            for name in ("ignored", "local", ".env.extra", ":opt-in", ":(glob)**"):
                (src.root / name).write_bytes(b"fixture")
            git(src.root, "add", ".env.extra")
            blob = git(src.root, "rev-parse", ":.env.extra").decode().strip()
            with patch("capture.read_file", wraps=read_file) as opened, capture(src, ["ignored", ":opt-in"]) as c:
                self.assertEqual(c.included, [".gitignore", ":opt-in", "kept"])
                self.assertEqual(c.excluded["ignored"], "ignored")
                reads = {call.args[1] for call in opened.call_args_list}
                self.assertFalse(reads & {"local", "ignored", ".env.extra", ":(glob)**", blob[2:]})
                self.assertIn(":opt-in", reads)

    def test_dry_run(self):
        start = subprocess.Popen

        def only_git(cmd, **kwargs):
            self.assertEqual(cmd[0], "git")
            return start(cmd, **kwargs)

        with patch("subprocess.Popen", side_effect=only_git):
            plan = demo(["new/*", ".env*", ".stack/*", "*.pem", "target/*"])
        self.assertEqual(plan["bytes_sent"], 0)
        self.assertEqual(plan["included"], [".gitignore", "app", "new/note"])
        self.assertEqual(plan["deleted"], ["old"])
        self.assertEqual(plan["excluded"], {".env.dev": "denied", ".stack/data": "denied",
                                            "key.pem": "denied", "local": "not selected",
                                            "target/build": "ignored"})

    def test_denied_includes_staged_files_and_case_folds(self):
        with fixture({"ok": b"base"}) as src:
            paths = [".envrc", "a/.ENV.prod", "a/id_ed25519", "x.KEY", ".ſtack/db", ".ssh/config"]
            for name in paths:
                path = src.root / name
                path.parent.mkdir(exist_ok=True)
                path.write_bytes(b"synthetic canary")
            git(src.root, "add", "-f", ".envrc")
            with capture(src, ["*"]) as c:
                self.assertEqual(c.included, ["ok"])
                self.assertEqual(len(c.excluded), len(paths))
                self.assertEqual(c.base, c.commit)
                self.assertEqual(c.pack("thin"), b"")

    def test_private_git_keeps_staged_and_working_edits_without_writing_source(self):
        with fixture({"edit": b"old", "delete": b"delete", "mode": b"exec"}) as src:
            root = src.root
            (root / "edit").write_bytes(b"index")
            (root / "staged").write_bytes(b"staged")
            git(root, "add", "--all")
            previous = (root / "edit").stat()
            (root / "edit").write_bytes(b"final")
            os.utime(root / "edit", ns=(previous.st_mtime_ns, previous.st_mtime_ns))
            (root / "delete").unlink()
            (root / "mode").chmod(0o755)
            (root / "-a\nb").write_bytes(b"opted in")
            before = inventory(root)
            with patch.dict(os.environ, {"TMPDIR": str(root).swapcase(), "GIT_DIR": str(root / ".git"),
                                         "GIT_TRACE": str(root / "trace"), "GIT_INDEX_FILE": str(root / "index")}):
                with capture(src, ["-a*"]) as c:
                    self.assertEqual(git(c.root, "show", c.tree + ":edit"), b"final")
                    self.assertEqual(git(c.root, "show", c.tree + ":staged"), b"staged")
                    self.assertEqual(git(c.root, "show", c.tree + ":-a\nb"), b"opted in")
                    self.assertIn(b"100755", git(c.root, "ls-tree", c.tree, "mode"))
                    self.assertEqual(c.deleted, ["delete"])
                    for op in ("seed", "thin", "nonthin", "full"):
                        self.assertTrue(c.pack(op).startswith(b"PACK"))
            self.assertEqual(inventory(root), before)
            self.assertEqual(list(root.parent.iterdir()), [root])

    def test_refuse_history_risk(self):
        with fixture({".env": b"committed synthetic canary"}) as src:
            (src.root / ".env").unlink()
            with self.assertRaisesRegex(ValueError, "denied path"), capture(src):
                self.fail("seed exposed denied history")

    def test_config_filter_never_runs(self):
        with fixture({"file": b"plain"}) as src:
            (src.root / ".gitattributes").write_text("file filter=test\n")
            git(src.root, "config", "filter.test.clean", f"touch {src.root}/.git/probe && cat")
            before = inventory(src.root)
            with self.assertRaises(ValueError), capture(src):
                self.fail("unsupported clean filter")
            self.assertEqual(inventory(src.root), before)

    def test_config_and_metadata_refusals(self):
        with fixture({"file": b"fixture"}) as src:
            for setting in ("autocrlf = 2", "autocrlf", "symlinks = false", "splitIndex = true"):
                (src.root / ".git/config").write_bytes(src.config + f"\n[core]\n{setting}\n".encode())
                with self.subTest(setting=setting), self.assertRaisesRegex(ValueError, "settings"), capture(src):
                    self.fail("accepted unreviewed config")
            (src.root / ".git/config").write_bytes(src.config)
            for name in (".gitattributes", ".git/info/attributes", ".git/objects/info/alternates",
                         ".git/objects/pack/missing.promisor", ".git/sharedindex.test"):
                path = src.root / name
                path.parent.mkdir(exist_ok=True)
                path.write_text("file crlf\n")
                with self.subTest(name=name), self.assertRaises(ValueError), capture(src):
                    self.fail("accepted unreviewed metadata")
                path.unlink()

    def test_symlinks_hardlinks_special_files_and_index_flags(self):
        with fixture({"file": b"fixture"}) as src:
            denied = src.root / ".env"
            denied.write_bytes(b"fixture")
            alias = src.root / "alias"
            for link in (lambda: alias.symlink_to(denied), lambda: alias.symlink_to(src.root.parent),
                         lambda: os.link(denied, alias), lambda: os.mkfifo(alias)):
                link()
                with self.assertRaises(ValueError), capture(src, ["*"]):
                    self.fail("accepted unsafe file type")
                alias.unlink()
            for flag in ("assume-unchanged", "skip-worktree"):
                git(src.root, "update-index", "--" + flag, "file")
                with self.assertRaisesRegex(ValueError, "index entry"), capture(src):
                    self.fail("unexpected index bits")
                git(src.root, "update-index", "--no-" + flag, "file")

    def test_staged_delete_with_working_copy_requires_opt_in(self):
        with fixture({"file": b"fixture", "kept": b"test"}) as src:
            git(src.root, "rm", "--cached", "file")
            with capture(src) as c:
                self.assertEqual(c.deleted, ["file"])
                self.assertEqual(c.excluded, {"file": "not selected"})
            with capture(src, ["file"]) as c:
                self.assertEqual(c.commit, src.base)


class WorkerTests(unittest.TestCase):
    def test_missing_seed_bad_pack_wrong_tree_and_duplicate_seed(self):
        with fixture({"app": b"base"}) as src, tempfile.TemporaryDirectory(dir="/tmp") as tmp:
            home = Path(tmp).resolve()
            with capture(src) as c:
                with self.assertRaisesRegex(ValueError, "seed"), receive(home, *encode(c, "thin")):
                    self.fail("missing seed")
                h, pack = encode(c, "seed")
                extra = git(c.root, "hash-object", "-w", "--stdin", data=b"unrelated").strip()
                stray = git(c.root, "pack-objects", "--revs", "--stdout",
                            data=c.base.encode() + b"\n" + extra + b"\n")
                with self.assertRaisesRegex(ValueError, "unreachable"), receive(home, h, stray):
                    self.fail("unrelated object accepted")
                self.assertEqual(list(home.iterdir()), [])
                for bad, data in ((h, pack[:-1]), (h | {"tree": "0" * 40}, pack)):
                    with self.assertRaises(ValueError), receive(home, bad, data):
                        self.fail("bad seed")
                    self.assertEqual(list(home.iterdir()), [])
                with receive(home, h, pack):
                    pass
                with self.assertRaises(FileExistsError), receive(home, h, pack):
                    self.fail("replaced existing seed")
                audit(home)

    def test_bad_header_and_truncated_payload(self):
        fields = dict(op="seed", base="0"*40, commit="0"*40, tree="1"*40, digest="2"*64, size=4)
        for changes in ({"size": True}, {"size": 1 << 30}, {"commit": "a"*40 + "\n"},
                        {"op": "../other"}, {"extra": True}, {}):
            with self.subTest(changes=changes), self.assertRaises(ValueError):
                request(io.BytesIO(json.dumps(fields | changes).encode() + b"\nabc"))

    def test_real_thin_pack_rollback_and_fresh_checkout(self):
        data = random.Random(42).randbytes(64000)
        with fixture({"app": data}) as src, tempfile.TemporaryDirectory(dir="/tmp") as tmp:
            home = Path(tmp).resolve()
            with capture(src) as c, receive(home, *encode(c, "seed")):
                pass
            (src.root / "app").write_bytes(data + b"changed")
            with capture(src) as c:
                h, pack = encode(c, "thin")
                self.assertLess(len(pack), len(c.pack("nonthin")) // 10)
                with self.assertRaisesRegex(ValueError, "index-pack"), receive(home, h | {"op": "full"}, pack):
                    self.fail("thin pack unexpectedly worked without its base")
                with self.assertRaisesRegex(ValueError, "differs"), receive(home, h | {"digest": "0"*64}, pack):
                    self.fail("accepted a lossy checkout")
                audit(home)
                with self.assertRaisesRegex(RuntimeError, "test failed"), receive(home, h, pack) as run:
                    self.assertEqual(view(run), view(c.root))
                    raise RuntimeError("test failed")
                audit(home)
                with receive(home, h, pack) as run:
                    self.assertEqual(view(run), view(c.root))
                audit(home)


if __name__ == "__main__":
    unittest.main()
