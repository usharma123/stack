"""Run slots: with `STACK_RUN_SLOTS=N` at most N tasks run at once, and the wait for a turn is reported."""
import fcntl
import json
import os
import signal
import subprocess
import sys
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


def threads(pid):
    """How many threads a process has."""
    if sys.platform == "linux":
        return len(os.listdir(f"/proc/{pid}/task"))
    return len(subprocess.run(["ps", "-M", str(pid)], capture_output=True, text=True).stdout.splitlines()) - 1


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
    check(not (box.root / "s" / "slots").exists(), "a slot was written")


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
    late = start(box, path, "--json", "--timeout", "1s", "mark")
    time.sleep(0.5)
    late.send_signal(signal.SIGSTOP)
    time.sleep(1)
    holder.release()
    late.send_signal(signal.SIGCONT)
    late = json.loads(late.communicate(timeout=10)[0])
    check(late["error"]["code"] == "timed_out" and not (box.root / "count").exists(), f"a slot after the deadline: {late}")
    holder = Holding(box, path)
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
    first = start(box, path, "--json", "last")
    time.sleep(0.3)
    client = box.mcp(roots=[path])
    waiting = client.begin("tools/call", {"name": "stack_run", "arguments": {"task": "mark"}})
    time.sleep(0.4)
    client.cancel(waiting)
    began = time.monotonic()
    client.call("stack_errors")
    before = threads(client.child.pid)
    for _ in range(3):
        waiting = client.begin("tools/call", {"name": "stack_run", "arguments": {"task": "mark"}})
        time.sleep(0.2)
        client.cancel(waiting)
    client.call("stack_errors")
    wait_until(lambda: threads(client.child.pid) <= before, message="cancelled calls left threads behind")
    check(client.finish() == 0 and time.monotonic() - began < 5, "the cancelled call held the server")
    holder.release()
    first.communicate(timeout=10)
    check(box.stack("run", "--json", "last", cwd=path).data["waited_ms"] < 200, "the slot is free again")
    check(not (box.root / "count").exists(), "a cancelled run ran")


@case("slots.nested_runs")
def _(box):
    """A task that calls `stack run` does not wait for its own slot: directly, with a clean environment, 70 processes down, from init, or under MCP."""
    stack = json.dumps(box.binary)
    inner = task("inner", "echo inner")
    call = f"STACK_RUN_SLOTS=1 {stack} run --timeout 20s inner"
    deep = f'n=${{1:-70}}; if [ $n = 0 ]; then {call}; else sh deep.sh $((n - 1)); exit $?; fi'
    path = project(box, inner, task("outer", call), task("twice", f"{stack} run --timeout 20s outer & wait $!"), task("deep", "sh deep.sh"))
    box.write(path, {"deep.sh": deep})
    for arguments in (("outer",), ("twice",), ("--clean-env", "outer"), ("deep",)):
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
    check(waiter.poll() is None, "the run did not wait")
    (path / "app.txt").write_text("new\n")
    holder.release()
    data = json.loads(waiter.communicate(timeout=20)[0])["data"]
    check(data["stdout"] == "new\n" and data["receipt"]["outcome"] == "passed" and data["waited_ms"] > 0, f"{data}")


@case("slots.only_the_task_is_nested")
def _(box):
    """A run that `stack_exec` starts waits for the task that `stack_run` runs on the same connection."""
    path, other = project(box, HOLD), project(box, MARK, name="q")
    client = box.mcp(roots=[path, other])
    go, done = box.root / "go", box.root / "done"
    script = f'touch "{go}"; while [ ! -e "{done}" ]; do sleep 0.02; done'
    (path / "stack.toml").write_text((path / "stack.toml").read_text() + task("wait", script))
    box.stack("compile", cwd=path).ok()
    holding = client.begin("tools/call", {"name": "stack_run", "arguments": {"task": "wait", "dir": str(path)}})
    wait_until(go.exists, message="the holder never started")
    result = client.call("stack_exec", command=[box.binary, "run", "--json", "--timeout", "1s", "mark"], dir=str(other))
    check(json.loads(result["data"]["stdout"])["error"]["code"] == "timed_out", f"{result}")
    lines = [json.dumps(m) for m in (
        {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": {"name": "evals", "version": "1"}}},
        {"jsonrpc": "2.0", "method": "notifications/initialized"},
        {"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "stack_exec", "arguments": {
            "dir": str(other), "command": [box.binary, "run", "--json", "--timeout", "1s", "mark"]}}})]
    (other / "calls").write_text("\n".join(lines) + "\n")
    second = client.call("stack_exec", command=["sh", "-c", f"{json.dumps(box.binary)} mcp <calls"], dir=str(other))["data"]["stdout"]
    check("no run slot was free" in second, second)
    check(not (box.root / "count").exists(), "a run under a second server took the slot of the first one's task")
    done.touch()
    client.answer(holding)
    client.finish()


@case("slots.free_before_the_result_is_read")
def _(box):
    """A task that has ended gives its slot back, also while nobody reads its result."""
    path = project(box, MARK, task("talk", 'head -c 65536 /dev/zero | tr "\\0" x; touch "$GO"'))
    go = box.root / "go"
    child = start(box, path, "--json", "talk", GO=str(go))
    wait_until(go.exists, message="the task never ended")
    data = box.stack("run", "--json", "--timeout", "3s", "mark", cwd=path).ok().data
    check(data["waited_ms"] < 2500, f"{data}")
    child.communicate(timeout=10)


@case("slots.wait_told_when_planning_times_out")
def _(box):
    """A run that got its slot and then waited too long for its checkout still says how long the slot took."""
    path = project(box, HOLD)
    locks = lambda: set((box.root / "s" / "projects").glob("*.lock"))
    before = locks()
    other = project(box, MARK, name="q")
    box.stack("run", "--json", "mark", cwd=other).ok()
    holder = Holding(box, path)
    waiter = start(box, other, "--json", "--timeout", "1s", "mark")
    time.sleep(0.5)
    held = [open(lock) for lock in locks() - before]
    for lock in held:
        fcntl.flock(lock, fcntl.LOCK_EX)
    holder.release()
    error = json.loads(waiter.communicate(timeout=20)[0])["error"]
    for lock in held:
        lock.close()
    check(held and error["code"] == "timed_out" and "run slot" not in error["message"], f"{error}")
    check(error["details"][0].get("waited_ms", 0) >= 300, f"{error}")


@case("slots.smaller_cap_first")
def _(box):
    """A run that waits under a smaller cap does not keep one with a larger cap from a free slot."""
    path = project(box, HOLD, MARK)
    holder = Holding(box, path)
    waiter = start(box, path, "--json", "mark")
    time.sleep(0.4)
    data = box.stack("run", "--json", "--timeout", "2s", "mark", cwd=path, env={"STACK_RUN_SLOTS": "2"}).ok().data
    check(data["waited_ms"] < 1000 and waiter.poll() is None, f"{data}")
    holder.release()
    waiter.communicate(timeout=10)
