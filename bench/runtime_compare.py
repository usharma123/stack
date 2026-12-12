"""Time Stack's runtime command by command, cold and warm, and, on the AgentDX projects,
the external comparison arm in `bench/existing/` on the steps it has.

    python3 bench/runtime_compare.py --stack target/debug/stack --out <dir>

The `stack` arm times compile, install, env, exec, run, up and down. The `existing` arm is the
benchmark's external baseline (`bench/existing/arm.py`: the project's own tool config and
`dev.py`); it has no compile, env or task runner, so it is timed on install (its `setup`), exec,
up and down only, and needs its own program on PATH. Each arm runs every scenario it supports
in fresh, isolated roots (`arms.isolated_env`); a scenario an arm cannot run is recorded as
skipped with its reason, never dropped.

No network by default. Verified artifacts come from a loopback HTTP server, through the
debug-build variable `STACK_TEST_ARTIFACT_ORIGIN` (as in `tests/native_runtime.rs`), so the
artifact scenarios need a debug build; an untimed redirect probe checks that first and skips
them otherwise. Every proxy variable points at a loopback trap. Scenarios pinning catalog tools
or presets need `--network`: they download real releases into each fresh root, the postgres
and redis presets from Stack's published builds (usharma123/stack-binaries).

Wall-clock times on a shared machine are illustrative. See bench/README.md, "Runtime
comparison", for how to read the output.
"""
import argparse
import hashlib
import http.server
import io
import json
import os
from pathlib import Path
import platform
import shlex
import shutil
import signal
import socketserver
import statistics
import subprocess
import sys
import tarfile
import threading
import time

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import arms  # noqa: E402
from existing import arm as existing_arm  # noqa: E402

ARMS = ('stack', 'existing')
SCHEMA = 'stack-runtime-compare/3'
FIXTURE_HOST = 'https://fixture.invalid'
# Node 22's darwin-arm64 release unpacks to about 6,000 files and 190 MB; the synthetic large
# tool defaults to roughly that, so warm verification hashes a realistic amount.
LARGE_FILES = 6000
LARGE_MB = 180


# ---- scenarios ----

def listener_service(name):
    """A custom `run` service that is ready once it listens on its assigned port."""
    python = shlex.quote(sys.executable)
    return (f"[services.{name}]\nrun = '''exec {python} -m http.server \"${name.upper()}_PORT\" --bind 127.0.0.1'''\n")


def task(command):
    return f"[tasks.hello]\nrun = '{command}'\nservices = []\n"


def host():
    """This machine's lock platform and the os/arch names the artifact URL template uses."""
    system = platform.system()
    os_name, url_os = {'Darwin': ('macos', 'darwin'), 'Linux': ('linux', 'linux')}[system]
    machine = platform.machine().lower()
    arch, url_arch = ('arm64', 'arm64') if machine in {'arm64', 'aarch64'} else ('x64', 'amd64')
    return f'{os_name}-{arch}', url_os, url_arch


class Artifact:
    """A generic verified artifact: `bin/<name>` plus `files` filler files of `size` bytes in all,
    packed as `.tar.gz` once and served from the loopback origin."""

    def __init__(self, name, files=0, size=0):
        self.name, self.files, self.size = name, files, size
        self._bytes = None

    def data(self):
        if self._bytes is None:
            self._bytes = build_archive(self.name, self.files, self.size)
        return self._bytes

    def path(self):
        _, url_os, url_arch = host()
        return f'/{self.name}-1.0.0-{url_os}-{url_arch}.tar.gz'

    def declaration(self):
        return (f'{self.name} = {{ version = "1.0.0", url = "{FIXTURE_HOST}/{self.name}-{{version}}-{{os}}-{{arch}}.tar.gz",'
                f' bin = ["bin"] }}\n')

    def lock_entry(self):
        data = self.data()
        plat = host()[0]
        return (f'\n[[tool]]\nname = "{self.name}"\nkind = "artifact"\n'
                f'url = "{FIXTURE_HOST}/{self.name}-{{version}}-{{os}}-{{arch}}.tar.gz"\nstrip = 0\nbin = ["bin"]\n'
                f'requested = "1.0.0"\nresolved = "1.0.0"\nplatforms = ["{plat}"]\n\n'
                f'[[tool.target]]\nplatform = "{plat}"\nbin = ["bin"]\n\n'
                f'  [[tool.target.artifact]]\n  role = "main"\n  url = "{FIXTURE_HOST}{self.path()}"\n'
                f'  sha256 = "{hashlib.sha256(data).hexdigest()}"\n  size = {len(data)}\n  format = "tar.gz"\n'
                f'  strip = 0\n  checksum = "computed"\n')


def build_archive(name, files, size):
    """`bin/<name>` (prints that it ran) and `files` filler files under `lib/`, `size` bytes in
    all. Filler content is distinct per file but compresses well, so packing stays fast while
    unpacking and hashing see the full size."""
    out = io.BytesIO()
    with tarfile.open(fileobj=out, mode='w:gz', compresslevel=1) as tar:
        def add(path, body, mode=0o644):
            info = tarfile.TarInfo(path)
            info.size, info.mode, info.mtime = len(body), mode, 0
            tar.addfile(info, io.BytesIO(body))
        for directory in ['bin/'] + (['lib/'] if files else []):
            info = tarfile.TarInfo(directory)
            info.type, info.mode, info.mtime = tarfile.DIRTYPE, 0o755, 0
            tar.addfile(info)
        add(f'bin/{name}', f'#!/bin/sh\necho "{name}-ran $*"\n'.encode(), 0o755)
        each = size // files if files else 0
        for i in range(files):
            head = f'{name} filler {i}\n'.encode()
            add(f'lib/{i // 500:03d}/f{i:05d}.txt', head + b'x' * max(0, each - len(head)))
    return out.getvalue()


class Scenario:
    def __init__(self, name, summary, toml, artifacts=(), presets=(), skills=False, network=False,
                 fixture=None, has_services=True):
        self.name, self.summary, self.toml = name, summary, toml
        self.artifacts, self.presets, self.skills = list(artifacts), list(presets), skills
        self.network, self.fixture, self.has_services = network, fixture, has_services

    def skip_reason(self, arm, network):
        """Why `arm` cannot run this scenario, or None. Whether the existing arm's program is
        on PATH is checked once, in `main`."""
        if self.network and not network:
            return 'pins catalog releases or presets, which need the network; pass --network'
        if arm == 'existing' and not self.fixture:
            return 'the existing arm (bench/existing/) has a setup only for the AgentDX projects'
        return None

    def stack_toml(self):
        plat = host()[0]
        head = f'[lock]\nplatforms = ["{plat}"]\n\n' if self.artifacts else ''
        tools = ''.join(a.declaration() for a in self.artifacts)
        return head + (f'[tools]\n{tools}\n' if tools else '') + self.toml

    def lock(self):
        """A version 4 lock for the artifact scenarios (resolving them needs the real origin),
        else None: compile writes the lock, offline."""
        if not self.artifacts:
            return None
        return '# Generated by `stack compile`. Commit this file.\nversion = 4\n' + ''.join(a.lock_entry() for a in self.artifacts)


def scenarios(large_files=LARGE_FILES, large_mb=LARGE_MB):
    demo, large = Artifact('demo'), Artifact('bigtool', large_files, large_mb * 1024 * 1024)
    web = listener_service('web')
    catalog = arms.stack_toml('catalog')
    return [
        Scenario('services-only', 'no tools; a custom run service and a trivial task', f'{web}\n{task("true")}'),
        Scenario('skills-dir', 'services-only plus [skills] dir', f'{web}\n{task("true")}\n[skills]\ndir = ".claude/skills"\n', skills=True),
        Scenario('artifact-small', 'one small verified artifact from the loopback origin, a run service, a task using the tool',
                 f'{web}\n{task("demo hello")}', artifacts=[demo]),
        Scenario('artifact-large', f'one verified artifact of {large_files} files and {large_mb} MB (Node-sized), a run service, a task',
                 f'{web}\n{task("bigtool hello")}', artifacts=[large]),
        Scenario('bench-slug', 'AgentDX slug project: node from the catalog, no services', arms.stack_toml('slug').replace('[tasks.test]', task('node --version') + '\n[tasks.test]'),
                 network=True, fixture='slug', has_services=False),
        Scenario('bench-catalog', 'AgentDX catalog project: node from the catalog and a node web service',
                 catalog.replace('[tasks.test]', task('node --version') + '\n[tasks.test]'), network=True, fixture='catalog'),
        Scenario('bench-ledger', 'AgentDX ledger project: python, uv, postgres and redis presets, a python api service',
                 arms.stack_toml('ledger').replace('[tasks.test]', task('python --version') + '\n[tasks.test]'),
                 presets=['postgres', 'redis'], network=True, fixture='ledger'),
    ]




# ---- loopback servers ----

class Origin:
    """Serves the artifacts on 127.0.0.1 and records every request it answers."""

    def __init__(self, artifacts):
        files = {a.path(): a.data() for a in artifacts}
        self.requests = []
        origin = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_GET(self):  # noqa: N802 (http.server's name)
                origin.requests.append(self.path)
                body = files.get(self.path)
                self.send_response(200 if body is not None else 404)
                self.send_header('Content-Length', str(len(body or b'')))
                self.end_headers()
                self.wfile.write(body or b'')

            def log_message(self, *args):
                pass

        self.server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), Handler)
        self.url = f'http://127.0.0.1:{self.server.server_address[1]}'
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def close(self):
        self.server.shutdown()
        self.server.server_close()


class ProxyTrap:
    """Without --network every proxy variable points here. A program that honours them (Stack's
    downloads, Git) reaches only this loopback listener, which records the
    request line (a CONNECT names the host, which the client then never resolves) and refuses it."""

    def __init__(self):
        self.requests = []
        trap = self

        class Handler(socketserver.StreamRequestHandler):
            def handle(self):
                line = self.rfile.readline(4096).decode('latin-1').strip()
                trap.requests.append(line)
                self.wfile.write(b'HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n')

        self.server = socketserver.ThreadingTCPServer(('127.0.0.1', 0), Handler)
        self.server.daemon_threads = True
        self.url = f'http://127.0.0.1:{self.server.server_address[1]}'
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def env(self):
        names = ('HTTP_PROXY', 'HTTPS_PROXY', 'ALL_PROXY')
        out = {name: self.url for name in names} | {name.lower(): self.url for name in names}
        return out | {'NO_PROXY': '127.0.0.1,localhost', 'no_proxy': '127.0.0.1,localhost'}

    def close(self):
        self.server.shutdown()
        self.server.server_close()


# ---- counting child processes ----

def make_shims(directory, log, path):
    """A shim for every executable name on `path` that logs its PID, its name and its first
    argument to `log`, then `exec`s the real program. With `directory` first on PATH, the log
    holds every program started through a PATH lookup. `directory` and `log` must be absolute."""
    directory.mkdir(parents=True, exist_ok=True)
    seen = set()
    for entry in path.split(os.pathsep):
        folder = Path(entry)
        if not entry or folder == directory or not folder.is_dir():
            continue
        for candidate in sorted(folder.iterdir()):
            name = candidate.name
            if name in seen or not os.access(candidate, os.X_OK) or not candidate.is_file() or "'" in name:
                continue
            seen.add(name)
            shim = directory / name
            shim.write_text(f"#!/bin/sh\nprintf '%s\\t%s\\t%s\\n' \"$$\" '{name}' \"${{1:-}}\" >> {shlex.quote(str(log))}\n"
                            f"exec {shlex.quote(str(candidate))} \"$@\"\n")
            shim.chmod(0o755)
    return len(seen)


def read_process_log(text):
    """Programs started through PATH, by distinct PID. A shim that `exec`s into another shimmed
    program keeps its PID, so the pair is one process, named by the first name it logged."""
    first = {}
    for line in text.splitlines():
        parts = line.split('\t', 2)
        if len(parts) < 2 or not parts[0].isdigit():
            continue
        first.setdefault(parts[0], parts[1])
    names = {}
    for name in first.values():
        names[name] = names.get(name, 0) + 1
    return {'count': len(first), 'names': dict(sorted(names.items()))}


# ---- running one arm ----

def writable_rmtree(path):
    """Store entries are sealed read-only: open directories up, then remove. Symbolic links are
    never followed, neither to change a mode nor to remove."""
    path = Path(path)
    if path.is_symlink():
        path.unlink()
        return
    if not path.exists():
        return
    for directory, dirs, _ in os.walk(path, followlinks=False):
        for name in dirs:
            child = os.path.join(directory, name)
            if os.path.islink(child):
                continue
            try:
                os.chmod(child, 0o755)
            except OSError:
                pass
    shutil.rmtree(path, ignore_errors=True)


class Harness:
    """What one harness run shares: the binary, its options, the order of every invocation, the
    proxy trap, and each project that ran `up` and has not stopped."""

    def __init__(self, binary, work, network, timeout=600):
        self.binary, self.work, self.network, self.timeout = binary, work, network, timeout
        self.seq = 0
        self.upped = {}
        self.trap = None if network else ProxyTrap()
        self.trap_expected = 0

    def next_seq(self):
        self.seq += 1
        return self.seq

    def down_all(self):
        """`down` in every project that ran `up` and did not stop, whatever ended the run."""
        for key, (down, app, env) in list(self.upped.items()):
            try:
                subprocess.run(down, cwd=app, env=env, capture_output=True, timeout=120, stdin=subprocess.DEVNULL)
            except (OSError, subprocess.SubprocessError):
                pass
            self.upped.pop(key, None)

    def close(self):
        if self.trap:
            self.trap.close()


class Runner:
    """One pass of the `stack` arm over one scenario. Steps are named by Stack's command line
    (`args`); `ExistingRunner` maps the ones the existing arm has onto its own commands."""

    arm = 'stack'

    def __init__(self, harness, scenario, origin, label, shims=None):
        self.h, self.scenario, self.origin, self.shims = harness, scenario, origin, shims
        self.base = harness.work / f'{scenario.name}-{self.arm}-{label}'
        self.invocations, self.steps, self.problems = [], [], []
        self.pending = None

    def write_project(self, app):
        (app / 'stack.toml').write_text(self.scenario.stack_toml())
        lock = self.scenario.lock()
        if lock:
            (app / 'stack.lock').write_text(lock)

    def argv(self, app, args):
        return [str(self.h.binary), '--json', '-C', str(app), *args]

    def outcome(self, record, code, stdout, stderr):
        """`ok`, Stack's own duration, the error and the install detail, from the JSON envelope."""
        try:
            envelope = json.loads(stdout.splitlines()[0]) if stdout else {}
        except (ValueError, IndexError):
            envelope = {}
        record['ok'] = bool(envelope.get('ok')) and code == 0
        record['stack_ms'] = envelope.get('duration_ms')
        if not record['ok']:
            error = envelope.get('error') or {}
            record['error'] = {'code': error.get('code'), 'message': error.get('message'), 'stderr': stderr[-1500:]}
        steps = (envelope.get('data') or {}).get('steps')
        if steps:
            record['steps'] = [s.get('step') for s in steps]
            detail = next((s.get('detail') for s in steps if s.get('step') == 'install'), None) or {}
            record['install'] = {k: detail[k] for k in ('installed', 'cached', 'postgres_template') if k in detail}

    def fresh(self, phase):
        """A fresh root and a fresh copy of the project, which is its own new Git repository:
        empty state, cache and store, and no outer checkout for a compile to touch."""
        root = self.base / phase
        writable_rmtree(root)
        app = root / 'app'
        if self.scenario.fixture:
            shutil.copytree(HERE / 'fixtures' / self.scenario.fixture, app)
        else:
            app.mkdir(parents=True)
        self.write_project(app)
        env = arms.isolated_env(root)
        for sub in ('stack/state', 'stack/data', 'stack/cache'):
            (root / sub).mkdir(parents=True, exist_ok=True)
        if self.origin:
            env['STACK_TEST_ARTIFACT_ORIGIN'] = self.origin.url
        if self.h.trap:
            env.update(self.h.trap.env())
        if self.shims:
            env['PATH'] = f'{self.shims[0]}{os.pathsep}{env.get("PATH", "")}'
            env['STACK_TIMINGS'] = '1'
        git = subprocess.run(['git', '-c', 'init.defaultBranch=main', 'init', '-q', str(app)], env=env,
                             capture_output=True, text=True, timeout=60)
        if git.returncode:
            raise RuntimeError(f'git init {app} failed: {git.stderr}')
        return root, app, env

    def invoke(self, app, env, args, kind):
        log = self.shims[1] if self.shims else None
        if log:
            log.write_text('')
        before = len(self.origin.requests) if self.origin else 0
        if args[0] == 'up':
            self.h.upped[str(app)] = (self.argv(app, ['down']), app, env)
        argv = self.argv(app, args)
        seq, start_unix, start = self.h.next_seq(), time.time(), time.perf_counter()
        try:
            done = subprocess.run(argv, cwd=app, env=env, capture_output=True, text=True, timeout=self.h.timeout, stdin=subprocess.DEVNULL)
            code, stdout, stderr = done.returncode, done.stdout, done.stderr
        except subprocess.TimeoutExpired as e:
            partial = e.stdout or ''
            code, stdout, stderr = None, partial.decode(errors='replace') if isinstance(partial, bytes) else partial, f'timed out after {self.h.timeout}s'
        wall_ms = (time.perf_counter() - start) * 1000
        record = {'args': args, 'kind': kind, 'seq': seq, 'start_unix': round(start_unix, 3), 'end_unix': round(time.time(), 3),
                  'exit_code': code, 'wall_ms': round(wall_ms, 1)}
        self.outcome(record, code, stdout, stderr)
        if record['ok'] and self.arm == 'stack' and args[0] == 'compile' and self.scenario.presets:
            arms.check_service_pins(app, self.scenario.presets)
        if self.origin:
            record['downloads'] = len(self.origin.requests) - before
        if log:
            record['processes'] = read_process_log(log.read_text())
            record['phases'] = [line.removeprefix('stack: timing ') for line in stderr.splitlines() if line.startswith('stack: timing ')]
        if args[0] == 'down' and record['ok']:
            self.h.upped.pop(str(app), None)
        self.invocations.append({k: record[k] for k in ('seq', 'kind', 'args', 'start_unix', 'end_unix', 'exit_code', 'ok')})
        if kind != 'timed' and not record['ok']:
            problem = f'{kind} `{self.arm} {" ".join(args)}` failed (exit {code}, {(record["error"] or {}).get("code")})'
            if kind == 'cleanup':
                self.problems.append(problem)
            else:
                self.pending = problem
        return record

    def timed(self, label, temp, app, env, args):
        record = self.invoke(app, env, args, 'timed')
        invalid = []
        if self.pending:
            invalid.append(self.pending)
            self.pending = None
        if not record['ok']:
            invalid.append(f'exit {record["exit_code"]}: {record["error"]["code"]}')
        if temp == 'warm' and record.get('downloads'):
            invalid.append(f'warm sample downloaded {record["downloads"]} artifact(s)')
        if self.shims and record.get('processes') is None:
            invalid.append('no process log')
        record.update(step=label, temp=temp, valid=not invalid)
        if invalid:
            record['invalid'] = invalid
        self.steps.append(record)

    def warm(self, label, app, env, args):
        """A warm step: after one untimed priming run of the same command."""
        self.invoke(app, env, args, 'prime')
        if args[0] == 'up':
            self.invoke(app, env, ['down'], 'prime')
        self.timed(label, 'warm', app, env, args)

    def cleanup(self, app, env):
        if str(app) in self.h.upped:
            self.invoke(app, env, ['down'], 'cleanup')

    def phases(self, result):
        """Record one pass. A different server version invalidates the entire arm."""
        try:
            self.measure()
        except arms.ServicePinMismatch as error:
            result.update(status='invalid', reason=str(error))
            return
        finally:
            self.h.down_all()
            writable_rmtree(self.base)
        sample = {'steps': self.steps, 'invocations': self.invocations, 'problems': self.problems}
        if self.shims:
            result['counted'] = sample
        else:
            result['iterations'].append(sample)

    def measure(self):
        """Every measured step, in order, each phase in a fresh root.

        A: compile cold (no lock when compile can write one offline; empty state) and warm,
           compile --locked, install cold (empty store) and warm, env, exec and run warm.
        B: exec --install cold (empty store).   C: run cold (empty store).
        D: up cold (empty store), down, up warm, down.
        """
        root, app, env = self.fresh('a')
        self.timed('compile', 'cold', app, env, ['compile'])
        self.warm('compile', app, env, ['compile'])
        self.warm('compile --locked', app, env, ['compile', '--locked'])
        self.timed('install', 'cold', app, env, ['install'])
        self.warm('install', app, env, ['install'])
        self.warm('env', app, env, ['env'])
        self.warm('exec', app, env, ['exec', '--', 'true'])
        self.warm('run', app, env, ['run', 'hello'])
        self.cleanup(app, env)
        for phase, label, args in (('b', 'exec', ['exec', '--install', '--', 'true']), ('c', 'run', ['run', 'hello'])):
            root, app, env = self.fresh(phase)
            self.invoke(app, env, ['compile'], 'setup')
            self.timed(label, 'cold', app, env, args)
            self.cleanup(app, env)
        if self.scenario.has_services:
            root, app, env = self.fresh('d')
            self.invoke(app, env, ['compile'], 'setup')
            self.timed('up', 'cold', app, env, ['up'])
            self.timed('down', 'cold', app, env, ['down'])
            self.warm('up', app, env, ['up'])
            self.timed('down', 'warm', app, env, ['down'])
            self.cleanup(app, env)
        if self.pending:
            self.problems.append(self.pending)


class ExistingRunner(Runner):
    """One pass of the existing arm over an AgentDX project: `install` is its setup, `exec` its
    exec, `up` and `down` its own. Phase A times install cold and warm and exec warm; phase D,
    for a project with services, up cold, down, up warm, down. It has no compile, env, task
    runner or install-on-exec, so those rows stay empty for it."""

    arm = 'existing'

    def write_project(self, app):
        project = self.scenario.fixture
        existing_arm.prepare(project, arms.PROJECTS[project], arms.PINS, app)

    def argv(self, app, args):
        steps = existing_arm.commands(arms.PROJECTS[self.scenario.fixture], ['true'])
        named = {'install': steps['setup'][0], 'up': (steps['up'] or [None])[0], 'down': steps['down'],
                 'exec': steps['verify']}
        return named[args[0]]

    def outcome(self, record, code, stdout, stderr):
        record['ok'] = code == 0
        record['stack_ms'] = None
        if not record['ok']:
            record['error'] = {'code': f'exit {code}', 'message': None, 'stderr': stderr[-1500:]}

    def measure(self):
        root, app, env = self.fresh('a')
        self.timed('install', 'cold', app, env, ['install'])
        self.warm('install', app, env, ['install'])
        self.warm('exec', app, env, ['exec'])
        self.cleanup(app, env)
        if self.scenario.has_services:
            root, app, env = self.fresh('d')
            self.invoke(app, env, ['install'], 'setup')
            self.timed('up', 'cold', app, env, ['up'])
            self.timed('down', 'cold', app, env, ['down'])
            self.warm('up', app, env, ['up'])
            self.timed('down', 'warm', app, env, ['down'])
            self.cleanup(app, env)
        if self.pending:
            self.problems.append(self.pending)


RUNNERS = {'stack': Runner, 'existing': ExistingRunner}


def probe_redirect(harness):
    """One untimed install of a small artifact, which the loopback origin must see. A
    binary that ignores STACK_TEST_ARTIFACT_ORIGIN (any release build) fails it; its attempt at
    the fixture's own URL goes to the proxy trap (or, with --network, to an `.invalid` name that
    never resolves) and is not counted against the run."""
    artifact = Artifact('probe')
    origin = Origin([artifact])
    trapped = len(harness.trap.requests) if harness.trap else 0
    try:
        runner = Runner(harness, Scenario('redirect-probe', '', task('true'), artifacts=[artifact]), origin, 'probe')
        try:
            root, app, env = runner.fresh('p')
            runner.invoke(app, env, ['compile'], 'probe')
            installed = runner.invoke(app, env, ['install'], 'probe')
        finally:
            writable_rmtree(runner.base)
    finally:
        origin.close()
    if harness.trap:
        harness.trap_expected += len(harness.trap.requests) - trapped
    return {'honoured': bool(origin.requests), 'requests': len(origin.requests), 'install_ok': installed['ok'],
            'error': (installed.get('error') or {}).get('code')}


# ---- summary ----

def summarize(arm_result):
    """One row per measured step: the median wall time of the valid samples, how many samples
    failed, and what the counting pass saw. A failed or invalid sample feeds no aggregate."""
    if arm_result.get('status') != 'ran' or not arm_result.get('iterations'):
        return None
    rows = []
    counted = (arm_result.get('counted') or {}).get('steps')
    for index, first in enumerate(arm_result['iterations'][0]['steps']):
        samples = [it['steps'][index] for it in arm_result['iterations'] if index < len(it['steps'])]
        valid = [s for s in samples if s['valid']]
        row = {'step': first['step'], 'temp': first['temp'], 'samples': len(samples), 'failures': len(samples) - len(valid),
               'ok': len(valid) == len(samples),
               'wall_ms': round(statistics.median(s['wall_ms'] for s in valid), 1) if valid else None}
        if not row['ok']:
            row['invalid'] = next(s['invalid'] for s in samples if not s['valid'])
        if 'downloads' in first:
            row['downloads'] = [s.get('downloads') for s in samples]
        if first.get('steps'):
            row['steps'] = first['steps']
        if first.get('install'):
            row['install'] = first['install']
        if counted and index < len(counted):
            c = counted[index]
            row['processes'] = c['processes']['count'] if c['valid'] else None
        rows.append(row)
    return rows


def suspects(results):
    """Two known costs, made visible rather than fixed."""
    out = {}
    large = results.get('artifact-large', {}).get('stack', {})
    rows = {(r['step'], r['temp']): r for r in summarize(large) or []}
    if rows:
        out['warm_verify'] = {
            'what': 'install and up verify every store entry on a warm run (hashing every file); exec, env and run only look it up',
            'artifact-large warm ms': {k: rows[(k, 'warm')]['wall_ms'] for k in ('install', 'up', 'exec', 'env', 'run')
                                       if (k, 'warm') in rows and rows[(k, 'warm')]['wall_ms'] is not None},
        }
    else:
        out['warm_verify'] = {'what': 'not measured: artifact-large did not run', 'detail': large.get('reason', 'artifact-large was not selected')}
    template = {}
    for name, arms_result in results.items():
        for row in summarize(arms_result.get('stack', {})) or []:
            if row['step'] == 'install' and row['temp'] == 'cold':
                reported = (row.get('install') or {}).get('postgres_template')
                template[name] = {'reported': reported is not None or 'postgres_template' in (row.get('steps') or []),
                                  'detail': reported}
    out['postgres_template'] = {
        'what': 'whether a cold `stack install` reports install.detail.postgres_template (the postgres template prepared at install)',
        'by scenario': template,
        'note': 'only bench-ledger (with --network) has a postgres preset',
    }
    return out


PROCS_NOTE = ('procs: programs started through PATH, by distinct PID, from a separate untimed pass run after all timing. '
              'The existing arm has no compile, env or task runner and no install-on-exec, so those rows are empty for it.')


def table(results):
    lines = []
    for name, arms_result in results.items():
        lines.append(f'\n{name}')
        summaries = {arm: {(r['step'], r['temp']): r for r in summarize(arms_result[arm]) or []} for arm in ARMS}
        for arm in ARMS:
            status = arms_result[arm]['status']
            if status != 'ran':
                lines.append(f'  {arm}: {status}: {arms_result[arm]["reason"]}')
        keys = []
        for arm in ARMS:
            keys += [k for k in summaries[arm] if k not in keys]
        if not keys:
            continue
        lines.append(f'  {"step":<18}{"":<6}' + ''.join(f'{arm + " ms":>16}{"procs":>7}{"dl":>4}' for arm in ARMS))

        def cell(row):
            if row is None:
                return f'{"-":>16}{"":>7}{"":>4}'
            ms = f'{row["wall_ms"]:.0f}' if row['wall_ms'] is not None else 'FAIL'
            if row['failures']:
                ms += f' ({row["failures"]}/{row["samples"]} bad)'
            procs = row.get('processes')
            downloads = max((d or 0) for d in row['downloads']) if row.get('downloads') else ''
            return f'{ms:>16}{"" if procs is None else procs:>7}{downloads:>4}'
        for key in keys:
            lines.append(f'  {key[0]:<18}{key[1]:<6}' + ''.join(cell(summaries[arm].get(key)) for arm in ARMS))
    lines.append('\n' + PROCS_NOTE)
    return '\n'.join(lines) + '\n'


def raise_on_signal(signum, frame):
    raise SystemExit(128 + signum)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.split('\n\n')[0])
    parser.add_argument('--stack', required=True, type=Path, help='the Stack binary (a debug build for the loopback artifact scenarios)')
    parser.add_argument('--out', required=True, type=Path, help='a new directory for results.json and table.txt')
    parser.add_argument('--scenario', action='append', help='run only these scenarios (repeatable)')
    parser.add_argument('--arm', action='append', choices=ARMS, help='run only these arms (repeatable)')
    parser.add_argument('--repeat', type=int, default=1, help='timed iterations per arm and scenario; arm order alternates (median reported)')
    parser.add_argument('--count-processes', action='store_true', help='one extra untimed pass, after all timing, counting programs started through PATH')
    parser.add_argument('--network', action='store_true', help='also run scenarios that download real releases (not run by default)')
    parser.add_argument('--large-files', type=int, default=LARGE_FILES)
    parser.add_argument('--large-mb', type=int, default=LARGE_MB)
    args = parser.parse_args(argv)
    binary = args.stack.resolve()
    out = args.out.resolve()
    if out.exists() and any(out.iterdir()):
        parser.error(f'{out} is not empty')
    out.mkdir(parents=True, exist_ok=True)
    chosen = [s for s in scenarios(args.large_files, args.large_mb) if not args.scenario or s.name in args.scenario]
    if args.scenario and len(chosen) != len(set(args.scenario)):
        parser.error(f'unknown scenario in {args.scenario}')
    selected = [arm for arm in ARMS if not args.arm or arm in args.arm]
    harness = Harness(binary, out / 'work', args.network)
    previous = {sig: signal.signal(sig, raise_on_signal) for sig in (signal.SIGTERM, signal.SIGHUP)}
    origins, results, order, probe = {}, {}, {}, None
    try:
        version = subprocess.run([str(binary), '--version'], capture_output=True, text=True, timeout=60).stdout.strip()
        tool_env = arms.isolated_env(out / 'work' / 'tool-version') | (harness.trap.env() if harness.trap else {})
        tool = existing_arm.tool_info(tool_env)
        if 'stack' in selected and any(s.artifacts and s.skip_reason('stack', args.network) is None for s in chosen):
            print('probing the loopback redirect ...', file=sys.stderr, flush=True)
            probe = probe_redirect(harness)
        for scenario in chosen:
            results[scenario.name] = {}
            runnable = []
            for arm in ARMS:
                reason = scenario.skip_reason(arm, args.network)
                if arm not in selected:
                    reason = 'not selected (--arm)'
                elif reason is None and arm == 'existing' and not tool['path']:
                    reason = f"the existing arm's program ({tool['name']}) is not on PATH"
                elif reason is None and scenario.artifacts and probe and not probe['honoured']:
                    reason = ('the binary did not fetch from the loopback origin in the redirect probe; only debug builds read '
                              'STACK_TEST_ARTIFACT_ORIGIN, and without it the artifact URLs are not loopback')
                results[scenario.name][arm] = {'status': 'skipped', 'reason': reason} if reason else {'status': 'ran', 'iterations': [], 'counted': None}
                if not reason:
                    runnable.append(arm)
            origin = origins[scenario.name] = Origin(scenario.artifacts) if scenario.artifacts and runnable else None
            order[scenario.name] = []
            for i in range(args.repeat):
                runnable = [arm for arm in runnable if results[scenario.name][arm]['status'] == 'ran']
                arms_now = runnable if i % 2 == 0 else runnable[::-1]
                order[scenario.name].append(arms_now)
                for arm in arms_now:
                    print(f'{scenario.name} / {arm} / iteration {i + 1} ...', file=sys.stderr, flush=True)
                    RUNNERS[arm](harness, scenario, origin, f'it{i}').phases(results[scenario.name][arm])
        if args.count_processes:
            shim_dir, log = out / 'work' / 'shims', out / 'work' / 'shims.log'
            make_shims(shim_dir, log, os.environ.get('PATH', ''))
            for scenario in chosen:
                for arm in ARMS:
                    if results[scenario.name][arm]['status'] == 'ran':
                        print(f'{scenario.name} / {arm} / counting ...', file=sys.stderr, flush=True)
                        runner = RUNNERS[arm](harness, scenario, origins[scenario.name], 'count', shims=(shim_dir, log))
                        runner.phases(results[scenario.name][arm])
    finally:
        harness.down_all()
        for origin in origins.values():
            if origin:
                origin.close()
        harness.close()
        writable_rmtree(out / 'work')
        for sig, handler in previous.items():
            signal.signal(sig, handler)
    trapped = harness.trap.requests[harness.trap_expected:] if harness.trap else []
    report = {
        'schema': SCHEMA,
        'stack': {'path': str(binary), 'sha256': hashlib.sha256(binary.read_bytes()).hexdigest(), 'version': version},
        'existing_tool': tool,
        'host': {'platform': host()[0], 'python': platform.python_version(), 'cpus': os.cpu_count()},
        'options': {'repeat': args.repeat, 'count_processes': args.count_processes, 'network': args.network,
                    'large_files': args.large_files, 'large_mb': args.large_mb},
        'note': 'wall-clock times from one host; illustrative unless the host was otherwise idle',
        'scenarios': {s.name: s.summary for s in chosen},
        'order': order,
        'redirect_probe': probe,
        'offline_trap': None if args.network else {'requests_outside_probe': trapped, 'probe_requests': harness.trap_expected},
        'summary': {name: {arm: summarize(r) or {'status': r.get('status'), 'reason': r.get('reason')} for arm, r in a.items()} for name, a in results.items()},
        'suspects': suspects(results),
        'results': results,
    }
    (out / 'results.json').write_text(json.dumps(report, indent=2) + '\n')
    text = table(results)
    (out / 'table.txt').write_text(text)
    print(text)
    failed = []
    for name, by_arm in results.items():
        for arm, result in by_arm.items():
            if result['status'] == 'invalid':
                failed.append(f'{name}/{arm}')
            if result['status'] != 'ran':
                continue
            passes = result['iterations'] + ([result['counted']] if result.get('counted') else [])
            if any(p['problems'] or not all(s['valid'] for s in p['steps']) for p in passes):
                failed.append(f'{name}/{arm}')
    if failed:
        print(f'invalid steps or failed setup in: {", ".join(failed)}', file=sys.stderr)
    if trapped:
        print(f'an offline run tried to leave loopback: {trapped}', file=sys.stderr)
    return 1 if failed or trapped else 0


if __name__ == '__main__':
    sys.exit(main())
