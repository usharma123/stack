# Training

Training is a [job](experiments.md#jobs): a program reads a model and examples, and writes new weights. The next experiment names that run as its
`weights`. So `stack why` can say later what a model was made of, also if you named it by its artifact, and a [sealed exam](exams.md) decides whether it is better.

Stack brings two trainers as examples, both with [TRL](https://huggingface.co/docs/trl) and LoRA. `sft.py` teaches a model to give the answers of your
items. [`grpo.py`](#learn-from-rewards) lets it answer by itself and rewards what is right. Any other program can be a trainer too, see [below](#a-trainer-of-your-own).

## Teach a model your task

This continues the first experiment in the [README](../README.md) in the same directory. Its model has 4 bits per weight and cannot be trained, so you
need the same model with all its bits, 1 GB. `items.py` makes questions with their answers, here to learn from.

```sh
cp ../stack/examples/train/* .
./fetch.py Qwen/Qwen2.5-0.5B-Instruct 7ae557604adf67be50417f59c2c2f167def9a775 base
./items.py train 480 > train.jsonl
stack run train.json --wait 1800
```

```json examples/train/train.json
{
  "hypothesis": "After 60 steps on practice orders the model writes the JSON that is asked for without a system prompt",
  "place": { "backend": "local", "max_seconds": 1800 },
  "job": {
    "argv": [
      "python3", "-I", "{mount:script}/sft.py",
      "--model", "{mount:model}",
      "--items", "{mount:items}/train.jsonl",
      "--out", "{out}",
      "--steps", "60",
      "--save-every", "20",
      "--merge"
    ],
    "inputs": { "script": "sft.py", "model": "base", "items": "train.jsonl" },
    "starts": 3
  }
}
```

At its first start the trainer installs TRL and PyTorch with `uv`. After that the training took 45 seconds on a Mac with an M5 Pro. `stack logs`
shows the loss of every tenth step.

Say that the training is run `r4`. Its output is a whole model, so a recipe can use it like any other:

```json trained.json
{
  "weights": "r4",
  "engine": { "adapter": "mlx" },
  "sampling": { "temperature": 0, "max_tokens": 200 }
}
```

```sh
stack submit orders trained.json --wait 600
```

After the README the best version of the Line is `better.json`, so that is what the trained model has to beat. These are the right answers that we got:

| Recipe | Practice, 100 questions | Exam, 279 questions |
|---|---|---|
| `better.json`: the model as it was, and a prompt with a worked example | 44 | 146 |
| `trained.json`: the trained model, and no such prompt | 99 | 276 |

This task is easy to learn, because all its messages are made from a few forms. Expect less from your own.

## The options of `sft.py`

| Option | Meaning |
|---|---|
| `--model`, `--items`, `--out` | The directory of the model, a file with one item per line, and the directory for the result |
| `--steps`, `--batch` | How often the weights are changed, and how many items are looked at each time, on all GPUs together |
| `--learning-rate`, `--rank` | How much they change, and the size of the LoRA adapter |
| `--save-every` | How many steps lie between two checkpoints. There is none after the last step, so with a number as large as `--steps` there is none at all |
| `--seed` | Decides the first weights of the adapter and the order of the items |
| `--merge` | Write the whole model, which every engine for safetensors takes. Without it, only the adapter is written, 35 MB instead of 1 GB for the model above. Of the built-in engines only `vllm` takes that, [as `lora`](experiments.md#a-lora-adapter-with-vllm) |
| `--cpu` | Do not use the GPU. With a number, such as `--cpu 2`, so many processes train together |

An item is asked as an engine would be asked it, without a system prompt, tools or `chat_template_kwargs`. If your recipe has a system prompt, put it into the items:
`input` can be a list of messages. The trainer stops and names the item if the model would learn its answer after other tokens than an engine asks it with, which
can happen if the answer begins with a line break. It also does so if the model's chat template does not end an answer with a token at which engines stop, or if
the answer itself holds such a token.

## Learn from rewards

`grpo.py` learns from the same items in another way, with GRPO, a kind of reinforcement learning. The model answers each question 8 times, each answer gets a
reward, and the weights move towards the answers that got more than the others. A reward goes from 0 to 1:

- If `reference` is an object or a list, the answer earns the share of its fields that are right, whatever text is around the JSON. A field too many counts as a wrong one.
  1 is what the scorer `json` takes as right.
- For any other `reference` it is 1 if the answer is just that, and 0 if not.

```json examples/train/grpo.json
{
  "hypothesis": "After 40 steps of rewards for its own answers the model writes the right JSON more often",
  "place": { "backend": "local", "max_seconds": 1800 },
  "job": {
    "argv": [
      "python3", "{mount:script}/grpo.py",
      "--model", "{mount:model}",
      "--items", "{mount:items}/train.jsonl",
      "--out", "{out}",
      "--steps", "40",
      "--save-every", "20",
      "--max-lag", "1",
      "--merge"
    ],
    "inputs": { "script": "grpo.py", "sft": "sft.py", "model": "base", "items": "train.jsonl" },
    "env": { "PYTHONPATH": "{mount:sft}" },
    "starts": 3
  }
}
```

It needs what `train.json` needs, and `sft.py` beside `grpo.py`, because both share a part. We asked 300 practice questions of another seed (`./items.py practice 300`), without a system
prompt, before and after. The interval is where the share of right answers lies with 95% confidence for the questions, and not for another training:

| Weights | Right answers of 300 | Interval | Training on an M5 Pro |
|---|---|---|---|
| The model as it was | 27 | 6.3% to 12.8% | |
| `grpo.py`, five seeds, 40 steps each | 280, 283, 286, 287, 291 | 89.9% to 95.6% for the lowest, 94.4% to 98.4% for the highest | 145 to 172 s |
| `sft.py` as in `train.json`, for comparison | 299 | 98.1% to 99.9% | 64 s |

Other work ran on the Mac at the same time. Before the training the answers earned 0.67 on average, because most were partly right, and after it 0.99.

### Which of the two

- **Learn from answers** if the references are what the model should write, word for word. It is quicker and surer. Start with it.
- **Learn from rewards** if you know what is right but not how the whole answer should read, for example because the model should think before it writes the JSON. With `sft.py` it
  would learn to leave the thinking out. The model must be right now and then before it learns, or partly right: where all 8 answers earn the same, there is nothing to learn.

### Which weights wrote an answer

Every answer carries a `weight_version`: how often the weights had been changed when it was written. The trainer looks at it at the moment when a step is about to learn from
the answer. If the version is missing, is from the future, or is more than `--max-lag` changes old, the training ends with the reason. The run is `failed` then, and no recipe can use it as `weights`.

An answer gets old because writing is slow, so TRL lets `--reuse` steps learn from the same answers. The first of them finds answers of lag 0, the next of lag 1. So in
this trainer the lag is never more than `--reuse` less 1, and with `--reuse 4 --max-lag 1` the third step stops the training. The bound guards against a change of the options or of TRL that
nobody noticed. The log shows the average as `lag`.

TRL also has a trainer that writes answers while it learns, `AsyncGRPOTrainer`. Its answers carry a version too, but it leaves out those that are too old and goes on. It needs a server
with vLLM beside it, and we have not tried it.

### The options of `grpo.py`

`--model`, `--items`, `--out`, `--steps`, `--rank` and `--merge` are those of `sft.py`. `--cpu` too, but without a number. The others:

| Option | Meaning |
|---|---|
| `--learning-rate` | As in `sft.py`, but smaller. With the 0.0002 of `sft.py` one of three trainings nearly unlearned the task: in its first 10 steps the answers earned 0.15 on average, and the very first ones 0.63 |
| `--batch`, `--answers` | How many questions a step looks at, and how many answers it gets to each |
| `--max-tokens` | Where an answer is cut off. An object or a list that is cut counts for nothing, so such an answer mostly earns 0. What is whole inside it counts, as for the scorer `json` |
| `--reuse`, `--max-lag` | How many steps learn from the same answers, and how old an answer may be |
| `--save-every` | As in `sft.py`, but a multiple of `--reuse`, because a checkpoint does not hold answers |
| `--seed` | Decides the first weights of the adapter, the order of the items and, with the weights, the answers |

## On a rented GPU

`train-modal.json` is the same job on an `L4` at [Modal](experiments.md#on-a-rented-machine), in the image that the makers of TRL publish. The digest in it says exactly
which one, and so which version of everything.

```json examples/train/train-modal.json
{
  "hypothesis": "After 60 steps on practice orders the model writes the JSON that is asked for without a system prompt",
  "place": {
    "backend": "modal",
    "device": "L4",
    "image": "huggingface/trl@sha256:007cc137a21e8bdd63e66dc5839fcd43276b4af4bb0d0018f49d7e80a872b387",
    "max_seconds": 900
  },
  "job": {
    "argv": [
      "python3", "-I", "{mount:script}/sft.py",
      "--model", "{mount:model}",
      "--items", "{mount:items}/train.jsonl",
      "--out", "{out}",
      "--steps", "60",
      "--save-every", "20",
      "--merge"
    ],
    "inputs": { "script": "sft.py", "model": "base", "items": "train.jsonl" },
    "starts": 3,
    "max_seconds_in_all": 900
  }
}
```

It needs the login and the grant that are described there. A training cost about 2 cents and took 75 to 96 seconds. The first one took two and a half
minutes longer, because Modal had to fetch the image. The most it can cost is $0.38, because its three starts [together](experiments.md#one-limit-for-all-starts)
may take 15 minutes. Without `max_seconds_in_all` the run would hold $1.14 until it ends, for 15 minutes each.

`grpo.json` becomes a job for a rented GPU with the same `place`. A training cost 7 cents and took three and a half minutes, and its model had 292 of 300 practice questions right. With `"--reuse", "4"` the
training ended at step 3, and the run says why: `an answer is 2 updates old, and --max-lag allows 1`.

### More than one GPU

This is for `sft.py`. We have not tried `grpo.py` on more than one GPU.

With `"gpus": 2` in `place`, the trainer starts one process for each GPU of the machine, with `torchrun`, and they share the items of each step. Nothing else changes in
the file: `--batch` is still the number of items per step in all. The trainer stops at once if the GPUs cannot share it evenly.

- **The same training.** On the CPU of a Mac, eight steps with one process and with two had the same losses to four digits. Another seed changed them by up to 0.043.
- **Checkpoints.** The first process writes a checkpoint after all have saved their part. It has the random numbers of each process, so go on from it with as many GPUs as before.
- **If one process is killed**, `torchrun` ends the others, and the log says which one it was. The program then ends with an error, so Stack does not start it
  again by itself. If the whole machine is taken away, it does, as with one GPU.

On two `L4` the training above took 115 seconds and cost 5 cents, more than on one. Its model had 298 of 300 practice questions right, as those of one GPU. The losses were close too:
0.202 in place of 0.198 in the first step, because numbers with 16 bits round differently in smaller batches. A training that we ended at step 44 went on from step 40. Its result was not
the same bit for bit, but nearer to that of an undisturbed one than two undisturbed trainings with the same seed on one GPU are to each other.

So a small model gains nothing from a second GPU. It can pay when each step takes long.

## When a training is killed

All these trainings have `"starts": 3`. If the machine is taken away or the time is up, Stack starts the trainer again, and it goes on from its last checkpoint with the same
weights, optimizer, random numbers and place in the items. At most `--save-every` steps are lost. [Experiments](experiments.md#a-job-that-goes-on-after-it-was-killed)
describes the rules. On a rented GPU, [`max_seconds_in_all`](experiments.md#one-limit-for-all-starts) keeps the starts from holding three times the money.

We tried this by ending the trainer from outside, at step 40 on a Mac and at step 26 on an `L4`. Both went on from the last checkpoint, and both ended with the
same file of weights, bit for bit, as a training with the same seed that nobody had ended.

On a rented GPU even two trainings that nobody ends can differ. Of two with the same seed on an `L4`, one had the bytes of the killed one. The other
was 0.08% away, where another seed makes 0.4%. With 300 practice questions they had 298 and 299 right.

The random numbers of a Mac's GPU are not part of a checkpoint. Models that use some while they learn, for dropout, go on there with others than without a kill. The model
of this example uses none. `grpo.py` uses many to write its answers, so it does not rely on the checkpoint: it derives them from `--seed` and the number of the step. We ended
it on a Mac after step 30 of 40, it went on from step 20, and it made the same file of weights, bit for bit. On a
rented GPU it does not: there two trainings with the same seed that nobody ends differ too. One that we ended after step 30 went on from step 20, and its model had 287 of 300 right, where one that nobody ended had 292.

## Fewer bits per weight

`quantize.py` writes the weights of a model with 8 or 4 bits each, with [llm-compressor](https://github.com/vllm-project/llm-compressor), for the engine
[`vllm`](experiments.md#on-a-rented-machine). `quantize-modal.json` runs it on an `L4`. Put the run of your training in the place of `r4` there, then measure what comes out.

| The trained model on an `L4` | File of weights | Right answers of 300 | Half of the answers came within |
|---|---|---|---|
| As it was trained, 16 bits, four trainings | 988 MB | 298, 300, 300, 299 | 0.40, 0.40, 0.40, 0.32 s |
| `W8A8`, made from the last of them | 631 MB | 297 | 0.36 s |

So it became smaller and stayed as good, but we cannot say that it is faster: models of the same size took 0.32 to 0.40 seconds on different machines. In a larger model there is more
to gain. Here more than a quarter of the numbers are the table of tokens, which keeps its 16 bits. Making it took two and a half minutes and cost 5 cents.

## A trainer of your own

A trainer is any program that can run as a job. It reads its inputs at `{mount:NAME}` and writes to `{out}`. Three things make it a good one:

- **The result is what engines read:** a directory with `config.json`, the tokenizer and safetensors, and nothing that changes from run to run, such as a date.
- **It writes checkpoints** as [described there](experiments.md#a-job-that-goes-on-after-it-was-killed), and goes on from `STACK_RESUME` if that is set.
- **It needs no network at Modal.** Put what it needs into the image or into its inputs.
  With Transformers, set `"USE_HUB_KERNELS": "NO"` under `env`. If the package `kernels` is in the image, as in that of TRL, Transformers otherwise looks for faster
  kernels at Hugging Face when it loads a model, and `from_pretrained` fails: `Version 2 of 'kernels-community/rotary' is not available in the local cache`. `sft.py` sets it too.

## Limits

- **Learning items and exams.** Stack keeps the questions of measurements out of exams, but it does not know what a job learned from. With questions from a generator,
  as here, use another seed to learn. With a file, keep the exam's questions out of it yourself.
- **One machine.** `sft.py` uses all GPUs of one machine, at Modal up to 8. It cannot train on several machines. Each GPU holds the whole model, so more of them
  do not make room for a larger one.
