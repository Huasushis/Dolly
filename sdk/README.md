# Libraries for module authors

| Language | File | Use |
|---|---|---|
| Python 3.11 or newer | [python/dolly_module.py](python/dolly_module.py) | Copy it into your package |
| Node.js 20 or newer | [node/dolly-module.mjs](node/dolly-module.mjs) | Copy it into your package |
| Rust | [rust](rust) | Add the crate `dolly-module` to your program |

`dolly module new` does this for you. Start with the
[guide](../docs/module-guide.md). For other languages there is the
[protocol](../docs/protocol.md).

All three behave the same. They run the same test module against the same cases
in [conformance/sdk](../conformance/sdk).
