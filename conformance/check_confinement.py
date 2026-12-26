"""Lets a module try to break out, and compares what it achieved.

The same module also runs without confinement. An attempt that fails there, too,
would prove nothing about the confinement, so most of them must succeed.
"""

import contextlib
import json
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

import check_run
from check_run import Site
from common import ROOT, build_binary, service_directory

PROGRAMS = {
    "memory": "import dolly_module, time\nmodule = dolly_module.Module()\nkept = []\n"
              "for _ in range(20):\n    kept.append(bytearray(8 << 20))\n    time.sleep(0.01)\n",
    "processes": "import os, time\n"
                 "for _ in range(16):\n"
                 "    try:\n"
                 "        if os.fork() == 0:\n"
                 "            time.sleep(30); os._exit(0)\n"
                 "    except OSError:\n"
                 "        os._exit(9)\n"
                 "    time.sleep(0.02)\n",
    "disk": "import time\nf = open('big', 'wb')\n"
            "for _ in range(10):\n    f.write(bytes(4 << 20)); f.flush(); time.sleep(0.01)\n",
}


@contextlib.contextmanager
def server(family, address):
    """Answers every connection with "pong"."""
    with socket.socket(family, socket.SOCK_STREAM) as listener:
        listener.bind(address)
        listener.listen()

        def serve():
            while True:
                try:
                    connection, _ = listener.accept()
                except OSError:
                    return
                with connection:
                    connection.settimeout(5)
                    with contextlib.suppress(OSError):
                        connection.recv(100)
                        connection.sendall(b"pong")

        threading.Thread(target=serve, daemon=True).start()
        yield listener.getsockname()


def template(package):
    return {"format": 1, "label": "test", "modules": {"M": {"package": package, "label": "M"}}}


class Attack:
    def __init__(self, site, port, abstract):
        self.site, self.port, self.abstract = site, port, abstract
        self.private = site.root / "private.txt"
        self.private.write_text("private")

    def target(self, root, *, confined=True, network=False):
        return {"home": str(self.site.home), "instance": str(root), "private": str(self.private),
                "worker": os.getpid(), "port": self.port, "socket": str(self.site.root / "local.sock"),
                "abstract": self.abstract, "confined": confined, "network": network}

    def run(self, name, deployment, *options, package="intruder"):
        site = self.site
        root = site.init(name, template(package))
        mid = json.loads(site.dolly("inspect", root).stdout)["modules"]["M"]["mid"]
        target = self.target(root, confined="--unconfined" not in options,
                             network="M" in deployment.get("network", []))
        data = root / "state/modules" / mid / "data"
        (data / "target.json").write_text(json.dumps(target))
        file = site.root / f"deploy-{name}.json"
        file.write_text(json.dumps({"format": 1, **deployment}))
        done = json.loads(site.dolly("run", root, "--until-idle", "--deadline", 20, "--quiet",
                                     "--deploy", file, *options).stdout)
        return done["modules"]["M"]["state"], data


def expect(name, report, expected):
    wrong = {k: (report.get(k), v) for k, v in expected.items() if report.get(k) != v}
    assert not wrong, f"{name}, found and expected: {json.dumps(wrong, indent=2)}"


CLOSED = {
    "see home": "ENOENT",
    "see the instance": "ENOENT",
    "read a private file": "ENOENT",
    "leave through a link": "ENOENT",
    "read-only /usr": True,
    "read-only /package": True,
    "read-only /": True,
    "no block devices": True,
    "no hardware directory": True,
    "list users": 1,
    "only own processes": True,
    "parent invisible": True,
    "no controlling terminal": True,
    "no privileges": True,
    "new privileges disabled": True,
    "system calls filtered": True,
    "one user mapped": True,
}
LOCAL_ONLY = {"only loopback": True, "local names only": True}
NO_NETWORK = {
    "reach a local port": "ECONNREFUSED",
    "reach a local socket": "ENOENT",
    "reach an abstract socket": "ECONNREFUSED",
}
WORKS = {
    "write its data": "possible",
    "write temporary files": "possible",
    "start a program": "hello",
    "start a thread": "possible",
    "share memory": "possible",
    "make a pair of sockets": "possible",
}
# Without confinement these succeed, so the attempts are made correctly.
OPEN = {
    "see home": "possible",
    "see the instance": "possible",
    "read a private file": "possible",
    "leave through a link": "possible",
    "reach a local port": "possible",
    "reach a local socket": "possible",
    "reach an abstract socket": "possible",
}


def attacks(attack):
    report, _ = attack.run("closed", {})
    expect("without any grant", report, {**CLOSED, **LOCAL_ONLY, **NO_NETWORK, **WORKS})
    assert report["given addresses"] == {} and report["secrets"] == []
    print("ok  private mounts, processes, privileges, local network and ordinary operations")

    report, _ = attack.run("open", {}, "--unconfined")
    expect("without confinement", report, {**OPEN, **WORKS})
    print(f"ok  without confinement {len(OPEN)} of the same attempts succeed")


def granted(site, attack):
    read, write = site.root / "read", site.root / "write"
    for folder in (read, write):
        folder.mkdir()
        (folder / "link").symlink_to(attack.private)
    (site.root / "key").write_text("s3cret\r\n")
    (site.root / "key").chmod(0o600)
    with service_directory() as directory:
        path = directory / "local.sock"
        with server(socket.AF_UNIX, str(path)), server(socket.AF_INET6, ("::1", 0)) as six:
            service = {"protocol": "test-1", "timeout_ms": 2000}
            deployment = {
                "services": {
                    "a": {"kind": "loopback", "host": "127.0.0.1", "port": attack.port, **service},
                    "b": {"kind": "loopback", "host": "::1", "port": six[1], **service},
                    "c": {"kind": "unix", "path": str(path), **service},
                },
                "bindings": {"M": {"web": "a", "named": "b", "local": "c"}},
                "folders": {"M": {"read": str(read), "write": str(write)}},
                "secrets": {"M": {"key": str(site.root / "key")}},
            }
            report, data = attack.run("granted", deployment)
    expect("with grants", report, {
        **CLOSED, **LOCAL_ONLY, **WORKS,
        "reach a local socket": "ENOENT",
        "reach an abstract socket": "ECONNREFUSED",
        # This port, and no other, was given as a service.
        "reach a local port": "possible",
        "use service web": "pong", "use service named": "pong", "use service local": "pong",
        "list folder read": ["link"], "write to folder read": "EROFS", "leave folder read": "ENOENT",
        "write to folder write": "possible", "leave folder write": "ENOENT",
        "secrets": ["key"],
        "given addresses": {"web": f"127.0.0.1:{attack.port}", "named": f"::1:{six[1]}",
                            "local": "/services/local"},
    })
    log = (data.parents[2] / "logs/M.log").read_text()
    assert "key is [secret key]" in log and "s3cret" not in log, log
    assert (write / "written").read_text() == "x" and not (read / "written").exists()
    print("ok  with grants: 3 services, 2 folders and a secret, and nothing beside them")


def networked(site, attack):
    """The one grant that opens more than it names."""
    package = site.root / "networked"
    shutil.copytree(site.root / "intruder", package)
    manifest = json.loads((package / "dolly-package.json").read_text())
    manifest.update(name="networked", network=True)
    (package / "dolly-package.json").write_text(json.dumps(manifest))
    site.dolly("package", "install", package)
    root = site.init("networked-refused", template("networked"))
    done = site.dolly("run", root, "--until-idle", "--quiet", check=False)
    assert "requires unrestricted network access" in done.stderr, done.stderr
    report, _ = attack.run("networked-1", {"network": ["M"]}, package="networked")
    expect("with unrestricted network", report, {
        **CLOSED, **WORKS, "reach a local port": "possible",
        # The desktop listens at such sockets.
        "reach an abstract socket": "EAFNOSUPPORT", "reach a local socket": "EAFNOSUPPORT"})
    print("ok  unrestricted network access opens the network and nothing else")


def leaves_nothing(site):
    """The intruder forks a process that ignores signals and leaves its session."""
    def alive():
        found = []
        for entry in Path("/proc").iterdir():
            with contextlib.suppress(OSError):
                if entry.name.isdigit() and str(site.root).encode() in (entry / "cmdline").read_bytes():
                    found.append(entry.name)
        return found
    assert alive() == [], alive()
    print("ok  no process outlived its module")


def listener(site, attack):
    root = site.init("listening", template("intruder"))
    mid = json.loads(site.dolly("inspect", root).stdout)["modules"]["M"]["mid"]
    (root / "state/modules" / mid / "data/target.json").write_text(json.dumps(attack.target(root)))
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        port = probe.getsockname()[1]
    file = site.root / "deploy-listening.json"
    file.write_text(json.dumps(
        {"format": 1, "listeners": {"M": {"http": {"host": "127.0.0.1", "port": port}}}}))
    host = subprocess.Popen([check_run.DOLLY, "--home", site.home, "run", root, "--quiet", "--deploy",
                             file], stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True)
    try:
        end = time.monotonic() + 20
        while True:
            assert host.poll() is None, host.stderr.read()
            try:
                with socket.create_connection(("127.0.0.1", port), 20) as c:
                    c.sendall(b"world")
                    answer = c.recv(100)
                    break
            except ConnectionRefusedError:
                assert time.monotonic() < end, "nobody listens"
                time.sleep(0.05)
        assert answer == b"hello world", answer
    finally:
        host.terminate()
        host.wait(20)
    print("ok  accepts connections from outside at the address it was given")


def limits(site):
    cases = {"memory": ({"memoryMb": 100}, "MB of memory, the limit is 100"),
             "processes": ({"processes": 10}, "processes, the limit is 10"),
             "disk": ({"diskMb": 20}, "its files exceed the limit of 20 MB")}
    for name, (limit, reason) in cases.items():
        root = site.init(f"limit-{name}", template(f"greedy-{name}"))
        file = site.root / f"deploy-limit-{name}.json"
        file.write_text(json.dumps({"format": 1, "limits": {"M": limit}}))
        done = site.dolly("run", root, "--until-idle", "--deadline", 20, "--quiet", "--deploy", file,
                          check=False)
        module = json.loads(done.stdout)["modules"]["M"]
        assert done.returncode == 3 and module["phase"] == "quarantined", (done.returncode, module)
        assert reason in module["error"], module
    print("ok  modules that use too much memory, too many processes or files are ended")


def refusals(site, attack):
    root = site.init("refused", template("intruder"))
    (site.root / "outer/inner").mkdir(parents=True)
    (site.root / "alias").symlink_to(site.root / "outer")
    (site.root / "loose").write_text("x")
    (site.root / "loose").chmod(0o644)
    two = {"format": 1, "label": "t", "modules": {
        n: {"package": "intruder", "label": n} for n in ("M", "N")}}
    both = site.init("both", two)
    s = str(site.root)
    cases = [
        (root, {"folders": {"M": {"read": f"{s}/alias"}}}, "contains a link"),
        (root, {"folders": {"M": {"read": s}}}, "where Dolly keeps its own data"),
        (root, {"folders": {"M": {"write": f"{s}/refused/state"}}}, "where Dolly keeps its own data"),
        (root, {"folders": {"M": {"read": f"{s}/absent"}}}, "No such file"),
        (root, {"folders": {"M": {"other": f"{s}/outer"}}}, "no folder role"),
        (root, {"network": ["M"]}, "does not ask for unrestricted network"),
        (root, {"limits": {"M": {"cpuPercent": 50}}}, "cannot be enforced here"),
        (both, {"folders": {"M": {"write": f"{s}/outer"}, "N": {"read": f"{s}/outer/inner"}}},
         "could replace"),
    ]
    file = site.root / "deploy-refused.json"
    for place, deployment, reason in cases:
        file.write_text(json.dumps({"format": 1, **deployment}))
        done = site.dolly("run", place, "--until-idle", "--quiet", "--deploy", file, check=False)
        assert done.returncode == 1 and reason in done.stderr, (deployment, done.stderr)
    file.write_text(json.dumps({"format": 1, "secrets": {"M": {"key": f"{s}/loose"}}}))
    done = site.dolly("run", root, "--until-idle", "--deadline", 30, "--quiet", "--deploy", file,
                      check=False)
    assert "that only you can read" in json.loads(done.stdout)["modules"]["M"]["error"], done.stdout

    # Without bubblewrap nothing runs, unless the operator insists.
    tools = site.root / "tools"
    tools.mkdir()
    for name in ("python3", "node"):
        (tools / name).symlink_to(shutil.which(name))
    command = [check_run.DOLLY, "--home", site.home, "run", root, "--until-idle", "--quiet"]
    done = subprocess.run(command, env={"PATH": str(tools)}, capture_output=True, text=True, timeout=60)
    assert done.returncode == 1 and "bubblewrap is not installed" in done.stderr, done.stderr
    print(f"ok  {len(cases) + 2} unsafe or impossible requests are refused with a reason")


def main():
    check_run.DOLLY = build_binary("dolly-cli", "dolly")
    with tempfile.TemporaryDirectory(prefix="dolly-check-", dir=Path("/tmp").resolve()) as directory:
        site = Site(directory)
        intruder = ROOT / "conformance/confinement"
        package = site.root / "intruder"
        shutil.copytree(intruder, package)
        shutil.copy(ROOT / "sdk/python/dolly_module.py", package)
        site.dolly("package", "install", package)
        sdk = (ROOT / "sdk/python/dolly_module.py").read_text()
        for name, program in PROGRAMS.items():
            # Fail instead of exhausting host resources if the limit is broken.
            program += "time.sleep(2)\nraise RuntimeError('the limit was not enforced')\n"
            site.package(f"greedy-{name}", {"run": {"runtime": "python", "entry": "main.py"},
                                            "ports": {"in": [], "out": []}},
                         {"main.py": program, "dolly_module.py": sdk})
        abstract = f"dolly-check-{os.getpid()}"
        with server(socket.AF_INET, ("127.0.0.1", 0)) as (_, port), \
                server(socket.AF_UNIX, str(site.root / "local.sock")), \
                server(socket.AF_UNIX, "\0" + abstract):
            attack = Attack(site, port, abstract)
            attacks(attack)
            granted(site, attack)
            networked(site, attack)
            listener(site, attack)
            leaves_nothing(site)
            refusals(site, attack)
            limits(site)


if __name__ == "__main__":
    sys.exit(main())
