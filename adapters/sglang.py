#!/usr/bin/env python3
"""The engine `sglang`: the server of SGLang, on the NVIDIA GPUs of one machine, from the image of its release.

As an adapter it follows docs/DESIGN.md. Its launch carries the text of this file. In the image `serve` looks at
what the model's `config.json` says of the weights and becomes the stock server, which tells at `/server_info`
what it runs. It has a process for each GPU, and ends all of them if it ends or one of them does. The routes that
change weights, settings or the cache ask for a key there, and nobody knows it.
"""

import base64
import fnmatch
import http.client
import json
import os
import pathlib
import re
import secrets
import sys
import urllib.request

VERSION = "1.0.1"
IMAGE = "lmsysorg/sglang@sha256:23692ebf12789ecc8e6378349fae61e87dbf23478900699e74b899ec4eb113cc"
THIS_FILE = "import base64, os; exec(base64.b64decode(os.environ['STACK_ADAPTER']))"
SETTINGS = {"HF_HUB_OFFLINE": "1", "TORCH_COMPILE_DISABLE": "1"}
SETTINGS |= {"SGLANG_ALLOW_OVERWRITE_LONGER_CONTEXT_LEN": "0", "SGLANG_IS_IN_CI": "0"}
"""With either of the last two, SGLang would take a context longer than the model was trained for."""
OPTIONS = {"ctx": 4096, "parallel": 4, "prompt_cache": False}
SAMPLING = ["temperature", "top_p", "top_k", "min_p", "logit_bias", "seed", "stop", "max_tokens"]
SAMPLING += ["max_completion_tokens", "repetition_penalty", "presence_penalty", "frequency_penalty"]
SAMPLING += ["response_format", "chat_template_kwargs", "tools"]
GREEDY_BELOW, MOST_TOP_K = 1e-6, 2**30
TOKEN = r"0|[1-9][0-9]*"
"""How the number of a token is written. Engines take `01` and `+1` for 1 too, so one of two settings would be lost."""
OWNED = {"conversation", "tools", "chat_template", "add_generation_prompt", "continue_final_message", "tokenize"}
OWNED |= {"sanitize_control_tokens", "padding", "truncation", "max_length", "return_tensors", "return_dict"}
OWNED |= {"return_assistant_tokens_mask", "tokenizer_kwargs"}
"""What `apply_chat_template` keeps for itself, except `documents`. SGLang sets, drops or rejects these."""
DTYPES = ["bfloat16", "float16", "float32"]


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


def number(sampling, name, default):
    """The text of a decimal stands for the number."""
    try:
        return float(sampling.get(name, default))
    except (TypeError, ValueError):
        refuse("unsupported", f"{name} is a number", field=name)


def check_sampling(sampling):
    """Refuse what SGLang would drop or replace without a word. What it rejects itself is left to it."""
    for name in sorted(sampling.keys() - set(SAMPLING)):
        refuse("unsupported", f"sglang ignores {name}, or this adapter does not know it", field=name)
    for name in ("chat_template_kwargs", "logit_bias"):
        if type(sampling.get(name, {})) is not dict:
            refuse("unsupported", f"{name} is an object", field=name)
    if kept := sorted(OWNED & sampling.get("chat_template_kwargs", {}).keys()):
        why = f"chat_template_kwargs has {', '.join(kept)}, which sglang does not take from there"
        refuse("unsupported", why, field="chat_template_kwargs")
    if not all(re.fullmatch(TOKEN, name) for name in sampling.get("logit_bias", {})):
        refuse("unsupported", "logit_bias names tokens by their numbers, such as 15", field="logit_bias")
    top_k, temperature = sampling.get("top_k", -1), number(sampling, "temperature", 1)
    if type(top_k) is not int or not (top_k == -1 or 1 <= top_k <= MOST_TOP_K):
        refuse("unsupported", f"top_k is -1, which is all, or a number from 1 to {MOST_TOP_K}", field="top_k")
    if 0 < temperature < GREEDY_BELOW:
        refuse("unsupported", f"sglang takes a temperature below {GREEDY_BELOW} for 0", field="temperature")
    for name, off in [("top_p", 1), ("top_k", -1), ("min_p", 0)]:
        if number(sampling, name, off) != off and temperature == 0:
            refuse("unsupported", f"sglang ignores {name} when the temperature is 0", field=name)


def check_files(files):
    paths = [file["path"] for file in files]
    if fnmatch.filter(paths, "*.gguf") and fnmatch.filter(paths, "*.safetensors"):
        refuse("wrong_format", "weights as GGUF and as safetensors can be two models: keep one", needs="safetensors")
    for name in ["config.json", "model*.safetensors"]:
        if not fnmatch.filter(paths, name):
            refuse("wrong_format", f"the model has no {name}", needs="safetensors")
    if "hf_quant_config.json" in paths:
        refuse("wrong_format", "the weights are quantized, which this adapter cannot run yet", needs="safetensors")


def plan(asked):
    recipe = checked(asked)
    options = OPTIONS | recipe["engine"].get("options", {})
    for name, value in options.items():
        if name not in OPTIONS:
            refuse("unknown_option", f"there is no option {name}", field=name)
        if type(value) is not type(OPTIONS[name]) or (name != "prompt_cache" and value < 1):
            refuse("unsupported", f"{name} is a value like {json.dumps(OPTIONS[name])}", field=name)
    check_sampling(recipe.get("sampling", {}))
    gpus = asked["place"].get("gpus", 1)
    if not 1 <= gpus <= 8:
        refuse("unsupported", "gpus is a number from 1 to 8 for sglang", field="gpus")
    if recipe.get("lora"):
        refuse("unsupported", "a request can leave out an adapter in sglang: merge it into the model", field="lora")
    check_files(asked["files"][recipe["weights"]])
    argv = ["python3", "-I", "-c", THIS_FILE, "serve", "--model-path", "{mount:weights}"]
    argv += ["--served-model-name", "default_model", "--context-length", str(options["ctx"])]
    argv += ["--max-running-requests", str(options["parallel"]), "--tp-size", str(gpus)]
    argv += [] if options["prompt_cache"] else ["--disable-radix-cache"]
    argv += ["--sampling-defaults", "openai", "--random-seed", "0"]
    argv += ["--cuda-graph-max-bs-decode", str(options["parallel"]), "--disable-prefill-cuda-graph"]
    argv += ["--host", "{host}", "--port", "{port:http}"]
    env = SETTINGS | {"STACK_ADAPTER": base64.b64encode(pathlib.Path(__file__).read_bytes()).decode()}
    role = {"name": "engine", "argv": argv, "env": env, "ports": ["http"], "mounts": {"weights": recipe["weights"]}}
    expect = {f"engine.options.{name}": value for name, value in options.items()}
    return {
        "launch": {"image": IMAGE, "grace_s": 5, "roles": [role]},
        "request": {"model": "default_model", "stream_options": {"include_usage": True}},
        "expect": expect | {"engine.build": f"sglang {VERSION}", "place.gpus": gpus},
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
    """As many requests run at once as the scheduler lets in, and as fit in the GPU's memory at full length. `tp_size` is that of
    the scheduler on the first GPU, which starts only when one on each other GPU has joined it."""
    info = json.load(urllib.request.urlopen(asked["url"] + "/server_info", timeout=5))
    (state,) = info["internal_states"]
    fit = info["max_total_num_tokens"] // info["max_req_len"]
    record = {
        "engine.build": f"sglang {info['version']}",
        "engine.options.ctx": info["max_req_len"],
        "engine.options.parallel": min(state["effective_max_running_requests_per_dp"], fit),
        "engine.options.prompt_cache": not state["disable_radix_cache"],
        "subject.weights.type": state["quantization"] or state["dtype"],
        "place.gpus": state["tp_size"],
    }
    return {"record": record, "mutable": info["admin_api_key"] is None}


def shared(config, gpus):
    """Whether so many GPUs can share the heads of a model. If not, SGLang would end without saying it in words."""
    heads = config.get("num_attention_heads") or 0
    pairs = config.get("num_key_value_heads") or heads
    return not (heads % gpus or (pairs % gpus and gpus % pairs))


def serve(argv):
    """Become SGLang. Left alone, it would round float32 to float16, and not say that weights are quantized.

    Modal has a PYTHONPATH of its own, from which SGLang and what it starts must not import: hence `-I`.
    """
    config = json.loads(pathlib.Path(argv[argv.index("--model-path") + 1], "config.json").read_text())
    config |= config.get("text_config") or {}
    if any(config.get(name) for name in ("quantization", "quantization_config", "compression_config")):
        sys.exit("the weights are quantized, for MLX or another engine, which this adapter cannot run yet")
    dtype = config.get("dtype") or config.get("torch_dtype")
    if dtype not in DTYPES:
        sys.exit(f"config.json has {dtype} as the dtype of the weights, not one of {', '.join(DTYPES)}")
    if not shared(config, gpus := int(argv[argv.index("--tp-size") + 1])):
        counts = ", ".join(str(n) for n in range(1, 9) if shared(config, n))
        sys.exit(f"the model cannot be split over {gpus} GPUs, only over {counts}")
    os.environ["SGLANG_ADMIN_API_KEY"] = secrets.token_hex()
    os.execv(sys.executable, [sys.executable, "-I", "-m", "sglang.launch_server", "--dtype", dtype, *argv])


if __name__ == "__main__":
    if sys.argv[1:]:
        serve(sys.argv[2:])
    asked = json.load(sys.stdin)
    ops = {"plan": plan, "probe": probe, "identity": identity}
    if asked["op"] not in ops:
        refuse("unsupported", f"there is no {asked['op']}")
    only("the question", asked, {"v", "op", "in"})
    print(json.dumps({"ok": ops[asked["op"]](asked["in"])}))
