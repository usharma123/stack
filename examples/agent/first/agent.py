"""An agent that puts a prompt before the question and hands on what the model says."""

import json
import pathlib

prompt = pathlib.Path(__file__).with_name("prompt.txt").read_text()
question = json.loads(input())["messages"]
print(json.dumps({"ask": [{"role": "system", "content": prompt}, *question]}), flush=True)
print(json.dumps({"answer": json.loads(input())["text"]}))
