#!/usr/bin/env python3
"""Baseline comparison for the StackFS transfer spike.

Fixture: a throwaway clone of this repo at `origin/main` (read-only fetch
into a temp dir).  Scenarios Z/S/M/L apply seeded, deterministic edits on
top.  Every arm moves the SAME logical file set (no .git, no gitignored, no
denied paths) and every arm's wire is metered by transport.py.  Every
measured iteration's materialised tree is verified against the expected
file set; an unverified arm is reported as VOID.

  python3 bench.py [--iterations 7] [--warmup 1] [--json results.json] [--md RESULTS.md]
"""
import argparse
import datetime
import json
import os
import platform
import random
import re
import shutil
import statistics
import subprocess
import sys
import tempfile
import time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
from viewlib import expected_view, tree_view  # noqa: E402

SPIKE = os.path.join(HERE, "stackfs_spike.py")
TRANSPORT = os.path.join(HERE, "transport.py")
REPO_ROOT = os.path.dirname(os.path.dirname(HERE))
INCLUDES = ["bench_new/**", ".env"]
SEED = 20261203


def env_clean():
    env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
    env.update(GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1", GIT_AUTHOR_NAME="bench",
               GIT_AUTHOR_EMAIL="bench@example.invalid", GIT_COMMITTER_NAME="bench",
               GIT_COMMITTER_EMAIL="bench@example.invalid")
    return env


ENV = env_clean()


def sh(cmd, cwd=None, env=None, input=None, check=True):
    p = subprocess.run(cmd, cwd=cwd, env=env or ENV, input=input, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    if check and p.returncode != 0:
        raise SystemExit("command failed: %s\n%s" % (cmd, p.stderr.decode(errors="replace")))
    return p.stdout.decode(errors="replace")


def first_line(cmd):
    try:
        return subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT).stdout.decode().splitlines()[0]
    except Exception as e:  # pragma: no cover
        return "unavailable (%s)" % e


def copy_tree(src, dst):
    if sys.platform == "darwin":
        if subprocess.run(["cp", "-cR", src, dst], stderr=subprocess.DEVNULL).returncode == 0:
            return
        shutil.rmtree(dst, ignore_errors=True)
    shutil.copytree(src, dst, symlinks=True)


# ---------------------------------------------------------------------------
# fixture + scenarios
# ---------------------------------------------------------------------------

def make_template(tmp, ref):
    sha = sh(["git", "-C", REPO_ROOT, "rev-parse", "--verify", ref + "^{commit}"]).strip()
    refname = sh(["git", "-C", REPO_ROOT, "rev-parse", "--symbolic-full-name", ref]).strip() or sha
    tmpl = os.path.join(tmp, "template")
    sh(["git", "init", "-q", "-b", "main", tmpl])
    # A read-only fetch from the source repo (upload-pack); nothing is written there.
    sh(["git", "-C", tmpl, "fetch", "-q", "--no-tags", REPO_ROOT, "%s:refs/fixture/src" % refname])
    got = sh(["git", "-C", tmpl, "rev-parse", "refs/fixture/src"]).strip()
    assert got == sha, (got, sha)
    sh(["git", "-C", tmpl, "checkout", "-q", "-f", "-B", "main", sha])
    sh(["git", "-C", tmpl, "update-ref", "-d", "refs/fixture/src"])
    return tmpl, sha


def tracked(repo):
    return [p for p in sh(["git", "-C", repo, "ls-files", "-z"]).split("\0") if p]


def insert_lines(path, rng, n, tag):
    with open(path, encoding="utf-8") as f:
        lines = f.read().split("\n")
    for i in range(n):
        pos = rng.randrange(0, len(lines) + 1)
        lines.insert(pos, "// stackfs-bench %s line %d %08x" % (tag, i, rng.getrandbits(32)))
    with open(path, "w", encoding="utf-8") as f:
        f.write("\n".join(lines))


def text_file(repo, p):
    full = os.path.join(repo, p)
    if os.path.islink(full) or not os.path.isfile(full):
        return False
    try:
        with open(full, encoding="utf-8") as f:
            f.read()
        return True
    except UnicodeDecodeError:
        return False


def rand_text(rng, size):
    out = []
    while sum(map(len, out)) < size:
        out.append("%016x %s\n" % (rng.getrandbits(64), "x" * rng.randrange(8, 60)))
    return "".join(out)[:size]


def apply_scenario(name, repo):
    rng = random.Random("%s-%s" % (SEED, name))
    files = sorted(tracked(repo))
    rs = [p for p in files if p.startswith("src/") and p.endswith(".rs") and text_file(repo, p)]
    j = lambda p: os.path.join(repo, p)  # noqa: E731
    desc = []
    if name == "Z":
        desc.append("no edits")
    elif name == "S":
        picked = rng.sample(rs, 3)
        for p, n in zip(picked, (7, 7, 6)):
            insert_lines(j(p), rng, n, "S")
        os.makedirs(j("bench_new"), exist_ok=True)
        with open(j("bench_new/notes.txt"), "w") as f:
            f.write(rand_text(rng, 2048))
        victims = [p for p in files if p.startswith("docs/") and p not in picked] or [p for p in files if p not in picked]
        dele = rng.choice(victims)
        os.unlink(j(dele))
        os.makedirs(j("target"), exist_ok=True)
        with open(j("target/big.bin"), "wb") as f:
            f.write(rng.randbytes(5 << 20))
        with open(j(".env"), "w") as f:
            f.write("SECRET=bench-%08x\n" % rng.getrandbits(32))
        desc.append("edit %s (20 lines); add bench_new/notes.txt (2 KiB); delete %s; "
                    "5 MiB gitignored target/big.bin; denied .env" % (", ".join(picked), dele))
    elif name == "M":
        big = sorted((p for p in rs), key=lambda p: -os.path.getsize(j(p)))[:2]
        picked = ["Cargo.lock", "bench/run.py"] + big
        for p in picked:
            insert_lines(j(p), rng, 10, "M")
        desc.append("10-line edits in %s" % ", ".join(picked))
    elif name == "L":
        pool = [p for p in files if (p.startswith("src/") or p.startswith("tests/")) and text_file(repo, p)]
        picked = rng.sample(pool, 40)
        for p in picked:
            insert_lines(j(p), rng, rng.randrange(2, 8), "L")
        os.makedirs(j("bench_new"), exist_ok=True)
        for i in range(10):
            with open(j("bench_new/file%02d.rs" % i), "w") as f:
                f.write(rand_text(rng, rng.randrange(1024, 4096)))
        rest = [p for p in pool if p not in picked]
        dels = rng.sample(rest, 5)
        for p in dels:
            os.unlink(j(p))
        rest = [p for p in rest if p not in dels and not os.access(j(p), os.X_OK)]
        chm = rng.sample(rest, 2)
        for p in chm:
            os.chmod(j(p), 0o755)
        desc.append("40 modified files under src/+tests/, 10 new opted-in files, 5 deletes (%s), chmod +x %s"
                    % (", ".join(dels), ", ".join(chm)))
    return "; ".join(desc)


# ---------------------------------------------------------------------------
# arms
# ---------------------------------------------------------------------------

def run_timed(cmd, **kw):
    t = time.perf_counter()
    p = subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=ENV, **kw)
    wall = (time.perf_counter() - t) * 1000
    if p.returncode != 0:
        raise SystemExit("arm failed: %s\n%s\n%s" % (cmd, p.stdout.decode()[-2000:], p.stderr.decode()[-2000:]))
    return wall, p.stdout.decode()


def load_meter(path):
    with open(path) as f:
        return json.load(f)


class Ctx:
    pass


def arm_stackfs(ctx, it, mode):
    root = os.path.join(ctx.work, "w-%s-%d" % (mode, it))
    if mode == "full":
        os.makedirs(root)
    else:
        copy_tree(ctx.seeded_root, root)
    meter = os.path.join(ctx.work, "meter-%s-%d.json" % (mode, it))
    cmd = [sys.executable, SPIKE, "sync", "--repo", ctx.repo, "--worker-root", root, "--meter", meter, "--json"]
    for i in ctx.includes:
        cmd += ["--include", i]
    if mode == "nonthin":
        cmd += ["--pack-mode", "nonthin"]
    if mode == "full":
        cmd += ["--allow-full-pack"]
    wall, out = run_timed(cmd)
    res = json.loads(out)
    m = load_meter(meter)
    w = res["worker"]["timings"]
    phases = {"capture_ms": res["timings"]["capture_ms"], "handshake_ms": res["handshake_ms"],
              "pack_tx_ms": res["pack_tx_ms"], "index_pack_ms": w.get("index_pack_ms", 0.0),
              "verify_ms": w.get("verify_ms", 0.0), "worktree_ms": w.get("worktree_ms", 0.0),
              "pack_bytes": res["pack_bytes"]}
    return dict(dest=res["run_dir"], cleanup=root, wall_ms=wall, tx=m["tx"], rx=m["rx"], stderr=m["stderr"],
                phases=phases, cmd=cmd)


def arm_rsync(ctx, it, variant):
    dest = os.path.join(ctx.work, "rs-%s-%d" % (variant, it))
    meter = os.path.join(ctx.work, "meter-rs-%s-%d.json" % (variant, it))
    flags = {"cold-a": ["-a"], "cold-az": ["-az"], "warm-az": ["-az", "--link-dest=" + ctx.rsync_base]}[variant]
    cmd = [ctx.rsync, *flags, "--from0", "--files-from=" + ctx.listfile,
           "-e", "%s %s --meter %s --rsh" % (sys.executable, TRANSPORT, meter),
           "--rsync-path=" + ctx.rsync, ctx.repo + "/", "localhost:" + dest + "/"]
    wall, _ = run_timed(cmd)
    m = load_meter(meter)
    return dict(dest=dest, cleanup=dest, wall_ms=wall, tx=m["tx"], rx=m["rx"], stderr=m["stderr"], cmd=cmd)


def arm_tar(ctx, it):
    dest = os.path.join(ctx.work, "tar-%d" % it)
    os.makedirs(dest)
    meter = os.path.join(ctx.work, "meter-tar-%d.json" % it)
    send = ["tar", "-czf", "-", "-C", ctx.repo, "--null", "-T", ctx.listfile]
    recv = [sys.executable, TRANSPORT, "--meter", meter, "--", "tar", "-xzf", "-", "-C", dest]
    t = time.perf_counter()
    a = subprocess.Popen(send, stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=ENV)
    b = subprocess.Popen(recv, stdin=a.stdout, stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=ENV)
    a.stdout.close()
    b.communicate()
    a.wait()
    wall = (time.perf_counter() - t) * 1000
    if a.returncode or b.returncode:
        raise SystemExit("tar arm failed: %s %s" % (a.stderr.read(), b.returncode))
    m = load_meter(meter)
    return dict(dest=dest, cleanup=dest, wall_ms=wall, tx=m["tx"], rx=m["rx"], stderr=m["stderr"],
                cmd=send + ["|"] + recv)


ARMS = {
    "stackfs-thin": lambda c, i: arm_stackfs(c, i, "thin"),
    "stackfs-nonthin": lambda c, i: arm_stackfs(c, i, "nonthin"),
    "rsync-cold -a": lambda c, i: arm_rsync(c, i, "cold-a"),
    "rsync-cold -az": lambda c, i: arm_rsync(c, i, "cold-az"),
    "rsync-warm link-dest -az": lambda c, i: arm_rsync(c, i, "warm-az"),
    "tar-gz": arm_tar,
    "git-full-pack": lambda c, i: arm_stackfs(c, i, "full"),
}


def summarize(vals):
    return {"median": statistics.median(vals), "min": min(vals), "max": max(vals)}


def measure(ctx, name, fn, iterations, warmup):
    samples = []
    for it in range(warmup + iterations):
        r = fn(ctx, it)
        got = tree_view(r["dest"])
        r["verified"] = got == ctx.expected
        if not r["verified"]:
            missing = sorted(set(ctx.expected) - set(got))[:5]
            extra = sorted(set(got) - set(ctx.expected))[:5]
            diff = sorted(k for k in set(got) & set(ctx.expected) if got[k] != ctx.expected[k])[:5]
            r["verify_detail"] = {"missing": missing, "extra": extra, "differs": diff}
            print("   !! %s iteration %d NOT verified: %s" % (name, it, r["verify_detail"]), file=sys.stderr)
        r["files"] = len(got)
        shutil.rmtree(r.pop("cleanup"), ignore_errors=True)
        r.pop("dest")
        r["warmup"] = it < warmup
        samples.append(r)
    meas = [s for s in samples if not s["warmup"]]
    out = {"arm": name, "cmd": meas[0]["cmd"], "verified": all(s["verified"] for s in samples),
           "files": summarize([s["files"] for s in meas]),
           "tx": summarize([s["tx"] for s in meas]), "rx": summarize([s["rx"] for s in meas]),
           "total": summarize([s["tx"] + s["rx"] for s in meas]),
           "wall_ms": summarize([s["wall_ms"] for s in meas]), "samples": samples}
    if "phases" in meas[0]:
        out["phases"] = {k: summarize([s["phases"][k] for s in meas]) for k in meas[0]["phases"]}
    return out


# ---------------------------------------------------------------------------
# report
# ---------------------------------------------------------------------------

def fmt_bytes(n):
    for unit in ("B", "KiB", "MiB", "GiB"):
        if abs(n) < 1024 or unit == "GiB":
            return ("%d %s" % (n, unit)) if unit == "B" else ("%.1f %s" % (n, unit))
        n /= 1024.0


def fmt_range(s, f):
    if s["min"] == s["max"]:
        return f(s["median"])
    return "%s (%s–%s)" % (f(s["median"]), f(s["min"]), f(s["max"]))


def markdown(res):
    L = []
    L.append("| scenario | arm | verified | tx | rx | total | files | wall ms median (min–max) |")
    L.append("|---|---|---|---:|---:|---:|---:|---:|")
    for sc in res["scenarios"]:
        for a in sc["arms"]:
            L.append("| %s | %s | %s | %s | %s | %s | %s | %s |" % (
                sc["name"], a["arm"], "yes" if a["verified"] else "**VOID**",
                fmt_range(a["tx"], fmt_bytes), fmt_range(a["rx"], fmt_bytes), fmt_range(a["total"], fmt_bytes),
                fmt_range(a["files"], lambda x: "%d" % x),
                fmt_range(a["wall_ms"], lambda x: "%.0f" % x)))
    L.append("")
    L.append("stackfs phase breakdown (medians, ms; pack+tx overlaps index-pack because the pack is streamed):")
    L.append("")
    L.append("| scenario | arm | capture | handshake | pack+tx | index-pack (worker) | verify (worker) | worktree add (worker) | pack bytes |")
    L.append("|---|---|---:|---:|---:|---:|---:|---:|---:|")
    for sc in res["scenarios"]:
        for a in sc["arms"]:
            if "phases" in a:
                p = {k: v["median"] for k, v in a["phases"].items()}
                L.append("| %s | %s | %.0f | %.0f | %.0f | %.0f | %.0f | %.0f | %s |" % (
                    sc["name"], a["arm"], p["capture_ms"], p["handshake_ms"], p["pack_tx_ms"],
                    p["index_pack_ms"], p["verify_ms"], p["worktree_ms"], fmt_bytes(p["pack_bytes"])))
    return "\n".join(L)


def sanitize(obj, tmp):
    """Strip machine-specific absolute paths from the recorded results."""
    if isinstance(obj, dict):
        return {k: sanitize(v, tmp) for k, v in obj.items()}
    if isinstance(obj, list):
        return [sanitize(v, tmp) for v in obj]
    if isinstance(obj, str):
        for old, new in ((sys.executable, "python3"), (HERE, "<spike>"), (tmp, "<tmp>")):
            if old:
                obj = obj.replace(old, new)
        return re.sub(r"/(?:private/)?var/folders/[^ ]*?/stackfs-bench-[a-z0-9_]+", "<tmp>", obj)
    return obj


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--iterations", type=int, default=7)
    ap.add_argument("--warmup", type=int, default=1)
    ap.add_argument("--ref", default="origin/main")
    ap.add_argument("--scenarios", default="Z,S,M,L")
    ap.add_argument("--arms", default=",".join(ARMS))
    ap.add_argument("--json", default=None, help="write full results JSON here")
    ap.add_argument("--md", default=None, help="write the Markdown table here")
    a = ap.parse_args()
    tmp = os.path.realpath(tempfile.mkdtemp(prefix="stackfs-bench-"))
    try:
        res = sanitize(run(a, tmp), tmp)
    finally:
        shutil.rmtree(tmp, ignore_errors=True)
    table = markdown(res)
    print(table)
    if a.json:
        with open(a.json, "w") as f:
            json.dump(res, f, indent=1, sort_keys=True)
    if a.md:
        with open(a.md, "w") as f:
            f.write(table + "\n")


def probe_rsync():
    rsync = shutil.which("rsync")
    info = {"path": rsync, "version": first_line([rsync, "--version"])}
    info["is_openrsync"] = "openrsync" in subprocess.run([rsync, "--version"], stdout=subprocess.PIPE,
                                                         stderr=subprocess.STDOUT).stdout.decode()
    others = [p for p in ("/usr/bin/rsync",) if os.path.exists(p) and os.path.realpath(p) != os.path.realpath(rsync)]
    info["other_rsync"] = {p: first_line([p, "--version"]) for p in others}
    t = tempfile.mkdtemp(prefix="stackfs-rsprobe-")
    try:
        os.makedirs(os.path.join(t, "src"))
        with open(os.path.join(t, "src", "f"), "w") as f:
            f.write("x")
        subprocess.run([rsync, "-a", os.path.join(t, "src") + "/", os.path.join(t, "base") + "/"], check=True)
        p = subprocess.run([rsync, "-a", "--link-dest=" + os.path.join(t, "base"), os.path.join(t, "src") + "/",
                            os.path.join(t, "dst") + "/"], stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        linked = p.returncode == 0 and os.stat(os.path.join(t, "dst", "f")).st_ino == os.stat(os.path.join(t, "base", "f")).st_ino
        info["link_dest_supported"] = bool(linked)
    finally:
        shutil.rmtree(t, ignore_errors=True)
    return rsync, info


def run(a, tmp):
    rsync, rsync_info = probe_rsync()
    machine = {
        "os": platform.platform(), "os_version": first_line(["sw_vers", "-productVersion"]) if sys.platform == "darwin" else platform.release(),
        "machine": platform.machine(),
        "cpu": first_line(["sysctl", "-n", "machdep.cpu.brand_string"]) if sys.platform == "darwin" else platform.processor(),
        "hw_model": first_line(["sysctl", "-n", "hw.model"]) if sys.platform == "darwin" else "",
        "ncpu": os.cpu_count(), "python": sys.version.split()[0], "git": first_line(["git", "--version"]),
        "rsync": rsync_info, "tar": first_line(["tar", "--version"]),
        "date": datetime.datetime.now().astimezone().isoformat(timespec="seconds"),
        "load_at_start": {"uptime": first_line(["uptime"]), "loadavg": os.getloadavg()},
    }
    print("machine: %s" % json.dumps(machine), file=sys.stderr)
    tmpl, sha = make_template(tmp, a.ref)
    res = {"machine": machine, "fixture": {"source_ref": a.ref, "commit": sha,
                                           "tracked_files": len(tracked(tmpl))},
           "iterations": a.iterations, "warmup": a.warmup, "includes": INCLUDES, "scenarios": []}
    arms = [x for x in a.arms.split(",") if x]
    if not rsync_info["link_dest_supported"]:
        print("rsync at %s does not support --link-dest: dropping rsync-warm" % rsync, file=sys.stderr)
        arms = [x for x in arms if not x.startswith("rsync-warm")]
    ctx = Ctx()
    ctx.rsync, ctx.work, ctx.includes = rsync, os.path.join(tmp, "work"), INCLUDES
    os.makedirs(ctx.work)

    # one-time seed of a stackfs worker (base objects); measured separately
    ctx.seeded_root = os.path.join(tmp, "seeded-worker")
    seeds = []
    for it in range(a.warmup + a.iterations):
        root = os.path.join(tmp, "seed-%d" % it)
        meter = os.path.join(tmp, "seed-meter-%d.json" % it)
        wall, out = run_timed([sys.executable, SPIKE, "seed-base", "--repo", tmpl, "--worker-root", root,
                               "--meter", meter, "--json"])
        m = load_meter(meter)
        seeds.append({"wall_ms": wall, "tx": m["tx"], "rx": m["rx"], "pack_bytes": json.loads(out)["pack_bytes"],
                      "warmup": it < a.warmup})
        if it == 0:
            os.rename(root, ctx.seeded_root)
        else:
            shutil.rmtree(root)
    meas = [s for s in seeds if not s["warmup"]]
    res["seed_base"] = {k: summarize([s[k] for s in meas]) for k in ("wall_ms", "tx", "rx", "pack_bytes")}
    res["seed_base"]["samples"] = seeds

    for name in a.scenarios.split(","):
        print("scenario %s" % name, file=sys.stderr)
        repo = os.path.join(tmp, "fixture-" + name)
        sh(["git", "clone", "-q", "--no-hardlinks", tmpl, repo])
        ctx.repo = repo
        # warm rsync base: an rsync copy of the clean logical file set (preserves mtimes)
        clean = expected_view(repo, INCLUDES)
        ctx.rsync_base = os.path.join(tmp, "rsync-base-" + name)
        base_list = os.path.join(tmp, "base-list-%s" % name)
        with open(base_list, "wb") as f:
            f.write(b"".join(os.fsencode(p) + b"\0" for p in sorted(clean)))
        sh([rsync, "-a", "--from0", "--files-from=" + base_list, repo + "/", ctx.rsync_base + "/"])
        desc = apply_scenario(name, repo)
        ctx.expected = expected_view(repo, INCLUDES)
        ctx.listfile = os.path.join(tmp, "list-%s" % name)
        with open(ctx.listfile, "wb") as f:
            f.write(b"".join(os.fsencode(p) + b"\0" for p in sorted(ctx.expected)))
        sc = {"name": name, "description": desc, "expected_files": len(ctx.expected),
              "status": sh(["git", "-C", repo, "status", "--porcelain", "--untracked-files=all"]).count("\n"),
              "arms": []}
        for arm in arms:
            print("  arm %s" % arm, file=sys.stderr)
            sc["arms"].append(measure(ctx, arm, ARMS[arm], a.iterations, a.warmup))
        res["scenarios"].append(sc)
        shutil.rmtree(repo)
        shutil.rmtree(ctx.rsync_base)
    res["machine"]["load_at_end"] = {"uptime": first_line(["uptime"]), "loadavg": os.getloadavg()}
    return res


if __name__ == "__main__":
    main()
