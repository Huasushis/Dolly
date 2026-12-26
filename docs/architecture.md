# How Dolly works

For people who want to change Dolly, or to judge whether it does what it says.

- [Processes](#processes)
- [The way of a message](#the-way-of-a-message)
- [Rules that always hold](#rules-that-always-hold)
- [Who is next](#who-is-next)
- [Storage](#storage)
- [Loops](#loops)
- [Changing connections while modules work](#changing-connections-while-modules-work)
- [Module processes](#module-processes)
- [Many instances](#many-instances)
- [Crates](#crates)

## Processes

```text
manager (optional) ── starts, watches ──> worker, one per instance
                                            ├── module process
                                            ├── module process
                                            └── …
```

A **worker** is the `dolly run` process of one instance. It alone opens the
database of the instance. Modules talk only to their worker, through pipes, never
to each other. The manager is not involved in any message.

Inside the worker, one thread, the **writer**, does everything that changes the
database. It never waits for a module, a socket or a person. Connections to the
modules are served by other threads, which pass requests to the writer and read
from copies it publishes. So a module that does not read its pipe delays nobody.

## The way of a message

```text
sender's state ─┐
                ├─ step ─> output queue ─ publish ─> hub ─ receive ─> input queue ─ step ─> receiver's state
```

1. **Step** (`apply`): the module's new state, and the message in the queue of the
   output, are saved in one transaction.
2. **Publish**: the first message of that queue is put on every hub the output is
   connected to, in one transaction. It gets the next number on each hub. If one of
   the hubs is full, it waits, and is on none of them.
3. **Receive**: a receiver's position on the hub moves forward by one. The message
   is now in the queue of that input. Each receiver has its own position, so they
   do not wait for each other until the hub is full.
4. **Step**: the receiver's new state and the consumption are saved in one
   transaction.

The text of a message is stored once. Queues and hubs contain numbers. It is
deleted when the last receiver has consumed it.

Publishing and receiving are called an **exchange**. A module does not take part
in it: the worker carries it out for the module, also while the module is busy.

## When attachment space becomes available

An [attachment](protocol.md#attachments) is stored once, in chunks. A module
temporarily holds each new upload. When the connection ends, the writer
releases those temporary holds after processing the module's queued requests.
It retries if the database is busy. After an interruption, the next worker
releases any remaining temporary holds before serving modules, even if the
module that uploaded the data never runs again.

An unread message or an explicit hold saved with a step keeps the attachment
alive across restarts. Saving the handle in module state alone does not.
Once the last reference and hold are gone, the attachment is inaccessible.
The writer deletes up to 32 chunks at a time and tells waiting senders when
the instance falls below its storage limit.

SQLite can reuse the free pages. The database file may stay the same size.
Dolly does not automatically compact the file or guarantee erasure of old
bytes in the database, the write-ahead log or backups.

## Rules that always hold

1. A step is saved completely or not at all.
2. A command saved once is not carried out again, even if it is repeated.
3. Everything published on a hub has one order, the same for all its receivers.
4. A message that was sent reaches every connected receiver exactly once.
5. Nothing is discarded to make room. If a queue is full, its sender waits.
6. Only the newest process of a module can change its data. This is checked
   inside the transaction, with the number of the process, the **generation**.
7. A module is told that a step is saved only after it is on the storage device.
   The same is true for everything that follows from a step, such as a message
   that another module sees.
8. An instance has at most one worker. The worker holds a lock on the directory
   that the kernel releases when it ends.
9. If it is unclear what happened, Dolly says so and does not guess.
10. A module cannot use anything outside its own directories unless the deployment
    file names it.
11. A module can read an attachment only while it holds it or while the message that
    brought it is waiting for it. Knowing the handle is not enough.
12. Nothing reaches the manager from a browser without a session that somebody with
    access to its socket has opened, and a session can never open another one.
13. Changed connections take effect all at once. Messages on connections that go away
    are consumed before, or discarded because the operator said so, and then counted.

## Who is next

There are two kinds of work for the writer: steps of modules, and exchanges.
They take turns, so that neither can hold up the other.

Among the modules of each kind, the one that has used the least time so far comes
next. A module that was idle does not collect credit for that: it begins where
the others are. Every module with something to do gets its turn after a limited
amount of work by the others. An exchange that turns out to be impossible is
charged and tried again when the reason may have gone.

Within a module, its possible exchanges take turns in a fixed order.

Time is counted as it passes, also if a step was slow for a reason that is not the
module's fault, such as a pause of the storage. If all modules want to work all the
time, the module of a step that took 8 milliseconds then waits until each of the others
has used as much. In the [recorded benchmark](evidence.md#sending-as-fast-as-possible)
with 128 modules under load, the longest wait was about a second. The length
of each step and the number of competing modules affect the wait.

This is stride scheduling. The implementation in `dolly-schedule` uses integers
only, and is compared with the reference model step by step.

## Storage

One SQLite database per instance, `state/local.db`, in write-ahead mode. It
contains the configuration, the states, the queues and the results of commands.

Flushing to the storage device takes milliseconds, and a transaction takes a
fraction of one. So consecutive transactions share a flush. The writer keeps
their results back until the flush is done, at most 64 transactions or 5
milliseconds. A single step is flushed at once.

The log is written in order. After a power failure some of the last transactions
may be missing, but never one from the middle. Those that are missing were not
reported to anybody.

If a flush fails, the worker ends. What is on the device is then unknown, and is
read anew at the next start.

## Loops

Modules that send to each other could wait for each other forever, or produce
messages without end. The template therefore has to name every loop, as a
strongly connected component of the graph, and give it a budget. Each message
published within the loop uses one unit, in the same transaction.

A budget limits the number of messages. It does not prove that a loop cannot
come to a standstill because all its queues are full. That depends on the
modules. The state is visible, and nothing is lost.

For this, the worker looks for full outputs and for the modules that have to receive
something first. If this leads in a circle, and none of the modules in it is doing
anything else, they are called **interlocked**. (The usual word deadlock would say too
much: a module may still decide to consume a message without sending anything.) More
capacity in one of the hubs lets them continue, and a module that consumes before it
sends does not get there.

## Changing connections while modules work

The worker carries out a change in five parts. Until the fourth one it can give up,
and then everything is as before.

1. **Check.** Everything that can be refused is refused now: the new template, the
   packages, the deployment file, addresses that are in use.
2. **Drain.** An output whose messages would go somewhere else afterwards, or to a
   receiver that goes away, accepts nothing for a while. What it has sent already is
   consumed in the meantime. A module that still has such messages to consume may
   send the results, so that a whole chain can be taken away.
3. **Suspend.** Processes that have to know about the change are ended: those of
   removed modules, and of modules whose parameters, release, grants or connected
   ports change. All others continue.
4. **Commit.** One transaction contains the new configuration, the new connections and
   the result of the command.
5. **Continue.** The suspended modules get new processes, and new modules their first.

If draining takes too long, for example because a receiver has failed, the change is
given up and the remaining messages are named.

## Module processes

A module runs in namespaces of its own, set up by bubblewrap, see
[what a module can do](confinement.md). It is killed by the kernel if the worker
dies. The kernel also ends every process inside when the first one ends. The worker
waits for that before it starts the module again. If processes cannot be ended, the
module is not started again.

Connections to services lead to sockets that the worker opens inside the module's
network before the program starts. A thread of the worker passes the data on to the
address in the deployment file.

Without confinement, the worker collects processes that a module leaves behind and
ends them.

A new process always has a higher generation. If the old one were still running,
it could no longer change anything.

## Many instances

The manager stores what each instance should be doing. Every second, and after
each command, it compares this with what it sees, and acts on the difference.

What it sees is one of five things:

| | Condition |
|---|---|
| stopped | Nobody holds the lock of the directory, and systemd, if used, has no process of the instance left |
| starting | The manager started a worker that does not answer yet |
| ending | The worker stopped answering less than a minute ago, and some of its processes exist |
| running | A worker answers with the expected identity |
| unresolved | Anything else |

**Unresolved** is a state specific to Dolly. A process number alone does not prove
anything, because numbers are used again. So if the lock is held and no worker
answers correctly, the manager neither starts a second worker nor ends a process.

Each run of a worker has an identity, the **epoch**. An operating system has no
such name: a process number is reused, and the start time alone does not tell who
started it. The manager stores the epoch before it creates the process. The
worker locks the directory and then asks the manager whether this epoch is still
wanted, before it reads any data. If the manager has made a different decision in
the meantime, the worker ends without having done anything.

Where systemd is available, each worker is a service with a control group, the
kernel's name for a set of processes that none of them can leave. The worker makes a
group in it for each module. Only the manager decides about starting again, systemd
does not.

Everything the manager can be asked is in one table, `operations.rs`: the name, the
fields, and who may ask. Requests are checked against it, and the commands, the forms
of the web console and [management.md](management.md) are made from it.

Commands carry an identifier. Its result is stored, by the worker in the same
transaction as the change. If the manager does not learn the result, it asks the
worker again, instead of repeating the command.

## The web console

A web server on your own machine can be reached by more than you: by every program on
the machine, and through your browser by every web site you visit. So the console is
built like this:

- It is part of the manager and calls the same function as the command line. It has no
  other abilities, and its sessions have fewer rights.
- It listens only on a loopback address, and answers only if the request names this
  address. Otherwise a site could give its own name to that address.
- A session begins with a code of 128 random bits that works once and for five
  minutes. The code is after the `#` of the address, which browsers do not send.
- Each request needs a cookie that scripts cannot read, and a token that the page
  stores. Browsers send a cookie to all ports of a machine, and a
  [listener](services.md) of a module may be one of them. The token stays with the page.
- Requests that do not come from the page itself are refused, before their contents are
  read.
- The page may load and run only files that are part of the program. Texts of
  modules and packages are inserted as text, never as markup, and packages cannot add
  anything to the console.

Another program of your user could read the socket of the manager directly. The console
does not protect against that, and neither does anything else in Dolly.

## Crates

| Crate | Contents | Depends on |
|---|---|---|
| `dolly-json` | JSON with strict rules | |
| `dolly-schedule` | Decides who is next | |
| `dolly-graph` | Checks and compares connections | |
| `dolly-wire` | Types and limits of the protocol, no input or output | `dolly-json` |
| `dolly-store` | The database, and every transaction on it | `json`, `graph`, `wire` |
| `dolly-config` | Package, template and deployment files | `json`, `graph`, `wire`, `store` |
| `dolly-host` | The worker: writer thread, connections, processes | all above |
| `dolly-manager` | The manager | `config`, `host` |
| `dolly-cli` | The command `dolly` | all above |

Start reading with `dolly-store/src/private.rs`, the steps, and `exchange.rs`,
publishing and receiving. Everything else exists to call these two correctly.
