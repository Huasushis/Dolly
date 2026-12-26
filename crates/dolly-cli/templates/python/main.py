import dolly_module

# Every port from dolly-package.json, with the formats read or sent there.
module = dolly_module.Module(inputs={"x": ["json"]}, outputs={"y": ["json"]})


@module.on_message("x", sends="y")
def multiply(step):
    # Saved together when this function returns: the state, the removal of the
    # message, and the message sent.
    step.state = (step.state or 0) + 1
    result = step.message.data["value"] * module.values["factor"]
    step.send("y", {"value": result, "number": step.state})


module.run()
