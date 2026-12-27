"""Count code, comments and documentation, and the shipped binary's size."""
from pathlib import Path
import re
import subprocess

TOKEN = re.compile(r'''
    (?P<raw>b?c?r(?P<hashes>\#*)".*?"(?P=hashes))
  | (?P<string>[bc]?"(?:\\.|[^"\\])*")
  | (?P<char>b?'(?:\\(?:x[0-9a-fA-F]{2}|u\{[^}]*\}|.)|[^'\\])')
  | (?P<doc>//[/!](?!/)[^\n]*|/\*[*!](?![*/]).*?\*/)
  | (?P<comment>//[^\n]*|/\*.*?\*/)
''', re.S | re.X)


def rust(text):
    """Return (code lines, code tokens, plain comment count, doc lines) of Rust source."""
    comments = docs = 0

    def replace(match):
        nonlocal comments, docs
        kind, body = match.lastgroup, match[0]
        if match["doc"]:
            docs += body.count("\n") + 1
            return "\n" * body.count("\n")
        if match["comment"]:
            comments += 1
            return "\n" * body.count("\n")
        return "\n".join("x" for _ in body.split("\n"))

    code = TOKEN.sub(replace, text)
    lines = sum(bool(line.strip()) for line in code.split("\n"))
    return lines, len(re.findall(r"\w+|[^\w\s]", code)), comments, docs


def split_tests(text):
    """Split inline `#[cfg(test)] mod name { … }` blocks from product code."""
    product, tests, position = [], [], 0
    for match in re.finditer(r"^#\[cfg\((?:all\()?test\b[^\n]*\n(?:#\[[^\n]*\n)*(?:pub(?:\([^)]*\))? )?mod \w+ \{\n.*?^\}\n", text, re.M | re.S):
        product.append(text[position:match.start()])
        tests.append(match[0])
        position = match.end()
    product.append(text[position:])
    return "".join(product), "".join(tests)


def measure(root, binary=None):
    """Measure a checkout and, when given, its release binary."""
    root = Path(root)
    files = subprocess.run(["git", "ls-files", "src", "tests"], cwd=root, check=True, capture_output=True, text=True).stdout.split()
    total = dict(product_code=0, product_tokens=0, test_code=0, test_tokens=0, comments=0, doc_lines=0)
    for name in files:
        path = root / name
        if path.suffix != ".rs" or not path.exists():
            continue
        text = path.read_text()
        is_test = name.startswith("tests/") or re.search(r"(^|[/_])tests?(\.rs|/)", name[4:]) is not None
        product, tests = ("", text) if is_test else split_tests(text)
        for kind, part in (("product", product), ("test", tests)):
            code, tokens, comments, docs = rust(part)
            total[f"{kind}_code"] += code
            total[f"{kind}_tokens"] += tokens
            total["comments"] += comments
            total["doc_lines"] += docs
    lock = (root / "Cargo.lock").read_text()
    total["dependencies"] = lock.count("[[package]]") - 1
    if binary:
        total["binary_bytes"] = Path(binary).stat().st_size
    return total


if __name__ == "__main__":
    import json
    import sys
    print(json.dumps(measure(*sys.argv[1:]), indent=1))
