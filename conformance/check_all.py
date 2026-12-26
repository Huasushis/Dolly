"""Runs the local checks. The container checks and benchmarks run separately.

    python3 conformance/check_all.py            all checks
    python3 conformance/check_all.py --quick    fewer random cases
    python3 conformance/check_all.py --jobs 1   uses less memory and processor time

Building comes first. The checks then run in their own temporary directories, two
at a time unless `--jobs` says otherwise. Skipped cases and failures are shown.
"""

import argparse
import subprocess
import sys
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

from common import report

ROOT = Path(__file__).resolve().parent.parent

parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
parser.add_argument("--quick", action="store_true", help="fewer random cases")
parser.add_argument("--jobs", type=int, default=2, help="checks at the same time")


def check(name):
    return [sys.executable, "-B", str(ROOT / "conformance" / f"check_{name}.py")]


# One after the other: they share the build directory.
BUILDING = {
    "format": ["cargo", "fmt", "--all", "--check"],
    "lints": ["cargo", "clippy", "-q", "--workspace", "--all-targets", "--all-features", "--",
              "-D", "warnings"],
    "test programs": ["cargo", "test", "-q", "--workspace", "--all-features", "--no-run"],
    "programs": ["cargo", "build", "-q", "--workspace", "--bins", "--examples"],
}
# These have no time limits, so they may be slowed down by each other.
COMPUTING = {
    "test runners": [sys.executable, "-B", str(ROOT / "conformance/test_checks.py")],
    "unit and integration tests": ["cargo", "test", "-q", "--workspace", "--all-features"],
    "schedule against reference": check("schedule"),
    "graph against reference": check("graph"),
    "strict JSON against reference": check("strict_json"),
    "store against reference": check("store"),
    "documentation": check("docs"),
}
# Real processes with real time limits, so not together with the ones above.
RUNNING = {
    "instances": check("run"),
    "manager": check("manager"),
    "web console": check("web"),
    "confinement": check("confinement"),
    "full disk": check("full_disk"),
    "SDKs and examples": check("sdk"),
    "ports": check("ports"),
}


def run(name, command):
    started = time.monotonic()
    done = subprocess.run(command, cwd=ROOT, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                          text=True, errors="replace")
    result = "ok     " if done.returncode == 0 else "FAILED "
    # One program may run several checks and skip only the last one.
    lines = [line for line in done.stdout.splitlines() if line]
    skipped = [line for line in lines if line.startswith("SKIPPED")]
    if done.returncode == 0 and skipped:
        result = "skipped" if len(skipped) == len(lines) else "partial"
        report("warning", name, "\n".join(skipped))
    print(f"{result} {name} ({time.monotonic() - started:.1f} s)", flush=True)
    if done.returncode:
        print(done.stdout)
        report("error", name, done.stdout)
    elif skipped:
        print("\n".join(skipped), flush=True)
    elif name.endswith("against reference"):
        # Keep the actual sample counts next to the result in local and CI logs.
        print(done.stdout.rstrip(), flush=True)
    return done.returncode == 0


def main():
    options = parser.parse_args()
    print("Quick checks" if options.quick else "Full checks", flush=True)
    computing = dict(COMPUTING)
    if options.quick:
        computing["store against reference"] = check("store") + ["100"]
    if not all(run(*step) for step in BUILDING.items()):
        return 1
    good = True
    for group in (computing, RUNNING):
        with ThreadPoolExecutor(options.jobs) as pool:
            good &= all(list(pool.map(lambda step: run(*step), group.items())))
    return 0 if good else 1


if __name__ == "__main__":
    sys.exit(main())
