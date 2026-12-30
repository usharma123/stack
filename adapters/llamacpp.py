#!/usr/bin/env python3
"""The engine `llamacpp`: llama-server from a release build of llama.cpp.

As an adapter it follows docs/DESIGN.md. Its launch carries the text of this file, so the machine it runs on
needs no copy. There `serve` fetches the build at first use and becomes llama-server, which writes its log to
the directory it serves files from: `identity` reads there what the server says nowhere else.
"""

import base64
import hashlib
import http.client
import io
import json
import os
import pathlib
import platform
import re
import signal
import sys
import tarfile
import tempfile
import urllib.request

BUILD, COMMIT = "b13810", "2bbde6cd1"
RELEASE = f"https://github.com/ggml-org/llama.cpp/releases/download/{BUILD}/llama-{BUILD}-bin-"
SYSTEMS = {
    "Darwin arm64": ("macos-arm64", "cd053a6d0989273f9527c96f09f9de423dabf3940d7a9f6f1572f6f0f812c192"),
    "Linux x86_64": ("ubuntu-x64", "b706b790b13ab9320bcfe9e1c6ea9c7d0bd67b9f29d6859cb7fa708b3fa6438d"),
}
HOSTS = ["github.com", "release-assets.githubusercontent.com"]
THIS_FILE = "import base64, os; exec(base64.b64decode(os.environ['STACK_ADAPTER']))"
LOG = "llama-server.log"
KV_TYPES = ["f16", "q8_0", "q4_0"]
OPTIONS = {"ctx": 4096, "parallel": 4, "prompt_cache": False}
OPTIONS |= {"gpu_layers": "all", "flash_attention": True, "kv_type": "f16"}
SAMPLING = ["temperature", "top_p", "top_k", "min_p", "typical_p", "top_n_sigma", "xtc_probability"]
SAMPLING += ["xtc_threshold", "logit_bias", "seed", "stop", "max_tokens", "max_completion_tokens"]
SAMPLING += ["repetition_penalty", "repeat_penalty", "repeat_last_n", "presence_penalty", "frequency_penalty"]
SAMPLING += ["dry_multiplier", "dry_base", "dry_allowed_length", "dry_penalty_last_n", "mirostat", "mirostat_tau"]
SAMPLING += ["mirostat_eta", "grammar", "json_schema", "response_format", "chat_template_kwargs", "reasoning_format"]
SAMPLING += ["tools", "tool_choice", "parallel_tool_calls"]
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
    for one, other in [("max_tokens", "max_completion_tokens"), ("repeat_penalty", "repetition_penalty")]:
        if {one, other} <= sampling.keys():
            refuse("unsupported", f"{one} and {other} are one setting", field=one)
    return recipe


def model(files):
    """The one GGUF file, or the first of a whole split set."""
    found = sorted(file["path"] for file in files if file["path"].endswith(".gguf"))
    if found and any(file["path"].endswith(".safetensors") for file in files):
        refuse("wrong_format", "weights as GGUF and as safetensors can be two models: keep one", needs="gguf")
    split = re.fullmatch(r"(.+)-\d{5}-of-(\d{5})\.gguf", found[0]) if found else None
    parts = [f"{split[1]}-{n:05}-of-{split[2]}.gguf" for n in range(1, int(split[2]) + 1)] if split else found[:1]
    if not found or found != parts:
        refuse("wrong_format", f"the model must be one GGUF file or one whole split set, not {found}", needs="gguf")
    return found[0]


def plan(asked):
    recipe = checked(asked)
    sampling = recipe.get("sampling", {})
    options = OPTIONS | recipe["engine"].get("options", {})
    ctx, parallel, layers = options["ctx"], options["parallel"], options["gpu_layers"]
    count = {name: type(value) is int and value > 0 for name, value in options.items()}
    seed, bias = sampling.get("seed", 0), sampling.get("logit_bias", {})
    wrong = [
        ("ctx", not count["ctx"] or ctx % 256, "is a multiple of 256, to which llama.cpp would round it"),
        ("parallel", not count["parallel"], "is a number above 0"),
        ("prompt_cache", type(options["prompt_cache"]) is not bool, "is true or false"),
        ("gpu_layers", layers != "all" and not count["gpu_layers"] and layers != 0, "is all or a number"),
        ("flash_attention", type(options["flash_attention"]) is not bool, "is true or false"),
        ("kv_type", options["kv_type"] not in KV_TYPES, f"is one of {', '.join(KV_TYPES)}"),
        ("kv_type", options["kv_type"] != "f16" and not options["flash_attention"], "needs flash_attention"),
        ("seed", type(seed) is not int or not 0 <= seed < 2**32 - 1, "is a number from 0 to 4294967294"),
        (
            "logit_bias",
            type(bias) is not dict or not all(re.fullmatch(TOKEN, name) for name in bias),
            "names tokens by their numbers, such as 15",
        ),
        ("gpu_layers", layers != 0 and asked["place"].get("gpus", 1) == 0, "is 0 where the place has no GPU"),
    ]
    for name in sorted(options.keys() - OPTIONS.keys()):
        refuse("unknown_option", f"there is no option {name}", field=name)
    for name, applies, rule in wrong:
        if applies:
            refuse("unsupported", f"{name} {rule}", field=name)
    for name in sorted(sampling.keys() - set(SAMPLING)):
        refuse("unsupported", f"llama-server would ignore {name}", field=name)
    if recipe.get("lora"):
        refuse("unsupported", "a request can rescale an adapter in llama-server: merge it into the model", field="lora")
    weights = "{mount:weights}/" + model(asked["files"][recipe["weights"]])
    argv = ["python3", "-I", "-c", THIS_FILE, "serve", "--model", weights, "--ctx-size", str(ctx * parallel)]
    argv += ["--parallel", str(parallel), "--gpu-layers", str(layers), "--fit", "off", "--offline"]
    argv += ["--flash-attn", "on" if options["flash_attention"] else "off"]
    argv += ["--cache-type-k", options["kv_type"], "--cache-type-v", options["kv_type"]]
    argv += [] if options["prompt_cache"] else ["--no-cache-prompt", "--cache-ram", "0"]
    argv += ["--temp", "0", "--top-k", "0", "--top-p", "1", "--min-p", "0", "--repeat-penalty", "1"]
    argv += ["--host", "{host}", "--port", "{port:http}", "--path", "{out}"]
    argv += ["--log-file", "{out}/" + LOG, "--log-verbosity", "4"]
    env = {"STACK_ADAPTER": base64.b64encode(pathlib.Path(__file__).read_bytes()).decode(), "XDG_CONFIG_HOME": "{out}"}
    mounts = {"weights": recipe["weights"]}
    role = {"name": "engine", "argv": argv, "env": env, "ports": ["http"], "mounts": mounts}
    expect = {f"engine.options.{name}": value for name, value in options.items()}
    return {
        "launch": {"network": HOSTS, "grace_s": 5, "roles": [role]},
        "request": {
            "model": "default_model",
            "stream_options": {"include_usage": True},
            "cache_prompt": options["prompt_cache"],
        },
        "expect": expect | {"engine.build": f"llama.cpp {BUILD}-{COMMIT}"},
    }


def get(url, body=None):
    data = None if body is None else json.dumps(body).encode()
    request = urllib.request.Request(url, data, {"content-type": "application/json"})
    return urllib.request.urlopen(request, timeout=5).read(1 << 20).decode(errors="replace")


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


def say_ready(asked):
    """What the engine counted while it answered a short question, or None if the answer did not come whole."""
    ask = {"messages": [{"role": "user", "content": "say ready"}], "stream": True, "max_tokens": 4, **asked["request"]}
    return whole(get(asked["url"] + "/v1/chat/completions", ask), ask["max_tokens"])


def probe(asked):
    try:
        return say_ready(asked) is not None
    except (OSError, http.client.HTTPException, ValueError):
        return False


def identity(asked):
    props, adapters = (json.loads(get(asked["url"] + path)) for path in ("/props", "/lora-adapters"))
    (loaded,) = json.loads(get(asked["url"] + "/v1/models"))["data"]
    log = get(f"{asked['url']}/{LOG}")
    on_gpu, layers = re.search(r"offloaded (\d+)/(\d+) layers", log).groups() if "using device" in log else (0, 1)
    again = [say_ready(asked)["prompt_tokens_details"]["cached_tokens"] for _ in range(2)]
    record = {
        "engine.build": f"llama.cpp {props['build_info']}",
        "engine.options.ctx": props["default_generation_settings"]["n_ctx"],
        "engine.options.parallel": props["total_slots"],
        "engine.options.prompt_cache": again[1] > 0,
        "engine.options.gpu_layers": "all" if on_gpu == layers else int(on_gpu),
        "engine.options.flash_attention": re.search(r"flash_attn += (\w+)", log)[1] == "enabled",
        "engine.options.kv_type": "+".join(sorted(set(re.findall(r"\b[KV] \((\w+)\): ", log)))),
        "subject.weights.bytes": loaded["meta"]["size"],
        "subject.weights.parameters": loaded["meta"]["n_params"],
        "subject.weights.type": loaded["meta"]["ftype"],
    }
    return {"record": record, "mutable": props["endpoint_props"] or adapters != []}


def fetch():
    """The directory of the build, fetched if it is not there. It appears whole, whoever is first."""
    system = f"{platform.system()} {platform.machine()}"
    if system not in SYSTEMS:
        sys.exit(f"no build of llama.cpp is pinned for {system}")
    name, digest = SYSTEMS[system]
    home = pathlib.Path.home() / ".cache" / "stack" / f"llama.cpp-{BUILD}-{name}"
    if home.exists():
        return home
    home.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=home.parent) as scratch:
        archive = urllib.request.urlopen(f"{RELEASE}{name}.tar.gz", timeout=60).read()
        if hashlib.sha256(archive).hexdigest() != digest:
            sys.exit(f"{RELEASE}{name}.tar.gz is not the file that was pinned")
        with tarfile.open(fileobj=io.BytesIO(archive)) as files:
            files.extractall(scratch, filter="data")
        try:
            os.rename(f"{scratch}/llama-{BUILD}", home)
        except OSError:
            if not home.exists():
                raise
    return home


def serve(argv):
    """Become llama-server, untouched by settings of the machine it runs on."""
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))
    if platform.system() != "Darwin" and argv[argv.index("--gpu-layers") + 1] != "0":
        sys.exit("this build of llama.cpp uses a GPU on a Mac only: set gpu_layers to 0")
    program = str(fetch() / "llama-server")
    env = {name: value for name, value in os.environ.items() if not name.startswith(("LLAMA_", "GGML_"))}
    os.execve(program, [program, *argv], env)


if __name__ == "__main__":
    if sys.argv[1:]:
        serve(sys.argv[2:])
    asked = json.load(sys.stdin)
    ops = {"plan": plan, "probe": probe, "identity": identity}
    if asked["op"] not in ops:
        refuse("unsupported", f"there is no {asked['op']}")
    only("the question", asked, {"v", "op", "in"})
    print(json.dumps({"ok": ops[asked["op"]](asked["in"])}))
