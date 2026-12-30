#!/usr/bin/env python3
"""The engine `vllm`: the server of vLLM, on the NVIDIA GPUs of one Linux machine.

As an adapter it follows docs/DESIGN.md. Its launch names the image that vLLM publishes and carries the text of
this file. In the image `serve` starts the stock server with two routes only: the one that answers questions, and
`/identity`, which says what the processes that hold the weights really run. There is one for each GPU, and vLLM
ends all of them if it ends or one of them does.
"""

import base64
import fnmatch
import http.client
import json
import math
import pathlib
import re
import sys
import types
import urllib.request

VLLM = "0.36.0"
IMAGE = "vllm/vllm-openai@sha256:c2e25b009b8319d13555ef770547208444d6d5d8ab6eed6ef407871863a32ec1"
"""v0.36.0 for amd64."""
THIS_FILE = "import base64, os; exec(base64.b64decode(os.environ['STACK_ADAPTER']))"
OPTIONS = {"ctx": 4096, "parallel": 4, "prompt_cache": False}
SAMPLING = ["temperature", "top_p", "top_k", "min_p", "logit_bias", "seed", "stop", "max_tokens"]
SAMPLING += ["max_completion_tokens", "repetition_penalty", "presence_penalty", "frequency_penalty"]
SAMPLING += ["chat_template_kwargs", "response_format"]
OFF = {"top_p": [1], "top_k": [0, -1], "min_p": [0]}
"""What these are when they do nothing. At temperature 0 vLLM sets them to that."""
TOKEN = r"0|[1-9][0-9]*"
"""How the number of a token is written. Engines take `01` and `+1` for 1 too, so one of two settings would be lost."""
OWNED = {"conversation", "tools", "chat_template", "add_generation_prompt", "continue_final_message", "tokenize"}
OWNED |= {"sanitize_control_tokens", "padding", "truncation", "max_length", "return_tensors", "return_dict"}
OWNED |= {"return_assistant_tokens_mask", "tokenizer_kwargs"}
"""What `apply_chat_template` keeps for itself, except `documents`. vLLM sets, drops or rejects these."""
RANKS = [1, 8, 16, 32, 64, 128, 256, 320, 512]
"""The ranks of a LoRA adapter for which vLLM can keep room."""


def refuse(code, why, **more):
    print(json.dumps({"refuse": {"code": code, "why": why, **more}}))
    sys.exit()


def only(where, value, names):
    for name in sorted(value.keys() - names):
        refuse("unsupported", f"{where} has a field {name}, which this adapter does not know", field=name)


def number(value):
    """A setting as a number. A decimal comes as its text. What is no number compares as false with everything."""
    try:
        return math.nan if isinstance(value, bool) else float(value)
    except (TypeError, ValueError):
        return math.nan


def checked(asked):
    """The recipe and its options, once vLLM would do all of it as it is written."""
    recipe, sampling = asked["recipe"], asked["recipe"].get("sampling", {})
    only("the question", asked, {"recipe", "place", "site", "files"})
    only("the recipe", recipe, {"weights", "lora", "system", "engine", "sampling"})
    only("the engine", recipe["engine"], {"adapter", "options"})
    only("the place", asked["place"], {"backend", "device", "gpus", "max_seconds"})
    options = OPTIONS | recipe["engine"].get("options", {})
    for name, value in options.items():
        if name not in OPTIONS:
            refuse("unknown_option", f"there is no option {name}", field=name)
        if type(value) is not type(OPTIONS[name]) or (name != "prompt_cache" and value < 1):
            refuse("unsupported", f"{name} is a value like {json.dumps(OPTIONS[name])}", field=name)
    for name, value in sorted(sampling.items()):
        if name not in SAMPLING:
            refuse("unsupported", f"vLLM, as it is started here, does not take {name}", field=name)
        if value is None:
            refuse("unsupported", f"{name} has no value, and vLLM would take one of its own", field=name)
        if name in ("logit_bias", "chat_template_kwargs") and type(value) is not dict:
            refuse("unsupported", f"{name} is an object", field=name)
    heat, seed, bias = number(sampling.get("temperature", 0)), sampling.get("seed", 0), sampling.get("logit_bias", {})
    idle = [name for name, off in OFF.items() if heat == 0 and number(sampling.get(name, off[0])) not in off]
    most = [name for name in ("max_tokens", "max_completion_tokens") if name in sampling]
    template = sampling.get("chat_template_kwargs", {})
    kept = sorted(OWNED & template.keys())
    unset = [name for name, value in template.items() if value in (None, "auto")]
    gpus = asked["place"].get("gpus", 1)
    wrong = [
        ("temperature", not (heat == 0 or 0.01 <= heat <= 2), "is 0, or a number from 0.01 to 2"),
        *[(name, True, "does nothing at temperature 0") for name in idle],
        ("seed", type(seed) is not int or not 0 <= seed < 2**63, "is a whole number from 0 to 2^63 - 1"),
        (
            "logit_bias",
            not all(re.fullmatch(TOKEN, name) and -100 <= number(value) <= 100 for name, value in bias.items()),
            "gives tokens, by their numbers such as 15, a number from -100 to 100",
        ),
        ("chat_template_kwargs", kept, f"has {', '.join(kept)}, which vLLM does not take from there"),
        ("chat_template_kwargs", unset, f"has null or auto for {', '.join(unset)}, which vLLM drops"),
        ("max_tokens", len(most) > 1, "and max_completion_tokens are one setting"),
        *[(name, not 1 <= number(sampling[name]) <= options["ctx"], "is a number from 1 to ctx") for name in most],
        ("gpus", not 1 <= gpus <= 8, "is a number from 1 to 8 for vllm"),
        ("lora", recipe.get("lora") and gpus != 1, "works with one GPU only: use one, or merge it into the model"),
    ]
    for name, applies, rule in wrong:
        if applies:
            refuse("unsupported", f"{name} {rule}", field=name)
    return recipe, options, gpus


def plan(asked):
    recipe, options, gpus = checked(asked)
    paths = [file["path"] for file in asked["files"][recipe["weights"]]]
    if fnmatch.filter(paths, "*.gguf") and fnmatch.filter(paths, "*.safetensors"):
        refuse("wrong_format", "weights as GGUF and as safetensors can be two models: keep one", needs="safetensors")
    for name in ("config.json", "*.safetensors"):
        if not [path for path in fnmatch.filter(paths, name) if "/" not in path]:
            refuse("wrong_format", f"the model has no {name}", needs="safetensors")
    mounts, lora = {"weights": recipe["weights"]}, recipe.get("lora")
    for name in ("adapter_config.json", "adapter_model.safetensors") if lora else ():
        if name not in [file["path"] for file in asked["files"][lora] if file["size"]]:
            refuse("wrong_format", f"the adapter has no {name}, or an empty one", needs="peft_lora")
    argv = ["python3", "-I", "-c", THIS_FILE, "serve", "--model", "{mount:weights}"]
    argv += ["--served-model-name", "without_lora" if lora else "default_model"]
    argv += ["--host", "{host}", "--port", "{port:http}"]
    argv += ["--max-model-len", str(options["ctx"]), "--max-num-seqs", str(options["parallel"])]
    argv += ["--enable-prefix-caching" if options["prompt_cache"] else "--no-enable-prefix-caching"]
    argv += ["-cc.mode=none", "-cc.cudagraph_mode=full_decode_only", "--gpu-memory-utilization", "0.9"]
    argv += ["--load-format", "safetensors", "--dtype", "auto", "--tensor-parallel-size", str(gpus)]
    argv += ["--generation-config", "vllm", "--seed", "0", "--enable-prompt-tokens-details"]
    argv += ["--uvicorn-log-level", "warning", "--kernel-config.enable_jit_warmup=false"]
    if lora:
        mounts["lora"] = lora
        argv += ["--enable-lora", "--lora-modules", "default_model={mount:lora}", "--lora-split-k-reduction", "kernel"]
    text = base64.b64encode(pathlib.Path(__file__).read_bytes()).decode()
    env = {"STACK_ADAPTER": text, "HF_HUB_OFFLINE": "1", "VLLM_NO_USAGE_STATS": "1"}
    env["VLLM_ALLOW_INSECURE_SERIALIZATION"] = "1"
    role = {"name": "engine", "argv": argv, "env": env, "ports": ["http"], "mounts": mounts}
    expect = {f"engine.options.{name}": value for name, value in options.items()}
    return {
        "launch": {"image": IMAGE, "grace_s": 10, "roles": [role]},
        "request": {"model": "default_model", "stream_options": {"include_usage": True}, "temperature": 0},
        "expect": expect | {"engine.build": f"vllm {VLLM}", "place.gpus": gpus},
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


def misfits(layer, names, pairs, slices):
    """What is wrong with the sizes of the parts of an adapter that vLLM gave to a layer. It would fill only a corner of a larger
    one, and it guesses from the size of a part for which slices of the layer it is, but `slices` tells that."""
    base = layer.base_layer
    high = getattr(base, "output_sizes", None) or [getattr(base, "output_size", 0)]
    told = [slices.get(name.rpartition(".")[2], ()) for name in names]
    if sum(told, ()) == tuple(range(len(high))):
        high = [sum(high[place] for place in places) for places in told]
    if len(pairs) == 1:
        high = [sum(high)]
    if not hasattr(base, "input_size") or len(pairs) != len(high):
        return [f"Stack cannot tell the size of {names[0]}, a {type(base).__name__}"]
    return [
        f"{name} takes {a.shape[-1]} numbers and gives {b.shape[0]}, but its layer takes {base.input_size} and gives {out}"
        for name, (a, b), out in zip(names, pairs, high)
        if a is not None and (a.shape[-1], b.shape[0]) != (base.input_size, out)
    ]


def loaded(worker):
    """What a process that holds weights says of them and of its settings. It runs in there, and vLLM lets a function through to
    more than one process only with `VLLM_ALLOW_INSECURE_SERIALIZATION`. No request can send one.

    The number of parameters is left out for a quantized model, whose tensors hold several in one element. Of an adapter
    only that counts for which vLLM has a layer: it passes over the rest without a word."""
    config, model = worker.vllm_config, worker.get_model()
    weights, manager, lora = list(model.parameters()), getattr(model, "lora_manager", None), []
    wrong, slices = [], {}
    for part in model.modules() if manager else ():
        stacked = getattr(getattr(part, "hf_to_vllm_mapper", None), "orig_to_new_stacked", {})
        slices |= {old.strip("."): at if isinstance(at, tuple) else (at,) for old, (_, at) in stacked.items()}
    for adapter in [manager.get_adapter(id) for id in manager.lora_index_to_id if id] if manager else []:
        for name, layer in manager.modules.items():
            if held := manager._get_lora_layer_weights(adapter, name):
                split = isinstance(held.lora_a, list)
                pairs = list(zip(held.lora_a, held.lora_b)) if split else [(held.lora_a, held.lora_b)]
                names = manager.packed_modules.get(name) or [name]
                lora += [half for pair in dict(zip(names, pairs)).values() for half in pair if half is not None]
                wrong += misfits(layer, names, pairs, slices)
    method = config.model_config.quantization
    kinds = {str(tensor.dtype).split(".")[-1] for tensor in weights} | ({str(method)} if method else set())
    record = {
        "engine.options.ctx": config.model_config.max_model_len,
        "engine.options.parallel": config.scheduler_config.max_num_seqs,
        "engine.options.prompt_cache": config.cache_config.enable_prefix_caching,
        "subject.weights.bytes": sum(tensor.nbytes for tensor in weights),
        "subject.weights.type": "+".join(sorted(kinds)),
        "place.gpus": sorted({name for tensor in weights if (name := str(tensor.device)).startswith("cuda")}),
    }
    if lora:
        record["subject.lora.bytes"] = sum(tensor.nbytes for tensor in lora)
        record["subject.lora.parameters"] = sum(tensor.numel() for tensor in lora)
    if wrong:
        record["wrong"] = wrong[0]
    return record if method else record | {"subject.weights.parameters": sum(tensor.numel() for tensor in weights)}


def together(records):
    """What the processes said, as one record. A weight that several GPUs hold whole counts for each of them."""
    sums = {path: sum(r[path] for r in records) for path in records[0] if path.endswith((".bytes", ".parameters"))}
    return records[0] | sums | {"place.gpus": len({device for r in records for device in r["place.gpus"]})}


def shared(config, gpus):
    """Whether so many GPUs can share a model: its heads, and its vocabulary, which vLLM fills up to a multiple of 64.
    vLLM would tell it too, but some of it long before the last lines that it prints."""
    heads, words = config.get("num_attention_heads") or 0, config.get("vocab_size") or 0
    pairs = config.get("num_key_value_heads") or heads
    return not (heads % gpus or (pairs % gpus and gpus % pairs) or -(-words // 64) * 64 % gpus)


def fitted(lora):
    """The rank for which vLLM must keep room, and the number of parameters of an adapter, if vLLM can read it and all of it are
    pairs of the rank that its settings tell. vLLM would lose the scale of another rank. It knows the layers only once it runs."""
    from vllm.lora.peft_helper import PEFTHelper

    try:
        settings = PEFTHelper.from_local_dir(str(lora), None)
        settings.validate_legal(types.SimpleNamespace(max_lora_rank=RANKS[-1]))
    except ValueError as wrong:
        sys.exit(f"vLLM cannot use the adapter: {wrong}")
    with (lora / "adapter_model.safetensors").open("rb") as file:
        header = json.loads(file.read(int.from_bytes(file.read(8), "little")))
    shapes = {name: tensor["shape"] for name, tensor in header.items() if name != "__metadata__"}
    for name in sorted({re.sub(r"\.lora_[AB]\.weight$", "", name) for name in shapes}):
        a, b = (shapes.get(f"{name}.lora_{half}.weight") or [0] for half in "AB")
        told, _ = settings.get_rank_and_scaling(name.removeprefix("base_model.model."))
        if not a[0] == b[-1] == told:
            sys.exit(f"the adapter has no whole pair of rank {told} for {name}")
    rank = max([settings.r, *settings.rank_pattern.values()])
    return min(room for room in RANKS if room >= rank), sum(map(math.prod, shapes.values()))


def serve(argv):
    """The stock server, with its routes cut down and `/identity` added. `argv` starts with `--model` and its path."""
    config = json.loads(pathlib.Path(argv[1], "config.json").read_text())
    if {"group_size", "bits"} <= set(config.get("quantization") or ()):
        sys.exit("the weights are quantized for MLX, which vLLM cannot load: use the model they were made from")
    config |= config.get("text_config") or {}
    if not shared(config, gpus := int(argv[argv.index("--tensor-parallel-size") + 1])):
        counts = ", ".join(str(n) for n in range(1, 9) if shared(config, n))
        sys.exit(f"the model cannot be split over {gpus} GPUs, only over {counts}")
    lora = next((pathlib.Path(word.partition("=")[2]) for word in argv if word.startswith("default_model=")), None)
    rank, size = fitted(lora) if lora else (None, None)
    from vllm.entrypoints.launchers.api_server import entry

    import vllm

    stock_app, stock_state = entry.build_app, entry.init_app_state

    def build_app(*asked):
        """Stock routes can load adapters, empty caches and resize the engine, so none is kept but the one needed."""
        app = stock_app(*asked)
        app.router.routes[:] = [r for r in app.routes if getattr(r, "path", None) == "/v1/chat/completions"]

        @app.get("/identity")
        async def identity():
            record = together(await app.state.engine_client.collective_rpc(loaded))
            return {"record": {"engine.build": f"vllm {vllm.__version__}", **record}, "mutable": False}

        return app

    async def init_app_state(client, state, args, tasks):
        """vLLM would start with less room than was asked for, and let questions wait for each other. It would also answer
        without the adapter if a request names the model below it, or none."""
        room = client.vllm_config.cache_config.kv_cache_max_concurrency
        if room is not None and room < args.max_num_seqs:
            asked = f"parallel is {args.max_num_seqs} and ctx {args.max_model_len}"
            sys.exit(f"{asked}, but the memory of the GPU has room for {room:.2f} questions of that length")
        await stock_state(client, state, args, tasks)
        if lora:
            state.openai_serving_chat._is_model_supported = lambda name: False
            (record,) = await client.collective_rpc(loaded)
            if "wrong" in record:
                sys.exit(f"the adapter does not fit: {record['wrong']}")
            if (used := record.get("subject.lora.parameters", 0)) != size:
                why = "The model has no layer for the rest, or vLLM takes none for it, as for lm_head"
                sys.exit(f"vLLM uses {used} of the {size} parameters of the adapter. {why}")

    entry.build_app, entry.init_app_state = build_app, init_app_state
    sys.argv = ["vllm", *argv, *(["--max-lora-rank", str(rank)] if lora else [])]
    entry.main()


if __name__ == "__main__":
    if sys.argv[1:2] == ["serve"]:
        sys.exit(serve(sys.argv[2:]))
    asked = json.load(sys.stdin)
    ops = {"plan": plan, "probe": probe, "identity": identity}
    if asked["op"] not in ops:
        refuse("unsupported", f"there is no {asked['op']}")
    only("the question", asked, {"v", "op", "in"})
    print(json.dumps({"ok": ops[asked["op"]](asked["in"])}))
