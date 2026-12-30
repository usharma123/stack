"""The fakes keep the contracts they are used to test."""

import json
import pathlib
import subprocess
import sys
import time

import pytest

FAKES = pathlib.Path(__file__).parent / "fakes"


def ask(program, op, asked, *args):
    question = json.dumps({"v": 1, "op": op, "in": asked})
    command = [sys.executable, FAKES / program, *args]
    ran = subprocess.run(command, input=question, capture_output=True, text=True, check=False, timeout=10)
    return json.loads(ran.stdout) if ran.returncode == 0 else ran.stderr


def order(tmp_path, device="fake", seconds=30, fault="none"):
    weights = tmp_path / "weights"
    weights.write_text("1000")
    recipe = {"weights": "w", "engine": {"adapter": "fake", "options": {"fault": fault}}}
    plan = ask("engine.py", "plan", {"recipe": recipe, "place": {"backend": "fake"}})["ok"]
    place = {"backend": "fake", "device": device, "max_seconds": seconds}
    return {
        "key": "k1",
        "launch": plan["launch"],
        "place": place,
        "paths": {"w": str(weights)},
    }, plan


def wait(what):
    end = time.time() + 10
    while not (found := what()):
        assert time.time() < end, "it never came"
        time.sleep(0.05)
    return found


def until(tmp_path, handle, phase):
    def seen():
        now = ask("backend.py", "observe", {"handle": handle}, tmp_path / "b")["ok"]
        return now if now["phase"] == phase else None

    return wait(seen)


@pytest.fixture
def started(tmp_path):
    asked, plan = order(tmp_path)
    handle = ask("backend.py", "submit", asked, tmp_path / "b")["ok"]
    yield tmp_path, asked, plan, handle
    assert ask("backend.py", "stop", {"handle": handle}, tmp_path / "b") == {"ok": None}


def test_an_engine_is_started_once_and_answers(started):
    tmp_path, asked, plan, handle = started
    seen = until(tmp_path, handle, "running")
    assert ask("backend.py", "submit", asked, tmp_path / "b") == {"ok": handle}
    other = asked | {"place": asked["place"] | {"max_seconds": 1}}
    assert ask("backend.py", "submit", other, tmp_path / "b")["refuse"]["code"] == "conflict"
    assert ask("backend.py", "find", {"key": "k1"}, tmp_path / "b") == {"ok": [handle]}
    reach = {"url": seen["urls"]["http"], "request": plan["request"]}
    wait(lambda: ask("engine.py", "probe", reach)["ok"])
    identity = ask("engine.py", "identity", reach)["ok"]
    assert identity["mutable"] is False
    assert plan["expect"].items() <= identity["record"].items()


def test_a_lost_reply_is_found_and_a_lost_request_is_not(tmp_path):
    asked, _ = order(tmp_path, "loses_reply")
    assert isinstance(ask("backend.py", "submit", asked, tmp_path / "b"), str)
    (handle,) = ask("backend.py", "find", {"key": "k1"}, tmp_path / "b")["ok"]
    ask("backend.py", "stop", {"handle": handle}, tmp_path / "b")
    assert until(tmp_path, handle, "ended")["reason"] == "stopped"
    asked, _ = order(tmp_path, "loses_request")
    assert isinstance(ask("backend.py", "submit", asked | {"key": "k2"}, tmp_path / "b"), str)
    assert ask("backend.py", "find", {"key": "k2"}, tmp_path / "b") == {"ok": []}


def test_a_program_ends_at_its_time_limit_and_a_bad_option_starts_nothing(tmp_path):
    asked, _ = order(tmp_path, seconds=1)
    handle = ask("backend.py", "submit", asked, tmp_path / "b")["ok"]
    assert until(tmp_path, handle, "ended")["reason"] == "time_limit"
    recipe = {"weights": "w", "engine": {"adapter": "fake", "options": {"ctxx": 1}}}
    assert ask("engine.py", "plan", {"recipe": recipe})["refuse"]["code"] == "unknown_option"
