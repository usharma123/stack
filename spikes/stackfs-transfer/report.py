"""Validate a complete benchmark and regenerate the decision tables from its JSON."""
from collections import Counter
from itertools import product
import json
from statistics import median
import sys

from bench import ARMS, CASES
from capture import require


def validate(data):
    rounds = range(8)
    cases = Counter(product(CASES, rounds))
    require(Counter((case, i) for case, i, _ in data["captures"]) == cases, "missing or repeated capture")
    expected = Counter(product(CASES, rounds, ARMS))
    require(Counter(tuple(s[:3]) for s in data["samples"]) == expected, "missing or repeated arm")
    require(len({data["trees"][c][0] for c in CASES}) == 1, "mixed bases")
    require(data["seed"][0] == "seed", "missing seed cost")
    for arm, tx, rx, sent, received, ms in [data["seed"], *(s[2:] for s in data["samples"])]:
        require(sent >= tx > 0 and received >= rx >= 0 and ms > 0, f"invalid measurement for {arm}")
    seed, first, second = data["postgres"]
    require(seed["initialized"] == ["seed"] and seed["other_repo_snapshots"] == 0, "invalid seed")
    require(len({r["project"] for r in data["postgres"]}) == 1 and
            len({r["data"] for r in data["postgres"]}) == 3 and first["port"] != second["port"],
            "invalid isolation evidence")
    for row, marker in zip((first, second), ("a", "b")):
        require(row["rows"] == [marker, "seed"] and row["repeat_skipped"] and not row["initialized"],
                "invalid restore")


def table(title, rows):
    print(title + "\n")
    print("| Method | Clean | Small | Large files | Many files |")
    print("|---|---:|---:|---:|---:|")
    for name, values in rows.items():
        print("|", name, "|", " | ".join(f"{v:,}" for v in values), "|")
    print()


def report(data):
    validate(data)
    samples = {(case, i, arm): (tx + rx, sent + received, ms)
               for case, i, arm, tx, rx, sent, received, ms in data["samples"]}
    for k, label in enumerate(("Application bytes", "OpenSSH bytes", "Elapsed milliseconds")):
        rows = {arm: [median(samples[case, i, arm][k] for i in range(1, 8))
                      for case in CASES] for arm in ARMS}
        if k == 2:
            rows["capture"] = [median(ms for name, i, ms in data["captures"] if name == case and i)
                               for case in CASES]
        table(label, rows)


if __name__ == "__main__":
    report(json.load(sys.stdin))
