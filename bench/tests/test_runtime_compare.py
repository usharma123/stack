"""Offline checks for the runtime comparison harness (`runtime_compare.py`).

A shell script stands in for Stack. One opt-in test runs the real binary named by
`STACK_BENCH_BIN` (a debug build) on the offline scenarios.
"""
import contextlib
import hashlib
import io
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import tarfile
import tempfile
import time
import tomllib
import unittest
from unittest import mock
import urllib.error
import urllib.request

HERE = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(HERE))
import runtime_compare as rc  # noqa: E402

OK = '{"ok":true,"duration_ms":1,"data":{}}'
INSTALLED = ('{"ok":true,"duration_ms":2,"data":{"steps":[{"step":"compile","status":"ok"},{"step":"install","status":"ok",'
             '"detail":{"installed":[],"cached":[],"postgres_template":{"db":{"status":"warmed"}}}}]}}')

# Stands in for Stack, steered by FAKE_* variables (the harness's isolated environment keeps
# them):
# - FAKE_LOG: one line per call: runtime, the Git top level of -C, HTTPS_PROXY, arguments.
# - install, up, run and exec --install fetch from STACK_TEST_ARTIFACT_ORIGIN once per store
#   (FAKE_ALWAYS_FETCH: every time; FAKE_NO_FETCH: never, as a release build).
# - FAKE_FAIL_ARGS: calls whose arguments contain it fail (only the FAKE_FAIL_NTH-th if set,
#   after FAKE_FAIL_SLEEP seconds); FAKE_FAIL_COUNTING: exec fails in the counting pass.
# - exec and run start `sh` through PATH from `/`.
# - FAKE_UP_BLOCK: up starts a service (its PID in that file) and never returns; down stops it.
FAKE_STACK = f"""#!/bin/sh
[ "$1" = "--version" ] && {{ echo 'stack 0.0.0-fake'; exit 0; }}
dir=$3; shift 3; cmd=$1
if [ -n "$FAKE_LOG" ]; then
  top=$(git -C "$dir" rev-parse --show-toplevel 2>/dev/null || echo none)
  printf '%s\\t%s\\t%s\\t%s\\t%s\\n' "${{STACK_RUNTIME:-default}}" "$dir" "$top" "${{HTTPS_PROXY:-}}" "$*" >> "$FAKE_LOG"
fi
fail() {{ sleep "${{FAKE_FAIL_SLEEP:-0}}"; echo '{{"ok":false,"error":{{"code":"boom"}}}}'; exit 1; }}
if [ -n "$FAKE_FAIL_ARGS" ]; then
  case " $* " in *" $FAKE_FAIL_ARGS "*)
    n=$(( $(cat "$FAKE_FAIL_COUNT" 2>/dev/null || echo 0) + 1 )); echo "$n" > "$FAKE_FAIL_COUNT"
    if [ -z "$FAKE_FAIL_NTH" ] || [ "$n" = "$FAKE_FAIL_NTH" ]; then fail; fi ;;
  esac
fi
[ -n "$FAKE_FAIL_COUNTING" ] && [ -n "$STACK_TIMINGS" ] && [ "$cmd" = exec ] && fail
fetch() {{
  if [ -n "$STACK_TEST_ARTIFACT_ORIGIN" ] && [ -z "$FAKE_NO_FETCH" ] && {{ [ -n "$FAKE_ALWAYS_FETCH" ] || [ ! -e "$STACK_DATA_DIR/fetched" ]; }}; then
    curl -s -o /dev/null "$STACK_TEST_ARTIFACT_ORIGIN/x"; touch "$STACK_DATA_DIR/fetched"
  fi
}}
case "$cmd" in
  install) fetch; echo '{INSTALLED}' ;;
  up) fetch; mkdir -p "$dir/.stack"
      if [ -n "$FAKE_UP_BLOCK" ]; then sleep 300 </dev/null >/dev/null 2>&1 & echo $! > "$FAKE_UP_BLOCK"; exec sleep 300; fi
      echo '{OK}' ;;
  down) if [ -n "$FAKE_UP_BLOCK" ] && [ -f "$FAKE_UP_BLOCK" ]; then kill "$(cat "$FAKE_UP_BLOCK")" 2>/dev/null; fi; echo '{OK}' ;;
  exec|run) case " $* " in *" --install "*) fetch ;; esac; [ "$cmd" = run ] && fetch; (cd / && sh -c :); echo '{OK}' ;;
  *) echo '{OK}' ;;
esac
"""


def quiet_main(argv):
    with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
        return rc.main(argv)


class FakeRun(unittest.TestCase):
    """A temporary directory with the fake Stack in it, and helpers to run the harness on it."""

    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp())
        self.addCleanup(rc.writable_rmtree, self.tmp)
        self.fake = self.tmp / 'stack'
        self.fake.write_text(FAKE_STACK)
        self.fake.chmod(0o755)
        self.log = self.tmp / 'fake.log'

    def main(self, *args, env=None, out='out'):
        extra = {'FAKE_LOG': str(self.log), **(env or {})}
        with mock.patch.dict(os.environ, extra):
            code = quiet_main(['--stack', str(self.fake), '--out', str(self.tmp / out), '--settle', '0', *args])
        results = self.tmp / out / 'results.json'
        return code, json.loads(results.read_text()) if results.exists() else None

    def calls(self):
        return [dict(zip(('runtime', 'dir', 'top', 'proxy', 'args'), line.split('\t'))) for line in self.log.read_text().splitlines()]

    @staticmethod
    def rows(report, scenario, arm):
        return {(r['step'], r['temp']): r for r in report['summary'][scenario][arm]}


class SkipRules(unittest.TestCase):
    def by_name(self):
        return {s.name: s for s in rc.scenarios(large_files=2, large_mb=1)}

    def test_native_skips_presets_with_a_reason_and_runs_skills(self):
        s = self.by_name()
        self.assertIn('postgres and redis preset', s['bench-ledger'].skip_reason('native', network=True))
        self.assertIsNone(s['skills-dir'].skip_reason('native', network=False))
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
            self.assertEqual(rc.read_process_log(log.read_text())['count'], 2)

    def test_two_shims_joined_by_exec_are_one_process(self):
        """Review finding 3: `outer` execs `inner`, both shimmed; the log has one PID twice."""
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            real = tmp / 'real'
            real.mkdir()
            (real / 'outer').write_text('#!/bin/sh\nexec inner "$@"\n')
            (real / 'inner').write_text('#!/bin/sh\necho inner-ran\n')
            for name in ('outer', 'inner'):
                (real / name).chmod(0o755)
            log = tmp / 'log'
            rc.make_shims(tmp / 'shims', log, str(real))
            env = {'PATH': f'{tmp / "shims"}{os.pathsep}/usr/bin{os.pathsep}/bin'}
            out = subprocess.run(['outer'], env=env, capture_output=True, text=True, cwd=tmp)
            self.assertEqual(out.stdout, 'inner-ran\n')
            self.assertEqual(len(log.read_text().splitlines()), 2)
            seen = rc.read_process_log(log.read_text())
            self.assertEqual((seen['count'], seen['names']), (1, {'outer': 1}))
            self.assertTrue(rc.read_process_log(f'7\t{rc.EXTERNAL_TOOL}\tlock\n')['external_lock'])
            self.assertFalse(rc.read_process_log(f'7\t{rc.EXTERNAL_TOOL}\tenv\n')['external_lock'])


class Cleanup(unittest.TestCase):
    def test_removal_never_follows_a_directory_symlink(self):
        """Review finding 5: a link inside the work root to a directory outside it."""
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            outside = tmp / 'outside'
            outside.mkdir()
            (outside / 'keep').write_text('x')
            outside.chmod(0o700)
            root = tmp / 'root'
            (root / 'sealed').mkdir(parents=True)
            (root / 'link').symlink_to(outside, target_is_directory=True)
            (root / 'sealed').chmod(0o500)
            rc.writable_rmtree(root)
            self.assertFalse(root.exists())
            self.assertEqual(outside.stat().st_mode & 0o777, 0o700)
            self.assertTrue((outside / 'keep').exists())


class EndToEndWithAFake(FakeRun):
    def test_every_scenario_and_arm_is_recorded_ran_or_skipped(self):
        code, report = self.main('--large-files', '3', '--large-mb', '1', '--count-processes')
        self.assertEqual(code, 0)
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
        self.assertEqual(ran, {('services-only', 'default'), ('services-only', 'native'), ('skills-dir', 'default'), ('skills-dir', 'native'),
                               ('artifact-small', 'native'), ('artifact-large', 'native')})
        rows = report['summary']['services-only']['native']
        self.assertEqual([(r['step'], r['temp']) for r in rows], [
            ('compile', 'cold'), ('compile', 'warm'), ('compile --locked', 'warm'), ('install', 'cold'),
            ('install', 'warm'), ('env', 'warm'), ('exec', 'warm'), ('run', 'warm'), ('exec', 'cold'),
            ('run', 'cold'), ('up', 'cold'), ('down', 'cold'), ('up', 'warm'), ('down', 'warm')])
        self.assertTrue(all('processes' in r for r in rows))
        self.assertIn('install', report['suspects']['warm_verify']['artifact-large native warm ms'])
        self.assertEqual(set(report['external_tool']), {'name', 'path', 'version'})
        self.assertEqual(report['external_tool']['name'], rc.EXTERNAL_TOOL)
        table = (self.tmp / 'out' / 'table.txt').read_text()
        self.assertIn('bench-ledger\n  default: skipped:', table)
        self.assertIn('by distinct PID', table)
        self.assertFalse((self.tmp / 'out' / 'work').exists(), 'every root is removed')

    def test_a_failing_command_fails_the_run(self):
        code, report = self.main('--scenario', 'services-only', '--arm', 'native', env={'FAKE_FAIL_ARGS': 'compile'})
        self.assertEqual(code, 1)
        first = report['summary']['services-only']['native'][0]
        self.assertEqual((first['failures'], first['wall_ms']), (1, None))
        self.assertIn('boom', first['invalid'][-1])
        self.assertEqual(report['results']['services-only']['default'], {'status': 'skipped', 'reason': 'not selected (--arm)'})

    def test_each_phase_is_its_own_git_repository_and_arm_order_alternates(self):
        """Review finding 1: a compile must never reach an outer checkout, and no arm always goes first."""
        code, report = self.main('--scenario', 'services-only', '--repeat', '2')
        self.assertEqual(code, 0)
        calls = self.calls()
        self.assertTrue(calls)
        for call in calls:
            self.assertEqual(os.path.realpath(call['top']), os.path.realpath(call['dir']), call)
        self.assertEqual(report['order']['services-only'], [['default', 'native'], ['native', 'default']])
        # Iteration 1 runs default then native, iteration 2 native then default: one native run
        # of two iterations sits between two default runs of one each.
        blocks = []
        for call in calls:
            if blocks and blocks[-1][0] == call['runtime']:
                blocks[-1][1] += 1
            else:
                blocks.append([call['runtime'], 1])
        self.assertEqual([b[0] for b in blocks], ['default', 'native', 'default'])
        self.assertEqual(blocks[1][1], 2 * blocks[0][1])
        self.assertEqual(blocks[0][1], blocks[2][1])

    def test_warm_steps_follow_a_settle_interval_and_a_priming_run(self):
        """Review finding 2: warm is established, not asserted."""
        self.assertGreater(rc.DEFAULT_SETTLE, 2)
        code, report = self.main('--scenario', 'services-only', '--arm', 'native', '--settle', '0.4')
        self.assertEqual(code, 0)
        iteration = report['results']['services-only']['native']['iterations'][0]
        calls = {c['seq']: c for c in iteration['invocations']}
        warm = [s for s in iteration['steps'] if s['temp'] == 'warm' and s['step'] != 'down']
        self.assertEqual(len(warm), 7)
        settled = 0
        for step in warm:
            back = 2 if step['args'][0] == 'up' else 1
            prime = calls[step['seq'] - back]
            self.assertEqual((prime['kind'], prime['args']), ('prime', step['args']), step['step'])
            before = calls[prime['seq'] - 1]
            if before['args'][0] in rc.DIRTYING:
                self.assertGreaterEqual(prime['start_unix'] - before['end_unix'], 0.39, step['step'])
                settled += 1
        self.assertGreaterEqual(settled, 4)

    def test_a_warm_sample_that_downloads_is_invalid(self):
        """Review finding 2: every timed sample records the loopback requests it caused."""
        code, report = self.main('--scenario', 'artifact-small', '--large-files', '1', env={'FAKE_ALWAYS_FETCH': '1'})
        self.assertEqual(code, 1)
        steps = report['results']['artifact-small']['native']['iterations'][0]['steps']
        self.assertTrue(all('downloads' in s for s in steps))
        rows = self.rows(report, 'artifact-small', 'native')
        self.assertEqual(rows[('install', 'warm')]['failures'], 1)
        self.assertIn('warm sample downloaded', rows[('install', 'warm')]['invalid'][0])
        self.assertEqual(rows[('install', 'cold')]['failures'], 0, 'a cold sample may download')

    def test_counting_runs_after_all_timing_and_a_relative_out_still_logs(self):
        """Review finding 3: a relative --out made the shims relative, so a child in `/` logged nothing."""
        with contextlib.chdir(self.tmp), mock.patch.dict(os.environ, {'FAKE_LOG': str(self.log)}):
            code = quiet_main(['--stack', str(self.fake), '--out', 'relative-out', '--settle', '0', '--scenario', 'services-only',
                               '--scenario', 'artifact-small', '--count-processes'])
        self.assertEqual(code, 0)
        report = json.loads((self.tmp / 'relative-out' / 'results.json').read_text())
        timed, counted = [], []
        for by_arm in report['results'].values():
            for result in by_arm.values():
                if result['status'] == 'ran':
                    timed += [c['seq'] for it in result['iterations'] for c in it['invocations']]
                    counted += [c['seq'] for c in result['counted']['invocations']]
        self.assertLess(max(timed), min(counted))
        for scenario in ('services-only', 'artifact-small'):
            self.assertGreaterEqual(self.rows(report, scenario, 'native')[('exec', 'warm')]['processes'], 1, scenario)

    def test_failed_samples_feed_no_aggregate(self):
        """Review finding 4: the second `env` call (iteration 1's timed sample) fails after 1 s."""
        code, report = self.main('--scenario', 'services-only', '--arm', 'native', '--repeat', '2',
                                 env={'FAKE_FAIL_ARGS': 'env', 'FAKE_FAIL_NTH': '2', 'FAKE_FAIL_SLEEP': '1',
                                      'FAKE_FAIL_COUNT': str(self.tmp / 'count')})
        self.assertEqual(code, 1)
        row = self.rows(report, 'services-only', 'native')[('env', 'warm')]
        self.assertEqual((row['samples'], row['failures']), (2, 1))
        self.assertLess(row['wall_ms'], 500)

    def test_a_failed_setup_command_fails_the_run(self):
        """Review finding 4: the sixth compile is phase B's untimed setup compile."""
        code, report = self.main('--scenario', 'services-only', '--arm', 'native',
                                 env={'FAKE_FAIL_ARGS': 'compile', 'FAKE_FAIL_NTH': '6', 'FAKE_FAIL_COUNT': str(self.tmp / 'count')})
        self.assertEqual(code, 1)
        row = self.rows(report, 'services-only', 'native')[('exec', 'cold')]
        self.assertEqual(row['failures'], 1)
        self.assertIn('setup `stack compile` failed', row['invalid'][0])

    def test_a_failed_counting_command_fails_the_run(self):
        code, report = self.main('--scenario', 'services-only', '--arm', 'native', '--count-processes', env={'FAKE_FAIL_COUNTING': '1'})
        self.assertEqual(code, 1)
        rows = self.rows(report, 'services-only', 'native')
        self.assertTrue(all(r['failures'] == 0 for r in rows.values()), 'the timed samples were fine')
        self.assertIsNone(rows[('exec', 'warm')]['processes'])

    def test_a_binary_that_ignores_the_redirect_skips_the_artifact_scenarios(self):
        """Review finding 6: a release build would try the fixture's own URL."""
        code, report = self.main('--scenario', 'services-only', '--scenario', 'artifact-small', env={'FAKE_NO_FETCH': '1'})
        self.assertEqual(code, 0)
        self.assertFalse(report['redirect_probe']['honoured'])
        native = report['results']['artifact-small']['native']
        self.assertEqual(native['status'], 'skipped')
        self.assertIn('redirect probe', native['reason'])
        self.assertEqual(report['results']['services-only']['native']['status'], 'ran')
        proxies = {c['proxy'] for c in self.calls()}
        self.assertEqual(len(proxies), 1)
        self.assertTrue(proxies.pop().startswith('http://127.0.0.1:'), 'offline runs route every proxy variable to loopback')

    def test_postgres_template_is_read_from_the_install_detail(self):
        """Review finding 7: Stack reports it at install.detail.postgres_template."""
        code, report = self.main('--scenario', 'services-only', '--arm', 'native')
        self.assertEqual(code, 0)
        seen = report['suspects']['postgres_template']['by scenario/arm']['services-only/native']
        self.assertEqual(seen, {'reported': True, 'detail': {'db': {'status': 'warmed'}}})


class Signals(FakeRun):
    """Review finding 5: an interrupt during `up` stops the service before removing its root."""

    def interrupt_during_up(self, sig):
        pidfile = self.tmp / 'service.pid'
        env = {**os.environ, 'FAKE_UP_BLOCK': str(pidfile)}
        harness = subprocess.Popen([sys.executable, str(HERE / 'runtime_compare.py'), '--stack', str(self.fake), '--out', str(self.tmp / 'out'),
                                    '--settle', '0', '--scenario', 'services-only', '--arm', 'native'],
                                   env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        pid = None
        try:
            deadline = time.monotonic() + 60
            while not (pidfile.exists() and pidfile.read_text().strip()):
                self.assertIsNone(harness.poll(), 'the harness ended before up')
                self.assertLess(time.monotonic(), deadline, 'up never started')
                time.sleep(0.05)
            pid = int(pidfile.read_text())
            harness.send_signal(sig)
            harness.wait(timeout=60)
            time.sleep(0.2)
            # A stopped service nothing has reaped yet is still in the process table, as `Z`.
            state = subprocess.run(['ps', '-p', str(pid), '-o', 'stat='], capture_output=True, text=True).stdout.strip()
            self.assertTrue(not state or state.startswith('Z'), f'the service still runs (state {state})')
            self.assertFalse((self.tmp / 'out' / 'work').exists(), 'the roots are removed')
        finally:
            if harness.poll() is None:
                harness.kill()
            if pid:
                with contextlib.suppress(ProcessLookupError):
                    os.kill(pid, signal.SIGKILL)

    def test_sigterm(self):
        self.interrupt_during_up(signal.SIGTERM)

    def test_sigint(self):
        self.interrupt_during_up(signal.SIGINT)


@unittest.skipUnless(os.environ.get('STACK_BENCH_BIN'), 'set STACK_BENCH_BIN to a debug Stack binary')
class RealBinary(unittest.TestCase):
    def test_offline_scenarios_pass_in_every_arm_that_runs_them(self):
        with tempfile.TemporaryDirectory() as tmp:
            code = quiet_main(['--stack', os.environ['STACK_BENCH_BIN'], '--out', str(Path(tmp) / 'out'),
                               '--scenario', 'services-only', '--scenario', 'artifact-small'])
            self.assertEqual(code, 0)


if __name__ == '__main__':
    unittest.main()
