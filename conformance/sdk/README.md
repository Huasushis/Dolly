# SDK conformance

One module, written three times: with the Python, Node.js and Rust SDK. All
three must pass the same cases in `cases/`. Run them with
`python3 conformance/check_sdk.py`.

A new SDK is ready when the same module, written with it, passes too.

Run `python3 conformance/check_ports.py` for an instance with input and
output ports that share a name. It also tests the Python and Node.js
connections after a failed request. These connection checks and
`cargo test -p sdk-probe` feed the clients all four message statuses,
including an expired receipt, which gives no assurance of delivery.
