"""Offline checks for the runtime comparison harness (`runtime_compare.py`).

A shell script stands in for Stack. One opt-in test runs the real binary named by
`STACK_BENCH_BIN` (a debug build) on the offline scenarios.
"""
import contextlib
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import tarfile
import tempfile
import tomllib
import unittest
import urllib.error
import urllib.request

HERE = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(HERE))
import runtime_compare as rc  # noqa: E402


def quiet_main(argv):
    with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
        return rc.main(argv)

# Answers every command with a successful envelope; `install` reports a step list.
FAKE_STACK = """#!/bin/sh
for a in "$@"; do last=$a; done
case " $* " in
  *" install "*) echo '{"ok":true,"duration_ms":2,"data":{"steps":[{"step":"compile"},{"step":"install","detail":{"installed":[],"cached":[]}}]}}' ;;
  *" --version "*) echo 'stack 0.0.0-fake' ;;
  *) echo '{"ok":true,"duration_ms":1,"data":{}}' ;;
esac
"""


class SkipRules(unittest.TestCase):
    def by_name(self):
        return {s.name: s for s in rc.scenarios(large_files=2, large_mb=1)}

    def test_native_skips_presets_and_skills_with_reasons(self):
        s = self.by_name()
        self.assertIn('postgres and redis preset', s['bench-ledger'].skip_reason('native', network=True))
        self.assertIn('skills', s['skills-dir'].skip_reason('native', network=False))
        self.assertIsNone(s['skills-dir'].skip_reason('default', network=False))
        self.assertIsNone(s['bench-ledger'].skip_reason('default', network=True))

    def test_default_skips_verified_artifacts(self):
        s = self.by_name()
        for name in ('artifact-small', 'artifact-large'):
            self.assertIn('verified-artifact', s[name].skip_reason('default', network=False))
            self.assertIsNone(s[name].skip_reason('native', network=False))

    def test_network_scenarios_are_skipped_without_the_flag(self):
        s = self.by_name()
        for name in ('bench-slug', 'bench-catalog', 'bench-ledger'):
            for arm in rc.ARMS:
                self.assertIn('--network', s[name].skip_reason(arm, network=False), (name, arm))
        self.assertIsNone(s['bench-catalog'].skip_reason('native', network=True))

    def test_services_only_runs_in_both_arms_offline(self):
        s = self.by_name()['services-only']
        self.assertEqual([s.skip_reason(arm, network=False) for arm in rc.ARMS], [None, None])


class Artifacts(unittest.TestCase):
    def test_lock_records_the_served_bytes(self):
        artifact = rc.Artifact('bigtool', files=7, size=7000)
        scenario = rc.Scenario('x', 'x', rc.task('bigtool hello'), artifacts=[artifact])
        lock = tomllib.loads(scenario.lock())
        self.assertEqual(lock['version'], 4)
        target = lock['tool'][0]['target'][0]
        self.assertEqual(target['platform'], rc.host()[0])
        entry = target['artifact'][0]
        import hashlib
        self.assertEqual(entry['sha256'], hashlib.sha256(artifact.data()).hexdigest())
        self.assertEqual(entry['size'], len(artifact.data()))
        self.assertTrue(entry['url'].endswith(artifact.path()))
        toml = tomllib.loads(scenario.stack_toml())
        self.assertEqual(toml['lock']['platforms'], [rc.host()[0]])
        self.assertEqual(toml['tools']['bigtool']['bin'], ['bin'])

    def test_archive_holds_the_tool_and_the_filler(self):
        data = rc.build_archive('bigtool', 7, 7000)
        with tarfile.open(fileobj=io.BytesIO(data)) as tar:
            files = [m for m in tar.getmembers() if m.isfile()]
            tool = tar.getmember('bin/bigtool')
            self.assertTrue(tool.mode & 0o111)
            self.assertEqual(len(files), 8)
            self.assertEqual(sum(m.size for m in files if m.name.startswith('lib/')), 7000)
            bodies = {tar.extractfile(m).read() for m in files if m.name.startswith('lib/')}
            self.assertEqual(len(bodies), 7, 'filler files are distinct')

    def test_origin_counts_requests_and_answers_404(self):
        artifact = rc.Artifact('demo')
        origin = rc.Origin([artifact])
        try:
            self.assertEqual(urllib.request.urlopen(origin.url + artifact.path()).read(), artifact.data())
            with self.assertRaises(urllib.error.HTTPError):
                urllib.request.urlopen(origin.url + '/missing')
            self.assertEqual(origin.requests, [artifact.path(), '/missing'])
        finally:
            origin.close()


class Shims(unittest.TestCase):
    def test_programs_found_on_path_are_logged_then_run(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            real = tmp / 'real'
            real.mkdir()
            (real / 'hello').write_text('#!/bin/sh\necho "hello $1"\n')
            (real / 'hello').chmod(0o755)
            (real / 'data.txt').write_text('not a program')
            log = tmp / 'log'
            count = rc.make_shims(tmp / 'shims', log, f'{real}{os.pathsep}{tmp / "absent"}')
            self.assertEqual(count, 1)
            env = {'PATH': f'{tmp / "shims"}{os.pathsep}/usr/bin{os.pathsep}/bin'}
            out = subprocess.run(['sh', '-c', 'hello world; hello again'], env=env, capture_output=True, text=True)
            self.assertEqual(out.stdout, 'hello world\nhello again\n')
            self.assertEqual(log.read_text().splitlines(), ['hello', 'hello'])


class EndToEndWithAFake(unittest.TestCase):
    def test_every_scenario_and_arm_is_recorded_ran_or_skipped(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            fake = tmp / 'stack'
            fake.write_text(FAKE_STACK)
            fake.chmod(0o755)
            out = tmp / 'out'
            code = quiet_main(['--stack', str(fake), '--out', str(out), '--large-files', '3', '--large-mb', '1', '--count-processes'])
            self.assertEqual(code, 0)
            report = json.loads((out / 'results.json').read_text())
            self.assertEqual(report['schema'], rc.SCHEMA)
            names = [s.name for s in rc.scenarios()]
            self.assertEqual(list(report['results']), names)
            for name in names:
                for arm in rc.ARMS:
                    result = report['results'][name][arm]
                    self.assertIn(result['status'], ('ran', 'skipped'), (name, arm))
                    if result['status'] == 'skipped':
                        self.assertTrue(result['reason'], (name, arm))
            ran = {(n, a) for n in names for a in rc.ARMS if report['results'][n][a]['status'] == 'ran'}
            self.assertEqual(ran, {('services-only', 'default'), ('services-only', 'native'), ('skills-dir', 'default'),
                                   ('artifact-small', 'native'), ('artifact-large', 'native')})
            rows = report['summary']['services-only']['native']
            self.assertEqual([(r['step'], r['temp']) for r in rows], [
                ('compile', 'cold'), ('compile', 'warm'), ('compile --locked', 'warm'), ('install', 'cold'),
                ('install', 'warm'), ('env', 'warm'), ('exec', 'warm'), ('run', 'warm'), ('exec', 'cold'),
                ('run', 'cold'), ('up', 'cold'), ('down', 'cold'), ('up', 'warm'), ('down', 'warm')])
            self.assertTrue(all('processes' in r for r in rows))
            self.assertIn('install', report['suspects']['warm_verify']['artifact-large native warm ms'])
            table = (out / 'table.txt').read_text()
            self.assertIn('bench-ledger\n  default: skipped:', table)
            self.assertFalse((out / 'work').exists(), 'every root is removed')

    def test_a_failing_command_fails_the_run(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            fake = tmp / 'stack'
            fake.write_text('#!/bin/sh\necho \'{"ok":false,"error":{"code":"boom"}}\'\nexit 1\n')
            fake.chmod(0o755)
            code = quiet_main(['--stack', str(fake), '--out', str(tmp / 'out'), '--scenario', 'services-only', '--arm', 'native'])
            self.assertEqual(code, 1)
            report = json.loads((tmp / 'out' / 'results.json').read_text())
            self.assertEqual(report['summary']['services-only']['native'][0]['error'], 'boom')
            self.assertEqual(report['results']['services-only']['default'], {'status': 'skipped', 'reason': 'not selected (--arm)'})


@unittest.skipUnless(os.environ.get('STACK_BENCH_BIN'), 'set STACK_BENCH_BIN to a debug Stack binary')
class RealBinary(unittest.TestCase):
    def test_offline_scenarios_pass_in_every_arm_that_runs_them(self):
        with tempfile.TemporaryDirectory() as tmp:
            code = quiet_main(['--stack', os.environ['STACK_BENCH_BIN'], '--out', str(Path(tmp) / 'out'),
                            '--scenario', 'services-only', '--scenario', 'artifact-small'])
            self.assertEqual(code, 0)


if __name__ == '__main__':
    unittest.main()
