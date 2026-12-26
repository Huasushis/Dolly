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
- [Web console](#web-console)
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
| Three services, two folders and a secret are given | They can be used. Everything else stays closed, also a link inside a folder that leads out of it. The secret does not appear in the log, although the module prints it |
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
- A message that was sent, but is not on the hub yet, still reaches a receiver that is
  about to be disconnected. This was wrong at first, and was found by the check of the
  web console on a busy machine.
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
- Connections change while the instance runs, also when a module has failed. A
  receiver comes and goes 20 times while two senders never stop, and every message is
  counted once.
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

Then it uses the console in a real Firefox without a window: it draws an instance, connects
modules with the pointer and with the keyboard, permits a loop, starts and changes
the instance, goes back to an earlier version, and sees changes that others make. No
error may appear in the browser's log. Other browsers were not tried.

A test compares all texts of the console with the Chinese dictionary, so that none is
missing.

## Speed

Expect some hundred to about a thousand messages per second and instance on an
ordinary computer. From sending to consumption it takes 5 to 35 milliseconds at
moderate load, and more than 100 with 64 pairs and messages of 128 KiB. The limit is the
storage device, not the processor: every step is on the device before the module is told
so. How long that takes varies greatly, here between 1 and 14 milliseconds on average, at
worst 612.

Measured on 26 December 2026 with version 0.1.0 on an Intel Core Ultra 7 265 with
Linux 7.3.8, on the btrfs file system of an SSD. The program was limited to 4 of the 20
processors, and the computer was also used for other things. The raw results are in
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

270 runs, 122064 messages, each consumed once. Failed transactions: 0. Grants without effect: 0. Longest single step: 277 ms. Longest flush: 612 ms.
"Grants without effect" are turns that a module got although it had nothing to do.

## What was not checked

- Real power failures, and storage devices that report too early.
- Other systems than Linux on x86-64.
- Operation over weeks.
- The web console in other browsers than Firefox.
- Errors in the kernel or in bubblewrap that would let a module break out.
