<img src="https://raw.githubusercontent.com/usharma123/stack/main/assets/icon.svg" width="64" height="64" alt="">

# Stack

Stack runs experiments with language models and keeps a new version only when it is shown to be better.

A coding agent, or a person, uses it to run programs, to train and serve a model and to measure how well it answers questions.
The owner of the project decides what "better" means and seals an exam. A new version replaces the best one only if it
wins that exam, on questions that no exam and no measurement in the project has asked before.

Four words that you will meet:

- An **engine** is the program that loads a model and answers requests.
- A **recipe** is everything that shapes the answers: the weights of the model, the system prompt, the engine and the settings.
- A **run** is one experiment that was started. Runs are named `r1`, `r2` and so on.
- A **Line** is a series of versions of one recipe. One of them is the best so far.

## What works today

Stack works on one machine, a Mac or a Linux computer, and on [machines rented from Modal](https://github.com/usharma123/stack/blob/main/docs/experiments.md#on-a-rented-machine), with these engines:

| Engine | Weights | Runs on |
|---|---|---|
| `mlx`, which is mlx-lm | safetensors | Macs with Apple silicon and macOS 15 or newer |
| `llamacpp`, which is llama.cpp | GGUF | Macs with Apple silicon, and Linux on x64 with the CPU only |
| `vllm`, which is vLLM | safetensors | The NVIDIA GPUs of one rented machine |
| `sglang`, which is SGLang | safetensors, not quantized | The NVIDIA GPUs of one rented machine |

Each program runs on one machine, at Modal with up to 8 GPUs. Stack does not spread a model over several machines.

You can also [write an engine or a backend yourself](https://github.com/usharma123/stack/blob/main/docs/adapters.md). A
backend is a place where programs run.

To [train a model](https://github.com/usharma123/stack/blob/main/docs/training.md) there is an example with TRL and LoRA. It goes on from its last checkpoint if it is killed.

`mlx` and `llamacpp` were tried with real models on a Mac, `vllm` and `sglang` with a model of 1 GB on one and on two rented `L4`, and the training on both. On Linux, Stack is tested with a small engine that has no model.

## Install it

**Do you use Stack 0.3.1 or older?** That was another product, a tool for development databases, and this one replaces its program. To stay with it, name its
version when you install or update: `npm install --global @ushawarma/stack@0.3.1`. To leave it, stop its databases first: this one cannot, and they would go on running. The
[notes of 0.4.0](https://github.com/usharma123/stack/releases/tag/v0.4.0) say how.

You need [Node.js](https://nodejs.org) 22.14 or newer for its `npm`, Python 3.10 or newer as `python3`, and [uv](https://docs.astral.sh/uv/) for the
engine `mlx` and for Modal. Stack itself is one program, for macOS 13 or newer and for Linux, on x64 and on arm64.

```sh
npm install --global @ushawarma/stack
```

To build Stack from source you need [Rust](https://rustup.rs). `cargo build --release` in a copy of the repository makes `target/release/stack`.

## The first experiment

The task: read a short message with an order, and answer with JSON. The model is a small one, Qwen2.5 0.5B Instruct in 4 bits.
You need a Mac with Apple silicon and macOS 15 or newer. The model is a download of 290 MB.

**Prepare.** Get the source, which has the examples. Make an empty directory beside it, and put the files of the first example and
the model in it. The program `fetch.py` downloads one commit of a model, and `items.py` makes questions with their answers. The
last line makes the directory a project of Stack.

```sh
git clone --depth 1 --branch v0.4.0 https://github.com/usharma123/stack.git
mkdir orders
cd orders
cp ../stack/examples/extract/* .
./fetch.py mlx-community/Qwen2.5-0.5B-Instruct-4bit a5339a4131f135d0fdc6a5c8b5bbed2753bbe0f3 model
./items.py practice 100 > dev.jsonl
stack init
```

**Measure.** `start.json` asks the model 100 practice questions. `better.json` asks the same, with a system prompt that
contains one worked example. At its first start the engine installs mlx-lm, so the first run takes longer.

```sh
stack run start.json --wait 600
stack run better.json --wait 600
```

Each run prints its result. `good` is the number of right answers.

**Seal the rules.** This is the owner's part. `exam.json` says where the questions come from and how answers are marked.
`policy.json` says what a candidate may change, how large a gain the exam looks for (here 10 more right answers in 100), and how
much luck is accepted. It creates the Line `orders`, with the plain recipe as version 0.

```sh
stack seal policy.json
```

**Take the exam.** Submit the recipe of the second run. Stack makes new questions, asks both versions, and compares.

```sh
stack submit orders r2 --wait 600
stack why orders
stack export orders best
```

The answer to `stack submit` contains `outcome: pass` and `kept_as: 1`: the recipe is now version 1 of the Line.
`stack why` shows how that came about. `stack export` writes the version in use, with its files, to the directory `best`.

These are the right answers that we got on a Mac with an M5 Pro. Your exam has other questions, so its numbers will differ.
From `stack run start.json` to `stack export` it took about a minute, with mlx-lm already installed.

| Recipe | Practice, 100 questions | Exam, 325 questions |
|---|---|---|
| `start.json` | 2 | 1 |
| `better.json` | 44 | 174 |

The second recipe is the same in both columns, so the difference between 44% and 54% is chance. On 1200 other questions it got 51%.

## Commands

| Command | What it does |
|---|---|
| `stack plan <file>` | Checks an experiment and shows what it would start, without starting it |
| `stack run <file> [--key <name>] [--wait <seconds>]` | Starts what an experiment asks for: a job, an engine that serves, a measurement or an exam |
| `stack status [<run>] [--wait <seconds>]` | Shows one run with its result, or all Lines and the last 50 runs, what each came from and how it did |
| `stack logs <run> [--bytes <number>]` | Shows the end of what the programs of a run printed, while they run or after. Not for an exam |
| `stack submit <line> <run or file> [--hypothesis <text>] [--key <name>] [--plan] [--wait <seconds>]` | Asks for the exam of a Line. With `--plan` it only says how large the exam would be |
| `stack audit <line> [--key <name>] [--wait <seconds>]` | Measures the best version of a Line against its first one. If it is no better, the version before it is the best again |
| `stack stop <run>` | Stops a run and everything it started |
| `stack why <run or line>` | Shows all about a run and those it followed from, or the versions of a Line and what each candidate changed |
| `stack put <path>` | Stores a file or directory and prints its name. `hf://ORG/REPO@COMMIT` stands for a public model at the Hugging Face Hub |
| `stack mcp` | Offers the commands above to a coding agent as MCP tools |
| `stack init` | Owner: makes this directory a project |
| `stack seal <file>` | Owner: seals an exam or a policy. Nobody can edit what is sealed |
| `stack revert <line> <version> [--best]` | Owner: goes back to an earlier version |
| `stack export <line> <directory>` | Owner: writes the version in use to a new directory |
| `stack grant <dollars> [--for-exams <dollars>] [--days <days>]` | Owner: allows runs that cost money. Runs on your own machine cost nothing |

Every command but `stack mcp` takes `--json` and then answers with one JSON object.

## Use it from a coding agent

`stack mcp` speaks the Model Context Protocol over standard input and output. Start the agent in the project's directory.

```sh
claude mcp add stack -- stack mcp
codex mcp add stack -- stack mcp
```

[`skills/stack/SKILL.md`](https://github.com/usharma123/stack/blob/main/skills/stack/SKILL.md) tells an agent how to work with Stack.

## What it does not protect against

- **An agent that cheats.** Everything is on one machine and belongs to one user. A program that you or your agent start
  can read the exam's questions in `.stack/judge`, and can change the records. Stack writes down what happened, but it cannot
  prevent this. Therefore every result of an exam says `self-judged`. To keep agents out, put the project on
  [another machine](https://github.com/usharma123/stack/blob/main/docs/controller.md).
- **Harmful programs.** What you start runs with your rights. Stack does not lock it in.
- **Bad luck.** A version that is no better can win an exam by chance. The policy limits how often that happens on average. It
  cannot exclude it. An [audit](https://github.com/usharma123/stack/blob/main/docs/exams.md#audits) measures what all kept versions together are worth.
- **Questions that the exam does not ask.** A pass says something about questions like those in the exam, and nothing about others.

## More

- [Experiments](https://github.com/usharma123/stack/blob/main/docs/experiments.md): the experiment file, results, what happens when something stops or dies, and how to see it all in MLflow
- [Exams](https://github.com/usharma123/stack/blob/main/docs/exams.md): how to choose the rules, and what a verdict means
- [Training](https://github.com/usharma123/stack/blob/main/docs/training.md): teach a model your task, on a Mac or a rented GPU
- [Adapters](https://github.com/usharma123/stack/blob/main/docs/adapters.md): your own engine, backend, scorer or question maker
- [A project that agents cannot open](https://github.com/usharma123/stack/blob/main/docs/controller.md): on another machine, over SSH
- [Design](https://github.com/usharma123/stack/blob/main/docs/DESIGN.md): the exact contracts, for those who change Stack
- [CI and releases](https://github.com/usharma123/stack/blob/main/docs/RELEASING.md)

Stack is free software under the [MIT licence](https://github.com/usharma123/stack/blob/main/LICENSE). The licences of the software that its
program contains are in the npm package, beside each program.
