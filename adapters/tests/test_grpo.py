"""`examples/train/grpo.py`. The last tests run it for real and need STACK_MODELS, as in `test_engines.py`."""

import json
import os
import pathlib
import shutil
import signal
import subprocess
import sys
import time

import pytest
from test_engines import MODELS
from test_train import SCRIPT, practice, real, whole

sys.path.append(str(SCRIPT.parent))
import grpo

REPO = pathlib.Path(__file__).parents[2]
RIGHT = {"item": "desk lamps", "quantity": 12, "to": {"city": "Lyon", "days": [1, 2]}}


@pytest.mark.parametrize(
    ("answer", "reference", "earned"),
    [
        ('```json\n{"quantity": 12.0, "item": "desk lamps", "to": {"city": "Lyon", "days": [1, 2]}}\n```', RIGHT, 1),
        ('{"item": "desk lamps", "quantity": "12", "to": {"city": "Lyon", "days": [1, 2]}}', RIGHT, 2 / 3),
        ('{"item": "desk lamps", "quantity": 12, "to": {"city": "Lyon", "days": [1]}}', RIGHT, 2 / 3 + 0.75 / 3),
        ('{"a": 1, "b": 2}', {"a": 1}, 1 / 2),
        ('{"a": true}', {"a": 1}, 0),
        ('First {"a": 1}, or else {"a": 2}', {"a": 1}, 0),
        ('In [Lyon] it is {"a": 1}', {"a": 1}, 1),
        ('{"a": 1', {"a": 1}, 0),
        ("I cannot do that.", {"a": 1}, 0),
        ("{}", {}, 1),
        (" 4\n", "4", 1),
        ("It is 4", "4", 0),
    ],
)
def test_json_that_is_partly_right_earns_a_part(answer, reference, earned):
    assert grpo.reward(answer, reference) == pytest.approx(earned)


def test_all_that_the_scorer_takes_as_right_and_nothing_else_earns_1():
    for answer, reference, right in json.loads((REPO / "tests/vectors/json.json").read_text()):
        assert (grpo.reward(answer, reference) == 1) == right, answer
    assert grpo.reward("[" * 100_000, [1]) == 0
    nested = lambda last: "[0, " * 54 + str(last) + "]" * 54
    assert (grpo.reward(nested(1), json.loads(nested(1))), grpo.reward(nested(0), json.loads(nested(1)))) == (1, 0.99)


@pytest.mark.parametrize(
    ("versions", "why"),
    [([7, 5, 6], None), ([7, 6], "2 have a weight_version"), ([7, 8, 7], "version 8"), ([7, 4, 7], "3 updates old")],
)
def test_a_batch_is_learned_from_only_if_all_its_answers_are_fresh(versions, why):
    if not why:
        return grpo.check(versions, 3, 7, 2)
    with pytest.raises(SystemExit, match=why):
        grpo.check(versions, 3, 7, 2)


def test_a_checkpoint_falls_only_between_two_sets_of_answers():
    asked = ["--model", "m", "--items", "i", "--out", "o", "--reuse", "3", "--save-every"]
    assert grpo.arguments([*asked, "6"]).save_every == 6
    with pytest.raises(SystemExit):
        grpo.arguments([*asked, "7"])


def test_the_inputs_of_the_job_stay_as_they_are(tmp_path):
    for name in ("grpo", "sft"):
        (tmp_path / name).mkdir()
        shutil.copy(SCRIPT.with_name(f"{name}.py"), tmp_path / name)
    env = {name: value for name, value in os.environ.items() if name != "PYTHONDONTWRITEBYTECODE"}
    load = [sys.executable, "-c", "import runpy, sys; runpy.run_path(sys.argv[1])", tmp_path / "grpo/grpo.py"]
    subprocess.run(load, env=env | {"PYTHONPATH": str(tmp_path / "sft")}, check=True)
    assert sorted(path.name for path in tmp_path.rglob("*")) == ["grpo", "grpo.py", "sft", "sft.py"]


class Training:
    """The trainer as Stack runs it. `before` is Python that is run in its process before it begins."""

    def __init__(self, tmp_path, name, *more, before="", resume=None):
        self.out, self.log, program = tmp_path / name, tmp_path / f"{name}.log", tmp_path / f"{name}.py"
        shutil.rmtree(self.out, ignore_errors=True)
        self.out.mkdir()
        needs = pathlib.Path(grpo.__file__).read_text().split('"""')[0]
        program.write_text(f"{needs}import sys\n\nimport grpo\n\n{before}\ngrpo.main(sys.argv[1:])\n")
        command = ["uv", "run", "--script", program, "--model", pathlib.Path(MODELS) / "qwen2.5-0.5b"]
        command += ["--items", practice(tmp_path), "--out", self.out, "--steps", "4", "--batch", "1", "--answers", "4"]
        command += ["--max-tokens", "80", "--save-every", "2", "--log-every", "1", "--cpu", *more]
        env = os.environ | {"PYTHONPATH": str(SCRIPT.parent)} | ({"STACK_RESUME": str(resume)} if resume else {})
        with self.log.open("w") as log:
            self.program = subprocess.Popen(command, env=env, stdout=log, stderr=log, start_new_session=True)

    def steps(self):
        """What it printed of each step."""
        return [line for line in self.log.read_text().splitlines() if line.startswith("step ") and "  lag " in line]

    def ends(self):
        """Its exit code and all it printed."""
        return self.program.wait(300), self.log.read_text()

    def weights(self):
        code, printed = self.ends()
        assert code == 0, printed[-3000:]
        return (self.out / "adapter_model.safetensors").read_bytes()


LOSE = """
from trl.trainer import grpo_trainer

split = grpo_trainer.split_tensor_dict
grpo_trainer.split_tensor_dict = lambda batch, parts: split({k: batch[k] for k in batch if k != "weight_version"}, parts)
"""


@real
def test_a_training_stops_at_an_answer_that_is_too_old_or_lost_its_version(tmp_path):
    old = Training(tmp_path, "old", "--reuse", "4", "--save-every", "4", "--max-lag", "1")
    lost = Training(tmp_path, "lost", before=LOSE)
    for training, steps, why in (
        (old, 2, "step 3: an answer is 2 updates old, and --max-lag allows 1"),
        (lost, 0, "step 1: 4 answers, but 0 have a weight_version"),
    ):
        code, printed = training.ends()
        assert code == 1 and printed.strip().endswith(why), printed[-3000:]
        assert len(training.steps()) == steps
        assert not list(training.out.glob("*.safetensors"))


@real
def test_a_killed_training_goes_on_to_the_same_bytes(tmp_path):
    unbroken, broken = (Training(tmp_path, name) for name in ("unbroken", "broken"))
    end = time.time() + 200
    while len(broken.steps()) < 3:
        assert broken.program.poll() is None and time.time() < end, broken.log.read_text()[-3000:]
        time.sleep(0.02)
    os.killpg(broken.program.pid, signal.SIGKILL)
    broken.program.wait()
    kept = tmp_path / "kept"
    shutil.copytree(broken.out / "ckpt/2", kept)
    assert whole(kept)
    again = Training(tmp_path, "broken", resume=kept)
    assert again.weights() == unbroken.weights()
    assert len(unbroken.steps()) == 4 and again.steps() == unbroken.steps()[2:]
    assert json.loads((unbroken.out / "adapter_config.json").read_text())["r"] == 16
