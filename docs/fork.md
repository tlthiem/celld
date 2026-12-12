# The firecell fork

This repository is a fork of [denoland/celld](https://github.com/denoland/celld)
(Apache-2.0, copyright Deno Land Inc.). It lives at
[tlthiem/celld](https://github.com/tlthiem/celld) and exists for the firecell
platform, which runs applications on celld fleets. The fork carries patches
and dependency updates on top of the last upstream release. It is not
affiliated with or endorsed by Deno Land Inc.

Upstream stopped at v0.6.3 (commit `8702f6d`, 2026-10-21). The fork does not
expect a later upstream release and does not send patches upstream.

The fork keeps the two protocol invariants of upstream: one writer for each
cell epoch, and no lost acknowledged write. A patch can remove a wait that
safety does not need. A patch must not take a lease over before it provably
ended.

## Versions

| | upstream | fork |
| --- | --- | --- |
| version | `0.6.3` | `0.6.3-fc.N` |
| git tag | `v0.6.3` | `v0.6.3-fc.N` |
| image | `ghcr.io/denoland/celld` | `ghcr.io/tlthiem/celld` |
| binaries | denoland/celld releases | [tlthiem/celld releases](https://github.com/tlthiem/celld/releases) |

The part before `-fc.` is the upstream release that the fork is based on. `N`
starts at 1 and counts the fork releases on that base. `celld --version`
prints the complete version, for example `celld 0.6.3-fc.1`.

The version is the `version` field of `crates/celld/Cargo.toml`. The release
workflow reads it from there, and the binary reads it at compile time. Change
it in that file, then run `cargo update --workspace --offline` so that
`Cargo.lock` follows.

Cargo orders `0.6.3-fc.1` before `0.6.3`, because the suffix is a semver
prerelease. Nothing in celld compares versions, so this has no effect on a
fleet. A tool that sorts versions must treat `-fc.N` as a later build of
`0.6.3`.

The release asset names (`celld-<target>.gz`) and the image tags (`vX`, `X`,
`sha-<commit>`, `latest`) are the same as upstream, so a deployment changes
only the repository owner and the version.

## Build

The toolchain is Rust 1.100.0. Three places pin it and must change together:
`RUST_VERSION` in `.github/workflows/ci.yml`, `RUST_VERSION` in
`.github/workflows/release.yml`, and `ARG RUST_VERSION` in the `Dockerfile`.
The Dockerfile needs the matching `rust:<version>-bookworm` image, which
appears on Docker Hub some days after a Rust release.

```sh
cargo build --profile lab -p celld      # fast loop, thin LTO, symbols
cargo test --profile lab
cargo clippy --profile lab --all-targets -- -D warnings
cargo build --release -p celld          # shipped profile, fat LTO, slow
```

The container image builds the binary, then runs the tests and clippy in the
same profile before it produces the final stage:

```sh
docker buildx build --platform linux/arm64 --build-arg CELLD_PROFILE=lab .
```

### Tests

The public source contains no tests. The unit tests, the conformance
corpus, and the simulator that [testing.md](testing.md) describes are not in
this repository; the `celld_internal_tests` cfg marks the places where
upstream attaches them from outside. `cargo test` therefore compiles the test
targets and runs zero tests. The upstream process qualified v0.6.3 and no
fork release.

The fork checks a change with these steps:

- CI builds, compiles the test targets, runs the smoke test, and runs clippy
  on Linux x86-64 and Linux ARM64.
- `scripts/smoke.sh` starts `celld dev` on example projects and checks their
  responses: a Worker, a rebuild after an edit, a Durable Object across a
  restart, KV, D1, R2, a hibernating WebSocket, a promise that requests of
  one isolate share (`scripts/smoke/shared`), a node without a deployment
  (its answers on both listeners, and `POST /shutdown`), the operator token
  and the egress guard (`scripts/smoke/egress`), restore points of a quiet
  D1 database, the Cache API and `request.cf` (`scripts/smoke/cache`), and a
  self-test
  Worker (`scripts/smoke/selftest`) that checks Web Crypto against fixed
  vectors, compression, HTMLRewriter, URLPattern, `cloudflare:email`, and
  outbound HTTP and TLS.
- A release candidate runs the smoke test against each release binary and
  against the binary inside the container image.

The smoke test runs one node on the local object store. It does not cover a
fleet, a cloud bucket, a takeover, or telemetry.

`scripts/fleet-test.sh` runs a fleet: several `celld` processes on one
machine against a local S3 server ([versitygw](https://github.com/versity/versitygw),
path in `VERSITYGW`). It is not part of CI, because CI has no S3 server. Run
`mesh` and `upgrade` before a release that touches the peer protocol, the
leases, or the log tier, and `ops` before one that touches deployments, the
reserved cells (cron, queues, workflows), or the operator routes. Run
`coldstart`, `outage`, `siteloss` and `fencedown` before one that touches ownership, the
bucket client, startup, or node-log recovery:

```sh
VERSITYGW=path/to/versitygw scripts/fleet-test.sh mesh
VERSITYGW=path/to/versitygw CELLD_UPSTREAM=path/to/celld-0.6.3 \
  CELLD_FC1=path/to/celld-0.6.3-fc.1 scripts/fleet-test.sh upgrade
VERSITYGW=path/to/versitygw CELLD_PREVIOUS=path/to/previous/celld \
  scripts/fleet-test.sh ops
VERSITYGW=path/to/versitygw scripts/fleet-test.sh coldstart
VERSITYGW=path/to/versitygw scripts/fleet-test.sh outage
VERSITYGW=path/to/versitygw scripts/fleet-test.sh siteloss
VERSITYGW=path/to/versitygw scripts/fleet-test.sh fencedown
```

`mesh` starts four nodes in two regions with TLS peer listeners and an
internal address that nothing listens on. It checks routing over TLS, the
peer port against clients without the fleet secret, the certificate checks,
balancing and drain by region, WebSockets across a handoff, reads across the
loss of their owner, a restart of every node within seconds under load, the
durability spread, the loss of a region, and a peer tunnel whose path died. `upgrade` rolls three nodes under load from upstream v0.6.3 to
0.6.3-fc.1 to the current build, then enables the peer listeners node by
node. `ops` starts three nodes with a Worker that has cron triggers, a queue
with a dead-letter queue, a workflow and a Durable Object, checks the
`/introspect/` routes and their actions against that activity, and then
runs a gradual deployment under load: a canary at 10%, a restart of every
node, 50%, the promotion, and a second canary that is aborted. It measures
the share of 3000 request keys at each step and reads every acknowledged
write back at the end. `coldstart` stops all four nodes of the `mesh`
layout one after the other and starts them at the same instant, five
times, while 48 clients increment 24 counters in Durable Objects and wait
for the fleet together; a value answered twice fails it. `outage` stalls
the bucket under load on three nodes, so acknowledged writes exist only on
their disks, kills every node, keeps the fleet down for 32 seconds and
starts the nodes 3 seconds apart; a value answered twice or a declared
bounded loss fails it. `siteloss` starts four nodes in two regions with a 12 s
lease, stalls the bucket under load and pauses both nodes of one region
(SIGSTOP) behind relays that hold every connection to them silent, so each
lost log has a silent follower and, for the node that writes, a complete one
in the other region. The other lost node owns cells that clients only read,
from a session without fleet acknowledgements. It prints how long the lost
region's cells take to answer a fresh request and how long each recovery
spent on the followers; a recovery that waits 5 s or more for them, a value
answered twice or a declared loss fails it. Then the paused nodes resume.
`fencedown` starts four nodes, stops one (SIGSTOP), and stalls the bucket
under load until the other three fence; they exit and are not started
again, as containers without a restart policy. At least one of them ships
to the two others only, so its last acknowledged writes rest on disks that
stay down. 40 s later the stopped node starts alone and takes every
request for 30 s, then the three start again; a value answered twice, a
counter below its highest acknowledged value or a declared loss fails it.
Without a versitygw binary, `FLEET_TEST_S3_IMAGE=versity/versitygw:v1.8.0`
runs the S3 server in a container (`fcq-s3-<port base>`, frozen with
`docker pause`). The header of the script lists the
settings. The test freezes and
kills processes on one machine, so it shows nothing about a real network
between datacenters.

Before a release, also check an upgrade and a rollback against the previous
release. The second argument is the previous `celld` binary:

```sh
scripts/smoke.sh target/lab/celld path/to/previous/celld
```

The previous binary writes a Durable Object and a D1 database, the new
binary reads and extends them, and the previous binary reads them again.

The smoke test needs `curl` and `esbuild` (on `PATH`, or `CELLD_ESBUILD`).
The WebSocket check needs Node.js 22 or later. `CELLD_SMOKE_OFFLINE=1` skips
the one outbound HTTPS request.

A patch that touches the coordination protocol needs its own test in the
fork. Add it as an ordinary `#[cfg(test)]` module, not behind
`celld_internal_tests`. The `celld-logic` and `celld-ltx` crates set
`test = false` on their library target, so a unit test there runs only after
that line is removed, or as an integration test under `tests/`.

### Dependencies

`cargo audit` reports the known advisories; install it with
`cargo install cargo-audit --locked`. Take semver-compatible updates with
`cargo update`, then run the build, clippy, and the smoke test with the
upgrade check.

Take a major update only when the build needs no source change, or a small
mechanical one, and the smoke test passes. An update that adds a second
version of a crate to `Cargo.lock` needs a reason. The comments in
`Cargo.toml` explain each exact pin and each security floor; keep them.

## Continuous integration

`.github/workflows/ci.yml` runs on each push to `main` and to an `fc/**`
branch, and on each pull request. It uses the `lab` profile and caches the
compiled dependencies.

## Release

`.github/workflows/release.yml` has two phases.

1. A push to the `candidate` branch builds the release binaries for Linux
   x86-64, Linux ARM64, and macOS ARM64, attests their provenance, and
   uploads them with `LICENSE` and `NOTICE` to a draft release named after
   the version. It also builds and tests the Linux x86-64 container image
   and pushes only the build cache.
2. Publishing the draft creates the tag and starts the container phase: it
   builds the image for both Linux architectures, pushes them to
   `ghcr.io/tlthiem/celld`, joins them into one multi-architecture image,
   attests it, and checks that an anonymous client can read it.

To cut a release:

```sh
# 1. On main: set the version, add the changelog section below, commit.
#    The body of this commit message becomes the release notes.
git switch main && git pull
$EDITOR crates/celld/Cargo.toml docs/fork.md
cargo update --workspace --offline
git commit -am "v0.6.3-fc.N" && git push origin main

# 2. Build the candidate and wait for the draft.
git push origin main:candidate
gh run watch --repo tlthiem/celld \
  "$(gh run list --repo tlthiem/celld --workflow release.yml --branch candidate --limit 1 --json databaseId --jq '.[0].databaseId')"

# 3. Check a binary from the draft, then publish. Publishing creates the tag.
gh release view v0.6.3-fc.N --repo tlthiem/celld
gh release edit v0.6.3-fc.N --repo tlthiem/celld --draft=false --latest

# 4. Wait for the container phase.
gh run watch --repo tlthiem/celld \
  "$(gh run list --repo tlthiem/celld --workflow release.yml --event release --limit 1 --json databaseId --jq '.[0].databaseId')"
docker buildx imagetools inspect ghcr.io/tlthiem/celld:v0.6.3-fc.N
```

A second push to `candidate` with the same version replaces the draft. The
workflow refuses to replace a published release, so a published version is
final: fix a bad release with the next `N`.

Hosts pull the image without credentials, so the package must be public. The
first candidate run created the `celld` package on GHCR as a public package,
and the last step of the container phase checks at each release that an
anonymous client can read the image. If that step fails, open
`https://github.com/users/tlthiem/packages/container/celld/settings`, set the
visibility to public, and run the failed job again. To check by hand:

```sh
docker logout ghcr.io
docker buildx imagetools inspect ghcr.io/tlthiem/celld:latest
```

The release notes are the body of the candidate commit message. The workflow
drops the subject line and the trailers such as `Co-Authored-By:`.

### Runner images

The Linux binaries build on Ubuntu 22.04 runners, so they need glibc 2.35 or
later. GitHub removes these runners on 2027-04-17. After that date, build the
Linux binaries in a container with an old glibc, or move to Ubuntu 24.04 and
accept glibc 2.39 as the floor. The container image builds in Debian 12 and
is not affected.

## Changelog

One section for each fork release, newest first. Each section has one
subsection for each area of work.

### 0.6.3-fc.11

Based on 0.6.3-fc.10. No lease timing, takeover rule, bucket format or peer
protocol change. New: `CELLD_OPERATOR_TOKEN`, the egress guard,
`CELLD_LTX_COMPACTION_MAX_AGE_S`, `CELLD_CACHE_MB`,
`CELLD_CF_COUNTRY_HEADER`.

#### A waiter of a cancelled request's promise got no answer

**What happened.** A promise kept in a module variable (a lazy schema
statement, a cached fetch, a Durable Object call) depends on the request that
created it, since 0.6.3-fc.5 as before. When that request's client hung up
before the promise settled, `cancel` dropped the request's native operations
with their resolvers, so the promise never settled: each request that awaited
it failed after `CELLD_HANDLER_IDLE_MS` (15 s) with a 500, and the isolate was
replaced. Cloudflare's own answer to the same state is a request ended as
hung; neither is what the application meant.

**The patch.** A cancelled stateless request whose isolate has a live request
that waits with nothing of its own outstanding (a driver in the idle poll,
`IoContext::awaits_foreign`) hands its native operations to that request's
mailbox instead of dropping them (`InFlight::hand_orphaned_ops` in
`crates/celld/js.rs`, `hand_orphaned_ops` in `crates/celld/runtime.rs`). The
waiter's driver polls them, the promise settles and every waiter goes on.
Continuations of the cancelled handler that run then start operations under
its name; it is gone, so `hand_op` drops them: the cancelled handler does no
further I/O. Logged as `handler_ops_handed`, counted in `/state` `waits` as
`handler_ops_handed`. `PendingOp` became a struct so the driver can read an
operation's id while it waits.

**Not changed.** A request that starts to wait after the creator was
cancelled, with no other waiter at the time, still meets
`CELLD_HANDLER_IDLE_MS` and an isolate replacement. A cell event and a
shutdown cancel nothing differently.

**Verify.** `scripts/smoke.sh` (`shared`): the creator holds a Durable Object
call for 2.5 s, its client hangs up after 1 s while a waiter awaits the
promise (`CELLD_HANDLER_IDLE_MS=2000`).

| the waiter | 0.6.3-fc.9 (lab build of 4 December) | this branch |
| --- | --- | --- |
| answer | 500 after 2.0 s, `CELLD_HANDLER_IDLE_MS` | `waiter done timer 200` after 2.4 s |
| the next request | answered by a new isolate | answered by the same isolate |

#### The internal listener had no authentication

**What happened.** The internal listener (`--internal-listen`, port 8081
on a firecell node) answered `GET /state`, `POST /reload`,
`POST /shutdown`, `/log-level`, `/rebalance/*`, `/evict/`, `/cell/`, `/do/`
and the reads under `/introspect` and `/deployment` to anyone who could
open a connection, as upstream does. Only the peer protocol (`/peer/*`,
`/runtime/*`) and the actions under `/introspect` and `/deployment` checked
the fleet signature. The node's own Worker code could open that connection:
a `fetch` to a URL its client chose (`http://127.0.0.1:8081/shutdown`, a
name that resolves to the node, or a redirect to either) stopped the node,
and the same worked against another node's advertised address.

**The patch.** Two parts.

- `CELLD_OPERATOR_TOKEN` (`crates/celld/operator_auth.rs`). When the
  variable is set, every route of the internal listener except the peer
  protocol, and every route of a waiting node's internal listener
  (`main/standby.rs`), needs `Authorization: Bearer <token>` or the fleet
  signature of the peer protocol bound to this node
  (`PeerAuth::authenticate_head_once`: head only, target checked, nonce
  spent, so a captured signed request cannot be sent twice; `/introspect`
  and `/deployment` keep their own full check and the gate leaves the nonce
  to it). Anything else gets `401 {"error":"operator_unauthorized"}`. The
  token is 32 to 512 printable ASCII characters; another value stops the
  node at start. It is compared as a SHA-256 digest in constant time.
  Unset, nothing changes. `/state` reports `operator.token_required` and
  `operator.refused`; the first refusal and every 1024th are logged as
  `operator_refused`. `celld dev` sends the token it passes to its node.
- The egress guard (`crates/celld/egress_guard.rs`), always on. A Worker's
  `fetch`, `connect()` (`cloudflare:sockets`) and outbound WebSocket are
  refused when the destination is a guarded listener: an address of this
  machine (loopback, unspecified, an interface address, IPv4-mapped forms
  included) on the port of this node's internal or peer listener, or the
  internal or peer address that a fleet node's lease advertises (by its
  name, or by what that name resolves to, cached for 30 s). An IP literal
  is checked before the request, a name when the client resolves it (a
  reqwest resolver for `fetch`, our own resolution and connect for sockets
  and WebSockets), and each followed redirect hop again, so DNS that
  answers differently the second time gains nothing. The Worker sees
  `fetch: 127.0.0.1:8081 is this node's internal or peer listener; a Worker
  cannot connect to it`. `/state` counts refusals in `egress_guard.refused`.
  Every other destination stays reachable: the node's public port, a
  sidecar on loopback (the firecell runtime API on `127.0.0.1:7070`), any
  other host.

**Not changed.** The peer listener (`--peer-listen`, TLS, fleet signature)
was not open and is untouched. The public listener behind the runtime's
proxy (`127.0.0.1:8090`) stays reachable from the Worker: it serves the same
application.

**For a firecell release.** firecell-runtime sets `CELLD_OPERATOR_TOKEN` to
a random value per runtime process (unless the operator sets it), sends it
on its calls to its own celld (`/state`, `/log-level`, `/shutdown`,
`/reload`, `/rebalance/*`, `/introspect`, `/deployment`), and signs its
`/reload` calls to other nodes with the fleet secret. No compose or env
file change. Roll the nodes one by one; there is no order to keep.

| | celld fc.10 or older | this celld |
| --- | --- | --- |
| runtime without the token | as before | as before: no variable, no check |
| runtime with the token | celld ignores the variable and the header | enforced |

Across nodes during the roll, an old leader's unsigned `POST /reload` to an
upgraded node gets 401; the deploy logs it and that node adopts the new
version at its next poll (`CELLD_DEPLOY_POLL_S`, 30 s), as for any
unreachable node. A new leader's signed call to an old node is accepted (the
old node ignores the headers). The egress guard needs nothing.

**Verify.** `cargo test -p celld --lib operator_auth` and `--lib egress_guard`.
`scripts/smoke.sh` (`egress`), on `celld dev` with and without the token:

| | 0.6.3-fc.8 (release build) | this branch |
| --- | --- | --- |
| Worker `fetch("http://127.0.0.1:<internal>/state")` | `200` | refused |
| Worker `fetch("http://localhost:<internal>/state")` | `200` | refused |
| Worker `POST` to `/shutdown` on the internal port | `200`, the node stopped | refused |
| a redirect to `/shutdown`, a `connect()` to the internal port | not tried | refused |
| Worker `fetch` to another local port | `200` | `200` |
| `curl /state` without the token (token set) | `200` | `401` |
| `curl /state` with the token | | `200` |

A waiting node (no deployment) answers `POST /shutdown` with `401` without
the token and stops with it. Against this branch, the runtime's signed
`POST /reload?soft=1` answers `200`, the same headers again `401`
(replay), headers signed for another node `401`.

#### A quiet database went long without a restore point

**What happened.** A restore point is an L1 object: compaction folds a
cell's durable writes (L0 objects and node bundles) into one, at
`CELLD_LTX_COMPACTION_MIN_TXIDS` transactions (256; firecell sets 16) or
32 MiB, at handoff and at crash recovery. A database with a few writes an
hour folded once a day or less, so a row written an hour ago was durable
but had no restore point, and a restore to "just before the mistake" landed
on a point from long before it.

**The patch.** `CELLD_LTX_COMPACTION_MAX_AGE_S` (0, the default, keeps the
upstream rule). With a value, the oldest durable write that no fold covers
is folded at the latest that many seconds after the node saw it durable
(`age_rule` and `arm_age_timer` in `crates/celld/ltx_repl.rs`). The cell
keeps a mark (monotonic time of the first unfolded write) and one timer
while writes are unfolded; a fold clears the mark, or moves it to the
round's start when writes landed during the round. A cell without new
writes has no mark and no timer, so it gets no new point. A round that
finds nothing visible to fold settles the rule at that position, so a tail
the overlay cannot see does not requeue every bound. Logged as
`ltx_compaction trigger="age"`. Between 0 and 86400; another value stops
the node at start.

**Cost.** One L1 object per fold, as before; the bucket keeps them for the
retention window like the others, and epoch GC removes them with their
epoch. Only a cell that writes, but fewer than the threshold per bound,
folds more often: with a 60 s bound and 16 transactions, at most one
object a minute per writing cell instead of one per 16 transactions. A cell
with one write a minute goes from 90 to 1440 objects a day; a busy cell
reaches the threshold first and is unchanged; an idle cell is unchanged.
Each fold also lists the epoch's L1 objects once, as every fold does.

**For a firecell release.** The runtime sets
`CELLD_LTX_COMPACTION_MAX_AGE_S=60` for celld, unless the operator set it,
beside `CELLD_LTX_COMPACTION_MIN_TXIDS=16`. An older celld ignores the
variable. No order to keep.

**Verify.** `cargo test -p celld --lib age_rule`. `scripts/smoke.sh`
(`restore points by age`): one D1 write on `celld dev`, then 5 s.

| | without the bound (as upstream) | `CELLD_LTX_COMPACTION_MAX_AGE_S=2` |
| --- | --- | --- |
| L1 objects after one write | 0 | 1 (`trigger="age"`, txids 1-2) |
| 3 s later, no write | | still 1 |
| after a second write | | 2 |

#### The Cache API always missed, and `request.cf` was empty

**What happened.** Upstream accepts `caches.default` and `caches.open()`
with Workerd's validation and misses every match, because celld has no
edge cache; `request.cf` is `{}` because celld cannot prove edge metadata.
A Worker that caches a rendered page or an upstream response did all its
work on every request, and one that reads `request.cf.country` saw
`undefined`.

**The patch.** `CELLD_CACHE_MB` (0, the default, keeps upstream's
always-miss cache): an in-memory store per node (`crates/celld/edge_cache.rs`,
ops `__cache_put`, `__cache_match`, `__cache_delete`, `js/cache.js`), least
recently used entry evicted first, an entry above a quarter of the bound not
kept. Entries are scoped to the script and the cache name, so Workers do not
read each other's and `caches.default` is separate from `caches.open(name)`.
What is kept follows Cloudflare's rules for `cache.put`: `no-store`,
`no-cache` and `private` refuse; `private=Set-Cookie` keeps the response
without the header; another Set-Cookie refuses; the lifetime is `s-maxage`,
`max-age`, `Expires`, then Cloudflare's default edge TTL by status (2 h for
200/206/301, 20 min for 302/303, 3 min for 404/410, none for others). A
match honours Vary on the headers the put saw, answers If-None-Match and
If-Modified-Since with 304 and sets `cf-cache-status: HIT`; `delete` is
true for a live entry. `/state` reports `cache` (bytes, entries, hits,
misses, stored, evicted). Not done: Range requests get the whole response
(Cloudflare answers 206), no `Cache-Tag` purge, nothing shared between
nodes (Cloudflare's cache is per data center too), entries die with the
process.

`CELLD_CF_COUNTRY_HEADER` (unset by default): the named request header,
two letters or digits, becomes `request.cf.country` of a request that
arrives on the public listener (`crates/celld/cf_headers.rs`). Set it only
behind a proxy that sets that header and removes a client's own: without
one, any client chooses its country. No other `cf` field is filled.

**For a firecell release.** The runtime sets `CELLD_CACHE_MB` (it uses 64,
unless the operator set it) and `CELLD_CF_COUNTRY_HEADER=cf-ipcountry`; it
always removes a client's `cf-ipcountry` and sets its own from the node's
GeoIP lookup, or from the country header of a trusted proxy configured for
the request log. Runtime first or celld first both work: an older celld
ignores both variables and keeps `cf-ipcountry` as a plain header, an older
runtime sets neither. The cache costs node memory up to the bound.

**Verify.** `cargo test -p celld --lib edge_cache` and
`cargo test -p celld --lib cf_headers`; `scripts/smoke.sh` (`cache and request.cf`, worker
`scripts/smoke/cache`).

| `celld dev` with `CELLD_CACHE_MB=8`, `CELLD_CF_COUNTRY_HEADER=cf-ipcountry` | 0.6.3-fc.8 | this branch |
| --- | --- | --- |
| put with `max-age=60`, then match | `miss` | `200 HIT body at ...` |
| `request.cf` with `cf-ipcountry: DE` | `{}` | `{"country":"DE"}` |
| match after `max-age=2` ran out | | `miss` |
| match with `If-None-Match: "v1"` | | `304` |

### 0.6.3-fc.10

Based on 0.6.3-fc.9. No lease timing, takeover rule, bucket format or peer
protocol change, so a fleet rolls from fc.9 node by node, and back.

#### Recovery of a log without fleet acknowledgements waited for a lost site

**What was seen.** A three-site fleet on fc.9 (six nodes, two per site,
20 s lease, Ceph RGW) lost its London site for 120 s. The bucket stalled
with it, so the four other nodes fenced and restarted too. Two survivors
recovered their own logs within 0.6 s, each sealed by a complete follower
(`members_outstanding=1`). Four recoveries spent 10 s on their followers
(`members_ms=10047` to `10124`, `members_outstanding=0`): node-a and
node-b, the lost nodes, recovered by the ams nodes, and fra-a and fra-b,
which recovered their own predecessors and whose two followers were both
in London. Requests for a cell whose owner was among them waited
(`route_wait_slow reason=recovering_owner_log`) until the seal. The same
happened at two earlier fleet restarts and at an ams-fra link cut: 11
recoveries in 90 minutes took about 10 s, and each one had `entries=0`
and `bundles_read=0`. Every recovery of a log that had written something
spent under 0.5 s on its followers.

**What happened.** None of the slow logs had credited a fleet
acknowledgement in its current epoch: their owners wrote nothing since
they opened it, which on this fleet is any node that holds no written
cell. A follower adopts a fragment only with the first append that
carries data, so the follower that answered held no fragment of that
epoch (`MemberEvidence::Absent`), and the one in London did not answer.
For such a log `log_tier::recovery_verdict` is Seal whatever the
followers answer, but `log_tier::recovery_verdict_early`
(`crates/logic/log_tier.rs`) decided early only on a complete follower,
so `NodeLogManager::recover_serial` (`crates/celld/node_log.rs`) waited
out the 10 s peer request timeout of the silent follower and then sealed
with nothing from either. fc.9 kept that wait on purpose, to fold the
followers' unacknowledged frames; no guarantee covers those.

**The patch.** `recovery_verdict_early` returns Seal at once for an epoch
without fleet acknowledgements, so recovery asks no follower and goes on
to the bucket. This is the outcome fc.9 reached after the wait. It is
safe because every write acknowledged in such an epoch has a bucket
proof, and because a fleet acknowledgement needs the epoch's marker in
the lease record first (`LiveLogTransitions::activate`): recovery moved
that record with its claim, so the dead node's write of the marker
fails. The marker is read after the claim, so it is final. A log that
may have fleet acknowledgements keeps the fc.8 and fc.9 rules: a
complete follower seals early, and otherwise every follower must answer.
The recovery line adds `fleet_acks`.

**Verify.** `cargo test -p celld-logic --test log_recovery` (the early
verdict still equals the full verdict for every ensemble and order of
answers) and `cargo test -p celld --lib member_gather` (no follower is
asked). `scripts/fleet-test.sh siteloss` adds lon-a2, which owns four
cells that clients only read, from a session that restarted with
`POST /shutdown?handoff=preserve` after it wrote them, and the other site
now reaches the lon nodes through relays that hold every connection
silent from the cut on: a recovery request to a paused process alone
failed at once in this test, so the silent follower cost nothing and the
test missed the wait. On 0.6.3-fc.9 the recovery of lon-a2's log spent
10.01 s on its followers and its cells answered 22.3 s after the cut;
with the patch it spent 0 ms, it reported `fleet_acks=false`, and the
cells answered after 12.3 s, the 12 s lease expiry. lon-a1's recovery
(`fleet_acks=true`) sealed on its complete follower in 46 and 37 ms. No value was acknowledged twice, and every read of a lon-a2 cell
returned its acknowledged value. `mesh` (86 checks), `coldstart` and `outage` pass;
in `outage` the first node's recovery (`fleet_acks=true`) still refuses
while both followers are down and seals once one answers.

#### Not changed

- An ensemble with both followers in one other region, which fra-a and
  fra-b had for three minutes after the restart because the ams nodes
  were not up yet when they opened their logs, keeps them while it is
  healthy: `maintain` re-selects only a degraded or narrow ensemble, or
  one without a follower outside the region. The spread rule holds: each
  acknowledged write has a copy outside the owner's region. But the loss
  of that one region leaves no follower that can answer, so if the owner
  restarts meanwhile with fleet acknowledgements in its epoch, its
  recovery waits until that region returns (the fc.8 rule). A re-spread
  to followers in two different regions would remove that wait at the
  cost of an epoch change; it is not done here.
- A member of a lost region stays `Unknown` however clear the loss looks.

### 0.6.3-fc.9

Based on 0.6.3-fc.8. No lease timing, takeover rule, bucket format or peer
protocol change, so a fleet rolls from fc.8 node by node, and back.

#### Recovery waited 10 s for a follower on a lost site

**What was seen.** A three-site fleet with a 12 s lease lost a site of two
nodes. The survivors recovered each lost node's log with `members_ms=10122`
and `members_ms=10099`: about 10 s of each pass went to the followers.
Requests for the lost nodes' cells waited
(`route_wait_slow reason=recovering_owner_log`) through all of it; the
longest took about 23 s.

**What happened.** Each lost log had one follower on the lost site, whose
connection hung, and one on a surviving site, which returned its complete
retained range. Recovery (`NodeLogManager::recover_serial`,
`crates/celld/node_log.rs`) sealed and read the followers one after the
other, so the silent one held the pass for the whole peer request timeout
(10 s), although the complete follower alone decides the seal
(`log_tier::recovery_verdict`: write-all puts every acknowledged write on
it).

**The patch.** Recovery seals and reads every follower at once (at most
eight) and goes on as soon as `log_tier::recovery_verdict_early`
(`crates/logic/log_tier.rs`) decides: a complete follower seals whatever
the others would answer, and without one every follower must answer, so
the rules of fc.8 are unchanged. The checks that make a follower complete
are the same: its fragment epoch, its retained range, and a tail that
covers the sealed range. The tails of the complete follower and of the
followers that answered before it fold in ensemble order; the other
requests are cancelled, and a late answer never reaches the pass. The
claim heartbeat keeps beating while a pass without a complete follower
waits. The recovery log line adds `members_outstanding`. The per-request
timeout stays 10 s; `docs/guarantees.md` says why a shorter connect
timeout is safe but not taken.

**Verify.** `cargo test -p celld-logic --test log_recovery` checks that an
early verdict equals the full verdict for every ensemble of up to four
members and every order of answers; `cargo test -p celld --lib
member_gather` checks the gather. `scripts/fleet-test.sh siteloss` (new)
pauses one region of four nodes with a 12 s lease. On 0.6.3-fc.8 both
recoveries spent 10.03 s on the followers and sealed 18.6 s after the cut;
the lost region's counters answered a fresh request after 18.7 s. With the
patch they spent 21 and 24 ms, sealed after 8.6 s, and the counters
answered after 9.2 s, the lease expiry plus the restore. No value was
acknowledged twice in either run. `mesh` (86 checks), `coldstart` and
`outage` pass; in `outage` the first node's recovery still refuses while
both followers are down and seals once one of them answers. A first
`coldstart` run stopped in round 3 when one node exited at start because
versitygw 1.8.0 rejected the storage-contract probe's conditional create,
before any recovery ran; that flake predates this change, and the rerun
passed.

### 0.6.3-fc.8

Based on 0.6.3-fc.7. No lease timing, takeover rule, bucket format or peer
protocol change.

#### Recovery declared a loss over followers that had not started yet

**What was seen.** A six-node fleet on Ceph RGW across three sites lost a
site; the bucket stalled for 16 s, so the other four nodes acknowledged on
followers only and then fenced. They ran without a restart policy and stayed
down. When the lost site returned 60 s later its nodes served the counters
from the bucket: 12 of 24 counters handed out 16 to 528 values a second time.

**What happened.** Node-log recovery
(`NodeLogManager::recover_serial`, `crates/celld/node_log.rs`) counted an
ensemble member as gone when it did not answer and its lease had expired
more than `max(3 x CELLD_TTL_MS, 20 s)` ago. With every member counted gone
and no complete witness, it wrote `log/<session>.e<epoch>.loss.json`,
sealed the log and restored the cells without the writes the members' disks
held. The followers were down, not gone. The same rule fires with a
restarting supervisor after any outage longer than the grace: the first
node to start recovers its predecessor's log while its followers have not
started yet. `scripts/fleet-test.sh outage` (new) shows it on 0.6.3-fc.7:
the first node declared the loss and 54 values were acknowledged twice;
with an 8 s outage the same build passes.

**The patch.** Only an answer settles a member's fate. A member without a
lease record or without an answer is `Unknown` however old its lease, and
recovery waits (`log_tier::recovery_verdict`, `crates/logic/log_tier.rs`).
A loss is declared only when every member answered that it does not hold
the fragment. `docs/guarantees.md` names the two ways to give up on a
follower that will not come back.

**Verify.** `scripts/fleet-test.sh outage`: the first node fails one
recovery attempt, then recovers 440 entries from the followers that started
3 s later; no value acknowledged twice. `cargo test -p celld-logic --test
log_recovery` pins the verdict.

### 0.6.3-fc.7

Based on 0.6.3-fc.6. No lease timing, takeover rule, bucket format or peer
protocol change, so a fleet rolls from fc.6 node by node, and back.

#### Two nodes won one epoch on versitygw

**What was seen.** After a stop and start of every node of a firecell fleet
on its bundled versitygw bucket, two nodes served one counter Durable
Object for seconds: values were acknowledged twice, so acknowledged
increments were lost, and once the two sites kept reading different
counts. Both nodes logged `restored remote replica` for the cell with the
same `from` and `to` epoch.

**What happened.** A read of the bucket was not atomic. A GET of `cells/<cell>/own.json` that
overlaps a PUT of it returns the new ETag with the old body (versitygw
1.8.0, posix backend; measured with a writer and three readers on one key:
18,279 of 39,739 reads torn). A claim reads the record, takes the next
epoch from the body and guards its write with the ETag. The trace of one
failure, cell record `{"node":"","epoch":2}`:

1. waw-a and waw-b read the record (ETag `24e3…`, the MD5 of that body).
2. waw-a writes `{"node":"waw-a","epoch":3}` guarded by `24e3…`.
3. waw-b's write, guarded by `24e3…`, is rejected; the core reads again at
   once, while waw-a's PUT is still in flight, and gets the old body with
   the ETag `7fda…`, the MD5 of waw-a's record.
4. waw-a's write completes: applied. It restores epoch 3.
5. waw-b writes `{"node":"waw-b","epoch":3}` guarded by `7fda…`: applied,
   over waw-a's record. It restores epoch 3 from the same chain.

Both own epoch 3 and acknowledge on fleet proofs, which read no record: the
claim from an unowned record sealed no prior session, so nothing fenced
waw-a. A rejection followed by an immediate read lands in the tear almost
every time, so any claim race on one record can end this way: a full stop
and start (the last node publishes its cells as unowned and every node
claims them for the same requests), a crash or a partition (every node with
demand takes over at the same lease deadline), and narrowly a handoff
(between the release and the adoption).

The decision core is correct for its input: the TLA+ specification and the
simulator grant a linearizable store, and this read is not linearizable.
Upstream v0.6.3 shows it the same way; no fork patch caused it. The fork's
fast restarts (fc.1) and a supervisor that releases held requests in one
burst make the claims of a full restart concurrent.

**The patch.** `Bucket::get` (`crates/celld/bucket.rs`) checks the body
against its ETag where ETags are content MD5s (S3 single-part uploads
without SSE-KMS, R2, MinIO, versitygw). It learns that from its own writes,
or from one object under `probe/` the first time a read disagrees. A torn
read is read again, 5 ms doubling to 200 ms, for at most 10 s, then fails
like any failed read; the first one logs `bucket_read_torn` once per
client. Every read that guards a conditional write goes through it:
ownership records, node leases with their folded logs, node-log records,
the drain token, the deployment pointer. A store with opaque ETags (Azure,
S3 with SSE-KMS, GCS generations) is read as before.

**Not changed.** The claim, the takeover interlock, the acknowledgement
rule and the CAS itself. A read costs one MD5 of a body below 1 MiB.

**Limits.** A store that tears reads and has opaque ETags is not detected.
`docs/guarantees.md` now names atomic reads as a bucket requirement.

**Verify.** `scripts/fleet-test.sh coldstart` (new): 0.6.3-fc.6 had a
value acknowledged twice in 2 of 5 restarts, this release in 0 of 5. A
harness with the same layout and more shapes (four nodes, two regions,
versitygw 1.8.0, 48 clients on 24 counters, `CELLD_TTL_MS=10000`,
`CELLD_RECOVER_OWN_LEASE=1`, TLS for cross-region peers unless noted)
counted the restarts with a value acknowledged twice:

| Shape | Release | Restarts with a value acknowledged twice |
| --- | --- | --- |
| all stop (`/shutdown`), all start at once, clients return together | 0.6.3 (one region, no peer listener) | 5 of 12 |
| the same | 0.6.3-fc.1 (one region, no peer listener) | 5 of 9 |
| the same | 0.6.3-fc.5 | 3 of 3 |
| the same | 0.6.3-fc.6 | 15 of 33 |
| the same, 6 s drain before each stop | 0.6.3-fc.6 | 12 of 21 |
| the same, start 15 s after the last stop (every lease expired) | 0.6.3-fc.6 | 3 of 6 |
| the same, `CELLD_TTL_MS=4000` | 0.6.3-fc.6 | 1 of 3 |
| the same, `CELLD_PEER_TLS=all` | 0.6.3-fc.6 | 3 of 6 |
| the same, one region, no peer listener | 0.6.3-fc.6 | 2 of 6 |
| the same, `CELLD_RECOVER_OWN_LEASE=0` | 0.6.3-fc.6 | 0 of 3 |
| all stop with SIGKILL, all start at once | 0.6.3-fc.6 | 0 of 6 |
| all stop, started 1 s apart, clients follow each node's health | 0.6.3-fc.6 | 0 of 93 |
| one node SIGKILL, back after 12 s, the others serve | 0.6.3-fc.6 | 4 of 12 |
| rolling restart, one node at a time | 0.6.3-fc.6 | 0 of 6 |
| all stop, all start at once, with and without the drain | this release | 0 of 100 |
| one node SIGKILL, back after 12 s | this release | 0 of 12 |

In each run of the last two shapes, this release logged
`bucket_read_torn` 7 to 24 times (once per node process) and read again.
`scripts/fleet-test.sh mesh` (86 of 86 checks), `upgrade` (16 of 16, from
0.6.3 and 0.6.3-fc.1), `ops` (80 of 80, with 0.6.3-fc.5 as the previous
release), `scripts/smoke.sh` with the upgrade and rollback check, `cargo
test` and clippy on Rust 1.100.0 pass. The unit test
`bucket::torn_read_tests::a_torn_read_does_not_win_a_claimed_epoch` plays
the interleaving above against a store that tears reads; without the check
node b claims epoch 3 over node a. A SIGKILL leaves the records
naming the old processes, which come back under the same names, so no two
nodes claim one record; staggered starts spread the claims out. Neither is
a protection, only a narrower window.

### 0.6.3-fc.6

Based on 0.6.3-fc.5. No lease timing, takeover rule or peer protocol
version changes, so a fleet rolls from fc.5 node by node, and back. The
bucket gains one optional member in `deploy/current.json` (`canary`),
which an older node ignores.

#### Nothing told an operator what ran besides HTTP

**What was missing.** A node reported its cells in `/state` and nothing
else. Whether a cron trigger ran, how deep a queue was, which workflow
instances were stuck and which node owned a Durable Object could only be
read from application logs or from the bucket by hand. `celld queue info`
existed, with three numbers.

**The patch.** `/introspect/` on the internal listener
(`crates/celld/main/introspect.rs`, `crates/celld/introspect.rs`); the
routes and their fields are in `README.md`, "See what the fleet runs
besides HTTP".

- **Cron triggers.** The cron cell records each run (occurrence, start,
  duration, outcome, error, attempt, node) and keeps the last 50 in its
  storage: one write for each occurrence, after the handlers. It answers
  `info` with the next run of each expression and `trigger` runs one
  expression's handler at once, serialized with a running occurrence. The
  cell left the unauthenticated `/do/` route, because it can now run user
  code on request.
- **Queues.** `info` with `detail: true` adds the waiting, delayed,
  in-flight and moving messages and the consumer settings, and five
  counters kept in the queue's meta table in the transaction of the row
  change they count: `delivered`, `acked`, `retried`, `deadLettered`,
  `dropped`. The in-flight read uses the lease index.
- **Workflows.** A step record carries `startedMs` and `endedMs`. The
  workflow cell answers `describe` with the instance and one page of its
  steps, and takes `pause`, `resume`, `restart` and `terminate` as operator
  calls. Each workflow has one more cell of its class, named
  `.index/<workflow>`, with one row for each instance. An instance reports
  its status there at the end of each run of its alarm and of each call
  that can change it, one report at a time and each read from the ledger
  when it is sent, and only when the status differs from the last one it
  reported. A run longer than one second is reported as `running`
  meanwhile. `create()` does not report: the alarm it arms does. The
  report waits at most 2 s and never fails the instance.
- **Durable Objects.** Classes come from the deployment, instances from a
  paged listing of `cells/<Class>:` in the bucket with one ownership record
  read for each row, and the alarm, last activity, state and file size
  from the core of the node that holds the instance (`State::cell_view`,
  read-only).

A read answers for the fleet when one cell owns the state or it comes from
the bucket (`"scope": "fleet"`), and for the node otherwise. A page makes
at most `limit` cell calls or bucket reads, 16 at a time, each with a 5 s
deadline. A `GET` is unauthenticated like `/state` and returns no message
body, workflow parameter or step result. A `POST` needs the fleet HMAC of
`/runtime/` and `write=1`.

**Not changed.** The steps a queue, a workflow or a cron trigger takes are
the same; the additions are counters and records beside them. A queue
that an fc.5 node owns answers `info` without the new members, an fc.5
workflow cell and cron cell do not answer the new calls, and the routes
report that as `error` on the entry. Records written by fc.6 are ignored
by fc.5.

**Limits.** The workflow index is eventually consistent: an instance
created before fc.6 appears when it next runs, and a report lost with a
node is sent again then. The instance count of a class reads at most
10,000 keys and is cached for 30 s. `storage.bytes` of one instance counts
only what reached the instance's own prefix in the bucket; the owner's
`storageBytes` is the size on its disk.

#### A deployment was all or nothing

**What was missing.** `celld deploy` moved every request and every Durable
Object to the new version within one poll interval. The pointer had a
`rollout.percent` member that nothing read.

**The design.** The pointer names the stable version and, in an optional
`canary` member, a second deployment of the same script with its share
(`README.md`, "Deploy to a share of the traffic"). The smallest mechanism
that is sound:

- **One split, derived everywhere.** `celld_logic::rollout` hashes a key
  with the canary's version id to one of 10,000 buckets (FNV-1a and the
  SplitMix64 finalizer; the crate has no dependencies). A bucket below the
  share runs the canary. The function has no other input, so every node
  that read the pointer agrees, a key keeps its version across nodes and
  restarts, and a growing share only adds keys.
- **Requests.** `handle_ingress` picks the generation for a request once
  (override header, sticky key, or a draw) and serves its assets and its
  Worker from it.
- **Durable Objects.** A node holds a second generation beside the current
  one (`Generations::canary`). `start_cell` places a cell on the generation
  its scope hashes to. The decision core gets the split with
  `Event::GenerationChanged` and its swap pump moves a resident cell when
  `cell.generation` is not the generation the cell belongs on, by the
  rules and with the code that move a cell at a deployment. The shell and
  the core call the same function with the same split.
- **Shared cells.** D1, KV, queue and cron cells are one cell for both
  versions and run the stable one. A queue's consumer attachment keeps
  naming the stable deployment, so the canary's graph is loaded without
  the attachment check (`DeploymentGraph::load_canary`).
- **Moves.** `set`, `promote` and `abort` are one conditional write of the
  pointer each (`crates/celld/rollout.rs`). A promotion also writes the
  queue attachments and the script's named pointer first, in the order a
  deploy uses, and the node that served the canary makes its generation
  the current one without building it again.

**The invariants.** The lease, epoch, takeover and acknowledgement code is
unchanged. A cell that changes version stops and starts its runtime at the
epoch it holds, on the open database, as a deployment swap does: no
ownership record is read or written (asserted in
`crates/logic/tests/rollout.rs`). One writer per epoch holds because the
owner of a cell did not change; which version the owner runs is not part
of ownership. No acknowledged write is lost because the swap happens at
the safe point the deployment swap uses, behind the same output gate.

**Limits.** Stated in the README section: shared storage and D1
migrations, no canary for `queue()`, `scheduled()` and `containers`, every
node on fc.6, counters for public requests only. Two more:

- A node holds two built generations during a canary: two sets of warm
  stateless isolates.
- While nodes read the pointer at different moments (one poll interval),
  a key or an instance can be served by the old split on one node and the
  new one on another, as two versions overlap during any deployment.

**New settings and fields.** No environment variable. `celld deploy
--canary PERCENT`, `celld deployment status|canary|promote|abort`,
`GET /deployment`, `POST /deployment/canary|promote|abort`,
`POST /reload?soft=1` (look at the pointer now, rebuild nothing that did
not change), the request headers `x-celld-version` and `x-celld-version-key`, `deployment.canary`
in `/state`, `canary` and `canaryError` in the answer of `POST /reload`.
New log events: `deployment_canary_started`, `deployment_canary_share`,
`deployment_canary_promoted`, `deployment_canary_ended`,
`deployment_canary_failed`, `deployment_step`, `introspect_action`.

#### A node without a deployment answered nobody

**What was seen.** A node started before the first `celld deploy`. Health
checks against it hung until their client gave up, connections piled up
(754 unaccepted on a Linux host within minutes; on macOS the kernel reset
new connections once 128 waited), and `POST /shutdown` on the internal
listener timed out during a drain.

**What happened.** The node binds its public and its internal listener
early, then waits for `deploy/current.json`, and the accept loops start
after that wait. Until a deployment existed, every connection to either
listener stayed in the kernel's listen queue. The same on upstream v0.6.3
and on 0.6.3-fc.5: 3 s without an answer on `/.well-known/celld/health`,
on `/state` and on `POST /shutdown`, in each case until the client's
timeout.

**The patch.** `crates/celld/main/standby.rs` serves both listeners while
the wait lasts. The health path answers `503` with
`{"ok":false,"reason":"no_deployment"}`, every other public path `503` with
`Retry-After: 2`, each with `x-celld-state: no-deployment`. On the internal
listener `POST /shutdown` answers `200` and ends the process with exit code
0 (the node has no lease and no cell, so there is nothing to hand off),
`/log-level` works, `/state` answers `503` with `"awaiting_deployment":
true`. Every answer closes its connection, so none of them lives into
normal operation. At most 1024 connections are served at a time.

**Not changed.** The wait itself, and what the node does when the
deployment arrives: it serves it without a restart. A node that finds a
deployment when it starts does not answer early: the connections that
arrive while it builds wait in the listen queue and are served by the
deployment, which is what lets a restart under load answer every request. SIGTERM ends a waiting
node at once, as before. The peer listener is not served during the wait;
no peer dials a node without a lease.

**Verify.** `scripts/smoke.sh` starts a node on an empty local store and
checks the four answers and the exit code. `scripts/fleet-test.sh ops`
starts a node against an empty bucket: the health path answered 601 ms
after the process started, 600 connections opened at once were all
answered `503`, `POST /shutdown` on a second waiting node was answered and
the process exited with code 0 107 ms later, and the first node served
the deployment 3.3 s after its start, in the same process. The first
version of the patch answered too early: a node that restarts with a
deployment present read the pointer for a few milliseconds and told the
requests that arrived then that it had no deployment. The `mesh` restart
check caught it (72 of its requests got that `503`), and the node now
answers early only after it has found no deployment.

#### `cloudflare:email` threw at construction

The module was a stub, so `new EmailMessage(from, to, raw)` threw before a
platform's mail binding saw the message. It exports Cloudflare's class
now: read-only `from`, `to` and `raw` (a string or a `ReadableStream`).
celld sends no mail. The smoke self-test imports the module and
constructs a message.

#### Verify

`cargo clippy --profile lab --all-targets -- -D warnings` is clean, and
`cargo test --profile lab` runs 103 tests: 16 in
`crates/logic/tests/rollout.rs` (the share of 100,000 keys of four shapes
is within 0.5 points of 1%, 10%, 50% and 90%; a growing share only adds
keys; a canary moves exactly the cells the split assigns to it, with no
ownership effect; an abort and a promotion move the others), four for the
counters and the pointer in `crates/celld/rollout.rs`, and four for the
version and key headers in `crates/celld/main/deployment.rs`.

`scripts/smoke.sh` with the 0.6.3-fc.5 binary as the previous release
passes, with the upgrade and the rollback of a Durable Object and a D1
database. `scripts/fleet-test.sh mesh` passes its 86 checks (74,368
requests in the 20 s in which every node restarts three times, none
failed) and `upgrade` its 16.

`scripts/fleet-test.sh ops` (three nodes, a local S3 server, 80 checks):

| step | result |
| --- | --- |
| cron | both triggers with their next run; a manual run of each (one fails, with its message); the scheduled run on the minute with its duration and node; an unsigned action `401`, one without `write=1` `403`, `/do/.cron:<script>` `403` |
| queue | 5 jobs acknowledged, 2 retried once and dead-lettered, 1 delayed: `delivered` 9, `acked` 5, `retried` 2, `deadLettered` 2, backlog 1, dead-letter queue 2; pause keeps 3 new messages, resume delivers them; redrive 1, purge 2 |
| workflow | four instances: `complete` 1, `waiting` 2, `errored` 1; the filter by status and the paging; the failed step with its error and times; pause, resume, terminate, restart, each followed by the index |
| Durable Objects | 25 instances counted from the bucket; the nodes' own counts add up to 25; three pages of 10 list each once with its owner; the owner reports state, size, last activity and the one alarm |
| canary at 10% | 10.00% of 3000 keys, each key the same on three nodes; 33 of 359 objects in memory (9.2%); 600 asset requests, each the asset of its key's version; 10.73% of 1500 `X-Forwarded-For` addresses; 9.87% of 3000 requests without a key |
| every node restarts | no request failed; 0 of 3000 keys and 0 of 324 objects changed version |
| 50% | 50.67% of the keys; none of the 300 keys of the first tenth left the canary; 164 of 326 objects (50.3%) |
| promotion | every key and object on the promoted version; the queue's consumer attachment and the script's pointer moved; no node holds the old version |
| a second canary at 20% | 19.17% of the keys, 54 of them also in the first tenth of the first canary; an fc.5 node that joins serves the stable version to 300 of 300 keys; `celld deployment abort` moves every key and object back |
| a canary whose module throws at load | every node reports `canaryError`, the stable version serves 3000 of 3000 keys, the abort clears it |
| the whole gradual deployment | 1643 requests of the load, none failed; 1482 acknowledged Durable Object writes and 161 D1 writes read back, none missing |

The shares are the same in every run: they depend only on the keys and on
the canary's version id.

Not covered by a test: a canary of a deployment with service bindings or
containers, WebSockets held across a move of the share (the move uses the
deployment swap, which `mesh` and the fc.1 lifecycle tests cover for a
deployment), the Managed Control Plane mode, and GCS and Azure listings.
The `mesh` check "a2 stops; the socket it relayed closes with 1012 and no
message is lost" failed in one of six runs on this build and in one of six
on 0.6.3-fc.5: the last two to eight messages a client sent through a
relaying node that stopped, none of them acknowledged, were not stored.
This release does not change that path.

### 0.6.3-fc.5

Based on 0.6.3-fc.4. No lease timing, takeover rule, bucket format or peer
protocol version changes, so a fleet rolls from fc.4 node by node.

#### A request that awaited another request's promise was never answered

**What was seen.** A fleet of four nodes in two datacenters restarted node
by node within six seconds, under load. Of 69,026 requests none failed, but
two got no answer before their client gave up after 20 seconds. Each had
waited for its node to restart and was then handed to the new process. The
new process logged one line, when the client hung up:
`http_connection_failures cause="incomplete_message" surface="public"`.
None of the waits that 0.6.3-fc.4 names was involved, and a second request
of the same kind was answered at once.

**What happened.** The requests of one Worker isolate interleave: while one
awaits, another runs. The application kept a lazy initialization in a module
variable, as many do:

```js
let ready = null;
function ensureSchema(env) {
  ready ??= env.DB.prepare("CREATE TABLE IF NOT EXISTS ...").run();
  return ready;
}
```

The first request of a new isolate creates the promise. Every request that
arrives before it settles awaits the same promise. When it settles, V8 runs
the continuations of all of them in one microtask checkpoint, inside the
turn of the request that created it. celld gave every operation that a
turn started to the request that owned the turn. So the next D1 query, RPC,
`fetch` or timer of a waiting request belonged to the creator, and celld
cancelled it when the creator answered. The waiting request then had no
operation outstanding and nothing could wake it. Its driver looked in every
10 ms until `CELLD_HANDLER_BUDGET_S`, 300 seconds, and logged nothing.

A new process after a restart is where this shows: the proxy in front of
the node holds requests while the node restarts and sends them together,
onto one new isolate. It is not specific to a fleet or to a restart. One
node of upstream v0.6.3 does it with two requests
(`scripts/smoke/shared`), and so does 0.6.3-fc.1. 0.6.3-fc.4 did not make
it worse. Upstream had already solved the same problem for Durable Object
events, which carry a token in V8's continuation data that names their
`IoContext`; `adopt()` hands an operation to the event whose continuation
started it. A Worker fetch, an entrypoint RPC and a queue batch carried no
token.

**The patch.**

- A Worker fetch, an entrypoint RPC and a queue batch carry the token
  (`IoContext::tracked_with_options`, `begin`, `begin_entrypoint_rpc`,
  `begin_queue`, `turn_begin` in `crates/celld/js.rs`). An operation that
  the continuation of a request starts inside another request's turn goes
  to its own request, and `waitUntil`, the subrequest count and the tail
  log of such a continuation go to its own request too.
- The promise still depends on the request that created it. When that
  request is cancelled (its client hung up) or ends before the promise
  settles, nothing answers a request that awaits it, nor any later request
  that awaits the same module variable. Such a request is now named and
  bounded: `handler_wait_slow` after one second, with the method, the path
  and the isolate; after `CELLD_HANDLER_IDLE_MS` (default: the operation
  deadline) it fails with a 500 that names the variable, logs
  `handler_wait_expired`, and the isolate takes no new request, so the next
  request evaluates the module again. Cloudflare ends a request in this
  state as hung at once; celld cannot, because another request can still
  settle the promise.
- An application should keep the settled value in the module variable, not
  the pending promise.

**Not changed.** A Durable Object event that waits for another event of its
object: that is by design, and `CELLD_HANDLER_BUDGET_S` bounds it. The
handler budget itself.

**Verify.** One node, one isolate. A request creates the shared promise and
answers 300 ms later. A second request awaits the promise and then starts
one more operation of 500 ms.

| the second request, then | 0.6.3-fc.4 | this release |
| --- | --- | --- |
| nothing | answered | answered |
| a timer, an RPC, a Durable Object fetch, a D1 query, a KV get | no answer | answered |

v0.6.3 and 0.6.3-fc.1 give no answer either, for the timer and for the RPC,
the two cases tried there.

The first request's client hangs up before the promise settles; later
requests await the promise (`CELLD_HANDLER_IDLE_MS=3000`):

| | 0.6.3-fc.4 | this release |
| --- | --- | --- |
| each later request that awaits the promise | no answer | the first fails after 3.0 s with the reason |
| the request after that | no answer | answered by a new isolate |

Four nodes in two regions, TLS between the regions with 12 ms each way,
`CELLD_TTL_MS=4000`, `CELLD_RECOVER_OWN_LEASE=1`. A Worker shaped like the
application (the schema promise, a D1 read, an RPC to a Durable Object with
four WebSocket editors and an alarm that writes D1), twelve request loops
that wait while their node refuses connections, and a restart of all four
nodes in sequence, the next one when the previous one is healthy:

| restart of all four nodes | 0.6.3-fc.4 | this release |
| --- | --- | --- |
| restarts of the whole fleet | 12 | 25 |
| requests | 118,910 | 174,406 |
| attempts that a node accepted and had not answered after 5 s | 13 | 0 |
| WebSocket upgrades not answered after 15 s | 12 | 0 |
| slowest answer of a node | no answer in 20 s | 1.5 s |
| longest WebSocket reconnect gap | 20.4 s | 2.2 s |

A second run of 25 restarts with 25 ms of bucket latency, a random pause of
up to 0.8 s between the nodes and a rotating order: 218,565 requests, none
failed, slowest answer 2.3 s. With a Worker that shares no promise,
0.6.3-fc.4 did not stall in 80 restarts of the fleet: the application
pattern is the trigger.

`scripts/smoke.sh` (`shared`) runs the single-node cases in CI.
`scripts/fleet-test.sh mesh` (`restart`) restarts the four nodes three
times under 24 request loops against a Worker with a lazy promise and
requires that no request waits 5 seconds for a node that accepted it:
0.6.3-fc.4 fails it with 16 such requests, this release answers 73,000 to
74,000 requests in each of five runs, the slowest in 0.7 to 0.9 s.

#### Waits that logged nothing

A request that a node accepted can no longer wait in silence. Each of these
logs one warning while the request still waits, and counts in `/state`
under `waits`:

| event | counter | the wait |
| --- | --- | --- |
| `handler_wait_slow`, `handler_wait_expired` | `handler_idle_over_1s`, `handler_idle_expired` | A Worker request with no operation of its own outstanding, see above |
| `output_gate_slow`, `output_gate_ended` | `gate_over_1s` | An answer held more than a second for the durability proof of a write on its cell. The core already ends this wait at the operation deadline |
| `remote_owner_wait_slow` | `owner_wait_over_1s` | A forwarded call that spent more than a second between attempts: the owner record still names a peer that refused the call, or placement candidates refuse the cell. `remote_route_retry` logged the first refusal only |
| `peer_answer_slow` with `phase="body"` | `owner_answer_over_1s` | The body of an RPC answer whose head arrived |
| `public_request_slow`, `public_request_ended` | `public_over_deadline` | A public request without a response head after `CELLD_OPERATION_DEADLINE_MS`, with its method and path, whatever holds it. A handler that takes this long by design logs it too |

The retry of a placement candidate that refuses a cell had no bound; it
ends at the operation deadline now, as every other retry of a forwarded
call does.

#### Known, not changed

In the restart runs above, a few requests failed with `D1_ERROR: remote RPC
transport failed` (13 of 174,406 on this release; 26 of 288,068 on
0.6.3-fc.4 with a Worker that shares no promise). Each was the first D1
write of a new process (`CREATE TABLE IF NOT EXISTS`), forwarded to the
owner of the database in the 60 ms in which that owner, told to stop at
this moment, handed its cells off and exited. The new process had no tunnel
to the owner yet. The tunnel was established while the owner finished, the
call was written into it, and the owner exited without an answer. The
caller cannot know whether the write ran, so it is not sent again and the
application gets the error. A read is sent again and succeeds. A stopping
node serves its tunnels until it exits, and it does not wait for a call
that is on its way into one. A patch would keep the tunnel service for a
moment after the handoff and answer each call as not routed.

Until then, the supervisor of a rolling restart avoids it: with a pause of
0.5 s between the moment a node reports healthy and the stop of the next
node, no request failed in 15 restarts of the fleet (123,851 requests),
against 13 in 25 restarts without the pause.

#### New settings and fields

| variable | default | effect |
| --- | --- | --- |
| `CELLD_HANDLER_IDLE_MS` | `CELLD_OPERATION_DEADLINE_MS` (15000) | How long a Worker request may wait with no operation of its own outstanding. Then it fails, and its isolate is replaced. `0`: only `CELLD_HANDLER_BUDGET_S` ends the wait |

`/state` `waits` gains `handler_idle_over_1s`, `handler_idle_expired`,
`gate_over_1s`, `owner_wait_over_1s` and `public_over_deadline`. New log
events: `handler_wait_slow`, `handler_wait_expired`, `output_gate_slow`,
`output_gate_ended`, `remote_owner_wait_slow`, `public_request_slow`,
`public_request_ended`.
Based on 0.6.3-fc.4.

#### Log levels could only change with a restart

**What happened.** The log filter was read from `RUST_LOG` once, when the
process installed its subscriber. An operator who needed the debug events
of a node had to restart it, and the restart moved the cells whose
behaviour the operator wanted to see. A Worker's `console.*` calls were a
second problem: every call is an INFO event of the target `cell_console`,
so no filter could keep `console.error` and drop `console.log`, and the
line of `console.debug` was the same as the line of `console.log`.

**The patch.**

- The subscriber holds its filter in a reload layer.
  `POST /log-level` on the internal listener takes
  `{"filter": "...", "console": "..."}` and replaces one or both settings
  of the running process. `GET /log-level` reports them. Both values are
  checked before either applies, and a bad one answers `400`. An empty
  filter is refused, because it would silence the node without an error.
- `CELLD_CONSOLE_LEVEL` (`off`, `error`, `warn`, `info`, `debug`) is the
  console level at startup. A `console.*` call below it writes no line.
  The default is `debug`, which writes every call, as before. The check is
  one atomic load for each call.
- The line of `console.debug` starts with `DEBUG`, as the lines of
  `console.warn` and `console.error` start with `WARN` and `ERROR`.
- A change writes the INFO event `log_level_changed` with both settings.

`crates/celld/log_control.rs` holds the two settings. `README.md` has the
section "Change log levels on a running node".

**Not changed.** The console level gates the log line only. A tail Worker
and the telemetry log records receive every call as before. The peer
listener does not serve `/log-level`: it serves a fixed list of peer
routes, and an operator route is not on it. The route does not
authenticate the caller, like `/shutdown` and `/rebalance/pause` beside it.
Without `CELLD_CONSOLE_LEVEL` and without a call to the route, a node
writes the same lines as fc.4, except for the `DEBUG` prefix.

**Verify.** Two nodes, a Worker that calls `console.debug`, `.log`,
`.info`, `.warn` and `.error` in one request:

| step | result |
| --- | --- |
| start with `CELLD_CONSOLE_LEVEL=info`, send the request | four lines, none for `console.debug` |
| `POST /log-level` with `{"console":"debug"}`, send the request | five lines, the first is `INFO cell_console: DEBUG ...`; the process id is unchanged |
| `POST /log-level` with `{"console":"warn"}`, send the request | two lines, `WARN ...` and `ERROR ...` |
| `POST /log-level` with `{"filter":"debug"}` | `GET /log-level` reports `{"console":"warn","filter":"debug"}`, and DEBUG events of celld follow |
| `POST /log-level` with `{"filter":"celld=loud"}`, `{"console":"verbose"}`, `{}` | `400` each, with the reason; `GET /log-level` reports the earlier values |
| `PUT /log-level` | `405` |

The unit tests are in `crates/celld/log_control.rs`
(`cargo test -p celld --lib log_control`): the order of the console
levels, the level of each console method, the strict startup setting, the
gate at each level, and the filter check.

##### New settings

| variable | default | effect |
| --- | --- | --- |
| `CELLD_CONSOLE_LEVEL` | `debug` | Which `console.*` calls of a Worker write a log line: `off`, `error`, `warn`, `info`, `debug` |

### 0.6.3-fc.4

Based on 0.6.3-fc.3. Three request-lifecycle patches. None changes a lease
timing, a takeover rule, a bucket format or the peer protocol version, so a
fleet rolls from fc.3 node by node. The scenario scripts are not part of the
repository; the regression checks are, in `crates/logic/tests/` and in
`scripts/fleet-test.sh mesh` (sections `sockets`, `reads`, `tunnel`).

#### A WebSocket message that crossed the 1012 close was dropped

**What happened.** A shutdown handoff put a close frame into the output
queue of each socket and forgot the socket at once. Three things were lost
with it:

- A frame that the socket task had read and was still routing. The task
  stops reading when it has written the close frame, and it dropped the
  read with the frame in it. If the route answered first, the core no
  longer knew the socket, parked the frame for the successor, and the
  task failed it with `WebSocket owner moved off node`.
- Every frame in the socket's receive buffer. The loop that waits for the
  fleet drain token did not poll the socket tasks, so for that whole wait
  (10 ms on a local bucket, a bucket round trip or more elsewhere) no frame
  was read. The handoff then closed the socket with those frames unread.
- Every frame the client sent before the close frame reached it. Between
  two datacenters that is every frame of one network latency.

The client had sent all of them on an open socket. Nothing told it that
they went nowhere.

**The patch.**

- The close is the closing handshake of RFC 6455. The socket task writes
  the close frame and keeps reading. A client answers a close frame with its
  own, after everything it sent before, so each data frame that arrives
  until then was sent on an open socket, and the task delivers it. The
  client's close frame, the end of the stream, or
  `CELLD_SHUTDOWN_WS_LINGER_MS` (default 500, at most the request grace)
  ends the read. With `0` the task reads nothing after its close frame.
- The core asks for this close (`CancelCellActivity.graceful`) and keeps
  the cell resident until the shell reports each socket closed. A frame
  routed in between is running work, so the final durability proof covers
  what it wrote. When the request grace ends, the core cuts the sockets
  that still linger, as it cancels a handler.
- The task never ends the read while a frame is being routed.
- A node that only relays a socket and shuts down sends the client its
  close frame and then relays the client's frames up to the client's own
  close frame, which it keeps: the owner sees the end of the stream, as
  before. The client's direction of the relay is one future for the whole
  relay now, so the bytes between a read and a write are not dropped.
- The drain-token wait polls the socket tasks.

celld sends nothing after its close frame, so the object's answers to the
frames that crossed the close do not reach the client, and neither do the
answers that were still behind the output gate when the close was written.
The messages are stored. A client that counts acknowledgements must read the
state after it reconnects.

**Not changed.** A cell that hibernates when the handoff reaches it, and a
balancing move of a hibernated cell, still cut the sockets: a frame that
crosses that close is not read, because delivering it means waking the
object on a node that is giving it away. A cell that the handoff reaches
after the request grace is cut as well, as its handlers are cancelled.
`CELLD_SHUTDOWN_REQUEST_GRACE_MS=0` cuts every socket at once. A forced
deployment move still cuts the regular sockets it must close; a hibernatable
socket stays open across a deployment and loses nothing. No close handler
runs for a socket that a handoff closed, as before.

**Verify.** One client sends a message every 25 ms on a hibernatable
socket; its node gets SIGTERM after 2 s; the client reconnects through the
other node and reads what the object stored.

| single socket, SIGTERM | 0.6.3-fc.3 | this release |
| --- | --- | --- |
| runs | 50 | 60 |
| runs that lost a message sent on the open socket | 16 | 0 |
| messages sent on the open socket | 3,709 | 4,431 |
| stored, answer not received | 4 | 37 |

A rolling restart of two nodes under load (HTTP loops and three WebSocket
editors that send every 300 ms), nine runs on 0.6.3-fc.3 and ten on this
release:

| rolling restart | 0.6.3-fc.3 | this release |
| --- | --- | --- |
| editor messages sent | 3,517 | 3,873 |
| never answered and not stored | 16, in 7 of 9 runs | 0 |
| failed `lb` requests | 0 | 0 |
| WebSocket reconnect gap, quiet machine | 0.20 to 0.21 s | 0.21 to 0.25 s |
| each node exits after, quiet machine | 0.12 to 0.45 s | 0.34 to 0.46 s |

A cell with open sockets now leaves when their clients have answered the
close: 20 to 120 ms later in these runs, and at most the linger.

`scripts/fleet-test.sh mesh` (`sockets`) sends a message every 5 ms on a
socket connected to the owner and on one relayed from the other region,
stops the owner, then stops a relaying node, and requires each message sent
on an open socket to be stored: 181 + 181 + 178 sent, none lost.
`crates/logic/tests/lifecycle.rs` covers the core's rules and
`crates/logic/tests/websocket_scan.rs` the relay's frame scanner.

#### Calls to a cell in another region stalled

**What was seen.** On a fleet in two datacenters, a request for a Durable
Object owned in the other region sometimes got no answer. The proxy in
front sent it again after 5 seconds, and the second request was answered in
milliseconds. The node logged one line: the client had closed the
connection. It happened on first requests after a start, a few times in a
steady run, around a deployment and during a rolling restart.

Two causes were found on a local fleet. The first request after a start did
not stall there in 264 tries with 25 ms between the regions (slowest:
315 ms), so nothing here claims that case.

**A pooled tunnel whose path died without a reset.** A forwarded call goes
through a pooled tunnel, a TCP connection through whatever sits between the
sites. An ingress, a NAT or a firewall can forget an idle connection, or
lose it in a restart, without a reset to either side. The tunnel looks
open. A call written into it is never answered, and nothing bounded the
wait: the caller waited until its own client gave up. The next call found
no idle tunnel, opened one, and was answered at once. This matches every
part of the report: only forwarded calls stall, a second attempt is fast,
and the cases follow idle time, restarts and reconfigured ingresses. It is
a deduction from the symptoms and a local reproduction, not a capture from
the fleet.

- A tunnel that sat idle for 2 seconds is asked before it carries a call:
  a request with no cell scope, which the owner's tunnel service refuses
  from the request head without a dispatch. Every release answers it,
  v0.6.3 included. Silence for 500 ms drops the tunnel and every other idle
  tunnel to that peer, and the call goes to a new one. No application
  request has left the node, so this is safe for every call. A tunnel used
  in the last 2 seconds is not asked.
- The establishment of a tunnel (connection, TLS, upgrade answer) has a
  deadline of 4 seconds. Only the connection and TLS had one. A call whose
  establishment fails did not start, so it is dispatched again.
- Peer connections use TCP keepalive after 15 seconds idle.

This is a mitigation. A tunnel that carried a call less than 2 seconds ago
and dies under the next one still holds that call: the request is on the
wire, the owner may be running it, and celld does not send it again (a
read-only D1 or KV call excepted, below, once the connection fails). Such a
call now logs `peer_answer_slow` after one second.

**A balancing move parked requests.** Balancing releases a hibernated cell
and asks a peer to acquire it. A request that arrived for the cell in
between waited until a peer had it: milliseconds usually, and up to
`CELLD_OPERATION_DEADLINE_MS` when the chosen peer was leaving, had just
restarted, or did not answer. During a rolling restart that is ordinary:
the node that just took the cells of a stopping peer sees that peer with no
cells and a live lease, and moves cells back to it. Locally, a WebSocket
reconnect after a drain waited more than 3 seconds this way, with the same
single log line. The record is released at that point, so the request now
ends the move and takes the ordinary cold route: this node acquires the
cell again, or finds the peer that did. `rebalance_stood_down` counts it.
A drain is not changed: a leaving node cannot serve the request.

**Diagnostics.** Each wait that passes one second logs one warning with
its reason while it still waits, and counts in `/state` under `waits`:

| event | counter | the wait |
| --- | --- | --- |
| `route_wait_slow`, `route_wait_ended` | `route_over_1s` | A request parked in the core. The line names the phase of the cell and the transition that holds it |
| `peer_tunnel_slow` | `tunnel_over_1s`, `tunnel_timed_out` | The establishment of a tunnel |
| `peer_answer_slow`, `peer_answer_ended` | `owner_answer_over_1s` | A forwarded call that the owner has not answered |
| `peer_tunnel_dead` | `tunnel_probes`, `tunnel_probes_failed` | An idle tunnel that did not answer the question |

If a forwarded call stalls again, these lines say where.

**Verify.** Two regions, one node each, 12 ms each way between them. After
3 seconds idle, every open connection to one node's peer listener goes
silent, then 22 requests arrive for cells of that node (fetch, RPC with a
D1 read, WebSocket upgrade, KV, D1), eight rounds:

| idle tunnels on a dead path | 0.6.3-fc.3 | this release |
| --- | --- | --- |
| requests with no answer when the client gave up at 20 s (15 s for a WebSocket) | 64 of 176 | 0 |
| slowest request | no answer | 698 ms |

`scripts/fleet-test.sh mesh` (`tunnel`) does the same through a relay in
front of a fifth node and requires each call to be answered in under 2
seconds: 505 ms, 3 ms and 18 ms. `crates/logic/tests/lifecycle.rs` covers
the balancing move.

When both directions between two sites die at once, a write on the far side
still waits once for the log tier to give up on its follower (about 1.7
seconds, the existing backstop rule) before the bucket acknowledges it.
That rule is not changed.

#### Reads failed when their owner died

**What happened.** A call that one node forwards to the owner of a cell and
that fails after it left the node is never sent again, because the owner
possibly ran it. A D1 query and a KV read are such calls: the database and
the namespace are cells. When their owner was killed or restarted, the
reads in flight reached the Worker as `D1_ERROR: remote RPC transport
failed` and became 500s.

**The patch.** A call that only reads may run twice. The bindings mark it,
and the forwarding node then treats a transport failure after the send
like a call that did not start: it waits, resolves the owner again, and
sends the call again until `CELLD_OPERATION_DEADLINE_MS`. The call succeeds
when the owner is back or another node has the cell.

- D1: `prepare(...).first()`, `.all()`, `.raw()`, `.run()` and `batch()`
  are marked when every statement is provably a read. `celld_logic::sql`
  decides from the text: one `SELECT`, with or without a `WITH` clause, one
  `EXPLAIN`, or one `PRAGMA` from a list of pragmas that only report, with
  no value. Everything else is a write: a second statement, a `WITH` in
  front of anything but `SELECT`, a changing keyword as a bare word, text
  that ends inside a string or a comment, a pragma that is not listed.
  `exec()` is never marked.
- KV: `get`, `getWithMetadata` and `list`.
- R2 needs nothing: a node reads the bucket itself, with no owner between.

**Not changed.** Every write, `exec()`, and an application's own Durable
Object `fetch` and RPC keep the old result: ambiguous, and given to the
application. The mark is a symbol inside the runtime script, so application
code cannot set it for its own RPC.

**Verify.** `kill -9` one of two nodes under load and start it again after
1 second, ten times:

| kill -9, restart after 1 s, ten times | 0.6.3-fc.3 | this release |
| --- | --- | --- |
| `lb` requests | 68,182 | 91,885 |
| failed `lb` requests | 32 | 6 |
| of them D1 queries and KV gets | 23 | 0 |
| of them writes (Durable Object, D1) | 6 | 6 |
| of them an application's own RPC | 3 | 0 |

The six that remain are four Durable Object writes and two D1 writes that
were in flight. An application's own RPC can still fail this way; none was
in flight at a kill in these ten runs. `crates/logic/tests/sql_read_only.rs` tests the classifier
(comments, strings and quoted names that contain keywords, several
statements, `WITH` in front of each kind of statement, each pragma form)
and `crates/logic/tests/routing.rs` the retry rule. `scripts/fleet-test.sh
mesh` (`reads`) kills the owner of the D1 database under eight loops of
reads through another node and requires every read to be answered.

#### New settings and fields

| variable | default | effect |
| --- | --- | --- |
| `CELLD_SHUTDOWN_WS_LINGER_MS` | 500 | How long a WebSocket that a shutdown handoff closed keeps reading for the frames its client sent before it saw the close. At most the request grace. `0`: nothing is read after the close frame |

`/state` has the object `waits` (`route_over_1s`, `tunnel_over_1s`,
`tunnel_timed_out`, `owner_answer_over_1s`, `tunnel_probes`,
`tunnel_probes_failed`, `reads_resent`, `tunnels_established`) and the
counter `rebalance_stood_down`. New log events: `route_wait_slow`,
`route_wait_ended`, `peer_tunnel_slow`, `peer_tunnel_dead`,
`peer_answer_slow`, `peer_answer_ended`.

### 0.6.3-fc.3

#### One public port for a whole site

A dialer names the node it wants in the TLS server name of a peer connection:
`n<hash>.i<node ID in hex>.dial.celld.invalid` (0.6.3-fc.2 sent only the
hash). The name carries no trust; the certificate checks are unchanged. It lets
an ingress that owns one public port, 443 included, pass each peer connection
to the right node without ending TLS, so several nodes behind one address can
all advertise that address and port (`CELLD_PEER_ADVERTISE=203.0.113.7:443`),
and a site needs no open port besides its HTTPS port. A node ID longer than 31
bytes does not fit one DNS label; it gets `h<hash>` and needs a port of its
own. Rolling from 0.6.3-fc.2: nothing to do, the name is read by ingresses
only.

### 0.6.3-fc.2

Based on 0.6.3-fc.1.

#### Mesh and regions

One fleet can now run in several datacenters without a VPN between them.
[Run a fleet across datacenters](README.md#run-a-fleet-across-datacenters)
is the operator's page, and [security](security.md#the-peer-listener) has
the threat model. This section records what changed and why.

##### The peer listener

**Before.** One internal listener served the operator API without
authentication and the peer protocol without TLS. The fleet HMAC signed the
peer-control requests and the establishment of a tunnel, and the calls
inside a tunnel were plain HTTP. Nodes in two datacenters therefore needed a
private overlay network.

**The patch.**

- `--peer-listen` (`CELLD_PEER_LISTEN`) opens a third listener that speaks
  TLS 1.3 and serves only the routes that verify the fleet HMAC.
  `--peer-advertise` (`CELLD_PEER_ADVERTISE`) is the address that other
  nodes dial.
- Each process creates an ECDSA P-256 key and a self-signed certificate at
  startup. The certificate carries an HMAC under the fleet secret over the
  node ID and the SHA-256 of the key. The lease publishes that SHA-256
  (`peer_spki_sha256`) and the address (`peer_addr`).
- A dialer accepts a server only with the fleet proof for the node that it
  means to reach and, while that node's lease is live, only with the key
  that the lease publishes. On a mismatch it refuses and reads the lease
  again. A node whose lease has expired is accepted on the fleet proof
  alone, because a restarting node serves its follower fragments before it
  has a lease.
- Two nodes use TLS when both have a peer listener. Every other pair uses
  the internal address, so a fleet enables the listeners one node at a time.
- `CELLD_PEER_TLS=cross-region` limits TLS to the peers outside the node's
  region. One advertised address serves every peer, so by default two
  containers on one host reach each other through the host's public address.
  This setting keeps them on their container network instead.
- The listener checks the HMAC on the request head before it reads a body or
  selects a route. A connection that has not authenticated holds one of 256
  slots (64 for one address) for 10 seconds at most.
- `celld diagnose` and the operator commands (`celld d1`, `celld kv`,
  `celld queue`) dial the peer listener of a node that has one.
  `celld diagnose` prints `transport`, `fingerprint`, `reachable`, and
  `region` for each node.

The fingerprint in the lease is not sufficient alone, and neither is the
fleet proof the whole design. The fingerprint is stale exactly when a fleet
restarts as a whole and each node needs the fragments on the others, so the
proof carries that case. The proof alone would let a second process that
runs under the same node ID answer for the first, so the live lease decides
between them.

The TLS session is not bound into the request HMAC. A party between two
nodes cannot finish the handshake as the target without the fleet secret,
and a party with the secret needs no relay. The binding would change the
signed request format and the peer protocol version for no gain.

New dependency: `rcgen` 0.14 creates the certificate, with the `ring`
provider that the build already uses. It adds `rcgen` and `yasna` to the
compiled crates.

##### Regions

**Before.** A node picked the first two live peers as followers and
balanced cells across the whole fleet. With two datacenters, both followers
of a node could sit beside it, and the loss of the datacenter lost the
acknowledged writes that the bucket did not hold yet. Balancing moved idle
cells away from the datacenter that their users reach.

**The patch.**

- `--node-region` (`CELLD_REGION`) labels a node. The label is in the lease
  (`region`), in `/state` (`mesh.region`), in `celld diagnose`, and in the
  log events of the peer listener, the log ensemble, and a cell handoff
  (`node_region`, `successor_region`). The flag is not `--region`, which is
  the storage region.
- `CELLD_DURABILITY_SPREAD` selects the followers. `region`: the ensemble
  holds one follower outside the node's region and prefers one inside for
  the second seat, or the node has no ensemble and acknowledges on the
  bucket. The ensemble is write-all, so one outside member puts every fleet
  proof outside the region. `any`: every follower counts, the node's own
  region first. `auto`, the default: `region` while the node has a label
  and a live node carries another one.
- The latency rule that replaces a slow follower gives a follower outside
  the region `CELLD_LOG_EVICT_REMOTE_BUDGET_MS` (default 250) where a
  follower inside has 25 ms. Without this, a healthy follower 30 ms away
  was replaced every 10 seconds.
- Balancing computes each node's share inside its region and moves no cell
  out of it. A pause, a stale lease, or an old release anywhere still stops
  every move.
- A drain and a pressure hand-off rank the peers of the node's own region
  first and use another region only when none there can take the cell.
- Takeover after a node or a site is lost is unchanged. The recovery of a
  lost node's log already needs one follower with a complete copy, and with
  the `region` spread one of the followers is outside the lost region.

No lease timing and no takeover rule changed. A cell that another region
took over stays there when the first region returns; nothing moves it back.

##### Compatibility

The lease gains three optional fields: `region`, `peer_addr`, and
`peer_spki_sha256`. A node that sets none of the new options writes none of
them, so its lease is the lease that fc.1 writes. Upstream v0.6.3 and fc.1
ignore unknown lease fields, and the shared fleet sample keeps lease bodies
as raw JSON, so an older node that refreshes the sample does not drop them.
`PROTOCOL_VERSION` stays 5 and no peer message changed.

An older node ignores the labels and dials only internal addresses. So roll
every node to fc.2 first, and enable listeners and labels afterwards.

##### What the tests showed

`scripts/fleet-test.sh`, on one macOS ARM64 machine, lab profile. The
numbers are from one run and show the size of each effect:

- **TLS.** Four nodes whose internal addresses lead nowhere served every
  cell through every node, D1 across regions, a 1 MiB row, and
  `celld d1 execute`.
- **A stranger.** Plain HTTP and TLS 1.2 got no response. Without
  credentials, every operator path answered 404 and every peer route 401,
  with a 1 MiB body unread. With the fleet secret, a replay, a signature 60
  seconds old, and a signature for another node were refused, and `/state`
  was still 404. A silent client was dropped after 10.0 seconds. Of 200 idle
  connections from one address, 136 were closed at once.
- **Certificates.** A lease with another fingerprint: refused. A dialer
  with another fleet secret: refused. After a restart, the peers followed
  the new fingerprint.
- **Balancing.** 48 cells created on one node ended as 27 and 21 on the two
  nodes of its region and none in the other region, whose two nodes owned 8
  cells against 53.
- **Drain.** A node that stopped gave its cells to the other node of its
  region. When that node stopped too, the cells went to the other region.
- **Spread.** With a follower in the other region, a write was acknowledged
  in 44 ms while the bucket was frozen. With the other region frozen and
  `region` set, a write waited for the whole time the bucket was frozen and
  was acknowledged 3 ms after it returned, while the follower in its own
  region was alive. A node with `auto` acknowledged the same write in 53 ms
  through that follower.
- **Loss of a region.** Six cells took 251 acknowledged writes, 85 of them
  while the bucket was frozen. Then both nodes of the region were killed.
  The other region served every cell 9.5 seconds later, with all 251 writes
  and all 37 acknowledged D1 writes.
- **Rolling upgrade.** Three nodes under load, 240 to 400 requests for each
  roll, four runs. v0.6.3 restarted with v0.6.3: 1, 0, 0, and 1 failed
  requests. v0.6.3 to fc.1: 1, 0, 1, and 1. Each failure was a 500
  (`durability unproven` or `DurableObjectRoutingError`) while v0.6.3 nodes
  were still in the fleet. fc.1 to this build, peer listeners and labels
  enabled node by node, this build restarted with itself, and
  `CELLD_PEER_TLS=cross-region` enabled node by node: 0 in every run. Every
  acknowledged write was read back after each roll.

The test does not put a real network between the regions. The WAN budget of
the latency rule, the behavior under packet loss, and a container host that
reaches its neighbor through its public address are not covered.

### 0.6.3-fc.1

Based on upstream v0.6.3 (`8702f6d`).

#### Build and dependencies

- The version is `0.6.3-fc.1`, the image is `ghcr.io/tlthiem/celld`, and the
  release assets are on tlthiem/celld.
- CI runs on the fork (`ci.yml`), with a smoke test (`scripts/smoke.sh`). The
  release workflow publishes to the namespace of the repository owner, runs
  the smoke test against each binary, and builds the macOS binary on macOS 15.
- Rust 1.98.1 to 1.100.0. The minimum supported Rust version is 1.95, for
  `Atomic*::try_update`, which replaces the deprecated `fetch_update` in
  `js.rs`, `pool.rs`, and `runtime.rs`.
- The `h2` security floor in the workspace manifest now applies. No crate
  named the workspace entry, so the resolver ignored it. The unused `hex` and
  `proptest` workspace entries are gone.
- `cargo update` moved 159 lockfile entries. `cargo audit` went from 18
  vulnerabilities and 18 warnings to 5 and 4.

Direct dependencies that changed:

| crate | upstream v0.6.3 | 0.6.3-fc.1 |
| --- | --- | --- |
| anyhow | 1.0.104 | 1.0.105 |
| async-trait | 0.1.91 | 0.1.92 |
| axum | 0.7.9 | 0.8.9 |
| base64 | 0.22.1 | 0.23.1 |
| bytes | 1.12.1 | 1.12.2 |
| encoding_rs | 0.8.35 | 0.8.44 |
| flate2 | 1.1.9 | 1.1.11 |
| futures-util | 0.3.33 | 0.3.34 |
| getrandom | 0.3.4 | 0.4.3 |
| h2 | 0.4.18 | 0.4.21 |
| http-body-util | 0.1.4 | 0.1.5 |
| hyper | 1.11.0 | 1.13.0 |
| hyper-util | 0.1.20 | 0.1.21 |
| libc | 0.2.189 | 0.2.191 |
| lol_html | 3.0.1 | 3.0.3 |
| lz4_flex | 0.11.6 | 0.14.2 |
| nix | 0.31.3 | 0.32.0 |
| notify | 8.2.0 | 9.0.0 |
| parquet | 59.2.0 | 59.3.3 |
| rand | 0.8.7 | 0.8.8 |
| regex | 1.13.1 | 1.13.2 |
| rustls-webpki | 0.103.16 | 0.103.17 |
| serde_json | 1.0.151 | 1.0.154 |
| thiserror | 2.0.19 | 2.0.21 |
| tokio | 1.53.1 | 1.54.1 |
| tokio-rustls | 0.26.4 | 0.26.6 |
| tokio-util | 0.7.19 | 0.7.20 |
| ureq | 3.4.0 | 3.5.2 |
| url | 2.5.8 | 2.5.9 |
| v8 | 152.1.0 | 152.2.0 |
| webpki-roots | 1.0.10 | 1.0.12 |

axum is a major update with no source change: celld uses only its body,
response, and http types. The `with_axum` feature of fastwebsockets had no
user and is off.

Major updates that this release does not take:

| crate | stays at | latest | reason |
| --- | --- | --- | --- |
| rusqlite | 0.31.0 | 0.43.0 | From 0.41, `Connection::authorizer` needs `&mut self`. `storage.rs` switches the SQL authorizer off and on through a shared reference at ten call sites, so the update needs a redesign of the SQL sandbox. |
| object_store | 0.12.5 | 0.14.2 | 0.13 moves `get` and `get_range` to an extension trait and changes the `ObjectStore` trait that `local_store.rs` implements; 0.14 adds a crypto provider to request signing. The conditional writes of the ownership protocol go through this crate. |
| reqwest | 0.12.28 | 0.13.5 | 0.13 renames the TLS features and changes the default provider and trust source. The update needs a decision about the trust store, not a rename. |
| rand | 0.8.8 | 0.10.4 | 35 errors in 8 source files. |
| aes, aes-gcm, cbc, ctr, hkdf, hmac, pbkdf2, md-5, sha1, sha2, p256, p384, p521, pkcs8, dsa, rsa | 2023 generation | 2026 generation | The RustCrypto crates changed their array and trait types together. `js/crypto.rs` needs a rewrite against the new API. |
| ed25519-dalek, x25519-dalek | 2.x | 3.0.0 | They depend on the new RustCrypto generation: 17 errors in `js/crypto.rs`. |
| parquet | 59.3.3 | 60.2.0 | It builds, but the fork has no check of the telemetry files, and 59.3.3 has no open advisory. |
| tikv-jemallocator, tikv-jemalloc-ctl | 0.6.1 | 0.7.0 | It builds, but upstream tuned the memory-pressure behavior on this allocator in its lab, and the fork cannot repeat that measurement. |
| fastwebsockets | =0.8.1 | 0.10.0 | Exact pin kept; see `Cargo.toml`. 0.10.0 builds, and no advisory asks for it. |
| urlpattern | =0.4.2 | 0.6.0 | Exact pin kept: 4 errors in `js.rs`. |
| sqlite-vec | =0.1.9 | 0.1.9 | Exact pin kept; it is the latest stable release. |

`cargo audit` still reports five vulnerabilities, each behind an update in
the table above:

| advisory | crate | exposure in celld |
| --- | --- | --- |
| RUSTSEC-2026-0459 | libsqlite3-sys 0.28.0 (SQLite 3.45) | SQLite can return uninitialized memory for a crafted database and WAL pair. celld creates these files itself in its work directory, so the attacker needs write access to that directory. Fixed by rusqlite 0.41. |
| RUSTSEC-2026-0194, RUSTSEC-2026-0195 | quick-xml 0.38.4 | Slow or large parsing of crafted XML. celld parses XML only in responses from its own bucket endpoint. Fixed by object_store 0.14. |
| RUSTSEC-2023-0071 | rsa 0.9.10 | Timing side channel in RSA private-key operations (Marvin attack). It applies to a Worker that decrypts or signs with RSA for a caller who can measure the time. Fixed by rsa 0.10. |
| RUSTSEC-2026-0387 | crypto-bigint 0.5.5 | Timing variability in the big-integer arithmetic under the NIST curves (p256, p384, p521). Fixed by the new RustCrypto generation. |

The four warnings are unmaintained crates: chrono, humantime, paste, and
rustls-pemfile.

#### Lifecycle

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

##### Requests that waited without end after a deployment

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

##### One open request stopped the handoff of every cell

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

##### Calls failed while the owner restarted or stopped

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

##### A crashed node came back slowly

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

##### New settings

| variable | default | effect |
| --- | --- | --- |
| `CELLD_DEPLOY_QUIESCE_MS` | 2000 | How long a deployment move keeps new requests waiting behind running work. `0`: until the forced move |
| `CELLD_SHUTDOWN_REQUEST_GRACE_MS` | 3000 | How long running work has to finish after a shutdown handoff starts. `0`: cancel at once |
| `CELLD_RECOVER_OWN_LEASE` | 0 | `1`: recover an exited predecessor without waiting for its lease |

`/state` has two new counters, `swap_stand_downs` and `parked_expired`. The
events `shutdown_pre_drain_forced` no longer occurs;
`shutdown_handoff_started` and `shutdown_request_grace_expired` are new.
