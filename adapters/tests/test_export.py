"""`examples/export/mlflow.py` with projects that a real `stack` made, so they need its build in `target`.

Each test runs against a small server that keeps what MLflow's REST API promises and no more. With STACK_MLFLOW=1 it also runs
against a real MLflow, which `uvx` installs.
"""

import base64
import collections
import concurrent.futures
import importlib.util
import json
import os
import pathlib
import re
import signal
import socket
import stat
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import pytest

REPO = pathlib.Path(__file__).parents[2]
SCRIPT = REPO / "examples/export/mlflow.py"
BUILT = sorted(REPO.glob("target/**/debug/stack"), key=lambda path: path.stat().st_mtime)
MLFLOW = ["uvx", "--python", "3.12", "--exclude-newer", "2026-12-29T00:00:00Z", "mlflow@3.19.0", "server"]
REAL = pytest.mark.skipif(os.environ.get("STACK_MLFLOW") != "1", reason="STACK_MLFLOW=1 does not ask for a real MLflow")
EXAM, PRACTICE = ["quibblefrotz", "vexillum"], ["snorkwhiffle", "glimmerfax"]
pytestmark = pytest.mark.skipif(not BUILT, reason="cargo build has made no stack")


class Refused(Exception):
    """An answer of the small server that is an error."""


class Small:
    """A tracking server as the documentation of the REST API describes it: a metric that is sent twice is there twice."""

    def __init__(self):
        self.experiments, self.runs, self.files, self.lock = {}, {}, {}, threading.Lock()

    def answer(self, method, path, body):
        url = urllib.parse.urlsplit(path)
        with self.lock:
            if method == "PUT":
                self.files[url.path] = body
                return {}
            asked = json.loads(body) if body else dict(urllib.parse.parse_qsl(url.query))
            return getattr(self, url.path.removeprefix("/api/2.0/mlflow/").translate({47: 95, 45: 95}))(**asked)

    def experiments_create(self, name):
        if name in self.experiments:
            raise Refused("RESOURCE_ALREADY_EXISTS")
        self.experiments[name] = str(len(self.experiments) + 1)
        return {"experiment_id": self.experiments[name]}

    def experiments_get_by_name(self, experiment_name):
        return {"experiment": {"experiment_id": self.experiments[experiment_name]}}

    def runs_create(self, experiment_id, run_name, start_time, tags):
        id = uuid.uuid4().hex
        info = {"run_id": id, "run_name": run_name, "experiment_id": experiment_id, "start_time": start_time}
        info |= {"status": "RUNNING", "lifecycle_stage": "active"}
        info["artifact_uri"] = f"mlflow-artifacts:/{experiment_id}/{id}/artifacts"
        self.runs[id] = {"info": info, "tags": {}, "params": {}, "metrics": []}
        self.runs_log_batch(id, tags=tags)
        return {"run": self.shown(self.runs[id])}

    def runs_log_batch(self, run_id, metrics=(), params=(), tags=()):
        run = self.runs[run_id]
        if max(len(params), len(tags)) > 100 or len(metrics) + len(params) + len(tags) > 1000:
            raise Refused("INVALID_PARAMETER_VALUE")
        for one in [*params, *tags]:
            if not isinstance(one["value"], str) or len(one["value"]) > 5000:
                raise Refused("INVALID_PARAMETER_VALUE")
        for param in params:
            if run["params"].setdefault(param["key"], param["value"]) != param["value"]:
                raise Refused("INVALID_PARAMETER_VALUE")
        run["tags"].update((tag["key"], tag["value"]) for tag in tags)
        run["metrics"].extend(metrics)
        return {}

    def runs_update(self, run_id, **new):
        self.runs[run_id]["info"].update(new)
        return {}

    def runs_delete(self, run_id):
        self.runs[run_id]["info"]["lifecycle_stage"] = "deleted"
        return {}

    def runs_search(self, experiment_ids, run_view_type="ACTIVE_ONLY", filter="", max_results=1000, page_token=""):
        """Pages of two runs, so that whoever asks has to turn them."""
        key, value = filter.replace("`", "'").split("'")[1::2] if filter else ("", "")
        found = [
            self.shown(run)
            for run in self.runs.values()
            if run["info"]["experiment_id"] in experiment_ids and (not filter or run["tags"].get(key) == value)
            if run_view_type == "ALL" or run["info"]["lifecycle_stage"] == "active"
        ]
        start = int(page_token or 0)
        more = {"next_page_token": str(start + 2)} if len(found) > start + 2 else {}
        return {"runs": found[start : start + 2]} | more

    def metrics_get_history(self, run_id, metric_key):
        return {"metrics": [metric for metric in self.runs[run_id]["metrics"] if metric["key"] == metric_key]}

    @staticmethod
    def shown(run):
        pairs = {name: [{"key": k, "value": v} for k, v in run[name].items()] for name in ("params", "tags")}
        return {"info": run["info"], "data": pairs | {"metrics": run["metrics"]}}

    def stored(self):
        return json.dumps([self.experiments, self.runs]).encode() + b"".join(self.files.values())


class Mlflow:
    """The real one, in a directory of its own."""

    def __init__(self, directory):
        self.directory = directory
        with socket.socket() as free:
            free.bind(("127.0.0.1", 0))
            port = free.getsockname()[1]
        command = [*MLFLOW, "--host", "127.0.0.1", "--port", str(port), "--workers", "1"]
        command += ["--backend-store-uri", f"sqlite:///{directory}/db", "--artifacts-destination", directory / "files"]
        env = os.environ | {"MLFLOW_DISABLE_TELEMETRY": "true", "DO_NOT_TRACK": "true"}
        with (directory / "log").open("wb") as log:
            self.program = subprocess.Popen(
                command, cwd=directory, env=env, stdout=log, stderr=log, start_new_session=True
            )
        self.url, end = f"http://127.0.0.1:{port}", time.time() + 120
        while True:
            try:
                urllib.request.urlopen(self.url + "/health", timeout=5)
                return
            except OSError:
                assert self.program.poll() is None and time.time() < end, (directory / "log").read_text()[-3000:]
                time.sleep(0.1)

    def answer(self, method, path, body):
        headers = {"content-type": "application/json"}
        request = urllib.request.Request(self.url + path, body or None, headers, method=method)
        try:
            return json.load(urllib.request.urlopen(request, timeout=20))
        except urllib.error.HTTPError as e:
            raise Refused(json.load(e)["error_code"]) from e

    def stored(self):
        return b"".join(path.read_bytes() for path in self.directory.rglob("*") if path.is_file())


class Front:
    """What the exporter talks to. It hands on every request, and can kill who sent it before the answer. With `go_on` it keeps
    the first run that is to be made until that is set."""

    def __init__(self, behind):
        self.behind, self.asked, self.logins, self.kill = behind, [], set(), None
        self.reached, self.go_on = threading.Event(), None
        front = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def do_GET(self):
                body = self.rfile.read(int(self.headers["content-length"] or 0))
                front.logins.add(self.headers["authorization"])
                if front.go_on and self.path.endswith("runs/create"):
                    front.reached.set()
                    front.go_on.wait(60)
                try:
                    code, told = 200, front.behind.answer(self.command, self.path, body)
                except Refused as e:
                    code, told = 400, {"error_code": str(e), "message": f"no: {e}"}
                front.asked.append(urllib.parse.urlsplit(self.path).path.split("mlflow/")[-1])
                if front.kill and len(front.asked) == front.kill[0]:
                    front.kill[1].result().kill()
                    return
                self.send_response(code)
                self.end_headers()
                self.wfile.write(json.dumps(told).encode())

            do_POST = do_PUT = do_GET

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.url = f"http://127.0.0.1:{self.server.server_port}"
        threading.Thread(target=self.server.serve_forever, args=[0.02], daemon=True).start()

    def call(self, path, **body):
        return self.behind.answer("POST", f"/api/2.0/mlflow/{path}", json.dumps(body).encode())

    def found(self, experiment, view="ALL"):
        named = urllib.parse.urlencode({"experiment_name": experiment})
        found = self.behind.answer("GET", f"/api/2.0/mlflow/experiments/get-by-name?{named}", b"")["experiment"]
        runs, token = [], {}
        while token is not None:
            page = self.call("runs/search", experiment_ids=[found["experiment_id"]], run_view_type=view, **token)
            runs += page.get("runs", [])
            token = {"page_token": page["next_page_token"]} if page.get("next_page_token") else None
        return runs

    def runs(self, experiment, view="ALL"):
        """All that is known of each run, by the name that Stack gives it. A metric is there with each time it was sent."""
        told = {}
        for run in self.found(experiment, view):
            tags, params = (
                {one["key"]: one["value"] for one in run["data"].get(name, [])} for name in ("tags", "params")
            )
            metrics = collections.defaultdict(list)
            for key in {metric["key"] for metric in run["data"].get("metrics", [])}:
                asked = urllib.parse.urlencode({"run_id": run["info"]["run_id"], "metric_key": key})
                history = self.behind.answer("GET", f"/api/2.0/mlflow/metrics/get-history?{asked}", b"")
                metrics[key] = [metric["value"] for metric in history["metrics"]]
            assert tags["stack.run"] not in told, "a run is there twice"
            tags.pop("mlflow.runName", None)
            told[tags["stack.run"]] = {
                "status": run["info"]["status"],
                "times": [int(run["info"].get(time) or 0) for time in ("start_time", "end_time")],
                "tags": tags,
                "params": params,
                "metrics": dict(metrics),
            }
        return told


@pytest.fixture(scope="module", params=["small", pytest.param("mlflow", marks=REAL)])
def behind(request, tmp_path_factory):
    if request.param == "small":
        yield Small()
        return
    server = Mlflow(tmp_path_factory.mktemp("mlflow"))
    yield server
    os.killpg(server.program.pid, signal.SIGKILL)
    server.program.wait()


@pytest.fixture
def server(behind):
    front = Front(behind)
    yield front
    front.server.shutdown()
    front.server.server_close()


class Project:
    def __init__(self, directory):
        self.directory = directory
        self.env = {name: value for name, value in os.environ.items() if not name.startswith(("STACK_", "MLFLOW_"))}
        self.env["PATH"] = f"{BUILT[-1].parent}:{self.env['PATH']}"
        self.stack("init")

    def write(self, name, value):
        (self.directory / name).write_text(value if isinstance(value, str) else json.dumps(value))
        return name

    def stack(self, *words):
        command = ["stack", *words, "--json"]
        ran = subprocess.run(command, cwd=self.directory, env=self.env, capture_output=True, text=True, check=False)
        told = json.loads(ran.stdout)
        assert told["ok"], told
        return told["data"]

    def job(self, name, script, **more):
        job = {"argv": ["sh", "-c", script], **more}
        place = {"backend": "local", "gpus": 0, "max_seconds": 60}
        return self.stack("run", self.write(name, {"hypothesis": f"{name} works", "place": place, "job": job}))["run"]

    def start(self, url, experiment, *more, **env):
        command = [sys.executable, "-I", SCRIPT, "--server", url, "--experiment", experiment, *more]
        pipes = {"stdout": subprocess.PIPE, "stderr": subprocess.PIPE, "text": True}
        return subprocess.Popen(command, cwd=self.directory, env=self.env | env, **pipes)

    def export(self, *args, **env):
        said, wrong = (program := self.start(*args, **env)).communicate(timeout=20)
        assert program.returncode == 0, wrong
        return said


@pytest.fixture(scope="module")
def project(tmp_path_factory):
    """A measurement, a job that fails and an exam that is passed, once an export has found no server.

    What is asked and answered in the exam, and the names of its files, have words that occur nowhere else. So do the
    practice questions, which the job prints too.
    """
    made = Project(tmp_path_factory.mktemp("project"))
    (made.directory / "rules.py").symlink_to(REPO / "examples/parity/rules.py")

    def items(name, asked, answer, count):
        lines = [{"input": f"{asked} {n}: which?", "reference": f"{answer}{n % 2}"} for n in range(count)]
        return made.write(name, "".join(json.dumps(line) + "\n" for line in lines))

    rules = [
        f"{ask} \\d*{end}: => {answer}{n}" for ask, answer in [EXAM, PRACTICE] for n, end in enumerate(["[02468]", ""])
    ]
    made.write("rules.txt", "\n".join(rules))
    made.write("none.txt", ". => none")
    recipe = {"weights": "rules.txt", "engine": {"adapter": "rules.py"}}
    place = {"backend": "local", "gpus": 0, "max_seconds": 60}
    measure = {
        "recipe": recipe,
        "items": items("dev.jsonl", *PRACTICE, 20),
        "scorer": "exact",
        "load": {"concurrency": 4},
    }
    exam = {"pool": {"items": items(f"{EXAM[0]}.jsonl", *EXAM, 100)}, "scorer": "exact"}
    policy = json.loads((REPO / "examples/parity/policy.json").read_text()) | {"line": "words", "place": place}
    policy |= {"anchor": recipe | {"weights": "none.txt"}, "exam": made.write(f"{EXAM[1]}.json", exam)}
    made.stack("seal", made.write("policy.json", policy))
    made.stack("run", made.write("rules.json", {"hypothesis": "Two rules suffice", "place": place, "measure": measure}))
    more = {"env": {"WORD": PRACTICE[1]}, "inputs": {"rules": "rules.txt"}, "max_seconds_in_all": 50}
    made.job("fails.json", f"echo {PRACTICE[0]} >&2; exit 3", **more)
    with socket.socket() as closed:
        closed.bind(("127.0.0.1", 0))
        made.away = made.start(f"http://127.0.0.1:{closed.getsockname()[1]}", "away")
        made.exam = made.stack("submit", "words", "r1", "--wait", "60")
        made.away_said = made.away.communicate(timeout=20)
    for run in ("r1", "r2"):
        made.stack("status", run, "--wait", "60")
    return made


@pytest.fixture
def name():
    return f"orders {uuid.uuid4().hex}"


def test_an_export_that_finds_no_server_says_so_and_disturbs_no_exam(project):
    said, wrong = project.away_said
    assert (project.away.returncode, said, len(wrong.splitlines())) == (1, "", 1), wrong
    assert "http://127.0.0.1:" in wrong
    assert project.exam["end"]["result"]["verdict"]["outcome"] == "pass"


def test_what_mlflow_shows_is_what_stack_says_and_nothing_that_was_asked(project, server, name):
    project.export(server.url, name)
    seen = server.runs(name)
    measured, failed, exam = (project.stack("why", run) for run in ("r1", "r2", "r3"))
    assert {run: one["status"] for run, one in seen.items()} == {"r1": "FINISHED", "r2": "FAILED", "r3": "FINISHED"}
    for run in (measured, failed, exam):
        one = seen[run["run"]]
        assert (one["tags"]["stack.body"], one["times"]) == (run["body"], [run["at"], run["ended_at"]])
        assert one["tags"]["mlflow.note.content"] == run["experiment"]["hypothesis"]
        assert one["metrics"]["usd_micro"] == [sum(launch["usd_micro"] for launch in run["launches"].values())]
        assert one["params"]["place.backend"] == "local"

    recipe, params = measured["experiment"]["measure"]["recipe"], seen["r1"]["params"]
    assert params["recipe.weights"] == seen["r3"]["params"]["recipe.weights"] == recipe["weights"]
    assert params["recipe.engine.adapter"] == recipe["engine"]["adapter"]
    assert (params["items"], params["load.concurrency"]) == (measured["experiment"]["measure"]["items"], "4")
    numbers = {key: value for key, value in measured["end"]["result"].items() if isinstance(value, int)}
    assert numbers["good"] == 20
    assert numbers.items() <= {key: value for key, (value,) in seen["r1"]["metrics"].items()}.items()
    assert seen["r1"]["metrics"]["doubts"] == [0]
    assert seen["r2"]["params"]["inputs.rules"] == recipe["weights"]
    assert seen["r2"]["params"]["max_seconds_in_all"] == "50"

    result, tags, metrics = exam["end"]["result"], seen["r3"]["tags"], seen["r3"]["metrics"]
    assert (tags["stack.verdict"], tags["stack.reason"]) == ("pass", "gain_shown")
    assert (tags["stack.line"], tags["stack.trust"], tags["stack.parent"]) == ("words", "self-judged", "r1")
    assert tags["stack.policy"] == exam["note"]["exam"]["policy"]
    numbers = {f"verdict.{key}": [value] for key, value in result["verdict"].items() if isinstance(value, int)}
    assert len(numbers) == 7 and numbers.items() <= metrics.items() and metrics["kept_as"] == [1]

    stored = server.behind.stored().lower()
    assert recipe["weights"].encode() in stored
    for word in EXAM + PRACTICE:
        assert word.encode() not in stored, word


def test_doing_it_again_changes_nothing(project, server, name):
    project.export(server.url, name)
    before = server.runs(name)
    server.asked.clear()
    project.export(server.url, name)
    assert server.runs(name) == before
    assert set(server.asked) <= {"experiments/create", "experiments/get-by-name", "runs/search"}


def test_one_that_was_killed_after_any_request_is_completed_by_the_next(project, behind, name):
    whole = Front(behind)
    project.export(whole.url, name)
    wanted, requests = whole.runs(name), len(whole.asked)
    assert requests >= 11

    def broken(n):
        front, program = Front(behind), concurrent.futures.Future()
        front.kill = (n, program)
        program.set_result(project.start(front.url, f"{name} {n}"))
        program.result().communicate(timeout=20)
        assert (program.result().returncode, len(front.asked)) == (-signal.SIGKILL, n)
        project.export(front.url, f"{name} {n}")
        return front.runs(f"{name} {n}")

    with concurrent.futures.ThreadPoolExecutor(4) as pool:
        for n, seen in enumerate(pool.map(broken, range(1, requests + 1)), 1):
            assert seen == wanted, f"killed after request {n}"


def held(project, behind, name):
    """Kill an export whose first run is made only when the function that this returns is called."""
    late = Front(behind)
    late.go_on = threading.Event()
    program = project.start(late.url, name)
    assert late.reached.wait(20)
    program.kill()
    program.communicate()

    def make():
        late.go_on.set()
        while "runs/create" not in late.asked:
            time.sleep(0.01)

    return make


def test_a_run_that_is_made_only_after_the_next_export_does_not_stay_there_twice(project, behind, server, name):
    make = held(project, behind, name)
    project.export(server.url, name)
    wanted = server.runs(name)
    make()
    assert len(server.found(name)) == 4
    assert "and 1 deleted that was there twice" in project.export(server.url, name)
    assert (server.runs(name, "ACTIVE_ONLY"), len(server.found(name))) == (wanted, 4)
    assert "deleted" not in project.export(server.url, name)
    (kept,) = {run["info"]["run_id"] for run in server.found(name, "ACTIVE_ONLY") if run["info"]["run_name"] == "r1"}
    server.call("runs/delete", run_id=kept)
    project.export(server.url, name)
    assert server.runs(name, "ACTIVE_ONLY").keys() == {"r2", "r3"}


def test_an_open_run_that_was_deleted_stays_so_if_it_is_made_once_more(tmp_path, behind, server, name):
    project = Project(tmp_path)
    project.job("waits.json", 'until [ -e "$GO" ]; do sleep 0.05; done', env={"GO": str(tmp_path / "go")})
    make = held(project, behind, name)
    project.export(server.url, name)
    (seen,) = server.found(name)
    server.call("runs/delete", run_id=seen["info"]["run_id"])
    make()
    project.export(server.url, name)
    assert (len(server.found(name)), server.found(name, "ACTIVE_ONLY")) == (2, [])
    (tmp_path / "go").touch()
    project.stack("status", "r1", "--wait", "30")
    project.export(server.url, name)
    assert (len(server.found(name)), server.found(name, "ACTIVE_ONLY")) == (2, [])


def test_two_at_once_send_each_run_once(project, server, name):
    programs = [project.start(server.url, name) for _ in range(3)]
    for program in programs:
        _, wrong = program.communicate(timeout=20)
        assert program.returncode == 0, wrong
    assert len(server.runs(name)) == 3
    assert server.asked.count("runs/create") == 3


def test_an_open_run_is_shown_as_running_and_later_completed(tmp_path, server, name):
    project = Project(tmp_path)
    project.job(
        "waits.json", 'until [ -e "$GO" ]; do sleep 0.05; done; echo 1 > {out}/made', env={"GO": str(tmp_path / "go")}
    )
    project.export(server.url, name)
    (open_run,) = server.runs(name).values()
    assert (open_run["status"], "usd_micro" in open_run["metrics"]) == ("RUNNING", False)
    (tmp_path / "go").touch()
    ended = project.stack("status", "r1", "--wait", "30")
    project.export(server.url, name)
    (done,) = server.runs(name).values()
    assert (done["status"], done["tags"]["stack.output"]) == ("FINISHED", ended["end"]["output"])


def test_what_was_changed_or_deleted_in_mlflow_stays_so(project, server, name):
    project.export(server.url, name)
    experiment = json.loads(json.dumps(server.runs(name)))
    named = urllib.parse.urlencode({"experiment_name": name})
    found = server.behind.answer("GET", f"/api/2.0/mlflow/experiments/get-by-name?{named}", b"")["experiment"][
        "experiment_id"
    ]
    ids = {}
    token = {}
    while token is not None:
        page = server.call("runs/search", experiment_ids=[found], **token)
        ids |= {run["info"]["run_name"]: run["info"]["run_id"] for run in page["runs"]}
        token = {"page_token": page["next_page_token"]} if page.get("next_page_token") else None
    note = {"key": "mlflow.note.content", "value": "Seen by Ana"}
    server.call("runs/log-batch", run_id=ids["r1"], tags=[note])
    server.call("runs/update", run_id=ids["r1"], run_name="the best so far")
    server.call("runs/delete", run_id=ids["r2"])
    project.export(server.url, name)
    assert server.runs(name, "ACTIVE_ONLY").keys() == {"r1", "r3"}
    assert server.runs(name)["r1"]["tags"] == experiment["r1"]["tags"] | {note["key"]: note["value"]}


def test_practice_questions_are_sent_only_if_asked_for_and_those_of_an_exam_never(project, tmp_path):
    behind = Small()
    front = Front(behind)
    project.export(front.url, "orders")
    project.export(front.url, "orders", "--with-questions")
    (sent,) = behind.files.values()
    assert sent == pathlib.Path(project.stack("why", "r1")["end"]["result"]["answers"]).read_bytes()
    assert PRACTICE[0].encode() in sent
    before = len(front.asked)
    project.export(front.url, "orders", "--with-questions")
    assert not {"runs/log-batch", "runs/update"} & set(front.asked[before:])
    for word in EXAM:
        assert word.encode() not in behind.stored().lower()


@REAL
def test_a_real_mlflow_takes_the_practice_questions(project, server, name):
    project.export(server.url, name, "--with-questions")
    if isinstance(server.behind, Mlflow):
        (sent,) = server.behind.directory.glob("files/*/*/artifacts/answers.jsonl")
        assert sent.read_bytes() == pathlib.Path(project.stack("why", "r1")["end"]["result"]["answers"]).read_bytes()


def answers_as_stack(directory, runs):
    """A `stack` that knows only these runs."""
    said = {"status": {"runs": [{"run": run["run"]} for run in reversed(runs)]}} | {run["run"]: run for run in runs}
    for name, data in said.items():
        (directory / name).write_text(json.dumps({"ok": True, "data": data}))
    program = directory / "stack"
    program.write_text(f'#!/bin/sh\n[ "$1" = why ] && shift\ncat "{directory}/$1"\n')
    program.chmod(program.stat().st_mode | stat.S_IXUSR)
    return f"{directory}:{os.environ['PATH']}"


def test_long_and_many_settings_fit_and_odd_names_do_not_stop_the_rest(project, tmp_path, server, name):
    run = json.loads(json.dumps(project.stack("why", "r1")))
    recipe = run["experiment"]["measure"]["recipe"]
    recipe |= {
        "system": "é" * 9000,
        "sampling": {"logit_bias": {str(n): -1 for n in range(250)}, "a=b?": "0.7", "a?b=": "0.8"},
    }
    run["end"]["result"]["total_p95_us"] = 2**63 - 1
    project.export(server.url, name, PATH=answers_as_stack(tmp_path, [run]))
    seen = server.runs(name)["r1"]
    assert sum(key.startswith("recipe.sampling.logit_bias.") for key in seen["params"]) == 250
    assert {value for key, value in seen["params"].items() if key.startswith("recipe.sampling.a_b_-")} == {"0.7", "0.8"}
    assert seen["params"]["recipe.system"].startswith("é" * 4000) and "9000" in seen["params"]["recipe.system"]
    assert seen["metrics"]["total_p95_us"] == [2.0**63]


@pytest.fixture
def export():
    spec = importlib.util.spec_from_file_location("export", SCRIPT)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def test_no_name_stands_for_two_settings(export):
    (made,) = export.flat({"train+dev": 1})
    names = ["train+dev", "train_dev", "train dev", made, "ok"]
    told = export.flat({"inputs": {name: n for n, name in enumerate(names)}, "x.y": 5, "x": {"y": 6}, "none": None})
    assert sorted(told.values()) == [0, 1, 2, 3, 4, 5, 6]
    assert (told["inputs.train_dev"], told["inputs.ok"], told["inputs.train dev"]) == (1, 4, 2)
    assert all(re.fullmatch(r"[\w./ -]+", name) for name in told)


def test_what_programs_said_is_left_out_wherever_stack_shows_it(project, export):
    """An engine that fails in an exam may print its questions, and Stack shows the owner what it printed."""
    for name in ("r1", "r3"):
        run = project.stack("why", name)
        run["note"]["said"] = run["end"]["reason"] = EXAM[0]
        run["end"]["result"] |= {
            "doubts": [EXAM[0]],
            "faults": {"first": EXAM[0], "count": 2},
            "record": {"x": EXAM[0]},
        }
        run["end"]["result"].setdefault("verdict", {})["fault"] = EXAM[0]
        fields = export.fields(run)
        assert EXAM[0] not in json.dumps(fields)
        assert (fields[2]["doubts"], fields[2]["faults.count"]) == (1, 2)


@pytest.mark.parametrize(
    ("env", "login"),
    [
        ({"MLFLOW_TRACKING_TOKEN": "t0k"}, "Bearer t0k"),
        (
            {"MLFLOW_TRACKING_USERNAME": "ana", "MLFLOW_TRACKING_PASSWORD": "pw"},
            "Basic " + base64.b64encode(b"ana:pw").decode(),
        ),
        ({}, None),
    ],
)
def test_it_logs_in_as_mlflows_own_client_does(project, env, login):
    front = Front(Small())
    project.export(front.url, "orders", **env)
    assert front.logins == {login}


def test_an_error_of_the_server_or_of_stack_is_told_plainly(project, tmp_path):
    class Full:
        def answer(self, *_):
            raise Refused("TEMPORARILY_UNAVAILABLE")

    program = project.start(Front(Full()).url, "orders")
    _, wrong = program.communicate(timeout=20)
    assert program.returncode == 1 and "no: TEMPORARILY_UNAVAILABLE" in wrong and "Traceback" not in wrong
    program = project.start("http://127.0.0.1:1", "orders", STACK_HOME=str(tmp_path / "gone"))
    _, wrong = program.communicate(timeout=20)
    assert program.returncode == 1 and wrong.startswith("stack") and "Traceback" not in wrong
