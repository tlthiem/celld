// scripts/fleet-test.sh upgrade: three nodes roll from upstream v0.6.3 to
// 0.6.3-fc.1 to this build, then get their peer listeners and region labels
// node by node, all under load.
//
// The load is a client behind a load balancer: it sends each request to a
// node whose health check passes, and sends it once more to another node
// when the first answers 503 or closes the connection. A request that still
// fails is counted. The first phase restarts v0.6.3 nodes with v0.6.3, which
// is what a rolling restart costs without any version change.
import path from "node:path";
import {
  call, celld, check, defineNode, healthy, nodeLog, note, now, root, s3get, section, signal, sleep, startNode, startS3,
  state, until, waitExit, waitHealthy,
} from "./lib.mjs";

const current = process.env.CELLD ?? path.join(root, "target/lab/celld");
const upstream = process.env.CELLD_UPSTREAM;
const fc1 = process.env.CELLD_FC1;
const bucket = "fleet";
const env = { CELLD_IDLE_EVICT_S: "5", CELLD_REBALANCE_INTERVAL_MS: "2000", CELLD_READY_FLEET_GATE_MS: "30000" };

const fleet = ["node-1", "node-2", "node-3"].map((name, index) => defineNode(name, index, { bin: upstream, bucket, env }));
const regions = ["lon", "lon", "waw"];

// ── The load ───────────────────────────────────────────────────────────────

const cells = Array.from({ length: 24 }, (_, index) => ({ name: `up-${process.pid}-${index}`, acked: [] }));
const d1Acked = [];
const up = new Set();
let running = true;
let counter = 0;
let stats;
const resetStats = () => (stats = { ok: 0, retried: 0, failed: 0, failures: {}, slowest: 0 });
resetStats();

async function healthLoop() {
  while (running) {
    await Promise.all(fleet.map(async (node) => ((await healthy(node)) ? up.add(node) : up.delete(node))));
    await sleep(200);
  }
}

/** One request as a load balancer sends it: a second node on 503 or a closed connection. */
async function balanced(pathAndQuery) {
  const order = [...up].sort(() => Math.random() - 0.5);
  let last = { status: -1, text: "no healthy node" };
  for (const [attempt, node] of order.slice(0, 2).entries()) {
    last = await call(node, pathAndQuery, 25_000);
    stats.slowest = Math.max(stats.slowest, last.ms);
    if (last.status === 200) {
      if (attempt > 0) stats.retried++;
      else stats.ok++;
      return true;
    }
    if (last.status !== 503 && last.status !== 0) break;
  }
  stats.failed++;
  const reason = `${last.status} ${String(last.text).slice(0, 60)}`;
  stats.failures[reason] = (stats.failures[reason] ?? 0) + 1;
  return false;
}

async function loadLoop() {
  while (running) {
    const id = `i${counter++}`;
    if (counter % 10 === 0) {
      if (await balanced(`/d1/put?id=${id}`)) d1Acked.push(id);
    } else {
      const cell = cells[Math.floor(Math.random() * cells.length)];
      if (await balanced(`/cell/${cell.name}/put?id=${id}`)) cell.acked.push(id);
    }
    await sleep(20);
  }
}

/** Every acknowledged write, read back through every node. */
async function verify(label) {
  let missing = 0;
  let total = 0;
  for (const [index, cell] of cells.entries()) {
    const node = fleet[index % fleet.length];
    const response = await until(`${cell.name} through ${node.name}`, 60, async () => {
      const read = await call(node, `/cell/${cell.name}`);
      return read.status === 200 ? read : null;
    });
    const have = new Set(response.json.ids);
    total += cell.acked.length;
    missing += cell.acked.filter((id) => !have.has(id)).length;
  }
  const d1 = await call(fleet[0], "/d1");
  const d1Have = new Set(d1.json?.ids ?? []);
  const d1Missing = d1Acked.filter((id) => !d1Have.has(id)).length;
  check(`${label}: every acknowledged write is there`, missing === 0 && d1Missing === 0, `${total} Durable Object writes and ${d1Acked.length} D1 writes, ${missing + d1Missing} missing`);
}

/** Restart every node, one at a time, into `change(node)`. */
async function roll(label, change) {
  resetStats();
  const started = now();
  for (const node of fleet) {
    signal(node, "SIGTERM");
    const exit = await waitExit(node, 120);
    if (exit.code !== 0) note(`${node.name} exited ${JSON.stringify(exit)}`);
    change(node);
    startNode(node);
    await waitHealthy(node, 180);
    // The gap an orchestrator leaves before it takes the next node.
    await sleep(4000);
  }
  await sleep(3000);
  const result = { ...stats, seconds: Math.round((now() - started) / 1000) };
  note(`${label}: ${result.ok + result.retried + result.failed} requests in ${result.seconds} s, ${result.retried} answered by a second node, ${result.failed} failed, slowest ${result.slowest} ms${result.failed ? ` ${JSON.stringify(result.failures)}` : ""}`);
  await verify(label);
  return result;
}

export async function run() {
  if (!upstream || !fc1) throw new Error("set CELLD_UPSTREAM (a v0.6.3 binary) and CELLD_FC1 (a 0.6.3-fc.1 binary)");
  section("start: three nodes of upstream v0.6.3, load");
  for (const [name, bin] of [["upstream", upstream], ["fc.1", fc1], ["this build", current]]) {
    note(`${name}: ${celld(bin, ["--version"]).out.split("\n").find((line) => line.startsWith("celld "))}`);
  }
  await startS3([bucket]);
  const deployed = celld(upstream, ["deploy", ".", "--bucket", `s3://${bucket}`], path.join(root, "scripts/fleet-test/worker"));
  check("deploy with the v0.6.3 binary", deployed.code === 0, deployed.out.trim().split("\n").at(-1));
  for (const node of fleet) startNode(node);
  for (const node of fleet) await waitHealthy(node);
  healthLoop();
  await until("the health checks", 10, () => up.size === 3);
  for (const cell of cells) {
    if (await balanced(`/cell/${cell.name}/put?id=first`)) cell.acked.push("first");
  }
  loadLoop();
  await sleep(5000);
  check("load runs on three v0.6.3 nodes", stats.failed === 0 && stats.ok > 50, JSON.stringify(stats));

  section("rolling restarts under load");
  const baseline = await roll("v0.6.3 -> v0.6.3 (no change, the baseline)", () => {});
  const hop1 = await roll("v0.6.3 -> 0.6.3-fc.1", (node) => { node.bin = fc1; });
  const hop2 = await roll("0.6.3-fc.1 -> this build, no peer listener", (node) => { node.bin = current; });
  const lease = JSON.parse(await s3get(bucket, "nodes/node-1.json"));
  check(
    "this build without the new settings writes no new lease field",
    !("region" in lease) && !("peer_addr" in lease) && !("peer_spki_sha256" in lease),
    Object.keys(lease).join(","),
  );
  const hop3 = await roll("this build: peer listener and region enabled node by node", (node) => {
    node.peer = true;
    node.region = regions[node.index];
  });
  const same = await roll("this build with peer listeners -> the same (steady state)", () => {});

  const scoped = await roll("this build: CELLD_PEER_TLS=cross-region node by node", (node) => {
    node.env = { ...node.env, CELLD_PEER_TLS: "cross-region" };
  });
  const transports = Object.fromEntries((await state(fleet[0])).mesh.tls_peers.filter((peer) => peer.node !== "node-1").map((peer) => [peer.node, peer.transport]));
  check(
    "cross-region: node-1 (lon) reaches node-2 (lon) at its internal address and node-3 (waw) over TLS",
    transports["node-2"] === "plain" && transports["node-3"] === "tls",
    JSON.stringify(transports),
  );

  // An operator command that runs beside node-1 inherits its settings.
  const beside = celld(current, ["diagnose", "--bucket", `s3://${bucket}`, "--read-only", "--node-region", "lon"], undefined, { CELLD_PEER_TLS: "cross-region" });
  const besideLines = beside.out.split("\n").filter((line) => line.includes("peer node-"));
  check(
    "celld diagnose beside a lon node: plain to lon, TLS to waw",
    beside.code === 0 && besideLines.filter((line) => line.includes("transport=plain reachable=yes region=lon")).length === 2 &&
      besideLines.filter((line) => line.includes("transport=tls fingerprint=match reachable=yes region=waw")).length === 1,
    `exit ${beside.code}`,
  );

  section("results");
  const mixed = nodeLog(fleet[0]).split("\n").filter((line) => line.includes("peer_transport_mixed")).length;
  check("the first node with a listener said which peers it still reaches without TLS", mixed >= 2, `${mixed} notes`);
  const diagnose = celld(current, ["diagnose", "--bucket", `s3://${bucket}`, "--read-only"]);
  const lines = diagnose.out.split("\n").filter((line) => line.includes("peer node-"));
  check("after the last hop every node is reached over TLS", diagnose.code === 0 && lines.length === 3 && lines.every((line) => line.includes("transport=tls fingerprint=match reachable=yes")), `exit ${diagnose.code}`);
  const mesh = (await state(fleet[0])).mesh;
  check("node-1 reports its region and a follower outside it", mesh.region === "lon" && mesh.durability_spread.effective === "region", JSON.stringify(mesh.durability_spread));
  // v0.6.3 fails a request now and then when one of its own nodes stops
  // (docs/fork.md, "Lifecycle"), so the hop away from it is held to the
  // baseline with a small allowance, and the hops between fork builds to
  // zero.
  check(
    "v0.6.3 -> fc.1 failed no more requests than a v0.6.3 restart without a version change (allowance 2)",
    hop1.failed <= baseline.failed + 2,
    `baseline ${baseline.failed}, hop ${hop1.failed}`,
  );
  check(
    "fc.1 -> this build, enabling the listeners, the steady state, and the TLS scope change: no failed request",
    hop2.failed === 0 && hop3.failed === 0 && same.failed === 0 && scoped.failed === 0,
    `fc.1->this ${hop2.failed}; listeners on ${hop3.failed}; steady ${same.failed}; cross-region ${scoped.failed}`,
  );
  running = false;
  await sleep(500);
}
