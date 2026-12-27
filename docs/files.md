# Files: package, template, deployment

Dolly is configured with JSON files. All of them have `"format": 1`, reject
unknown fields and repeated keys, and are limited to 256 KiB. Names start with a
letter, followed by up to 62 letters, digits, `_` or `-`.

| File | Written by | Says |
|---|---|---|
| [Package manifest](#package-manifest) | the author of a module | what the module can do |
| [Instance template](#instance-template) | whoever builds an application | which modules run and how they are connected |
| [Deployment file](#deployment-file) | whoever runs it on a machine | what the modules may use there |

They are separate so that each can be passed on without the others. A template
contains no addresses, and a package no assumptions about its neighbours.

## Package manifest

`dolly-package.json` in the directory of the package:

<!-- file: examples/packages/tally/dolly-package.json -->
```json
{
  "format": 1,
  "name": "tally",
  "release": "1.0.3",
  "summary": "Adds up received numbers, multiplied by a factor",
  "stateFormat": 1,
  "run": {"runtime": "node", "entry": "main.mjs"},
  "ports": {"in": ["x"], "out": ["sum"]},
  "fields": {
    "factor": {
      "kind": "int", "min": 1, "max": 1000, "default": 1,
      "description": "Used unless the service role \"scale\" is bound"
    },
    "enabled": {"kind": "bool", "default": true, "description": "Count, or only consume"}
  },
  "metrics": {"sum": {"summary": "Sum so far"}},
  "services": {"scale": {"protocol": "scale-1", "required": false}}
}
```

| Field | Meaning |
|---|---|
| `name` | Name of the package |
| `release` | Version, in the form `1.2.3`. An installed release never changes |
| `summary` | One line for people choosing a package. Optional |
| `stateFormat` | Version of the layout of the module's state, see the [module guide](module-guide.md#publishing-and-updating-a-package) |
| `run.runtime` | `python` runs the entry with `python3`, `node` with `node`, `native` runs it directly |
| `run.entry` | The program, as a path inside the package |
| `run.start` | `resident`, the default: runs as long as the instance. `on-demand`: is started when a message arrives |
| `ports.in`, `ports.out` | Names of the inputs and outputs, up to 32 each |
| `fields` | Parameters, see the [module guide](module-guide.md#parameters). Optional |
| `actions` | What an operator can ask the running module to do, see below. Optional |
| `metrics` | Numbers that are interesting for whoever runs the module, see below. Optional |
| `services` | Services the module connects to, by role. Optional. `protocol` is a name you choose for what is spoken over the connection, and `required` says whether the module cannot work without it |
| `folders` | Folders of the user, by role: `{"photos": {"write": false, "required": true, "description": "…"}}`. Optional |
| `secrets` | Passwords, keys and similar, by role: `{"token": {"required": true, "description": "…"}}`. Optional |
| `listeners` | Addresses at which the module accepts connections, by role, written like `services`. Optional |
| `network` | `true` if the module cannot work with the services it lists, but needs the whole network. Optional |

The last five are wishes. What a module really gets is decided in the deployment
file, see [what a module can do](confinement.md).

Check a package with `dolly module check DIRECTORY`.

### Actions

An **action** is something an operator can ask a running module to do. `fields`
says what can be specified, written like parameters. Up to 32:

```json
{
  "actions": {
    "recount": {
      "summary": "Counts everything again",
      "fields": {"from": {"kind": "int", "min": 0, "max": 1000, "default": 0}}
    }
  }
}
```

### Metrics

A **metric** is a number in the [saved state](module-guide.md#state) of a module that
is worth watching. `at` says where it is in the state, as a
[JSON Pointer](https://www.rfc-editor.org/rfc/rfc6901). Without `at`, the whole state is
the number. Up to 32:

```json
{
  "metrics": {
    "words": {"summary": "Words counted", "at": "/total/words"}
  }
}
```

The value appears in `dolly instance status`, in the web console, and as
`dolly_module_metric` in `dolly instance metrics`. If there is no number at this place,
nothing is shown.

## Instance template

An **instance** is one running application: a set of modules, their connections
and their data. A template describes it:

<!-- file: examples/templates/two-meters.json -->
```json
{
  "format": 1,
  "label": "Two meters, two tallies",
  "defaults": {"tally": {"factor": 2}},
  "modules": {
    "L": {"package": "meter", "label": "Left", "set": {"step": 2}},
    "R": {"package": "meter", "label": "Right", "set": {"step": 3}},
    "U": {"package": "tally", "label": "Upper"},
    "V": {"package": "tally", "label": "Lower", "set": {"factor": 5}}
  },
  "hubs": {
    "H": {"from": ["L.v", "R.v"], "to": ["U.x", "V.x"], "capacity": 4}
  }
}
```

| Field | Meaning |
|---|---|
| `label` | A name for people, up to 80 characters |
| `defaults` | Parameters for all modules of a package, by package name. Optional |
| `modules` | Up to 64 modules, by a name you choose. `package` names an installed package. `release` selects a version; without it a new module gets the highest one installed, and an existing one keeps its own. `set` contains parameters |
| `components`, `copies` | Groups of modules that are used several times, see below. Optional |
| `hubs` | Connections, see below |
| `feedback` | Permitted loops, see below. Optional |
| `limits` | Sizes of queues, see below. Optional |

A parameter in `set` wins over `defaults`, and that over the default of the
package.

### Components

If the same group of modules is needed several times, describe it once as a
**component** and use **copies** of it:

<!-- file: examples/templates/two-counters.json -->
```json
{
  "format": 1,
  "label": "Two counters and their total",
  "components": {
    "counter": {
      "modules": {
        "Meter": {"package": "meter", "label": "Meter"},
        "Sum": {"package": "tally", "label": "Sum"}
      },
      "hubs": {"values": {"from": ["Meter.v"], "to": ["Sum.x"], "capacity": 4}},
      "ports": {"out": {"values": "Meter.v"}}
    }
  },
  "copies": {
    "A": {"component": "counter", "label": "Slow", "set": {"Meter": {"step": 1}}},
    "B": {"component": "counter", "label": "Fast", "set": {"Meter": {"step": 10}}}
  },
  "modules": {"All": {"package": "tally", "label": "Everything"}},
  "hubs": {"all": {"from": ["A.values", "B.values"], "to": ["All.x"], "capacity": 4}}
}
```

A component has `modules`, `hubs` and `feedback`, as a template does, and `ports`: names
for those of its ports that can be connected from outside. All others are invisible
there. A copy names its component, has a label of its own, and `set` with
parameters by module.

Components exist only in the template. Before anything runs, each copy is replaced
by its modules, with names such as `A-Meter`. That is how they appear in `status`,
logs and deployment files. A component cannot contain copies of others.

### Hubs

A **hub** connects outputs to inputs. Every message from any of the outputs in
`from` reaches every input in `to`, in the same order for all of them. Ports are
written as `Module.port`. A hub does not wait for several senders and combines
nothing. The word is specific to Dolly. It is not a topic or channel as in other
message systems, because its members are fixed before anything runs.

`capacity` is the number of messages that may wait for the slowest receiver.
When it is reached, the senders have to wait. Between 4 and 64 is usually right.
A higher number does not make a slow module faster.

An output may lead to several hubs, and an input may be fed by several. Two hubs
must not connect the same output to the same input.

### Loops

Declare each group whose members can reach one another in both directions
exactly once in `feedback`. A self-connection counts. If A and B can each
reach C and return, declare A, B and C together. Choose one policy per
group. All numbers below must be positive integers.

| Goal | Field | Allowed values |
|---|---|---|
| Stop after a fixed number of publications | `budget` | 1 to 1,000,000 |
| Share an automatic publication rate | `pace.period_ms` | 1 to 86,400,000 milliseconds per token |
| Cap the initial burst and saved tokens | `pace.burst` | 1 to 1,000,000 |

Existing fixed budgets keep their meaning. At zero, queued messages wait
for an operator to set a new balance with `dolly instance refill`.

```json
{"feedback": [{"members": ["A", "B"], "budget": 1000}]}
```

For continuing two-way communication, use both fields inside `pace`.
This example allows two initial publications and then one every half
second, shared by A and B. A round trip normally costs two publications.

```json
{"feedback": [{"members": ["A", "B"], "pace": {"burst": 2, "period_ms": 500}}]}
```

The policies are mutually exclusive. A paced loop rejects manual refills.
Update [module clients](protocol.md#get) before opting in. See the
[runnable example](../examples/templates/two-way.json), [operator
instructions](instances.md#controlling-a-loop) and [scheduling and
recovery rules](architecture.md#loops).

### Limits

| Field | Default | Meaning |
|---|---|---|
| `queueItems` | 8 | Messages waiting in one output, or in one input from one hub |
| `queueBytes` | 1 MiB | Bytes of these messages |
| `hubBytes` | 8 MiB | Bytes on one hub |
| `storeBytes` | 1 GiB | Occupied database pages, in bytes. At the limit, sending stops while waiting messages can still be processed. [Reusable pages](architecture.md#when-attachment-space-becomes-available) and the write-ahead log are excluded |

An empty queue accepts any single message, however large.

Check a template with `dolly plan TEMPLATE`. It shows the connections without
starting anything.

## Deployment file

Says what modules may use on this machine besides their own files. Without one they
may use nothing.

<!-- file: examples/deployments/container.json -->
```json
{
  "format": 1, "zone": "container", "networks": ["work"],
  "services": {
    "factor": {"kind":"compose","network":"work","protocol":"scale-1","host":"factor","port":7800,"timeout_ms":3000}
  },
  "bindings": {"U":{"scale":"factor"}}
}
```

| Field | Meaning |
|---|---|
| `zone`, `networks` | Where Dolly runs, see [network services](services.md#the-file). `host` if absent |
| `services`, `bindings` | [Network services](services.md) and which module uses them |
| `folders` | Module, then role, then path |
| `secrets` | Module, then role, then the path of a file that contains the secret |
| `listeners` | Module, then role, then `{"host": "127.0.0.1", "port": 8080}` |
| `network` | Modules that may use the network without restriction |
| `limits` | Module, then `memoryMb`, `processes`, `cpuPercent` and `diskMb` |

All are optional. [What a module can do](confinement.md) explains the last five.
