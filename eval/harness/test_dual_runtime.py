"""Offline checks that pilot.py and release-contract.py run with or without mise and Pitchfork."""
import contextlib
import importlib.util
import io
import json
import os
from pathlib import Path
import shlex
import subprocess
import sys
import tempfile
import types
import unittest
from unittest.mock import patch

HARNESS = Path(__file__).resolve().parent

spec = importlib.util.spec_from_file_location('pilot_under_test', HARNESS / 'pilot.py')
pilot = importlib.util.module_from_spec(spec)
spec.loader.exec_module(pilot)


def script(path, body):
    path.write_text('#!/bin/sh\n' + body)
    path.chmod(0o755)
    return path


class IsolatedEnvTests(unittest.TestCase):
    def test_stack_data_dir_is_discarded_and_isolated(self):
        env = pilot.isolated_env(Path('/tmp/isolated'), {'STACK_DATA_DIR': '/sentinel', 'PATH': '/usr/bin'})
        self.assertEqual(env['STACK_DATA_DIR'], '/tmp/isolated/h/.local/share/stack')
        self.assertNotIn('/sentinel', env.values())

    def test_existing_provider_keys_are_unchanged(self):
        env = pilot.isolated_env(Path('/tmp/isolated'), {'PATH': '/usr/bin'})
        home = '/tmp/isolated/h'
        self.assertEqual({k: env[k] for k in env if k.startswith(('MISE_', 'PITCHFORK_', 'STACK_'))}, {
            'STACK_STATE_DIR': f'{home}/.local/state/stack', 'STACK_CACHE_DIR': f'{home}/.cache/stack',
            'STACK_DATA_DIR': f'{home}/.local/share/stack',
            'PITCHFORK_STATE_DIR': '/tmp/isolated/pf', 'PITCHFORK_CONFIG_DIR': f'{home}/.config/pitchfork',
            'MISE_DATA_DIR': f'{home}/.local/share/mise', 'MISE_CACHE_DIR': f'{home}/.cache/mise',
            'MISE_STATE_DIR': f'{home}/.local/state/mise', 'MISE_CONFIG_DIR': f'{home}/.config/mise',
            'MISE_GLOBAL_CONFIG_FILE': f'{home}/.config/mise/config.toml',
            'MISE_SYSTEM_CONFIG_FILE': f'{home}/.config/mise/system.toml',
            'MISE_CEILING_PATHS': '/tmp/isolated', 'MISE_YES': '1'})


class TaskCommandTests(unittest.TestCase):
    def test_seed_runs_through_the_given_stack_binary(self):
        stack = '/opt/my stack/bin/stack'
        command = pilot.task_command(stack)
        self.assertEqual(command, f"set -e; uv sync -q; uv run pytest -q; {shlex.quote(stack)} run seed; acme")
        self.assertNotIn('mise', command)

    def test_the_command_runs_steps_in_order_and_stops_at_a_failed_seed(self):
        with tempfile.TemporaryDirectory() as tmp:
            bin_dir = Path(tmp) / 'bin'
            bin_dir.mkdir()
            log = Path(tmp) / 'log'
            for name in ['uv', 'acme']:
                script(bin_dir / name, f'echo "{name} $*" >> "{log}"\n')
            stack = script(Path(tmp) / 'fake stack', f'echo "stack $*" >> "{log}"\nexit "${{SEED_EXIT:-0}}"\n')
            env = {'PATH': f'{bin_dir}{os.pathsep}/usr/bin:/bin'}
            subprocess.run(['bash', '-c', pilot.task_command(str(stack))], env=env, check=True)
            self.assertEqual([line.strip() for line in log.read_text().splitlines()],
                             ['uv sync -q', 'uv run pytest -q', 'stack run seed', 'acme'])
            log.unlink()
            failed = subprocess.run(['bash', '-c', pilot.task_command(str(stack))], env=dict(env, SEED_EXIT='3'))
            self.assertEqual(failed.returncode, 3)
            self.assertEqual(log.read_text().splitlines()[-1], 'stack run seed')


class AbsentMiseTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.work = Path(self.temp.name).resolve()
        self.bin = self.work / 'bin'
        self.bin.mkdir()
        self.app = self.work / 'fresh/p0'
        self.app.mkdir(parents=True)
        self.events = []

    def run_with_path(self, path):
        return types.SimpleNamespace(work=self.work, env={'PATH': path},
                                     event=lambda **fields: self.events.append(fields))

    def test_version_is_null_without_mise(self):
        self.assertIsNone(pilot.tool_version('mise', {'PATH': str(self.bin)}))

    def test_version_is_first_line_with_mise(self):
        script(self.bin / 'mise', 'echo "2026.10.3 macos-arm64"; echo second\n')
        self.assertEqual(pilot.tool_version('mise', {'PATH': str(self.bin)}), '2026.10.3 macos-arm64')

    def test_metadata_records_null_mise_version(self):
        stack = script(self.bin / 'stack', 'echo "stack 0.1.28"\n')
        run = types.SimpleNamespace(id='r', args=types.SimpleNamespace(), stack=str(stack),
                                    env={'PATH': f'{self.bin}{os.pathsep}/usr/bin:/bin'}, home=self.work / 'h')
        meta = pilot.metadata(run)
        self.assertIsNone(meta['mise_version'])
        self.assertEqual(meta['stack_version'], 'stack 0.1.28')

    def test_supervisor_stop_is_skipped_without_mise(self):
        self.assertEqual(pilot.stop_supervisor(self.run_with_path(str(self.bin)), [self.app]),
                         'skipped: mise not found')
        self.assertEqual(self.events, [])

    def test_supervisor_stop_is_skipped_without_pitchfork(self):
        script(self.bin / 'mise', 'echo "mise ERROR pitchfork is not a mise bin" >&2; exit 1\n')
        self.assertEqual(pilot.stop_supervisor(self.run_with_path(str(self.bin)), [self.app]),
                         'skipped: pitchfork not found')
        self.assertEqual(self.events, [])

    def test_supervisor_inside_work_is_stopped(self):
        log = self.work / 'stopped'
        (self.work / 'h').mkdir()
        pitchfork = script(self.work / 'h/pitchfork', f'echo "$* $PITCHFORK_STATE_DIR" > "{log}"\n')
        script(self.bin / 'mise', f'echo "{pitchfork}"\n')
        self.assertEqual(pilot.stop_supervisor(self.run_with_path(str(self.bin)), [self.app]), 'stopped')
        self.assertEqual(log.read_text().strip(), f'supervisor stop {self.work / "pf"}')

    def test_supervisor_outside_work_is_refused(self):
        with tempfile.TemporaryDirectory() as other:
            outside = script(Path(other) / 'pitchfork', 'exit 0\n')
            script(self.bin / 'mise', f'echo "{outside}"\n')
            self.assertEqual(pilot.stop_supervisor(self.run_with_path(str(self.bin)), [self.app]), 'refused')
        self.assertEqual(self.events, [{'step': 'cleanup', 'error': 'refused supervisor binary outside isolated work directory'}])

    def test_no_projects_runs_nothing(self):
        self.assertEqual(pilot.stop_supervisor(self.run_with_path(str(self.bin)), []), 'no projects')


class ReleaseContractEnvTests(unittest.TestCase):
    def test_every_stack_directory_is_isolated(self):
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            artifacts = types.ModuleType('release_artifacts')
            artifacts.host_tools = lambda base: base / 'tools'
            artifacts.released_binary = lambda base: (base / 'stack', {})
            envs = []

            def run(command, **kwargs):
                envs.append(kwargs['env'])
                frame = sys._getframe(1)
                while frame.f_code.co_filename != str(path):
                    frame = frame.f_back
                name, code = frame.f_locals['name'], frame.f_locals['code']
                body = {'ok': False, 'error': {'code': code}}
                return subprocess.CompletedProcess(command, 2 if name == 'invalid-subcommand' else 1, json.dumps(body), '')

            inherited = {'STACK_DATA_DIR': '/sentinel', 'STACK_STATE_DIR': '/sentinel', 'STACK_CACHE_DIR': '/sentinel'}
            path = HARNESS / 'release-contract.py'
            with patch.dict(sys.modules, {'release_artifacts': artifacts}), \
                 patch.dict(os.environ, inherited), \
                 patch.object(sys, 'argv', ['release-contract.py', str(base)]), \
                 patch('subprocess.run', side_effect=run), \
                 contextlib.redirect_stdout(io.StringIO()):
                exec(compile(path.read_text(), str(path), 'exec'), {'__file__': str(path), '__name__': '__main__'})
            self.assertEqual(len(envs), 4)
            for env in envs:
                work = Path(env['HOME']).parent
                self.assertEqual({k: env[k] for k in ('STACK_CACHE_DIR', 'STACK_STATE_DIR', 'STACK_DATA_DIR')},
                                 {'STACK_CACHE_DIR': str(work / 'cache'), 'STACK_STATE_DIR': str(work / 'state'),
                                  'STACK_DATA_DIR': str(work / 'data')})


if __name__ == '__main__':
    unittest.main()
