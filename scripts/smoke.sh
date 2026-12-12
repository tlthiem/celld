#!/usr/bin/env bash
# End-to-end smoke test: run example projects on `celld dev` and check their
# responses. The public source has no unit tests (see docs/fork.md), so this
# is the check that the built binary serves Workers, Durable Objects, KV, D1,
# R2 and WebSockets, that a cell keeps its state across a restart, that
# `celld dev` rebuilds after an edit, that a node without a deployment
# answers on both listeners, that the operator token and the egress guard
# keep the internal listener closed, that a quiet database gets a
# restore point within CELLD_LTX_COMPACTION_MAX_AGE_S, and that the Cache
# API and request.cf.country work when configured.
#
#   scripts/smoke.sh [path/to/celld] [path/to/previous/celld]
#
# The first path defaults to target/lab/celld. With a second path, the test
# also checks an upgrade and a rollback: the previous binary writes state,
# this binary reads and extends it, and the previous binary reads it again.
#
# CELLD_SMOKE_PORT is the port of the node (default 19876). The node
# without a deployment also listens on the next one.
#
# Needs curl and esbuild (on PATH, or CELLD_ESBUILD). The WebSocket check
# needs Node.js 22 or later and is skipped without it. The self-test makes
# one outbound HTTPS request; CELLD_SMOKE_OFFLINE=1 skips it.
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
celld=${1:-"$root/target/lab/celld"}
celld=$(cd "$(dirname "$celld")" && pwd)/$(basename "$celld")
previous=${2:-}
if [ -n "$previous" ]; then
  previous=$(cd "$(dirname "$previous")" && pwd)/$(basename "$previous")
fi
current=$celld
port=${CELLD_SMOKE_PORT:-19876}
base="http://127.0.0.1:$port"
work=$(mktemp -d)
pid=""
watch="--no-watch"

stop() {
  if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; then
    kill -TERM "$pid" 2>/dev/null || true
    for _ in $(seq 1 100); do
      kill -0 "$pid" 2>/dev/null || break
      sleep 0.1
    done
    kill -KILL "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
  fi
  pid=""
}

cleanup() {
  stop
  rm -rf "$work"
}
trap cleanup EXIT

fail() {
  echo "FAIL $example: $*" >&2
  echo "--- celld output ---" >&2
  cat "$work/$example.log" >&2 || true
  exit 1
}

# start EXAMPLE: run `celld dev` on a copy of the example, wait until ready.
start() {
  example=$1
  if [ ! -d "$work/$example" ]; then
    if [ -d "$root/scripts/smoke/$example" ]; then
      cp -R "$root/scripts/smoke/$example" "$work/$example"
    else
      cp -R "$root/examples/$example" "$work/$example"
    fi
  fi
  # shellcheck disable=SC2086
  "$celld" dev "$work/$example" --port "$port" $watch --logs \
    >>"$work/$example.log" 2>&1 &
  pid=$!
  for _ in $(seq 1 240); do
    if grep -q "ready  $base" "$work/$example.log" 2>/dev/null &&
      curl -s -o /dev/null "$base/"; then
      return 0
    fi
    kill -0 "$pid" 2>/dev/null || fail "celld dev exited before it was ready"
    sleep 0.25
  done
  fail "celld dev was not ready after 60 s"
}

# expect WHAT WANT GOT
expect() {
  [ "$2" = "$3" ] || fail "$1: want '$2', got '$3'"
}

"$celld" --version

# With the watcher on, an edit to the source reaches the running node.
watch=""
start hello
expect "body" "Hello from cells! url=$base/x" "$(curl -fsS "$base/x")"
sed 's/Hello from cells!/Hello after edit!/' "$work/hello/index.js" >"$work/hello.js"
cp "$work/hello.js" "$work/hello/index.js"
got=""
for _ in $(seq 1 240); do
  got=$(curl -s "$base/x" || true)
  [ "$got" = "Hello after edit! url=$base/x" ] && break
  sleep 0.25
done
expect "body after edit" "Hello after edit! url=$base/x" "$got"
stop
watch="--no-watch"
echo "ok hello"

start webapi
expect "body" \
  '{"pathname":"/p","search":"?foo=bar","query_foo":"bar","encoded_len":5,"b64":"aGVsbG8=","back":"hello","header":"1, 2","protocol":"http:","host":"127.0.0.1:'"$port"'"}' \
  "$(curl -fsS "$base/p?foo=bar")"
stop
echo "ok webapi"

# A Durable Object keeps its SQLite state across a node restart: the second
# process restores the cell from the local object store.
start counter
expect "first" "{\"n\":1,\"url\":\"$base/?name=a\"}" "$(curl -fsS "$base/?name=a")"
expect "second" "{\"n\":2,\"url\":\"$base/?name=a\"}" "$(curl -fsS "$base/?name=a")"
expect "other cell" "{\"n\":1,\"url\":\"$base/?name=b\"}" "$(curl -fsS "$base/?name=b")"
stop
start counter
expect "after restart" "{\"n\":3,\"url\":\"$base/?name=a\"}" "$(curl -fsS "$base/?name=a")"
stop
echo "ok counter"

start kv
expect "missing" "404" "$(curl -s -o /dev/null -w '%{http_code}' "$base/k")"
expect "put" "204" "$(curl -s -o /dev/null -w '%{http_code}' -X PUT --data-binary 'value one' "$base/k")"
expect "get" "value one" "$(curl -fsS "$base/k")"
expect "delete" "204" "$(curl -s -o /dev/null -w '%{http_code}' -X DELETE "$base/k")"
expect "deleted" "404" "$(curl -s -o /dev/null -w '%{http_code}' "$base/k")"
stop
echo "ok kv"

start d1
expect "empty" '{"count":0}' "$(curl -fsS "$base/count")"
expect "insert" '{"id":1,"changes":1}' \
  "$(curl -fsS -X POST -H 'content-type: application/json' \
    --data '{"name":"a","message":"hi"}' "$base/")"
expect "count" '{"count":1}' "$(curl -fsS "$base/count")"
stop
echo "ok d1"

# The age rule of compaction (fork): with CELLD_LTX_COMPACTION_MAX_AGE_S a
# single write becomes a restore point (an L1 object) within the bound, and
# a database without new writes gets no further point. Without it, one write
# stays below the 256-transaction threshold. Reads the local object store,
# so it needs the sqlite3 CLI.
if command -v sqlite3 >/dev/null; then
  l1_objects() {
    sqlite3 "$work/d1/.celld/dev/objects.sqlite3" \
      "select count(*) from objects where key like 'cells/__D1Database:%/ltx/%/0001/%'"
  }
  insert() {
    curl -fsS -o /dev/null -X POST -H 'content-type: application/json' \
      --data '{"name":"a","message":"hi"}' "$base/"
  }
  for age in 0 2; do
    rm -rf "$work/d1/.celld"
    export CELLD_LTX_COMPACTION_MAX_AGE_S=$age
    start d1
    insert
    sleep 5
    if [ "$age" = 0 ]; then
      expect "restore points after one write, no age bound" "0" "$(l1_objects)"
    else
      expect "restore points after one write, 2 s bound" "1" "$(l1_objects)"
      sleep 3
      expect "no new point without a write" "1" "$(l1_objects)"
      insert
      sleep 4
      expect "a point for the second write" "2" "$(l1_objects)"
      grep -q 'trigger="age"' "$work/d1.log" || fail "no ltx_compaction line with trigger=age"
    fi
    stop
  done
  unset CELLD_LTX_COMPACTION_MAX_AGE_S
  echo "ok restore points by age"
else
  echo "skip restore points by age: needs sqlite3"
fi

# The Cache API and request.cf (fork). Without CELLD_CACHE_MB every match
# misses and request.cf is empty, as upstream; with it, a put is served
# until max-age runs out, and CELLD_CF_COUNTRY_HEADER turns the named
# header into request.cf.country.
start cache
curl -fsS "$base/put?ttl=60" >/dev/null
expect "no cache by default" "miss" "$(curl -fsS "$base/get")"
expect "no cf by default" "{}" "$(curl -fsS -H 'cf-ipcountry: DE' "$base/cf")"
stop
export CELLD_CACHE_MB=8 CELLD_CF_COUNTRY_HEADER=cf-ipcountry
start cache
expect "a miss before the put" "miss" "$(curl -fsS "$base/get")"
curl -fsS "$base/put?ttl=2" >/dev/null
case "$(curl -fsS "$base/get")" in
  "200 HIT body at "*) ;;
  *) fail "cache hit: got '$(curl -fsS "$base/get")'" ;;
esac
expect "If-None-Match on a hit" "304 HIT " \
  "$(curl -fsS -H 'if-none-match: "v1"' "$base/get")"
sleep 2.5
expect "max-age ran out" "miss" "$(curl -fsS "$base/get")"
curl -fsS "$base/put?ttl=60" >/dev/null
expect "delete a live entry" "true" "$(curl -fsS "$base/del")"
expect "a miss after delete" "miss" "$(curl -fsS "$base/get")"
expect "no-store" "not stored" "$(curl -fsS "$base/nostore")"
expect "caches.open keeps its own entries" "named separate" "$(curl -fsS "$base/open")"
expect "request.cf.country" '{"country":"DE"}' \
  "$(curl -fsS -H 'cf-ipcountry: de' "$base/cf")"
expect "no country without the header" "{}" "$(curl -fsS "$base/cf")"
stop
unset CELLD_CACHE_MB CELLD_CF_COUNTRY_HEADER
echo "ok cache and request.cf"

start r2
expect "put" "204" "$(curl -s -o /dev/null -w '%{http_code}' -X PUT \
  -H 'content-type: text/plain' --data-binary 'object body' "$base/dir/o.txt")"
expect "get" "object body" "$(curl -fsS "$base/dir/o.txt")"
expect "content type" "text/plain" \
  "$(curl -fsS -o /dev/null -w '%{content_type}' "$base/dir/o.txt")"
expect "delete" "204" "$(curl -s -o /dev/null -w '%{http_code}' -X DELETE "$base/dir/o.txt")"
expect "deleted" "404" "$(curl -s -o /dev/null -w '%{http_code}' "$base/dir/o.txt")"
stop
echo "ok r2"

if command -v node >/dev/null &&
  node -e 'process.exit(typeof WebSocket === "function" ? 0 : 1)' 2>/dev/null; then
  start wsecho
  got=$(node -e '
    const ws = new WebSocket(process.argv[1]);
    const out = [];
    const timer = setTimeout(() => { console.log("timeout"); process.exit(1); }, 15000);
    ws.onopen = () => ws.send("one");
    ws.onerror = () => { console.log("error"); process.exit(1); };
    ws.onmessage = (event) => {
      out.push(event.data);
      if (out.length === 1) return ws.send("two");
      clearTimeout(timer);
      console.log(out.join(" "));
      ws.close();
    };
  ' "ws://127.0.0.1:$port/")
  expect "echo" '{"echo":"one","count":1} {"echo":"two","count":2}' "$got"
  stop
  echo "ok wsecho"
else
  echo "skip wsecho: needs Node.js 22 or later"
fi

# One request awaits a promise that another request of its isolate created
# (0.6.3-fc.5). The creator answers as soon as the promise settles; the
# operation that the waiter starts next must still reach the waiter. One
# isolate, so that both requests share the module.
export CELLD_MAX_STATELESS_ISOLATES=1 CELLD_HANDLER_IDLE_MS=2000
start shared
# waiter QUERY: the answer of a waiter, asked again while the creator's
# request has not reached the Worker yet (409).
waiter() {
  local got=""
  for _ in $(seq 1 40); do
    got=$(curl -s -m 10 -w ' %{http_code}' "$base/waiter?$1" || echo "no answer in 10 s")
    [ "${got##* }" = "409" ] || break
    sleep 0.05
  done
  echo "$got"
}
for kind in rpc fetch timer; do
  curl -fsS -o /dev/null "$base/reset"
  curl -s -o /dev/null "$base/creator?hold=1000" &
  creator=$!
  expect "waiter, then $kind" "waiter done $kind 200" "$(waiter "kind=$kind&ms=300")"
  wait "$creator"
done
# The creator is cancelled before the promise settles: its client hangs up.
# Nothing answers a waiter then. It fails at CELLD_HANDLER_IDLE_MS with the
# reason, the wait is logged while it lasts, and the next request finds a
# new isolate with a new module.
curl -fsS -o /dev/null "$base/reset"
curl -s -m 1 -o /dev/null "$base/creator?hold=8000" || true
got=$(waiter "kind=none")
expect "waiter of a cancelled creator" "500" "${got##* }"
case $got in
*CELLD_HANDLER_IDLE_MS*) ;;
*) fail "the 500 does not name the reason: $got" ;;
esac
grep -q 'event="handler_wait_slow"' "$work/shared.log" ||
  fail "no handler_wait_slow line while the request waited"
expect "the next request, on a new isolate" "creator done" \
  "$(curl -s -m 10 "$base/creator?hold=50")"
# The creator is cancelled while a waiter already awaits the promise. The
# creator hands its operation to the waiter, so the promise settles and the
# waiter answers (fork: handler_ops_handed), well inside the idle bound.
curl -fsS -o /dev/null "$base/reset"
curl -s -m 1 -o /dev/null "$base/creator?hold=2500" &
creator=$!
expect "waiter of a creator cancelled while it waits" "waiter done timer 200" \
  "$(waiter "kind=timer&ms=100")"
wait "$creator" || true
grep -q 'event="handler_ops_handed"' "$work/shared.log" ||
  fail "no handler_ops_handed line for the cancelled creator"
expect "the request after that, same isolate" "creator done" \
  "$(curl -s -m 10 "$base/creator?hold=50")"
stop
unset CELLD_MAX_STATELESS_ISOLATES CELLD_HANDLER_IDLE_MS
echo "ok shared"

# The operator token and the egress guard (fork). With CELLD_OPERATOR_TOKEN
# set, the internal listener refuses a request without the token (401). A
# Worker that fetches or connects to a URL its client chose cannot reach the
# internal listener, by IP literal, by name or through a redirect, with the
# token set or not; other local ports stay reachable.
operator_token=smoke-operator-token-0123456789abcdef
for with_token in 1 0; do
  if [ "$with_token" = 1 ]; then export CELLD_OPERATOR_TOKEN=$operator_token; fi
  rm -f "$work/egress.log"
  start egress
  internal=$(grep -o 'celld internal listening on [0-9.:]*' "$work/egress.log" | tail -1 | awk '{print $5}')
  [ -n "$internal" ] || fail "no internal listener address in the log"
  iport=${internal##*:}
  state_code=$(curl -s -o /dev/null -w '%{http_code}' "http://$internal/state")
  if [ "$with_token" = 1 ]; then
    expect "/state without the token" "401" "$state_code"
    expect "/shutdown without the token" "401" \
      "$(curl -s -o /dev/null -w '%{http_code}' -X POST "http://$internal/shutdown")"
    expect "/shutdown with a wrong token" "401" \
      "$(curl -s -o /dev/null -w '%{http_code}' -X POST -H "authorization: Bearer ${operator_token}x" "http://$internal/shutdown")"
    expect "/state with the token" "200" \
      "$(curl -s -o /dev/null -w '%{http_code}' -H "authorization: Bearer $operator_token" "http://$internal/state")"
  else
    expect "/state without a token set" "200" "$state_code"
  fi
  for target in "http://127.0.0.1:$iport/state" "http://localhost:$iport/state" \
    "http://127.0.0.1:$port/?mode=bounce%26target=http://127.0.0.1:$iport/shutdown"; do
    got=$(curl -s "$base/?method=POST&target=$target")
    case $got in
    "refused "*"internal or peer listener"*) ;;
    *) fail "a Worker fetch to $target was not refused: $got" ;;
    esac
  done
  got=$(curl -s "$base/?mode=socket&target=http://127.0.0.1:$iport")
  case $got in
  "refused "*"internal or peer listener"*) ;;
  *) fail "a Worker socket to the internal listener was not refused: $got" ;;
  esac
  expect "a Worker fetch to another local port" "status 200" \
    "$(curl -s "$base/?target=http://127.0.0.1:$port/?mode=hello")"
  refused=$(curl -s -H "authorization: Bearer $operator_token" "http://$internal/state" |
    node -e 'let s="";process.stdin.on("data",(d)=>s+=d).on("end",()=>{const j=JSON.parse(s);console.log(j.egress_guard.refused>=4&&j.operator.token_required==='"$([ "$with_token" = 1 ] && echo true || echo false)"'?"yes":s.slice(0,300))})')
  expect "/state counts the refusals" "yes" "$refused"
  kill -0 "$pid" 2>/dev/null || fail "the node stopped during the egress checks"
  stop
  unset CELLD_OPERATOR_TOKEN
done
echo "ok operator token and egress guard"

# State from the previous release must survive an upgrade and a rollback.
# Each step is a new process, so each one restores the cells from the local
# object store that the other version wrote.
if [ -n "$previous" ]; then
  rm -rf "$work/counter" "$work/d1"
  celld=$previous
  start counter
  expect "previous writes" "{\"n\":2,\"url\":\"$base/?name=u\"}" \
    "$(curl -fsS "$base/?name=u" >/dev/null && curl -fsS "$base/?name=u")"
  stop
  celld=$current
  start counter
  expect "upgrade reads" "{\"n\":3,\"url\":\"$base/?name=u\"}" "$(curl -fsS "$base/?name=u")"
  stop
  celld=$previous
  start counter
  expect "rollback reads" "{\"n\":4,\"url\":\"$base/?name=u\"}" "$(curl -fsS "$base/?name=u")"
  stop

  post() {
    curl -fsS -o /dev/null -X POST -H 'content-type: application/json' \
      --data '{"name":"a","message":"hi"}' "$base/"
  }
  celld=$previous
  start d1
  post
  stop
  celld=$current
  start d1
  expect "upgrade reads d1" '{"count":1}' "$(curl -fsS "$base/count")"
  post
  stop
  celld=$previous
  start d1
  expect "rollback reads d1" '{"count":2}' "$(curl -fsS "$base/count")"
  stop
  celld=$current
  echo "ok upgrade and rollback against $("$previous" --version 2>/dev/null | tail -1)"
fi

# A node that starts before its first deployment answers on both listeners
# (0.6.3-fc.6): the health path says why it is not healthy, any other path
# is a 503, and POST /shutdown on the internal listener stops it. The node
# runs on an empty local store, the way `celld dev` starts its node.
example=standby
internal_port=$((port + 1))
mkdir -p "$work/standby"
CELLD_INTERNAL_DEV_STORE="$work/standby/store" CELLD_WATCH="$work/standby/watch" \
  CELLD_NODE=smoke-standby "$celld" --no-control-plane --bucket celld-dev \
  --listen "127.0.0.1:$port" --internal-listen "127.0.0.1:$internal_port" \
  >"$work/standby.log" 2>&1 &
pid=$!
got=""
for _ in $(seq 1 120); do
  got=$(curl -s -m 2 -w ' %{http_code}' "$base/.well-known/celld/health" || true)
  [ -n "$got" ] && [ "$got" != " 000" ] && break
  kill -0 "$pid" 2>/dev/null || fail "the node exited before it answered"
  sleep 0.25
done
expect "health without a deployment" '{"ok":false,"reason":"no_deployment"} 503' "$got"
expect "any other path" "503" "$(curl -s -m 2 -o /dev/null -w '%{http_code}' "$base/x")"
expect "the state header" "no-deployment" \
  "$(curl -s -m 2 -o /dev/null -D - "$base/x" | tr -d '\r' | awk -F': ' 'tolower($1) == "x-celld-state" { print $2 }')"
expect "shutdown" '{"ok":true} 200' \
  "$(curl -s -m 5 -X POST -w ' %{http_code}' "http://127.0.0.1:$internal_port/shutdown")"
code=0
wait "$pid" || code=$?
pid=""
expect "exit code after shutdown" "0" "$code"
# With the operator token, the waiting node's internal listener wants it.
CELLD_OPERATOR_TOKEN=$operator_token CELLD_INTERNAL_DEV_STORE="$work/standby/store" \
  CELLD_WATCH="$work/standby/watch" CELLD_NODE=smoke-standby "$celld" --no-control-plane \
  --bucket celld-dev --listen "127.0.0.1:$port" --internal-listen "127.0.0.1:$internal_port" \
  >>"$work/standby.log" 2>&1 &
pid=$!
got=""
for _ in $(seq 1 120); do
  got=$(curl -s -m 2 -o /dev/null -w '%{http_code}' -X POST "http://127.0.0.1:$internal_port/shutdown" || true)
  [ -n "$got" ] && [ "$got" != "000" ] && break
  kill -0 "$pid" 2>/dev/null || fail "the node exited before it answered"
  sleep 0.25
done
expect "shutdown without the token" "401" "$got"
expect "shutdown with the token" '{"ok":true} 200' \
  "$(curl -s -m 5 -X POST -H "authorization: Bearer $operator_token" -w ' %{http_code}' "http://127.0.0.1:$internal_port/shutdown")"
code=0
wait "$pid" || code=$?
pid=""
expect "exit code after shutdown with the token" "0" "$code"
echo "ok standby"

# Web Crypto, compression, HTMLRewriter, URLPattern, and the outbound HTTP
# client, against fixed vectors. CELLD_SMOKE_OFFLINE=1 skips outbound TLS.
start selftest
tls=1
[ "${CELLD_SMOKE_OFFLINE:-0}" = "1" ] && tls=0
expect "self-test" '{"ok":true}' "$(curl -sS "$base/run?tls=$tls")"
stop
echo "ok selftest"

echo "smoke test passed"
