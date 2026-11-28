// scripts/fleet-test.sh mesh: four nodes in two regions on one machine, with
// TLS peer listeners, against a local S3 server.
//
// Every node publishes an internal address nothing listens on, so a request
// that crosses nodes can only have used the TLS peer listeners.
import crypto from "node:crypto";
import http from "node:http";
import path from "node:path";
import tls from "node:tls";
import {
  base, call, celld, check, defineNode, editor, freezeS3, healthy, internal, nodeLog, nodes, note, now, ownerOf, peerHeaders,
  peerPort, plainExchange, pub, relay, root, s3get, s3list, s3put, section, signal, sleep, startNode, startS3, state, tlsRequest,
  until, waitExit, waitHealthy,
} from "./lib.mjs";

const bin = process.env.CELLD ?? path.join(root, "target/lab/celld");
const bucket = "fleet";
const only = new Set((process.env.FLEET_TEST_ONLY ?? "").split(",").filter(Boolean));
const wanted = (name) => only.size === 0 || only.has(name);

// Nothing listens on the discard port: the plain route of every node is dead.
const dead = "127.0.0.1:9";
const env = {
  CELLD_IDLE_EVICT_S: "3",
  CELLD_REBALANCE_INTERVAL_MS: "1000",
  CELLD_READY_FLEET_GATE_MS: "20000",
};
const common = { bin, bucket, peer: true, advertise: dead };
const a1 = defineNode("node-a1", 0, { ...common, region: "lon", env: { ...env, CELLD_DURABILITY_SPREAD: "region" } });
// a2 keeps the default (auto): the control for the bucket-wait check.
const a2 = defineNode("node-a2", 1, { ...common, region: "lon", env });
const b1 = defineNode("node-b1", 2, { ...common, region: "waw", env: { ...env, CELLD_DURABILITY_SPREAD: "region" } });
const b2 = defineNode("node-b2", 3, { ...common, region: "waw", env: { ...env, CELLD_DURABILITY_SPREAD: "region" } });
const all = [a1, a2, b1, b2];
const regionOf = (name) => nodes.get(name)?.region;

let serial = 0;
const fresh = (prefix) => `${prefix}-${process.pid}-${serial++}`;
const put = (node, cell, id, timeoutMs) => call(node, `/cell/${cell}/put?id=${id}`, timeoutMs);
const read = (node, cell, timeoutMs) => call(node, `/cell/${cell}`, timeoutMs);

/** Write once to a new cell through `node` and return { name, cell }. */
async function createCell(node, prefix) {
  const name = fresh(prefix);
  const response = await put(node, name, "first");
  if (response.status !== 200) throw new Error(`create ${name} on ${node.name}: ${response.status} ${response.text}`);
  return { name, cell: response.json.cell };
}
const owners = async (cells) => Promise.all(cells.map((cell) => ownerOf(bucket, cell.cell)));
const spread = async (node) => (await state(node)).mesh.durability_spread;

export async function run() {
  section("start: S3, deploy, four nodes (lon: a1 a2, waw: b1 b2)");
  await startS3([bucket, "fleet-pin", "fleet-other"]);
  const deployed = celld(bin, ["deploy", ".", "--bucket", `s3://${bucket}`], path.join(root, "scripts/fleet-test/worker"));
  check("deploy the Worker (Durable Object + D1)", deployed.code === 0, deployed.out.trim().split("\n").at(-1));
  for (const node of all) startNode(node);
  for (const node of all) await waitHealthy(node);
  check("four nodes healthy", true);

  if (wanted("tls")) await tlsRouting();
  if (wanted("hostile")) await hostileClients();
  if (wanted("certs")) await certificateChecks();
  if (wanted("balance")) await balancing();
  if (wanted("drain")) await drain();
  if (wanted("sockets")) await socketsAcrossAHandoff();
  if (wanted("reads")) await readsAcrossAnOwnerLoss();
  if (wanted("restart")) await restartAll();
  if (wanted("spread")) await spreadWaits();
  if (wanted("loss")) await regionLoss();
  if (wanted("tunnel")) await deadTunnel();
}

// ── Requests cross nodes over TLS ──────────────────────────────────────────

async function tlsRouting() {
  section("requests cross nodes over the TLS peer listeners");
  const lease = JSON.parse(await s3get(bucket, "nodes/node-a1.json"));
  check(
    "the lease publishes region, peer address and key fingerprint",
    lease.region === "lon" && lease.peer_addr === `127.0.0.1:${peerPort(a1)}` && /^[0-9a-f]{64}$/.test(lease.peer_spki_sha256),
    `region=${lease.region} peer_addr=${lease.peer_addr} peer_spki_sha256=${lease.peer_spki_sha256}`,
  );
  check("the lease keeps the plain internal address in addr", lease.addr === dead, lease.addr);

  const cells = [];
  for (let index = 0; index < 8; index++) cells.push(await createCell(all[index % 4], "tls"));
  let crossed = 0;
  for (const cell of cells) {
    for (const node of all) {
      const response = await read(node, cell.name);
      if (response.status !== 200 || !response.json.ids.includes("first")) {
        check(`read ${cell.name} through ${node.name}`, false, `${response.status} ${response.text}`);
      }
      crossed++;
    }
  }
  check("every cell answers through every node (3 of 4 reads are forwarded)", true, `${crossed} reads`);
  const d1 = await call(b2, "/d1/put?id=tls");
  const d1read = await call(a1, "/d1");
  check("D1 write through b2, read through a1", d1.status === 200 && d1read.json?.ids.includes("tls"), `${d1.status} ${d1read.text}`);

  // The operator commands reach a node through its peer listener too: the
  // internal addresses are dead, so this one can only have used TLS.
  const sql = celld(bin, ["d1", "execute", "fleet-test", "--command", "SELECT count(*) AS n FROM item", "--bucket", `s3://${bucket}`, "--json"], path.join(root, "scripts/fleet-test/worker"));
  check("celld d1 execute reaches the database through a peer listener", sql.code === 0 && sql.out.includes('{"n":1}'), `exit ${sql.code} ${sql.out.split("\n").find((line) => line.startsWith("{")) ?? ""}`);

  // A body far above the 64 KiB head limit of the peer listener: the
  // request is forwarded b1 -> a1 inside a tunnel, and a1 sends the row to
  // its followers in one signed append.
  const big = await createCell(a1, "big");
  const megabyte = "x".repeat(1024 * 1024);
  const stored = await call(b1, `/cell/${big.name}/blob`, 30_000, megabyte);
  const size = await call(b2, `/cell/${big.name}/blob-size`);
  check("a 1 MiB write crosses the peer listeners and reads back", stored.status === 200 && size.json?.bytes === megabyte.length, `${stored.status} ${stored.text.slice(0, 80)}; ${size.text}`);

  const mesh = (await state(a1)).mesh;
  check(
    "/state reports region, the peer listener and TLS to the three peers",
    mesh.region === "lon" && mesh.peer_listener?.spki_sha256 === lease.peer_spki_sha256 &&
      mesh.tls_peers.filter((peer) => peer.node !== "node-a1" && peer.transport === "tls").length === 3,
    JSON.stringify(mesh.tls_peers.map((peer) => `${peer.node}:${peer.transport}`)),
  );
  const diagnose = celld(bin, ["diagnose", "--bucket", `s3://${bucket}`, "--read-only"]);
  const lines = diagnose.out.split("\n").filter((line) => line.includes("peer node-"));
  check(
    "celld diagnose: four nodes, transport=tls fingerprint=match reachable=yes, with regions",
    diagnose.code === 0 && lines.length === 4 &&
      lines.every((line) => line.includes("transport=tls fingerprint=match reachable=yes")) &&
      lines.filter((line) => line.includes("region=lon")).length === 2 && lines.filter((line) => line.includes("region=waw")).length === 2,
    `exit ${diagnose.code}`,
  );
  note(lines[0]?.slice(0, 150) ?? diagnose.out.slice(-300));
}

// ── A stranger on the peer port ────────────────────────────────────────────

async function hostileClients() {
  section("the peer port against clients without the fleet secret");
  const port = peerPort(a1);
  const before = (await state(a1)).mesh.peer_tls;

  const plain = await plainExchange(port, "GET /state HTTP/1.1\r\nHost: x\r\n\r\n");
  check("plain HTTP gets no HTTP response", !plain.toString("latin1").includes("HTTP/1."), `${plain.length} bytes back`);

  const tls12 = await tlsRequest(port, "GET", "/peer/probe", {}, undefined, { maxVersion: "TLSv1.2" });
  check("a TLS 1.2 client cannot complete the handshake", tls12.status === 0, tls12.error);

  for (const [method, target] of [["GET", "/state"], ["POST", "/shutdown"], ["GET", "/do/x"], ["POST", "/evict/x"], ["POST", "/reload"], ["GET", "/"]]) {
    const response = await tlsRequest(port, method, target);
    check(`TLS without credentials: ${method} ${target} is not on the listener (404)`, response.status === 404, `${response.status} ${response.body}`);
  }
  for (const target of ["/peer/probe", "/peer/handoff", "/peer/log/append", "/peer/tunnel", "/runtime/__d1:x"]) {
    const response = await tlsRequest(port, "POST", target, { "content-length": "1048576" }, Buffer.alloc(1024 * 1024));
    // The node answers 401 and closes without reading the body, so a client still writing can see the
    // reset before the response: both prove the refusal.
    const refused = (response.status === 401 && response.headers.connection === "close") || (response.status === 0 && /ECONNRESET|EPIPE|socket hang up/.test(response.error ?? ""));
    check(`TLS without credentials: POST ${target} with a 1 MiB body is refused (401 or reset)`, refused, `${response.status} ${response.error ?? ""}`);
  }

  const key = JSON.parse(await s3get(bucket, "fleet/peer-auth.json")).key;
  const challenge = { "x-cells-probe-challenge": crypto.randomBytes(32).toString("hex") };
  const probe = { method: "GET", pathAndQuery: "/peer/probe", target: "node-a1" };
  const signed = peerHeaders(key, probe);
  const good = await tlsRequest(port, "GET", "/peer/probe", { ...signed, ...challenge });
  check("positive control: a request signed with the fleet secret is served (200)", good.status === 200, `${good.status} ${good.body.slice(0, 80)}`);
  const replay = await tlsRequest(port, "GET", "/peer/probe", { ...signed, ...challenge });
  check("the same signed request again is a replay (409)", replay.status === 409, `${replay.status} ${replay.body}`);
  const wrongKey = await tlsRequest(port, "GET", "/peer/probe", { ...peerHeaders(crypto.randomBytes(32).toString("hex"), probe), ...challenge });
  check("a request signed with another secret is refused (401)", wrongKey.status === 401, `${wrongKey.status}`);
  const old = await tlsRequest(port, "GET", "/peer/probe", { ...peerHeaders(key, { ...probe, timestamp: Date.now() - 60_000 }), ...challenge });
  check("a signature 60 s old is outside the clock window (401)", old.status === 401, `${old.status}`);
  const otherTarget = await tlsRequest(port, "GET", "/peer/probe", { ...peerHeaders(key, { ...probe, target: "node-b1" }), ...challenge });
  check("a request signed for another node is refused (409)", otherTarget.status === 409, `${otherTarget.status} ${otherTarget.body}`);
  const operator = await tlsRequest(port, "GET", "/state", peerHeaders(key, { method: "GET", pathAndQuery: "/state", target: "node-a1" }));
  check("even with the fleet secret, /state is not on the listener (404)", operator.status === 404, `${operator.status}`);

  // A client that completes the handshake and then says nothing.
  const started = now();
  const silentFor = await new Promise((resolve) => {
    const socket = tls.connect({ host: "127.0.0.1", port, rejectUnauthorized: false });
    socket.on("close", () => resolve(now() - started));
    socket.on("error", () => {});
    setTimeout(() => { socket.destroy(); resolve(-1); }, 20_000);
  });
  check("a silent TLS client is disconnected after about 10 s", silentFor >= 8000 && silentFor <= 13_000, `${silentFor} ms`);

  // More unauthenticated connections than one address may hold.
  const flood = await Promise.all(Array.from({ length: 200 }, () => new Promise((resolve) => {
    const opened = now();
    const socket = net_connect(port);
    socket.on("close", () => resolve(now() - opened));
    socket.on("error", () => {});
    setTimeout(() => { socket.destroy(); }, 4000);
  })));
  const shedAtOnce = flood.filter((ms) => ms < 1000).length;
  const after = (await state(a1)).mesh.peer_tls;
  check(
    "200 idle connections from one address: all but 64 are closed at once",
    shedAtOnce >= 130 && shedAtOnce <= 140 && after.connections_shed - before.connections_shed >= 130,
    `${shedAtOnce} closed within 1 s, connections_shed +${after.connections_shed - before.connections_shed}`,
  );
  check("/state counted the refused requests", after.unauthenticated_refused > before.unauthenticated_refused && after.handshakes_failed > before.handshakes_failed, JSON.stringify(after));
  await sleep(500);
  const cell = await createCell(b1, "after-flood");
  const response = await read(a1, cell.name);
  check("the node is healthy and still serves cross-node requests", (await healthy(a1)) && response.status === 200, `${response.status}`);
}
function net_connect(port) {
  return tls.connect({ host: "127.0.0.1", port, rejectUnauthorized: false });
}

// ── The certificate against the lease and the fleet secret ─────────────────

async function certificateChecks() {
  section("the certificate against the lease fingerprint and the fleet secret");
  const lease = JSON.parse(await s3get(bucket, "nodes/node-a1.json"));
  const secret = await s3get(bucket, "fleet/peer-auth.json");
  // A lease that is live for the length of the check, whatever a1 renews.
  const live = { ...lease, expires_ms: Date.now() + 120_000 };

  // The same fleet secret, and a lease that publishes another key.
  await s3put("fleet-pin", "fleet/peer-auth.json", secret);
  await s3put("fleet-pin", "nodes/node-a1.json", JSON.stringify({ ...live, peer_spki_sha256: "0".repeat(64) }));
  const pin = celld(bin, ["diagnose", "--bucket", "s3://fleet-pin", "--read-only", "--peer", "node-a1"]);
  check(
    "a node whose key is not the one in its live lease is refused",
    pin.code !== 0 && pin.out.includes("fingerprint=mismatch") && pin.out.includes("does not match the fingerprint"),
    pin.out.split("\n").find((line) => line.includes("node-a1"))?.slice(0, 230),
  );
  // Control: the unchanged lease in the same bucket is accepted.
  await s3put("fleet-pin", "nodes/node-a1.json", JSON.stringify(live));
  const match = celld(bin, ["diagnose", "--bucket", "s3://fleet-pin", "--read-only", "--peer", "node-a1"]);
  check("control: the unchanged lease is accepted", match.code === 0 && match.out.includes("fingerprint=match reachable=yes"), `exit ${match.code}`);

  // Another fleet: its own secret, and a copy of a1's lease.
  await s3put("fleet-other", "fleet/peer-auth.json", JSON.stringify({ version: 1, key: crypto.randomBytes(32).toString("hex") }));
  await s3put("fleet-other", "nodes/node-a1.json", JSON.stringify(live));
  const other = celld(bin, ["diagnose", "--bucket", "s3://fleet-other", "--read-only", "--peer", "node-a1"]);
  check(
    "a dialer that holds another fleet secret refuses the node (the reverse is the 401 above)",
    other.code !== 0 && other.out.includes("no fleet proof"),
    other.out.split("\n").find((line) => line.includes("node-a1"))?.slice(0, 200),
  );

  // A restart creates a new key. The peers read the lease again.
  const before = (await state(a2)).mesh.tls_peers.find((peer) => peer.node === "node-b2").peer_spki_sha256;
  const cell = await createCell(b2, "rotate");
  signal(b2, "SIGTERM");
  await waitExit(b2);
  startNode(b2);
  await waitHealthy(b2);
  const rotated = JSON.parse(await s3get(bucket, "nodes/node-b2.json")).peer_spki_sha256;
  check("a restarted node publishes a new key fingerprint", rotated !== before && /^[0-9a-f]{64}$/.test(rotated), `${before.slice(0, 12)} -> ${rotated.slice(0, 12)}`);
  const fresh2 = await createCell(b2, "rotate");
  await until("a2 to reach b2 under its new key", 30, async () => (await read(a2, fresh2.name)).status === 200);
  const seen = (await state(a2)).mesh.tls_peers.find((peer) => peer.node === "node-b2").peer_spki_sha256;
  const old = await read(a1, cell.name);
  check("peers follow the new fingerprint and requests cross again", seen === rotated && old.status === 200 && old.json.ids.includes("first"), `a2 holds ${seen.slice(0, 12)}`);
}

// ── Balancing stays inside a region ────────────────────────────────────────

async function balancing() {
  section("balancing stays inside a region");
  const cells = [];
  for (let index = 0; index < 48; index++) cells.push(await createCell(a1, "bal"));
  const first = await owners(cells);
  // Balancing can already have moved the first of them to a2.
  check("48 new cells start in the region that received them (lon)", first.every((owner) => regionOf(owner) === "lon"), [...new Set(first)].join(","));
  // The cells hibernate after CELLD_IDLE_EVICT_S, then balancing may move them.
  const settled = await until("balancing to move cells from a1 to a2", 120, async () => {
    const current = await owners(cells);
    const onA2 = current.filter((owner) => owner === "node-a2").length;
    return onA2 >= 12 ? current : null;
  }, 1000);
  // Let it run on: a fleet-wide balancer would now feed the empty region.
  await sleep(8000);
  const final = await owners(cells);
  const count = (name) => final.filter((owner) => owner === name).length;
  const totals = Object.fromEntries(await Promise.all(all.map(async (node) => [node.name, (await state(node)).owned_cells])));
  check(
    "cells moved from a1 to a2 and none left the region",
    count("node-a2") >= 12 && count("node-b1") + count("node-b2") === 0 && final.every((owner) => regionOf(owner) === "lon"),
    `a1=${count("node-a1")} a2=${count("node-a2")} b1=${count("node-b1")} b2=${count("node-b2")}; owned cells per node ${JSON.stringify(totals)}`,
  );
  check("the other region had room: it owns far fewer cells", totals["node-b1"] + totals["node-b2"] < totals["node-a1"] + totals["node-a2"] - 20, JSON.stringify(totals));
  const moved = (await state(a1)).rebalanced;
  check("a1 counts the moves as balancing", moved >= 12, `rebalanced=${moved}`);
  for (const cell of [cells[0], cells[47]]) {
    const response = await read(b1, cell.name);
    check(`a moved or kept cell still answers with its row (${cell.name})`, response.status === 200 && response.json.ids.includes("first"), `${response.status}`);
  }
  void settled;
}

// ── A drain prefers the same region ────────────────────────────────────────

async function drain() {
  section("a drain hands cells to the same region first, then to any live peer");
  const cells = [];
  for (let index = 0; index < 16; index++) cells.push(await createCell(a1, "drain"));
  // Keep them resident, so the drain has cells of both kinds.
  const before = await owners(cells);
  const mine = cells.filter((_, index) => before[index] === "node-a1");
  check("a1 owns the new cells", mine.length >= 8, `${mine.length} of 16`);
  signal(a1, "SIGTERM");
  const exit = await waitExit(a1, 90);
  const afterA1 = await owners(mine);
  check(
    "after SIGTERM a1, every one of its cells belongs to a2 (same region)",
    exit.code === 0 && afterA1.every((owner) => owner === "node-a2"),
    `exit ${JSON.stringify(exit)}; owners ${JSON.stringify(Object.fromEntries([...new Set(afterA1)].map((owner) => [owner, afterA1.filter((o) => o === owner).length])))}`,
  );
  const handoffs = nodeLog(a1).split("\n").filter((line) => line.includes("cell_handoff_accepted") && line.includes("successor_region"));
  const outside = handoffs.filter((line) => /successor_region="?waw/.test(line)).length;
  check("a1's log: every handoff of the drain went to region lon", handoffs.length > 0 && outside === 0, `${handoffs.length} handoffs, ${outside} to waw`);

  // With a1 gone, a2 is the last node of the region: its drain must leave it.
  signal(a2, "SIGTERM");
  const exit2 = await waitExit(a2, 90);
  const afterA2 = await owners(mine);
  check(
    "after SIGTERM a2 (last node of lon), the cells belong to waw nodes",
    exit2.code === 0 && afterA2.every((owner) => regionOf(owner) === "waw"),
    JSON.stringify(Object.fromEntries([...new Set(afterA2)].map((owner) => [owner, afterA2.filter((o) => o === owner).length]))),
  );
  for (const cell of [mine[0], mine.at(-1)]) {
    const response = await read(b1, cell.name);
    check(`${cell.name} answers from waw with its row`, response.status === 200 && response.json.ids.includes("first"), `${response.status}`);
  }
  startNode(a1);
  startNode(a2);
  await waitHealthy(a1);
  await waitHealthy(a2);
  check("a1 and a2 are back", true);
}

// ── A WebSocket across a handoff (0.6.3-fc.4) ──────────────────────────────

/** The ids in `sent` that the cell does not hold, read through `node`. */
async function missingFrom(node, cell, sent) {
  const stored = await until(`${cell} to answer through ${node.name}`, 30, async () => {
    const response = await read(node, cell);
    return response.status === 200 ? new Set(response.json.ids) : null;
  });
  return sent.filter((id) => !stored.has(id));
}

async function socketsAcrossAHandoff() {
  section("a WebSocket message sent before the 1012 close reaches the object");
  // The owner stops. One client is connected to the owner, one through a
  // node in the other region, which relays its socket to the owner. Both
  // send a message every 5 ms until they see the close.
  const cell = await warmCell(b1, "ws-owner");
  const direct = editor(b1, cell.name, "direct");
  const relayed = editor(a1, cell.name, "relayed");
  check("two sockets open on a cell of b1: one direct, one relayed by a1", (await direct.opened) && (await relayed.opened));
  await sleep(1000);
  signal(b1, "SIGTERM");
  const codes = await Promise.all([direct.closed, relayed.closed]);
  const exit = await waitExit(b1, 60);
  check("b1 stops; both sockets close with 1012", exit.code === 0 && codes.every((code) => code === 1012), `exit ${exit.code}, close codes ${codes}`);
  const lostDirect = await missingFrom(b2, cell.name, direct.sent);
  const lostRelayed = await missingFrom(b2, cell.name, relayed.sent);
  check(
    "every message a client sent on its open socket is stored, acknowledged or not",
    lostDirect.length === 0 && lostRelayed.length === 0,
    `direct: sent ${direct.sent.length}, acknowledged ${direct.acked.size}, lost ${lostDirect.length} ${lostDirect.slice(0, 3)}; ` +
      `relayed: sent ${relayed.sent.length}, acknowledged ${relayed.acked.size}, lost ${lostRelayed.length} ${lostRelayed.slice(0, 3)}`,
  );
  startNode(b1);
  await waitHealthy(b1);

  // The relaying node stops. The owner stays, and the relay must hand it
  // what the client sent before the client saw the relay's close.
  const kept = await warmCell(b2, "ws-relay");
  const through = editor(a2, kept.name, "through");
  check("a socket open through a2 on a cell of b2", await through.opened);
  await sleep(1000);
  signal(a2, "SIGTERM");
  const code = await through.closed;
  const exit2 = await waitExit(a2, 60);
  const lostThrough = await missingFrom(b2, kept.name, through.sent);
  check(
    "a2 stops; the socket it relayed closes with 1012 and no message is lost",
    exit2.code === 0 && code === 1012 && lostThrough.length === 0,
    `exit ${exit2.code}, close code ${code}, sent ${through.sent.length}, acknowledged ${through.acked.size}, lost ${lostThrough.length} ${lostThrough.slice(0, 3)}`,
  );
  check("the cell of the relayed socket stayed on b2", (await ownerOf(bucket, kept.cell)) === "node-b2");
  startNode(a2);
  await waitHealthy(a2);
}

// ── Reads in flight when their owner is lost (0.6.3-fc.4) ──────────────────

async function readsAcrossAnOwnerLoss() {
  section("D1 reads in flight when the owner of the database is killed");
  await call(a1, "/d1/put?id=reads");
  const record = (await s3list(bucket, "cells/")).find((key) => key.includes("D1Database") && key.endsWith("/own.json"));
  const owner = nodes.get(JSON.parse(await s3get(bucket, record)).node);
  const other = all.find((node) => node !== owner && node.region === owner.region);
  check("the database has an owner, and its region has a second node", Boolean(owner && other), `${owner?.name}, reads through ${other?.name}`);
  const before = (await state(other)).waits;
  let reading = true;
  const results = [];
  const reader = async () => {
    while (reading) {
      const response = await call(other, "/d1", 30_000);
      results.push({ status: response.status, ms: response.ms, text: response.status === 200 ? "" : response.text.slice(0, 120) });
    }
  };
  const readers = Array.from({ length: 8 }, reader);
  await sleep(1500);
  // The process dies with reads on the wire, and a new one answers the
  // tunnel handshake a second later: both failures that used to reach the
  // Worker as "remote RPC transport failed".
  signal(owner, "SIGKILL");
  await waitExit(owner, 10);
  await sleep(1000);
  startNode(owner);
  await waitHealthy(owner);
  await sleep(1500);
  reading = false;
  await Promise.all(readers);
  const failed = results.filter((result) => result.status !== 200);
  const after = (await state(other)).waits;
  check(
    "every read through the other node is answered, also the ones in flight at the kill",
    failed.length === 0,
    `${results.length} reads, ${failed.length} failed ${JSON.stringify(failed.slice(0, 3))}; slowest ${Math.max(...results.map((result) => result.ms))} ms; reads sent again ${after.reads_resent - before.reads_resent}`,
  );
  const written = await call(other, "/d1/put?id=after-loss", 30_000);
  check("the database takes a write afterwards", written.status === 200, `${written.status} ${written.text.slice(0, 80)}`);
}

// ── Every node restarts within seconds (0.6.3-fc.5) ────────────────────────

const agents = new Map();
/**
 * One GET on a keep-alive connection, as a proxy in front of the node sends
 * it. `timeout` when the node accepted the request and did not answer;
 * status 0 without it when there was no connection or it was lost.
 */
function attempt(node, pathAndQuery, timeoutMs) {
  if (!agents.has(node)) agents.set(node, new http.Agent({ keepAlive: true, maxSockets: 64 }));
  return new Promise((resolve) => {
    const started = now();
    const request = http.request(`${pub(node)}${pathAndQuery}`, { agent: agents.get(node) }, (response) => {
      const chunks = [];
      response.on("data", (chunk) => chunks.push(chunk));
      response.on("end", () => resolve({ status: response.statusCode, drain: response.headers["x-celld-drain"] ?? null, text: Buffer.concat(chunks).toString(), ms: now() - started }));
      response.on("error", (error) => resolve({ status: 0, text: String(error.code ?? error.message), ms: now() - started }));
    });
    request.setTimeout(timeoutMs, () => request.destroy(Object.assign(new Error("timeout"), { code: "TIMEOUT" })));
    request.on("error", (error) => resolve({ status: 0, timeout: error.code === "TIMEOUT", text: String(error.code ?? error.message), ms: now() - started }));
    request.end();
  });
}

async function restartAll() {
  section("every node restarts within seconds, under load");
  // What a supervisor with a proxy in front of each node does: `POST
  // /shutdown`, a new process at once, the next node when this one is
  // healthy. A request waits while its node refuses connections, and it is
  // sent again when a stopping node answers 503 with x-celld-drain. So each
  // new process gets its first requests in one burst, on one new isolate:
  // one of them creates the Worker's lazy promise and the others await it.
  const name = fresh("restart");
  await call(a1, "/d1/put?id=restart");
  const seeded = await put(a1, name, "first");
  check("a cell and the D1 table exist", seeded.status === 200, `${seeded.status} ${seeded.text.slice(0, 80)}`);
  const offsets = new Map(all.map((node) => [node, nodeLog(node).length]));
  const slowAfter = 5000;
  const stats = { requests: 0, failed: [], unanswered: [], slowest: 0, slowestTotal: 0 };
  let loading = true;
  const loop = async (node, pathAndQuery) => {
    while (loading) {
      const started = now();
      let last;
      for (;;) {
        last = await attempt(node, pathAndQuery, 20_000);
        stats.slowest = Math.max(stats.slowest, last.ms);
        if (last.ms >= slowAfter) stats.unanswered.push({ node: node.name, path: pathAndQuery, ms: last.ms, status: last.status, timeout: Boolean(last.timeout) });
        // Sent again only when it provably did not run or only reads: no
        // connection, a lost connection (every request here is a read), or
        // the drain answer of a stopping node.
        const again = (last.status === 0 && !last.timeout) || (last.status === 503 && last.drain);
        if (!again || !loading || now() - started > 60_000) break;
        await sleep(25);
      }
      stats.requests++;
      stats.slowestTotal = Math.max(stats.slowestTotal, now() - started);
      if (last.status !== 200 && loading) stats.failed.push({ node: node.name, path: pathAndQuery, status: last.status, text: last.text.slice(0, 100) });
      await sleep(5);
    }
  };
  const loops = [];
  for (const node of all) {
    for (let index = 0; index < 3; index++) loops.push(loop(node, "/lazy"), loop(node, `/lazy/${name}`));
  }
  await sleep(2000);
  const rounds = 3;
  const started = now();
  const perRound = [];
  for (let round = 0; round < rounds; round++) {
    const roundStarted = now();
    for (const node of [a1, b1, b2, a2]) {
      const response = await fetch(`${internal(node)}/shutdown`, { method: "POST", signal: AbortSignal.timeout(5000) }).catch((error) => error);
      if (!(response instanceof Response) || !response.ok) throw new Error(`POST /shutdown on ${node.name}: ${response.status ?? response}`);
      const exit = await waitExit(node, 60);
      if (exit.code !== 0) throw new Error(`${node.name} exited with ${JSON.stringify(exit)}`);
      startNode(node);
      await waitHealthy(node);
    }
    perRound.push(now() - roundStarted);
    await sleep(3000);
  }
  // A request that a node accepted and does not answer runs into its 20 s
  // timeout: wait for it rather than cut it off.
  await sleep(1000);
  loading = false;
  await Promise.all(loops);
  check(`the four nodes restarted ${rounds} times in sequence`, true, `${perRound.map((ms) => `${(ms / 1000).toFixed(1)} s`).join(", ")}; ${stats.requests} requests in ${((now() - started) / 1000).toFixed(0)} s`);
  check(
    "no request waited 5 seconds for the answer of a node that had accepted it",
    stats.unanswered.length === 0,
    `slowest answer ${stats.slowest} ms, slowest request with its waits for a restarting node ${stats.slowestTotal} ms; ${stats.unanswered.length} over 5 s ${JSON.stringify(stats.unanswered.slice(0, 3))}`,
  );
  const waited = all.filter((node) => nodeLog(node).slice(offsets.get(node)).includes('event="handler_wait_slow"'));
  check("no request waited on a promise of another request for a second (handler_wait_slow)", waited.length === 0, waited.map((node) => node.name).join(", "));
  check("every request was answered 200", stats.failed.length === 0, `${stats.failed.length} failed ${JSON.stringify(stats.failed.slice(0, 3))}`);
  for (const node of all) await waitHealthy(node);
}

// ── An acknowledgement needs a copy outside the region, or the bucket ─────

/** Cells that `node` owns and holds in memory right now. */
async function warmCell(node, prefix) {
  for (let attempt = 0; attempt < 40; attempt++) {
    const cell = await createCell(node, prefix);
    if ((await ownerOf(bucket, cell.cell)) === node.name) return cell;
  }
  throw new Error(`no cell stays on ${node.name}`);
}

async function spreadWaits() {
  section("spread region: an acknowledgement needs a copy outside the region, or the bucket");
  // A node that started first can hold one follower until the next
  // maintenance pass (30 s) recruits the second.
  const ready = await until("a1 to hold a follower in waw and one in lon", 120, async () => {
    const current = await spread(a1);
    return current.effective === "region" && current.ensemble.length === 2 && current.ensemble.some((member) => member.region === "waw") ? current : null;
  });
  check(
    "a1 (region lon, spread region): the ensemble holds a follower in waw, and one in lon",
    ready.ensemble.length === 2 && ready.ensemble.some((member) => member.region === "lon"),
    JSON.stringify(ready.ensemble),
  );
  const auto = await until("a2 (auto) to resolve to region", 60, async () => {
    const current = await spread(a2);
    return current.setting === "auto" && current.effective === "region" && current.ensemble.some((member) => member.region === "waw") ? current : null;
  });
  check("a2 (default auto, two live regions): effective spread is region", true, JSON.stringify(auto.ensemble));

  const onA1 = await warmCell(a1, "spread-a1");
  const onA2 = await warmCell(a2, "spread-a2");
  const proofsBefore = (await spread(a1)).fleet_proofs;
  for (let index = 0; index < 10; index++) await put(a1, onA1.name, `warm${index}`);
  const proofsAfter = (await spread(a1)).fleet_proofs;
  check("writes on a1 are acknowledged on follower disks (fleet proofs)", proofsAfter > proofsBefore, `fleet_proofs ${proofsBefore} -> ${proofsAfter}`);

  // 1. Followers present, bucket frozen: the acknowledgement does not need
  //    the bucket.
  await put(a1, onA1.name, "pre1");
  freezeS3(true);
  const fast = await put(a1, onA1.name, "bucket-frozen", 2500);
  freezeS3(false);
  check("bucket frozen, waw follower alive: the write is acknowledged without the bucket", fast.status === 200 && fast.ms < 2000, `${fast.status} in ${fast.ms} ms`);

  // 2. The other region stops answering. Its leases run out.
  signal(b1, "SIGSTOP");
  signal(b2, "SIGSTOP");
  const slowStart = now();
  const during = await put(a1, onA1.name, "waw-frozen", 30_000);
  check("waw frozen: a write on a1 is still acknowledged (through the bucket)", during.status === 200, `${during.status} in ${now() - slowStart} ms`);
  const waiting = await until("a1 to report that it waits for a follower outside lon", 60, async () => {
    const current = await spread(a1);
    return current.effective === "region" && current.ensemble.length === 0 && current.waiting_for_outside_follower ? current : null;
  });
  check("a1 (spread region): no ensemble, although a2 in its own region is alive", true, JSON.stringify(waiting));
  const any = await until("a2 (auto) to fall back to any", 60, async () => {
    const current = await spread(a2);
    return current.effective === "any" && current.ensemble.length === 1 && current.ensemble[0].node === "node-a1" ? current : null;
  });
  check("a2 (auto, one live region): effective spread is any, its follower is a1", true, JSON.stringify(any.ensemble));

  // 3. Now the bucket freezes too. a1 may acknowledge only through the
  //    bucket; a2 may acknowledge through its follower.
  await put(a1, onA1.name, "pre2");
  await put(a2, onA2.name, "pre2");
  await sleep(300);
  freezeS3(true);
  const frozenAt = now();
  let strictDone = null;
  const strict = put(a1, onA1.name, "needs-bucket", 30_000).then((response) => { strictDone = now(); return response; });
  const control = await put(a2, onA2.name, "needs-follower", 2500);
  await sleep(Math.max(0, 2500 - (now() - frozenAt)));
  const stillWaiting = strictDone === null;
  freezeS3(false);
  const thawedAt = now();
  const late = await strict;
  check("control, a2 (any): acknowledged by its in-region follower while the bucket is frozen", control.status === 200 && control.ms < 2000, `${control.status} in ${control.ms} ms`);
  check(
    "a1 (region): the write waits while waw and the bucket are frozen, and is acknowledged when the bucket returns",
    stillWaiting && late.status === 200 && strictDone >= thawedAt,
    `not acknowledged after 2500 ms; acknowledged ${strictDone - thawedAt} ms after the bucket returned`,
  );
  const rows = await read(a1, onA1.name);
  check("every acknowledged row is there", ["bucket-frozen", "waw-frozen", "needs-bucket"].every((id) => rows.json?.ids.includes(id)), `${rows.status}`);

  // 4. The frozen nodes return: they find their leases gone, fence
  //    themselves and exit, and a supervisor starts them again.
  signal(b1, "SIGCONT");
  signal(b2, "SIGCONT");
  const exits = [await waitExit(b1, 60), await waitExit(b2, 60)];
  check("thawed nodes fence themselves and exit (code 3)", exits.every((exit) => exit.code === 3), JSON.stringify(exits));
  startNode(b1);
  startNode(b2);
  await waitHealthy(b1);
  await waitHealthy(b2);
  const again = await until("a1 to hold a follower outside lon again", 90, async () => {
    const current = await spread(a1);
    return current.ensemble.some((member) => member.region === "waw") && !current.waiting_for_outside_follower ? current : null;
  });
  check("waw is back: a1 recruits a follower there again", true, JSON.stringify(again.ensemble));
}

// ── A whole region is lost ─────────────────────────────────────────────────

async function regionLoss() {
  section("kill -9 a whole region right after acknowledged writes");
  for (const node of [a1, a2]) {
    await until(`${node.name} to hold a follower in waw`, 90, async () => {
      const current = await spread(node);
      return current.effective === "region" && current.ensemble.some((member) => member.region === "waw");
    });
  }
  const cells = [];
  for (let index = 0; index < 6; index++) cells.push({ ...(await warmCell(index % 2 ? a2 : a1, "loss")), node: index % 2 ? a2 : a1, acked: ["first"] });
  check("six cells in lon, three on each node", true, cells.map((cell) => cell.name).join(" "));

  let writing = true;
  let frozen = false;
  let ackedWhileFrozen = 0;
  const d1Acked = [];
  let counter = 0;
  const writer = async (cell) => {
    while (writing) {
      const id = `w${counter++}`;
      const wasFrozen = frozen;
      const response = await put(cell.node, cell.name, id, 5000);
      if (response.status === 200) {
        cell.acked.push(id);
        if (wasFrozen && frozen) ackedWhileFrozen++;
      }
    }
  };
  const d1Writer = async () => {
    while (writing) {
      const id = `d${counter++}`;
      const response = await call(a1, `/d1/put?id=${id}`, 5000);
      if (response.status === 200) d1Acked.push(id);
      await sleep(20);
    }
  };
  const writers = [...cells.map(writer), d1Writer()];
  await sleep(2500);
  // From here on nothing reaches the bucket: every acknowledgement rests on
  // follower disks alone.
  freezeS3(true);
  frozen = true;
  await sleep(1200);
  signal(a1, "SIGKILL");
  signal(a2, "SIGKILL");
  writing = false;
  await Promise.all(writers);
  frozen = false;
  freezeS3(false);
  const total = cells.reduce((sum, cell) => sum + cell.acked.length, 0);
  check("writes were acknowledged while the bucket was frozen, then lon was killed", ackedWhileFrozen > 20, `${total} acknowledged writes on 6 cells, ${ackedWhileFrozen} of them with the bucket frozen; ${d1Acked.length} D1 writes`);

  const started = now();
  let missing = 0;
  for (const cell of cells) {
    const response = await until(`${cell.name} to answer from waw`, 120, async () => {
      const current = await read(cells.indexOf(cell) % 2 ? b2 : b1, cell.name, 30_000);
      return current.status === 200 ? current : null;
    }, 500);
    const have = new Set(response.json.ids);
    const lost = cell.acked.filter((id) => !have.has(id));
    missing += lost.length;
    if (lost.length) note(`${cell.name}: missing ${lost.slice(0, 5).join(",")}`);
  }
  check("every acknowledged write is read back from waw", missing === 0, `${total} writes, ${missing} missing; cells available ${now() - started} ms after the kill`);
  const d1 = await until("D1 to answer from waw", 120, async () => {
    const current = await call(b1, "/d1", 30_000);
    return current.status === 200 ? current : null;
  }, 500);
  const d1Have = new Set(d1.json.ids);
  check("every acknowledged D1 write is read back from waw", d1Acked.every((id) => d1Have.has(id)), `${d1Acked.length} writes`);
  const ownersNow = await owners(cells);
  check("the cells now belong to waw nodes", ownersNow.every((owner) => regionOf(owner) === "waw"), [...new Set(ownersNow)].join(","));

  // The site returns.
  startNode(a1);
  startNode(a2);
  await waitHealthy(a1, 120);
  await waitHealthy(a2, 120);
  const back = await read(a1, cells[0].name);
  // A write that was in flight at the kill can be there too: a missing
  // acknowledgement does not prove a write absent.
  const have = new Set(back.json?.ids ?? []);
  check("lon returns: its nodes rejoin and serve the cells through waw", back.status === 200 && cells[0].acked.every((id) => have.has(id)), `${back.status}, ${have.size} rows for ${cells[0].acked.length} acknowledged writes`);
  void base; void internal; void s3list;
}

// ── An idle tunnel whose path died without a reset (0.6.3-fc.4) ────────────

async function deadTunnel() {
  section("an idle peer tunnel whose path died silently");
  // A fifth node that peers reach only through a relay, as through an
  // ingress or a NAT. Its region has no other node, so every call to its
  // cells crosses the relay over TLS.
  const relayPort = base + 58;
  const path = await relay(relayPort, base + 41 + 4);
  const c1 = defineNode("node-c1", 4, { ...common, region: "ber", peerAdvertise: relayPort, env });
  startNode(c1);
  await waitHealthy(c1);
  const cell = await warmCell(c1, "tunnel");
  for (let index = 0; index < 3; index++) await read(b1, cell.name);
  const warm = await read(b1, cell.name);
  check("b1 reads a cell of c1 through the relay", warm.status === 200, `${warm.status} in ${warm.ms} ms`);
  // The pooled tunnels sit idle, then every open connection goes silent.
  await sleep(3000);
  const before = (await state(b1)).waits;
  path.blackhole();
  const reads = await Promise.all([read(b1, cell.name, 15_000), read(b1, cell.name, 15_000), put(b1, cell.name, "after", 15_000)]);
  const after = (await state(b1)).waits;
  check(
    "calls after the path died are answered on a new tunnel, in under 2 s",
    reads.every((response) => response.status === 200 && response.ms < 2000) && after.tunnel_probes_failed > before.tunnel_probes_failed,
    `${reads.map((response) => `${response.status} in ${response.ms} ms`).join(", ")}; probes failed ${after.tunnel_probes_failed - before.tunnel_probes_failed}`,
  );
  check("/state reports the waits of forwarded calls", ["route_over_1s", "tunnel_over_1s", "tunnel_timed_out", "owner_answer_over_1s", "reads_resent"].every((key) => Number.isInteger(after[key])), JSON.stringify(after));
  signal(c1, "SIGTERM");
  await waitExit(c1, 60);
  path.close();
}
