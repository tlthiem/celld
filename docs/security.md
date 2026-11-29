# Security

celld v0.6.3 is a beta release. It is not safe for hostile multi-tenant use.
Only the latest release receives security fixes.

## Security boundary

One fleet runs one application. celld trusts the application code, the fleet
nodes, and the operators. Application code can use its configured bindings and
can consume shared node resources. Do not run code from mutually distrusting
tenants in one fleet.

Application code cannot reach the engine's host functions. An internal script
receives them as function parameters, and `globalThis` carries no
`__`-prefixed property. A Worker Loader worker with `globalOutbound: null`
therefore reaches the host only through the capabilities in its `env`.

celld depends on two external boundaries: a trusted private network protects
the internal listener, and object storage credentials control the fleet. The
optional [peer listener](#the-peer-listener) needs no private network.

## Separate the listeners

celld opens two HTTP listeners and terminates TLS on neither. A third
listener, for peers only, is optional and speaks TLS.

| Listener | Serves | Required protection |
| --- | --- | --- |
| `--listen` (public) | The deployed Worker | Terminate TLS and authenticate users in a proxy or the application. |
| `--internal-listen` (default `127.0.0.1:0`, a free loopback port) | The peer protocol and the operator API | Restrict access to trusted operators and fleet nodes. Never expose it to the public internet. Use an encrypted overlay such as WireGuard or Tailscale when the network does not provide confidentiality. |
| `--peer-listen` (off by default) | The peer protocol only, over TLS 1.3 | None beyond the fleet secret. It can face the internet. See [the peer listener](#the-peer-listener). |

`--advertise` gives peers the internal address. celld rejects an explicit
`--advertise` or a non-loopback `--listen` without an explicit
`--internal-listen`. celld cannot verify a hostname or a translated port, so
you must route the advertised address to the internal listener.

The public listener reserves only `/.well-known/celld/health`: 200 with
`{"ok":true}` when healthy, 503 otherwise. The Worker owns every other public
path, including `/health`. The internal listener returns 404 for an unknown
path, so an operator request cannot become an application request.

The internal listener has three request groups, and all three require the
trusted private network:

- Most operator routes have no request authentication.
- `/peer/tunnel` opens a tunnel for cell fetch, RPC, and WebSocket calls. The
  establishment request carries the fleet HMAC, a clock limit, and replay
  protection. The calls inside the tunnel are plain, unsigned HTTP.
- The peer-control and reserved-cell routes sign each request with the fleet
  HMAC, a clock limit, and replay protection.

Every path to a runtime class therefore demands the fleet secret. On the
internal listener, the HMAC does not authenticate tunnel bytes after
establishment and does not encrypt traffic, so it does not replace the
private network. The peer listener serves the second and third group over
TLS and does not serve the first.

## The peer listener

`--peer-listen` opens a listener for fleet nodes in other networks. It
serves `/peer/tunnel`, the peer-control routes (`/peer/probe`,
`/peer/handoff`, `/peer/log/...`, `/peer/abort/...`), and the reserved-cell
route `/runtime/<SCOPE>`. Each of them demands the fleet HMAC. No operator
route exists on this listener: `/state`, `/shutdown`, `/do/`, `/cell/`,
`/evict/`, `/reload`, and `/rebalance/` answer 404, with or without the
fleet secret.

### Where the trust comes from

The bucket is the only root. It holds the fleet secret
(`fleet/peer-auth.json`) and the node leases, and celld uses no certificate
authority, no system roots, and no host name.

- Each process creates an ECDSA P-256 key and a self-signed certificate
  when it starts. The key stays in memory and is never written. A restart
  creates a new key.
- The certificate carries a fleet proof: an HMAC-SHA-256 under the fleet
  secret over the node ID and the SHA-256 of the key (the
  SubjectPublicKeyInfo of the certificate). Only a process that read the
  fleet secret can create it.
- The node writes that SHA-256, `peer_spki_sha256`, and its peer address,
  `peer_addr`, into its lease, `nodes/<node>.json`. The fingerprint is of
  the public key, not of the whole certificate.
- A dialer looks up the lease of the node that it means to reach. It
  accepts the server only if the certificate carries the fleet proof for
  that node ID and, while the lease is live, only if the key is the one in
  the lease. The TLS handshake proves that the server holds the key.
- The server authenticates the client with the fleet HMAC, as on the
  internal listener: on each peer-control and reserved-cell request, and on
  the establishment of each tunnel. The calls inside a tunnel are not
  signed one by one; TLS protects them.

The HMAC does not include a value of the TLS session. It does not need one:
a party between two nodes cannot complete the handshake as the target
without the fleet secret, and a party with the fleet secret can sign its own
requests. Each signature names its target node, so a node cannot pass a
request that it received on to another node.

### A restart changes the key

A dialer that meets a key that the live lease does not publish refuses the
connection and reads that lease again. The caller repeats the attempt, as it
does after any failed connection, and finds the new fingerprint.

One case has no current lease. A restarting node answers seal and tail
requests for the writes that it holds as a follower before it installs its
own lease, so that a fleet that restarts as a whole can recover (see
[the takeover recovery gate](guarantees.md#the-takeover-recovery-gate)). Its
lease in the bucket is then the expired lease of its previous process. A
dialer accepts a node whose lease has expired on the fleet proof alone. The
proof still binds the key to the node ID under the fleet secret.

### What a client without the fleet secret can do

It can open a TCP connection, complete a TLS handshake, and receive a
refusal.

- **No route runs.** celld checks the HMAC on the request head before it
  reads a body byte or selects a route. A request without a valid signature
  gets `401` (or `404` for a path that is not a peer route) and the
  connection closes.
- **Bounded input.** A request head is at most 64 KiB. The body of a
  refused request is not read.
- **Bounded time.** A connection has 10 seconds from accept to its first
  authenticated request. That covers the handshake, a slow request head, and
  a client that sends nothing.
- **Bounded count.** At most 256 connections can be in that unauthenticated
  state, and at most 64 from one address. celld closes a connection above
  either limit at once. A connection leaves the count with its first
  authenticated request.
- **No amplification.** The largest answer to a stranger is the TLS server
  flight, about 1 KiB, and it follows a completed TCP handshake.
- **No log line.** A refused client changes counters in `/state`
  (`mesh.peer_tls`), not the node log.

A flood of connections from many addresses can fill the unauthenticated pool
and delay new connections between nodes for as long as it lasts. The
established connections continue. The fleet stays correct: a node that
cannot reach its follower acknowledges on the bucket. Restrict the peer port
to the addresses of your sites at the firewall when you can.

### Replay

A signature is valid for 30 seconds before and after its timestamp, for one
target node, once: each node remembers the nonces of the last 60 seconds.
So a recorded request cannot run again on the same node, on another node, or
later. On the peer listener nobody outside the two nodes sees a request to
record. Keep the clocks of the nodes within a few seconds.

### A leaked fleet secret or bucket credential

The fleet secret is an object in the bucket. A credential that can read the
bucket can read it, and with it can call every peer route of every node that
it can reach: with a public peer listener, from anywhere. Such a caller can
read and write application data through the reserved-cell route and can
disturb replication. A credential that can write the bucket controls the
fleet, as before. Treat a read-only credential as a secret of the same
weight, and give no credential access to more than one fleet bucket.

celld has no command that replaces the fleet secret, and the nodes read it
only when they start. After a leak, close the peer ports to everything but
your sites until the secret is replaced.

### What the peer listener does not change

The internal listener still serves the operator API without authentication
and the peer protocol without TLS, to whoever reaches it. Keep it on
loopback or a private network. Nodes that both have a peer listener do not
use each other's internal address, with one exception:
`CELLD_PEER_TLS=cross-region` keeps the traffic between the nodes of one
region on the internal addresses. That traffic has the protection of the
private network and nothing more, as in a fleet without peer listeners.

## Use the internal operator API

The operator API is an alpha interface. A release can change its paths or
response formats. These routes do not authenticate the caller:

- `/state` reports node state.
- `/cell/<SCOPE>` resolves or activates a cell.
- `/evict/<SCOPE>` tries to evict a resident cell and reports the result.
- `/do/<ID>` sends a direct request to an ordinary Durable Object.
- `POST /shutdown` starts a graceful ownership handoff. `handoff=preserve`
  prepares a same-node reload.
- `GET /introspect/...` reports cron triggers, queues, workflows and
  Durable Objects, and `GET /deployment` the split of a gradual deployment:
  names, counts, times and error messages, never a message body or a
  workflow value. A `POST` under either path changes application data or
  what the fleet runs, so it carries the fleet HMAC like `/runtime/` and
  needs `write=1`.
- `GET /log-level` reports the log filter and the console level, and
  `POST /log-level` replaces them. A filter at `debug` or `trace` writes
  more of the node's activity to its log, so the route belongs on the
  private network with the others.

`/do/<ID>` refuses every reserved runtime class, such as D1, Workflows, KV,
and Queues, because their protocols can access application data. Use the
HMAC-authenticated `/runtime/<SCOPE>` route for these classes. It also
refuses the cron schedule of a script, which can run the `scheduled`
handler; use `/introspect/cron`.

A request to the public listener can name the version of a gradual
deployment that serves it (`x-celld-version`) and the key that keeps it on
one version (`x-celld-version-key`). Remove both headers in the proxy when
a client must not choose.

`/peer/probe` returns a signed diagnostic response. Do not call the other
reserved peer paths directly.

### Read an eviction result

An accepted eviction waits for the operation to finish, and a refused one
returns at once. Concurrent callers can join one eviction, so the success
count does not equal the stop count.

The Rust method `AppHandle::evict` returns `Result<EvictSuccess, EvictError>`.
`Evicted` confirms a completed runtime stop, and `AlreadyAbsent` confirms
settled local absence. A caller that needs a completed eviction must check for
`Evicted`. Over HTTP, both return 200 with `{"ok":true}`. `kind()` and
`reason()` on the error match the HTTP error body. A later request can
reactivate the cell before the response arrives.

A missing cell or a settled `Inactive`, `Dormant`, or `Remote` cell is locally
absent. A pending activation, stop, or ownership transfer prevents that
result. The request does not evict a remote runtime. A dormant cell keeps its
ownership and its hibernated host sockets. The node refuses during
preservation, reload, or local inventory confirmation, or when it lacks
authority.

An error body has this form:

```json
{"ok":false,"error":{"kind":"refused","reason":"cell_active"}}
```

| Status | Kind | Reason | Cause |
| --- | --- | --- | --- |
| 409 | `refused` | `cell_active` | The cell has active work or a socket that requires a runtime. |
| 409 | `refused` | `cell_transitioning` | The cell has another lifecycle transition. |
| 409 | `refused` | `alarm_imminent` | The alarm residency policy retains the cell. |
| 409 | `refused` | `alarm_uncovered` | The alarm coverage is unconfirmed, or a firing alarm blocks eviction during pressure shedding. |
| 503 | `refused` | `node_unavailable` | The node cannot accept the eviction. |
| 503 | `refused` | `eviction_limit` | The node has reached its eviction concurrency limit. |
| 409 | `cancelled` | `new_activity` | A new request cancels an accepted eviction. |
| 409 | `cancelled` | `alarm_activity` | An alarm observation or firing cancels an accepted eviction. |
| 409 | `cancelled` | `node_fenced` | The node loses its authority during the eviction. |
| 503 | `failed` | `actor_unavailable` | The request cannot reach the Actor. |
| 500 | `failed` | `reply_lost` | A delivered request loses its reply, so its outcome is unknown. |
| 500 | `failed` | `durability_failed` | The durability verification fails. |
| 500 | `failed` | `durability_timeout` | The durability verification exceeds its operation deadline. |
| 500 | `failed` | `runtime_stop_failed` | The runtime stop reports a failure. |

A malformed scope returns 400. An error does not prove that the runtime is
still resident. The runtime stop has no overall timeout, so a stop that never
returns keeps the request pending.

## Set the forwarded-header policy

celld ignores `X-Forwarded-Host` and `X-Forwarded-Proto` by default. Set
`--trust-forwarded-headers` or `CELLD_TRUST_FORWARDED_HEADERS=1` only when a
trusted proxy replaces both headers. celld uses the last value in each header,
so an earlier client value cannot override the proxy value.

celld takes the path and query from the request target and ignores the scheme
and authority of an absolute-form target. Without a trusted proxy, the `Host`
header sets the hostname in `request.url`. celld accepts a hostname, an IPv4
address, or a bracketed IPv6 address, with an optional port. It rejects
malformed and noncanonical values and falls back to `celld.local`.

The hostname is still client-controlled. Do not use an unchecked hostname for
an authorization decision. Use a trusted proxy, or check the hostname against a
list in the Worker.

## Limit request bodies

The public listener and `/do/<ID>` limit a request body to 1 GiB by default.
Set `CELLD_MAX_REQUEST_BODY_BYTES` to a smaller positive value to lower it.
celld returns 413 for a declared oversized body and when a Worker reads past
the limit.

For a method other than `GET` or `HEAD`, `/do/<ID>` streams a body of unknown
length or of at least 1 MiB. It collects a smaller body before dispatch.

## Protect the fleet bucket

The fleet bucket is the root of authority. It stores the deployments, the cell
state, the ownership and node leases, and the shared peer-authentication
secret. A holder of the bucket credentials controls the fleet. Give each
credential access to one fleet bucket only, and rotate it after a suspected
disclosure.

## Cell ownership

Each cell is a SQLite database with one writer. An ownership epoch fences each
cell, so a node that loses its lease cannot modify the current state. This
fencing protects storage consistency. It does not isolate hostile
applications. See [what celld guarantees](guarantees.md) and
[limitations](limitations.md).
