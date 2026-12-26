# Network services

A module can use a service on the network, such as a database or an HTTP server.
It connects by itself, in the protocol of the service. Dolly lets it reach the
addresses in the deployment file, and [no others](confinement.md).

The address comes from a deployment file, not from the template or the package.
The same application can then run on a laptop and in a container.

```sh
dolly plan template.json --deploy deployment.json      # check only
dolly run my-instance --deploy deployment.json
dolly instance deploy my-instance deployment.json      # with the manager
```

## Which address is right

**An address is always meant as seen from the place where Dolly runs.**
`127.0.0.1` inside a container is the container itself, not the machine it runs on.

| Dolly runs | The service runs | `kind` | `host` | Example |
|---|---|---|---|---|
| on the machine | on the same machine | `loopback` | `127.0.0.1` or `::1` | [local.json](../examples/deployments/local.json) |
| on the machine | in a container with a published port | `published` | `127.0.0.1` | [published.json](../examples/deployments/published.json) |
| in a container | in another container on a shared network | `compose` | name of the service | [container.json](../examples/deployments/container.json) |
| in a container | in the same container | `loopback` | `127.0.0.1` | |
| in a container | on the machine that runs the containers | `gateway` | `host.docker.internal` | [gateway.json](../examples/deployments/gateway.json) |
| anywhere | on another machine | `remote` | its name or address | [remote.json](../examples/deployments/remote.json) |
| anywhere | behind a Unix socket both can open | `unix` | `path` instead | [unix.json](../examples/deployments/unix.json) |

Things to know:

- For `compose`, use the port inside the container. Publishing it is unnecessary.
- For `gateway` with Docker on Linux, start the container with
  `--add-host host.docker.internal:host-gateway`. The service must listen on an
  address that containers can reach. A service bound to `127.0.0.1` cannot be
  reached this way.
- `localhost` is refused, because it may mean an IPv4 or an IPv6 address.
- A Unix socket must be below `/run/dolly-services/` or
  `/run/user/UID/dolly-services/`. A deployment file can then not point a module
  at the control socket of another program.
- `timeout_ms` limits how long connecting may take. It is also given to the module,
  which should apply it to the whole operation.

A module sees the name and port of the service as they are in the file, so
certificates and names in HTTP requests are right. Behind them is an address inside
the module's own network. Dolly accepts the connection there and passes the data
on, without looking at it. An address in numbers other than `127.0.0.1` or `::1` is
replaced by one such as `127.0.1.1`. Use names for services with certificates.

A module can have 64 open connections to each service.

## The file

| Field | Meaning |
|---|---|
| `zone` | Where Dolly runs: `host`, the default, or `container` |
| `networks` | Container networks they are attached to |
| `services` | Address and protocol of each service, by a name you choose |
| `bindings` | Module, then role, then service: `{"U": {"scale": "factor"}}` |

Dolly checks that each required role is bound, the declared protocol names
match and the address fits the zone. Planning does not contact a service.

## Checking a service at startup

The calling module knows its service protocol. It should perform a read-only
exchange from its own network before introducing itself to Dolly with
[`hello`](protocol.md#hello). A successful connection alone cannot identify
the service. Only the module can check its replies and authenticate it.

For example, [tally](../examples/packages/tally/main.mjs) sends a single
`SCALE/1` line when the `scale` role is bound. It expects the same protocol
name and an integer factor between 1 and 1,000. It waits at most the smaller
of `timeout_ms` and 15 seconds, leaving time for the host's 20-second
startup deadline. While it waits the module is starting. A wrong answer
prevents it from becoming ready even when no messages are waiting.
This example checks the reply format without authenticating the peer.

Each message still gets a fresh factor. A failed lookup leaves the message
waiting. Dolly restarts the module with the same binding. Repeated failures
lead to quarantine. Other modules can continue. With no binding, tally uses
its configured factor and makes no network request.

For connections forwarded by Dolly, `dolly instance status` also counts
connections and reports the last connection failure. Possible reasons are
`notFound` for an unknown name, `refused` if nobody listens there,
`timedOut`, and `failed` for anything else. A service that accepts a
connection and then gives an invalid answer can still appear in the
connection count. Check the module's log for application errors.

Every module sees only its own services.

## Credentials

Do not put passwords into any of these files: they are stored and displayed. Put
each into a file of its own that only you can read, and enter its path under
[`secrets`](confinement.md#giving-a-module-more).

## Trying it with containers

[examples/container](../examples/container/compose.yaml) runs an instance and a
service in two containers:

```sh
podman-compose -f examples/container/compose.yaml up --build
```

`U` then multiplies by 3, the answer of the service, instead of 2. Data is kept
in a volume, so the numbers continue at the next start.
