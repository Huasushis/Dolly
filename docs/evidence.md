# What was checked and measured

Run the local checks from the repository root.

```sh
python3 conformance/check_all.py
```

The command builds the programs, runs the tests and reports each group.
A group marked `partial` ran some checks and skipped others. A group marked
`skipped` ran none. Read the reasons printed with those groups even if the
command exits successfully. Use `--jobs 1` to run one group at a time.
The [container checks](#network-services) and [measurements](#speed) run
separately.

The checks below describe what the current code tests. The performance
tables are historical measurements from one machine.

- [Comparison with reference models](#comparison-with-reference-models)
- [Failures](#failures)
- [Module authors](#module-authors)
- [Network services](#network-services)
- [Confinement](#confinement)
- [Changes while modules work](#changes-while-modules-work)
- [Many instances](#many-instances)
- [Web console](#web-console)
- [Speed](#speed)
- [What was not checked](#what-was-not-checked)

## Comparison with reference models

The design of Dolly came with small models in Python that describe the intended
behaviour. They are in [conformance/reference](../conformance/reference/README.md).
Each comparison feeds a reproducible sequence of inputs to the model and
the Rust implementation. The graph generator sorts the sets of modules that
form loops before assigning random budgets. An earlier version depended on
Python's set iteration order. Even with the same random seed, different
processes could produce different graphs. The test runner now compares
generated inputs from two processes using different hash seeds.

| Comparison | Default input | What must agree |
|---|---|---|
| Scheduling | 1,500 random sequences | Which module gets a turn, when no module gets one, and the charge for each completed turn |
| Connections | 4,096 assignments of three outputs and three inputs to two hubs, plus 20,000 random graphs | Acceptance, routes, paths, loops and which outputs use a loop budget |
| Reading JSON | 40,026 documents including damaged inputs | Acceptance and the decoded value |
| Storage | 400 random histories, 23,278 operations in the recorded comparison | Operation results and visible state, including versions, queue lengths, first messages and remaining budgets |

With seed 29 the quick option `--quick` compares 100 storage histories
and 5,538 operations. The default command compares 400 histories and
23,278 operations. The output records the mode, the actual counts and
any reported skips. The storage comparison excludes initial setup and the
first start of each module. It includes later restarts and reopening the
database. The checker verifies that reopening writes no data to the reference
database and preserves each module's metadata, including the last move.

The storage comparison reconstructs candidate messages from each
subscription. It cannot establish which message an actual client already
saw. Separate [session tests](../crates/dolly-host/tests/session.rs) request
the first message with `peek`, deliver another message from a different
source, reopen the store and verify the original message and token until
consumption. They also check the choice when no client has looked yet.

**Correction to the earlier storage result.** An earlier version of
[`check_store.py`](../conformance/check_store.py) cleared the model's record
of each module's last exchange when reopening the database. That adjustment
hid a difference in which exchange came next. For example, if two outputs
were ready after reopening, the first could be served twice in a row.
The current comparison leaves the model's position intact. The store saves
the position in the exchange transaction. The fault tests also check that
a failed exchange leaves the position unchanged.

## Failures

| Situation | Check |
|---|---|
| An error or the end of the process at any point of any transaction | `dolly-store/tests/faults.rs` stops each kind of transaction before and after every single write. Afterwards either everything or nothing is there |
| Power failure | The same file cuts the log at various places after the last flush, 60 checks including repeated positions. The steps reported as saved are always there, and the rest is a state that existed |
| The host is killed | `check_run.py` kills a test worker 25 times at random moments and compares both receivers' totals with the values produced by the senders |
| The file system is full | [Two bounded tests](../conformance/check_full_disk.py) check log growth at startup, recovery during processing, and stopping while the volume is full |
| A module crashes, hangs, or sends nonsense | `dolly-host/tests` |
| A replaced process tries to change data | `dolly-host/tests/session.rs` |
| A module leaves processes behind | `check_run.py` |

The disk tests first verify the type, mount and capacity of a private,
temporary file system. In three runs the 24 MiB volume has 1 MiB free at
startup. A second test fills a 12 MiB volume three times while the same
worker processes messages. It holds a read-only database snapshot so
the log needs to grow. It verifies that a one-byte write is refused, the
worker records a new failure and processing resumes after space is freed
without replacing the module processes. Both tests check final totals and
message counts.

The crash and full-disk scenarios compare totals and step counts. These checks alone
cannot rule out individual errors that cancel one another. Cutting the log
simulates a power failure. Whether a particular storage device keeps what it
reported as written requires a real power failure, which was not tested.

## Module authors

- The software development kits (SDKs) for Python, JavaScript and Rust
  run the same [cases](../conformance/sdk/cases). The checker
  [`check_sdk.py`](../conformance/check_sdk.py) requires a successful command
  and one passing result for each expected case. It also checks generated
  packages and examples.
- [`check_ports.py`](../conformance/check_ports.py) tests an input and an output
  that share a name, both with and without a reader for the output.
- The instance tests run [independent clients](../conformance/reference/clients)
  from the design package. The original client files are unchanged.
  [The startup adapter](../conformance/check_run.py) copies the stopping
  threshold from `values.goal` to the top-level `goal` field those clients
  expect. It hands them the adapted configuration and then starts the
  original program. The clients exchange protocol messages directly
  with the host. This checks compatibility with that startup adaptation.
- The minimal module printed in [protocol.md](protocol.md#a-minimal-module) is
  tested as it is printed.
- The documentation checker `check_docs.py` compares marked examples with
  the source and checks links to local files.

## Network services

`check_run.py` checks the [tally startup exchange](services.md#checking-a-service-at-startup)
with no waiting input, a wrong protocol and a delayed response. It also checks
that the module reads a new factor for each message, including a failure
after a successful startup. Other modules continue when a service is slow,
absent or silent. The totals are checked again after recovery. IPv6 and
Unix sockets are checked where available. The output names skipped checks.

Run [`check_container.py`](../conformance/check_container.py) with `--build`
to build the container image from the current checkout. Otherwise the command
may reuse an existing local image. The following table describes the previous
container checks.

| From | To | Checked with |
|---|---|---|
| a container | another container, by service name | podman and docker |
| the machine | a container with a published port | podman and docker |
| a container | the machine | docker |

The container-to-container check replaces the instance container and verifies
that the second run continues with the first run's data.

## Confinement

The [confinement check](../conformance/check_confinement.py) compares a
[test module](../conformance/confinement/main.py) with and without isolation.
Both runs use files in temporary directories and local test servers. The
unconfined control checks that the files and sockets are accessible. The
confined run checks which of them the module can reach with each grant.

An older report counted 31 attempted operations. The current tests use
different evidence for several of those rules, so that count no longer
describes the checks.

| Rule | What the current tests inspect |
|---|---|
| Private files stay outside the module | Access to a temporary home directory, the test instance and a private test file, directly and through a symbolic link |
| The module cannot write to the system or its package | Read-only mount flags on the root, system and package directories. Writes are exercised in test directories only |
| The module sees only its own processes and has limited privileges | Visible processes, the module's own kernel status, user mapping, device types, and absence of a controlling terminal |
| Network access needs a grant | Loopback interfaces, local name resolution settings, and connections to local test ports and Unix sockets, including an abstract socket |
| Individual grants are honoured | Replies from three test services, files in read-only and writable folders, a local listener, and redaction of a test secret from the log |
| Unrestricted networking needs explicit permission | Refusal without a grant, then access to the test port with a grant while the local Unix sockets remain unavailable |
| A process cannot outlive its module | A detached child that ignores the termination signal and a check for remaining processes |
| Resource limits apply | Bounded tests of memory, processes and file space, checking the reported reason for stopping the module |
| Invalid grants and missing isolation tools are refused | Examples include links, Dolly's own directories, overlapping folders, a secret readable by others, and a missing bubblewrap executable |

The module checks that system call filtering is active. A separate
[unit test](../crates/dolly-host/src/confine.rs) evaluates the generated
filter in memory for both network modes. It covers namespace creation,
mounting, process tracing, loading kernel programs, asynchronous input and
output, key management, terminal controls, socket families and, on x86-64,
the alternate system call numbering. This verifies the filter's decisions
on those inputs. It does not issue each privileged operation to the kernel.

The test module uses a temporary home and checks whether the parent is
visible without reading its environment. It avoids fixed system writes,
raw disk access, identity changes, signals to the parent and connections
to public servers. The local network checks do not establish how an external
service behaves.

## Changes while modules work

`dolly-store/tests` and `dolly-host/tests/worker.rs` change running instances:

- A receiver is replaced by two others while messages flow. Every module checks the
  numbers it receives itself. None is absent or repeated, and modules that are not
  concerned keep their process.
- A message that was sent, but is not on the hub yet, still reaches a receiver that is
  about to be disconnected. This was wrong at first, and was found by the check of the
  web console on a busy machine.
- A reader joining an existing hub does not get old messages, including
  messages still in a sender's output. When all readers are replaced,
  explicit discard removes the old messages and the sender can no longer
  mistake them for published ones.
- A receiver that consumes nothing can hold up its removal until the
  deadline. The operator may explicitly discard its waiting messages with
  `--discard`. Readers that stay on a shared hub must still consume the
  messages of a sender being removed. The test checks that a refused change
  leaves the existing process running.
- The instance is stopped during a change: the change is given up.
- The [session tests](../crates/dolly-host/tests/session.rs) check abandoned
  uploads after disconnects and worker restarts, a temporary database lock,
  a late close after a module is replaced, and a sender waiting for space.
  The [storage tests](../crates/dolly-store/tests/retention.rs) check the
  message, holds and chunks directly in SQLite. They reopen the database
  with one reader left and again during cleanup. A second 8 MiB upload must
  reuse free pages. These tests do not establish secure erasure.
- Actions: carried out once, in order, by modules that are asleep as well, or
  expired if no process got them in time.

The [fault tests](../crates/dolly-store/tests/faults.rs) cover 21 kinds of
transactions, including paced fan-out, saving credit on shutdown, the
release of temporary uploads, the choice of a
message for an input with several sources, the acknowledgement of a
time-limited action and the transition from accepting a module restart to
recording the observed generation.

A [delivery test](../crates/dolly-store/tests/delivery.rs) closes and
reopens the database after each publication and receipt. It verifies
16 distinct messages and the 24 expected deliveries to individual readers.
A [connection test](../crates/dolly-store/tests/reconnect.rs) adds another
source to an input, then reopens the database before looking at the
original message again. The original head and token must remain available.

## Continuous loops

The original graph and storage models cover finite budgets only. The
[pacing tests](../crates/dolly-store/tests/pace.rs) use a controlled
clock to check the exact boundary, fractional progress across restarts,
burst cap, shared rotation, failed transactions and configuration
changes. A real lock test checks the publication time after a wait.
[Reply tests](../crates/dolly-store/tests/replies.rs) compare the same
shallow queues under both policies, including a shared hub and a shared
input. [Writer tests](../crates/dolly-host/tests/pacing.rs) wait for
publications without polling, change a long deadline and verify wake-up
after a reader consumes.

[Manager checks](../conformance/check_manager.py) kill the test worker
with its allowance exhausted and exercise a live policy change. The
[port checks](../conformance/check_ports.py) run Python, JavaScript and
Rust in the same loop across restarts. [Browser checks](../conformance/check_web.py)
create the return connection, switch policies and distinguish waiting
for a token from waiting for a reader. These checks cannot establish
progress for arbitrary module programs or long-term resource usage.

## Many instances

The manager tests run with workers as ordinary processes. They also run as
services when systemd is available for the current user.

`check_manager.py` kills the manager, workers and modules of real instances:

- A killed manager does not affect instances. The next one finds them, with the
  same process and the same run.
- If the manager is killed in the middle of a start, there is exactly one worker
  afterwards.
- A repeated command returns its saved result while the record is retained.
  An outdated request is refused. The pause receipt records the exchange count
  for that worker run and the modules still allowed to exchange messages.
- A restart receipt distinguishes the old generation from a newly observed
  process. When the outcome cannot be confirmed it stays unknown. The tests
  include a manager restart while the worker is still replacing a process.
- Connections change while the instance runs, including when a module has
  failed. In 20 changes a receiver is added and removed ten times while two
  senders keep working. The test compares both continuing receivers' step counts
  with the hub position and the number of published messages.
- An instance goes back to an earlier version of its configuration.
- Everything that can be looked at gives the same kind of answer for a running and a
  stopped instance.
- A worker that ends three times within a minute stays off.
- If the lock of a directory is held by an unknown process, nothing is started.

## Web console

`check_web.py` first speaks HTTP like an attacker would. Requests are refused that name
another host, come from another site or port, have no cookie or no token, mix those of
two sessions, use a code twice, or ask for something the session has no right to. A
session that was closed gets nothing more. If the port of the console is taken, the manager
works without it.

If Firefox is installed, the test starts it without a window and with a new
profile in a temporary directory. It draws an instance, connects
modules with the pointer and with the keyboard, permits a loop, starts and changes
the instance, goes back to an earlier version, and sees changes that others make. No
error may appear in the browser's log.

At widths of 760 and 360 pixels the test also checks that pressing a port leaves the
canvas in place, a cancelled drag makes no connection, and the drawing fits after
zooming out. It checks that the chosen layout survives creation, that a late plan
cannot be applied after a new edit, and that a read-only session shows the saved
configuration even if the same tab has an unsaved draft. A new login must clear
previous notices. The test delays the first status reply and checks that a
navigation tab cannot be clicked before its position is known. A running instance
is paused and resumed. The browser shows the remaining exchange scope and
checks a replacement process number against the worker's status. Pasting ambiguous
or malformed configuration text must preserve the drawing, and a change of
label alone must appear in the preview.

The Chinese console was also checked manually in the ChatGPT in-app browser,
including dragging an output to an input, fitting the drawing and undoing the edit.

A separate test looks up literal translation keys and management operation
descriptions in the Chinese dictionary. This catches missing entries for
those keys. It does not evaluate translation quality.

## Speed

The tables below describe one historical benchmark. They do not measure
the current checkout. In the recorded runs, median throughput at full load
ranged from 216 to 1,270 messages per second across the tested combinations
of payload size and number of pairs. Storage flushes sometimes took much
longer than their average, with a maximum of 612 milliseconds.

Measured on 26 December 2026 with version 0.1.0 on an Intel Core Ultra 7 265 with
Linux 7.3.8, on the btrfs file system of an SSD. The program was limited to 4 of the 20
processors, and the computer was also used for other things. The raw results are in
[evidence/benchmark.jsonl](../evidence/benchmark.jsonl). To measure the current
code, write a new file and summarise it separately. The first command runs the
benchmark. The second reads the saved results without rerunning it.

```sh
cargo run --release -p dolly-host --example benchmark -- --full > result.jsonl
python3 evidence/summarize.py result.jsonl
```

The current full benchmark uses 1, 8 and 64 pairs, payloads of 64, 4,096
and 131,072 bytes and five seeds. At each combination it measures capacity
once, then runs steady traffic, bursts and a slow receiver at 30%, 70% and
110% of that capacity. This gives 450 measurements. For a smaller check,
replace `--full` with `--sample` to run all nine loads and one calibration
for one pair, 64 bytes and one seed. Omitting both options runs the 36
short measurements. The repository test command does not run these benchmarks.

The planned count for each load is the target rate times the injection
window, rounded to the nearest message with a minimum of one. It is the
same for the three traffic patterns at each target rate in the full run.
The program retains scheduled messages even if a sender has to wait.
It records the number of blocked attempts, the drain time and deliveries
per hub. The summary rejects missing or duplicate measurements for the
selected mode. Linux temperature thresholds exposed by the system are
recorded in thousandths of a degree Celsius when available. These limits
cannot establish whether the processor slowed down during a measurement.

Each **pair** is a module that sends and one that receives, with a hub of its own.
All pairs share one instance. The modules are tasks inside the test program, so
the time for pipes and module programs is not included. A burst sends eight
messages together. A slow receiver pauses for five milliseconds after each
message.

The historical run had five rounds per combination. Each round measured
capacity, tried steady traffic at 30%, 70% and 110%, burst traffic at 30%
only, and one slow-receiver rate capped at the lower of 70% of capacity
and 250 messages per pair per second. No temperature limits were recorded.
The tables below give medians unless indicated otherwise.

### Sending as fast as possible

Median of the rounds, and the lowest and highest.

| Pairs | Bytes | Messages/s | Processor | Memory MiB | Written per message KiB | Commits per flush | Flush ms | Longest wait for a turn ms |
|---|---|---|---|---|---|---|---|---|
| 1 | 64 | 373 (119 to 596) | 15 % | 7 | 124 | 2.0 | 2.33 (1.43 to 7.66) | 17 |
| 1 | 4096 | 274 (253 to 292) | 14 % | 7 | 145 | 2.0 | 3.11 (2.87 to 3.39) | 10 |
| 1 | 131072 | 216 (205 to 245) | 21 % | 9 | 286 | 2.0 | 3.3 (2.88 to 3.46) | 3 |
| 8 | 64 | 1270 (1087 to 1300) | 20 % | 8 | 65 | 15.0 | 3.84 (3.75 to 4.8) | 21 |
| 8 | 4096 | 910 (767 to 1140) | 21 % | 8 | 89 | 15.0 | 4.95 (3.88 to 6.12) | 38 |
| 8 | 131072 | 303 (230 to 391) | 24 % | 14 | 301 | 12.9 | 8.24 (6.42 to 11.6) | 69 |
| 64 | 64 | 962 (894 to 1719) | 20 % | 8 | 62 | 26.6 | 8.23 (4.19 to 8.88) | 1031 |
| 64 | 4096 | 940 (707 to 1457) | 22 % | 9 | 89 | 24.4 | 6.91 (4.21 to 10.2) | 1032 |
| 64 | 131072 | 359 (200 to 467) | 29 % | 37 | 333 | 16.4 | 6.78 (5.01 to 14.03) | 1152 |

With 64 pairs, 128 modules take turns, and all of them want to work all the time. The
longest wait for a turn is then about a second. It is as long after a burst (1.2 seconds)
and with slow receivers (1.0), 0.8 seconds at 70 percent, and 0.3 seconds at 30 percent.
With 8 pairs it never exceeded 0.15 seconds. [Architecture](architecture.md#who-is-next)
explains why.

### From the planned moment of sending until consumed

Milliseconds, p50 / p95 / p99.

| Pairs | Bytes | steady 30% | steady 70% | steady 110% | burst 30% | slow receiver |
|---|---|---|---|---|---|---|
| 1 | 64 | 5.6 / 10.1 / 14.4 | 5.1 / 7.6 / 9.8 | 8.1 / 10.4 / 55.6 | 12.9 / 20.9 / 30.2 | 308 / 565 / 587 |
| 1 | 4096 | 8.2 / 10.0 / 14.6 | 9.0 / 16.2 / 20.2 | 58.7 / 98.9 / 102 | 23.3 / 37.6 / 44.3 | 310 / 569 / 592 |
| 1 | 131072 | 9.5 / 19.5 / 21.6 | 10.3 / 20.7 / 24.7 | 82.7 / 162 / 163 | 28.2 / 51.4 / 57.1 | 302 / 518 / 533 |
| 8 | 64 | 10.5 / 26.6 / 37.9 | 11.9 / 31.3 / 41.5 | 52.3 / 104 / 122 | 30.5 / 55.0 / 59.1 | 226 / 354 / 364 |
| 8 | 4096 | 11.6 / 29.5 / 37.0 | 13.4 / 26.1 / 31.0 | 64.0 / 142 / 153 | 38.7 / 70.5 / 75.4 | 172 / 263 / 267 |
| 8 | 131072 | 18.7 / 46.9 / 51.9 | 18.8 / 45.1 / 54.3 | 24.3 / 144 / 161 | 84.5 / 182 / 190 | 46.6 / 92.9 / 107 |
| 64 | 64 | 34.1 / 57.4 / 69.2 | 33.8 / 59.7 / 78.6 | 44.2 / 76.7 / 94.3 | 310 / 474 / 491 | 33.5 / 60.0 / 70.0 |
| 64 | 4096 | 22.0 / 73.6 / 73.6 | 29.1 / 83.8 / 90.7 | 99.6 / 642 / 870 | 240 / 405 / 412 | 44.5 / 67.1 / 77.2 |
| 64 | 131072 | 119 / 185 / 185 | 129 / 207 / 215 | 115 / 399 / 649 | 713 / 1240 / 1246 | 287 / 400 / 570 |

### Where the time goes at 70 %

Milliseconds, p50 / p99.

| Pairs | Bytes | until saved | until on the hub | until received | until consumed |
|---|---|---|---|---|---|
| 1 | 64 | 3.4 / 6.9 | 0.0 / 0.0 | 0.0 / 0.0 | 1.8 / 4.5 |
| 1 | 4096 | 5.7 / 14.1 | 0.0 / 0.0 | 0.0 / 0.0 | 3.4 / 9.8 |
| 1 | 131072 | 6.8 / 17.1 | 0.0 / 7.1 | 0.0 / 0.0 | 3.6 / 11.0 |
| 8 | 64 | 7.5 / 33.5 | 0.0 / 7.9 | 0.0 / 0.0 | 4.2 / 23.3 |
| 8 | 4096 | 8.4 / 24.1 | 0.0 / 0.0 | 0.0 / 0.0 | 4.7 / 16.6 |
| 8 | 131072 | 12.0 / 37.2 | 0.0 / 12.7 | 0.0 / 12.8 | 5.4 / 19.1 |
| 64 | 64 | 17.7 / 52.9 | 0.0 / 34.3 | 0.0 / 9.6 | 9.6 / 31.9 |
| 64 | 4096 | 13.6 / 54.7 | 0.0 / 48.4 | 0.0 / 10.8 | 7.7 / 37.8 |
| 64 | 131072 | 58.5 / 175 | 15.4 / 123 | 0.0 / 47.6 | 18.5 / 49.2 |

### Overload at 110 %

| Pairs | Bytes | Messages/s | Most waiting messages | Longest time to drain ms |
|---|---|---|---|---|
| 1 | 64 | 407 | 2 | 116 |
| 1 | 4096 | 271 | 3 | 12 |
| 1 | 131072 | 215 | 2 | 12 |
| 8 | 64 | 1236 | 27 | 25 |
| 8 | 4096 | 941 | 19 | 43 |
| 8 | 131072 | 254 | 16 | 18 |
| 64 | 64 | 1045 | 488 | 115 |
| 64 | 4096 | 814 | 223 | 150 |
| 64 | 131072 | 322 | 65 | 30 |

At 110 percent the senders have to wait, and the time counts from the moment a
message should have been sent. The queues stay within their limits, and are empty
again within 0.15 seconds after sending stops.

The historical file records 270 runs and 122,064 messages, zero failed
transactions and zero turns in which a module had nothing to do. The longest
single step took 277 milliseconds and the longest flush took 612 milliseconds.

**What the message count means.** The earlier benchmark stored one consumption
time for each hub and sequence number. A second consumption could overwrite
that time. The earlier summary printed “each consumed once” without a
separate count. The original data cannot establish that claim.

The current [benchmark](../crates/dolly-host/examples/benchmark.rs) checks
that each sent message was published, received and consumed once, using the
hub and sequence number. It checks the sender, receiver and total, then
records the number of verified deliveries as `verifiedDeliveries`.
The [summary](../evidence/summarize.py) distinguishes records with this count
from earlier records and rejects a count that disagrees with the message
total. The check applies to this benchmark's one-sender, one-receiver pairs.

## What was not checked

- Real power failures, and storage devices that report too early.
- Other systems than Linux on x86-64.
- Operation over weeks.
- The complete browser test outside Firefox, and touch input on physical devices.
- Errors in the kernel or in bubblewrap that would let a module break out.
