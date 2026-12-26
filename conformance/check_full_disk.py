"""Fills the file system under a running instance and makes room again.

The file system is a small one in memory. It is mounted in a name space of its
own, so that nothing else on this machine is affected. If that is not permitted
here, the check says that it was skipped.
"""

import json
import os
import signal
import struct
import subprocess
import sys
import tempfile
import time
from pathlib import Path

import check_run
from check_run import TEMPLATE, Site
from common import build_binary

ENDLESS = json.loads(json.dumps(TEMPLATE))
ENDLESS["defaults"]["meter"] = {"count": 0}
SPACE = 12 << 20


def ask(directory, op):
    """One request on the control socket of a worker."""
    import socket
    here = os.open(directory, os.O_PATH)
    with socket.socket(socket.AF_UNIX) as s:
        s.settimeout(10)
        s.connect(f"/proc/self/fd/{here}/worker.sock")
        os.close(here)
        body = json.dumps({"id": 1, "op": op, "p": {}}).encode()
        s.sendall(struct.pack(">I", len(body)) + body)
        stream = s.makefile("rb")
        return json.loads(stream.read(*struct.unpack(">I", stream.read(4))))["ok"]


def steps(root):
    status = ask(root / "run", "status")
    return sum(m["v"] for m in status["modules"].values()), status["counters"]


def fill(file):
    """Takes all space, down to the last byte."""
    for size in (1 << 20, 4096, 1):
        try:
            while True:
                os.write(file, b"x" * size)
        except OSError as e:
            assert e.errno == 28, e


def inside(place):
    """Runs in the name space with the small file system."""
    subprocess.run(["mount", "-t", "tmpfs", "-o", f"size={SPACE},mode=700", "small", place],
                   check=True)
    site = Site(place)
    site.examples()
    root = site.init("one", ENDLESS)
    command = [check_run.DOLLY, "--home", site.home, "run", root, "--quiet"]
    host = subprocess.Popen(command, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    try:
        for round in range(3):
            end = time.monotonic() + 20
            before = progress = None
            while time.monotonic() < end:
                assert host.poll() is None, host.stderr.read()
                try:
                    now, _ = steps(root)
                except (OSError, KeyError):
                    now = None
                before = before or now
                if now and now > before + 50:
                    progress = now
                    break
                time.sleep(0.05)
            assert progress, f"no progress in round {round}"
            filler = os.open(site.root / "filler", os.O_CREAT | os.O_WRONLY)
            failed = steps(root)[1]["failed"]
            while steps(root)[1]["failed"] == failed:
                fill(filler)
                assert host.poll() is None, "the host must wait for space, not end"
            full, _ = steps(root)
            time.sleep(0.5)
            later, _ = steps(root)
            os.close(filler)
            (site.root / "filler").unlink()
            print(f"round {round}: {full} steps when full, {later} half a second later")
        now, counters = steps(root)
        host.send_signal(signal.SIGINT)
        host.wait(20)
    finally:
        if host.poll() is None:
            host.kill()
    assert host.returncode == 0, host.stderr.read()

    # Stop the sources, let everything arrive, and count.
    quiet = site.root / "quiet.json"
    quiet.write_text(json.dumps(TEMPLATE))
    site.dolly("apply", root, quiet, "--base", 1)
    left, right, upper, lower = check_run.states(site.settle(root))
    total = sum(range(2, left + 1, 2)) + sum(range(3, right + 1, 3))
    assert (upper, lower) == (2 * total, 5 * total), (left, right, upper, lower)
    count = left // 2 + right // 3
    print(f"ok  full three times ({counters['failed']} refused writes), "
          f"{count} messages counted exactly once")


def main():
    if sys.argv[1:2] == ["--inside"]:
        place, check_run.DOLLY = sys.argv[2:]
        return inside(place)
    dolly = build_binary("dolly-cli", "dolly")
    separate = ["unshare", "--user", "--map-root-user", "--mount"]
    with tempfile.TemporaryDirectory(prefix="dolly-check-") as place:
        probe = subprocess.run([*separate, "mount", "-t", "tmpfs", "small", place],
                               capture_output=True, text=True)
        if probe.returncode:
            print(f"SKIPPED: no name space of its own is permitted here: {probe.stderr.strip()}")
            return 0
        done = subprocess.run([*separate, sys.executable, "-B", __file__, "--inside", place, dolly], timeout=120)
        return done.returncode


if __name__ == "__main__":
    sys.exit(main())
