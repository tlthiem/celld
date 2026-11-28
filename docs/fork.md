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
  restart, KV, D1, R2, a hibernating WebSocket, and a self-test Worker
  (`scripts/smoke/selftest`) that checks Web Crypto against fixed vectors,
  compression, HTMLRewriter, URLPattern, and outbound HTTP and TLS.
- A release candidate runs the smoke test against each release binary and
  against the binary inside the container image.

The smoke test runs one node on the local object store. It does not cover a
fleet, a cloud bucket, a takeover, or telemetry.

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
