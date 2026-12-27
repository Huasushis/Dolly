"""Check bidirectional ports, paced replies and failed client requests."""

import json
import sqlite3
import subprocess
import sys
import tempfile
import time
from contextlib import closing
from pathlib import Path

from check_sdk import SDK, assemble
from common import ROOT, build_binary

LANGUAGES = ("python", "node", "rust")


def ports(root):
    # Module test cases connect or disconnect both directions together.
    # A real instance can leave just the last output disconnected.
    dolly = build_binary("dolly-cli", "dolly")
    command = [dolly, "--home", root / "home", "--json"]
    packages = [ROOT / "examples/packages/meter"]
    modules = {"Meter": {"label": "Meter", "package": "meter", "set": {"count": 2}}}
    hubs = {}
    listeners = {}
    for language in LANGUAGES:
        package = assemble(language, root)
        file = package / "dolly-package.json"
        manifest = json.loads(file.read_text())
        manifest["name"] = f"probe-{language}"
        file.write_text(json.dumps(manifest))
        packages.append(package)
        source = "Meter.v"
        for name in [language, language + "End"]:
            modules[name] = {"package": manifest["name"], "label": name}
            listeners[name] = {"talk": {"host": "127.0.0.1", "port": 0}}
            hubs["to-" + name] = {"from": [source], "to": [name + ".echoed"], "capacity": 1}
            source = name + ".echoed"

    instance = root / "instance"
    template = root / "template.json"
    template.write_text(json.dumps({"format": 1, "label": "Ports", "modules": modules, "hubs": hubs}))
    deploy = root / "deployment.json"
    deploy.write_text(json.dumps({"format": 1, "listeners": listeners}))
    subprocess.run([*command, "package", "install", *packages], check=True, stdout=subprocess.DEVNULL)
    subprocess.run([*command, "init", instance, template], check=True, stdout=subprocess.DEVNULL)
    run = [*command, "run", instance, "--deploy", deploy, "--until-idle", "--deadline", "20"]
    result = subprocess.run(run, timeout=45, text=True, capture_output=True)
    assert result.returncode == 0, (result.stdout, result.stderr)
    report = json.loads(result.stdout)
    for name in listeners:
        module = report["modules"][name]
        assert module["state"]["echoes"] == 2 and module["unread"] == 0, (name, module)
        assert module["gen"] == 1, (name, module)
    print("Python, Node.js and Rust consumed both messages with and without a connected output")
    for layout in ("separate-input", "shared-hub", "shared-input"):
        replies(command, root, layout)


def replies(command, root, label):
    """Three module processes keep forwarding while a fourth tries to fill their queues."""
    shared = label == "shared-hub"
    instance = root / label
    modules = {"Meter": {"label": "Source", "package": "meter", "set": {"count": 40}}}
    hubs = {}
    listeners = {}
    for index, name in enumerate(LANGUAGES):
        modules[name] = {"package": f"probe-{name}", "label": name}
        listeners[name] = {"talk": {"host": "127.0.0.1", "port": 0}}
        other = LANGUAGES[(index + 1) % len(LANGUAGES)]
        senders = [name + ".echoed"]
        if shared:
            senders.append("Meter.v")
        hubs["from-" + name] = {"from": senders, "to": [other + ".echoed"], "capacity": 1}
    if not shared:
        port = "echoed" if label == "shared-input" else "echo"
        hubs["source"] = {"from": ["Meter.v"], "to": [f"{p}.{port}" for p in LANGUAGES],
                          "capacity": 1}
    template = root / f"{label}.json"
    template.write_text(json.dumps({
        "format": 1, "label": label, "modules": modules, "hubs": hubs, "limits": {"queueItems": 1},
        "feedback": [{"members": LANGUAGES, "pace": {"burst": 2, "period_ms": 20}}],
    }))
    deploy = root / f"{label}-deployment.json"
    deploy.write_text(json.dumps({"format": 1, "listeners": listeners}))
    subprocess.run([*command, "init", instance, template], check=True, stdout=subprocess.DEVNULL)
    run = [*command, "run", instance, "--deploy", deploy, "--quiet", "--until-idle", "--deadline", "30"]
    database = (instance / "state/local.db").as_uri() + "?mode=ro"
    previous = dict.fromkeys(LANGUAGES, 0)
    for generation in range(1, 4):
        # Wait for observable progress rather than assuming a process startup time.
        # Six replies per module exceed the number that can sit on a single path.
        target = {name: count + 6 for name, count in previous.items()}
        host = subprocess.Popen(run, text=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        try:
            until = time.monotonic() + 20
            with closing(sqlite3.connect(database, uri=True)) as db:
                while host.poll() is None and time.monotonic() < until:
                    states = dict(db.execute("SELECT name,state FROM module"))
                    counts = {name: (json.loads(states[name]) or {}).get("echoes", 0)
                              for name in LANGUAGES}
                    if all(counts[name] >= target[name] for name in LANGUAGES):
                        break
                    time.sleep(0.02)
            if host.poll() is None:
                host.terminate()
            output, errors = host.communicate(timeout=15)
        finally:
            if host.poll() is None:
                host.kill()
                host.wait()
        assert host.returncode == 0, (label, output, errors)
        report = json.loads(output)
        assert report["reason"] == "requested", (label, report)
        for name in LANGUAGES:
            module = report["modules"][name]
            assert module["gen"] == generation and not module["error"], (label, module)
            assert module["state"]["echoes"] >= target[name], (label, target, report)
            previous[name] = module["state"]["echoes"]
        # Check actual publication and consumption independently of the modules'
        # state. The meter adds one per message and publishes to every target.
        with closing(sqlite3.connect(database, uri=True)) as db:
            pending = dict(db.execute("SELECT port,count(*) FROM outbox GROUP BY port"))
            heads = dict(db.execute("SELECT name,head FROM hub"))
            consumed = dict.fromkeys(LANGUAGES, 0)
            for hub, port, got, taken in db.execute("SELECT hub,port,received,consumed FROM subscription"):
                assert 0 <= heads[hub] - got <= 1 and 0 <= got - taken <= 1, (label, hub, port)
                consumed[port.split(".")[0]] += taken
        assert all(n == 1 for n in pending.values()), (label, pending)
        meter = report["modules"]["Meter"]
        assert meter["gen"] == generation and not meter["error"], (label, meter)
        outside = meter["state"]["total"] - pending.get("Meter.v", 0)
        assert outside > 0 and (shared or heads["source"] == outside), (label, outside, heads)
        for name, replies_sent in previous.items():
            published = heads["from-" + name] - (outside if shared else 0)
            assert published + pending.get(name + ".echoed", 0) == replies_sent == consumed[name], (
                label, name, published, pending, previous, consumed)
    print(f"Paced ring ({label}) after three runs: {previous}")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory:
        ports(Path(directory))
    subprocess.run([sys.executable, "-B", SDK / "connection.py"], check=True, timeout=10)
    subprocess.run(["node", SDK / "connection.mjs"], check=True, timeout=10)
