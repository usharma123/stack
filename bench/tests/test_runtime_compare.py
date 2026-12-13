"""Offline checks for the runtime comparison harness (`runtime_compare.py`).

A shell script stands in for Stack, and another for the existing arm's program. One opt-in
test runs the real binary named by `STACK_BENCH_BIN` (a debug build) on the offline scenarios.
"""
import contextlib
import hashlib
import io
import json
import os
from pathlib import Path
import runpy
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
from existing import arm as existing_arm  # noqa: E402

OK = '{"ok":true,"duration_ms":1,"data":{}}'
INSTALLED = ('{"ok":true,"duration_ms":2,"data":{"steps":[{"step":"compile","status":"ok"},{"step":"install","status":"ok",'
             '"detail":{"installed":[],"cached":[],"postgres_template":{"db":{"status":"warmed"}}}}]}}')

# Stands in for Stack, steered by FAKE_* variables (the harness's isolated environment keeps
# them):
# - FAKE_LOG: one line per call: `stack`, -C, the Git top level of -C, HTTPS_PROXY, arguments.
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
  printf 'stack\\t%s\\t%s\\t%s\\t%s\\n' "$dir" "$top" "${{HTTPS_PROXY:-}}" "$*" >> "$FAKE_LOG"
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

# Stands in for the existing arm's program, on PATH under its name: logs like the fake Stack
# (`existing`, its working directory, ...), runs `x -- ARGV` as ARGV and succeeds otherwise.
FAKE_TOOL = """#!/bin/sh
if [ -n "$FAKE_LOG" ] && [ "$1" != --version ]; then
  top=$(git rev-parse --show-toplevel 2>/dev/null || echo none)
  printf 'existing\\t%s\\t%s\\t%s\\t%s\\n' "$PWD" "$top" "${HTTPS_PROXY:-}" "$*" >> "$FAKE_LOG"
fi
[ "$1" = --version ] && { echo 'fake-tool 0.0.0'; exit 0; }
if [ "$1" = x ]; then shift; [ "$1" = -- ] && shift; exec "$@"; fi
exit 0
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
        tools = self.tmp / 'tools'
        tools.mkdir()
        (tools / existing_arm.TOOL).write_text(FAKE_TOOL)
        (tools / existing_arm.TOOL).chmod(0o755)
        self.tool_path = f'{tools}{os.pathsep}{os.environ.get("PATH", "")}'

    def main(self, *args, env=None, out='out', with_tool=False):
        extra = {'FAKE_LOG': str(self.log), **({'PATH': self.tool_path} if with_tool else {}), **(env or {})}
        with mock.patch.dict(os.environ, extra):
            code = quiet_main(['--stack', str(self.fake), '--out', str(self.tmp / out), *args])
        results = self.tmp / out / 'results.json'
        return code, json.loads(results.read_text()) if results.exists() else None

    def calls(self):
        return [dict(zip(('arm', 'dir', 'top', 'proxy', 'args'), line.split('\t'))) for line in self.log.read_text().splitlines()]

    @staticmethod
    def rows(report, scenario, arm):
        return {(r['step'], r['temp']): r for r in report['summary'][scenario][arm]}


class SkipRules(unittest.TestCase):
    def by_name(self):
        return {s.name: s for s in rc.scenarios(large_files=2, large_mb=1)}

    def test_stack_runs_the_presets_with_the_network_and_skills_offline(self):
        s = self.by_name()
        self.assertEqual(s['bench-ledger'].presets, ['postgres', 'redis'])
        self.assertIsNone(s['bench-ledger'].skip_reason('stack', network=True))
        self.assertIn('--network', s['bench-ledger'].skip_reason('stack', network=False))
        self.assertIsNone(s['skills-dir'].skip_reason('stack', network=False))
        for name in ('artifact-small', 'artifact-large'):
            self.assertIsNone(s[name].skip_reason('stack', network=False))

    def test_existing_runs_only_the_agentdx_projects(self):
        s = self.by_name()
        for name in ('services-only', 'skills-dir', 'artifact-small', 'artifact-large'):
            self.assertIn('AgentDX', s[name].skip_reason('existing', network=True), name)
        for name in ('bench-slug', 'bench-catalog', 'bench-ledger'):
            self.assertIsNone(s[name].skip_reason('existing', network=True), name)

    def test_network_scenarios_are_skipped_without_the_flag(self):
        s = self.by_name()
        for name in ('bench-slug', 'bench-catalog', 'bench-ledger'):
            for arm in rc.ARMS:
                self.assertIn('--network', s[name].skip_reason(arm, network=False), (name, arm))
        self.assertIsNone(s['bench-catalog'].skip_reason('stack', network=True))

    def test_services_only_runs_in_the_stack_arm_offline(self):
        s = self.by_name()['services-only']
        self.assertIsNone(s.skip_reason('stack', network=False))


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
        with mock.patch('socket.getfqdn', side_effect=AssertionError('reverse DNS during origin startup')):
            origin = rc.Origin([artifact])
        try:
            self.assertEqual((origin.server.server_name, origin.server.server_port), origin.server.socket.getsockname())
            with urllib.request.urlopen(origin.url + artifact.path()) as response:
                self.assertEqual(response.read(), artifact.data())
            with self.assertRaises(urllib.error.HTTPError) as missing:
                urllib.request.urlopen(origin.url + '/missing')
            with missing.exception as response:
                self.assertEqual(response.code, 404)
                self.assertEqual(response.read(), b'')
            self.assertEqual(origin.requests, [artifact.path(), '/missing'])
        finally:
            origin.close()


class Ledger(unittest.TestCase):
    def test_starting_and_reference_apps_listen_without_reverse_dns(self):
        # Each app has to stand alone in a trial checkout. Stop at the real listening socket
        # without installing clients or opening any database connections.
        for tree in ('fixtures', 'oracles'):
            with (self.subTest(tree=tree), mock.patch.dict(os.environ, PORT='0', REDIS_URL='redis://127.0.0.1'),
                  mock.patch.dict(sys.modules, redis=mock.Mock(), psycopg=mock.Mock()),
                  mock.patch('socket.getfqdn', side_effect=AssertionError('reverse DNS during ledger startup')),
                  mock.patch('socketserver.BaseServer.serve_forever', autospec=True) as serve):
                runpy.run_path(str(HERE / tree / 'ledger' / 'app.py'))
                serve.assert_called_once()
                with serve.call_args.args[0] as server:
                    self.assertEqual(server.server_name, '127.0.0.1')
                    self.assertEqual((server.server_name, server.server_port), server.socket.getsockname())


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
        self.assertEqual(ran, {('services-only', 'stack'), ('skills-dir', 'stack'), ('artifact-small', 'stack'), ('artifact-large', 'stack')})
        rows = report['summary']['services-only']['stack']
        self.assertEqual([(r['step'], r['temp']) for r in rows], [
            ('compile', 'cold'), ('compile', 'warm'), ('compile --locked', 'warm'), ('install', 'cold'),
            ('install', 'warm'), ('env', 'warm'), ('exec', 'warm'), ('run', 'warm'), ('exec', 'cold'),
            ('run', 'cold'), ('up', 'cold'), ('down', 'cold'), ('up', 'warm'), ('down', 'warm')])
        self.assertTrue(all('processes' in r for r in rows))
        self.assertIn('install', report['suspects']['warm_verify']['artifact-large warm ms'])
        self.assertEqual(set(report['existing_tool']), {'name', 'path', 'version'})
        self.assertEqual(report['existing_tool']['name'], existing_arm.TOOL)
        table = (self.tmp / 'out' / 'table.txt').read_text()
        self.assertIn('bench-ledger\n  stack: skipped:', table)
        self.assertIn('by distinct PID', table)
        self.assertFalse((self.tmp / 'out' / 'work').exists(), 'every root is removed')

    def test_a_failing_command_fails_the_run(self):
        code, report = self.main('--scenario', 'services-only', '--arm', 'stack', env={'FAKE_FAIL_ARGS': 'compile'})
        self.assertEqual(code, 1)
        first = report['summary']['services-only']['stack'][0]
        self.assertEqual((first['failures'], first['wall_ms']), (1, None))
        self.assertIn('boom', first['invalid'][-1])
        self.assertEqual(report['results']['services-only']['existing'], {'status': 'skipped', 'reason': 'not selected (--arm)'})

    def test_each_phase_is_its_own_git_repository_and_arm_order_alternates(self):
        """Review finding 1: a compile must never reach an outer checkout, and no arm always goes first."""
        code, report = self.main('--network', '--scenario', 'bench-slug', '--repeat', '2', with_tool=True)
        self.assertEqual(code, 0)
        calls = self.calls()
        self.assertTrue(calls)
        for call in calls:
            self.assertEqual(os.path.realpath(call['top']), os.path.realpath(call['dir']), call)
        self.assertEqual(report['order']['bench-slug'], [['stack', 'existing'], ['existing', 'stack']])
        # Iteration 1 runs stack then existing, iteration 2 existing then stack: the existing
        # arm's two passes sit between two Stack passes of the same length.
        blocks = []
        for call in calls:
            if blocks and blocks[-1][0] == call['arm']:
                blocks[-1][1] += 1
            else:
                blocks.append([call['arm'], 1])
        self.assertEqual([b[0] for b in blocks], ['stack', 'existing', 'stack'])
        self.assertEqual(blocks[0][1], blocks[2][1])

    def test_the_existing_arm_is_timed_on_the_steps_it_has(self):
        code, report = self.main('--network', '--scenario', 'bench-slug', '--count-processes', with_tool=True)
        self.assertEqual(code, 0)
        self.assertEqual([(r['step'], r['temp']) for r in report['summary']['bench-slug']['existing']],
                         [('install', 'cold'), ('install', 'warm'), ('exec', 'warm')])
        self.assertTrue(all(r['ok'] and r['processes'] for r in report['summary']['bench-slug']['existing']))
        args = [c['args'] for c in self.calls() if c['arm'] == 'existing']
        self.assertIn('install', args)
        self.assertIn('x -- true', args)
        self.assertEqual(report['existing_tool']['version'], 'fake-tool 0.0.0')

    def test_the_existing_arm_without_its_program_is_skipped_with_a_reason(self):
        with mock.patch.object(existing_arm, 'tool_info', return_value={'name': existing_arm.TOOL, 'path': None, 'version': None}):
            code, report = self.main('--network', '--scenario', 'bench-slug')
        self.assertEqual(code, 0)
        existing = report['results']['bench-slug']['existing']
        self.assertEqual(existing['status'], 'skipped')
        self.assertIn('not on PATH', existing['reason'])
        self.assertEqual(report['results']['bench-slug']['stack']['status'], 'ran')

    def test_warm_steps_follow_a_priming_run(self):
        """Review finding 2: warm is established, not asserted."""
        code, report = self.main('--scenario', 'services-only', '--arm', 'stack')
        self.assertEqual(code, 0)
        iteration = report['results']['services-only']['stack']['iterations'][0]
        calls = {c['seq']: c for c in iteration['invocations']}
        warm = [s for s in iteration['steps'] if s['temp'] == 'warm' and s['step'] != 'down']
        self.assertEqual(len(warm), 7)
        for step in warm:
            back = 2 if step['args'][0] == 'up' else 1
            prime = calls[step['seq'] - back]
            self.assertEqual((prime['kind'], prime['args']), ('prime', step['args']), step['step'])

    def test_a_warm_sample_that_downloads_is_invalid(self):
        """Review finding 2: every timed sample records the loopback requests it caused."""
        code, report = self.main('--scenario', 'artifact-small', '--large-files', '1', env={'FAKE_ALWAYS_FETCH': '1'})
        self.assertEqual(code, 1)
        steps = report['results']['artifact-small']['stack']['iterations'][0]['steps']
        self.assertTrue(all('downloads' in s for s in steps))
        rows = self.rows(report, 'artifact-small', 'stack')
        self.assertEqual(rows[('install', 'warm')]['failures'], 1)
        self.assertIn('warm sample downloaded', rows[('install', 'warm')]['invalid'][0])
        self.assertEqual(rows[('install', 'cold')]['failures'], 0, 'a cold sample may download')

    def test_counting_runs_after_all_timing_and_a_relative_out_still_logs(self):
        """Review finding 3: a relative --out made the shims relative, so a child in `/` logged nothing."""
        with contextlib.chdir(self.tmp), mock.patch.dict(os.environ, {'FAKE_LOG': str(self.log)}):
            code = quiet_main(['--stack', str(self.fake), '--out', 'relative-out', '--scenario', 'services-only',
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
            self.assertGreaterEqual(self.rows(report, scenario, 'stack')[('exec', 'warm')]['processes'], 1, scenario)

    def test_a_missing_service_pin_rejects_only_that_scenario(self):
        # The fake accepts compile without writing a lock.
        code, report = self.main('--network', '--scenario', 'bench-ledger', '--scenario', 'services-only',
                                 '--arm', 'stack', '--repeat', '2', '--count-processes')
        self.assertEqual(code, 1)
        rejected = report['summary']['bench-ledger']['stack']
        self.assertEqual(rejected['status'], 'invalid')
        self.assertIn('stack.lock', rejected['reason'])
        ledger = [c['args'] for c in self.calls() if 'bench-ledger-' in c['dir']]
        self.assertEqual(ledger, ['compile'])
        rows = report['summary']['services-only']['stack']
        self.assertTrue(rows and all(r['ok'] and r['samples'] == 2 for r in rows))

    def test_failed_samples_feed_no_aggregate(self):
        """Review finding 4: the second `env` call (iteration 1's timed sample) fails after 1 s."""
        code, report = self.main('--scenario', 'services-only', '--arm', 'stack', '--repeat', '2',
                                 env={'FAKE_FAIL_ARGS': 'env', 'FAKE_FAIL_NTH': '2', 'FAKE_FAIL_SLEEP': '1',
                                      'FAKE_FAIL_COUNT': str(self.tmp / 'count')})
        self.assertEqual(code, 1)
        row = self.rows(report, 'services-only', 'stack')[('env', 'warm')]
        self.assertEqual((row['samples'], row['failures']), (2, 1))
        self.assertLess(row['wall_ms'], 500)

    def test_a_failed_setup_command_fails_the_run(self):
        """Review finding 4: the sixth compile is phase B's untimed setup compile."""
        code, report = self.main('--scenario', 'services-only', '--arm', 'stack',
                                 env={'FAKE_FAIL_ARGS': 'compile', 'FAKE_FAIL_NTH': '6', 'FAKE_FAIL_COUNT': str(self.tmp / 'count')})
        self.assertEqual(code, 1)
        row = self.rows(report, 'services-only', 'stack')[('exec', 'cold')]
        self.assertEqual(row['failures'], 1)
        self.assertIn('setup `stack compile` failed', row['invalid'][0])

    def test_a_failed_counting_command_fails_the_run(self):
        code, report = self.main('--scenario', 'services-only', '--arm', 'stack', '--count-processes', env={'FAKE_FAIL_COUNTING': '1'})
        self.assertEqual(code, 1)
        rows = self.rows(report, 'services-only', 'stack')
        self.assertTrue(all(r['failures'] == 0 for r in rows.values()), 'the timed samples were fine')
        self.assertIsNone(rows[('exec', 'warm')]['processes'])

    def test_a_binary_that_ignores_the_redirect_skips_the_artifact_scenarios(self):
        """Review finding 6: a release build would try the fixture's own URL."""
        code, report = self.main('--scenario', 'services-only', '--scenario', 'artifact-small', env={'FAKE_NO_FETCH': '1'})
        self.assertEqual(code, 0)
        self.assertFalse(report['redirect_probe']['honoured'])
        artifact = report['results']['artifact-small']['stack']
        self.assertEqual(artifact['status'], 'skipped')
        self.assertIn('redirect probe', artifact['reason'])
        self.assertEqual(report['results']['services-only']['stack']['status'], 'ran')
        proxies = {c['proxy'] for c in self.calls()}
        self.assertEqual(len(proxies), 1)
        self.assertTrue(proxies.pop().startswith('http://127.0.0.1:'), 'offline runs route every proxy variable to loopback')

    def test_postgres_template_is_read_from_the_install_detail(self):
        """Review finding 7: Stack reports it at install.detail.postgres_template."""
        code, report = self.main('--scenario', 'services-only', '--arm', 'stack')
        self.assertEqual(code, 0)
        seen = report['suspects']['postgres_template']['by scenario']['services-only']
        self.assertEqual(seen, {'reported': True, 'detail': {'db': {'status': 'warmed'}}})


class Signals(FakeRun):
    """Review finding 5: an interrupt during `up` stops the service before removing its root."""

    def interrupt_during_up(self, sig):
        pidfile = self.tmp / 'service.pid'
        env = {**os.environ, 'FAKE_UP_BLOCK': str(pidfile)}
        harness = subprocess.Popen([sys.executable, str(HERE / 'runtime_compare.py'), '--stack', str(self.fake), '--out', str(self.tmp / 'out'),
                                    '--scenario', 'services-only', '--arm', 'stack'],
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
    def test_offline_scenarios_pass(self):
        with tempfile.TemporaryDirectory() as tmp:
            code = quiet_main(['--stack', os.environ['STACK_BENCH_BIN'], '--out', str(Path(tmp) / 'out'),
                               '--scenario', 'services-only', '--scenario', 'artifact-small'])
            self.assertEqual(code, 0)


if __name__ == '__main__':
    unittest.main()
