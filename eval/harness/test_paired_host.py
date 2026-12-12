"""Offline receipt/order/failure tests. Never starts real services or downloads tools."""
import hashlib
import importlib.util
import json
import os
import signal
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import unittest

from release_artifacts import host_target

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location('paired_host', HERE / 'paired-host.py')
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)

FAKE = '''#!/usr/bin/env python3
import json, os, pathlib, sys
args=sys.argv[1:]
if '--version' in args:
    print('fake 0.2.0'); sys.exit(0)
if 'exec' in args and args[-1].startswith('command -v '):
    if os.environ.get('FAKE_MISSING_EXECUTABLE') == args[-1].split()[-1]: sys.exit(1)
    print(pathlib.Path(__file__).resolve()); sys.exit(0)
if 'install' in args:
    if os.environ.get('FAKE_SEALED'):
        root = pathlib.Path(os.environ['STACK_DATA_DIR']) / 'store' / 'uv'
        root.mkdir(parents=True)
        (root / 'tool').write_text('sealed')
        (root / 'link').symlink_to(os.environ['FAKE_SEALED'])
        root.chmod(0o555)
    sys.exit(0)
if 'compile' in args:
    pathlib.Path('stack.lock').write_text('fake lock\\n'); sys.exit(0)
if 'up' in args:
    if os.environ.get('FAKE_SETUP_FAIL'): sys.exit(9)
    session={'services':{name:{'data_dir':str(pathlib.Path.cwd()/name)} for name in ['postgres','redis']}}
    # Like Stack since 27fd957f: the record is in .stack/session.json; `up` prints a compact result.
    pathlib.Path('.stack').mkdir(exist_ok=True); pathlib.Path('.stack/session.json').write_text(json.dumps(session))
    print(json.dumps({'data':{'session':{'id':'fake'}}})); sys.exit(0)
if 'down' in args:
    print(json.dumps({'data':{'confirmed':not bool(os.environ.get('FAKE_CLEANUP_FAIL'))}})); sys.exit(0)
if 'exec' in args:
    if 'sh' in args:
        print(pathlib.Path.cwd()/'postgres'); print('dir'); print(pathlib.Path.cwd()/'redis')
    elif os.environ.get('FAKE_EXEC_FAIL') and '-C' not in args:
        sys.exit(7)
    sys.exit(0)
sys.exit(2)
'''


class PairedHostTest(unittest.TestCase):
    def run_fake(self, directory, **env_overrides):
        binary = directory / 'stack'
        binary.write_text(FAKE)
        binary.chmod(0o755)
        info = directory / 'build-info.json'
        info.write_text(json.dumps({'version': '0.2.0', 'hashes': {host_target(): hashlib.sha256(binary.read_bytes()).hexdigest()}}))
        out = directory / 'out'
        command = [sys.executable, str(HERE / 'paired-host.py'), '--baseline', str(binary),
                   '--candidate', str(binary), '--baseline-build-info', str(info),
                   '--pairs', '3', '--warmup', '1', '--out', str(out)]
        # The fake binary never measures the host. Its lock belongs to this fixture.
        env = dict(os.environ, TMPDIR=str(directory), **env_overrides)
        process = subprocess.run(command, env=env, capture_output=True, text=True, timeout=30)
        self.assertTrue((out / 'summary.json').exists(), process.stderr)
        return process, out, json.loads((out / 'summary.json').read_text())

    def test_receipts_order_isolation_and_cleanup(self):
        with tempfile.TemporaryDirectory() as temp:
            external = Path(temp) / 'external'
            external.mkdir(mode=0o500)
            process, out, summary = self.run_fake(Path(temp), FAKE_SEALED=str(external))
            self.assertEqual(external.stat().st_mode & 0o777, 0o500)
            self.assertEqual(process.returncode, 0, process.stderr + process.stdout)
            self.assertTrue(summary['valid'])
            rows = [json.loads(line) for line in (out / 'events.jsonl').read_text().splitlines()]
            measured = [row for row in rows if row.get('phase') == 'measurement']
            self.assertEqual(len(measured), 12)
            for case in ['tool-only', 'verified']:
                subset = [row for row in measured if row['case'] == case]
                self.assertEqual([row['variant'] for row in subset], ['baseline', 'candidate', 'candidate', 'baseline', 'baseline', 'candidate'])
                self.assertEqual(summary['results'][case]['baseline']['n'], 3)
                self.assertEqual(summary['results'][case]['paired_candidate_minus_baseline']['n'], 3)
                self.assertEqual(len({row['cwd'] for row in subset}), 2)
            meta = json.loads((out / 'metadata.json').read_text())
            self.assertFalse(Path(meta['work']).exists())
            self.assertEqual(len(list((out / 'fixtures').rglob('stack.lock'))), 4)
            self.assertTrue(all((out / (row['log_stem'] + '.stdout')).exists() for row in rows))
            for case, tools in module.REQUIRED_EXECUTABLES.items():
                for variant in ('baseline', 'candidate'):
                    artifacts = json.loads((out / f'{case}-{variant}-artifacts.json').read_text())
                    self.assertTrue(set(tools) <= artifacts.keys())
                    self.assertTrue(all(artifacts[tool]['sha256'] for tool in tools))

    def test_sample_failure_invalidates_run(self):
        with tempfile.TemporaryDirectory() as temp:
            process, out, summary = self.run_fake(Path(temp), FAKE_EXEC_FAIL='1')
            self.assertEqual(process.returncode, 1)
            self.assertFalse(summary['valid'])
            for case in summary['results'].values():
                self.assertEqual(case['baseline']['failures'], 3)
                self.assertEqual(case['baseline']['n'], 0)
                self.assertEqual(case['paired_candidate_minus_baseline']['n'], 0)

    def test_cleanup_failure_preserves_state_and_attempts_both_downs(self):
        with tempfile.TemporaryDirectory() as temp:
            process, out, summary = self.run_fake(Path(temp), FAKE_CLEANUP_FAIL='1')
            self.assertEqual(process.returncode, 1)
            self.assertTrue(summary['work_retained'])
            self.assertEqual(len(summary['cleanup_errors']), 2)
            meta = json.loads((out / 'metadata.json').read_text())
            self.assertTrue(Path(meta['work']).exists())
            import shutil
            shutil.rmtree(meta['work'])  # fake fixture has no services

    def test_setup_failure_runs_registered_cleanup(self):
        with tempfile.TemporaryDirectory() as temp:
            process, out, summary = self.run_fake(Path(temp), FAKE_SETUP_FAIL='1')
            self.assertEqual(process.returncode, 1)
            self.assertFalse(summary['valid'])
            self.assertIn('up failed', summary['error'])
            rows = [json.loads(line) for line in (out / 'events.jsonl').read_text().splitlines()]
            self.assertEqual(sum(row['label'] == 'cleanup-down' for row in rows), 1)
            self.assertFalse(summary['work_retained'])

    def test_timeout_and_percentile_definition(self):
        result, _, _ = module.invoke([sys.executable, '-c', 'import time; time.sleep(5)'], HERE, os.environ, .02)
        missing, _, _ = module.invoke(['/nonexistent/stack-benchmark-test'], HERE, os.environ, .02)
        self.assertIsNone(missing['exit_code'])
        self.assertIn('launch_error', missing)
        self.assertTrue(result['timed_out'])
        self.assertNotEqual(result['exit_code'], 0)
        self.assertEqual(module.distribution([1, 2, 3, 4, 5]), {'n': 5, 'p50_ms': 3, 'p95_ms': 5})

    def test_missing_expected_executable_fails_before_samples(self):
        for tool in ('uv', 'psql', 'redis-cli'):
            with self.subTest(tool=tool), tempfile.TemporaryDirectory() as temp:
                process, out, summary = self.run_fake(Path(temp), FAKE_MISSING_EXECUTABLE=tool)
                self.assertEqual(process.returncode, 1)
                self.assertIn(f'which-{tool} failed', summary['error'])
                self.assertFalse(summary['valid'])
                self.assertTrue(all(case['baseline']['attempts'] == 0 for case in summary['results'].values()))

    def test_baseline_must_match_the_named_release(self):
        with tempfile.TemporaryDirectory() as temp:
            directory = Path(temp)
            binary = directory / 'stack'
            binary.write_text(FAKE)
            binary.chmod(0o755)
            info = directory / 'build-info.json'
            info.write_text(json.dumps({'version': '0.2.0', 'hashes': {host_target(): '0' * 64}}))
            process = subprocess.run([sys.executable, str(HERE / 'paired-host.py'), '--baseline', str(binary),
                                      '--candidate', str(binary), '--baseline-build-info', str(info),
                                      '--out', str(directory / 'out')], capture_output=True, text=True, timeout=30)
            self.assertEqual(process.returncode, 2)
            self.assertIn("not the 0.2.0 release's host artifact", process.stderr)
            self.assertFalse((directory / 'out').exists())

    def test_timeout_detached_pipe_holder_does_not_wait_for_eof(self):
        with tempfile.TemporaryDirectory() as temp:
            pidfile = Path(temp) / 'pid'
            script = ('import subprocess,sys,time; from pathlib import Path; '
                      'p=subprocess.Popen([sys.executable,"-c","import time; time.sleep(30)"], start_new_session=True); '
                      f'Path({str(pidfile)!r}).write_text(str(p.pid)); time.sleep(30)')
            started = time.monotonic()
            try:
                result, _, _ = module.invoke([sys.executable, '-c', script], HERE, os.environ, .15)
                elapsed = time.monotonic() - started
                self.assertTrue(result['timed_out'])
                self.assertTrue(result['drain_timed_out'])
                self.assertIsNotNone(result['exit_code'])
                self.assertLess(elapsed, .8)
            finally:
                if pidfile.exists():
                    os.kill(int(pidfile.read_text()), signal.SIGKILL)


class ExecutableIdentityTest(unittest.TestCase):
    def test_hash_of_the_resolved_file(self):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / 'uv'
            path.write_bytes(b'uv binary')
            path.chmod(0o755)
            link = Path(temp) / 'link'
            link.symlink_to(path)
            self.assertEqual(module.executable_artifact(link, 'uv'), {'path': str(path.resolve()), 'sha256': module.sha(path)})

    def test_missing_or_non_executable_is_refused(self):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / 'uv'
            with self.assertRaises(FileNotFoundError):
                module.executable_artifact(path, 'uv')
            path.write_bytes(b'not executable')
            path.chmod(0o644)
            with self.assertRaisesRegex(RuntimeError, 'not an executable file'):
                module.executable_artifact(path, 'uv')


if __name__ == '__main__':
    unittest.main()
