"""Offline checks that pilot.py runs, and reports honestly, with or without mise and Pitchfork.

Every fake tool lives in a temporary bin directory that is the whole PATH, so whatever the
developer's machine has installed (a /usr/bin/mise, say) cannot leak in.
"""
import importlib.util
import os
from pathlib import Path
import tempfile
import types
import unittest

HARNESS = Path(__file__).resolve().parent

spec = importlib.util.spec_from_file_location('pilot_under_test', HARNESS / 'pilot.py')
pilot = importlib.util.module_from_spec(spec)
spec.loader.exec_module(pilot)


def script(path, body):
    # Absolute interpreter and shell builtins only: nothing is looked up on PATH.
    path.write_text('#!/bin/sh\n' + body)
    path.chmod(0o755)
    return path


class IsolatedEnvTests(unittest.TestCase):
    def test_provider_and_stack_keys_are_unchanged(self):
        env = pilot.isolated_env(Path('/tmp/isolated'), {'PATH': '/usr/bin'})
        home = '/tmp/isolated/h'
        self.assertEqual({k: env[k] for k in env if k.startswith(('MISE_', 'PITCHFORK_', 'STACK_'))}, {
            'STACK_STATE_DIR': f'{home}/.local/state/stack', 'STACK_CACHE_DIR': f'{home}/.cache/stack',
            'PITCHFORK_STATE_DIR': '/tmp/isolated/pf', 'PITCHFORK_CONFIG_DIR': f'{home}/.config/pitchfork',
            'MISE_DATA_DIR': f'{home}/.local/share/mise', 'MISE_CACHE_DIR': f'{home}/.cache/mise',
            'MISE_STATE_DIR': f'{home}/.local/state/mise', 'MISE_CONFIG_DIR': f'{home}/.config/mise',
            'MISE_GLOBAL_CONFIG_FILE': f'{home}/.config/mise/config.toml',
            'MISE_SYSTEM_CONFIG_FILE': f'{home}/.config/mise/system.toml',
            'MISE_CEILING_PATHS': '/tmp/isolated', 'MISE_YES': '1'})


class AbsentMiseTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.work = Path(self.temp.name).resolve()
        self.bin = self.work / 'bin'
        self.bin.mkdir()
        self.env = {'PATH': str(self.bin)}
        self.app = self.work / 'fresh/p0'
        self.app.mkdir(parents=True)
        self.events = []

    def run_ns(self):
        return types.SimpleNamespace(work=self.work, env=self.env,
                                     event=lambda **fields: self.events.append(fields))

    def pitchfork(self, body):
        (self.work / 'h').mkdir()
        pitchfork = script(self.work / 'h/pitchfork', body)
        script(self.bin / 'mise', f'echo "{pitchfork}"\n')

    def test_version_is_null_without_mise(self):
        self.assertIsNone(pilot.tool_version('mise', self.env))

    def test_version_is_first_line_with_mise(self):
        script(self.bin / 'mise', 'echo "2026.10.3 macos-arm64"; echo second\n')
        self.assertEqual(pilot.tool_version('mise', self.env), '2026.10.3 macos-arm64')

    def test_version_is_null_when_mise_fails(self):
        script(self.bin / 'mise', 'echo "2026.10.3 macos-arm64"; exit 1\n')
        self.assertIsNone(pilot.tool_version('mise', self.env))

    def test_metadata_records_null_mise_version(self):
        stack = script(self.bin / 'stack', 'echo "stack 0.1.28"\n')
        run = types.SimpleNamespace(id='r', args=types.SimpleNamespace(), stack=str(stack),
                                    env=self.env, home=self.work / 'h')
        meta = pilot.metadata(run)
        self.assertIsNone(meta['mise_version'])
        self.assertEqual(meta['stack_version'], 'stack 0.1.28')

    def test_supervisor_stop_is_skipped_without_mise(self):
        self.assertEqual(pilot.stop_supervisor(self.run_ns(), [self.app]), 'skipped: mise not found')
        self.assertEqual(self.events, [])

    def test_absent_pitchfork_is_recorded(self):
        script(self.bin / 'mise', 'echo "mise ERROR pitchfork is not a mise bin" >&2; exit 1\n')
        self.assertEqual(pilot.stop_supervisor(self.run_ns(), [self.app]), 'lookup failed')
        self.assertEqual(self.events, [{'step': 'cleanup',
                                        'error': 'mise which pitchfork exited 1: mise ERROR pitchfork is not a mise bin'}])

    def test_any_failed_lookup_is_recorded_and_nothing_is_stopped(self):
        log = self.work / 'stopped'
        (self.work / 'h').mkdir()
        pitchfork = script(self.work / 'h/pitchfork', f'echo "$*" > "{log}"\n')
        script(self.bin / 'mise', f'echo "{pitchfork}"\n'
                                  'printf "mise ERROR config: Permission denied\\nsecond line\\n" >&2; exit 2\n')
        self.assertEqual(pilot.stop_supervisor(self.run_ns(), [self.app]), 'lookup failed')
        self.assertEqual(self.events, [{'step': 'cleanup',
                                        'error': 'mise which pitchfork exited 2: mise ERROR config: Permission denied'}])
        self.assertFalse(log.exists())

    def test_failed_lookup_without_stderr_is_recorded(self):
        script(self.bin / 'mise', 'exit 3\n')
        self.assertEqual(pilot.stop_supervisor(self.run_ns(), [self.app]), 'lookup failed')
        self.assertEqual(self.events, [{'step': 'cleanup', 'error': 'mise which pitchfork exited 3: '}])

    def test_lookup_without_a_path_is_recorded(self):
        script(self.bin / 'mise', 'exit 0\n')
        self.assertEqual(pilot.stop_supervisor(self.run_ns(), [self.app]), 'lookup failed')
        self.assertEqual(self.events, [{'step': 'cleanup', 'error': 'mise which pitchfork printed no path'}])

    def test_supervisor_inside_work_is_stopped(self):
        log = self.work / 'stopped'
        self.pitchfork(f'echo "$* $PITCHFORK_STATE_DIR" > "{log}"\n')
        self.assertEqual(pilot.stop_supervisor(self.run_ns(), [self.app]), 'stopped')
        self.assertEqual(log.read_text().strip(), f'supervisor stop {self.work / "pf"}')

    def test_failed_stop_is_recorded_not_reported_as_stopped(self):
        self.pitchfork('exit 4\n')
        self.assertEqual(pilot.stop_supervisor(self.run_ns(), [self.app]), 'stop failed')
        self.assertEqual(self.events, [{'step': 'cleanup', 'error': 'supervisor stop failed: exit 4'}])

    def test_mise_is_looked_up_from_the_project_directory(self):
        # A relative PATH entry names a different directory from the project than from where
        # the pilot was launched: mise must be found the way the child sees PATH from the project.
        launch = self.work / 'launch'
        (launch / 'bin').mkdir(parents=True)
        script(launch / 'bin/mise', 'exit 0\n')
        log = self.work / 'stopped'
        self.pitchfork(f'echo "$*" > "{log}"\n')
        self.env['PATH'] = f'bin{os.pathsep}{self.bin}'
        previous = os.getcwd()
        os.chdir(launch)
        self.addCleanup(os.chdir, previous)
        self.assertEqual(pilot.stop_supervisor(self.run_ns(), [self.app]), 'stopped')
        self.assertEqual(log.read_text().strip(), 'supervisor stop')
        self.assertEqual(self.events, [])

    def test_mise_that_cannot_run_is_recorded(self):
        (self.bin / 'mise').write_text('#!/bin/sh\n')
        (self.bin / 'mise').chmod(0o644)
        self.assertEqual(pilot.stop_supervisor(self.run_ns(), [self.app]), 'lookup failed')
        self.assertEqual(len(self.events), 1)
        self.assertEqual(self.events[0]['step'], 'cleanup')
        self.assertTrue(self.events[0]['error'].startswith('mise which pitchfork failed: '), self.events)

    def test_supervisor_outside_work_is_refused(self):
        with tempfile.TemporaryDirectory() as other:
            outside = script(Path(other) / 'pitchfork', 'exit 0\n')
            script(self.bin / 'mise', f'echo "{outside}"\n')
            self.assertEqual(pilot.stop_supervisor(self.run_ns(), [self.app]), 'refused')
        self.assertEqual(self.events, [{'step': 'cleanup', 'error': 'refused supervisor binary outside isolated work directory'}])

    def test_no_projects_runs_nothing(self):
        self.assertEqual(pilot.stop_supervisor(self.run_ns(), []), 'no projects')


if __name__ == '__main__':
    unittest.main()
