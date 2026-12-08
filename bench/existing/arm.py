# EXTERNAL-COMPETITOR-ARM: mise - baseline comparison only; not used by Stack
"""The `existing` arm: a project's own `mise.toml` plus `dev.py`, the matched control for Stack.

Everything the benchmark knows about this arm's mise setup lives here and in `dev.py`. The
Stack arm (`bench/arms.py`) imports only the names it needs to keep the two arms matched.
Nothing in this module is copied into an agent's workspace; `dev.py` is, without its marker line.
"""
import json
from pathlib import Path
import shutil
import sys
import uuid

HERE = Path(__file__).resolve().parent
MARKER = b'# EXTERNAL-COMPETITOR-ARM:'

# The mise backends Stack 0.1.22's postgres and redis presets lock these versions to
# (provider_lock in stack.lock). The existing arm installs the same artifacts directly.
NATIVE_BACKENDS = {'postgres': 'conda:postgresql', 'redis': 'conda:redis-server'}

# Files the grader always takes from the benchmark for this arm, never from a submission.
PROTECTED = {'mise.toml', 'mise.lock', 'dev.py', '.dev.json'}


def mise_toml(spec, pins):
    lines = ['[tools]'] + [f'{tool} = "{pins[tool]}"' for tool in spec['tools']]
    lines += [f'"{NATIVE_BACKENDS[service]}" = "{pins[service]}"' for service in spec['services']]
    return '\n'.join(lines) + '\n'


def dev_py(source=HERE / 'dev.py'):
    """`dev.py` as the agent sees it, as bytes: the benchmark's labelling marker line (up to
    and including its first newline) is not part of the project. Every other byte is kept."""
    data = Path(source).read_bytes()
    if not data.startswith(MARKER):
        return data
    end = data.find(b'\n')
    return b'' if end < 0 else data[end + 1:]


def readme_body(project, spec):
    body = ['Tools are pinned in `mise.toml`. `dev.py` runs the services natively; `python3 dev.py` lists its commands.', '',
            '- `python3 dev.py setup` installs the pinned tools and dependencies.']
    if spec['app']:
        body += ['- `python3 dev.py up` starts ' + ', '.join(spec['services'] + [spec['app']]) + '.']
        if project == 'ledger':
            body += ['  Before serving, it loads the existing data (`seed.py`) and runs `migrate.py`.']
        body += ['- After you change the app, run `python3 dev.py down` and `python3 dev.py up` again.',
                 '- `python3 dev.py status` shows endpoints and process IDs; logs are in `.dev/`.']
    body += ['- `python3 dev.py test` runs the existing smoke test.',
             '- `python3 dev.py exec <command>` runs any command with the pinned tools' + (' and the service URLs.' if spec['app'] else '.')]
    if spec['app']:
        body += ['- `python3 dev.py down` stops everything. The data is kept.']
    return body


def prepare(project, spec, pins, workspace):
    (workspace / 'mise.toml').write_text(mise_toml(spec, pins))
    target = workspace / 'dev.py'
    target.write_bytes(dev_py())
    shutil.copystat(HERE / 'dev.py', target)  # what the earlier copy2() preserved
    (workspace / '.dev.json').write_text(json.dumps({'project': project, 'identity': uuid.uuid4().hex}))


def commands(spec, verifier_argv=None):
    dev = [sys.executable, 'dev.py']
    steps = {'setup': [dev + ['setup']], 'up': [dev + ['up']] if spec['app'] else [],
             'smoke_exec': dev + ['exec', *spec['smoke']], 'smoke_task_loop': dev + ['test'],
             'down': dev + ['down']}
    if verifier_argv:
        steps['verify'] = dev + ['exec', *verifier_argv]
    return steps


def disk_paths(root, workspace):
    """Where this arm keeps service data and tool installs."""
    return workspace / '.dev', root / 'mise/data'
