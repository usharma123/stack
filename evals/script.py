"""Ten worktrees sharing migrated databases, run by Stack or by the best hand-written script."""
import argparse
from concurrent.futures import ThreadPoolExecutor
import contextlib
import fcntl
import json
from pathlib import Path
import re
import shutil
import socket
import statistics
import subprocess
import time

from harness import PG, STORE, Result, Sandbox, check, cpu

HERE = Path(__file__).resolve().parent
WORKTREES = 10
MANIFEST = PG + '''init = ["migrate"]
[tasks.migrate]
services = ["postgres"]
inputs = ["migrations/*.sql", "migrate.sh"]
run = "./migrate.sh"
[tasks.test]
services = ["postgres"]
run = "./test.sh"
'''
MIGRATE = '''#!/bin/bash
set -euo pipefail
echo start >>"$MIGRATION_LOG"
run() { psql -qAtX -v ON_ERROR_STOP=1 "$DATABASE_URL" "$@"; }
run -c 'create table if not exists ledger (name text primary key)' 2>/dev/null
applied=$(run -c 'select name from ledger')
for file in migrations/*.sql; do
    name=${file##*/}
    [[ $'\\n'$applied$'\\n' == *$'\\n'$name$'\\n'* ]] || run -1 -f "$file" -c "insert into ledger values ('$name')"
done
'''
TEST = '''#!/bin/bash
exec psql -qAtX "$DATABASE_URL" -c "select string_agg(table_name || ':' || character_maximum_length, ',' order by table_name) from information_schema.columns where table_schema = 'public' and column_name = 'v'"
'''


@contextlib.contextmanager
def turn():
    """Hold the machine-wide turn to run ten databases: macOS allows 32 Postgres servers in all."""
    with open(STORE.parent / "fleet.lock", "w") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        yield


class Fleet:
    """Ten linked worktrees of one project whose tests need its migrations applied."""

    def __init__(self, box, migrations):
        self.box, self.round, self.width = box, 0, 40
        self.log = box.root / "migrations.log"
        self.log.touch()
        box.env["MIGRATION_LOG"] = str(self.log)
        self.base = box.project("base", MANIFEST, {
            "migrate.sh": MIGRATE, "test.sh": TEST,
            **{f"migrations/m{n:04}.sql": f"create table m{n:04} (v varchar(32));\n" for n in range(migrations)}})
        box.stack("compile", cwd=self.base).ok()
        box.commit(self.base)
        self.trees = [box.worktree(self.base, f"w{n}") for n in range(WORKTREES)]
        self.env = {}

    def stack_command(self, tree):
        """Stack's one command for a tested checkout."""
        return [self.box.binary, "run", "--up", "--prepared", "--replace-stale", "test"]

    def script_command(self, tree):
        """The hand-written equivalent."""
        return [str(HERE / "keyed.sh")]

    def seed_stack(self):
        """Build the shared snapshot once with an ordinary command, then stop that checkout."""
        self.box.stack("run", "--up", "--prepared", "test", cwd=self.base).ok()
        self.box.stack("down", cwd=self.base).ok()

    def seed_script(self):
        """Prepare the script's empty cluster and shared seed."""
        found = self.box.stack("exec", "--install", "--", "which", "postgres", cwd=self.base).ok().out.strip()
        fleet = self.box.root / "fleet"
        (fleet / "data").mkdir(parents=True)
        with socket.socket() as probe:
            probe.bind(("127.0.0.1", 0))
            port = probe.getsockname()[1]
        self.env = {"PATH": f"{Path(found).parent}:{self.box.env['PATH']}", "FLEET": str(fleet),
                    "BASE_PORT": str(20000 + port % 20000 // 20 * 20)}
        subprocess.run(["initdb", "-U", "postgres", "--auth=trust", "-D", str(fleet / "empty")], check=True,
                       capture_output=True, env={**self.box.env, **self.env})
        subprocess.run(["/usr/bin/clang", "-O2", "-o", str(fleet / "clone"), str(HERE / "clone.c")], check=True)
        self.run_script(self.base, WORKTREES)
        self.stop_script()

    def run_script(self, tree, slot):
        """Run the script once in `tree`."""
        subprocess.run(self.script_command(tree), cwd=tree, check=True, capture_output=True, env={**self.box.env, **self.env, "SLOT": str(slot)})

    def stop_script(self):
        """Stop and discard every script-owned database."""
        fleet = self.box.root / "fleet"
        for data in sorted((fleet / "data").glob("*")):
            if (data / "postmaster.pid").exists():
                subprocess.run(["pg_ctl", "stop", "-s", "-m", "fast", "-D", str(data)], check=True,
                               env={**self.box.env, **self.env}, capture_output=True)
            shutil.rmtree(data) if data.is_dir() else data.unlink()

    def clean(self):
        """Return every checkout to the committed files."""
        self.round += 1
        for tree in self.trees:
            self.box.git(tree, "checkout", "-q", "--", ".")
            self.box.git(tree, "clean", "-fdq")

    def fresh_stack(self):
        """Discard every checkout's own database and edits, keeping shared snapshots."""
        with ThreadPoolExecutor(WORKTREES) as pool:
            list(pool.map(lambda tree: self.box.stack("down", "--purge", cwd=tree).ok(), self.trees))
        self.clean()

    def trial(self, edit):
        """Run Stack in all checkouts after `edit`, verify every schema and stop the databases."""
        self.fresh_stack()
        edit(self)
        result = self.race(self.stack_command)
        self.verify(result)
        self.fresh_stack()
        return result

    def fresh_script(self):
        """Discard every script-owned database and edit, keeping shared seeds."""
        self.stop_script()
        self.clean()

    def add_migration(self, count):
        """Give the first `count` checkouts one identical new migration, never seen before."""
        self.width += 1
        for tree in self.trees[:count]:
            (tree / "migrations/m9000.sql").write_text(f"create table m9000 (v varchar({self.width}));\n")

    def edit_migration(self, tree):
        """Widen an applied migration in place in one checkout."""
        self.width += 1
        (tree / "migrations/m0001.sql").write_text(f"create table m0001 (v varchar({self.width}));\n")

    def expected(self, tree):
        """The schema that `tree`'s own migration files describe."""
        found = []
        for path in sorted((tree / "migrations").glob("*.sql")):
            name, width = re.search(r"table (\w+) \(v varchar\((\d+)\)", path.read_text()).groups()
            found.append(f"{name}:{width}")
        return ",".join(found)

    def starts(self):
        """How many times any migration command has started."""
        return len(self.log.read_text().splitlines())

    def race(self, command, interrupt=False):
        """Run `command` in all checkouts at once and return the total as one Result."""
        report = [self.box.root / f"time{n}" for n in range(WORKTREES)]
        wanted = [self.expected(tree) for tree in self.trees]
        before, spent, began = self.starts(), cpu(), time.monotonic()
        children = [subprocess.Popen(["/usr/bin/time", "-l", "-o", str(report[n]), *command(tree)], cwd=tree, text=True,
                                     env={**self.box.env, **self.env, "SLOT": str(n)}, start_new_session=True,
                                     stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
                    for n, tree in enumerate(self.trees)]
        outputs = [child.communicate(timeout=180) for child in children]
        result = Result(("fleet",), max(child.returncode for child in children), "", "", time.monotonic() - began,
                        sum(int(re.search(r"(\d+)\s+instructions retired", path.read_text())[1]) for path in report), cpu() - spent)
        result.wanted = wanted
        result.outputs = [(child.returncode, out.strip(), err) for child, (out, err) in zip(children, outputs)]
        result.starts = self.starts() - before
        return result

    def verify(self, result):
        """Require every checkout to have seen exactly its own schema."""
        for tree, wanted, (code, out, err) in zip(self.trees, result.wanted, result.outputs):
            check(code == 0, f"{tree.name} exit {code}: {err[-600:]}")
            check(out == wanted, f"{tree.name} saw a schema that is not its own: {out[-80:]} instead of {wanted[-80:]}")


SCENARIOS = {
    "warm": lambda fleet: None,
    "one_migration": lambda fleet: fleet.add_migration(1),
    "three_share": lambda fleet: fleet.add_migration(3),
}


def versus(binary, rounds=5, migrations=60):
    """Time Stack against the script in alternating rounds and report median ratios."""
    report = {}
    boxes = Sandbox(binary), Sandbox(binary)
    try:
        ours, theirs = (Fleet(box, migrations) for box in boxes)
        ours.seed_stack()
        theirs.seed_script()

        def stack(edit):
            return ours.trial(edit).wall

        def script(edit):
            theirs.fresh_script()
            edit(theirs)
            result = theirs.race(theirs.script_command)
            theirs.verify(result)
            theirs.stop_script()
            return result.wall

        for name, edit in SCENARIOS.items():
            pairs = []
            for number in range(rounds + 1):
                first, second = (stack, script) if number % 2 else (script, stack)
                with turn():
                    times = {first: first(edit), second: second(edit)}
                pairs.append((times[stack], times[script]))
            measured = pairs[1:]
            report[name] = dict(stack=statistics.median(a for a, _ in measured), script=statistics.median(b for _, b in measured),
                                ratio=statistics.median(a / b for a, b in measured), pairs=measured)
    finally:
        for box in boxes:
            box.close()
    return report


def show(report):
    """Print a comparison with the script: ratios above 1 mean Stack is slower."""
    for name, entry in report.items():
        print(f"{name:<16} stack {entry['stack'] * 1000:7.1f} ms  script {entry['script'] * 1000:7.1f} ms  ratio {entry['ratio']:.3f}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary")
    parser.add_argument("--rounds", type=int, default=5)
    options = parser.parse_args()
    show(versus(options.binary, options.rounds))
