"""Counts words slowly, several texts at once, without losing one.

Shows: slow work next to the message loop. A text is first moved from the input
into the state, in one step. From then on it is a job. Jobs that were not
finished when the process ended are found in the state and started again. The
number of jobs is limited, so waiting texts stay in the input and the sender is
slowed down.
"""

import time

import dolly_module

module = dolly_module.Module(inputs={"text": ["text"]}, outputs={"count": ["json"]})


def count(text):
    time.sleep(module.values["delayMs"] / 1000)
    return len(text.split())


def start(ref, text):
    module.in_background(lambda: count(text), lambda step, result: done(step, ref, result.result()))


def done(step, ref, words):
    step.state["finished"].append(words)
    del step.state["jobs"][ref]


@module.on_start
def resume(step):
    step.state = step.state or {"jobs": {}, "finished": []}
    for ref, text in step.state["jobs"].items():
        start(ref, text)


@module.on_message("text")
def accept(step):
    if len(step.state["jobs"]) >= module.values["parallel"]:
        step.keep()
        return
    text = " ".join(step.message.data.values())
    step.state["jobs"][step.message.ref] = text
    start(step.message.ref, text)


@module.on_writable("count")
def report(step):
    if step.state["finished"]:
        step.send("count", {"words": step.state["finished"].pop(0)})


module.run()
