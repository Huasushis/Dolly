"""Controls a Firefox without a window, for tests of the web console.

Speaks WebDriver BiDi, which Firefox offers by itself, over a WebSocket. Both
are done here with the standard library, as far as the tests need them. The
browser has a new profile in a temporary directory and knows nothing about the
one of the user.
"""

import base64
import json
import os
import re
import secrets
import shutil
import signal
import socket
import struct
import subprocess
import threading
import time
from pathlib import Path

PREFERENCES = {
    "remote.active-protocols": 1,
    "dom.ipc.processCount": 1,
    "browser.shell.checkDefaultBrowser": False,
    "browser.startup.page": 0,
    "browser.aboutConfig.showWarning": False,
    "datareporting.policy.dataSubmissionEnabled": False,
    "toolkit.telemetry.enabled": False,
    "app.update.enabled": False,
    "app.normandy.enabled": False,
    "network.captive-portal-service.enabled": False,
    "network.connectivity-service.enabled": False,
    "browser.safebrowsing.downloads.enabled": False,
    "services.settings.server": "data:,",
    "intl.accept_languages": "en",
}


class WebSocket:
    """A client for text messages, without extensions."""

    def __init__(self, port, path):
        self.socket = socket.create_connection(("127.0.0.1", port), 30)
        self.file = self.socket.makefile("rb")
        key = base64.b64encode(secrets.token_bytes(16)).decode()
        self.socket.sendall(
            f"GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\n"
            f"Connection: Upgrade\r\nSec-WebSocket-Key: {key}\r\n"
            "Sec-WebSocket-Version: 13\r\n\r\n".encode())
        answer = self.file.readline()
        while self.file.readline().strip():
            pass
        if b" 101 " not in answer:
            raise ConnectionError(answer.decode())

    def send(self, text, opcode=1):
        data = text.encode()
        mask = secrets.token_bytes(4)
        size = len(data)
        if size < 126:
            head = struct.pack("!BB", 0x80 | opcode, 0x80 | size)
        elif size < 65536:
            head = struct.pack("!BBH", 0x80 | opcode, 0x80 | 126, size)
        else:
            head = struct.pack("!BBQ", 0x80 | opcode, 0x80 | 127, size)
        masked = bytes(b ^ mask[i % 4] for i, b in enumerate(data))
        self.socket.sendall(head + mask + masked)

    def receive(self):
        message = b""
        while True:
            first, second = self.file.read(2)
            size = second & 0x7F
            if size == 126:
                size, = struct.unpack("!H", self.file.read(2))
            elif size == 127:
                size, = struct.unpack("!Q", self.file.read(8))
            data = self.file.read(size)
            opcode = first & 0x0F
            if opcode == 8:
                raise ConnectionError("the browser has closed the connection")
            if opcode == 9:
                self.send(data.decode(), 10)
            elif opcode in (0, 1):
                message += data
                if first & 0x80:
                    return message.decode()


class Browser:
    @staticmethod
    def program():
        return shutil.which("firefox")

    def __init__(self, directory, width=1280, height=900):
        profile = Path(directory) / "profile"
        profile.mkdir()
        lines = [f"user_pref({json.dumps(k)}, {json.dumps(v)});" for k, v in PREFERENCES.items()]
        (profile / "user.js").write_text("\n".join(lines))
        command = [self.program(), "--headless", "--no-remote", "--profile", str(profile),
                   "--remote-debugging-port", "0", "about:blank"]
        environment = {**os.environ, "HOME": str(directory), "MOZ_CRASHREPORTER_DISABLE": "1",
                       "XDG_RUNTIME_DIR": str(directory)}
        self.process = subprocess.Popen(command, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE,
                                        text=True, env=environment, start_new_session=True)
        self.count = 0
        #: Errors that scripts of the page did not handle, and refusals of the policy.
        self.complaints = []
        try:
            guard = threading.Timer(60, self.kill)
            guard.start()
            for line in self.process.stderr:
                if found := re.search(r"WebDriver BiDi listening on ws://127\.0\.0\.1:(\d+)", line):
                    break
            else:
                raise RuntimeError("the browser did not start")
            guard.cancel()
            threading.Thread(target=self.process.stderr.read, daemon=True).start()
            self.connection = WebSocket(int(found[1]), "/session")
            self.command("session.new", capabilities={})
            self.command("session.subscribe", events=["log.entryAdded"])
            self.context = self.command("browsingContext.getTree")["contexts"][0]["context"]
            self.command("browsingContext.setViewport", context=self.context,
                         viewport={"width": width, "height": height})
        except BaseException:
            self.kill()
            raise

    def kill(self):
        # Its own session, so this reaches its helpers and nobody else.
        try:
            os.killpg(self.process.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        self.process.wait()

    def command(self, method, **parameters):
        self.count += 1
        self.connection.send(json.dumps({"id": self.count, "method": method, "params": parameters}))
        while True:
            answer = json.loads(self.connection.receive())
            if answer.get("method") == "log.entryAdded":
                entry = answer["params"]
                if entry["level"] == "error":
                    self.complaints.append(entry["text"])
            if answer.get("id") == self.count:
                if answer["type"] == "error":
                    raise RuntimeError(f"{method}: {answer['error']}: {answer['message']}")
                return answer["result"]

    def open(self, url):
        self.command("browsingContext.navigate", context=self.context, url=url, wait="complete")

    def reload(self):
        """Returns when the new page is there. `location.reload()` would return
        at once, and what follows could still see the old page."""
        self.command("browsingContext.reload", context=self.context, wait="complete")

    def run(self, script, *values):
        """The value of an expression, in which `args` holds `values`."""
        code = f"(async (...args) => JSON.stringify((await ({script})) ?? null))"
        answer = self.command(
            "script.callFunction", functionDeclaration=code, awaitPromise=True,
            target={"context": self.context},
            arguments=[self.remote(v) for v in values])
        if answer["type"] == "exception":
            raise RuntimeError(answer["exceptionDetails"]["text"])
        return json.loads(answer["result"]["value"])

    @staticmethod
    def remote(value):
        kind = {str: "string", bool: "boolean", int: "number"}[type(value)]
        return {"type": kind, "value": value}

    def until(self, script, *values, within=20):
        deadline = time.monotonic() + within
        while not (found := self.run(script, *values)):
            if time.monotonic() > deadline:
                page = self.run("document.body.innerText")
                raise AssertionError(f"never true: {script} {values}\n{page}\n{self.complaints}")
            time.sleep(0.05)
        return found

    #: An element that can be seen, by selector and by text in it.
    FIND = """[...document.querySelectorAll(args[0])].find(
        (e) => e.getClientRects().length && !e.disabled && (e.textContent + (e.ariaLabel ?? '')).includes(args[1]))"""

    def place(self, selector, text=""):
        """The middle of an element, after it was moved into view."""
        return self.until(f"""(() => {{
            const e = {self.FIND};
            if (!e) return null;
            e.scrollIntoView({{ block: "center", inline: "center" }});
            const r = e.getBoundingClientRect();
            return [Math.round(r.x + r.width / 2), Math.round(r.y + r.height / 2)];
        }})()""", selector, text)

    def pointer(self, *steps):
        moves = [{"type": "pointerMove", "x": s[0], "y": s[1], "duration": 40}
                 if isinstance(s, (list, tuple)) else {"type": s, "button": 0} for s in steps]
        self.command("input.performActions", context=self.context, actions=[
            {"type": "pointer", "id": "mouse", "actions": moves}])

    def click(self, selector, text=""):
        self.pointer(self.place(selector, text), "pointerDown", "pointerUp")

    def drag(self, start, end):
        middle = [(start[0] + end[0]) // 2, (start[1] + end[1]) // 2]
        self.pointer(start, "pointerDown", middle, end, "pointerUp")

    def press(self, *keys):
        actions = [{"type": kind, "value": key} for key in keys for kind in ("keyDown", "keyUp")]
        self.command("input.performActions", context=self.context, actions=[
            {"type": "key", "id": "keyboard", "actions": actions}])

    def fill(self, selector, value, text=""):
        """Sets a control as if somebody had typed, and leaves it."""
        self.until(f"""(() => {{
            const e = {self.FIND};
            if (!e) return false;
            e.focus();
            if (e.type === "checkbox") e.checked = args[2] === "true"; else e.value = args[2];
            for (const n of ["input", "change"]) e.dispatchEvent(new Event(n, {{ bubbles: true }}));
            return true;
        }})()""", selector, text, value)

    def screenshot(self, file):
        answer = self.command("browsingContext.captureScreenshot", context=self.context,
                              origin="document")
        Path(file).write_bytes(base64.b64decode(answer["data"]))
