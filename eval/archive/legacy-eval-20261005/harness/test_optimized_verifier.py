"""Optimized (-O) checks of the archived 0.1.4 comparison renderer and verifier.

Moved verbatim from eval/harness/test_failure_gates.py (OptimizedVerifierTests) on
2026-12-08, because it only exercises render-comparison.py and verify-comparison.py.
"""
import json
import unittest

import test_render_comparison as receipts


class OptimizedVerifierTests(unittest.TestCase):
    setUp = receipts.RendererTests.setUp
    write = receipts.RendererTests.write
    json = receipts.RendererTests.json
    valid_receipts = receipts.RendererTests.valid_receipts
    render = receipts.RendererTests.render
    assert_rejected_without_outputs = receipts.RendererTests.assert_rejected_without_outputs
    def test_optimized_identity_and_pilot_checks_reject_bad_receipts(self):
        self.valid_receipts()
        self.write('pixi/appB-identity.stdout', '/A\n')
        self.assert_rejected_without_outputs(self.render(optimize=True))
        self.write('pixi/appB-identity.stdout', '/B\n')
        self.json('git-lock/summary.json', {'ok': False})
        self.assert_rejected_without_outputs(self.render(optimize=True))
        self.json('git-lock/summary.json', {'ok': True})
        pilot = json.loads((self.base / 'pilot/summary.json').read_text())
        pilot['phases']['fresh']['wrong_instance_incidents'] = 1
        self.json('pilot/summary.json', pilot)
        self.assert_rejected_without_outputs(self.render(optimize=True))


if __name__ == '__main__':
    unittest.main()
