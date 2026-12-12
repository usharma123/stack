"""Offline checks of the scripted pilot's isolation and task (pilot.py). Nothing runs Stack."""
import importlib.util
from pathlib import Path
import json
import shlex
from types import SimpleNamespace
import tempfile
import unittest
from unittest.mock import Mock, patch

HARNESS = Path(__file__).resolve().parent

spec = importlib.util.spec_from_file_location('pilot_under_test', HARNESS / 'pilot.py')
pilot = importlib.util.module_from_spec(spec)
spec.loader.exec_module(pilot)


class IsolatedEnvTests(unittest.TestCase):
    def test_stack_and_xdg_live_under_the_work_directory(self):
        inherited = {'PATH': '/usr/bin', 'STACK_STATE_DIR': '/sentinel', 'STACK_CACHE_DIR': '/sentinel',
                     'STACK_DATA_DIR': '/sentinel', 'HOME': '/sentinel', 'XDG_DATA_HOME': '/sentinel',
                     'STACK_TEST_RELEASES': '/sentinel', 'PGDATA': '/sentinel', 'UV_PROJECT_ENVIRONMENT': '/sentinel'}
        env = pilot.isolated_env(Path('/tmp/isolated'), inherited)
        home = '/tmp/isolated/h'
        self.assertEqual({k: env[k] for k in env if k.startswith('STACK_')}, {
            'STACK_STATE_DIR': f'{home}/.local/state/stack', 'STACK_CACHE_DIR': f'{home}/.cache/stack',
            'STACK_DATA_DIR': f'{home}/.local/share/stack'})
        self.assertEqual((env['HOME'], env['XDG_DATA_HOME']), (home, f'{home}/.local/share'))
        self.assertEqual(env['PATH'], '/usr/bin')
        self.assertNotIn('/sentinel', env.values())


class WorkerTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.app = Path(temp.name)
        (self.app / '.stack').mkdir()
        self.services = {name: {'data_dir': str(self.app / name), 'pid': 8100 + i}
                         for i, name in enumerate(('postgres', 'redis'))}
        (self.app / '.stack/session.json').write_text(json.dumps({'services': self.services}))
        self.run = Mock(args=SimpleNamespace(exec_samples=1), stack='/bin/stack', work=self.app)
        self.run.sh.side_effect = lambda ctx, step, *_: (0, self.services.get(
            step.removeprefix('identity-'), {}).get('data_dir', ''), 5)
        self.run.stack_json.return_value = (0, {'ok': True, 'data': {'confirmed': True}}, 10)

    def exercise(self, *failures):
        apps = [self.app]
        for i in range(1, len(failures)):
            app = self.app / f'p{i}'
            (app / '.stack').mkdir(parents=True)
            (app / '.stack/session.json').write_text(json.dumps({'services': self.services}))
            apps.append(app)
        plan = {(0, i): fault for i, fault in enumerate(failures)}
        with patch.object(pilot, 'alive', return_value=False), patch.object(pilot.time, 'sleep'), \
             patch.object(pilot.subprocess, 'Popen', side_effect=lambda *_: Mock(pid=31000, poll=Mock(return_value=None))):
            return pilot.run_round(self.run, 'fresh', 0, apps, plan)

    def sample(self, failure=None):
        return self.exercise(failure)[0]

    def test_failed_probe_and_missing_exec_samples_fail_an_otherwise_successful_task(self):
        self.run.sh.side_effect = [(0, '', 1), (1, '', 2), (0, str(self.app / 'redis'), 3), (1, '', 4)]
        result = self.sample()
        self.assertTrue(result['task_ok'])
        self.assertEqual(result['probe_failures'], 1)
        self.assertEqual(result['wrong_instance'], 0)
        self.assertEqual(result['exec_failures'], 1)
        self.assertFalse(pilot.passed(result))

    def test_unconfirmed_down_is_a_failure_even_after_a_successful_task(self):
        self.run.stack_json.return_value = (0, {'ok': True, 'data': {'confirmed': False}}, 2)
        result = self.sample()
        self.assertTrue(result['task_ok'])
        self.assertFalse(pilot.passed(result))

    def test_a_successful_refusal_alone_is_not_recovery(self):
        self.run.stack_json.side_effect = [
            (0, {'ok': True}, 5),
            (1, {'error': {'code': 'service_unavailable'}}, 5),
            (1, {'ok': False}, 5),
            (0, {'ok': True, 'data': {'confirmed': True}}, 5)]
        with patch.object(pilot, 'kill_postgres', return_value=True):
            result = self.sample('service_kill')
        self.assertFalse(result['failure_handled'])
        self.assertFalse(pilot.passed(result))

    def test_fault_injection_requires_this_runs_server(self):
        with patch.object(pilot, 'process_identity', return_value={'command': 'postgres -D /elsewhere'}), \
             patch.object(pilot, 'signal_if_same') as send:
            self.assertFalse(pilot.kill_postgres(self.app, self.services['postgres']))
            self.assertFalse(pilot.kill_postgres(self.app, dict(pid=8324, data_dir='/elsewhere')))
            send.assert_not_called()

    def test_gc_confirms_the_runner_from_the_native_reclaimed_entries(self):
        self.run.stack_json.side_effect = [(0, {'ok': True}, 5), (0, {'ok': True, 'data': {
            'store': {'removed': [], 'kept': 5}, 'reclaimed': [{'project': str(self.app), 'stopped': True}]}}, 5)]
        self.assertTrue(pilot.passed(self.sample('runner_death')))

    def test_garbage_collecting_another_checkout_fails_the_trial(self):
        self.run.stack_json.side_effect = [(0, {'ok': True}, 5), (0, {'ok': True, 'data': {'reclaimed': [
            {'project': str(self.app), 'stopped': True}, {'project': str(self.app / 'other'), 'stopped': True}]}}, 5)]
        self.assertFalse(pilot.passed(self.sample('runner_death')))

    def test_one_gc_confirms_both_dead_runners_after_other_workers_recover(self):
        steps = []

        def stack_json(ctx, step, *_):
            steps.append(step)
            if step == 'after-service-kill':
                return 1, {'error': {'code': 'service_unavailable'}}, 3
            if step == 'gc-after-runner-death':
                reclaimed = [{'project': str(app), 'stopped': True} for app in (self.app / 'p1', self.app)]
                return 0, {'ok': True, 'data': {'reclaimed': reclaimed}}, 3
            return 0, {'ok': True, 'data': {'confirmed': True}}, 3

        self.run.stack_json.side_effect = stack_json
        with patch.object(pilot, 'kill_postgres', return_value=True):
            results = self.exercise('runner_death', 'runner_death', 'service_kill')
        self.assertEqual(steps.count('gc-after-runner-death'), 1)
        self.assertLess(steps.index('recover-up'), steps.index('gc-after-runner-death'))
        self.assertLess(steps.index('gc-after-runner-death'), steps.index('down'))
        self.assertTrue(all(map(pilot.passed, results)), results)

    def test_a_duplicate_gc_row_cannot_stand_in_for_a_missing_checkout(self):
        entry = {'project': str(self.app), 'stopped': True}
        self.run.stack_json.return_value = (0, {'ok': True, 'data': {'reclaimed': [entry, entry]}}, 3)
        self.assertFalse(any(map(pilot.passed, self.exercise('runner_death', 'runner_death'))))

    def test_a_clean_worker_passes(self):
        self.assertTrue(pilot.passed(self.sample()))


class CleanupTests(unittest.TestCase):
    def test_early_failure_attempts_every_shutdown_and_keeps_unconfirmed_state(self):
        with tempfile.TemporaryDirectory() as temp, patch.object(pilot, 'owned_processes', return_value=[]):
            run = Mock(work=Path(temp))
            for name in ('p0', 'p1'):
                (run.work / 'fresh' / name).mkdir(parents=True)
            run.stack_json.side_effect = [OSError('gone'), (0, {'ok': True, 'data': {'confirmed': True}}, 2)]
            self.assertEqual(len(pilot.cleanup(run)), 1)
            self.assertEqual(run.stack_json.call_count, 2)
            self.assertTrue(run.work.exists())

    def test_survivor_without_a_session_retains_the_workspace(self):
        with tempfile.TemporaryDirectory() as temp, patch.object(pilot, 'owned_processes', return_value=[{'pid': 44}]):
            self.assertIn('44', pilot.cleanup(Mock(work=Path(temp)))[0])
            self.assertTrue(Path(temp).exists())

    def test_faults_never_overwrite_each_other(self):
        args = SimpleNamespace(projects=2, rounds=2, failures='service_kill,runner_death,service_kill,runner_death')
        self.assertEqual(len(pilot.failure_plan(args)), 4)
        args.projects = 1
        with self.assertRaises(ValueError):
            pilot.failure_plan(args)


class TaskTests(unittest.TestCase):
    def test_the_nested_task_runs_the_binary_under_test(self):
        command = pilot.task_command('/tmp/a dir/stack')
        self.assertIn(f"{shlex.quote('/tmp/a dir/stack')} run seed", command)
        self.assertTrue(command.startswith('set -e; '))


if __name__ == '__main__':
    unittest.main()
