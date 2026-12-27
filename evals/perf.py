"""Interleaved speed comparison of two Stack binaries, plus the best hand-written script."""
import contextlib
import math
import statistics

from harness import PG, REDIS, WEB, Sandbox, check
import script

METRICS = {}
MIGRATIONS = 60


def metric(name, repeat=1):
    """Register a context manager that prepares a sandbox and yields the timed operation."""
    def register(function):
        METRICS[name] = (contextlib.contextmanager(function), repeat)
        return function
    return register


def simple(name, *args, toml="", up=False, repeat=10, files=None):
    """Register a metric that times one command in a prepared checkout."""
    @metric(name, repeat)
    def _(box):
        path = box.project(toml=toml, files=files)
        if toml:
            box.stack("compile", cwd=path).ok()
            box.stack("install", cwd=path).ok()
        if up:
            box.stack("up", cwd=path).ok()
        yield lambda: box.stack(*args, cwd=path, measure=True).ok()


FULL = PG + REDIS + WEB + '[tasks.hi]\nservices = ["postgres"]\nrun = "true"\n'
simple("version", "--version", repeat=20)
simple("inspect", "inspect", "--json", toml=FULL)
simple("compile", "compile", "--json", toml=FULL)
simple("install", "install", "--json", toml=FULL)
simple("doctor", "doctor", "--json", toml=FULL)
simple("status", "status", "--json", toml=FULL, up=True)
simple("env", "env", "--shell", "bash", toml=FULL, up=True)
simple("exec", "exec", "--", "true", toml=FULL, up=True)
simple("run", "run", "hi", toml=FULL, up=True)
simple("run_up", "run", "--up", "hi", toml=FULL, up=True)
simple("up_again", "up", "--json", toml=FULL, up=True)
simple("logs", "logs", "--json", toml=FULL, up=True)


@metric("up_down", 2)
def _(box):
    """Start and stop a checkout whose data already exists."""
    path = box.project(toml=FULL)
    box.stack("up", cwd=path).ok()
    box.stack("down", cwd=path).ok()

    def operation():
        up = box.stack("up", "--json", cwd=path, measure=True).ok()
        down = box.stack("down", "--json", cwd=path, measure=True).ok()
        up.wall += down.wall
        up.instructions += down.instructions
        return up
    yield operation


@metric("ps_40_checkouts", 5)
def _(box):
    """List forty recorded checkouts."""
    base = box.project(toml=WEB)
    box.stack("compile", cwd=base).ok()
    box.commit(base)
    for number in range(40):
        box.stack("compile", cwd=box.worktree(base, f"w{number}")).ok()
    yield lambda: box.stack("ps", "--json", measure=True).ok()


@metric("mcp_status", 10)
def _(box):
    """Check a running stack over an open MCP session."""
    import time
    from harness import Result
    path = box.project(toml=FULL)
    box.stack("compile", cwd=path).ok()
    box.stack("up", cwd=path).ok()
    client = box.mcp()

    def operation():
        began = time.monotonic()
        check(client.call("stack_status", dir=str(path))["ok"], "stack_status failed")
        return Result(("mcp", "status"), 0, "", "", time.monotonic() - began)
    yield operation


def fleet(name, edit):
    """Register ten concurrent `run --up --prepared` commands after `edit` changes one checkout."""
    @metric(name)
    def _(box):
        fleet = script.Fleet(box, MIGRATIONS)
        fleet.seed_stack()

        def operation():
            fleet.fresh_stack()
            edit(fleet)
            result = fleet.race(fleet.stack_command)
            fleet.verify(result)
            return result
        yield operation


fleet("ten_warm", lambda fleet: None)
fleet("ten_one_migration", lambda fleet: fleet.add_migration(1))


def median(values):
    """Median, or None when nothing was measured."""
    values = [value for value in values if value is not None]
    return statistics.median(values) if values else None


def compare(candidate, baseline, rounds=7, only=""):
    """Alternate both binaries for `rounds` rounds and report medians and candidate/baseline ratios."""
    report = {}
    for name, (prepare, repeat) in METRICS.items():
        if only not in name:
            continue
        samples = {"candidate": [], "baseline": []}
        with contextlib.ExitStack() as stack:
            operations = {}
            for side, binary in (("candidate", candidate), ("baseline", baseline)):
                box = Sandbox(binary)
                stack.callback(box.close)
                operations[side] = stack.enter_context(prepare(box))
                operations[side]()
            for turn in range(rounds):
                for side in ("candidate", "baseline") if turn % 2 else ("baseline", "candidate"):
                    results = [operations[side]() for _ in range(repeat)]
                    samples[side].append((median(r.wall for r in results), median(r.instructions for r in results)))
        entry = {side: dict(wall=median(w for w, _ in s), instructions=median(i for _, i in s)) for side, s in samples.items()}
        entry["wall_ratio"] = median(c[0] / b[0] for c, b in zip(samples["candidate"], samples["baseline"]))
        if entry["candidate"]["instructions"]:
            entry["instruction_ratio"] = entry["candidate"]["instructions"] / entry["baseline"]["instructions"]
        report[name] = entry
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
