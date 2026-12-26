"""Runs an instance in a container that uses a service in another container.

Needs podman with podman-compose, or docker with its compose plugin. Only
containers, networks and volumes of a project with a random name are created,
and they are removed at the end. The image `localhost/dolly` stays, because
building it takes minutes.

    python3 conformance/check_container.py [--engine podman|docker] [--build]
"""

import argparse
import json
import os
import re
import secrets
import socket
import subprocess
import sys
import tempfile
import time
import traceback
from pathlib import Path

from common import build_binary, report_failure

ROOT = Path(__file__).resolve().parent.parent
IMAGE = "localhost/dolly"


class Engine:
    def __init__(self, name):
        self.name = name
        self.project = f"dollycheck{secrets.token_hex(4)}"
        compose = ["podman-compose"] if name == "podman" else ["docker", "compose"]
        file = ROOT / "examples/container/compose.yaml"
        self.compose_command = [*compose, "-p", self.project, "-f", str(file)]

    def run(self, *arguments, check=True, timeout=180):
        return self._run([self.name, *arguments], check, timeout)

    def compose(self, *arguments, check=True, timeout=180):
        return self._run([*self.compose_command, *arguments], check, timeout)

    def _run(self, command, check, timeout):
        done = subprocess.run(command, capture_output=True, text=True, timeout=timeout)
        if check and done.returncode:
            raise AssertionError(f"{' '.join(command)}\n{done.stdout}{done.stderr}")
        return done

    def build(self):
        file = ["-f", str(ROOT / "Containerfile"), "-t", IMAGE, str(ROOT)]
        self.run("build", *file, timeout=3600)


def instance_states(engine):
    """Reads the instance from its volume, in a container of its own."""
    done = engine.run("run", "--rm", "-v", f"{engine.project}_data:/data", IMAGE,
                      "--json", "inspect", "/data/instance")
    return [m["state"] for _, m in sorted(json.loads(done.stdout)["modules"].items())]


def numbers(states):
    left, right, upper, lower = states
    return [left["total"], right["total"], upper, lower]


def between_containers(engine):
    """The service name is resolved on the shared network. Two rounds, because
    the instance must survive the replacement of its container."""
    try:
        for expected in ([2, 3, 15, 25], [4, 6, 45, 75]):
            engine.compose("up", "--no-build", "--abort-on-container-exit",
                           "--exit-code-from", "instance")
            found = numbers(instance_states(engine))
            assert found == expected, (found, expected)
            # Removes the containers and the network, but not the data.
            engine.compose("down")
        print(f"ok  service of another container by its name, data kept: {found}")
    finally:
        engine.compose("down", "-v", check=False)


def host_to_container(engine):
    """A process on the host uses a port published on the loopback address."""
    name = f"{engine.project}-factor"
    script = ROOT / "examples/container/factor.py"
    engine.run("run", "-d", "--rm", "--name", name, "-p", "127.0.0.1::7800",
               "-v", f"{script}:/factor.py:ro,z", "docker.io/library/python:3-alpine",
               "python", "-I", "-B", "/factor.py", "--listen", "0.0.0.0", "--port", "7800")
    try:
        port = int(re.search(r":(\d+)\s*$", engine.run("port", name, "7800").stdout)[1])
        wait_for_service("127.0.0.1", port)
        found = run_on_host("published.json", port)
        assert found == [2, 3, 15, 25], found
        print(f"ok  published port of a container, used from the host: {found}")
    finally:
        engine.run("rm", "-f", name, check=False)


def container_to_host(engine):
    """A container uses a service that listens on the bridge of the engine."""
    if engine.name != "docker":
        print("--  container to host: only checked with docker, which has a bridge on the host")
        return
    template = "{{(index .IPAM.Config 0).Gateway}}"
    address = engine.run("network", "inspect", "bridge", "-f", template).stdout.strip()
    service = subprocess.Popen(
        [sys.executable, "-I", "-B", ROOT / "examples/container/factor.py",
         "--listen", address, "--port", "0"], stdout=subprocess.PIPE, text=True)
    try:
        port = int(service.stdout.readline().split()[-1])
        with tempfile.TemporaryDirectory() as directory:
            os.chmod(directory, 0o755)
            deployment(directory, "gateway.json", port)
            script = ("{ dolly package install /examples/packages/meter /examples/packages/tally"
                      " && dolly init /data/i /examples/templates/two-meters.json"
                      " && dolly run /data/i --deploy /deploy/deploy.json --until-idle --quiet;"
                      " } >&2 && dolly --json inspect /data/i")
            done = engine.run(
                "run", "--rm", "--add-host", "host.docker.internal:host-gateway",
                "-v", f"{ROOT}/examples:/examples:ro", "-v", f"{directory}:/deploy:ro",
                "--entrypoint", "sh", IMAGE, "-c", script)
        summary = json.loads(done.stdout)
        found = numbers([m["state"] for _, m in sorted(summary["modules"].items())])
        assert found == [2, 3, 15, 25], found
        print(f"ok  service on the host, used from a container: {found}")
    finally:
        service.terminate()
        service.wait()


def deployment(directory, name, port):
    deploy = json.loads((ROOT / "examples/deployments" / name).read_text())
    deploy["services"]["factor"]["port"] = port
    file = Path(directory) / "deploy.json"
    file.write_text(json.dumps(deploy))
    return file


def wait_for_service(host, port):
    end = time.monotonic() + 30
    while True:
        try:
            with socket.create_connection((host, port), 2) as s:
                s.sendall(b"SCALE/1\n")
                if s.makefile("rb").readline() == b"SCALE/1 3\n":
                    return
        except OSError:
            pass
        assert time.monotonic() < end, "the service did not start"
        time.sleep(0.1)


def run_on_host(name, port):
    dolly = build_binary("dolly-cli", "dolly")
    with tempfile.TemporaryDirectory(prefix="dolly-check-") as directory:
        def call(*arguments):
            command = [dolly, "--home", f"{directory}/home", "--json", *arguments]
            return subprocess.run(command, capture_output=True, text=True, timeout=60, check=True)
        packages = [ROOT / "examples/packages" / p for p in ("meter", "tally")]
        call("package", "install", *packages)
        root = f"{directory}/instance"
        call("init", root, ROOT / "examples/templates/two-meters.json")
        call("run", root, "--deploy", deployment(directory, name, port), "--until-idle", "--quiet")
        modules = json.loads(call("inspect", root).stdout)["modules"]
    return numbers([m["state"] for _, m in sorted(modules.items())])


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--engine", choices=["podman", "docker"], default="podman")
    parser.add_argument("--build", action="store_true", help="build the image even if it exists")
    arguments = parser.parse_args()
    engine = Engine(arguments.engine)
    if arguments.build or engine.run("image", "inspect", IMAGE, check=False).returncode:
        engine.build()
    between_containers(engine)
    host_to_container(engine)
    container_to_host(engine)


if __name__ == "__main__":
    try:
        main()
    except Exception:
        report_failure("containers", traceback.format_exc())
        raise
