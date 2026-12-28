"""Run receipts: what `stack run --json` and `stack_run` say produced a result."""
import json
import os
import random
import re
import shutil
import subprocess
import tempfile
import threading
import time

from cases.lifecycle import ECHO_PY, service
from cases.common import alive, compiled, kill, said, status, up
from harness import PG, REDIS, WEB, case, check, wait_until

HOLD = ': >"$GO"; while [ ! -e "$DONE" ]; do sleep 0.01; done; '


def task(name, run, services="[]", extra=""):
    """A task table whose body is a shell command."""
    return f"[tasks.{name}]\nservices = {services}\nrun = {json.dumps(run)}\n{extra}"


HELD = task("held", HOLD + "true") + task("held_fails", HOLD + "exit 3")
PLAIN = task("good", "true") + task("bad", "exit 7")
QUERY = task("held", HOLD + 'psql -qAtX "$DATABASE_URL" -c "select 1"', '["postgres"]')


def project(box, toml, files=None, name="p", **options):
    """A compiled and committed project with one source file and an ignore file."""
    path = box.project(name, toml, files={"app.py": "x = 1\n", ".gitignore": "*.log\ncache/\n", **(files or {})}, **options)
    compiled(box, path)
    if (path / ".git").exists():
        box.commit(path)
    return path


def run(box, path, name="held", *args, during=None):
    """The data of `run --json`, calling `during` while a held task runs."""
    go, done = box.root / f"go{time.monotonic_ns()}", box.root / f"done{time.monotonic_ns()}"
    failures = []

    def interfere():
        try:
            wait_until(go.exists, message="the task never started")
            during()
        except Exception as error:
            failures.append(error)
        finally:
            done.touch()

    thread = threading.Thread(target=interfere if during else done.touch)
    thread.start()
    result = box.stack("run", "--json", name, *args, cwd=path, env={"GO": str(go), "DONE": str(done)})
    thread.join()
    if failures:
        raise failures[0]
    return said(result)["data"]


def receipt(data, outcome, services=(), configuration=False, code=()):
    """The receipt in a result, required to have this outcome and to name exactly these changes."""
    check("receipt" in data, f"no receipt: {data}")
    found = data["receipt"]
    wanted = {"services": list(services), "configuration": configuration, "code": None if code is None else list(code)}
    check((found["outcome"], found["changed"]) == (outcome, wanted), f"wanted {outcome} {wanted}: {found}")
    check((found["tree"] is None) == (code is None or bool(code)), f"a tree that cannot be named, or none: {found}")
    return found


def worktree_id(box, path):
    """The tree Git would record if everything in a checkout were committed now."""
    with tempfile.TemporaryDirectory(dir=box.root) as scratch:
        env = {**box.env, "GIT_INDEX_FILE": f"{scratch}/index"}
        git = lambda *args: subprocess.run(["git", *args], cwd=path, env=env, check=True, capture_output=True, text=True).stdout.strip()
        shutil.copy2(git("rev-parse", "--absolute-git-dir") + "/index", env["GIT_INDEX_FILE"])
        git("add", "-A")
        return git("write-tree")


def write(path, text):
    """A function that writes `text` to a file, for use while a task runs."""
    def change():
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)
    return change


@case("receipt.passed_and_failed")
def _(box):
    """A receipt adds the verdict and what ran, and leaves the rest of the result as it was."""
    path = project(box, PLAIN)
    data = run(box, path, "good", "a b", "--x")
    found = receipt(data, "passed")
    check((found["task"], found["run"], found["args"]) == ("good", "true", ["a b", "--x"]), f"the command: {found}")
    check(re.fullmatch(r"[0-9a-f]{64}", found["environment"]) and found["data"] is None, f"the keys: {found}")
    check(data["exit_code"] == 0 and data["timed_out"] is False and data["checks"] == [], f"existing fields: {data}")
    result = box.stack("run", "--json", "bad", cwd=path).fails(exit_code=7)
    check(result.json["ok"] and result.json["data"]["exit_code"] == 7, f"a failing task: {result.brief}")
    receipt(result.json["data"], "failed")
    signalled = box.stack("run", "--json", "bad", cwd=project(box, task("bad", "kill -9 $$"), name="q")).fails(exit_code=137)
    receipt(signalled.json["data"], "failed")


@case("receipt.only_when_asked")
def _(box):
    """Plain `run`, `exec` and its JSON result carry no receipt and never ask Git anything."""
    path = project(box, PLAIN)
    fake, log = box.root / "bin", box.root / "git.log"
    box.write(fake, {"git.sh": f'#!/bin/sh\necho "$@" >>{log}\nexec /usr/bin/git "$@"\n'})
    (fake / "git.sh").rename(fake / "git")
    env = {"PATH": f"{fake}:{box.env['PATH']}"}
    plain = box.stack("run", "good", cwd=path, env=env).ok()
    check(not plain.out and not plain.err, f"plain run: {plain.brief}")
    check("receipt" not in box.stack("exec", "--json", "--", "true", cwd=path, env=env).data, "exec has a receipt")
    check(not log.exists(), f"git ran: {log.exists() and log.read_text()}")
    receipt(box.stack("run", "--json", "good", cwd=path, env=env).data, "passed")
    check(log.exists(), "the check could not have noticed Git")


@case("receipt.tree_is_what_git_would_commit")
def _(box):
    """The tree covers uncommitted, untracked, deleted and executable files, and nothing is written to the repository."""
    path = project(box, PLAIN, {"gone.txt": "g\n", "sub/kept.txt": "k\n", "tool": "#!/bin/sh\n"})
    clean = receipt(run(box, path, "good"), "passed")["tree"]
    check(clean == box.git(path, "rev-parse", "HEAD^{tree}").strip(), f"a clean checkout: {clean}")
    box.write(path, {"app.py": "x = 2\n", "new dir/ünew.py": "y = 1\n", "noise.log": "ignored\n", "staged.py": "s\n"})
    box.git(path, "add", "staged.py")
    (path / "gone.txt").unlink()
    (path / "tool").chmod(0o755)
    before = box.git(path, "status", "--porcelain"), box.git(path, "count-objects", "-v"), (path / ".git/index").read_bytes()
    dirty = receipt(run(box, path, "good"), "passed")["tree"]
    after = box.git(path, "count-objects", "-v"), (path / ".git/index").read_bytes()
    check(before[1:] == after, "the repository's own objects or index changed")
    check(dirty == worktree_id(box, path) != clean, f"uncommitted work: {dirty}")
    box.commit(path)
    check(receipt(run(box, path, "good"), "passed")["tree"] == dirty == box.git(path, "rev-parse", "HEAD^{tree}").strip(), "committing it changed the tree")


@case("receipt.random_changes")
def _(box):
    """After each of 200 random changes, before a run or during it, the tree is Git's own and no change goes unreported."""
    path = project(box, task("do", "sh .git/do.sh"), {".gitignore": "*.log\nbuild/\n"})
    dirs, names, pick = ["", "a", "a/b", "c", "c/d/e", "build", "u"], ["x", "y.log", "z", "b", "d", "sp ace", "ü"], random.Random(1)

    def change():
        """One shell command that may alter files, directories, links, the index or the ignore rules."""
        folder, (file, other) = pick.choice(dirs[1:]), (os.path.join(pick.choice(dirs), pick.choice(names)) for _ in range(2))
        write_file = f"mkdir -p '{os.path.dirname(file) or '.'}'; echo {pick.random()} >'{file}'"
        ignore = f"mkdir -p {folder}; echo '{pick.choice(names)}' >{folder}/.gitignore"
        return pick.choice([write_file] * 5 + [ignore, f"rm -f {folder}/.gitignore", f"rm -rf '{file}'", f"rm -rf {folder}",
            f"mv '{file}' '{other}'", f"mv {folder} moved", f"mv moved {folder}", f"mkdir -p {folder}/q/w", f"chmod +x '{file}'",
            f"rm -rf {folder}; ln -s c {folder}", f"rm -rf {folder}; echo f >{folder}", f"git add '{file}'", "git add -A",
            "git commit -qam x", "git reset -q --hard", f"git rm -rq --cached {folder}", ": >.git/info/exclude",
            f"echo '{pick.choice(names)}' >>.git/info/exclude"])

    for turn in range(200):
        commands, during = "\n".join(change() for _ in range(pick.randint(1, 3))), pick.random() < 0.5
        (path / ".git/do.sh").write_text(commands if during else "")
        if not during:
            subprocess.run(["sh", "-c", commands], cwd=path, env=box.env, capture_output=True)
        before = worktree_id(box, path)
        found, after = said(box.stack("run", "--json", "do", cwd=path))["data"]["receipt"], worktree_id(box, path)
        code = found["changed"]["code"]
        check(bool(code) if before != after else during or not code, f"turn {turn}, {commands!r}: {found}")
        check(found["tree"] == (None if code else after), f"turn {turn}, {commands!r}: {found}, not {after}")


@case("receipt.same_inputs_same_receipt")
def _(box):
    """Two worktrees of one commit agree on tree, environment and data, and each edit moves only its own key."""
    toml = PG + 'init = ["load"]\n' + task("load", "psql -qX -f seed.sql", '["postgres"]', 'inputs = ["seed.sql"]\n') + task("good", "true")
    path = project(box, toml, {"seed.sql": "create table t (n int);\n"})
    other = box.worktree(path, "w")
    for checkout in (path, other):
        up(box, checkout)
    one, two = (receipt(run(box, checkout, "good"), "passed") for checkout in (path, other))
    check(one == two and re.fullmatch(r"[0-9a-f]{64}", one["data"]), f"{one} {two}")
    (other / "seed.sql").write_text("create table t (n text);\n")
    up(box, other, "--prepared", "--replace-stale")
    moved = receipt(run(box, other, "good"), "passed")
    check(moved["data"] != one["data"] and moved["environment"] == one["environment"] and moved["tree"] != one["tree"], f"another seed: {moved}")
    toml = (other / "stack.toml").read_text() + '[env]\nMODE = "b"\n'
    (other / "stack.toml").write_text(toml)
    box.stack("up", cwd=other).ok()
    check(receipt(run(box, other, "good"), "passed")["environment"] != one["environment"], "a new variable kept the environment key")


@case("receipt.data_key_needs_finished_init")
def _(box):
    """Data whose init has not run has no key."""
    toml = PG + 'init = ["load"]\n' + task("load", "true", '["postgres"]', 'inputs = ["app.py"]\n') + task("good", "true")
    path = project(box, toml)
    up(box, path, "--no-init")
    check(receipt(run(box, path, "good"), "passed")["data"] is None, "pending init has a data key")
    up(box, path)
    check(receipt(run(box, path, "good"), "passed")["data"], "finished init has no data key")


@case("receipt.data_key_covers_what_runs")
def _(box):
    """`--up` starts only the services a task needs: their data has a key, though another service never ran its init."""
    toml = (PG + 'init = ["load"]\n' + REDIS + 'init = ["fill"]\n' + task("load", "true", '["postgres"]') + task("fill", "true", '["redis"]')
            + task("good", "true", '["postgres"]') + task("both", "true", '["postgres", "redis"]'))
    path = project(box, toml)
    one, both = (said(box.stack("run", "--json", "--up", name, cwd=path, timeout=90))["data"] for name in ("good", "both"))
    check([c["service"] for c in one["checks"] if c["ready"]] == ["postgres"], f"{one['checks']}")
    keys = [receipt(data, "passed")["data"] for data in (one, both)]
    check(all(keys) and keys[0] != keys[1], f"the data keys: {keys}")


@case("receipt.database_killed")
def _(box):
    """A database killed mid-run makes the failure environmental, and so it does a run that passes anyway."""
    path = project(box, PG + QUERY + task("ignores", HOLD + "true", '["postgres"]'))
    for name, code in (("held", 2), ("ignores", 0)):
        pid = up(box, path)["checks"][0]["pid"]
        data = run(box, path, name, during=lambda: kill(box, pid))
        check(data["exit_code"] == code, f"{name}: {data}")
        receipt(data, "environment_changed", services=["postgres"])
    up(box, path)
    receipt(run(box, path), "passed")


@case("receipt.database_crash_recovery")
def _(box):
    """Postgres restarting itself after a crashed backend keeps its process but not its connections."""
    path = project(box, PG + QUERY)
    pid = up(box, path)["checks"][0]["pid"]

    def crash():
        backend = subprocess.Popen([box.binary, "exec", "--", "psql", "-qX", "-c", "select pg_sleep(20)"], cwd=path, env=box.env,
                                   stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        def find():
            listing = subprocess.run(["ps", "-axo", "pid=,ppid=,command="], capture_output=True, text=True).stdout
            return [int(line.split()[0]) for line in listing.splitlines() if line.split()[1] == str(pid) and "SELECT" in line]
        kill(box, wait_until(find)[0])
        backend.wait()

    receipt(run(box, path, during=crash), "environment_changed", services=["postgres"])
    check(alive(pid), "the crash ended the server itself")


@case("receipt.service_restarted")
def _(box):
    """A service that is healthy again under a new process has still changed."""
    path = project(box, WEB + task("held", HOLD + "true", '["web"]'))
    before = up(box, path)["checks"][0]["pid"]

    def restart():
        box.stack("down", "--json", cwd=path).fails("stop_unconfirmed")
        check(up(box, path)["checks"][0]["pid"] != before, "the service was not restarted")

    receipt(run(box, path, during=restart), "environment_changed", services=["web"])
    check(status(box, path)["healthy"], "the restarted service is not healthy")
    receipt(run(box, path), "passed")


@case("receipt.services_down_before_do_not_count")
def _(box):
    """A service that was already unavailable is not a change, nor is the command's own load on one."""
    path = project(box, PG + REDIS + task("held_fails", HOLD + "exit 3", '["postgres"]')
                   + task("busy", 'for i in 1 2 3 4 5 6; do psql -qAtX -c "select 1" & done; wait; exit 4', '["postgres"]'))
    pids = {entry["service"]: entry["pid"] for entry in up(box, path)["checks"]}
    kill(box, pids["redis"])
    receipt(run(box, path, "held_fails", during=lambda: None), "failed")
    receipt(run(box, path, "busy"), "failed")


@case("receipt.code_edited")
def _(box):
    """Editing, reverting, replacing or deleting a tracked file mid-run is a code change, whatever the exit code."""
    path = project(box, HELD, {"sub/lib.py": "a = 1\n"})
    source = path / "app.py"
    original = source.read_text()
    receipt(run(box, path, during=write(source, "x = 2\n")), "code_changed", code=["app.py"])
    receipt(run(box, path), "passed")
    receipt(run(box, path, "held_fails", during=write(source, "x = 3\n")), "code_changed", code=["app.py"])
    receipt(run(box, path, during=lambda: (write(source, "x = 9\n")(), write(source, "x = 3\n")())), "code_changed", code=["app.py"])

    def sneak():
        before = source.stat()
        source.write_text("x = 4\n")
        os.utime(source, ns=(before.st_atime_ns, before.st_mtime_ns))

    receipt(run(box, path, during=sneak), "code_changed", code=["app.py"])
    receipt(run(box, path, during=(path / "sub/lib.py").unlink), "code_changed", code=["sub/lib.py"])
    source.write_text(original)
    receipt(run(box, path, "held_fails"), "failed")


@case("receipt.untracked_files")
def _(box):
    """Adding, editing or removing an untracked file mid-run is a code change, in new directories and empty ones too."""
    path = project(box, HELD, {"pkg/mod.py": "m\n"})
    (path / "empty").mkdir()
    for name in ("new.py", "pkg/new.py", "fresh/deep/new.py", "empty/new.py"):
        receipt(run(box, path, during=write(path / name, "n = 1\n")), "code_changed", code=[name])
        receipt(run(box, path, during=write(path / name, "n = 2\n")), "code_changed", code=[name])
        receipt(run(box, path), "passed")
        receipt(run(box, path, during=(path / name).unlink), "code_changed", code=[name])
    receipt(run(box, path, during=lambda: os.rename(path / "pkg/mod.py", path / "pkg/moved.py")), "code_changed", code=["pkg/mod.py", "pkg/moved.py"])


@case("receipt.ignored_files")
def _(box):
    """Ignored files, directories and temporary files that are gone again are not code changes."""
    path = project(box, HELD, {"pkg/mod.py": "m\n"})

    def noise():
        box.write(path, {"run.log": "1\n", "cache/deep/x": "1\n", "pkg/run.log": "1\n", "temporary.py": "t\n"})
        (path / "temporary.py").unlink()
        (path / "pkg/nothing").mkdir()

    receipt(run(box, path, during=noise), "passed")
    receipt(run(box, path, during=write(path / "run.log", "2\n")), "passed")
    receipt(run(box, path, "held_fails", during=write(path / "cache/deep/x", "2\n")), "failed")
    receipt(run(box, path, during=lambda: (box.git(path, "add", "-A"), box.git(path, "commit", "-q", "--allow-empty", "-m", "mid"))), "passed")


@case("receipt.configuration_edited")
def _(box):
    """Changing what the environment is made of mid-run is environmental, and a file that no longer parses counts."""
    path = project(box, HELD + '[env]\nMODE = "a"\n')
    manifest = path / "stack.toml"
    text = manifest.read_text()
    for changed in (text.replace('"a"', '"b"'), "not toml ["):
        receipt(run(box, path, during=write(manifest, changed)), "environment_changed", configuration=True, code=["stack.toml"])
        manifest.write_text(text)
    receipt(run(box, path, during=write(manifest, text + "# a note\n")), "code_changed", code=["stack.toml"])


@case("receipt.outside_git")
def _(box):
    """Without a repository there is no tree and code is not watched, but services and configuration still are."""
    path = project(box, HELD + '[env]\nMODE = "a"\n', git=False)
    receipt(run(box, path, during=write(path / "app.py", "x = 2\n")), "passed", code=None)
    receipt(run(box, path, "held_fails"), "failed", code=None)
    manifest = path / "stack.toml"
    changed = manifest.read_text().replace('"a"', '"b"')
    receipt(run(box, path, during=write(manifest, changed)), "environment_changed", configuration=True, code=None)
    changed = changed.replace("; true", "; :")
    receipt(run(box, path, during=write(manifest, changed)), "environment_changed", configuration=True, code=None)


@case("receipt.repository_layouts")
def _(box):
    """A repository without commits, a project below the top, a submodule and a repository of its own inside are all told apart."""
    fresh = project(box, HELD, name="fresh")
    box.git(fresh, "update-ref", "-d", "HEAD")
    found = receipt(run(box, fresh), "passed")
    check(found["tree"] == box.git(fresh, "write-tree").strip(), f"no commit yet: {found}")

    library = box.project("library", files={"lib.py": "l\n"})
    top = box.project("top", files={"shared.py": "s\n"})
    box.git(top, "-c", "protocol.file.allow=always", "submodule", "add", "-q", str(library), "vendored")
    box.write(top, {"app/stack.toml": (fresh / "stack.toml").read_text(), "app/main.py": "m\n"})
    compiled(box, top / "app")
    box.commit(top)
    app = top / "app"
    check(receipt(run(box, app), "passed")["tree"] == box.git(top, "rev-parse", "HEAD^{tree}").strip(), "the tree is not the whole repository's")
    receipt(run(box, app, during=write(top / "shared.py", "s2\n")), "code_changed", code=["shared.py"])
    receipt(run(box, app, during=write(top / "vendored/lib.py", "l2\n")), "code_changed", code=["vendored/lib.py"])
    box.git(top, "worktree", "add", "-q", "--detach", "beside")
    receipt(run(box, app, during=write(top / "beside/shared.py", "s3\n")), "passed")


def git_that(box, fails):
    """Put a Git first on PATH that fails or hangs when asked for `ls-files`; `fails` is what it does then."""
    folder = box.root / f"git{time.monotonic_ns()}"
    box.write(folder, {"git.sh": f"#!/bin/sh\ncase \" $* \" in *\" ls-files \"*) {fails};; esac\nexec {shutil.which('git', path=box.env['PATH'])} \"$@\"\n"})
    (folder / "git.sh").rename(folder / "git")
    return {**box.env, "PATH": f"{folder}:{box.env['PATH']}"}


@case("receipt.unseen_code_is_not_unchanged_code")
def _(box):
    """When Git cannot list the code, before the command or after it, the outcome is unknown, and the run is not held up."""
    path = project(box, task("edits", "echo x = 2 >app.py") + task("fails", "exit 3") + task("breaks", "touch broken.log; exit 3"))
    ordinary, marked = box.env, f"[ -e {path}/broken.log ] && exit 1"
    run(box, path, "fails")
    for name, does, code in (("edits", "exit 1", 0), ("breaks", marked, 3), ("fails", "exec sleep 60", 3)):
        box.env = git_that(box, does)
        (path / "new").mkdir(exist_ok=True)
        box.write(path, {f"new/{name}.txt": "n\n"})
        began = time.monotonic()
        data = run(box, path, name)
        check(time.monotonic() - began < 15 and data["exit_code"] == code, f"{name}: held up or changed: {data}")
        found = data["receipt"]
        check((found["outcome"], found["changed"]["code"], found["tree"]) == (None, None, None), f"{name}: {found}")
        box.env = ordinary


@case("receipt.never_blocks_a_run")
def _(box):
    """Pipes where Stack or Git expects a file neither stop the command from starting nor hold its result for long, nor does a Git that never ends."""
    path = project(box, task("good", "echo ran") + task("pipes", "mkdir fresh; mkfifo fresh/.gitignore; echo ran")
                   + task("manifest", "mv stack.toml old.log; mkfifo stack.toml; echo ran"))
    os.mkfifo(path / ".git/stack-receipt")

    def ran(name, env=None):
        result = box.stack("run", "--json", "--timeout", "2s", name, cwd=path, timeout=20, env=env)
        check(said(result)["data"]["stdout"] == "ran\n" and result.wall < 7, f"{name}: {result.wall} {result.brief}")
        return result.data["receipt"]

    for name in ("good", "pipes"):
        ran(name)
    pids = box.root / "pids"
    for fails in ("exec sleep 60", "exec 1>&-; exec sleep 60", "sleep 60 & exit 0"):
        found = ran("good", {"PATH": git_that(box, f"echo $$ >>{pids}; {fails}")["PATH"]})
        check(found["outcome"] is None, f"{fails}: {found}")
        left = [pid for pid in pids.read_text().split() if alive(int(pid))] + box.processes()
        check(not left, f"{fails}: Git was left running: {left}")
    check(ran("manifest")["changed"]["configuration"], "a manifest that is a pipe has changed")


@case("receipt.slow_checks_are_not_changes")
def _(box):
    """A service whose identity probe takes longer than the rest of a receipt may is still the same service."""
    probe = "[ -e slow.log ] && sleep 6; curl -s http://127.0.0.1:$A_PORT/"
    toml = service("a", before="REPLY=$STACK_IDENTITY_A ") + f"[services.a.identity]\ncommand = {json.dumps(probe)}\ntimeout = \"9s\"\n"
    path = project(box, toml + task("bad", "exit 7", '["a"]'), {"echo.py": ECHO_PY})
    up(box, path)
    (path / "slow.log").touch()
    receipt(said(box.stack("run", "--json", "--timeout", "9s", "bad", cwd=path))["data"], "failed")


@case("receipt.hides_granted_secrets")
def _(box):
    """A changed file whose name holds a granted value is named with the value redacted, as output is."""
    path = project(box, task("one", 'touch "report-$API_KEY.txt"', extra='secrets = ["API_KEY"]\n'))
    box.stack("secrets", "set", "API_KEY", cwd=path, input="placeholder-value").ok()
    result = box.stack("run", "--json", "one", cwd=path)
    check("placeholder-value" not in result.out, result.out)
    receipt(said(result)["data"], "code_changed", code=["report-[redacted:API_KEY].txt"])


@case("receipt.service_stops_answering")
def _(box):
    """A service whose process stays but whose port closes during the run has changed."""
    server = """import os, socket, time
listener = socket.create_server(("127.0.0.1", int(os.environ["PORT"])))
while not os.path.exists("close.log"): time.sleep(0.01)
listener.close()
open("closed.log", "w").close()
time.sleep(60)
"""
    web = '[services.web]\nrun = "exec python3 server.py"\nport = "auto"\n'
    closes = "touch close.log; while [ ! -e closed.log ]; do sleep 0.01; done; "
    for name, rest, configuration, code in (("only", "exit 7", False, []), ("both", "echo '[env]' >>stack.toml; echo 'A = \"b\"' >>stack.toml", True, ["stack.toml"])):
        path = project(box, web + task("probe", closes + rest, '["web"]'), {"server.py": server}, name)
        up(box, path)
        receipt(run(box, path, "probe"), "environment_changed", ["web"], configuration, code)


@case("receipt.sparse_checkout")
def _(box):
    """Another commit is another tree also where only files outside a sparse checkout differ."""
    path = project(box, HELD, {"inside/a": "a\n", "outside/b": "b\n"})
    box.write(path, {"outside/b": "new\n"})
    box.commit(path)
    box.git(path, "sparse-checkout", "set", "inside")
    trees = [box.git(path, "rev-parse", f"{commit}^{{tree}}").strip() for commit in ("HEAD", "HEAD~1")]
    check(receipt(run(box, path), "passed")["tree"] == trees[0], "the tree")
    receipt(run(box, path, during=lambda: box.git(path, "switch", "-q", "--detach", "HEAD~1")), "code_changed", code=["outside/b"])
    check(receipt(run(box, path), "passed")["tree"] == trees[1], "the tree of the other commit")


@case("receipt.submodule_commit")
def _(box):
    """A new commit in a submodule changes the code though none of its files changed."""
    library = box.project("lib", files={"lib.py": "x\n"})
    path = project(box, HELD)
    box.git(path, "-c", "protocol.file.allow=always", "submodule", "add", "-q", str(library), "vendored")
    box.commit(path)
    receipt(run(box, path), "passed")
    receipt(run(box, path, during=lambda: box.git(path / "vendored", "commit", "-q", "--allow-empty", "-m", "next")), "code_changed", code=["vendored"])
    check(receipt(run(box, path), "passed")["tree"] == worktree_id(box, path), "the tree")
    box.git(path / "vendored", "refs", "migrate", "--ref-format=reftable")
    receipt(run(box, path, during=lambda: box.git(path / "vendored", "commit", "-q", "--allow-empty", "-m", "last")), "code_changed", code=["vendored"])


@case("receipt.git_settings")
def _(box):
    """Ignore files, attributes and names that Git reads in its own way are read the same way."""
    path = project(box, HELD, {"crlf.txt": "tracked\n"})
    box.write(path, {"extra.py": "x\n", "spaced/.gitignore": " *\n", "spaced/kept.py": "x\n", "venv/.gitignore": "# made by a tool\n*\n", "venv/lib.py": "x\n"})
    (path / "new.txt").write_bytes(b"a\r\n")
    (path / '"app.py"').write_text("quoted\n")
    excludes = box.home / "real-excludes"
    excludes.write_text("extra.py\n")
    (box.home / "excludes").symlink_to(excludes)
    box.git(path, "config", "core.excludesFile", "~/excludes")
    same = lambda: check(receipt(run(box, path), "passed")["tree"] == worktree_id(box, path), "not the tree Git records")
    same()
    receipt(run(box, path, during=write(path / "venv/lib.py", "y\n")), "passed")
    receipt(run(box, path, during=write(path / "spaced/kept.py", "y\n")), "code_changed", code=["spaced/kept.py"])
    excludes.write_text("")
    receipt(run(box, path, during=write(path / "extra.py", "y\n")), "code_changed", code=["extra.py"])
    time.sleep(0.05)
    same()
    box.write(path, {".gitattributes": "*.txt text\n"})
    same()
    (path / "app.py").chmod(0o755)
    box.env.update(GIT_CONFIG_COUNT="1", GIT_CONFIG_KEY_0="core.filemode", GIT_CONFIG_VALUE_0="false")
    tree = run(box, path)["receipt"]["tree"]
    check(tree in (None, worktree_id(box, path)), "a tree Git would not record")


@case("receipt.damaged_listing")
def _(box):
    """A stored listing that was cut short is not used, wherever the cut is."""
    path = project(box, HELD, {"a-end": "x\n"})
    time.sleep(0.05)
    stored = path / ".git/stack-receipt"
    for turn, cut in enumerate((b"file ", b"a-end\0")):
        run(box, path)
        whole = stored.read_bytes()
        stored.write_bytes(whole[:whole.index(cut) + (len(cut) if turn else 0)])
        receipt(run(box, path, during=write(path / "app.py", f"x = {turn + 5}\n")), "code_changed", code=["app.py"])


@case("receipt.large_repository")
def _(box):
    """In a repository of 20,000 files one edit or one new file is still found."""
    files = {f"d{n % 40}/s{n // 40 % 10}/f{n}.py": f"x = {n}\n" for n in range(20000)}
    box.env.update(GIT_CONFIG_COUNT="1", GIT_CONFIG_KEY_0="maintenance.auto", GIT_CONFIG_VALUE_0="false")
    path = project(box, HELD, files)
    check(receipt(run(box, path), "passed")["tree"] == box.git(path, "rev-parse", "HEAD^{tree}").strip(), "the tree")
    receipt(run(box, path, during=write(path / "d7/s0/f7.py", "x = 0\n")), "code_changed", code=["d7/s0/f7.py"])
    receipt(run(box, path, during=write(path / "d9/s9/new.py", "x = 0\n")), "code_changed", code=["d9/s9/new.py"])


@case("receipt.timed_out")
def _(box):
    """A command cut short has failed, and its error's details keep the receipt."""
    path = project(box, task("slow", "sleep 30") + task("edits", "echo x = 2 >app.py; sleep 30"))
    for name, outcome, code in (("slow", "failed", []), ("edits", "code_changed", ["app.py"])):
        error = box.stack("run", "--json", "--timeout", "1s", name, cwd=path).fails("timed_out", 124).json["error"]
        receipt(error["details"][0], outcome, code=code)


@case("receipt.mcp")
def _(box):
    """`stack_run` reports the same receipt and `stack_exec` has none."""
    path = project(box, PLAIN)
    client = box.mcp(roots=[path])
    good = client.call("stack_run", dir=str(path), task="good")
    check(receipt(good["data"], "passed") == receipt(run(box, path, "good"), "passed"), f"MCP and CLI disagree: {good}")
    receipt(client.call("stack_run", dir=str(path), task="bad")["data"], "failed")
    check("receipt" not in client.call("stack_exec", dir=str(path), command=["true"])["data"], "stack_exec has a receipt")
