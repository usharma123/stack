#!/usr/bin/env python3
"""An engine that is an agent, which reaches a model only through here.

The weights of its recipe are the agent, a directory with `agent.py`. The model is no part of the recipe: it is in this
directory, as `model`, with the adapter of its engine as `engine.py`. So all versions of the agent have the same model.

The agent is started once for each question and reads one line, `{"messages": […]}`. For each line `{"ask": […]}` that it
prints, with chat messages, it reads `{"text": …, "finish": …}` from the model. Its last line is `{"answer": "…"}`. The
option `calls` says how often it may ask. The settings in `sampling` go into every call, and the agent cannot change them.
The tokens of an answer are those of all its calls.

The agent runs behind a wall: it reaches no network, no file of others and no other process, only its own two pipes. On a Mac
it can start no program of its own, since that could outlive it. Where no wall holds, the relay does not start.
"""

import json
import os
import pathlib
import subprocess
import sys
import tempfile
import threading
import urllib.error
import urllib.request
from http.client import HTTPException
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

HERE, SECONDS = pathlib.Path(__file__).resolve().parent, 60

MAC = """(version 1) (deny default) (allow process-exec*) (allow signal process-info* (target same-sandbox))
(allow file-read-metadata) (allow sysctl-read (sysctl-name-prefix "hw.") (sysctl-name-prefix "kern.os")
(sysctl-name "kern.version") (sysctl-name "kern.hostname")) (allow file-write* (subpath (param "WORK")) (literal "/dev/null"))
(allow file-read* (literal "/") (literal "/dev/null") (literal "/dev/random") (literal "/dev/urandom") (subpath "/usr")
(subpath "/System") (subpath "/Library") (subpath "/bin") (subpath "/opt/homebrew") (subpath (param "PYTHON"))
(subpath (param "VENV")) (subpath (param "AGENT")) (subpath (param "WORK")))"""
USER = "setpriv --reuid 65534 --regid 65534 --clear-groups --no-new-privs"
SPACE = "unshare --net --ipc --pid --fork --kill-child --mount-proc"
LINUX = [f"{USER} {SPACE} --user --map-root-user", f"{SPACE} {USER} --pdeathsig keep"]
"""As root. The first works in gVisor, which Modal has, and the second where the kernel gives a plain user no namespace."""

INSIDE = """import os, socket, sys
agent, port, *hidden = sys.argv[1:]
open(agent + "/agent.py").close()
for reach in [lambda: socket.create_connection(("127.0.0.1", port), 5), *(lambda p=p: os.open(p, 0) for p in hidden)]:
    try:
        sys.exit(f"from inside {reach()} was reached")
    except OSError:
        pass"""
"""Tries a wall from inside, where the agent can be read and nothing else reached."""


def refuse(code, why, field):
    print(json.dumps({"refuse": {"code": code, "why": why, "field": field}}))
    sys.exit()


def engine(op, asked):
    """What the adapter of the model's engine says. If it refuses, so does this one."""
    question = json.dumps({"v": 1, "op": op, "in": asked})
    argv = [sys.executable, "-I", str(HERE / "engine.py")]
    said = json.loads(subprocess.run(argv, input=question, stdout=subprocess.PIPE, text=True, check=True).stdout)
    if "refuse" in said:
        print(json.dumps(said))
        sys.exit()
    return said["ok"]


def plan(asked):
    recipe, here = asked["recipe"], asked["recipe"]["engine"]["adapter"]
    options = {"calls": 4} | recipe["engine"].get("options", {})
    calls = options.pop("calls")
    if type(calls) is not int or calls < 1:
        refuse("unsupported", "calls is a number above 0", "calls")
    if recipe.get("lora"):
        refuse("unsupported", "an agent takes no LoRA adapter", "lora")
    if "agent.py" not in [file["path"] for file in asked["files"][recipe["weights"]]]:
        refuse("wrong_format", "the weights must be an agent: a directory with agent.py", "weights")
    files = [path for path in sorted((HERE / "model").rglob("*")) if path.is_file()]
    files = [{"path": str(path.relative_to(HERE / "model")), "size": path.stat().st_size} for path in files]
    model = {"weights": here, "engine": {"adapter": "engine.py", "options": options}}
    model["sampling"] = recipe.get("sampling", {})
    plan = engine("plan", asked | {"recipe": model, "files": {here: files}})
    (role,) = plan["launch"]["roles"]

    def inside(text):
        for name in role["mounts"]:
            text = text.replace(f"{{mount:{name}}}", "{mount:relay}/model")
        return text.replace("{host}", "127.0.0.1").replace("{port:http}", "{port:model}")

    argv = ["python3", "-I", "{mount:relay}/relay.py", "serve", "{host}", "{port:http}", "{port:model}"]
    role["argv"] = [*argv, "{mount:agent}", str(calls), *map(inside, role["argv"])]
    role["env"] = {name: inside(text) for name, text in role.get("env", {}).items()}
    role["ports"] = ["http", "model"]
    role["mounts"] = {"relay": here, "agent": recipe["weights"]}
    plan["expect"]["engine.options.calls"] = calls
    return plan


def model(asked):
    return {"url": asked["url"] + "/model", "request": asked["request"]}


def identity(asked):
    said = engine("identity", model(asked))
    with urllib.request.urlopen(asked["url"] + "/calls", timeout=5) as answer:
        said["record"]["engine.options.calls"] = json.load(answer)
    return said


def whole(status, said, asked, used):
    """The text of an answer and why it ended. Its tokens are added to `used`, also if it turns out not to be whole."""
    tokens = (said.get("usage") or {}).get("completion_tokens")
    counted = type(tokens) is int and tokens >= 0
    used["completion_tokens"] += tokens if counted else 0
    if status != 200 or said.get("error") is not None:
        raise ValueError(f"the model answered with status {status} and the error {said.get('error')}")
    if not counted:
        raise ValueError("the model did not say how many tokens its answer has")
    (choice,) = said["choices"]
    text, finish = choice["message"].get("content"), choice["finish_reason"]
    if text is None and finish in ("stop", "tool_calls"):
        text = ""
    first = json.dumps(choice.get("index")) in ("null", "0")
    if not first or type(text) is not str or finish not in ("stop", "length", "tool_calls"):
        raise ValueError("the answer of the model is not whole")
    limit = asked.get("max_completion_tokens") or asked.get("max_tokens") or 0
    if finish == "length" and tokens < float(limit):
        raise ValueError(f"the model was cut at {tokens} tokens, and may use {limit}")
    return text, finish


def start(way, work, *program, **more):
    """Start a Python program behind a wall, with `work` as a place of its own to write in."""
    if not os.geteuid():
        os.chown(work, 65534, 65534)
    argv = [*(part.replace("{work}", work) for part in way), sys.executable, *program]
    env = {"PATH": os.environ["PATH"], "PYTHONDONTWRITEBYTECODE": "1"}
    return subprocess.Popen(argv, cwd=work, env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True, **more)


def wall(agent, port):
    """What an agent is started with: the first way that holds. On Linux it ends with a shell that takes all others with it."""
    known = {"AGENT": agent, "PYTHON": os.path.realpath(sys.base_prefix), "VENV": sys.prefix, "WORK": "{work}"}
    mac = ["sandbox-exec", *(f"-D{name}={path}" for name, path in known.items()), "-p", MAC]
    linux, said = [[*way.split(), "sh", "-c", '"$@"; exit $?', "sh"] for way in LINUX], []
    for way in [mac] if sys.platform == "darwin" else linux:
        with tempfile.NamedTemporaryFile() as own, tempfile.TemporaryDirectory() as work:
            hidden = [own.name, f"{agent}/../../judge"]
            trial = start(way, work, "-c", INSIDE, agent, port, *hidden, stderr=subprocess.PIPE)
            said += trial.communicate()[1].splitlines()[-1:]
            if not trial.returncode:
                return way
    sys.exit(f"no wall around the agent holds here, and on Linux it needs root: {'; '.join(said)}")


def serve(host, port, model_port, agent, most, *argv):
    tempfile.tempdir = os.path.realpath(tempfile.gettempdir())
    url, most, agent = f"http://127.0.0.1:{model_port}", int(most), os.path.realpath(agent)

    def ask(path, body=None):
        """What the model says, also if it is an error."""
        asked = urllib.request.Request(url + path, body, {"content-type": "application/json"})
        try:
            return urllib.request.urlopen(asked, timeout=SECONDS)
        except urllib.error.HTTPError as error:
            return error

    def answer(asked, used):
        """What the agent answers. Its calls and their tokens are added to `used`, also if no answer comes."""
        settings = {name: value for name, value in asked.items() if name != "stream_options"} | {"stream": False}
        with tempfile.TemporaryDirectory() as work:
            program = start(way, work, f"{agent}/agent.py")
            limit = threading.Timer(SECONDS, program.kill)
            limit.start()
            try:
                print(json.dumps({"messages": asked["messages"]}), file=program.stdin, flush=True)
                for said in map(json.loads, program.stdout):
                    if "answer" in said:
                        return said["answer"]
                    if used["calls"] == most:
                        raise ValueError(f"the agent asked more than {most} times")
                    used["calls"] += 1
                    with ask("/v1/chat/completions", json.dumps(settings | {"messages": said["ask"]}).encode()) as told:
                        text, finish = whole(told.status, json.load(told), asked, used)
                    print(json.dumps({"text": text, "finish": finish}), file=program.stdin, flush=True)
                raise ValueError("the agent ended without an answer")
            finally:
                limit.cancel()
                program.kill()
                program.communicate()

    class Relay(BaseHTTPRequestHandler):
        def reply(self, body, status=200):
            self.send_response(status)
            self.end_headers()
            self.wfile.write(body)

        def pass_on(self, body=None):
            try:
                with ask(self.path.removeprefix("/model"), body) as said:
                    self.reply(said.read(), said.status)
            except OSError as error:
                self.reply(str(error).encode(), 502)

        def do_GET(self):
            self.reply(str(most).encode()) if self.path == "/calls" else self.pass_on()

        def do_POST(self):
            body = self.rfile.read(int(self.headers["content-length"]))
            if self.path.startswith("/model/"):
                return self.pass_on(body)
            used = {"calls": 0, "completion_tokens": 0}
            try:
                text = answer(json.loads(body), used)
                last = {"choices": [{"delta": {"content": text}, "finish_reason": "stop"}]}
            except (OSError, HTTPException, ValueError, KeyError, TypeError, AttributeError) as error:
                last = {"error": {"message": f"{type(error).__name__}: {error}"}}
            events = [json.dumps({"usage": used}), json.dumps(last), "[DONE]"]
            self.reply("".join(f"data: {event}\n\n" for event in events).encode())

    server = ThreadingHTTPServer((host, int(port)), Relay)
    way = wall(agent, port)
    running = subprocess.Popen(argv)
    threading.Thread(target=lambda: os._exit(running.wait() or 1), daemon=True).start()
    server.serve_forever()


if sys.argv[1:2] == ["serve"]:
    serve(*sys.argv[2:])
question = json.load(sys.stdin)
ops = {"plan": plan, "probe": lambda asked: engine("probe", model(asked)), "identity": identity}
print(json.dumps({"ok": ops[question["op"]](question["in"])}))
