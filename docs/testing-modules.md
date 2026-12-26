# Testing a module

```sh
dolly module test my-module                   # every case in my-module/tests
dolly module test my-module --only restart -v # one case, with the module's output
```

A test case runs your real program as a real process, with the same storage and
scheduling as in an instance. Only its neighbours are replaced: the test sends
to the inputs and receives from the outputs. Cases run in temporary directories
and do not touch installed packages or instances.

A case is a JSON file in the `tests` directory of the package:

<!-- file: examples/packages/tally/tests/asks-the-service.json -->
```json
{
  "format": 1,
  "summary": "The bound service replaces the factor",
  "set": {"factor": 2},
  "services": {"scale": [{"receive": "SCALE/1\n", "send": "SCALE/1 3\n"}]},
  "steps": [
    {"send": {"in": "x", "data": {"v": 5}}},
    {"expect": {"out": "sum", "data": {"sum": 15}}}
  ]
}
```

| Field | Meaning |
|---|---|
| `format` | `1` |
| `summary` | What the case shows, for people |
| `set` | Parameters, as in a template |
| `unconnected` | Ports that nothing is connected to, for example `["sum"]` |
| `services` | Stand-ins for services, by role, see below |
| `folders` | Contents of the folders the module is given: `{"photos": {"a.txt": "text"}}`. The folder is new for every case |
| `secrets` | Secrets by role: `{"token": "text"}` |
| `timeoutMs` | Limit for each step. 5000 if absent |
| `steps` | What happens, one after the other |

## Steps

| Step | Effect |
|---|---|
| `{"send": {"in": "x", "data": {…}}}` | Sends a message to an input. `type` and `alt` are possible as in any message. Waits for room if the module is slow |
| `{"expect": {"out": "y", "data": {…}}}` | Waits for the next message of an output and compares it exactly |
| `{"expectState": {"at": "/total", "is": 5}}` | Waits until the saved state has this value. `at` is a place inside the state, written as a JSON Pointer. Without it the whole state is compared |
| `{"expectIdle": {}}` | Waits until the module has nothing left to do |
| `{"expectNothing": {"out": "y"}}` | Waits until the module has nothing left to do, and fails if a message was sent |
| `{"action": {"name": "recount", "values": {"from": 3}}}` | Asks the module to carry out an [action](files.md#actions), and waits until it has |
| `{"connect": {"listener": "web", "send": "…", "receive": "…"}}` | Connects to a listener of the module, sends the text, and compares the beginning of the answer. Every listener in the manifest has an address in a test |
| `{"expectFile": {"folder": "photos", "name": "b.txt", "is": "…"}}` | Waits until a file in a folder has exactly this text |
| `{"restart": {}}` | Stops the process in an orderly way. A new one continues |
| `{"restart": {"kill": true}}` | Kills the process at once, as a crash would |

For attachments, `send` and `expect` have a field `attachments`, with the contents
as text. `text` and `times` stand for a repeated text:

```json
{"send": {"in": "photo", "data": {"name": "a"}, "attachments": {"image": {"text": "0123456789", "times": 20000}}}}
```

A module with a pending timer always has something left to do, so `expectIdle` and
`expectNothing` do not fit modules that use `every`.

A case fails if a step does not succeed in time or the module fails. The step,
the difference and the output of the module are then shown.

## Testing a restart

This is the most valuable case for a module with a state. The template of a new
package contains one:

<!-- file: crates/dolly-cli/templates/tests/survives-restart.json -->
```json
{
  "format": 1,
  "summary": "Continues counting after the process was killed",
  "steps": [
    {"send": {"in": "x", "data": {"value": 1}}},
    {"expect": {"out": "y", "data": {"value": 2, "number": 1}}},
    {"restart": {"kill": true}},
    {"send": {"in": "x", "data": {"value": 1}}},
    {"expect": {"out": "y", "data": {"value": 2, "number": 2}}},
    {"expectState": {"is": 2}}
  ]
}
```

The moment of the kill is random with respect to your program. That is no
reason for a test that sometimes fails: a step is saved completely or not at
all, so the result must be the same either way. If such a case fails now and
then, the module has a mistake that would show up in use.

If a case needs a certain moment, wait for it with `expectState` before the
restart.

## Services

A stand-in is a list of exchanges. For each connection it receives exactly the
given text, answers, and closes. Every connection uses the same list:

```json
{"scale": [{"receive": "SCALE/1\n", "send": "SCALE/1 3\n"}]}
```

A role that is required in the manifest needs a stand-in in every case. A role
without one is not bound, which is how you test that the module works without
the service.

For protocols that are more complex, test your client code with the tools of
your language, and use a case only for the connection to Dolly.

## In continuous integration

`dolly module test` ends with status 0 if every case succeeds. `--json` prints
the results for programs.
