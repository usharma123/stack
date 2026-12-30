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
"""Teach a model the answers of an `items.jsonl` with TRL and LoRA: `./sft.py --model DIR --items FILE --out DIR`.

As a job of Stack it survives being killed. Every `--save-every` steps it writes a checkpoint, `ckpt/<step>` in `--out`, and
if `STACK_RESUME` names one, it goes on from there as if nothing had happened. The versions above are those of the image
`huggingface/trl:1.21.0`. Where TRL is not installed, the script starts itself again with `uv`, which installs them.
On a machine with several GPUs it starts itself once for each with `torchrun`, and they share the items of each step.
"""

import argparse
import hashlib
import importlib.metadata
import importlib.util
import json
import os
import pathlib
import shutil
import sys


def count(text):
    """A whole number above 0."""
    if (number := int(text)) < 1:
        raise ValueError
    return number


def arguments(argv):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--model", type=pathlib.Path, required=True, help="directory with config.json and safetensors")
    parser.add_argument("--items", type=pathlib.Path, required=True, help="one item with input and reference per line")
    parser.add_argument("--out", type=pathlib.Path, required=True)
    parser.add_argument("--steps", type=count, default=60)
    parser.add_argument("--batch", type=count, default=8, help="items per step, on all GPUs together")
    parser.add_argument("--learning-rate", type=float, default=2e-4, help="at first; it falls to 0 until the end")
    parser.add_argument("--rank", type=count, default=16, help="size of the LoRA adapter")
    parser.add_argument("--save-every", type=count, default=20, help="steps between two checkpoints")
    parser.add_argument("--log-every", type=count, default=10, help="steps between two printed lines")
    parser.add_argument("--seed", type=int, default=0, help="of the adapter's first weights and the order of the items")
    parser.add_argument("--merge", action="store_true", help="write the whole model and not the adapter alone")
    parser.add_argument(
        "--cpu", type=count, nargs="?", const=1, help="leave the GPU alone; use so many processes, or 1"
    )
    return parser.parse_args(argv)


def gpus():
    """How many processes train on this machine: one for each NVIDIA GPU, or one."""
    import torch

    return torch.cuda.device_count() or 1


def launch(ranks, argv):
    """Become `torchrun`, with this script as `ranks` processes. If one of them ends badly, it ends the others and says which it was.
    By its address it finds itself on machines without a network or with an odd name."""
    here = ["--standalone", "--local-addr=127.0.0.1", f"--nproc-per-node={ranks}", "--no-python"]
    python = [sys.executable, "-I"]
    os.execv(sys.executable, [*python, "-m", "torch.distributed.run", *here, *python, __file__, *argv])


def lessons(lines):
    """Each item as TRL takes it: what is asked, as an engine is asked it, and the reference as the answer."""
    for item in map(json.loads, lines):
        asked, answer = item["input"], item["reference"]
        yield {
            "prompt": asked if isinstance(asked, list) else [{"role": "user", "content": asked}],
            "completion": [{"role": "assistant", "content": answer if isinstance(answer, str) else json.dumps(answer)}],
        }


def ends(model, tokenizer):
    """The tokens with which an engine takes an answer as ended."""
    file = next(file for name in ("generation_config.json", "config.json") if (file := model / name).exists())
    more = json.loads(file.read_text()).get("eos_token_id")
    return {tokenizer.eos_token_id, *(more if isinstance(more, list) else [more])} - {None}


def teachable(taught, tokenizer, last):
    """`taught`, if the model learns each answer after the very tokens that an engine will ask it with, and to end there."""
    for line, lesson in enumerate(taught, 1):
        if not last.isdisjoint(tokenizer.encode(lesson["completion"][0]["content"], add_special_tokens=False)):
            sys.exit(f"item {line}: its answer holds one of the tokens {last}, at which an engine stops")
        asked = tokenizer.apply_chat_template(lesson["prompt"], add_generation_prompt=True, return_dict=False)
        both = tokenizer.apply_chat_template(lesson["prompt"] + lesson["completion"], return_dict=False)
        if both[: len(asked)] != asked:
            sys.exit(f"item {line}: before its answer the question has other tokens than an engine asks it with")
        if last.isdisjoint(both[len(asked) :]):
            sys.exit(
                f"item {line}: the chat template of the model does not end an answer with one of the tokens {last}"
            )
        yield lesson


def seal(written, checkpoint):
    """Make the directory `written` the checkpoint of its step, and keep the one before it. `DONE` comes last."""
    files = sorted(path for path in written.rglob("*") if path.is_file())
    sums = [f"{hashlib.sha256(path.read_bytes()).hexdigest()}  {path.relative_to(written)}\n" for path in files]
    written.rename(checkpoint)
    (checkpoint / "DONE.part").write_text("".join(sums))
    (checkpoint / "DONE.part").rename(checkpoint / "DONE")
    steps = sorted((path for path in checkpoint.parent.iterdir() if path.name.isdecimal()), key=lambda p: int(p.name))
    for old in steps[:-2]:
        shutil.rmtree(old)


def train(asked, ranks):
    """The model with its trained adapter. A CPU gets 32-bit numbers, because it is very slow with 16."""
    from accelerate import PartialState
    from datasets import Dataset
    from peft import LoraConfig
    from transformers import AutoTokenizer, PrinterCallback, TrainerCallback
    from trl import SFTConfig, SFTTrainer

    class Steps(TrainerCallback):
        def on_step_end(self, args, state, control, **_):
            """No checkpoint after the last step: from there Trainer would go on with one step too many."""
            control.should_save &= state.global_step < state.max_steps

        def on_save(self, args, state, control, **_):
            """Each rank has saved its random numbers by now. The first seals it once all are here."""
            made = pathlib.Path(args.output_dir)
            PartialState().wait_for_everyone()
            if state.is_world_process_zero:
                seal(made / f"checkpoint-{state.global_step}", made / str(state.global_step))

        def on_log(self, args, state, control, logs, **_):
            if "loss" in logs:
                print(f"step {state.global_step}/{state.max_steps}  loss {logs['loss']:.4f}", flush=True)

    tokenizer = AutoTokenizer.from_pretrained(asked.model)
    taught = teachable(lessons(asked.items.open()), tokenizer, ends(asked.model, tokenizer))
    trainer = SFTTrainer(
        model=str(asked.model),
        args=SFTConfig(
            output_dir=str(asked.out / "ckpt"),
            model_init_kwargs={"dtype": "float32" if asked.cpu else "auto"},
            bf16=not asked.cpu,
            max_length=None,
            max_steps=asked.steps,
            per_device_train_batch_size=asked.batch // ranks,
            learning_rate=asked.learning_rate,
            save_steps=asked.save_every,
            logging_steps=asked.log_every,
            seed=asked.seed,
            use_cpu=bool(asked.cpu),
            activation_checkpointing=False,
            disable_tqdm=True,
            report_to="none",
        ),
        train_dataset=Dataset.from_list(list(taught)),
        peft_config=LoraConfig(
            r=asked.rank, lora_alpha=2 * asked.rank, target_modules="all-linear", task_type="CAUSAL_LM"
        ),
        callbacks=[Steps()],
    )
    trainer.remove_callback(PrinterCallback)
    trainer.train(resume_from_checkpoint=os.environ.get("STACK_RESUME"))
    return trainer.model


def write(model, asked):
    """The adapter, or all of the model as it was with other weights in it. The same training gives the same bytes."""
    if asked.merge:
        from transformers import AutoConfig

        model.merge_and_unload().to(AutoConfig.from_pretrained(asked.model).dtype).save_pretrained(asked.out)
        for file in asked.model.iterdir():
            if file.is_file() and file.suffix != ".safetensors" and not file.name.endswith(".index.json"):
                shutil.copyfile(file, asked.out / file.name)
    else:
        model.save_pretrained(asked.out)
        (asked.out / "README.md").unlink()
        config = json.loads((asked.out / "adapter_config.json").read_text())
        config |= {"base_model_name_or_path": None, "target_modules": sorted(config["target_modules"])}
        (asked.out / "adapter_config.json").write_text(json.dumps(config, indent=2))
    shutil.rmtree(asked.out / "ckpt")


def main(argv):
    os.environ |= {"HF_HUB_OFFLINE": "1", "HF_HUB_DISABLE_PROGRESS_BARS": "1", "HF_DATASETS_DISABLE_PROGRESS_BARS": "1"}
    os.environ["USE_HUB_KERNELS"] = "NO"
    if not importlib.util.find_spec("trl"):
        os.execvp("uv", ["uv", "run", "--script", __file__, *argv])
    asked = arguments(argv)
    ranks, rank = asked.cpu or gpus(), int(os.environ.get("RANK", "0"))
    if asked.batch % ranks:
        sys.exit(f"--batch {asked.batch} cannot be shared evenly by {ranks} processes, one for each GPU")
    if ranks > 1 and "RANK" not in os.environ:
        launch(ranks, argv)
    if rank:
        os.dup2(os.open(os.devnull, os.O_WRONLY), sys.stdout.fileno())
    print(*(f"{name} {importlib.metadata.version(name)}" for name in ("trl", "transformers", "peft", "torch")))
    model = train(asked, ranks)
    if not rank:
        write(model, asked)


if __name__ == "__main__":
    main(sys.argv[1:])
