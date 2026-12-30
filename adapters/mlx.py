#!/usr/bin/env python3
"""The engine `mlx`: the server of mlx-lm, on the GPU of a Mac.

As an adapter it follows docs/DESIGN.md. Its launch carries the text of this file, so the machine it runs on
needs no copy. There `serve` finds the pinned mlx-lm, or installs it, and goes on as `engine`: the stock server
held to one model and one context length, which says at `/identity` what it really runs.
"""

import base64
import fnmatch
import http.client
import json
import os
import pathlib
import platform
import re
import signal
import subprocess
import sys
import time
import traceback
import urllib.request

MLX_LM, MLX = "0.32.2", "0.33.0"
ENVIRONMENT = ["--python", "3.12", "--exclude-newer", "2026-12-29T00:00:00Z", "--from", f"mlx-lm=={MLX_LM}"]
HOSTS = ["pypi.org", "files.pythonhosted.org", "github.com", "release-assets.githubusercontent.com"]
THIS_FILE = "import base64, os; exec(base64.b64decode(os.environ['STACK_ADAPTER']))"
OPTIONS = {"ctx": 4096, "parallel": 4, "prompt_cache": False}
SAMPLING = ["temperature", "top_p", "top_k", "min_p", "xtc_probability", "xtc_threshold", "logit_bias", "seed"]
SAMPLING += ["stop", "max_tokens", "max_completion_tokens", "repetition_penalty", "repetition_context_size"]
SAMPLING += ["presence_penalty", "presence_context_size", "frequency_penalty", "frequency_context_size"]
SAMPLING += ["chat_template_kwargs", "tools"]
TOKEN = r"0|[1-9][0-9]*"
"""How the number of a token is written. Engines take `01` and `+1` for 1 too, so one of two settings would be lost."""


def refuse(code, why, **more):
    print(json.dumps({"refuse": {"code": code, "why": why, **more}}))
    sys.exit()


def only(where, value, names):
    for name in sorted(value.keys() - names):
        refuse("unsupported", f"{where} has a field {name}, which this adapter does not know", field=name)


def checked(asked):
    """The recipe, once nothing in the question is unknown."""
    recipe, sampling = asked["recipe"], asked["recipe"].get("sampling", {})
    only("the question", asked, {"recipe", "place", "site", "files"})
    only("the recipe", recipe, {"weights", "lora", "system", "engine", "sampling"})
    only("the engine", recipe["engine"], {"adapter", "options"})
    only("the place", asked["place"], {"backend", "device", "gpus", "max_seconds"})
    if {"max_tokens", "max_completion_tokens"} <= sampling.keys():
        refuse("unsupported", "max_tokens and max_completion_tokens are one setting", field="max_tokens")
    return recipe


def need(files, names, needs, what):
    for name in names:
        if not fnmatch.filter([file["path"] for file in files], name):
            refuse("wrong_format", f"{what} has no {name}", needs=needs)


def plan(asked):
    recipe = checked(asked)
    sampling = recipe.get("sampling", {})
    options = OPTIONS | recipe["engine"].get("options", {})
    for name, value in options.items():
        if name not in OPTIONS:
            refuse("unknown_option", f"there is no option {name}", field=name)
        if type(value) is not type(OPTIONS[name]) or (name != "prompt_cache" and value < 1):
            refuse("unsupported", f"{name} is a value like {json.dumps(OPTIONS[name])}", field=name)
    for name in sorted(sampling.keys() - set(SAMPLING)):
        refuse("unsupported", f"mlx-lm would ignore {name}", field=name)
    bias = sampling.get("logit_bias", {})
    if type(bias) is not dict or not all(re.fullmatch(TOKEN, name) for name in bias):
        refuse("unsupported", "logit_bias names tokens by their numbers, such as 15", field="logit_bias")
    if "seed" in sampling and options["parallel"] > 1:
        refuse("unsupported", "mlx-lm answers requests with a seed one at a time: set parallel to 1", field="parallel")
    if asked["place"].get("gpus", 1) == 0:
        refuse("unsupported", "mlx always uses the GPU, and the place has none", field="gpus")
    mounts = {"weights": recipe["weights"]}
    paths = [file["path"] for file in asked["files"][recipe["weights"]]]
    if fnmatch.filter(paths, "*.gguf") and fnmatch.filter(paths, "*.safetensors"):
        refuse("wrong_format", "weights as GGUF and as safetensors can be two models: keep one", needs="safetensors")
    need(asked["files"][recipe["weights"]], ["config.json", "model*.safetensors"], "safetensors", "the model")
    ctx, parallel = str(options["ctx"]), str(options["parallel"])
    argv = ["python3", "-I", "-c", THIS_FILE, "serve", "--model", "{mount:weights}", "--max-tokens", ctx]
    argv += ["--decode-concurrency", parallel, "--prompt-concurrency", parallel]
    argv += ["--prompt-cache-size", "10" if options["prompt_cache"] else "0"]
    argv += ["--host", "{host}", "--port", "{port:http}", "--log-level", "WARNING"]
    if recipe.get("lora"):
        mounts["lora"] = recipe["lora"]
        need(asked["files"][recipe["lora"]], ["adapter_config.json", "adapters.safetensors"], "mlx_lora", "the adapter")
        argv += ["--adapter-path", "{mount:lora}"]
    text = base64.b64encode(pathlib.Path(__file__).read_bytes()).decode()
    env = {"STACK_ADAPTER": text, "HF_HUB_OFFLINE": "1"}
    role = {"name": "engine", "argv": argv, "env": env, "ports": ["http"], "mounts": mounts}
    expect = {f"engine.options.{name}": value for name, value in options.items()}
    return {
        "launch": {"network": HOSTS, "grace_s": 5, "roles": [role]},
        "request": {"model": "default_model", "stream_options": {"include_usage": True}},
        "expect": expect | {"engine.build": f"mlx-lm {MLX_LM}, mlx {MLX}"},
    }


def whole(stream, most):
    """What the engine counted, if this is one whole answer of `most` tokens as docs/DESIGN.md has it. Stack counts no other."""
    finish, usage = None, {}
    *lines, end = stream.strip().split("\n")
    for event in (json.loads(line[5:]) for line in lines if line.startswith("data:")):
        choice, *more = event.get("choices") or [{}]
        late = finish and (choice.get("finish_reason") or (choice.get("delta") or {}).get("content"))
        if more or late or choice.get("index") or event.get("error") is not None:
            return None
        finish, usage = finish or choice.get("finish_reason"), event.get("usage") or usage
    done = stream.endswith("\n") and end.strip() == "data: [DONE]" and finish in ("stop", "length", "tool_calls")
    count = usage.get("completion_tokens")
    return usage if done and type(count) is int and (most if finish == "length" else 1) <= count <= most else None


def probe(asked):
    ask = {"messages": [{"role": "user", "content": "say ready"}], "stream": True, "max_tokens": 4, **asked["request"]}
    headers = {"content-type": "application/json"}
    request = urllib.request.Request(asked["url"] + "/v1/chat/completions", json.dumps(ask).encode(), headers)
    try:
        return whole(urllib.request.urlopen(request, timeout=5).read().decode(), ask["max_tokens"]) is not None
    except (OSError, http.client.HTTPException, ValueError):
        return False


def identity(asked):
    return json.load(urllib.request.urlopen(asked["url"] + "/identity", timeout=5))


def serve(argv):
    """Go on in an environment that holds mlx-lm. The network is asked only while it is not installed."""
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))
    if (platform.system(), platform.machine()) != ("Darwin", "arm64"):
        sys.exit("mlx needs a Mac with Apple silicon")
    for offline in (["--offline"], []):
        ask = ["uvx", *offline, *ENVIRONMENT, "python", "-I", "-c", "import sys; print(sys.executable)"]
        found = subprocess.run(ask, stdout=-1, stderr=subprocess.DEVNULL if offline else None, text=True, check=False)
        if found.returncode == 0:
            python = found.stdout.strip()
            os.execv(python, [python, "-I", "-c", THIS_FILE, "engine", *argv])
    sys.exit(f"uvx could not install mlx-lm {MLX_LM}")


def engine(argv):
    import mlx.core as mx
    import mlx_lm
    from mlx.utils import tree_flatten
    from mlx_lm import server, utils

    batch = {"size": 1}

    class Batch(server.BatchGenerator):
        def __init__(self, *args, **options):
            super().__init__(*args, **options)
            batch["size"] = self.completion_batch_size

    class Answers(server.ResponseGenerator):
        def _run_generate(self):
            """Without this thread nothing answers, so the program ends with it."""
            try:
                self._generate()
            finally:
                traceback.print_exc()
                os._exit(1)

        def ctx(self):
            trained = getattr(self.model_provider.model.args, "max_position_embeddings", None)
            return min(self.cli_args.max_tokens, trained or self.cli_args.max_tokens)

        def _tokenize(self, tokenizer, request, args):
            """The stock server knows no limit. Here prompt and answer end where the context does."""
            made = super()._tokenize(tokenizer, request, args)
            room = self.ctx() - len(made[0])
            if room < 1:
                raise ValueError(f"the prompt has {len(made[0])} tokens and the context {self.ctx()}")
            args.max_tokens = min(args.max_tokens, room)
            return made

    class Handler(server.APIHandler):
        def reply(self, status, value):
            self._set_completion_headers(status)
            self.end_headers()
            self.wfile.write(json.dumps(value).encode())

        def handle_completion(self, request, stop_words):
            """The stock server would load whatever model or adapter a request names."""
            asked = (self.requested_model, self.adapter, self.requested_draft_model)
            if asked != ("default_model", None, "default_model"):
                return self.reply(400, {"error": "this server keeps to one model, and its name is default_model"})
            super().handle_completion(request, stop_words)

        def do_GET(self):
            if self.path != "/identity":
                return super().do_GET()
            answers, model = self.response_generator, self.response_generator.model_provider.model
            layers = [
                layer for _, layer in tree_flatten(model.leaf_modules(), is_leaf=lambda m: hasattr(m, "parameters"))
            ]
            named = tree_flatten(model.parameters())
            lora = [array for name, array in named if name.split(".")[-1] in ("lora_a", "lora_b")]
            arrays = [array for name, array in named if name.split(".")[-1] not in ("lora_a", "lora_b")]
            kinds = {f"q{layer.bits}" for layer in layers if hasattr(layer, "bits")}
            kinds |= {str(array.dtype).split(".")[-1] for array in arrays if mx.issubdtype(array.dtype, mx.floating)}
            record = {
                "engine.build": f"mlx-lm {mlx_lm.__version__}, mlx {mx.__version__}",
                "engine.options.ctx": answers.ctx(),
                "engine.options.parallel": batch["size"],
                "engine.options.prompt_cache": answers.prompt_cache.max_size > 0,
                "subject.weights.bytes": sum(array.nbytes for array in arrays),
                "subject.weights.parameters": utils.get_total_parameters(model),
                "subject.weights.type": "+".join(sorted(kinds)),
            }
            if lora:
                record["subject.lora.bytes"] = sum(array.nbytes for array in lora)
            self.reply(200, {"record": record, "mutable": False})

    class Listener(server.ThreadingHTTPServer):
        """The stock queue of 5 drops connections when more requests than that arrive at once."""

        request_queue_size = 128

    def run(host, port, provider):
        answers = Answers(provider, server.LRUPromptCache(provider.cli_args.prompt_cache_size))
        while provider.tokenizer is None:
            time.sleep(0.01)
        if lora := provider.cli_args.adapter_path:
            names = {name for name, _ in tree_flatten(provider.model.parameters())}
            made_up = {name for name in names if name.split(".")[-1] in ("lora_a", "lora_b", "m")}
            if made_up := made_up - mx.load(f"{lora}/adapters.safetensors").keys():
                print(f"the adapter does not hold {min(made_up)}, for which mlx-lm takes random numbers")
                sys.stdout.flush()
                os._exit(1)
        server._run_http_server(host, port, answers, server_class=Listener, handler_class=Handler)

    server.BatchGenerator, server.run = Batch, run
    sys.argv[1:] = argv
    server.main()


if __name__ == "__main__":
    if sys.argv[1:]:
        {"serve": serve, "engine": engine}[sys.argv[1]](sys.argv[2:])
    asked = json.load(sys.stdin)
    ops = {"plan": plan, "probe": probe, "identity": identity}
    if asked["op"] not in ops:
        refuse("unsupported", f"there is no {asked['op']}")
    only("the question", asked, {"v", "op", "in"})
    print(json.dumps({"ok": ops[asked["op"]](asked["in"])}))
