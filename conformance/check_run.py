"""Runs whole instances through the command line and disturbs them.

Covers what unit tests cannot: foreign clients, killed hosts, processes that a
module leaves behind, and services on the network that are slow, wrong or gone.
Only processes started here are ever killed.
"""

import asyncio
import json
import os
import random
import signal
import subprocess
import sys
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

from common import ROOT, build_binary, service_directory

TEMPLATE = json.loads((ROOT / "examples/templates/two-meters.json").read_text())


class Site:
    """A temporary home for packages and instances."""

    def __init__(self, directory):
        self.root = Path(directory)
        self.home = self.root / "home"

    def dolly(self, *arguments, check=True):
        command = [str(DOLLY), "--home", str(self.home), "--json", *map(str, arguments)]
        done = subprocess.run(command, capture_output=True, text=True, timeout=120)
        if check and done.returncode != 0:
            raise AssertionError(f"{command}: {done.returncode}\n{done.stdout}{done.stderr}")
        return done

    def package(self, name, manifest, files):
        directory = self.root / f"package-{name}"
        directory.mkdir()
        manifest = {"format": 1, "name": name, "release": "1.0.0", "stateFormat": 1, **manifest}
        (directory / "dolly-package.json").write_text(json.dumps(manifest))
        for file, text in files.items():
            (directory / file).write_text(text)
        self.dolly("package", "install", directory)

    def examples(self):
        self.dolly("package", "install", *(ROOT / "examples/packages").iterdir())

    def init(self, name, template):
        file = self.root / f"{name}.json"
        file.write_text(json.dumps(template))
        self.dolly("init", self.root / name, file)
        return self.root / name

    def deployment(self, name, service):
        file = self.root / f"deploy-{name}.json"
        service = {"protocol": "scale-1", "timeout_ms": 5000, **service}
        file.write_text(json.dumps({
            "format": 1, "zone": "host", "networks": [],
            "services": {"factor": service}, "bindings": {"U": {"scale": "factor"}}}))
        return file

    def settle(self, root, *arguments, check=True):
        """Runs an instance until nothing is left to do."""
        done = self.dolly(
            "run", root, "--until-idle", "--deadline", 60, "--quiet", *arguments, check=check)
        return json.loads(done.stdout)


def states(report):
    return [m["state"]["total"] if isinstance(m["state"], dict) else m["state"]
            for m in report["modules"].values()]


def check_totals(report):
    """Both meters commit one step per message. Each tally reads both meters."""
    left, right, upper, lower = states(report)
    assert left % 2 == right % 3 == 0, (left, right)
    total = sum(range(2, left + 1, 2)) + sum(range(3, right + 1, 3))
    assert (upper, lower) == (2 * total, 5 * total), (left, right, upper, lower)
    count = left // 2 + right // 3
    expected = {"L": left // 2, "R": right // 3, "U": count, "V": count}
    assert {n: m["v"] for n, m in report["modules"].items()} == expected, report
    return count


def module_processes(root):
    """Processes that belong to an instance, found by their environment."""
    mids = {p.name for p in (root / "state/modules").iterdir()}
    found = []
    for directory in Path("/proc").iterdir():
        if directory.name.isdigit():
            try:
                environment = (directory / "environ").read_bytes().split(b"\0")
            except OSError:
                continue
            for entry in environment:
                name, _, value = entry.decode(errors="replace").partition("=")
                if name == "DOLLY_MODULE_ID" and value in mids:
                    found.append(int(directory.name))
    return found


# ----- foreign clients -----

ADAPTER = '''
"""Adds the "goal" that the reference clients expect to their configuration."""
import json, os, sys
config = json.load(os.fdopen(int(os.environ["DOLLY_CONFIG_FD"]), "rb"))
config["goal"] = config["values"]["goal"]
fd = os.memfd_create("config", 0)
os.write(fd, json.dumps(config).encode())
os.lseek(fd, 0, 0)
os.environ["DOLLY_CONFIG_FD"] = str(fd)
here = os.path.dirname(os.path.abspath(__file__))
program = [%r, os.path.join(here, %r)]
os.execvp(program[0], program)
'''


def foreign_clients(site):
    """The clients from the design package, unmodified, against this host."""
    clients = ROOT / "conformance/reference/clients"
    number = {"kind": "int", "min": 0, "max": 1000, "default": 1}
    run = {"runtime": "python", "entry": "adapter.py"}
    for meter in ("peer.py", "meter.cjs"):
        inner = Site(site.root / meter)
        inner.root.mkdir()
        command = "node" if meter.endswith("cjs") else "python3"
        inner.package(
            "meter", {"run": run, "ports": {"in": [], "out": ["v"]},
                      "fields": {"step": number, "goal": number}},
            {"adapter.py": ADAPTER % (command, meter), meter: (clients / meter).read_text()})
        inner.package(
            "tally", {"run": run, "ports": {"in": ["x"], "out": []},
                      "fields": {"factor": number, "goal": number,
                                 "enabled": {"kind": "bool", "default": True}}},
            {"adapter.py": ADAPTER % ("python3", "peer.py"),
             "peer.py": (clients / "peer.py").read_text()})
        template = json.loads(json.dumps(TEMPLATE))
        for goal, expected in ((1, [2, 3, 10, 25]), (2, [4, 6, 30, 75])):
            template["defaults"] = {"meter": {"goal": goal}, "tally": {"factor": 2, "goal": 2 * goal}}
            if goal == 1:
                root = inner.init("a", template)
            else:
                (inner.root / "next.json").write_text(json.dumps(template))
                inner.dolly("apply", root, inner.root / "next.json", "--base", 1)
            report = inner.settle(root)
            assert states(report) == expected, report
            assert {m["phase"] for m in report["modules"].values()} == {"finished"}, report
    return "Python and Node.js reference clients with a startup adapter for goal, two runs each"


# ----- killed hosts -----

def killed_hosts(site):
    """Kill the host at random moments and check the final totals and counts."""
    site.examples()
    template = json.loads(json.dumps(TEMPLATE))
    template["defaults"]["meter"] = {"count": 0}
    root = site.init("a", template)
    rng = random.Random(7)
    rounds = 25
    for _ in range(rounds):
        command = [str(DOLLY), "--home", str(site.home), "run", str(root), "--quiet"]
        host = subprocess.Popen(command, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
        time.sleep(rng.uniform(0.01, 0.35))
        host.send_signal(signal.SIGKILL)
        _, errors = host.communicate()
        assert host.returncode == -signal.SIGKILL, errors
    template["defaults"]["meter"] = {"count": 1}
    (site.root / "next.json").write_text(json.dumps(template))
    site.dolly("apply", root, site.root / "next.json", "--base", 1)
    count = check_totals(site.settle(root))
    assert not module_processes(root)
    return f"{rounds} killed hosts, both totals and counts agree for {count} messages"


def survivor(site):
    """A process of a killed host that the kernel did not end. A new host ends
    it, and leaves processes of other instances alone."""
    site.examples()
    root = site.init("a", TEMPLATE)
    mine = next(p.name for p in (root / "state/modules").iterdir())
    waiting = [subprocess.Popen(["sleep", "60"], env={"DOLLY_MODULE_ID": mid})
               for mid in (mine, mine + "0")]
    try:
        site.settle(root)
        assert waiting[0].wait(1) == -signal.SIGKILL
        assert waiting[1].poll() is None
    finally:
        [p.kill() for p in waiting]
    return "a process left over from a killed host is ended before the next run"


def left_behind(site):
    """A module starts a process that detaches itself. It ends with the module."""
    program = (
        "import os, time, dolly_module\n"
        "if os.fork() == 0:\n"
        "    os.setsid()\n"
        "    if os.fork() == 0:\n"
        "        time.sleep(300)\n"
        "    os._exit(0)\n"
        "module = dolly_module.Module()\n"
        "module.run()\n")
    sdk = (ROOT / "sdk/python/dolly_module.py").read_text()
    site.package("leaver", {"run": {"runtime": "python", "entry": "main.py"},
                            "ports": {"in": [], "out": []}},
                 {"main.py": program, "dolly_module.py": sdk})
    root = site.init("a", {"format": 1, "label": "x", "modules": {
        "M": {"package": "leaver", "label": "M"}}})
    site.settle(root)
    assert not module_processes(root)
    return "a detached process ends with its module"


# ----- services -----

class Service:
    """Answers `SCALE/1` with a number, on this machine only."""

    def __init__(self, number, answer=None, *, first_answer=None):
        self.first_answer = first_answer
        self.answer = answer or f"SCALE/1 {number}\n".encode()
        self.calls = 0
        self.asked = asyncio.Event()
        self.open = asyncio.Event()
        self.open.set()

    async def reply(self, reader, writer):
        try:
            if await reader.readline() == b"SCALE/1\n":
                self.calls += 1
                answer = self.first_answer if self.calls == 1 and self.first_answer else self.answer
                self.asked.set()
                await self.open.wait()
                writer.write(answer)
                await writer.drain()
        except ConnectionError:
            pass
        finally:
            writer.close()

    async def listen(self, host="127.0.0.1", port=0):
        self.server = await asyncio.start_server(self.reply, host, port)
        address = self.server.sockets[0].getsockname()
        return {"kind": "loopback", "host": address[0], "port": address[1]}

    def close(self):
        self.open.set()
        self.server.close()


async def services(site):
    site.examples()
    a, b = site.init("a", TEMPLATE), site.init("b", TEMPLATE)
    settle = lambda *p, **k: asyncio.to_thread(site.settle, *p, **k)

    # Tally checks the scale service before its first input.
    idle = site.init("unused", {"format": 1, "label": "Waiting for input",
                                "modules": {"U": TEMPLATE["modules"]["U"]}})
    wrong_protocol = Service(0, b"OTHER/1 3\n")
    try:
        deployment = site.deployment("unused", await wrong_protocol.listen())
        report = await settle(idle, "--deploy", deployment, check=False)
        upper = report["modules"]["U"]
        assert upper["phase"] == "quarantined" and upper["v"] == 0, report
        assert wrong_protocol.calls == upper["gen"] > 0
    finally:
        wrong_protocol.close()

    # Two instances at once, the same role bound to different ports. One
    # service does not answer yet; everything that does not need it goes on.
    # The startup result cannot stand in for either request made while counting.
    slow, other = Service(3), Service(7, first_answer=b"SCALE/1 2\n")
    slow.open.clear()
    place = await slow.listen()
    waiting = asyncio.create_task(settle(a, "--deploy", site.deployment("a", place)))
    second = await settle(b, "--deploy", site.deployment("b", await other.listen()))
    assert states(second) == [2, 3, 35, 25], second
    await asyncio.wait_for(slow.asked.wait(), 20)
    status = None
    for _ in range(400):
        status = json.loads((await asyncio.to_thread(
            subprocess.run, [sys.executable, "-c", PROBE, str(a)], capture_output=True)).stdout)
        if status["modules"]["V"]["v"] == 2:
            break
    assert status["modules"]["V"]["v"] == 2 and status["modules"]["U"]["v"] == 0, status
    assert status["modules"]["U"]["phase"] == "starting", status
    assert not waiting.done()
    slow.open.set()
    assert states(await waiting) == [2, 3, 15, 25]
    assert slow.calls == other.calls == 3  # one startup check, two messages
    slow.close(), other.close()

    # A correct startup reply cannot guarantee that the service stays healthy.
    changing = Service(0, b"OTHER/1 3\n", first_answer=b"SCALE/1 3\n")
    try:
        file = site.deployment("changed", await changing.listen())
        report = await settle(a, "--deploy", file, check=False)
        upper = report["modules"]["U"]
        assert (upper["phase"], upper["v"], upper["state"]) == ("quarantined", 2, 15), report
        assert changing.calls >= 2 and upper["unread"] >= 2
    finally:
        changing.close()

    # On the same port: nobody, then someone else, then one that never answers.
    # The messages stay with U, and V is not affected.
    fast = site.deployment("fast", {**place, "timeout_ms": 100})
    for number, wrong in enumerate((None, Service(0, b"OTHER/1 3\n"), Service(0))):
        if wrong:
            await wrong.listen(port=place["port"])
            if number == 2:
                wrong.open.clear()
        report = await settle(a, "--deploy", fast, check=False)
        upper = report["modules"]["U"]
        assert (upper["phase"], upper["v"], upper["state"]) == ("quarantined", 2, 15), report
        assert report["modules"]["V"]["phase"] == "ready"
        if wrong:
            wrong.close()
    report = await settle(a, "--deploy", fast, check=False)
    before = report["modules"]
    assert before["U"]["unread"] >= 2

    # The service is back: everything that waited is counted once.
    good = Service(4)
    await good.listen(port=place["port"])
    report = await settle(a, "--deploy", fast)
    good.close()
    left, right, upper, lower = states(report)
    numbers = sum(range(2, left + 1, 2)) + sum(range(3, right + 1, 3))
    assert lower == 5 * numbers and upper == 15 + 4 * (numbers - 5), report

    # IPv6 and a Unix socket.
    six = Service(9)
    try:
        place = await six.listen("::1")
    except OSError as e:
        print(f"SKIPPED IPv6: {e.strerror}", flush=True)
        ipv6 = ""
    else:
        c = site.init("c", TEMPLATE)
        assert states(await settle(c, "--deploy", site.deployment("c", place)))[2] == 45
        six.close()
        ipv6 = ", IPv6"
    runtime = Path(f"/run/user/{os.getuid()}")
    if not runtime.is_dir():
        print(f"SKIPPED Unix socket: {runtime} is unavailable", flush=True)
        return f"service handshake at startup, slow, absent, wrong and silent services, recovery{ipv6}"
    with service_directory() as directory:
        local = Service(11)
        path = directory / "factor.sock"
        server = await asyncio.start_unix_server(local.reply, path)
        d = site.init("d", TEMPLATE)
        deployment = site.deployment("d", {"kind": "unix", "path": str(path)})
        assert states(await settle(d, "--deploy", deployment))[2] == 55
        server.close()
        await server.wait_closed()
    return f"service handshake at startup, slow, absent, wrong and silent services, recovery{ipv6}, Unix socket"


# Asks a running instance for its status over the control socket.
PROBE = """
import json, socket, struct, sys, os
os.chdir(sys.argv[1] + "/run")
s = socket.socket(socket.AF_UNIX)
s.connect("worker.sock")
body = json.dumps({"id": 1, "op": "status", "p": {}}).encode()
s.sendall(struct.pack(">I", len(body)) + body)
f = s.makefile("rb")
size, = struct.unpack(">I", f.read(4))
print(json.dumps(json.loads(f.read(size))["ok"]))
"""

PARTS = [foreign_clients, killed_hosts, left_behind, survivor,
         lambda site: asyncio.run(services(site))]


def run(part):
    with tempfile.TemporaryDirectory(prefix="dolly-check-") as directory:
        started = time.monotonic()
        result = part(Site(directory))
        print(f"ok  {result} ({time.monotonic() - started:.1f} s)", flush=True)


if __name__ == "__main__":
    DOLLY = build_binary("dolly-cli", "dolly")
    with ThreadPoolExecutor(len(PARTS)) as pool:
        for future in [pool.submit(run, part) for part in PARTS]:
            future.result()
