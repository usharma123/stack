"""The names and the keep rule once more, written from docs/DESIGN.md without looking at the Rust code.

`python reference.py` writes tests/vectors/core.json. Rust and Python must both reproduce it.
"""

import hashlib
import hmac
import json
import pathlib
import random
from fractions import Fraction
from math import ceil, comb, floor

VECTORS = pathlib.Path(__file__).parents[2] / "tests" / "vectors" / "core.json"
PPB, PPM, NEVER = 10**9, 10**6, 2**63 - 1
REASONS = ["broken_off", "best_unverified", "best_drifted", "unverified", "not_comparable", "below_floor"]
REASONS += ["no_gain_shown", "gain_shown"]


def canon(value):
    def check(v):
        if isinstance(v, float) or (isinstance(v, int) and not -(2**63) <= v < 2**63):
            raise ValueError("not a 64-bit integer")
        for inner in v.values() if isinstance(v, dict) else v if isinstance(v, list) else ():
            check(inner)

    check(value)
    return json.dumps(value, sort_keys=True, separators=(",", ":"), ensure_ascii=False).encode()


def digest(value):
    return hashlib.sha256(canon(value)).hexdigest()


def tail_ppb(n, hits, ppm):
    p = Fraction(ppm, PPM)
    return ceil(sum(comb(n, i) * p**i * (1 - p) ** (n - i) for i in range(hits, n + 1)) * PPB)


def level(allowance, bet):
    wealth = Fraction(allowance, PPB)
    return floor(Fraction(bet, PPM) * wealth / (1 + wealth) * PPB)


def debit(level_ppb):
    a = Fraction(level_ppb, PPB)
    return ceil(a / (1 - a) * PPB)


def covered(path, paths):
    loaded = path.startswith("subject.weights.")
    return any(path == p or path.startswith(p + ".") or (p == "engine" and loaded) for p in paths)


def shared(metric, record, free):
    skip = ("place", "load") if metric == "good" else ()
    return {p: v for p, v in record.items() if p.split(".")[0] not in skip and not covered(p, free)}


def key(metric, record, free):
    return digest({"metric": metric, "free": sorted(set(free)), "shared": shared(metric, record, free)})


def whole(row):
    return row["intact"] and row["sent_us"] <= row.get("first_us", row["ended_us"]) <= row["ended_us"]


def good(row):
    return row["correct"] and row["on_time"] and whole(row)


def measure(metric, rows):
    if metric == "good":
        return sum(map(good, rows))
    if metric.endswith("_us"):
        field = "first_us" if metric.startswith("ttft") else "ended_us"
        times = sorted(r[field] - r["sent_us"] if r.get(field) is not None and whole(r) else NEVER for r in rows)
        return times[ceil(Fraction(int(metric[-5:-3]), 100) * len(times)) - 1]
    count = sum(1 if metric == "good_per_ks" else r["tokens_out"] for r in rows if good(r))
    began = min(r["sent_us"] for r in rows)
    ended = max(r["ended_us"] for r in rows)
    return count * 10**9 // max(ended - began, 1)


def beats(metric, ours, theirs, effect):
    ratio = Fraction(effect, PPM)
    if metric.endswith("_us"):
        return ours < theirs and ours <= theirs * (1 - ratio)
    return ours > theirs and ours >= theirs * (1 + ratio)


def rows_of(arm, draw):
    rounds = []
    for n, items in enumerate(draw):
        found = {}
        for row in arm["rounds"][n] if n < len(arm["rounds"]) else []:
            found.setdefault(row["item"], row)
        missing = {
            "sent_us": 0,
            "ended_us": NEVER,
            "tokens_out": 0,
            "correct": False,
            "on_time": False,
            "intact": False,
        }
        rounds.append([found.get(i, {"item": i, **missing}) for i in items])
    return rounds


def accepted(metric, arm, draw):
    rounds = rows_of(arm, draw)
    rows = [r for one in rounds for r in one]
    return {
        "key": key(metric, arm["record"], []),
        "items": len(rows),
        "good": sum(map(good, rows)),
        "rounds": sorted(measure(metric, one) for one in rounds),
    }


def drifted(was, now, policy):
    if was["key"] != now["key"]:
        return False
    n0, n1, g0, g1 = was["items"], now["items"], was["good"], now["good"]
    pooled = Fraction(g0 + g1, n0 + n1)
    variance = pooled * (1 - pooled) * (Fraction(1, n0) + Fraction(1, n1))
    far = (Fraction(g1, n1) - Fraction(g0, n0)) ** 2 > Fraction(policy["drift"]["z_milli"], 1000) ** 2 * variance
    if policy["goal"]["metric"] == "good":
        return far
    then, new = was["rounds"], now["rounds"]
    before, after = then[len(then) // 2], new[len(new) // 2]
    apart = then[-1] < new[0] or new[-1] < then[0]
    return far or (apart and abs(after - before) > Fraction(policy["drift"]["speed_ppm"], PPM) * before)


def verdict(e):
    policy, metric = e["policy"], e["policy"]["goal"]["metric"]
    ours, theirs = rows_of(e["candidate"], e["draw"]), rows_of(e["best"], e["draw"])
    flat = [(good(a), good(b)) for x, y in zip(ours, theirs) for a, b in zip(x, y)]
    if metric == "good":
        wins, losses = sum(a and not b for a, b in flat), sum(b and not a for a, b in flat)
    else:
        effect = policy["goal"]["min_effect_ppm"]
        wins = sum(beats(metric, measure(metric, a), measure(metric, b), effect) for a, b in zip(ours, theirs))
        losses = len(e["draw"]) - wins
    p = tail_ppb(wins + losses, wins, PPM // 2)
    a, b = (shared(metric, e[arm]["record"], policy["free"]) for arm in ("best", "candidate"))
    same = {q for q in a.keys() & b.keys() if canon(a[q]) == canon(b[q])}
    differs = sorted((a.keys() | b.keys()) - same, key=str.encode)
    candidate_good = sum(x for x, _ in flat)
    floors = [f["min_ppm"] for f in policy.get("floors", [])]
    fault, audit = e.get("fault"), e["level_ppb"] == 0
    middle = {arm: accepted(metric, e[arm], e["draw"])["rounds"][len(e["draw"]) // 2] for arm in ("best", "candidate")}
    if audit:
        below = any(Fraction(candidate_good, len(flat)) < Fraction(f, PPM) for f in floors)
        gain = beats(metric, middle["candidate"], middle["best"], 0)
    else:
        below = any(tail_ppb(len(flat), candidate_good, f) > e["level_ppb"] for f in floors)
        gain = p <= e["level_ppb"]
    if fault is not None:
        outcome = ("void", "broken_off")
    elif not e["best"]["verified"]:
        outcome = ("void", "best_unverified")
    elif e.get("accepted") and drifted(e["accepted"], accepted(metric, e["best"], e["draw"]), policy):
        outcome = ("void", "best_drifted")
    elif not e["candidate"]["verified"]:
        outcome = ("void" if audit else "fail", "unverified")
    elif audit and any(q.split(".")[0] in ("place", "load") for q in differs):
        outcome = ("void", "not_comparable")
    elif differs and not audit:
        outcome = ("fail", "not_comparable")
    elif below:
        outcome = ("fail", "below_floor")
    elif not gain:
        outcome = ("fail", "no_gain_shown")
    else:
        outcome = ("pass", "gain_shown")
    result = {
        "outcome": outcome[0],
        "reason": outcome[1],
        "level_ppb": e["level_ppb"],
        "wins": wins,
        "losses": losses,
        "p_ppb": p,
        "candidate_good": candidate_good,
        "best_good": sum(y for _, y in flat),
        "items": len(flat),
    }
    return result | ({"differs": differs} if differs else {}) | ({} if fault is None else {"fault": fault})


def evidence(rng):
    """One random exam that reaches every rule now and then."""
    metric = rng.choice(
        ["good", "good", "ttft_p50_us", "ttft_p95_us", "total_p50_us", "total_p95_us", "good_per_ks", "tokens_per_ks"]
    )
    rounds = 1 if metric == "good" else rng.randint(1, 9)
    size = rng.randint(1, 40) if metric == "good" else rng.randint(1, 4)
    draw = [[f"{n}-{i}" for i in range(size)] for n in range(rounds)]
    skill = {"best": rng.uniform(0.3, 0.9)}
    skill["candidate"] = min(0.99, skill["best"] + rng.choice([-0.1, 0, 0.3, 0.6]))
    pace = {"best": 1.0, "candidate": rng.choice([0.5, 0.9, 1.0, 1.2])}
    record = {
        "subject.weights": "a" * 64,
        "engine.options.ctx": 4096,
        "engine.options.one": 1,
        "exam.id": "e" * 64,
        "place.backend": "local",
        "load.concurrency": 1,
    }

    def rows(arm, items):
        out, now = [], 0
        for item in items:
            sent, first = now, now + int(rng.uniform(800, 1200) * pace[arm])
            now = first + int(rng.uniform(4000, 6000) * pace[arm])
            whole = rng.random() < 0.97
            row = {
                "item": item,
                "sent_us": sent,
                "tokens_out": rng.randint(1, 60),
                "correct": rng.random() < skill[arm],
            }
            row |= {"on_time": rng.random() < 0.98, "intact": whole, "ended_us": now}
            if rng.random() < 0.02:
                row |= {"sent_us": now, "ended_us": sent}
            out.append(row | ({"first_us": first} if whole or rng.random() < 0.5 else {}))
        return out[: rng.choice([len(out)] * 9 + [len(out) - 1])]

    def arm(name, change):
        return {
            "recipe": digest(name),
            "record": record | change,
            "verified": rng.random() < 0.95,
            "rounds": [rows(name, items) for items in draw],
        }

    changes = [{"subject.weights": "b" * 64}] * 6 + [
        {"engine.options.ctx": 8192},
        {"place.backend": "modal"},
        {"subject.lora": "c" * 64},
        {"engine.options.one": True},
        {"engine.options.none": None},
    ]
    policy = {
        "line": "extract",
        "family": "extract",
        "main": True,
        "exam": "e" * 64,
        "anchor": {"weights": "a" * 64, "engine": {"adapter": "mlx"}, "sampling": {"temperature": "0.7"}},
        "place": {"backend": "local", "max_seconds": 600},
        "goal": {"metric": metric, "min_effect_ppm": rng.choice([10_000, 50_000, 100_000])},
        "free": ["subject.weights"],
        "alpha_ppb": 50_000_000,
        "bet_ppm": 100_000,
        "disagree_ppm": 100_000,
        "rounds": rounds,
        "round_items": size,
        "drift": {"z_milli": 3290, "speed_ppm": 100_000},
    }
    if rng.random() < 0.5:
        policy["floors"] = [{"min_ppm": rng.choice([1, 200_000, 500_000, 999_999])}]
    e = {"policy": policy, "attempt": 1, "level_ppb": rng.choice([4_535_000, 47_500_000, 300_000_000]), "draw": draw}
    e |= {"best": arm("best", {}), "candidate": arm("candidate", rng.choice(changes))}
    if rng.random() < 0.5:
        e["accepted"] = accepted(metric, e["best"], draw)
        if rng.random() < 0.3:
            e["accepted"] |= rng.choice([{"good": 0}, {"rounds": [1] * rounds}, {"key": "f" * 64}])
    if rng.random() < 0.05:
        e["fault"] = rng.choice(["", "best_drifted"])
    return e


def vectors():
    rng = random.Random(20261229)
    values = [None, True, {}, [], 0, -(2**63), 2**63 - 1, {"b": 1, "a": {"é": "ü", "z": []}, "": "", "a.b": 2}]
    values += ['\u0000\u0007\b\t\n\f\r\u001f"\\/\u007f\u2028😀', {"\uffff": 1, "😀": 2, "\ue000": 3}, "e\u0301", "é"]
    exams, wanted = [], {(goal, reason) for goal in ("good", "speed") for reason in REASONS}
    while wanted or len(exams) < 40:
        e = evidence(rng)
        goal = "good" if e["policy"]["goal"]["metric"] == "good" else "speed"
        case = (goal, verdict(e)["reason"])
        if case in wanted or len(exams) % 3 == 0 or not wanted:
            exams.append(e)
        wanted.discard(case)
    audits = {}
    for e in (e | {"level_ppb": 0} for e in exams):
        audits.setdefault((e["policy"]["goal"]["metric"] == "good", verdict(e)["reason"]), e)
    apart = audits.pop((False, "not_comparable"))
    exams += audits.values()
    won = next(e for e in exams if e["policy"]["goal"]["metric"] == "good" and verdict(e)["outcome"] == "pass")
    for change in ({"subject.weights.type": "FP16"}, {"subject.weights": "b" * 64}):
        record = won["best"]["record"] | {"engine.adapter": "sglang"} | change
        policy = won["policy"] | {"free": ["engine"]}
        exams.append(won | {"policy": policy, "candidate": won["candidate"] | {"record": record}})
    exams.append(apart)
    for reason in ("gain_shown", "no_gain_shown"):
        audit = audits[False, reason]
        for change in ({"place.device": "B"}, {"load.concurrency": 2}, {"engine.options.ctx": 1}):
            record = audit["candidate"]["record"] | change
            exams.append(audit | {"candidate": audit["candidate"] | {"record": record}})
    return {
        "canon": [{"value": v, "bytes": canon(v).decode(), "digest": digest(v)} for v in values],
        "hmac": [
            {"key": k.hex(), "message": m, "mac": hmac.new(k, m.encode(), hashlib.sha256).hexdigest()}
            for k, m in [(bytes(32), ""), (bytes(range(32)), "items:0"), (b"\xff" * 32, "é" * 100)]
        ],
        "level": [
            {"allowance": w, "bet": b, "level": level(w, b), "debit": debit(level(w, b))}
            for w in (0, 1, 999, 47_500_000, 1_234_567_890)
            for b in (1, 100_000, 500_000, 1_000_000)
        ],
        "tail": [
            {"n": n, "hits": hits, "ppm": ppm, "tail": tail_ppb(n, hits, ppm)}
            for n in (0, 1, 8, 101)
            for hits in sorted({0, min(n, 1), n // 2, (n + 1) // 2, n})
            for ppm in (1, 500_000, 900_000, 999_999)
        ],
        "exams": [{"evidence": e, "digest": digest(e), "verdict": verdict(e)} for e in exams],
    }


if __name__ == "__main__":
    VECTORS.write_text(json.dumps(vectors(), ensure_ascii=False, separators=(",", ":")) + "\n")
