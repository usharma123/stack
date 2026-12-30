#!/usr/bin/env python3
"""A scorer: the last word of the answer is the reference."""

import json
import re
import sys


def right(one):
    return re.findall(r"\w+", one["answer"].lower())[-1:] == [one["reference"]]


asked = json.load(sys.stdin)["in"]
print(json.dumps({"ok": [right(one) for one in asked["answers"]]}))
