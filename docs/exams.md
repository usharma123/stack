# Exams

An exam decides whether a new version is better than the best one so far. This page is for the owner, who sets the rules, and for
anyone who reads a verdict. The examples continue the first experiment in the [README](../README.md).

Why an exam, when you can measure? Someone who tries twenty prompts on the same hundred questions will find one that does well on
these hundred, by luck. An exam asks new questions, and it asks more of a candidate the more often others have failed.

| Word | Meaning |
|---|---|
| Exam | Where the questions come from, and how answers are marked |
| Policy | The owner's rules for one Line: which exam, what counts as better, what may change |
| Line | A series of versions of one recipe |
| Anchor | Version 0 of a Line. The policy names it |
| Best | The version that candidates compete with |
| Serving | The version that `stack export` writes. No program runs because of it |
| Candidate | The recipe that someone submits |
| Family | Lines that answer the same question. They share one allowance |
| Allowance | How much a family may still risk to keep something that is no better. Every exam takes some of it |

## The exam

```json examples/extract/exam.json
{
  "pool": { "generator": "items.py" },
  "scorer": "json",
  "load": { "concurrency": 4 }
}
```

`pool` is one of two things:

- `{ "generator": "items.py" }`: a program that makes questions. It does not run out, as long as it can make enough different ones. The
  [guide to adapters](adapters.md) shows how to write one.
- `{ "items": "held-out.jsonl" }`: a file with questions, in the [form that measurements use](experiments.md#measuring). Each question is used
  once and never again, so the file is used up at some point.

`scorer` and `load` are the same as in a measurement.

For example, with a file:

```json held-out.json
{
  "pool": { "items": "held-out.jsonl" },
  "scorer": "exact"
}
```

Give agents other questions to practise on, and keep the file of the exam out of their sight. For a generator, the secret is a random number
that Stack makes when you seal the exam. It decides which questions are drawn. An exam leaves out every question that an earlier exam or a
measurement in this project has asked. Stack cannot know what someone tried elsewhere.

## The policy

```json examples/extract/policy.json
{
  "line": "orders",
  "family": "orders",
  "main": true,
  "exam": "exam.json",
  "anchor": {
    "weights": "model",
    "engine": { "adapter": "mlx" },
    "sampling": { "temperature": 0, "max_tokens": 200 }
  },
  "place": { "backend": "local", "max_seconds": 900 },
  "goal": { "metric": "good", "min_effect_ppm": 100000 },
  "free": ["subject", "sampling"],
  "alpha_ppb": 100000000,
  "bet_ppm": 100000,
  "disagree_ppm": 300000,
  "drift": { "z_milli": 4000, "speed_ppm": 300000 }
}
```

| Field | Meaning |
|---|---|
| `line` | The name of the Line |
| `family`, `main` | The name of the family, and whether this is its main Line. Only a pass on the main Line earns allowance |
| `exam` | The file of the exam, or the name of one that is sealed |
| `anchor` | The recipe to start from |
| `place` | Where exams run, as in an experiment |
| `goal` | `metric` is what must get better, and `min_effect_ppm` the gain that you look for, in parts per million |
| `floors` | Shares of good answers that a candidate must show in any case, such as `[{ "min_ppm": 400000 }]` for 40%. Optional |
| `free` | What a candidate may change. Everything else must be the same as in the best version |
| `alpha_ppb`, `bet_ppm` | How much luck you accept, and how much of the allowance one exam risks. See [below](#the-allowance) |
| `disagree_ppm` | The share of questions on which two versions will probably differ. It only decides the size of the exam |
| `rounds`, `round_items` | For speed: how many rounds at least, and how many questions in each. For quality leave them out |
| `drift` | How far the best version may be from its own record. See [below](#when-the-best-version-changes) |
| `audit_every` | After how many kept versions the best one must pass an [audit](#audits) before anyone can submit again. Optional |

`stack seal policy.json` seals the exam too if the policy names its file. It answers with the size of the next exam as `next_exam`, and says as `exams_without_a_pass` how many exams in a row can fail before
no other one is possible: `allowance` is how many [the allowance](#the-allowance) pays for, 1000 at most, and `questions` for how many the file has enough questions, if there is a file, after those of an [audit](#audits) that is due. The smaller number counts. If there can be no exam at the
moment, for example because the family is taking one or there are too few questions, it says why as `no_exam_now`. The rules are sealed all the same.

Before an exam is sealed, Stack asks its generator for one question and its scorer for one mark, or reads the whole file with
questions. For a policy, it also draws the questions of the next exam, to see that there are enough. So most mistakes show now and not when an
exam is taken. A scorer that fails later, on a real answer, makes that exam [void](#void-exams).

Nobody can edit a sealed policy, but you can seal another one for the same Line. The Line keeps its versions and gets the new rules, with
the new anchor as version 0. A family keeps its `alpha_ppb` and `bet_ppm` for good, and a Line stays in its family.

### What may change

`free` lists paths. A path covers everything under it.

| Path | What it frees |
|---|---|
| `subject` | The weights, the LoRA adapter and the system prompt. Also one by one: `subject.weights`, `subject.lora`, `subject.system` |
| `sampling` | All fields of `sampling`. Also one, such as `sampling.max_tokens` |
| `engine.options` | All options of the engine. Also one, such as `engine.options.ctx` |
| `engine` | The engine itself, its version and its options, and what it reports about the weights that it has loaded, such as their type. The weights must stay the same files |

`exam`, `place` and `load` can never be free: both versions must meet the same conditions.

### Quality or speed

With the metric `good`, both versions answer the same questions once. What counts are the questions on which they disagree: the
candidate must win clearly more of them than it loses. `min_effect_ppm` decides how many questions are asked. With 100000 the exam is large
enough to find a gain of 10 good answers in 100, at least four times out of five. A smaller gain passes too if the exam shows it.

The other metrics are about speed: `ttft_p50_us`, `ttft_p95_us`, `total_p50_us`, `total_p95_us`, `good_per_ks` and `tokens_per_ks`. The
[page on experiments](experiments.md#what-the-result-means) explains them. For these, an exam has several rounds. The candidate wins a round if it is
better by at least `min_effect_ppm`: 100000 is a tenth. Everything else is a lost round.

This policy asks for faster answers, lets only the engine's options change, and wants at least 40% good answers:

```json fast.json
{
  "line": "orders-fast",
  "family": "orders-fast",
  "main": true,
  "exam": "exam.json",
  "anchor": {
    "weights": "model",
    "system": "Answer with one JSON object. Example: {\"name\": \"Ben Hall\", \"item\": \"green tents\", \"quantity\": 12, \"city\": \"Oslo\", \"due\": \"2026-05-03\"}",
    "engine": { "adapter": "mlx", "options": { "parallel": 1 } },
    "sampling": { "temperature": 0, "max_tokens": 200 }
  },
  "place": { "backend": "local", "max_seconds": 900 },
  "goal": { "metric": "total_p50_us", "min_effect_ppm": 100000 },
  "floors": [{ "min_ppm": 400000 }],
  "free": ["engine.options"],
  "alpha_ppb": 100000000,
  "bet_ppm": 100000,
  "disagree_ppm": 300000,
  "rounds": 5,
  "round_items": 40,
  "drift": { "z_milli": 4000, "speed_ppm": 300000 }
}
```

Without a floor, a version that is fast and wrong would win. If a floor needs more questions than `rounds` and `round_items` give, the exam has more in each round.

## The allowance

If ten candidates are no better than the best version, one of them may still win its exam by luck. The allowance limits this.

- `alpha_ppb` is how much luck you accept in the long run, in parts per billion. With 100000000, which is 0.1, the average number of versions that
  a family keeps although they bring nothing is at most 0.1 times one more than the number it keeps. So of nine kept versions, on average at most
  one brought nothing.
- `bet_ppm` is how much of the allowance one exam puts at risk. 100000 is a tenth of it.

From these follows the **level** of each exam, `level_ppb`: a candidate that is no better may pass with at most this chance. The first exam of the
example has a level of 0.83%. A candidate that fails uses up a part of the allowance, so the next exam is stricter and longer. A pass on the main
Line gives the charge back and adds `alpha_ppb`, so the next exam is easier: in the example 1.6% and 279 questions.

This is what happens in the example if one candidate after the other fails:

| Failed before | Level | Questions |
|---|---|---|
| 0 | 0.83% | 325 |
| 1 | 0.76% | 332 |
| 4 | 0.57% | 351 |
| 9 | 0.35% | 384 |
| 25 | 0.070% | 497 |
| 40 | 0.015% | 602 |
| 87 | 0.00010% | 933 |
| 88 | The allowance is spent. Nobody can submit | |

### How large a bet

Most ideas bring nothing, so a Line must still be able to keep a good one after many that failed. A large bet makes the first exams short, and soon there are none. With `alpha_ppb` 100000000, a gain to find of 10
in 100 and versions that differ on 30 in 100:

| `bet_ppm` | First exam | If the first exam had only 212 questions, it would show the gain in | Exam after 25 fails | Exams without a pass |
|---|---|---|---|---|
| 500000 | 212 questions at 4.1% | 80 of 100 cases | none | 16 |
| 200000 | 277 at 1.7% | 67 of 100 | 649 questions at 0.0074% | 45 |
| 100000 | 325 at 0.83% | 57 of 100 | 497 at 0.070% | 88 |
| 50000 | 374 at 0.41% | 47 of 100 | 454 at 0.13% | 166 |

So 100000 costs half as many questions again in the first exam. Stack asks them, so that every exam shows the gain four times out of five. After four fails it is the other way round: the next exam has 351 questions, and with 500000
it has 395. 25 fails in a row take 10140 questions. A program that makes questions has them. A file of a thousand or two is used up after a few exams, whatever the bet, so there a large one, with short first exams, is as good.
What helps then is more questions, or a larger `min_effect_ppm`.

If the allowance is spent, the owner can seal a policy for a new family, with a new Line. That starts a new count, so do it for a new question and not to get
another try.

## What an exam costs in questions

The first exam with `alpha_ppb` 100000000 and `bet_ppm` 100000:

| Gain to find, `min_effect_ppm` | Differ on, `disagree_ppm` | Questions |
|---|---|---|
| 20 in 100 | 50 in 100 | 136 |
| 10 in 100 | 30 in 100 | 325 |
| 5 in 100 | 30 in 100 | 1290 |
| 5 in 100 | 10 in 100 | 435 |
| 3 in 100 | 10 in 100 | 1209 |
| 2 in 100 | 10 in 100 | 2697 |
| 1 in 100 | 5 in 100 | 5394 |

Half the gain takes about four times as many questions. An exam has at most 20000. `stack seal` refuses a policy that needs more, and
`stack submit <line> <recipe> --plan` shows the size of the next exam and `exams_without_a_pass` without taking it.

### How to choose the numbers

- **`min_effect_ppm`**: the smallest gain that is worth a new version to you.
- **`disagree_ppm`**: measure two recipes on the same practice questions, and count in their `answers` files the questions that only one of them
  got right. If you do not know, 300000 is a start. A wrong number makes exams too long or too weak. It does not let a worse version pass more often.
- **`alpha_ppb`**: 100000000 is a start. With 50000000 the first exam of the example has 367 questions, with 200000000 it has 289.
- **`bet_ppm`**: 100000 is a start, see [above](#how-large-a-bet). A family keeps it for good.
- **`floors`**: what a version must reach to be of any use. The candidate must do better than the floor to show it: of 325 questions at
  the first level, it must get 278 right (86%) for a floor of 80%.
- **`rounds`**, for speed: at a level of 0.83%, a candidate must win 7 of 7 rounds, or 10 of 11. If the level asks for more rounds than you wrote,
  the exam has more.
- **A file with questions**: it needs enough for all exams to come, not only for the first. When it has too few, the exam does not begin and
  nothing is charged.

## Taking an exam

In the README, the recipe of `r2` was submitted. Instead of a run you can name a file that holds a recipe. This one has a shorter system prompt:

```json recipe.json
{
  "weights": "model",
  "system": "Answer with one JSON object. Example: {\"name\": \"Ben Hall\", \"item\": \"green tents\", \"quantity\": 12, \"city\": \"Oslo\", \"due\": \"2026-05-03\"}",
  "engine": { "adapter": "mlx" },
  "sampling": { "temperature": 0, "max_tokens": 200 }
}
```

```sh
stack submit orders recipe.json --plan
stack submit orders recipe.json --hypothesis "One example is enough" --wait 600
```

1. Stack compares the candidate with the best version. If something differs that is not `free`, it is refused with
   `not_comparable`. If nothing differs, it is refused with `nothing_new`.
2. Both versions are started, asked one harmless question, and checked. If one does not start, does not answer or is not what its recipe says, the
   run fails. Until here the family was not charged, and stopping the run costs no allowance. If the backend takes money, the time of these starts is paid.
3. The family is charged, and new questions are taken. From now on they count as used, whatever happens.
4. Both versions answer the questions, one after the other. Chance decides which one goes first. At Modal, both engines are started once and run at the same time, so `max_seconds`
   of the policy must be enough for one start and the questions of both, or else the exam is void. On your own machine, only one engine runs at a time, and one of the two is started a second time.
   For an exam that costs money, Stack holds the price of all starts and of one to spare, in case one is lost. With one round these are three starts at Modal, and each further round adds two.
   `--plan` shows the sum as `usd_micro`. What is not needed is free again after the exam. If more starts are lost than that pays for, the exam ends with `reservation_spent`: it is
   [void](#void-exams) if the questions had begun, and otherwise charged nothing. It never costs more than was held.
5. The verdict is written down. After a pass, the candidate is the best version and the one in use.

One exam of a family runs at a time. While its questions are being asked, another submission is refused with `family_busy`. Try again later. The one who submitted sees the numbers of the verdict, and never a question or an answer.

A failed exam stays failed, and a passed one stays passed: the same submission gives the same run again, even if the owner went back since. With another `--key` or `--hypothesis`, the same recipe takes a new exam, which is
charged again. Do this only if you have a new reason to believe in it.

## Verdicts

This is the end of the exam that `recipe.json` took on our Mac, against `better.json` of the README, which was the best version until then:

```text
verdict:
  best_good: 146
  candidate_good: 169
  items: 279
  level_ppb: 15966386
  losses: 27
  outcome: pass
  p_ppb: 5836361
  reason: gain_shown
  wins: 50
```

Of 279 questions, the best version got 146 right and the candidate 169. They disagreed on 77 questions, and the candidate won 50 of them. Without a real
gain, so many wins have a chance of 0.58%. A pass needs 1.6% or less, which is the level, so this is a pass. In an earlier exam, with a `bet_ppm` of 500000 and 167 other questions, the same recipe had won only 22 of 38, a chance of 21%,
and failed. That did not show that it is no better: its gain is about as large as the exam can find, and then luck decides.

| Field | Meaning |
|---|---|
| `best_good`, `candidate_good` | The good answers of each, out of `items` |
| `wins`, `losses` | Questions that only the candidate got right, and that only the best version got right. For speed: rounds |
| `p_ppb` | How likely such a result is without a real gain, in parts per billion |
| `level_ppb` | The most that `p_ppb` may be for a pass |

If an engine asks a model itself, as [one for agents](#an-agent-as-the-candidate) does, the result has `used` beside `verdict`: the `calls` that each version made in the whole exam, and the `tokens` of all its answers. This
is told and adds no rule of its own. An answer that did not come may be missing from them. `outside` is there if the engine says that it asks a model somewhere else, such as one behind an API, which can change without anybody here seeing it.
That is the word of the adapter. It is as good as the owner's own as long as the policy does not free `engine` or `engine.adapter`, and proves nothing if it does.
Two versions that name another model there differ in their engine.

| Outcome and reason | Meaning | What to do |
|---|---|---|
| pass, `gain_shown` | The candidate is better. `kept_as` is its number in the Line, unless the rules or the Line changed during the exam | |
| fail, `no_gain_shown` | The exam did not show a gain. There may be none, or it is too small for an exam of this size | Measure more, and find a larger gain first |
| fail, `below_floor` | It is not sure enough that the candidate reaches a floor | Improve its answers, or ask the owner whether the floor is right |
| fail, `unverified` | During the exam, the candidate's engine stopped, changed, or was not what its recipe says | Read `.stack/runs/<run>.log` |
| fail, `not_comparable` | While it ran, the candidate differed in something that is not free. `differs` names it | Change only what is free |
| void, `broken_off` | The exam did not come to its end. `fault` says why | [Submit it again](#void-exams) |
| void, `best_unverified` | The best version's engine stopped, changed, or was not what its recipe says | Find out why, then submit again |
| void, `best_drifted` | The best version did not do as well, or as badly, as before | See [below](#when-the-best-version-changes) |

### Void exams

A void exam says nothing about the candidate. An exam is void if anything ends it before its verdict: someone stops the run, its driver dies, the [money](experiments.md#money) does not suffice for the next start, the scorer fails, or
the best version fails. The run counts as failed, or as stopped, so the same submission can be made again and takes a new exam. If you gave it a `--key`,
give it another one now, because a key always stands for the same run. The charge and the questions are gone
all the same: somebody may have seen them.

If the generator or the scorer failed, `.stack/judge/<run>.log` says why. The one who submitted sees only that it failed.

### When the best version changes

The best version takes part in every exam, and Stack keeps a record of how it did. If it is suddenly much better or worse, something else has
changed, such as the machine, and the comparison is worth nothing.

- `z_milli` is how far its share of good answers may be from the record, in thousandths of a standard error. A standard error is the usual size of
  chance. 4000 means four times that.
- `speed_ppm` is how far its speed may be from the record, if the goal is speed. 300000 is 30%.

If the best version misses its record in two exams in a row, the version it had beaten becomes the best again, and the family loses
what that pass had earned. The anchor has nothing before it, so its record is made anew.

## Audits

Every pass can be luck, with a small chance. And each step may cost a little of what is not the goal: a Line that gets better answers may get slower. After many
passes, nobody knows how much better the best version is than version 0, the anchor. An audit measures it:

```sh
stack audit orders --wait 600
```

It is an exam with new questions, but the anchor has the place of the best version, and the best version that of the candidate. This is the end of an audit
of the example in the [guide to adapters](adapters.md):

```text
audit:
  anchor:
    good: 30
  best:
    good: 59
  counted: true
  version: 1
kept_as: 1
verdict:
  items: 59
  losses: 0
  outcome: pass
  reason: gain_shown
  wins: 29
```

`audit` holds what both have reached: the good answers and, if the goal is speed, the metric of the goal in the middle round. `version` is the number of the audited version.
`counted` is false if the audit is void, or if the Line moved or got new rules meanwhile. Then it changes nothing, `kept_as` is empty, and you can ask for another. `wins` and `losses` count as in any exam. The verdict needs no
chance and no level, because each version between the two has passed an exam of its own:

| Outcome and reason | Meaning |
|---|---|
| pass, `gain_shown` | The best version is better than the anchor. `kept_as` is its number |
| fail, `no_gain_shown` | It is not better: it lost as many answers as it won, or more. For speed: it is not faster in the middle round |
| fail, `below_floor` | Its share of good answers is below a floor |
| void, `not_comparable` | The goal is speed, and the two ran on different devices or under different load |
| void, `unverified` | Its engine stopped, changed, or was not what its recipe says. That may be the fault of the machine, so it does not lose its place |
| void | As in any exam. `best_unverified` and `best_drifted` are about the anchor here |

- **After a fail**, the version that the best one had beaten becomes the best again, and the family loses what that pass had earned.
- **A void audit** changes nothing, and you can ask for it again. Only if the anchor missed its own record, that record is dropped, and the next audit makes a new one.
- **Every version has one audit.** Another one is refused with `audited`, unless the first did not count. Otherwise someone could repeat it until chance speaks against a good version.
- An audit takes nothing from the allowance and earns nothing. It takes new questions, as many as the first exam of the family, and time. If the backend takes money, it can use what the owner
  has kept for exams.

With `"audit_every": 5` in the policy, `stack submit` is refused with `audit_due` once five versions were kept since an audit last passed. Whoever wanted to submit runs `stack audit orders` first. If it fails,
the version before is the best one, and it is audited next, until one passes or only the anchor is left. A best version that has already passed its audit needs no other. Without `audit_every`, nobody has to run
an audit and nothing is refused, but `stack audit` works all the same. To add it to a Line that you have, seal its policy again with this field.

## Going back, and taking a version out

```sh
stack why orders
stack revert orders 0
stack export orders kept
```

`stack why orders` shows the recipe of the best version, all versions with their numbers and the run that made each, and under `tried` every exam: what the
candidate changed in the version it had to beat, and the verdict. `stack revert orders 0` makes version 0 the one in use. Candidates still
compete with the best version, unless you add `--best`. After the next pass, the new version is in use again. Going back returns no allowance.

`stack export orders kept` writes the version in use to the new directory `kept`: `weights`, `lora` if it has one, `adapter` if the engine is your
own, `recipe.json`, which names these, and `why.json` with the history. The directory works in any other project: write its `recipe.json`
into an experiment or a policy beside it.

## A public benchmark as the exam

[`examples/gsm8k`](../examples/gsm8k) makes an exam of GSM8K: 1319 problems of school maths, each with a number as its answer. With the model of the
README, in an empty directory:

```sh
cp ../stack/examples/extract/fetch.py ../stack/examples/gsm8k/* .
./fetch.py mlx-community/Qwen2.5-0.5B-Instruct-4bit a5339a4131f135d0fdc6a5c8b5bbed2753bbe0f3 model
./questions.py
stack init
stack run start.json --wait 600
stack run better.json --wait 600
stack seal policy.json
stack submit maths r2 --wait 1200
```

- `questions.py` downloads the problems of one commit and checks that they are the right ones. It takes 100 from the training part to practise on,
  and the whole test part for the exam. That is enough for four exams of this policy, even if nobody passes, and `stack seal` says so. For this reason its `bet_ppm` is 500000: a smaller one would not
  allow a fifth, only make the first longer. So this Line is for a few good candidates, not for a loop that tries dozens.
- `score.py` marks as `strict-match` of the tool lm-eval does: only the first `####` with a number right after it counts, so `#### 1,234` is right for 1234, and
  `#### $42` is wrong for 42.

On a Mac with an M5 Pro, one worked example in the system prompt took the model from 6 to 19 of the 100 practice problems. In the exam it was 34 against 13 of 212,
and the version was kept. The exam took two and a half minutes.

Two things are weaker here than with questions of your own. Everyone can read the problems and the answers, and a model may have been trained on them. And
do not compare the share of right answers with published ones: those ask all problems, and usually show the model several worked examples first.

## An agent as the candidate

A candidate need not be a model with a prompt. [`examples/agent`](../examples/agent) compares two versions of a program that asks a model. Both use the same prompt. The better one looks at the name, the
goods and the city in the answer with code, and asks the model again for one that cannot be right. The task is that of the README. In an empty directory:

```sh
cp -R ../stack/examples/agent/* .
cp ../stack/examples/extract/fetch.py ../stack/examples/extract/items.py ../stack/examples/extract/exam.json .
cat ../stack/adapters/llamacpp.py > relay/engine.py
./fetch.py Qwen/Qwen2.5-0.5B-Instruct-GGUF 9217f5db79a29953eb74d5343926648285ec7e67 relay/model qwen2.5-0.5b-instruct-q8_0.gguf
./items.py practice 100 > dev.jsonl
stack init
stack run first.json --wait 600
stack run better.json --wait 600
stack seal policy.json
stack submit orders-agent r2 --wait 600
```

The engine is [`relay.py`](../examples/agent/relay/relay.py), and what a recipe has as `weights` is the agent: a directory with `agent.py`. For each question the relay starts it anew. This is the
first version, which asks once:

```python examples/agent/first/agent.py
"""An agent that puts a prompt before the question and hands on what the model says."""

import json
import pathlib

prompt = pathlib.Path(__file__).with_name("prompt.txt").read_text()
question = json.loads(input())["messages"]
print(json.dumps({"ask": [{"role": "system", "content": prompt}, *question]}), flush=True)
print(json.dumps({"answer": json.loads(input())["text"]}))
```

- **All versions have the same model.** It is in the directory of the relay, whose name is `engine.adapter`. The policy frees `subject` alone, so an agent with another model is `not_comparable`.
- **Any engine can hold it.** Put its adapter in `relay/engine.py` and the files of the model in `relay/model`. The relay asks it without a stream, and its server must answer that too, with `usage`.
- **Half an answer is none.** An answer of the model without its `finish_reason` or its number of tokens ends the question without an answer, and so does an error, or an answer that was cut before
  `max_tokens` because the context was full. One without text that ended by itself is an empty answer, which the agent gets.
- **The relay counts.** An agent may ask the model as often as the option `calls` says, four times if it is left out. One more, and the question has no answer. The `tokens` of an answer are
  those of all its calls. The settings in `sampling` go into every call. The result of the exam shows the calls and tokens of both versions under `used`.
  So the metric `tokens_per_ks` counts the output of all calls for a good answer: an agent that asks more often can win by it with the same answers. Do not choose it as the goal for agents.
- **The relay puts a wall around the agent.** An agent has its two pipes to the relay, its own files to read, and an empty directory of its own to write in, which is gone after the question. It reaches no network, and so neither
  another host nor the model past the relay. It cannot read what the judge keeps, or signal another process. When the relay starts, a small program tries the wall from inside. If no wall holds, the relay does not
  start and says why. There is no option to do without it.

| Where | The wall | What stays open |
|---|---|---|
| Mac | `sandbox-exec`, which Apple calls deprecated. An agent can start no program of its own | The environment of your other processes can be read, so start none with a key in it. Programs and libraries of the system and of Homebrew can be read too, and for any path whether it exists |
| Linux as root, and Modal | The user `nobody`, with a network and processes of its own, by `setpriv` and `unshare`. What an agent starts ends with the question | Files that every user of the machine may read. The relay does not start if `.stack/judge` is one: `chmod 700 .stack/judge`. The user `nobody` must be able to enter the project. An agent can also write where every user may, such as in `/tmp`, and so leave something for its next question |
| Linux without root | None | The relay does not start |

On a Mac with an M5 Pro, the first version got 62 of the 100 practice questions right, and the better one 82. In the exam it was 249 against 211 of 325, with 38 wins and no
loss, and the version was kept. The result also shows what that took:

```text
used:
  best:
    calls: 325
    tokens: 15204
  candidate:
    calls: 466
    tokens: 15900
```

## What a pass does not say

- Someone on the same machine could have read the questions or changed the records. Every result says `self-judged` for this reason. See the
  [README](../README.md#what-it-does-not-protect-against).
- The questions are drawn from your pool. If real use looks different, the exam does not know.
- Speed holds for this machine and this load. Another place needs a policy of its own.

The exact rules are in the [design](DESIGN.md#the-keep-rule).
