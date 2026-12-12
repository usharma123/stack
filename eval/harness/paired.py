"""Shared measurements for the paired host and worktree benchmarks."""
from contextlib import contextmanager
import fcntl
import hashlib
import math
from pathlib import Path
import tempfile


def sha(path):
    return hashlib.sha256(Path(path).read_bytes()).hexdigest()


def distribution(values):
    values = sorted(values)

    def percentile(q):
        return values[max(0, math.ceil(q * len(values)) - 1)] if values else None

    return {'n': len(values), 'p50_ms': percentile(.50), 'p95_ms': percentile(.95)}


@contextmanager
def host_lock(parser):
    with open(Path(tempfile.gettempdir()) / 'stack-paired-host.lock', 'a') as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            parser.error('another paired benchmark holds the host lock')
        yield
