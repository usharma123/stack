#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = ["modal==1.7.1"]
# [tool.uv]
# exclude-newer = "2026-12-29T00:00:00Z"
# ///
"""The backend `modal`: each launch is one Sandbox of Modal, on a CPU or on rented GPUs.

As an adapter it follows docs/DESIGN.md. All it knows is at Modal, so any machine with the same login can go on:

| | |
|---|---|
| Dict `stack-launches` | under the key of a launch what was ordered and the name of its sandbox, or `{}` if it was given up |
| | under `<key>/box` the `id` of its sandbox, or `why` it gets none; under `<key>/ran` how it was first seen to run |
| Volume `stack-in-<artifact>` | the files of one artifact. It has this name only once it is whole, and nobody writes to it then |
| Volume `stack-out` | in `<key>/` the `log` of a launch, in `limit` what ended it if its time was over, and in `made` the hashes of its files |
| Volume `stack-made-<key>` | what a launch wrote to `{out}`, if it names that. `keep` renames it to `stack-in-<artifact>` |

Only who wrote a launch down makes a sandbox for it. That one starts nothing until it is told to go, and it is told once it is written down too.
"""

import contextlib
import functools
import hashlib
import json
import math
import os
import pathlib
import re
import secrets
import signal
import sys
import time

GPUS = {"L4": 206, "T4": 150, "A10": 275, "L40S": 553, "A100-40GB": 608, "A100-80GB": 747}
GPUS |= {"RTX-PRO-6000": 942, "H100": 1192, "H200": 1386, "B200": 2081}
"""Millionths of a dollar per second, as read on modal.com/pricing on 2026-12-29."""
CORE, GIB = 3942, 667
"""For one of each, in hundredths of that."""
WAIT_S, MOST_SECONDS, MOST_GRACE_S = 60, 86_000, 25
IMAGE = "python@sha256:6a5147c10864953ec4f0bfb231392018cf6eef451f6226a1355f8009864d4a31"
"""python:3.12 of 2026-12-29. The build of llama.cpp needs a library that the slim one does not have."""
RUN, OUT, PORT = "/stack/run", "/stack/out", 8000
HOLD = f"""exec > {RUN}/log 2>&1 || exit 1
[ "$(timeout {WAIT_S} head -n 1)" = go ] || {{ echo "nobody told it to go"; exit 1; }}
exec timeout -v -k "$0" "$@" < /dev/null 2> {RUN}/limit"""
"""Only `timeout` itself writes to `limit`, and only when it ends the program. What the program prints goes to the log."""
ONLY_RUN = 'exec "$@" 2>&1'
RUN_AND_HASH = f"""exec 2>&1; trap : INT TERM; (exec "$@") || exit
cd {OUT} && find . -type f -exec sha256sum -z {{}} + > {RUN}/made && printf end >> {RUN}/made"""
"""For a program that has an output. If it ends well, `made` gets the hash of each file that it left, and `end` after the last.
A signal reaches the program, and the shell waits until it has ended."""


def refuse(code, field, why):
    print(json.dumps({"refuse": {"code": code, "why": why, "field": field}}))
    sys.exit()


def rate(place):
    """What a launch costs in a second, in hundredths of a millionth of a dollar. It cannot use more than it asks for."""
    (cores, gib), gpus = size(place), place.get("gpus", 1)
    return cores * CORE + gib * GIB + (gpus and 100 * gpus * GPUS[place.get("device") or "L4"])


def price(place, seconds):
    return math.ceil(rate(place) * seconds / 100)


def size(place):
    """The cores and GiB of a machine. On several GPUs an engine has a process for each, which keeps a core busy and holds up
    to 3 GB, and two more. One GPU was not faster with 4 cores."""
    gpus = place.get("gpus", 1)
    return (gpus + 2 if gpus > 1 else 2), (12 + 4 * gpus if gpus else 4)


def quote(launch, place):
    gpus, device = place.get("gpus", 1), place.get("device")
    one = len(launch["roles"]) == 1 and launch["roles"][0]["argv"]
    known = launch.keys() <= {"image", "network", "grace_s", "roles"}
    known = known and place.keys() <= {"backend", "device", "gpus", "image", "max_seconds"}
    long = place["max_seconds"] > MOST_SECONDS or launch["grace_s"] > MOST_GRACE_S
    wrong = [
        (not one, "unsupported", "launch.roles", "a launch on Modal is one program"),
        (not known, "unsupported", "launch", "the launch or the place has a field that this backend does not know"),
        ("@sha256:" not in launch.get("image", IMAGE), "unsupported", "launch.image", "name the image by its digest"),
        (gpus and device not in [None, *GPUS], "no_capacity", "place.device", f"Modal has {', '.join(GPUS)}"),
        (not gpus and device not in [None, "cpu"], "no_capacity", "place.device", "without a GPU the device is cpu"),
        (gpus > (4 if device == "A10" else 8), "no_capacity", "place.gpus", "Modal has not so many in one machine"),
        (long, "over_limit", "place.max_seconds", f"at most {MOST_SECONDS} seconds and {MOST_GRACE_S} to end in"),
    ]
    for applies, code, field, why in wrong:
        if applies:
            refuse(code, field, why)
    return price(place, WAIT_S + place["max_seconds"] + launch["grace_s"])


@functools.cache
def launches():
    return modal.Dict.from_name("stack-launches", create_if_missing=True)


def written():
    return modal.Volume.from_name("stack-out", create_if_missing=True, version=2)


def same_account():
    """In another workspace or environment nothing is known of a launch, so a project keeps to the one it began in."""
    mark, here = pathlib.Path(__file__).with_name("modal.account"), launches().hydrate().object_id
    with contextlib.suppress(FileExistsError):
        mark.symlink_to(here)
    if mark.readlink().name != here:
        sys.exit(
            f"this project uses another login or environment of Modal. If no run is open, delete {mark} to change it"
        )


def box(key, entry, made=None):
    """The sandbox of a launch, or why it gets none. The first word counts, and it may be `made`. Who looks at the clock
    `WAIT_S` after the launch was written down can only say that it gets none, even who comes with its sandbox."""
    if not (said := launches().get(f"{key}/box")):
        if time.time() >= entry["at"] + WAIT_S:
            made = {"why": f"it had no sandbox after {WAIT_S} seconds"}
        if made:
            launches().put(f"{key}/box", made, skip_if_exists=True)
            said = launches().get(f"{key}/box")
    return said or {}


def known(key, made=None):
    """A launch, its sandbox, and why it gets none."""
    if not (entry := launches().get(key)):
        sys.exit(f"there is no launch {key}")
    made = box(key, entry, made)
    return entry, made.get("id") and modal.Sandbox.from_id(made["id"]), made.get("why")


def inside(root):
    """The files of a directory, by their names in it."""
    return {path.relative_to(root).as_posix(): path for path in root.rglob("*") if path.is_file()}


def listed(files):
    """The files of an artifact, as its name counts them."""
    for name, path in sorted(files.items()):
        digest, about = hashlib.sha256(), path.stat()
        with path.open("rb") as file:
            while block := file.read(1 << 20):
                digest.update(block)
        yield {"exec": about.st_mode & 0o111 != 0, "path": name, "sha256": digest.hexdigest(), "size": about.st_size}


def touched(root):
    """When each file and directory last changed. A change that was undone shows too."""
    return sorted((str(path), path.stat().st_ctime_ns) for path in [root, *root.rglob("*")])


def input_name(artifact):
    return f"stack-in-{artifact[:55]}"


def stored(artifact, path):
    """The volume of an artifact. Each upload has a volume of its own, which gets the name if it is right and the first."""
    name, own, root = input_name(artifact), f"stack-upload-{secrets.token_hex(8)}", pathlib.Path(path)
    with contextlib.suppress(modal.exception.NotFoundError):
        return modal.Volume.from_name(name).hydrate().with_mount_options(read_only=True)
    volume, before = modal.Volume.from_name(own, create_if_missing=True, version=1).hydrate(), touched(root)
    files = inside(root)
    try:
        with volume.batch_upload() as batch:
            for name_there, file in files.items():
                batch.put_file(file, f"/{name_there}")
        text = json.dumps({"files": list(listed(files)), "v": 1}, ensure_ascii=False, separators=(",", ":"))
        if hashlib.sha256(text.encode()).hexdigest() != artifact or touched(root) != before:
            sys.exit(f"{path} does not hold the files that make its name, or changed during the upload")
        modal.Volume.rename(own, name)
    except BaseException as error:
        modal.Volume.objects.delete(own, allow_missing=True)
        if isinstance(error, modal.exception.AlreadyExistsError):
            return stored(artifact, path)
        raise
    return volume.with_mount_options(read_only=True)


def made_by(key, launch):
    """The volume for what a launch writes to `{out}`, if it names that. It has one of its own because Modal mounts no volume
    twice in a sandbox, and what one launch wrote can be an input of another."""
    if "{out}" in json.dumps(launch["roles"]):
        return modal.Volume.from_name(f"stack-made-{key}", create_if_missing=True, version=2).hydrate()


def prepared(order, made, called):
    """What makes the sandbox, with its image and files already at Modal, so that it takes one short call.
    Modal's client would also wait until there is a machine for it."""
    from modal.sandbox._impl_v1 import SandboxImplV1

    async def later(self, **_):
        return ""

    SandboxImplV1.get_task_id = later
    launch, place = order["launch"], order["place"]
    (role,) = launch["roles"]
    mounts, ports = role.get("mounts", {}), role.get("ports", [])
    volumes = {f"/stack/in/{id}": stored(id, order["paths"][id]) for id in set(mounts.values())}
    volumes[RUN] = written().with_mount_options(sub_path=f"/{order['key']}")
    volumes |= {OUT: made.with_mount_options()} if made else {}
    values = {f"{{mount:{name}}}": f"/stack/in/{id}" for name, id in mounts.items()}
    values |= {f"{{port:{name}}}": str(PORT + n) for n, name in enumerate(ports)}
    values |= {"{out}": OUT, "{host}": "0.0.0.0"}

    def fill(text):
        for name, value in values.items():
            text = text.replace(name, value)
        return text

    hosts, route = launch.get("network"), modal.OutboundRoute
    routes = [route.tls(domains=hosts)] if hosts else []
    gpus, device = place.get("gpus", 1), place.get("device") or "L4"
    (cores, gib), limits = size(place), [str(launch["grace_s"] or 0.01), str(place["max_seconds"])]
    shell = ["sh", "-c", RUN_AND_HASH if made else ONLY_RUN, "sh"]
    app = modal.App.lookup("stack", create_if_missing=True)
    return functools.partial(
        modal.Sandbox.create,
        *["sh", "-c", HOLD, *limits, *shell, *map(fill, role["argv"])],
        app=app,
        name=called,
        image=modal.Image.from_registry(launch.get("image", IMAGE)).entrypoint([]).build(app),
        env={name: fill(text) for name, text in role.get("env", {}).items()},
        timeout=WAIT_S + place["max_seconds"] + launch["grace_s"],
        gpu=f"{'H100!' if device == 'H100' else device}:{gpus}" if gpus else None,
        cpu=(cores, cores),
        memory=(gib * 1024, gib * 1024),
        volumes=volumes,
        encrypted_ports=[PORT + n for n in range(len(ports))],
        outbound_policy=modal.OutboundPolicy(routes=[*routes, route.any().block()]),
    )


def made_once(called, create):
    """The sandbox of a launch, or why it gets none. Modal is asked for it once. If it did not say no, but its answer is lost or
    unclear, nobody knows whether it made one, and a second one would cost too. So the first is looked for by its name. When a
    connection breaks, Modal's client may also let the error of the library below it through."""
    from grpclib.exceptions import StreamTerminatedError

    of = modal.exception
    unclear = (of.AlreadyExistsError, of.ConnectionError, of.InternalError, of.ServiceError, of.TimeoutError)
    broken = (StreamTerminatedError, AttributeError, OSError)
    try:
        return {"id": create().object_id}
    except (of.Error, *broken) as error:
        why = {"why": f"{type(error).__name__}: {error}"}
        if not isinstance(error, unclear + broken):
            return why
    for wait_s in (0, 1, 2, 4, 8):
        time.sleep(wait_s)
        with contextlib.suppress(of.Error, *broken):
            return {"id": modal.Sandbox.from_name("stack", called).object_id}
    return why


def go(sandbox):
    """Said twice, it counts once. One that has ended does not need it."""
    with contextlib.suppress(ValueError, modal.exception.NotFoundError):
        sandbox.stdin.write("go\n")
        sandbox.stdin.drain()


def submit(order):
    key, launch, place = order["key"], order["launch"], order["place"]
    digest = hashlib.sha256(json.dumps([launch, place], sort_keys=True).encode()).hexdigest()
    if launches().get(key) is None:
        called = f"stack-{secrets.token_hex(8)}"
        entry = {"order": digest, "most": quote(launch, place), "place": place, "name": called}
        made = made_by(key, launch)
        create, entry["ports"] = prepared(order, made, called), launch["roles"][0].get("ports", [])
        entry["made"] = made and made.object_id
        entry["at"] = time.time()
        if launches().put(key, entry, skip_if_exists=True):
            made = made_once(called, create)
            if box(key, entry, made) != made and "id" in made:
                modal.Sandbox.from_id(made["id"]).terminate()
    if launches().get(key).get("order") != digest:
        refuse("conflict", "key", f"{key} names another order, or was given up")
    if sandbox := known(key)[1]:
        go(sandbox)
    return key


def find(key):
    """A key that has no launch is given up, so that a slow `submit` can no longer use it."""
    launches().put(key, {}, skip_if_exists=True)
    return [key] if launches().get(key) else []


def card(sandbox, asked, gpus):
    """`asked` if the sandbox has so many of it and nothing else, or else the names of what it has, if it can say them."""
    look = sandbox.exec("nvidia-smi", "--query-gpu=name", "--format=csv,noheader")
    names = look.stdout.read().replace("A10G", "A10").splitlines()
    words = [set(re.split(r"[^A-Za-z0-9]+", name)) for name in names]
    if look.wait() or not names:
        return None
    right = len(names) == gpus and all(set(asked.split("-")) <= has for has in words)
    return asked if right else " and ".join(names)


def first_seen(key, entry, sandbox, status):
    """What is asked of a program that runs until all is known. Who submitted it may not have told it to go."""
    go(sandbox)
    place, begun = entry["place"], status.state_name != "terminating"
    ran = {"since": status.since.timestamp() if begun else entry["at"]}
    gpus = place.get("gpus", 1)
    ran["device"] = card(sandbox, place.get("device") or "L4", gpus) if gpus else "cpu"
    tunnels = sandbox.tunnels() if entry["ports"] else {}
    ran["urls"] = {name: tunnels[PORT + n].url for n, name in enumerate(entry["ports"])}
    if ran["device"]:
        launches().put(f"{key}/ran", ran, skip_if_exists=True)
    return ran


def limited(key):
    """Whether the sandbox wrote down that it ended the program at its time limit."""
    with contextlib.suppress(FileNotFoundError):
        return any(written().read_file(f"/{key}/limit"))
    return False


def never_ran(status):
    """Whether it was given up or stopped while it waited for a machine. A program that had started leaves an exit code."""
    why = status.termination_reason_name
    return why == "scheduling_timeout" or why == "user_terminated" and status.exit_code is None


def observe(key):
    entry, sandbox, why = known(key)
    if why:
        return {"phase": "lost", "reason": why, "usd_micro": price(entry["place"], WAIT_S)}
    if not sandbox:
        return {"phase": "starting", "reason": "it gets its sandbox", "usd_micro": 0}
    try:
        status = sandbox.status()
    except modal.exception.NotFoundError:
        return {"phase": "lost", "usd_micro": entry["most"]}
    ended = status.state_name == "terminated"
    if not status.is_running and not ended:
        waits = status.state_name == "created"
        return {"phase": "queued" if waits else "starting", "reason": status.state_name, "usd_micro": 0}
    ran = launches().get(f"{key}/ran")
    if not ran and not ended:
        try:
            ran = first_seen(key, entry, sandbox, status)
        except modal.exception.Error:
            if sandbox.status().state_name != "terminated":
                raise
            return observe(key)
    until = status.since.timestamp() if ended else time.time()
    seconds = 0 if ended and not ran and never_ran(status) else max(0, until - (ran["since"] if ran else entry["at"]))
    cost = min(entry["most"], price(entry["place"], seconds))
    seen = {"generation": sandbox.object_id, "device": ran and ran["device"], "usd_micro": cost}
    if not ended:
        if not ran["device"]:
            return {"phase": "starting", "reason": "its GPUs are not known yet", "usd_micro": cost}
        return seen | {"phase": "running", "urls": ran["urls"]}
    seen["seconds"] = min(math.ceil(seconds), 100 * entry["most"] // rate(entry["place"]))
    why, code = status.termination_reason_name, status.exit_code
    if why == "failed" and code in (124, 137) and limited(key):
        return seen | {"phase": "ended", "reason": "time_limit"}
    if why in ("exited", "failed"):
        return seen | {"phase": "ended", "exit": code, "reason": f"exit {code}"}
    said = f"{why}: {status.message}" if status.message else why
    return seen | {"phase": "ended", "reason": "stopped" if why == "user_terminated" else said}


def stop(key):
    """A launch without a sandbox gets none any more. If one was made whose answer was lost, it is found by its name. An
    entry without a name is of a Stack that gave none. Of one that Modal does not know nothing runs. `terminate` also raises if
    one had reached its limit."""
    entry, sandbox, _ = known(key, {"why": "it was stopped before it had a sandbox"})
    if not sandbox and "name" not in entry:
        return
    with contextlib.suppress(modal.exception.NotFoundError):
        sandbox = sandbox or modal.Sandbox.from_name("stack", entry["name"])
        with contextlib.suppress(modal.exception.SandboxTimeoutError):
            sandbox.terminate(wait=True)
        if (state := sandbox.status().state_name) != "terminated":
            sys.exit(f"Modal says that {key} is {state}")


def commit(sandbox, mounted):
    """Bring what a running program has written to a volume. Modal does it by itself when a sandbox ends, and one that
    is about to end takes no more commands, or fails them."""
    failed = 0
    while (status := sandbox.status()).is_running:
        with contextlib.suppress(modal.exception.NotFoundError, modal.exception.ConflictError):
            if not sandbox.exec("sync", mounted).wait():
                return sandbox.status()
            failed += 1
            if failed == 10:
                sys.exit("what it wrote could not be saved")
        time.sleep(0.5)
    return status


def logs(key, count):
    sandbox = known(key)[1]
    status = sandbox and commit(sandbox, RUN)
    try:
        return b"".join(written().read_file(f"/{key}/log"))[-count:].decode(errors="replace")
    except FileNotFoundError:
        if sandbox and status.exit_code is not None:
            raise
        return ""


def fetch(key, into):
    """What a program that ended well has left is compared with the hashes that its sandbox wrote down, because Modal can give out
    zeros for what was just written. Of one that did not, at least the log has to be there."""
    launch, sandbox, _ = known(key)
    into.mkdir()
    if not sandbox or not launch["made"]:
        return
    if code := commit(sandbox, OUT).exit_code:
        written().listdir(f"/{key}/log")
    made = modal.Volume.from_id(launch["made"])
    for entry in sorted(made.listdir("/", recursive=True), key=lambda entry: entry.path):
        path = into / entry.path
        if entry.type.name == "DIRECTORY":
            path.mkdir()
        elif entry.type.name == "FILE":
            with path.open("xb") as file:
                made.read_file_into_fileobj(entry.path, file)
        else:
            sys.exit(f"{entry.path} is a link, and Modal gives out only files")
    if code == 0:
        *hashes, last = b"".join(written().read_file(f"/{key}/made")).decode().split("\0")
        got = [f"{file['sha256']}  ./{file['path']}" for file in listed(inside(into))]
        if last != "end" or sorted(hashes) != sorted(got):
            sys.exit(f"what Modal gives out is not yet what {key} has left")


def keep(key, artifact, files):
    """Let what a launch left be the input `artifact`, if it still has these files. Its sandbox was the only one that could
    write there. If the name is taken, or was given in an earlier try, there is nothing to do."""
    launch, sandbox, _ = known(key)
    with contextlib.suppress(modal.exception.NotFoundError, modal.exception.AlreadyExistsError):
        ended, made = sandbox.status().state_name == "terminated", modal.Volume.from_id(launch["made"])
        listed = [entry for entry in made.listdir("/", recursive=True) if entry.type.name != "DIRECTORY"]
        if not ended or {entry.path: entry.size for entry in listed} != {file["path"]: file["size"] for file in files}:
            sys.exit(f"{key} has not ended, or did not leave the files of {artifact}")
        modal.Volume.rename(f"stack-made-{key}", input_name(artifact))
    if not holds(artifact):
        refuse("conflict", "artifact", f"what {key} left is no longer at Modal")


def holds(artifact):
    with contextlib.suppress(modal.exception.NotFoundError):
        return bool(modal.Volume.from_name(input_name(artifact)).hydrate())
    return False


def main():
    global modal
    question = json.load(sys.stdin)
    op, asked = question["op"], question["in"]
    site = {"devices": [*GPUS, "cpu"], "max_gpus": 8, "max_seconds": MOST_SECONDS, "images": True, "together": True}
    ops = {
        "describe": lambda: site | {"containment": "container", "enforces": ["network", "mounts"], "hub": True},
        "quote": lambda: quote(asked["launch"], asked["place"]),
        "submit": lambda: submit(asked),
        "find": lambda: find(asked["key"]),
        "observe": lambda: observe(asked["handle"]),
        "stop": lambda: stop(asked["handle"]),
        "logs": lambda: logs(asked["handle"], asked["bytes"]),
        "fetch": lambda: fetch(asked["handle"], pathlib.Path(asked["into"])),
        "keep": lambda: keep(asked["handle"], asked["artifact"], asked["files"]),
        "holds": lambda: holds(asked["artifact"]),
    }
    if op not in ops:
        refuse("unsupported", "op", f"there is no {op}")
    if op in ("describe", "quote"):
        return print(json.dumps({"ok": ops[op]()}))
    signal.alarm(0 if op in ("submit", "fetch") else 100)
    os.environ |= {"MODAL_SANDBOX_V2": "0", "MODAL_IMAGE_BUILDER_VERSION": "2025.06"}
    import modal.exception

    try:
        same_account()
        print(json.dumps({"ok": ops[op]()}))
    except (modal.exception.Error, OSError) as error:
        sys.exit(f"{type(error).__name__}: {error}")


if __name__ == "__main__":
    main()
