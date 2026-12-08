"""Offline checks that the Stack arm works on a mise-backed Stack and on one that installs
tools itself, and that the existing arm's mise setup lives only under `bench/existing/`.

No Stack binary, tool or service runs here; a shell script stands in for `stack compile`.
"""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

HERE = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(HERE))
import arms  # noqa: E402
from existing import arm as existing_arm  # noqa: E402
import regressions  # noqa: E402
import run as bench  # noqa: E402

MARKER = b'# EXTERNAL-COMPETITOR-ARM: mise - baseline comparison only; not used by Stack'


def fixture_env(root):
    """The harness environment with nothing of the developer's Git setup: a fresh HOME, no
    global or system config, no inherited GIT_* variables, and no background maintenance."""
    home = root / 'home'
    home.mkdir()
    env = {key: value for key, value in arms.isolated_env(root, None, {}).items() if not key.startswith('GIT_')}
    env.update(HOME=str(home), GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM='1', LC_ALL='C',
               GIT_CONFIG_COUNT='1', GIT_CONFIG_KEY_0='maintenance.auto', GIT_CONFIG_VALUE_0='false')
    return env

LOCK_V3 = '''version = 3
written_by = "stack 0.1.28"

[[service]]
name = "postgres"
tool = "postgres"
requested = "17.11"
resolved = "17.11"

[provider_lock]
provider = "mise"
lockfile_version = 3

[[provider_lock.tools.postgres]]
version = "17.11"
backend = "conda:postgresql"

[[provider_lock.tools.redis]]
version = "7.4.7"
backend = "conda:redis-server"

[[provider_lock.tools.python]]
version = "3.13.16"
backend = "core:python"
'''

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
requested = "17.11"
resolved = "17.11"

[[service.target]]
platform = "linux-x64"

[[service.target.artifact]]
role = "main"
url = "https://github.com/usharma123/stack-binaries/releases/download/postgres-17.11/postgres-17.11-linux-x64.tar.gz"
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

    def test_v3_lock_keeps_its_backends_and_has_no_sources(self):
        workspace = self.workspace(LOCK_V3)
        self.assertEqual(arms.lock_backends(workspace), {'postgres': ['conda:postgresql'], 'redis': ['conda:redis-server']})
        self.assertEqual(arms.lock_sources(workspace), {})

    def test_v4_lock_has_sources_and_no_backends(self):
        workspace = self.workspace(LOCK_V4)
        self.assertEqual(arms.lock_backends(workspace), {})
        sources = arms.lock_sources(workspace)
        self.assertEqual(sorted(sources), ['services', 'tools'])
        self.assertEqual([(a['platform'], a['host'], a['sha256']) for a in sources['tools']['python']],
                         [('macos-arm64', 'github.com', 'aa11'), ('linux-x64', 'github.com', 'bb22')])
        self.assertEqual(sources['services']['postgres'],
                         [{'platform': 'linux-x64', 'host': 'github.com', 'sha256': 'cc33',
                           'path': '/usharma123/stack-binaries/releases/download/postgres-17.11/postgres-17.11-linux-x64.tar.gz'}])

    def test_missing_lock_is_empty(self):
        workspace = self.workspace(None)
        self.assertEqual(arms.lock_backends(workspace), {})
        self.assertEqual(arms.lock_sources(workspace), {})


class GeneratedConfigTest(unittest.TestCase):
    def fake_stack(self, directory, writes_config):
        binary = directory / 'fake-stack'
        body = 'mkdir -p "$3/.config/mise" && echo x > "$3/.config/mise/config.toml"\n' if writes_config else ''
        binary.write_text('#!/bin/sh\n' + body + 'exit 0\n')
        binary.chmod(0o755)
        return binary

    def test_prepare_accepts_a_compile_with_or_without_generated_config(self):
        for writes_config in [True, False]:
            with self.subTest(writes_config=writes_config), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                binary = self.fake_stack(root, writes_config)
                env = fixture_env(root)
                workspace = arms.prepare('slug-unicode', 'stack', root, binary, env)
                self.assertFalse((workspace / '.config').exists())
                self.assertTrue((workspace / 'stack.toml').is_file())

    def test_drop_generated_config(self):
        with tempfile.TemporaryDirectory() as directory:
            workspace = Path(directory)
            arms.drop_generated_config(workspace)  # nothing generated: a native Stack's fresh clone
            (workspace / '.config/mise').mkdir(parents=True)
            arms.drop_generated_config(workspace)
            self.assertFalse((workspace / '.config').exists())

    def test_down_before_up_runs_without_generated_config(self):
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
    def test_both_stores_are_checked(self):
        for native, legacy in [(False, False), (True, False), (False, True), (True, True)]:
            with self.subTest(native=native, legacy=legacy), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                env = {'STACK_DATA_DIR': str(root / 'stack/data'), 'MISE_DATA_DIR': str(root / 'mise/data')}
                entry = root / 'stack/data/store/fnox/1.39.0/macos-arm64-0123456789abcdef'
                if native:
                    entry.mkdir(parents=True)
                    (entry / '.stack-receipt.json').write_text('{}')
                if legacy:
                    (root / 'mise/data/installs/packslip-fnox').mkdir(parents=True)
                found = regressions.fnox_installs(env)
                self.assertEqual(entry in found, native)
                self.assertEqual(root / 'mise/data/installs/packslip-fnox' in found, legacy)
                self.assertEqual(bool(found), native or legacy)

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
                # No MISE_DATA_DIR: only Stack's own store is checked.
                found = regressions.fnox_installs({'STACK_DATA_DIR': str(root)})
                self.assertEqual(found, [root / 'store/fnox/1.39.0/macos-arm64-0123456789abcdef'] if installed else [])


class DiskUsageTest(unittest.TestCase):
    def test_stack_paths_prefer_the_current_locations(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            self.assertEqual(arms.stack_service_data(root), root / 'mise/state/daemons')
            self.assertEqual(arms.stack_tool_installs(root), root / 'mise/data')
            for path in ['mise/state/daemons', 'mise/data']:
                (root / path).mkdir(parents=True)
            self.assertEqual(arms.stack_service_data(root), root / 'mise/state/daemons')
            self.assertEqual(arms.stack_tool_installs(root), root / 'mise/data')
            for path in ['stack/state/data', 'stack/data/store']:
                (root / path).mkdir(parents=True)
            self.assertEqual(arms.stack_service_data(root), root / 'stack/state/data')
            self.assertEqual(arms.stack_tool_installs(root), root / 'stack/data/store')

    def test_disk_usage_measures_the_selected_paths(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            workspace = root / 'app'
            for path in ['stack/state/data', 'mise/state/daemons', 'stack/data/store', 'mise/data', 'app/.dev']:
                (root / path).mkdir(parents=True)
            measured = []
            with mock.patch.object(arms, 'kilobytes', side_effect=lambda path: measured.append(path) or 0):
                arms.disk_usage(root, 'stack', workspace)
                arms.disk_usage(root, 'existing', workspace)
            self.assertEqual(measured, [root, root / 'stack/state/data', root / 'stack/data/store',
                                        root, workspace / '.dev', root / 'mise/data'])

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
                    return {'exit_code': 0, 'json': {'data': {'confirmed': True}}}

            with mock.patch.object(regressions, 'invoke') as invoke:
                result = regressions.removed_checkout_reclaim(Runtime())
            invoke.assert_not_called()  # no Pitchfork state: nothing to stop
            self.assertGreater(result['observed']['service_data_kb_kept'], 0)


class PitchforkTest(unittest.TestCase):
    def test_state_detection(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            self.assertFalse(arms.pitchfork_state(root))
            (root / 'pf/state').mkdir(parents=True)
            self.assertFalse(arms.pitchfork_state(root))
            (root / 'pf/state/supervisor.toml').write_text('')
            self.assertTrue(arms.pitchfork_state(root))

    def teardown(self, pf_state, stop_exit):
        empty = {'pids': [], 'ports': [], 'owned_processes': []}
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / 'context.json').write_text('{"task":"slug-unicode"}')
            if pf_state:
                (root / 'pf/state').mkdir(parents=True)
                (root / 'pf/state/fixture').write_text('')
            calls = []

            def command(argv, cwd, env, timeout, path):
                calls.append(path.name)
                (root / (path.name + '.stdout')).write_text('{"data":{"confirmed":true}}')
                return {'exit_code': stop_exit if path.name.endswith('supervisor-stop') else 0, 'receipt': path.name}

            with mock.patch.object(bench, 'invoke', side_effect=command), \
                    mock.patch.object(arms, 'residue', return_value=empty), \
                    mock.patch.object(arms, 'disk_usage', return_value={}):
                return bench.teardown('stack', root, root, {}, root / 'stack', root, 'cleanup'), calls

    def test_no_pitchfork_state_skips_the_stop(self):
        result, calls = self.teardown(pf_state=False, stop_exit=0)
        self.assertEqual(calls, ['cleanup-down'])
        self.assertNotIn('supervisor_stop', result['steps'])
        self.assertTrue(result['ok'] and result['down_ok'])

    def test_a_failing_stop_does_not_fail_the_trial(self):
        result, calls = self.teardown(pf_state=True, stop_exit=127)
        self.assertEqual(calls, ['cleanup-down', 'cleanup-supervisor-stop'])
        self.assertEqual(result['steps']['supervisor_stop'], 127)
        self.assertTrue(result['ok'] and result['down_ok'])


class ExistingArmIsolationTest(unittest.TestCase):
    def test_both_existing_arm_files_carry_the_marker_on_line_one(self):
        for name in ['arm.py', 'dev.py']:
            self.assertEqual((HERE / 'existing' / name).read_bytes().splitlines()[0], MARKER)
            self.assertTrue(MARKER.isascii())

    def test_arms_has_no_existing_arm_helpers(self):
        source = (HERE / 'arms.py').read_text(encoding='utf-8')
        for needle in ['mise_toml', 'NATIVE_BACKENDS =', 'conda:', 'mise.toml', 'mise.lock', "'.dev.json'",
                       'python3 dev.py', "dev + ["]:
            self.assertNotIn(needle, source)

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
            self.assertEqual((workspace / 'mise.toml').read_text(encoding='utf-8'),
                             '[tools]\npython = "3.13.16"\nuv = "0.12.23"\n"conda:postgresql" = "17.11"\n"conda:redis-server" = "7.4.7"\n')
            self.assertEqual(json.loads((workspace / '.dev.json').read_bytes())['project'], 'ledger')
            listed = subprocess.run(['git', 'ls-files', '-z'], cwd=workspace, env=env, capture_output=True, check=True).stdout
            tracked = listed.decode().split('\0')
            self.assertTrue({'dev.py', 'mise.toml', '.dev.json'} <= set(tracked))
            self.assertFalse((workspace / 'stack.toml').exists())

    def test_protected_still_covers_the_existing_arm(self):
        self.assertTrue({'mise.toml', 'mise.lock', 'dev.py', '.dev.json'} <= arms.PROTECTED)


if __name__ == '__main__':
    unittest.main()
