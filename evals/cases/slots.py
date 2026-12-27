"""Run slots: with `STACK_RUN_SLOTS=N` at most N tasks run at once, and the wait for a turn is reported."""
import json
import signal
import subprocess
import time

from cases.common import compiled, kill
from harness import PG, case, check, wait_until

COUNTED = 'echo + >>"$COUNT"; sleep 0.3; echo - >>"$COUNT"'


def task(name, run, extra="services = []\n"):
    """A task table whose body is a shell command."""
    return f"[tasks.{name}]\n{extra}run = {json.dumps(run)}\n"


def project(box, *tasks, name="p", slots=1, git=False):
    """A compiled project with these tasks, and the cap set for every later call."""
    path = compiled(box, box.project(name, "".join(tasks), git=git))
    if slots:
        box.env["STACK_RUN_SLOTS"] = str(slots)
    box.env["COUNT"] = str(box.root / "count")
    return path


def most(box):
    """The most tasks that ran at once, by what each logged as it began and ended."""
    now = peak = 0
    for line in (box.root / "count").read_text().split():
        now += 1 if line == "+" else -1
        peak = max(peak, now)
    return peak


def start(box, path, *arguments, **env):
    """Start a run and return its process, whose output is kept."""
    return box.popen("run", *arguments, cwd=path, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)


def together(box, path, count, *arguments):
    """The results of `count` runs started at the same time."""
    children = [start(box, path, *arguments) for _ in range(count)]
    return [(*child.communicate(timeout=60), child.returncode) for child in children]


class Holding:
    """A run of the task `hold` that keeps its slot until it is let go."""

    def __init__(self, box, path):
        self.go, self.done = box.root / f"go{time.monotonic_ns()}", box.root / f"done{time.monotonic_ns()}"
        self.child = start(box, path, "--json", "hold", GO=str(self.go), DONE=str(self.done))
        wait_until(self.go.exists, message="the holder never started")

    def release(self):
        """Let the task end and return its data."""
        self.done.touch()
        return json.loads(self.child.communicate(timeout=30)[0])["data"]


HOLD = task("hold", 'touch "$GO"; while [ ! -e "$DONE" ]; do sleep 0.02; done')
MARK = task("mark", 'echo ran >>"$COUNT"')


@case("slots.off_by_default")
def _(box):
    """Without the setting nothing waits, nothing is reported and nothing is written."""
    path = project(box, task("count", COUNTED), slots=0)
    results = together(box, path, 4, "--json", "count")
    check(all(code == 0 and "waited_ms" not in json.loads(out)["data"] for out, _, code in results), f"{results}")
    check(most(box) > 1, "the runs did not overlap")
    for off in ("0", ""):
        check("waited_ms" not in box.stack("run", "--json", "count", cwd=path, env={"STACK_RUN_SLOTS": off}).data, f"{off!r} is off")
    check(not list(box.home.rglob("slots")), "a slot was written")


@case("slots.cap_and_wait")
def _(box):
    """Runs beyond the cap wait for their turn, in every checkout, and say how long; none fails."""
    first, second = (project(box, task("count", COUNTED), name=name, slots=2) for name in ("a", "b"))
    children = [start(box, path, "--json", "count") for path in (first, second) * 3]
    results = [json.loads(child.communicate(timeout=60)[0])["data"] for child in children]
    check(all(data["exit_code"] == 0 for data in results), f"{results}")
    check(most(box) == 2, f"{most(box)} tasks ran at once")
    waits = sorted(data["waited_ms"] for data in results)
    check(waits[0] < 200 and waits[-1] > 400, f"waits: {waits}")
    out, err, code = zip(*together(box, first, 3, "count"))
    check(code == (0, 0, 0) and any("run slot" in text for text in err), f"a plain run says that it waits: {err}")


@case("slots.dead_holder")
def _(box):
    """A holder that is killed gives its slot back at once."""
    path = project(box, HOLD, MARK)
    holder = Holding(box, path)
    waiter = start(box, path, "--json", "mark")
    time.sleep(0.4)
    check(waiter.poll() is None, "the second run did not wait")
    kill(box, holder.child.pid)
    holder.child.wait(10)
    began = time.monotonic()
    data = json.loads(waiter.communicate(timeout=10)[0])["data"]
    check(data["exit_code"] == 0 and time.monotonic() - began < 3, f"{data}")
    holder.done.touch()


@case("slots.deadline")
def _(box):
    """A run waits no longer than its timeout, and the wait takes nothing from the time its command gets."""
    path = project(box, HOLD, MARK, task("slow", "sleep 1.2; echo ran"))
    holder = Holding(box, path)
    began = time.monotonic()
    error = box.stack("run", "--json", "--timeout", "1s", "mark", cwd=path).fails("timed_out", 124).json["error"]
    check(0.9 < time.monotonic() - began < 3 and "nothing ran" in error["message"], f"{error}")
    check(error["details"][0]["waited_ms"] >= 900 and not (box.root / "count").exists(), f"{error}")
    client = box.mcp(roots=[path])
    check(client.call("stack_run", task="mark", timeout_secs=1)["error"]["code"] == "timed_out", "over MCP")
    client.finish()
    waiter = start(box, path, "--json", "--timeout", "2s", "slow")
    time.sleep(1.2)
    holder.release()
    data = json.loads(waiter.communicate(timeout=20)[0])["data"]
    check(data["exit_code"] == 0 and data["waited_ms"] > 900, f"{data}")


@case("slots.cancelled_while_waiting")
def _(box):
    """A waiting run that is interrupted or cancelled ends at once, never runs and holds up nobody."""
    path = project(box, HOLD, MARK, task("last", "echo ran"))
    holder = Holding(box, path)
    for number in (signal.SIGINT, signal.SIGTERM):
        waiter = start(box, path, "--json", "mark")
        time.sleep(0.4)
        waiter.send_signal(number)
        waiter.communicate(timeout=3)
        check(waiter.returncode != 0, f"{number}: exit {waiter.returncode}")
    client = box.mcp(roots=[path])
    waiting = client.begin("tools/call", {"name": "stack_run", "arguments": {"task": "mark"}})
    time.sleep(0.4)
    client.cancel(waiting)
    began = time.monotonic()
    client.call("stack_errors")
    check(client.finish() == 0 and time.monotonic() - began < 5, "the cancelled call held the server")
    holder.release()
    check(box.stack("run", "--json", "last", cwd=path).data["waited_ms"] < 200, "the slot is free again")
    check(not (box.root / "count").exists(), "a cancelled run ran")


@case("slots.nested_runs")
def _(box):
    """A task that calls `stack run` does not wait for its own slot: directly, with a clean environment, from init, or under MCP."""
    stack = json.dumps(box.binary)
    inner = task("inner", "echo inner")
    call = f"{stack} run --timeout 20s inner"
    path = project(box, inner, task("outer", call), task("twice", f"{stack} run --timeout 20s outer & wait $!"))
    for arguments in (("outer",), ("twice",), ("--clean-env", "outer")):
        result = box.stack("run", "--json", *arguments, cwd=path, env={"STACK_RUN_SLOTS": "1"}, timeout=30)
        check(result.ok().data["stdout"] == "inner\n", f"{arguments}: {result.brief}")
    client = box.mcp(roots=[path])
    check(client.call("stack_run", task="outer")["data"]["stdout"] == "inner\n", "under MCP")
    client.finish()
    database = PG + 'init = ["seed"]\n' + task("seed", f"{stack} run --timeout 20s inner >seed.log", 'services = ["postgres"]\n')
    path = project(box, inner, database, task("query", "cat seed.log", 'services = ["postgres"]\n'), name="db")
    result = box.stack("run", "--json", "--up", "query", cwd=path, timeout=90)
    check(result.ok().data["stdout"] == "inner\n", f"init: {result.brief}")


@case("slots.only_runs_wait")
def _(box):
    """While every slot is taken, `exec` and the rest of Stack go on, and so does another user's cap."""
    path = project(box, HOLD, MARK)
    holder = Holding(box, path)
    began = time.monotonic()
    check(box.stack("exec", "--json", "--", "echo", "x", cwd=path).data["stdout"] == "x\n", "exec")
    box.stack("status", "--json", cwd=path)
    elsewhere = {"STACK_STATE_DIR": str(box.root / "other-user")}
    box.stack("run", "--json", "mark", cwd=compiled(box, box.project("q", MARK)), env=elsewhere).ok()
    check(time.monotonic() - began < 5, "something waited")
    holder.release()


@case("slots.bad_setting")
def _(box):
    """A cap that is not a number is refused, before anything runs."""
    path = project(box, MARK)
    for value in ("many", "-1", "1.5"):
        box.stack("run", "--json", "mark", cwd=path, env={"STACK_RUN_SLOTS": value}).fails("usage", 2)
    check(not (box.root / "count").exists(), "it ran")


@case("slots.work_during_the_wait")
def _(box):
    """What changes while a run waits is its input, not a change during the run."""
    path = project(box, HOLD, task("show", "cat app.txt"), git=True)
    holder = Holding(box, path)
    waiter = start(box, path, "--json", "show")
    time.sleep(0.4)
    (path / "app.txt").write_text("new\n")
    holder.release()
    data = json.loads(waiter.communicate(timeout=20)[0])["data"]
    check(data["stdout"] == "new\n" and data["receipt"]["outcome"] == "passed", f"{data}")
