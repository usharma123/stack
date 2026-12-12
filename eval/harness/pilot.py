#!/usr/bin/env python3
"""Bounded, repeatable SCRIPTED concurrency pilot for stack on this machine.

This is not an agent-productivity study. Each "worker" is a deterministic script that does
what an agent task would do (start the project's services, run the bundled task and tests,
check which instances it reached, stop), several projects at once, with controlled failures.
Real-agent task completion is a separate protocol: docs/pilot-protocol.md.

Usage:
  python3 eval/harness/pilot.py --stack target/release/stack [--projects 3] [--rounds 2]
      [--phases fresh,cached] [--out eval/results/pilot-<run id>]

Needs Python 3.9+ (no jq) and nothing but the Stack binary: Stack installs the tools and runs
the services itself. HOME, XDG and Stack's state, cache and store are isolated in a short /tmp
directory, so the fresh phase downloads every tool; the cached phase reuses those installs in
new projects.
Raw events and logs go to a NEW output directory; existing results are never touched.
"""
import argparse
import concurrent.futures
from contextlib import ExitStack
from dataclasses import dataclass
from typing import Optional
import json
import os
import pathlib
import platform
import shlex
import shutil
import signal
import socket
import statistics
import subprocess
import sys
import tempfile
import threading
import time
import uuid

from stack_host import isolated_env, remove_workdir, sha

ROOT = pathlib.Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "bench"))
from arms import alive, owned_processes, process_identity, signal_if_same  # noqa: E402

# The measured task, run under `stack exec --require-all`. Its nested `stack run seed` verifies
# every service again under its own grant. `{stack}` is the binary under test.
TASK = "set -e; uv sync -q; uv run pytest -q; {stack} run seed; acme"


def utc():
    return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())


def task_command(stack):
    """The measured task for the Stack binary at `stack`."""
    return TASK.format(stack=shlex.quote(stack))


class Run:
    def __init__(self, args):
        self.args = args
        self.id = time.strftime("%Y%m%dT%H%M%SZ", time.gmtime()) + "-" + uuid.uuid4().hex[:6]
        self.out = pathlib.Path(args.out or ROOT / "eval/results" / f"pilot-{self.id}").resolve()
        self.out.mkdir(parents=True, exist_ok=False)
        (self.out / "logs").mkdir()
        self.events = (self.out / "events.jsonl").open("w")
        self.lock = threading.Lock()
        self.stack = str(pathlib.Path(args.stack).resolve())
        self.work = pathlib.Path(tempfile.mkdtemp(prefix="spl.", dir="/tmp")).resolve()
        self.home = self.work / "h"
        self.env = isolated_env(self.work)
        self.seq = 0

    def event(self, **fields):
        with self.lock:
            self.seq += 1
            fields = {"seq": self.seq, "at": utc(), **fields}
            self.events.write(json.dumps(fields) + "\n")
            self.events.flush()
        return fields

    def sh(self, ctx, step, args, cwd, timeout=900):
        """Run one command, record a raw event and its full output."""
        start = time.monotonic()
        try:
            p = subprocess.run(args, cwd=cwd, env=self.env, stdin=subprocess.DEVNULL,
                               capture_output=True, text=True, timeout=timeout)
            code, out, err = p.returncode, p.stdout, p.stderr
        except subprocess.TimeoutExpired as e:
            code, out, err = 124, e.stdout or "", e.stderr or ""
            out = out.decode() if isinstance(out, bytes) else out
            err = err.decode() if isinstance(err, bytes) else err
        ms = round((time.monotonic() - start) * 1000, 1)
        log = self.out / "logs" / f"{ctx['phase']}-r{ctx['round']}-{ctx['project']}-{step}.log"
        log.write_text(f"$ {' '.join(args)}\n--- exit {code} in {ms} ms\n--- stdout\n{out}\n--- stderr\n{err}")
        self.event(**ctx, step=step, exit_code=code, ms=ms)
        return code, out, ms

    def stack_json(self, ctx, step, args, cwd, timeout=900):
        # Global flag first: anything after `--` belongs to the command being run.
        code, out, ms = self.sh(ctx, step, [self.stack, "--json", *args], cwd, timeout)
        try:
            return code, json.loads(out), ms
        except ValueError:
            return code, {"ok": False, "error": {"code": "unparseable_output"}}, ms


def metadata(run):
    def cmd(*a, cwd=None):
        try:
            return subprocess.run(a, capture_output=True, text=True, cwd=cwd, env=run.env, timeout=60).stdout.strip()
        except Exception as e:  # recorded, never fatal
            return f"unavailable: {e}"
    return {
        "run_id": run.id,
        "kind": "scripted_concurrency",
        "agent_productivity": "not measured; see docs/pilot-protocol.md",
        "started_utc": utc(),
        "args": vars(run.args),
        "stack_version": cmd(run.stack, "--version"),
        "stack_binary_sha256": sha(run.stack),
        "sources": {p.name: sha(p) for p in (pathlib.Path(__file__), pathlib.Path(__file__).with_name("stack_host.py"),
                                             ROOT / "bench/arms.py")},
        "source_commit": cmd("git", "rev-parse", "HEAD", cwd=ROOT),
        "source_dirty": bool(cmd("git", "status", "--porcelain", "--untracked-files=no", cwd=ROOT)),
        "platform": {"system": platform.system(), "release": platform.release(), "machine": platform.machine(),
                     "python": platform.python_version(), "cpus": os.cpu_count()},
        "isolated_home": str(run.home),
    }


def failure_plan(args):
    """Deterministic: which project gets which controlled failure in which round."""
    kinds = [k for k in args.failures.split(",") if k]
    if len(kinds) > args.projects * args.rounds or set(kinds) - {"service_kill", "runner_death"}:
        raise ValueError("choose at most one of service_kill or runner_death per project and round")
    return {(i % args.rounds, (i % args.rounds + i // args.rounds) % args.projects): kind
            for i, kind in enumerate(kinds)}


def kill_postgres(work, record):
    """Only inject a failure into the exact server using this trial's data."""
    data = pathlib.Path(record["data_dir"]).resolve()
    pid = record["pid"]
    if not data.is_relative_to(work) or not isinstance(pid, int) or pid <= 1:
        return False
    current = process_identity(pid)
    if not current or f" -D {data} " not in current["command"] or "postgres" not in current["command"]:
        return False
    return signal_if_same(dict(current, pid=pid), signal.SIGKILL)


def passed(result):
    return (result["task_ok"] and result["stopped"] and not result["wrong_instance"]
            and not result["probe_failures"] and not result["exec_failures"] and not result["orphans"]
            and (not result["failure"] or result.get("failure_handled", False)))


@dataclass
class Trial:
    ctx: dict
    app: pathlib.Path
    runner: subprocess.Popen
    result: dict
    pids: Optional[set] = None


def worker(run, ctx, app, failure, runner):
    result = {**ctx, "failure": failure, "task_ok": False, "wrong_instance": 0, "orphans": 0,
              "exec_ms": [], "probe_failures": 0, "exec_failures": 0, "stopped": False, "notes": []}
    code, up, result["up_ms"] = run.stack_json(ctx, "up", ["up", "--owner-pid", str(runner.pid)], app)
    if code or not up.get("ok"):
        result["notes"].append(f"up failed: {up.get('error', {}).get('code')}")
        return Trial(ctx, app, runner, result)
    # The record every release writes; `up` reports only part of it.
    session = json.loads((pathlib.Path(app) / ".stack/session.json").read_text())
    pids = {s["pid"] for s in session["services"].values() if s.get("pid")}
    code, _, result["task_ms"] = run.sh(ctx, "task", [run.stack, "exec", "--require-all", "--", "bash", "-c", task_command(run.stack)], app)
    result["task_ok"] = code == 0
    # Which instances did the app's own settings reach?
    expect = {name: s.get("data_dir") for name, s in session["services"].items()}
    probes = {
        "postgres": 'psql "$DATABASE_URL" -Atc "show data_directory"',
        "redis": 'redis-cli -u "$REDIS_URL" --no-auth-warning config get dir | tail -n 1',
    }
    for name, probe in probes.items():
        code, out, _ = run.sh(ctx, f"identity-{name}", [run.stack, "exec", "--require", name, "--", "bash", "-c", probe], app)
        reached = out.strip()
        if code or not reached or not expect.get(name):
            result["probe_failures"] += 1
            result["notes"].append(f"{name} identity unavailable (exit {code})")
        elif os.path.realpath(reached) != os.path.realpath(expect[name]):
            result["wrong_instance"] += 1
            result["notes"].append(f"{name} reached {reached!r}, expected {expect.get(name)!r}")
    for i in range(run.args.exec_samples):
        code, _, ms = run.sh(ctx, f"exec-{i}", [run.stack, "exec", "--require-all", "--", "true"], app)
        if code == 0:
            result["exec_ms"].append(ms)
        else:
            result["exec_failures"] += 1

    if failure == "service_kill":
        # A service dies under the project: commands must refuse, never fall through.
        if kill_postgres(run.work, session["services"]["postgres"]):
            time.sleep(0.5)
            code, refused, _ = run.stack_json(ctx, "after-service-kill", ["exec", "--require-all", "--", "true"], app)
            rejected = code != 0 and refused.get("error", {}).get("code") == "service_unavailable"
            code, up2, _ = run.stack_json(ctx, "recover-up", ["up", "--owner-pid", str(runner.pid)], app)
            result["recovered"] = code == 0 and bool(up2.get("ok"))
            if result["recovered"]:
                services = json.loads((app / ".stack/session.json").read_text())["services"]
                pids.update(s["pid"] for s in services.values() if s.get("pid"))
                code, _, _ = run.sh(ctx, "recovered-exec", [run.stack, "exec", "--require-all", "--", "true"], app)
                result["recovered"] = code == 0
            result["failure_handled"] = rejected and result["recovered"]
            result["notes"].append(f"service_kill refused={rejected} recovered={result['recovered']}")
        else:
            result["failure_handled"] = False
            result["notes"].append("could not confirm the test server's identity before fault injection")
    return Trial(ctx, app, runner, result, pids)


def stop_runner(runner):
    if runner.poll() is None:
        runner.kill()
        runner.wait()


def reclaim_runners(run, phase, rnd, victims):
    """One gc covers the whole shared state. No up can race it to a dead runner."""
    for trial in victims:
        stop_runner(trial.runner)
    ctx = {"phase": phase, "round": rnd, "project": "all"}
    code, gc, _ = run.stack_json(ctx, "gc-after-runner-death", ["gc"], victims[0].app)
    reclaimed = gc.get("data", {}).get("reclaimed", [])
    stopped = sorted(pathlib.Path(e["project"]).resolve() for e in reclaimed if e["stopped"])
    expected = sorted(trial.app.resolve() for trial in victims)
    ok = not code and bool(gc.get("ok")) and stopped == expected and len(stopped) == len(reclaimed)
    for trial in victims:
        trial.result["failure_handled"] = trial.result["stopped"] = ok
        trial.result["notes"].append("runner_death: reclaimed by gc" if ok else f"runner_death: gc result {gc}")


def down(run, trial):
    result = trial.result
    code, reply, _ = run.stack_json(trial.ctx, "down", ["down"], trial.app)
    result["stopped"] = code == 0 and bool(reply.get("ok") and reply["data"]["confirmed"])
    if not result["stopped"]:
        result["notes"].append(f"down failed: {reply.get('error', {}).get('code')}")


def run_round(run, phase, rnd, apps, plan):
    with ExitStack() as owners, concurrent.futures.ThreadPoolExecutor(max_workers=len(apps)) as pool:
        jobs = []
        for i, app in enumerate(apps):
            ctx = {"phase": phase, "round": rnd, "project": f"p{i}"}
            runner = subprocess.Popen(["sleep", "3600"])
            owners.callback(stop_runner, runner)
            jobs.append(pool.submit(worker, run, ctx, app, plan.get((rnd, i)), runner))

        # An up (including recovery) can collect expired sessions. Finish them
        # all before killing any owner, keeping the other checkouts live for gc.
        trials = [job.result() for job in jobs]
        started = [t for t in trials if t.pids is not None]
        victims = [t for t in started if t.result["failure"] == "runner_death"]
        if victims:
            reclaim_runners(run, phase, rnd, victims)
        stops = [pool.submit(down, run, t) for t in started if t.result["failure"] != "runner_death"]
        for stop in stops:
            stop.result()

        time.sleep(0.5)
        for trial in started:
            survivors = [p for p in trial.pids if alive(p)]
            trial.result["orphans"] = len(survivors)
            if survivors:
                trial.result["notes"].append(f"surviving service pids: {survivors}")
        return [t.result for t in trials]


def pct(values, q):
    if not values:
        return None
    values = sorted(values)
    return values[min(len(values) - 1, int(round(q * (len(values) - 1))))]


def dist(values):
    return {"n": len(values), "p50": pct(values, 0.5), "p90": pct(values, 0.9), "max": max(values) if values else None,
            "mean": round(statistics.mean(values), 1) if values else None}


def cleanup(run):
    """Attempt every shutdown. Retain the records if any could not be confirmed."""
    errors = []
    for app in sorted(run.work.glob("*/p[0-9]")):
        ctx = dict(phase=app.parent.name, project=app.name, round="end")
        try:
            code, down, _ = run.stack_json(ctx, "cleanup-down", ["down"], app, timeout=120)
            if code or not down.get("ok") or not down["data"]["confirmed"]:
                errors.append(f"unconfirmed shutdown in {app}")
        except (OSError, KeyError, TypeError) as error:
            errors.append(f"{app}: {error}")
    remaining = [p["pid"] for p in owned_processes(run.work)]
    if remaining:
        errors.append(f"processes still using the workspace: {remaining}")
    if not errors:
        try:
            remove_workdir(run.work)
        except OSError as error:
            errors.append(str(error))
    return errors


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--stack", required=True)
    ap.add_argument("--projects", type=int, default=3)
    ap.add_argument("--rounds", type=int, default=2)
    ap.add_argument("--phases", choices=["fresh", "cached", "fresh,cached"], default="fresh,cached")
    ap.add_argument("--failures", default="service_kill,runner_death")
    ap.add_argument("--exec-samples", type=int, default=5)
    ap.add_argument("--out")
    args = ap.parse_args()
    if not (1 <= args.projects <= 8 and 1 <= args.rounds <= 10 and args.exec_samples >= 0):
        ap.error("use 1-8 projects, 1-10 rounds and a non-negative number of exec samples")
    try:
        plan = failure_plan(args)
    except ValueError as error:
        ap.error(str(error))
    with socket.socket() as s:
        if s.connect_ex(("127.0.0.1", 5432)) == 0:
            print("note: port 5432 is in use; withheld endpoints must still never reach it", file=sys.stderr)
    run = Run(args)
    meta = metadata(run)
    (run.out / "metadata.json").write_text(json.dumps(meta, indent=2) + "\n")
    print(f"pilot {run.id} -> {run.out}", flush=True)
    results, leftovers = [], []
    try:
        run.home.mkdir(exist_ok=True)
        for phase in args.phases.split(","):
            bundles = run.work / phase / "bundles"
            shutil.copytree(ROOT / "examples/bundles", bundles)
            apps = []
            for i in range(args.projects):
                app = run.work / phase / f"p{i}"
                shutil.copytree(ROOT / "eval/fixture", app)
                shutil.copy(ROOT / "examples/app/stack.toml", app / "stack.toml")
                shutil.copy(ROOT / "examples/app/stack.lock", app / "stack.lock")
                ctx = {"phase": phase, "round": 0, "project": f"p{i}"}
                code, compiled, _ = run.stack_json(ctx, "compile", ["compile", "--locked"], app)
                if code or not compiled.get("ok"):
                    sys.exit(f"compile --locked failed in {app}: {compiled}")
                if args.phases == "cached" and i == 0:
                    code, installed, _ = run.stack_json(ctx, "prime", ["install"], app)
                    if code or not installed.get("ok"):
                        sys.exit(f"install failed in {app}: {installed}")
                apps.append(app)
            for rnd in range(args.rounds):
                started = time.monotonic()
                round_results = run_round(run, phase, rnd, apps, plan)
                wall = round((time.monotonic() - started) * 1000, 1)
                # Scan the whole isolated run once all workers have stopped. This also
                # catches processes from a failed start with no readable session record.
                remaining = [p["pid"] for p in owned_processes(run.work)]
                if remaining:
                    leftovers.append(dict(phase=phase, round=rnd, pids=remaining))
                for r in round_results:
                    r["round_wall_ms"] = wall
                    run.event(kind="result", **r)
                results.extend(round_results)
                print(f"{phase} round {rnd}: " + ", ".join(
                    f"{r['project']} task={'ok' if r['task_ok'] else 'FAIL'} wrong={r['wrong_instance']} orphans={r['orphans']}"
                    + (f" failure={r['failure']}:{'handled' if r.get('failure_handled') else 'NOT HANDLED'}" if r['failure'] else "")
                    for r in round_results), flush=True)
    finally:
        try:
            cleanup_errors = cleanup(run)
            if cleanup_errors:
                print(f"work retained at {run.work}: {cleanup_errors}", file=sys.stderr)
        finally:
            run.events.close()

    phases = {}
    for phase in {r["phase"] for r in results}:
        rs = [r for r in results if r["phase"] == phase]
        injected = [r for r in rs if r["failure"]]
        phases[phase] = {
            "tasks_attempted": len(rs),
            "tasks_succeeded": sum(r["task_ok"] for r in rs),
            "wrong_instance_incidents": sum(r["wrong_instance"] for r in rs),
            "probe_failures": sum(r["probe_failures"] for r in rs),
            "exec_failures": sum(r["exec_failures"] for r in rs),
            "unconfirmed_stops": sum(not r["stopped"] for r in rs),
            "orphaned_service_processes": sum(r["orphans"] for r in rs),
            "controlled_failures": {"injected": len(injected),
                                    "handled": sum(bool(r.get("failure_handled")) for r in injected),
                                    "by_kind": sorted({r["failure"] for r in injected})},
            "latency_ms": {
                "up": dist([r["up_ms"] for r in rs if "up_ms" in r]),
                "task": dist([r["task_ms"] for r in rs if "task_ms" in r]),
                "exec_verified": dist([ms for r in rs for ms in r["exec_ms"]]),
                "round_wall": dist([r["round_wall_ms"] for r in rs if r["project"] == "p0"]),
            },
        }
    summary = {
        **{k: meta[k] for k in ("run_id", "kind", "agent_productivity", "stack_version", "source_commit", "source_dirty", "platform")},
        "finished_utc": utc(),
        "projects_concurrent": args.projects,
        "rounds_per_phase": args.rounds,
        "phases": phases,
        "results": results,
        "leftovers": leftovers,
        "cleanup_errors": cleanup_errors,
        "valid": not leftovers and not cleanup_errors and all(map(passed, results)),
        "limits": [
            "Scripted workers, not agents: task success measures stack's lifecycle under concurrency, not agent productivity.",
            "One machine, one run; latencies are samples from this run, not a performance study.",
            "Fresh means an empty isolated HOME (an empty Stack store, no downloads), not an empty network cache upstream.",
        ],
    }
    (run.out / "summary.json").write_text(json.dumps(summary, indent=2) + "\n")
    print(json.dumps({k: v for k, v in summary.items() if k != "results"}, indent=2))
    sys.exit(0 if summary["valid"] else 1)


if __name__ == "__main__":
    main()
