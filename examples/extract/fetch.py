#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.10"
# dependencies = ["huggingface_hub==2.8.0"]
# ///
"""Download one commit of a model from Hugging Face: `./fetch.py REPOSITORY COMMIT DIRECTORY [FILE...]`.

One commit always has the same files, so what is downloaded has the same name in Stack on every machine. A branch such as
`main` is refused, because it can hold something else tomorrow. The directory must be new or empty.
"""

import fnmatch
import pathlib
import re
import shutil
import sys


def main(repository, commit, directory, *files):
    if not re.fullmatch("[0-9a-f]{40}", commit):
        sys.exit(f"{commit} is not a commit, which has 40 digits from 0 to 9 and a to f")
    directory = pathlib.Path(directory)
    if directory.exists() and any(directory.iterdir()):
        sys.exit(f"{directory} is not empty")
    from huggingface_hub import snapshot_download

    snapshot_download(repository, revision=commit, local_dir=directory, allow_patterns=files or None)
    shutil.rmtree(directory / ".cache")
    made = [path.relative_to(directory).as_posix() for path in directory.rglob("*") if path.is_file()]
    for name in files or ["*"]:
        if not fnmatch.filter(made, name + "*" * name.endswith("/")):
            sys.exit(f"no file {name} came from {repository} at {commit}")


main(*sys.argv[1:])
