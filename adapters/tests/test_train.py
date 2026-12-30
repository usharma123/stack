"""The programs of `examples/train`. The last tests run them for real and need STACK_MODELS, as in `test_engines.py`."""

import hashlib
import importlib.util
import json
import os
import pathlib
import re
import shutil
import signal
import subprocess
import sys
import time

import pytest
from test_engines import MODELS, start  # noqa: F401

SCRIPT = pathlib.Path(__file__).parents[2] / "examples/train/sft.py"
ITEMS = SCRIPT.parents[1] / "extract/items.py"
spec = importlib.util.spec_from_file_location("sft", SCRIPT)
sft = importlib.util.module_from_spec(spec)
spec.loader.exec_module(sft)
real = pytest.mark.skipif(not MODELS, reason="STACK_MODELS names no directory with models")


def whole(checkpoint):
    """What Stack asks of a checkpoint before it hands it to a program."""
    if not (checkpoint / "DONE").exists():
        return False
    listed = {line[66:]: line[:64] for line in (checkpoint / "DONE").read_text().splitlines()}
    files = {str(path.relative_to(checkpoint)): path for path in checkpoint.rglob("*") if path.is_file()}
    del files["DONE"]
    return listed == {name: hashlib.sha256(path.read_bytes()).hexdigest() for name, path in files.items()}


def written(directory, step):
    made = directory / f"checkpoint-{step}"
    (made / "inner").mkdir(parents=True)
    (made / "weights").write_bytes(bytes(100))
    (made / "inner/state").write_text(str(step))
    return made


@pytest.mark.parametrize("harm", ["cut", "gone", "more"])
def test_a_checkpoint_is_whole_until_a_file_of_it_changes(tmp_path, harm):
    checkpoint = tmp_path / "7"
    sft.seal(written(tmp_path, 7), checkpoint)
    assert sorted(path.name for path in tmp_path.iterdir()) == ["7"]
    assert whole(checkpoint) and not (checkpoint / "DONE.part").exists()
    assert (checkpoint / "DONE").read_text().splitlines()[1] == f"{hashlib.sha256(bytes(100)).hexdigest()}  weights"
    weights = checkpoint / "weights"
    {"cut": lambda: os.truncate(weights, 99), "gone": weights.unlink, "more": (checkpoint / "new").touch}[harm]()
    assert not whole(checkpoint)


def test_the_last_two_checkpoints_are_kept_by_step_and_not_by_name(tmp_path):
    for step in (8, 9, 10, 100):
        sft.seal(written(tmp_path, step), tmp_path / str(step))
    assert sorted(path.name for path in tmp_path.iterdir()) == ["10", "100"]


def test_an_item_is_taught_as_it_is_asked():
    chat = [{"role": "system", "content": "Be short."}, {"role": "user", "content": "2 + 2?"}]
    lines = [{"input": "Which?", "reference": {"b": 1, "a": "ü"}}, {"input": chat, "reference": "4", "deadline_ms": 5}]
    first, second = sft.lessons(map(json.dumps, lines))
    assert first["prompt"] == [{"role": "user", "content": "Which?"}]
    assert json.loads(first["completion"][0]["content"]) == {"b": 1, "a": "ü"}
    assert second == {"prompt": chat, "completion": [{"role": "assistant", "content": "4"}]}


class Letters:
    """A tokenizer with a token for each letter and for each two line breaks. `|` ends an answer."""

    eos_token_id = "|"

    def __init__(self, end):
        self.end = end

    def encode(self, text, add_special_tokens):
        return list(text)

    def apply_chat_template(self, chat, add_generation_prompt=False, return_dict=True):
        text = "".join(f"{message['role']}\n{message['content']}{self.end}\n" for message in chat)
        return re.findall("\n\n|.|\n", text + "assistant\n" * add_generation_prompt)


@pytest.mark.parametrize(
    ("answer", "end", "why"),
    [
        ("4", "|", None),
        ("\n4", "|", "item 2: before"),
        ("4", "", "item 1: the chat template"),
        ("4", "#", None),
        ("4|5", "|", "item 2: its answer"),
    ],
)
@pytest.mark.parametrize("file", ["generation_config.json", "config.json"])
def test_what_an_engine_would_ask_or_end_in_another_way_is_not_taught(tmp_path, answer, end, why, file):
    (tmp_path / "config.json").write_text(json.dumps({"eos_token_id": 0}))
    (tmp_path / file).write_text(json.dumps({"eos_token_id": ["#"] if end == "#" else "|"}))
    tokenizer = Letters(end)
    last = sft.ends(tmp_path, tokenizer)
    first = {"prompt": [{"role": "user", "content": "2 + 2?|"}], "completion": [{"role": "assistant", "content": "4"}]}
    taught = [first, {"prompt": first["prompt"], "completion": [{"role": "assistant", "content": answer}]}]
    if not why:
        assert list(sft.teachable(taught, tokenizer, last)) == taught
        return
    with pytest.raises(SystemExit, match=why):
        list(sft.teachable(taught, tokenizer, last))


@pytest.mark.parametrize("option", ["--steps", "--batch", "--rank", "--save-every", "--log-every"])
def test_nothing_is_done_zero_times(option):
    with pytest.raises(SystemExit):
        sft.arguments(["--model", "m", "--items", "i", "--out", "o", option, "0"])


def test_a_batch_that_cannot_be_shared_evenly_is_refused_before_anything_starts(monkeypatch):
    monkeypatch.setattr(sft.importlib.util, "find_spec", lambda _: True)
    monkeypatch.setattr(sft, "launch", lambda *_: pytest.fail("it started"))
    with pytest.raises(SystemExit, match="--batch 3 cannot be shared evenly by 2 processes"):
        sft.main(["--model", "m", "--items", "i", "--out", "o", "--cpu", "2", "--batch", "3"])


def practice(tmp_path):
    items = tmp_path / "items.jsonl"
    items.write_text(subprocess.run([ITEMS, "train", "12"], capture_output=True, text=True, check=True).stdout)
    return items


class Training:
    """The trainer as Stack runs it: its output is empty at each start, and a checkpoint to go on from cannot be written."""

    def __init__(self, tmp_path, name, *more, resume=None):
        self.out, self.log = tmp_path / name, tmp_path / f"{name}.log"
        shutil.rmtree(self.out, ignore_errors=True)
        self.out.mkdir()
        command = [sys.executable, "-I", SCRIPT, "--model", pathlib.Path(MODELS) / "qwen2.5-0.5b"]
        command += ["--items", practice(tmp_path)]
        command += ["--out", self.out, "--steps", "8", "--batch", "2", "--save-every", "2", "--log-every", "1", *more]
        env = os.environ | {"OMP_NUM_THREADS": "4"} | ({"STACK_RESUME": str(resume)} if resume else {})
        with self.log.open("w") as log:
            self.program = subprocess.Popen(command, env=env, stdout=log, stderr=log, start_new_session=True)

    def steps(self):
        """What it printed of each step."""
        return [line for line in self.log.read_text().splitlines() if line.startswith("step ")]

    def until(self, step):
        end = time.time() + 120
        while len(self.steps()) < step:
            assert self.program.poll() is None and time.time() < end, self.log.read_text()[-3000:]
            time.sleep(0.02)

    def processes(self):
        """The processes of this training that still run, and what `ps` says of each, its variables too."""
        listed = subprocess.run(["ps", "-Aww", "-E", "-o", "pid=,command="], capture_output=True, text=True, check=True)
        lines = [line.split(None, 1) for line in listed.stdout.splitlines()]
        return {int(pid): said for pid, said in lines if f"--out {self.out} " in said}

    def losses(self):
        return [float(line.split()[-1]) for line in self.steps()]

    def result(self):
        assert self.program.wait(300) == 0, self.log.read_text()[-3000:]
        return {path.name: hashlib.sha256(path.read_bytes()).hexdigest() for path in self.out.iterdir()}


@real
def test_a_killed_training_goes_on_to_the_same_bytes(tmp_path):
    unbroken = Training(tmp_path, "unbroken", "--cpu")
    result = unbroken.result()
    assert sorted(result) == ["adapter_config.json", "adapter_model.safetensors"]
    assert len(unbroken.steps()) == 8

    broken = Training(tmp_path, "broken", "--cpu")
    broken.until(5)
    os.killpg(broken.program.pid, signal.SIGKILL)
    broken.program.wait()
    kept = tmp_path / "kept"
    shutil.copytree(broken.out / "ckpt/4", kept)
    assert whole(kept)
    for path in [*kept.iterdir(), kept]:
        path.chmod(0o500)

    again = Training(tmp_path, "broken", "--cpu", resume=kept)
    assert again.result() == result
    assert again.steps() == unbroken.steps()[4:]


@real
def test_if_one_of_two_ranks_is_killed_all_end_and_the_next_start_goes_on_to_the_same_bytes(tmp_path):
    unbroken = Training(tmp_path, "unbroken", "--cpu", "2")
    result = unbroken.result()
    assert sorted(result) == ["adapter_config.json", "adapter_model.safetensors"]
    assert len(unbroken.steps()) == 8, "one rank speaks for all"

    broken = Training(tmp_path, "broken", "--cpu", "2")
    broken.until(5)
    (second,) = [pid for pid, said in broken.processes().items() if " RANK=1 " in said]
    os.kill(second, signal.SIGKILL)
    assert broken.program.wait(20) != 0
    assert broken.processes() == {}
    shown = broken.log.read_text()[-2000:]
    assert re.search(r"Root Cause .*rank +: 1 .*Signal 9 \(SIGKILL\)", shown, re.DOTALL), "Stack shows this much of it"
    kept = tmp_path / "kept"
    shutil.copytree(broken.out / "ckpt/4", kept)
    assert whole(kept) and {"rng_state_0.pth", "rng_state_1.pth"} <= {path.name for path in kept.iterdir()}

    again = Training(tmp_path, "broken", "--cpu", "2", resume=kept)
    assert again.result() == result
    assert again.steps() == unbroken.steps()[4:]


@real
def test_two_ranks_learn_what_one_does(tmp_path):
    """The number of ranks changes the losses by less than another seed does."""
    one, two, other = (
        Training(tmp_path, name, "--cpu", *more) for name, *more in [("one",), ("two", "2"), ("other", "--seed", "1")]
    )
    assert all(training.result() for training in (one, two, other))
    apart = [max(abs(a - b) for a, b in zip(one.losses(), x.losses(), strict=True)) for x in (two, other)]
    print("largest difference of a loss: ranks {}, seeds {}".format(*apart))
    assert apart[0] < apart[1]


@real
def test_an_engine_loads_the_merged_model(tmp_path, start):  # noqa: F811
    trained = Training(tmp_path, "merged", "--merge")
    names = {path.name for path in (pathlib.Path(MODELS) / "qwen2.5-0.5b").iterdir() if path.is_file()}
    assert trained.result().keys() == names
    engine = start("mlx", trained.out)
    assert engine.differs() == {}
    assert engine.ask("identity")["record"]["subject.weights.type"] == "bfloat16"
    asked = json.loads((tmp_path / "items.jsonl").open().readline())["input"]
    pieces, why, _ = engine.answer(messages=[{"role": "user", "content": asked}])
    assert why == "stop" and json.loads("".join(pieces)).keys() == {"name", "item", "quantity", "city", "due"}


@real
def test_quantized_weights_are_smaller_and_say_what_they_are(tmp_path):
    model, out = pathlib.Path(MODELS) / "qwen2.5-0.5b", tmp_path / "out"
    out.mkdir()
    command = [sys.executable, "-I", SCRIPT.with_name("quantize.py"), "--model", model, "--out", out]
    command += ["--items", practice(tmp_path), "--scheme", "W4A16"]
    ran = subprocess.run(command, capture_output=True, text=True, check=False, timeout=300)
    assert ran.returncode == 0, ran.stderr[-3000:]
    names = {path.name for path in model.iterdir() if path.is_file()}
    assert {path.name for path in out.iterdir()} == names | {"recipe.yaml"}
    config, before = (json.loads((path / "config.json").read_text()) for path in (out, model))
    assert config.pop("quantization_config")["quant_method"] == "compressed-tensors" and config == before
    assert (out / "model.safetensors").stat().st_size < 0.5 * (model / "model.safetensors").stat().st_size
