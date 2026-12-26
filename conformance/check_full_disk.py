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
SPACE = 24 << 20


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


def fill(path, leave):
    """Takes all space except for the given number of bytes."""
    space = os.statvfs(path.parent)
    with open(path, "wb") as file:
        os.posix_fallocate(file.fileno(), 0, space.f_bavail * space.f_frsize - leave)


def until(what, host, condition):
    end = time.monotonic() + 20
    while time.monotonic() < end:
        assert host.poll() is None, f"the host ended: {host.stderr.read()}"
        try:
            if result := condition():
                return result
        except (OSError, KeyError):
            pass  # It does not answer yet.
        time.sleep(0.02)
    raise AssertionError(f"{what}: not within 20 seconds")


def full_while_running(site, root, release):
    """The log of the database has to grow after a start, and cannot.

    An instance that has been running for a while would not notice: it uses the
    space of its log again and again."""
    filler = site.root / "filler"
    fill(filler, 1 << 20)
    command = [check_run.DOLLY, "--home", site.home, "run", root, "--quiet"]
    host = subprocess.Popen(command, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    try:
        until("a refused write", host, lambda: steps(root)[1]["failed"])
        before, _ = steps(root)
        if release:
            filler.unlink()
            until("progress", host, lambda: steps(root)[0] > before + 100)
        failed = steps(root)[1]["failed"]
        host.send_signal(signal.SIGINT)
        assert host.wait(20) == 0, host.stderr.read()
    finally:
        host.kill()
        host.communicate()
        filler.unlink(missing_ok=True)
    return failed


def inside(place):
    """Runs in the name space with the small file system."""
    subprocess.run(["mount", "-t", "tmpfs", "-o", f"size={SPACE},mode=700", "small", place],
                   check=True)
    site = Site(place)
    site.examples()
    root = site.init("one", ENDLESS)
    # The last one is stopped while there is still no space.
    failed = sum(full_while_running(site, root, release) for release in (True, True, False))

    # Stop the sources, let everything arrive, and count.
    quiet = site.root / "quiet.json"
    quiet.write_text(json.dumps(TEMPLATE))
    site.dolly("apply", root, quiet, "--base", 1)
    left, right, upper, lower = check_run.states(site.settle(root))
    total = sum(range(2, left + 1, 2)) + sum(range(3, right + 1, 3))
    assert (upper, lower) == (2 * total, 5 * total), (left, right, upper, lower)
    count = left // 2 + right // 3
    print(f"ok  full three times ({failed} refused writes), "
          f"{count} messages counted exactly once")


def main():
    if sys.argv[1:2] == ["--inside"]:
        place, check_run.DOLLY = sys.argv[2:]
        return inside(place)
    dolly = build_binary("dolly-cli", "dolly")
    # With process numbers of its own, so that nothing can be left running.
    separate = ["unshare", "--user", "--map-root-user", "--mount", "--pid", "--fork",
                "--kill-child", "--mount-proc"]
    with tempfile.TemporaryDirectory(prefix="dolly-check-") as place:
        probe = subprocess.run([*separate, "mount", "-t", "tmpfs", "small", place],
                               capture_output=True, text=True)
        if probe.returncode:
            print(f"SKIPPED: no name space of its own is permitted here: {probe.stderr.strip()}")
            return 0
        done = subprocess.run([*separate, sys.executable, "-B", __file__, "--inside", place, dolly], timeout=90)
        return done.returncode


if __name__ == "__main__":
    sys.exit(main())
