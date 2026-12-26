"""Runs the manager with real instances and ends its processes at bad moments.

Everything is done twice: with workers that are services of systemd, and with
workers that are children of the manager.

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
from common import ROOT, build_binary

ENDLESS = json.loads(json.dumps(TEMPLATE))
ENDLESS["defaults"]["meter"] = {"count": 0}


class Managed(Site):
    """A site with a running manager."""

    def __init__(self, directory, start_with):
        super().__init__(directory)
        self.manager = None
        self.home.mkdir(exist_ok=True)
        settings = {"format": 1, "startWith": start_with}
        (self.home / "manager.json").write_text(json.dumps(settings))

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

    def shown(self, *arguments):
        """What people see instead of JSON."""
        command = [str(DOLLY), "--home", str(self.home), "instance", *map(str, arguments)]
        return subprocess.run(command, capture_output=True, text=True, timeout=60, check=True).stdout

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

    # Other connections while running, after an explicit confirmation. The
    # modules that are not concerned keep their processes.
    def apply(template, *flags):
        file = site.root / "next.json"
        file.write_text(json.dumps(template))
        plan = site.ask("plan", "one", file)
        return plan, lambda *more: site.dolly(
            "instance", "apply", "one", plan["plan"], *flags, *more, check=False)

    wider = json.loads(json.dumps(changed))
    wider["modules"]["W"] = {"package": "tally", "label": "W"}
    wider["hubs"]["H"]["to"].append("W.x")
    plan, carry_out = apply(wider)
    assert plan["proposal"]["added"] == ["W"], plan
    assert "NEEDS_CONFIRMATION" in carry_out().stderr
    done = carry_out("--connections")
    assert done.returncode == 0, done
    status = site.until("one", lambda s: s["worker"]["levels"]["positions"]["H"] > position(status) + 5
                        and s["worker"]["modules"]["W"]["v"] > 5)
    assert status["observed"]["epoch"] == epoch and status["worker"]["modules"]["U"]["gen"] == 1

    # A receiver that does not work any more holds up everybody, and its
    # messages are not thrown away without being asked to.
    site.ask("quarantine-module", "one", "W")
    site.until("one", lambda s: s["worker"]["modules"]["W"]["phase"] == "quarantined")
    _, carry_out = apply(changed, "--connections")
    held_up = carry_out("--within", "1")
    assert held_up.returncode == 1 and "NOT_DRAINED" in held_up.stderr, held_up
    done = json.loads(carry_out("--discard").stdout)
    assert done["result"]["discarded"] > 0, done
    before = position(site.ask("status", "one"))
    status = site.until("one", lambda s: position(s) > before + 5)
    assert "W" not in status["worker"]["modules"] and status["observed"]["epoch"] == epoch

    generation = status["worker"]["modules"]["U"]["gen"]
    site.ask("restart-module", "one", "U")
    site.until("one", lambda s: s["worker"]["modules"]["U"]["gen"] == generation + 1)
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
    refused = ["apply", "refused"]
    expected = ["create", "create", "refused", "start", "starting", "pause", "resume", "apply",
                *refused, *refused, "apply", "quarantine-module", *refused, "apply",
                "restart-module", "quarantine-module", "restart", "stopped", "starting",
                "forget", "refused", "stop", "stopped", "forget"]
    assert kinds == expected, kinds
    return "two instances through create, start, pause, plan, apply, restart, stop"


def looking(site):
    """Everything that can be seen, for a running and for a stopped instance."""
    component = json.loads((ROOT / "examples/templates/two-counters.json").read_text())
    component["defaults"] = {"meter": {"count": 20}}
    site.create("one", component)
    everything = {"A-Meter", "A-Sum", "B-Meter", "B-Sum", "All"}
    for state in ("stopped", "running"):
        if state == "running":
            site.ask("start", "one")
            site.until("one", lambda s: s["worker"]["modules"]["All"]["v"] == 40)
        graph = site.ask("graph", "one")
        assert set(graph["modules"]) == everything and graph["hubs"]["all"]["to"] == ["All.x"]
        assert site.ask("configuration", "one")["template"]["copies"].keys() == {"A", "B"}
        assert [c["cfg"] for c in site.ask("history", "one")["configurations"]] == [1]
        assert set(site.ask("actions", "one")["offered"]) == everything
        text = site.shown("metrics", "one")
        assert site.shown("metrics") == text or state == "running"
        if state == "running":
            assert 'dolly_module_steps_total{instance="one",module="All"} 40' in text, text
            total = site.ask("status", "one")["worker"]["modules"]["All"]["metrics"]["sum"]
            assert total["value"] > 0 and total["summary"] == "Sum so far", total
            line = 'dolly_module_metric{instance="one",metric="sum",module="All"} '
            assert f"{line}{total['value']:g}" in text, text
            assert all(r["formats"] == "all" for r in graph["readable"]) and graph["formats"]
        else:
            assert 'dolly_instance_ready{instance="one"} 0' in text, text
    status = site.shown("status", "one")
    assert "idle" in status and "(Sum so far)" in status, status

    # Another template, and back to the first one by its version.
    component["copies"]["B"]["set"]["Meter"]["step"] = 100
    (site.root / "faster.json").write_text(json.dumps(component))
    shown = site.shown("plan", "one", site.root / "faster.json")
    assert "Modules that get a new process: B-Meter" in shown, shown
    plan = site.ask("plan", "one", site.root / "faster.json")
    assert plan["expiresAt"] > time.time() and not plan["needsConfirmation"]
    site.ask("apply", "one", plan["plan"])
    back = site.ask("plan", "one", "--version", "1")
    assert back["template"]["copies"]["B"]["set"] == {"Meter": {"step": 10}}
    site.ask("apply", "one", back["plan"])
    versions = site.ask("history", "one")["configurations"]
    assert [c["cfg"] for c in versions] == [3, 2, 1], versions
    assert "NOT_FOUND" in site.refused("plan", "one", "--version", "9")

    # A mistake is explained, and the loops are named.
    loop = {"format": 1, "label": "Loop", "modules": {"T": {"package": "tally", "label": "T"}},
            "hubs": {"H": {"from": ["T.sum"], "to": ["T.x"], "capacity": 1}}}
    (site.root / "loop.json").write_text(json.dumps(loop))
    assert "T form a loop" in site.refused("validate", site.root / "loop.json")
    names = {p["name"] for p in site.ask("packages")["packages"]}
    assert {"meter", "tally"} <= names, names

    # Whoever watches hears of every change.
    command = [str(DOLLY), "--home", str(site.home), "instance", "watch"]
    watching = subprocess.Popen(command, stdout=subprocess.PIPE, text=True)
    try:
        assert "NAME" not in watching.stdout.readline()
        site.ask("stop", "one")
        seen = [watching.stdout.readline().split()[:3]]
        while seen[-1] != ["one", "stopped", "stopped"]:
            seen.append(watching.stdout.readline().split()[:3])
    finally:
        watching.kill()
        watching.communicate()
    return "everything can be seen, stopped or running; back to an earlier version"


def rewiring(site):
    """A reader comes and goes again and again while messages never stop."""
    with_reader = json.loads(json.dumps(ENDLESS))
    with_reader["modules"]["W"] = {"package": "tally", "label": "Guest"}
    with_reader["hubs"]["H"]["to"].append("W.x")
    files = []
    for name, template in (("with", with_reader), ("without", ENDLESS)):
        files.append(site.root / f"{name}.json")
        files[-1].write_text(json.dumps(template))
    site.create("one", ENDLESS)
    site.ask("start", "one")
    pid = site.observed("one")["pid"]
    for _ in range(10):
        for file in files:
            plan = site.ask("plan", "one", file)
            site.ask("apply", "one", plan["plan"], "--connections")
    status = site.ask("status", "one")
    assert status["observed"]["cfg"] == 21 and status["observed"]["pid"] == pid
    # Nobody else noticed: the same processes, and every message counted once.
    modules = status["worker"]["modules"]
    assert [modules[m]["gen"] for m in "LR"] == [1, 1], modules
    site.ask("pause", "one", "--module", "L", "--module", "R")
    site.until("one", lambda s: not any(
        q["items"] for kind in ("hubs", "inputs") for q in s["worker"]["levels"][kind].values()))
    # Paused, so what is still in the outputs was sent, but not published.
    status = site.ask("status", "one")["worker"]
    sent = sum(status["modules"][m]["v"] for m in "LR")
    unpublished = sum(q["items"] for q in status["levels"]["outputs"].values())
    assert status["modules"]["U"]["v"] == status["levels"]["positions"]["H"] == sent - unpublished, status
    return "connections change 20 times while messages flow, and each one is counted once"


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


def systemctl(*arguments):
    done = subprocess.run(["systemctl", "--user", *arguments], capture_output=True, text=True)
    return done.stdout.strip()


def in_service(site):
    """What systemd contributes: the worker's group of processes, and a manager
    that starts when somebody needs it."""
    created = site.create("one", ENDLESS)["result"]
    unit = f"dolly-{created['iid']}.service"
    site.ask("start", "one")
    group = Path("/sys/fs/cgroup" + systemctl("show", "--value", "-p", "ControlGroup", unit))
    assert group.name == unit and group.parent.name == "dolly.slice", group
    root = Path(created["root"])
    members = {name: set(map(int, (group / name / "cgroup.procs").read_text().split()))
               for name in ("worker", "module-L", "module-R", "module-U", "module-V")}
    assert members.pop("worker") == {site.observed("one")["pid"]}
    assert set().union(*members.values()) == set(module_processes(root)), members

    # Systemd ends the instance in order, for example when the machine is shut
    # down. The manager then brings about again what was asked for.
    epoch = site.observed("one")["epoch"]
    systemctl("stop", unit)
    assert "stopped\n" in (root / "state/logs/worker.log").read_text()
    site.until("one", lambda s: s["observed"].get("ready") and s["observed"]["epoch"] != epoch)
    site.ask("stop", "one")
    assert not group.exists()

    # Limits are kept by the kernel, as far as the system lets users set them.
    # Two processes more than the limit, because bubblewrap needs them.
    deployment = {"format": 1, "limits": {"L": {"processes": 5, "memoryMb": 200}}}
    (site.root / "limits.json").write_text(json.dumps(deployment))
    site.ask("deploy", "one", site.root / "limits.json")
    site.ask("start", "one")
    available = (group / "cgroup.controllers").read_text().split()
    for controller, file, value in (("pids", "pids.max", "7"),
                                    ("memory", "memory.max", str(200 << 20))):
        if controller in available:
            assert (group / "module-L" / file).read_text().strip() == value
    site.ask("stop", "one")
    deployment["limits"]["L"] = {"cpuPercent": 50}
    (site.root / "limits.json").write_text(json.dumps(deployment))
    site.ask("deploy", "one", site.root / "limits.json")
    if "cpu" in available:
        site.ask("start", "one")
        assert (group / "module-L/cpu.max").read_text().split() == ["50000", "100000"]
        site.ask("stop", "one")
    else:
        assert "unexpectedly" in site.refused("start", "one")
        assert "cpuPercent cannot be enforced" in (root / "state/logs/worker.log").read_text()
    site.ask("deploy", "one")

    # The manager as a service that is started by the first request.
    site.manager.send_signal(signal.SIGTERM)
    assert site.manager.wait(10) == 0
    name = f"dolly-check-{os.getpid()}"
    socket = site.home / "manager/manager.sock"
    subprocess.run(
        ["systemd-run", "--user", "--quiet", "--collect", f"--unit={name}",
         f"--socket-property=ListenStream={socket}", "--socket-property=SocketMode=0600",
         f"--setenv=PATH={os.environ['PATH']}",
         DOLLY, "--home", site.home, "manager"], check=True)
    try:
        assert systemctl("is-active", f"{name}.service") == "inactive"
        assert site.ask("start", "one")["state"] == "applied"
        systemctl("stop", f"{name}.service")
        assert site.observed("one")["ready"], "a new manager answers, the instance kept running"
        site.ask("stop", "one")
    finally:
        systemctl("stop", f"{name}.socket", f"{name}.service")
    site.start_manager()
    kept = ", ".join(available) or "none"
    return f"processes grouped, stopped in order, limited by the kernel ({kept}), manager on demand"


def run(part, start_with):
    with tempfile.TemporaryDirectory(prefix="dolly-check-") as directory:
        started = time.monotonic()
        site = Managed(directory, start_with)
        site.examples()
        site.start_manager()
        try:
            result = part(site)
        finally:
            site.close()
        print(f"ok  {start_with}: {result} ({time.monotonic() - started:.1f} s)", flush=True)


if __name__ == "__main__":
    DOLLY = check_run.DOLLY = build_binary("dolly-cli", "dolly")
    parts = [life, looking, rewiring, lost_manager, failing_worker, foreground]
    runs = [(part, "processes") for part in parts]
    if systemctl("show", "--value", "-p", "ControlGroup"):
        runs += [(part, "systemd") for part in (*parts, in_service)]
    else:
        print("SKIPPED workers as services: this user has no running systemd", flush=True)
    with ThreadPoolExecutor(len(parts)) as pool:
        for future in [pool.submit(run, *run_with) for run_with in runs]:
            future.result()
