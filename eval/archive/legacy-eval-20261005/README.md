# Archived: single-release evaluation material (2026-10-02 to 2026-10-05)

This directory is frozen historical evidence. It is not the live evaluation harness, and the
runners here are not runnable from this path. The live harnesses stay in
[`eval/harness/`](../../harness/).

Moved on 2026-12-08 from Stack 0.1.28 (`5d35a152`). Every file was moved byte for byte (git
records each as a 100% rename), so blob hashes quoted in old receipts, such as
`results/stack-0.1.3/harness-sha256.json`, still match. The one addition is
`harness/test_optimized_verifier.py`, which holds the `OptimizedVerifierTests` case moved out of
`eval/harness/test_failure_gates.py` because it only exercises the archived renderer.

## Original locations

| Archived path | Original path | What it was |
|---|---|---|
| `harness/run-stack.py`, `harness/stack-native.py`, `harness/stack.sh` | `eval/harness/` | Stack 0.1.3 container and native runners |
| `harness/render-comparison.py`, `harness/verify-comparison.py`, `harness/test_render_comparison.py` | `eval/harness/` | 0.1.4 comparison renderer, verifier and their tests (2026-10-05) |
| `harness/mise.sh` | `eval/harness/mise.sh` | mise arm of the 2026-10-02 competitor stress test |
| `bundles/` | `eval/bundles/` | mise and Flox bundles from the 2026-10-02 stress test |
| `configs/mise/` | `eval/configs/mise/` | mise config for `harness/mise.sh` |
| `fixtures/stack-0.1.3/` | `eval/fixtures/stack-0.1.3/` | Stack 0.1.3 source snapshot read by the 0.1.3 runners |
| `results/` | `eval/results/` | Recorded stress-test, 0.1.3 and pilot receipts |
| `stack-0.1.3-report.html` | `eval/stack-0.1.3-report.html` | Stack 0.1.3 report |

## References that no longer resolve

These files are frozen, so their contents were not edited. They still name paths as they were
before the move:

- `harness/run-stack.py` and `harness/stack-native.py` take the repository root as
  `Path(__file__).parents[2]` and read `eval/fixtures/stack-<version>` and `eval/fixture`. From
  this path, `parents[2]` is `eval/archive`.
- `harness/run-stack.py` mounts the repository's `eval/` at `/eval` and runs
  `/eval/harness/stack.sh`; `harness/stack.sh` sources `/eval/harness/lib.sh`, which stays in
  `eval/harness/`.
- `harness/mise.sh` sources `/harness/lib.sh` and `/harness/lib_procs.sh` and copies
  `/configs/mise/mise.toml` and `/fixture` from container mounts of `eval/harness/`,
  `eval/configs/` and `eval/fixture/`. `lib.sh` and `lib_procs.sh` stay in `eval/harness/`,
  because the Flox, Devbox and devenv stress scripts there still source them.
- `harness/render-comparison.py` prints replay commands for `eval/harness/*.py`, including
  `eval/harness/verify-comparison.py`.
- `results/stack-0.1.3/harness-sha256.json` keys its hashes by the original `eval/harness/`
  paths.

The renderer tests resolve their scripts next to themselves, so they still pass offline here:

```sh
python3 -m unittest discover -s eval/archive/legacy-eval-20261005/harness
```

To replay any runner, check out `5d35a152` and run it from its original path.
