# How Dolly works

For people who want to change Dolly, or to judge whether it does what it says.

- [Processes](#processes)
- [The way of a message](#the-way-of-a-message)
- [Current values](#current-values)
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

## Current values

An output may also keep a [current value](protocol.md#current). The step
stores a pending replacement. Writing the visible value cancels an older
pending change. No message is removed.

A connected output publishes changes in its ordinary exchange turn. The
older of the pending change and the first queued message goes first. A tie
publishes the change first. A value uses the same loop credit, pause and
scheduling rules as a message. Its publication needs no receiver queue
space. After the flush the worker updates affected input views. Readers
can miss intermediate values. Use messages if every transition matters.

Disconnecting an input removes its access. An output can keep a value
without readers. Removing the output deletes it. Pausing a sender keeps
its last publication visible and delays the next one. A paused reader
sees empty inputs until it resumes. A saved value can outlive a process.
Its presence alone says nothing about availability. The optional
`pendingValues` list in queue levels identifies connected outputs waiting
to publish a change.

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

A loop is a strongly connected component in which messages can return to
their sender. It includes a single module connected to itself. Two paths
that share a member and both return to it form one loop. A template
[selects one limit](files.md#loops) for each exact set of members.

### Counting publications

A publication costs one unit if its output reaches any input of the same
loop. All destinations receive that publication together, including those
outside the loop. A full hub on any branch blocks the publication on every
branch. Use a separate output for independent progress. Queuing a message,
receiving it, retrying a saved step or sending on an output that only leaves
the loop costs no units. Dolly never examines a message to decide whether it
should continue circulating.

A fixed budget runs down to zero. For continuous use, the loop can share
a token bucket. Each token permits one publication. The bucket starts full,
earns one token per configured period and discards excess time at capacity.
With a burst of B and period P, at most B + floor(T / P) publications can
be charged in an interval of length T under an unchanged policy. This is an
upper bound. Queues, scheduling and storage can all reduce throughput.

The writer uses elapsed monotonic time and integer fractions of a period.
It rotates among eligible output ports, skipping paused senders, sealed
outputs and routes without room. Receiving and sending on independent
routes can continue. Only a queued publication blocked solely by pacing
needs a timed wake-up. The writer checks the earliest such time before
sleeping and revisits ready senders between batches under load. It checks
the current routes again on waking. A future publication keeps
`--until-idle` from reporting completion.

The transaction that publishes to every destination also removes the
queued item and saves the balance, fractional time, publication count and
last output. An inspection projects the balance without writing. The
worker saves outstanding credit on orderly exit. A crash can lose time
since the last settlement. A restart never counts downtime as elapsed
time. A paused loop can earn up to its burst while the worker runs.

The existing database stores one versioned record in its metadata per
paced loop, keyed by sorted members. Fixed budgets keep their original
rows. A missing or invalid record fails the open. Unrelated connection
changes preserve the balance. Changing only the rate preserves the
fraction of the period already earned and clamps tokens to the new burst.
A different membership or an explicit change of policy starts a new
limit. Changing a fixed budget still sets the new amount.

### Making room for replies

If two senders keep filling their output, hub and input queues, both may
eventually need to send before either can consume. Time alone cannot
release a full queue. Paced paths reserve room for an atomic reply before
this happens.

For a queue with count limit N and byte limit L, the guaranteed number of
places is the smaller of N and max(1, floor(L / maximum message size)).
An empty queue accepts one permitted message. For each internal path,
add those guarantees for the output, hub and input. Count all messages
staged for the hub across its senders, plus publications still unconsumed
by that internal input. Moving an item between stages preserves the count.
When the count reaches the sum minus one, new independent sends onto
that path wait. This can apply before a queue of small messages is full.

A step can still use a reserved output if it consumes an input from a hub
of that same loop and the output has physical room. The store checks the
actual message token and every route in the transaction. The normal queue,
byte and storage limits still apply. On a shared hub this also covers
outside publishers and the messages they inject. An independent outside
hub cannot release that space. When choosing among unseen input messages,
the worker prefers a source that can enable the reply. Under continuous
pressure a separate outside source on that input can wait indefinitely.
Use separate inputs when they need independent service. The worker never
replaces a message already shown by `peek`. See the [protocol](protocol.md#get).

Before enabling pacing or reducing capacity, the worker checks for a
cycle where the retained queues already use all guaranteed places. The
preview identifies those members. Consume messages or enlarge a queue
before retrying. Changing the rate alone cannot free a queue.

The reservation protects the common one-for-one exchange. It cannot make
an arbitrary program consume, undo an already saturated configuration or
guarantee progress across amplifying fan-out, paused readers, or storage
failure. A cycle of full outputs waiting for other readers is reported as
**interlocked**. It describes the queue dependencies at observation time.
An independent consumer, a bounded consume-first step or a capacity
change may break the cycle. A rate limit alone cannot stop a low-rate
echo. Use a fixed budget when a hard total is required.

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
