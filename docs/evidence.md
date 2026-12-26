# What was checked and measured

One command repeats everything except the container check and the measurements:

```sh
python3 conformance/check_all.py
```

- [Comparison with reference models](#comparison-with-reference-models)
- [Failures](#failures)
- [Module authors](#module-authors)
- [Network services](#network-services)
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
| The file system is full | `check_full_disk.py` fills a small file system three times down to the last byte while an instance is running. It waits, continues when there is room, and counts correctly |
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

## Many instances

`check_manager.py` kills the manager, workers and modules of real instances:

- A killed manager does not affect instances. The next one finds them, with the
  same process and the same run.
- If the manager is killed in the middle of a start, there is exactly one worker
  afterwards.
- A repeated command acts once. An outdated one is refused.
- A worker that ends three times within a minute stays off.
- If the lock of a directory is held by an unknown process, nothing is started.

## Speed

The measurements are being repeated. The results follow with the next change.

## What was not checked

- Real power failures, and storage devices that report too early.
- Other systems than Linux on x86-64.
- Operation over weeks.
- Defence against hostile modules. There is none, see
  [Access](instances.md#access).
