#!/usr/bin/env -S uv run --script
# /// script
# requires-python = "==3.13.*"
# dependencies = [
#   "trl==1.21.0",
#   "transformers==5.25.1",
#   "peft==0.22.0",
#   "accelerate==1.16.0",
#   "datasets==5.2.0",
#   "torch==2.14.0",
# ]
# [tool.uv]
# exclude-newer = "2026-12-29T07:10:00Z"
# ///
"""Teach a model by rewards for its own answers, with GRPO of TRL and LoRA: `./grpo.py --model DIR --items FILE --out DIR`.

The model answers each question several times, and learns from the answers that agree more with the `reference` than the others.
Each answer carries the version of the weights that wrote it, and the training ends if one of them is missing or too old.
`sft.py` has to lie beside this file, or in a directory of `PYTHONPATH`, where nothing is written because it can be an input of
a job. Checkpoints and versions are as described there.
"""

import argparse
import fractions
import importlib.metadata
import importlib.util
import json
import math
import os
import pathlib
import re
import sys

sys.dont_write_bytecode = True
import sft


def arguments(argv):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--model", type=pathlib.Path, required=True, help="directory with config.json and safetensors")
    parser.add_argument("--items", type=pathlib.Path, required=True, help="one item with input and reference per line")
    parser.add_argument("--out", type=pathlib.Path, required=True)
    parser.add_argument("--steps", type=sft.count, default=40, help="how often the weights are changed")
    parser.add_argument("--batch", type=sft.count, default=4, help="questions per step")
    parser.add_argument("--answers", type=sft.count, default=8, help="to each question, compared with each other")
    parser.add_argument("--max-tokens", type=sft.count, default=200, help="of an answer")
    parser.add_argument("--reuse", type=sft.count, default=2, help="steps that learn from the same answers")
    parser.add_argument("--max-lag", type=int, default=1, help="changes of the weights since an answer was written")
    parser.add_argument("--learning-rate", type=float, default=5e-5, help="at first; it falls to 0 until the end")
    parser.add_argument("--rank", type=sft.count, default=16, help="size of the LoRA adapter")
    parser.add_argument("--save-every", type=sft.count, default=20, help="steps between two checkpoints")
    parser.add_argument("--log-every", type=sft.count, default=10, help="steps between two printed lines")
    parser.add_argument("--seed", type=int, default=0, help="of the adapter, the order of the items and the answers")
    parser.add_argument("--merge", action="store_true", help="write the whole model and not the adapter alone")
    parser.add_argument("--cpu", action="store_true", help="leave the GPU alone")
    asked = parser.parse_args(argv)
    if asked.save_every % asked.reuse:
        parser.error("--save-every must be a multiple of --reuse, because a checkpoint does not hold answers")
    return asked


def number(text):
    """A number as Stack reads it: exact if it is whole and has 64 bits, and else a float, which may be just that whole number."""
    if text.removeprefix("-").isdigit() and -(2**63) <= int(text) < 2**64:
        return int(text)
    value = float(text)
    if not math.isfinite(value):
        raise ValueError(f"JSON has no number {text}")
    return int(value) if value.is_integer() and abs(value) < 2**53 else value


JSON = json.JSONDecoder(parse_int=number, parse_float=number, parse_constant=number)


def values(text):
    """The JSON objects, lists and texts in quotes in `text`, whatever is written around them, as the scorer `json` finds them."""
    start = 0
    while found := re.compile(r'["\[{]').search(text, start):
        try:
            value, end = JSON.raw_decode(text, found.start())
            json.dumps(value, ensure_ascii=False).encode()
            yield value
        except (ValueError, RecursionError):
            end = found.end()
        start = end


def agreement(value, reference):
    """From 0 to 1: the share of the fields that are right, where a field too many counts as a wrong one."""
    if type(value) is not type(reference) or not isinstance(value, dict | list):
        return fractions.Fraction(type(value) is type(reference) and value == reference)
    mine, right = (dict(enumerate(it)) if isinstance(it, list) else it for it in (value, reference))
    every = mine.keys() | right.keys()
    if not every:
        return fractions.Fraction(1)
    return sum(agreement(mine[key], right[key]) for key in mine.keys() & right.keys()) / fractions.Fraction(len(every))


def reward(answer, reference):
    """1 for what the scorer `json` takes as right, or `exact` for a reference that is text. JSON that is partly right earns a part,
    and never so much that a number of 16 bits would round it to 1."""
    if not isinstance(reference, dict | list):
        return float(answer.strip() == (reference if isinstance(reference, str) else json.dumps(reference)).strip())
    reference = JSON.decode(json.dumps(reference))
    earned = min((agreement(it, reference) for it in values(answer) if type(it) is type(reference)), default=0)
    return 1.0 if earned == 1 else min(float(earned), 0.99)


def check(versions, answers, now, most):
    """End the training unless each answer of a batch names weights that are at most `most` updates older than `now`."""
    if len(versions) != answers:
        sys.exit(f"step {now + 1}: {answers} answers, but {len(versions)} have a weight_version")
    for version in versions:
        if version > now:
            sys.exit(f"step {now + 1}: an answer has weight_version {version}, but the weights are at {now}")
        if now - version > most:
            sys.exit(f"step {now + 1}: an answer is {now - version} updates old, and --max-lag allows {most}")


def train(asked):
    """The model with its trained adapter. A CPU gets 32-bit numbers, because it is very slow with 16."""
    import torch
    from datasets import Dataset
    from peft import LoraConfig
    from transformers import PrinterCallback, TrainerCallback
    from trl import GRPOConfig, GRPOTrainer

    class Versioned(GRPOTrainer):
        """An answer gets its version when it is written, and TRL then keeps both together until a step learns from them."""

        def _generate_and_score_completions(self, inputs):
            """The seed makes the answers follow from the weights, so that no checkpoint has to hold random numbers."""
            version = self.state.global_step
            torch.manual_seed(asked.seed * 1_000_003 + version)
            written = super()._generate_and_score_completions(inputs)
            return written | {"weight_version": torch.full((len(inputs),), version)}

        def _compute_loss(self, model, inputs):
            versions, now = inputs.get("weight_version", torch.empty(0)).tolist(), self.state.global_step
            check(versions, len(inputs["completion_ids"]), now, asked.max_lag)
            self._metrics["train"]["lag"].append(now - min(versions))
            return super()._compute_loss(model, inputs)

    class Steps(TrainerCallback):
        def on_step_end(self, args, state, control, **_):
            """No checkpoint after the last step: from there Trainer would go on with one step too many."""
            control.should_save &= state.global_step < state.max_steps

        def on_save(self, args, state, control, **_):
            made = pathlib.Path(args.output_dir)
            sft.seal(made / f"checkpoint-{state.global_step}", made / str(state.global_step))

        def on_log(self, args, state, control, logs, **_):
            """A step that learns from the answers of the one before has no rewards of its own."""
            if "lag" in logs:
                earned = f"  reward {logs['reward']:.4f}" if "reward" in logs else ""
                print(f"step {state.global_step}/{state.max_steps}  lag {logs['lag']:.2f}{earned}", flush=True)

    def rewards(completions, reference, **_):
        return [reward(said[0]["content"], json.loads(it)) for said, it in zip(completions, reference, strict=True)]

    lines = asked.items.read_text().splitlines()
    references = [json.dumps(json.loads(line)["reference"]) for line in lines]
    prompts = [lesson["prompt"] for lesson in sft.lessons(lines)]
    trainer = Versioned(
        model=str(asked.model),
        reward_funcs=rewards,
        args=GRPOConfig(
            output_dir=str(asked.out / "ckpt"),
            model_init_kwargs={"dtype": "float32" if asked.cpu else "auto"},
            bf16=not asked.cpu,
            max_steps=asked.steps,
            per_device_train_batch_size=asked.batch * asked.answers,
            num_generations=asked.answers,
            max_completion_length=asked.max_tokens,
            num_iterations=asked.reuse,
            learning_rate=asked.learning_rate,
            save_steps=asked.save_every,
            logging_steps=asked.log_every,
            seed=asked.seed,
            use_cpu=asked.cpu,
            activation_checkpointing=False,
            disable_tqdm=True,
            report_to="none",
        ),
        train_dataset=Dataset.from_dict({"prompt": prompts, "reference": references}),
        peft_config=LoraConfig(
            r=asked.rank, lora_alpha=2 * asked.rank, target_modules="all-linear", task_type="CAUSAL_LM"
        ),
        callbacks=[Steps()],
    )
    trainer.remove_callback(PrinterCallback)
    trainer.train(resume_from_checkpoint=os.environ.get("STACK_RESUME"))
    return trainer.model


def main(argv):
    os.environ |= {"HF_HUB_OFFLINE": "1", "HF_HUB_DISABLE_PROGRESS_BARS": "1", "HF_DATASETS_DISABLE_PROGRESS_BARS": "1"}
    os.environ["USE_HUB_KERNELS"] = "NO"
    if not importlib.util.find_spec("trl"):
        os.execvp("uv", ["uv", "run", "--script", __file__, *argv])
    asked = arguments(argv)
    print(*(f"{name} {importlib.metadata.version(name)}" for name in ("trl", "transformers", "peft", "torch")))
    sft.write(train(asked), asked)


if __name__ == "__main__":
    main(sys.argv[1:])
