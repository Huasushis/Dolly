# Network services

A module can use a service on the network, such as a database or an HTTP server.
Dolly tells it the address and otherwise stays out of the connection: the module
connects by itself, in the protocol of the service.

The address comes from a deployment file, not from the template or the package.
The same application can then run on a laptop and in a container.

```sh
dolly plan template.json --deploy deployment.json      # check only
dolly run my-instance --deploy deployment.json
dolly instance deploy my-instance deployment.json      # with the manager
```

## Which address is right

**An address is always meant as seen from the module.** `127.0.0.1` inside a
container is the container itself, not the machine it runs on.

| Dolly runs | The service runs | `kind` | `host` | Example |
|---|---|---|---|---|
| on the machine | on the same machine | `loopback` | `127.0.0.1` or `::1` | [local.json](../examples/deployments/local.json) |
| on the machine | in a container with a published port | `published` | `127.0.0.1` | [published.json](../examples/deployments/published.json) |
| in a container | in another container on a shared network | `compose` | name of the service | [container.json](../examples/deployments/container.json) |
| in a container | in the same container | `loopback` | `127.0.0.1` | |
| in a container | on the machine that runs the containers | `gateway` | `host.docker.internal` | [gateway.json](../examples/deployments/gateway.json) |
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
- `timeout_ms` is given to the module, which has to apply it.

## The file

| Field | Meaning |
|---|---|
| `zone` | Where the modules run: `host` or `container` |
| `networks` | Container networks they are attached to |
| `services` | Address and protocol of each service, by a name you choose |
| `bindings` | Module, then role, then service: `{"U": {"scale": "factor"}}` |

Dolly checks that every required role is bound, that roles and services speak
the same protocol, and that the kind of address fits the zone. It does not check
that the service answers. If a module cannot reach it, the module fails, is
started again, and appears in `dolly instance status`. It is not given a
different address instead.

Every module sees only its own services.

## Credentials

Do not put passwords into any of these files: they are stored and displayed. Let
the module read them from a file that only you can read, and pass its path as a
parameter.

## Trying it with containers

[examples/container](../examples/container/compose.yaml) runs an instance and a
service in two containers:

```sh
podman-compose -f examples/container/compose.yaml up --build
```

`U` then multiplies by 3, the answer of the service, instead of 2. Data is kept
in a volume, so the numbers continue at the next start.
