# SDK conformance

One module, written three times: with the Python, Node.js and Rust SDK. All
three must pass the same cases in `cases/`. Run them with
`python3 conformance/check_sdk.py`.

The [current value case](current.json) runs the three implementations as
publishers and readers. Two hubs connect the three senders to one input
of each reader. Two readings coincide. Readers match source identifiers
to ordinary messages, read twice, restart, and check that identical writes
cause no additional notification.

A new SDK is ready when the same module, written with it, passes too.

Run `python3 conformance/check_ports.py` for an instance with input and
output ports that share a name. It also tests the Python and Node.js
connections after a failed request. These connection checks and
`cargo test -p sdk-probe` feed the clients all four message statuses,
including an expired receipt, which gives no assurance of delivery.

The same three clients replay [a host conversation](reply.json) with a
loop that has room only for replies. It covers an older host response
without the extra field, a change before the first message is selected,
an unrelated wake-up, retrying the identical step, and a handler that
keeps the message. Ordinary producers and actions must wait for space.
A second case restores an output before the next observation. An
unchanged clock must not stop the client from retrying a writable send.
A final case changes an ordinary writable output to one reserved for
another input between `get` and `peek`. Neither the original handler nor
another producer may use that stale view.

The port check also connects the three real processes in a paced loop
with one place per queue. An outside sender uses a separate input, shares
the loop's hubs, or shares only the input ports through a separate hub.
Each process must consume and reply at least six more times in each of
three runs. After each run the test compares those counts with the
database's published, consumed and queued messages.
