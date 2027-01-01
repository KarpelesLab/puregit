"""Measure local pushes to empty repositories on Linux or macOS.

Pass one or more puregit binary paths. Each pushes identical packed history
into a fresh bare repository. Git verifies the published result after timing.
"""

import argparse
import os
from pathlib import Path
import random
import shutil
import statistics
import subprocess
import sys
import tempfile
import time


def git(path, *args):
    return subprocess.check_output(["git", *args], cwd=path, env=env)


def run(path, binary):
    target = path / "target.git"
    git(path, "init", "--bare", "-q", "-b", "main", target)
    git(target, "config", "receive.unpackLimit", "1")
    start = time.perf_counter()
    with subprocess.Popen([binary, "push", "-q", target, "main"],
                          cwd=path, env=env) as proc:
        _, status, usage = os.wait4(proc.pid, 0)
        proc.returncode = os.waitstatus_to_exitcode(status)
        if proc.returncode:
            raise RuntimeError(f"{binary} exited with {proc.returncode}")
    elapsed = time.perf_counter() - start
    git(target, "fsck", "--strict")
    assert git(target, "rev-parse", "main") == git(path, "rev-parse", "main")
    shutil.rmtree(target)
    return elapsed, usage.ru_maxrss / (1024**2 if sys.platform == "darwin" else 1024)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binaries", nargs="+", type=Path)
    parser.add_argument("--files", type=int, default=16)
    parser.add_argument("--samples", type=int, default=3)
    args = parser.parse_args()
    if min(args.files, args.samples) < 1 or not hasattr(os, "wait4"):
        parser.error("positive file and sample counts and os.wait4 are required")
    with tempfile.TemporaryDirectory(prefix="puregit-push-") as tmp:
        env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
        env.update(HOME=tmp, XDG_CONFIG_HOME=tmp, GIT_CONFIG_NOSYSTEM="1",
                   GIT_CONFIG_GLOBAL=os.devnull, GIT_AUTHOR_NAME="Bench",
                   GIT_COMMITTER_NAME="Bench", GIT_AUTHOR_EMAIL="bench@example.org",
                   GIT_COMMITTER_EMAIL="bench@example.org", LC_ALL="C")
        root = Path(tmp).resolve()
        git(root, "init", "-q", "-b", "main")
        rng = random.Random(17)
        for i in range(args.files):
            # Above the delta window size so the comparison measures pack I/O.
            with (root / f"data-{i}").open("wb") as f:
                for _ in range(32):
                    f.write(rng.randbytes(65536))
        git(root, "add", ".")
        git(root, "commit", "-qm", "input")
        git(root, "repack", "-adq")
        samples = {path.resolve(): [] for path in args.binaries}
        for i in range(args.samples):
            for path in (reversed(samples) if i % 2 else samples):
                samples[path].append(run(root, path))
        print(f"{2 * args.files} MiB, medians over {args.samples} runs")
        for path, values in samples.items():
            duration, rss = map(statistics.median, zip(*values))
            print(f"{path}: {duration:.3f} s, {rss:.1f} MiB peak RSS")
