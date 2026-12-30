#!/usr/bin/env python3
"""An engine that needs no GPU, and that misbehaves as its option `fault` says.

Its weights are a file with one number: how many of 1000 questions it gets right. It answers a
question by repeating the text after the last space, so an item's reference is its last word.
As an adapter it follows docs/DESIGN.md. `engine.py serve` is the engine itself.
"""

import argparse
import hashlib
import http.client
import json
import os
import pathlib
import signal
import socketserver
import sys
import time
from http.server import BaseHTTPRequestHandler, HTTPServer, ThreadingHTTPServer

FAULTS = {
    "none": "answers as it should",
    "never_ready": "starts and never becomes ready",
    "exits": "ends at once with exit code 3",
    "other_option": "runs with another ctx than it was asked to",
    "other_plan": "plans another ctx than it was asked to",
    "ignores_lora": "plans without the LoRA it was given",
    "no_build": "does not say what it is",
    "decimal": "says something that no record can hold",
    "copies_mark": "hands on the mark of the driver that it was planned by",
    "mutable": "lets a request change its weights",
    "swaps": "changes its weights after 20 answers",
    "dies": "ends itself after 20 answers",
    "tires": "ends itself a moment after it was asked for the second time what it is",
    "wakes": "takes a second longer for its first question that has a system prompt, and for those that come meanwhile",
    "hangs": "stops answering after 20 answers",
    "cuts": "ends every tenth answer in the middle",
    "no_usage": "never says how many tokens it wrote",
    "refuses": "answers every tenth request with an error 500",
    "garbage": "sends every tenth answer as something that is no event stream",
    "late": "takes longer for every tenth answer than any deadline allows",
    "blinks": "fails every other time that it is asked what it is",
    "forks": "answers each request by a program in a session of its own",
    "warms": "says for a little more than a second that it is not ready",
    "ponders": "runs with another ctx than it was asked to, and its adapter takes longer than a second to say so",
    "dawdles": "has an adapter that takes longer than a second to say what it is",
    "lingers": "goes on when it is asked to end",
    "leaves_child": "leaves a program behind in a session of its own",
}
OPTIONS = {"ctx": 4096, "fault": "none", "token_us": 200}


def refuse(code, why, **more):
    print(json.dumps({"refuse": {"code": code, "why": why, **more}}))
    sys.exit()


def plan(asked):
    if own := {"hub", "idle"} & asked.get("site", {}).keys():
        refuse("unsupported", "that is between Stack and the backend, and not for an engine", field=f"site.{min(own)}")
    options = OPTIONS | asked["recipe"]["engine"].get("options", {})
    for name in options.keys() - OPTIONS.keys():
        refuse("unknown_option", f"there is no option {name}", field=name)
    if options["fault"] not in FAULTS:
        refuse("unsupported", f"fault is one of {', '.join(FAULTS)}", field="fault")
    if asked["recipe"].get("lora") and options["fault"] != "ignores_lora":
        refuse("unsupported", "it takes no LoRA", field="lora")
    if options["fault"] == "other_plan":
        options["ctx"] //= 2
    argv = [sys.executable, "-S", "-E", os.path.abspath(__file__), "serve"]
    argv += ["--weights", "{mount:weights}", "--port", "{port:http}"]
    argv += [f"--{name}={value}" for name, value in options.items()]
    role = {"name": "engine", "argv": argv, "ports": ["http"], "mounts": {"weights": asked["recipe"]["weights"]}}
    if options["fault"] == "copies_mark":
        role["env"] = {"STACK_DRIVER": os.environ.get("STACK_DRIVER", "")}
    expect = {f"engine.options.{name}": value for name, value in options.items()}
    return {"launch": {"grace_s": 1, "roles": [role]}, "request": {"model": "fake"}, "expect": expect}


def get(url, path, body=None):
    """What the engine at `url` answers. Not by `urllib`, which reads the certificates of the machine first."""
    engine = http.client.HTTPConnection(url.removeprefix("http://"), timeout=5)
    data = None if body is None else json.dumps(body)
    engine.request("GET" if body is None else "POST", path, data, {"content-type": "application/json"})
    answer = engine.getresponse()
    if answer.status != 200:
        raise OSError(f"{path} answers {answer.status}")
    return answer.read()


def probe(asked):
    ask = {"messages": [{"role": "user", "content": "say ready"}], "stream": True, **asked["request"]}
    try:
        lines = get(asked["url"], "/v1/chat/completions", ask).decode().split("\n\n")
    except OSError:
        return False
    events = [json.loads(line[6:]) for line in lines if line.startswith("data: {")]
    return "ready" == "".join(c["delta"].get("content", "") for event in events for c in event["choices"])


def identity(asked):
    told = json.loads(get(asked["url"], "/identity"))
    if told["record"]["engine.options.fault"] in ("ponders", "dawdles"):
        time.sleep(1.5)
    return told


class Engine(BaseHTTPRequestHandler):
    answered = identified = awake = 0

    def log_message(self, *args):
        pass

    def do_GET(self):
        o = self.server.options
        Engine.identified += 1
        if o.fault == "blinks" and Engine.identified % 2:
            return self.reply(503, b"{}")
        swapped = o.fault == "swaps" and Engine.answered > 20
        record = {
            "engine.build": "fake 1",
            "engine.options.ctx": o.ctx // 2 if o.fault in ("other_option", "ponders") else o.ctx,
            "engine.options.token_us": o.token_us,
            "engine.options.fault": o.fault,
            "subject.weights.file": "another file" if swapped else o.weights,
        }
        if o.fault == "no_build":
            record["engine.build"] = None
        if o.fault == "decimal":
            record["engine.version"] = 1.5
        self.reply(200, json.dumps({"record": record, "mutable": o.fault == "mutable"}).encode())
        if o.fault == "tires" and Engine.identified == 2:
            time.sleep(0.2)
            os._exit(3)

    def reply(self, status, body):
        self.send_response(status)
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def event(self, value):
        self.wfile.write(b"data: " + (value if isinstance(value, bytes) else json.dumps(value).encode()) + b"\n\n")
        self.wfile.flush()

    def do_POST(self):
        o = self.server.options
        ask = json.loads(self.rfile.read(int(self.headers["content-length"])))
        question = ask["messages"][-1]["content"]
        Engine.answered += question != "say ready"
        tenth = Engine.answered % 10 == 9
        after = Engine.answered > 20
        if o.fault == "never_ready" or (o.fault == "warms" and time.monotonic() < self.server.warm):
            return self.reply(503, b"{}")
        if isinstance(ask.get("temperature", 0), str):
            return self.reply(400, b"{}")
        if o.fault == "refuses" and tenth:
            return self.reply(500, b"{}")
        if o.fault == "garbage" and tenth:
            return self.reply(200, b"<html>")
        if o.fault == "dies" and after:
            os._exit(9)
        if (o.fault == "hangs" and after) or (o.fault == "late" and tenth):
            time.sleep(3600)
        if o.fault == "wakes" and ask["messages"][0]["role"] == "system":
            Engine.awake = Engine.awake or time.monotonic() + 1
            time.sleep(max(0, Engine.awake - time.monotonic()))
        roll = int(hashlib.sha256(question.encode()).hexdigest(), 16) % 1000
        word = question.split(" ")[-1]
        answer = word if roll < o.skill or question == "say ready" else "wrong"
        self.send_response(200)
        self.send_header("content-type", "text/event-stream")
        self.end_headers()
        pace = 0 if question == "say ready" else o.token_us / 1e6
        for n, letter in enumerate(answer):
            time.sleep(pace)
            if o.fault == "cuts" and tenth and n == 1:
                return
            self.event({"choices": [{"index": 0, "delta": {"content": letter}, "finish_reason": None}]})
        self.event({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]})
        if o.fault != "no_usage":
            usage = {
                "prompt_tokens": 4,
                "prompt_tokens_details": {"cached_tokens": 1},
                "completion_tokens": len(answer),
            }
            self.event({"choices": [], "usage": usage})
        self.event(b"[DONE]")


class Server(ThreadingHTTPServer):
    request_queue_size = 128


class Forks(socketserver.ForkingMixIn, HTTPServer):
    def finish_request(self, request, client_address):
        os.setsid()
        super().finish_request(request, client_address)


def serve(argv):
    parser = argparse.ArgumentParser()
    for name, kind in [("weights", str), ("port", int), ("ctx", int), ("fault", str), ("token_us", int)]:
        parser.add_argument(f"--{name}", type=kind, required=True)
    options = parser.parse_args(argv)
    weights = pathlib.Path(options.weights)
    options.skill = int((weights if weights.is_file() else next(weights.iterdir())).read_text())
    if options.fault == "exits":
        sys.exit(3)
    if options.fault == "lingers":
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
    if options.fault == "leaves_child" and os.fork() == 0:
        os.setsid()
        time.sleep(3600)
    server = (Forks if options.fault == "forks" else Server)(("127.0.0.1", options.port), Engine)
    server.options, server.warm = options, time.monotonic() + 1.1
    server.serve_forever()


def main():
    if sys.argv[1:2] == ["serve"]:
        serve(sys.argv[2:])
    asked = json.load(sys.stdin)
    ops = {"plan": plan, "probe": probe, "identity": identity}
    if asked["op"] not in ops:
        refuse("unsupported", f"there is no {asked['op']}")
    print(json.dumps({"ok": ops[asked["op"]](asked["in"])}))


if __name__ == "__main__":
    main()
