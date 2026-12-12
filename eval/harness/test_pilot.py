"""Offline checks of the scripted pilot's isolation and task (pilot.py). Nothing runs Stack."""
import importlib.util
from pathlib import Path
import shlex
import unittest

HARNESS = Path(__file__).resolve().parent

spec = importlib.util.spec_from_file_location('pilot_under_test', HARNESS / 'pilot.py')
pilot = importlib.util.module_from_spec(spec)
spec.loader.exec_module(pilot)


class IsolatedEnvTests(unittest.TestCase):
    def test_stack_and_xdg_live_under_the_work_directory(self):
        inherited = {'PATH': '/usr/bin', 'STACK_STATE_DIR': '/sentinel', 'STACK_CACHE_DIR': '/sentinel',
                     'STACK_DATA_DIR': '/sentinel', 'HOME': '/sentinel', 'XDG_DATA_HOME': '/sentinel'}
        env = pilot.isolated_env(Path('/tmp/isolated'), inherited)
        home = '/tmp/isolated/h'
        self.assertEqual({k: env[k] for k in env if k.startswith('STACK_')}, {
            'STACK_STATE_DIR': f'{home}/.local/state/stack', 'STACK_CACHE_DIR': f'{home}/.cache/stack',
            'STACK_DATA_DIR': f'{home}/.local/share/stack'})
        self.assertEqual((env['HOME'], env['XDG_DATA_HOME']), (home, f'{home}/.local/share'))
        self.assertEqual(env['PATH'], '/usr/bin')
        self.assertNotIn('/sentinel', env.values())


class TaskTests(unittest.TestCase):
    def test_the_nested_task_runs_the_binary_under_test(self):
        command = pilot.task_command('/tmp/a dir/stack')
        self.assertIn(f"{shlex.quote('/tmp/a dir/stack')} run seed", command)
        self.assertTrue(command.startswith('set -e; '))


if __name__ == '__main__':
    unittest.main()
