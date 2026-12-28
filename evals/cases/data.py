"""Init tasks, snapshots, prepared databases, secrets and the records `gc`, `ps` and `mv` keep."""
from concurrent.futures import ThreadPoolExecutor
import contextlib
import json
import os
from pathlib import Path
import re
import shutil
import signal
import subprocess
import time

from cases.common import SLOW_PY, alive, blocked, compiled, ports, status, up
from harness import LOCK, PG, REDIS, WEB, case, check, wait_until
from script import Fleet, turn

TASKS = '''[tasks.migrate]
services = ["postgres"]
inputs = ["migrate.sh", "migrations/**"]
run = "./migrate.sh"
[tasks.seed]
services = ["postgres"]
inputs = ["seed.sql"]
run = 'echo seed >>"$INIT_LOG"; psql -qX -v ON_ERROR_STOP=1 -f seed.sql || exit 9'
[tasks.count]
services = ["postgres"]
run = 'psql -qAtX -c "select count(*) from item"'
'''
APP = PG + 'init = ["migrate", "seed"]\n'
APP_FILES = {
    "migrate.sh": '#!/bin/sh\nset -e\necho migrate >>"$INIT_LOG"\nfor f in migrations/*.sql; do psql -qX -v ON_ERROR_STOP=1 -f "$f"; done\n',
    "migrations/1.sql": "create table if not exists item (n int);\n",
    "seed.sql": "insert into item values (1);\n",
}
BAD_SEED = "insert into missing_table values (1);\n"
FILL = REDIS + '''init = ["fill"]
[tasks.fill]
services = ["redis"]
inputs = ["value.txt"]
run = 'echo fill >>"$INIT_LOG"; valkey-cli -u "$REDIS_URL" set filled "$(cat value.txt)"'
'''
SECRET = "hunter2-Zq9-never-print-me"
BARE = '[tasks.nothing]\nservices = []\nrun = "true"\n'


def project(box, toml, files=None, name="p"):
    """A compiled, committed project whose init tasks append their names to a log outside it."""
    box.env["INIT_LOG"] = str(box.root / "init.log")
    path = compiled(box, box.project(name, toml, files))
    box.commit(path)
    return path


def ran(box):
    """Every init task started in this sandbox so far, in order."""
    log = box.root / "init.log"
    return log.read_text().split() if log.exists() else []


def step(result, name):
    """The detail of one named step of an `up`."""
    found = [entry.get("detail") for entry in result["steps"] if entry["step"] == name]
    check(found, f"no {name} step in {result['steps']}")
    return found[0]


def sql(box, path, statement):
    """What the checkout's own Postgres answers."""
    return box.stack("exec", "--", "psql", "-qAtX", "-c", statement, cwd=path).ok().out.strip()


def rows(box, path):
    """How many items the checkout's database holds."""
    return int(sql(box, path, "select count(*) from item"))


def redis(box, path, *words):
    """What the checkout's own Redis answers."""
    return box.stack("exec", "--", "sh", "-c", 'valkey-cli -u "$REDIS_URL" "$@"', "_", *words, cwd=path).ok().out.strip()


def snapshots(box, path):
    """The project's snapshots by name."""
    return {entry["name"]: entry for entry in box.stack("snapshot", "list", "--json", cwd=path).data["snapshots"]}


def data_dir(box, path, service="redis"):
    """The data directory `up` recorded for a service of a checkout."""
    return Path(next(entry["data_dir"] for entry in listed(box)[str(path)]["services"] if entry["name"] == service))


def listed(box, *args, cwd=None):
    """The checkouts `ps` lists, by path."""
    return {entry["path"]: entry for entry in box.stack("ps", "--json", *args, cwd=cwd).data["checkouts"]}


@case("data.init_runs_once_in_order")
def _(box):
    """Init tasks run in list order once per database, survive `down`, and run again after a purge."""
    path = project(box, APP + TASKS, APP_FILES)
    check(status(box, path)["init"] == {"postgres": "pending"}, "a database that does not exist is not pending")
    first = up(box, path)["init"]["postgres"]
    check(first["status"] == "done" and first["ran"] == ["migrate", "seed"], f"first up: {first}")
    check(not up(box, path)["init"]["postgres"].get("ran"), "a second up ran init again")
    box.stack("down", cwd=path).ok()
    check(status(box, path)["init"] == {"postgres": "done"}, "down forgot completed init")
    up(box, path)
    check(ran(box) == ["migrate", "seed"] and rows(box, path) == 1, f"init ran {ran(box)}")
    box.stack("down", "--purge", cwd=path).ok()
    check(status(box, path)["init"] == {"postgres": "pending"}, "purge kept the init record")
    up(box, path)
    check(ran(box) == ["migrate", "seed"] * 2 and rows(box, path) == 1, f"after a purge init ran {ran(box)}")


@case("data.init_failure_resumes")
def _(box):
    """A failed task is named with its exit code, services stay up, and the next `up` resumes there."""
    path = project(box, APP + TASKS, {**APP_FILES, "seed.sql": BAD_SEED})
    error = box.stack("up", "--json", cwd=path).fails("init_failed", 70).json["error"]
    facts = {key: value for detail in error["details"] for key, value in detail.items()}
    check((facts["service"], facts["task"], facts["exit_code"]) == ("postgres", "seed", 9), f"details: {error['details']}")
    check("missing_table" in facts["stderr"], "the task's output is not in the error")
    now = status(box, path)
    check(now["healthy"] and now["init"] == {"postgres": "failed"}, f"after the failure: {now['healthy']} {now['init']}")
    (path / "seed.sql").write_text(APP_FILES["seed.sql"])
    fixed = up(box, path)["init"]["postgres"]
    check(fixed["status"] == "done" and fixed["ran"] == ["seed"], f"resumed: {fixed}")
    check(fixed["resumed_after"], "the result does not say it resumed")
    check(ran(box) == ["migrate", "seed", "seed"] and rows(box, path) == 1, f"ran {ran(box)}")


@case("data.init_failure_reruns_changed_tasks")
def _(box):
    """Resuming reruns a completed task whose inputs changed since it completed."""
    path = project(box, APP + TASKS, {**APP_FILES, "seed.sql": BAD_SEED})
    box.stack("up", "--json", cwd=path).fails("init_failed")
    box.write(path, {"seed.sql": APP_FILES["seed.sql"], "migrations/2.sql": "create table second (n int);\n"})
    check(up(box, path)["init"]["postgres"]["ran"] == ["migrate", "seed"], "the changed migration was skipped")
    check(sql(box, path, "select count(*) from second") == "0", "the new migration is not in the database")


@case("data.init_no_init_and_reinit")
def _(box):
    """`--no-init` leaves init pending and `--reinit` repeats it, for a service without a data directory."""
    path = project(box, WEB + 'init = ["mark"]\n' + WEB.replace("web", "other")
                   + "[tasks.mark]\nservices = [\"web\"]\nrun = 'curl -sf \"$WEB_URL\" >/dev/null && echo mark >>\"$INIT_LOG\"'\n")
    up(box, path, "--no-init")
    check(status(box, path)["init"]["web"] == "pending" and not ran(box), "--no-init ran or recorded init")
    up(box, path)
    box.stack("down", cwd=path).ok()
    up(box, path)
    check(ran(box) == ["mark"], f"once per checkout, not {ran(box)}")
    check(up(box, path, "--reinit", "web")["init"]["web"]["ran"] == ["mark"] and len(ran(box)) == 2, "--reinit did not rerun")
    box.stack("up", "--reinit", "web", "--no-init", "--json", cwd=path).fails("usage", 2)
    box.stack("up", "--reinit", "other", "--json", cwd=path).fails("init_invalid", 70)
    check(len(ran(box)) == 2, "a refused command ran init")


@case("data.init_stale_inputs")
def _(box):
    """Adding, removing, renaming, editing or chmodding an input is stale; undoing it or touching ignored files is not."""
    path = project(box, APP + TASKS, {**APP_FILES, "migrations/deep/note.txt": "a"})
    up(box, path)
    folder = path / "migrations"
    note = folder / "deep/note.txt"
    changes = {
        "add": (lambda: (folder / "2.sql").write_text(""), lambda: (folder / "2.sql").unlink()),
        "remove": (note.unlink, lambda: note.write_text("a")),
        "rename": (lambda: note.rename(folder / "deep/other"), lambda: (folder / "deep/other").rename(note)),
        "edit": (lambda: note.write_text("b"), lambda: note.write_text("a")),
        "chmod": (lambda: note.chmod(0o755), lambda: note.chmod(0o644)),
    }
    for name, (change, undo) in changes.items():
        change()
        check(status(box, path)["init"]["postgres"] == "stale", f"{name} is not stale")
        undo()
        check(status(box, path)["init"]["postgres"] == "done", f"undoing {name} is not done again")
    box.write(path, {"migrations/.DS_Store": "x", "migrations/a.pyc": "x", "migrations/__pycache__/b.sql": "x"})
    check(status(box, path)["init"]["postgres"] == "done", "ignored files made init stale")


@case("data.init_stale_warns_and_keeps_data")
def _(box):
    """Stale init never reruns by itself: `up` and `run` warn and work, and `--reinit` keeps the rows."""
    path = project(box, APP + TASKS, APP_FILES)
    up(box, path)
    sql(box, path, "insert into item values (2)")
    box.write(path, {"migrations/2.sql": "create table if not exists second (n int);\n"})
    result = up(box, path)
    check(result["init"]["postgres"]["status"] == "stale" and "postgres" in str(result.get("warnings")), f"up: {result}")
    captured = box.stack("run", "--json", "count", cwd=path).data
    check(captured["stdout"].strip() == "2" and "postgres" in str(captured["warnings"]), f"run: {captured}")
    plain = box.stack("run", "count", cwd=path).ok()
    check(plain.out.strip() == "2" and "--reinit postgres" in plain.err, f"plain run: {plain.brief}")
    check(ran(box) == ["migrate", "seed"], "a stale database was initialised again")
    check(up(box, path, "--reinit", "postgres")["init"]["postgres"]["ran"] == ["migrate", "seed"], "--reinit skipped a task")
    check(rows(box, path) == 3 and sql(box, path, "select count(*) from second") == "0", "--reinit did not run on the kept data")
    check(status(box, path)["init"]["postgres"] == "done", "init is still stale")


@case("data.up_sees_input_edit_at_once")
def _(box):
    """Plain `up` reports stale init straight after an edit that keeps the file's size and time."""
    path = project(box, FILL, {"value.txt": "one\n"})
    up(box, path)
    target = path / "value.txt"
    before = target.stat()
    target.write_text("two\n")
    os.utime(target, ns=(before.st_atime_ns, before.st_mtime_ns))
    result = up(box, path)
    check(result["init"]["redis"]["status"] == "stale" and result.get("warnings"), f"up: {result['init']}")
    target.write_text("one\n")
    check(up(box, path)["init"]["redis"]["status"] == "done", "restoring the contents is still stale")


@case("data.init_invalid_definitions")
def _(box):
    """Unknown, repeated or unreachable init tasks and unusable inputs fail `compile` with `init_invalid`."""
    path = project(box, FILL, {"value.txt": "one\n"})
    (path / "link.txt").symlink_to("value.txt")
    good = (path / "stack.toml").read_text()
    changes = {
        "unknown task": ('["fill"]', '["nope"]'), "repeated task": ('["fill"]', '["fill", "fill"]'),
        "no services": ('services = ["redis"]', "services = []"), "no match": ("value.txt\"]", "values/*.txt\"]"),
        "absolute": ('"value.txt"', '"/etc/hosts"'), "parent": ('"value.txt"', '"../value.txt"'),
        "symlink": ('"value.txt"', '"link.txt"'), "ignored": ('"value.txt"', '".git/HEAD"'),
        "unknown service": ("[tasks.fill]", '[services.ghost]\ninit = ["fill"]\n[tasks.fill]'),
    }
    for name, (old, new) in changes.items():
        check(old in good, f"{name}: fixture")
        (path / "stack.toml").write_text(good.replace(old, new))
        result = box.stack("compile", "--json", cwd=path)
        check(result.code == 70 and result.json["error"]["code"] == "init_invalid", f"{name}: {result.brief}")
    (path / "stack.toml").write_text(good)
    box.stack("compile", "--locked", cwd=path).ok()


@case("data.init_task_edits_own_input")
def _(box):
    """A task that changes its own inputs fails `up`, naming the file, and runs again next time."""
    path = project(box, FILL.replace("run = '", "run = '[ -e seen ] || { touch seen; echo more >>value.txt; }; "), {"value.txt": "one\n"})
    result = box.stack("up", "--json", cwd=path).fails()
    check("value.txt" in str(result.json["error"]), f"the changed input is not named: {result.brief}")
    check(status(box, path)["init"]["redis"] != "done", "init counts as done")
    check(up(box, path)["init"]["redis"]["ran"] == ["fill"] and len(ran(box)) == 2, "the task did not run again")


@case("data.snapshot_crosses_worktrees")
def _(box):
    """A snapshot fills another worktree without init; each keeps its own copy, port and later writes."""
    path = project(box, APP + REDIS + TASKS, APP_FILES)
    source = up(box, path)
    redis(box, path, "set", "k", "base")
    saved = box.stack("snapshot", "save", "seeded", "--json", cwd=path).data
    check(set(saved["services"]) == {"postgres", "redis"} and status(box, path)["healthy"], "save left services down")
    other = box.worktree(path, "w")
    result = up(box, other, "--from-snapshot", "seeded")
    check({r["service"] for r in step(result, "restore_snapshot")["restored"]} == {"postgres", "redis"}, "not restored")
    check(result["init"]["postgres"]["status"] == "done" and ran(box) == ["migrate", "seed"], "init ran on restored data")
    check(not set(ports(result).values()) & set(ports(source).values()), "the worktrees share a port")
    check(rows(box, other) == 1 and redis(box, other, "get", "k") == "base", "the data is not the snapshot's")
    sql(box, other, "insert into item values (2)")
    redis(box, other, "set", "k", "mine")
    check(rows(box, path) == 1 and redis(box, path, "get", "k") == "base", "a write reached the source")
    again = step(up(box, other, "--from-snapshot", "seeded"), "restore_snapshot")
    check(len(again["skipped"]) == 2 and not again["restored"], f"second up: {again}")
    check(rows(box, other) == 2 and redis(box, other, "get", "k") == "mine", "local data was replaced")


@case("data.snapshot_restore_replaces")
def _(box):
    """`restore` returns exactly the saved services to their saved data and restarts what depends on them."""
    path = project(box, APP + REDIS + WEB + 'depends_on = ["postgres"]\n' + TASKS, APP_FILES)
    up(box, path)
    redis(box, path, "set", "k", "old")
    box.stack("snapshot", "save", "both", cwd=path).ok()
    redis(box, path, "set", "k", "new")
    sql(box, path, "insert into item values (2)")
    box.stack("snapshot", "save", "cache", "--service", "redis", cwd=path).ok()
    check(set(snapshots(box, path)["cache"]["services"]) == {"redis"}, "--service did not narrow the snapshot")
    before = {c["service"]: c["pid"] for c in status(box, path)["checks"]}
    box.stack("snapshot", "restore", "both", cwd=path).ok()
    check(rows(box, path) == 1 and redis(box, path, "get", "k") == "old", "the saved data is not back")
    now = status(box, path)
    check(now["healthy"] and now["init"]["postgres"] == "done", f"after restore: {now['init']}")
    check({c["service"]: c["pid"] for c in now["checks"]}["web"] != before["web"], "a dependent kept running on replaced data")
    sql(box, path, "insert into item values (3)")
    box.stack("snapshot", "restore", "cache", cwd=path).ok()
    check(rows(box, path) == 2 and redis(box, path, "get", "k") == "new", "restoring one service touched another")


@case("data.snapshot_names")
def _(box):
    """Names are shared by a repository's worktrees only, never overwritten without `--force`, and removable."""
    path = project(box, REDIS)
    up(box, path)
    redis(box, path, "set", "k", "one")
    box.stack("snapshot", "save", "s", cwd=path).ok()
    redis(box, path, "set", "k", "two")
    box.stack("snapshot", "save", "s", "--json", cwd=path).fails("snapshot_exists", 70)
    tree = box.worktree(path, "w")
    up(box, tree, "--from-snapshot", "s")
    check(redis(box, tree, "get", "k") == "one", "a refused save changed the snapshot")
    box.stack("snapshot", "save", "s", "--force", cwd=path).ok()
    box.stack("snapshot", "restore", "s", cwd=tree).ok()
    check(redis(box, tree, "get", "k") == "two", "--force kept the old data")
    clone = box.root / "clone"
    box.git(box.root, "clone", "-q", str(path), str(clone))
    box.checkouts.append(clone)
    check(not snapshots(box, clone) and list(snapshots(box, tree)) == ["s"], "snapshots are not shared per repository")
    box.stack("up", "--from-snapshot", "s", "--json", cwd=clone).fails("snapshot_not_found", 70)
    check(not status(box, clone)["started"], "a missing snapshot still started services")
    box.stack("snapshot", "rm", "s", cwd=tree).ok()
    check(not snapshots(box, path), "rm kept the snapshot")
    for verb in ("rm", "restore"):
        box.stack("snapshot", verb, "s", "--json", cwd=path).fails("snapshot_not_found", 70)
    check(redis(box, path, "get", "k") == "two", "a refused restore changed the data")


@case("data.snapshot_refusals")
def _(box):
    """Missing data, unsupported services, another preset and damaged snapshots are refused with nothing changed."""
    path = project(box, REDIS.replace("services.redis", "services.db") + WEB)
    box.stack("snapshot", "save", "s", "--json", cwd=path).fails("snapshot_failed", 70)
    up(box, path)
    redis(box, path, "set", "k", "kept")
    box.stack("snapshot", "save", "w", "--service", "web", "--json", cwd=path).fails("snapshot_unsupported", 70)
    check(not snapshots(box, path), "a refused save left a snapshot")
    box.stack("snapshot", "save", "s", cwd=path).ok()
    other = box.worktree(path, "w")
    (other / "stack.toml").write_text((path / "stack.toml").read_text().replace('preset = "redis"', 'preset = "postgres"\nversion = "17"'))
    compiled(box, other)
    box.stack("up", "--from-snapshot", "s", "--json", cwd=other).fails("snapshot_incompatible", 70)
    check(not status(box, other)["started"], "an incompatible snapshot still started services")
    stored = [f for f in (box.root / "s/snapshots").rglob("*") if f.is_file() and "/db/" in str(f) and f.stat().st_size]
    check(stored, "found no stored data to damage")
    with stored[0].open("ab") as target:
        target.write(b"damage")
    box.stack("snapshot", "restore", "s", "--json", cwd=path).fails("snapshot_invalid", 70)
    third = box.worktree(path, "v")
    box.stack("up", "--from-snapshot", "s", "--json", cwd=third).fails("snapshot_invalid", 70)
    check(not status(box, third)["started"], "a damaged snapshot still started services")
    up(box, path)
    check(redis(box, path, "get", "k") == "kept", "a refused restore changed the data")


@case("data.snapshot_damage_beside_local_data")
def _(box):
    """Damage to a service that would be skipped still stops `up --from-snapshot` before anything is filled or started."""
    path = project(box, PG + REDIS)
    up(box, path)
    box.stack("snapshot", "save", "s", cwd=path).ok()
    redis(box, path, "set", "k", "mine")
    empty = data_dir(box, path, "postgres")
    box.stack("down", cwd=path).ok()
    shutil.rmtree(empty)
    stored = next(f for f in (box.root / "s/snapshots").rglob("*") if f.is_file() and "/redis/" in str(f) and f.stat().st_size)
    stored.write_bytes(stored.read_bytes() + b"x")
    box.stack("up", "--from-snapshot", "s", "--json", cwd=path).fails("snapshot_invalid", 70)
    check(not empty.exists() and not status(box, path)["started"], "a damaged snapshot was partly used")
    up(box, path)
    check(redis(box, path, "get", "k") == "mine", "a refused restore changed local data")


@case("data.snapshot_replaced_during_restore")
def _(box):
    """A restore refuses a snapshot that another checkout saves anew while the restore waits for services to stop."""
    path = project(box, REDIS, {"slow.py": SLOW_PY})
    tree = box.worktree(path, "w")
    up(box, tree)
    slow = '[services.slow]\nrun = "exec /usr/bin/python3 $PWD/slow.py"\ndepends_on = ["redis"]\n'
    (path / "stack.toml").write_text(LOCK + REDIS + slow)
    compiled(box, path)
    up(box, path)
    box.stack("snapshot", "save", "s", cwd=path).ok()
    redis(box, path, "set", "k", "local")
    (path / "stopping").unlink()
    child = box.popen("snapshot", "restore", "s", "--json", cwd=path, stdout=subprocess.PIPE, text=True)
    wait_until(lambda: (path / "stopping").exists(), message="the restore never stopped the service")
    box.stack("snapshot", "save", "s", "--force", cwd=tree).ok()
    check(child.poll() is None, "the restore ended before the new save")
    error = json.loads(child.communicate(timeout=60)[0]).get("error", {})
    check(child.returncode == 70 and error.get("code") == "snapshot_failed", f"exit {child.returncode}: {error}")
    up(box, path)
    check(redis(box, path, "get", "k") == "local", "a refused restore changed the data")


@case("data.sibling_projects_are_separate")
def _(box):
    """Two projects in one repository never share secrets or snapshots; each shares its own across worktrees."""
    root = box.project("p", files={f"{name}/stack.toml": LOCK + REDIS for name in "ab"})
    for name in "ab":
        compiled(box, root / name)
    box.commit(root)
    tree = box.worktree(root, "w")
    box.checkouts += [root / "a"]
    up(box, root / "a")
    box.stack("snapshot", "save", "s", cwd=root / "a").ok()
    box.stack("secrets", "set", "API_KEY", cwd=root / "a", input="value-of-a").ok()
    for place in (root, tree):
        for name, keys, names in (("a", ["API_KEY"], ["s"]), ("b", [], [])):
            found = box.stack("secrets", "list", "--json", cwd=place / name).data["keys"], list(snapshots(box, place / name))
            check(found == (keys, names), f"{place.name}/{name} sees {found}")


@case("data.secrets_refuses_exposed_stores")
def _(box):
    """A store inside a checkout or Git directory, or one that is a link, is refused without writing anywhere."""
    path = project(box, BARE)
    tree = box.worktree(path, "w")
    for place in (path / "state", tree / "state", path / ".git/state"):
        box.stack("secrets", "set", "API_KEY", "--json", cwd=path, input=SECRET, env={"STACK_STATE_DIR": str(place)}).fails("secret_store_invalid", 70)
        check(not any(SECRET.encode() in f.read_bytes() for f in place.rglob("*") if f.is_file()), f"the value was written to {place}")
    box.stack("secrets", "set", "API_KEY", cwd=path, input=SECRET).ok()
    store = next(f for f in (box.root / "s/secrets").iterdir() if f.suffix == ".json")
    target = box.root / "target.json"
    store.rename(target)
    before = target.read_bytes()
    for link in (store.symlink_to, lambda real: os.link(real, store)):
        link(target)
        for command in (["set", "B_KEY"], ["rm", "API_KEY"], ["list"]):
            box.stack("secrets", *command, "--json", cwd=path, input="another-value").fails("secret_store_invalid", 70)
        box.stack("exec", "--json", "--secret", "API_KEY", "--", "true", cwd=path).fails("secret_store_invalid", 70)
        check(target.read_bytes() == before, "a refused command wrote through the link")
        store.unlink()


@case("data.snapshot_carries_init_state")
def _(box):
    """Restored data resumes failed init, runs init never run, and is stale when the worktree has a new migration."""
    path = project(box, APP + TASKS, {**APP_FILES, "seed.sql": BAD_SEED})
    box.stack("up", "--json", cwd=path).fails("init_failed")
    box.stack("snapshot", "save", "half", cwd=path).ok()
    box.stack("down", "--purge", cwd=path).ok()
    up(box, path, "--no-init")
    box.stack("snapshot", "save", "raw", cwd=path).ok()
    box.write(path, {"seed.sql": APP_FILES["seed.sql"]})
    box.stack("down", "--purge", cwd=path).ok()
    check(up(box, path, "--from-snapshot", "half")["init"]["postgres"]["ran"] == ["seed"], "failed init did not resume")
    check(rows(box, path) == 1, "the resumed data is wrong")
    box.stack("snapshot", "save", "full", cwd=path).ok()
    box.stack("down", "--purge", cwd=path).ok()
    check(up(box, path, "--from-snapshot", "raw")["init"]["postgres"]["ran"] == ["migrate", "seed"], "pending init did not run")
    box.stack("down", "--purge", cwd=path).ok()
    box.write(path, {"migrations/2.sql": "create table second (n int);\n"})
    before = len(ran(box))
    result = up(box, path, "--from-snapshot", "full")
    check(result["init"]["postgres"]["status"] == "stale" and result.get("warnings"), f"a new migration: {result['init']}")
    check(len(ran(box)) == before and sql(box, path, "select to_regclass('second') is null") == "t", "init ran on stale restored data")


def clusters(box):
    """Every directory in Stack's state that holds a whole or partial Postgres cluster."""
    return {folder for folder, _, files in os.walk(box.root / "s") if "PG_VERSION" in files and "/base/" not in folder}


def killed(box, path, probe, *args):
    """SIGKILL a command as soon as `probe` holds and return what it saw, or None if the command ended first."""
    child = box.popen(*args, cwd=path, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    deadline = time.monotonic() + 60
    while child.poll() is None and not probe():
        check(time.monotonic() < deadline, f"{args} neither got there nor ended")
    ended = child.poll() is not None
    child.kill()
    child.wait()
    return None if ended else probe()


def swapping(box):
    """The journal of a restore that has begun, and not finished, to replace data directories."""
    for file in (box.root / "s/init").glob("*.restore.json"):
        with contextlib.suppress(OSError, ValueError):
            journal = json.loads(file.read_text())
            return {**journal, "file": file} if journal["phase"] == "swapping" else None


def change(box, path):
    """Give the checkout local data that differs from its snapshot `s`: two rows and a new key."""
    redis(box, path, "set", "k", "new")
    sql(box, path, "truncate item; insert into item values (1), (2)")


def half_restored(box, path):
    """Kill `restore s` with Postgres replaced and Redis not, and return its journal's swaps by service."""
    for _ in range(12):
        change(box, path)
        journal = killed(box, path, lambda: swapping(box), "snapshot", "restore", "s")
        if journal:
            swaps = {swap["service"]: swap for swap in journal["swaps"]}
            for service, swap in swaps.items():
                live, other = Path(swap["dir"]), Path(swap["fresh"])
                if (live.stat().st_ino == swap["new"][1]) != (service == "postgres"):
                    live.rename(live.with_name("turning"))
                    other.rename(live)
                    live.with_name("turning").rename(other)
            return journal["file"], swaps
        up(box, path)
    raise AssertionError("never caught a restore between its two replacements")


def seeded(box):
    """A checkout with both databases, a snapshot `s` of one row and k=old, and different local data."""
    path = project(box, APP + REDIS + TASKS, APP_FILES)
    up(box, path)
    redis(box, path, "set", "k", "old")
    box.stack("snapshot", "save", "s", cwd=path).ok()
    return path


@case("data.restore_killed_is_all_or_nothing")
def _(box):
    """A restore killed while copying or between two replacements is undone whole by `up`, and `down --purge` leaves nothing."""
    path = seeded(box)
    change(box, path)
    before = clusters(box)
    killed(box, path, lambda: clusters(box) - before, "snapshot", "restore", "s")
    up(box, path)
    found = rows(box, path), redis(box, path, "get", "k")
    check(found in ((2, "new"), (1, "old")), f"half a restore: {found}")
    half_restored(box, path)
    box.stack("restart", "--json", cwd=path).fails("restore_incomplete", 70)
    check(up(box, path)["init"]["postgres"]["status"] == "done", "init state was lost")
    found = rows(box, path), redis(box, path, "get", "k")
    check(found == (2, "new"), f"an interrupted replacement was not undone: {found}")
    box.stack("snapshot", "restore", "s", cwd=path).ok()
    check((rows(box, path), redis(box, path, "get", "k")) == (1, "old"), "the retried restore is wrong")
    journal, swaps = half_restored(box, path)
    check(box.stack("down", "--purge", "--json", cwd=path).data["purge"]["complete"], "the purge is incomplete")
    left = [place for swap in swaps.values() for place in (swap["dir"], swap["fresh"], swap["aside"]) if os.path.exists(place)]
    check(not left and not journal.exists(), f"purge left {left}")
    check(status(box, path)["init"]["postgres"] == "pending" and ran(box) == ["migrate", "seed"], f"init ran {ran(box)}")


@case("data.restore_that_cannot_be_undone_is_refused")
def _(box):
    """When a half-restored directory is no longer the one Stack placed, nothing starts or is deleted until it is moved back by hand."""
    path = seeded(box)
    journal, swaps = half_restored(box, path)
    live, old = Path(swaps["postgres"]["dir"]), Path(swaps["postgres"]["fresh"])
    live.rename(live.with_name("moved"))
    shutil.copytree(live.with_name("moved"), live)
    for command in (["up"], ["restart"], ["down", "--purge"]):
        error = box.stack(*command, "--json", cwd=path).fails("restore_incomplete", 70).json["error"]
        check(str(journal) in json.dumps(error["details"]), f"{command} does not name the journal: {error}")
        named = [entry for detail in error["details"] for entry in detail.get("services", []) if entry["outcome"] == "manual_recovery"]
        check(command == ["restart"] or [(e["service"], e["old_data"]) for e in named] == [("postgres", str(old))], f"{command}: {error['details']}")
    check(old.is_dir() and live.is_dir() and Path(swaps["redis"]["dir"]).is_dir(), "a refused command deleted data")
    check(not any(entry["ready"] for entry in status(box, path)["checks"]), "a service runs on unproven data")
    shutil.rmtree(live)
    old.rename(live)
    journal.unlink()
    up(box, path)
    check((rows(box, path), redis(box, path, "get", "k")) == (2, "new"), "the documented recovery lost local data")


@case("data.restore_killed_leaves_nothing", "goal")
def _(box):
    """Once a killed `up --from-snapshot` is retried, no partial copy of the database stays on disk."""
    path = project(box, APP + TASKS, APP_FILES)
    up(box, path)
    box.stack("snapshot", "save", "s", "--packed", cwd=path).ok()
    before = clusters(box)
    tree = box.worktree(path, "w")
    while not killed(box, tree, lambda: clusters(box) - before, "up", "--from-snapshot", "s"):
        box.stack("down", "--purge", cwd=tree).ok()
    up(box, tree, "--from-snapshot", "s")
    check(rows(box, tree) == 1, "the retry did not restore the data")
    box.stack("gc", cwd=tree).ok()
    left = clusters(box) - before - {str(data_dir(box, tree, "postgres"))}
    check(not left, f"left behind: {sorted(left)}")


@case("data.prepared_outcomes")
def _(box):
    """`--prepared` builds once, fills the next worktree from that build, then keeps each one's own data."""
    path = project(box, APP + REDIS + TASKS, APP_FILES)
    built = up(box, path, "--prepared")
    check(step(built, "prepared")["outcome"] == "built" and rows(box, path) == 1, f"first: {built['steps']}")
    tree = box.worktree(path, "w")
    hit = up(box, tree, "--prepared")
    check(step(hit, "prepared")["outcome"] == "hit" and hit["init"]["postgres"]["status"] == "done", f"second: {hit['steps']}")
    check(ran(box) == ["migrate", "seed"], f"init ran {ran(box)}")
    sql(box, tree, "insert into item values (2)")
    check(rows(box, path) == 1, "prepared copies share data")
    check(step(up(box, tree, "--prepared"), "prepared")["outcome"] == "existing" and rows(box, tree) == 2, "existing data was replaced")
    entries = snapshots(box, path)
    check(len(entries) == 1 and all(n.startswith("prepared-") and e["prepared_key"] for n, e in entries.items()), f"list: {entries}")
    box.stack("snapshot", "rm", next(iter(entries)), cwd=path).ok()
    box.stack("down", "--purge", cwd=tree).ok()
    check(box.stack("run", "--up", "--prepared", "count", cwd=tree).ok().out.strip() == "1", "run --up --prepared gave the wrong data")
    check(ran(box) == ["migrate", "seed"] * 2, "a removed build was still used")


@case("data.prepared_stale_needs_a_choice")
def _(box):
    """Stale prepared data stops both commands before the task; `--replace-stale` resets every prepared database."""
    path = project(box, APP + REDIS + TASKS + '[tasks.touch]\nservices = []\nrun = "touch touched"\n', APP_FILES)
    up(box, path, "--prepared")
    sql(box, path, "insert into item values (2)")
    redis(box, path, "set", "k", "mine")
    check(box.stack("run", "--up", "--prepared", "--replace-stale", "count", cwd=path).ok().out.strip() == "2", "current data was replaced")
    box.write(path, {"migrations/2.sql": "create table if not exists second (n int);\n"})
    box.stack("up", "--prepared", "--json", cwd=path).fails("init_stale", 70)
    box.stack("run", "--up", "--prepared", "--json", "touch", cwd=path).fails("init_stale", 70)
    check(not (path / "touched").exists() and rows(box, path) == 2, "a refused command ran or changed data")
    replaced = up(box, path, "--prepared", "--replace-stale")
    check(step(replaced, "prepared")["replaced_stale"] is True, f"steps: {replaced['steps']}")
    check(rows(box, path) == 1 and redis(box, path, "exists", "k") == "0", "local rows survived --replace-stale")
    check(sql(box, path, "select count(*) from second") == "0", "the new migration is missing")
    box.write(path, {"migrations/3.sql": "create table if not exists third (n int);\n"})
    sql(box, path, "insert into item values (3)")
    up(box, path, "--reinit", "postgres")
    check(step(up(box, path, "--prepared"), "prepared")["outcome"] == "existing" and rows(box, path) == 3, "--reinit did not keep the rows")


@case("data.prepared_failed_build")
def _(box):
    """A failed build publishes nothing and never costs local data, whether init or a replacement failed."""
    path = project(box, APP + REDIS + TASKS, {**APP_FILES, "seed.sql": BAD_SEED})
    box.stack("up", "--prepared", "--json", cwd=path).fails("init_failed", 70)
    check(not snapshots(box, path), "a failed build was published")
    sql(box, path, "insert into item values (7)")
    box.write(path, {"seed.sql": APP_FILES["seed.sql"]})
    fixed = up(box, path, "--prepared", "--replace-stale")
    check(step(fixed, "prepared")["outcome"] == "existing" and rows(box, path) == 2, f"local rows were lost: {fixed['steps']}")
    check(not snapshots(box, path), "local data was published")
    tree = box.worktree(path, "w")
    box.write(tree, {"seed.sql": APP_FILES["seed.sql"]})
    check(step(up(box, tree, "--prepared"), "prepared")["outcome"] == "built" and rows(box, tree) == 1, "a clean checkout did not build")
    change(box, tree)
    box.write(tree, {"seed.sql": BAD_SEED})
    box.stack("up", "--prepared", "--replace-stale", "--json", cwd=tree).fails("init_failed", 70)
    box.write(tree, {"seed.sql": APP_FILES["seed.sql"]})
    check(step(up(box, tree, "--prepared"), "prepared")["outcome"] == "existing", "a failed replacement was kept")
    check((rows(box, tree), redis(box, tree, "get", "k")) == (2, "new"), "a failed replacement lost local data")


@case("data.prepared_misuse")
def _(box):
    """Conflicting flags are usage errors, and init without inputs or with secrets is never prepared."""
    path = project(box, FILL, {"value.txt": "one\n"})
    for flags in (["--replace-stale"], ["--prepared", "--from-snapshot", "s"], ["--prepared", "--no-init"], ["--prepared", "--reinit", "redis"]):
        box.stack("up", *flags, "--json", cwd=path).fails("usage", 2)
    box.stack("run", "--prepared", "--json", "fill", cwd=path).fails("usage", 2)
    box.stack("secrets", "set", "API_KEY", cwd=path, input=SECRET).ok()
    good = (path / "stack.toml").read_text()
    for name, text in {"no inputs": good.replace('inputs = ["value.txt"]\n', ""), "secret": good + 'secrets = ["API_KEY"]\n'}.items():
        (path / "stack.toml").write_text(text)
        compiled(box, path)
        result = box.stack("up", "--prepared", "--json", cwd=path).fails(exit_code=70)
        check(not result.json["error"]["retryable"], f"{name}: retrying cannot help: {result.brief}")
        check(not ran(box) and not snapshots(box, path) and not status(box, path)["started"], f"{name}: something ran")


@case("data.prepared_keeps_recent_builds", "goal")
def _(box):
    """Six data variants visited twice run init six times, and each visit sees its own data."""
    path = project(box, FILL, {"value.txt": "0"})
    for value in "012345" * 2:
        (path / "value.txt").write_text(value)
        up(box, path, "--prepared", "--replace-stale")
        check(redis(box, path, "get", "filled") == value, f"wrong data for {value}")
    check(len(ran(box)) == 6, f"init ran {len(ran(box))} times for six variants")


@case("data.prepared_build_is_guarded")
def _(box):
    """During a build its checkout is busy but answers `status`; a waiter shares the build, unless its inputs changed meanwhile."""
    path = project(box, FILL.replace("valkey-cli", 'until [ -e "$GATE" ]; do sleep 0.05; done; valkey-cli'), {"value.txt": "one\n"})
    box.env["GATE"] = str(box.root / "gate")
    trees = path, box.worktree(path, "w"), box.worktree(path, "v")

    def start(tree):
        return box.popen("up", "--prepared", "--json", cwd=tree, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)

    children = [start(path)]
    wait_until(lambda: ran(box), message="the build never started")
    children += [start(tree) for tree in trees[1:]]
    for command in (["exec", "--json", "--", "true"], ["restart", "--json"], ["env", "--json"]):
        check(box.stack(*command, cwd=path).fails("session_busy", 70).json["error"]["retryable"], f"{command} is not retryable")
    check(box.stack("status", "--json", cwd=path).json["ok"], "status is refused during a build")
    for child in children[1:]:
        blocked(child)
    check(ran(box) == ["fill"], "a waiter built beside the builder")
    (trees[2] / "value.txt").write_text("two\n")
    (box.root / "gate").touch()
    outputs = [child.communicate(timeout=60)[0] for child in children]
    check([child.returncode for child in children] == [0, 0, 0], f"failed: {outputs}")
    found = [step(json.loads(output)["data"], "prepared")["outcome"] for output in outputs]
    check(found == ["built", "hit", "built"] and len(ran(box)) == 2, f"outcomes: {found}, init ran {ran(box)}")
    check([redis(box, tree, "get", "filled") for tree in trees] == ["one", "one", "two"], "a checkout has another's data")


@case("data.prepared_key_covers_definitions")
def _(box):
    """Another `setup` or `[env]` never reuses a build even with identical files, and an uncovered nested task is refused."""
    toml = FILL.replace('init = ["fill"]', 'setup = "true"\ninit = ["fill"]')
    path = project(box, toml, {"value.txt": "one\n"})
    changes = {"p": toml, "same": toml, "setup": toml.replace('"true"', '": other"'), "env": toml + '[env]\nMODE = "x"\n'}
    for name, text in changes.items():
        tree = path if name == "p" else box.worktree(path, name)
        (tree / "stack.toml").write_text(LOCK + text)
        compiled(box, tree)
        found = step(up(box, tree, "--prepared"), "prepared")["outcome"]
        check(found == ("hit" if name == "same" else "built"), f"{name}: {found}")
    box.env["STACK"] = box.binary
    nested = toml.replace("run = '", "run = '\"$STACK\" run apply || exit 9; ") + '[tasks.apply]\nservices = ["redis"]\nrun = "touch applied"\n'
    other = project(box, nested, {"value.txt": "one\n"}, name="q")
    box.stack("up", "--prepared", "--json", cwd=other).fails("init_failed", 70)
    check(not (other / "applied").exists() and not snapshots(box, other), "a task outside the key ran in a build")
    (other / "stack.toml").write_text(LOCK + nested.replace('["value.txt"]', '["value.txt", "stack.toml"]'))
    compiled(box, other)
    box.stack("down", "--purge", cwd=other).ok()
    check(step(up(box, other, "--prepared"), "prepared")["outcome"] == "built" and (other / "applied").exists(), "a covered nested task was refused")


@case("data.secrets_store")
def _(box):
    """Imported and set values arrive exactly, are shared by worktrees only, private on disk, and outlive a purge."""
    path = project(box, BARE)
    text = "# note\nexport A_KEY=plain value # comment\nB_KEY='single # kept'\nC_KEY=\"two\\nlines\"\n"
    (path / "in.env").write_text(text)
    result = box.stack("secrets", "import", "in.env", "--json", cwd=path).data
    check((result["added"], result["updated"], result["unchanged"]) == (3, 0, 0), f"import: {result}")
    result = box.stack("secrets", "import", "-", "--json", cwd=path, input="A_KEY=changed value\nD_KEY=d\n").data
    check((result["added"], result["updated"], result["unchanged"]) == (1, 1, 0), f"second import: {result}")
    box.stack("secrets", "set", "E_KEY", cwd=path, input="ends with newline\n\n").ok()
    tree = box.worktree(path, "w")
    check(box.stack("secrets", "list", "--json", cwd=tree).data["keys"] == ["A_KEY", "B_KEY", "C_KEY", "D_KEY", "E_KEY"], "list")
    expected = {"A_KEY": "changed value", "B_KEY": "single # kept", "C_KEY": "two\nlines", "E_KEY": "ends with newline\n"}

    def grant():
        for key, value in expected.items():
            found = box.stack("exec", "--secret", key, "--", "sh", "-c", f'printf %s "${key}"', cwd=tree).ok().out
            check(found == value, f"{key} arrived as {found!r}")

    grant()
    folder = box.root / "s/secrets"
    check(folder.stat().st_mode & 0o777 == 0o700, "the store directory is not private")
    check(all(f.stat().st_mode & 0o777 == 0o600 for f in folder.iterdir()), "a store file is not private")
    box.stack("secrets", "rm", "D_KEY", cwd=tree).ok()
    box.stack("down", "--purge", cwd=path).ok()
    box.stack("gc", "--reclaim-data").ok()
    check(box.stack("secrets", "list", "--json", cwd=path).data["keys"] == sorted(expected), "purge, gc or rm changed other keys")
    grant()
    clone = box.root / "clone"
    box.git(box.root, "clone", "-q", str(path), str(clone))
    check(box.stack("secrets", "list", "--json", cwd=clone).data["keys"] == [], "a separate clone sees the store")


@case("data.secrets_rejects_bad_input")
def _(box):
    """Any bad line, name or store permission fails without changing a key or echoing a value."""
    path = project(box, BARE)
    box.stack("secrets", "set", "KEEP", cwd=path, input="original-value").ok()
    bad = {
        "duplicate": f"NEW={SECRET}\nNEW={SECRET}\n", "empty": f"NEW={SECRET}\nEMPTY=\n", "lower case": f"NEW=a\nlower={SECRET}\n",
        "open quote": f"NEW=a\nOPEN='{SECRET}\n", "no equals": f"NEW=a\n{SECRET}\n", "nul": f"NEW={SECRET}\0\n",
        "reserved": f"NEW=a\nPGPASSWORD={SECRET}\n", "too long": f"KEEP=b\nNEW={SECRET}{'x' * 65536}\n",
    }
    for name, text in bad.items():
        result = box.stack("secrets", "import", "-", "--json", cwd=path, input=text).fails(exit_code=70)
        check(result.json["error"]["code"] in ("secret_import_invalid", "invalid_secret"), f"{name}: {result.brief}")
        check(SECRET not in result.out + result.err, f"{name}: the error shows the value")
    for name in ("PATH", "STACK_X", "PGUSER", "lower"):
        result = box.stack("secrets", "set", name, "--json", cwd=path, input=SECRET).fails("invalid_secret", 70)
        check(SECRET not in result.out + result.err, f"{name}: the error shows the value")
    box.stack("secrets", "rm", "NEW", "--json", cwd=path).fails("secret_missing", 70)
    check(box.stack("secrets", "list", "--json", cwd=path).data["keys"] == ["KEEP"], "a failed command changed the keys")
    show = ("exec", "--secret", "KEEP", "--", "sh", "-c", 'printf %s "$KEEP"')
    check(box.stack(*show, cwd=path).ok().out == "original-value", "a failed import changed a value")
    store = next(f for f in (box.root / "s/secrets").iterdir() if f.suffix == ".json")
    store.chmod(0o644)
    result = box.stack("exec", "--json", *show[1:], cwd=path).fails("secret_store_invalid", 70)
    check("original-value" not in result.out + result.err, "a refused store was read out")


@case("data.secrets_never_shown")
def _(box):
    """A granted value reaches its process but no captured output, log, error, process list or other file."""
    secret = f"{SECRET}-{box.root.name}"
    path = project(box, WEB.replace('run = "', "run = 'echo service $API_KEY; ").replace('127.0.0.1"', "127.0.0.1'") + '''secrets = ["API_KEY"]
[tasks.leak]
services = []
secrets = ["API_KEY"]
run = 'echo "out $API_KEY"; echo "err $API_KEY" >&2; printf %.9s "$API_KEY"; sleep 0.1; printf %s "${API_KEY#?????????}"; printf %s "$API_KEY" | wc -c'
[tasks.hang]
services = []
secrets = ["API_KEY"]
run = 'echo "hung $API_KEY"; sleep 30'
[tasks.boom]
services = ["web"]
secrets = ["API_KEY"]
run = 'echo "boom $API_KEY"; exit 4'
''')
    seen = [box.stack("secrets", "set", "API_KEY", "--json", cwd=path, input="first-" + secret),
            box.stack("secrets", "import", "-", "--json", cwd=path, input=f"API_KEY={secret}\n")]

    def run(*args):
        seen.append(box.stack(*args, cwd=path))
        return seen[-1]

    run("up", "--json").ok()
    leaked = run("run", "--json", "leak").data
    check(leaked["stdout"].endswith(f" {len(secret)}\n") and re.fullmatch(r"err \S+\n", leaked["stderr"]), f"run: {leaked}")
    run("run", "--json", "--timeout", "1s", "hang").fails("timed_out", 124)
    check(run("exec", "--json", "--secret", "API_KEY", "--", "sh", "-c", "echo $API_KEY").data["stdout"].strip(), "exec")
    check(re.search(r"service \S", run("logs", "web").ok().out), "the service did not get the value")
    for args in (["secrets", "list"], ["logs", "--json"], ["status", "--json"], ["ps", "--json"], ["inspect", "--json"],
                 ["env", "--json"], ["env"], ["doctor", "--json"], ["restart", "web", "--json"]):
        run(*args).ok()
    (path / "stack.toml").write_text((path / "stack.toml").read_text().replace('port = "auto"\n', 'port = "auto"\ninit = ["boom"]\n'))
    run("compile", "--json").ok()
    check("boom " in run("up", "--json").fails("init_failed", 70).out, "the failed task's output is missing")
    for result in seen:
        check(secret not in result.out + result.err, f"`stack {' '.join(result.args)}` shows the value")
    listing = subprocess.run(["ps", "-axww", "-o", "command="], capture_output=True, text=True).stdout
    check(secret not in listing, "a process shows the value in its arguments")
    store = box.root / "s/secrets"
    for file in box.root.rglob("*"):
        if file.is_file() and not file.is_symlink() and store not in file.parents:
            check(secret.encode() not in file.read_bytes(), f"{file} holds the value")


@case("data.secrets_grants")
def _(box):
    """Only declared or requested names are granted; a rotation needs a restart, and a missing one stops nothing."""
    box.env["SEEN"] = str(box.root / "seen")
    path = project(box, WEB.replace('run = "', "run = 'printf %s \"$API_KEY\" >\"$SEEN\"; ").replace('127.0.0.1"', "127.0.0.1'") + '''secrets = ["API_KEY"]
[tasks.none]
services = []
run = 'echo "[$API_KEY]"'
[tasks.some]
services = []
secrets = ["API_KEY"]
run = 'touch granted; echo "[$API_KEY]"'
''')
    seen = box.root / "seen"
    box.stack("up", "--json", cwd=path).fails("secret_missing", 70)
    check(not status(box, path)["started"], "a service started without its secret")
    box.stack("secrets", "set", "API_KEY", cwd=path, input="value-one").ok()
    up(box, path)
    check(seen.read_text() == "value-one", "the service got another value")
    check(box.stack("run", "none", cwd=path).ok().out == "[]\n", "an undeclared task got the value")
    check(box.stack("exec", "--", "sh", "-c", 'echo "[$API_KEY]"', cwd=path).ok().out == "[]\n", "a plain exec got the value")
    box.stack("secrets", "set", "API_KEY", cwd=path, input="value-two").ok()
    up(box, path)
    check(seen.read_text() == "value-one", "up restarted an unchanged service")
    box.stack("restart", "web", cwd=path).ok()
    check(seen.read_text() == "value-two", "restart kept the old value")
    box.stack("secrets", "set", "API_KEY", cwd=path, input="short").ok()
    box.stack("run", "--json", "some", cwd=path).fails("secret_unsupported", 70)
    box.stack("secrets", "rm", "API_KEY", cwd=path).ok()
    box.stack("run", "--json", "some", cwd=path).fails("secret_missing", 70)
    check(not (path / "granted").exists(), "a refused task ran")
    box.stack("restart", "web", "--json", cwd=path).fails("secret_missing", 70)
    check(status(box, path)["healthy"], "a restart that cannot be granted stopped a healthy service")


@case("data.gc_expired_lease")
def _(box):
    """`gc --dry-run` only names an expired session; `gc` stops it, keeps its data and leaves live ones alone."""
    path = project(box, REDIS)
    tree = box.worktree(path, "w")
    up(box, path)
    pid = up(box, tree, "--ttl", "1s")["checks"][0]["pid"]
    redis(box, tree, "set", "k", "kept")
    wait_until(lambda: listed(box)[str(tree)]["lease"]["expired"], message="the lease never expired")
    plan = box.stack("gc", "--dry-run", "--json").data["would_reclaim"]
    check([(p["project"], p["action"]) for p in plan] == [(str(tree), "stop")], f"plan: {plan}")
    check(alive(pid) and listed(box)[str(tree)]["state"] == "running", "--dry-run stopped a service")
    done = box.stack("gc", "--json").data["reclaimed"]
    check([(r["project"], r["stopped"]) for r in done] == [(str(tree), True)], f"gc: {done}")
    check(not alive(pid) and not status(box, tree)["started"], "the expired service still runs")
    check(status(box, path)["healthy"], "gc stopped a session that has no lease")
    up(box, tree)
    check(redis(box, tree, "get", "k") == "kept", "gc lost the data")


def busy(box, *lease, expire=lambda: time.sleep(2.1)):
    """Neither `gc` nor another checkout's `up` reclaims an expired session while a command runs in it."""
    path = project(box, REDIS)
    tree = box.worktree(path, "w")
    pid = up(box, tree, *lease)["checks"][0]["pid"]
    child = box.popen("exec", "--", "sh", "-c", "touch on; until [ -e go ]; do sleep 0.05; done", cwd=tree)
    wait_until(lambda: (tree / "on").exists(), message="the command never ran")
    expire()
    check(listed(box)[str(tree)]["lease"]["expired"], "the lease did not expire")
    done = box.stack("gc", "--json").data["reclaimed"]
    check(alive(pid) and not done, f"gc reclaimed a busy session: {done}")
    up(box, path)
    check(alive(pid), "`up` reclaimed a busy session")
    (tree / "go").touch()
    check(child.wait(20) == 0, "the command was disturbed")


@case("data.gc_spares_a_busy_ttl_session")
def _(box):
    """A session whose TTL ran out survives `gc` and another `up` while its command runs."""
    busy(box, "--ttl", "1s")


@case("data.gc_spares_a_busy_owned_session")
def _(box):
    """A session whose owner exited survives `gc` and another `up` while its command runs."""
    owner = subprocess.Popen(["/bin/sleep", "60"])

    def leave():
        owner.kill()
        owner.wait()

    try:
        busy(box, "--owner-pid", owner.pid, expire=leave)
    finally:
        leave()


@case("data.gc_unreadable_session")
def _(box):
    """`gc` names a checkout whose record it cannot read, touches nothing of it, and still reclaims the others."""
    path = project(box, REDIS)
    trees = [box.worktree(path, name) for name in "ab"]
    pids = [up(box, tree, "--ttl", "1s")["checks"][0]["pid"] for tree in trees]
    kept = data_dir(box, trees[0])
    wait_until(lambda: all(entry["lease"]["expired"] for entry in listed(box, "--state", "running").values()), message="no lease expired")
    (trees[0] / ".stack/session.json").write_text("{broken")
    plan = box.stack("gc", "--dry-run", "--json").data
    check([entry["project"] for entry in plan["unreadable"]] == [str(trees[0])], f"unreadable: {plan}")
    check([entry["project"] for entry in plan["would_reclaim"]] == [str(trees[1])], f"plan: {plan}")
    error = box.stack("gc", "--reclaim-data", "--json").fails("gc_incomplete", 70).json["error"]
    check(str(trees[0]) in [d["project"] for d in error["details"] if not d["stopped"]], f"details: {error['details']}")
    check([alive(pid) for pid in pids] == [True, False] and kept.is_dir(), "gc stopped the wrong session or removed data")
    check(box.stack("down", "--json", cwd=trees[0]).data["confirmed"] and not alive(pids[0]), "`down` did not recover the checkout")


@case("data.gc_deleted_checkout")
def _(box):
    """`gc` stops a deleted checkout's services and reports its data, which only `--reclaim-data` removes."""
    path = project(box, REDIS)
    tree = box.worktree(path, "w")
    up(box, path)
    pid = up(box, tree)["checks"][0]["pid"]
    folder = listed(box)[str(tree)]["services"][0]["data_dir"]
    shutil.rmtree(tree)
    plan = box.stack("gc", "--dry-run", "--json").data["would_reclaim"]
    check([(p["project"], p["action"]) for p in plan] == [(str(tree), "release_if_stopped")] and alive(pid), f"plan: {plan}")
    check(listed(box)[str(tree)]["dir"] == "missing", "ps does not say the directory is gone")
    box.stack("gc", "--json").ok()
    check(not alive(pid) and os.path.isdir(folder), "gc left the service running or removed the data")
    entry = listed(box)[str(tree)]
    check(entry["reclaimable"] and entry["services"][0]["data_bytes"], f"ps: {entry}")
    plan = box.stack("gc", "--dry-run", "--reclaim-data", "--json").data["deleted_checkouts"]
    check([d["action"] for p in plan for d in p["data"]] == ["remove_if_safe"] and os.path.isdir(folder), f"plan: {plan}")
    box.stack("gc", "--reclaim-data", "--json").ok()
    check(not os.path.exists(folder) and str(tree) not in listed(box), "the deleted checkout's data or records remain")
    check(status(box, path)["healthy"], "gc touched a live checkout")


def estranged(box, tree, kind):
    """Stop a checkout and make its data directory one Stack may not delete; return files that must survive."""
    up(box, tree)
    folder = data_dir(box, tree)
    box.stack("down", cwd=tree).ok()
    (folder / "sentinel").write_text("keep")
    if kind == "marker":
        marker = folder.with_name("redis.stack-checkout")
        marker.write_text(re.sub("[0-9a-f]{8}", "00000000", marker.read_text()))
        return [folder / "sentinel"]
    aside = folder.with_name("aside")
    folder.rename(aside)
    folder.symlink_to(aside) if kind == "link" else shutil.copytree(aside, folder)
    return [folder / "sentinel", aside / "sentinel"]


@case("data.purge_deletes_only_recorded_data")
def _(box):
    """`down --purge` and `gc --reclaim-data` leave a replaced, linked or differently marked data directory as it is."""
    path = project(box, REDIS)
    for kind in ("replaced", "link", "marker"):
        here, gone = box.worktree(path, f"{kind}1"), box.worktree(path, f"{kind}2")
        kept = estranged(box, here, kind) + estranged(box, gone, kind)
        shutil.rmtree(gone)
        box.stack("down", "--purge", cwd=here).ok()
        box.stack("gc", "--reclaim-data").ok()
        check(all(file.exists() for file in kept), f"{kind}: deleted {[str(file) for file in kept if not file.exists()]}")


@case("data.purge_reports_what_it_kept")
def _(box):
    """A purge that left data in place says so: `kept` with a reason, `complete` false, and `ps` still lists it."""
    path = project(box, REDIS)
    for kind in ("replaced", "link", "marker"):
        tree = box.worktree(path, kind)
        folder = estranged(box, tree, kind)[0].parent
        purge = box.stack("down", "--purge", "--json", cwd=tree).data["purge"]
        check([(d["dir"], d["kept"]) for d in purge["data"]] == [(str(folder), True)] and purge["data"][0]["outcome"], f"{kind}: {purge}")
        check(purge["complete"] is False, f"{kind}: a purge that kept data says it is complete")
        check(str(tree) in listed(box), f"{kind}: the kept data is no longer listed")


@case("data.recreated_checkout_starts_empty")
def _(box):
    """A new checkout at a deleted one's path starts empty, names where the old data went, and never deletes it."""
    path = project(box, REDIS)
    up(box, path)
    redis(box, path, "set", "k", "precious-old-value")
    folder = data_dir(box, path)
    path.rename(box.root / "aside")
    project(box, REDIS)
    warned = " ".join(up(box, path)["warnings"])
    moved = [entry for entry in folder.parent.iterdir() if entry.is_dir() and entry != folder]
    check(len(moved) == 1 and str(moved[0]) in warned, f"moved to {moved}, warned {warned}")
    check(redis(box, path, "exists", "k") == "0", "a new checkout sees the old one's data")
    box.stack("down", "--purge", cwd=path).ok()
    box.stack("gc", "--reclaim-data").ok()
    check(any(b"precious-old-value" in file.read_bytes() for file in moved[0].rglob("*") if file.is_file()), "the old data is gone")


@case("data.ps_lists_and_filters")
def _(box):
    """`ps` shows every checkout's state, port, pid and data size, and each filter selects only its own."""
    path = project(box, REDIS)
    tree, idle = box.worktree(path, "w"), box.worktree(path, "u")
    other = project(box, REDIS, name="q")
    live = up(box, path, "--label", "agent=one")["checks"][0]
    up(box, tree)
    box.stack("down", cwd=tree).ok()
    box.stack("up", "--label", "agent=two", cwd=other).ok()
    everything = listed(box)
    check(set(everything) == {str(path), str(tree), str(other)}, f"listed {set(everything)}")
    entry = everything[str(path)]["services"][0]
    check((entry["port"], entry["pid"], entry["pid_alive"], entry["port_accepting"]) == (live["port"], live["pid"], True, True), f"{entry}")
    check(entry["data_bytes"] > 0 and entry["endpoint"].endswith(f":{live['port']}"), f"{entry}")
    check(everything[str(tree)]["state"] != "running" and everything[str(path)]["branch"] == "main", "wrong state or branch")
    check(set(listed(box, "--state", "running")) == {str(path), str(other)}, "--state")
    check(set(listed(box, "--label", "agent=one")) == {str(path)}, "--label")
    check(set(listed(box, "--project", cwd=tree)) == {str(path), str(tree)}, "--project")
    check(set(listed(box, f"--project={other}")) == {str(other)}, "--project=PATH")
    check(listed(box, "--project", "--worktrees", cwd=path)[str(idle)]["state"] == "unstarted", "--worktrees")
    check(listed(box, "--no-size")[str(path)]["services"][0]["data_bytes"] is None, "--no-size measured the data")


@case("data.mv_carries_everything")
def _(box):
    """After `git worktree move`, `mv` keeps ports, data and init state and forgets the old path."""
    path = project(box, FILL, {"value.txt": "one\n"})
    tree, moved = box.worktree(path, "w"), box.root / "moved"
    before = ports(up(box, tree))
    redis(box, tree, "set", "k", "mine")
    old = listed(box)[str(tree)]["services"][0]["data_dir"]
    box.stack("down", cwd=tree).ok()
    box.git(path, "worktree", "move", str(tree), str(moved))
    box.checkouts.append(moved)
    box.stack("mv", tree, moved, "--json").ok()
    entries = listed(box)
    check(str(tree) not in entries and not os.path.exists(old), "the old path still has records or data")
    check(status(box, moved)["init"]["redis"] == "done", "the init state did not move")
    after = up(box, moved)
    check(ports(after) == before, f"ports changed from {before} to {ports(after)}")
    check(redis(box, moved, "get", "k") == "mine" and ran(box) == ["fill"], "the data did not move or init ran again")


@case("data.mv_refusals")
def _(box):
    """`mv` refuses a live, copied, unknown, missing or occupied checkout and then changes nothing."""
    path = project(box, REDIS)
    tree, moved = box.worktree(path, "w"), box.root / "moved"
    up(box, path)
    before = ports(up(box, tree))
    redis(box, tree, "set", "k", "mine")
    box.stack("mv", tree, path, "--json").fails("mv_source_exists", 70)
    box.stack("mv", box.root / "never", path, "--json").fails("mv_nothing_recorded", 70)
    tree.rename(moved)
    box.stack("mv", tree, box.root / "absent", "--json").fails("mv_target_missing", 70)
    box.stack("mv", tree, moved, "--json").fails("mv_services_running", 70)
    moved.rename(tree)
    box.stack("down", cwd=tree).ok()
    tree.rename(moved)
    box.stack("mv", tree, path, "--json").fails("mv_target_has_state", 70)
    moved.rename(tree)
    check(ports(up(box, tree)) == before and redis(box, tree, "get", "k") == "mine", "a refused mv changed the checkout")
    check(status(box, path)["healthy"], "a refused mv changed the target")


@contextlib.contextmanager
def fleet(box):
    """Ten worktrees with 12 migrations and the machine-wide turn to run them."""
    team = Fleet(box, 12)
    with turn():
        try:
            yield team
        finally:
            every(team, lambda tree: box.stack("down", cwd=tree))


def every(team, action):
    """The results of one action in every worktree at once."""
    with ThreadPoolExecutor(len(team.trees)) as pool:
        return list(pool.map(action, team.trees))


def race(team, starts):
    """All ten run Stack at once, each must see its own schema, and migrations must start exactly `starts` times."""
    result = team.race(team.stack_command)
    team.verify(result)
    check(result.starts == starts, f"migrations started {result.starts} times instead of {starts}")
    places = every(team, lambda tree: sql(team.box, tree, "show data_directory"))
    check(len(set(places)) == len(team.trees), f"worktrees share a server: {places}")


def edited(box, edit, changed):
    """Ten current databases hold a row each; after `edit` only the first `changed` start afresh, from one build."""
    with fleet(box) as team:
        team.seed_stack()
        race(team, 0)
        every(team, lambda tree: sql(box, tree, "insert into m0000 values ('mine')"))
        edit(team)
        race(team, 1)
        kept = every(team, lambda tree: sql(box, tree, "select count(*) from m0000"))
        check(kept == ["0"] * changed + ["1"] * (len(kept) - changed), f"local rows left: {kept}")


@case("data.fleet_cold")
def _(box):
    """Ten worktrees starting at once with nothing built share one build and get a database each."""
    with fleet(box) as team:
        race(team, 1)


@case("data.fleet_one_added")
def _(box):
    """When one of ten running worktrees adds a migration, it alone is rebuilt and the others keep their rows."""
    edited(box, lambda team: team.add_migration(1), 1)


@case("data.fleet_three_share")
def _(box):
    """When three of ten running worktrees add the same migration, one build serves all three and no other changes."""
    edited(box, lambda team: team.add_migration(3), 3)


@case("data.fleet_one_edited")
def _(box):
    """When one of ten running worktrees edits an applied migration, it alone is rebuilt, from empty."""
    edited(box, lambda team: team.edit_migration(team.trees[0]), 1)


@case("data.fleet_builder_killed")
def _(box):
    """When the first builder is SIGKILLed mid-migration, one other builds for the rest and the victim's retry works."""
    with fleet(box) as team:
        place = box.root / "builder"
        box.env["BUILDER"] = str(place)
        for tree in team.trees:
            with (tree / "migrations/m0005.sql").open("a") as file:
                file.write('\\! pwd >>"$BUILDER"\nselect pg_sleep(1);\n')
        children = {tree: box.popen(*team.stack_command(tree)[1:], cwd=tree, text=True, stdin=subprocess.DEVNULL,
                                    stdout=subprocess.PIPE, stderr=subprocess.PIPE) for tree in team.trees}
        wait_until(lambda: place.exists() and place.read_text().endswith("\n"), message="no builder reached the slow migration")
        victim = next(tree for tree in team.trees if str(tree) == place.read_text().split()[0])
        children[victim].send_signal(signal.SIGKILL)
        outputs = {tree: child.communicate(timeout=60) for tree, child in children.items()}
        check(children[victim].returncode == -signal.SIGKILL, "the builder finished before it was killed")
        check(team.starts() == 2, f"migrations started {team.starts()} times instead of 2")
        for tree, (out, err) in outputs.items():
            code = children[tree].returncode
            check(tree == victim or code == 0 and out.strip() == team.expected(tree), f"{tree.name} exit {code}: {out[-200:]} {err[-600:]}")
        retry = box.stack(*team.stack_command(victim)[1:], cwd=victim).ok()
        check(retry.out.strip() == team.expected(victim), f"the killed builder's retry saw {retry.out[-200:]}")
