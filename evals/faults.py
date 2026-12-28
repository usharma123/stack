"""Inject faults at random moments of a run and check that every receipt tells them from ordinary results."""
import argparse
from concurrent.futures import ThreadPoolExecutor
import contextlib
import json
import os
from pathlib import Path
import random
import subprocess
import sys
import threading
import time

sys.path.insert(0, str(Path(__file__).resolve().parent))

from cases.common import compiled, up
from harness import PG, REDIS, Sandbox, check, wait_until

BODY = ': >"$GO"; psql -qAtX -c "select 1" >/dev/null || code=9; %s while [ ! -e "$DONE" ]; do sleep 0.01; done; psql -qAtX -c "select 1" >/dev/null || code=9; exit ${code:-%d}'
NOISE = "echo x >>noise.log; mkdir -p cache/a; date >cache/a/b; echo t >scratch.tmp; mv scratch.tmp scratch2.tmp; rm scratch2.tmp;"
TASKS = "".join(f'[tasks.{name}]\nservices = ["postgres"]\nrun = {json.dumps(BODY % (noise, code))}\n'
                for name, noise, code in (("passes", "", 0), ("fails", "", 3), ("noisy", NOISE, 0), ("noisy_fails", NOISE, 4)))
FILES = {"app.py": "x = 1\n", "lib/a.py": "a\n", "lib/deep/b.py": "b\n", ".gitignore": "*.log\ncache/\n", "spare.py": "s\n"}


class Lane:
    """One checkout with running services, used for one run after another."""

    def __init__(self, binary, seed):
        self.box, self.random = Sandbox(binary), random.Random(seed)
        self.path = self.box.project(toml=PG + REDIS + '[env]\nMODE = "a"\n' + TASKS, files=FILES)
        compiled(self.box, self.path)
        self.box.commit(self.path)

    def sql(self, statement):
        """Start a client of the checkout's own database."""
        return subprocess.Popen([self.box.binary, "exec", "--", "psql", "-qX", "-c", statement], cwd=self.path, env=self.box.env,
                                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)

    def kill_service(self, name):
        """Kill a service's process."""
        os.kill(self.pids[name], 9)

    def crash_backend(self):
        """Kill one connection's server process, which makes Postgres restart the others."""
        listing = subprocess.run(["ps", "-axo", "pid=,ppid=,command="], capture_output=True, text=True).stdout.splitlines()
        os.kill(next(int(line.split()[0]) for line in listing if line.split()[1] == str(self.pids["postgres"]) and "SELECT" in line), 9)

    def restart(self):
        """Stop the services and start them again."""
        self.box.stack("down", cwd=self.path)
        self.box.stack("up", cwd=self.path).ok()

    def edit(self, name, text=None):
        """Append to a file, or replace its text."""
        file = self.path / name
        file.parent.mkdir(parents=True, exist_ok=True)
        file.write_text((file.read_text() if file.exists() else "") + "# edited\n" if text is None else text)

    def undone(self):
        """Edit a file and put its text back."""
        before = (self.path / "app.py").read_text()
        self.edit("app.py")
        self.edit("app.py", before)

    def backdated(self):
        """Replace a file by one of the same size and modification time."""
        file = self.path / "spare.py"
        seen = file.stat()
        file.write_text("t\n")
        os.utime(file, ns=(seen.st_atime_ns, seen.st_mtime_ns))

    def swapped(self):
        """Put another file in a file's place by renaming."""
        self.edit("cache/other", "other\n")
        os.replace(self.path / "cache/other", self.path / "lib/a.py")

    def faults(self):
        """Every fault by name, with the outcome a receipt must report."""
        manifest = self.path / "stack.toml"
        return {
            "kill postgres": (lambda: self.kill_service("postgres"), "environment_changed"),
            "kill redis": (lambda: self.kill_service("redis"), "environment_changed"),
            "crash backend": (self.crash_backend, "environment_changed"),
            "restart services": (self.restart, "environment_changed"),
            "configuration": (lambda: self.edit("stack.toml", manifest.read_text().replace('"a"', '"b"')), "environment_changed"),
            "lock removed": ((self.path / "stack.lock").unlink, "environment_changed"),
            "edit": (lambda: self.edit("lib/deep/b.py"), "code_changed"),
            "edit undone": (self.undone, "code_changed"),
            "edit backdated": (self.backdated, "code_changed"),
            "file swapped": (self.swapped, "code_changed"),
            "file deleted": ((self.path / "lib/a.py").unlink, "code_changed"),
            "file renamed": (lambda: os.rename(self.path / "spare.py", self.path / "lib/spare.py"), "code_changed"),
            "mode": (lambda: (self.path / "app.py").chmod(0o755), "code_changed"),
            "new file": (lambda: self.edit("lib/new.py"), "code_changed"),
            "new directory": (lambda: self.edit("fresh/deep/new.py"), "code_changed"),
            "checkout": (lambda: self.box.git(self.path, "checkout", "-q", "HEAD~1", "--", "app.py"), "code_changed"),
        }

    def reset(self):
        """Bring the checkout back to its commit with healthy services."""
        self.box.git(self.path, "reset", "-q", "--hard")
        self.box.git(self.path, "clean", "-qfd")
        self.pids = {entry["service"]: entry["pid"] for entry in up(self.box, self.path)["checks"]}

    def run(self, fault):
        """Run a task, inject `fault` at a random moment of it when named, and return what the receipt said and should say."""
        self.reset()
        wait = self.random.choice([0, 0, self.random.uniform(0, 0.15)])
        task = self.random.choice(["passes", "fails", "noisy", "noisy_fails"])
        marker = self.box.root / f"m{time.monotonic_ns()}"
        go, done = marker.with_suffix(".go"), marker.with_suffix(".done")
        act, wanted = self.faults().get(fault, (lambda: None, "passed" if task in ("passes", "noisy") else "failed"))
        client = self.sql("select pg_sleep(20)") if fault == "crash backend" else None
        if client:
            time.sleep(0.3)
        errors = []

        def inject():
            try:
                wait_until(go.exists)
                time.sleep(wait)
                act()
            except Exception as error:
                errors.append(error)
            finally:
                done.touch()

        thread = threading.Thread(target=inject)
        thread.start()
        result = self.box.stack("run", "--json", task, cwd=self.path, env={"GO": str(go), "DONE": str(done)})
        thread.join()
        if client:
            client.wait()
        check(not errors, f"{fault}: {errors}")
        found = result.json["data"]["receipt"]
        return dict(fault=fault or "none", task=task, exit=result.code, wanted=wanted, outcome=found["outcome"], changed=found["changed"])


def main():
    """Command-line entry point."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary")
    parser.add_argument("--count", type=int, default=100, help="faulty runs, and as many ordinary ones")
    parser.add_argument("--seed", type=int, default=1)
    options = parser.parse_args()
    lanes = [None] * 4

    def lane(number):
        lanes[number] = this = Lane(options.binary, options.seed * 100 + number)
        this.edit("app.py", "x = 2\n")
        this.box.commit(this.path)
        names = list(this.faults())
        order = [names[n % len(names)] for n in range(options.count)] + [None] * options.count
        return [this.run(fault) for fault in order[number::len(lanes)]]

    try:
        with ThreadPoolExecutor(len(lanes)) as pool:
            runs = [run for some in pool.map(lane, range(len(lanes))) for run in some]
    finally:
        for this in filter(None, lanes):
            with contextlib.suppress(Exception):
                this.box.close()
    wrong = [run for run in runs if run["outcome"] != run["wanted"]]
    for run in wrong:
        print(json.dumps(run))
    faulty = [run for run in runs if run["fault"] != "none"]
    print(f"{len(faulty)} faulty runs: {sum(r['outcome'] in ('passed', 'failed') for r in faulty)} reported as plain; "
          f"{len(runs) - len(faulty)} ordinary runs: {sum(r['fault'] == 'none' and r['outcome'] not in ('passed', 'failed') for r in runs)} "
          f"reported as changed; {len(wrong)} wrong in all")
    return int(bool(wrong))


if __name__ == "__main__":
    sys.exit(main())
