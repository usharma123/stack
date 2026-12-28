"""More runs than cores, with and without run slots: when the first, middle and last results arrive, and how many tasks ran at once.

    python3 evals/crowd.py <stack binary> [--rounds 4] [--runs N] [--slots N] [--workers N]
"""
import argparse
import json
import os
import statistics
import subprocess
import time

from harness import Sandbox, check

BURN = """import os, sys, time
for _ in range(int(sys.argv[1]) - 1):
    if os.fork() == 0: break
while time.process_time() < 1: sum(range(1000))
try:
    while True: os.wait()
except ChildProcessError: pass
"""


def crowd(box, path, runs, slots, workers):
    """Start `runs` tasks at once; return their finishing times, sorted, and the most that ran together."""
    log = box.root / "log"
    log.write_text("")
    began = time.monotonic()
    env = {"LOG": str(log), "STACK_RUN_SLOTS": str(slots)}
    children = {box.popen("run", "--json", "burn", str(workers), cwd=path, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE) for _ in range(runs)}
    ended = []
    while children:
        for child in [child for child in children if child.poll() is not None]:
            children.remove(child)
            ended.append(time.monotonic() - began)
            check(json.loads(child.stdout.read())["passed"], "a run failed")
        time.sleep(0.005)
    now = peak = 0
    for line in log.read_text().split():
        now += 1 if line == "+" else -1
        peak = max(peak, now)
    check(now == 0 and log.read_text().count("+") == runs, "a task is missing from the log")
    return ended, peak


def main():
    """Alternate between no cap and a cap and print the medians."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary")
    parser.add_argument("--rounds", type=int, default=4)
    parser.add_argument("--runs", type=int, default=2 * os.cpu_count())
    parser.add_argument("--slots", type=int, default=os.cpu_count())
    parser.add_argument("--workers", type=int, default=1, help="processes each task keeps busy for a second")
    options = parser.parse_args()
    box = Sandbox(options.binary)
    try:
        files = {"burn.py": BURN, "burn.sh": 'echo + >>"$LOG"\npython3 burn.py "$1"\ncode=$?\necho - >>"$LOG"\nexit $code\n'}
        path = box.project(files=files, toml='[tasks.burn]\nservices = []\nrun = "sh burn.sh"\n')
        box.stack("compile", cwd=path).ok()
        found = {0: [], options.slots: []}
        for turn in range(options.rounds):
            for slots in sorted(found, reverse=turn % 2 == 1):
                found[slots].append(crowd(box, path, options.runs, slots, options.workers))
        print(f"{options.runs} runs of {options.workers} busy processes on {os.cpu_count()} cores, median of {options.rounds} rounds")
        for slots, rounds in found.items():
            at = [statistics.median(ended[place] for ended, _ in rounds) for place in (0, options.runs // 2, -1)]
            print(f"{f'{slots} slots' if slots else 'no cap':<10} first {at[0]:5.2f}s  middle {at[1]:5.2f}s  last {at[2]:5.2f}s  at once {statistics.median(peak for _, peak in rounds):.0f}")
        lasts = [capped[0][-1] / free[0][-1] for free, capped in zip(found[0], found[options.slots])]
        print("last result, capped / no cap, by round: " + " ".join(f"{ratio:.2f}" for ratio in lasts))
    finally:
        box.close()


if __name__ == "__main__":
    main()
