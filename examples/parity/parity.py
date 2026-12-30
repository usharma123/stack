#!/usr/bin/env python3
"""A generator: is a number even or odd?"""

import json
import random
import sys


def item(seed, n):
    number = random.Random(f"{seed}:{n}").randrange(1_000_000)
    return {"input": f"Is {number} even or odd?", "reference": ["even", "odd"][number % 2]}


if len(sys.argv) == 3:
    for n in range(int(sys.argv[2])):
        print(json.dumps(item(sys.argv[1], n)))
else:
    asked = json.load(sys.stdin)["in"]
    print(json.dumps({"ok": [item(asked["seed"], n) for n in asked["numbers"]]}))
