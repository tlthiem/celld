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
it in that file, then run `cargo update -p celld --offline` so that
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

The public source contains no tests. Upstream keeps its unit tests, the
workerd conformance corpus, the simulator, and the fleet lab in a private
tree; the `celld_internal_tests` cfg marks the places where they attach.
`cargo test` therefore compiles the test targets and runs zero tests.
[testing.md](testing.md) describes the upstream process, which qualified
v0.6.3 and no fork release.

The fork checks a change with these steps:

- CI builds, compiles the test targets, and runs clippy on Linux x86-64 and
  Linux ARM64.
- `scripts/smoke.sh` starts `celld dev` on example projects and checks their
  responses. CI runs it on both architectures.
- A release candidate runs the same steps inside the container build.

A patch that touches the coordination protocol needs its own test in the
fork. Add it as an ordinary `#[cfg(test)]` module, not behind
`celld_internal_tests`.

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
cargo update -p celld --offline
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

The first container phase can fail at its last step. A new GHCR package can
start as private, and hosts pull the image without credentials. Open
`https://github.com/users/tlthiem/packages/container/celld/settings`, set the
visibility to public, and run the failed job again. The setting stays for
every later release.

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
- CI runs on the fork (`ci.yml`), and the release workflow publishes to the
  namespace of the repository owner.
- Rust 1.98.1 to 1.100.0. The minimum supported Rust version is 1.95, for
  `Atomic*::try_update`.
- The `h2` security floor in the workspace manifest now applies. No crate
  named the workspace entry, so the resolver ignored it.

#### Lifecycle

