# What was checked and measured

One command repeats everything except the container check and the measurements:

```sh
python3 conformance/check_all.py
```

- [Comparison with reference models](#comparison-with-reference-models)
- [Failures](#failures)
- [Module authors](#module-authors)
- [Network services](#network-services)
- [Confinement](#confinement)
- [Changes while modules work](#changes-while-modules-work)
- [Many instances](#many-instances)
- [Speed](#speed)
- [What was not checked](#what-was-not-checked)

## Comparison with reference models

The design of Dolly came with small models in Python that describe the intended
behaviour. They are in [conformance/reference](../conformance/reference/README.md).
The Rust code gets the same random input as the models, and every single result
is compared.

| What | Input | Result |
|---|---|---|
| Who is next | 1500 random sequences | all 56 927 decisions equal |
| Connections: valid or not, and which paths | 4096 small graphs, all variants, and 20 000 random ones | equal |
| Reading JSON | 40 026 documents, most of them damaged | equal |
| Storage: every operation of modules and exchanges, with restarts | 400 random histories, 23 278 operations | equal |

## Failures

| Situation | Check |
|---|---|
| An error or the end of the process at any point of any transaction | `dolly-store/tests/faults.rs` stops each kind of transaction before and after every single write. Afterwards either everything or nothing is there |
| Power failure | The same file cuts the log at various places after the last flush, 60 variants. The steps reported as saved are always there, and the rest is a state that existed |
| The host is killed | `check_run.py` kills it 25 times at random moments. All messages are counted exactly once |
| The file system is full | `check_full_disk.py` starts an instance three times on a small file system that has no room for the log to grow. It waits, continues when there is room or can be stopped, and counts correctly |
| A module crashes, hangs, or sends nonsense | `dolly-host/tests` |
| A replaced process tries to change data | `dolly-host/tests/session.rs` |
| A module leaves processes behind | `check_run.py` |

This tests what Dolly does. Whether a storage device really keeps what it
reported as written can only be tested with real power failures. That was not done.

## Module authors

- The SDKs for Python, JavaScript and Rust run the same module against the same
  [cases](../conformance/sdk/cases): `check_sdk.py`.
- Clients that were written from the protocol alone, before this program existed,
  work with it: `check_run.py` with
  [conformance/reference/clients](../conformance/reference/clients).
- The minimal module printed in [protocol.md](protocol.md#a-minimal-module) is
  tested as it is printed.
- Code and links in the documentation are compared with the files:
  `check_docs.py`.

## Network services

`check_run.py` runs a module with a service that is slow, absent, gives wrong
answers or none, and comes back. Other modules continue meanwhile. IPv6 and Unix
sockets are included.

`check_container.py` uses real containers:

| From | To | Checked with |
|---|---|---|
| a container | another container, by service name | podman and docker |
| the machine | a container with a published port | podman and docker |
| a container | the machine | docker |

The data of the instance survives the replacement of its container.

## Confinement

`check_confinement.py` runs a module written to [break
out](../conformance/confinement/main.py). It makes 31 attempts: reading the home
directory, the instance or `/proc` of other processes, following a link to a private
file, changing the system or its own package, reaching the internet, a local port,
a Unix socket or an abstract one, sending signals to the worker, becoming another
user, and nine requests to the kernel such as creating a namespace, mounting,
tracing and `io_uring`. All fail.

An attempt could also fail because it is made wrongly. So the same module runs
without confinement, too, and there the attempts on files, sockets and processes
succeed.

| Also checked | Result |
|---|---|
| Three services, two folders and a secret are given | They can be used. Everything else stays closed, also a link inside a folder that leads out of it |
| Unrestricted network access is given | The network is open, the sockets of the desktop and all files stay closed |
| The module starts a process that detaches itself and ignores signals | It ends with the module |
| A module uses more memory, processes or files than permitted | It is ended, with the reason in its status |
| Requests that would undermine the confinement: links, Dolly's own directories, a folder another module could replace, a secret others can read | Refused before the start |
| Bubblewrap is not installed | Nothing runs |

## Changes while modules work

`dolly-store/tests` and `dolly-host/tests/worker.rs` change running instances:

- A receiver is replaced by two others while messages flow. Every module checks the
  numbers it receives itself. None is absent or repeated, and modules that are not
  concerned keep their process.
- A receiver that consumes nothing holds up the change until its time is over.
  Afterwards everything is as before. With `--discard` the change happens, and the
  number of lost messages is reported.
- The instance is stopped during a change: the change is given up.
- Attachments: a module can read only what it holds or what has just been brought to
  it. The contents are deleted with the last reference, also if the process or the
  host ended before.
- Actions: carried out once, in order, by modules that are asleep as well, or
  expired if no process got them in time.

The test that interrupts every transaction at every write includes these, 15 kinds in
all.

## Many instances

All of this is checked with workers as services of systemd, and as plain processes.

`check_manager.py` kills the manager, workers and modules of real instances:

- A killed manager does not affect instances. The next one finds them, with the
  same process and the same run.
- If the manager is killed in the middle of a start, there is exactly one worker
  afterwards.
- A repeated command acts once. An outdated one is refused.
- Connections change while the instance runs, also when a module has failed.
- A worker that ends three times within a minute stays off.
- If the lock of a directory is held by an unknown process, nothing is started.

## Web console

`check_web.py` first speaks HTTP like an attacker would. Requests are refused that name
another host, come from another site or port, have no cookie or no token, mix those of
two sessions, use a code twice, or ask for something the session has no right to. A
session that was closed gets nothing more.

Then it uses the console in a real Firefox without a window: it draws an instance, connects
modules with the pointer and with the keyboard, permits a loop, starts and changes
the instance, goes back to an earlier version, and sees changes that others make. No
error may appear in the browser's log. Other browsers were not tried.

A test compares all texts of the console with the Chinese dictionary, so that none is
missing.

## Speed

Expect some hundred to about a thousand messages per second and instance on an
ordinary computer. From sending to consumption it takes 10 to 25 milliseconds at
moderate load, and longer with many modules and messages of 4 KiB or more. The
limit is the storage device, not the processor: every step
is on the device before the module is told so. How long that takes varies
greatly, here between 3 and 25 milliseconds on average, at worst 829.

Measured on 26 December 2026 with version 0.1.0 on an Intel Core Ultra 7 265 with
20 threads and Linux 7.3.8, on the btrfs file system of an SSD, while the computer
was also used for other things. The raw results are in
[evidence/benchmark.jsonl](../evidence/benchmark.jsonl). To repeat it:

```sh
cargo run --release -p dolly-host --example benchmark -- --full > result.jsonl
python3 evidence/summarize.py result.jsonl
```

Each **pair** is a module that sends and one that receives, with a hub of its own.
All pairs share one instance. The modules are tasks inside the test program, so
the time for pipes and module programs is not included. There are five rounds.
Each round first measures how much is possible, and then sends 30, 70 and 110
percent of that. "Burst" sends 8 messages at once, and a "slow receiver" pauses
for 5 milliseconds after each message. Numbers are the median of the
rounds, unless the column says otherwise.

### Sending as fast as possible

Median of the rounds, and the lowest and highest.

| Pairs | Bytes | Messages/s | Processor | Memory MiB | Written per message KiB | Commits per flush | Flush ms |
|---|---|---|---|---|---|---|---|
| 1 | 64 | 251 (130 to 283) | 12 % | 6 | 124 | 2.0 | 3.46 (3.08 to 6.99) |
| 1 | 4096 | 81 (38 to 93) | 6 % | 6 | 149 | 2.0 | 11.1 (9.6 to 24.68) |
| 1 | 131072 | 168 (44 to 244) | 17 % | 8 | 286 | 2.0 | 4.42 (2.91 to 17.97) |
| 8 | 64 | 1113 (840 to 1197) | 20 % | 7 | 65 | 15.0 | 4.39 (4.03 to 6.3) |
| 8 | 4096 | 735 (633 to 1110) | 20 % | 7 | 89 | 14.6 | 6.28 (3.92 to 7.6) |
| 8 | 131072 | 264 (162 to 297) | 25 % | 13 | 305 | 12.4 | 9.08 (7.1 to 16.72) |
| 64 | 64 | 1173 (493 to 1722) | 24 % | 8 | 62 | 27.0 | 6.43 (3.98 to 16.42) |
| 64 | 4096 | 815 (386 to 1109) | 20 % | 9 | 89 | 24.3 | 8.07 (6.57 to 15.74) |
| 64 | 131072 | 176 (125 to 495) | 20 % | 34 | 330 | 13.2 | 15.47 (4.63 to 21.61) |

### From the planned moment of sending until consumed

Milliseconds, p50 / p95 / p99.

| Pairs | Bytes | steady 30% | steady 70% | steady 110% | burst 30% | slow receiver |
|---|---|---|---|---|---|---|
| 1 | 64 | 7.6 / 12.1 / 12.9 | 12.4 / 29.2 / 32.6 | 71.0 / 150 / 179 | 29.3 / 51.6 / 55.8 | 295 / 509 / 526 |
| 1 | 4096 | 13.9 / 25.0 / 36.3 | 24.2 / 43.6 / 55.2 | 58.0 / 86.7 / 89.9 | 57.9 / 98.4 / 121 | 152 / 228 / 232 |
| 1 | 131072 | 12.0 / 23.3 / 40.1 | 13.0 / 29.9 / 33.2 | 111 / 197 / 200 | 38.1 / 124 / 141 | 155 / 258 / 261 |
| 8 | 64 | 11.9 / 21.1 / 31.7 | 13.9 / 28.9 / 32.1 | 43.5 / 196 / 224 | 41.9 / 69.5 / 75.2 | 173 / 258 / 267 |
| 8 | 4096 | 11.5 / 22.5 / 32.6 | 19.6 / 36.9 / 41.7 | 31.4 / 44.6 / 47.8 | 45.1 / 85.7 / 86.5 | 135 / 214 / 229 |
| 8 | 131072 | 17.1 / 42.7 / 53.4 | 15.9 / 36.3 / 40.3 | 28.4 / 63.8 / 68.2 | 92.4 / 168 / 168 | 23.3 / 44.9 / 46.7 |
| 64 | 64 | 21.2 / 44.1 / 49.4 | 23.0 / 55.3 / 79.6 | 31.5 / 457 / 490 | 203 / 331 / 341 | 27.0 / 41.2 / 49.6 |
| 64 | 4096 | 32.2 / 85.2 / 90.8 | 71.7 / 119 / 138 | 91.3 / 725 / 854 | 485 / 830 / 858 | 54.5 / 381 / 611 |
| 64 | 131072 | 272 / 397 / 397 | 195 / 382 / 382 | 335 / 603 / 912 | 785 / 1344 / 1353 | 291 / 440 / 440 |

### Where the time goes at 70 %

Milliseconds, p50 / p99.

| Pairs | Bytes | until saved | until on the hub | until received | until consumed |
|---|---|---|---|---|---|
| 1 | 64 | 7.8 / 27.5 | 0.0 / 0.0 | 0.0 / 0.0 | 3.9 / 15.0 |
| 1 | 4096 | 13.3 / 39.8 | 0.0 / 0.0 | 0.0 / 0.0 | 8.8 / 27.0 |
| 1 | 131072 | 8.7 / 23.8 | 0.0 / 0.0 | 0.0 / 6.8 | 4.8 / 13.5 |
| 8 | 64 | 9.0 / 24.4 | 0.0 / 7.6 | 0.0 / 0.0 | 5.1 / 16.6 |
| 8 | 4096 | 11.8 / 31.0 | 0.0 / 0.0 | 0.0 / 0.0 | 6.8 / 21.6 |
| 8 | 131072 | 10.4 / 35.2 | 0.0 / 12.7 | 0.0 / 12.8 | 5.2 / 16.4 |
| 64 | 64 | 11.3 / 50.4 | 0.0 / 24.2 | 0.0 / 8.2 | 6.7 / 29.2 |
| 64 | 4096 | 28.7 / 97.3 | 0.0 / 56.2 | 0.0 / 15.7 | 18.7 / 58.0 |
| 64 | 131072 | 103 / 361 | 28.0 / 93.5 | 0.0 / 61.8 | 30.9 / 68.5 |

### Overload at 110 %

| Pairs | Bytes | Messages/s | Most waiting messages | Longest time to drain ms |
|---|---|---|---|---|
| 1 | 64 | 209 | 3 | 24 |
| 1 | 4096 | 82 | 3 | 30 |
| 1 | 131072 | 141 | 2 | 61 |
| 8 | 64 | 962 | 22 | 36 |
| 8 | 4096 | 690 | 21 | 29 |
| 8 | 131072 | 268 | 16 | 17 |
| 64 | 64 | 766 | 270 | 91 |
| 64 | 4096 | 466 | 250 | 102 |
| 64 | 131072 | 173 | 35 | 90 |

At 110 percent the senders have to wait, and the time counts from the moment a
message should have been sent. The queues stay within their limits, and are empty
again within a tenth of a second after sending stops.

270 runs, 97350 messages, each consumed once. Failed transactions: 0. Grants without effect: 0. Longest single step: 442 ms. Longest flush: 829 ms.
"Grants without effect" are turns that a module got although it had nothing to do.

## What was not checked

- Real power failures, and storage devices that report too early.
- Other systems than Linux on x86-64.
- Operation over weeks.
- Errors in the kernel or in bubblewrap that would let a module break out.
