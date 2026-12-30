"""What the engine adapters promise before anything is started."""

import base64
import hashlib
import importlib.util
import io
import json
import os
import pathlib
import re
import runpy
import shutil
import subprocess
import sys
import tarfile
import threading

import pytest

ADAPTERS = pathlib.Path(__file__).parents[1]
FILES = {"mlx": ["config.json", "model.safetensors"], "llamacpp": ["README.md", "model-q8_0.gguf"]}
LORA = ["adapter_config.json", "adapters.safetensors"]


def ask(program, op, asked, **how):
    question = json.dumps({"v": 1, "op": op, "in": asked})
    ran = subprocess.run(
        [sys.executable, program], input=question, capture_output=True, text=True, check=False, timeout=30, **how
    )
    assert ran.returncode == 0, ran.stderr
    return ran.stdout


def adapter(name):
    return ADAPTERS / f"{name}.py"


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
    assert expect == {f"engine.options.{o}": value for o, value in options.items()} | {"engine.options.ctx": 512}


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
    ],
)
def test_what_an_engine_cannot_do_as_asked_is_refused(name, change, refusal):
    refused = json.loads(ask(adapter(name), "plan", question(name, **change)))["refuse"]
    assert refusal.items() <= refused.items()
    assert refused["why"]


@pytest.mark.parametrize("name", FILES)
def test_a_question_with_an_unknown_field_is_refused(name):
    assert json.loads(ask(adapter(name), "plan", question(name) | {"oops": 1}))["refuse"]["field"] == "oops"


def test_an_adapter_is_mounted_and_a_split_model_starts_at_its_first_file():
    (role,) = json.loads(ask(adapter("mlx"), "plan", question("mlx", lora=LORA)))["ok"]["launch"]["roles"]
    assert role["mounts"] == {"weights": "w", "lora": "l"}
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
