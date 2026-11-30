# celld

celld is a stateful distributed system. It runs server-side JavaScript on
your machines, and it stores the long-term state in a bucket that you own:
S3-compatible, Google Cloud Storage, or Azure Blob Storage. The JavaScript
API and the configuration follow Cloudflare Workers: Workers, Durable
Objects, KV, Queues, D1, R2, Workflows, Cron Triggers, and static assets.

## Cells and nodes

In Cloudflare terms, a cell is a Durable Object: a small server with a
name and a private SQLite database. You make one cell for each user,
document, chat room, or AI agent. A cell serves HTTP, holds WebSocket
connections, sets alarms, and makes outbound connections. Cells share no
database. Each cell runs on one thread: a second request interleaves only
while the first awaits, and storage operations are synchronous.

You run celld as one process on each machine. That process is a **node**,
and the nodes that share one bucket are a **fleet**. Any node can serve
any cell, so you add capacity by starting another node against the same
bucket.

## Cell lifecycle

A cell has the same states as a Durable Object. A **resident** cell is in
memory: it is **active** while it does work, and **idle** when it waits.
celld removes an idle cell from memory after `CELLD_IDLE_EVICT_S` seconds
without work, and earlier under memory pressure or at the residency cap.
Without `CELLD_IDLE_EVICT_S`, only pressure or the cap removes an idle
cell. A cell that keeps its hibernatable WebSocket clients on its node is
**hibernated**. A cell that no node holds is **inactive**: it is only an
object in the bucket and costs almost zero. Every cell starts inactive.

The constructor runs again on each activation, because a cell keeps no
memory across these transitions. A hibernated cell wakes like a cold start,
but its WebSocket clients stay connected and it stays on its node.

Each activation can add a new epoch prefix to the bucket. celld deletes
the older prefixes only when `CELLD_LTX_RETENTION_SECS` enables epoch GC,
so without it the bytes of a cell increase with each activation. See
[epoch GC](guarantees.md#epoch-gc).

One 8 GB node holds 1,000 resident cells, so one resident cell costs
approximately $0.05 each month.

## Ownership and durability

Exactly one node serves a cell at a time. A node claims a cell with a
conditional write of a small record to the bucket, so the bucket decides
who wins. There is no leader election and no membership list. The claim
expires unless the node renews it, so a failed machine releases its cells.

celld does not answer a write until the data survives a failure (RPO=0).
`CELLD_DURABILITY` selects how celld proves that a write is durable:

- `bucket`: the node answers after the write reaches the bucket. Each write
  costs one object store round trip.
- `fleet` (the default): the node sends each write to one or two other
  nodes, and it answers when they hold it on disk or when the bucket upload
  finishes, whichever comes first.

A single node has no peer, so a one-node fleet in `fleet` mode waits for the
bucket on every write, as `bucket` mode does. Two or more
nodes are faster, because a follower fsync is much faster than an object
store write. Run two or more nodes if write latency
matters. A fleet that loses all but one node falls back to the bucket in the
same way, and it stays correct. Set `bucket` to wait for the bucket on every
write, even when peers are available.

When a node stops, another node takes its cells over, and first collects
the data that the stopped node had not uploaded. See
[what celld guarantees](guarantees.md) for the mechanism and the bucket
requirements.

## Alarms

When an event sets an alarm before its response boundary, celld does not
send a successful response until a durable wake entry covers the alarm. A
later `waitUntil` alarm does not delay the response of another event.

A hibernated cell fires its alarm on the node that owns it. One node holds
the waker role, and it wakes only the cells whose owner node has stopped.

## What do you build with cells

- **Real-time applications.** A multiplayer game, a chat room, or a
  collaborative document is one cell. The room needs no lock and no
  external message bus.
- **Agents.** Each AI agent is one cell with its memory, schedule, and
  inbox in its own SQLite database. An inactive agent costs almost nothing.
- **Sharded web applications.** One cell for each user, tenant, or device
  shards the application from the start, so no shared database exists.

## Contents

- [Cells and nodes](#cells-and-nodes)
- [Cell lifecycle](#cell-lifecycle)
- [Ownership and durability](#ownership-and-durability)
- [Alarms](#alarms)
- [What do you build with cells](#what-do-you-build-with-cells)
- [Install](#install)
- [Configure object storage](#configure-object-storage)
- [Deploy an application](#deploy-an-application)
- [Deploy to a share of the traffic](#deploy-to-a-share-of-the-traffic)
- [Develop an application locally](#develop-an-application-locally)
- [Operate D1, KV, and R2](#operate-d1-kv-and-r2)
- [Start a node](#start-a-node)
- [Add nodes](#add-nodes)
- [Run a fleet across datacenters](#run-a-fleet-across-datacenters)
- [Feed an autoscaler](#feed-an-autoscaler)
- [Shut down and roll out a node](#shut-down-and-roll-out-a-node)
- [Upgrade notes](#upgrade-notes)
- [Diagnose a fleet](#diagnose-a-fleet)
- [Change log levels on a running node](#change-log-levels-on-a-running-node)
- [List Durable Objects](#list-durable-objects)
- [See what the fleet runs besides HTTP](#see-what-the-fleet-runs-besides-http)
- [Hot-cell overload](#hot-cell-overload)
- [Environment variables](#environment-variables)
- [Services](#services)
- [Cloudflare compatibility](cloudflare-compat.md)
- [What celld guarantees](guarantees.md)
- [Limitations](limitations.md)
- [Security](security.md)
- [Telemetry](telemetry.md)
- [Testing](testing.md)
- [Fork notes and changelog](fork.md)
- [WebAssembly](wasm.md)
- [Python Workers](services/workers.md#python-workers)

## Services

Each service page contains a runnable example and the known differences from
the Cloudflare service.

- [Workers](services/workers.md)
- [Durable Objects / Cells](services/durable-objects.md)
- [Durable Object Facets](services/durable-object-facets.md)
- [KV](services/kv.md)
- [Queues](services/queues.md)
- [D1](services/d1.md)
- [R2](services/r2.md)
- [Workflows](services/workflows.md)
- [Cron Triggers](services/cron-triggers.md)
- [Static assets](services/static-assets.md)
- [Dynamic Workers](services/dynamic-workers.md)
- [Containers](services/containers.md)

## Install

This is the fork at [tlthiem/celld](https://github.com/tlthiem/celld); see
[the fork notes](fork.md). Each
[release](https://github.com/tlthiem/celld/releases) carries the `celld`
binary for Linux x86-64, Linux ARM64, and macOS ARM64:

```sh
target=x86_64-unknown-linux-gnu  # or aarch64-unknown-linux-gnu, aarch64-apple-darwin
curl -fsSL -o celld.gz \
  "https://github.com/tlthiem/celld/releases/latest/download/celld-$target.gz"
gunzip celld.gz
mkdir -p ~/.local/bin
install -m 755 celld ~/.local/bin/celld
```

Replication runs inside the process, so a node needs no external
replicator. To install one exact release, replace `latest/download` with
`download/TAG`, for example `download/v0.6.3-fc.1`; to go back, install the
previous tag the same way. Each release has a build attestation: verify a
file with `gh attestation verify <asset> --repo tlthiem/celld`. The
installer at `celld.dev/install.sh` installs the upstream binary, not this
fork.

The release image is `ghcr.io/tlthiem/celld`, for Linux x86-64 and ARM64.

## Configure object storage

The `s3://`, `gs://`, and `az://` scheme names are case-insensitive, and
celld ignores leading and trailing whitespace in `CELLD_BUCKET`.

For an S3-compatible bucket, celld uses the standard AWS credential chain,
including an EC2 instance role and Amazon EKS Pod Identity. For Cloudflare
R2, create a bucket and an S3 API token with access to it, and set:

```sh
export AWS_ACCESS_KEY_ID=...
export AWS_SECRET_ACCESS_KEY=...
export AWS_REGION=auto
export S3_ENDPOINT=https://ACCOUNT_ID.r2.cloudflarestorage.com
export CELLD_BUCKET=s3://YOUR-BUCKET
```

For Google Cloud Storage, celld uses Application Default Credentials. Run
`gcloud auth application-default login`, or point
`GOOGLE_APPLICATION_CREDENTIALS` at a service-account key. Then set
`CELLD_BUCKET=gs://YOUR-BUCKET`. On Compute Engine, the default instance
scope permits only storage reads, so create the instance with the
`cloud-platform` scope.

For Azure Blob Storage, the bucket name is the container:

```sh
export AZURE_STORAGE_ACCOUNT_NAME=YOUR-ACCOUNT
export AZURE_STORAGE_ACCOUNT_KEY=...
export CELLD_BUCKET=az://YOUR-CONTAINER
```

You must configure exactly one Azure credential family: an account key, a
managed identity, or a workload identity. A system-assigned managed
identity needs only the account name. A user-assigned managed identity
needs exactly one of `AZURE_CLIENT_ID`, `AZURE_OBJECT_ID`, and
`AZURE_MSI_RESOURCE_ID`. An identity needs the
[`Storage Blob Data Contributor`](https://learn.microsoft.com/azure/role-based-access-control/built-in-roles#storage-blob-data-contributor)
role or equal permissions. A managed identity works on an Azure VM and an
AKS node, but not on App Service or Container Apps; use a workload
identity or an account key there. The AKS workload identity environment
(`AZURE_AUTHORITY_HOST`, `AZURE_CLIENT_ID`, `AZURE_TENANT_ID`,
`AZURE_FEDERATED_TOKEN_FILE`) must use the public authority host,
`https://login.microsoftonline.com`. celld rejects every other recognized
Azure configuration variable, such as another credential source or an
endpoint override. For local development against Azurite, set
`AZURE_STORAGE_USE_EMULATOR=true`. celld does not qualify Azurite for a
fleet.

A `gs://` or `az://` bucket takes no `S3_ENDPOINT` and no `AWS_*`
credentials, and celld ignores the storage region.

The bucket credentials give full control of the fleet, so keep them safe.

A bucket value can add a key prefix, `s3://YOUR-BUCKET/PREFIX`, so two
fleets can share one bucket. Without a prefix, the objects stay at the
bucket root.

The store must provide conditional writes, exact ranged reads, and
read-after-write consistency. Amazon S3, Cloudflare R2, Google Cloud
Storage, Tigris, and Azure Blob Storage qualify; Backblaze B2, Hetzner,
and DigitalOcean Spaces do not. MinIO (community edition) passes the
storage test but is not qualified for production; do not use
RELEASE.2025-09-06T17-38-46Z, which rejects the first deploy
(denoland/celld#162). versitygw 1.8.0 (posix) answers a read that overlaps
a write with the new ETag and the old body; from 0.6.3-fc.7 celld detects
that and reads again. See [what celld guarantees](guarantees.md).

## Deploy an application

Install `esbuild` on `PATH` if the project contains Worker code. Then run
`celld deploy` in a Wrangler project:

```sh
git clone https://github.com/tlthiem/celld
cd celld/examples/counter
celld deploy . \
  --bucket "$CELLD_BUCKET" \
  --endpoint "$S3_ENDPOINT" \
  --region "$AWS_REGION"
```

`celld deploy` accepts module Workers, Durable Object bindings, service
bindings, variables, cron triggers, D1 databases, KV namespaces, Queues,
R2 buckets, Workflows, WebAssembly modules, and static assets. An unknown
Wrangler configuration key stops the deploy. See
[Cloudflare compatibility](cloudflare-compat.md) for the complete boundary.
A node verifies the SHA-256 digest of each module before it builds a
deployment.

A running node does not restart for a new deployment. Each node reads
`deploy/current.json` every `CELLD_DEPLOY_POLL_S` seconds (default 30) and
adopts a new deployment in place. `POST /reload` on the internal listener
adopts it now, and also rebuilds an unchanged deployment;
`POST /reload?soft=1` adopts it now and leaves an unchanged one alone. A request that
started on the previous deployment finishes on it. A deployment that does
not build leaves the current one serving, and the node reports the error
in its log and in the `/reload` response.

An inactive Durable Object runs the new deployment at its next activation.
A resident one moves when no request, alarm handler, or regular WebSocket
is active, and it keeps its storage and its hibernatable WebSockets. A
request that arrives during the move waits for the new code, and so does a
message on a hibernatable WebSocket. An outbound call from a request that
already runs in the object does not wait, so that request can finish on the
old code.

The wait has a bound. If running work still holds the object after
`CELLD_DEPLOY_QUIESCE_MS` (default 2000), celld stops the move: the waiting
requests run on the old code, and the object moves when it is next idle.
`/state` counts these in `swap_stand_downs`. Set `0` to keep every new
request waiting until the forced move. After
`CELLD_DEPLOY_MAX_AGE_S` seconds (default 60; 0 forces at once), celld
forces the move: it cancels the running work and closes regular WebSockets
with code 1012, as Cloudflare does. During the move, a request on one
deployment can call a Durable Object on the other, so two adjacent
versions must accept each other's calls. `/state` reports the deployment
of each resident object.

## Deploy to a share of the traffic

A gradual deployment serves two versions at once: the stable one, and a
canary that gets a share of the requests and of the Durable Object
instances. You watch the canary, then raise its share, promote it, or
abort it.

```sh
celld deploy . --canary 10 --bucket "$CELLD_BUCKET"   # upload, 10% canary
celld deployment status --bucket "$CELLD_BUCKET"
celld deployment canary 50 --bucket "$CELLD_BUCKET"   # move the share
celld deployment promote --bucket "$CELLD_BUCKET"     # the canary serves 100%
celld deployment abort --bucket "$CELLD_BUCKET"       # or: back to the stable version
```

`deploy/current.json` then names both versions and the share. Every node
builds both and derives the same split from the pointer, so the fleet
agrees without a message. A node follows the pointer at its next poll
(`CELLD_DEPLOY_POLL_S`), or at once at `POST /reload?soft=1` on its
internal listener, which builds only what changed. (`POST /reload` without
`soft=1` rebuilds both versions and restarts every resident object.) A plain `celld deploy` writes
a pointer without a canary: it ends a gradual deployment in favour of the
version it deploys. `--canary 0` uploads a version that serves only the
requests that name it.

### Which version serves a request

A request key is hashed to one of 10,000 buckets, and a bucket below the
share runs the canary. The key is the first of:

1. the request header `x-celld-version-key` (or Cloudflare's
   `Cloudflare-Workers-Version-Key`),
2. the header named with `--key-header`, then the cookie named with
   `--key-cookie`,
3. the first address in `X-Forwarded-For`,
4. the address of the connection, unless it is a loopback address.

One key stays on one version on every node, and it keeps the canary when
the share grows. A request with no key is split by a draw, so the share
holds but the client is not sticky: behind a proxy on the same host, send
a key header or `X-Forwarded-For`.

A request can name its version: `x-celld-version: canary`, `stable`, or a
version id (Cloudflare's `Cloudflare-Workers-Version-Overrides:
<script>="<id>"` works too). A version the node does not serve is ignored.
While two versions serve, each answer carries `x-celld-version` with the
version that produced it. Any client can send these headers; strip them
at your proxy if a client must not choose.

The static assets of a request come from the same version as its Worker.

### Which version runs a Durable Object

An instance runs one version at a time. Its scope is hashed like a request
key, so the share of instances on the canary matches the share of
requests, and every node makes the same choice for an instance whichever
node owns it. The Worker that calls an object can run the other version,
as during any deployment: two adjacent versions must accept each other's
calls.

When the share moves, or the canary is promoted or aborted, an instance
whose version changes restarts its runtime in place, exactly as a
deployment moves it: at a safe point, after `CELLD_DEPLOY_QUIESCE_MS` or
`CELLD_DEPLOY_MAX_AGE_S` by the same rules, with its storage and its
hibernatable WebSockets kept. Its ownership record and its epoch do not
change. An instance that stays on its version is not touched.

Workflow instances are split like Durable Objects. The cells that both
versions share run the stable version until the promotion: a D1 database,
a KV namespace, a queue (so `queue()` handlers run the stable version),
and the cron schedule (so `scheduled()` does). A class that only one
version has runs on that version.

### What a canary cannot protect

- **Storage is shared.** Both versions read and write the same D1
  databases, KV namespaces, R2 buckets and queues, and a Durable Object
  keeps its storage when it changes version. A D1 migration, or a schema
  change an object makes to its own storage, is applied once and seen by
  both versions, and an abort does not undo it. Make a schema change that
  both versions can run on, deploy it first, and remove the old shape
  after the promotion.
- A canary's `queue()` and `scheduled()` handlers do not run before the
  promotion, so they are not tested by it.
- A canary cannot change `containers`; celld refuses to build it.
- Every node must run 0.6.3-fc.6 or later. An older node ignores the
  canary and serves the stable version to every request and object it has.
- The counters below cover public requests. Calls to a Durable Object,
  alarms and Workflow steps are not counted by version.

### Watch it

`GET /deployment` on a node's internal listener reports the pointer, what
the node serves, whether it is in step (`inSync`), its Durable Objects in
memory by version, and for each version the public requests it answered
since it started: `requests`, `errors` (status 500 and above), `status`
by class, and `latencyMs`, a histogram of the time to the response head
(`bounds` in milliseconds, one more `counts` entry for the slower rest).
The counters are per node: add them up, bucket by bucket.

`POST /deployment/canary` with `{"percent": 25}` (and `"version"` to
start one, `"keyHeader"`, `"keyCookie"`), `POST /deployment/promote` and
`POST /deployment/abort` make the same moves as the CLI. They change what
the fleet runs, so they need the fleet signature of `/runtime/` and
`write=1` in the query. Each writes the pointer with one conditional
write, so two operators cannot both win, and answers when the node itself
has followed.

## Develop an application locally

```sh
celld dev [PROJECT_DIR_OR_CONFIG]
```

The command starts a local object store, deploys the application, and runs
one node. It does not need Docker or a cloud bucket. The Worker listener
is `http://127.0.0.1:9876` by default.

| flag | effect |
| --- | --- |
| `--port PORT` | The Worker listener port |
| `--host ADDR` | The Worker listener interface. The operator listener stays on loopback |
| `--logs` | Show the node warning and information logs |
| `--clean` | Delete `.celld/dev` before the start |
| `--watch-ignore GLOB` | Ignore one more project-relative glob. Repeatable. Not valid with `--no-watch` |
| `--no-watch` | Disable automatic builds and restarts |

Set `NO_COLOR` to disable color, or `FORCE_COLOR` to enable it when the
output is not a terminal. `NO_COLOR` takes priority.

The command reads `.dev.vars` beside the Wrangler configuration, as
`wrangler dev` does. Without `.dev.vars`, it reads `.env` and then
`.env.local`, which overrides `.env`. Each `NAME=value` entry becomes a
Worker variable and overrides `vars`. A line can start with `export`, and
a quoted value can span lines, for example a PEM key. Comments after a
value and variable references are not supported. In `.env` files, the
command skips, with a warning, an entry that is not a valid binding name
or that collides with another binding; in `.dev.vars` such an entry stops
the build. `celld deploy` does not read these files. Add `.dev.vars`,
`.env`, `.env.local`, and `.celld/` to `.gitignore`.

The command keeps the local state in `.celld/dev`, across restarts and
configuration changes. celld does not migrate stored state, so a stored
value from an earlier configuration can make the application fail with an
error that looks unrelated. Use `--clean` to start from an empty state.
`--clean` deletes nothing else under `.celld`.

The command watches the project directory and rebuilds on a source,
configuration, or dotenv change. The current application serves during the
build, and a failed build does not replace it. The watcher ignores
`.celld`, `.git`, `.wrangler`, `node_modules`, and `target` at each depth,
and it does not watch files outside the project.

The local object store is not available to a fleet node or an operator
subcommand; they need a supported cloud bucket.

## Operate D1, KV, and R2

These commands use the fleet bucket. `celld d1` and `celld kv` reach the
database cell through a node.

```sh
celld d1 migrations apply ledger --bucket "$CELLD_BUCKET"
celld kv bulk put sessions wrangler-export.json --bucket "$CELLD_BUCKET"
```

The `migrations_dir` value must be a relative path inside the project,
without a `..` component. The KV bulk commands use the Wrangler file
format. `celld kv bulk get` streams; a named output file changes only
after the export completes, and a failed stdout export leaves an
incomplete JSON array.

`celld r2` reads and writes the objects of an `r2_buckets` binding under
the reserved `r2/<bucket_name>/` prefix. It needs no running node, so a
release pipeline can publish an artifact before it deploys.

```sh
celld r2 put assets app.zip --path dist/app.zip \
  --content-type application/zip \
  --metadata '{"release":"1.2.3"}' \
  --bucket "$CELLD_BUCKET"
```

The first argument is the `bucket_name`, not the binding name. `--metadata`
becomes `customMetadata`, and the content flags become `httpMetadata`. An
object that another tool writes into the prefix is also readable, without
`cacheExpiry` or checksums. `celld r2 get` streams the body to stdout, and
`celld r2 head` prints the stored record; with `--json`, the
`http` and `custom` fields hold `httpMetadata` and `customMetadata`.

`celld kv list` and `celld r2 list` print at most 1000 keys and print the
`--after KEY` that continues the listing on stderr. Pass `--all` for every
key and `--json` for one JSON object per key.

Every celld command writes data to stdout and messages to stderr. A closed
stdout pipe is a successful stop.

## Start a node

For local development, the default listener is sufficient:

```sh
celld \
  --bucket "$CELLD_BUCKET" \
  --endpoint "$S3_ENDPOINT" \
  --region "$AWS_REGION"
```

For a fleet node, bind the public and internal listeners separately:

```sh
celld \
  --bucket "$CELLD_BUCKET" \
  --endpoint "$S3_ENDPOINT" \
  --region "$AWS_REGION" \
  --listen 0.0.0.0:8080 \
  --internal-listen 10.0.0.12:8081 \
  --advertise node-a.internal:8081
```

`--advertise` requires an explicit `--internal-listen`, and so does a
non-loopback `--listen`. You must route the advertised address to the
internal listener, not to the public listener; celld cannot verify this.

A node can start before the first `celld deploy`. It waits for the
deployment and serves it without a restart. While it waits it answers on
both listeners: `/.well-known/celld/health` with `503` and
`{"ok":false,"reason":"no_deployment"}`, every other public path with `503`,
`Retry-After: 2` and `{"error":"no_deployment",...}`, each with the header
`x-celld-state: no-deployment`. On the internal listener `POST /shutdown`
answers and stops the node, `/log-level` works, and `/state` answers `503`
with `"awaiting_deployment": true`. The node holds no lease and no cell in
that state.

## Add nodes

Start each node with the same bucket settings and its own reachable
`--advertise` address. The nodes find each other through leases in the
bucket; there is no join command.

The internal listener has an unauthenticated operator API, and peer
traffic on it has no TLS. Put the advertised addresses on a trusted private
network or an encrypted overlay such as WireGuard or Tailscale, and never
expose the internal listener to the internet. Nodes that cannot share such
a network use the TLS peer listener instead: see
[Run a fleet across datacenters](#run-a-fleet-across-datacenters) and
[security](security.md).

The node that receives a request activates a new cell, so a load balancer
must include a new node in its rotation. A node at its residency cap or
under memory pressure hands the activation to the least-loaded peer. A
pressure eviction releases the ownership record
(`CELLD_PRESSURE_OWNERSHIP=release`, the default), so the cell can move.
An idle eviction keeps the record, so the cell wakes on its own node. An
idle eviction must stop the runtime within `CELLD_OPERATION_DEADLINE_MS`,
or the cell stays resident until the next idle period.

A new node also receives idle cells. Every node reads a shared fleet
sample, `fleet/capacity-v1.json`, every `CELLD_REBALANCE_INTERVAL_MS`
(default 5000; `0` disables balancing). Each node gets a share of the
owned cells in proportion to `CELLD_PLACEMENT_WEIGHT` (default: the CPU
count). The most loaded node hands at most 32 idle cells at a time to the
node furthest below its target, and a receiver fills to 2% below its
target. Only a hibernated cell moves; its hibernatable WebSockets close
with code 1012 so that the clients reconnect. A fleet without
`CELLD_IDLE_EVICT_S` therefore balances only the cells that hibernate on
their own. A draining node and a node with a cold-activation backlog
(`restoring`) receive no cells. Nothing moves while a node reports a lease
without a weight, so a rolling upgrade to this version completes first.
`POST /rebalance/pause` on any node pauses balancing for the fleet, and
`POST /rebalance/resume` on the same node resumes it.

With [region labels](#regions), each node gets its share of the cells that
its own region owns, and balancing moves no cell to another region. A node
under memory pressure hands an activation to a peer in its own region, and
to another region only when no peer there has room.

## Run a fleet across datacenters

One fleet can run in several datacenters. Every node uses the same bucket.
The nodes talk to each other over the internet through the peer listener,
without a VPN, and a region label tells celld which nodes are lost together.

The requirements:

- One bucket that every site reaches. Each write to the bucket is a
  conditional write against one store, so a bucket that replicates between
  regions qualifies only if it keeps the
  [bucket contract](guarantees.md#what-the-bucket-must-provide) from every
  site.
- The peer port of each node open to every other node, in both directions.
- Clocks within a few seconds of each other (NTP). A peer request that is
  more than 30 seconds off is refused, and lease expiry is read against the
  local clock.
- Version 0.6.3-fc.2 or later on every node. See
  [the upgrade notes](#upgrade-notes).

### The peer listener

```sh
celld \
  --bucket "$CELLD_BUCKET" \
  --endpoint "$S3_ENDPOINT" \
  --region "$AWS_REGION" \
  --listen 0.0.0.0:8080 \
  --internal-listen 127.0.0.1:8081 \
  --peer-listen 0.0.0.0:8443 \
  --peer-advertise 203.0.113.10:8443 \
  --node-region lon
```

`--peer-listen` (`CELLD_PEER_LISTEN`) opens one more listener, for the peer
protocol only. It speaks TLS 1.3 and serves only the routes that demand the
fleet secret, so it is safe on a public address. The operator API is not on
it. `--peer-advertise` (`CELLD_PEER_ADVERTISE`) is the address that other
nodes dial: `IP:PORT` or `HOST:PORT`. It is required when the listener
binds `0.0.0.0` or `[::]`.

There is no certificate to manage. Each process creates a key at startup
and publishes its fingerprint in its lease, and a dialer accepts only the
node that its lease describes. See
[security](security.md#the-peer-listener) for the checks and for what a
stranger on the port can do.

Two nodes use TLS when both have a peer listener. Every other pair uses the
internal addresses, as before. So a fleet enables its listeners with a
rolling restart, one node at a time, and it keeps routing while some nodes
have a listener and some do not. A node logs `peer_transport_mixed` at
startup for each live peer that it reaches without TLS while one of the two
has a listener. Give every node a peer listener before you add a site: a
node in another datacenter cannot reach an internal address.

One advertised address serves every peer, so a node in the same site also
dials it. With containers, publish one host port for each node and advertise
the public address of the host with that port:

| | node 1 of the site | node 2 of the site |
| --- | --- | --- |
| `CELLD_PEER_LISTEN` | `0.0.0.0:8443` | `0.0.0.0:8443` |
| `CELLD_PEER_ADVERTISE` | `203.0.113.10:8443` | `203.0.113.10:8444` |
| published port (`docker -p`) | `8443:8443` | `8444:8443` |

A container then reaches its neighbor through the host. Docker forwards
such a connection by default. The host firewall must accept the peer ports
from the container network and from the other sites. If the public address
is not an address of the host itself (a cloud NAT), the provider must route
a connection from the host to its own public address; most do. Where that
is not possible, advertise a host name that resolves to the public address
outside the site and to the private address of the node inside it, and use
the same port number on both. The name carries no trust, so any name works.

If the nodes of a region share one private network, such as one container
network on one host, `CELLD_PEER_TLS=cross-region` avoids that path. A node
with this setting uses TLS only for the peers outside its region and
reaches the peers with its own label at their internal addresses, as a
fleet without peer listeners does. It needs a region label. Use it only
when every node with that label is on that network: traffic inside the
region is then not encrypted, and a node with the same label on another
network is unreachable.

A connection between two datacenters crosses devices that keep state: an
ingress, a NAT, a firewall. Such a device can forget an idle connection, or
lose it in a restart, without a reset in either direction. celld therefore
does not trust an idle peer tunnel. A tunnel that sat idle for 2 seconds is
asked a question before it carries a call, and a tunnel that does not
answer within 500 ms is replaced. The establishment of a tunnel is abandoned
after 4 seconds and tried again. Idle peer connections use TCP keepalive
after 15 seconds. [`/state`](#feed-an-autoscaler) counts each case
under `waits`, and the log names it (`peer_tunnel_dead`,
`peer_tunnel_slow`, `peer_answer_slow`, `route_wait_slow`).

Every wait that celld puts a request in logs one warning after a second,
while the request still waits: `route_wait_slow`, `peer_tunnel_slow`,
`peer_answer_slow`, `remote_owner_wait_slow`, `output_gate_slow`, and
`handler_wait_slow` for a Worker request that awaits a promise of another
request. A public request that has no response head after
`CELLD_OPERATION_DEADLINE_MS` logs `public_request_slow` with its method and
path, whatever holds it, the application's own code included.

Keep the internal listener private as before. In a container, do not
publish its port. `--advertise` stays the internal address: nodes without a
peer listener and the fleet members of an older version dial it.

### Regions

`--node-region` (`CELLD_REGION`) labels a node with the datacenter that it
runs in: 1 to 32 lowercase letters, digits, or hyphens. Label every node or
none. `--region` is a different option: it is the storage region of the
bucket.

The label changes three things:

- **Followers.** With `CELLD_DURABILITY=fleet`, a node acknowledges a write
  when its followers hold it on disk. If every follower is in the node's own
  datacenter, the loss of that datacenter loses the acknowledged writes
  that the bucket does not hold yet. `CELLD_DURABILITY_SPREAD=region`
  therefore requires one follower outside the node's region. The node takes
  one follower outside and one inside, and both must hold the write. When
  no node outside the region can follow, the node acknowledges each write
  on the bucket instead, which is correct and slower, as a single node
  does. The default, `auto`, applies `region` while the node has a label
  and a live node carries another label, and `any` otherwise. `any` accepts
  every follower and prefers the node's own region.
- **Balancing.** Idle cells move only between the nodes of one region.
- **Hand-off.** A node that shuts down gives its cells to the nodes of its
  own region. It uses another region only when its own has no node that can
  take a cell. A pressure hand-off follows the same order.

A request can enter at any site. The node that receives it forwards it to
the node that owns the cell, in whichever region that is, and a new cell
starts on the node that received its first request. So put a load balancer
or a DNS record in front of each site, and send each user to the nearest
one.

### Latency

- A request for a cell in the same site costs what it costs in a one-site
  fleet.
- A request that enters at one site for a cell in another adds one round
  trip between the sites.
- A write with the `region` spread waits for the follower in the other
  region: one round trip between the sites and one disk sync. The bucket
  upload still runs beside it, and the first of the two acknowledges the
  write. The follower outside the region may answer in up to
  `CELLD_LOG_EVICT_REMOTE_BUDGET_MS` (default 250) at the median before the
  node replaces it; a follower in the region has 25 ms.
- A read that changes nothing waits for nothing.

### When a site is lost

The nodes of the other sites keep serving their own cells. The leases of
the lost nodes expire after `CELLD_TTL_MS` (default 10000). After that, the
first request for a cell of the lost site makes the node that receives it
take the cell over. That node first collects the writes that the lost node
had acknowledged and not uploaded: it reads them from the follower outside
the lost region. With the `region` spread such a follower exists for every
acknowledged write, or the write is in the bucket. With `any` it can be
missing, and then recovery waits for the lost site or records a bounded
loss, as [the guarantees](guarantees.md#the-takeover-recovery-gate)
describe.

While the lost nodes still hold live leases, a surviving node that had a
follower there acknowledges on the bucket. After the leases expire, `auto`
falls back to `any` and the node uses the followers of its own region
again. An explicit `region` keeps waiting for the bucket until a node
outside the region returns.

A site that is cut off from the bucket fences itself: its nodes stop when
their leases expire, as any node does. A site that is cut off only from the
other sites keeps serving its own cells. Its writes ride the bucket for as
long as its followers in the other region do not answer, and a request for
a cell of the other site fails until the link returns.

### When the site returns

Its nodes start, recover what their previous processes left on disk, and
join. New cells start there again, and the nodes of the other regions
recruit followers there again. The cells that another region took over
stay where they are: celld does not move a cell back to the region that
first held it. Such a cell moves when its owner releases it, on a pressure
eviction or when the last node of its region shuts down. Until then a
request that enters at the returned site is forwarded.

### Share one public port

A dialer sends the TLS server name `n<hash>.i<node ID in hex>.dial.celld.invalid`
on a peer connection. A TLS-passthrough ingress can route on the
`i<node ID in hex>` label, so every node of a site can advertise the same
address, even the site's HTTPS port:

```sh
CELLD_PEER_LISTEN=0.0.0.0:8443
CELLD_PEER_ADVERTISE=203.0.113.7:443   # the ingress passes *.i6e6f64652d61.dial.celld.invalid to node-a:8443
```

The ingress must not end TLS: the dialer pins the node's own key. A node ID
longer than 31 bytes gets an `h<hash>` label instead and needs its own port.

## Feed an autoscaler

celld does not scale itself. An external system starts and stops the
nodes, and celld hands the cells off.

Each node writes its lease to `nodes/<node>.json` in the bucket. The lease
lives `CELLD_TTL_MS` (default 10000) and renews at one third of that. Its
load block, dated by `sampled_ms`, contains `owned_cells`,
`placement_weight`, `resident_cells`, `host_websockets`, `rss_bytes`,
`in_use_bytes`, `cpu_percent_x100`, `open_fds`, `pressured`,
`memory_headroom`, `shed_cells`, and `restoring`. `owned_cells` includes
dormant cells; a restarted node omits it until it has read its ownership
records. `resident_cells` counts only cells in memory. The memory and CPU
values are sampled every second.

A node with a region label or a peer listener also writes `region`,
`peer_addr`, and `peer_spki_sha256` at the top level of its lease.

`GET /state` on the internal listener reports the live counters. Its
`node_load` object is the lease load block.

| field | meaning |
| --- | --- |
| `capacity_waiting` | Activations queued behind the residency cap. Positive means add a node |
| `activation_waiting`, `restoring` | Cold activations that wait for or hold a permit |
| `owned_cells`, `occupied`, `shedding` | Ownership, residency, and pressure shedding |
| `handed_off`, `rebalanced`, `rebalance_failed` | Cells given to peers, the part balancing moved, and the balancing moves no peer took |
| `rebalance_stood_down` | Balancing moves that ended because a request arrived for the cell before a peer had it. The node served the request itself |
| `remote_route_refreshes` | Cached routes that expired and started a new lookup. Normal lease renewal increases it |
| `swap_stand_downs` | Deployment moves that stopped because running work held the object longer than `CELLD_DEPLOY_QUIESCE_MS` |
| `parked_expired` | Requests that waited `CELLD_OPERATION_DEADLINE_MS` for an object in transition and failed. A positive value means that a transition did not complete |
| `allocator` | Rust allocator bytes: `allocated_bytes`, `resident_bytes`, `mapped_bytes`, `retained_bytes`. V8 heaps are not included |
| `libc_malloc` | Linux only: `in_use_bytes` and `free_bytes` of the C allocator that SQLite and V8 use |
| `mesh` | `region`: the region label. `peer_listener`: the advertised address and the key fingerprint. `durability_spread`: `setting`, `effective` (`any` or `region`), the `ensemble` with the region of each follower, `waiting_for_outside_follower`, and `fleet_proofs`, the batches acknowledged on follower disks. `tls_peers`: the nodes that publish a peer listener. `peer_tls`: counters of refused clients and certificates |
| `waits` | Waits of calls that this node forwards to the owner of a cell. `route_over_1s`: requests that waited more than a second for a route, each with a `route_wait_slow` log line that names the transition of the cell. `tunnel_over_1s`, `tunnel_timed_out`: tunnel establishments that took more than a second, and the ones abandoned after 4 seconds and tried again. `owner_answer_over_1s`: calls whose owner took more than a second to answer (`peer_answer_slow`). `tunnel_probes`, `tunnel_probes_failed`: idle tunnels that were asked whether their path still works, and the ones that did not answer and were replaced (`peer_tunnel_dead`). `reads_resent`: read-only D1 and KV calls sent again after their owner was lost in flight. `tunnels_established`: tunnels opened. `handler_idle_over_1s`, `handler_idle_expired`: Worker requests that waited more than a second for a promise that only another request of their isolate can settle (`handler_wait_slow`), and the ones that failed at `CELLD_HANDLER_IDLE_MS` (`handler_wait_expired`). `gate_over_1s`: answers held more than a second for the durability proof of a write (`output_gate_slow`). `owner_wait_over_1s`: forwarded calls that spent more than a second between attempts, because the owner record named a peer that refused them (`remote_owner_wait_slow`). `public_over_deadline`: public requests without a response head after `CELLD_OPERATION_DEADLINE_MS`, whatever held them (`public_request_slow`) |
| `deployment.canary` | The canary of a gradual deployment that this node serves beside `deployment.version`: `version`, `generation`, `percent`, `isolates`. `null` without one |
| `deployment.isolates`, `deployment.draining` | Per Worker script (`cells`, `stateless`, `services`): `live`, `live_empty`, `retiring`, `freed`, `heap_bytes`, `external_bytes` |

A `live_empty` count that persists for more than 30 seconds means that
isolate maintenance does not run. A persistent `retiring` count means that
a turn or a request still holds the heap.

A positive `capacity_waiting` or a `pressured` lease is the signal to add
a node. Scale down only when every remaining node reports
`memory_headroom` and a small `restoring` backlog. A drain into a full
fleet leaves the cells dormant on the survivors, and each later activation
must shed a resident cell.

`/.well-known/celld/health` on the public listener is a boolean. It
reports 503 during a drain and before a joining node settles.

## Shut down and roll out a node

celld shuts down gracefully on SIGTERM or SIGINT. The health path reports
503, and new public requests receive 503 with the connection closed and
the header `x-celld-drain: refused`. The handoff does not wait for the
requests that already run:

- A cell with no running work is handed off immediately. The node proves
  the data durable, publishes a final snapshot, and releases the ownership
  record to a peer. The peer keeps the cell dormant until a request
  arrives.
- A cell with running work accepts no new work. Its WebSockets close with
  code 1012, so the clients reconnect to the successor. A WebSocket that
  the node only relays to a cell on another node closes with code 1012
  too. A new call to the cell waits for the successor. The running requests and alarm handlers
  have `CELLD_SHUTDOWN_REQUEST_GRACE_MS` (default 3000) to finish, and the
  cell is handed off when they do.
- The close of a WebSocket is the closing handshake, not a cut. celld
  sends the close frame and keeps reading until the client's close frame
  arrives, for `CELLD_SHUTDOWN_WS_LINGER_MS` (default 500) at most. A
  message that the client sent before it saw the close reaches the object,
  and the cell is handed off after the object has handled it and the write
  is durable. celld sends nothing after its close frame, so the client gets
  no answer to these messages: after it reconnects, it must read the state
  to learn which of its unanswered messages arrived. A cell that hibernates
  when the handoff starts, and a cell that the handoff reaches after the
  request grace, have their sockets cut: a message that crosses that close
  is not read.
- After the grace, celld cancels the work that still runs (the successor
  retries a cancelled alarm) and hands the cell off. A public request that
  still runs receives 503 with `Retry-After: 1`, `Connection: close`, and
  `x-celld-drain: cut`.

A load balancer can send a `refused` request to another node with any
method, because the request did not start. A `cut` request possibly ran in
part, so send it again only if it is idempotent. Set
`CELLD_SHUTDOWN_REQUEST_GRACE_MS=0` to cancel running work at the start of
the handoff.

A database larger than the durability deadline can upload (80 MiB at the
default 10 seconds) hands off without the snapshot. Busy cells move first.
`POST /shutdown` on the internal listener starts the same handoff. With
[region labels](#regions), the node gives its cells to the peers of its own
region first. When the
handoff is complete, the node closes its listeners, so a peer that connects
is refused immediately.

| variable | default | effect |
| --- | --- | --- |
| `CELLD_SHUTDOWN_TOTAL_MS` | 40000 | The complete stop bound. The drain-token wait is 3/4 of it (30000) and the handoff no-progress interval is 5/8 (25000) |
| `CELLD_SHUTDOWN_REQUEST_GRACE_MS` | 3000 | The time that running work has to finish after the handoff starts. Not more than the handoff no-progress interval |
| `CELLD_SHUTDOWN_WS_LINGER_MS` | 500 | The time that a WebSocket closed by the handoff keeps reading for the messages its client sent before it saw the close. Not more than the request grace. `0`: read nothing after the close frame |
| `CELLD_RELEASES` | 128 | Concurrent complete handoffs |
| `CELLD_ACTIVATIONS` | see [table](#environment-variables) | Demand-driven restores and startup work |
| `CELLD_READY_FLEET_GATE_MS` | 120000 | The first-readiness gate deadline; `0` disables the gate |

You must set the orchestrator stop grace (systemd `TimeoutStopSec`,
Kubernetes `terminationGracePeriodSeconds`) above
`CELLD_SHUTDOWN_TOTAL_MS`, or SIGKILL can interrupt the handoff. celld
rejects the removed `CELLD_SHUTDOWN_DRAIN_MS` and
`CELLD_DRAIN_TOKEN_WAIT_MS` at startup.

Concurrent stops do not flood the survivors: a draining node claims a
fleet drain token, so nodes hand off one at a time. A node that cannot
claim the token within its wait proceeds without it.

A new process does not report healthy until the fleet settles: no node
drains, every node is below its memory low watermark, the restore backlogs
are small, and ownership is balanced. At `CELLD_READY_FLEET_GATE_MS`,
celld logs `ready_gate_expired` once, but readiness stays closed, so set
an orchestrator rollout deadline. After the first healthy response, fleet
state does not remove readiness.

A cut handoff can leave the log of the stopped process for its
replacement to recover. Another process can replace a recovery that does
not respond for 30 seconds.

A process that restarts after a crash finds the lease of its predecessor
still live, and it must recover the log of the predecessor before it takes
its own lease. It waits until that lease expires, which is at most one
`CELLD_TTL_MS`. With `CELLD_RECOVER_OWN_LEASE=1` it does not wait when the
previous process on its data directory provably exited. Each process holds
an exclusive lock on `session.lock` in `CELLD_WATCH` for its lifetime, and
the kernel releases the lock when the process stops. A new process that
gets the lock, and finds the session of its predecessor recorded for the
same file and the same boot of the same machine, knows that the predecessor
is gone. A copied directory, a different machine, or a lock that another
process holds proves nothing, and the node waits as before. Set the
variable only when `CELLD_WATCH` is a local directory of the machine and
one supervisor starts the node. Do not set it when the directory is on a
network filesystem.

A remote call to a cell that is changing owner waits for the new owner,
for at most `CELLD_OPERATION_DEADLINE_MS` (default 15000). celld retries
only an attempt that provably did not start: the owner refused the
connection, the owner did not complete the peer handshake because it was
starting or stopping, or the owner answered that it does not own the cell.
celld retries these until the deadline, so a call succeeds when the owner
restarts or when another node takes the cell over. A request that waits
for a cell in transition also fails after the deadline, unless the cell is
in a cold activation (a restore, the recovery of a stopped owner's log, or
the activation queue), which takes as long as its data needs. An
application must keep one stable operation ID when it retries an ambiguous
fetch, RPC, D1, or service operation. A WebSocket client must reconnect.

To roll out a new version, use the rolling update of your orchestrator:
stop each node with SIGTERM, wait for its replacement to report healthy,
and then move to the next node. celld paces the handoffs and readiness
itself. Leave half a second between the healthy report and the next stop:
the first calls of the new process are then answered before their owner
stops. Without the pause, a write among them can fail (see the
[fork notes](fork.md), 0.6.3-fc.5).

`POST /shutdown?handoff=preserve` prepares a same-node restart that keeps
the ownership records. It cancels cold activations and uploads each
stopped database first. If an upload fails, the next process uses normal
recovery. The internal operator API is alpha and can change in any
release, so keep operator tooling and celld releases together.

### Lease lifetime

`CELLD_TTL_MS` bounds how long the cells of a lost machine stay
unavailable: no node takes a cell over before the lease of its owner
expires, and a request for such a cell waits for that moment. A node renews
its lease after one third of the lifetime. A renewal is one conditional
write to the bucket, and a node whose renewal does not complete before the
published expiry fences itself and exits.

A shorter lifetime therefore needs a faster bucket. The complete renewal,
with one retry, must fit in two thirds of the lifetime. As a rule, keep
the slowest conditional write that the bucket shows (not the median) below
one sixth of `CELLD_TTL_MS`: about 1600 ms at the default, and 500 ms at
3000. A bucket in the same region or on the same network as the nodes can
satisfy 3000. A bucket in another region, or one with multi-second tail
latency, cannot, and every slow write then stops a healthy node. celld
logs `lease_ttl_below_tested_floor` at startup for a value below 3000. Use
the same value on every node. `RUST_LOG=celld=info` logs the duration of
each renewal as `node_lease_attempt` with `elapsed_ms`.

## Upgrade notes

- **v0.1.0 to v0.2.0: stop all.** Stop every v0.1.0 node, then start
  v0.2.0. The two versions use different peer addresses and data formats,
  so a fleet must not mix them.
- **v0.2.1 to v0.3.0: rolling.** The default durability changes from
  `bucket` to `fleet`. Do not start a v0.2.x binary after a node runs
  v0.3.0 unless its shutdown log contains
  `node-log close: sealed epoch`. Otherwise, the downgrade can lose
  acknowledged writes.
- **v0.3.0 to v0.4.0: stop all.** The peer protocol changes, and a v0.3.0
  node cannot read new large KV values, so a mixed fleet can make
  committed KV values unavailable.
- **v0.4.0 to v0.4.1: rolling.** Paged restore starts one lease lifetime
  after the last v0.4.0 node stops. Do not start a v0.4.0 binary after
  that: it cannot restore a paged cell.
- **v0.5.1 to v0.6.0: stop all with `fleet` durability.** A v0.6.0 node
  refuses to start against a v0.5.1 follower. A `bucket` durability fleet
  can roll.
- **v0.6.0 to v0.6.1: rolling.** Until every node runs v0.6.1, do not set
  `CELLD_LTX_RETENTION_SECS`, do not deploy a Python Worker, and do not
  raise `CELLD_MAX_ASSET_FILE_BYTES` above 25 MiB. A rollback to v0.6.0
  can roll after you unset `CELLD_LTX_RETENTION_SECS` on every node.
- **v0.6.1 to v0.6.2: rolling.** Until every node runs v0.6.2, a handler
  failure on the owner of a forwarded Durable Object fetch can reach the
  caller as a 500 response. A v0.6.2 pair rejects the caller's `stub.fetch()`
  instead, as a local owner does. A rollback to v0.6.1 can also roll.
- **v0.6.3 to v0.6.3-fc.1: rolling.** No bucket format or peer protocol
  change. Until every node runs fc.1, a v0.6.3 node does not retry a call
  to an owner that is starting or stopping. See
  [the fork notes](fork.md#lifecycle).
- **v0.6.3-fc.1 to v0.6.3-fc.2: rolling.** No bucket format or peer
  protocol change. A node that sets none of the new options writes the
  lease that fc.1 writes. Roll every node to fc.2 first. Then enable the
  peer listeners and the region labels with a second rolling restart: a
  lease with the new fields is readable by fc.1 and v0.6.3, but those
  versions ignore the labels and never use TLS, and the `region` spread
  holds only for the writes of an fc.2 node. A rollback to fc.1 can roll
  after you remove `--peer-listen`, `--peer-advertise`, `--node-region`,
  `CELLD_PEER_TLS`, and `CELLD_DURABILITY_SPREAD`.
- **v0.6.2 to v0.6.3: rolling.** A v0.6.3 node no longer trusts the
  emSign ECC Root CA - G3 certificate or the eight compromised eMudhra
  intermediate CA certificates for outbound TLS, so upgrade each node
  promptly. Until every node runs v0.6.3, a v0.6.2 node can still acquire a
  cell whose ownership record was lost and start the cell with an empty
  database. A rollback to v0.6.2 can also roll.

## Diagnose a fleet

`celld diagnose` reads the node leases and probes each live peer. It does
not take a lease or change ownership. Use `--peer NODE_ID`, repeatable, to
probe only some nodes.

```sh
celld diagnose \
  --bucket "$CELLD_BUCKET" \
  --endpoint "$S3_ENDPOINT" \
  --region "$AWS_REGION"
```

The report shows expired leases, bad advertised addresses, unreachable
peers, authentication failures, and protocol mismatches. Each node line
names the transport of the probe and the region label: `transport=plain`
for the internal address, or `transport=tls` for the peer listener with
`fingerprint=match` when the node presented the key that its lease
publishes. The command dials the peer listener of every node that has one,
so run it where the advertised peer addresses are reachable. `celld d1`,
`celld kv`, and `celld queue` reach a node the same way. With
`CELLD_REGION` and `CELLD_PEER_TLS=cross-region` in its environment, as
beside a node that has them, a command reaches the nodes of that region at
their internal addresses. Each node line
shows `restoring`, the cold activations in progress. During a rolling
update, wait for `restoring=0` on every node before you restart the next.

## Change log levels on a running node

A node has two log settings. Both are read at startup, and both can be
replaced while the node runs. Neither changes what the node does.

| setting | at startup | decides |
| --- | --- | --- |
| the filter | `RUST_LOG` (default `info`) | which of celld's own events are written: one level, or a level for each target, as in `info,celld::pool=debug` |
| the console level | `CELLD_CONSOLE_LEVEL` (default `debug`) | which `console.*` calls of a Worker are written as a `cell_console` line: `off`, `error`, `warn`, `info`, or `debug` |

The console level is a separate setting because every console line is an
INFO event of the target `cell_console`. The line of `console.error` starts
with `ERROR`, the line of `console.warn` with `WARN`, and the line of
`console.debug` with `DEBUG`. A call below the console level writes no line.
It still reaches a tail Worker and [telemetry](telemetry.md).

`GET /log-level` on the internal listener reports both settings.
`POST /log-level` replaces one or both:

```sh
curl http://127.0.0.1:8081/log-level
# {"console":"debug","filter":"info"}
curl -X POST http://127.0.0.1:8081/log-level \
  -d '{"filter":"info,celld::pool=debug","console":"warn"}'
# {"console":"warn","filter":"info,celld::pool=debug"}
```

A request with an invalid filter or level answers `400` and changes
nothing. A change holds until the next request or until the process exits.
A restarted node reads its environment again. The route is part of the
[operator API](security.md#use-the-internal-operator-api): it does not
authenticate the caller, and the peer listener does not serve it.

## List Durable Objects

```sh
celld cell list \
  --bucket "$CELLD_BUCKET" \
  --endpoint "$S3_ENDPOINT" \
  --region "$AWS_REGION"
```

Each line is a `Class:ID` scope. Give a class name to list only that
class, and pass `--json` for one JSON object per line. An instance appears
after its first event; an ID that is only derived does not appear. D1
databases, KV namespaces, and Workflows are cells in reserved classes whose
names start with `__`. The `--json` output marks them `"reserved": true`:

```sh
celld cell list --all --json --bucket "$CELLD_BUCKET" |
  jq -r 'select(.reserved | not) | .scope'
```

The command stops at 1000 instances and prints the continuation on stderr:

```
1000 cells shown; more exist. Continue with --after Room:d99d9174b25e46310694dd931b47fbde70a7460bb7b210b546060651ea2ff6e0
```

Pass that `--after SCOPE` for the next page, `--limit N` for a different
page size, or `--all` for everything (one request per 1000, with progress
on stderr). The listing is not a snapshot, but a sequence of `--after`
commands lists each existing instance once.

`celld cell gc --dry-run` takes the same options and prints, for each cell,
the epoch prefixes that epoch GC can delete, their bytes, and the restore
base. It writes nothing, and it exits with an error at the end if it could
not read a cell.

```sh
celld cell gc --dry-run --bucket "$CELLD_BUCKET" --grace-secs 3600
```

The real deletion can come later or not at all. Only a node with a
positive `CELLD_LTX_RETENTION_SECS` deletes, with that grace instead of
`--grace-secs`. A cell deletes only while it is active, after its
activation has a write and, if paged, after its local file is complete.
With `CELLD_LTX_COMPACTION=0`, a cell on a fleet node waits for a handoff
snapshot. One pass deletes at most 64 epochs of a cell.

## See what the fleet runs besides HTTP

`/introspect/` on the internal listener answers in JSON what the
deployment's cron triggers, queues, workflows and Durable Objects are
doing. `GET /introspect` lists the routes.

| Route | Answer |
| --- | --- |
| `GET /introspect/cron` | Each trigger with its next run and its last run (time, outcome, duration, node), and the last 50 runs |
| `GET /introspect/queues`, `/queues/<queue>` | Backlog, oldest message, waiting, delayed and in-flight messages, consumer settings, counters, the dead-letter queue and its size |
| `GET /introspect/workflows` | Each workflow with its instances by status |
| `GET /introspect/workflows/<workflow>/instances` | Instances, newest first, `?status=` |
| `GET /introspect/workflows/<workflow>/instances/<id>` | One instance: status, times, error, and its steps |
| `GET /introspect/durable-objects` | Each class with the fleet's instance count and this node's owned and resident instances |
| `GET /introspect/durable-objects/<class>/instances`, `/instances/<id>` | Instances with their owner and epoch; from the owner also state, alarm, last activity and size |
| `GET /introspect/durable-objects/<class>/held` | The instances this node owns |

Every answer has a `scope`: `fleet` holds whichever node you ask, `node`
is this node's part. Listings take `?limit=` (50 by default, 200 at most)
and `?cursor=`, and one page makes a bounded number of cell calls and
bucket requests. The fleet's instance count reads at most 10,000 keys of a
class and is kept for 30 seconds.

A `GET` has no request authentication, like `/state`, and returns names,
counts, times and error messages: no message body, workflow parameter or
step result.

A `POST` is an operator action and changes application data, so it needs
the fleet signature that `/runtime/` needs, and `write=1` in the query:

| Route | Action |
| --- | --- |
| `POST /introspect/cron/trigger` with `{"cron": "<expression>"}` | Run that trigger's `scheduled` handler now |
| `POST /introspect/queues/<queue>/pause`, `/resume` | Stop and start delivery |
| `POST /introspect/queues/<queue>/purge` | Delete every message |
| `POST /introspect/queues/<queue>/redrive` with `{"limit": 100}` | On a dead-letter queue: send messages back to the queue they came from |
| `POST /introspect/workflows/<workflow>/instances/<id>/pause`, `/resume`, `/restart`, `/terminate` | The binding's instance methods |

The workflow listings come from an index that each instance reports its
status to. An instance created before 0.6.3-fc.6 appears when it next
runs, and a report lost with a node is sent again then; the route for one
instance always reads the instance itself.

## Hot-cell overload

celld admits at most 64 concurrent fetch events for one Durable Object
(`CELLD_MAX_CELL_REQUESTS`). A Queue broker admits 256 concurrent producer
calls, commits at most 64 in one transaction, and overlaps up to four
transactions.

Over the limit, celld returns `503` with `Retry-After: 1` and
`X-Celld-Overload: cell`, and does not start the event. The Queue response
body is `{"error":"cell admission refused"}`, and a caught Queue producer
error contains `cell overload: admission refused`. A load generator must
count these responses as rejected work. celld logs `cell_overload_refused`
with the cell scope, node, region, in-flight count, and limit.

## Environment variables

For the full list, including advanced tuning switches, run `celld -h`. An
unset variable selects its default. A Boolean variable accepts only `0` or
`1`. celld exits at startup on an invalid value.

| variable | purpose |
| --- | --- |
| `CELLD_BUCKET` | The fleet bucket, and an optional key prefix. The same as `--bucket` |
| `S3_ENDPOINT` | The S3-compatible endpoint. The same as `--endpoint` |
| `AWS_REGION`, `AWS_DEFAULT_REGION` | The storage region |
| `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_SESSION_TOKEN` | Explicit AWS credentials. The standard AWS credential chain is also available |
| `GOOGLE_APPLICATION_CREDENTIALS`, `GOOGLE_SERVICE_ACCOUNT_KEY` | Google credentials for a `gs://` bucket. Application Default Credentials are also available |
| `AZURE_STORAGE_ACCOUNT_NAME` | The storage account for an `az://` bucket |
| `AZURE_STORAGE_ACCOUNT_KEY` | The storage account key. Do not combine it with an identity selector |
| `AZURE_AUTHORITY_HOST`, `AZURE_CLIENT_ID`, `AZURE_TENANT_ID`, `AZURE_FEDERATED_TOKEN_FILE` | The AKS workload identity environment. The authority must be the public Azure host |
| `AZURE_STORAGE_USE_EMULATOR` | Set to `true` to develop against Azurite |
| `CELLD_ADDR` | The public Worker listener. The same as `--listen` |
| `CELLD_INTERNAL_ADDR` | The peer and operator listener. The same as `--internal-listen` |
| `CELLD_ADVERTISE` | The internal address that peers can reach. The same as `--advertise` |
| `CELLD_UNSAFE_PUBLIC_ADVERTISE` | Set to `1` to permit a literal public IP in `CELLD_ADVERTISE`. It does not resolve a DNS name or restrict the internal listener |
| `CELLD_PEER_LISTEN` | The TLS listener for the peer protocol only. The same as `--peer-listen`. See [Run a fleet across datacenters](#run-a-fleet-across-datacenters) |
| `CELLD_PEER_ADVERTISE` | The address that other nodes dial for the peer listener, public addresses included. The same as `--peer-advertise` |
| `CELLD_PEER_TLS` | `all` (default): a node with a peer listener uses TLS for every peer that has one. `cross-region`: only for the peers outside its region; the peers inside it are reached at their internal addresses. It needs `CELLD_REGION` |
| `CELLD_REGION` | The region label of the node: 1 to 32 lowercase letters, digits, or hyphens. The same as `--node-region` |
| `CELLD_NODE` | An explicit node-session ID: 1 to 128 ASCII letters, numbers, dots, dashes, or underscores, but not `.` or `..` |
| `CELLD_WATCH` | The local work directory for SQLite and replication |
| `CELLD_ESBUILD` | The path of the esbuild executable |
| `CELLD_ACTIVATIONS` | Concurrent cold-cell activations (default: 8 per CPU, at least 16, at most 128) |
| `CELLD_DEPLOY_POLL_S` | The deployment pointer poll interval in seconds (default: 30) |
| `CELLD_DEPLOY_MAX_AGE_S` | Seconds before celld forces a resident Durable Object onto a new deployment (default: 60; 0 forces at once) |
| `CELLD_DEPLOY_QUIESCE_MS` | Milliseconds that a deployment move keeps new requests waiting behind running work (default: 2000; 0 waits until the forced move) |
| `CELLD_SHUTDOWN_REQUEST_GRACE_MS` | Milliseconds that running work has to finish after a shutdown handoff starts (default: 3000; 0 cancels at once) |
| `CELLD_SHUTDOWN_WS_LINGER_MS` | Milliseconds that a WebSocket closed by a shutdown handoff keeps reading for messages its client sent before it saw the close (default: 500; 0 reads none) |
| `CELLD_TTL_MS` | The node lease lifetime (default: 10000). See [lease lifetime](#lease-lifetime) |
| `CELLD_RECOVER_OWN_LEASE` | `1`: a restarted node recovers its predecessor without waiting for the predecessor's lease, when the data directory lock proves that the predecessor exited. See [shut down and roll out a node](#shut-down-and-roll-out-a-node) |
| `CELLD_OPERATION_DEADLINE_MS` | The deadline for a non-restore operation (default: 15000) |
| `CELLD_HANDLER_IDLE_MS` | Milliseconds that a Worker request may wait with no operation of its own outstanding, for a promise that only another request of its isolate can settle (default: `CELLD_OPERATION_DEADLINE_MS`). The request then fails with a 500 that names this variable, and the isolate takes no new request. `0`: only the handler budget of 300 seconds ends the wait |
| `CELLD_MAX_CELL_REQUESTS` | Concurrent fetch events for one Durable Object (default: 64) |
| `CELLD_MAX_REQUEST_BODY_BYTES` | The body limit for a public Worker request or a direct Durable Object request (default: 1 GiB) |
| `CELLD_MAX_RESIDENT_CELLS` | The hard limit for resident cells, enforced at admission |
| `CELLD_IDLE_EVICT_S` | Seconds after which an idle cell leaves memory and hibernates (unset: only pressure or the residency cap removes an idle cell) |
| `CELLD_PLACEMENT_WEIGHT` | The ownership share of this node, relative to the other nodes (default: the CPU count) |
| `CELLD_REBALANCE_INTERVAL_MS` | The fleet sample interval and maximum age (default: 5000; 0 disables balancing) |
| `CELLD_MAX_RSS_MB` | The memory threshold for pressure shedding, on the greater of the allocator-adjusted RSS and the active cgroup working set (default: 80% of the available memory; 0 disables the threshold and the absolute cap) |
| `CELLD_DURABILITY` | `fleet` (default): the node sends each write to one or two other nodes and answers when they hold it on disk or the bucket upload finishes. A single node has no peer, so every write waits for the bucket. `bucket`: always wait for the bucket |
| `CELLD_DURABILITY_SPREAD` | Which followers can acknowledge a write in `fleet` durability. `region`: one follower must be outside the region of the node, or the write waits for the bucket; it needs `CELLD_REGION`. `any`: every follower counts. `auto` (default): `region` while the node has a label and a live node carries another one, `any` otherwise |
| `CELLD_LOG_EVICT_REMOTE_BUDGET_MS` | The median append time above which a node replaces a follower outside its region (default: 250). A follower in the region has 25 ms |
| `CELLD_LOG_PIPELINE` | Fleet log rounds in flight (default: 4) |
| `CELLD_LOG_HEDGE_MS` | The wait before a second copy of a slow log append. The default is adaptive: 4 times the slowest recent append, at least 250 ms. `0` disables the copy |
| `CELLD_LTX_TRUNCATE_PAGES` | The WAL size, in pages, at which celld truncates the WAL at the next checkpoint (default: 128, 512 KiB). A database larger than 4 MiB waits until the WAL is larger than the database. `0` disables it |
| `CELLD_LTX_RETENTION_SECS` | Unset or `0` (default): celld deletes no epoch prefix. A positive value enables [epoch GC](guarantees.md#epoch-gc): the owner deletes the prefixes below the restore base, but keeps its own epoch, the one before it, and each epoch younger than this many seconds. A pass runs at most every 5 minutes. With `CELLD_LTX_HYDRATE_MBPS=0`, a paged cell never qualifies. Epoch GC skips facet streams and needs [list-after-write consistency](guarantees.md#what-the-bucket-must-provide) |
| `CELLD_LTX_COMPACTION` | `1` (default) creates additive L1 objects, so a takeover reads tens of objects instead of thousands. Set `0` on every node of a mixed fleet until all nodes read v0.5.2 block objects |
| `CELLD_LTX_COMPACTION_MIN_TXIDS` | The TXID distance that queues an L1 compaction (default: 256) |
| `CELLD_LTX_COMPACTION_MIN_MB` | The L0 MiB that queue an L1 compaction (default: 32, at most 64) |
| `CELLD_LTX_COMPACTIONS` | Concurrent L1 compactions per node (default: 2) |
| `CELLD_LTX_PAGED` | `1` (default): a takeover of a chain of at least `CELLD_LTX_PAGED_MIN_MB` reads pages from the bucket on first use instead of a full download. Until the background fill completes, a page fault blocks the cell's isolate, so a large query can take minutes. Set `0` to download every chain. Set `0` on every node of a mixed fleet with a node before v0.4.1, which permanently refuses a paged cell. The `paged_gate` log event reports when paging turns on or off |
| `CELLD_LTX_PAGED_MIN_MB` | The chain size, in MiB, from which a restore pages (default: 256; `0` pages every chain) |
| `CELLD_LTX_HYDRATE_MBPS` | The background fill rate of a paged cell, in MiB per second, one cell at a time per node (default: 16; `0` keeps the cell sparse) |
| `CELLD_LTX_DURABILITY_TIMEOUT_SECS` | The budget for one durability proof, and for the final snapshot of a handoff (default: 10). A queued write waits at most six budgets. A slow store can need more |
| `CELLD_TOKIO_THREADS` | Host Tokio worker threads (default: the CPU count). The `host_runtime` log event at startup reports `worker_count` |
| `RUST_LOG` | The log filter at startup (default: `info`). [`POST /log-level`](#change-log-levels-on-a-running-node) replaces it on a running node |
| `CELLD_CONSOLE_LEVEL` | Which `console.*` calls of a Worker write a log line: `off`, `error`, `warn`, `info`, or `debug` (default: `debug`, every call) |

An L1 compaction merges at most 256 source objects within a 64 MiB buffer.
A larger source object spills to temporary files in the cell's local LTX
directory, so the node needs free disk for the source and the output.

These settings are removed. Remove them from the environment, including an
empty value or the former default:

| removed setting | current behavior |
| --- | --- |
| `CELLD_OUTPUT_GATE` | celld always waits for the durability proof before it acknowledges a write |
| `CELLD_SHUTDOWN_DRAIN_MS`, `CELLD_DRAIN_TOKEN_WAIT_MS` | Rejected at startup. Use `CELLD_SHUTDOWN_TOTAL_MS` |
| `CELLD_OTEL_SINK` | Set `CELLD_OTEL=1` for the fleet bucket or set `CELLD_OTEL` to the collector base URL for OTLP |
| `CELLD_AI_BINDING`, `CELLD_AI_URL` | The AI adapter is removed. Call the provider from application code and remove the AI binding |
| `CELLD_CLOUD_RESTART_ON_DEPLOY` | A managed deployment adopts the new code in place. Credential rotation can still restart the process |
| `CELLD_STORAGE_PROBE` | A node always checks the storage contract. A violation prevents startup; an ambiguous transport error produces a warning |
| `CELLD_EVICTIONS` | A node runs at most four concurrent evictions |
| `CELLD_LOG_CAPTURE_WORKERS` | A node uses at most eight log capture workers |
| `CELLD_REBALANCE_BATCH_CELLS` | A balancing batch moves at most 32 idle cells |
| `CELLD_PRESENCE_SHADOW` | A managed node sends its serving status and owned-cell count. Use `celld diagnose --read-only` to check leases |
| `CELLD_LOG_BUNDLE` | Fleet durability always bundles uploads |
| `CELLD_QUEUE_PRODUCER_GROUP_MS` | A Queue owner groups producer calls with a 4 ms timer |
| `CELLD_LOG_GROUP_COMMIT_MS` | A node waits 1 ms before a fleet log capture when Queue writes are pending |
| `CELLD_PACED_HANDOFF` | A node always attempts the handoff within `CELLD_SHUTDOWN_TOTAL_MS` |
