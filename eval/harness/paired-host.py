#!/usr/bin/env python3
"""Paired direct-host Stack command-entry benchmark of two Stack binaries. See eval/BENCHMARK.md."""
import argparse
import fcntl
import hashlib
import json
import math
import os
from pathlib import Path
import platform
import random
import shutil
import signal
import subprocess
import tempfile
import time

from pilot import isolated_env

ROOT = Path(__file__).resolve().parents[2]


def sha(path):
    return hashlib.sha256(Path(path).read_bytes()).hexdigest()


# Executables each case needs, resolved through `stack exec` as the measured command sees them.
REQUIRED_EXECUTABLES = {
    'tool-only': ('uv',),
    'verified': ('uv', 'postgres', 'psql', 'redis-server', 'redis-cli'),
}


def executable_artifact(path, tool):
    """The resolved executable's path and SHA-256. Both variants install the same verified
    artifacts into their own stores, so equal content means equal hashes."""
    path = Path(path).resolve(strict=True)
    if not path.is_file() or not os.access(path, os.X_OK):
        raise RuntimeError(f'{tool}: not an executable file: {path}')
    return {'path': str(path), 'sha256': sha(path)}


def distribution(values):
    values = sorted(values)
    def percentile(q):
        return values[max(0, math.ceil(q * len(values)) - 1)] if values else None
    return {'n': len(values), 'p50_ms': percentile(.50), 'p95_ms': percentile(.95)}


def invoke(command, cwd, env, timeout):
    # Include host process creation, Stack verification and child exit, excluding setup/log I/O.
    started = time.perf_counter_ns()
    try:
        process = subprocess.Popen(command, cwd=cwd, env=env, stdin=subprocess.DEVNULL,
                                   stdout=subprocess.PIPE, stderr=subprocess.PIPE, start_new_session=True)
    except OSError as error:
        return {'elapsed_ns': time.perf_counter_ns() - started, 'exit_code': None,
                'timed_out': False, 'launch_error': str(error)}, b'', str(error).encode()
    timed_out = False
    drain_timed_out = False
    try:
        stdout, stderr = process.communicate(timeout=timeout)
    except BaseException as error:
        try:
            os.killpg(process.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        # Descendants can detach from the process group and retain our pipes.
        # Never wait for their EOF before entering benchmark cleanup.
        try:
            stdout, stderr = process.communicate(timeout=.1)
        except subprocess.TimeoutExpired as drain_error:
            drain_timed_out = True
            stdout, stderr = drain_error.output or b'', drain_error.stderr or b''
            process.stdout.close()
            process.stderr.close()
            try:
                process.wait(timeout=.1)
            except subprocess.TimeoutExpired:
                process.kill()
                # Still bounded if the OS cannot reap the killed process.
                try:
                    process.wait(timeout=.1)
                except subprocess.TimeoutExpired:
                    pass
        if not isinstance(error, subprocess.TimeoutExpired):
            raise
        timed_out = True
    return {'elapsed_ns': time.perf_counter_ns() - started, 'exit_code': process.returncode,
            'timed_out': timed_out, 'drain_timed_out': drain_timed_out}, stdout, stderr


class Benchmark:
    def __init__(self, args, out, work):
        self.args, self.out, self.work = args, out, work
        self.contexts, self.rows, self.cleanup_errors = {}, [], []
        self.sequence = 0
        self.executable_hashes = {}
        self.rng = random.Random(args.seed)

    def record(self, label, command, context, **fields):
        self.sequence += 1
        result, stdout, stderr = invoke(command, context['app'], context['env'], self.args.timeout)
        stem = f'{self.sequence:05}-{label}'
        (self.out / (stem + '.stdout')).write_bytes(stdout)
        (self.out / (stem + '.stderr')).write_bytes(stderr)
        row = dict(seq=self.sequence, label=label, command=command, cwd=str(context['app']),
                   log_stem=stem, **fields, **result)
        self.rows.append(row)
        with (self.out / 'events.jsonl').open('a') as file:
            file.write(json.dumps(row) + '\n')
        return row, stdout

    def checked(self, label, command, context):
        row, stdout = self.record(label, command, context, phase='setup')
        if row['exit_code'] != 0 or row['timed_out']:
            raise RuntimeError(f'{label} failed; see {row["log_stem"]}.stderr')
        return stdout

    def setup(self):
        for case in self.args.cases.split(','):
            for variant in ('baseline', 'candidate'):
                directory = self.work / case / variant
                app = directory / 'app'
                app.mkdir(parents=True)
                env = isolated_env(directory, inherited={k: v for k, v in os.environ.items()
                                    if not k.startswith(('STACK_', 'PG', 'REDIS_'))})
                Path(env['HOME']).mkdir(parents=True)
                manifest = '[tools]\nuv = "0.12.23"\n'
                if case == 'verified':
                    manifest += '\n[services.postgres]\npreset = "postgres"\nversion = "17"\n\n[services.redis]\npreset = "redis"\nversion = "8"\n'
                (app / 'stack.toml').write_text(manifest)
                context = {'app': app, 'env': env, 'binary': str(getattr(self.args, variant)),
                           'directory': directory, 'case': case, 'variant': variant}
                self.contexts[(case, variant)] = context  # register before anything can fail
                prefix = [context['binary'], '-C', str(app)]
                self.checked(f'{case}-{variant}-compile', prefix + ['compile'], context)
                # `exec -- true` need not install every tool. Both variants must have the
                # fixture's expected tools, even in the service-free case.
                self.checked(f'{case}-{variant}-install', prefix + ['install'], context)
                # Prime tool lookup before warmups and executable hash capture.
                self.checked(f'{case}-{variant}-prime', prefix + ['exec', '--', 'true'], context)
                if case == 'verified':
                    # Even a failed up may have started this context's supervisor: `down` in cleanup.
                    context['services_started'] = True
                    self.checked(f'{case}-{variant}-up', prefix + ['--json', 'up', '--owner-pid', str(os.getpid())], context)
                    # The record every release writes; `up` reports only part of it.
                    session = json.loads((app / '.stack/session.json').read_text())
                    expected = {name: os.path.realpath(service['data_dir'])
                                for name, service in session['services'].items()}
                    self.verify(context, expected)
                    context['expected'] = expected
                artifacts = {}
                for path in app.rglob('*'):
                    if path.is_file() and (path.name == 'stack.lock' or path.suffix == '.toml'):
                        relative = str(path.relative_to(app))
                        artifacts[relative] = sha(path)
                        destination = self.out / 'fixtures' / case / variant / relative
                        destination.parent.mkdir(parents=True, exist_ok=True)
                        shutil.copyfile(path, destination)
                require = ['--require-all'] if case == 'verified' else []
                for tool in REQUIRED_EXECUTABLES[case]:
                    stdout = self.checked(f'{case}-{variant}-which-{tool}',
                                          prefix + ['exec', *require, '--', 'sh', '-c', f'command -v {tool}'], context)
                    resolved = stdout.decode().strip()
                    if not resolved or len(resolved.splitlines()) != 1 or not Path(resolved).is_absolute():
                        raise RuntimeError(f'{case}-{variant}: missing or invalid required executable {tool}')
                    artifacts[tool] = executable_artifact(resolved, tool)
                (self.out / f'{case}-{variant}-artifacts.json').write_text(json.dumps(artifacts, indent=2) + '\n')
                hashes = {tool: artifacts[tool]['sha256'] for tool in REQUIRED_EXECUTABLES[case]}
                if case in self.executable_hashes and hashes != self.executable_hashes[case]:
                    raise RuntimeError(f'{case}: executable hashes differ between variants')
                self.executable_hashes[case] = hashes

    def verify(self, context, expected):
        script = 'set -eu; psql "$DATABASE_URL" -Atc "show data_directory"; redis-cli -u "$REDIS_URL" --no-auth-warning --raw config get dir'
        stdout = self.checked(f'verified-{context["variant"]}-identity',
                              [context['binary'], 'exec', '--require-all', '--', 'sh', '-c', script], context)
        lines = stdout.decode().strip().splitlines()
        if len(lines) != 3 or lines[1] != 'dir' or os.path.realpath(lines[0]) != expected['postgres'] or os.path.realpath(lines[2]) != expected['redis']:
            raise RuntimeError(f'wrong service identity: {lines!r}, expected {expected!r}')

    def sample(self):
        for case in self.args.cases.split(','):
            for phase, count in [('warmup', self.args.warmup), ('measurement', self.args.pairs)]:
                for pair in range(count):
                    order = ['baseline', 'candidate']
                    if (self.args.order == 'alternating' and pair % 2) or (self.args.order == 'random' and self.rng.randrange(2)):
                        order.reverse()
                    for position, variant in enumerate(order):
                        context = self.contexts[(case, variant)]
                        command = [context['binary'], 'exec']
                        if case == 'verified':
                            command += ['--require-all']
                        command += ['--', 'true']
                        self.record(f'{case}-{variant}-{phase}-{pair}', command, context,
                                    case=case, variant=variant, phase=phase, pair=pair, position=position)
            if case == 'verified':
                for variant in ('baseline', 'candidate'):
                    context = self.contexts[(case, variant)]
                    self.verify(context, context['expected'])

    def cleanup(self):
        # All state directories are unique to this invocation. Never use global down/gc/kill.
        # A confirmed `down` stops the context's services and its supervisor with them.
        for context in self.contexts.values():
            try:
                if context.get('services_started'):
                    row, stdout = self.record('cleanup-down', [context['binary'], '--json', 'down'], context, phase='cleanup')
                    if row['exit_code'] != 0 or row['timed_out'] or not json.loads(stdout).get('data', {}).get('confirmed'):
                        raise RuntimeError(f'down unconfirmed: {stdout!r}')
            except Exception as error:
                self.cleanup_errors.append(str(error))

    def summary(self):
        result = {}
        measured = [r for r in self.rows if r.get('phase') == 'measurement']
        for case in self.args.cases.split(','):
            rows = [r for r in measured if r['case'] == case]
            result[case] = {}
            for variant in ('baseline', 'candidate'):
                subset = [r for r in rows if r['variant'] == variant]
                good = [r for r in subset if r['exit_code'] == 0 and not r['timed_out']]
                result[case][variant] = {**distribution([r['elapsed_ns'] / 1e6 for r in good]),
                                         'attempts': len(subset), 'failures': len(subset) - len(good)}
            deltas = []
            for pair in range(self.args.pairs):
                matched = {r['variant']: r for r in rows if r['pair'] == pair}
                if len(matched) == 2 and all(r['exit_code'] == 0 and not r['timed_out'] for r in matched.values()):
                    deltas.append((matched['candidate']['elapsed_ns'] - matched['baseline']['elapsed_ns']) / 1e6)
            result[case]['paired_candidate_minus_baseline'] = distribution(deltas)
        return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--baseline', type=Path, required=True)
    parser.add_argument('--candidate', type=Path, required=True)
    parser.add_argument('--baseline-build-info', type=Path,
                        help="a release's build-info.json; the baseline must be its artifact for this host")
    parser.add_argument('--out', type=Path, required=True)
    parser.add_argument('--pairs', type=int, default=50)
    parser.add_argument('--warmup', type=int, default=5)
    parser.add_argument('--seed', type=int, default=20261005)
    parser.add_argument('--order', choices=['alternating', 'random'], default='alternating')
    parser.add_argument('--cases', default='tool-only,verified')
    parser.add_argument('--timeout', type=float, default=900)
    args = parser.parse_args()
    if args.pairs < 1 or args.warmup < 0 or args.timeout <= 0 or not set(args.cases.split(',')) <= {'tool-only', 'verified'} or len(set(args.cases.split(','))) != len(args.cases.split(',')):
        parser.error('invalid counts, timeout or cases')
    for field in ('baseline', 'candidate'):
        path = getattr(args, field).resolve(strict=True)
        if not os.access(path, os.X_OK):
            parser.error(f'{field} must be executable')
        setattr(args, field, path)
    info = None
    if args.baseline_build_info:
        info = json.loads(args.baseline_build_info.read_text())
        target = {'Darwin': 'darwin', 'Linux': 'linux'}[platform.system()] + '-' + {'arm64': 'arm64', 'aarch64': 'arm64', 'x86_64': 'x64'}[platform.machine()]
        if info.get('hashes', {}).get(target) != sha(args.baseline):
            parser.error(f"baseline is not the {info.get('version')} release's host artifact")
    def interrupt(signum, frame):
        raise KeyboardInterrupt(f'signal {signum}')
    signal.signal(signal.SIGTERM, interrupt)
    # One host benchmark at a time. Other tools must be kept idle by the caller.
    with open(Path(tempfile.gettempdir()) / 'stack-paired-host.lock', 'a') as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            parser.error('another paired-host benchmark holds the host lock')
        out = args.out.resolve()
        out.mkdir(parents=True, exist_ok=False)
        work = Path(tempfile.mkdtemp(prefix='sph.', dir='/tmp')).resolve()
        run = Benchmark(args, out, work)
        metadata = {'schema_version': 1, 'started_utc': time.strftime('%Y-%m-%dT%H:%M:%SZ', time.gmtime()),
                    'args': {k: str(v) if isinstance(v, Path) else v for k, v in vars(args).items()},
                    'platform': platform.platform(), 'python': platform.python_version(), 'cpus': os.cpu_count(),
                    'work': str(work), 'baseline_build_info': info,
                    'hashes': {key: sha(getattr(args, key)) for key in ('baseline', 'candidate')},
                    'harness_sha256': sha(__file__), 'isolation_helper_sha256': sha(ROOT / 'eval/harness/pilot.py'),
                    'timing': 'perf_counter_ns, host process launch through child exit; setup excluded',
                    'percentiles': 'nearest-rank; successes only, failures reported separately'}
        (out / 'metadata.json').write_text(json.dumps(metadata, indent=2) + '\n')
        error = None
        try:
            context = {'app': ROOT, 'env': dict(os.environ)}
            run.checked('source-commit', ['git', 'rev-parse', 'HEAD'], context)
            run.checked('source-status', ['git', 'status', '--porcelain'], context)
            for field in ('baseline', 'candidate'):
                run.checked(field + '-version', [str(getattr(args, field)), '--version'], context)
            run.setup()
            run.sample()
            if any(sha(getattr(args, key)) != metadata['hashes'][key] for key in ('baseline', 'candidate')):
                raise RuntimeError('benchmark executable changed during the run')
        except BaseException as exception:
            error = f'{type(exception).__name__}: {exception}'
        finally:
            signal.signal(signal.SIGTERM, signal.SIG_IGN)
            signal.signal(signal.SIGINT, signal.SIG_IGN)
            run.cleanup()
            samples = [r for r in run.rows if r.get('phase') in ('measurement', 'warmup')]
            valid = error is None and not run.cleanup_errors and all(r['exit_code'] == 0 and not r['timed_out'] for r in samples)
            summary = {'valid': valid, 'error': error, 'cleanup_errors': run.cleanup_errors,
                       'results': run.summary(), 'work_retained': bool(run.cleanup_errors),
                       'limits': ['One host; warmed caches; not a cold install or agent productivity study.',
                                  'Successful sample distributions are not usable as a win claim if valid is false.',
                                  'Paired deltas are descriptive; no significance or universal win claim.']}
            (out / 'summary.json').write_text(json.dumps(summary, indent=2) + '\n')
            if not run.cleanup_errors:
                shutil.rmtree(work)
        print(json.dumps(summary, indent=2))
        return 0 if valid else 1


if __name__ == '__main__':
    raise SystemExit(main())
