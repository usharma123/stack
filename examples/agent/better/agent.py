"""The first agent, and then code looks at three fields and asks the model again for one that cannot be right."""

import json
import pathlib
import re

FIELDS = {
    "name": (r"[A-Z]\w+ [A-Z]\w+", "Who wrote this message and orders the goods? Answer with the full name only."),
    "item": (
        r"[a-z]+( [a-z]+)?",
        "Which goods are ordered in this message? Answer with the goods only, without a number.",
    ),
    "city": (r"[A-Z]\w+", "To which city must the goods be sent? Answer with the city only."),
}
"""What a field looks like, and how to ask for it alone."""


def ask(*messages):
    print(json.dumps({"ask": messages}), flush=True)
    return json.loads(input())["text"]


prompt = pathlib.Path(__file__).with_name("prompt.txt").read_text()
question = json.loads(input())["messages"]
answer = ask({"role": "system", "content": prompt}, *question)
message = question[-1]["content"].split("\n\n")[-1]


def fits(shape, value):
    return isinstance(value, str) and re.fullmatch(shape, value) and value in message


try:
    order = json.loads(re.search(r"\{.*\}", answer, re.DOTALL)[0])
    for field, (shape, again) in FIELDS.items():
        if not fits(shape, order.get(field)):
            said = ask({"role": "user", "content": f"{message}\n\n{again}"}).strip(" .\n")
            order[field] = said if fits(shape, said) else order.get(field)
    answer = json.dumps(order)
except (TypeError, ValueError):
    pass
print(json.dumps({"answer": answer}))
