#!/usr/bin/env python3
"""As much of the Hugging Face Hub as `adapters/hub.py` uses, over HTTP on a free port, which it prints.

Usage: hub.py DIRECTORY. `DIRECTORY/ORG/REPO/` has the files of a repository, whose only commit is forty times `c`. What
is called `*.safetensors` or `*.gguf` is a large file. A line `PATH AUTHORIZATION` for each request goes to
`DIRECTORY/asked`. A repository misbehaves as its name says.
"""

import hashlib
import http.server
import json
import pathlib
import sys
import urllib.parse

REPOSITORIES = {
    "good": "does as it is asked",
    "gated": "lists its files and gives none",
    "private": "is not there for someone without a login",
    "wrong": "gives another large file than it lists",
    "breaks": "breaks off in the middle of each large file, once",
    "moved": "has another commit behind what looks like one",
    "plain": "writes the link to the next page without quotes",
    "folded": "has files in `Base` and in `base`, though the disk of the test may not tell the two apart",
}
COMMIT, PAGE = "c" * 40, 2
broken = set()


class Hub(http.server.BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def say(self, code, body=b"", **headers):
        self.send_response(code)
        self.send_header("Content-Length", str(len(body)))
        for name, value in headers.items():
            self.send_header(name.replace("_", "-"), value)
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        with (root / "asked").open("a") as asked:
            asked.write(f"{self.path} {self.headers.get('Authorization')}\n")
        url = urllib.parse.urlsplit(self.path)
        words = urllib.parse.unquote(url.path).strip("/").split("/")
        words = words[2:] if words[0] == "api" else words
        repo, (what, commit), path = "/".join(words[:2]), words[2:4], "/".join(words[4:])
        name = words[1]
        if name == "private" or not (root / repo).is_dir():
            return self.say(401)
        if commit != COMMIT:
            return self.say(404)
        if what == "revision":
            sha = "d" * 40 if name == "moved" else COMMIT
            about = {"sha": sha, "private": False, "gated": "manual" if name == "gated" else False}
            return self.say(200, json.dumps(about).encode())
        if what == "tree":
            return self.tree(root / repo, int(urllib.parse.parse_qs(url.query).get("cursor", ["0"])[0]))
        if what == "resolve" and name == "gated":
            return self.say(401)
        file = root / repo / path
        if not file.is_file():
            return self.say(404)
        if what == "resolve" and large(file):
            return self.say(302, Location=urllib.parse.quote(f"/{repo}/large/{commit}/{path}"))
        self.give(file, name)

    def tree(self, repo, start):
        paths = sorted(repo.rglob("*"), reverse=True)
        some = [about(path, repo) for path in paths[start : start + PAGE]]
        more = {"Link": f'<http://{self.headers["Host"]}{self.path.split("&")[0]}&cursor={start + PAGE}>; rel="next"'}
        if repo.name == "plain":
            more = {"Link": more["Link"].replace('"', "")}
        if repo.name == "folded":
            some = [file | {"path": file["path"].replace("Base/b", "base/b")} for file in some]
        self.say(200, json.dumps(some).encode(), **(more if paths[start + PAGE :] else {}))

    def give(self, file, name):
        data, part = file.read_bytes(), self.headers.get("Range")
        if name == "wrong" and large(file):
            data = data[::-1]
        start = int(part[len("bytes=") : -1]) if part else 0
        if name == "breaks" and large(file) and file not in broken:
            broken.add(file)
            self.send_response(200)
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            return self.wfile.write(data[: len(data) // 2])
        self.say(206 if part else 200, data[start:])


def large(path):
    return path.suffix in (".safetensors", ".gguf")


def about(path, repo):
    if path.is_dir():
        return {"type": "directory", "oid": "0" * 40, "size": 0, "path": path.relative_to(repo).as_posix()}
    data = path.read_bytes()
    file = {"type": "file", "oid": "0" * 40, "size": len(data), "path": path.relative_to(repo).as_posix()}
    lfs = {"oid": hashlib.sha256(data).hexdigest(), "size": len(data), "pointerSize": 130}
    return file | ({"lfs": lfs} if large(path) else {})


if __name__ == "__main__":
    root = pathlib.Path(sys.argv[1])
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Hub)
    print(server.server_address[1], flush=True)
    server.serve_forever()
