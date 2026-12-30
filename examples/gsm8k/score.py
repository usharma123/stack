#!/usr/bin/env python3
"""A scorer that marks GSM8K as `strict-match` of lm-eval does: the first `####` with a number right after it, and nothing else."""

import json
import re
import sys


def plain(number):
    return re.sub(r"\.$", "", number.replace(",", ""))


def right(one):
    found = re.search(r"#### (-?[0-9.,]+)", one["answer"])
    return found is not None and plain(found[1]) == plain(one["reference"])


asked = json.load(sys.stdin)["in"]
print(json.dumps({"ok": [right(one) for one in asked["answers"]]}))
