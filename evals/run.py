"""Score one Stack binary: behaviour cases, performance against a baseline, and code size."""
import argparse
from concurrent.futures import ThreadPoolExecutor
import importlib
import json
from pathlib import Path
import signal
import subprocess
import sys
import time
import traceback

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import harness
import perf
import script
import size


def attempt(binary, name):
    """Run one case in its own sandbox. Leftover processes fail it."""
    function, points, _ = harness.CASES[name]
    began = time.monotonic()
    box = harness.Sandbox(binary)
    failure = None
    try:
        function(box)
    except Exception as error:
        text = str(error) or repr(error)
        where = traceback.extract_tb(error.__traceback__)
        own = function.__code__.co_filename
        line = next((f"{Path(own).name}:{f.lineno}" for f in reversed(where) if f.filename == own), "")
        failure = f"{type(error).__name__} {line}: {text}"[:1500]
    finally:
        left = box.close()
    if left and not failure:
        failure = f"processes survived `down --purge`: {left[:3]}"
    return dict(name=name, points=points, passed=failure is None, seconds=round(time.monotonic() - began, 2), failure=failure)


def behaviour(binary, only="", jobs=4, extra=None):
    """Run the matching cases and return their outcomes in name order."""
    for path in sorted((Path(extra) if extra else HERE / "cases").glob("*.py")):
        if extra:
            sys.path.insert(0, str(path.parent))
            importlib.import_module(path.stem)
        else:
            importlib.import_module(f"cases.{path.stem}")
    names = [name for name in sorted(harness.CASES) if only in name]
    with ThreadPoolExecutor(jobs) as pool:
        return list(pool.map(lambda name: attempt(binary, name), names))


def main():
    """Command-line entry point."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary")
    parser.add_argument("--baseline", help="reference binary; enables the performance suite")
    parser.add_argument("--rounds", type=int, default=7)
    parser.add_argument("--script", action="store_true", help="also race the best hand-written script")
    parser.add_argument("--only", default="", help="run cases whose name contains this text")
    parser.add_argument("--metric", default="", help="run performance metrics whose name contains this text")
    parser.add_argument("--no-cases", action="store_true")
    parser.add_argument("--cases", help="directory of extra cases to run instead of the bundled ones")
    parser.add_argument("--jobs", type=int, default=4)
    parser.add_argument("--source", help="checkout to measure for code size")
    parser.add_argument("--out", help="write the full record here")
    options = parser.parse_args()
    signal.signal(signal.SIGINT, signal.default_int_handler)
    record = dict(at=time.strftime("%Y-%m-%dT%H:%M:%S"), binary=str(Path(options.binary).resolve()))
    if not options.no_cases:
        outcomes = record["cases"] = behaviour(options.binary, options.only, options.jobs, options.cases)
        for outcome in outcomes:
            if not outcome["passed"]:
                print(f"FAIL {outcome['name']} ({outcome['points']}): {outcome['failure']}")
        for points in ("contract", "goal"):
            chosen = [o for o in outcomes if o["points"] == points]
            print(f"{points}: {sum(o['passed'] for o in chosen)}/{len(chosen)}")
    if options.baseline:
        record["perf"] = perf.compare(options.binary, options.baseline, options.rounds, options.metric)
        perf.show(record["perf"])
    if options.script:
        record["script"] = script.versus(options.binary, options.rounds)
        script.show(record["script"])
    if options.source:
        record["size"] = size.measure(options.source, options.binary)
        record["commit"] = subprocess.run(["git", "rev-parse", "HEAD"], cwd=options.source, check=True, capture_output=True, text=True).stdout.strip()
        print(json.dumps(record["size"]))
    if options.out:
        Path(options.out).write_text(json.dumps(record, indent=1) + "\n")
    return int(any(not o["passed"] and o["points"] == "contract" for o in record.get("cases", [])))


if __name__ == "__main__":
    sys.exit(main())
