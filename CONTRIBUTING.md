# Contributing

Bug reports, corrections and new examples are welcome.

## Reporting a mistake

Please include `dolly --version`, the template, and the output of
`dolly instance status NAME --json` or `dolly inspect DIRECTORY`. Look through it
first: it contains the state and parameters of your modules.

If you believe that a message was lost or counted twice, keep a copy of the
instance directory. It contains everything needed to find the cause.

## Changing the code

You need Rust, Python 3.11 or newer, Node.js 20 or newer, and
[bubblewrap](docs/confinement.md#requirements). The Rust version is
installed by `rustup` when you build. The [web console](crates/dolly-manager/web) is
plain JavaScript without a build step. Its check uses Firefox if it is installed, with
a temporary profile.

```sh
cargo build
python3 conformance/check_all.py --quick
```

| Directory | Contents |
|---|---|
| `crates` | Dolly itself, see [docs/architecture.md](docs/architecture.md) |
| `sdk` | Libraries for module authors |
| `examples` | Packages, templates and deployment files. They are tested too |
| `conformance` | Comparisons with reference models, and checks with real processes |
| `docs` | Documentation. `docs/cli.md` and `docs/management.md` are generated |

Please read [AGENTS.md](AGENTS.md) for the rules on names and tests. They apply to
everybody.

The container check needs podman or docker and is not part of `check_all.py`:

```sh
python3 conformance/check_container.py --engine podman
```

## Adding an SDK for another language

Implement [docs/protocol.md](docs/protocol.md), then write the test module of
`conformance/sdk` in your language and add it to `conformance/check_sdk.py`. An
SDK that passes all cases there behaves like the existing ones. The concept,
handlers that work on one step each, should stay the same, so that the guide
applies to all of them.

## License

Contributions are published under the [MIT license](LICENSE).
