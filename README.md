# Dolly

[中文](README.zh-CN.md)

Dolly runs a set of independent programs, called modules, and carries messages
between them. Each module is written in the language you like, runs as its own
process, and has its own stored state.

What you get:

- **Nothing lost, nothing counted twice.** Receiving a message, changing the
  state and sending a new message are saved together. After a crash or a power
  failure every module continues exactly where it was.
- **One module cannot stop the others.** A slow one slows down only those who
  send to it. A failing one is restarted, and switched off if that does not help.
- **Modules do not know each other.** A template says who is connected to whom.
  The same module can be used many times, with different parameters.
- **No server, no cloud.** One program, one directory per application. No
  network port, unless you switch on the [web console](docs/instances.md#in-a-browser),
  in which you can draw, watch and change your applications.

Dolly runs on Linux, on one machine. It is young: the formats have version 1, but
no release has been published yet.

## Try it

You need Linux, [Rust](https://rustup.rs) to build Dolly, Python 3.11 and Node.js 20
for the examples, and [bubblewrap](docs/confinement.md#requirements), which keeps
modules away from your files.

```sh
git clone https://github.com/Huasushis/Dolly && cd Dolly
cargo install --path crates/dolly-cli --locked
dolly package install examples/packages/meter examples/packages/tally
dolly init demo examples/templates/two-meters.json
dolly run demo --until-idle
```

The template connects two `meter` modules, written in Python, to two `tally`
modules, written in JavaScript. Each meter sends a number, and each tally adds
up what it receives, multiplied by its own factor:

```text
L (adds 2) ──┐         ┌──> U (factor 2)
             ├── H ────┤
R (adds 3) ──┘         └──> V (factor 5)
```

`dolly inspect demo` shows the result: 10 for `U` and 25 for `V`. Run it again, and
the meters continue with 4 and 6, so the sums become 30 and 75.

## Keep a two-way exchange running

Draw the return connection and choose **Continuous** in **Loop limits**.
The [two-way example](examples/templates/two-way.json) shares two initial
publications and earns one more every 500 milliseconds. A fixed budget
still stops at zero. [Run the example and inspect a live loop](docs/instances.md#controlling-a-loop).

## Write your own module

```sh
dolly module new doubler
dolly module test doubler
```

This is a complete module:

<!-- file: crates/dolly-cli/templates/python/main.py -->
```python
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
```

If the process is killed at any point in this function, the message is delivered
again and counted once. Continue with the
**[guide for module authors](docs/module-guide.md)**.

## Documentation

| For | |
|---|---|
| Module authors | [Writing a module](docs/module-guide.md) · [Testing a module](docs/testing-modules.md) · [Protocol](docs/protocol.md), for other languages |
| Users | [Package, template and deployment files](docs/files.md) · [Running instances](docs/instances.md) · [Network services](docs/services.md) · [What a module can do](docs/confinement.md) · [Commands](docs/cli.md) · [Management interface](docs/management.md), for programs |
| Contributors | [How Dolly works](docs/architecture.md) · [What was checked and measured](docs/evidence.md) · [Contributing](CONTRIBUTING.md) |

## What Dolly is not

- Not a virtual machine. Modules are [confined](docs/confinement.md) to what you give
  them, but share the kernel with your other programs.
- Not a distributed system. All modules of an instance run on one machine.
- Not made for very high rates. Each message is written to storage several
  times. An [earlier benchmark](docs/evidence.md#speed) measured median
  throughput of 216 to 1,270 messages per second at full load on one machine,
  depending on message size and the number of module pairs.

## License

[MIT](LICENSE)
