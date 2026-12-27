"""Uses every feature of the Python SDK. See ../README.md."""

import threading
import time
from pathlib import Path

import dolly_module

JSON = ["text", "json"]
module = dolly_module.Module(
    inputs={"echo": JSON, "echoed": JSON, "hold": JSON, "release": JSON, "slow": JSON,
            "later": JSON, "kinds": JSON, "store": [*JSON, dolly_module.BYTES]},
    outputs={
        "echoed": JSON, "held": JSON, "done": JSON, "rung": JSON,
        "seen": [*JSON, "image/png"], "extra": JSON, "stored": [*JSON, dolly_module.BYTES],
    },
)


@module.on_start
def start(step):
    fresh = {"starts": 0, "stops": 0, "echoes": 0, "extras": 0, "ticks": 0,
             "released": 0, "accepted": 0, "jobs": {}, "finished": [], "album": {}, "shown": 0}
    step.state = step.state or fresh
    step.state["starts"] += 1
    if module.values["reading"]:
        step.set_current("echoed", module.values["reading"])
        if step.state["starts"] == 1:
            step.send("echoed", {"v": module.values["reading"]})
    for ref, ms in step.state["jobs"].items():
        work(ref, ms)


@module.on_stop
def stop(step):
    step.state["stops"] += 1


@module.on_change("echo")
def observe(step):
    values = step.current("echo")
    assert step.current("echo") == values
    step.state["readings"] = sorted(x["value"] for x in values)
    step.state["updates"] = step.state.get("updates", 0) + 1


@module.on_message("echo", sends="echoed")
@module.on_message("echoed", sends="echoed")
def echo(step):
    if module.values["checkSource"]:
        assert any(x["source"] == step.source and x["value"] == step.message.data["v"]
                   for x in step.current("echo"))
    print("a line that must not damage the protocol")
    step.state["echoes"] += 1
    step.send("echoed", {"v": step.message.data["v"], "n": step.state["echoes"]})


@module.on_message("hold", sends="held")
def hold(step):
    if step.state["released"] == 0:
        step.keep()
        return
    step.state["released"] -= 1
    step.send("held", step.message.data)


@module.on_message("release")
def release(step):
    step.state["released"] += 1


def work(ref, ms):
    module.in_background(lambda: time.sleep(ms / 1000), lambda step, result: finish(step, ref, result))


def finish(step, ref, result):
    result.result()
    step.state["finished"].append(step.state["jobs"].pop(ref))


@module.on_message("slow")
def slow(step):
    step.state["accepted"] += 1
    step.state["jobs"][step.message.ref] = step.message.data["ms"]
    work(step.message.ref, step.message.data["ms"])


@module.on_writable("done")
def done(step):
    if step.state["finished"]:
        step.send("done", {"ms": step.state["finished"].pop(0)})


@module.on_message("later")
def later(step):
    ms = step.message.data["ms"]
    module.call_later(ms / 1000, lambda step: step.send("rung", {"ms": ms}))


if module.values["ticks"]:

    @module.every(0.05)
    def tick(step):
        if step.state["ticks"] < module.values["ticks"]:
            step.state["ticks"] += 1
            step.send("rung", {"tick": step.state["ticks"]})


@module.on_message("kinds", sends="seen")
def kinds(step):
    m = step.message
    if m.data.get("send") == "typed":
        step.send("seen", {"x": "AAEC"}, type={"x": "image/png"}, alt={"x": "three bytes"})
    else:
        step.send("seen", {"data": m.data, "type": m.type, "alt": m.alt, "missing": m.missing})


@module.on_writable("extra")
def extra(step):
    if step.state["extras"] < module.values["extras"]:
        step.state["extras"] += 1
        step.send("extra", {"number": step.state["extras"]})


@module.on_message("store", sends="stored")
def store(step):
    name, photo = step.message.data["name"], step.message.data["photo"]
    step.state["album"][name] = photo
    step.hold(photo)
    contents = photo.read()
    loud = module.store_attachment(contents.upper())
    step.send("stored", {"name": name, "size": len(contents), "photo": loud})


@module.on_action("show", sends="stored")
def show(step):
    name = step.action.values["name"]
    photo = module.attachment(step.state["album"].pop(name))
    step.release(photo)
    step.state["shown"] += 1
    step.send("stored", {"name": name, "size": len(photo.read()), "photo": photo})


if "shared" in module.folders:
    # The text arrives in one file and leaves, with the secret, in another.
    folder = Path(module.folders["shared"])
    text = (folder / "in.txt").read_text()
    (folder / "out.txt").write_text(f"{text} {module.secrets['key']}")


def talk():
    while True:
        connection, _ = module.listeners["talk"].accept()
        with connection:
            connection.sendall(b"heard " + connection.recv(5))


threading.Thread(target=talk, daemon=True).start()
module.run()
