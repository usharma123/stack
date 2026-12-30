"""What the engine adapters promise before anything is started."""

import asyncio
import base64
import hashlib
import http.server
import importlib.util
import io
import itertools
import json
import math
import os
import pathlib
import re
import runpy
import shutil
import struct
import subprocess
import sys
import tarfile
import threading
import types

import pytest

ADAPTERS = pathlib.Path(__file__).parents[1]
FILES = {"mlx": ["config.json", "model.safetensors"], "llamacpp": ["README.md", "model-q8_0.gguf"]}
FILES["vllm"] = FILES["sglang"] = FILES["mlx"]
SPLIT = {"vllm": "--tensor-parallel-size", "sglang": "--tp-size"}
"""The engines that split a model over the GPUs of one machine, and the setting that says over how many."""
LORA = ["adapter_config.json", "adapters.safetensors"]
PEFT = ["adapter_config.json", "adapter_model.safetensors"]
BAD_TOKENS = ["01", "+1", " 1", "1 ", "-1", "1_0", "\uff11", "yes", ""]


def ask(program, op, asked, **how):
    question = json.dumps({"v": 1, "op": op, "in": asked})
    ran = subprocess.run(
        [sys.executable, program], input=question, capture_output=True, text=True, check=False, timeout=30, **how
    )
    assert ran.returncode == 0, ran.stderr
    return ran.stdout


def adapter(name):
    return ADAPTERS / f"{name}.py"


def write_tensors(path, tensors):
    """A safetensors file. Each tensor is its shape and its numbers, which start again from the first until it is full."""
    header, data = {}, b""
    for name, (shape, numbers) in tensors.items():
        size = math.prod(shape)
        place = [len(data), len(data) + 4 * size]
        header[name] = {"dtype": "F32", "shape": shape, "data_offsets": place}
        data += struct.pack(f"<{size}f", *itertools.islice(itertools.cycle(numbers), size))
    text = json.dumps(header).encode()
    path.write_bytes(struct.pack("<Q", len(text)) + text + data)


def write_peft(directory, tensors, **settings):
    """A LoRA adapter of rank 1 in the form of PEFT, whose names of `tensors` leave out what PEFT puts before each. The
    embeddings get none, which vLLM takes too."""
    directory.mkdir()
    targets = sorted({name.rpartition(".")[0] for name in tensors})
    config = {"peft_type": "LORA", "r": 1, "lora_alpha": 20, "target_modules": targets, "bias": "none", **settings}
    (directory / PEFT[0]).write_text(json.dumps(config))
    before = {name: "" if "embed_tokens" in name else "base_model.model." for name in tensors}
    write_tensors(directory / PEFT[1], {f"{before[name]}{name}.weight": tensor for name, tensor in tensors.items()})
    return directory


def question(name, files=None, options=None, lora=None, gpus=1, **recipe):
    recipe |= {"weights": "w", "engine": {"adapter": name, "options": options or {}}}
    listed = {"w": [{"path": path, "size": 1} for path in files or FILES[name]]}
    if lora:
        recipe["lora"] = "l"
        listed["l"] = [{"path": path, "size": 1} for path in lora]
    return {"recipe": recipe, "place": {"backend": "local", "gpus": gpus}, "site": {}, "files": listed}


@pytest.mark.parametrize("name", FILES)
def test_the_same_question_gives_the_same_bytes_wherever_it_is_asked(name, tmp_path):
    here = ask(adapter(name), "plan", question(name))
    copy = shutil.copy(adapter(name), tmp_path / "another_name.py")
    elsewhere = {"PATH": os.environ["PATH"], "HOME": str(tmp_path), "PYTHONHASHSEED": "7"}
    assert ask(copy, "plan", question(name), cwd=tmp_path, env=elsewhere) == here
    (role,) = json.loads(here)["ok"]["launch"]["roles"]
    texts = [*role["argv"], *role["env"].values()]
    assert {slot for text in texts for slot in re.findall(r"\{.*?\}", text)} <= {
        "{mount:weights}",
        "{port:http}",
        "{out}",
        "{host}",
    }
    assert "{host}" in role["argv"]


@pytest.mark.parametrize("name", FILES)
def test_the_launch_carries_the_adapter_itself(name):
    (role,) = json.loads(ask(adapter(name), "plan", question(name)))["ok"]["launch"]["roles"]
    assert base64.b64decode(role["env"]["STACK_ADAPTER"]) == adapter(name).read_bytes()
    command, wrong = [sys.executable, *role["argv"][1:4]], json.dumps({"v": 1, "op": "sing", "in": {}})
    ran = subprocess.run(command, input=wrong, env=role["env"], capture_output=True, text=True, check=True, timeout=30)
    assert ran.stdout == ask(adapter(name), "sing", {})


@pytest.mark.parametrize("name", FILES)
def test_every_option_has_a_default_and_is_expected_back(name):
    options = runpy.run_path(str(adapter(name)))["OPTIONS"]
    assert options["prompt_cache"] is False
    expect = json.loads(ask(adapter(name), "plan", question(name, options={"ctx": 512})))["ok"]["expect"]
    assert expect.pop("engine.build")
    assert expect.pop("place.gpus", None) == (1 if name in SPLIT else None)
    assert expect == {f"engine.options.{o}": value for o, value in options.items()} | {"engine.options.ctx": 512}


@pytest.mark.parametrize("gpus", [1, 2, 8])
@pytest.mark.parametrize("name", SPLIT)
def test_a_model_is_split_over_as_many_gpus_as_the_place_has_and_that_is_expected_back(name, gpus):
    plan = json.loads(ask(adapter(name), "plan", question(name, gpus=gpus)))["ok"]
    argv = plan["launch"]["roles"][0]["argv"]
    assert argv[argv.index(SPLIT[name]) + 1] == str(gpus)
    assert plan["expect"]["place.gpus"] == gpus


@pytest.mark.parametrize(
    ("name", "change", "refusal"),
    [
        *[(name, {"options": {"ctxx": 1}}, {"code": "unknown_option", "field": "ctxx"}) for name in FILES],
        *[(name, {"options": {"ctx": 0}}, {"code": "unsupported", "field": "ctx"}) for name in FILES],
        *[(name, {"options": {"parallel": True}}, {"code": "unsupported", "field": "parallel"}) for name in FILES],
        *[(name, {"options": {"prompt_cache": 1}}, {"code": "unsupported", "field": "prompt_cache"}) for name in FILES],
        *[(name, {"sampling": {"temprature": "0"}}, {"code": "unsupported", "field": "temprature"}) for name in FILES],
        *[(name, {"samppling": {}}, {"code": "unsupported", "field": "samppling"}) for name in FILES],
        *[
            (name, {"sampling": {"max_tokens": 9, "max_completion_tokens": 2}}, {"field": "max_tokens"})
            for name in FILES
        ],
        *[(name, {"sampling": {"logit_bias": {k: 1}}}, {"field": "logit_bias"}) for name in FILES for k in BAD_TOKENS],
        *[
            (name, {"files": [*FILES["mlx"], "old/second.gguf"]}, {"code": "wrong_format", "needs": needs})
            for name, needs in [
                ("mlx", "safetensors"),
                ("llamacpp", "gguf"),
                ("vllm", "safetensors"),
                ("sglang", "safetensors"),
            ]
        ],
        *[
            (name, {"sampling": {"chat_template_kwargs": value}}, {"field": "chat_template_kwargs"})
            for name in ("vllm", "sglang")
            for value in ({"add_generation_prompt": False}, {"tokenize": True, "enable_thinking": True}, [])
        ],
        *[
            ("vllm", {"sampling": {"chat_template_kwargs": {"thinking_mode": n}}}, {"field": "chat_template_kwargs"})
            for n in (None, "auto")
        ],
        ("mlx", {"files": FILES["llamacpp"]}, {"code": "wrong_format", "needs": "safetensors"}),
        ("mlx", {"files": ["model.safetensors"]}, {"code": "wrong_format", "needs": "safetensors"}),
        ("mlx", {"lora": ["adapter_model.safetensors"]}, {"code": "wrong_format", "needs": "mlx_lora"}),
        ("mlx", {"sampling": {"seed": 1}}, {"code": "unsupported", "field": "parallel"}),
        ("mlx", {"sampling": {"response_format": {}}}, {"code": "unsupported", "field": "response_format"}),
        ("mlx", {"gpus": 0}, {"code": "unsupported", "field": "gpus"}),
        ("llamacpp", {"files": FILES["mlx"]}, {"code": "wrong_format", "needs": "gguf"}),
        ("llamacpp", {"files": ["a.gguf", "b.gguf"]}, {"code": "wrong_format", "needs": "gguf"}),
        ("llamacpp", {"files": ["a-00001-of-00002.gguf"]}, {"code": "wrong_format", "needs": "gguf"}),
        ("llamacpp", {"files": ["a-00002-of-00002.gguf"]}, {"code": "wrong_format", "needs": "gguf"}),
        *[("llamacpp", {"sampling": {"seed": n}}, {"field": "seed"}) for n in (-1, 2**32 - 1, 2**32 + 1, "1")],
        ("llamacpp", {"sampling": {"repeat_penalty": 1, "repetition_penalty": 2}}, {"field": "repeat_penalty"}),
        ("llamacpp", {"lora": LORA}, {"code": "unsupported", "field": "lora"}),
        ("llamacpp", {"options": {"ctx": 1000}}, {"code": "unsupported", "field": "ctx"}),
        ("llamacpp", {"options": {"gpu_layers": "auto"}}, {"code": "unsupported", "field": "gpu_layers"}),
        ("llamacpp", {"gpus": 0}, {"code": "unsupported", "field": "gpu_layers"}),
        ("llamacpp", {"options": {"kv_type": "q3"}}, {"code": "unsupported", "field": "kv_type"}),
        (
            "llamacpp",
            {"options": {"kv_type": "q8_0", "flash_attention": False}},
            {"code": "unsupported", "field": "kv_type"},
        ),
        ("vllm", {"files": FILES["llamacpp"]}, {"code": "wrong_format", "needs": "safetensors"}),
        ("vllm", {"files": ["config.json", "old/model.safetensors"]}, {"code": "wrong_format", "needs": "safetensors"}),
        ("vllm", {"lora": LORA}, {"code": "wrong_format", "needs": "peft_lora"}),
        ("vllm", {"lora": ["adapter_config.json", "old/adapter_model.safetensors"]}, {"needs": "peft_lora"}),
        *[("vllm", {"gpus": n}, {"code": "unsupported", "field": "gpus"}) for n in (0, 9)],
        ("vllm", {"lora": PEFT, "gpus": 2}, {"code": "unsupported", "field": "lora"}),
        *[
            ("vllm", {"sampling": {"temperature": t}}, {"field": "temperature"})
            for t in ("0.005", 3, None, "hot", True)
        ],
        *[("vllm", {"sampling": {"seed": n}}, {"field": "seed"}) for n in (-1, 2**63, "1")],
        *[("vllm", {"sampling": {"logit_bias": b}}, {"field": "logit_bias"}) for b in ({"5": 101}, {"5": "no"}, [5])],
        *[("vllm", {"sampling": {"max_tokens": n}}, {"field": "max_tokens"}) for n in (0, 4097)],
        *[("vllm", {"sampling": s}, {"field": f}) for f, s in [("top_p", {"top_p": "0.9"}), ("top_k", {"top_k": 9})]],
        ("vllm", {"sampling": {"temperature": 0, "min_p": "0.1"}}, {"code": "unsupported", "field": "min_p"}),
        ("vllm", {"sampling": {"tools": []}}, {"code": "unsupported", "field": "tools"}),
        ("sglang", {"files": FILES["llamacpp"]}, {"code": "wrong_format", "needs": "safetensors"}),
        ("sglang", {"files": [*FILES["sglang"], "hf_quant_config.json"]}, {"code": "wrong_format"}),
        ("sglang", {"lora": LORA}, {"code": "unsupported", "field": "lora"}),
        *[("sglang", {"gpus": n}, {"code": "unsupported", "field": "gpus"}) for n in (0, 9)],
        *[("sglang", {"sampling": {"top_k": n}}, {"field": "top_k"}) for n in (0, -2, 2**30 + 1, "40.5", True)],
        *[("sglang", {"sampling": {"temperature": n}}, {"field": "temperature"}) for n in ("0.0000001", "hot", None)],
        *[
            ("sglang", {"sampling": {"temperature": 0, name: value}}, {"code": "unsupported", "field": name})
            for name, value in [("top_p", "0.9"), ("top_k", 40), ("min_p", "0.1")]
        ],
    ],
)
def test_what_an_engine_cannot_do_as_asked_is_refused(name, change, refusal):
    refused = json.loads(ask(adapter(name), "plan", question(name, **change)))["refuse"]
    assert refusal.items() <= refused.items()
    assert refused["why"]


@pytest.mark.parametrize("name", FILES)
def test_token_numbers_and_what_a_template_may_know_are_taken(name):
    sampling = {
        "logit_bias": {"0": -100, "15": "1.5"},
        "chat_template_kwargs": {"enable_thinking": False, "documents": []},
    }
    assert "ok" in json.loads(ask(adapter(name), "plan", question(name, sampling=sampling)))


@pytest.mark.parametrize("name", FILES)
def test_a_question_with_an_unknown_field_is_refused(name):
    assert json.loads(ask(adapter(name), "plan", question(name) | {"oops": 1}))["refuse"]["field"] == "oops"


@pytest.mark.parametrize("empty", PEFT)
def test_an_adapter_with_an_empty_file_is_refused(empty):
    asked = question("vllm", lora=PEFT)
    next(file for file in asked["files"]["l"] if file["path"] == empty)["size"] = 0
    assert json.loads(ask(adapter("vllm"), "plan", asked))["refuse"]["needs"] == "peft_lora"


@pytest.mark.parametrize(("name", "files"), [("mlx", LORA), ("vllm", PEFT)])
def test_an_adapter_is_mounted_beside_the_weights(name, files):
    (role,) = json.loads(ask(adapter(name), "plan", question(name, lora=files)))["ok"]["launch"]["roles"]
    assert role["mounts"] == {"weights": "w", "lora": "l"}
    assert [word for word in role["argv"] if "{mount:lora}" in word]


def test_a_split_model_starts_at_its_first_file():
    parts = ["q/m-00002-of-00002.gguf", "q/m-00001-of-00002.gguf"]
    (role,) = json.loads(ask(adapter("llamacpp"), "plan", question("llamacpp", parts)))["ok"]["launch"]["roles"]
    assert "{mount:weights}/q/m-00001-of-00002.gguf" in role["argv"]


@pytest.fixture
def llamacpp(tmp_path, monkeypatch):
    """The adapter as a module, with a home of its own and a release that is a file on this disk."""
    spec = importlib.util.spec_from_file_location("llamacpp", adapter("llamacpp"))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    release = tmp_path / "release-any.tar.gz"
    with tarfile.open(release, "w:gz") as archive:
        entry = tarfile.TarInfo(f"llama-{module.BUILD}/llama-server")
        entry.size, entry.mode = 7, 0o755
        archive.addfile(entry, io.BytesIO(b"program"))
    digest = hashlib.sha256(release.read_bytes()).hexdigest()
    monkeypatch.setattr(module.platform, "system", lambda: "Any")
    monkeypatch.setattr(module.platform, "machine", lambda: "cpu")
    monkeypatch.setattr(module, "SYSTEMS", {"Any cpu": ("any", digest)})
    monkeypatch.setattr(module, "RELEASE", f"file://{tmp_path}/release-")
    monkeypatch.setenv("HOME", str(tmp_path / "home"))
    return module


def test_a_build_fetched_by_several_at_once_is_there_once_and_whole(llamacpp, tmp_path):
    together, homes = threading.Barrier(8), []

    def fetch():
        together.wait(5)
        homes.append(llamacpp.fetch())

    threads = [threading.Thread(target=fetch) for _ in range(8)]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join(10)
    assert len(homes) == 8 and len(set(homes)) == 1
    assert (homes[0] / "llama-server").read_bytes() == b"program" and os.access(homes[0] / "llama-server", os.X_OK)
    assert list(homes[0].parent.iterdir()) == [homes[0]]
    (tmp_path / "release-any.tar.gz").unlink()
    assert llamacpp.fetch() == homes[0], "a build that is there needs no network"


def test_a_build_that_is_not_the_pinned_one_is_not_unpacked(llamacpp, tmp_path):
    (tmp_path / "release-any.tar.gz").write_bytes(b"something else")
    with pytest.raises(SystemExit, match="not the file that was pinned"):
        llamacpp.fetch()
    assert list((tmp_path / "home/.cache/stack").iterdir()) == []


def test_vllm_takes_the_settings_that_it_would_follow():
    sampling = {"temperature": "0.7", "top_p": "0.9", "top_k": 40, "min_p": "0.05", "seed": 7, "max_tokens": 4096}
    for settings in (sampling, {"top_p": 1, "top_k": -1, "logit_bias": {"5": "-100"}}):
        assert "ok" in json.loads(ask(adapter("vllm"), "plan", question("vllm", sampling=settings)))


class Half:
    """One half of a pair, as a tensor with 16 bits for each number."""

    def __init__(self, *shape):
        self.shape, self.nbytes = shape, 2 * math.prod(shape)

    def numel(self):
        return self.nbytes // 2


def pair(wide, high):
    return Half(1, wide), Half(high, 1)


QKV = types.SimpleNamespace(input_size=8, output_size=12, output_sizes=[8, 2, 2])
FLAT = types.SimpleNamespace(input_size=8, output_size=8)
FOUR = types.SimpleNamespace(input_size=8, output_size=16, output_sizes=[4, 4, 4, 4])


class Vllm:
    """As much of vLLM as `serve` uses, with the weights and settings of its workers, which are on `devices`. It serves
    no port, but keeps its app."""

    def __init__(self, room=8.0, quantization=None, devices=("cuda:0",), layers=()):
        self.devices, self.layers = devices, layers
        self.vllm_config = types.SimpleNamespace(
            model_config=types.SimpleNamespace(max_model_len=2048, quantization=quantization),
            scheduler_config=types.SimpleNamespace(max_num_seqs=3),
            cache_config=types.SimpleNamespace(enable_prefix_caching=True, kv_cache_max_concurrency=room),
        )
        self.router, self.state, self.__version__ = self, types.SimpleNamespace(), "1.2.3"
        paths = ["/v1/chat/completions", "/v1/load_lora_adapter", "/reset_prefix_cache", "/scale_elastic_ep"]
        self.routes = [types.SimpleNamespace(path=path) for path in paths]
        self.entry = types.SimpleNamespace(build_app=lambda *_: self, init_app_state=self.keep, main=self.main)
        self.PEFTHelper = types.SimpleNamespace(from_local_dir=self.settings)

    def settings(self, path, _):
        """The settings of an adapter, of which vLLM itself refuses what it knows and cannot do."""

        def validate_legal(limits):
            if config.get("use_dora") or config["r"] > limits.max_lora_rank:
                raise ValueError("vLLM does not support it.")

        config = json.loads(pathlib.Path(path, "adapter_config.json").read_text())
        ranks = {"r": config["r"], "rank_pattern": config.get("rank_pattern", {})}
        told = lambda name: (ranks["rank_pattern"].get(name.split(".")[-1], config["r"]), 1.0)
        return types.SimpleNamespace(**ranks, get_rank_and_scaling=told, validate_legal=validate_legal)

    def manager(self):
        """An adapter of which `layers` are in use, each with its pairs. vLLM packs those of `qkv_proj` together."""
        held = {name: types.SimpleNamespace(lora_a=pairs[0], lora_b=pairs[1]) for name, pairs in self.layers.items()}
        layers = {"qkv_proj": QKV, "tied_proj": QKV, "o_proj": FLAT, "in_proj_qkvz": FOUR, "lm_head": None}
        return types.SimpleNamespace(
            lora_index_to_id=[1],
            get_adapter={1: held}.get,
            modules={name: types.SimpleNamespace(base_layer=base) for name, base in layers.items()},
            packed_modules={
                "qkv_proj": ["q_proj", "k_proj", "v_proj"],
                "tied_proj": ["q_proj", "k_proj", "k_proj"],
                "in_proj_qkvz": ["x.in_proj_qkv", "x.in_proj_z"],
            },
            _get_lora_layer_weights=lambda adapter, name: adapter.get(name),
        )

    def worker(self, device):
        tensors = [("torch.bfloat16", 200, 100), ("torch.float32", 40, 10)]
        held = [types.SimpleNamespace(dtype=d, nbytes=b, numel=lambda n=n: n, device=device) for d, b, n in tensors]
        stacked = {".q_proj": (".qkv_proj", "q"), ".in_proj_qkv": (".in_proj_qkvz", (0, 1, 2)), ".in_proj_z.": ("", 3)}
        parts = [types.SimpleNamespace(hf_to_vllm_mapper=types.SimpleNamespace(orig_to_new_stacked=stacked)), object()]
        model = types.SimpleNamespace(parameters=lambda: iter(held), modules=lambda: iter(parts))
        if self.layers:
            model.lora_manager = self.manager()
        return types.SimpleNamespace(vllm_config=self.vllm_config, get_model=lambda: model)

    def get(self, path):
        return lambda answer: self.routes.append(types.SimpleNamespace(path=path, answer=answer))

    async def collective_rpc(self, method):
        """One worker would also take a pickled function. Several take one only as it is, and only with this setting."""
        (role,) = json.loads(ask(adapter("vllm"), "plan", question("vllm")))["ok"]["launch"]["roles"]
        assert isinstance(method, types.FunctionType) and role["env"]["VLLM_ALLOW_INSECURE_SERIALIZATION"] == "1"
        return [method(self.worker(device)) for device in self.devices]

    async def keep(self, client, state, *_):
        state.engine_client = client
        state.openai_serving_chat = types.SimpleNamespace(
            _is_model_supported=lambda name: name in (None, "without_lora")
        )

    def main(self):
        self.words = words = dict(zip(sys.argv[1::2], sys.argv[2::2], strict=True))
        args = types.SimpleNamespace(max_num_seqs=int(words["--max-num-seqs"]), max_model_len=4096)
        asyncio.run(self.entry.init_app_state(self, self.entry.build_app(args, (), None).state, args, ()))


@pytest.fixture
def serve(tmp_path, monkeypatch):
    """Start the server of the adapter `vllm` with a stand-in for vLLM."""

    def start(engine, config="{}", gpus=1, lora=None):
        (tmp_path / "config.json").write_text(config)
        api_server = types.SimpleNamespace(entry=engine.entry)
        names = {"vllm": engine, "vllm.entrypoints.launchers.api_server": api_server, "vllm.lora.peft_helper": engine}
        for name, module in names.items():
            monkeypatch.setitem(sys.modules, name, module)
        monkeypatch.setattr(sys, "argv", ["any"])
        argv = ["--model", str(tmp_path), "--max-num-seqs", "4", "--tensor-parallel-size", str(gpus)]
        argv += ["--lora-modules", f"default_model={lora}"] if lora else []
        runpy.run_path(str(adapter("vllm")))["serve"](argv)

    return start


@pytest.mark.parametrize(
    ("quantization", "weights"),
    [
        (None, {"type": "bfloat16+float32", "parameters": 110}),
        ("gptq", {"type": "bfloat16+float32+gptq"}),
    ],
)
def test_vllm_says_what_the_process_with_the_weights_runs_and_serves_nothing_that_changes_it(
    serve, quantization, weights
):
    engine = Vllm(quantization=quantization)
    serve(engine)
    chat, identity = engine.routes
    assert (chat.path, identity.path) == ("/v1/chat/completions", "/identity")
    options = {"ctx": 2048, "parallel": 3, "prompt_cache": True}
    record = {"engine.build": "vllm 1.2.3"} | {f"engine.options.{name}": value for name, value in options.items()}
    record |= {f"subject.weights.{name}": value for name, value in (weights | {"bytes": 240}).items()}
    record |= {"place.gpus": 1}
    assert asyncio.run(identity.answer()) == {"record": record, "mutable": False}


@pytest.mark.parametrize(
    ("devices", "gpus"), [(["cuda:0", "cuda:1"], 2), (["cuda:0", "cuda:0"], 1), (["cuda:0", "cpu"], 1)]
)
def test_vllm_counts_the_gpus_that_hold_weights_and_all_that_they_hold(serve, devices, gpus):
    engine = Vllm(devices=devices)
    serve(engine)
    record = asyncio.run(engine.routes[1].answer())["record"]
    assert record["place.gpus"] == gpus
    assert (record["subject.weights.bytes"], record["subject.weights.parameters"]) == (480, 220)
    assert (record["subject.weights.type"], record["engine.options.parallel"]) == ("bfloat16+float32", 3)


Q, O = "model.layers.0.self_attn.q_proj", "model.layers.0.self_attn.o_proj"
WHOLE = {f"{name}.lora_{half}": (shape, [1]) for name in (Q, O) for half, shape in [("A", [1, 8]), ("B", [8, 1])]}
USED = {"qkv_proj": [[half, None, None] for half in pair(8, 8)], "o_proj": pair(8, 8)}
"""How vLLM holds `WHOLE`."""


def test_vllm_answers_only_with_the_adapter_and_says_how_much_of_it_the_gpu_has(serve, tmp_path):
    engine = Vllm(layers=USED)
    serve(engine, lora=write_peft(tmp_path / "lora", WHOLE, rank_pattern={"k_proj": 9}))
    assert engine.words["--max-lora-rank"] == "16"
    assert not any(map(engine.state.openai_serving_chat._is_model_supported, ("without_lora", None, "", "other")))
    record = asyncio.run(engine.routes[1].answer())["record"]
    assert (record["subject.lora.bytes"], record["subject.lora.parameters"]) == (4 * 16, 4 * 8)
    assert record["subject.weights.bytes"] == 240


@pytest.mark.parametrize(
    ("changed", "settings", "says"),
    [
        ({f"{Q}.lora_A": ([2, 8], [1]), f"{Q}.lora_B": ([8, 2], [1])}, {}, "rank 1 for .*q_proj"),
        ({f"{Q}.lora_diag": ([1], [1])}, {}, "lora_diag"),
        ({f"{Q[:-6]}k_proj.lora_A": ([1, 8], [1])}, {}, "rank 1 for .*k_proj"),
        ({}, {"r": 2}, "rank 2 for"),
        ({}, {"rank_pattern": {"o_proj": 8}}, "rank 8 for .*o_proj"),
        ({}, {"r": 513}, "vLLM cannot use the adapter"),
        ({}, {"use_dora": True}, "vLLM cannot use the adapter"),
    ],
)
def test_vllm_does_not_start_with_an_adapter_that_is_not_as_it_says(serve, tmp_path, changed, settings, says):
    with pytest.raises(SystemExit, match=says):
        serve(Vllm(layers=USED), lora=write_peft(tmp_path / "lora", WHOLE | changed, **settings))


@pytest.mark.parametrize(
    ("layers", "says"),
    [
        ({"o_proj": USED["o_proj"]}, "uses 16 of the 32 parameters"),
        ({}, "uses 0 of the 32 parameters"),
        (
            {"in_proj_qkvz": list(map(list, zip(pair(8, 4), pair(8, 12))))},
            "in_proj_qkv takes 8 numbers and gives 4, .* gives 12",
        ),
        (USED | {"o_proj": pair(4, 8)}, "does not fit: o_proj takes 4 numbers and gives 8, .* takes 8 and gives 8"),
    ],
)
def test_vllm_ends_if_it_uses_an_adapter_only_in_part(serve, tmp_path, layers, says):
    with pytest.raises(SystemExit, match=says):
        serve(Vllm(layers=layers), lora=write_peft(tmp_path / "lora", WHOLE))


def test_vllm_counts_a_part_once_that_it_uses_for_keys_and_values(serve, tmp_path):
    """Some layers of Gemma 4 have the same keys and values. Counted twice, it would hide a part that is not used."""
    layers = {"tied_proj": [[None, half, half] for half in pair(8, 2)]}
    part = lambda name: {f"{name}.lora_A": ([1, 8], [1]), f"{name}.lora_B": ([2, 1], [1])}
    serve(Vllm(layers=layers), lora=write_peft(tmp_path / "fits", part("0.k_proj")))
    with pytest.raises(SystemExit, match="uses 10 of the 20 parameters"):
        serve(Vllm(layers=layers), lora=write_peft(tmp_path / "more", part("0.k_proj") | part("999.k_proj")))


MERGED = types.SimpleNamespace(input_size=8, output_size=16, output_sizes=[6, 10])
SLICES = {"a": (0, 1, 2), "b": (3,)}


@pytest.mark.parametrize(
    ("base", "fit", "wrong"),
    [
        (FLAT, [(8, 8)], [(8, 4)]),
        (MERGED, [(8, 6), (8, 10)], [None, (8, 6)]),
        (MERGED, [(8, 16)], [(8, 10)]),
        (FOUR, [(8, 12), (8, 4)], [(4, 12), None]),
        (FOUR, [None, (8, 4)], [None, (8, 12)]),
        (QKV, [(8, 8), None, (8, 2)], [None, (8, 4), None]),
        (types.SimpleNamespace(), None, [(8, 8), (8, 8), (8, 8)]),
    ],
)
def test_vllm_compares_each_pair_with_the_whole_layer(base, fit, wrong):
    """A layer can take one pair for all its slices, one for each, or one for several, if the model tells for which. Fused
    experts tell no size."""

    def misfits(sizes, slices=SLICES):
        pairs = [pair(*size) if size else (None, None) for size in sizes]
        return stack["misfits"](types.SimpleNamespace(base_layer=base), list("abc")[: len(pairs)], pairs, slices)

    stack = runpy.run_path(str(adapter("vllm")))
    assert fit is None or misfits(fit) == []
    assert len(misfits(wrong)) == 1
    assert base is not FOUR or "cannot tell the size of a" in misfits(fit, {})[0]


def test_vllm_does_not_start_with_less_room_than_was_asked_for(serve):
    serve(Vllm(room=4.0))
    serve(Vllm(room=None))
    with pytest.raises(SystemExit, match="parallel is 4 .* room for 3.90 questions"):
        serve(Vllm(room=3.9))


def test_vllm_says_that_it_cannot_load_a_model_quantized_for_mlx(serve):
    with pytest.raises(SystemExit, match="quantized for MLX"):
        serve(Vllm(), config='{"quantization": {"group_size": 64, "bits": 4}}')


HEADS = {"num_attention_heads": 12, "num_key_value_heads": 2, "vocab_size": 151936}


@pytest.mark.parametrize(("gpus", "wrong"), [(2, False), (4, False), (3, True), (5, True), (6, True), (8, True)])
def test_vllm_is_not_started_on_a_number_of_gpus_that_cannot_share_the_model(serve, gpus, wrong):
    """Three cannot share 2 heads, five not 12, and six not the vocabulary."""
    config = json.dumps({"text_config": HEADS})
    if not wrong:
        return serve(Vllm(), config, gpus)
    with pytest.raises(SystemExit, match=f"cannot be split over {gpus} GPUs, only over 1, 2, 4$"):
        serve(Vllm(), config, gpus)


SAID = """: keepalive

data: {"choices": [{"index": 0, "delta": {"content": "yes"}, "finish_reason": null}], "usage": null}

data: {"choices": [{"index": 0, "delta": {"content": ""}, "finish_reason": "length"}]}

data: {"choices": [], "usage": {"completion_tokens": 4}}

data: [DONE]

"""
LATE = 'data: {"choices": [{"delta": {"content": "more"}}]}\n\ndata: {"choices": []'
BROKEN = {
    "no end": ("data: [DONE]", ""),
    "an end that breaks off": ("data: [DONE]\n\n", "data: [DONE]"),
    "an event that breaks off": ('"completion_tokens": 4}}', '"compl'),
    "something after the end": ("data: [DONE]\n", 'data: [DONE]\n{"error": "too late"}\n'),
    "no reason to finish": ('"length"', "null"),
    "a reason that is a fault": ('"length"', '"abort"'),
    "no count": ('"completion_tokens": 4', ""),
    "a count below zero": ('"completion_tokens": 4', '"completion_tokens": -4'),
    "more tokens than it was to give": ('"completion_tokens": 4', '"completion_tokens": 5'),
    "fewer tokens than it was to give": ('"completion_tokens": 4', '"completion_tokens": 3'),
    "an error": ('"usage": null', '"error": {"message": "the engine died"}'),
    "another choice": ('"index": 0, "delta": {"content": "yes"', '"index": 1, "delta": {"content": "yes"'),
    "two choices": ('"finish_reason": null}', '"finish_reason": null}, {"index": 0, "delta": {}}'),
    "more after the finish": ('data: {"choices": []', LATE),
}


@pytest.mark.parametrize("fault", [None, *BROKEN, "nothing but an error"])
@pytest.mark.parametrize("name", FILES)
def test_an_engine_is_ready_once_it_has_given_one_whole_answer(name, fault):
    said = SAID.replace(*BROKEN[fault]) if fault in BROKEN else SAID
    if fault == "nothing but an error":
        said = 'data: {"error": {}}\n\ndata: {"choices": [], "usage": {"completion_tokens": 1}}\n\ndata: [DONE]\n\n'
    assert (said == SAID) == (fault is None)

    class Handler(http.server.BaseHTTPRequestHandler):
        def do_POST(self):
            self.rfile.read(int(self.headers["content-length"]))
            self.send_response(200)
            self.end_headers()
            self.wfile.write(said.encode())

        def log_message(self, *_):
            pass

    with http.server.HTTPServer(("127.0.0.1", 0), Handler) as server:
        threading.Thread(target=server.handle_request).start()
        asked = {"url": f"http://127.0.0.1:{server.server_port}", "request": {}}
        assert json.loads(ask(adapter(name), "probe", asked)) == {"ok": fault is None}


@pytest.mark.parametrize("sampling", [{"temperature": 0, "top_p": 1, "top_k": -1}, {"temperature": "0.7", "top_k": 40}])
def test_sampling_that_sglang_keeps_to_is_planned(sampling):
    assert "ok" in json.loads(ask(adapter("sglang"), "plan", question("sglang", sampling=sampling)))


@pytest.fixture
def become(tmp_path):
    """Start sglang's role for a `config.json`, where a program that tells how it was started stands for SGLang.

    It is installed as in the image, and PYTHONPATH leads to another `sglang`, which is the adapter.
    """
    python = "{}/bin/python{}.{}".format(sys.base_prefix, *sys.version_info)
    subprocess.run([python, "-m", "venv", "--without-pip", tmp_path / "venv"], check=True, timeout=30)
    (packages,) = (tmp_path / "venv").glob("lib/python*/site-packages")
    (packages / "sglang").mkdir()
    told = "import json, os, sys; print(json.dumps([sys.argv[1:], os.environ['SGLANG_ADMIN_API_KEY']]))"
    (packages / "sglang/launch_server.py").write_text(told)
    (role,) = json.loads(ask(adapter("sglang"), "plan", question("sglang")))["ok"]["launch"]["roles"]
    command = [word.replace("{mount:weights}", str(tmp_path)) for word in role["argv"]]
    size = command.index("--tp-size") + 1
    command[0] = str(tmp_path / "venv/bin/python")

    def start(config, gpus=1):
        command[size] = str(gpus)
        (tmp_path / "config.json").write_text(json.dumps(config))
        env = role["env"] | {"PYTHONPATH": str(ADAPTERS)}
        return subprocess.run(command, env=env, capture_output=True, text=True, check=False, timeout=30)

    return start


@pytest.mark.parametrize("config", [{"torch_dtype": "float32"}, {"text_config": {"dtype": "float32"}}])
def test_sglang_keeps_the_type_of_the_weights_and_a_key_that_nobody_was_told(become, config):
    (argv, key), (_, another) = (json.loads(become(config).stdout) for _ in range(2))
    assert argv[argv.index("--dtype") + 1] == "float32"
    assert len(key) == 64 and key != another
    assert key not in " ".join(argv), "SGLang shows its command line to everyone"


@pytest.mark.parametrize(
    ("config", "why"),
    [
        ({"torch_dtype": "bfloat16", "quantization": {"group_size": 64, "bits": 4}}, "quantized, for MLX"),
        ({"torch_dtype": "bfloat16", "quantization_config": {"quant_method": "awq"}}, "quantized"),
        ({"model_type": "qwen2"}, "config.json has None as the dtype"),
    ],
)
def test_weights_that_sglang_would_change_or_not_tell_of_do_not_start(become, config, why):
    ended = become(config)
    assert ended.returncode == 1 and why in ended.stderr.splitlines()[-1]


@pytest.mark.parametrize(("gpus", "wrong"), [(4, False), (6, False), (3, True), (5, True)])
def test_sglang_is_not_started_on_a_number_of_gpus_that_cannot_share_the_heads(become, gpus, wrong):
    ended = become({"dtype": "bfloat16"} | HEADS, gpus)
    assert ended.returncode == wrong
    assert not wrong or ended.stderr == f"the model cannot be split over {gpus} GPUs, only over 1, 2, 4, 6\n"


@pytest.fixture
def server_info():
    """What a stand-in for SGLang tells at `/server_info`, in the parts that are looked at, and its address."""
    state = {"effective_max_running_requests_per_dp": 4, "disable_radix_cache": True}
    state |= {"dtype": "bfloat16", "quantization": None, "tp_size": 1}
    info = {"version": "1.0.1", "max_req_len": 4096, "max_total_num_tokens": 400_000}
    info |= {"admin_api_key": "<redacted>", "internal_states": [state]}

    class Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            self.send_response(200 if self.path == "/server_info" else 404)
            self.end_headers()
            self.wfile.write(json.dumps(info).encode())

        def log_message(self, *_):
            pass

    with http.server.HTTPServer(("127.0.0.1", 0), Handler) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        yield info, f"http://127.0.0.1:{server.server_port}"
        server.shutdown()


def test_sglang_is_known_by_what_it_came_to_and_not_by_what_it_was_asked(server_info):
    info, url = server_info
    expect = json.loads(ask(adapter("sglang"), "plan", question("sglang")))["ok"]["expect"]

    def seen():
        identity = json.loads(ask(adapter("sglang"), "identity", {"url": url, "request": {}}))["ok"]
        return {path: value for path, value in identity["record"].items() if expect.get(path) != value}, identity

    assert seen() == ({"subject.weights.type": "bfloat16"}, {"record": seen()[1]["record"], "mutable": False})
    info |= {"max_total_num_tokens": 9000, "admin_api_key": None}
    info["internal_states"][0] |= {"disable_radix_cache": False, "quantization": "fp8", "tp_size": 2}
    differs, identity = seen()
    options = {"engine.options.parallel": 2, "engine.options.prompt_cache": True}
    assert differs == options | {"place.gpus": 2} | {"subject.weights.type": "fp8"}
    assert identity["mutable"] is True, "without a key everyone can empty the cache"
