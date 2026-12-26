"""Sends 2, 4, 6, ... (for step 2) as fast as the output accepts them.

Shows: producing messages, parameters, and work that must happen a fixed number
of times per run of the host even if this process is restarted in between.
"""

import dolly_module

module = dolly_module.Module(outputs={"v": ["json"]})
RUN = module.config["run"]


@module.on_writable("v")
def measure(step):
    state = step.state or {"total": 0, "run": None, "sent": 0}
    if state["run"] != RUN:
        state["run"], state["sent"] = RUN, 0
    if state["sent"] == module.values["count"] != 0:
        return
    state["total"] += module.values["step"]
    state["sent"] += 1
    step.state = state
    step.send("v", {"v": state["total"]})


module.run()
