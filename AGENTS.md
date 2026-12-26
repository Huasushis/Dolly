# Rules for working on Dolly

These rules apply to people and to coding agents.

## Names

- Use established technical terms. Do not invent names, abbreviations or
  metaphors for things that can be said in plain words.
- If a term specific to this project cannot be avoided, define it where it is
  first used with authority. Say (1) which concrete object, state or action it
  names, (2) how it relates to concepts that Dolly already uses, and (3) why an
  established term is not sufficient.
- This applies to identifiers, types, files, error codes, schema names,
  configuration keys, protocols, tests, documents, plans and reports.
- Names in the protocol need an explanation in plain words.
- Write out an abbreviation at its first use.
- Use one term for one concept, in code, tests, documents and output.
- If an abstraction cannot be explained in one or two plain sentences, do not
  add it.
- Before finishing a change, look at every new term again.

Text for users begins with plain words. Identifiers follow in `backticks`, after
the explanation.

Terms specific to Dolly, and where they are defined:

| Term | Definition |
|---|---|
| module, instance, template | [docs/files.md](docs/files.md) |
| component, copy | [docs/files.md](docs/files.md#components) |
| metric | [docs/files.md](docs/files.md#metrics) |
| hub | [docs/files.md](docs/files.md#hubs) |
| step | [docs/module-guide.md](docs/module-guide.md#steps-what-is-saved-together) |
| generation (`gen`), connection version (`rev`), configuration version (`cfg`) | [docs/protocol.md](docs/protocol.md#hello) |
| action, attachment, handle, to hold an attachment | [docs/protocol.md](docs/protocol.md#actions) |
| interlocked | [docs/architecture.md](docs/architecture.md#loops) |
| right (`look`, `operate`, `own`) | [docs/management.md](docs/management.md) |
| epoch, unresolved | [docs/architecture.md](docs/architecture.md#many-instances) |

## Code

- What must never happen is written down in
  [docs/architecture.md](docs/architecture.md#rules-that-always-hold). A change
  that touches one of these rules needs a test that fails without it.
- The models in `conformance/reference` describe the intended behaviour. Do not
  change a model to match the code.
- [docs/protocol.md](docs/protocol.md) is normative. Change it together with
  `dolly-wire`, the SDKs and the cases in `conformance/sdk`.
- The SDK files for Python and JavaScript are copied into packages. They stay a
  single file each, without dependencies.
- Comments say why, or state a rule that the code alone does not show.

## Checks

```sh
python3 conformance/check_all.py --quick --jobs 1
```

Run it before a commit. It builds everything, which needs about 2 GB of memory.
Limit it with `CARGO_BUILD_JOBS=2` on a small machine.

- A test kills only processes that it started itself.
- Tests write only to temporary directories.
- Do not hide a test that fails sometimes. Find the reason.
- Report what was measured and what was not. A check that was skipped is named.
