"""Shared helpers for the comparison scripts."""
import os
import subprocess
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent
sys.path.insert(0, str(HERE / "reference"))
if not __debug__:
    raise SystemExit("run without -O: the checks are assertions")


def cargo():
    return os.environ.get("CARGO", "cargo")


def run_example(crate, example, lines):
    """Feeds text lines to a Rust example and returns its output lines."""
    done = subprocess.run(
        [cargo(), "run", "--quiet", "--release", "-p", crate, "--example", example],
        input="\n".join(lines) + "\n", text=True, encoding="utf-8",
        stdout=subprocess.PIPE, cwd=ROOT, check=True)
    return done.stdout.split("\n")[:-1]
