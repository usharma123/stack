"""The real engines keep their contract. Needs a Mac, and STACK_MODELS: a directory with the models named below.

Those of `vllm` and `sglang` need STACK_GPU=1 instead of a Mac: Linux with an NVIDIA GPU, where `python3` has the
engine, as in its image. Run them with `-k vllm` or `-k sglang`.
"""

import json
import os
import pathlib
import signal
import socket
import subprocess
import time
import urllib.error
import urllib.request

import pytest
from test_engine_contract import adapter, ask, question, write_peft, write_tensors

MODELS = os.environ.get("STACK_MODELS")
pytestmark = pytest.mark.skipif(not MODELS, reason="STACK_MODELS names no directory with models")
GPU = pytest.mark.skipif(os.environ.get("STACK_GPU") != "1", reason="STACK_GPU=1 does not say that vLLM can run here")
STORY = [{"role": "user", "content": "Write a story about a ship."}]


class Running:
    """An engine started from its plan, the way a backend would."""

    def __init__(self, tmp_path, name, model, lora=None, **asked):
        paths = {"w": pathlib.Path(MODELS) / model} | ({"l": lora} if lora else {})
        listed = {id: [str(p.relative_to(path)) for p in path.rglob("*") if p.is_file()] for id, path in paths.items()}
        asked = question(name, listed["w"], lora=listed.get("l"), **asked)
        self.name, self.plan = name, json.loads(ask(adapter(name), "plan", asked))["ok"]
        (role,) = self.plan["launch"]["roles"]
        with socket.socket() as free:
            free.bind(("127.0.0.1", 0))
            port = str(free.getsockname()[1])
        values = {"{out}": str(tmp_path), "{port:http}": port, "{host}": "127.0.0.1"}
        values |= {f"{{mount:{mount}}}": str(paths[artifact]) for mount, artifact in role["mounts"].items()}

        def fill(text):
            for slot, value in values.items():
                text = text.replace(slot, value)
            return text

        env = os.environ | {key: fill(value) for key, value in role["env"].items()}
        self.log = tmp_path / "printed"
        with self.log.open("wb") as log:
            command = [fill(word) for word in role["argv"]]
            self.program = subprocess.Popen(command, env=env, stdout=log, stderr=log, start_new_session=True)
        self.url = f"http://127.0.0.1:{port}"
        self.began = time.time()
        end = self.began + (300 if name in ("vllm", "sglang") else 120)
        while not self.ask("probe"):
            assert self.program.poll() is None and time.time() < end, self.log.read_text()[-3000:]
            time.sleep(0.1)
        self.ready_s = time.time() - self.began

    def stop(self):
        self.program.terminate()
        self.program.wait(self.plan["launch"]["grace_s"])

    def ask(self, op):
        return json.loads(ask(adapter(self.name), op, {"url": self.url, "request": self.plan["request"]}))["ok"]

    def open(self, **fields):
        body = {"messages": STORY, "temperature": 0, "stream": True, **self.plan["request"], **fields}
        headers = {"content-type": "application/json"}
        request = urllib.request.Request(self.url + "/v1/chat/completions", json.dumps(body).encode(), headers)
        return urllib.request.urlopen(request, timeout=60)

    def answer(self, **fields):
        """The pieces of an answer, why it ended, and what the engine counted."""
        events = [json.loads(line[6:]) for line in self.open(**fields) if line.startswith(b"data: {")]
        choices = [choice for event in events for choice in event["choices"]]
        pieces = [choice["delta"]["content"] for choice in choices if choice["delta"].get("content")]
        return pieces, choices[-1]["finish_reason"], events[-1]["usage"]

    def differs(self):
        record = self.ask("identity")["record"]
        return {path: record.get(path) for path, value in self.plan["expect"].items() if record.get(path) != value}


@pytest.fixture
def start(tmp_path):
    started = []

    def one(*args, **asked):
        started.append(Running(tmp_path, *args, **asked))
        return started[-1]

    yield one
    for engine in started:
        if engine.program.poll() is None:
            os.killpg(engine.program.pid, signal.SIGKILL)
            engine.program.wait()


@pytest.mark.parametrize(
    ("name", "model", "kind"),
    [
        ("mlx", "qwen2.5-0.5b", "bfloat16"),
        ("mlx", "qwen2.5-0.5b-mlx4", "float16+q4"),
        ("llamacpp", "qwen2.5-0.5b-gguf", "Q8_0"),
    ],
)
def test_an_engine_is_what_its_plan_says_until_it_is_stopped(start, monkeypatch, name, model, kind):
    monkeypatch.setenv("LLAMA_ARG_ENDPOINT_PROPS", "1")
    engine = start(name, model)
    before = engine.ask("identity")
    assert engine.plan["expect"].items() <= before["record"].items()
    assert before["mutable"] is False
    assert before["record"]["subject.weights.type"] == kind
    pieces, why, usage = engine.answer(max_tokens=24)
    assert (len(pieces), why, usage["completion_tokens"]) == (24, "length", 24)

    try:
        other, _, _ = engine.answer(max_tokens=24, model="another/model", adapters="another", draft_model="another")
        assert other == pieces
    except urllib.error.HTTPError as refused:
        assert refused.code == 400
    assert engine.answer(max_tokens=24)[0] == pieces
    assert engine.answer(max_tokens=24)[2]["prompt_tokens_details"]["cached_tokens"] == 0
    assert engine.ask("identity") == before

    streaming = engine.open(max_tokens=4000)
    assert next(line for line in streaming if line.startswith(b"data: "))
    engine.program.terminate()
    engine.program.wait(engine.plan["launch"]["grace_s"])
    with pytest.raises(ProcessLookupError):
        os.killpg(engine.program.pid, 0)


@pytest.mark.parametrize(
    ("name", "model", "options"),
    [
        ("mlx", "qwen2.5-0.5b-mlx4", {}),
        ("llamacpp", "qwen2.5-0.5b-gguf", {"gpu_layers": 7, "kv_type": "q8_0"}),
        ("llamacpp", "qwen2.5-0.5b-gguf", {"gpu_layers": 0, "flash_attention": False}),
        pytest.param("vllm", "qwen2.5-0.5b", {}, marks=GPU),
    ],
)
def test_other_options_are_in_effect_too(start, name, model, options):
    engine = start(name, model, options={"ctx": 256, "parallel": 2, "prompt_cache": True, **options})
    assert engine.differs() == {}
    _, why, usage = engine.answer()
    assert why == "length" and 255 <= usage["total_tokens"] <= 256
    assert engine.answer(max_tokens=1)[2]["prompt_tokens_details"]["cached_tokens"] > 0
    with pytest.raises(urllib.error.HTTPError):
        engine.answer(messages=[{"role": "user", "content": "word " * 300}])


@GPU
def test_vllm_is_what_its_plan_says_and_offers_no_way_to_change_it_until_it_is_stopped(start):
    engine = start("vllm", "qwen2.5-0.5b")
    before = engine.ask("identity")
    assert engine.plan["expect"].items() <= before["record"].items()
    assert (before["mutable"], before["record"]["subject.weights.type"]) == (False, "bfloat16")
    for path in ("/v1/load_lora_adapter", "/reset_prefix_cache", "/collective_rpc", "/scale_elastic_ep", "/v1/models"):
        with pytest.raises(urllib.error.HTTPError, match="404"):
            urllib.request.urlopen(engine.url + path, b"{}", timeout=5)
    (first, why, _), (again, _, usage) = engine.answer(max_tokens=24), engine.answer(max_tokens=24)
    assert ("".join(first), why, usage["completion_tokens"]) == ("".join(again), "length", 24)
    assert usage["prompt_tokens_details"]["cached_tokens"] == 0
    streaming = engine.open(max_tokens=4000)
    assert next(line for line in streaming if line.startswith(b"data: "))
    engine.program.terminate()
    engine.program.wait(engine.plan["launch"]["grace_s"])
    with pytest.raises(ProcessLookupError):
        os.killpg(engine.program.pid, 0)


def peft(directory, layers, **settings):
    """An adapter for the model of 0.5B. Each layer has its numbers in and out."""
    halves = {f"{name}.lora_A": ([1, wide], [LOUD.get(name, 1)]) for name, (wide, _) in layers.items()}
    halves |= {f"{name}.lora_B": ([high, 1], [1, -1]) for name, (_, high) in layers.items()}
    return write_peft(directory, halves, **settings)


LAST = "model.layers.23"
HEARD = {f"{LAST}.self_attn.q_proj": (896, 896), f"{LAST}.self_attn.o_proj": (896, 896)}
HEARD[f"{LAST}.mlp.down_proj"] = (4864, 896)
LOUD = dict(zip(HEARD, (1 / 2, 1 / 256, 1 / 256)))
SUN = [{"role": "user", "content": "Is the sun hot? Yes or no."}]
"""PEFT begins the answer with 既然 only if all three layers are changed as loud as in `LOUD`, and with something else for any fewer."""


@GPU
def test_vllm_answers_with_an_adapter_as_with_other_weights_and_never_without_it(start, tmp_path, record_property):
    """Two engines have no room on one GPU, so the one without the adapter ends first. Both say how fast they are."""
    said, records = [], []
    for lora in (None, peft(tmp_path / "lora", HEARD)):
        engine = start("vllm", "qwen2.5-0.5b", lora=lora)
        assert engine.differs() == {}
        records.append(engine.ask("identity")["record"])
        first, again = ("".join(engine.answer(max_tokens=24)[0]) for _ in range(2))
        assert first == again
        said.append(first)
        began = time.time()
        assert engine.answer(max_tokens=512, logit_bias={"151645": -100, "151643": -100})[1] == "length"
        record_property("with the adapter" if lora else "without", f"{512 / (time.time() - began):.0f} tokens/s")
        record_property("ready after", f"{engine.ready_s:.0f} s")
        if not lora:
            engine.stop()
    assert engine.answer(messages=SUN, max_tokens=1)[0] == ["既然"]
    size = sum(wide + high for wide, high in HEARD.values())
    assert records[1] == records[0] | {"subject.lora.bytes": 2 * size, "subject.lora.parameters": size}
    assert said[0] != said[1]
    for name in ("without_lora", "", None, "another"):
        with pytest.raises(urllib.error.HTTPError, match="404"):
            engine.answer(max_tokens=24, model=name)
    for path in ("/v1/load_lora_adapter", "/v1/unload_lora_adapter"):
        with pytest.raises(urllib.error.HTTPError, match="404"):
            urllib.request.urlopen(engine.url + path, b"{}", timeout=5)
    assert "".join(engine.answer(max_tokens=24)[0]) == said[1]


NOWHERE = {"model.layers.99.self_attn.q_proj": (896, 896), "model.embed_tokens": (896, 151936)}
"""A layer that the model does not have, and one for which vLLM takes no adapter."""


@GPU
@pytest.mark.parametrize(
    ("layers", "settings", "says"),
    [
        (HEARD, {"use_dora": True}, "vLLM cannot use the adapter: .*DoRA"),
        (HEARD | NOWHERE, {}, "vLLM uses 9344 of the 163968 parameters"),
        (HEARD | {f"{LAST}.self_attn.k_proj": (896, 64)}, {}, "k_proj takes 896 numbers and gives 64, .* gives 128"),
    ],
)
def test_vllm_does_not_start_with_an_adapter_of_which_it_would_lose_a_part(start, tmp_path, layers, settings, says):
    with pytest.raises(AssertionError, match=says):
        start("vllm", "qwen2.5-0.5b", lora=peft(tmp_path / "lora", layers, **settings))


@pytest.mark.parametrize(("name", "model"), [("mlx", "qwen2.5-0.5b-mlx4"), ("llamacpp", "qwen2.5-0.5b-gguf")])
def test_a_context_longer_than_the_model_was_trained_for_shows_as_a_difference(start, name, model):
    assert start(name, model, options={"ctx": 65536, "parallel": 1}).differs() == {"engine.options.ctx": 32768}


@pytest.mark.parametrize("whole", [True, False])
def test_a_lora_adapter_changes_the_answers_of_mlx_unless_a_part_is_missing(start, tmp_path, whole):
    """One layer gets a rank of 1 with weights large enough to be heard."""
    lora = tmp_path / "lora"
    lora.mkdir()
    settings = {"rank": 1, "scale": 20.0, "dropout": 0.0, "keys": ["self_attn.q_proj"]}
    config = {"fine_tune_type": "lora", "num_layers": 1, "lora_parameters": settings}
    (lora / "adapter_config.json").write_text(json.dumps(config))
    layer, size = "model.layers.23.self_attn.q_proj", 896 * 4
    parts = {"lora_a": ([896, 1], [0.5]), "lora_b": ([1, 896], [1, -1])}
    if not whole:
        del parts["lora_a"]
    write_tensors(lora / "adapters.safetensors", {f"{layer}.{name}": part for name, part in parts.items()})
    if not whole:
        with pytest.raises(AssertionError, match=f"does not hold {layer}.lora_a"):
            start("mlx", "qwen2.5-0.5b-mlx4", lora=lora)
        return
    plain, tuned = start("mlx", "qwen2.5-0.5b-mlx4"), start("mlx", "qwen2.5-0.5b-mlx4", lora=lora)
    assert tuned.differs() == {}
    records = [engine.ask("identity")["record"] for engine in (plain, tuned)]
    assert records[1] == records[0] | {"subject.lora.bytes": 2 * size}
    assert tuned.answer(max_tokens=24)[0] != plain.answer(max_tokens=24)[0]


def test_a_model_that_cannot_be_loaded_ends_the_program(start, tmp_path):
    broken = tmp_path / "broken"
    broken.mkdir()
    (broken / "config.json").write_text("{}")
    (broken / "model.safetensors").write_text("no weights")
    with pytest.raises(AssertionError, match="Traceback"):
        start("mlx", broken)


on_gpu = pytest.mark.skipif(os.environ.get("STACK_GPU") != "1", reason="STACK_GPU=1 does not say that there is a GPU")


@on_gpu
def test_no_request_changes_sglang_and_it_is_what_its_plan_says(start):
    engine = start("sglang", "qwen2.5-0.5b")
    before = engine.ask("identity")
    assert engine.differs() == {} and before["mutable"] is False
    assert before["record"]["subject.weights.type"] == "bfloat16"
    for route in ("flush_cache", "update_weights_from_disk", "set_internal_state", "load_lora_adapter"):
        with pytest.raises(urllib.error.HTTPError, match="401"):
            urllib.request.urlopen(urllib.request.Request(f"{engine.url}/{route}", b"{}", method="POST"), timeout=10)
    pieces, why, usage = engine.answer(max_tokens=24)
    assert (why, usage["completion_tokens"]) == ("length", 24)
    assert "".join(engine.answer(max_tokens=24)[0]) == "".join(pieces)
    assert engine.ask("identity") == before


@on_gpu
def test_sglang_does_not_start_with_a_context_longer_than_the_model_was_trained_for(start):
    with pytest.raises(AssertionError, match="greater than the derived context_length"):
        start("sglang", "qwen2.5-0.5b", options={"ctx": 65536})
