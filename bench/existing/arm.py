# EXTERNAL-COMPETITOR-ARM: mise
"""The `existing` arm: a project's own `mise.toml` plus `dev.py`, the matched control for Stack.

Everything the benchmark knows about this arm's mise setup lives here and in `dev.py`: its config
file, its environment isolation, its global state and where it keeps installs. The shared harness
(`bench/arms.py`, `bench/run.py`) and the tests reach this arm only through the neutral names below.
Nothing in this module is copied into an agent's workspace; `dev.py` is, without its marker line.
"""
import json
from pathlib import Path
import shutil
import subprocess
import sys
import uuid

HERE = Path(__file__).resolve().parent
MARKER = b'# EXTERNAL-COMPETITOR-ARM:'

TOOL = 'mise'
CONFIG_NAME = 'mise.toml'

SERVICE_BACKENDS = {'postgres': ('conda:postgresql', '17.12'), 'redis': ('conda:redis-server', '7.4.7')}

PROTECTED = {CONFIG_NAME, 'mise.lock', 'dev.py', '.dev.json'}

ENV_PREFIXES = ('MISE_', '__MISE')

GLOBAL_ROOTS = ['.config/mise']
GLOBAL_LISTINGS = ['.local/share/mise/installs', '.local/state/mise']


def tool_config(spec, pins):
    lines = ['[tools]'] + [f'{tool} = "{pins[tool]}"' for tool in spec['tools']]
    lines += [f'"{SERVICE_BACKENDS[service][0]}" = "{SERVICE_BACKENDS[service][1]}"' for service in spec['services']]
    return '\n'.join(lines) + '\n'


def isolated_env(root, cache=None):
    """mise's stores under the trial's `root`; with `cache`, downloads and installs shared
    between trials. Both arms run with it; Stack reads none of these variables."""
    env = {'MISE_DATA_DIR': str(root / 'mise/data'), 'MISE_CACHE_DIR': str(root / 'mise/cache'),
           'MISE_STATE_DIR': str(root / 'mise/state'), 'MISE_CONFIG_DIR': str(root / 'mise/config'),
           'MISE_GLOBAL_CONFIG_FILE': str(root / 'mise/config/config.toml'),
           'MISE_SYSTEM_CONFIG_FILE': str(root / 'mise/config/system.toml'), 'MISE_YES': '1'}
    if cache:
        env.update(MISE_DATA_DIR=str(cache / 'mise-data'), MISE_CACHE_DIR=str(cache / 'mise-cache'))
    return env


def tool_info(env):
    """Where this arm's program is on `env`'s PATH and the version it reports; path None when absent."""
    path = shutil.which(TOOL, path=env.get('PATH'))
    version = None
    if path:
        try:
            version = subprocess.run([path, '--version'], env=env, capture_output=True, text=True, timeout=60).stdout.strip() or None
        except (OSError, subprocess.SubprocessError):
            pass
    return {'name': TOOL, 'path': path, 'version': version}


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
    (workspace / CONFIG_NAME).write_text(tool_config(spec, pins))
    target = workspace / 'dev.py'
    target.write_bytes(dev_py())
    shutil.copystat(HERE / 'dev.py', target)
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
