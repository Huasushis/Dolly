"""Runs the manager with real instances and ends its processes at bad moments.

Everything is done twice: with workers that are services of systemd, and with
workers that are children of the manager.

Only processes started here are ever killed: the manager by its handle, workers
and modules by the process numbers they report themselves over their sockets.
"""

import json
import os
import shutil
import signal
import sqlite3
import subprocess
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

import check_run
from check_run import TEMPLATE, Site, module_processes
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


def retries(site):
    """A retry keeps the original outcome. An old plan cannot undo a newer decision."""
    iid = site.create("one", TEMPLATE)["result"]["iid"]
    assert site.ask("events", iid) == site.ask("events", "one")
    pause = ("pause", "one", "--op", "first-pause")
    first = site.refused(*pause)
    assert "NOT_RUNNING" in first and site.refused(*pause) == first
    assert site.ask("operation", "first-pause")["state"] == "rejected"
    assert [e["kind"] for e in site.ask("events", "one")["events"]] == [
        "create", "pause", "refused"]

    old = site.root / "old.json"
    old.write_text('{"format": 1}')
    plan = site.ask("plan", "one", "--deploy", old)
    limits = {"format": 1, "limits": {"L": {"memoryMb": 200}}}
    new = site.root / "new.json"
    new.write_text(json.dumps(limits))
    deploy = ("deploy", "one", new, "--op", "limits", "--seq")
    receipt = site.ask(*deploy, "1")
    assert site.ask(*deploy, "1") == receipt
    assert "OP_CONFLICT" in site.refused(*deploy, "2")
    assert "STALE" in site.refused("apply", "one", plan["plan"])
    assert site.ask("status", "one")["deployment"] == limits
    assert site.ask("configuration", "one")["cfg"] == 1

    # Two plans with the same base. Applying one rules out the other, even
    # when there is no worker to check the version.
    a, b = (site.ask("plan", "one")["plan"] for _ in range(2))
    site.ask("apply", "one", a)
    assert "STALE" in site.refused("apply", "one", b)

    # Recreate the previous registry format. Without the reviewed sequence
    # number a pending plan cannot safely be carried out after an upgrade.
    pending = site.ask("plan", "one", "--deploy", old)["plan"]
    site.kill_manager()
    db = sqlite3.connect(site.home / "manager/registry.db")
    try:
        db.execute("ALTER TABLE plan DROP COLUMN packages")
        db.execute("ALTER TABLE plan DROP COLUMN seq")
        db.execute("ALTER TABLE operation DROP COLUMN records_seq")
        db.execute("ALTER TABLE operation DROP COLUMN worker_iid")
        db.execute("UPDATE operation SET request = json_remove(request, '$.seq')")
        db.execute("PRAGMA user_version = 1")
        db.commit()
    finally:
        db.close()
    site.start_manager()
    assert "STALE" in site.refused("apply", "one", pending)
    # The old manager did not save seq in the request. Return its receipt
    # without applying the command again or inventing that missing field.
    del receipt["request"]["seq"]
    assert site.ask(*deploy, "1") == receipt
    assert site.ask("status", "one")["deployment"] == limits
    assert site.ask("status", "one")["seq"] == 2
    assert site.ask("configuration", "one")["cfg"] == 2

    root = site.ask("status", "one")["root"]
    forgotten = site.ask("forget", "one", "--op", "forget-once")
    assert site.ask("forget", "one", "--op", "forget-once") == forgotten
    site.ask("register", "one", root)
    assert "NOT_FOUND" in site.refused("apply", "one", pending)
    return "retries keep refusals and old plans cannot overwrite newer changes"


def plans(site):
    """Only the packages seen in a plan can be applied, even to a stopped instance."""
    site.create("one", TEMPLATE)
    file = site.root / "next.json"
    template = json.loads(json.dumps(TEMPLATE))
    for key, value in [("label", "A new label"), ("limits", {"queueItems": 20})]:
        template[key] = value
        file.write_text(json.dumps(template))
        text = site.shown("plan", "one", file)
        assert "Nothing changes" not in text and (value if key == "label" else "20") in text, text
        plan = site.ask("plan", "one", file)
        assert plan["proposal"][key]["before"] != plan["proposal"][key]["after"]
        site.ask("apply", "one", plan["plan"])

    template["modules"]["T"] = {"package": "tally", "label": "Extra"}
    file.write_text(json.dumps(template))
    package = site.root / "next-tally"
    shutil.copytree(ROOT / "examples/packages/tally", package)
    manifest = package / "dolly-package.json"
    data = json.loads(manifest.read_text())
    for version in ("2.0.0", "3.0.0"):
        if version == "3.0.0":
            site.ask("start", "one")
        plan = site.ask("plan", "one", file)
        data["release"] = version
        manifest.write_text(json.dumps(data))
        site.dolly("package", "install", package)
        assert "STALE" in site.refused("apply", "one", plan["plan"], "--connections")
        newer = site.ask("plan", "one", file)
        assert newer["proposal"]["packages"]["T"]["release"] == version
        assert version in site.shown("plan", "one", file)

        # An uninstalled release can be installed again with different contents.
        site.dolly("package", "remove", "tally", version)
        data["summary"] += " (changed)"
        manifest.write_text(json.dumps(data))
        site.dolly("package", "install", package)
        assert "STALE" in site.refused("apply", "one", newer["plan"], "--connections")
        assert site.ask("configuration", "one")["cfg"] == 3
    fresh = site.ask("plan", "one", file)
    site.ask("apply", "one", fresh["plan"], "--connections")
    assert site.ask("configuration", "one")["modules"]["T"]["release"] == "3.0.0"
    return "label and limit changes are visible and plans check package releases and contents"


def intent(site):
    """Failure to save a receipt must not leave an intent or an acceptance behind."""
    site.create("one", TEMPLATE)
    before = site.ask("status", "one")["seq"]
    db = sqlite3.connect(site.home / "manager/registry.db")
    try:
        db.execute("""CREATE TRIGGER refuse_receipt BEFORE UPDATE OF state ON operation
                      WHEN NEW.id = 'ending'
                      BEGIN SELECT RAISE(ABORT, 'test failure'); END""")
        assert "FAILED" in site.refused("stop", "one", "--op", "ending")
        assert site.ask("status", "one")["seq"] == before
        assert "NOT_FOUND" in site.refused("operation", "ending")
        deploy = site.root / "deployment.json"
        deploy.write_text('{"format": 1}')
        assert "FAILED" in site.refused("deploy", "one", deploy, "--op", "ending")
        after = site.ask("status", "one")
        assert after["deployment"] is None and after["seq"] == before
        assert "NOT_FOUND" in site.refused("operation", "ending")
        assert [e["kind"] for e in site.ask("events", "one")["events"]] == ["create"]
        db.execute("DROP TRIGGER refuse_receipt")
    finally:
        db.close()
    receipt = site.ask("stop", "one", "--op", "ending")
    assert receipt["result"]["seq"] == before + 1
    assert "OP_CONFLICT" in site.refused("stop", "one", "--op", "ending", "--seq", str(before))
    return "intent, event and receipt are saved together"


def receipts(site):
    """The instance can prove a change, but cannot prove a manager deployment."""
    root = site.create("one", TEMPLATE)["result"]["root"]
    changed = site.root / "changed.json"
    changed.write_text(json.dumps({**TEMPLATE, "label": "Changed"}))
    deployment = site.root / "next.json"
    deployment.write_text('{"format": 1}')
    db = sqlite3.connect(site.home / "manager/registry.db")
    try:
        db.execute("""CREATE TRIGGER lose_receipt BEFORE UPDATE OF state ON operation
                      WHEN OLD.state = 'accepted' AND NEW.state = 'applied'
                      AND NEW.id IN ('offline', 'both', 'online')
                      BEGIN SELECT RAISE(ABORT, 'test failure'); END""")
        plan = site.ask("plan", "one", changed)["plan"]
        assert "UNKNOWN" in site.refused("apply", "one", plan, "--op", "offline")
        assert site.ask("configuration", "one")["cfg"] == 2
        site.kill_manager()
        site.start_manager()
        site.ask("forget", "one")
        site.init("another", TEMPLATE)
        site.ask("register", "one", site.root / "another")
        assert site.ask("operation", "offline")["state"] == "unknown"
        site.ask("register", "original", root)
        found = site.ask("operation", "offline")
        assert found["state"] == "applied" and found["result"]["cfg"] == 2

        site.ask("start", "original")
        plan = site.ask("plan", "original", site.root / "one.json")["plan"]
        assert "UNKNOWN" in site.refused("apply", "original", plan, "--op", "online")
        assert site.ask("operation", "online")["state"] == "applied"
        plan = site.ask("plan", "original", changed, "--deploy", deployment)["plan"]
        assert "UNKNOWN" in site.refused("apply", "original", plan, "--op", "both")
        assert site.ask("configuration", "original")["cfg"] == 4
        assert site.ask("status", "original")["deployment"] is None
        assert site.ask("operation", "both")["state"] == "unknown"
        site.ask("stop", "original")
        assert site.ask("operation", "both")["state"] == "unknown"
        db.execute("DROP TRIGGER lose_receipt")
    finally:
        db.close()
    return "receipts survive a manager restart and are checked against the instance identity"


def refused_changes(site):
    """Check the surviving queues before stopping any process."""
    template = json.loads(json.dumps(ENDLESS))
    # R sends only once, so a full hub contains messages from L.
    template["modules"]["R"]["set"]["count"] = 1
    site.create("one", template)
    site.ask("start", "one")
    partial = site.ask("pause", "one", "--module", "U")["result"]
    assert partial["modules"] == ["U"] and partial["exchangeAllowed"] == ["L", "R", "V"]
    assert partial["privateAllowed"] is True
    full = site.until("one", lambda s: s["worker"]["levels"]["outputs"]["L.v"]["items"] == 8
                     and s["worker"]["levels"]["hubs"]["H"]["items"] == 4)
    generation = full["worker"]["modules"]["L"]["gen"]
    file = site.root / "next.json"

    def check(candidate, reason, *flags):
        file.write_text(json.dumps(candidate))
        plan = site.ask("plan", "one", file)
        assert reason in site.refused("apply", "one", plan["plan"], "--within", "0", *flags)
        current = site.until("one", lambda s: s["worker"]["modules"]["L"]["phase"] == "ready")
        assert current["worker"]["modules"]["L"]["gen"] == generation, current
        assert current["worker"]["cfg"] == 1
        assert any(reason in problem for problem in plan["proposal"]["obstacles"]), plan

    smaller = json.loads(json.dumps(template))
    smaller["limits"] = {"queueItems": 1}
    smaller["modules"]["L"]["set"]["step"] = 5
    check(smaller, "L.v")

    del template["modules"]["L"]
    template["hubs"]["H"]["from"] = ["R.v"]
    check(template, "U.x must consume", "--connections", "--discard")
    site.ask("resume", "one")
    site.until("one", lambda s: position(s) > position(full) + 8)
    return "a refused queue limit or sender removal leaves the process running"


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
    pause = ("pause", "one", "--op", "all")
    receipt = site.ask(*pause)["result"]
    before = position(site.ask("status", "one"))
    time.sleep(0.2)
    paused = site.ask("status", "one")
    assert position(paused) == before and paused["worker"]["paused"] == ["L", "R", "U", "V"]
    counters = paused["worker"]["counters"]
    assert receipt["lastExchange"] == counters["published"] + counters["received"]
    assert receipt["epoch"] == epoch and receipt["paused"] is True
    assert receipt["exchangeAllowed"] == [] and receipt["privateAllowed"] is True
    assert f"exchange {receipt['lastExchange']} of run {epoch}" in site.shown(*pause)
    resumed = site.ask("resume", "one")["result"]
    assert resumed["lastExchange"] == receipt["lastExchange"] and resumed["epoch"] == epoch
    assert resumed["exchangeAllowed"] == ["L", "R", "U", "V"] and resumed["paused"] is False
    assert site.ask(*pause)["result"] == receipt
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
    # Retrying while the first command is still draining must return the
    # same refusal, with a single pair of events for the two requests.
    with ThreadPoolExecutor(2) as pool:
        attempts = [pool.submit(carry_out, "--within", "1", "--op", "drain") for _ in range(2)]
        held_up, again = (attempt.result() for attempt in attempts)
    assert held_up.returncode == 1 and "NOT_DRAINED" in held_up.stderr, held_up
    assert (again.returncode, again.stderr) == (1, held_up.stderr), again
    done = json.loads(carry_out("--discard").stdout)
    assert done["result"]["discarded"] > 0, done
    before = position(site.ask("status", "one"))
    status = site.until("one", lambda s: position(s) > before + 5)
    assert "W" not in status["worker"]["modules"] and status["observed"]["epoch"] == epoch

    generation = status["worker"]["modules"]["U"]["gen"]
    restart = ("restart-module", "one", "U", "--gen", str(generation), "--op", "replace")
    result = site.ask(*restart)["result"]
    assert result["previousGen"] == generation and result["gen"] == generation + 1, result
    assert result["epoch"] == epoch and result["phase"] in ("starting", "ready")
    assert f"to generation {generation + 1}" in site.shown(*restart)
    site.until("one", lambda s: s["worker"]["modules"]["U"]["gen"] == generation + 1)
    ended = site.ask("quarantine-module", "one", "U")["result"]
    assert ended["phase"] == "quarantined" and "operator" in ended["reason"]
    assert ended["gen"] == generation + 1
    site.until("one", lambda s: s["worker"]["modules"]["U"]["phase"] == "quarantined")
    assert "started as process" in "".join(site.ask("log", "one", "U")["lines"])

    assert site.ask("restart", "one")["state"] == "applied"
    replaced = site.observed("one")
    assert replaced["epoch"] != epoch and replaced["pid"] != pid
    assert site.ask(*restart)["result"] == result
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


def module_receipts(site):
    """An accepted restart survives a lost manager without guessing its outcome."""
    program = """import dolly_module, time
from pathlib import Path
module = dolly_module.Module()
@module.on_stop
def finish(step):
    Path("ending").touch()
    while not Path("continue").exists():
        time.sleep(0.01)
module.run()
"""
    files = {"main.py": program, "dolly_module.py": (ROOT / "sdk/python/dolly_module.py").read_text()}
    template = json.loads(json.dumps(ENDLESS))
    for name, start in [("slow", "resident"), ("sleeping", "on-demand")]:
        site.package(name, {"run": {"runtime": "python", "entry": "main.py", "start": start},
                            "ports": {"in": [], "out": []}}, files)
        template["modules"][name] = {"package": name, "label": name}
    root = Path(site.create("one", template)["result"]["root"])
    mid = json.loads(site.dolly("inspect", root).stdout)["modules"]["slow"]["mid"]
    data = root / "state/modules" / mid / "data"
    site.ask("start", "one")
    asleep = site.ask("restart-module", "one", "sleeping", "--op", "idle")
    assert asleep["state"] == "blocked" and asleep["result"]["phase"] == "asleep", asleep
    assert "gen" not in asleep["result"] and asleep["result"]["reason"]
    assert site.ask("operation", "idle") == asleep
    restart = ("restart-module", "one", "slow", "--op", "slow-restart")
    before = position(site.ask("status", "one"))
    with ThreadPoolExecutor(1) as pool:
        waiting = pool.submit(site.dolly, "instance", *restart, check=False)
        try:
            end = time.monotonic() + 5
            while not (data / "ending").exists():
                assert time.monotonic() < end and not waiting.done(), "restart did not begin"
                time.sleep(0.01)
            site.kill_manager()
            site.start_manager()
            pending = site.ask("operation", "slow-restart")
            assert pending["state"] == "unknown" and pending["result"]["pending"], pending
            assert "gen" not in pending["result"] and "UNKNOWN" in site.refused(*restart)
            assert position(site.ask("status", "one")) > before
        finally:
            (data / "continue").touch()
        assert waiting.result().returncode != 0
    site.until("one", lambda s: s["worker"]["modules"]["slow"]["gen"] == 2
               and s["worker"]["modules"]["slow"]["phase"] == "ready")
    confirmed = site.ask("operation", "slow-restart")
    assert confirmed["state"] == "applied" and confirmed["result"]["gen"] == 2, confirmed
    assert site.ask(*restart) == confirmed
    assert site.ask("status", "one")["worker"]["modules"]["slow"]["gen"] == 2
    return "a module restart reports its real generation only after the replacement exists"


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
    # The original senders should still have their first processes.
    modules = status["worker"]["modules"]
    assert [modules[m]["gen"] for m in "LR"] == [1, 1], modules
    site.ask("pause", "one", "--module", "L", "--module", "R")
    site.until("one", lambda s: not any(
        q["items"] for kind in ("hubs", "inputs") for q in s["worker"]["levels"][kind].values()))
    # Paused, so what is still in the outputs was sent, but not published.
    status = site.ask("status", "one")["worker"]
    sent = sum(status["modules"][m]["v"] for m in "LR")
    unpublished = sum(q["items"] for q in status["levels"]["outputs"].values())
    for reader in ("U", "V"):
        assert status["modules"][reader]["v"] == status["levels"]["positions"]["H"] == sent - unpublished, status
    return "20 connection changes, both continuing readers agree with the publication count"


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


def paced(site):
    """Restart a rate-limited loop, then change its policy without losing a message."""
    template = json.loads((ROOT / "examples/templates/two-way.json").read_text())
    policy = template["feedback"][0]
    policy["pace"] = {"burst": 2, "period_ms": 86_400_000}
    root = Path(site.create("loop", template)["result"]["root"])
    site.ask("start", "loop")

    def limited(status):
        worker = status.get("worker")
        return worker and worker["levels"]["paced"][0]["published"] == 2 and any(
            out["items"] == 1 for out in worker["levels"]["outputs"].values())

    first = site.until("loop", limited)
    worker = first["worker"]
    assert not worker["interlocked"] and not worker["levels"]["loops"]
    assert any(o["because"] == "pace" and o["retry_ms"] > 0
               for w in worker["waiting"] for o in w["obstacles"]), worker
    assert "next token in" in site.shown("status", "loop")
    assert "cannot be refilled" in site.refused("refill", "loop", "50", "A", "B")
    metrics = site.shown("metrics", "loop")
    assert 'dolly_loop_publications_total{instance="loop",members="A,B"} 2' in metrics
    # The manager reports the process that it started in this fresh home.
    old = first["observed"]
    os.kill(old["pid"], signal.SIGKILL)
    again = site.until("loop", lambda s: s["observed"].get("epoch") not in (None, old["epoch"])
                       and s["observed"].get("ready") and limited(s))
    current = again["worker"]["levels"]
    assert current["positions"] == {"H": 1, "G": 1} and current["paced"][0]["available"] == 0

    def change():
        file = site.root / "next.json"
        file.write_text(json.dumps(template))
        plan = site.ask("plan", "loop", file)
        assert plan["proposal"]["connections"]["needs_review"]
        site.ask("apply", "loop", plan["plan"], "--connections")

    policy["pace"] = {"burst": 3, "period_ms": 30}
    change()
    live = site.until("loop", lambda s: s["worker"]["levels"]["paced"][0]["published"] >= 20)
    assert all(m["v"] >= 9 for m in live["worker"]["modules"].values())
    site.ask("pause", "loop")
    stopped = site.ask("status", "loop")["worker"]["levels"]["paced"][0]
    time.sleep(0.18)
    after = site.ask("status", "loop")["worker"]["levels"]["paced"][0]
    assert stopped["published"] == after["published"] and after["available"] == 3
    site.ask("resume", "loop")
    site.until("loop", lambda s: s["worker"]["levels"]["paced"][0]["published"] > after["published"])
    del policy["pace"]
    policy["budget"] = 3
    change()
    before = site.until("loop", lambda s: s["worker"]["levels"]["loops"] == [[["A", "B"], 0]])
    assert not before["worker"]["levels"]["paced"]
    assert before["observed"]["epoch"] == again["observed"]["epoch"]
    count = sum(before["worker"]["levels"]["positions"].values())
    site.ask("refill", "loop", "2", "B", "A")
    end = site.until("loop", lambda s: sum(s["worker"]["levels"]["positions"].values()) == count + 2)
    assert end["worker"]["levels"]["loops"] == [[["A", "B"], 0]]
    site.ask("stop", "loop")
    final = json.loads(site.dolly("inspect", root).stdout)
    levels = final["levels"]
    assert levels["loops"] == [[["A", "B"], 0]]
    waiting = sum(q["items"] for part in ("outputs", "hubs", "inputs") for q in levels[part].values())
    assert waiting == 1, final
    assert levels["positions"]["H"] - levels["positions"]["G"] in (0, 1)
    return "paced publication, worker crash, live rate change, pause, finite budget and refill"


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
    count = check_run.check_totals(site.settle(root))
    return f"a worker killed three times is blocked, then both totals and counts agree for {count} messages"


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
    # Stop requires no processes left. Systemd removes the empty directory
    # asynchronously, so check both conditions in that order.
    end = time.monotonic() + 2
    while group.exists():
        try:
            events = (group / "cgroup.events").read_text().splitlines()
        except FileNotFoundError:
            break
        assert "populated 0" in events, (unit, events)
        if time.monotonic() >= end:
            break
        time.sleep(0.01)
    assert not group.exists(), group

    # Limits are kept by the kernel, as far as the system lets users set them.
    # Two processes more than the limit, because bubblewrap needs them.
    deployment = {"format": 1, "limits": {"L": {"processes": 5, "memoryMb": 200}}}
    (site.root / "limits.json").write_text(json.dumps(deployment))
    site.ask("deploy", "one", site.root / "limits.json")
    site.ask("start", "one")
    available = (group / "cgroup.controllers").read_text().split()
    enabled = (group / "cgroup.subtree_control").read_text().split()
    required = {"pids", "memory", "cpu"}.intersection(available)
    assert required.issubset(enabled), (unit, available, enabled)
    assert (group / "worker/cgroup.procs").read_text().split() == [str(site.observed("one")["pid"])]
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
    parts = [life, looking, rewiring, lost_manager, failing_worker, foreground, retries, refused_changes,
             plans, intent, receipts, module_receipts, paced]
    runs = [(part, "processes") for part in parts]
    if systemctl("show", "--value", "-p", "ControlGroup"):
        runs += [(part, "systemd") for part in (*parts, in_service)]
    else:
        print("SKIPPED workers as services: this user has no running systemd", flush=True)
    with ThreadPoolExecutor(len(parts)) as pool:
        for future in [pool.submit(run, *run_with) for run_with in runs]:
            future.result()
