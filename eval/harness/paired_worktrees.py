#!/usr/bin/env python3
"""Measure concurrent CLI and MCP batches over the same real Git worktrees, offline."""
import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager, ExitStack
import json
from pathlib import Path
import platform
import signal
import subprocess
from tempfile import TemporaryDirectory
from time import perf_counter_ns

from stack_host import distribution, host_lock, sha, isolated_env


MANIFEST = """[tools]
sh = "system"
[services.web]
run = "true"
[services.worker]
run = "true"
[services.api]
run = "true"
[tasks.probe]
run = "pwd"
services = []
"""
# Tool name, CLI argv and MCP arguments. No service has to start for any of them.
CASES = {
    'compile': (['compile', '--locked'], {'locked': True}),
    'inspect': (['inspect'], {}),
    'exec': (['exec', '--', '/bin/pwd'], {'command': ['/bin/pwd']}),
    'run': (['run', 'probe'], {'task': 'probe'}),
}


def cli(binary, root, env, args):
    result = subprocess.run([binary, '--json', *args], cwd=root, env=env, timeout=30,
                            stdout=subprocess.PIPE, stdin=subprocess.DEVNULL)
    if result.returncode:
        raise RuntimeError(f'{binary} {args} in {root}: {result.stdout[:500]!r}')
    return result.stdout


def seed(work, env, binary, total):
    repo = work / 'repo'

    def git(*args):
        subprocess.run(['git', *args], env=env, cwd=work, check=True, timeout=30)

    git('init', '-q', repo)
    (repo / 'stack.toml').write_text(MANIFEST)
    git('-C', repo, 'add', 'stack.toml')
    git('-C', repo, '-c', 'user.name=bench', '-c', 'user.email=bench@example.invalid', 'commit', '-qm', 'fixture')
    ports = {}
    for i in range(total):
        root = work / f'w{i}'
        git('-C', repo, 'worktree', 'add', '-q', '--detach', root)
        ports[root] = json.loads(cli(binary, root, env, ['compile']))['data']['ports']
    distinct = {p for row in ports.values() for p in row.values()}
    if len(distinct) != 3 * total or any(set(row) != {'web', 'worker', 'api'} for row in ports.values()):
        raise RuntimeError('missing or overlapping initial reservations')
    return ports


def frame(method, params, request_id=None):
    message = {'jsonrpc': '2.0', 'method': method, 'params': params}
    if request_id is not None:
        message['id'] = request_id
    return json.dumps(message).encode() + b'\n'


def exchange(process, body, count):
    signal.alarm(30)
    try:
        start = perf_counter_ns()
        process.stdin.write(body)
        process.stdin.flush()
        lines = [process.stdout.readline() for _ in range(count)]
        return perf_counter_ns() - start, lines
    finally:
        signal.alarm(0)


@contextmanager
def server(binary, work, env):
    with subprocess.Popen([binary, 'mcp'], cwd=work, env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE) as process:
        try:
            init = frame('initialize', {'protocolVersion': '2025-06-18', 'capabilities': {},
                                         'clientInfo': {'name': 'worktrees', 'version': '1'}}, 0)
            _, lines = exchange(process, init, 1)
            if json.loads(lines[0])['result']['protocolVersion'] != '2025-06-18':
                raise RuntimeError('unexpected MCP protocol version')
            exchange(process, frame('notifications/initialized', {}), 0)
            yield process
            process.stdin.close()
            if process.wait(timeout=10) != 0:
                raise RuntimeError(f'{binary} mcp exited {process.returncode}')
        finally:
            if process.poll() is None:
                process.kill()


def validate(lines, transport, tool, expected):
    if len(lines) != len(expected):
        raise RuntimeError('incomplete batch')
    replies = [json.loads(line) for line in lines]
    if transport == 'mcp':
        by_id = {r['id']: r['result'] for r in replies}
        if set(by_id) != set(range(len(expected))):
            raise RuntimeError('missing, repeated or unknown response ID')
        replies = []
        for i in range(len(expected)):
            result = by_id[i]
            if result['isError'] or json.loads(result['content'][0]['text']) != result['structuredContent']:
                raise RuntimeError('MCP error or inconsistent text and structured results')
            replies.append(result['structuredContent'])
    for (root, ports), reply in zip(expected.items(), replies):
        if not reply['ok'] or not reply['passed'] or reply['command'] != tool:
            raise RuntimeError(f'{tool} failed in {root}: {reply}')
        # Older CLI baselines omit project. MCP has always returned it.
        if (transport == 'mcp' or 'project' in reply) and reply.get('project') != str(root):
            raise RuntimeError(f'{transport} returned a different project for {root}')
        data = reply['data']
        if tool in ('exec', 'run'):
            if data['exit_code'] != 0 or data['stdout'].strip() != str(root):
                raise RuntimeError(f'{tool} ran in the wrong worktree for {root}')
        elif data['ports'] != ports:
            raise RuntimeError(f'{tool} changed the ports for {root}')


def measure(args, binaries, work):
    env = isolated_env(work, inherited={'PATH': '/usr/bin:/bin:/usr/sbin:/sbin', 'GIT_CONFIG_NOSYSTEM': '1', 'LC_ALL': 'C'})
    Path(env['HOME']).mkdir()
    ports = seed(work, env, binaries['baseline'], args.worktrees)
    active = dict(list(ports.items())[:args.jobs])
    rows = []
    with ExitStack() as stack:
        pool = stack.enter_context(ThreadPoolExecutor(max_workers=args.jobs))
        clients = {key: stack.enter_context(server(binary, work, env)) for key, binary in binaries.items()}
        for transport in ('mcp', 'cli'):
            for tool, (argv, params) in CASES.items():
                body = b''.join(frame('tools/call', {'name': 'stack_' + tool, 'arguments': dict(params, dir=str(root))}, i)
                                for i, root in enumerate(active))
                for pair in range(-args.warmup, args.pairs):
                    for key in reversed(binaries) if pair % 2 else binaries:
                        if transport == 'mcp':
                            elapsed, lines = exchange(clients[key], body, len(active))
                        else:
                            start = perf_counter_ns()
                            lines = list(pool.map(lambda root: cli(binaries[key], root, env, argv), active))
                            elapsed = perf_counter_ns() - start
                        validate(lines, transport, tool, active)
                        if pair >= 0:
                            rows.append(dict(case=f'{transport}.{tool}', arm=key, pair=pair, elapsed_ns=elapsed))
    reservations = json.loads((Path(env['STACK_STATE_DIR']) / 'ports.json').read_bytes())['reservations']
    before = {(str(root), name): port for root, services in ports.items() for name, port in services.items()}
    after = {(r['project'], r['service']): r['port'] for r in reservations}
    if len(reservations) != len(before) or after != before:
        raise RuntimeError('reservation registry changed')
    return rows


def interrupt(signum, frame):
    if signum == signal.SIGALRM:
        raise TimeoutError('MCP did not finish within 30 seconds')
    raise KeyboardInterrupt


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--baseline', type=Path, required=True)
    parser.add_argument('--candidate', type=Path, required=True)
    parser.add_argument('--worktrees', type=int, default=120)
    parser.add_argument('--jobs', type=int, default=8)
    parser.add_argument('--warmup', type=int, default=4)
    parser.add_argument('--pairs', type=int, default=50)
    parser.add_argument('--out', type=Path, required=True)
    args = parser.parse_args()
    if not 1 <= args.jobs <= args.worktrees or args.warmup < 0 or args.pairs < 1:
        parser.error('jobs must fit the worktrees, pairs must be positive and warmup cannot be negative')
    binaries = {key: getattr(args, key).resolve(strict=True) for key in ('baseline', 'candidate')}
    signal.signal(signal.SIGTERM, interrupt)
    signal.signal(signal.SIGALRM, interrupt)
    with host_lock(parser), TemporaryDirectory(prefix='stack-worktrees-') as temp:
        args.out.mkdir(parents=True, exist_ok=False)
        hashes = {key: sha(path) for key, path in binaries.items()}
        rows = measure(args, binaries, Path(temp).resolve())
        if hashes != {key: sha(path) for key, path in binaries.items()}:
            raise RuntimeError('a measured executable changed')
    summary = {case: {key: distribution(r['elapsed_ns'] / 1e6 for r in rows if r['arm'] == key and r['case'] == case)
                      for key in binaries} for case in sorted({r['case'] for r in rows})}
    sources = {name: sha(Path(__file__).with_name(name)) for name in (Path(__file__).name, 'stack_host.py')}
    result = dict(platform=platform.platform(), args=vars(args), hashes=hashes, sources=sources,
                  summary=summary, samples=rows)
    (args.out / 'results.json').write_text(json.dumps(result, default=str, indent=2) + '\n')
    print(json.dumps(summary, indent=2))


if __name__ == '__main__':
    main()
