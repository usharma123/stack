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


TEST_ONLY = re.compile(r"#\[cfg\((?:all\((?:[^()\]]*,\s*)?)?test\b[^\]]*\]\s*(?:#\[[^\]]*\]\s*)*")


def blank(text):
    """Return Rust source with literals and comments blanked, plus comment and doc-line counts."""
    comments = docs = 0

    def replace(match):
        nonlocal comments, docs
        body = match[0]
        if match["doc"]:
            docs += body.count("\n") + 1
        elif match["comment"]:
            comments += 1
        else:
            return "x" + "\nx" * body.count("\n") + " " * (len(body) - 1 - 2 * body.count("\n"))
        return re.sub(r"[^\n]", " ", body)

    return TOKEN.sub(replace, text), comments, docs


def item_end(code, position):
    """The end of the Rust item starting at `position` in blanked source."""
    depth = 0
    for index in range(position, len(code)):
        if code[index] in "{([":
            depth += 1
        elif code[index] in "})]":
            depth -= 1
            if depth == 0 and code[index] == "}":
                return index + 1
        elif code[index] in ";," and depth == 0:
            return index + 1
    return len(code)


def sources(root):
    """Yield (path, product text, test text) for every tracked Rust file, following test-only modules."""
    listed = subprocess.run(["git", "ls-files", "-z", "src", "tests"], cwd=root, check=True, capture_output=True, text=True).stdout
    texts = {root / name: (root / name).read_text() for name in listed.split("\0") if name.endswith(".rs") and (root / name).exists()}
    tests = {path for path in texts if path.is_relative_to(root / "tests")}
    split = {}
    for path, text in texts.items():
        code, _, _ = blank(text)
        product, own, position = [], [], 0
        for match in TEST_ONLY.finditer(code):
            if match.start() < position:
                continue
            end = item_end(code, match.end())
            product.append(text[position:match.start()])
            own.append(text[match.start():end])
            position = end
            module = re.match(r"(?:pub(?:\([^)]*\))?\s+)?mod\s+(\w+)\s*;", code[match.end():end])
            if module:
                explicit = re.search(r'#\[path\s*=\s*"([^"]+)"', text[match.start():end])
                home = path.parent if path.name in ("mod.rs", "lib.rs", "main.rs") else path.with_suffix("")
                options = [path.parent / explicit[1]] if explicit else [home / f"{module[1]}.rs", home / module[1] / "mod.rs"]
                found = [option for option in options if option in texts]
                if not found:
                    raise ValueError(f"{path}: test module {module[1]} has no file")
                tests.add(found[0])
                tests.update(other for other in texts if other.is_relative_to(found[0].with_suffix("")))
        product.append(text[position:])
        split[path] = "".join(product), "".join(own)
    for path, (product, own) in split.items():
        yield (path, "", texts[path]) if path in tests else (path, product, own)


def rust(text):
    """Return (code lines, code tokens, plain comment count, doc lines) of Rust source."""
    code, comments, docs = blank(text)
    return sum(bool(line.strip()) for line in code.split("\n")), len(re.findall(r"\w+|[^\w\s]", code)), comments, docs


def measure(root, binary=None):
    """Measure a checkout and, when given, its release binary."""
    root = Path(root).resolve()
    total = dict(product_code=0, product_tokens=0, product_bytes=0, test_code=0, test_tokens=0, comments=0, doc_lines=0)
    for _, product, tests in sources(root):
        total["product_bytes"] += len(product.encode())
        for kind, part in (("product", product), ("test", tests)):
            code, tokens, comments, docs = rust(part)
            total[f"{kind}_code"] += code
            total[f"{kind}_tokens"] += tokens
            total["comments"] += comments
            total["doc_lines"] += docs
    total["locked_packages"] = (root / "Cargo.lock").read_text().count("[[package]]") - 1
    if binary:
        total["binary_bytes"] = Path(binary).stat().st_size
    return total


if __name__ == "__main__":
    import json
    import sys
    print(json.dumps(measure(*sys.argv[1:]), indent=1))
