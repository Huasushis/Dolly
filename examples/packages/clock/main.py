"""Sends the time at a regular interval. Shows timers."""

import time

import dolly_module

module = dolly_module.Module(outputs={"tick": ["text", "json"]})


@module.every(module.values["seconds"])
def tick(step):
    step.state = (step.state or 0) + 1
    now = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
    step.send("tick", {"time": now, "number": step.state})


module.run()
