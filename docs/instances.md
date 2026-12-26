# Running instances

An **instance** is one running application: modules, their connections and their
data, in one directory. Two instances never share anything but installed
packages.

- [By hand](#by-hand)
- [With the manager](#with-the-manager)
- [In a browser](#in-a-browser)
- [Watching](#watching)
- [Changing a template](#changing-a-template)
- [When a module fails](#when-a-module-fails)
- [Copying, moving, backing up](#copying-moving-backing-up)
- [What survives what](#what-survives-what)
- [Access](#access)

All commands are listed in [cli.md](cli.md), and everything the manager can be asked
by a program in [management.md](management.md).

## By hand

```sh
dolly package install my-package
dolly init work/one template.json
dolly run work/one                      # until Ctrl+C
dolly run work/one --until-idle         # until nothing is left to do
dolly inspect work/one                  # while it is stopped
```

`run` stays in the foreground and shows the output of the modules. After Ctrl+C
the modules have five seconds to finish. Unprocessed messages stay for the next
run.

## With the manager

The manager runs many instances in the background, and starts them again if
they fail.

```sh
dolly manager                           # in a terminal of its own, or as a service
dolly instance create one template.json
dolly instance start one
dolly instance list
dolly instance stop one
```

`dolly instance register NAME DIRECTORY` hands over an instance that already
exists. `forget` takes it away again, without deleting anything.

The manager only starts, stops and watches. It takes no part in the exchange of
messages. **If it ends, all instances keep running**, and the next manager finds
them again. An instance you run by hand in the foreground is displayed, but the
manager neither stops nor restarts it.

On a system with systemd, the manager starts every instance as a service of your
user, `dolly-IDENTITY.service`. It then knows for certain when all processes of an
instance have ended, and the kernel can [limit](confinement.md#limits) what each
module uses. `systemctl --user status dolly.slice` shows all of them. Elsewhere, for
example in a container, instances are ordinary processes.

To run the manager itself as a service, save this as
`~/.config/systemd/user/dolly.service`:

```ini
[Unit]
Description=Dolly manager

[Service]
ExecStart=%h/.cargo/bin/dolly manager
Restart=on-failure

[Install]
WantedBy=default.target
```

Then run `systemctl --user enable --now dolly`. After a restart of the machine
the manager starts all instances that were supposed to run. To have that happen
before you log in, run `loginctl enable-linger`.

The manager can also be started by the first command that needs it. Save this as
`dolly.socket` in the same directory, and run
`systemctl --user enable --now dolly.socket`:

```ini
[Socket]
ListenStream=%h/.local/share/dolly/manager/manager.sock
SocketMode=0600
DirectoryMode=0700

[Install]
WantedBy=sockets.target
```

### Settings of the manager

`manager.json` in the directory for packages and the manager, normally
`~/.local/share/dolly`, is optional. It is read when the manager starts:

```json
{
  "format": 1,
  "startWith": "auto",
  "restarts": {"failures": 3, "withinSeconds": 60},
  "keep": {"events": 10000, "operationDays": 30, "planMinutes": 15},
  "web": {"listen": "127.0.0.1:7117", "sessionHours": 12}
}
```

| Field | Meaning |
|---|---|
| `startWith` | `systemd`, `processes`, or `auto`: with systemd if possible |
| `restarts` | An instance that ends unexpectedly this often within this time is not started again until you do it |
| `keep` | How many events are kept, how long results of commands can be looked up, and how long a plan is valid |
| `web` | Switches the [web console](#in-a-browser) on. `listen` must be an address of this machine itself, and a session ends after `sessionHours` |

The values shown are the defaults. Without `web` the console is off, and `"web": {}` is
enough to switch it on.

### Repeating a command safely

Every changing command has an identifier. If the answer gets lost, it is printed,
and `dolly instance operation ID` shows what happened. For scripts, choose it
yourself: `dolly instance start one --op nightly-17` acts once, however often it
is called. `--seq` refuses the command if somebody else has changed the instance
in the meantime.

## In a browser

The manager contains a web console, which is off at first. Add `"web": {}` to
[`manager.json`](#settings-of-the-manager) and restart the manager. Then

```sh
dolly web open
```

prints an address, or the reason if the console could not be started, for example
because another program uses its port. Open it in a browser **on the same machine**, within five
minutes. It works once and begins a session of twelve hours.

![A change of a running instance: the graph, and below it what the change means](console.png)

The console does what the commands do, for the same instances. You can create an
instance by drawing it, see where messages wait, read logs, send
[actions](files.md#actions), go back to an earlier configuration and change what
modules may use. Nothing happens while you draw: a change is first shown with all its
consequences, and carried out when you agree. It is in English and Chinese, and works
with the keyboard: `Enter` on an output and then on an input connects them, the arrow
keys move a box, and `Delete` removes a connection.

| Command | |
|---|---|
| `dolly web open --read-only` | A session that can see everything, but change nothing |
| `dolly web sessions` | Which sessions are open |
| `dolly web close SESSION` | End one, or all of them without `SESSION` |

Sessions also end when the manager does.

To use the console from another computer, forward the port over SSH, as in
`ssh -L 7117:127.0.0.1:7117 HOST`. Dolly itself does not offer it to the network,
because it has no accounts and no encryption. Whoever has a session can do almost
everything your user can do with Dolly, including giving a module access to your
files.

## Watching

`dolly instance status NAME` shows what the instance should be doing, what it is
doing, and for each module:

| Phase | Meaning |
|---|---|
| `starting` | The process was started and has not introduced itself |
| `ready` | Working |
| `asleep` | An on-demand module without work. There is no process |
| `backoff` | Failed. Will be started again shortly |
| `quarantined` | Failed three times within a minute, or was switched off |
| `finished` | Ended by itself, as intended |
| `stopped` | The instance is stopping |

A module that is `ready` is doing one of these:

| Doing | Meaning |
|---|---|
| `idle` | Nothing. There are no messages for it |
| `keeping` | There are messages, but it leaves them for later |
| `timer` | It waits for a time, or for work in the background |
| `busy` | It works, or waits for something outside Dolly |
| `blocked` | It cannot send, because an output is full. The lines below the table say for whom it waits, and why |
| `interlocked` | It waits for others that wait for it in turn. This does not end by itself, see [Loops](architecture.md#loops) |
| `spinning` | It asks again and again without doing anything. This is a mistake in the module |

With `--json` it also shows the queues and counters. A queue that is always full
belongs to a module that is slower than its senders.

| Command | Shows |
|---|---|
| `dolly instance log NAME MODULE` | What a module printed |
| `dolly instance events [NAME]` | What happened, and who asked for it: `local` for commands, `web …` for a session of the web console, nothing for the manager itself |
| `dolly instance watch` | Every change of any instance, until Ctrl+C |
| `dolly instance graph NAME` | Connections, and for each one whether the receiver understands all formats that the sender offers |
| `dolly instance metrics [NAME]` | Measurements in the text format of Prometheus. To collect them, write them to a file from time to time and let the node exporter read it |

An instance itself is `starting`, `running`, `ending` or `stopped`.
The state **unresolved** means that something holds the directory of the
instance, but does not answer as expected. The manager then does nothing,
because starting a second process could damage the data. Find out which process
it is. If it ends, the manager continues by itself.

## Changing a template

```sh
dolly instance plan one new-template.json
dolly instance apply one p-1f0c…
```

`plan` shows the difference and changes nothing. A plan is valid for 15 minutes
and only as long as the instance is not changed otherwise. With `--deploy FILE` it
also changes what the modules may use, with or without a new template.

`dolly instance history one` lists the latest configurations, and `dolly instance
configuration one --version 3` prints one of them. To go back, plan it again:

```sh
dolly instance plan one --version 3
```

This makes a new version that is equal to the old one, with the same releases of the
packages. The modules keep their states.

A running instance continues to work while it is changed. Only modules that have to
know about the change get a new process: those whose parameters, release, connected
ports or [deployment](files.md#deployment-file) change. The plan lists them as
`replaced`. If connections change, add `--connections` to `apply`, to say that you
have seen it.

Messages are not thrown away. Before a connection disappears, the messages on it have
to be consumed. In the meantime, the outputs that the plan lists as `closed` accept
no new ones, and their modules wait. If that takes longer than ten seconds, the
change is given up, and the remaining messages are named. `--within SECONDS` allows
more time. If the receiver will never consume them, `--discard` loses them on
purpose. The result says how many there were.

A module you remove loses its state. Its files stay in the directory.

Without the manager, stop the instance and use `dolly apply DIRECTORY TEMPLATE --base N`, where `N` is
the version `cfg` shown by `inspect`.

`dolly instance pause` stops the exchange of messages, for the whole instance or
for some modules. The programs continue to run, and nothing is lost.

## When a module fails

A module that fails is started again after a short pause. After three failures
within a minute it is quarantined. The other modules continue, and its messages
wait. Look at its log, solve the cause, and run

```sh
dolly instance restart-module one U
```

If the whole instance ends unexpectedly three times within a minute, the manager
gives up, and the instance is shown as `blocked`. `dolly instance start` tries
again.

## Copying, moving, backing up

| Goal | How |
|---|---|
| A second, independent instance with the same template | `dolly clone OLD NEW --label "…"`. It starts without data |
| Move an instance | Stop it, move the directory, then `dolly adopt DIRECTORY` |
| Back up | Stop it, then copy the whole directory. To restore, put it back and use `dolly adopt` |

Dolly notices when the directory of an instance was copied, and refuses to run
it. Otherwise two processes would continue the same work, and send the same
messages twice. `adopt` confirms that the original no longer exists.

| In the directory | |
|---|---|
| `instance.json` | Identity |
| `state/local.db` | Configuration, states and messages (SQLite) |
| `state/modules/ID/data` | Files of each module |
| `state/cache` | Temporary files |
| `state/logs` | Output of the modules |

## What survives what

| Event | Effect |
|---|---|
| A module crashes | It is started again and continues with its last saved step |
| The instance is killed | The same, for all modules |
| The manager is killed | Instances are not affected |
| The machine loses power | Every step whose module was told that it is saved is still there. This assumes that the storage device keeps its promise when it reports data as written |
| The disk is full, or `storeBytes` is reached | Nothing new is sent, modules wait. Free some space, and they continue |

What Dolly cannot do is described under
[Effects outside Dolly](module-guide.md#effects-outside-dolly).

The database must be on a local file system. Network file systems often do not
implement the locks and flushes it depends on.

## Access

The manager and instances listen on Unix sockets that only your user can open, and
modules cannot see them. There is no network port, unless you switch the
[web console](#in-a-browser) on. How it is protected is described in
[How Dolly works](architecture.md#the-web-console), and what modules can do in
[What a module can do on your machine](confinement.md).
