# Experiments

An experiment is a JSON file that says what to run, where, and what you expect. This page describes the file, the results, and what
happens when something stops. The examples continue the first experiment in the [README](../README.md): same directory, same model.

## The file

```json examples/extract/start.json
{
  "hypothesis": "The model can turn an order into JSON when it is only asked to",
  "place": { "backend": "local", "max_seconds": 900 },
  "measure": {
    "recipe": {
      "weights": "model",
      "engine": { "adapter": "mlx" },
      "sampling": { "temperature": 0, "max_tokens": 200 }
    },
    "items": "dev.jsonl",
    "scorer": "json",
    "load": { "concurrency": 4 }
  }
}
```

| Field | Meaning |
|---|---|
| `hypothesis` | What you expect to see. It is required, and `stack why` shows it later |
| `parent` | The run that this one follows from, such as `"r1"`. Optional |
| `place` | Where it runs, see below |
| `job`, `serve`, `measure` or `submit` | What to do. A file has exactly one of them. `submit` holds a `line` and a `recipe` and [asks for an exam](exams.md#taking-an-exam), as the command does |

A field that Stack does not know is an error, so a typing mistake is found at once. `stack plan start.json` checks a file and
shows what it would start. It reads the questions, looks for the scorer's program and asks the engine's adapter, and starts nothing of the experiment.

`place` has these fields:

| Field | Meaning |
|---|---|
| `backend` | `local` is this machine, and `modal` is a [rented one](#on-a-rented-machine). Any other name is a [backend of your own](adapters.md) |
| `max_seconds` | Each program that is started ends after this time, even if nobody is watching. On this machine at most seven days, and time in which it sleeps does not count. On Modal at most 86,000 seconds |
| `idle_seconds`, `yield_seconds` | Only for `serve`, and not on `modal`: when an engine that nobody asks [ends before that](#an-engine-that-nobody-asks). Optional |
| `gpus` | 1 if you leave it out. With 0, the program runs beside others. More than 1 are only on a [rented machine](#on-a-rented-machine) |
| `device` | The name of the device it must run on, such as `"Apple M5 Pro"`. Optional |
| `image` | The container image of a job, with its digest: `"name@sha256:…"`. Only on `modal`, see [there](#on-a-rented-machine). Optional |

Programs with `gpus` 1 take turns: one at a time for all your projects on this machine. The others wait, and `stack status` says
`queued behind` and the name of the one before. Waiting does not count as part of `max_seconds`.

## Recipes

A recipe is everything that shapes the answers of a model.

| Field | Meaning |
|---|---|
| `weights` | A directory or file with the model |
| `lora` | A directory with a LoRA adapter, a small file that changes the model. `mlx` takes one in the form of mlx-lm, and `vllm` one [in the form of PEFT](#a-lora-adapter-with-vllm), as the [trainers](training.md) write it. For the other built-in engines merge it into the model first, as `--merge` of the trainers does. Optional |
| `system` | The system prompt, sent before every question. Optional |
| `engine` | `adapter` is the engine's name, and `options` are its settings |
| `sampling` | Fields that go into each request, such as `temperature` and `max_tokens`. Optional |

An engine refuses an option or a sampling field that it would ignore. It also refuses `max_tokens` together with `max_completion_tokens`,
which mean the same. A decimal in `sampling`, such as 0.7, is stored as a text and sent to the engine as a number. These are the options, with what they are if you leave them out:

| Option | `mlx`, `vllm`, `sglang` | `llamacpp` | Meaning |
|---|---|---|---|
| `ctx` | 4096 | 4096 | The most tokens of one question with its answer. For `llamacpp` a multiple of 256. An answer that ends here, before it has `max_tokens` or without such a limit, did not come whole |
| `parallel` | 4 | 4 | How many requests it answers at the same time |
| `prompt_cache` | false | false | Whether it reuses work from earlier questions that begin alike |
| `gpu_layers` | | `"all"` | How many layers of the model are on the GPU |
| `flash_attention` | | true | A faster way to compute the same |
| `kv_type` | | `"f16"` | How exactly it keeps its memory of a question: `f16`, `q8_0` or `q4_0` |

- `mlx` needs a directory with `config.json` and `model*.safetensors`. At its first start it installs a fixed version of mlx-lm with `uvx`.
- `llamacpp` needs one GGUF file, or all parts of one that was split. At its first start it downloads a fixed build of llama.cpp to
  `~/.cache/stack`. It takes no `lora`: merge the adapter into the model first.
- No engine takes a directory that has both GGUF files and safetensors files, because those can be two different models.
- `logit_bias` names tokens by their numbers, such as `"15"`. A number written in another way, such as `"015"`, is refused.
- On Linux the build of llama.cpp has no GPU support. Set `gpu_layers` to 0 there.
- `vllm` is vLLM 0.36.0 and `sglang` is SGLang 1.0.1. Both run on the NVIDIA GPUs of one [rented machine](#on-a-rented-machine), from the image of that release.
  - They need a directory with `config.json` and `model*.safetensors`, not quantized for MLX. `sglang` takes no quantized weights at all, and no
    `lora`: merge the adapter into the model first.
  - With a `temperature` of 0 they refuse a `top_p` other than 1, a `top_k` other than -1, and a `min_p` other than 0, which would do nothing. `vllm` also
    takes a `top_k` of 0, which means the same as -1. Without a `temperature`, `vllm` takes 0 and `sglang` 1.
  - In `chat_template_kwargs` they take what a template may know, such as `enable_thinking`, and refuse what they set, drop or reject themselves, such as
    `add_generation_prompt`. `vllm` also refuses the values `null` and `"auto"` there, which it would drop.
  - They do not start with a `ctx` longer than the model was trained for, and `vllm` not without room on the GPU for `parallel` questions of `ctx` tokens.

This measures a GGUF model on the CPU:

```json gguf.json
{
  "hypothesis": "The same model as a GGUF file with 8 bits does at least as well",
  "place": { "backend": "local", "gpus": 0, "max_seconds": 900 },
  "measure": {
    "recipe": {
      "weights": "gguf",
      "engine": { "adapter": "llamacpp", "options": { "gpu_layers": 0 } },
      "sampling": { "temperature": 0, "max_tokens": 200 }
    },
    "items": "dev.jsonl",
    "scorer": "json",
    "load": { "concurrency": 4 }
  }
}
```

The model for it has 676 MB:

```sh
./fetch.py Qwen/Qwen2.5-0.5B-Instruct-GGUF 9217f5db79a29953eb74d5343926648285ec7e67 gguf qwen2.5-0.5b-instruct-q8_0.gguf
stack run gguf.json --wait 600
```

### A LoRA adapter with `vllm`

`lora` is a directory with `adapter_config.json` and `adapter_model.safetensors`. It can be the run of a training without `--merge`. The model below it, named under `weights`, is
stored and uploaded once for all its adapters.

- **Every answer uses the adapter.** A request that names another model, or none, gets the error 404, and none can load or remove an adapter.
- **All of it, or the engine does not start.** Left to itself, vLLM says nothing, or only warns in its log, if it has no layer for a part of an adapter or a larger one. So Stack asks vLLM, once it has started, how much it uses and how large those layers are.
  `stack plan` sees only the names and sizes of the files. The `reason` of the run or its log says what is wrong.
- **One GPU only.** With `gpus` above 1 `stack plan` refuses a `lora`, because vLLM can give the GPUs the wrong parts of it. A merged model runs on several.
- **What cannot be used:** DoRA, trained biases, whole layers in the adapter (`modules_to_save`), layers for the embeddings, the output (`lm_head`), the vision part or the experts of a mixture-of-experts model, and a rank above 512. Merge it
  into the model instead. A `rank_pattern` and rsLoRA can be used.
- **What Stack cannot see:** whether the adapter was made for another model with layers of the same names and sizes, and whether the file was already incomplete when it was stored. It also uses only these two files, not a tokenizer or a chat template beside them.
- **What it costs.** vLLM computes the adapter beside the weights for each token, so expect slower answers than from a merged model. If speed counts, measure both. The answers can differ
  a little from those of the merged model, because the numbers are rounded elsewhere.
- **In the record** `subject.lora.bytes` and `subject.lora.parameters` tell how much of the adapter is in use. vLLM keeps it with 16 bits for each number, so that is
  often half of the file. `subject.weights.…` is about the model without it, and the same as in a version that has no adapter.

## Names of files

Where a file names weights, items, a program or an input, you can write one of four things:

- **A path**, which starts from the directory of the JSON file.
- **A run**, such as `r4`. It stands for the files which that job made.
- **The name of an artifact**. An artifact is a file or directory that Stack has stored. Its name is 64 digits that follow from
  its files: their bytes, their names, and whether they can be executed. So a copy has the same name, and a file that you rename gets another.
- **Files at the Hugging Face Hub**, as `hf://ORG/REPO@COMMIT`, see [below](#weights-from-the-hugging-face-hub).

Stack stores a path when it reads your file. You can change or delete the original afterwards, and the experiment stays what it
was. `stack put model` stores something by hand and prints its name. Every file in a directory counts, hidden ones too.

### Weights from the Hugging Face Hub

`stack put` also takes a public model at the Hub, at one commit:

```sh
stack put hf://Qwen/Qwen2.5-0.5B-Instruct@7ae557604adf67be50417f59c2c2f167def9a775
```

It prints the name that the files would get if you downloaded them and put their directory. But it does not download them: the Hub knows the
SHA-256 of its large files, and only the small ones are read. Use the name in your experiments. You can also write `hf://…` there, but then each command asks the Hub again.

- **The files come when they are needed,** and only to where they are needed. With `"backend": "local"` they are downloaded once, before the program starts. At Modal,
  a small machine there downloads them from the Hub, so a slow connection of yours does not matter and your disk needs no room. Files that are not those of the name are an error.
- **It costs a little at Modal:** $0.38 per hour for that machine, once for each model. `stack plan` shows the most it can be under `from_hub`, also if Modal has the files already. In a run it is the launch `hub-…`.
  Your own programs there still have no network.
- **Name all 40 digits of the commit.** A branch or a tag is refused, because it can move. The page of the model lists its commits under "Files and versions".
- **For one file, add its path:** `hf://ORG/REPO@COMMIT/model-q8_0.gguf`. For a directory, end it with `/`. Many repositories have the same model in several forms, and all of them would be brought.
- **Only what everybody can read.** Private and gated repositories are refused: Stack never reads, asks for or passes on a token. Download these yourself and put the directory. Datasets and Spaces are not supported.
- `stack why` tells under `origins` which repository and commit the files of a run are from. A run keeps those that it was accepted with. If the same files are at the Hub in another repository too, or
  on your disk already, a later `stack put hf://…` counts for the runs after it.
- If Modal loses the files while a run still needs them, they are uploaded from your machine if they are there too. If not, the run fails with `files_lost`: no run pays for the same download twice.

## Jobs

A job runs a program that turns inputs into files.

```json job.json
{
  "hypothesis": "A hundred new practice questions can be made without the GPU",
  "place": { "backend": "local", "gpus": 0, "max_seconds": 60 },
  "job": {
    "argv": ["sh", "-c", "python3 {mount:questions}/items.py second 100 > {out}/items.jsonl"],
    "inputs": { "questions": "items.py" }
  }
}
```

- `argv` is the program and its arguments. No shell reads them, unless you start one as here.
- `inputs` gives names to files. `{mount:questions}` becomes the directory that holds the input `questions`. Do not write there.
- `{out}` becomes a directory for the results. Only what the program writes there is kept, as one artifact.
- `env` can set variables of the environment: `"env": { "NAME": "value" }`.
- `starts` is how often the program may be started in all, see [below](#a-job-that-goes-on-after-it-was-killed). It is 1 if you leave it out.
- `max_seconds_in_all` limits the time of all starts together, and the money that is held for them, see [there](#one-limit-for-all-starts) too. Optional.

```sh
stack run job.json --wait 60
```

Every answer says which run it is about, such as `run: r4`. Then `"items": "r4"` in a later measurement means the file that this job made.

A job succeeds if its program ends with exit code 0. If not, the run's `reason` shows the end of what the program printed. If its `result` has
[`doubts`](#stored-files-that-changed), look at them before you use what it made.
`stack logs r4` shows it at any time, also while the job runs, and `--bytes 100000` shows more. For an engine it works too, but not in
an exam, because an engine could print the questions.

### A model as the output of a job

`fetch.py` from the first experiment downloads one commit of a model from Hugging Face. Run it as a job, and the history says
where the weights came from:

```json fetch.json
{
  "hypothesis": "This commit of the model is what we start from",
  "place": { "backend": "local", "gpus": 0, "max_seconds": 900 },
  "job": {
    "argv": [
      "{mount:fetch}/fetch.py",
      "mlx-community/Qwen2.5-0.5B-Instruct-4bit",
      "a5339a4131f135d0fdc6a5c8b5bbed2753bbe0f3",
      "{out}"
    ],
    "inputs": { "fetch": "fetch.py" }
  }
}
```

If you need no program of your own for it, [`stack put hf://…`](#weights-from-the-hugging-face-hub) is shorter.

If that is run `r5`, a recipe can say `"weights": "r5"`. A commit always gives the same files and so the same name, on every machine.
`fetch.py` refuses a branch such as `main`, because its content can change, and a directory that is not empty. It keeps no other copy of the model.

`hf download` works too, but with `--local-dir` it leaves a hidden file with the time of the download beside the model. Then each download
has another name, and Stack takes the same model for a different one.

### A job that goes on after it was killed

Training can take longer than one program may run, and a rented machine can be taken away. A program that writes checkpoints loses little then.
With `"starts": 5` in its `job`, Stack starts it up to five times until it is done.

A checkpoint is a directory `{out}/ckpt/<step>`, named by a whole number that grows, such as `0` or `300` but not `0300`. When all its files are
written, add a file `DONE` that has the hash of each, as `sha256sum` prints them. In a shell:

```sh
cd "$out/ckpt/300"
find . -type f -exec sha256sum {} + | sed 's|  \./|  |' > ../DONE
mv ../DONE .
```

- **When it goes on.** The program was ended from outside, by its time limit or because its machine is gone, and there is a whole checkpoint that is newer
  than the one it began from. If a file is missing, is there but not in `DONE`, or has another hash, Stack takes the checkpoint before.
  Names of files must have no line break and no `\`. A link in `{out}` that leads nowhere makes the run fail, because then nothing can be copied.
- **When it does not.** The program ended by itself with an error, or there is no newer checkpoint, or it has the same files as the one in `STACK_RESUME`. The run fails, as it
  would without `starts`.
- **Save when told to end.** At the time limit the program gets the signal `SIGTERM`, and is killed if it has not ended 10 seconds later. At Modal, one whose machine was ended from outside got `SIGINT`,
  and had about 10 seconds too. If it writes a whole checkpoint on either signal, the next start goes on from there. If you start it from a shell, use `exec`: a shell that waits for it can end first, and at Modal
  the machine ends with it. Save now and then all the same: a machine can also be gone without a word.
- **When the last start** that it may have is ended from outside too, the run fails. If it left a new checkpoint that can be copied, that is kept, and `reason` names it. Without `starts`, or with 1, Stack looks for none.
- **How the program knows.** The variable `STACK_RESUME` has the path of the checkpoint. The first time it is not set. The arguments are the same each time,
  and `{out}` is empty again. So what the program still needs belongs into the checkpoint. Do not write there.
- **At the end** the program deletes `{out}/ckpt`, or the checkpoints become a part of the result. It should also delete old ones on the way, because
  Stack copies all of `{out}` before it starts the program again.
- **Time and money.** Each start has `max_seconds` for itself, and `stack plan` counts all of them, unless the job has [one limit for all](#one-limit-for-all-starts). You pay for the time that is used.

`stack status` shows the starts while the run is open, and `stack why` also later: `main-1` is the first, and `main-from-300-1` the one that went on from step 300. While the run is open, `note` in `stack status`
names the checkpoint. It is an artifact, so another experiment can begin from it: name it under `inputs`, such as `"before"`, and set `"STACK_RESUME": "{mount:before}"` under `env`.

### One limit for all starts

A job that goes on from its checkpoint seldom needs much more time than one that nobody ended. But with `"max_seconds": 900` and `"starts": 3`, the run holds the money for 2,700 seconds until it
ends, and no other run can use it. Say in the `job` how long all starts together may take:

```
"starts": 3,
"max_seconds_in_all": 900
```

Now the run holds the price of 900 seconds, and `stack plan` shows it. It must be above 0, and at most `starts` times `max_seconds`.

- **How long a start may take:** `max_seconds`, or what is left of the time for all if that is less. A start uses up the time that the backend charges for, or on this machine the time that it ran.
  If nobody can say how long it was, because the machine is gone, it counts as all that the start was allowed.
- **When a start costs more than its time,** for example because the backend rounds up, the next one gets a little shorter, so that the run never costs more than it holds.
- **When too little is left,** Stack starts nothing more. Too little is less than a minute and less than a tenth of `max_seconds`. The run fails with `time_limit`, and the reason names the last checkpoint, which is
  kept. Another job can go on from it.
- **While the run is open,** `note` in `stack status` shows after the first start what is left as `seconds_left`, and the limit of the start that runs now as `max_seconds`.

Give it some more than one undisturbed run takes: each start needs time to begin, and the steps after the last checkpoint are done again.

## Serving

```json serve.json
{
  "hypothesis": "The model says hello",
  "place": { "backend": "local", "max_seconds": 7200, "idle_seconds": 900, "yield_seconds": 60 },
  "serve": {
    "weights": "model",
    "engine": { "adapter": "mlx", "options": { "ctx": 2048 } }
  }
}
```

Start it, and ask for the state of the run that this names until it shows an address, under `note` as `url`:

```sh
stack run serve.json
stack status <run>
curl http://127.0.0.1:<port>/v1/chat/completions -H "Content-Type: application/json" \
  -d '{"model": "default_model", "messages": [{"role": "user", "content": "Say hello"}]}'
```

It answers in the form of the chat API of OpenAI.

- The engine gets exactly what you send. Stack does not add `system` and `sampling` of the recipe. `note` shows under `send` what a
  request needs so that the answers are those of the recipe: the system prompt, and the fields beside `messages`.
- It has the GPU until it ends. Measurements and exams wait that long. Stop it when you are done, with `stack stop` and the name of the run.
- `stack status` with the name of a run shows under `active` which weights answer now, by the name of their artifact. Once the engine is being ended, or its program was started again, there is no `active`.

### An engine that nobody asks

A server that you forget keeps the GPU until `max_seconds` are over. So the `place` above says when it may end before that:

| Field | The engine ends once nobody has asked it for so many seconds |
|---|---|
| `idle_seconds` | in any case |
| `yield_seconds` | and another run waits for the GPU, of any project on this machine |

You can set one of them, or both. A run whose engine ended because of one of them has `succeeded` with the reason `idle`. To serve again, run the same file with another `--key`.

Without these two fields the engine runs until `max_seconds`, whoever waits, and the reason is `time_limit`.

- No answer is cut off by this. As long as a client has a connection to the engine, the engine counts as asked, also if the answer takes longer than these limits. A request is
  answered to its end, or it is turned away because the engine has ended.
- A client that keeps a connection open keeps the engine, but `mlx` closes it after each answer, and `llamacpp` after about 5 seconds.
- A client that closes its connection in the normal way before the answer looks like one that still waits for it. If the engine then never says anything, because it hangs, it
  keeps the GPU until `max_seconds`. End such a run with `stack stop`.
- Choose more than the longest pause between your requests. While you think, nobody asks. Choose more than a tenth of the time that the engine takes to start, too. If the time
  is over before the engine is ready, the run has failed and says so. It has also failed if one of the two ends an engine that the backend had started again after Stack
  had checked it.
- Jobs, measurements and exams never give way. A file that asks for that is refused. So is one for `modal`, which cannot tell whether somebody asks: choose a short
  `max_seconds` there, and use `stack stop`. A [backend of your own](adapters.md#a-backend) can take these fields.

## Measuring

A measurement starts an engine, asks it every question once, marks the answers and stops the engine.

`items` is a file that ends in `.jsonl`, with one question on each line:

```jsonl
{"input": "What is 2 + 3?", "reference": "5"}
{"input": [{"role": "user", "content": "What is 4 + 4?"}], "reference": "8", "deadline_ms": 5000}
```

`input` is text or a list of chat messages. `reference` is the right answer. An answer that takes longer than `deadline_ms` does not
count as good. Without it the limit is 60 seconds. The same question may be in a file only once, unless each line has [a time](#questions-at-the-times-of-real-use).

`scorer` says how an answer is marked:

| Scorer | An answer is right if |
|---|---|
| `"exact"` | it is the reference, apart from spaces before and after |
| `"json"` | it contains the JSON value of the reference, and no different value of the same kind. Text around it does not matter. `3.0` is the same as `3`, up to numbers of 2^53 |
| `{ "program": "score.py" }` | [your own program](adapters.md) says so |

`load` says how many questions are asked at the same time: `{ "concurrency": 4 }`. Without it, one after the other.

### Questions at the times of real use

Real users do not wait for each other. To ask as they did, give every line of the file the time at which it was asked, in milliseconds from the start:

```jsonl
{"input": "What is 2 + 3?", "reference": "5", "at_ms": 0}
{"input": "What is 4 + 4?", "reference": "8", "at_ms": 120, "deadline_ms": 5000}
```

Each question is asked at its time, also if the answers before it are not there yet. `concurrency` is still the most that are open at once, so set it higher
than you expect to need. If that many are open, a question waits. Its times and its `deadline_ms` count from `at_ms`, so the result shows the wait, as a user would
feel it. One whose deadline is over before its turn is not asked, and is not good.

Either all lines have `at_ms` or none has. The lines may be in any order. Questions with the same time wait in the order of the file, but if several are
open at once, they may reach the engine in another. The last question must be due before `max_seconds` is over. The same question
may come more than once, as in real use. Exams refuse `at_ms`, because they draw their questions in an order of their own.

Do your prompts begin alike, for example with the same description of tools? Then set `prompt_cache` to true and look at `cached_ppm` in the result. Something that differs near the
start, such as the time, spoils it: of 40 questions of about 1,600 tokens each, `llamacpp` had kept 89% of the tokens, and 1.7% with a time stamp near the start.
Then the first text came after 297 ms and not 31. Put the stamp at the end.

### What the result means

| Field | Meaning |
|---|---|
| `items` | How many questions were asked |
| `good` | How many answers were right, complete and in time |
| `good_ppm` | The same as a share, in parts per million: 440000 is 44% |
| `ttft_p50_us`, `ttft_p95_us` | The time to the first text of an answer, in microseconds. Half of the answers (p50), or 95% of them, were at least this fast |
| `total_p50_us`, `total_p95_us` | The same for the whole answer |
| `good_per_ks` | Good answers in 1000 seconds |
| `tokens_per_ks` | Tokens of good answers in 1000 seconds. A token is a piece of a word. The engine counts them, and Stack believes it |
| `doubts` | Reasons not to trust the result, such as an engine that runs with another option than you asked for, or [stored files that changed](#stored-files-that-changed). `none` is what you want |
| `cached_ppm` | How much of the questions the engine had kept from earlier ones and did not read again, in parts per million of their tokens. 0 if `prompt_cache` is false. Left out if the engine does not tell it |
| `faults` | Only if answers did not come whole: how many, and under `first` why the first of them did not |
| `answers` | A file with every question, answer and mark, one on each line. `jq 'select(.row.correct \| not)'` and its path show what went wrong |

`stack status r2` keeps it short. `stack why r2` tells everything about the run: the whole experiment, under `record` what the engine said about
itself while it ran, under `changed` the settings that are not those of its parent, and under `came_from` the runs before it:
its parent, the jobs that made its files, also if it names them by their artifact, and those that these came from. If several jobs made the same files, it is each that the
experiment named, such as `r1`, which `named` tells, or else the last one before it.

`stack status r2` also says how long the run took, together with the time that it waited for others, as `took_ms`, and [what it cost](#money) as `usd_micro`. While the run is open, `launches` has each start of a
program, and once that has `ended` the reason and what it cost. `so_far_usd_micro` is what all of them have cost until now, and is left out while that is not known of one. `doing` says what goes on while no program
runs: `giving … to the backend`, which can mean an upload, `copying the output` of a job, or `bringing files from the Hub`. After the end, `stack why` has the starts.

`stack status` without a run lists the last 50, newest first, and for a measurement `good`, `items`, `ttft_p50_us`, `total_p95_us` and `good_per_ks`. So a
search for the best settings needs no more than a file for each and a loop. If it breaks off, start it again: what was measured is not
measured twice. This prints the runs with 300 questions that no other one beats, because it is better in one of both and no worse in the other:

```sh
for file in sweep/*.json; do stack run "$file" --wait 900; done
stack status --json | jq -r '[.data.runs[] | select(.state == "succeeded" and .items == 300 and .total_p95_us)] | .[] as $a | select(any(.[];
  .good >= $a.good and .total_p95_us <= $a.total_p95_us and (.good > $a.good or .total_p95_us < $a.total_p95_us)) | not)
  | "\($a.run) \($a.good) \($a.total_p95_us)"'
```

A few questions without an answer are a result: they are not good, and `faults` counts them. But if the program of the engine ended while it was asked, no longer answered at all, or was started again, the run has `failed`. `reason` says
how it ended, and the result shows what was measured until then. The same request starts a new run.

A request without a complete answer counts as endlessly slow. If there are so many of those that a time would be one of them, nobody has measured it, and it is `none`, or `null` with `--json`.

Times depend on what else the machine does. With few questions, small differences in `good` are chance: `better.json` got 44 of
100 right with the practice questions of the README, and 58 of 100 with the ones that `job.json` makes.

## Running the same again

Stack compares what an experiment says, with the bytes of all its files. If you run the same again, you get the run that is already there, with its
result. If that run failed or was stopped, a new one starts.

To repeat a measurement, give it a name of its own:

```sh
stack run start.json --key again --wait 600
```

The key makes a request safe to repeat. An agent that does not know whether its command arrived sends it again with the same key,
and gets the same run, also if that run failed. `status`, `why`, `logs` and `stop` take the key in the place of the run's name, unless a run has that very name. The same key with another experiment is an error. A key cannot contain `#`.

### Stored files that changed

Stack keeps a copy of all files of an experiment in `.stack/artifacts`, under a name that follows from their bytes. Nobody should write there, but a program can. So after a
measurement or a job, Stack reads the files that it named once more, which takes about a second for 3 GB. If they are not what their name says, the result has a doubt: `the files of … are not what they were`.
A job still succeeds then, because its work may be worth hours. But what it made may come from other files than the experiment says, or the job itself has written to its inputs. Python does that when a program
imports a module that lies beside it: start it with `python3 -B`.

It is a doubt too if the copy was replaced while the run was open, also by the right files: `the files of … were replaced during the run`. An exam does not keep a version with such a doubt.

To mend the copy, store the same files again: `stack put` does it, and so does every experiment that names them by their path. Files that came from the Hub are refused instead, and the message says what
to remove. Then measure again with a new `--key`, because the same request gives the run with the doubt.

## Waiting and stopping

`stack run` answers at once, and the run goes on by itself. With `--wait 600` it answers when the run ends, or after 600 seconds.
Then the run still goes on, and `stack status r2 --wait 600` waits again.

`state` is `open`, `stopping`, `succeeded`, `failed` or `stopped`. With `--wait`, the exit code is 0 only if the run succeeded and, if it
was an exam, its candidate was kept, or if it was an [audit](exams.md#audits), the version passed it. It is 1 if not, also if the run still goes on. So after `stack submit orders r2 --wait 600 && stack export orders best`
the candidate is in `best`, unless the Line has moved on since that exam: `stack export` writes the version in use now. Without `--wait`, the exit code is 0 if the command itself worked.

`stack stop r2` ends what a run has started, also a scorer. It tells the backend to stop its programs, and answers when the run has ended.
It waits ten seconds for that, and longer only while the backend takes its time to answer. If the state is then still `stopping`, something is slow to end: `stack status r2 --wait 60` waits for it. The run ends as `stopped`, unless it had
already succeeded. An exam that is stopped after it began is [charged all the same](exams.md#void-exams).

## When something dies

Each run has a driver, a process in the background that carries it from step to step. It writes down every step before it takes it.

| What dies | What happens |
|---|---|
| The agent, or its terminal | Nothing. The run goes on |
| The driver | The programs it started go on until their time limit. The next `stack` command in the project, by anyone, starts a new driver, which goes on from the last step. A job is not started twice. An engine that still runs is used again |
| The driver, while an exam is open | The exam is [void](exams.md#void-exams), because its questions may have been seen |
| The engine, before it answers | The run fails and shows the last lines that the engine printed |
| The engine, while it answers questions | The measurement ends with a doubt. In an exam, the candidate fails; if it was the best version, the exam is void |
| A backend's program, or the network to it | What it started goes on, and it is asked again. The run fails if the backend cannot say for ten minutes how a program is doing. Whether a program was started at all, and whether it has ended, is asked until there is an answer, however long that takes: before that the run does not end |
| The machine | A job that was running fails, or [goes on from its last checkpoint](#a-job-that-goes-on-after-it-was-killed). A measurement starts its engine again, if its [money](#money) is enough for that |

## Money

A backend can ask for money. A run is accepted only if the most it can cost fits into what the owner allowed with `stack grant 12.50 --days 7`.
The amount covers everything, also what was spent before. Each program that a run starts needs it too, so a run can fail when the grant
has expired or was lowered. A run never costs more than it was accepted with. If its engine has to be started once more after Stack or the machine died, that may not
be enough. Then it fails with `reservation_spent`, and you can ask for the same again. A run that fails, or an exam that does not begin, has still paid for what it started. The backend `local` costs
nothing and needs no grant.

`stack status` shows under `grant` how much was allowed and how much of it is spent or held, also after `stack grant 0`, and at each run under `usd_micro` what it cost, or while it goes on the most
that it still can. All of that is in millionths of a dollar. What cost nothing, as everything on your own machine, is left out.

An agent that tries many things can spend everything before its best idea is examined. `stack grant 20 --for-exams 5` prevents that: the last 5 of the
20 dollars pay for exams only. Any other run is refused with `grant_spent` once 15 are spent or held.

## On a rented machine

[Modal](https://modal.com) rents machines by the second. With `"backend": "modal"` in `place`, each program that a run starts gets a
container there. Nothing else in the file has to change, if its engine runs there: `mlx` needs a Mac. To log in once, and to allow the money:

```sh
uvx modal token new
stack grant 5 --days 7
```

`stack plan` shows under `usd_micro` the most that an experiment can cost, in millionths of a dollar.

| `gpus` | What a program gets | Price per hour, on 2026-12-29 |
|---|---|---|
| 0 | 2 cores of a CPU and 4 GiB of memory | $0.38 |
| 1 to 8 | That many GPUs of the kind `device`. Without `device` it is an `L4`. One has 2 cores and 16 GiB, 2 have 4 cores and 20 GiB, and each one more adds a core and 4 GiB | With one GPU: $1.21 for a `T4`, $1.41 for an `L4`, $4.96 for an `H100` |

The devices are `L4`, `T4`, `A10` (at most 4), `L40S`, `A100-40GB`, `A100-80GB`, `RTX-PRO-6000`, `H100`, `H200` and `B200`.

- **Engines.** `vllm` and `sglang` split the model over all GPUs of the machine: with `"gpus": 2`, each has about half of it. `llamacpp` runs there with `gpus` 0 and its option `gpu_layers` 0, and `mlx` needs a Mac.
  - Not every number of GPUs can share a model. If the number does not fit, the run fails soon after the machine has started, and its `reason` says which numbers do.
    `stack plan` cannot tell you, because it does not read the model.
  - The engine reports how many GPUs it uses, as `place.gpus` under `record`. If that is not the number you rented, the result of a measurement has a doubt, and an engine that you `serve` is ended.
  - `subject.weights.bytes` of `vllm` counts what all GPUs hold together. That is a little more than on one GPU, because each has a copy of the small weights.
  - More GPUs make room for a larger model. They make a small one hardly faster: with 1 GB of weights, half of the answers came within 0.35 to 0.41 seconds on two
    `L4`, and within 0.4 to 0.5 seconds on one. That is not worth the price of the second.
- **Time to start.** The first run with an engine or a model takes longer, because Modal has to fetch the image, for which we saw five to six minutes, and the model is
  uploaded, unless it [comes from the Hub](#weights-from-the-hugging-face-hub). That cost us less than a cent. After it, on an `L4`, `vllm` answered after about two minutes with a model of 3 GB, and `sglang` after three with one of 1 GB.
  That counts towards `max_seconds`, and costs money. A measurement with 40 questions cost 6 cents with `vllm` and 7 cents with `sglang`.
- **Jobs.** A job gets Linux on x64 with Python 3.12, and no network. For other programs name a public image with its digest in `place`: `"image": "name@sha256:…"`.
- **Speed.** Each request goes over the internet, and each program may land in another region. In our trials the way added between 35
  and 400 milliseconds to each answer, the same for all answers of one program. So do not seal a policy with a goal of speed there.
- **Privacy.** The files that a program uses are uploaded, and the questions of an exam pass through Modal. The address of an engine is on
  the public internet. It is long and random, but whoever knows it can ask the engine while it runs.
- **What stays there.** The files of each artifact stay in a volume `stack-in-<name>`, so that the next run need not upload them, and
  what programs printed stays in the volume `stack-out`. The output of a job is at first in a volume `stack-made-<launch>`. Once it was copied to your machine, or if it was brought from the Hub, that volume becomes
  `stack-in-<name>`, so a run that uses the output need not upload it. The one of a job that failed keeps its name. An upload that was killed can leave a volume `stack-upload-…`. Stack never deletes these. `uvx modal volume list` shows them, and
  `uvx modal volume delete` deletes one. Do that only when no run is open.
- **The bill.** Stack counts the time of each program, and never more than the most it said before. What Modal asks for storage, and for traffic
  beyond what is free, is not in it. With a GPU the bill can be lower than the count. Modal billed us $12.68 for 59 sandboxes with one `L4` each. By its price list for Sandboxes, which Stack
  counts with, it would be $18.64.
- **Results.** When the program of a job has ended well, its machine makes a hash of each file that it left, and Stack compares them with what it copied. The time for that
  counts towards `max_seconds`. A program has to wait for all that it started before it ends: a file that is written later can make the copy fail. What a job writes comes back without the permission to execute it. Links in it are an error, and so are two names that are one on your machine,
  such as `A` and `a` on a Mac.
- **One account.** A project keeps to the login and the environment of Modal that it first used, because its programs are known only there. With another one
  every question about them fails, and its open runs wait until the first one is back.
- **GPUs** can be taken away by Modal while a program runs. The run then fails with `preempted`, unless it is a job that
  [goes on from its last checkpoint](#a-job-that-goes-on-after-it-was-killed). The checkpoint is copied to your machine and back.

## Where things are

`stack init` makes the directory `.stack`, which git ignores. Commands find it from every directory below, and from other worktrees of the
same git repository. The variable `STACK_HOME` names another one, which can be [on another machine](controller.md).

Runs show who asked for them under `by`. Set the variable `STACK_AGENT` to a name if several agents work in one project.

Every command but `stack mcp` takes `--json`. Then an answer is `{"ok": true, "data": …}`, or `{"ok": false, "error": …}` with a `code`, a `message` and often a `hint`. If
`retryable` is true, the same command can succeed later. The exit code is then 2 for a command written wrongly, and 70 for any other error.

## In MLflow

If your team looks at experiments in [MLflow](https://mlflow.org), `examples/export/mlflow.py` shows the runs of Stack there too. It needs Python 3.10 or newer and `stack` in `PATH`.
To try it, start a server on your machine, in a directory where it can keep its files:

```sh
uvx --python 3.12 mlflow@3.19.0 server --port 5001
```

Then, in the project's directory:

```sh
../stack/examples/export/mlflow.py --server http://127.0.0.1:5001 --experiment orders
```

Do that again whenever you like. It sends what is new, and completes the runs that were open. What it has completed it does not touch
again, so your own notes stay, and a run that you deleted in MLflow stays deleted. If it cannot reach the server, or is killed, the next time sends what is missing. Stack never waits for it.
It works the same if `STACK_HOME` is [on another machine](controller.md).

| In MLflow | What it is |
|---|---|
| Name, tags `stack.run` and `stack.body` | `r7`, and the hash of its experiment. Search for ``tags.`stack.run` = 'r7'`` |
| Description, user, status, times | The hypothesis, `by`, and the state. A stopped run is `KILLED`. The duration is the time from when the run was accepted until it ended |
| Parameters | The recipe, `place`, `load`, `scorer`, and the names of the artifacts: `recipe.weights`, `items`, `inputs.…`. A text of more than 5000 characters is cut. MLflow takes only letters, digits, spaces and `_ . / -` in a name, so `inputs.a+b` becomes `inputs.a_b-` and 8 characters of a hash. So does a name that would stand for two settings |
| Metrics | All numbers of the [result](#what-the-result-means) with the names they have in Stack, how many `doubts` there were, and once the run has ended what it cost as `usd_micro` |
| Of an exam | Tags `stack.line`, `stack.verdict`, `stack.reason`, `stack.policy` and `stack.trust`, metrics `verdict.…`, and `kept_as` if it became a version |
| `stack.output` | The artifact that a job made |

- **What is left out.** No question, no answer, and nothing that a program printed, because that can hold questions. So the reason why a run failed is only in `stack why`, and so are `argv`
  and `env` of a job. The system prompt and the hypothesis are sent as you wrote them. With `--with-questions` the file `answers` of each measurement is sent too, but nothing of an exam.
- **A login.** The variables `MLFLOW_TRACKING_USERNAME` and `MLFLOW_TRACKING_PASSWORD`, or `MLFLOW_TRACKING_TOKEN`, work as in MLflow itself, and `MLFLOW_TRACKING_URI` can replace `--server`.
- **One at a time.** Two that are started from the same file on one machine take turns. A run can get there twice if two machines send it at once, or if one is killed while MLflow
  makes a run and the next one is quicker. The export after that keeps one of them, a complete one if there is one, deletes the other in MLflow with the tag `stack.twice`, and says so.

## From a coding agent

`stack mcp` offers `plan`, `put`, `run`, `status`, `logs`, `submit`, `audit`, `stop` and `why` as tools, over standard input and output. The
commands of the owner are not among them. To add it to Claude Code or Codex, with a name for the agent:

```sh
claude mcp add stack -e STACK_AGENT=claude -- stack mcp
codex mcp add stack --env STACK_AGENT=codex -- stack mcp
```

Other agents take a file like this one:

```json
{ "mcpServers": { "stack": { "command": "stack", "args": ["mcp"], "env": { "STACK_AGENT": "my-agent" } } } }
```

- The server must start in the project's directory or below. If it cannot, set `STACK_HOME` to the path of `.stack`.
- An experiment is given as the path of a file or as the JSON itself. Paths inside such JSON start from the directory of the server.
- `run`, `submit` and `audit` answer at once and cannot wait. `status` has `wait`, at most 50 seconds. Ask again if the run is still open.

[`skills/stack/SKILL.md`](../skills/stack/SKILL.md) explains the way of working. For Claude Code, copy the directory `skills/stack` to
`.claude/skills/` in your project.
