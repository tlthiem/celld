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

