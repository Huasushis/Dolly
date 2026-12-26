# Module protocol, version 1

How a module process and Dolly talk to each other. You need this to write a
module in a language without an SDK, or an SDK. This page is normative: if the
program behaves differently, one of them has a mistake.

The word **host** means the Dolly process that started the module.

## Start of the process

Dolly starts the program from the package manifest, with

- [a file system of its own](confinement.md#what-a-module-sees), with the module's
  data directory as working directory,
- standard input and output connected to the host, for the protocol,
- standard error connected to the module's log,
- a nearly empty environment: `PATH`, `LANG`, `HOME` (the data directory),
  `TMPDIR`, `DOLLY_CONFIG_FD` and `DOLLY_MODULE_ID`.

`DOLLY_CONFIG_FD` is the number of an open file descriptor. Read it to the end.
It contains one JSON object of at most 256 KiB, which does not change while the
process lives:

```json
{
  "format": 1,
  "module": "U",
  "mid": "m-6d0c0f6e",
  "package": "tally",
  "release": "1.0.0",
  "stateFormat": 1,
  "cfg": 1,
  "start": "resident",
  "connected": {"in": ["x"], "out": []},
  "run": "e-51b7a2c4",
  "values": {"factor": 2, "enabled": true},
  "services": {"scale": {"host": "127.0.0.1", "port": 17800, "protocol": "scale-1", "timeout_ms": 3000}},
  "folders": {"photos": "/folders/photos"},
  "secrets": {"token": 5},
  "listeners": {"web": {"fd": 6, "protocol": "http", "host": "127.0.0.1", "port": 8080}}
}
```

| Field | Meaning |
|---|---|
| `module` | Name of the module in the template |
| `mid` | Identity of this module in this instance. Stays the same across restarts. A cloned instance gets new ones |
| `cfg` | Version of the configuration the values come from |
| `start` | `resident`, or `on-demand` if the process may say `bye` when it has no work |
| `connected` | Those of the module's ports that are connected |
| `run` | Identity of this run of the host. All modules of an instance see the same value, and it changes when the host is started again |
| `values` | All parameters |
| `services` | Bound services by role, with `host` and `port`, or `path`. Roles without a service are absent |
| `folders` | Paths of the folders the module was given, by role |
| `secrets` | By role, the number of an open descriptor from which the secret can be read to its end |
| `listeners` | By role, `fd`: the number of a TCP socket that already accepts connections, and the address others use |

Close the descriptors of secrets after reading them, and mark those of listeners as
not inherited. Otherwise programs that the module starts get them, too.

Ignore unknown fields here: later versions may add some.

## Frames

Each direction is a sequence of frames: a length of 4 bytes, unsigned and
big-endian, then exactly that many bytes of JSON in UTF-8. The JSON is one
object. The length is between 1 and 1 048 576. There is no byte order mark and
nothing between frames.

The JSON is strict:

- No repeated keys, no invalid Unicode, no nesting deeper than 32 levels.
- A number without a decimal point or exponent is an integer within ±(2⁵³ − 1).
  Others are finite double-precision numbers.

After a violation the host closes the connection, because it cannot know where
the next frame begins. This counts as a failure of the module.

## Requests

The module sends requests, and the host answers each of them once:

```json
{"id": 7, "op": "get", "p": {}}
```

```json
{"id": 7, "ok": {"clock": 12}}
```

```json
{"id": 7, "error": {"code": "VERSION", "retry": false, "message": "…", "clock": 12}}
```

`id` is a positive integer that is not in use by an unanswered request. Answers
may arrive in a different order than the requests. At most 8 requests may be
unanswered, and only one of them may be `apply`. A request beyond that is refused
with `BUSY`.

`p` is always present. Unknown fields are refused with `BAD_SHAPE`. `message` is
for people; decide by `code`.

**`clock`** is a counter that changes whenever something visible through `get`
changes. It is part of every answer and belongs to the same moment as the rest
of the answer. It starts anew with every connection.

Read your answers. If they are not read for 5 seconds, the host ends the process.

### `hello`

The first request, within 20 seconds of the start:

```json
{"id": 1, "op": "hello", "p": {
  "major": 1, "minor": 0, "features": ["events/1"],
  "in": {"x": ["json"]}, "out": {"sum": ["text", "json"]}
}}
```

`in` and `out` name exactly the ports of the manifest. For each input they list
the formats the module reads, and for each output the formats it may send.

```json
{"id": 1, "ok": {
  "major": 1, "minor": 0, "features": ["events/1"],
  "gen": 3, "rev": 1, "maxFrame": 1048576, "maxValue": 262144, "maxState": 262144
}}
```

| Field | Meaning |
|---|---|
| `minor` | The lower of both numbers. If `major` differs, the connection is closed |
| `features` | The features both sides know. Use nothing that is not listed |
| `gen` | Generation: number of this process of the module. Needed in `apply` |
| `rev` | Version of the connections between modules. Needed in `apply` |
| `maxValue`, `maxState` | Largest message and state in bytes, as compact JSON |

### `get`

`{}` returns the current situation:

| Field | Meaning |
|---|---|
| `v` | Number of steps saved so far, 0 at first |
| `state` | The saved state, `null` at first |
| `gen`, `rev` | As in `hello` |
| `ready` | Inputs with a waiting message |
| `writable` | Outputs that accept any message of permitted size right now |
| `due` | Time of the pending alarm in milliseconds on a clock of the host, or `null` |
| `alarm` | Number of the last alarm that rang, 0 at first |

### `peek`

`{"in": "x"}` returns the first waiting message of an input without removing it,
or `{"empty": true}`.

| Field | Meaning |
|---|---|
| `token` | Names this message in `apply`. Stays the same as long as the message waits, also after a restart |
| `ref` | Identifies the message, the same for all its receivers. May be kept |
| `data` | Entries in a format the input reads |
| `type` | Format of each entry in `data` |
| `alt` | Descriptions, if the input reads `text`. May describe entries that are not in `data` |
| `missing` | Names of entries in other formats |

If an input is connected to several hubs, the one after the last consumed comes
next. As long as nothing is consumed, the answer stays the same.

### `apply`

Saves one step: a new state, and optionally the consumption of one message and
the sending of another. Everything takes effect together or not at all.

```json
{"id": 4, "op": "apply", "p": {
  "gen": 3, "rev": 1, "n": 1,
  "state": {"sum": 4},
  "take": "9f0c…",
  "send": {"out": "sum", "value": {"data": {"sum": 4}}}
}}
```

| Field | Meaning |
|---|---|
| `n` | `v` + 1 |
| `state` | The new state. Always required |
| `take` | Token of the message to consume. Leave it out to consume nothing |
| `send` | A [message](#messages) and its output. Leave it out to send nothing |

The answer contains the new `v` and `staged`: a name for the message sent, or
`null`. It is given only after the step has reached the storage device.

**After a lost answer**, for example when the process was ended, call `get`. If
`v` equals the `n` of the command, it was saved. If it is one less, it was not.
Repeating the identical command with the same `n` is always safe: a command that
was saved already returns its result and changes nothing.

### `status`

`{"ref": "…"}` with a value from `staged` returns `{"status": …}`:

| Status | Meaning |
|---|---|
| `queued` | Saved, not on the hub yet |
| `published` | On the hub or beyond. Receivers get it, or have it already |
| `unknown` | This module sent no such message |

`expired` is reserved, and this host never answers it.

### `wait`

`{"seen": 12, "timeoutMs": 60000}` answers as soon as `clock` differs from
`seen`, with `{"changed": true}`, or after the timeout with `{"changed": false}`.
The timeout is at most 60 000.

Use the `clock` of the answer on which you based your decision to wait. Then no
change can be missed, even if it happened in between:

```text
loop:
    now = get()
    if there is something to do with now: do it, continue
    wait(seen = now.clock)
```

### `wake`

`{"afterMs": 250}` sets an alarm, at most one day ahead, and returns its number
as `alarm`. When it rings, `alarm` in `get` becomes that number and the `clock`
changes. There is one alarm; a new one replaces it, and `{"afterMs": null}`
cancels it. It is lost when the process ends.

An alarm also tells the host that the module is not idle. Set one while you do
something the host cannot see.

### `notify`

`{}` asks for an opportunity to exchange messages and returns `{"accepted": true}`.
It is never necessary, because the host notices by itself.

### `bye`

`{}` ends the connection: open requests are answered first, then this one. Then
end the process with status 0. The module counts as finished.

## Notices

If both sides know the feature `events/1`, the host sends frames nobody asked for:

```json
{"event": "ready", "p": {}}
```

| Event | Meaning |
|---|---|
| `ready` | Something changed, as with `wait`. Several changes may cause one notice |
| `stopping` | Finish and say `bye`. After 5 seconds the process is ended |

Without the feature the host cannot announce that it is stopping, and closes
standard input instead. When standard input ends, end the process.

## Messages

```json
{"data": {"a": 1, "b": "AAEC"}, "type": {"b": "image/png"}, "alt": {"b": "a dot"}}
```

- `data` has 1 to 512 entries with non-empty names. Values are any JSON.
- `type` gives the format of an entry. Without it, strings are `text` and other
  values are `json`. An entry declared `text` must be a string.
- `alt` describes entries in plain text.
- `type` and `alt` only name entries of `data`, and their values are non-empty.
- Every format in use must be listed for the output in `hello`.

## Errors

If a request is refused, nothing was changed.

| Code | Try again? | Meaning |
|---|---|---|
| `WOULD_BLOCK` | yes | The queue of the output is full. Wait until it is in `writable`, then repeat the same command |
| `BUSY` | yes | Too many open requests, or the storage is not available right now. Wait a little, longer each time, then repeat the same command |
| `VERSION` | no | `n` is not `v` + 1. Call `get` |
| `CONFLICT` | no | `n` was already used for a different command |
| `NOT_HEAD` | no | `take` is not the first message of an input. Call `peek` |
| `FENCED` | no | A newer process of this module exists. End |
| `WRONG_REV` | no | The connections have another version. End |
| `NO_ROUTE` | no | The output is not connected |
| `DENIED` | no | No such port in this module |
| `BAD_SHAPE` | no | A field is absent, unknown or wrong |
| `TOO_LARGE` | no | State or message exceeds its limit |
| `UNSUPPORTED` | no | Unknown operation |

## A minimal module

This is all that is needed, in Python without the SDK. It adds up numbers:

<!-- file: conformance/minimal/main.py -->
```python
import json
import os
import struct
import sys

with os.fdopen(int(os.environ["DOLLY_CONFIG_FD"])) as f:
    config = json.load(f)
last_id = 0


def ask(op, **p):
    global last_id
    last_id += 1
    body = json.dumps({"id": last_id, "op": op, "p": p}).encode()
    sys.stdout.buffer.write(struct.pack(">I", len(body)) + body)
    sys.stdout.buffer.flush()
    header = sys.stdin.buffer.read(4)
    if not header:
        sys.exit()  # The host is stopping.
    answer = json.loads(sys.stdin.buffer.read(*struct.unpack(">I", header)))
    if "error" in answer:
        raise RuntimeError(answer["error"])
    return answer["ok"]


hello = ask("hello", major=1, minor=0, features=[], **{"in": {"x": ["json"]}, "out": {}})
while True:
    now = ask("get")
    if "x" in now["ready"]:
        head = ask("peek", **{"in": "x"})
        total = (now["state"] or 0) + head["data"]["v"]
        ask("apply", gen=hello["gen"], rev=hello["rev"], n=now["v"] + 1,
            state=total, take=head["token"])
    else:
        ask("wait", seen=now["clock"], timeoutMs=60000)
```
