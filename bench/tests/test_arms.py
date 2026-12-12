"""Offline checks of the Stack arm (lock sources, preparation, store paths, teardown) and that
the external comparison arm's setup lives only under `bench/existing/`.

No Stack binary, tool or service runs here; a shell script stands in for `stack compile`.
"""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import tomllib
import unittest
from unittest import mock

HERE = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(HERE))
import arms  # noqa: E402
from existing import arm as existing_arm  # noqa: E402
import regressions  # noqa: E402
import run as bench  # noqa: E402

# The shared harness: none of it may name the existing arm's program or its files.
SHARED = ['arms.py', 'run.py', 'regressions.py', 'runtime_compare.py', 'verify.py', 'selftest_agent.py']
# A labelling line of the shape `existing/dev.py` starts with.
MARKER = existing_arm.MARKER + b' baseline comparison only'


def fixture_env(root):
    """The harness environment with nothing of the developer's Git setup: a fresh HOME, no
    global or system config, no inherited GIT_* variables, and no background maintenance."""
    home = root / 'home'
    home.mkdir()
    env = {key: value for key, value in arms.isolated_env(root, None, {}).items() if not key.startswith('GIT_')}
    env.update(HOME=str(home), GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM='1', LC_ALL='C',
               GIT_CONFIG_COUNT='1', GIT_CONFIG_KEY_0='maintenance.auto', GIT_CONFIG_VALUE_0='false')
    return env

LOCK_V4 = '''version = 4
written_by = "stack 0.2.0"

[[tool]]
name = "python"
kind = "catalog"
requested = "3.13.16"
resolved = "3.13.16"

[[tool.target]]
platform = "macos-arm64"

[[tool.target.artifact]]
role = "main"
url = "https://github.com/astral-sh/python-build-standalone/releases/download/x/cpython-3.13.16-aarch64-apple-darwin.tar.gz"
sha256 = "aa11"

[[tool.target]]
platform = "linux-x64"

[[tool.target.artifact]]
role = "main"
url = "https://github.com/astral-sh/python-build-standalone/releases/download/x/cpython-3.13.16-x86_64-unknown-linux-gnu.tar.gz"
sha256 = "bb22"

[[service]]
name = "postgres"
tool = "postgres"
requested = "17.12"
resolved = "17.12"

[[service.target]]
platform = "linux-x64"

[[service.target.artifact]]
role = "main"
url = "https://github.com/usharma123/stack-binaries/releases/download/postgres-17.12/postgres-17.12-linux-x64.tar.gz"
sha256 = "cc33"
'''


class LockTest(unittest.TestCase):
    def workspace(self, text):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        workspace = Path(directory.name)
        if text is not None:
            (workspace / 'stack.lock').write_text(text)
        return workspace

    def test_v4_lock_has_sources(self):
        sources = arms.lock_sources(self.workspace(LOCK_V4))
        self.assertEqual(sorted(sources), ['services', 'tools'])
        self.assertEqual([(a['platform'], a['host'], a['sha256']) for a in sources['tools']['python']],
                         [('macos-arm64', 'github.com', 'aa11'), ('linux-x64', 'github.com', 'bb22')])
        self.assertEqual(sources['services']['postgres'],
                         [{'platform': 'linux-x64', 'host': 'github.com', 'sha256': 'cc33',
                           'path': '/usharma123/stack-binaries/releases/download/postgres-17.12/postgres-17.12-linux-x64.tar.gz'}])

    def test_missing_lock_is_empty(self):
        self.assertEqual(arms.lock_sources(self.workspace(None)), {})


class PrepareTest(unittest.TestCase):
    def test_prepare_writes_the_stack_project(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            binary = root / 'fake-stack'
            binary.write_text('#!/bin/sh\nexit 0\n')
            binary.chmod(0o755)
            workspace = arms.prepare('slug-unicode', 'stack', root, binary, fixture_env(root))
            self.assertTrue((workspace / 'stack.toml').is_file())
            self.assertFalse((workspace / '.config').exists())
            self.assertEqual((workspace / '.gitignore').read_text(), arms.GITIGNORE)
            self.assertEqual(json.loads((root / 'prepare-compile.json').read_text())[0]['exit_code'], 0)

    def test_stack_pins_the_releases_its_presets_run(self):
        manifest = tomllib.loads(arms.stack_toml('ledger'))
        self.assertEqual(manifest['services']['postgres'], {'preset': 'postgres', 'version': '17.12'})
        self.assertEqual(manifest['services']['redis'], {'preset': 'redis', 'version': '8'})
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            lock = (HERE.parent / 'examples/app/stack.lock').read_text()
            (root / 'stack.lock').write_text(lock)
            arms.check_service_pins(root, ['postgres', 'redis'])
            (root / 'stack.lock').write_text(lock.replace('resolved = "8.1.12"', 'resolved = "8.1.13"'))
            with self.assertRaisesRegex(ValueError, 'redis.*8.1.13'):
                arms.check_service_pins(root, ['redis'])

    def test_an_outer_checkout_cannot_redirect_fixture_git_commands(self):
        with tempfile.TemporaryDirectory() as tmp, mock.patch.dict(os.environ, GIT_DIR='/outer', GIT_INDEX_FILE='/outer-index'):
            env = arms.isolated_env(Path(tmp))
            self.assertNotIn('GIT_DIR', env)
            self.assertNotIn('GIT_INDEX_FILE', env)

    def test_down_before_up_runs(self):
        class Runtime:
            def __init__(self, root):
                self.root, self.calls = root, []

            def project(self, name, files):
                path = self.root / name
                path.mkdir()
                return path

            def stack(self, label, checkout, *args, **kwargs):
                self.calls.append(label)
                return {'exit_code': 0, 'json': {'data': {'confirmed': True}}}

        with tempfile.TemporaryDirectory() as directory:
            rt = Runtime(Path(directory))
            result = regressions.down_before_up(rt)
        self.assertTrue(result['passed'])
        self.assertIn('down', rt.calls)


class FnoxTest(unittest.TestCase):
    def test_only_a_published_store_entry_counts(self):
        layouts = {
            'empty tool directory': (['store/fnox'], [], False),
            'empty version directory': (['store/fnox/1.39.0'], [], False),
            'staging only': (['store/fnox/1.39.0/.stage-1234'], ['store/fnox/1.39.0/.stage-1234/.stack-receipt.json'], False),
            'lock only': (['store/fnox/1.39.0'], ['store/fnox/1.39.0/.lock-macos-arm64'], False),
            'entry without receipt': (['store/fnox/1.39.0/macos-arm64-0123456789abcdef'], [], False),
            'published entry': (['store/fnox/1.39.0/macos-arm64-0123456789abcdef'],
                                ['store/fnox/1.39.0/macos-arm64-0123456789abcdef/.stack-receipt.json'], True),
        }
        for name, (directories, files, installed) in layouts.items():
            with self.subTest(name), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                for relative in directories:
                    (root / relative).mkdir(parents=True)
                for relative in files:
                    (root / relative).parent.mkdir(parents=True, exist_ok=True)
                    (root / relative).write_text('{}')
                found = regressions.fnox_installs({'STACK_DATA_DIR': str(root)})
                self.assertEqual(found, [root / 'store/fnox/1.39.0/macos-arm64-0123456789abcdef'] if installed else [])


class DiskUsageTest(unittest.TestCase):
    def test_stack_paths(self):
        root = Path('/tmp/root')
        self.assertEqual(arms.stack_service_data(root), root / 'stack/state/data')
        self.assertEqual(arms.stack_tool_installs(root), root / 'stack/data/store')

    def test_disk_usage_measures_the_selected_paths(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            workspace = root / 'app'
            measured = []
            with mock.patch.object(arms, 'kilobytes', side_effect=lambda path: measured.append(path) or 0):
                arms.disk_usage(root, 'stack', workspace)
                arms.disk_usage(root, 'existing', workspace)
            self.assertEqual(measured, [root, root / 'stack/state/data', root / 'stack/data/store',
                                        root, *existing_arm.disk_paths(root, workspace)])

    def test_removed_checkout_reclaim_sizes_stack_service_data(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / 'stack/state').mkdir(parents=True)
            (root / 'stack/state/ports.json').write_text('{"reservations": []}')
            (root / 'stack/state/data/key/redis').mkdir(parents=True)
            (root / 'stack/state/data/key/redis/dump.rdb').write_bytes(b'x' * 8192)

            class Runtime:
                binary, env, out = Path('/bin/false'), {}, root

                def __init__(self):
                    self.root = root

                def project(self, name, files):
                    path = root / name
                    path.mkdir()
                    return path

                def stack(self, label, checkout, *args, **kwargs):
                    if label == 'compile':
                        (checkout / 'stack.lock').write_text('version = 4\n[[service]]\nname = "redis"\nresolved = "8.1.12"\n')
                    return {'exit_code': 0, 'json': {'data': {'confirmed': True}}}

            with mock.patch.object(regressions, 'invoke') as invoke:
                result = regressions.removed_checkout_reclaim(Runtime())
            invoke.assert_not_called()  # Stack's supervisor exits with `down`: nothing else to stop
            self.assertGreater(result['observed']['service_data_kb_kept'], 0)


class TeardownTest(unittest.TestCase):
    def test_stack_teardown_is_its_down(self):
        empty = {'pids': [], 'ports': [], 'owned_processes': []}
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / 'context.json').write_text('{"task":"slug-unicode"}')
            calls = []

            def command(argv, cwd, env, timeout, path):
                calls.append(path.name)
                (root / (path.name + '.stdout')).write_text('{"data":{"confirmed":true}}')
                return {'exit_code': 0, 'receipt': path.name}

            with mock.patch.object(bench, 'invoke', side_effect=command), \
                    mock.patch.object(arms, 'residue', return_value=empty), \
                    mock.patch.object(arms, 'disk_usage', return_value={}):
                result = bench.teardown('stack', root, root, {}, root / 'stack', root, 'cleanup')
        self.assertEqual(calls, ['cleanup-down'])
        self.assertEqual(result['steps'], {'down': 0})
        self.assertTrue(result['ok'] and result['down_ok'] and result['down_confirmed'])

    def test_anything_left_after_down_is_left_running(self):
        supervisor = {'pid': 9, 'command': '/x/stack __supervise /x/state', 'reason': 'open_file'}
        self.assertTrue(arms.left_services({'pids': [], 'ports': [], 'owned_processes': [supervisor]}))
        self.assertFalse(arms.left_services({'pids': [], 'ports': [], 'owned_processes': []}))


class ExistingArmIsolationTest(unittest.TestCase):
    def test_both_existing_arm_files_carry_the_marker_on_line_one(self):
        for name in ['arm.py', 'dev.py']:
            line = (HERE / 'existing' / name).read_bytes().splitlines()[0]
            self.assertTrue(line.startswith(existing_arm.MARKER) and line.isascii(), name)

    def test_the_shared_harness_names_none_of_the_existing_arm(self):
        for name in SHARED:
            source = (HERE / name).read_text(encoding='utf-8')
            for needle in [existing_arm.TOOL, existing_arm.CONFIG_NAME, 'conda:', "'.dev.json'", 'python3 dev.py', 'dev + [']:
                self.assertNotIn(needle, source.lower() if needle == existing_arm.TOOL else source, (name, needle))

    def test_isolated_env_drops_inherited_settings_of_the_existing_arm(self):
        inherited = {prefix + 'DATA_DIR': '/sentinel' for prefix in existing_arm.ENV_PREFIXES}
        with tempfile.TemporaryDirectory() as directory, mock.patch.dict(os.environ, inherited):
            root = Path(directory)
            env = arms.isolated_env(root)
            self.assertNotIn('/sentinel', env.values())
            own = existing_arm.isolated_env(root)
            self.assertTrue(own)
            self.assertEqual({key: env[key] for key in own}, own)
            self.assertTrue(all(value.startswith(str(root)) for value in own.values() if '/' in value))

    def test_agent_gets_dev_py_without_the_marker(self):
        data = existing_arm.dev_py()
        self.assertEqual(data.splitlines()[0], b'#!/usr/bin/env python3')
        self.assertNotIn(b'EXTERNAL-COMPETITOR', data)
        self.assertNotIn(b'stack', data.lower())
        self.assertEqual(data, (HERE / 'existing/dev.py').read_bytes().split(b'\n', 1)[1])

    def test_marker_strip_keeps_every_other_byte(self):
        body = b'#!/usr/bin/env python3\r\nprint("caf\xc3\xa9")\r\n\xff\r\n'
        cases = {'lf marker': (MARKER + b'\n' + body, body), 'crlf marker': (MARKER + b'\r\n' + body, body),
                 'no marker': (body, body), 'marker only': (MARKER, b'')}
        for name, (source, expected) in cases.items():
            with self.subTest(name), tempfile.TemporaryDirectory() as directory:
                path = Path(directory) / 'dev.py'
                path.write_bytes(source)
                self.assertEqual(existing_arm.dev_py(path), expected)

    def test_existing_prepare_writes_the_same_project(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            env = fixture_env(root)
            workspace = arms.prepare('ledger-note-cache', 'existing', root, None, env)
            self.assertEqual((workspace / 'dev.py').read_bytes(), existing_arm.dev_py())
            source, copied = (HERE / 'existing/dev.py').stat(), (workspace / 'dev.py').stat()
            self.assertEqual((copied.st_mode, copied.st_mtime_ns), (source.st_mode, source.st_mtime_ns))
            self.assertEqual((workspace / existing_arm.CONFIG_NAME).read_text(encoding='utf-8'),
                             '[tools]\npython = "3.13.16"\nuv = "0.12.23"\n"conda:postgresql" = "17.12"\n"conda:redis-server" = "7.4.7"\n')
            self.assertEqual(json.loads((workspace / '.dev.json').read_bytes())['project'], 'ledger')
            listed = subprocess.run(['git', 'ls-files', '-z'], cwd=workspace, env=env, capture_output=True, check=True).stdout
            tracked = listed.decode().split('\0')
            self.assertTrue({'dev.py', existing_arm.CONFIG_NAME, '.dev.json'} <= set(tracked))
            self.assertFalse((workspace / 'stack.toml').exists())

    def test_protected_still_covers_the_existing_arm(self):
        self.assertTrue(existing_arm.PROTECTED <= arms.PROTECTED)
        self.assertTrue({existing_arm.CONFIG_NAME, 'dev.py', '.dev.json'} <= arms.PROTECTED)


if __name__ == '__main__':
    unittest.main()
