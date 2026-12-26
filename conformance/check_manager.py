"""Runs the manager with real instances and ends its processes at bad moments.

Only processes started here are ever killed: the manager by its handle, workers
and modules by the process numbers they report themselves over their sockets.
"""

import json
import os
import signal
import subprocess
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

import check_run
from check_run import TEMPLATE, Site, module_processes, states
from common import build_binary

ENDLESS = json.loads(json.dumps(TEMPLATE))
ENDLESS["defaults"]["meter"] = {"count": 0}


class Managed(Site):
    """A site with a running manager."""

    def __init__(self, directory):
        super().__init__(directory)
        self.manager = None

    def start_manager(self):
        command = [str(DOLLY), "--home", str(self.home), "manager"]
        self.manager = subprocess.Popen(command, stderr=subprocess.PIPE, text=True)
        line = self.manager.stderr.readline()
        assert "ready" in line, line

    def kill_manager(self):
        self.manager.kill()
        self.manager.wait()

    def ask(self, *arguments):
        return json.loads(self.dolly("instance", *arguments).stdout)

    def refused(self, *arguments):
        done = self.dolly("instance", *arguments, check=False)
        assert done.returncode == 1, done
        return done.stderr

    def create(self, name, template):
        file = self.root / f"{name}.json"
        file.write_text(json.dumps(template))
        return self.ask("create", name, file)

    def observed(self, name):
        return self.ask("status", name)["observed"]

    def until(self, name, condition, seconds=20):
        end = time.monotonic() + seconds
        while time.monotonic() < end:
            status = self.ask("status", name)
            if condition(status):
                return status
            time.sleep(0.03)
        raise AssertionError(f"{name} did not get there: {json.dumps(status, indent=1)}")

    def close(self):
        """Stops everything this site started, whatever happened before."""
        if self.manager.poll() is not None:
            self.start_manager()
        for instance in self.ask("list")["instances"]:
            self.dolly("instance", "stop", instance["name"], check=False)
        self.manager.send_signal(signal.SIGTERM)
        assert self.manager.wait(10) == 0


def position(status):
    return status["worker"]["levels"]["positions"]["H"]


def life(site):
    """Create, start, pause, change, stop. Repeated requests act once."""
    site.create("one", ENDLESS)
    site.create("two", TEMPLATE)
    assert "in use" in site.refused("create", "one", site.root / "one.json")
    first = site.ask("start", "one", "--op", "op-1")
    assert first["state"] == "applied", first
    site.ask("start", "two")
    running = site.ask("status", "one")
    assert running["observed"]["ready"] and running["wanted"] == "running"
    epoch, pid = running["observed"]["epoch"], running["observed"]["pid"]

    # The same request again returns the stored result and starts nothing.
    again = site.ask("start", "one", "--op", "op-1")
    assert again["result"] == first["result"], (first, again)
    assert site.observed("one")["epoch"] == epoch
    assert "OP_CONFLICT" in site.refused("stop", "one", "--op", "op-1")
    assert "STALE" in site.refused("stop", "one", "--seq", "1")

    # A second worker for the same directory is impossible.
    second = site.dolly("run", running["root"], "--quiet", check=False)
    assert second.returncode == 1 and "in use" in second.stderr, second

    # Pausing stops exchanges. The other instance is not affected.
    site.ask("pause", "one")
    before = position(site.ask("status", "one"))
    time.sleep(0.2)
    paused = site.ask("status", "one")
    assert position(paused) == before and paused["worker"]["paused"] == ["L", "R", "U", "V"]
    site.ask("resume", "one")
    site.until("one", lambda s: position(s) > before)

    # New parameters while running, prepared and carried out in two steps.
    changed = json.loads(json.dumps(ENDLESS))
    changed["modules"]["V"]["set"] = {"factor": 7}
    (site.root / "changed.json").write_text(json.dumps(changed))
    plan = site.ask("plan", "one", site.root / "changed.json")
    assert plan["proposal"]["modules"] == ["V"] and plan["proposal"]["connections"] is None
    site.ask("apply", "one", plan["plan"])
    assert "STALE" in site.refused("apply", "one", plan["plan"])
    status = site.until("one", lambda s: s["worker"]["modules"]["V"]["gen"] == 2)
    assert status["observed"]["epoch"] == epoch and status["worker"]["modules"]["U"]["gen"] == 1

    # Other connections need a stop and an explicit confirmation.
    changed["modules"]["W"] = {"package": "tally", "label": "W"}
    changed["hubs"]["H"]["to"].append("W.x")
    (site.root / "wider.json").write_text(json.dumps(changed))
    plan = site.ask("plan", "one", site.root / "wider.json")
    assert plan["proposal"]["added"] == ["W"], plan
    assert "NEEDS_STOP" in site.refused("apply", "one", plan["plan"])

    site.ask("restart-module", "one", "U")
    site.until("one", lambda s: s["worker"]["modules"]["U"]["gen"] == 2)
    site.ask("quarantine-module", "one", "U")
    site.until("one", lambda s: s["worker"]["modules"]["U"]["phase"] == "quarantined")
    assert "started as process" in "".join(site.ask("log", "one", "U")["lines"])

    assert site.ask("restart", "one")["state"] == "applied"
    replaced = site.observed("one")
    assert replaced["epoch"] != epoch and replaced["pid"] != pid
    assert site.ask("operation", "op-1")["state"] == "superseded"
    assert "stop" in site.refused("forget", "one")
    assert site.ask("stop", "one")["state"] == "applied"
    stopped = site.ask("status", "one")
    assert stopped["observed"] == {"state": "stopped"} and stopped["worker"] is None
    assert not module_processes(Path(stopped["root"]))
    site.ask("forget", "one")
    assert [i["name"] for i in site.ask("list")["instances"]] == ["two"]
    kinds = [e["kind"] for e in site.ask("events")["events"] if e["instance"] == "one"]
    assert kinds == ["registered", "start", "starting", "restart", "stopped", "starting", "stop",
                     "stopped", "forgotten"], kinds
    return "two instances through create, start, pause, plan, apply, restart, stop"


def lost_manager(site):
    """Instances do not notice when the manager dies, and are found again."""
    site.create("one", ENDLESS)
    site.ask("start", "one")
    before = site.ask("status", "one")
    second = subprocess.run(
        [DOLLY, "--home", site.home, "manager"], capture_output=True, text=True, timeout=20)
    assert second.returncode == 1 and "another manager" in second.stderr
    site.kill_manager()
    assert "not running" in site.refused("list")
    time.sleep(0.3)
    os.kill(before["observed"]["pid"], 0)
    site.start_manager()
    after = site.until("one", lambda s: (s["observed"] or {}).get("state") == "running")
    for key in ("epoch", "pid", "managed"):
        assert after["observed"][key] == before["observed"][key], (before, after)
    assert after["observed"]["managed"] and position(after) > position(before)

    # The manager dies directly after starting a worker. Whatever the worker
    # got to do, in the end there is exactly one, and it is the right one.
    for pause in (0, 0.002, 0.005, 0.01, 0.02, 0.05):
        site.ask("stop", "one")
        site.ask("start", "one", "--no-wait")
        time.sleep(pause)
        site.kill_manager()
        site.start_manager()
        site.until("one", lambda s: s["observed"].get("ready") and s["observed"]["managed"])
        root = Path(before["root"])
        # For each of four modules: bubblewrap outside and inside, and the program.
        assert len(module_processes(root)) == 12, module_processes(root)
    return "a killed manager leaves instances alone, also in the middle of a start"


def failing_worker(site):
    """A worker that dies is replaced, but not forever."""
    site.create("one", ENDLESS)
    site.ask("start", "one")
    started = time.monotonic()
    epochs = set()
    for failures in (1, 2, 3):
        seen = site.until("one", lambda s: s["observed"].get("ready"))["observed"]
        epochs.add(seen["epoch"])
        os.kill(seen["pid"], signal.SIGKILL)
        if failures < 3:
            site.until("one", lambda s: s["observed"].get("epoch") not in {None, *epochs})
    assert time.monotonic() - started < 60, "too slow to fall into one window"
    blocked = site.until("one", lambda s: s["blocked"])
    assert len(epochs) == 3 and blocked["blocked"] == "ended unexpectedly 3 times"
    time.sleep(1.2)
    assert site.observed("one") == {"state": "stopped"}
    # The block outlives the manager. Starting again is the decision to lift it.
    site.kill_manager()
    site.start_manager()
    time.sleep(1.2)
    assert site.ask("status", "one")["blocked"] and site.observed("one")["state"] == "stopped"
    assert site.ask("start", "one")["state"] == "applied"

    # The data was in use the whole time. Now let everything be counted.
    site.ask("stop", "one")
    root = Path(blocked["root"])
    quiet = json.loads(json.dumps(TEMPLATE))
    (site.root / "quiet.json").write_text(json.dumps(quiet))
    plan = site.ask("plan", "one", site.root / "quiet.json")
    site.ask("apply", "one", plan["plan"])
    left, right, upper, lower = states(site.settle(root))
    total = sum(range(2, left + 1, 2)) + sum(range(3, right + 1, 3))
    assert (upper, lower) == (2 * total, 5 * total)
    return "a worker killed three times is blocked, and no message is lost or doubled"


def foreground(site):
    """An instance run by hand is seen, but not taken over."""
    root = site.init("own", ENDLESS)
    host = subprocess.Popen(
        [DOLLY, "--home", site.home, "run", root], stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        text=True)
    while "ready" not in (line := host.stderr.readline()):
        assert line, "the host ended"
    site.ask("register", "own", root)
    assert "already registered" in site.refused("register", "other", root)
    seen = site.ask("status", "own")
    assert seen["wanted"] == "stopped" and seen["observed"]["managed"] is False
    site.ask("pause", "own")
    time.sleep(1.2)
    assert host.poll() is None, "the manager must not end it"
    host.send_signal(signal.SIGINT)
    host.communicate(timeout=20)
    assert host.returncode == 0
    site.until("own", lambda s: s["observed"] == {"state": "stopped"})
    time.sleep(1.2)
    assert site.observed("own") == {"state": "stopped"}, "and must not start it again"

    # Somebody holds the directory without answering: nothing is started.
    holder = subprocess.Popen(
        ["python3", "-c", "import fcntl, os, sys\n"
         "f = os.open(sys.argv[1], os.O_RDONLY)\nfcntl.flock(f, fcntl.LOCK_EX)\n"
         "print('held', flush=True)\nsys.stdin.read()", root],
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
    holder.stdout.readline()
    site.ask("start", "own", "--no-wait")
    time.sleep(1.2)
    assert site.observed("own")["state"] == "unresolved"
    holder.communicate("")
    site.until("own", lambda s: s["observed"].get("ready"))
    return "foreground runs are seen, unclear ones are left alone"


def run(part):
    with tempfile.TemporaryDirectory(prefix="dolly-check-") as directory:
        started = time.monotonic()
        site = Managed(directory)
        site.examples()
        site.start_manager()
        try:
            result = part(site)
        finally:
            site.close()
        print(f"ok  {result} ({time.monotonic() - started:.1f} s)", flush=True)


if __name__ == "__main__":
    DOLLY = check_run.DOLLY = build_binary("dolly-cli", "dolly")
    parts = [life, lost_manager, failing_worker, foreground]
    with ThreadPoolExecutor(len(parts)) as pool:
        for future in [pool.submit(run, part) for part in parts]:
            future.result()
