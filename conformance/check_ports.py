"""Check ports with the same name in both directions and failed client requests."""

import json
import subprocess
import sys
import tempfile
from pathlib import Path

from check_sdk import SDK, assemble
from common import ROOT, build_binary


def ports(root):
    # Module test cases connect or disconnect both directions together.
    # A real instance can leave just the last output disconnected.
    dolly = build_binary("dolly-cli", "dolly")
    command = [dolly, "--home", root / "home", "--json"]
    packages = [ROOT / "examples/packages/meter"]
    modules = {"Meter": {"label": "Meter", "package": "meter", "set": {"count": 2}}}
    hubs = {}
    listeners = {}
    for language in ("python", "node", "rust"):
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


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory:
        ports(Path(directory))
    subprocess.run([sys.executable, "-B", SDK / "connection.py"], check=True, timeout=10)
    subprocess.run(["node", SDK / "connection.mjs"], check=True, timeout=10)
