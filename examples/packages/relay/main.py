"""A single exchange can keep a loop running across restarts."""
import dolly_module

module = dolly_module.Module(inputs={"receive": ["json"]}, outputs={"send": ["json"]})


@module.on_writable("send")
def begin(step):
    # Save this decision with the first send so a restart cannot start a second exchange.
    if module.values["first"] and step.state is None:
        step.state = 0
        step.send("send", {"number": 0})


@module.on_message("receive", sends="send")
def forward(step):
    # Both the message and the state remain bounded however long this runs.
    number = (step.message.data["number"] + 1) % 1_000_000
    step.state = number
    step.send("send", {"number": number})


module.run()
