"""The scorer of the GSM8K example against what lm-eval's `strict-match` says of the same answers."""

import json
import pathlib
import subprocess
import sys

import pytest

SCORER = pathlib.Path(__file__).parents[2] / "examples/gsm8k/score.py"


@pytest.mark.parametrize(
    ("answer", "reference", "right"),
    [
        ("Work\n#### 1234", "1,234", True),
        ("Work\n#### 1,234", "1234", True),
        ("#### -10", "-10", True),
        ("#### 42.", "42", True),
        ("#### 42..", "42", False),
        ("#### 42.0", "42", False),
        ("#### $42", "42", False),
        ("#### 42 dollars", "42", True),
        ("#### 60%", "60", True),
        ("#### 10\nNo, #### 42", "42", False),
        ("The answer is 42", "42", False),
        ("", "42", False),
    ],
)
def test_an_answer_is_marked_as_lm_eval_marks_it(answer, reference, right):
    asked = {"v": 1, "op": "score", "in": {"answers": [{"input": "", "reference": reference, "answer": answer}]}}
    ran = subprocess.run([sys.executable, SCORER], input=json.dumps(asked), capture_output=True, text=True, check=True)
    assert json.loads(ran.stdout) == {"ok": [right]}
