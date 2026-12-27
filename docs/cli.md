# Commands

<!-- Generated from the program. To update: DOLLY_UPDATE_DOCS=1 cargo test -p dolly-cli reference -->

## `dolly`

Runs independent programs as modules that exchange messages reliably.

Exit status: 0 on success, 1 if the command failed, 2 if it was used wrongly, 3 if an instance ran but a module did not work.

- `--home <DIR>`: Directory for installed packages and the manager. Environment variable: `DOLLY_HOME`.
- `--json`: Print results as JSON.

## `dolly module new`

Create a new package that already works.

```text
dolly module new [OPTIONS] <DIRECTORY>
```

- `<DIRECTORY>`
- `--language <LANGUAGE>`: Default: `python`. One of `python`, `node`, `rust`.
- `--name <NAME>`: Package name. The name of the directory if absent.

## `dolly module check`

Check the manifest and files of a package.

```text
dolly module check <DIRECTORY>
```

- `<DIRECTORY>`

## `dolly module test`

Run the test cases in the package's `tests` directory.

```text
dolly module test [OPTIONS] <DIRECTORY>
```

- `<DIRECTORY>`
- `--only <ONLY>`: Run only cases whose file name contains this text.
- `-v, --verbose`: Show the module's diagnostic output for passed cases too.
- `--unconfined`: Run the modules with all your rights instead of confining them. Only for packages you trust like your own programs. Environment variable: `DOLLY_UNCONFINED`.

## `dolly package install`

Copy packages into the package directory and show what they ask for.

```text
dolly package install <DIRECTORIES>...
```

- `<DIRECTORIES>`

## `dolly package list`

List installed packages.

```text
dolly package list
```

## `dolly package remove`

Delete an installed release. Check every instance first. An instance that still uses this release will fail to start again without it.

```text
dolly package remove <NAME> <RELEASE>
```

- `<NAME>`
- `<RELEASE>`

## `dolly plan`

Check a template, and optionally a deployment file, without running anything.

```text
dolly plan [OPTIONS] <TEMPLATE>
```

- `<TEMPLATE>`
- `--deploy <FILE>`

## `dolly diff`

Show how the connections of two templates differ.

```text
dolly diff <OLD> <NEW>
```

- `<OLD>`
- `<NEW>`

## `dolly init`

Create an instance in a new directory.

```text
dolly init <ROOT> <TEMPLATE>
```

- `<ROOT>`
- `<TEMPLATE>`

## `dolly run`

Run an instance in the foreground until Ctrl+C.

```text
dolly run [OPTIONS] <ROOT>
```

- `<ROOT>`
- `--deploy <FILE>`: Where the needed services are.
- `--until-idle`: Stop when all modules are waiting and no message can move.
- `--deadline <SECONDS>`: Give up and stop after this time.
- `-q, --quiet`: Do not copy the modules' diagnostic output to standard error.
- `--unconfined`: Run the modules with all your rights instead of confining them. Only for packages you trust like your own programs. Environment variable: `DOLLY_UNCONFINED`.

## `dolly inspect`

Show the identity, configuration and stored data of a stopped instance.

```text
dolly inspect <ROOT>
```

- `<ROOT>`

## `dolly clone`

Create a new instance with the same template, without any data.

```text
dolly clone --label <LABEL> <SOURCE> <TARGET>
```

- `<SOURCE>`
- `<TARGET>`
- `--label <LABEL>`: Label of the new instance.

## `dolly apply`

Change a stopped instance to a new template.

```text
dolly apply [OPTIONS] --base <CFG> <ROOT> <TEMPLATE>
```

- `<ROOT>`
- `<TEMPLATE>`
- `--base <CFG>`: Configuration version the change is based on, see `inspect`.
- `--connections`: Allow the change to add or remove modules and connections.
- `--discard`: Lose messages that have no place in the new connections, instead of refusing the change.
- `--dry-run`: Only show what would change.

## `dolly adopt`

Accept an instance directory that was moved. Its original must be gone.

```text
dolly adopt <ROOT>
```

- `<ROOT>`

## `dolly manager`

Run the manager in the foreground. Ending it does not end any instance.

```text
dolly manager [OPTIONS]
```

- `--unconfined`: Run the modules with all your rights instead of confining them. Only for packages you trust like your own programs. Environment variable: `DOLLY_UNCONFINED`.

## `dolly instance list`

Show all instances: what they should do and what they do.

```text
dolly instance list
```

## `dolly instance status`

Show one instance with its modules, queues and counters.

```text
dolly instance status <NAME>
```

- `<NAME>`

## `dolly instance graph`

Show the connections of a running instance, and which formats its modules understand.

```text
dolly instance graph <NAME>
```

- `<NAME>`

## `dolly instance metrics`

Show measurements in the text format of Prometheus.

```text
dolly instance metrics [NAME]
```

- `<NAME>`: All instances if absent.

## `dolly instance watch`

Wait for changes of any instance and show them.

```text
dolly instance watch [OPTIONS]
```

- `--after <AFTER>`: Place in the changes, as `cursor` in an earlier answer.
- `--timeout <TIMEOUT>`: Answer after this many seconds at the latest, 25 if absent.

## `dolly instance events`

Show what happened to the instances, and who asked for it.

```text
dolly instance events [OPTIONS] [NAME]
```

- `<NAME>`: All instances if absent.
- `--after <AFTER>`: Only after this number.
- `--limit <LIMIT>`: At most this many, 200 if absent.

## `dolly instance log`

Show the latest diagnostic output of a module.

```text
dolly instance log [OPTIONS] <NAME> <module>
```

- `<NAME>`
- `<MODULE>`
- `--lines <LINES>`: At most this many, 50 if absent.

## `dolly instance history`

List the latest configurations.

```text
dolly instance history <NAME>
```

- `<NAME>`

## `dolly instance configuration`

Show the template of the current or an earlier configuration.

```text
dolly instance configuration <NAME>
```

- `<NAME>`

## `dolly instance actions`

Show what can be asked of the modules, and the latest requests.

```text
dolly instance actions <NAME>
```

- `<NAME>`

## `dolly instance operation`

Look up the result of an earlier operation.

```text
dolly instance operation <id>
```

- `<ID>`

## `dolly instance packages`

Show the installed packages with their manifests.

```text
dolly instance packages
```

## `dolly instance validate`

Check a template, and optionally a deployment file.

```text
dolly instance validate [OPTIONS] <TEMPLATE>
```

- `<TEMPLATE>`
- `--deploy <FILE>`: Deployment file: what the modules may use.

## `dolly instance plan`

Prepare a change and show what it means. Without a template, the current one is kept.

```text
dolly instance plan [OPTIONS] <NAME> [TEMPLATE]
```

- `<NAME>`
- `<TEMPLATE>`
- `--deploy <FILE>`: Deployment file: what the modules may use.

## `dolly instance apply`

Carry out a planned change.

```text
dolly instance apply [OPTIONS] <NAME> <plan>
```

- `<NAME>`
- `<PLAN>`
- `--connections`: Allow the change to add or remove modules and connections.
- `--within <WITHIN>`: Give up if messages on connections that go away are not consumed in this many seconds, 10 if absent.
- `--discard`: Lose such messages instead of waiting.
- `--seq <SEQ>`: Fail if the instance was changed since this `seq`.
- `--op <OP>`: Identify the operation yourself, to repeat it safely.

## `dolly instance create`

Create an instance in the manager's directory.

```text
dolly instance create [OPTIONS] <NAME> <TEMPLATE>
```

- `<NAME>`
- `<TEMPLATE>`
- `--deploy <FILE>`: Deployment file: what the modules may use.
- `--seq <SEQ>`: Fail if the instance was changed since this `seq`.
- `--op <OP>`: Identify the operation yourself, to repeat it safely.

## `dolly instance register`

Let the manager take care of an existing instance directory.

```text
dolly instance register [OPTIONS] <NAME> <DIRECTORY>
```

- `<NAME>`
- `<DIRECTORY>`
- `--deploy <FILE>`: Deployment file: what the modules may use.
- `--seq <SEQ>`: Fail if the instance was changed since this `seq`.
- `--op <OP>`: Identify the operation yourself, to repeat it safely.

## `dolly instance forget`

Remove a stopped instance from the manager. Its directory stays.

```text
dolly instance forget [OPTIONS] <NAME>
```

- `<NAME>`
- `--seq <SEQ>`: Fail if the instance was changed since this `seq`.
- `--op <OP>`: Identify the operation yourself, to repeat it safely.

## `dolly instance start`

Start an instance and keep it running.

```text
dolly instance start [OPTIONS] <NAME>
```

- `<NAME>`
- `--no-wait`: Return as soon as the manager has accepted the request.
- `--seq <SEQ>`: Fail if the instance was changed since this `seq`.
- `--op <OP>`: Identify the operation yourself, to repeat it safely.

## `dolly instance stop`

Stop an instance. Unprocessed messages stay for the next start.

```text
dolly instance stop [OPTIONS] <NAME>
```

- `<NAME>`
- `--no-wait`: Return as soon as the manager has accepted the request.
- `--seq <SEQ>`: Fail if the instance was changed since this `seq`.
- `--op <OP>`: Identify the operation yourself, to repeat it safely.

## `dolly instance restart`

Replace the current run by a new one.

```text
dolly instance restart [OPTIONS] <NAME>
```

- `<NAME>`
- `--no-wait`: Return as soon as the manager has accepted the request.
- `--seq <SEQ>`: Fail if the instance was changed since this `seq`.
- `--op <OP>`: Identify the operation yourself, to repeat it safely.

## `dolly instance pause`

Stop exchanging messages. Modules keep running.

```text
dolly instance pause [OPTIONS] <NAME>
```

- `<NAME>`
- `--module <MODULE>`: Only this module. Can be repeated.
- `--seq <SEQ>`: Fail if the instance was changed since this `seq`.
- `--op <OP>`: Identify the operation yourself, to repeat it safely.

## `dolly instance resume`

Exchange messages again.

```text
dolly instance resume [OPTIONS] <NAME>
```

- `<NAME>`
- `--module <MODULE>`: Only this module. Can be repeated.
- `--seq <SEQ>`: Fail if the instance was changed since this `seq`.
- `--op <OP>`: Identify the operation yourself, to repeat it safely.

## `dolly instance refill`

Set the remaining publications of a loop with a fixed budget.

```text
dolly instance refill [OPTIONS] <NAME> <budget> <MODULE>...
```

- `<NAME>`
- `<BUDGET>`
- `<MODULE>`: The modules of the loop, exactly as in the template.
- `--seq <SEQ>`: Fail if the instance was changed since this `seq`.
- `--op <OP>`: Identify the operation yourself, to repeat it safely.

## `dolly instance deploy`

Set the deployment file for the next start. To change a running instance, use `plan`.

```text
dolly instance deploy [OPTIONS] <NAME> [FILE]
```

- `<NAME>`
- `<FILE>`: Leave out to remove it.
- `--seq <SEQ>`: Fail if the instance was changed since this `seq`.
- `--op <OP>`: Identify the operation yourself, to repeat it safely.

## `dolly instance action`

Ask a module to do something its package offers, see `actions`.

```text
dolly instance action [OPTIONS] <NAME> <module> <action>
```

- `<NAME>`
- `<MODULE>`
- `<ACTION>`
- `--set <KEY=VALUE>`: A value as KEY=VALUE. Can be repeated.
- `--within <WITHIN>`: Give up if the module does not get the request in this many seconds.
- `--seq <SEQ>`: Fail if the instance was changed since this `seq`.
- `--op <OP>`: Identify the operation yourself, to repeat it safely.

## `dolly instance restart-module`

Replace the process of one module, also after it was quarantined.

```text
dolly instance restart-module [OPTIONS] <NAME> <module>
```

- `<NAME>`
- `<MODULE>`
- `--gen <GEN>`: Refuse if the module has a process with another number by now.
- `--seq <SEQ>`: Fail if the instance was changed since this `seq`.
- `--op <OP>`: Identify the operation yourself, to repeat it safely.

## `dolly instance quarantine-module`

End the process of one module and keep it ended.

```text
dolly instance quarantine-module [OPTIONS] <NAME> <module>
```

- `<NAME>`
- `<MODULE>`
- `--gen <GEN>`: Refuse if the module has a process with another number by now.
- `--seq <SEQ>`: Fail if the instance was changed since this `seq`.
- `--op <OP>`: Identify the operation yourself, to repeat it safely.

## `dolly web open`

Print an address that opens the console once.

```text
dolly web open [OPTIONS]
```

- `--read-only`: The console can show everything, but change nothing.

## `dolly web sessions`

List the open sessions.

```text
dolly web sessions
```

## `dolly web close`

End one session, or all of them.

```text
dolly web close [SESSION]
```

- `<SESSION>`
