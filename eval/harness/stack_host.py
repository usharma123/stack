"""Isolation, cleanup and timing for local Stack benchmarks."""
from contextlib import contextmanager
import fcntl
import hashlib
import math
import os
from pathlib import Path
import shutil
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


def remove_workdir(path):
    """Unseal only directories inside this run. Files can share inodes with external caches."""
    for _, _, _, fd in os.fwalk(path, follow_symlinks=False):
        if not os.fstat(fd).st_mode & 0o200:
            os.fchmod(fd, 0o700)
    shutil.rmtree(path)


def isolated_env(work, inherited=None):
    """Keep authentication/PATH, but give Stack and XDG a HOME of their own under `work`:
    Stack's state, cache and tool store included, so no inherited Stack directory is used."""
    env = {k: v for k, v in (os.environ if inherited is None else inherited).items()
           if not k.startswith(("STACK_", "PG", "REDIS_", "GIT_")) and
           k not in {"VIRTUAL_ENV", "UV_PROJECT", "UV_PROJECT_ENVIRONMENT", "UV_CACHE_DIR", "UV_PYTHON", "UV_PYTHON_INSTALL_DIR"}}
    home = work / "h"
    env.update(HOME=str(home), XDG_CONFIG_HOME=str(home / ".config"),
               XDG_CACHE_HOME=str(home / ".cache"), XDG_DATA_HOME=str(home / ".local/share"),
               XDG_STATE_HOME=str(home / ".local/state"), STACK_STATE_DIR=str(home / ".local/state/stack"),
               STACK_CACHE_DIR=str(home / ".cache/stack"), STACK_DATA_DIR=str(home / ".local/share/stack"),
               NO_COLOR="1")
    return env
