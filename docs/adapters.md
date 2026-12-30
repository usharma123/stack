# Adapters

Stack does not know how to start a model, where to run it, or when an answer is right. Small programs tell it. You can write four kinds:

| Kind | What it does | Example |
|---|---|---|
| Generator | Makes the questions of an exam | [`parity.py`](../examples/parity/parity.py) |
| Scorer | Marks answers | [`last_word.py`](../examples/parity/last_word.py) |
| Engine | Says how to start a program that answers questions, and what it runs | [`rules.py`](../examples/parity/rules.py) |
| Backend | Starts programs somewhere, and stops them | [`plain.py`](../examples/parity/plain.py) |

This page explains them with an example that needs no model and no GPU. The question is whether a number is even or odd. The engine is not a
model but a list of rules, which is also a good way to find out how far you get without one.

The exact contract, with every operation and every field, is in the [design](DESIGN.md#adapters). The built-in engines are
[`mlx.py`](../adapters/mlx.py), [`llamacpp.py`](../adapters/llamacpp.py), [`vllm.py`](../adapters/vllm.py) and [`sglang.py`](../adapters/sglang.py).

## Try it

From an empty directory beside the source of Stack, with `stack` built as in the [README](../README.md#build-it-from-source):

```sh
cp ../stack/examples/parity/* .
./parity.py dev 100 > dev.jsonl
stack init
stack run first.json --wait 300
mkdir .stack/backends
cp plain.py .stack/backends/plain
stack run better.json --wait 300
stack seal policy.json
stack submit parity r2 --wait 300
```

The first recipe always says "even" and gets 53 of 100 right. The second looks at the last digit and gets 100. It also runs on the new
backend. The exam, with 59 questions, ends with a pass.

It also runs on a [rented machine](experiments.md#on-a-rented-machine), for about a cent. Do the same in another empty directory, without `plain.py`. Before
`stack run`, write `"place": { "backend": "modal", "gpus": 0, "max_seconds": 120 }` in the three files that have a `place`, and allow the money with `stack grant 1`.

## How Stack calls a program

An adapter may be written in any language. Stack starts it anew each time it wants something from it, writes one JSON object to its standard input, and
reads one from its standard output.

```text
{"v": 1, "op": "score", "in": {"answers": [{"input": "Is 4 even or odd?", "reference": "even", "answer": "It is Even."}]}}
{"ok": [true]}
```

- `op` is what Stack wants, and `in` is what it gives.
- If the program can do it, it answers `{"ok": …}`.
- If it cannot do it as asked, it answers `{"refuse": {"code": "unsupported", "why": "…"}}` and ends with exit code 0. Stack shows `why` to the one who asked. A program
  must refuse and never do something else instead, such as rounding a number or ignoring a setting. `code` is `unsupported`, `unknown_option`, `wrong_format`, `too_big`,
  `over_limit`, `no_capacity` or `conflict`. `field` can name the setting, and `needs` the format it takes. There are no other codes and fields.
- Any other answer, and any other exit code, counts as a failure of the program. The one who asked then sees what was wrong with the answer, or what
  the program wrote to its standard error. If a program of an exam
  fails, this goes to `.stack/judge/<run>.log`, for the owner only, because it may contain questions.

A generator, a scorer and an engine are stored with the experiment. Write their path in the file. A path may name a file or a directory with
one executable file in it. Make the file executable with `chmod +x`.

## A scorer

It gets all answers of a measurement, or of a round of an exam, at once and returns `true` or `false` for each, in the same order. This one looks at the last word:

```python examples/parity/last_word.py
#!/usr/bin/env python3
"""A scorer: the last word of the answer is the reference."""

import json
import re
import sys


def right(one):
    return re.findall(r"\w+", one["answer"].lower())[-1:] == [one["reference"]]


asked = json.load(sys.stdin)["in"]
print(json.dumps({"ok": [right(one) for one in asked["answers"]]}))
```

An experiment or an exam uses it with `"scorer": { "program": "last_word.py" }`. It has ten minutes. An answer that did not arrive completely is wrong, whatever the
scorer says.

## A generator

It gets a `seed` and a list of `numbers`, and returns one question for each number:

```python examples/parity/parity.py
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
```

- The same seed and number must always give the same question. Take all randomness from the two, as here.
- Neighbouring numbers may give questions that are alike. Two equal questions count as one, and Stack asks for more.
- It must be able to make far more questions than the exams will use.
- Called with a word and a count, this one also writes questions to practise on. That is not part of the contract.

An exam uses it with `"pool": { "generator": "parity.py" }`.

## An engine

An engine has two parts: the adapter, which Stack asks, and the server, which answers the questions. In [`rules.py`](../examples/parity/rules.py) both are in one
file. Stack asks the adapter three things:

| `op` | What the example does |
|---|---|
| `plan` | Returns the command that starts the server. `{mount:weights}`, `{host}` and `{port:http}` in it become a directory, the address to listen on, and a port. It refuses what the server would ignore |
| `probe` | Asks the server `say ready`, and says whether an answer came. No exam has that question |
| `identity` | Asks the server what it runs |

Five things matter most:

- **The server** must answer `/v1/chat/completions` as a stream. An answer is complete only if a `finish_reason` (`stop`, `length` or `tool_calls`), the number of
  `completion_tokens` and `[DONE]` arrived, and no error. One that ends with `length` must have as many tokens as `max_tokens` allows. Otherwise it does not count as good.
- **`expect`** in the plan lists what must be true while the server runs, by path, such as `engine.options.ctx`. Every option of the recipe must be in it, and
  the plan must use the LoRA adapter if the recipe has one. Otherwise nothing is started.
- **`identity`** returns what is true, by the same paths, and always `engine.build`, a text with the name and version of the server. Without it the run fails. Read it back from the server, and
  do not repeat the plan. If the two differ, a measurement shows a doubt and an exam does not accept the version.
  If it fails, for example because the network did, Stack asks again for up to a minute, as long as the backend says that the server's program runs.
- **An engine that asks a model itself**, such as [one for agents](exams.md#an-agent-as-the-candidate), says in `usage.calls` how often it did for an answer, and in `identity` as `engine.outside`
  which model it asks that runs somewhere else. The result of an exam shows both.
- **`mutable`** in `identity` says whether a request could change the weights or the settings. If so, an exam does not accept the version.

A recipe uses it with `"engine": { "adapter": "rules.py" }`:

```json examples/parity/better.json
{
  "hypothesis": "The last digit decides",
  "place": { "backend": "plain", "gpus": 0, "max_seconds": 60 },
  "measure": {
    "recipe": { "weights": "digits.txt", "engine": { "adapter": "rules.py" } },
    "items": "dev.jsonl",
    "scorer": { "program": "last_word.py" }
  }
}
```

The server may run on another machine, which does not have your file. So the plan brings the text of `rules.py` along in a variable, as the built-in engines do,
and starts it with `python3 -c`.

## A backend

A backend starts programs and must know at any time what became of them. It is a program in `.stack/backends`, and its file name is the name that
`place.backend` uses. [`plain.py`](../examples/parity/plain.py) starts programs on this machine's CPU, in about 160 lines.

It has eight operations: `describe`, `quote`, `submit`, `find`, `observe`, `stop`, `logs` and `fetch`. A ninth, [`keep`](DESIGN.md#adapters), spares a backend far away
from getting back what it has just given out, and can be left out, and so can a tenth, `holds`, which is for one that can fetch [from the Hugging Face Hub](DESIGN.md#adapters) by itself. What makes a backend hard is that anything may die at any moment.
These are the promises that Stack builds on, and how the example keeps them:

| Promise | In `plain.py` |
|---|---|
| The same order twice starts one program. Another order with the same key is refused with `conflict` | The key is the name of a directory. The order in it is compared |
| If `find` finds nothing, that key can never start anything again | It makes the directory, so a late `submit` finds it taken |
| A program ends after `max_seconds`, even if Stack is gone | A keeper process of its own watches it |
| `stop` answers only when nothing of the launch runs, and `observe` says `ended` or `lost` only then, with what it cost. If `stop` is not sure, it fails | The keeper and the program hold a lock. Both look whether it is free |
| `quote` says the most that a launch can cost | 0 |

If your backend can tell that nobody asks an engine, let `describe` say `"idle": true`. It then gets `idle_seconds` and `yield_seconds` of a [`serve`](experiments.md#an-engine-that-nobody-asks),
and must end the engine as they say, with the reason `idle`, but never during an answer. If `describe` does not say so, Stack refuses these fields, as it does for the example.

It may also say in `seconds` how long a program ran that has ended. The example does not, so for a job with [one limit for all its starts](experiments.md#one-limit-for-all-starts) each start counts as all that it was allowed.

If the keeper itself is killed, nobody ends the program in time. The backend `local` sets an alarm in the program for this case. The example leaves it out.

[`modal.py`](../adapters/modal.py) is a backend for machines far away. Its state is at Modal, and each promise holds even if the network fails in the middle. The
[design](DESIGN.md#modal) says how.

The tests in [`tests/backend.rs`](../tests/backend.rs) check these promises for each backend of this repository. To test your own, add it there.
[`adapters/tests/fakes`](../adapters/tests/fakes) has a backend and an engine that break the contract in many ways, to show what Stack must survive.
