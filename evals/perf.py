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
FULL = PG + REDIS + WEB + '[tasks.hi]\nservices = ["postgres"]\nrun = "echo ran"\n'


def metric(name, repeat=1, on="nothing"):
    """Register a function that receives a prepared fixture and returns the operation to time."""
    def register(function):
        METRICS[name] = (function, repeat, on)
        return function
    return register


def simple(name, *args, shows, on="live", repeat=10):
    """Register a metric that times one command, whose output must contain `shows`, in a prepared checkout."""
    def prepare(box):
        def operation():
            result = box.stack(*args, cwd=box.path, measure=True).ok()
            check(shows in result.out, f"{name} did not do its work: {result.brief}")
            return result
        return operation
    metric(name, repeat, on)(prepare)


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


def large(box):
    """A repository of 20,000 files in 440 directories with uncommitted work and one task."""
    box.env.update(GIT_CONFIG_COUNT="1", GIT_CONFIG_KEY_0="maintenance.auto", GIT_CONFIG_VALUE_0="false")
    files = {f"d{n % 40}/s{n // 40 % 10}/f{n}.py": f"x = {n}\n" for n in range(20000)}
    box.path = box.project(toml='[tasks.hi]\nservices = []\nrun = "echo ran"\n', files=files)
    box.stack("compile", cwd=box.path).ok()
    box.write(box.path, {"d1/s1/f1.py": "x = 0\n", "new.py": "y = 0\n"})


FIXTURES = dict(nothing=nothing, installed=installed, live=live, ten=ten, large=large)
simple("version", "--version", shows="stack ", on="installed", repeat=20)
simple("inspect", "inspect", "--json", shows='"postgres"', on="installed")
simple("compile", "compile", "--json", shows='"ok":true', on="installed")
simple("install", "install", "--json", shows="postgres@17", on="installed")
simple("doctor", "doctor", "--json", shows='"passed":true', on="installed")
simple("status", "status", "--json", shows='"healthy":true')
simple("env", "env", "--shell", "bash", shows="DATABASE_URL")
simple("exec", "exec", "--", "echo", "ran", shows="ran")
simple("run", "run", "hi", shows="ran")
simple("run_json", "run", "--json", "hi", shows="ran")
simple("run_json_large", "run", "--json", "hi", shows="ran", on="large")
simple("run_up", "run", "--up", "hi", shows="ran")
simple("up_again", "up", "--json", shows='"passed":true')
simple("logs", "logs", "--json", shows='"postgres"')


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
        up.cpu += down.cpu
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

    def operation():
        result = box.stack("ps", "--json", measure=True).ok()
        check(len(result.json["data"]["checkouts"]) == 41, "ps did not list every checkout")
        return result
    return operation


def fleet(name, edit):
    """Register ten concurrent `run --up --prepared` commands after `edit` changes one checkout."""
    @metric(name, on="ten")
    def _(box):
        def operation():
            with script.turn():
                return box.fleet.trial(edit)
        return operation


fleet("ten_warm", lambda fleet: None)
fleet("ten_one_migration", lambda fleet: fleet.add_migration(1))


MEASURES = ("wall", "instructions", "cpu")


def sample(operations, rounds, repeat):
    """Time both sides alternately after one warmup each; report medians and median paired ratios."""
    samples = {side: [] for side in operations}
    for operation in operations.values():
        operation()
    for turn in range(rounds):
        for side in ("candidate", "baseline") if turn % 2 else ("baseline", "candidate"):
            results = [operations[side]() for _ in range(repeat)]
            samples[side].append({key: statistics.median(getattr(r, key) for r in results)
                                  for key in MEASURES if getattr(results[0], key) is not None})
    entry = dict(samples=samples)
    for key in samples["baseline"][0]:
        pairs = [(c[key], b[key]) for c, b in zip(samples["candidate"], samples["baseline"])]
        entry[key] = dict(candidate=statistics.median(c for c, _ in pairs), baseline=statistics.median(b for _, b in pairs),
                          ratio=statistics.median(c / b for c, b in pairs))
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
    return dict(metrics=report, geomean={
        key: math.exp(statistics.fmean(math.log(entry[key]["ratio"]) for entry in report.values() if key in entry))
        for key in MEASURES if any(key in entry for entry in report.values())})


def show(summary):
    """Print a comparison as a table: candidate/baseline ratios, below 1 is faster."""
    print(f"{'metric':<20}{'base ms':>9}{'new ms':>9}{'wall':>8}{'instr':>8}{'cpu':>8}")
    for name, entry in summary["metrics"].items():
        ratios = "".join(f"{entry[key]['ratio']:>8.3f}" if key in entry else f"{'-':>8}" for key in MEASURES)
        print(f"{name:<20}{entry['wall']['baseline'] * 1000:>9.1f}{entry['wall']['candidate'] * 1000:>9.1f}{ratios}")
    print("geomean " + " ".join(f"{key} {value:.4f}" for key, value in summary["geomean"].items()))
