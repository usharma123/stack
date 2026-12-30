---
name: stack
description: Measure language models with their prompts, engines and settings, and get a better version kept, with the `stack` command or its MCP tools. Use it when a project has a `.stack` directory, when you compare prompts, weights, engines or sampling settings on a set of questions, or when someone asks you to improve a Line or to take its exam.
---

# Working with Stack

Stack runs experiments and keeps a new version only if it wins an exam on new questions. You may measure as often as you
like. Every exam is charged to the project's allowance, and one that fails makes the next exam harder. So measure first, and submit rarely.

Over MCP there are the same commands: `plan`, `put`, `run`, `status`, `logs`, `submit`, `audit`, `stop`, `why`. There, only `status` can wait, for at most 50 seconds. After
`run`, `submit` or `audit`, call `status` with the run's name and `wait` until its `state` is no longer `open`.

## The loop

1. **Look.** `stack status` lists the Lines and the last runs, each with its parent and how it did: `good` of `items`, or the verdict. `stack why orders` shows the best `recipe` of a Line, what each candidate `changed` in
   the version it had to beat and its verdict, and the policy: its `goal`, its `floors`, and in `free` what you may change. Do not try again what has failed.
2. **Write an experiment** with one change and a `hypothesis` that says what you expect. Set `parent` to the run it follows from.

   ```json
   {
     "hypothesis": "One worked example in the system prompt shows the form of the date",
     "place": { "backend": "local", "max_seconds": 900 },
     "measure": {
       "recipe": {
         "weights": "model",
         "system": "Answer with JSON. Example: {\"name\": \"Ben Hall\", \"due\": \"2026-05-03\"}",
         "engine": { "adapter": "mlx" },
         "sampling": { "temperature": 0, "max_tokens": 200 }
       },
       "items": "dev.jsonl",
       "scorer": "json",
       "load": { "concurrency": 4 }
     }
   }
   ```

3. **Check and run it.** `stack plan try.json` finds mistakes and starts nothing. `stack run try.json --wait 600` waits for the result.
4. **Read the result.** Compare the metric of the policy's `goal` with the run before, on the same questions. If that is a speed, `good` must stay above the `floors`. `doubts` must be empty. Open the file in `answers` and read the wrong
   answers: they tell you what to change next. Then go back to step 2.
5. **Confirm.** Repeat the best recipe and the Line's best version on practice questions that you have not used while you made changes.
   If the gain is much smaller than `min_effect_ppm` of the policy, do not submit.
6. **Submit once.** `stack submit orders r7 --plan` shows the size of the exam and refuses what the policy does not allow. `exams_without_a_pass` says how many exams in a row the allowance and the questions still pay for. It costs nothing. Then:
   `stack submit orders r7 --hypothesis "why it is better" --wait 600`
7. **Report the verdict as it is.** It is in `end`, `result`, `verdict`: `outcome` and `reason`. The `state` of a run whose exam failed is `succeeded`, because the exam took
   place. The candidate is a version of the Line only if `kept_as` has a number. A failed exam is a result. Measure something else before you submit again.

## Mistakes to avoid

- **Asking for an exam to find out whether an idea works.** That is what a measurement is for.
- **Submitting the same recipe again after a fail,** with another key or hypothesis. It is charged again, and it is luck if it passes.
- **Believing small differences.** Among 100 questions, a few more right answers are chance. Use more questions.
- **Practising on the exam.** Never read `.stack/judge`, never change files in `.stack`, and never ask for the exam's questions. A pass that you got in this way is worth
  nothing. If you saw exam questions by accident, say so.
- **Using the commands of the owner.** `init`, `seal`, `grant`, `revert` and `export` are for the person who owns the project. If the policy or the grant stops
  you, ask them.
- **Changing more than `free` allows.** The answer is then `not_comparable`, and it names what differs.
- **Leaving a server running.** A `serve` run keeps the GPU, and everyone waits. Stop it with `stack stop r7`, and give it `"idle_seconds": 1800, "yield_seconds": 60` in its `place`
  for when you forget: it then ends if nobody asked it for half an hour, or for a minute while another run waits for the GPU. Only on this machine.
- **Forgetting the recipe when you talk to a server.** It does not add `system` and `sampling`. `stack status` shows under `send` what to send.

## Good to know

- A run goes on when you leave. `stack status r7 --wait 600` waits for it again.
- `stack logs r7` shows the end of what the programs of a run printed, also while they run.
- The same experiment gives the same run and its result. To measure again, add `--key` with a new name. `status`, `why`, `logs` and `stop` take a key too.
- If you are not sure that a command arrived, send it again with the same key. It will not start twice. After a run that failed, use another key.
- With `--wait`, exit code 0 means that the run succeeded and, if it was an exam, that the candidate was kept. 1 means that it did not, or not yet. Look at `state` and `reason`.
- `family_busy` means that someone else's exam is going on. Submit again later.
- `audit_due` means that the best version must first be measured against version 0. Run `stack audit orders --wait 600` and report what it found. If it failed, an earlier version is
  the best again: look at the Line before you submit, and run the next audit if `audit_due` comes again.
- A run that waits for the GPU says `queued behind` and a name. Do not stop runs that are not yours.
- `"weights": "r7"` means the files that job `r7` made.
- A job with `"starts": 3` holds the money for three times `max_seconds`. If it writes checkpoints, add `"max_seconds_in_all"` to the `job`, a little more than one whole training takes: only that is held, and the rest pays for another run.
- To try a public model of Hugging Face, run `stack put hf://ORG/REPO@COMMIT` with all 40 digits of the commit and use the name that it prints. For one GGUF file add `/FILE`. Nothing is downloaded until
  a run needs it, and Modal gets it directly from there. Private and gated models are refused. Never put a token into an experiment.
- An error has a `code`, a `message` and often a `hint`. Repeat the command only if `retryable` is true.
- Every verdict is `self-judged`: it was made on a machine where you could have cheated. Do not present it as more than that.

The guides are `docs/experiments.md`, `docs/training.md` and `docs/exams.md` in the source of Stack, https://github.com/usharma123/stack.
