# Testing a module

```sh
dolly module test my-module                   # every case in my-module/tests
dolly module test my-module --only restart -v # one case, with the module's output
```

Each case starts with a fresh temporary instance. The test runs your package
as a real process with the same storage and scheduling as in an instance.
A test module sends messages to its inputs and reads its outputs. For a
resident module, the test waits for the initial handshake before the first
step. An on-demand module can remain asleep until it has work.

By default the process is [confined](confinement.md). Services are replaced
by local servers that follow the script in the case. A package that requires
unrestricted network access is refused in this mode. If you disable
confinement with `--unconfined` or `DOLLY_UNCONFINED=1`, the program runs with
your permissions, including access to your files and network. Only use that
mode with programs you trust.

Save each case as a JSON file under the package's `tests` directory.
For example, this case gives the module a service that supplies a factor.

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
| `unconnected` | Ports with no connection, for example `["sum"]`. A name shared by an input and an output disconnects both in a test case |
| `services` | Stand-ins for services, by role, see below |
| `folders` | Contents of the folders the module is given: `{"photos": {"a.txt": "text"}}`. The folder is new for every case |
| `secrets` | Secrets by role: `{"token": "text"}` |
| `timeoutMs` | How long each step may wait, in milliseconds. The default is 5,000. Each step gets its own deadline |
| `steps` | One or more steps, in order |

Use folder and secret roles declared by the package. Use test values for
secrets. File names in `folders` and `expectFile` must be single names
inside the supplied folder. Absolute paths, subdirectories, `.` and `..`
are rejected. The file check reads a regular file and refuses symbolic links.

## Steps

| Step | Effect |
|---|---|
| `{"send": {"in": "x", "data": {…}}}` | Sends a message to an input. `type` and `alt` are possible as in any message. Waits for room if the module is slow |
| `{"expect": {"out": "y", "data": {…}}}` | Waits for the next message of an output and compares it exactly |
| `{"expectState": {"at": "/total", "is": 5}}` | Waits until the saved state has this value. `at` is a place inside the state, written as a JSON Pointer. Without it the whole state is compared |
| `{"expectIdle": {}}` | Waits until the module has nothing left to do |
| `{"expectNothing": {"out": "y"}}` | Waits for the module to become idle and fails if a message is waiting on the declared output `y` |
| `{"expectState": {"at": "/album/a", "missing": true}}` | Waits until this field is absent. A present field with value `null` is checked with `"is": null` |
| `{"action": {"name": "recount", "values": {"from": 3}}}` | Asks the module to carry out an [action](files.md#actions), and waits until it has |
| `{"connect": {"listener": "web", "send": "…", "receive": "…"}}` | Connects to a listener of the module, sends the text, and compares the beginning of the answer. Every listener in the manifest has an address in a test |
| `{"expectFile": {"folder": "photos", "name": "b.txt", "is": "…"}}` | Waits until a file in a folder has exactly this text |
| `{"restart": {}}` | Stops the process in an orderly way. A new one continues |
| `{"restart": {"kill": true}}` | Kills the process at once, as a crash would |

For a state check, give exactly one of `is` and `missing`. The value
`"missing": true` requires a non-empty JSON Pointer in `at` and succeeds
when that pointer does not resolve. A missing parent also makes a child
absent. To check a deletion, first establish that the field was present.
Use `"is": null` to require a present value of `null`.

To send or compare attachments, give their contents as text under
`attachments`. To repeat a piece of text, specify `text` and `times`.
The expanded contents must fit the attachment size limit.

```json
{"send": {"in": "photo", "data": {"name": "a"}, "attachments": {"image": {"text": "0123456789", "times": 20000}}}}
```

A module with a pending timer always has something left to do, so `expectIdle` and
`expectNothing` do not fit modules that use `every`.

A case can fail during startup, while a step is waiting, or during shutdown.
A failed comparison reports its step and the module's recent output. Errors
in the supervisor or database writer also fail the command.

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

The process may be killed at different points on different runs. A step
is saved completely or not at all. Investigate intermittent differences
in the result even if the next run succeeds.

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

The command `dolly module test` requires at least one matching case.
For automated checks, use `--json` and verify the exit status and the
result list. Require exit status 0, exactly one result for each expected
case name and `passed` set to `true` in each result.
