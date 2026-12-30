#!/usr/bin/env python3
"""The files of a repository of the Hugging Face Hub at one commit, as an artifact.

As an adapter it follows docs/DESIGN.md. At a backend it is the program of a launch, which has the question as its argument.

| op | in | ok |
|---|---|---|
| `list` | `hub`, `origin` | `path`, `sha256`, `size` and `exec` of each file. Those without a sha256 at the Hub are read for it |
| `bring` | also `artifact`, `into` | `null`, once the directory `into` holds the files and they make the name of the artifact |

An origin is `hf://ORG/REPO@COMMIT`, or that with `/FILE` or `/DIRECTORY/`. No request has a login, and none is looked for.
"""

import concurrent.futures
import hashlib
import http.client
import json
import os
import pathlib
import re
import sys
import time
import urllib.parse
import urllib.request

ORIGIN = re.compile(r"hf://([\w-][\w.-]*/[\w-][\w.-]*)@([0-9a-f]{40})(?:/(.+))?", re.ASCII)
WAITS = {"list": [0.5], "bring": [1] * 300}
"""How long to wait before each further try, in seconds."""


class Refused(Exception):
    pass


def ask(url, start=0):
    part = {"Range": f"bytes={start}-"} if start else {}
    return urllib.request.urlopen(urllib.request.Request(url, headers={"User-Agent": "stack", **part}), timeout=60)


def insist(question, waits):
    """What `question` returns. It is asked again if the network or the Hub fails."""
    for wait in [*waits, None]:
        try:
            return question()
        except (OSError, http.client.HTTPException) as error:
            code = getattr(error, "code", None)
            if code in (401, 403):
                raise Refused("the repository is private, gated or not there, and Stack uses no login") from error
            if code == 404:
                raise Refused("the Hub does not have this commit or file") from error
            if wait is None:
                raise Refused(f"the files could not be read from the Hub: {error}") from error
        time.sleep(wait)


def page(url):
    with ask(url) as answer:
        return json.load(answer), answer.headers.get("Link") or ""


def listed(hub, origin, waits):
    """The files that `origin` names, by their paths in the artifact: where each is, and its sha256 if the Hub knows it."""
    if not (named := ORIGIN.fullmatch(origin)):
        raise Refused("write hf://ORG/REPO@COMMIT with all 40 digits of the commit: a branch or a tag can move")
    repo, commit, inner = named[1], named[2], named[3] or ""
    about, _ = insist(lambda: page(f"{hub}/api/models/{repo}/revision/{commit}"), waits)
    if about["sha"] != commit:
        raise Refused(f"{commit} is not a commit of {repo}, but a name for {about['sha']}")
    if about.get("private") or about.get("gated"):
        raise Refused(f"{repo} is gated: its files need a login, and Stack uses none")
    url, there = f"{hub}/api/models/{repo}/tree/{commit}?recursive=true", []
    while url:
        some, links = insist(lambda url=url: page(url), waits)
        there += [file for file in some if file["type"] == "file"]
        after = re.search(r'<([^>]+)>; *rel="?next\b', links)
        url = after and after[1]
    whole, base = inner == "" or inner.endswith("/"), inner[: inner.rfind("/") + 1]
    there = [file for file in there if (file["path"].startswith(inner) if whole else file["path"] == inner)]
    if not there or any({"", ".", ".."} & set(file["path"].split("/")) for file in there):
        raise Refused(f"{repo} has no {inner or 'files'} at this commit. The name of a directory ends with /")
    at = f"{hub}/{repo}/resolve/{commit}/"
    return [
        {"path": file["path"][len(base) :], "url": at + urllib.parse.quote(file["path"]), "size": file["size"]}
        | {"sha256": file.get("lfs", {}).get("oid")}
        for file in sorted(there, key=lambda file: file["path"])
    ]


def read(file, waits, write=lambda block: None):
    """Pass the bytes of `file` to `write` and tell what they are. If they break off, they go on from there."""
    digest, size = hashlib.sha256(), 0

    def rest():
        nonlocal size
        with ask(file["url"], size) as answer:
            if size and answer.status != 206:
                raise ConnectionError("it gives no part of a file")
            while block := answer.read(1 << 20):
                write(block)
                digest.update(block)
                size += len(block)
            if answer.length:
                raise ConnectionError("the file broke off")

    insist(rest, waits)
    if size != file["size"] or file["sha256"] not in (None, digest.hexdigest()):
        raise Refused(f"what came as {file['path']} is not what the Hub lists")
    return {"exec": False, "path": file["path"], "sha256": digest.hexdigest(), "size": size}


def answer(op, asked, pool):
    waits = WAITS[op]
    files = listed(asked["hub"], asked["origin"], waits)

    def look(file):
        return {"exec": False, **{name: file[name] for name in ("path", "sha256", "size")}}

    if op == "list":
        return list(pool.map(lambda file: look(file) if file["sha256"] else read(file, waits), files))

    def bring(file):
        path = pathlib.Path(asked["into"], file["path"])
        path.parent.mkdir(parents=True, exist_ok=True)
        with path.open("xb") as to:
            return read(file, waits, to.write)

    text = json.dumps({"files": list(pool.map(bring, files)), "v": 1}, ensure_ascii=False, separators=(",", ":"))
    if hashlib.sha256(text.encode()).hexdigest() != asked["artifact"]:
        raise Refused(f"the files at the Hub are not those of {asked['artifact']}")


def main():
    """Other downloads may still go on when one is refused, so this ends without waiting for them."""
    launched = sys.argv[1:]
    question = json.loads(launched[0]) if launched else json.load(sys.stdin)
    try:
        told = {"ok": answer(question["op"], question["in"], concurrent.futures.ThreadPoolExecutor(8))}
    except Refused as refused:
        told = {"refuse": {"code": "unsupported", "why": str(refused), "field": "origin"}}
    print(json.dumps(told), flush=True)
    os._exit(1 if launched and "refuse" in told else 0)


if __name__ == "__main__":
    main()
