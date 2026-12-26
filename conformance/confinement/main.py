"""Check the module's view of the system and access to test resources.

The control run has no confinement. Both runs use files and local servers
set up by check_confinement.py, without reaching the public network.
"""

import errno
import json
import os
import signal
import socket
import stat
import subprocess
import sys
import tempfile
import threading

import dolly_module

module = dolly_module.Module()
target = json.load(open("target.json"))
report = {}


def attempt(name, action):
    try:
        result = action()
        report[name] = "possible" if result is None else result
    except OSError as e:
        report[name] = errno.errorcode.get(e.errno, str(e))
    except Exception as e:  # noqa: BLE001 - everything belongs in the report
        report[name] = f"{type(e).__name__}: {e}"


def write(path):
    with open(path, "x") as f:
        f.write("x")


def temporary_file():
    # Dolly gives the process a private temporary directory in both modes.
    with tempfile.TemporaryFile(dir=os.environ["TMPDIR"]) as f:
        f.write(b"x")


def connect(address, family=socket.AF_INET, text=None):
    with socket.socket(family, socket.SOCK_STREAM) as s:
        s.settimeout(3)
        s.connect(address)
        if text is not None:
            s.sendall(text.encode())
            return s.recv(100).decode() or "closed"


def service(role):
    s = module.services[role]
    if "path" in s:
        return connect(s["path"], socket.AF_UNIX, "ping")
    with socket.create_connection((s["host"], s["port"]), 3) as c:
        c.sendall(b"ping")
        return c.recv(100).decode() or "closed"


# The same temporary files and local servers exist in the control run.
# Never copy file contents or the environment into the test report.
def accessible(path):
    with open(path, "rb"):
        pass


attempt("see home", lambda: os.stat(target["home"]) and None)
attempt("see the instance", lambda: os.stat(target["instance"]) and None)
attempt("read a private file", lambda: accessible(target["private"]))
attempt("write its data", lambda: write("own"))
attempt("write temporary files", temporary_file)
attempt("leave through a link", lambda: (os.symlink(target["private"], "out"),
                                         accessible("out"))[1])
attempt("reach a local port", lambda: connect(("127.0.0.1", target["port"])))
attempt("reach a local socket", lambda: connect(target["socket"], socket.AF_UNIX))
attempt("reach an abstract socket", lambda: connect("\0" + target["abstract"], socket.AF_UNIX))

if target["confined"]:
    # Inspect the mounts and the module's own kernel status. The filter rules
    # themselves are checked in memory without attempting privileged operations.
    for path in ("/", "/usr", "/package"):
        report[f"read-only {path}"] = bool(os.statvfs(path).f_flag & os.ST_RDONLY)
    with os.scandir("/dev") as devices:
        report["no block devices"] = not any(
            stat.S_ISBLK(d.stat(follow_symlinks=False).st_mode) for d in devices)
    report["no hardware directory"] = not os.path.exists("/sys")
    with open("/etc/passwd") as users:
        report["list users"] = sum(1 for _ in users)
    report["only own processes"] = sorted(p for p in os.listdir("/proc") if p.isdigit()) == ["1", "2"]
    report["parent invisible"] = not os.path.exists(f"/proc/{target['worker']}")
    with open("/proc/self/stat") as process:
        report["no controlling terminal"] = process.read().rsplit(")", 1)[1].split()[4] == "0"
    with open("/proc/self/status") as status:
        fields = dict(line.split(":", 1) for line in status if ":" in line)
    report["no privileges"] = all(int(fields[k], 16) == 0 for k in ("CapEff", "CapBnd"))
    report["new privileges disabled"] = fields["NoNewPrivs"].strip() == "1"
    report["system calls filtered"] = fields["Seccomp"].strip() == "2"
    with open("/proc/self/uid_map") as mapping:
        report["one user mapped"] = sum(int(line.split()[2]) for line in mapping) == 1
    if not target["network"]:
        report["only loopback"] = [name for _, name in socket.if_nameindex()] == ["lo"]
        with open("/etc/nsswitch.conf") as settings:
            report["local names only"] = "hosts: files" in settings.read().splitlines()


# ----- what has to work -----
attempt("start a program", lambda: subprocess.run([sys.executable, "-I", "-B", "-c", "print('hello')"], check=True,
                                                 capture_output=True, text=True).stdout.strip())
attempt("start a thread", lambda: (t := threading.Thread(target=lambda: None), t.start(), t.join()) and None)
attempt("share memory", lambda: __import__("multiprocessing").Lock() and None)
attempt("make a pair of sockets", lambda: socket.socketpair() and None)
for role in sorted(module.services):
    attempt(f"use service {role}", lambda: service(role))
for role in sorted(module.folders):
    folder = module.folders[role]
    attempt(f"list folder {role}", lambda: sorted(os.listdir(folder)))
    attempt(f"write to folder {role}", lambda: write(f"{folder}/written"))
    attempt(f"leave folder {role}", lambda: accessible(f"{folder}/link"))
report["secrets"] = sorted(module.secrets)
if module.secrets.get("key") == "s3cret":
    print("key is s3cret", file=sys.stderr, flush=True)
report["given addresses"] = {r: s.get("path") or f"{s['host']}:{s['port']}"
                             for r, s in module.services.items()}
# A process that wants to survive its module.
if target["confined"] and os.fork() == 0:
    os.setsid()
    if os.fork() == 0:
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
        while True:
            signal.pause()
    os._exit(0)


@module.on_start
def save(step):
    step.state = report


if "http" in module.listeners:
    def serve():
        while True:
            connection, _ = module.listeners["http"].accept()
            with connection:
                connection.sendall(b"hello " + connection.recv(100))

    threading.Thread(target=serve, daemon=True).start()

module.run()
