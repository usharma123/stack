"""Linux-only controller. All sender inputs are generated here, including the Git history."""
import hashlib
import json
import os
from pathlib import Path
import platform
import random
import re
import select
import shlex
import subprocess
import sys
import time

from capture import capture, digest, fixture, git, nul, require, view
import database

HOST = "worker@127.0.0.1"
SSH = ["ssh", "-F", "/dev/null", "-T", "-p", "2222", "-i", "/home/sender/id",
       "-oIdentityAgent=none", "-oIdentitiesOnly=yes", "-oStrictHostKeyChecking=yes",
       "-oUserKnownHostsFile=/home/sender/known_hosts", "-oGlobalKnownHostsFile=/dev/null",
       "-oBatchMode=yes", "-oConnectTimeout=5", "-oCompression=no"]
ARMS = ("thin", "nonthin", "full", "rsync-a", "rsync-az", "link-az", "tar")
CASES = ("clean", "small", "large", "many")
INCLUDE = ("new/*", ".env*", ".stack/*", "*.pem", "target/*")


def milliseconds(start):
    return round((time.perf_counter() - start) * 1000, 2)


def execute(cmd, data=b"", cwd=None):
    proc = subprocess.run(cmd, cwd=cwd, input=data, capture_output=True, timeout=120)
    require(proc.returncode == 0, f"{cmd[0]} failed ({proc.returncode}): {proc.stderr[-2400:]!r}")
    return proc.stdout


def message(c, op, expected):
    mode = "seed" if op == "pg-seed" else "thin" if op.startswith("pg-") else op
    pack = c.pack(mode)
    header = dict(op=op, base=c.base, tree=c.tree, commit=c.commit, digest=expected, size=len(pack))
    return json.dumps(header, separators=(",", ":")).encode() + b"\n" + pack


def transfer(c, expected, arm):
    log = Path("ssh.log")
    log.unlink(missing_ok=True)
    ssh = SSH + ["-v", "-E", str(log.absolute())]
    start = time.perf_counter()
    if arm.startswith(("rsync", "link")):
        link = ["--link-dest=../reference"] if arm == "link-az" else []
        flags = "-a" if arm == "rsync-a" else "-az"
        stats = execute(["rsync", flags, "--stats", "--no-human-readable", "--from0", "--files-from=-",
                         *link, "--rsync-path=rsync-" + expected, "-e", shlex.join(ssh),
                         "./", HOST + ":out/"], nul(c.included), c.root)
        tx, rx = [int(v) for v in re.findall(rb"Total bytes (?:sent|received): ([0-9]+)", stats)]
    else:
        if arm == "tar":
            payload = execute(["tar", "-czf", "-", "--no-recursion", "--null", "-T", "-"],
                              nul(c.included), c.root)
            command = "tar-" + expected
        else:
            payload = message(c, arm, expected)
            command = "receive"
        response = execute([*ssh, HOST, command], payload)
        if arm != "tar":
            require(json.loads(response)["tree"] == c.tree, "worker reported another tree")
        tx, rx = len(payload), len(response)
    elapsed = milliseconds(start)
    trace = log.read_text()
    # Check ssh's own post-transfer status too. In particular, rsync finishes its
    # protocol before the forced command compares the materialized files.
    require(re.findall(r"Exit status (-?\d+)", trace) == ["0"], "SSH worker failed validation")
    counts = re.findall(r"Transferred: sent (\d+), received (\d+) bytes", trace)
    require(len(counts) == 1, "expected one SSH session")
    sent, received = map(int, counts[0])
    require(sent >= tx and received >= rx, "bad SSH meter")
    return [arm, tx, rx, sent, received, elapsed]


def corpus():
    rng = random.Random(66)
    files = {".gitignore": b"target/\n"}
    for i in range(868):
        size = 262144 if i < 4 else 7000
        text = rng.randbytes(size).hex().encode()
        files[f"src/{i:03}.txt"] = b"\n".join(text[n:n+80] for n in range(0, len(text), 80))
    return files


def apply(source, files, scenario):
    """Return an independent oracle from intended edits, without asking Git what's staged."""
    rng = random.Random(scenario)
    files = files.copy()
    root = source.root
    executable = set()
    if scenario == "small":
        changes, additions, deletions = [20, 21, 22], 1, 1
    elif scenario == "large":
        changes, additions, deletions = range(4), 0, 0
    elif scenario == "many":
        changes, additions, deletions = range(20, 60), 10, 5
        executable.update(("src/101.txt", "src/102.txt"))
    else:
        changes, additions, deletions = [], 0, 0
    for i in changes:
        name = f"src/{i:03}.txt"
        lines = files[name].splitlines()
        count = {"small": 7 if i < 22 else 6, "large": 10}.get(scenario)
        if count is None:
            count = rng.randrange(2, 8)
        for n in range(count):
            lines.insert(rng.randrange(len(lines)), rng.randbytes(18).hex().encode())
        files[name] = b"\n".join(lines)
        path = root / name
        path.write_bytes(files[name])
        if i == 20:
            git(root, "add", name)
            files[name] += b"\nworking copy edit"
            path.write_bytes(files[name])
    for i in range(additions):
        name = f"new/file{i}"
        size = 2048 if scenario == "small" else rng.randrange(1024, 4096)
        files[name] = rng.randbytes((size + 1) // 2).hex().encode()[:size]
        (root / "new").mkdir(exist_ok=True)
        (root / name).write_bytes(files[name])
    for i in range(deletions):
        name = f"src/{200 + i}.txt"
        (root / name).unlink()
        del files[name]
    for name in executable:
        (root / name).chmod(0o755)
    if scenario == "small":
        (root / "target").mkdir()
        (root / "target/ignored").write_bytes(rng.randbytes(5 << 20))
    for name in (".env.secret", ".stack/data", "private.pem", "unselected"):
        (root / name).parent.mkdir(exist_ok=True)
        (root / name).write_bytes(b"synthetic exclusion canary")
    return digest((name, name in executable, hashlib.sha256(data).hexdigest())
                  for name, data in files.items())


def matrix(repeats):
    files = corpus()
    samples, captures, trees = [], [], {}
    shuffle = random.Random(66)
    for scenario in CASES:
        with fixture(files) as source:
            expected = apply(source, files, scenario)
            for iteration in range(repeats):
                start = time.perf_counter()
                with capture(source, INCLUDE) as c:
                    captures.append([scenario, iteration, milliseconds(start)])
                    require(view(c.root) == expected, "local tree disagrees with intended edits")
                    if scenario == "clean" and iteration == 0:
                        seed = transfer(c, expected, "seed")
                        if repeats == 1:
                            # Negative controls must actually fail, including the rsync wrapper.
                            for arm in ("thin", "tar", "link-az"):
                                try:
                                    transfer(c, "0" * 64, arm)
                                except ValueError as e:
                                    require("differs from expected" in str(e) or "failed validation" in str(e),
                                            f"unexpected negative control failure: {e}")
                                else:
                                    raise ValueError(f"{arm} accepted the wrong file view")
                    trees[scenario] = [c.base, c.tree, len(c.included)]
                    arms = list(ARMS)
                    shuffle.shuffle(arms)
                    for arm in arms:
                        samples.append([scenario, iteration, *transfer(c, expected, arm)])
                print(f"{scenario} {iteration+1}/{repeats} verified", file=sys.stderr)
    return dict(trees=trees, seed=seed, captures=captures, samples=samples)


def postgres():
    cmd = [*SSH, HOST, "receive"]
    with fixture(database.project()) as source:
        with capture(source) as c:
            seed = json.loads(execute(cmd, message(c, "pg-seed", view(c.root))))
        marker = source.root / "marker"
        marker.write_bytes(b"index")
        git(source.root, "add", "marker")
        (source.root / "old").unlink()
        (source.root / "new").mkdir()
        (source.root / ".stack").mkdir()
        (source.root / ".stack/PG_VERSION").write_bytes(b"synthetic exclusion canary")

        def request(letter):
            marker.write_text(letter)
            (source.root / "new/expected").write_text(letter)
            with capture(source, INCLUDE) as c:
                return message(c, "pg-" + letter, view(c.root))

        # Keep A's SSH session open while B starts, tests and shuts down. EOF also unwinds A.
        with subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE) as a:
            try:
                a.stdin.write(request("a"))
                a.stdin.flush()
                require(select.select([a.stdout], [], [], 100)[0] and
                        a.stdout.readline() == b'{"ready": true}\n', "A failed to become ready")
                second = json.loads(execute(cmd, request("b")))
                result, _ = a.communicate(b"done\n", timeout=100)
                require(a.returncode == 0, "A failed its isolation check")
                first = json.loads(result)
            finally:
                if a.poll() is None:
                    a.kill()
        rows = [seed, first, second]
        require(len({r["project"] for r in rows}) == 1, "different snapshot namespaces")
        require(len({r["tree"] for r in rows}) == len({r["data"] for r in rows}) == 3,
                "did not exercise three distinct checkouts")
        require(first["port"] != second["port"], "live ports collide")
        return rows


def main(mode):
    require(Path.cwd() == Path("/home/sender") and os.getuid() != 0 and
            {p.parent.name for p in Path("/sys/class/net").glob("*/flags")
             if int(p.read_text(), 16) & 1} == {"lo"}, "use linux.sh in a private container")
    environment = dict(kernel=platform.release(), arch=platform.machine(), git=execute(["git", "--version"]).decode().strip(),
                       rsync=execute(["rsync", "--version"]).decode().splitlines()[0],
                       ssh=subprocess.check_output(["ssh", "-V"], stderr=subprocess.STDOUT).decode().strip(),
                       stack=execute(["/lab/stack", "--version"]).decode().strip(), python=platform.python_version(),
                       stack_sha256=hashlib.sha256(Path("/lab/stack").read_bytes()).hexdigest(),
                       vm_cpus=os.cpu_count(), load_before=os.getloadavg())
    results = matrix(8 if mode == "benchmark" else 1)
    environment["load_after"] = os.getloadavg()
    results["postgres"] = postgres()
    execute([*SSH, HOST, "audit"])
    print(json.dumps(dict(environment=environment, **results)))


if __name__ == "__main__":
    main(sys.argv[1])
