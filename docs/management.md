# Management interface

<!-- Generated from the program. To update: DOLLY_UPDATE_DOCS=1 cargo test -p dolly-cli reference -->

Everything the manager can be asked. The commands `dolly instance` and `dolly web`
and the [web console](instances.md#in-a-browser) use nothing else. For a script,
`dolly --json instance …` is the simplest way: it prints the answers described here.

A program can also ask directly, over the socket `manager/manager.sock` in the
directory of the manager. A request is a
[frame](protocol.md#frames), as in the protocol for modules:

```json
{"id": 1, "op": "stop", "p": {"instance": "one", "op": "nightly-17", "args": {}}}
```

The answer has the same `id`, and either `ok` with the result or `error` with `code`
and `message`. Requests on one connection are answered one after the other, and a
connection without requests is closed after 30 seconds.

The inner object always has the same parts:

| Part | Meaning |
|---|---|
| `instance` | Name or identity of the instance |
| `op` | Only for changes, and then required: an identifier you choose. The manager answers repeated requests with the saved result while it is retained. See [retention and retries](instances.md#repeating-a-command-safely) |
| `seq` | Only for changes: refuse if the instance is not in the state with this number any more |
| `args` | The fields listed below |

A change is answered with `op`, `by`, `state`, `result` and `request`. `state` is `applied`,
`rejected` or `unknown`. Starting, stopping and restarting an instance can also report
`applying`, `blocked` or `superseded` if another command followed. Restarting a module
can report `blocked` with the reason no replacement started. Look up the saved result
with `operation`. See [pausing exchanges](instances.md#pausing-exchanges) and
[module generations](instances.md#when-a-module-fails) for the receipt fields.

Three **rights** exist, each including those before: `look`, `operate` and `own`. The
socket belongs to your user and has all of them. A session of the web console has
`operate`, or `look` if it was opened with `--read-only`.

## Looking

### `list`

Show all instances: what they should do and what they do. Right: `look`.

### `status`

Show one instance with its modules, queues and counters. About one `instance`. Right: `look`.

### `graph`

Show the connections of a running instance, and which formats its modules understand. About one `instance`. Right: `look`.

### `metrics`

Show measurements in the text format of Prometheus. `instance` is optional. Right: `look`.

### `watch`

Wait for changes of any instance and show them. Right: `look`.

- `after`: text. Place in the changes, as `cursor` in an earlier answer.
- `timeout`: number from 0 to 60. Answer after this many seconds at the latest, 25 if absent.

### `events`

Show what happened to the instances, and who asked for it. `instance` is optional. Right: `look`.

- `after`: number from 0. Only after this number.
- `limit`: number from 1 to 1000. At most this many, 200 if absent.

### `log`

Show the latest diagnostic output of a module. About one `instance`. Right: `look`.

- `module`: name of a module, required
- `lines`: number from 1 to 1000. At most this many, 50 if absent.

### `history`

List the latest configurations. About one `instance`. Right: `look`.

### `configuration`

Show the template of the current or an earlier configuration. About one `instance`. Right: `look`.

- `version`: number from 1. Version, see `history`.

### `actions`

Show what can be asked of the modules, and the latest requests. About one `instance`. Right: `look`.

### `operation`

Look up the result of an earlier operation. Right: `look`.

- `id`: text, required

### `packages`

Show the installed packages with their manifests. Right: `look`.

### `validate`

Check a template, and optionally a deployment file. Right: `look`.

- `template`: [template](files.md#instance-template), required
- `deploy`: [deployment file](files.md#deployment-file). Deployment file: what the modules may use.

### `plan`

Prepare a change and show what it means. Without a template, the current one is kept. About one `instance`. Right: `operate`.

- `template`: [template](files.md#instance-template)
- `version`: number from 1. Go back to the template of this version, see `history`.
- `deploy`: [deployment file](files.md#deployment-file). Deployment file: what the modules may use.

### `operations`

Show this table. Right: `look`.

### `layout`

Where the web console draws the modules. About one `instance`. Right: `look`.

### `web-open`

Make an address that opens the web console once. Right: `own`.

- `read-only`: `true` or `false`. The console can show everything, but change nothing.

### `web-sessions`

List the open sessions of the web console. Right: `own`.

### `web-close`

End one or all sessions of the web console. Right: `own`.

- `session`: text. All if absent.

## Changing

### `apply`

Carry out a planned change. About one `instance`. Right: `operate`.

- `plan`: text, required
- `connections`: `true` or `false`. Allow the change to add or remove modules and connections.
- `within`: number from 0 to 600. Give up if messages on connections that go away are not consumed in this many seconds, 10 if absent.
- `discard`: `true` or `false`. Lose such messages instead of waiting.

### `create`

Create an instance in the manager's directory. `instance` is the new name. Right: `operate`.

- `template`: [template](files.md#instance-template), required
- `deploy`: [deployment file](files.md#deployment-file). Deployment file: what the modules may use.

### `register`

Let the manager take care of an existing instance directory. `instance` is the new name. Right: `operate`.

- `root`: absolute path, required
- `deploy`: [deployment file](files.md#deployment-file). Deployment file: what the modules may use.

### `forget`

Remove a stopped instance from the manager. Its directory stays. About one `instance`. Right: `operate`.

### `start`

Start an instance and keep it running. About one `instance`. Right: `operate`.

### `stop`

Stop an instance. Unprocessed messages stay for the next start. About one `instance`. Right: `operate`.

### `restart`

Replace the current run by a new one. About one `instance`. Right: `operate`.

### `pause`

Stop exchanging messages. Modules keep running. About one `instance`. Right: `operate`.

- `modules`: list of modules. Only this module. Can be repeated.

### `resume`

Exchange messages again. About one `instance`. Right: `operate`.

- `modules`: list of modules. Only this module. Can be repeated.

### `refill`

Set the remaining publications of a loop with a fixed budget. About one `instance`. Right: `operate`.

- `budget`: number from 1 to 1000000, required
- `members`: list of modules, required. The modules of the loop, exactly as in the template.

### `deploy`

Set the deployment file for the next start. To change a running instance, use `plan`. About one `instance`. Right: `operate`.

- `deploy`: [deployment file](files.md#deployment-file). Leave out to remove it.

### `action`

Ask a module to do something its package offers, see `actions`. About one `instance`. Right: `operate`.

- `module`: name of a module, required
- `action`: name of an action, required
- `set`: object. A value as KEY=VALUE. Can be repeated.
- `within`: number from 1 to 31536000. Give up if the module does not get the request in this many seconds.

### `restart-module`

Replace the process of one module, also after it was quarantined. About one `instance`. Right: `operate`.

- `module`: name of a module, required
- `gen`: number from 1. Refuse if the module has a process with another number by now.

### `quarantine-module`

End the process of one module and keep it ended. About one `instance`. Right: `operate`.

- `module`: name of a module, required
- `gen`: number from 1. Refuse if the module has a process with another number by now.

### `arrange`

Store where the web console draws the modules. Has no effect on the instance. About one `instance`. Right: `operate`.

- `places`: object, required. By module or hub: its place as [x, y].

## Error codes

| Code | Meaning |
|---|---|
| `BAD_FIELDS` | A field is absent, unknown or has a wrong value |
| `FORBIDDEN` | This session or connection may not do that |
| `UNSUPPORTED` | There is no such operation |
| `NOT_FOUND` | There is no such instance, module, plan, version or operation |
| `REFUSED` | The request makes sense, but something about it is not permitted; see the message |
| `STALE` | Something has changed since the state that the request is based on |
| `OP_CONFLICT` | The identifier was used for a different request before |
| `OLD_RUN` | The request is about a process that has been replaced |
| `NOT_RUNNING` | The instance is not running |
| `NEEDS_STOP` | The instance has to be stopped first |
| `NEEDS_CONFIRMATION` | The change adds or removes connections, and nobody has confirmed that |
| `NOT_DRAINED` | Messages on connections that go away were not consumed in time |
| `NOT_NOW` | Something else is going on; try again a little later |
| `STOPPING` | The instance is stopping |
| `STALE_CURSOR` | The changes since then are not known any more; read everything again |
| `FAILED` | Something went wrong, for example with the storage |
| `UNKNOWN` | The instance did not answer in time; look up the operation before repeating it |
