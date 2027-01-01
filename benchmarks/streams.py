"""Compare large-object commands with Git on Unix. Pass one or more puregit builds."""
import argparse
import os
from pathlib import Path
import statistics
import subprocess
import sys
import tempfile
import time


def compare(root, args):
    env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
    env.update(HOME=str(root), XDG_CONFIG_HOME=str(root), GIT_CONFIG_NOSYSTEM="1",
               GIT_CONFIG_GLOBAL=os.devnull, LC_ALL="C")
    repo = root / "source"

    def git(*cmd, cwd=repo):
        return subprocess.check_output(["git", *cmd], cwd=cwd, env=env).strip().decode()

    git("init", "-q", repo, cwd=root)
    # Include NULs, avoid a large allocation in the parent, and use the
    # same compressible input for every program and storage layout.
    with (repo / "asset").open("wb") as f:
        for i in range(args.mib):
            chunk = (str(i).encode() + b"large object sample \0\n" * 3000)[:1 << 16]
            for _ in range(16):
                f.write(chunk)
    git("add", "asset")
    oid = git("rev-parse", ":asset")
    git("-c", "user.name=Bench", "-c", "user.email=bench@example.com",
        "commit", "-qm", "fixture")

    def measure(label, command, *, add=False, pack=False):
        for binary in ["git", *args.binaries]:
            times, peaks = [], []
            for sample in range(args.samples + 1):
                with tempfile.TemporaryDirectory(dir=root) as folder:
                    target = Path(folder)
                    cwd = repo
                    if add:
                        cwd = target
                        git("init", "-q", cwd=cwd)
                        os.link(repo / "asset", cwd / "asset")
                    # Write generated packs to disk so Git can verify them.
                    # All verification and fixture work is outside the timer.
                    with (target / "out.pack").open("wb") as out:
                        start = time.monotonic()
                        with subprocess.Popen([binary, *command], cwd=cwd, env=env,
                                              stdin=subprocess.DEVNULL,
                                              stdout=out if pack else subprocess.DEVNULL) as p:
                            _, status, usage = os.wait4(p.pid, 0)
                            p.returncode = os.waitstatus_to_exitcode(status)
                        elapsed = time.monotonic() - start
                    if p.returncode:
                        raise RuntimeError(f"{binary} failed on {label}")
                    if add:
                        assert git("rev-parse", ":asset", cwd=cwd) == oid
                        assert int(git("cat-file", "-s", oid, cwd=cwd)) == args.mib << 20
                        git("fsck", "--no-reflogs", oid, cwd=cwd)
                    if pack:
                        git("index-pack", "--strict", target / "out.pack")
                        git("verify-pack", target / "out.idx")
                    if sample:
                        times.append(elapsed)
                        peaks.append(usage.ru_maxrss / (1 << (20 if sys.platform == "darwin" else 10)))
            print(f"{label:20} {str(binary):35} {statistics.median(times)*1000:8.1f} ms "
                  f"{statistics.median(peaks):7.1f} MiB maxrss", flush=True)

    measure("add", ["add", "asset"], add=True)
    for layout in ["loose", "packed"]:
        if layout == "packed":
            git("repack", "-adq")
            git("prune-packed")
        measure(f"{layout} size", ["cat-file", "-s", oid])
        measure(f"{layout} contents", ["cat-file", "blob", oid])
    measure("pack-objects", ["pack-objects", "--stdout", "--all"], pack=True)
    source = next((repo / ".git/objects/pack").glob("*.pack"))
    measure("index-pack", ["index-pack", "-o", root / "check.idx", source])


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binaries", nargs="+", type=lambda s: Path(s).resolve())
    parser.add_argument("--mib", type=int, default=64)
    parser.add_argument("--samples", type=int, default=3)
    options = parser.parse_args()
    if min(options.mib, options.samples) < 1:
        parser.error("mib and samples must be positive")
    with tempfile.TemporaryDirectory(prefix="puregit-streams-") as directory:
        compare(Path(directory).resolve(), options)
