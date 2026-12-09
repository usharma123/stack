"""Time Stack's own runtime (`STACK_RUNTIME=native`) against the default runtime on the same
scenarios, command by command, cold and warm.

    python3 bench/runtime_compare.py --stack target/debug/stack --out <dir>

The default arm is Stack as shipped: its runtime drives the external provider, which stays the
baseline. The native arm is the same binary with `STACK_RUNTIME=native`. Each arm runs every
scenario it supports in fresh, isolated roots (`arms.isolated_env`); a scenario an arm cannot run
is recorded as skipped with its reason, never dropped.

No network by default. Verified artifacts come from a loopback HTTP server, through the
debug-build variable `STACK_TEST_ARTIFACT_ORIGIN` (as in `tests/native_runtime.rs`), so the
native artifact scenarios need a debug build. Scenarios pinning catalog tools or presets need
`--network`, which downloads real releases into each fresh root.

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
import statistics
import subprocess
import sys
import tarfile
import threading
import time

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import arms  # noqa: E402

ARMS = ('default', 'native')
SCHEMA = 'stack-runtime-compare/1'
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
        """Why `arm` cannot run this scenario, or None. Native refusals mirror what native
        compile refuses or leaves out today."""
        if self.network and not network:
            return 'pins catalog releases or presets, which need the network; pass --network'
        if arm == 'native':
            refused = [p for p in self.presets if p in {'postgres', 'redis'}]
            if refused:
                return f"native compile refuses the {' and '.join(refused)} preset(s) until a later layer"
            if self.skills:
                return 'the native runtime neither lists nor links agent skills yet, so the results would not compare'
        if arm == 'default' and self.artifacts:
            return 'the default runtime does not read verified-artifact tool keys (url, github, asset, bin)'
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


# ---- loopback origin ----

class Origin:
    """Serves the artifacts on 127.0.0.1 and counts every request it answers."""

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


# ---- counting child processes ----

def make_shims(directory, log, path):
    """A shim for every executable name on `path` that logs its name to `log`, then runs the
    real one. With `directory` first on PATH, the log counts every program started through a
    PATH lookup; programs started by absolute path are not seen, so counts are a lower bound."""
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
            shim.write_text(f"#!/bin/sh\nprintf '%s\\n' '{name}' >> {shlex.quote(str(log))}\nexec {shlex.quote(str(candidate))} \"$@\"\n")
            shim.chmod(0o755)
    return len(seen)


# ---- running one arm ----

def writable_rmtree(path):
    """Store entries are sealed read-only; open directories up before removing."""
    if not path.exists():
        return
    for directory, dirs, _ in os.walk(path):
        for name in dirs:
            try:
                os.chmod(os.path.join(directory, name), 0o755)
            except OSError:
                pass
    shutil.rmtree(path, ignore_errors=True)


class Runner:
    def __init__(self, binary, arm, scenario, origin, work, shims=None, timeout=600):
        self.binary, self.arm, self.scenario, self.origin = binary, arm, scenario, origin
        self.work, self.shims, self.timeout = work, shims, timeout

    def fresh(self, label):
        """A fresh root and a fresh copy of the project: empty state, cache and store."""
        root = self.work / label
        writable_rmtree(root)
        app = root / 'app'
        if self.scenario.fixture:
            shutil.copytree(HERE / 'fixtures' / self.scenario.fixture, app)
        else:
            app.mkdir(parents=True)
        (app / 'stack.toml').write_text(self.scenario.stack_toml())
        lock = self.scenario.lock()
        if lock:
            (app / 'stack.lock').write_text(lock)
        env = arms.isolated_env(root)
        for sub in ('stack/state', 'stack/data', 'stack/cache'):
            (root / sub).mkdir(parents=True, exist_ok=True)
        env.pop('STACK_RUNTIME', None)
        if self.arm == 'native':
            env['STACK_RUNTIME'] = 'native'
        if self.origin:
            env['STACK_TEST_ARTIFACT_ORIGIN'] = self.origin.url
        if self.shims:
            env['PATH'] = f'{self.shims[0]}{os.pathsep}{env.get("PATH", "")}'
            env['STACK_TIMINGS'] = '1'
        return root, app, env

    def run(self, app, env, args):
        log = self.shims[1] if self.shims else None
        if log:
            log.write_text('')
        before = len(self.origin.requests) if self.origin else 0
        argv = [str(self.binary), '--json', '-C', str(app), *args]
        start = time.perf_counter()
        try:
            done = subprocess.run(argv, env=env, capture_output=True, text=True, timeout=self.timeout, stdin=subprocess.DEVNULL)
            code, stdout, stderr = done.returncode, done.stdout, done.stderr
        except subprocess.TimeoutExpired as e:
            code, stdout, stderr = None, e.stdout or '', f'timed out after {self.timeout}s'
        wall_ms = (time.perf_counter() - start) * 1000
        record = {'args': args, 'exit_code': code, 'wall_ms': round(wall_ms, 1)}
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
            record['install'] = {k: detail[k] for k in ('installed', 'cached') if k in detail}
        if self.origin:
            record['downloads'] = len(self.origin.requests) - before
        if log:
            names = [line for line in log.read_text().splitlines() if line]
            record['processes'] = {'count': len(names), 'names': dict(sorted({n: names.count(n) for n in set(names)}.items()))}
            record['phases'] = [line.removeprefix('stack: timing ') for line in stderr.splitlines() if line.startswith('stack: timing ')]
        return record

    def phases(self):
        """Every measured step, in order, each in the root its phase starts fresh.

        A: compile (cold: no lock when compile can write one offline; empty state), compile
           warm, compile --locked, install cold (empty store) and warm, env, exec and run warm.
        B: exec --install cold (empty store).   C: run cold (empty store).
        D: up cold (empty store), down, up warm, down.
        """
        steps = []
        root, app, env = self.fresh('a')
        step = lambda label, temp, args: steps.append({'step': label, 'temp': temp, **self.run(app, env, args)})  # noqa: E731
        step('compile', 'cold', ['compile'])
        step('compile', 'warm', ['compile'])
        step('compile --locked', 'warm', ['compile', '--locked'])
        step('install', 'cold', ['install'])
        step('install', 'warm', ['install'])
        step('env', 'warm', ['env'])
        step('exec', 'warm', ['exec', '--', 'true'])
        step('run', 'warm', ['run', 'hello'])
        self.cleanup(app, env)
        for phase, label, temp, args in (('b', 'exec', 'cold', ['exec', '--install', '--', 'true']), ('c', 'run', 'cold', ['run', 'hello'])):
            root, app, env = self.fresh(phase)
            self.run(app, env, ['compile'])
            step(label, temp, args)
            self.cleanup(app, env)
        root, app, env = self.fresh('d')
        self.run(app, env, ['compile'])
        if self.scenario.has_services:
            step('up', 'cold', ['up'])
            step('down', 'cold', ['down'])
            step('up', 'warm', ['up'])
            step('down', 'warm', ['down'])
        self.cleanup(app, env)
        return steps

    def cleanup(self, app, env):
        if (app / '.stack').exists():
            self.run(app, env, ['down'])


def run_arm(binary, arm, scenario, network, work, repeat, count_processes):
    reason = scenario.skip_reason(arm, network)
    if reason:
        return {'status': 'skipped', 'reason': reason}
    origin = Origin(scenario.artifacts) if scenario.artifacts else None
    try:
        iterations = [Runner(binary, arm, scenario, origin, work / f'{arm}-{i}').phases() for i in range(repeat)]
        counted = None
        if count_processes:
            shim_dir, log = work / 'shims', work / 'shims.log'
            if not shim_dir.exists():
                make_shims(shim_dir, log, os.environ.get('PATH', ''))
            counted = Runner(binary, arm, scenario, origin, work / f'{arm}-count', shims=(shim_dir, log)).phases()
    finally:
        if origin:
            origin.close()
        writable_rmtree(work)
    return {'status': 'ran', 'iterations': iterations, 'counted': counted}


# ---- summary ----

def summarize(arm_result):
    """One row per measured step: median wall time over the iterations, and what the counting
    pass saw."""
    if arm_result.get('status') != 'ran':
        return None
    rows = []
    for index, first in enumerate(arm_result['iterations'][0]):
        samples = [it[index] for it in arm_result['iterations'] if index < len(it)]
        row = {'step': first['step'], 'temp': first['temp'], 'ok': all(s['ok'] for s in samples),
               'wall_ms': round(statistics.median(s['wall_ms'] for s in samples), 1), 'samples': len(samples)}
        if not row['ok']:
            row['error'] = next(s['error']['code'] for s in samples if not s['ok'])
        if 'downloads' in first:
            row['downloads'] = first['downloads']
        if first.get('steps'):
            row['steps'] = first['steps']
        counted = arm_result.get('counted')
        if counted and index < len(counted):
            row['processes'] = counted[index]['processes']['count']
        rows.append(row)
    return rows


def suspects(results):
    """Two known costs, made visible rather than fixed."""
    out = {}
    large = results.get('artifact-large', {}).get('native', {})
    rows = {(r['step'], r['temp']): r for r in summarize(large) or []}
    if rows:
        out['warm_verify'] = {
            'what': 'native install and up verify every store entry on a warm run (hashing every file); exec, env and run only look it up',
            'artifact-large native warm ms': {k: rows[(k, 'warm')]['wall_ms'] for k in ('install', 'up', 'exec', 'env', 'run') if (k, 'warm') in rows},
        }
    else:
        out['warm_verify'] = {'what': 'not measured: artifact-large did not run natively', 'detail': large.get('reason', 'artifact-large was not selected')}
    template = {}
    for name, arms_result in results.items():
        for arm, result in arms_result.items():
            for row in summarize(result) or []:
                if row['step'] == 'install' and row['temp'] == 'cold' and row.get('steps'):
                    template[f'{name}/{arm}'] = 'postgres_template' in row['steps']
    out['postgres_template'] = {
        'what': 'whether a cold `stack install` reports a postgres_template step (the default runtime prewarms the template; native install does not)',
        'install reports postgres_template': template,
        'note': 'native compile refuses the postgres preset today, so no native run can show the step yet; bench-ledger (with --network) shows the default arm\'s',
    }
    return out


def table(results):
    lines = []
    for name, arms_result in results.items():
        lines.append(f'\n{name}')
        summaries = {arm: {(r['step'], r['temp']): r for r in summarize(arms_result[arm]) or []} for arm in ARMS}
        for arm in ARMS:
            if arms_result[arm].get('status') == 'skipped':
                lines.append(f'  {arm}: skipped: {arms_result[arm]["reason"]}')
        keys = []
        for arm in ARMS:
            keys += [k for k in summaries[arm] if k not in keys]
        if not keys:
            continue
        lines.append(f'  {"step":<18}{"":<6}' + ''.join(f'{arm + " ms":>14}{"procs":>7}{"dl":>4}' for arm in ARMS))

        def cell(row):
            if row is None:
                return f'{"-":>14}{"":>7}{"":>4}'
            ms = f'{row["wall_ms"]:.0f}' if row['ok'] else f'FAIL:{row.get("error")}'
            procs = row.get('processes')
            return f'{ms:>14}{"" if procs is None else procs:>7}{row.get("downloads", ""):>4}'
        for key in keys:
            lines.append(f'  {key[0]:<18}{key[1]:<6}' + ''.join(cell(summaries[arm].get(key)) for arm in ARMS))
    return '\n'.join(lines) + '\n'


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.split('\n\n')[0])
    parser.add_argument('--stack', required=True, type=Path, help='the Stack binary (a debug build for the loopback artifact scenarios)')
    parser.add_argument('--out', required=True, type=Path, help='a new directory for results.json and table.txt')
    parser.add_argument('--scenario', action='append', help='run only these scenarios (repeatable)')
    parser.add_argument('--arm', action='append', choices=ARMS, help='run only these arms (repeatable)')
    parser.add_argument('--repeat', type=int, default=1, help='timed iterations per arm and scenario (median reported)')
    parser.add_argument('--count-processes', action='store_true', help='one extra untimed pass counting programs started through PATH')
    parser.add_argument('--network', action='store_true', help='also run scenarios that download real releases (not run by default)')
    parser.add_argument('--large-files', type=int, default=LARGE_FILES)
    parser.add_argument('--large-mb', type=int, default=LARGE_MB)
    args = parser.parse_args(argv)
    binary = args.stack.resolve()
    if args.out.exists() and any(args.out.iterdir()):
        parser.error(f'{args.out} is not empty')
    args.out.mkdir(parents=True, exist_ok=True)
    chosen = [s for s in scenarios(args.large_files, args.large_mb) if not args.scenario or s.name in args.scenario]
    if args.scenario and len(chosen) != len(set(args.scenario)):
        parser.error(f'unknown scenario in {args.scenario}')
    version = subprocess.run([str(binary), '--version'], capture_output=True, text=True).stdout.strip()
    results = {}
    for scenario in chosen:
        results[scenario.name] = {}
        for arm in ARMS:
            if args.arm and arm not in args.arm:
                results[scenario.name][arm] = {'status': 'skipped', 'reason': 'not selected (--arm)'}
                continue
            print(f'{scenario.name} / {arm} ...', file=sys.stderr, flush=True)
            results[scenario.name][arm] = run_arm(binary, arm, scenario, args.network, args.out / 'work', args.repeat, args.count_processes)
    report = {
        'schema': SCHEMA,
        'stack': {'path': str(binary), 'sha256': hashlib.sha256(binary.read_bytes()).hexdigest(), 'version': version},
        'host': {'platform': host()[0], 'python': platform.python_version(), 'cpus': os.cpu_count()},
        'options': {'repeat': args.repeat, 'count_processes': args.count_processes, 'network': args.network,
                    'large_files': args.large_files, 'large_mb': args.large_mb},
        'note': 'wall-clock times from one host; illustrative unless the host was otherwise idle',
        'scenarios': {s.name: s.summary for s in chosen},
        'summary': {name: {arm: summarize(r) or {'status': r.get('status'), 'reason': r.get('reason')} for arm, r in a.items()} for name, a in results.items()},
        'suspects': suspects(results),
        'results': results,
    }
    (args.out / 'results.json').write_text(json.dumps(report, indent=2) + '\n')
    text = table(results)
    (args.out / 'table.txt').write_text(text)
    print(text)
    failed = [f'{name}/{arm}' for name, a in results.items() for arm, r in a.items()
              if r.get('status') == 'ran' and not all(row['ok'] for row in summarize(r))]
    if failed:
        print(f'failed steps in: {", ".join(failed)}', file=sys.stderr)
    return 1 if failed else 0


if __name__ == '__main__':
    sys.exit(main())
