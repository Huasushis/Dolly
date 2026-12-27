# Writing a module

[中文](module-guide.zh-CN.md)

A module is a program that receives messages, remembers something, and sends
messages. Dolly starts it, delivers messages to it, stores its state, and starts
it again after a crash. This guide shows how to write one in Python, JavaScript
or Rust. Any other language works too, with the [protocol](protocol.md).

- [Your first module](#your-first-module)
- [What a module sees](#what-a-module-sees)
- [Steps: what is saved together](#steps-what-is-saved-together)
- [Receiving](#receiving)
- [Sending](#sending)
- [State](#state)
- [Time](#time)
- [Slow work](#slow-work)
- [Attachments](#attachments)
- [Actions](#actions)
- [Effects outside Dolly](#effects-outside-dolly)
- [Parameters](#parameters)
- [Network services](#network-services)
- [Folders, secrets and listeners](#folders-secrets-and-listeners)
- [Files and logging](#files-and-logging)
- [When something goes wrong](#when-something-goes-wrong)
- [Publishing and updating a package](#publishing-and-updating-a-package)
- [Differences between the languages](#differences-between-the-languages)
- [Limits](#limits)
- [Checklist](#checklist)

## Your first module

```sh
dolly module new doubler                      # or: --language node
dolly module test doubler
```

For Rust, run the following commands instead. The project includes the
Dolly library in `sdk/`. Cargo may download third-party dependencies on
the first build. Keep the generated `Cargo.lock` to use the same versions later.

```sh
dolly module new doubler --language rust
sh doubler/build.sh
dolly module test doubler/package
```

The Python package contains the following files.

| File | Purpose |
|---|---|
| `dolly-package.json` | Declares ports and parameters: the [manifest](files.md#package-manifest) |
| `main.py` | Your program |
| `dolly_module.py` | The SDK: one file without dependencies. It belongs to your package, so later versions of Dolly cannot break it |
| `tests/*.json` | [Test cases](testing-modules.md), run by `dolly module test` |

The program is short:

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

The same in JavaScript:

<!-- file: crates/dolly-cli/templates/node/main.mjs -->
```js
import { Module } from "./dolly-module.mjs";

// Every port from dolly-package.json, with the formats read or sent there.
const module = new Module({ inputs: { x: ["json"] }, outputs: { y: ["json"] } });

module.onMessage("x", { sends: "y" }, (step) => {
  // Saved together when this function returns: the state, the removal of the
  // message, and the message sent.
  step.state = (step.state ?? 0) + 1;
  const result = step.message.data.value * module.values.factor;
  step.send("y", { value: result, number: step.state });
});

await module.run();
```

And in Rust:

<!-- file: crates/dolly-cli/templates/rust/main.rs.txt -->
```rust
use dolly_module::{Module, Result, json};

fn main() -> Result<()> {
    // Every port from dolly-package.json, with the formats read or sent there.
    let mut module = Module::new(&[("x", &["json"])], &[("y", &["json"])])?;
    let factor = module.config().values["factor"].as_i64().unwrap_or(1);

    module.on_message("x", Some("y"), move |step| {
        // Saved together when this returns `Ok`: the state, the removal of
        // the message, and the message sent.
        let count = step.state.as_u64().unwrap_or(0) + 1;
        step.state = count.into();
        let value = step.message().data["value"].as_i64().ok_or("\"value\" is not an integer")?;
        step.send("y", json!({"value": value * factor, "number": count}))
    });

    module.run()
}
```

To use the module, install the package and connect it to others in a
[template](files.md#instance-template). The [README](../README.md) shows how.

## What a module sees

A module has named **ports**: inputs, where messages arrive, and outputs, where
it sends them. It does not know which other modules exist. Whoever builds an
instance decides what is connected, so the same package works in many places,
and two copies of it can run side by side with different parameters.

A message is not removed when your program receives it. It is removed when your
program says it is done with it.

Every message is a dictionary:

```json
{
  "data": {"title": "Report", "pages": 12, "cover": "iVBORw0KGgo="},
  "type": {"cover": "image/png"},
  "alt": {"cover": "A blue book"}
}
```

`data` holds the values. Strings have the format `text` and all other values
the format `json`, unless `type` says otherwise. An input lists the formats it
can read. Entries in other formats are not delivered, but named in
`step.message.missing`, together with their description from `alt`. A sender
can therefore add an entry in a new format without breaking existing readers.

## Steps: what is saved together

You write **handlers**: functions that Dolly's SDK calls when there is something
to do. One call is one **step**, a transaction on the data of this module. In a
step the handler can

- change `step.state`,
- consume the message it was called for, which happens by default,
- send one message with `step.send`.

When the handler returns, all of this is saved together. If the handler raises
an error or the machine loses power first, nothing is saved, and the same
message is delivered again. So there is never a state that counts a message
twice, or a message that was sent although its cause was not consumed.

Handlers never run at the same time, so they need no locks.

A step can send one message. To send several, put the rest into the state and
send them from an `on_writable` handler, as shown under [Sending](#sending).

## Receiving

```python
@module.on_message("x", sends="y")
def handle(step):
    step.message.data      # the entries this input can read
    step.message.type      # the format of each of them
    step.message.alt       # descriptions
    step.message.missing   # names of entries in other formats
    step.message.ref       # identifies this message, see "Effects outside Dolly"
```

Name the output you send to in `sends`. The handler is then only called while
that output has room. Without it, a full output stops the whole module until
there is room; with it, handlers for other ports continue.

If the handler cannot deal with the message yet, call `step.keep()`. The message
stays first in its input, and the handler is called again after something else
changed. Later messages of that input wait behind it, and after a while the
sender has to wait too. That is intended: it is how a slow module slows down the
ones before it, instead of collecting an endless queue.

Messages from one hub arrive in the order in which they were published, which is
the same for all receivers. If an input is connected to several hubs, they take
turns, and there is no order between them.

An input always has to be consumed by someone. If you do not need a message,
return without doing anything: that consumes it.

## Sending

`step.send(port, data, type=…, alt=…)` sends when the step is saved.

To send without having received anything, use `on_writable`. The handler is
called whenever the output has room:

<!-- file: examples/packages/meter/main.py -->
```python
@module.on_writable("v")
def measure(step):
    state = step.state or {"total": 0, "run": None, "sent": 0}
    if state["run"] != RUN:
        state["run"], state["sent"] = RUN, 0
    if 0 < module.values["count"] <= state["sent"]:
        return
    state["total"] += module.values["step"]
    state["sent"] += 1
    step.state = state
    step.send("v", {"v": state["total"]})
```

If it returns without sending, it is called again only after something changed,
such as an arriving message or a step of another handler. It does not run in a
loop.

An output may be unconnected. `send` then does nothing, so an optional output
needs no special case. `module.connected("y")` tells whether anyone listens, if
producing the message is expensive.

After a step was saved, delivery is certain, but it takes time: the message goes
through the queue of the output, the hub, and the queue of each receiver.

## Continuous two-way communication

Update the client library bundled in each participating package and
publish a new package release before enabling pacing. Declare the output
when registering a message handler. The current clients can consume and
reply in one step even when the last place is reserved for replies.
A producer that only sends must wait. Keeping the input or consuming an
operator action cannot use the reservation. Avoid binding an independent
status output to the same atomic publication as a busy loop.

The [relay example](../examples/packages/relay/main.py) saves the first
send once, then consumes and sends in the same step. If the application
must consume before replying, keep only bounded pending work in state,
define what happens at capacity and use a writable handler to send later.
A writable handler is a capacity notification, not a periodic timer.
See [queue reservations](architecture.md#making-room-for-replies).

## Reading the latest value

Two thermometers can supply the same input. Each output keeps its own
reading, even when both report the same temperature. Use ordinary ports.

```python
# In the thermometer's handler
step.set_current("reading", 21)

# In the display
@display.on_change("readings")
def redraw(step):
    step.state = [r["value"] for r in step.current("readings")]
```

Read an input from any handler. Each step keeps the first snapshot it
reads per input. The change handler runs for an initial non-empty set
and later changes, including withdrawal of the last value. Several updates
can result in one call. Use `on_start` to initialize an empty display as
well. Set `None` to withdraw a value. A reading can survive a restart.
Record a time in the value if freshness matters.

The sending module and output of a message are available as `step.source`
in Python and JavaScript, and `step.source()` in Rust. The two opaque
identifiers match the `source` of a current value for the same reader.
Older hosts do not provide them.

JavaScript uses `step.setCurrent`, `await step.current` and `module.onChange`.
Rust uses `step.set_current`, `step.current` and `module.on_change`.
See [current values](protocol.md#current) for limits and wake-up rules.

## State

`step.state` is any JSON value of up to 256 KiB, and `None` at the very first
start. Change it in place or assign a new one. It survives restarts, crashes and
updates of the package.

- Keep what you need to continue. Variables of your program are lost when it
  ends, and it can end at any time.
- Integers must be within ±(2⁵³ − 1). Send larger ones as strings.
- For more data, use [attachments](#attachments), or files in the working directory
  whose names are in the state. Write the file first, then refer to it. Files are
  not part of the transaction.
- Numbers in the state that others may want to watch can be declared as
  [metrics](files.md#metrics). Your program does nothing for that.
- If a new version of your program needs another layout, see
  [Publishing](#publishing-and-updating-a-package).

## Time

```python
@module.every(60)              # seconds
def report(step): ...

module.call_later(5, handler)  # once
```

Timers live in the process. After a restart, `every` begins again, and
`call_later` is forgotten. For something that must happen at a certain time,
keep that time in the state and set the timer in `on_start`:

```python
@module.on_start
def resume(step):
    if step.state and step.state["remindAt"]:
        module.call_later(max(0, step.state["remindAt"] - time.time()), remind)
```

`on_start` handlers run once per process, before all others.

## Slow work

While a handler runs, the module does nothing else. That is fine for a while:
other modules are not affected, and there is no time limit for a handler. If the
module should stay responsive, or do several things at once, use
`in_background`. The work runs on another thread, and its result becomes a step.

Work in the background is lost if the process ends. So first move the job from
the input into the state, in one step, and restart unfinished jobs at the start:

<!-- file: examples/packages/wordcount/main.py -->
```python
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
```

Note the limit on the number of jobs. Without it, the state would grow until it
exceeds its limit. Jobs that run at the same time can end in any order, so the results
are not in the order of the messages. The complete program is in
[examples/packages/wordcount](../examples/packages/wordcount/main.py).

`call_soon(handler)` turns an event from a thread of your own, such as a message
from a socket, into a step. It may be called from any thread.

## Attachments

An **attachment** is contents that are too large for a message, such as an image, up
to 1 GiB. List the format `bytes/1` for the ports that receive or send them:

```python
from dolly_module import BYTES, Module

module = Module(inputs={"photo": ["json", BYTES]}, outputs={"small": ["json", BYTES]})


@module.on_message("photo", sends="small")
def shrink(step):
    image = step.message.data["image"]              # an Attachment
    smaller = module.store_attachment(resize(image.read()))
    step.send("small", {"image": smaller})
```

What travels in the message is a text that stands for the contents, the **handle**.
Dolly stores the contents once, however many modules receive them, and deletes them
when nobody needs them any more.

The contents can be read as long as the message is waiting. If you need them later,
**hold** the attachment, and keep it in the state:

```python
@module.on_message("cover", sends=None)
def keep_cover(step):
    if step.state and step.state["cover"]:
        step.release(step.state["cover"])
    step.hold(step.message.data["cover"])
    step.state = {"cover": step.message.data["cover"]}
```

Later, `module.attachment(step.state["cover"]).read()` returns the contents, also
after a restart. Work in the background must read an attachment before the step
ends, or hold it.

What you store is lost if the process ends before it was sent or held. That is
harmless, because then the step has not happened either.

## Actions

An **action** is something the person who runs the instance can ask your module to do,
such as clearing a cache. Declare it in the [manifest](files.md#actions) and write a
handler:

```python
@module.on_action("recount")
def recount(step):
    step.state = {"total": count_from(step.action.values["from"])}
```

The action is done when the step is saved, exactly once. If the process ends before
that, the handler runs again. Use actions for exceptional cases. What belongs to
normal work should arrive as a message, and what is always the same is a parameter.

An operator runs `dolly instance action INSTANCE MODULE recount --set from=3`.

## Effects outside Dolly

Dolly guarantees that a step takes effect exactly once **in Dolly's data**. It
cannot undo an e-mail. If the process ends after the mail was sent but before
the step was saved, the handler runs again and sends it again.

There are three ways to deal with this:

1. **Let it repeat**, if it does no harm: writing the same file, setting a value.
2. **Let the other side recognize repetitions.** `step.message.ref` is the same
   every time the message is delivered. Many services accept such a key.
3. **Record the intention first.** One step saves "about to send mail 17", then
   the mail is sent, then another step saves "sent". If the program finds an
   intention without a result at the start, it does not know what happened. It
   must ask the other side or a person, not guess.

## Parameters

Declare them as `fields` in the manifest, with a default for each. Templates can
set them, and Dolly checks the values before anything runs. The program finds
them in `module.values`.

| Kind | Example |
|---|---|
| `int` | `{"kind": "int", "min": 1, "max": 1000, "default": 2}` |
| `bool` | `{"kind": "bool", "default": true}` |
| `choice` | `{"kind": "choice", "options": ["fast", "exact"], "default": "exact"}` |
| `text` | `{"kind": "text", "maxLength": 200, "default": ""}` |

Add a `description` to each. When parameters change, the module is restarted
with the new ones, so they never change while the program runs.

Do not use parameters for passwords. They are stored and displayed.

## Network services

A module cannot reach the network by default. If it needs a service, declare a role
for it, and let whoever runs the instance decide where that service is:

<!-- file: examples/packages/tally/dolly-package.json -->
```text
  "services": {"scale": {"protocol": "scale-1", "required": false}}
```

`module.services.get("scale")` then contains `host` and `port`, or `path` for a
Unix socket, and `timeout_ms`, and is absent if nothing is bound. The addresses
come from a [deployment file](services.md). Use the host name exactly as given: it
is prepared for your module, and also right for certificates. Do not fall back to a guessed address: the user would not notice that the
wrong service is used.

Before calling `run`, check each service you rely on with a small read-only
request. Verify its response in the module, as in the
[tally example](services.md#checking-a-service-at-startup). This check must
leave time to introduce the process to Dolly within 20 seconds.

Use the timeout for the whole operation, including the name lookup. If the
service does not answer, raise an error. The message stays, the module is
restarted after a pause, and tries again.

If the addresses cannot be known in advance, as for a web crawler, write
`"network": true` into the manifest. Your module then only runs for people who
allow it to use their whole network. Many will not, so avoid it if you can.

## Folders, secrets and listeners

Everything else outside the module's own files works the same way: the manifest
names a role, the [deployment file](confinement.md) says what it stands for.

```json
{
  "folders": {"photos": {"write": false, "required": true, "description": "Pictures to sort"}},
  "secrets": {"token": {"required": true, "description": "Key for the album service"}},
  "listeners": {"web": {"protocol": "http", "required": false}}
}
```

| | Python | JavaScript | Rust |
|---|---|---|---|
| Path of a folder | `module.folders["photos"]` | `module.folders.photos` | `module.config().folders["photos"]` |
| Text of a secret | `module.secrets["token"]` | `module.secrets.token` | `module.secret("token")` |
| Socket that accepts connections | `module.listeners["web"]` | `server.listen(module.listeners.web)` | `module.listener("web")` |

Roles that are not `required` may be absent. Ask only for what the module needs:
installing it displays the list. The description helps people to choose the right
folder or key.

Never print or send a secret, and do not keep it in the state. A listener keeps
accepting connections while the module restarts, so clients wait instead of failing.

## Files and logging

- The working directory, which is also `HOME`, belongs to this module alone and
  is kept. `TMPDIR` is for temporary files.
- The package directory cannot be written to. The rest of the user's files does not
  exist for your module, see [what a module sees](confinement.md#what-a-module-sees).
- Whatever you print goes to the module's log. In Rust use `eprintln!`, because
  standard output carries the protocol there. The log is limited to 16 KiB per
  second and keeps about 2 MiB.
- The environment is nearly empty. Do not rely on variables of your shell.
- Processes you start are ended with the module.

## When something goes wrong

| What you do | What happens |
|---|---|
| A handler raises an error | The process ends, nothing of this step is saved, and it starts again after 0.25 s, then 0.5 s |
| It fails three times within a minute | The module is quarantined: it stays off until someone runs `dolly instance restart-module`, or starts the instance again. Its messages wait. Other modules continue |
| The module calls `module.stop()` | It is finished and stays off until the next start of the instance. An on-demand module is started again when a message arrives |
| The program ends in another way | Counted as a failure |
| The user stops the instance | `on_stop` handlers run. After five seconds the process is killed |

There is no need to catch errors in order to survive. Do catch errors that will
occur again for the same message, such as a missing entry: otherwise that
message blocks the module. Decide what to do with it, for example send it to an
output `rejected`, and consume it.

`on_stop` is not called after a crash. Do not put anything important there.

## Publishing and updating a package

A package is a directory. Publish it any way you like. Users install it with
`dolly package install DIRECTORY`, which copies it. It must be self-contained:
for Python and JavaScript, include the libraries you need. For Rust and other
compiled languages, publish a build for each platform.

The `release` has the form `1.2.3`. An installed release never changes: a
different content needs a new number. Instances keep the release they were
created with until somebody changes it.

`stateFormat` is the version of the layout of your state. Dolly only allows an
instance to switch to a release with the same number. So a new release should
read the state of the old one: add entries, and use a default if they are
absent. If that is impossible, increase `stateFormat`. Users then have to start
with a new module.

Removing or renaming a port or parameter breaks existing templates. Adding one
does not, if it has a default and works unconnected.

## Differences between the languages

| Python | JavaScript | Rust |
|---|---|---|
| `Module(inputs=…, outputs=…)` | `new Module({ inputs, outputs })` | `Module::new(&[…], &[…])?` |
| `@module.on_message("x", sends="y")` | `module.onMessage("x", { sends: "y" }, fn)` | `module.on_message("x", Some("y"), fn)` |
| `@module.on_writable("y")` | `module.onWritable("y", fn)` | `module.on_writable("y", fn)` |
| `@module.on_start`, `on_stop` | `module.onStart(fn)`, `onStop` | `module.on_start(fn)`, `on_stop` |
| `@module.every(60)` | `module.every(60, fn)` | `module.every(Duration, fn)` |
| `module.call_later(5, fn)` | `module.callLater(5, fn)` | `module.remote().call_later(Duration, fn)` |
| `module.in_background(work, then)` | `module.inBackground(work, then)` | `module.remote().in_background(work, then)` |
| `module.connected("y")`, `module.stop()` | the same | `module.is_connected("y")`, `module.remote().stop()` |
| `step.state`, `step.message`, `step.send`, `step.keep()` | the same | the same, `step.message()` is a method |
| `@module.on_action("name")`, `step.action.values` | `module.onAction("name", fn)`, the same | `module.on_action("name", None, fn)`, `step.action().values` |
| `step.message.data["image"].read()` | `await step.message.data.image.read()` | `step.attachment("image")?.read()?` |
| `module.store_attachment(contents)` | `await module.storeAttachment(contents)` | `step.remote().store_attachment(&contents)?` |
| `step.hold(a)`, `step.release(a)` | the same | `step.hold(&a)`, `step.release(handle)` |
| `module.attachment(handle)` | the same | `step.remote().attachment(&handle)` |

In JavaScript a handler may be `async`; the step ends when its promise resolves.
In Rust a handler returns a `Result`, and an error has the effect described
above. Inside a handler, `step.remote()` gives access to timers and background
work. All three SDKs pass the same [tests](../conformance/sdk/cases).

An **on-demand** module, `"start": "on-demand"` under `run` in the manifest, has
no process while it has nothing to do. Dolly starts it when a message arrives,
and the SDK ends it after five idle seconds. Use it for modules that are rarely
needed. It cannot wait for timers or connections while it does not run.

## Limits

| | |
|---|---|
| One message | 256 KiB as JSON, 512 entries |
| State | 256 KiB as JSON |
| Attachment | 1 GiB. A module can hold 256 |
| Nesting | 32 levels |
| Ports | 32 inputs and 32 outputs |
| Queue of an output or input | 8 messages or 1 MiB, unless the template says otherwise |
| Package | 20 000 files, 512 MiB, no symbolic links |

For larger data, use [attachments](#attachments).

## Checklist

- [ ] `dolly module check` and `dolly module test` succeed.
- [ ] A test case kills the process in the middle: `{"restart": {"kill": true}}`.
- [ ] Every list and dictionary in the state has a limit.
- [ ] Malformed messages are consumed, not retried forever.
- [ ] Effects outside Dolly may be repeated, or are recorded.
- [ ] Parameters and the package have descriptions.
- [ ] No passwords in parameters, state or log. The log hides a
      [secret](#folders-secrets-and-listeners) only if it is printed exactly.

Dolly keeps your module away from the user's other files and the network, see
[what a module can do](confinement.md).
