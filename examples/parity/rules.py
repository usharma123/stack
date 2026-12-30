#!/usr/bin/env python3
"""An engine without a model. Its weights are one text file with a rule on each line: a pattern, " => " and
an answer. The first pattern that is found in the question decides."""

import json
import os
import re
import sys
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

BUILD = "rules 1"


def refuse(code, why, **more):
    print(json.dumps({"refuse": {"code": code, "why": why, **more}}))
    sys.exit()


def plan(asked):
    recipe = asked["recipe"]
    for name in ("lora", "system", "sampling"):
        if recipe.get(name):
            refuse("unsupported", f"this engine would ignore {name}", field=name)
    for name in recipe["engine"].get("options", {}):
        refuse("unknown_option", f"there is no option {name}", field=name)
    files = asked["files"][recipe["weights"]]
    if len(files) != 1:
        refuse("wrong_format", "the weights must be one file", needs="a text file with rules")
    argv = [sys.executable, os.path.abspath(__file__), "serve", "{port:http}", "{mount:weights}/" + files[0]["path"]]
    role = {"name": "engine", "argv": argv, "ports": ["http"], "mounts": {"weights": recipe["weights"]}}
    return {"launch": {"grace_s": 1, "roles": [role]}, "expect": {"engine.build": BUILD}}


def get(url, body=None):
    return urllib.request.urlopen(url, body and json.dumps(body).encode(), timeout=5).read()


def probe(asked):
    body = {"messages": [{"role": "user", "content": "say ready"}], "stream": True, **asked["request"]}
    try:
        return b"[DONE]" in get(asked["url"] + "/v1/chat/completions", body)
    except OSError:
        return False


def identity(asked):
    return json.loads(get(asked["url"] + "/identity"))


def serve(port, path):
    with open(path) as file:
        rules = [line.rstrip("\n").split(" => ") for line in file]

    class Engine(BaseHTTPRequestHandler):
        def do_GET(self):
            self.send_response(200)
            self.end_headers()
            record = {"engine.build": BUILD, "subject.weights.rules": len(rules)}
            self.wfile.write(json.dumps({"record": record, "mutable": False}).encode())

        def do_POST(self):
            asked = json.loads(self.rfile.read(int(self.headers["content-length"])))
            question = asked["messages"][-1]["content"]
            answer = next((answer for pattern, answer in rules if re.search(pattern, question)), "I do not know.")
            self.send_response(200)
            self.end_headers()
            for event in (
                {"choices": [{"delta": {"content": answer}, "finish_reason": None}]},
                {"choices": [{"delta": {}, "finish_reason": "stop"}]},
                {"choices": [], "usage": {"completion_tokens": len(answer.split())}},
            ):
                self.wfile.write(f"data: {json.dumps(event)}\n\n".encode())
            self.wfile.write(b"data: [DONE]\n\n")

    ThreadingHTTPServer(("127.0.0.1", int(port)), Engine).serve_forever()


if sys.argv[1:2] == ["serve"]:
    serve(*sys.argv[2:])
asked = json.load(sys.stdin)
ops = {"plan": plan, "probe": probe, "identity": identity}
print(json.dumps({"ok": ops[asked["op"]](asked["in"])}))
