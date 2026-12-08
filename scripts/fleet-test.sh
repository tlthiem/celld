#!/usr/bin/env bash
# Multi-node fleet test: celld processes on localhost against a local S3
# server. The smoke test (scripts/smoke.sh) covers one node; this covers what
# only a fleet shows.
#
#   scripts/fleet-test.sh mesh      four nodes in two regions with TLS peer
#                                   listeners: routing over TLS, a stranger on
#                                   the peer port, certificate checks, region
#                                   balancing, drain, WebSockets across a
#                                   handoff, reads across the loss of their
#                                   owner, a restart of every node within
#                                   seconds, the durability spread, the loss
#                                   of a whole region, and a peer tunnel
#                                   whose path died
#   scripts/fleet-test.sh upgrade   rolling upgrade under load: upstream
#                                   v0.6.3 -> 0.6.3-fc.1 -> this build, then
#                                   the peer listener enabled node by node
#   scripts/fleet-test.sh ops       three nodes: the /introspect/ routes
#                                   against real cron, queue, workflow and
#                                   Durable Object activity, then a gradual
#                                   deployment under load: a canary at 10%, a
#                                   restart of every node, 50%, the
#                                   promotion, and a second canary aborted
#   scripts/fleet-test.sh coldstart four nodes in two regions stop one after
#                                   the other and start at the same instant,
#                                   FLEET_TEST_ROUNDS times (default 5), while
#                                   counters answer every increment: no value
#                                   may be acknowledged twice
#   scripts/fleet-test.sh outage    three nodes: the bucket stalls under
#                                   load, every node dies (SIGKILL), the
#                                   fleet stays down past three lease
#                                   lifetimes, the nodes start 3 s apart:
#                                   no value may be acknowledged twice
#   scripts/fleet-test.sh siteloss  four nodes in two regions: the bucket
#                                   stalls under load and one region stops
#                                   answering (SIGSTOP, and relays that hold
#                                   its connections silent); each lost log
#                                   has a silent follower, the writing node's
#                                   also a complete one, the other node's no
#                                   fleet acknowledgement, and recovery must
#                                   seal without waiting for the silent one.
#                                   Prints how long the lost region's cells
#                                   took to answer again
#   scripts/fleet-test.sh fencedown four nodes: one stops, the bucket stalls
#                                   under load, the other three fence and
#                                   stay down (no restart); the stopped node
#                                   starts alone, then the three return: no
#                                   value may be acknowledged twice and no
#                                   loss may be declared
#
# Environment:
#   CELLD             this build (default: target/lab/celld)
#   VERSITYGW         the versitygw binary, the S3 server (default: on PATH)
#   FLEET_TEST_S3_IMAGE  a versitygw container image to run the S3 server
#                     from instead (Docker; container fcq-s3-<port base>)
#   CELLD_ESBUILD     esbuild, if it is not on PATH
#   CELLD_UPSTREAM    upgrade only: a v0.6.3 binary
#   CELLD_FC1         upgrade only: a 0.6.3-fc.1 binary
#   FLEET_TEST_DIR    work directory with data and logs (default: a new
#                     temporary directory; it is kept)
#   FLEET_TEST_PORT_BASE  first of 60 local ports (default: 19200)
#   FLEET_TEST_ONLY   mesh: a comma list of tls, hostile, certs,
#                     balance, drain, sockets, reads, restart, spread, loss,
#                     tunnel. ops: introspect, gradual
#   FLEET_TEST_ROUNDS coldstart only: full stops and starts (default 5)
#   FLEET_TEST_OUTAGE_MS outage only: milliseconds from the kill to the
#                     first start (default 32000)
#   FLEET_TEST_TTL_MS siteloss only: the lease lifetime (default 12000)
#   FLEET_TEST_DOWN_MS fencedown only: milliseconds from the fence to the
#                     stopped node's start (default 40000)
#   CELLD_PREVIOUS    ops only, optional: a binary of the previous release.
#                     One node of it joins during a canary and must serve
#                     the stable version
#
# Needs Node.js 22 or later. The run takes about five minutes per mode. The
# test stops processes with SIGSTOP and SIGKILL, so it runs on one machine
# and proves nothing about a network between datacenters.
set -euo pipefail
exec node "$(dirname "$0")/fleet-test/run.mjs" "${1:-mesh}"
