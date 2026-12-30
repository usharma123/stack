#!/usr/bin/env python3
"""Download the questions of GSM8K: `practice.jsonl` from its training part, and `exam.jsonl`, which is its test part.

`./questions.py [COUNT]` takes COUNT questions to practise on, 100 if it is left out. The files are those of one commit of
https://github.com/openai/grade-school-math, under the MIT licence.
"""

import hashlib
import json
import sys
import urllib.request

DATA = "https://raw.githubusercontent.com/openai/grade-school-math/3101c7d5072418e28b9008a6636bde82a006892c"
PARTS = {
    "practice": ("train", "17f347dc51477c50d4efb83959dbb7c56297aba886e5544ee2aaed3024813465"),
    "exam": ("test", "3730d312f6e3440559ace48831e51066acaca737f6eabec99bccb9e4b3c39d14"),
}

count = int(sys.argv[1]) if sys.argv[1:] else 100
for name, (part, digest) in PARTS.items():
    with urllib.request.urlopen(f"{DATA}/grade_school_math/data/{part}.jsonl") as answer:
        data = answer.read()
    if hashlib.sha256(data).hexdigest() != digest:
        sys.exit(f"{part}.jsonl is not the file it should be")
    with open(f"{name}.jsonl", "w") as file:
        for line in data.splitlines()[: count if name == "practice" else None]:
            one = json.loads(line)
            print(json.dumps({"input": one["question"], "reference": one["answer"].split("#### ")[1]}), file=file)
