"""Compare sparse changes in wide trees. Run with one or more puregit binaries."""
import argparse
import os
from pathlib import Path
import statistics
import subprocess
import tempfile
import time


def compare(repo, args):
    def git(*cmd, data=b""):
        return subprocess.check_output(["git", *cmd], cwd=repo, input=data).strip()

    git("init", "-q")
    blob = git("hash-object", "-w", "--stdin", data=b"one")
    replacement = git("hash-object", "-w", "--stdin", data=b"two")

    def tree(change):
        lines = (b"100644 blob %s\tfile-%09d\n" % (
            replacement if i == change else blob, i) for i in range(args.files))
        # Avoid a large parent allocation. A child can inherit the
        # launching process's resident memory before exec.
        with tempfile.TemporaryFile() as entries:
            entries.writelines(lines)
            entries.seek(0)
            return subprocess.check_output(
                ["git", "mktree"], cwd=repo, stdin=entries).strip().decode()

    old, new = tree(None), tree(args.files // 2)
    cmd = ["diff-tree", "-r", "--no-renames", "--name-status", old, new]
    expected = git(*cmd)
    assert expected == b"M\tfile-%09d" % (args.files // 2)
    for binary in ["git", *args.binaries]:
        times, peaks = [], []
        for sample in range(args.samples + 1):
            start = time.monotonic()
            with subprocess.Popen([binary, *cmd], cwd=repo, stdout=subprocess.PIPE) as p:
                output = p.stdout.read()
                _, status, usage = os.wait4(p.pid, 0)
                p.returncode = os.waitstatus_to_exitcode(status)
            elapsed = time.monotonic() - start
            if p.returncode or output.strip() != expected:
                raise RuntimeError(f"{binary} produced unexpected output {output[:200]!r}")
            if sample:
                times.append(elapsed)
                peaks.append(usage.ru_maxrss)
        print(f"{binary}  {statistics.median(times):.4f} s  "
              f"{statistics.median(peaks):.0f} maxrss (native units)")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binaries", nargs="+", type=lambda s: Path(s).resolve())
    parser.add_argument("--files", type=int, default=100000)
    parser.add_argument("--samples", type=int, default=5)
    options = parser.parse_args()
    with tempfile.TemporaryDirectory() as folder:
        compare(folder, options)
