"""Checks the web console of the manager: who may use it, and that it works.

The first part speaks HTTP like an attacker would. The second one uses a real
browser without a window, see `browser.py`, and is skipped where there is none.

    python3 conformance/check_web.py [DIRECTORY]

With a directory, pictures of the pages are stored there.
"""

import http.client
import json
import socket
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from urllib.parse import urlsplit

import check_manager
import check_run
from browser import Browser
from check_manager import ENDLESS, Managed
from common import ROOT, build_binary

CONSOLE = ROOT / "crates/dolly-manager/web"
COMPONENTS = json.loads((ROOT / "examples/templates/two-counters.json").read_text())
BELL = """
import dolly_module

module = dolly_module.Module()


@module.on_action("ring")
def ring(step):
    print("rings", step.action.values["times"], flush=True)


module.run()
"""

KEEP = """
import dolly_module

module = dolly_module.Module(inputs={"i": ["json"]}, outputs={"o": ["json"]})


@module.on_writable("o")
def send(step):
    if module.values["send"] and (step.state or 0) < 2:
        step.state = (step.state or 0) + 1
        step.send("o", {"n": step.state})


@module.on_message("i")
def keep(step):
    step.keep()


module.run()
"""


class WithConsole(Managed):
    def __init__(self, directory):
        super().__init__(directory, "processes")
        settings = {"format": 1, "startWith": "processes", "web": {"listen": "127.0.0.1:0"}}
        (self.home / "manager.json").write_text(json.dumps(settings))

    def web(self, *arguments):
        return json.loads(self.dolly("web", *arguments).stdout)


class Client:
    """Somebody with a program instead of a browser."""

    def __init__(self, url):
        self.address = urlsplit(url).netloc
        self.port = int(self.address.split(":")[1])
        self.cookie = self.token = None

    def send(self, path, body=None, method="POST", **changed):
        headers = {"Host": self.address, "Origin": f"http://{self.address}",
                   "Content-Type": "application/json", "Sec-Fetch-Site": "same-origin"}
        if self.cookie:
            headers |= {"Cookie": self.cookie, "X-Dolly-Token": self.token}
        for name, value in changed.items():
            headers[name.replace("_", "-")] = value
        headers = {k: v for k, v in headers.items() if v is not None}
        connection = http.client.HTTPConnection("127.0.0.1", self.port, timeout=30)
        data = body if isinstance(body, (bytes, type(None))) else json.dumps(body).encode()
        connection.request(method, path, data, headers)
        answer = connection.getresponse()
        text = answer.read()
        connection.close()
        return answer.status, answer.headers, text

    def enter(self, url):
        code = urlsplit(url).fragment.removeprefix("code=")
        status, headers, text = self.send("/login", {"code": code})
        assert status == 200, text
        cookie = headers["Set-Cookie"]
        for part in ("HttpOnly", "SameSite=Strict", "Path=/"):
            assert part in cookie, cookie
        self.cookie = cookie.split(";")[0]
        self.token = json.loads(text)["ok"]["token"]
        return code

    def ask(self, operation, body=None):
        status, _, text = self.send(f"/api/{operation}", body or {})
        answer = json.loads(text)
        return answer["ok"] if status == 200 else (status, answer["error"]["code"])


def requests(site):
    """Only a page of the console with a session gets anything."""
    url = site.web("open")["url"]
    owner = Client(url)
    files = ["/", "/main.js", "/style.css"]
    for path in files:
        status, headers, _ = owner.send(path, method="GET")
        policy = headers["Content-Security-Policy"]
        assert status == 200 and "default-src 'none'" in policy and "unsafe" not in policy
        assert headers["X-Content-Type-Options"] == "nosniff"
        assert headers["Cache-Control"] == "no-store"
    assert owner.send("/../manager.json", method="GET")[0] == 404
    assert owner.ask("list") == (401, "NO_SESSION")
    assert owner.send("/login", {"code": "0" * 32})[0] == 401
    code = owner.enter(url)
    assert owner.send("/login", {"code": code})[0] == 401, "a code works once"

    site.create("one", ENDLESS)
    assert [i["name"] for i in owner.ask("list")["instances"]] == ["one"]
    # Each of these is what another site, or a program without the token, sends.
    for changed, expected in [
        ({"Host": "evil.example"}, 421),
        ({"Host": f"evil.example:{owner.port}"}, 421),
        ({"Origin": "http://evil.example"}, 403),
        ({"Origin": f"http://127.0.0.1:{owner.port + 1}"}, 403),
        ({"Origin": "null"}, 403),
        ({"Origin": None}, 403),
        ({"Sec_Fetch_Site": "cross-site"}, 403),
        ({"Sec_Fetch_Site": "same-site"}, 403),
        ({"Content_Type": "text/plain"}, 403),
        ({"Content_Type": "application/x-www-form-urlencoded"}, 403),
        ({"Cookie": None}, 401),
        ({"X_Dolly_Token": None}, 401),
        ({"X_Dolly_Token": "0" * 32}, 401),
    ]:
        status, _, text = owner.send("/api/list", {}, **changed)
        assert status == expected and b"instances" not in text, (changed, status, text)
    assert owner.send("/api/list", method="GET")[0] == 404
    assert owner.send("/api/list", {}, method="PUT")[0] == 405
    assert owner.send("/api/list", b"{" * 10)[0] == 400
    assert owner.send("/api/list", b'{"a": 1, "a": 2}')[0] == 400
    assert owner.send("/api/list", b" " * (2 << 20))[0] in (400, 413)

    # The console decides about instances, but not about who may use it.
    assert owner.ask("web-open") == (403, "FORBIDDEN")
    assert owner.ask("web-sessions") == (403, "FORBIDDEN")
    assert owner.ask("claim", {"iid": "x", "epoch": "y"})[1] == "UNSUPPORTED"
    done = owner.ask("start", {"instance": "one", "op": "w1"})
    assert done["by"].startswith("web "), done
    assert owner.ask("start", {"instance": "one", "op": "w1"})["op"] == "w1"
    session = site.web("sessions")["sessions"][0]
    assert done["by"] == f"web {session['session']}"
    events = site.ask("events", "one")["events"]
    assert {"start": done["by"], "create": "local"}.items() <= {e["kind"]: e["by"] for e in events}.items()

    guest = Client(url)
    guest.enter(site.web("open", "--read-only")["url"])
    assert guest.ask("status", {"instance": "one"})["name"] == "one"
    for operation in ("stop", "plan", "arrange"):
        answer = guest.ask(operation, {"instance": "one", "op": "g1"})
        assert answer == (403, "FORBIDDEN"), (operation, answer)
    mixed = guest.send("/api/list", {}, Cookie=owner.cookie)
    assert mixed[0] == 401, "secrets of two sessions"

    # A session that is ended gets nothing, not even an answer it waits for.
    site.web("close", session["session"])
    assert owner.ask("list") == (401, "NO_SESSION")
    guest.send("/logout", {})
    assert guest.ask("list") == (401, "NO_SESSION")
    assert site.web("sessions")["sessions"] == []
    return "a session needs a code, a cookie and a token; other sites and guests are refused"


def taken(site):
    """The manager does its work even if the console cannot."""
    port = Client(site.web("open")["url"]).port
    site.manager.terminate()
    assert site.manager.wait(10) == 0
    settings = json.loads((site.home / "manager.json").read_text())
    settings["web"]["listen"] = f"127.0.0.1:{port}"
    (site.home / "manager.json").write_text(json.dumps(settings))
    with socket.create_server(("127.0.0.1", port)):
        command = [str(check_run.DOLLY), "--home", str(site.home), "manager"]
        site.manager = subprocess.Popen(command, stderr=subprocess.PIPE, text=True)
        assert "cannot listen" in site.manager.stderr.readline()
        assert "ready" in site.manager.stderr.readline()
        site.create("one", ENDLESS)
        assert site.ask("start", "one")["state"] == "applied"
        refused = site.dolly("web", "open", check=False)
        assert refused.returncode == 1 and "cannot listen" in refused.stderr, refused
    return "if its port is taken, only the console is missing"


def logic(site):
    owner = Client(url := site.web("open")["url"])
    owner.enter(url)
    table = owner.ask("operations")
    given = {"packages": owner.ask("packages")["packages"], "template": COMPONENTS, **table}
    command = ["node", str(ROOT / "conformance/web_logic.mjs"), str(CONSOLE)]
    done = subprocess.run(command, input=json.dumps(given), capture_output=True, text=True,
                          timeout=60)
    assert done.returncode == 0, done.stderr
    return done.stdout.strip()


def editing(site):
    """The ends of a connection must stay under the pointer throughout a drag."""
    with tempfile.TemporaryDirectory(prefix="dolly-browser-") as directory:
        b = Browser(directory, width=760, height=720)
        try:
            b.open(site.web("open")["url"])
            b.click("a", "New instance")
            b.fill("main input", "narrow")
            for package in ("meter", "tally"):
                b.fill(".tools select", package)
            output = '[data-key="out Meter.v"]'
            target = '[data-key="in Tally.x"]'
            wires = "document.querySelectorAll('.wire').length"
            # The hint used to wrap the toolbar, moving both ends as we pressed.
            start = b.place(output)
            top = "document.querySelector('.canvas').getBoundingClientRect().top"
            before = b.run(top)
            b.pointer(start, "pointerDown")
            assert b.run(top) == before, "pressing a port moved the canvas"
            b.press("\ue00c")  # Escape while still holding the button
            b.pointer(b.place(target), "pointerUp")
            assert b.run(wires) == 0 and not b.run("!!document.querySelector('.connecting')")
            b.click(output)
            b.click(target)
            assert b.run(wires) == 2
            b.click("button", "Undo")
            assert b.run(wires) == 0
            b.click(output)
            b.click(output)
            assert not b.run("!!document.querySelector('.connecting')")
            b.pointer(b.place(output), "pointerDown")
            b.run("window.dispatchEvent(new PointerEvent('pointercancel', {pointerId: 0}))")
            b.pointer("pointerUp")
            assert not b.run("!!document.querySelector('.connecting')")
            start = b.place(output)
            end = b.place(target)
            b.drag(start, end)
            assert b.run(wires) == 2
            b.command("browsingContext.setViewport", context=b.context,
                      viewport={"width": 360, "height": 740})
            b.click("button", "Fit")
            assert b.run("document.documentElement.scrollWidth === innerWidth")
            assert b.run("document.querySelector('.canvas').scrollWidth <= document.querySelector('.canvas').clientWidth + 1")
            b.click("button", "Undo")
            b.click(output)
            b.click(target)
            assert b.run(wires) == 2
            b.run("""document.querySelector('[data-box="Meter"]').focus()""")
            b.press("\ue015")  # Down
            position = """document.querySelector('[data-box="Meter"]').getAttribute("transform")"""
            moved = b.run(position)
            b.reload()
            b.until("document.querySelector('main input')?.value === 'narrow'")
            assert b.run(position) == moved
            b.click("button", "Create")
            b.click(".tabs a", "Connections")
            b.until("!!document.querySelector('.graph')")
            assert b.run(position) == moved, "creating lost the layout"
            assert b.run(wires) == 2
            # Malformed input must leave the drawing and its saved draft intact.
            b.click(".source summary")
            for value, error in [
                (r'{"label":"one","\u006cabel":"two"}', "Duplicate field label"),
                ('{"count":9007199254740993}', "Number out of range"),
                ('{"format":1,"label":"Test","feedback":{}}', "This is not a template"),
            ]:
                b.fill(".source textarea", value)
                b.click(".source button")
                b.until("document.querySelector('.notes').innerText.includes(args[0])", error)
                b.click(".note:last-child button")
                b.until("!document.querySelector('.notes').innerText.includes(args[0])", error)
                assert b.run(wires) == 2
            b.click(".source summary")
            b.fill(".side input", "Changed label")
            b.click("button", "Show what this changes")
            b.until("document.querySelector('.plan').innerText.includes('Changed label')")
            b.click("button", "Discard the draft")
            b.until("document.querySelector('.side input').value !== 'Changed label'")
            # A late preview of an earlier draft must not offer to apply it.
            b.run("""(() => {
                const send = window.fetch;
                window.fetch = async (url, options) => {
                    const response = await send(url, options);
                    if (String(url).endsWith('/api/plan')) await new Promise((go) => { window.release = go; });
                    return response;
                };
            })()""")
            b.click("button", "Show what this changes")
            b.until("!!window.release")
            b.fill(".tools select", "tally")
            b.run("window.release()")
            b.until("!!document.querySelector('button.primary:not(:disabled)')")
            assert not b.run("!!document.querySelector('.plan button')")
            # Reading the live configuration must not load the operator's draft.
            b.click(".source summary")
            b.fill(".source textarea", '{"label":"First","label":"Second"}')
            b.click(".source button")
            b.until("document.querySelector('.notes').innerText.includes('Duplicate field label')")
            b.open(site.web("open", "--read-only")["url"])
            b.until("document.body.innerText.includes('This session can look')")
            assert not b.run("document.querySelector('.notes').innerText.includes('Duplicate field label')")
            # On a narrow screen the first status adds a line to the title.
            # A tab shown before that shift could move under the pointer.
            b.run("""(() => {
                const send = window.fetch;
                window.fetch = async (url, options) => {
                    const response = await send(url, options);
                    if (String(url).endsWith('/api/status') && !window.showStatus) {
                        await new Promise((go) => { window.showStatus = go; });
                    }
                    return response;
                };
            })()""")
            b.click("main table a", "narrow")
            b.until("!!window.showStatus")
            assert not b.run("document.querySelector('.tabs a')?.getClientRects().length")
            b.run("window.showStatus()")
            b.click(".tabs a", "Connections")
            b.until("!!document.querySelector('.graph')")
            assert b.run("document.querySelectorAll('[data-box]').length") == 2
            assert not b.run("!!document.querySelector('.verdict, .port[role], .tools select')")
            assert not b.complaints, b.complaints
        finally:
            b.kill()
    return "clicking, dragging, cancelling and fitting connections on narrow screens"


def console(site, pictures):
    """Creates, starts, changes and stops an instance, all with the browser."""
    sdk = (ROOT / "sdk/python/dolly_module.py").read_text()
    site.package("bell", {
        "summary": "Rings when asked", "run": {"runtime": "python", "entry": "main.py"},
        "ports": {"in": [], "out": []}, "actions": {"ring": {
            "summary": "Ring", "fields": {
                "times": {"kind": "int", "min": 1, "max": 9, "default": 1}}}},
    }, {"main.py": BELL, "dolly_module.py": sdk})
    with tempfile.TemporaryDirectory(prefix="dolly-browser-") as directory:
        b = Browser(directory)
        try:
            return use(site, b, pictures)
        except BaseException:
            if pictures:
                b.screenshot(pictures / "failed.png")
            raise
        finally:
            b.kill()


def use(site, b, pictures):
    def picture(name):
        if pictures:
            b.screenshot(pictures / f"{name}.png")

    def page(text):
        b.until("document.querySelector('main')?.innerText.includes(args[0])", text)

    def wire(start, end):
        """Drags from an output to an input or a hub."""
        ends = [b.place(f'[data-key="{key}"]') for key in (start, end)]
        ends[0] = b.place(f'[data-key="{start}"]')  # the page may have moved
        ends[1] = b.run("(() => { const r = document.querySelector(args[0]).getBoundingClientRect();"
                        "return [Math.round(r.x + r.width / 2), Math.round(r.y + r.height / 2)]; })()",
                        f'[data-key="{end}"]')
        b.drag(*ends)

    url = site.web("open")["url"]
    address = url.split("#")[0]
    b.open(address)
    page("dolly web open")
    b.open(url)
    page("There are no instances yet.")
    b.open(address)  # the session survives, the code is gone
    page("There are no instances yet.")
    assert "code" not in b.run("location.href")

    # A new instance, drawn from nothing.
    b.click("a", "New instance")
    b.fill("main input", "drawn")
    for package in ("meter", "tally", "bell"):
        b.fill(".tools select", package)
    b.click('[data-box="Meter"]')
    b.fill('.side input[min="0"]', "0")  # without end
    wire("out Meter.v", "in Tally.x")
    page("The draft is valid.")
    # A loop is explained, and permitted with one click.
    wire("out Tally.sum", "hub v")
    page("Loop detected · Tally")
    b.click(".verdict button", "Set a budget")
    page("The draft is valid.")
    assert b.run("JSON.parse(document.querySelector('.source textarea').value).feedback") == [
        {"members": ["Tally"], "budget": 1000}]
    # Without the connection, the budget has nothing to do.
    b.until("document.querySelector('[data-key=\"wire Tally.sum → v\"]').focus() ?? true")
    b.press("\ue017")
    page("Tally no longer form a loop")
    b.click(".verdict button", "Remove")
    page("The draft is valid.")
    for _ in range(4):
        b.click("button", "Undo")
    page("The draft is valid.")
    picture("new")
    b.click("button", "Create")
    page("stopped")
    template = site.ask("configuration", "drawn")["template"]
    assert template["hubs"] == {"v": {"from": ["Meter.v"], "to": ["Tally.x"], "capacity": 16}}
    assert template["modules"]["Meter"]["set"] == {"count": 0}
    b.click("button", "Start")
    b.until("document.querySelector('header.title .state').textContent.includes('running')")
    b.until("document.querySelectorAll('.chart .line').length === 2", within=30)
    b.until("[...document.querySelectorAll('.tile strong')].every((e) => e.textContent !== '–')")
    picture("overview")

    b.click("header.title button", "Pause")
    b.until("document.querySelector('.notes').innerText.includes('Modules allowed to exchange messages: none.')")
    b.click("header.title button", "Continue")
    b.until("!!document.querySelector('header.title button:not([hidden])') && "
            "document.querySelector('header.title').innerText.includes('Pause')")
    b.click("tbody button", "New process")
    b.until("document.querySelector('.notes').innerText.includes('Bell started process 2.')")
    assert site.ask("status", "drawn")["worker"]["modules"]["Bell"]["gen"] == 2

    # Changing it while it runs: first the meaning, then the change.
    b.click(".tabs a", "Connections")
    b.click('[data-hub="v"]')
    b.fill('.side input[type="number"]', "3")
    page("The draft differs from version 1")
    b.reload()  # a draft survives that
    page("The draft differs from version 1")
    b.fill(".tools select", "tally")
    wire("in Tally2.x", "hub v")
    page("The draft is valid.")
    b.click("button", "Show what this changes")
    page("New modules:")
    page("New, removed or changed hubs:")
    assert b.run("[...document.querySelectorAll('.plan button')][0].disabled"), "not agreed yet"
    picture("change")
    b.click(".plan .check input")
    b.click(".plan button", "Apply the change")
    b.until("document.querySelector('.notes').innerText.includes('at version 2')")
    now = site.ask("configuration", "drawn")
    assert now["cfg"] == 2 and now["template"]["hubs"]["v"]["capacity"] == 3, now
    assert "Tally2" in now["template"]["modules"]

    # A box can be moved, and stays there.
    x, y = b.place('[data-box="Bell"] .body')
    b.drag([x, y], [x + 80, y + 40])
    moved = b.run("document.querySelector('[data-box=\"Bell\"]').getAttribute('transform')")
    b.until("performance.getEntriesByType('resource').some((r) => r.name.endsWith('/api/arrange'))")
    b.reload()
    b.until("document.querySelector('[data-box=\"Bell\"]')?.getAttribute('transform') === args[0]", moved)

    # Buttons stay where they are when a slow answer comes.
    b.run("""(() => {
        const real = window.fetch;
        const slow = new Promise((go) => { window.answer = go; });
        window.fetch = async (url, options) => {
            if (String(url).endsWith('/api/validate')) await slow;
            return real(url, options);
        };
    })()""")
    b.click(".tabs a", "Overview")
    page("Saved steps")
    b.click(".tabs a", "Connections")
    page("The draft is being checked.")
    where = "document.querySelector('.plan button, button.primary').getBoundingClientRect().y"
    before = b.run(where)
    b.run("window.answer()")
    page("The draft is valid.")
    assert b.run(where) == before, "the button has moved"

    # Somebody else changes the instance: the draft must not undo that.
    b.click('[data-hub="v"]')
    b.fill('.side input[type="number"]', "5")
    other = now["template"]
    other["label"] = "Changed elsewhere"
    (site.root / "other.json").write_text(json.dumps(other))
    plan = site.ask("plan", "drawn", site.root / "other.json")
    site.ask("apply", "drawn", plan["plan"])
    b.click("button", "Show what this changes")
    page("Somebody else has changed this instance")
    b.click("button", "Discard the draft")
    b.until("document.querySelector('textarea.json').value.includes('Changed elsewhere')")

    # Actions, logs, history, events.
    b.click(".tabs a", "Actions")
    b.fill('.card input[type="number"]', "3")
    b.click("button", "Ask for it")
    page("done")
    b.click(".tabs a", "Logs")
    b.fill(".filters select", "Bell")
    b.until("document.querySelector('.log').textContent.includes('rings 3')")
    b.click(".tabs a", "History")
    b.click("tbody tr:last-child button", "Go back to it")
    page("Removed modules, which lose their state:")
    b.click(".plan .check input")
    b.click(".plan button", "Apply the change")
    b.until("document.querySelectorAll('tbody tr').length === 4")
    assert site.ask("configuration", "drawn")["template"]["label"] == "New instance"
    b.click(".tabs a", "Events")
    page("apply")

    # Whoever knows the keyboard only can connect as well.
    b.click(".tabs a", "Connections")
    b.until("document.querySelector('[data-key=\"out Tally.sum\"]')?.focus() ?? "
            "document.activeElement.dataset.key === 'out Tally.sum'")
    b.press("\ue007")
    b.run("document.querySelector('[data-key=\"hub v\"]').focus()")
    b.press("\ue007")
    page("Loop detected · Tally")
    b.click("button", "Discard the draft")

    # The list follows changes that are made elsewhere, without a reload.
    b.click("nav a", "Instances")
    page("running")
    site.create("copies", COMPONENTS)
    page("copies")
    site.ask("stop", "drawn")
    b.until("!document.querySelector('main tbody').innerText.includes('running')")
    picture("list")
    site.ask("start", "copies")
    b.fill("header.top select", "zh")
    page("实例")
    b.open(f"{address}#/instance/copies/connections")
    b.until("document.querySelectorAll('[data-box]').length === 3")
    b.click('[data-box="A"]')
    page("组件 counter 的副本 A")
    picture("copies-zh")
    b.fill("header.top select", "en")
    page("Choose a module or hub to change it.")

    continuous(site, b, address, picture)
    reserved(site, b, address, picture)
    site.web("close")
    page("There is no session, or it has ended")
    assert b.complaints == [], b.complaints
    return "drawing, starting, changing and stopping instances, loop limits and reserved replies in a browser"


def continuous(site, b, address, picture):
    """Close a two-way loop by hand, set its rate and switch it back to a fixed budget."""
    # One initial message. Both tallies consume and forward without growing the value.
    site.create("two-way", {
        "format": 1, "label": "Two-way exchange",
        "modules": {
            "Seed": {"package": "meter", "label": "Seed", "set": {"count": 1}},
            "A": {"package": "tally", "label": "Left", "set": {"enabled": False}},
            "B": {"package": "tally", "label": "Right", "set": {"enabled": False}},
        },
        "hubs": {"seed": {"from": ["Seed.v"], "to": ["A.x"], "capacity": 1}},
    })
    b.open(f"{address}#/instance/two-way/connections")
    for source, target in [("A", "B"), ("B", "A")]:
        b.click(f'[data-key="out {source}.sum"]')
        b.click(f'[data-key="in {target}.x"]')
    b.until("document.querySelector('.verdict').innerText.includes('Loop detected · A, B')")
    b.click(".verdict button", "Run continuously")
    mode = '.loop-limit select'
    burst = '.loop-limit [name="burst"]'
    period = '.loop-limit [name="period_ms"]'
    values = "JSON.parse(document.querySelector('.source textarea').value).feedback"
    b.fill(burst, "2")
    b.fill(period, "350")
    expected = [{"members": ["A", "B"], "pace": {"burst": 2, "period_ms": 350}}]
    assert b.run(values) == expected
    b.fill(mode, "budget")
    assert b.run(values) == [{"members": ["A", "B"], "budget": 1000}]
    b.click(".tools button", "Undo")
    assert b.run(values) == expected
    b.click(".tools button", "Redo")
    assert b.run(values) == [{"members": ["A", "B"], "budget": 1000}]
    b.click(".tools button", "Undo")
    b.reload()
    b.until("document.querySelector(args[0])?.value === '350'", period)
    assert b.run(values) == expected
    b.click("button", "Show what this changes")
    b.until("document.querySelector('.plan').innerText.includes('Continuous · 1 every 350 ms · burst 2')")
    for field, value in [(burst, "0"), (period, "86400001"), (period, "1.5")]:
        b.fill(field, value)
        assert not b.run("document.querySelector(args[0]).validity.valid", field)
        assert not b.run("!!document.querySelector('.plan button')"), "invalid input kept a stale preview"
        b.fill(field, "2" if field == burst else "350")
    b.command("browsingContext.setViewport", context=b.context, viewport={"width": 360, "height": 740})
    b.until("document.querySelector('.verdict').innerText.includes('The draft is valid.')")
    b.click(".tools button", "Fit")
    assert b.run("document.documentElement.scrollWidth === innerWidth")
    b.place(period)
    picture("loop-narrow")
    b.command("browsingContext.setViewport", context=b.context, viewport={"width": 1280, "height": 900})

    def apply(summary, version):
        b.click("button", "Show what this changes")
        b.until("document.querySelector('.plan').innerText.includes(args[0])", summary)
        assert b.run("document.querySelector('.plan button').disabled")
        b.click(".plan .check input")
        b.click(".plan button", "Apply the change")
        b.until("document.querySelector('.notes').innerText.includes(args[0])", f"at version {version}")
        return site.ask("configuration", "two-way")["template"]["feedback"]

    assert apply("Continuous · 1 every 350 ms · burst 2", 2) == expected
    b.reload()
    b.until("document.querySelector(args[0])?.value === '350'", period)
    assert b.run(values) == expected
    b.fill("header.top select", "zh")
    b.until("document.querySelector('.verdict')?.innerText.includes('草稿有效')")
    assert b.run("document.querySelector('.loop-limits').innerText.includes('补充间隔')")
    b.click(".tools button", "适应画布")
    b.place(burst)
    picture("loop-zh")
    b.fill("header.top select", "en")
    b.click(".tabs a", "Overview")
    b.click("header.title button", "Start")
    b.until("document.querySelector('.paced tbody')?.innerText.includes('1 every 350 ms')")
    b.until("Number(document.querySelector('.paced tbody td:last-child')?.textContent) > 2")
    assert not b.run("!!document.querySelector('.paced button, .budget tbody button')")
    assert b.run("document.querySelector('.paced tbody td:nth-child(3)').textContent.endsWith(' / 2')")
    assert site.ask("status", "two-way")["worker"]["levels"]["paced"][0]["published"] > 2
    b.until("document.querySelectorAll('.chart .line').length === 2", within=30)
    b.place(".paced tbody")
    picture("loop-running")
    b.click(".tabs a", "Connections")
    b.fill(mode, "budget")
    b.fill('.loop-limit [name="budget"]', "5")
    assert apply("Continuous · 1 every 350 ms · burst 2 → Fixed budget · 5", 3) == [
        {"members": ["A", "B"], "budget": 5}]
    b.click(".tabs a", "Overview")
    b.until("document.querySelector('.budget tbody button')?.innerText.includes('Refill')")
    assert not b.run("!!document.querySelector('.paced tbody tr')")
    site.ask("stop", "two-way")


def reserved(site, b, address, picture):
    """Queue reservations, automatic rate limits and exhausted budgets are distinct."""
    site.package("keeper", {
        "run": {"runtime": "python", "entry": "main.py"}, "ports": {"in": ["i"], "out": ["o"]},
        "fields": {"send": {"kind": "bool", "default": True, "description": "Send two messages"}},
    }, {"main.py": KEEP, "dolly_module.py": (ROOT / "sdk/python/dolly_module.py").read_text()})
    # Each path has a single slot in the output, hub and input. After two
    # messages, the third slot is reserved for replies. D sends nothing.
    site.create("reserved", {
        "format": 1, "label": "Waiting for readers", "limits": {"queueItems": 1},
        "modules": {m: {"package": "keeper", "label": m, "set": {"send": m != "D"}} for m in "ABCDEF"},
        "hubs": {m: {"from": [f"{m}.o"], "to": [f"{peer}.i"], "capacity": 1}
                 for m, peer in zip("ABCDEF", "BADCEF")},
        "feedback": [
            {"members": ["A", "B"], "pace": {"burst": 4, "period_ms": 100}},
            {"members": ["C", "D"], "pace": {"burst": 4, "period_ms": 100}},
            {"members": ["E"], "pace": {"burst": 1, "period_ms": 86_400_000}},
            {"members": ["F"], "budget": 1},
        ],
    })
    site.ask("start", "reserved")
    b.open(site.web("open", "--read-only")["url"])
    b.until("document.body.innerText.includes('This session can look')")
    b.open(f"{address}#/instance/reserved/overview")
    for text in ("A.o can only send while consuming from A.i", "Space on C.o is reserved for replies",
                 "E.o cannot publish yet · rate limit", "F.o cannot publish yet · the budget"):
        b.until("document.querySelector('main .effects')?.innerText.includes(args[0])", text)
    for module, word in [("E", "rate limited"), ("F", "blocked")]:
        row = f'main tbody a[href$="logs?{module}"]'
        assert b.run("document.querySelector(args[0]).closest('tr').querySelector('.state').innerText.includes(args[1])",
                     row, word)
    assert not b.run("!!document.querySelector('.budget button, .paced button, .effects [data-kind=critical]')")
    assert not site.ask("status", "reserved")["worker"]["interlocked"]
    picture("loop-waiting")
    b.click(".tabs a", "Connections")
    b.until("document.querySelectorAll('.loop-limit').length === 4")
    # Options still match :enabled in Firefox even inside a disabled select.
    controls = ".loop-limit input, .loop-limit select"
    assert b.run("[...document.querySelectorAll(args[0])].filter(e => e.disabled).length", controls) == 11
    assert not b.run("!!document.querySelector('.loop-limit :is(input, select):enabled, .loop-limit button, .verdict')")
    site.ask("stop", "reserved")


def run(part, *arguments):
    with tempfile.TemporaryDirectory(prefix="dolly-check-") as directory:
        started = time.monotonic()
        site = WithConsole(directory)
        site.examples()
        site.start_manager()
        try:
            result = part(site, *arguments)
        finally:
            site.close()
        print(f"ok  {result} ({time.monotonic() - started:.1f} s)", flush=True)


if __name__ == "__main__":
    check_manager.DOLLY = check_run.DOLLY = build_binary("dolly-cli", "dolly")
    PICTURES = Path(sys.argv[1]) if len(sys.argv) > 1 else None
    run(requests)
    run(taken)
    run(logic)
    if Browser.program():
        run(editing)
        run(console, PICTURES)
    else:
        print("SKIPPED the console in a browser: there is no firefox", flush=True)
