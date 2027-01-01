"""Compare a release binary with Git on the same synthetic packed repository.

Run from the checkout after cargo build --release. All data stays in a
temporary directory. Set TMPDIR to select the filesystem being measured.
"""

import argparse
import os
from pathlib import Path
import shutil
import statistics
import subprocess
import tempfile
import time


def run(cwd, *args, capture=False, data=None):
    return subprocess.run(args, cwd=cwd, check=True, input=data,
                          stdout=subprocess.PIPE if capture else subprocess.DEVNULL,
                          env=ENV).stdout


def fixture(root, files, commits):
    repo = root / "source"
    run(root, "git", "init", "-q", "-b", "main", repo)
    # Populate history without including file creation in the measurements.
    data = bytearray()
    for rev in range(commits):
        message = f"revision {rev}\n".encode()
        data.extend(f"commit refs/heads/main\ncommitter Bench <bench@example.org> {1700000000+rev} +0000\ndata {len(message)}\n".encode())
        data.extend(message)
        for i in range(files) if rev == 0 else [rev % files]:
            body = f"file {i}\nrevision {rev}\n".encode()
            data.extend(f"M 100644 inline group-{i // 100:04d}/file-{i:06d}\ndata {len(body)}\n".encode())
            data.extend(body)
        data.extend(b"\n")
    run(repo, "git", "fast-import", "--quiet", data=data)
    run(repo, "git", "reset", "--hard", "-q")
    for branch in ["side", "main"]:
        run(repo, "git", "checkout", "-q", *(["-b"] if branch == "side" else []), branch)
        (repo / branch).write_text(branch)
        run(repo, "git", "add", branch)
        run(repo, "git", "commit", "-qm", branch)
    run(repo, "git", "repack", "-adq")
    return repo


def measure(root, source, program, samples):
    commands = {
        "clone": ("clone", "-q", source, "copy"),
        "status": ("status", "--porcelain"),
        "log": ("log", "--oneline"),
        "diff": ("diff", "main", "origin/side", "--"),
        "merge": ("merge", "--no-edit", "origin/side"),
    }
    results = {name: [] for name in commands}
    target = root / "copy"
    for _ in range(samples):
        for name, args in commands.items():
            here = root if name == "clone" else target
            start = time.perf_counter()
            run(here, program, *args)
            results[name].append(time.perf_counter() - start)
        # Validate each merge and checkout outside the timing interval.
        assert run(target, "git", "status", "--porcelain", capture=True) == b""
        assert (target / "side").read_text() == "side"
        assert (target / "main").read_text() == "main"
        assert len(run(target, "git", "rev-list", "--parents", "-1", "HEAD", capture=True).split()) == 3
        shutil.rmtree(target)
    return {name: statistics.median(timings) for name, timings in results.items()}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=Path("target/release/puregit"))
    parser.add_argument("--files", type=int, default=35000)
    parser.add_argument("--commits", type=int, default=250)
    parser.add_argument("--samples", type=int, default=3)
    args = parser.parse_args()
    if min(args.files, args.commits, args.samples) < 1:
        parser.error("files, commits and samples must be positive")
    with tempfile.TemporaryDirectory(prefix="puregit-bench-") as temp:
        root = Path(temp).resolve()
        ENV = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
        ENV.update(HOME=temp, XDG_CONFIG_HOME=temp, GIT_CONFIG_NOSYSTEM="1",
                   GIT_CONFIG_GLOBAL=os.devnull, GIT_AUTHOR_NAME="Bench",
                   GIT_COMMITTER_NAME="Bench", GIT_AUTHOR_EMAIL="bench@example.org",
                   GIT_COMMITTER_EMAIL="bench@example.org", LC_ALL="C")
        repo = fixture(root, args.files, args.commits)
        print(f"Median of {args.samples} runs with {args.files} files and {args.commits} base commits\n", flush=True)
        git = measure(root, repo, "git", args.samples)
        pure = measure(root, repo, args.binary.resolve(), args.samples)
        print("| Command | Git (ms) | puregit (ms) | puregit / Git |")
        print("| --- | ---: | ---: | ---: |")
        for name in git:
            print(f"| {name} | {1000*git[name]:.1f} | {1000*pure[name]:.1f} | {pure[name]/git[name]:.2f} |")
