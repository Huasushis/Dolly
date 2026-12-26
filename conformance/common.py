"""Shared helpers for the comparison scripts."""
import contextlib
import json
import os
import subprocess
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent
sys.path.insert(0, str(HERE / "reference"))
import graph as model  # noqa: E402  (needs the path above)

if not __debug__:
    raise SystemExit("run without -O: the checks are assertions")


def cargo():
    return os.environ.get("CARGO", "cargo")


def run_example(crate, example, lines, *arguments):
    """Feeds text lines to a Rust example and returns its output lines."""
    done = subprocess.run(
        [cargo(), "run", "--quiet", "--release", "-p", crate, "--example", example, "--", *arguments],
        input="\n".join(lines) + "\n", text=True, encoding="utf-8",
        stdout=subprocess.PIPE, cwd=ROOT, check=True)
    return done.stdout.split("\n")[:-1]


def build_binary(crate, name):
    """Builds a program and returns its path."""
    built = subprocess.run(
        [cargo(), "build", "--quiet", "--message-format=json", "-p", crate, "--bin", name],
        stdout=subprocess.PIPE, text=True, cwd=ROOT, check=True)
    messages = [json.loads(line) for line in built.stdout.splitlines()]
    return Path(next(m["executable"] for m in messages if m.get("executable")))


def random_graph(rng):
    names = [f"I{k}" for k in range(rng.randint(1, 7))]
    ports = {i: {"in": ["p", "q"][:rng.randint(0, 2)], "out": ["x", "y"][:rng.randint(0, 2)]}
             for i in names}
    outs = [f"{i}.{p}" for i in names for p in ports[i]["out"]]
    ins = [f"{i}.{p}" for i in names for p in ports[i]["in"]]
    hubs = {}
    if outs and ins:
        for h in range(rng.randint(0, 6)):
            hubs[f"H{h}"] = {"from": rng.sample(outs, rng.randint(1, min(3, len(outs)))),
                             "to": rng.sample(ins, rng.randint(1, min(3, len(ins)))),
                             "capacity": rng.randint(1, 4)}
    g = {"rev": 1, "ports": ports, "hubs": hubs, "feedback": []}
    edges = {i: set() for i in names}
    for h in hubs.values():
        for u in h["from"]:
            edges[u.split(".")[0]].update(v.split(".")[0] for v in h["to"])
    # The model returns a set. Its iteration order depends on the Python
    # process, so sort before assigning budgets or removing a permission.
    g["feedback"] = [{"members": list(c), "budget": rng.randint(1, 9)}
                     for c in sorted(model.components(edges))]
    if rng.random() < .15 and g["feedback"]:
        g["feedback"].pop()
    if rng.random() < .1:
        g["feedback"].append({"members": rng.sample(names, 1), "budget": 1})
    return g


def report(kind, name, output):
    """Shows the end of the output on the summary page of GitHub Actions, which
    can be read without signing in."""
    if os.environ.get("GITHUB_ACTIONS"):
        text = output[-3000:].replace("%", "%25").replace("\r", "").replace("\n", "%0A")
        print(f"::{kind} title={name}::{text}", flush=True)


@contextlib.contextmanager
def service_directory():
    """Unix sockets have to live under dolly-services. Remove only what we created."""
    parent = Path(f"/run/user/{os.getuid()}/dolly-services")
    try:
        parent.mkdir(mode=0o700)
        created = True
    except FileExistsError:
        if parent.is_symlink() or not parent.is_dir():
            raise
        created = False
    try:
        with tempfile.TemporaryDirectory(prefix="check-", dir=parent) as directory:
            yield Path(directory)
    finally:
        if created:
            with contextlib.suppress(OSError):
                parent.rmdir()
