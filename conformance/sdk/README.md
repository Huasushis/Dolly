# SDK conformance

One module, written three times: with the Python, Node.js and Rust SDK. All
three must pass the same cases in `cases/`. Run them with
`python3 conformance/check_sdk.py`.

A new SDK is ready when the same module, written with it, passes too.
