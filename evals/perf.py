"""Interleaved speed comparison of two Stack binaries, plus the best hand-written script."""
from concurrent.futures import ThreadPoolExecutor
import contextlib
import math
import statistics
import time

from harness import PG, REDIS, WEB, Result, Sandbox, check
import script

METRICS = {}
MIGRATIONS = 60
FULL = PG + REDIS + WEB + '[tasks.hi]\nservices = ["postgres"]\nrun = "true"\n'


def metric(name, repeat=1, on="nothing"):
    """Register a function that receives a prepared fixture and returns the operation to time."""
    def register(function):
        METRICS[name] = (function, repeat, on)
        return function
    return register


def simple(name, *args, on="live", repeat=10):
    """Register a metric that times one command in a prepared checkout."""
    metric(name, repeat, on)(lambda box: lambda: box.stack(*args, cwd=box.path, measure=True).ok())


def nothing(box):
    """An empty sandbox."""


def installed(box):
    """A compiled and installed checkout with nothing running."""
    box.path = box.project(toml=FULL)
    box.stack("compile", cwd=box.path).ok()
    box.stack("install", cwd=box.path).ok()


def live(box):
    """An installed checkout with Postgres, Redis and a web service running."""
    installed(box)
    box.stack("up", cwd=box.path).ok()


def ten(box):
    """Ten worktrees whose shared database snapshot already exists."""
    box.fleet = script.Fleet(box, MIGRATIONS)
    box.fleet.seed_stack()


FIXTURES = dict(nothing=nothing, installed=installed, live=live, ten=ten)
simple("version", "--version", on="installed", repeat=20)
simple("inspect", "inspect", "--json", on="installed")
simple("compile", "compile", "--json", on="installed")
simple("install", "install", "--json", on="installed")
simple("doctor", "doctor", "--json", on="installed")
simple("status", "status", "--json")
simple("env", "env", "--shell", "bash")
simple("exec", "exec", "--", "true")
simple("run", "run", "hi")
simple("run_up", "run", "--up", "hi")
simple("up_again", "up", "--json")
simple("logs", "logs", "--json")


@metric("mcp_status", 10, "live")
def _(box):
    """Check a running stack over an open MCP session."""
    client = box.mcp()

    def operation():
        began = time.monotonic()
        check(client.call("stack_status", dir=str(box.path))["ok"], "stack_status failed")
        return Result(("mcp", "status"), 0, "", "", time.monotonic() - began)
    return operation


@metric("up_down", 2, "installed")
def _(box):
    """Start and stop a checkout whose data already exists."""
    def operation():
        up = box.stack("up", "--json", cwd=box.path, measure=True).ok()
        down = box.stack("down", "--json", cwd=box.path, measure=True).ok()
        up.wall += down.wall
        up.instructions += down.instructions
        return up
    return operation


@metric("ps_40_checkouts", 5)
def _(box):
    """List forty recorded checkouts."""
    base = box.project("many", WEB)
    box.stack("compile", cwd=base).ok()
    box.commit(base)
    trees = [box.worktree(base, f"w{number}") for number in range(40)]
    with ThreadPoolExecutor(8) as pool:
        list(pool.map(lambda tree: box.stack("compile", cwd=tree).ok(), trees))
    box.checkouts.clear()
    return lambda: box.stack("ps", "--json", measure=True).ok()


def fleet(name, edit):
    """Register ten concurrent `run --up --prepared` commands after `edit` changes one checkout."""
    @metric(name, on="ten")
    def _(box):
        def operation():
            box.fleet.fresh_stack()
            edit(box.fleet)
            result = box.fleet.race(box.fleet.stack_command)
            box.fleet.verify(result)
            return result
        return operation


fleet("ten_warm", lambda fleet: None)
fleet("ten_one_migration", lambda fleet: fleet.add_migration(1))


def median(values):
    """Median, or None when nothing was measured."""
    values = [value for value in values if value is not None]
    return statistics.median(values) if values else None


def sample(operations, rounds, repeat):
    """Time both sides' operations alternately after one warmup each."""
    samples = {side: [] for side in operations}
    for operation in operations.values():
        operation()
    for turn in range(rounds):
        for side in ("candidate", "baseline") if turn % 2 else ("baseline", "candidate"):
            results = [operations[side]() for _ in range(repeat)]
            samples[side].append((median(r.wall for r in results), median(r.instructions for r in results)))
    entry = {side: dict(wall=median(w for w, _ in s), instructions=median(i for _, i in s)) for side, s in samples.items()}
    entry["wall_ratio"] = median(c[0] / b[0] for c, b in zip(samples["candidate"], samples["baseline"]))
    if entry["candidate"]["instructions"]:
        entry["instruction_ratio"] = entry["candidate"]["instructions"] / entry["baseline"]["instructions"]
    return entry


def compare(candidate, baseline, rounds=7, only=""):
    """Alternate both binaries for `rounds` rounds and report medians and candidate/baseline ratios."""
    binaries = dict(candidate=candidate, baseline=baseline)
    report = {}
    chosen = {name: entry for name, entry in METRICS.items() if only in name}
    for fixture in dict.fromkeys(on for _, _, on in chosen.values()):
        with contextlib.ExitStack() as stack:
            boxes = {}
            for side, binary in binaries.items():
                boxes[side] = Sandbox(binary)
                stack.callback(boxes[side].close)
                FIXTURES[fixture](boxes[side])
            for name, (prepare, repeat, on) in chosen.items():
                if on == fixture:
                    report[name] = sample({side: prepare(box) for side, box in boxes.items()}, rounds, repeat)
    summary = {"metrics": report}
    for key in ("wall_ratio", "instruction_ratio"):
        values = [entry[key] for entry in report.values() if key in entry]
        if values:
            summary[key] = math.exp(statistics.fmean(map(math.log, values)))
    return summary


def show(summary):
    """Print a comparison as a table."""
    print(f"{'metric':<22}{'base ms':>10}{'new ms':>10}{'wall':>8}{'instr':>8}")
    for name, entry in summary["metrics"].items():
        instructions = f"{entry['instruction_ratio']:.3f}" if "instruction_ratio" in entry else "-"
        print(f"{name:<22}{entry['baseline']['wall'] * 1000:>10.1f}{entry['candidate']['wall'] * 1000:>10.1f}{entry['wall_ratio']:>8.3f}{instructions:>8}")
    print(f"geomean wall {summary.get('wall_ratio', 0):.4f} instructions {summary.get('instruction_ratio', 0):.4f}")
