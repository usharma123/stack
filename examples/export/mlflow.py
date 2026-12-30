#!/usr/bin/env python3
"""Show the runs of a Stack project in MLflow: `./mlflow.py --server http://127.0.0.1:5001 --experiment orders`.

It reads what `stack` prints with `--json` and sends it to the REST API of an MLflow tracking server. Do it again to send what
is new. What programs printed, and every question and answer, stays in Stack, because it could tell what an exam asks.
"""

import argparse
import base64
import collections
import fcntl
import hashlib
import http.client
import json
import os
import re
import subprocess
import sys
import urllib.error
import urllib.parse
import urllib.request

STATUS = {"succeeded": "FINISHED", "failed": "FAILED", "stopped": "KILLED"}
LONGEST = 5000
ODD = re.compile(r"[^\w./ -]")


def stack(*words):
    told = json.loads(subprocess.run(["stack", *words, "--json"], stdout=subprocess.PIPE, check=False).stdout)
    return told["data"] if told["ok"] else sys.exit(f"stack {' '.join(words)}: {told['error']['message']}")


def call(url, body=None, method=None, fine=None):
    """The answer of MLflow, or `{}` to an error with the code `fine`."""
    data = json.dumps(body).encode() if isinstance(body, dict) else body
    request = urllib.request.Request(url, data, {"content-type": "application/json"}, method=method)
    user, password, token = (os.environ.get(f"MLFLOW_TRACKING_{name}") for name in ("USERNAME", "PASSWORD", "TOKEN"))
    if user or token:
        login = f"Basic {base64.b64encode(f'{user}:{password}'.encode()).decode()}" if user else f"Bearer {token}"
        request.add_unredirected_header("authorization", login)
    try:
        with urllib.request.urlopen(request, timeout=60) as reply:
            return json.load(reply)
    except urllib.error.HTTPError as e:
        said = e.read().decode(errors="replace")
        return {} if fine and f'"{fine}"' in said else sys.exit(f"MLflow refused {url}: {e}: {said[:1000]}")
    except (OSError, http.client.HTTPException, ValueError) as e:
        sys.exit(f"no answer of MLflow from {url}: {e}")


def leaves(value, path=()):
    """What nested objects hold, by the names that lead to it."""
    if not isinstance(value, dict):
        return {} if value is None else {path: value}
    return {key: one for name in value for key, one in leaves(value[name], (*path, name)).items()}


def flat(value):
    """What nested objects hold, by dotted path. A name that MLflow does not take, or that would stand for two values, gets a part of
    the hash of its path."""
    found = leaves(value)
    names = {path: ".".join(path) for path in found}
    while True:
        times = collections.Counter(names.values())
        wrong = [path for path, name in names.items() if times[name] > 1 or ODD.search(name)]
        if not wrong:
            return {names[path]: one for path, one in found.items()}
        for path in wrong:
            mark = hashlib.sha256(json.dumps(path).encode()).hexdigest()[:8]
            names[path] = f"{ODD.sub('_', names[path])}-{mark}"


def pairs(values):
    """`values` as MLflow takes tags and params. A text that is too long for it is cut, and says so."""
    texts = {key: value if isinstance(value, str) else json.dumps(value) for key, value in values.items()}
    cut = {
        key: f"{text[:4900]} … cut, it has {len(text)} characters" for key, text in texts.items() if len(text) > LONGEST
    }
    return [{"key": key, "value": text} for key, text in (texts | cut).items()]


def fields(run):
    """The tags, params and metrics of a run. Of its result only numbers and the texts named here are taken."""
    experiment, end = run["experiment"], run.get("end") or {}
    kind = next(kind for kind in ("job", "serve", "measure", "submit") if experiment.get(kind))
    asked, result = experiment[kind], end.get("result") or {}
    verdict, exam = result.get("verdict") or {}, (run.get("note") or {}).get("exam") or {}
    tags = {"body": run["body"], "kind": "audit" if asked.get("audit") else kind, "parent": experiment.get("parent")}
    tags |= {"line": asked.get("line"), "policy": exam.get("policy"), "trust": result.get("trust")}
    tags |= {"verdict": verdict.get("outcome"), "reason": verdict.get("reason"), "output": end.get("output")}
    params = {name: asked.get(name) for name in ("inputs", "starts", "max_seconds_in_all", "items", "scorer", "load")}
    params |= {"place": experiment["place"], "recipe": asked if kind == "serve" else asked.get("recipe")}
    numbers = {name: len(value) if name == "doubts" else value for name, value in result.items() if name != "record"}
    if end:
        numbers["usd_micro"] = sum(launch["usd_micro"] for launch in run["launches"].values())
    metrics = {name: float(value) for name, value in flat(numbers).items() if isinstance(value, int)}
    return flat({"stack": tags}), flat(params), metrics


def send(api, run, there, answers):
    """Complete what MLflow has of `run`, which is `there`. The status comes last, and says that nothing is missing."""
    id, place = there["info"]["run_id"], there["info"]["artifact_uri"]
    tags, params, metrics = fields(run)
    if answers:
        if not place.startswith("mlflow-artifacts:/"):
            sys.exit(f"this MLflow does not take files itself but keeps them at {place}, so it gets no questions")
        with open(answers, "rb") as file:
            path = urllib.parse.quote(place.removeprefix("mlflow-artifacts:/"))
            call(f"{api}-artifacts/artifacts/{path}/answers.jsonl", file.read(), "PUT")
        tags["stack.answers"] = "answers.jsonl"
    for one in there["data"].get("metrics", []):
        metrics.pop(one["key"], None)
    new = [{"key": key, "value": value, "timestamp": run["at"], "step": 0} for key, value in metrics.items()]
    params = pairs(params)
    for start in range(0, len(params), 100):
        more = {} if start else {"metrics": new, "tags": pairs(tags)}
        call(f"{api}/runs/log-batch", {"run_id": id, "params": params[start : start + 100], **more})
    if run["state"] in STATUS:
        call(f"{api}/runs/update", {"run_id": id, "status": STATUS[run["state"]], "end_time": run["ended_at"]})


def once(api, runs):
    """The one of these runs that counts. MLflow may make a run only after its export was killed and the next one has made it too.
    One that somebody deleted goes first, so that it stays deleted, then one that is complete. The others are deleted, with a tag
    that says why."""

    def rank(run):
        gone = run["info"]["lifecycle_stage"] == "deleted"
        ours = any(tag["key"] == "stack.twice" for tag in run["data"]["tags"])
        return ours, not gone, run["info"]["status"] == "RUNNING", run["info"]["run_id"]

    first, *more = sorted(runs, key=rank)
    more = [run["info"]["run_id"] for run in more if run["info"]["lifecycle_stage"] != "deleted"]
    for id in more:
        call(f"{api}/runs/log-batch", {"run_id": id, "tags": pairs({"stack.twice": first["info"]["run_id"]})})
        call(f"{api}/runs/delete", {"run_id": id})
    return first, len(more)


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    server = os.environ.get("MLFLOW_TRACKING_URI")
    parser.add_argument("--server", default=server, required=not server, help="or the variable MLFLOW_TRACKING_URI")
    parser.add_argument("--experiment", required=True, help="its name in MLflow. It is made if there is none")
    parser.add_argument("--with-questions", action="store_true", help="send questions and answers of measurements too")
    asked = parser.parse_args()
    server = asked.server.rstrip("/")
    api = f"{server}/api/2.0/mlflow"
    runs = stack("status")["runs"] or sys.exit("the project has no runs yet")
    first = stack("why", "r1")
    project = f"{first['body'][:16]}-{first['at']}"
    named = urllib.parse.urlencode({"experiment_name": asked.experiment})
    made = call(f"{api}/experiments/create", {"name": asked.experiment}, fine="RESOURCE_ALREADY_EXISTS")
    id = (made or call(f"{api}/experiments/get-by-name?{named}")["experiment"])["experiment_id"]
    search = {"experiment_ids": [id], "run_view_type": "ALL", "filter": f"tags.`stack.project` = '{project}'"}
    there, token = {}, ""
    while token is not None:
        page = call(f"{api}/runs/search", search | {"page_token": token})
        for run in page.get("runs", []):
            for tag in run["data"]["tags"]:
                if tag["key"] == "stack.run":
                    there.setdefault(tag["value"], []).append(run)
        token = page.get("next_page_token") or None
    sent = twice = 0
    for name in (f"r{n}" for n in range(1, int(runs[0]["run"][1:]) + 1)):
        old = None
        if name in there:
            old, more = once(api, there[name])
            twice += more
            has = {one["key"] for kind in ("metrics", "tags") for one in old["data"].get(kind, [])}
            asks = asked.with_questions and "items" in has and "stack.answers" not in has
            if old["info"]["lifecycle_stage"] == "deleted" or old["info"]["status"] != "RUNNING" and not asks:
                continue
        run = stack("why", name)
        tags = {"stack.project": project, "stack.run": name, "mlflow.user": run["by"]}
        tags["mlflow.note.content"] = run["experiment"]["hypothesis"]
        new = {"experiment_id": id, "run_name": name, "start_time": run["at"], "tags": pairs(tags)}
        answers = asked.with_questions and ((run.get("end") or {}).get("result") or {}).get("answers")
        send(api, run, old or call(f"{api}/runs/create", new)["run"], answers)
        sent += 1
    print(
        f"{sent} runs sent to {server}/#/experiments/{id}"
        + (f", and {twice} deleted that was there twice" * bool(twice))
    )


if __name__ == "__main__":
    with open(__file__) as turn:
        fcntl.flock(turn, fcntl.LOCK_EX)
        main()
