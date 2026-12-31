"""What the backend `modal` promises when things go wrong between it and Modal. Nothing here reaches Modal."""

import hashlib
import importlib.util
import io
import json
import pathlib
import re
import signal
import subprocess
import sys
import time
import types

import pytest
from fakes import cloud

PROGRAM = pathlib.Path(__file__).parents[1] / "modal.py"
PLACE = {"backend": "modal", "gpus": 0, "max_seconds": 100}


class Died(BaseException):
    """The process of the backend was killed."""


def die():
    raise Died


def spent(seconds):
    """What two cores and 4 GiB cost in that time."""
    return -(-seconds * (2 * 3942 + 4 * 667) // 100)


def order(key="k", place=None, launch=None, **role):
    role = {"name": "main", "argv": ["serve", "{host}", "{port:http}", "{mount:in}", "{out}"], **role}
    launch = {"grace_s": 5, "roles": [role]} | (launch or {})
    return {"key": key, "launch": launch, "place": PLACE | (place or {}), "paths": {}}


@pytest.fixture
def modal(monkeypatch, capsys, tmp_path_factory):
    """A Modal in memory, and `ask`, which starts the backend anew for one question."""
    fake, program = cloud.Cloud(), tmp_path_factory.mktemp("adapters") / "modal.py"
    program.write_bytes(PROGRAM.read_bytes())
    impl = types.SimpleNamespace(SandboxImplV1=type("SandboxImplV1", (), {}))
    names = {"modal": fake, "modal.exception": fake.exception, "modal.sandbox._impl_v1": impl}
    names["grpclib.exceptions"] = types.SimpleNamespace(StreamTerminatedError=cloud.StreamTerminatedError)
    for name, module in names.items():
        monkeypatch.setitem(sys.modules, name, module)
    monkeypatch.setenv("MODAL_SANDBOX_V2", "1")
    monkeypatch.setenv("MODAL_IMAGE_BUILDER_VERSION", "")

    def ask(op, **asked):
        spec = importlib.util.spec_from_file_location("backend", program)
        backend = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(backend)
        backend.time = types.SimpleNamespace(time=lambda: fake.now, sleep=fake.sleep)
        backend.signal = types.SimpleNamespace(alarm=lambda _: None)
        monkeypatch.setattr(sys, "stdin", io.StringIO(json.dumps({"v": 1, "op": op, "in": asked})))
        capsys.readouterr()
        try:
            backend.main()
        except SystemExit as end:
            if end.code:
                return f"failed: {end.code}"
        (answer,) = json.loads(capsys.readouterr().out).items()
        return answer[1] if answer[0] == "ok" else answer[1]["code"]

    fake.ask = ask
    return fake


def told(modal):
    return [sandbox.told for sandbox in modal.sandboxes]


def running(modal, **asked):
    """The sandbox of a launch that runs."""
    modal.ask("submit", **order(**asked))
    modal.sandboxes[-1].become("running")
    return modal.sandboxes[-1]


@pytest.mark.parametrize("moment", ["put", "create"])
def test_of_two_who_submit_at_once_one_makes_a_sandbox_and_both_name_the_launch(modal, moment):
    other = []
    modal.on[moment] = lambda: other.append(modal.ask("submit", **order()))
    assert modal.ask("submit", **order()) == "k" == other[0]
    assert (len(modal.sandboxes), set(told(modal)[0])) == (1, {"go\n"})


@pytest.mark.parametrize("last_word", ["create", "put"])
def test_a_submitter_that_died_before_it_said_what_it_made_may_have_cost_the_wait_and_nothing_starts(modal, last_word):
    def dies_at_its_next(what):
        return lambda: modal.on.update({what: die})

    modal.on = {"create": die} if last_word == "create" else {"create": dies_at_its_next("put")}
    with pytest.raises(Died):
        modal.ask("submit", **order())
    assert modal.ask("submit", **order()) == "k"
    assert modal.ask("find", key="k") == ["k"]
    assert modal.ask("observe", handle="k")["phase"] == "starting"
    assert (modal.ask("logs", handle="k", bytes=9), len(modal.sandboxes)) == ("", last_word == "put")
    modal.now += 60
    seen = modal.ask("observe", handle="k")
    assert (seen["phase"], seen["usd_micro"]) == ("lost", spent(60))
    assert modal.ask("submit", **order()) == "k"
    assert told(modal) == [[]] * len(modal.sandboxes)
    if modal.sandboxes:
        assert "timeout 60 head -n 1" in modal.sandboxes[0].argv[2]


@pytest.mark.parametrize("clock", [0, -5])
def test_a_stop_while_the_sandbox_is_made_ends_it_whatever_the_clock_of_the_stop_says(modal, tmp_path, clock):
    seen = []

    def stops():
        modal.now += clock
        assert modal.ask("stop", handle="k") is None
        seen.append(modal.ask("observe", handle="k")["phase"])
        modal.now -= clock

    modal.on["create"] = stops
    assert modal.ask("submit", **order()) == "k"
    assert [(sandbox.state, sandbox.told) for sandbox in modal.sandboxes] == [("terminated", [])]
    assert [*seen, modal.ask("observe", handle="k")["phase"]] == ["lost", "lost"]
    assert modal.ask("fetch", handle="k", into=str(tmp_path / "none")) is None


def test_a_stop_ends_the_sandbox_that_is_written_down_just_before_it_decides(modal):
    modal.on["create"] = die
    with pytest.raises(Died):
        modal.ask("submit", **order())
    sandbox = modal.create(volumes={})
    modal.on["put"] = lambda: modal.dict("stack-launches").update({"k/box": {"id": sandbox.object_id}})
    assert modal.ask("stop", handle="k") is None
    assert sandbox.state == "terminated"


@pytest.mark.parametrize("somebody_looks", [True, False])
def test_a_sandbox_that_comes_too_late_starts_nothing_whether_or_not_anyone_looked(modal, somebody_looks):
    def slow():
        modal.now += 60
        assert not somebody_looks or modal.ask("observe", handle="k")["phase"] == "lost"

    modal.on["create"] = slow
    assert modal.ask("submit", **order()) == "k"
    assert modal.ask("observe", handle="k")["phase"] == "lost"
    assert [(sandbox.state, sandbox.told) for sandbox in modal.sandboxes] == [("terminated", [])]


def test_what_modal_refuses_is_the_reason_why_the_launch_is_lost(modal):
    def refuses():
        raise cloud.ResourceExhaustedError("the limit of this workspace is reached")

    began, modal.on["create"] = modal.now, refuses
    assert modal.ask("submit", **order()) == "k"
    seen = modal.ask("observe", handle="k")
    assert seen["reason"] == "ResourceExhaustedError: the limit of this workspace is reached"
    assert (modal.sandboxes, modal.now) == ([], began)


def failing(modal, moments, error):
    """Each of these moments fails, one after the other. What did not fail yet is in the list that it returns."""
    left = list(moments)

    def fails():
        left.pop(0)
        modal.on.update({left[0]: fails} if left else {})
        raise error

    modal.on[left[0]] = fails
    return left


UNCLEAR = [getattr(cloud, f"{name}Error") for name in ("AlreadyExists", "Connection", "Internal", "Service", "Timeout")]


@pytest.mark.parametrize("error", [*UNCLEAR, cloud.StreamTerminatedError, AttributeError, OSError])
@pytest.mark.parametrize("lost", [["created"], ["created", "named"], ["created", *["named"] * 4]])
def test_a_launch_whose_answer_was_lost_goes_on_with_the_sandbox_that_was_made(modal, error, lost):
    left = failing(modal, lost, error("the connection was lost before the reply came"))
    assert modal.ask("submit", **order()) == "k"
    assert (left, told(modal)) == ([], [["go\n"]])
    modal.sandboxes[0].become("running")
    assert modal.ask("observe", handle="k")["generation"] == modal.sandboxes[0].object_id


@pytest.mark.parametrize("moment, made", [("create", 0), ("created", 1)])
def test_modal_is_asked_for_one_sandbox_only_and_a_launch_without_an_answer_is_lost(modal, moment, made):
    began = modal.now
    left = failing(modal, [moment, *["named"] * 5, "create", "named"], cloud.ConnectionError("no route"))
    assert modal.ask("submit", **order()) == "k"
    assert (left, modal.now - began, told(modal)) == (["create", "named"], 15, [[]] * made)
    seen = modal.ask("observe", handle="k")
    assert (seen["phase"], seen["reason"], seen["usd_micro"]) == ("lost", "ConnectionError: no route", spent(60))


def test_a_sandbox_that_ended_before_it_was_found_is_not_made_again(modal):
    def ends():
        modal.sandboxes[0].become("terminated", "preempted")
        raise cloud.ConnectionError("no route")

    modal.on["created"] = ends
    assert modal.ask("submit", **order()) == "k"
    assert (modal.ask("observe", handle="k")["phase"], told(modal)) == ("lost", [[]])


def test_a_stop_ends_a_sandbox_whose_answer_never_came(modal):
    failing(modal, ["created", *["named"] * 5], cloud.ConnectionError("no route"))
    modal.ask("submit", **order())
    failing(modal, ["named"], cloud.ConnectionError("no route"))
    assert modal.ask("stop", handle="k") == "failed: ConnectionError: no route"
    assert modal.sandboxes[0].state == "created"
    assert modal.ask("stop", handle="k") is None
    assert modal.sandboxes[0].state == "terminated"
    assert modal.ask("stop", handle="k") is None


def test_a_stop_while_a_lost_answer_is_looked_for_ends_the_sandbox(modal):
    def fails():
        modal.on["named"] = lambda: modal.ask("stop", handle="k")
        raise cloud.ConnectionError("no route")

    modal.on["created"] = fails
    assert modal.ask("submit", **order()) == "k"
    assert [(sandbox.state, sandbox.told) for sandbox in modal.sandboxes] == [("terminated", [])]
    assert modal.ask("observe", handle="k")["phase"] == "lost"


@pytest.mark.parametrize("moment", ["create", "created"])
def test_a_launch_of_a_stack_that_gave_no_names_can_be_stopped(modal, moment):
    modal.on[moment] = die
    with pytest.raises(Died):
        modal.ask("submit", **order())
    modal.dict("stack-launches")["k"].pop("name")
    assert [modal.ask("stop", handle="k") for _ in range(2)] == [None, None]
    assert modal.ask("observe", handle="k")["phase"] == "lost"


def test_each_launch_has_a_name_of_its_own_that_modal_takes(modal):
    for key in ("k", "a/b", "l" * 90):
        assert modal.ask("submit", **order(key, argv=["true"])) == key
    names = {sandbox.asked["name"] for sandbox in modal.sandboxes}
    assert len(names) == 3 and all(re.fullmatch(r"stack-[0-9a-f]{16}", name) for name in names)


def test_another_login_or_environment_says_nothing_about_a_launch(modal):
    running(modal)
    modal.environment = "other"
    for op, asked in [
        ("submit", order()),
        ("find", {"key": "k"}),
        ("observe", {"handle": "k"}),
        ("stop", {"handle": "k"}),
    ]:
        assert "another login or environment" in modal.ask(op, **asked)
    modal.environment = "main"
    assert modal.ask("find", key="k") == ["k"]
    assert len(modal.sandboxes) == 1


@pytest.mark.parametrize("next_one", [("submit", order()), ("observe", {"handle": "k"})])
def test_who_comes_after_a_submitter_that_died_before_its_go_gives_it(modal, monkeypatch, next_one):
    with monkeypatch.context() as patch:
        patch.setattr(cloud.Stream, "drain", lambda _: die())
        with pytest.raises(Died):
            modal.ask("submit", **order())
    modal.sandboxes[0].become("running")
    assert told(modal) == [[]]
    modal.ask(next_one[0], **next_one[1])
    assert told(modal) == [["go\n"]]


def test_a_key_that_was_not_found_can_never_start_anything_not_even_by_a_slow_submit(modal):
    found = []
    modal.on["put"] = lambda: found.append(modal.ask("find", key="k"))
    assert modal.ask("submit", **order()) == "conflict"
    assert found == [[]]
    assert modal.ask("submit", **order()) == "conflict"
    assert modal.ask("find", key="k") == []
    assert modal.sandboxes == []


def test_another_order_under_a_key_is_a_conflict_and_the_same_one_is_found_even_when_it_has_ended(modal):
    sandbox = running(modal)
    assert modal.ask("submit", **order(place={"max_seconds": 99})) == "conflict"
    sandbox.become("terminated", "exited", 0)
    assert modal.ask("submit", **order()) == "k"
    assert modal.ask("find", key="k") == ["k"]
    assert len(modal.sandboxes) == 1


@pytest.mark.parametrize("op", ["observe", "stop", "logs"])
def test_an_answer_that_modal_cannot_give_is_a_failure_and_no_end(modal, op):
    running(modal)

    def unreachable():
        raise cloud.ConnectionError("no route")

    modal.on = {"status": unreachable}
    assert modal.ask(op, handle="k", bytes=1) == "failed: ConnectionError: no route"


def test_a_stop_counts_only_when_modal_says_that_the_sandbox_has_terminated(modal, monkeypatch):
    sandbox = running(modal)
    with monkeypatch.context() as patch:
        patch.setattr(cloud.Sandbox, "terminate", lambda *_, **__: None)
        assert modal.ask("stop", handle="k") == "failed: Modal says that k is running"
    assert modal.ask("stop", handle="k") is None
    assert modal.ask("observe", handle="k")["reason"] == "stopped"
    sandbox.become("terminated", "timeout", 130)
    assert modal.ask("stop", handle="k") is None


def test_a_sandbox_that_modal_has_forgotten_is_lost_and_may_have_cost_all_that_was_allowed(modal):
    running(modal).forgotten = True
    quote = modal.ask("quote", launch=order()["launch"], place=PLACE)
    assert modal.ask("observe", handle="k") == {"phase": "lost", "usd_micro": quote}
    assert modal.ask("stop", handle="k") is None
    assert modal.ask("submit", **order()) == "k"


def test_waiting_costs_nothing_and_a_running_program_costs_its_time(modal):
    modal.ask("submit", **order(ports=["http"]))
    (sandbox,) = modal.sandboxes
    for state, phase in [("created", "queued"), ("scheduled", "starting")]:
        sandbox.become(state)
        modal.now += 500
        assert modal.ask("observe", handle="k") == {"phase": phase, "reason": state, "usd_micro": 0}
    sandbox.become("running")
    modal.now += 10
    seen = {"phase": "running", "device": "cpu", "generation": "sb-0", "urls": {"http": "https://sb-0-8000.example"}}
    assert modal.ask("observe", handle="k") == seen | {"usd_micro": spent(10)}
    modal.now += 10_000
    quote = modal.ask("quote", launch=order()["launch"], place=PLACE)
    assert modal.ask("observe", handle="k") == seen | {"usd_micro": quote}


@pytest.mark.parametrize(
    ("seconds", "ended", "seen"),
    [
        (3, ("exited", 0), {"exit": 0, "reason": "exit 0"}),
        (110, ("failed", 124), {"exit": 124, "reason": "exit 124"}),
        (110, ("failed", 137), {"exit": 137, "reason": "exit 137"}),
        (99, ("failed", 124, None, "sent TERM"), {"reason": "time_limit"}),
        (99, ("failed", 137, None, "sent TERM"), {"reason": "time_limit"}),
        (165, ("timeout", 130, None, "sent INT"), {"reason": "timeout"}),
        (3, ("user_terminated", 130, None, "sent INT"), {"reason": "stopped"}),
        (3, ("preempted", None, "the machine is needed"), {"reason": "preempted: the machine is needed"}),
    ],
)
def test_an_end_says_why(modal, seconds, ended, seen):
    sandbox = running(modal)
    modal.ask("observe", handle="k")
    modal.volumes["stack-out"].files["/k/limit"] = "".join(ended[3:]).encode()
    modal.now += seconds
    sandbox.become("terminated", *ended[:3])
    last = modal.ask("observe", handle="k")
    assert (last.pop("usd_micro"), last.pop("seconds")) == (spent(seconds), seconds)
    assert last == seen | {"phase": "ended", "device": "cpu", "generation": "sb-0"}


def held(modal, run, limit, grace, *argv, output=False):
    """What Modal would run for this program, on this machine, with `run` as its directory and `out` in it for its files."""
    (run / "out").mkdir()
    env = {"OUT": "{out}"} if output else {}
    modal.ask("submit", **order(place={"max_seconds": limit}, launch={"grace_s": grace}, argv=argv, env=env))
    argv = [arg.replace("/stack/run", str(run)).replace("/stack/out", f"{run}/out") for arg in modal.sandboxes[-1].argv]
    program = subprocess.Popen(argv, stdin=subprocess.PIPE, text=True)
    program.stdin.write("go\n")
    program.stdin.close()
    return program


@pytest.mark.parametrize(
    ("limit", "grace", "script", "code", "limited", "log"),
    [
        (9, 9, "cat; echo out; echo err >&2; exit 124", 124, False, "out\nerr\n"),
        (9, 9, "kill -KILL $$", 137, False, ""),
        (9, 9, "echo out", 0, False, "out\n"),
        (0.3, 9, "trap 'echo bye; exit 5' TERM; echo on; while :; do sleep 0.01; done", 124, True, "bye\n"),
        (0.3, 0, "trap '' TERM; while :; do sleep 0.01; done", 137, True, ""),
    ],
)
@pytest.mark.parametrize("output", [False, True])
def test_the_sandbox_writes_down_that_the_time_limit_ended_its_program(
    modal, tmp_path, limit, grace, script, code, limited, log, output
):
    ended = held(modal, tmp_path, limit, grace, "sh", "-c", script, output=output).wait(timeout=5)
    assert (ended % 256 if ended >= 0 else 128 - ended) == code
    assert ((tmp_path / "limit").stat().st_size > 0) == limited
    assert log in (tmp_path / "log").read_text()
    assert (tmp_path / "made").exists() == (output and code == 0)


@pytest.mark.parametrize("output", [False, True])
def test_a_program_that_is_named_like_a_command_of_the_shell_is_what_runs(modal, monkeypatch, tmp_path, output):
    (tmp_path / "test").write_text("#!/bin/sh\nexit 7\n")
    (tmp_path / "test").chmod(0o755)
    monkeypatch.setenv("PATH", str(tmp_path), prepend=":")
    assert held(modal, tmp_path, 9, 9, "test", "-n", "x", output=output).wait(timeout=5) == 7


@pytest.mark.parametrize("output", [False, True])
def test_a_program_that_is_stopped_has_its_grace(modal, tmp_path, output):
    script = "trap 'sleep 0.1; echo bye; exit 5' TERM; echo on; while :; do sleep 0.01; done"
    program, until = held(modal, tmp_path, 9, 9, "sh", "-c", script, output=output), time.monotonic() + 5
    while not (tmp_path / "log").exists() or not (tmp_path / "log").read_text():
        assert time.monotonic() < until
    program.send_signal(signal.SIGTERM)
    assert program.wait(timeout=5) == 5
    assert (tmp_path / "log").read_text().endswith("bye\n")


@pytest.mark.parametrize("what", ["tunnels", "exec"])
def test_a_program_that_ends_while_it_is_looked_at_has_ended(modal, what):
    sandbox = running(modal, ports=["http"], place={"gpus": 1})

    def end():
        sandbox.become("terminated", "exited", 7)
        raise cloud.NotFoundError("it has finished")

    modal.on[what] = end
    assert modal.ask("observe", handle="k")["exit"] == 7


@pytest.mark.parametrize(
    ("asked", "cards", "got"),
    [
        (None, "Tesla L4\n", "L4"),
        ("T4", "Tesla T4\n", "T4"),
        ("A10", "NVIDIA A10G\n", "A10"),
        ("L40S", "NVIDIA L40S\n", "L40S"),
        ("A100-80GB", "NVIDIA A100-SXM4-80GB\nNVIDIA A100-SXM4-80GB\n", "A100-80GB"),
        ("A100-40GB", "NVIDIA A100-SXM4-80GB\n", "NVIDIA A100-SXM4-80GB"),
        ("RTX-PRO-6000", "NVIDIA RTX PRO 6000 Blackwell Server Edition\n", "RTX-PRO-6000"),
        ("H100", "NVIDIA H100 80GB HBM3\n", "H100"),
        ("H100", "NVIDIA H200\n", "NVIDIA H200"),
    ],
)
def test_the_device_is_the_card_that_the_sandbox_has(modal, asked, cards, got):
    gpus = max(1, cards.count("\n"))
    running(modal, place={"gpus": gpus} | ({"device": asked} if asked else {})).cards = cards
    assert modal.ask("observe", handle="k")["device"] == got
    assert modal.sandboxes[0].asked["gpu"] == f"{ {'H100': 'H100!', None: 'L4'}.get(asked, asked) }:{gpus}"


@pytest.mark.parametrize("cards", [1, 3])
def test_fewer_or_more_cards_than_ordered_are_not_the_device(modal, cards):
    running(modal, place={"gpus": 2, "device": "H100"}).cards = "NVIDIA H100 80GB HBM3\n" * cards
    assert modal.ask("observe", handle="k")["device"] != "H100"


@pytest.mark.parametrize("named", [{}, {"device": "L4"}])
@pytest.mark.parametrize("look", [("Tesla L4\n", 1), ("", 0)])
def test_a_program_counts_as_running_only_once_its_cards_are_known(modal, named, look):
    sandbox = running(modal, place={"gpus": 1} | named, ports=["http"])
    sandbox.cards, sandbox.look = look
    for _ in range(2):
        seen = modal.ask("observe", handle="k")
        assert (seen["phase"], seen.keys()) == ("starting", {"phase", "reason", "usd_micro"})
    sandbox.cards, sandbox.look = "Tesla L4\n", 0
    seen = modal.ask("observe", handle="k")
    assert (seen["phase"], seen["device"], len(seen["urls"])) == ("running", "L4", 1)


@pytest.mark.parametrize(
    ("change", "code"),
    [
        ({"place": {"gpus": 1, "device": "A100"}}, "no_capacity"),
        ({"place": {"gpus": 1, "device": "cpu"}}, "no_capacity"),
        ({"place": {"gpus": 0, "device": "L4"}}, "no_capacity"),
        ({"place": {"gpus": 5, "device": "A10"}}, "no_capacity"),
        ({"place": {"gpus": 9}}, "no_capacity"),
        ({"place": {"max_seconds": 86_001}}, "over_limit"),
        ({"place": {"region": "eu"}}, "unsupported"),
        ({"launch": {"grace_s": 26}}, "over_limit"),
        ({"launch": {"image": "python:3.12"}}, "unsupported"),
        ({"launch": {"roles": order()["launch"]["roles"] * 2}}, "unsupported"),
        ({"argv": []}, "unsupported"),
    ],
)
def test_what_modal_cannot_do_as_asked_is_refused_before_anything_is_made(modal, change, code):
    asked = order(**change)
    assert modal.ask("quote", launch=asked["launch"], place=asked["place"]) == code
    assert modal.ask("submit", **asked) == code
    assert modal.sandboxes == []


def test_the_quote_is_the_price_of_the_longest_time_a_sandbox_can_last(modal):
    for place, (cores, gib), of_gpus in [
        ({}, (2, 4), 0),
        ({"device": "cpu"}, (2, 4), 0),
        ({"image": "trainer@sha256:0"}, (2, 4), 0),
        ({"gpus": 1}, (2, 16), 206),
        ({"gpus": 2, "device": "H100"}, (4, 20), 2 * 1192),
        ({"gpus": 8, "device": "H100"}, (10, 44), 8 * 1192),
    ]:
        asked = order(place=place)
        modal.ask("submit", **asked)
        sandbox = modal.sandboxes.pop().asked
        modal.dicts.clear()
        assert sandbox["timeout"] == 60 + 100 + 5
        assert (sandbox["cpu"], sandbox["memory"]) == ((cores, cores), (gib * 1024, gib * 1024))
        cents = 165 * (100 * of_gpus + cores * 3942 + gib * 667)
        assert modal.ask("quote", launch=asked["launch"], place=asked["place"]) == -(-cents // 100)


def test_a_price_without_a_fraction_is_not_rounded_up(modal):
    place = PLACE | {"device": "T4", "gpus": 2, "max_seconds": 35}
    assert modal.ask("quote", launch=order()["launch"], place=place) == 100 * (2 * 150 + 20 * 6) + 15_768 + 1_340


@pytest.fixture
def model(tmp_path):
    """An artifact and its name, as `stack put` gives it."""
    (tmp_path / "model/b").mkdir(parents=True)
    (tmp_path / "model/b/\u00e9").write_bytes(b"")
    (tmp_path / "model/a").write_bytes(b"w")
    (tmp_path / "model/a").chmod(0o755)
    return tmp_path / "model", "d72fed0ad3c7754401f26a7d9615bcbef4c6d7e2c73cb3585cbbd1e09bcb8ecb"


def mounted(model, key="k"):
    return order(key, mounts={"in": model[1]}) | {"paths": {model[1]: str(model[0])}}


def volumes(modal):
    """What is stored of artifacts, whole or not."""
    return {name: volume.files for name, volume in modal.volumes.items() if name.startswith(("stack-in-", "stack-up"))}


def whole(model):
    return {f"stack-in-{model[1][:55]}": {"/a": b"w", "/b/\u00e9": b""}}


def test_an_artifact_is_uploaded_once(modal, model):
    for key in "kl":
        assert modal.ask("submit", **mounted(model, key)) == key
    assert (volumes(modal), modal.uploads) == (whole(model), 1)
    modal.volumes.clear()
    assert modal.ask("submit", **mounted(model, "m")) == "m"
    assert (volumes(modal), modal.uploads) == (whole(model), 2)


def test_an_upload_of_other_files_or_one_that_broke_off_counts_for_nothing(modal, model):
    (model[0] / "a").write_bytes(b"x")
    assert "does not hold the files" in modal.ask("submit", **mounted(model))
    modal.on["uploaded"] = die
    with pytest.raises(Died):
        modal.ask("submit", **mounted(model))
    assert (volumes(modal), modal.sandboxes) == ({}, [])
    (model[0] / "a").write_bytes(b"w")
    assert modal.ask("submit", **mounted(model)) == "k"
    assert volumes(modal) == whole(model)


@pytest.mark.parametrize("change", ["file", "name", "directory"])
def test_what_was_changed_during_the_upload_and_changed_back_does_not_count(modal, model, change):
    path, aside = {"file": model[0] / "a", "name": model[0] / "more", "directory": model[0]}[change], model[0].parent
    if change == "directory":
        path.rename(aside / "right")
        path.mkdir()
    path = path / "a" if change == "directory" else path
    path.write_bytes(b"x")

    def back():
        if change == "file":
            path.write_bytes(b"w")
        else:
            path.unlink()
        if change == "directory":
            model[0].rmdir()
            (aside / "right").rename(model[0])

    modal.on["uploaded"] = back
    said = {"name": "FileNotFoundError"}.get(change, "changed during the upload")
    assert said in modal.ask("submit", **mounted(model))
    assert (volumes(modal), modal.sandboxes) == ({}, [])
    assert modal.ask("submit", **mounted(model)) == "k"
    assert volumes(modal) == whole(model)


@pytest.mark.parametrize("nth", range(3))
def test_files_that_could_not_be_seen_for_a_moment_are_not_left_out(modal, model, monkeypatch, nth):
    look, looks = pathlib.Path.rglob, iter(range(100))

    def blind(self, pattern):
        blind = next(looks) == nth
        return (path for path in list(look(self, pattern)) if not blind or path.parent.name != "b")

    monkeypatch.setattr(pathlib.Path, "rglob", blind)
    assert "does not hold the files" in modal.ask("submit", **mounted(model))
    assert (volumes(modal), modal.sandboxes) == ({}, [])
    assert modal.ask("submit", **mounted(model)) == "k"
    assert volumes(modal) == whole(model)


def test_a_wrong_upload_does_not_touch_the_files_that_another_one_brought(modal, model):
    (model[0] / "a").write_bytes(b"x")

    def another():
        (model[0] / "a").write_bytes(b"w")
        assert modal.ask("submit", **mounted(model, "l")) == "l"

    modal.on["uploaded"] = another
    assert "changed during the upload" in modal.ask("submit", **mounted(model))
    assert (volumes(modal), len(modal.sandboxes)) == (whole(model), 1)


def test_of_two_who_upload_the_same_files_at_once_both_get_them_and_they_are_stored_once(modal, model):
    modal.on["rename"] = lambda: modal.ask("submit", **mounted(model, "l"))
    assert modal.ask("submit", **mounted(model)) == "k"
    assert (volumes(modal), len(modal.sandboxes)) == (whole(model), 2)


def test_a_sandbox_gets_what_the_launch_names_and_nothing_else(modal, model):
    path, name = model
    role = {"env": {"TOLD": "{mount:in} on {host}"}, "ports": ["http"], "mounts": {"in": name, "too": name}}
    for key, hosts in [("k", []), ("l", ["pypi.org"])]:
        asked = order(key, launch={"network": hosts, "roles": [order()["launch"]["roles"][0] | role]})
        modal.ask("submit", **asked | {"paths": {name: str(path)}})
    first, second = modal.sandboxes
    files, out, made = (modal.volumes[of] for of in [f"stack-in-{name[:55]}", "stack-out", "stack-made-k"])
    assert first.argv[3:5] == ("5", "100")
    assert first.argv[5:9] == ("sh", "-c", first.argv[7], "sh")
    assert first.argv[9:] == ("serve", "0.0.0.0", "8000", f"/stack/in/{name}", "/stack/out")
    assert first.asked["env"] == {"TOLD": f"/stack/in/{name} on 0.0.0.0"}
    assert first.asked["image"].program == []
    assert first.asked["volumes"] == {
        f"/stack/in/{name}": (files, {"read_only": True}),
        "/stack/run": (out, {"sub_path": "/k"}),
        "/stack/out": (made, {}),
    }
    assert first.asked["outbound_policy"] == ["nothing else"]
    assert second.asked["outbound_policy"] == [["pypi.org"], "nothing else"]
    expected = {"app", "name", "image", "env", "timeout", "gpu", "cpu", "memory", "volumes", "encrypted_ports"}
    assert first.asked.keys() == expected | {"outbound_policy"}


def test_what_a_running_program_wrote_is_saved_before_it_is_read(modal, tmp_path):
    sandbox = running(modal)
    files = modal.volumes["stack-made-k"].files
    assert modal.ask("logs", handle="k", bytes=9) == ""
    modal.volumes["stack-out"].files["/k/log"] = "né".encode()
    files |= {"/a": None, "/a/b": b"made", "/c": b""}
    assert modal.ask("logs", handle="k", bytes=1) == "\ufffd"
    assert modal.ask("fetch", handle="k", into=str(tmp_path / "got")) is None
    assert sandbox.synced == 3
    assert ((tmp_path / "got/a/b").read_bytes(), (tmp_path / "got/c").read_bytes()) == (b"made", b"")
    files["/link"] = pathlib.Path("a/b")
    assert "link is a link" in modal.ask("fetch", handle="k", into=str(tmp_path / "links"))


def test_a_program_that_is_about_to_end_may_fail_to_save_for_a_moment(modal):
    sandbox = running(modal)
    modal.volumes["stack-out"].files["/k/log"] = b"log"
    sandbox.unsaved = [1] * 9
    assert modal.ask("logs", handle="k", bytes=9) == "log"
    sandbox.unsaved = [1] * 99
    assert "could not be saved" in modal.ask("logs", handle="k", bytes=9)


def test_what_a_program_wrote_that_is_about_to_end_is_read_once_it_has(modal):
    sandbox = running(modal)

    def closing():
        raise cloud.ConflictError("Modal Sandbox is shutting down.")

    def ends():
        sandbox.become("terminated", "user_terminated", 130)
        modal.volumes["stack-out"].files["/k/log"] = b"the last words"

    modal.on = {"exec": closing, "sleep": ends}
    assert modal.ask("logs", handle="k", bytes=99) == "the last words"


def test_two_files_that_are_one_on_this_machine_are_no_result(modal, tmp_path):
    running(modal)
    (tmp_path / "case").touch()
    modal.volumes["stack-made-k"].files |= {"/A": b"upper", "/a": b"lower"}
    got = modal.ask("fetch", handle="k", into=str(tmp_path / "got"))
    if (tmp_path / "CASE").exists():
        assert "FileExistsError" in got
    else:
        assert {path.name for path in (tmp_path / "got").iterdir()} == {"A", "a"}


@pytest.mark.parametrize(
    ("early", "lost"),
    [
        ({"/model": bytes(5)}, []),
        ({"/model": b"whol"}, []),
        ({"/last": None}, []),
        ({"/more": b""}, []),
        ({}, [b"[0-9a-f]{64}  ./last\0"]),
        ({}, [b"end$"]),
        ({"/last": None}, [b"[0-9a-f]{64}  ./last\0", b"end$"]),
        ({"/last": None}, [b"[0-9a-f]{64}  ./last\0", b"\0end$"]),
    ],
)
def test_what_modal_does_not_give_out_as_it_was_made_is_not_taken_until_it_does(modal, tmp_path, early, lost):
    script = (
        "cd {out} && printf whole > model && mkdir 'a b' empty && printf 1 > 'a b/two\nlines' && : > '\\' && : > last"
    )
    assert held(modal, tmp_path, 9, 9, "sh", "-c", script).wait(timeout=5) == 0
    modal.sandboxes[0].become("terminated", "exited", 0)
    made, out = (tmp_path / "made").read_bytes(), tmp_path / "out"
    whole = {f"/{path.relative_to(out)}": path.read_bytes() if path.is_file() else None for path in out.rglob("*")}
    seen = made
    for part in lost:
        seen = re.sub(part, b"", seen)
    modal.volumes["stack-out"].files["/k/made"] = seen
    modal.volumes["stack-made-k"].files = whole | early
    assert "failed: what Modal gives out" in modal.ask("fetch", handle="k", into=str(tmp_path / "early"))
    modal.volumes["stack-out"].files["/k/made"] = made
    modal.volumes["stack-made-k"].files = whole
    assert modal.ask("fetch", handle="k", into=str(tmp_path / "whole")) is None
    got = {path.name: path.read_bytes() for path in (tmp_path / "whole").rglob("*") if path.is_file()}
    assert got == {"model": b"whole", "two\nlines": b"1", "\\": b"", "last": b""}


def test_that_a_job_left_nothing_is_known_only_when_its_sandbox_has_said_so(modal, tmp_path):
    assert held(modal, tmp_path, 9, 9, "true", "{out}").wait(timeout=5) == 0
    modal.sandboxes[0].become("terminated", "exited", 0)
    kept = modal.volumes["stack-out"].files
    kept["/k/made"] = b""
    assert "failed: what Modal gives out" in modal.ask("fetch", handle="k", into=str(tmp_path / "early"))
    kept["/k/made"] = (tmp_path / "made").read_bytes()
    assert modal.ask("fetch", handle="k", into=str(tmp_path / "whole")) is None


def test_what_a_program_left_that_ended_badly_is_given_out_without_hashes(modal, tmp_path):
    running(modal).become("terminated", "failed", 124)
    modal.volumes["stack-made-k"].files["/state"] = b"1"
    assert "failed: " in modal.ask("fetch", handle="k", into=str(tmp_path / "early"))
    modal.volumes["stack-out"].files["/k/log"] = b""
    assert modal.ask("fetch", handle="k", into=str(tmp_path / "got")) is None
    assert (tmp_path / "got/state").read_bytes() == b"1"


def left(modal, model, change=()):
    """Launch `k` has made the files of `model`, with a `change` that nobody here has seen."""
    running(modal).become("terminated", "exited", 0)
    hashes = [f"{hashlib.sha256(data).hexdigest()}  ./{name}\0" for name, data in {"a": b"w", "b/\u00e9": b""}.items()]
    modal.volumes["stack-out"].files["/k/made"] = "".join(hashes).encode() + b"end"
    modal.volumes["stack-made-k"].files |= {"/a": b"w", "/b": None, "/b/\u00e9": b""} | dict(change)
    files = [{"path": "a", "size": 1, "exec": False}, {"path": "b/\u00e9", "size": 0, "exec": False}]
    return {"handle": "k", "artifact": model[1], "files": files}


def test_what_a_job_left_is_the_input_of_the_next_without_an_upload_and_can_still_be_fetched(modal, model, tmp_path):
    asked = left(modal, model)
    for _ in range(2):
        assert modal.ask("keep", **asked) is None
    assert modal.ask("submit", **mounted(model, "l")) == "l"
    first, second = (sandbox.asked["volumes"] for sandbox in modal.sandboxes)
    assert second[f"/stack/in/{model[1]}"] == (first["/stack/out"][0], {"read_only": True})
    assert modal.uploads == 0
    assert modal.ask("fetch", handle="k", into=str(tmp_path / "again")) is None
    assert (tmp_path / "again/a").read_bytes() == b"w"


def test_what_a_launch_brought_from_the_hub_is_an_input_that_is_nowhere_on_this_machine(modal, model):
    asked, hosts = left(modal, model), ["huggingface.co", "*.hf.co"]
    assert modal.ask("holds", artifact=model[1]) is False
    assert modal.ask("keep", **asked) is None
    assert modal.ask("holds", artifact=model[1]) is True
    assert modal.ask("submit", **mounted((pathlib.Path("/nowhere"), model[1]), "l")) == "l"
    assert modal.uploads == 0
    modal.ask("submit", **order("m", launch={"network": hosts}))
    policies = [sandbox.asked["outbound_policy"] for sandbox in modal.sandboxes[1:]]
    del modal.volumes[f"stack-in-{model[1][:55]}"]
    assert modal.ask("keep", **asked) == "conflict", "it was lost since, and is not there because it once was"
    assert policies == [["nothing else"], [hosts, "nothing else"]], "only what brings files has a network"


@pytest.mark.parametrize("change", [{"/a": b"longer"}, {"/more": b""}])
def test_what_is_not_what_was_fetched_does_not_get_the_name(modal, model, change):
    assert "did not leave the files" in modal.ask("keep", **left(modal, model, change))
    assert modal.ask("submit", **mounted(model, "l")) == "l"
    assert (volumes(modal), modal.uploads) == (whole(model), 1)


def test_what_a_program_may_still_write_to_does_not_get_a_name(modal, model):
    asked = left(modal, model)
    modal.sandboxes[0].become("terminating")
    assert "did not leave the files" in modal.ask("keep", **asked)
    assert volumes(modal) == {}


def test_what_was_uploaded_before_stays_when_a_job_makes_the_same(modal, model):
    modal.ask("submit", **mounted(model, "l"))
    assert modal.ask("keep", **left(modal, model)) is None
    assert (volumes(modal), "stack-made-k" in modal.volumes) == (whole(model), True)


def test_only_a_launch_that_names_its_output_gets_a_volume_for_it(modal, tmp_path):
    modal.ask("submit", **order(argv=["serve"]))
    modal.sandboxes[0].become("terminated", "exited", 0)
    assert modal.ask("fetch", handle="k", into=str(tmp_path / "none")) is None
    assert list(modal.volumes) == ["stack-out"]


def test_a_wait_that_ends_without_a_machine_costs_nothing(modal):
    modal.ask("submit", **order())
    modal.now += 1260
    modal.sandboxes[0].become("terminated", "scheduling_timeout", None, "no capacity")
    seen = modal.ask("observe", handle="k")
    assert (seen["phase"], seen["reason"], seen["usd_micro"]) == ("ended", "scheduling_timeout: no capacity", 0)


def test_what_is_stopped_while_it_waits_costs_nothing_unless_it_was_seen_to_run(modal):
    modal.ask("submit", **order())
    modal.now += 600
    assert modal.ask("stop", handle="k") is None
    seen = modal.ask("observe", handle="k")
    assert (seen["phase"], seen["reason"], seen["usd_micro"]) == ("ended", "stopped", 0)
    sandbox = running(modal, key="l")
    modal.ask("observe", handle="l")
    modal.now += 50
    sandbox.become("terminated", "user_terminated")
    assert modal.ask("observe", handle="l")["usd_micro"] == spent(50)


@pytest.mark.parametrize("ended", [("user_terminated", 130), ("user_terminated", 0), ("preempted", None)])
def test_a_program_that_nobody_saw_may_have_run_since_its_submit(modal, ended):
    modal.ask("submit", **order())
    modal.now += 50
    modal.sandboxes[0].become("terminated", *ended)
    seen = modal.ask("observe", handle="k")
    assert (seen["phase"], seen["device"], seen["usd_micro"]) == ("ended", None, spent(50))
    assert seen["seconds"] == 50, "the time that it is charged for"


def test_a_start_counts_no_longer_than_it_is_charged_for(modal):
    modal.ask("submit", **order(launch={"grace_s": 10}))
    modal.now += 300
    modal.sandboxes[0].become("running")
    modal.now += 5
    modal.sandboxes[0].become("terminated", "preempted")
    seen = modal.ask("observe", handle="k")
    assert (seen["usd_micro"], seen["seconds"]) == (spent(170), 170)


def test_a_program_without_grace_is_killed_at_its_limit(modal):
    modal.ask("submit", **order(launch={"grace_s": 0}))
    assert modal.sandboxes[0].argv[3:5] == ("0.01", "100")


def test_only_a_program_that_never_started_may_have_written_nothing_at_all(modal, tmp_path):
    modal.ask("submit", **order())
    assert modal.ask("fetch", handle="k", into=str(tmp_path / "none")) is None
    assert list((tmp_path / "none").iterdir()) == []
    assert modal.ask("logs", handle="k", bytes=9) == ""
    modal.sandboxes[0].become("terminated", "exited", 0)
    assert modal.ask("fetch", handle="k", into=str(tmp_path / "lost")).startswith("failed: FileNotFoundError")
    assert modal.ask("logs", handle="k", bytes=9).startswith("failed: FileNotFoundError")


def test_what_it_can_do_is_known_without_modals_client(tmp_path):
    program = tmp_path / "backend.py"
    program.write_bytes(PROGRAM.read_bytes())
    for question, answer in [({"op": "describe", "in": {}}, "ok"), ({"op": "dance", "in": {}}, "refuse")]:
        ran = subprocess.run(
            [sys.executable, "-I", program], input=json.dumps(question), capture_output=True, text=True, check=True
        )
        assert list(json.loads(ran.stdout)) == [answer], ran.stderr
