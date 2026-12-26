"""Fills the file system under a running instance and makes room again.

The file system is a small one in memory. It is mounted in a name space of its
own, so that nothing else on this machine is affected. If that is not permitted
here, the check says that it was skipped.
"""

import errno
import json
import os
import signal
import sqlite3
import struct
import subprocess
import sys
import tempfile
import time
from contextlib import closing, contextmanager
from pathlib import Path

import check_run
from check_run import TEMPLATE, Site
from common import build_binary

ENDLESS = json.loads(json.dumps(TEMPLATE))
ENDLESS["defaults"]["meter"] = {"count": 0}
AT_START = 24 << 20
WHILE_RUNNING = 12 << 20


def mount(place, size):
    return ["mount", "-t", "tmpfs", "-o", f"size={size},mode=700,nodev,nosuid", "dolly-disk", place]


def check_volume(place, size):
    """Never allocate on a parent file system, even when it too is a tmpfs."""
    device = place.stat().st_dev
    number = f"{os.major(device)}:{os.minor(device)}"
    mounts = Path("/proc/self/mountinfo").read_text().splitlines()
    space = os.statvfs(place)
    if (size not in (AT_START, WHILE_RUNNING) or not place.is_mount()
            or device == place.parent.stat().st_dev or space.f_blocks * space.f_frsize != size
            or not any(row.split()[2] == number and " - tmpfs dolly-disk " in row for row in mounts)):
        raise RuntimeError(f"{place} is not the private test file system")
    return device


def ask(directory, op):
    """One request on the control socket of a worker."""
    import socket
    with socket.socket(socket.AF_UNIX) as s:
        s.settimeout(10)
        here = os.open(directory, os.O_PATH)
        try:
            s.connect(f"/proc/self/fd/{here}/worker.sock")
        finally:
            os.close(here)
        body = json.dumps({"id": 1, "op": op, "p": {}}).encode()
        s.sendall(struct.pack(">I", len(body)) + body)
        with s.makefile("rb") as stream:
            return json.loads(stream.read(*struct.unpack(">I", stream.read(4))))["ok"]


def steps(root):
    status = ask(root / "run", "status")
    return sum(m["v"] for m in status["modules"].values()), status["counters"]


def fill(path, size, leave):
    """Takes all space except for the given number of bytes."""
    device = check_volume(path.parent, size)
    with path.open("xb", buffering=0) as file:
        if os.fstat(file.fileno()).st_dev != device:
            raise RuntimeError("the filler is on a different file system")
        if leave:
            space = os.fstatvfs(file.fileno())
            os.posix_fallocate(file.fileno(), 0, space.f_bavail * space.f_frsize - leave)
            space = os.fstatvfs(file.fileno())
            assert space.f_bavail * space.f_frsize == leave
            return
        # The running worker may allocate blocks at the same time as this file.
        block = bytes(1 << 20)
        for _ in range(size // len(block) + 1):
            try:
                file.write(block)
            except OSError as e:
                if e.errno != errno.ENOSPC:
                    raise
                break
        try:
            file.write(b"x")
        except OSError as e:
            if e.errno != errno.ENOSPC:
                raise
            assert os.fstatvfs(file.fileno()).f_bavail == 0
            return
        raise AssertionError("a one-byte write succeeded after filling the volume")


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


@contextmanager
def running(site, root):
    command = [check_run.DOLLY, "--home", site.home, "run", root, "--quiet"]
    host = subprocess.Popen(command, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    try:
        yield host
        host.send_signal(signal.SIGINT)
        assert host.wait(20) == 0, host.stderr.read()
    finally:
        if host.poll() is None:
            host.kill()
        host.communicate()
        (site.root / "filler").unlink(missing_ok=True)


def full_at_start(site, root, release):
    """Leave one MiB before starting the worker so its new log runs out of space."""
    filler = site.root / "filler"
    fill(filler, AT_START, 1 << 20)
    with running(site, root) as host:
        until("a refused write", host, lambda: steps(root)[1]["failed"])
        before, _ = steps(root)
        if release:
            filler.unlink()
            until("progress", host, lambda: steps(root)[0] > before + 100)
        return steps(root)[1]["failed"]


def full_while_running(site, root):
    """Run out of space three times and recover without restarting the worker."""
    filler = site.root / "filler"
    with running(site, root) as host:
        before = 0
        for number in range(1, 4):
            until("normal processing", host, lambda: steps(root)[0] > before + 50)
            # An old read snapshot keeps SQLite from reusing the beginning of
            # the log. Even a worker with a large log will have to extend it.
            database = (root / "state/local.db").as_uri() + "?mode=ro"
            with closing(sqlite3.connect(database, uri=True)) as reader:
                reader.execute("BEGIN")
                reader.execute("SELECT version FROM module").fetchall()
                failed = steps(root)[1]["failed"]
                fill(filler, WHILE_RUNNING, 0)
                until("a new refused write", host, lambda: steps(root)[1]["failed"] > failed)
                full, _ = steps(root)
                time.sleep(0.5)
                before, _ = steps(root)
                assert os.statvfs(site.root).f_bavail == 0
            filler.unlink()
            until("recovery", host, lambda: steps(root)[0] > before + 100)
            after, counters = steps(root)
            modules = ask(root / "run", "status")["modules"]
            assert all(m["gen"] == 1 for m in modules.values()), modules
            print(f"round {number}: no space, one byte refused, "
                  f"steps {full} then {before} while full, {after} after release", flush=True)
            before = after
        return counters["failed"]


def inside(place, size, parent):
    """Runs in the name space with the small file system."""
    if (os.getpid() != 1 or os.readlink("/proc/self/ns/mnt") == parent
            or size not in (AT_START, WHILE_RUNNING) or place.is_mount() or any(place.iterdir())):
        raise RuntimeError("a private mount namespace and an empty temporary directory are required")
    subprocess.run(mount(place, size), check=True)
    check_volume(place, size)
    site = Site(place)
    site.examples()
    root = site.init("one", ENDLESS)
    if size == AT_START:
        # The last one is stopped while there is still no space.
        failed = sum(full_at_start(site, root, release) for release in (True, True, False))
    else:
        failed = full_while_running(site, root)

    # Stop the sources, let everything arrive, and count.
    quiet = site.root / "quiet.json"
    quiet.write_text(json.dumps(TEMPLATE))
    site.dolly("apply", root, quiet, "--base", 1)
    count = check_run.check_totals(site.settle(root))
    when = "1 MiB free at startup" if size == AT_START else "filled while running"
    print(f"ok  {size >> 20} MiB, {when}, three rounds ({failed} refused writes), "
          f"both totals and counts agree for {count} messages")


def main():
    if sys.argv[1:2] == ["--inside"]:
        place, check_run.DOLLY, size, parent = sys.argv[2:]
        return inside(Path(place), int(size), parent)
    dolly = build_binary("dolly-cli", "dolly")
    # With process numbers of its own, so that nothing can be left running.
    separate = ["unshare", "--user", "--map-root-user", "--mount", "--propagation", "private",
                "--pid", "--fork", "--kill-child", "--mount-proc"]
    with tempfile.TemporaryDirectory(prefix="dolly-check-") as place:
        probe = subprocess.run([*separate, *mount(place, WHILE_RUNNING)],
                               capture_output=True, text=True)
        if probe.returncode:
            print(f"SKIPPED: no name space of its own is permitted here: {probe.stderr.strip()}")
            return 0
        parent = os.readlink("/proc/self/ns/mnt")
        for size in (AT_START, WHILE_RUNNING):
            args = [sys.executable, "-B", __file__, "--inside", place, dolly, str(size), parent]
            done = subprocess.run([*separate, *args], timeout=90)
            if done.returncode:
                return done.returncode
    return 0


if __name__ == "__main__":
    sys.exit(main())
