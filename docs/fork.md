<!-- This file is written on two branches. The fork overview and the other
sections come from fc/ci-deps; this branch (fc/lifecycle) adds only the
section below. When the branches merge, keep both sides. -->

## Lifecycle

These patches change how a request behaves while its cell changes state: a
deployment, a shutdown, a restart, a lost node. Each one removes a wait or a
failure that safety did not need. None takes a lease over before it ended,
and none changes a bucket format or the peer protocol version, so a fleet can
roll from v0.6.3.

The scenario scripts that produced the numbers are not part of the
repository. Each scenario runs two nodes on one machine against one local
S3-compatible store, with HTTP loops and WebSocket clients as load; `lb`
means a client that sends a request to the other node when a node refuses
it. The numbers compare v0.6.3 with this branch on the same machine. They
show the size of each effect, not what a production fleet measures.

### Requests that waited without end after a deployment

**What happened.** When a node adopts a deployment, each resident Durable
Object stops taking new requests until the work that already runs in it
ends, then restarts on the new code. New requests wait. But a message on a
WebSocket that the object already held did not wait. It ran on the old code,
and it kept the object busy: each message holds the object until its write is
durable. With steady WebSocket traffic and a durability proof that takes
longer than the gap between two messages, the object never became idle. The
forced move after `CELLD_DEPLOY_MAX_AGE_S` did not help, because it cancels
the running work once and the next message arrives immediately. Every HTTP
request for that object waited until its client stopped.

**The patch.**

- A message on a hibernatable WebSocket waits for the restarted object, as a
  request does. The socket stays open across the move, so nothing is lost.
  A regular WebSocket still runs on the old code, because it cannot outlive
  the object.
- A move that waits for running work stops after `CELLD_DEPLOY_QUIESCE_MS`
  (default 2000). The waiting requests run on the old code. The object moves
  when it is next idle, or at `CELLD_DEPLOY_MAX_AGE_S` by force. Before, one
  long request or one regular WebSocket kept every new request waiting until
  the forced move, 60 seconds by default.
- A request that waits for an object in transition fails after
  `CELLD_OPERATION_DEADLINE_MS` (default 15000) with a routing error, unless
  the object is in a cold activation. Each step of a transition already had
  this deadline; the sum of the steps had none.

**Verify.** Run two nodes with `CELLD_DURABILITY=bucket` against a store
with 150 ms latency. Open three hibernatable WebSockets to one object and
send a message that writes every 100 ms on each. Send HTTP requests to the
same object, then deploy.

| | v0.6.3 | this branch |
| --- | --- | --- |
| object on the new deployment after | 88 s (the load ended) | 0.4 s |
| HTTP requests with no answer in 60 s | 8 | 0 |
| slowest HTTP request | more than 60 s | 1.4 s |

For the quiesce window, use the default durability and no added latency.
Open one request that runs in the object for 30 s, send HTTP requests to the
same object, then deploy.

| | v0.6.3 | this branch |
| --- | --- | --- |
| slowest HTTP request to the object | 26.2 s | 2.1 s |

`crates/logic/tests/lifecycle.rs` covers the three rules.

### One open request stopped the handoff of every cell

**What happened.** On SIGTERM or `POST /shutdown`, a node first waited until
no public request was open, and only then started to hand its cells off. If
one request was still open after the no-progress interval (25 s), the node
logged `shutdown_pre_drain_forced` and `shutdown_handoff_not_started` and
exited with every cell still in its name. The cells then waited for a
restart of the same node or for the lease to expire.

**The patch.** The handoff starts immediately and works for each cell
separately. A cell with no running work is handed off at once. A cell with
running work takes no new work, closes its WebSockets with code 1012, and is
handed off when the work ends. After `CELLD_SHUTDOWN_REQUEST_GRACE_MS`
(default 3000) celld cancels the work that remains. A public request that
still runs gets 503 with `Connection: close` and `x-celld-drain: cut`; a
request that arrives during the shutdown gets `x-celld-drain: refused`. The
node closes its listeners when the handoff is complete. Before, a peer that
used the stopping node as its log follower waited more than a second for
each write until the process was gone.

A WebSocket that the stopping node only relays to a cell on another node
also closes with code 1012 when the handoff starts. Before, it ended with
the process: the client saw code 1006, and the process waited 2 s for it
before it exited.

A forwarded request that ran on the stopping node was cancelled at the start
of the handoff and reached the application as a 500. It now has the same
grace.

**Verify.** Open one request that runs for 60 s, then call `POST /shutdown`
on its node while the load runs.

| | v0.6.3 | this branch |
| --- | --- | --- |
| cells handed off | none | all; the idle ones in 0.1 s |
| node exits after | 27.6 s | 3.1 s |
| failed `lb` requests | 277 | 0 |
| the slow request | connection reset after 28 s | 503 after 3 s |

A rolling restart of both nodes, no slow request:

| | v0.6.3 | this branch |
| --- | --- | --- |
| failed `lb` requests | 4 | 0 |
| slowest `lb` request | 2.5 s | 0.5 to 0.9 s |
| each node exits after | 2.6 s and 0.6 s | 0.25 to 0.7 s |
| WebSocket close codes | 1012 | 1012 |

### Calls failed while the owner restarted or stopped

**What happened.** A call that one node forwards to the owner of a cell
failed after one retry when the owner did not answer. Two errors reached the
application: `error sending request ... (Connect)`, when the listener of the
owner was gone, and `peer response has no protocol version`, when the
process of the owner was starting or stopping and answered the tunnel
handshake without the peer protocol header. The second was treated as
ambiguous, although no application request had left the calling node.

**The patch.** Both prove that the call did not start. celld now waits, with
a backoff from 10 ms to 250 ms, resolves the owner again, and sends the call
again until `CELLD_OPERATION_DEADLINE_MS`. The call succeeds when the owner
is back or when another node has the cell. One case keeps the old result: a
handshake that fails directly after a pooled connection failed, because the
pooled connection possibly sent the call.

A node that cannot route a forwarded call (it holds no lease, or the call
waited out a transition there) now marks its 503 with
`x-cells-route-error: unrouted`, and the calling node resolves the owner and
sends the call again. Before, the application received that 503 as the
response of the cell. A v0.6.3 node does not know the marker and passes the
503 on as before.

**Verify.** `kill -9` one node while the load runs and start it again after
1 s.

| | v0.6.3 | this branch |
| --- | --- | --- |
| failed `lb` requests | 11,349 | 0 to 5 |

The remaining failures are calls that were in flight when the process died.
Those are ambiguous, and celld does not send them again.

### A crashed node came back slowly

**Where the time went (v0.6.3, kill -9, restart after 1 s, lease 10 s).**

| phase | time |
| --- | --- |
| the process starts, loads the deployment, starts the first isolate | 0.8 s |
| the first attempt to recover the predecessor log is refused: its lease has 5.8 s left | - |
| sleep one full lease lifetime before the second attempt | 10 s |
| recover the log, take the lease, listen | 0.1 s |
| first readiness check fails (own lease not visible yet), next check 1 s later | 1 s |

For all of that time each call to a cell of the node failed (see above),
and the other node took nothing over before the lease expired.

When the node does not come back, a cell waits for the lease of its owner to
expire, 6.7 to 10 s at the default, and then another node recovers the log of
the lost node and takes the cell. The route cache is not part of the delay:
a refused connection already invalidates the cached route.

**The patches.**

- The second recovery attempt runs when the lease of the predecessor
  expires, not one lease lifetime later.
- `CELLD_RECOVER_OWN_LEASE=1`: a restarted process does not wait for that
  lease when the lock on its data directory proves that the predecessor
  exited. `crates/celld/session_lock.rs` describes the proof. It needs the
  same file (device and inode), the same boot of the same machine, and a
  free lock. Everything else is "unknown" and waits as before. Only the
  session of the node's own predecessor qualifies. The record is fenced with
  the same compare-and-swap as an expired one, and its expiry is not
  changed.
- The readiness check runs every 100 ms for the first 3 s.
- `CELLD_TTL_MS` is documented with its bucket requirement, and a value
  below 3000 logs `lease_ttl_below_tested_floor`. The default stays 10000.

**Not changed.** No node takes a cell of another node before the lease of
that node expired, also when its connections are refused. A refused
connection does not prove that a process stopped serving.

**Verify.**

| kill -9, restart after 1 s | v0.6.3 | this branch | with `CELLD_RECOVER_OWN_LEASE=1` |
| --- | --- | --- | --- |
| node healthy again after | 12.1 s | 7.8 s | 0.9 to 1.1 s |
| slowest `lb` request | failed | 8.6 s | 2.2 to 2.4 s |

| node lost for 20 s | v0.6.3 | this branch | with `CELLD_TTL_MS=3000` |
| --- | --- | --- | --- |
| failed `lb` requests | 9,868 | 1 to 3 | 3 |
| slowest `lb` request | failed | 8.5 to 9.3 s | 2.3 s |
| WebSocket reconnect gap | 8.5 s | 8.4 to 9.2 s | 2.3 s |

### New settings

| variable | default | effect |
| --- | --- | --- |
| `CELLD_DEPLOY_QUIESCE_MS` | 2000 | How long a deployment move keeps new requests waiting behind running work. `0`: until the forced move |
| `CELLD_SHUTDOWN_REQUEST_GRACE_MS` | 3000 | How long running work has to finish after a shutdown handoff starts. `0`: cancel at once |
| `CELLD_RECOVER_OWN_LEASE` | 0 | `1`: recover an exited predecessor without waiting for its lease |

`/state` has two new counters, `swap_stand_downs` and `parked_expired`. The
events `shutdown_pre_drain_forced` no longer occurs;
`shutdown_handoff_started` and `shutdown_request_grace_expired` are new.
