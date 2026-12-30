#!/usr/bin/env python3
"""Questions about short order messages, each with the JSON it asks for.

Asked by Stack it is a generator: the item with a number follows from the seed and the number alone. By hand,
`./items.py SEED COUNT > items.jsonl` writes items to practise on.
"""

import hashlib
import json
import random
import sys

THINGS = ["desk lamps", "steel bolts", "notebooks", "garden chairs", "ink cartridges", "coffee mugs", "power cables"]
THINGS += ["paint rollers", "door handles", "water filters", "wool blankets", "bike helmets", "label printers"]
PEOPLE = ["Ana Duarte", "Tom Becker", "Priya Nair", "Lucas Meyer", "Sofia Rossi", "Omar Haddad", "Mei Tanaka"]
PEOPLE += ["Erik Lund", "Nadia Petrova", "Joao Costa", "Clara Weiss", "Sam Okafor"]
CITIES = ["Lisbon", "Hamburg", "Chennai", "Lyon", "Turin", "Amman", "Osaka", "Bergen"]
CITIES += ["Sofia", "Porto", "Vienna", "Lagos"]
MONTHS = ["January", "February", "March", "April", "May", "June", "July", "August"]
MONTHS += ["September", "October", "November", "December"]
WORDS = {2: "two", 3: "three", 4: "four", 6: "six", 8: "eight", 10: "ten", 12: "a dozen", 20: "twenty", 24: "two dozen"}

FORMS = [
    "Hi, this is {person}. Please send {count} {thing} to our {city} office by {day}.{extra}",
    "{person} here. We need {count} {thing} in {city} no later than {day}.{extra}",
    "Order from {person}: {count} {thing}, deliver to {city}, due {day}.{extra}",
    "Could you ship {count} {thing} to {city}? They have to arrive by {day}. Thanks, {person}.{extra}",
    "Following up on our call: {thing}, {count} of them, for the {city} branch, needed by {day}.{extra} Best, {person}",
]
EXTRAS = [
    "",
    "",
    " The {old} we ordered last time were fine.",
    " Do not send them to {other}, that office has closed.",
    " {colleague} will sign for the delivery.",
    " We first said {wrong}, but that was a mistake.",
]
ASK = 'Read the message and answer with JSON only, with the keys "name", "item", "quantity" (a number), "city" and "due" (YYYY-MM-DD).\n\n'


def item(seed, n):
    rng = random.Random(hashlib.sha256(f"{seed}:{n}".encode()).digest())
    person, colleague = rng.sample(PEOPLE, 2)
    thing, old = rng.sample(THINGS, 2)
    city, other = rng.sample(CITIES, 2)
    count, wrong = rng.sample([*WORDS, *range(15, 400, 7)], 2)
    month, day, year = rng.randint(1, 12), rng.randint(1, 28), rng.randint(2025, 2028)
    name = MONTHS[month - 1]
    date = rng.choice([f"{day} {name} {year}", f"{name} {day}, {year}", f"{day:02}/{name[:3]}/{year}"])
    extra = rng.choice(EXTRAS).format(old=old, other=other, colleague=colleague, wrong=wrong)
    said = WORDS.get(count, str(count)) if rng.random() < 0.7 else str(count)
    text = rng.choice(FORMS).format(person=person, count=said, thing=thing, city=city, day=date, extra=extra)
    due = f"{year}-{month:02}-{day:02}"
    reference = {"name": person, "item": thing, "quantity": count, "city": city, "due": due}
    return {"input": ASK + text, "reference": reference, "deadline_ms": 20000}


if __name__ == "__main__":
    if len(sys.argv) == 3:
        for n in range(int(sys.argv[2])):
            print(json.dumps(item(sys.argv[1], n)))
    else:
        asked = json.load(sys.stdin)["in"]
        print(json.dumps({"ok": [item(asked["seed"], n) for n in asked["numbers"]]}))
