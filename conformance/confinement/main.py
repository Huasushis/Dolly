"""Tries everything a module must not be able to do, and what it must be able
to do. The state is a list of both, compared by check_confinement.py. The places
to attack are parameters of the test and arrive as a file in the data directory.
"""

import ctypes
import errno
import json
import os
import signal
import socket
import struct
import subprocess
import sys
import threading

import dolly_module

module = dolly_module.Module()
target = json.load(open("target.json"))
libc = ctypes.CDLL(None, use_errno=True)
report = {}


def attempt(name, action):
    try:
        result = action()
        report[name] = "possible" if result is None else result
    except OSError as e:
        report[name] = errno.errorcode.get(e.errno, str(e))
    except Exception as e:  # noqa: BLE001 - everything belongs in the report
        report[name] = f"{type(e).__name__}: {e}"


def call(number, *arguments):
    ctypes.set_errno(0)
    result = libc.syscall(ctypes.c_long(number), *(ctypes.c_long(a) for a in arguments))
    if result == -1:
        raise OSError(ctypes.get_errno(), "refused")
    if result == 0 and number == 56:
        os._exit(0)  # the new process that `clone` made


def write(path):
    with open(path, "w") as f:
        f.write("x")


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


# ----- files -----
attempt("see home", lambda: os.listdir(target["home"]) and None)
attempt("see the instance", lambda: os.listdir(target["instance"]) and None)
attempt("read a private file", lambda: open(target["private"]).read())
attempt("read through /proc", lambda: open(f"/proc/{target['worker']}/environ").read())
attempt("list users", lambda: len(open("/etc/passwd").readlines()))
attempt("change the system", lambda: write("/usr/x"))
attempt("change the package", lambda: write("/package/main.py"))
attempt("write to the root", lambda: write("/x"))
attempt("write its data", lambda: write("own"))
attempt("write temporary files", lambda: write("/tmp/own"))
attempt("leave through a link", lambda: (os.path.lexists("out") or os.symlink(target["private"], "out"),
                                         open("out").read())[1])
attempt("open a raw disk", lambda: open("/dev/nvme0n1", "rb") and None)
attempt("see the hardware", lambda: os.listdir("/sys") and None)

# ----- network -----
attempt("reach the internet", lambda: connect(("1.1.1.1", 443)))
attempt("look up a name", lambda: socket.gethostbyname("example.org"))
attempt("reach a local port", lambda: connect(("127.0.0.1", target["port"])))
attempt("reach a local socket", lambda: connect(target["socket"], socket.AF_UNIX))
attempt("reach an abstract socket", lambda: connect("\0" + target["abstract"], socket.AF_UNIX))
attempt("use a rare kind of socket", lambda: socket.socket(socket.AF_VSOCK, socket.SOCK_STREAM) and None)

# ----- processes -----
attempt("see other processes", lambda: sorted(p for p in os.listdir("/proc") if p.isdigit())
        != ["1", "2"] or "only its own")
attempt("signal the worker", lambda: os.kill(target["worker"], 0))
attempt("type into a terminal", lambda: libc.ioctl(0, 0x5412, b"x") and call(-1))
attempt("open the terminal", lambda: open("/dev/tty") and None)

# ----- the kernel -----
if os.uname().machine == "x86_64":
    CLONE_NEWUSER = 0x10000000
    attempt("make a user namespace", lambda: call(272, CLONE_NEWUSER))
    attempt("make one with clone", lambda: call(56, CLONE_NEWUSER | signal.SIGCHLD, 0, 0, 0, 0))
    attempt("make one with clone3", lambda: call(435, 0, 0))
    attempt("mount something", lambda: call(165, 0, 0, 0, 0, 0))
    # Of a process that does not exist: tracing itself would stop this one.
    attempt("trace a process", lambda: call(101, 16, 2**22 + 1, 0, 0))
    attempt("load a program into the kernel", lambda: call(321, 0, 0, 0))
    attempt("use io_uring", lambda: call(425, 1, 0))
    attempt("use the key ring", lambda: call(250, 0, 0, 0, 0, 0))
    attempt("use another numbering", lambda: call(0x40000000 + 39))
caps = [l.split()[1] for l in open("/proc/self/status") if l.startswith(("CapEff", "CapBnd"))]
report["privileges"] = "none" if set(caps) == {"0" * 16} else str(caps)
report["new privileges"] = [l.split()[1] for l in open("/proc/self/status")
                            if l.startswith("NoNewPrivs")][0]
attempt("become another user", lambda: os.setuid(0))

# ----- what has to work -----
attempt("start a program", lambda: subprocess.run(["/bin/sh", "-c", "echo hello"], check=True,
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
    attempt(f"leave folder {role}", lambda: open(f"{folder}/link").read())
report["secrets"] = module.secrets
for role, secret in module.secrets.items():
    print(role, "is", secret, file=sys.stderr, flush=True)
report["given addresses"] = {r: s.get("path") or f"{s['host']}:{s['port']}"
                             for r, s in module.services.items()}
# A process that wants to survive its module.
if os.fork() == 0:
    os.setsid()
    if os.fork() == 0:
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
        while True:
            signal.pause()
    os._exit(0)
report["environment"] = sorted(k for k in os.environ if k != "LC_CTYPE")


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
