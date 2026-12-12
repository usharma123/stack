"""A fast result still has to identify the right worktree and reservation."""
import json
from pathlib import Path
import unittest

from paired_worktrees import validate


def frame(request, root, port):
    body = dict(ok=True, passed=True, command='inspect', project=root, data={'ports': {'db': port}})
    return json.dumps({'id': request, 'result': {'structuredContent': body, 'isError': False,
                                                  'content': [{'type': 'text', 'text': json.dumps(body)}]}})


class WorktreeResults(unittest.TestCase):
    expected = {Path('/a'): {'db': 22222}, Path('/b'): {'db': 23333}}

    def test_match_by_request_not_arrival_and_reject_misrouted_calls(self):
        first, second = frame(0, '/a', 22222), frame(1, '/b', 23333)
        validate([second, first], 'mcp', 'inspect', self.expected)
        for bad in ([first], [first, first], [first, frame(1, '/a', 23333)], [first, frame(1, '/b', 22222)]):
            with self.subTest(batch=bad), self.assertRaises(RuntimeError):
                validate(bad, 'mcp', 'inspect', self.expected)

    def test_cli_project_matches_the_request_even_when_the_ports_are_right(self):
        replies = [json.dumps(dict(ok=True, passed=True, command='inspect', project='/a', data={'ports': ports}))
                   for ports in self.expected.values()]
        with self.assertRaisesRegex(RuntimeError, 'different project'):
            validate(replies, 'cli', 'inspect', self.expected)

    def test_text_and_structured_results_must_agree(self):
        first = json.loads(frame(0, '/a', 22222))
        first['result']['content'][0]['text'] = '{}'
        with self.assertRaisesRegex(RuntimeError, 'inconsistent'):
            validate([json.dumps(first), frame(1, '/b', 23333)], 'mcp', 'inspect', self.expected)

    def test_a_successful_process_in_the_wrong_directory_invalidates_the_run(self):
        for tool in ('exec', 'run'):
            result = dict(ok=True, passed=True, command=tool, data={'exit_code': 0, 'stdout': '/a\n'})
            with self.subTest(tool=tool), self.assertRaisesRegex(RuntimeError, 'wrong worktree'):
                validate([json.dumps(result)] * 2, 'cli', tool, self.expected)
