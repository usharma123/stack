#!/usr/bin/env -S uv run --script
# /// script
# requires-python = "==3.12.*"
# dependencies = [
#   "llmcompressor==0.14.0.1",
#   "compressed-tensors==0.19.0",
#   "transformers==5.17.0",
#   "accelerate==1.16.0",
#   "datasets==5.1.0",
#   "torch==2.13.0",
# ]
# [tool.uv]
# exclude-newer = "2026-12-24T05:00:00Z"
# ///
"""Make the weights of a model smaller for vLLM with GPTQ: `./quantize.py --model DIR --items FILE --out DIR`.

The items show it which numbers matter, so take some that are like what the model will be asked. It takes a minute or two and
writes no checkpoints. The versions above are those of the image `odh-pipeline-runtime-pytorch-llmcompressor-cuda-py312-ubi9`
of Open Data Hub. Where llm-compressor is not installed, the script starts itself again with `uv`, which installs them.
PyTorch and llm-compressor would compile kernels with a C compiler while it runs, which fails on rented machines, so both are told not to.
"""

import argparse
import importlib.util
import json
import os
import pathlib
import shutil
import sys


def arguments(argv):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--model", type=pathlib.Path, required=True, help="directory with config.json and safetensors")
    parser.add_argument("--items", type=pathlib.Path, required=True, help="one item with input and reference per line")
    parser.add_argument("--out", type=pathlib.Path, required=True)
    parser.add_argument("--scheme", choices=["W8A8", "W4A16"], default="W8A8", help="bits of weights and activations")
    parser.add_argument("--count", type=int, default=128, help="how many of the items it looks at")
    return parser.parse_args(argv)


def main(argv):
    os.environ |= {"HF_HUB_OFFLINE": "1", "HF_HUB_DISABLE_PROGRESS_BARS": "1", "HF_DATASETS_DISABLE_PROGRESS_BARS": "1"}
    os.environ |= {"TORCH_DISABLE_NATIVE_JIT": "1", "CT_ENFORCE_EAGER": "1"}
    if not importlib.util.find_spec("llmcompressor"):
        os.execvp("uv", ["uv", "run", "--script", __file__, *argv])
    asked = arguments(argv)
    from datasets import Dataset
    from llmcompressor import oneshot
    from llmcompressor.modifiers.gptq import GPTQModifier
    from transformers import AutoModelForCausalLM, AutoTokenizer

    tokenizer = AutoTokenizer.from_pretrained(asked.model)
    seen = []
    for item in map(json.loads, asked.items.open().readlines()[: asked.count]):
        said, answer = item["input"], item["reference"]
        chat = said if isinstance(said, list) else [{"role": "user", "content": said}]
        chat += [{"role": "assistant", "content": answer if isinstance(answer, str) else json.dumps(answer)}]
        seen.append({"input_ids": tokenizer.apply_chat_template(chat, return_dict=False)})
    model = AutoModelForCausalLM.from_pretrained(asked.model, dtype="auto")
    oneshot(
        model=model,
        tokenizer=tokenizer,
        dataset=Dataset.from_list(seen),
        recipe=GPTQModifier(targets="Linear", scheme=asked.scheme, ignore=["lm_head"]),
        num_calibration_samples=len(seen),
        shuffle_calibration_samples=False,
        max_seq_length=max(len(row["input_ids"]) for row in seen),
    )
    model.save_pretrained(asked.out, save_compressed=True)
    for file in asked.model.iterdir():
        weights = file.suffix == ".safetensors" or file.name.endswith(".index.json")
        if file.is_file() and not weights and file.name != "config.json":
            shutil.copyfile(file, asked.out / file.name)


if __name__ == "__main__":
    main(sys.argv[1:])
