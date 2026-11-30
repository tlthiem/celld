// scripts/fleet-test.sh coldstart: every node of a fleet stops, all start
// again at the same instant, and clients that waited for the fleet come back
// at once, while counters in Durable Objects answer every increment with the
// new value. A value answered twice is an acknowledged write that a second
// writer of the cell lost.
//
// Four nodes in two regions with TLS peer listeners. The nodes stop one after
// the other, site by site, as a fleet-wide freeze stops them: the last one
// has no peer left to hand its cells to and publishes them as unowned. At the
// start every node then claims the same unowned cells for the same requests,
// so the claims race on the ownership records. A store that answers a read
// overlapping a write with the new ETag and the old body (versitygw 1.8.0,
// posix, the S3 server of this test) let two nodes win one epoch there
// before 0.6.3-fc.7.
import path from "node:path";
import http from "node:http";
import {
  check, defineNode, healthy, internal, note, now, pub, root, section, sleep, startNode, startS3, until, waitExit, celld,
} from "./lib.mjs";

const bin = process.env.CELLD ?? path.join(root, "target/lab/celld");
const bucket = "fleet";
const rounds = Number(process.env.FLEET_TEST_ROUNDS ?? 5);
const env = {
  CELLD_TTL_MS: "4000",
  CELLD_RECOVER_OWN_LEASE: "1",
  CELLD_PEER_TLS: "cross-region",
  CELLD_READY_FLEET_GATE_MS: "20000",
};
// Stop order: one site, then the other. Start order: all at once.
const fleet = [
  defineNode("fra-a", 0, { bin, bucket, peer: true, region: "fra", env }),
  defineNode("fra-b", 1, { bin, bucket, peer: true, region: "fra", env }),
  defineNode("waw-a", 2, { bin, bucket, peer: true, region: "waw", env }),
  defineNode("waw-b", 3, { bin, bucket, peer: true, region: "waw", env }),
];

const counters = Array.from({ length: 24 }, (_, index) => `count-${process.pid}-${index}`);
const agents = new Map();
function send(node, pathAndQuery) {
  if (!agents.has(node)) agents.set(node, new http.Agent({ keepAlive: true, maxSockets: 64 }));
  return new Promise((resolve) => {
    const request = http.request(`${pub(node)}${pathAndQuery}`, { agent: agents.get(node) }, (response) => {
      const chunks = [];
      response.on("data", (chunk) => chunks.push(chunk));
      response.on("end", () => resolve({ status: response.statusCode, text: Buffer.concat(chunks).toString() }));
      response.on("error", () => resolve({ status: 0, text: "" }));
    });
    request.setTimeout(20_000, () => request.destroy(new Error("timeout")));
    request.on("error", () => resolve({ status: 0, text: "" }));
    request.end();
  });
}

export async function run() {
  section("start: S3, deploy, four nodes (fra: a b, waw: a b)");
  await startS3([bucket]);
  const deployed = celld(bin, ["deploy", ".", "--bucket", `s3://${bucket}`], path.join(root, "scripts/fleet-test/worker"));
  check("deploy the Worker", deployed.code === 0, deployed.out.trim().split("\n").at(-1));
  // The first starts are staggered: four first nodes at once race on
  // creating the fleet's peer secret.
  for (const node of fleet) {
    startNode(node);
    await sleep(500);
  }
  for (const node of fleet) await until(`${node.name} healthy`, 90, () => healthy(node));

  // Every acknowledged value per counter, with the node and the round.
  const acks = new Map(counters.map((name) => [name, []]));
  const routable = new Set(fleet);
  let round = -1;
  let loading = true;
  let requests = 0;
  const loop = async (index) => {
    const name = counters[index % counters.length];
    while (loading) {
      const nodes = fleet.filter((node) => routable.has(node));
      if (nodes.length === 0) {
        await sleep(20);
        continue;
      }
      const node = nodes[Math.floor(Math.random() * nodes.length)];
      const response = await send(node, `/cell/${name}/inc`);
      requests++;
      if (response.status === 200) acks.get(name).push({ n: JSON.parse(response.text).n, node: node.name, round });
      else await sleep(50);
    }
  };
  const loops = Array.from({ length: 48 }, (_, index) => loop(index));

  const perRound = [];
  for (round = 0; round < rounds; round++) {
    section(`round ${round + 1} of ${rounds}: every node stops, all start at once`);
    await sleep(5000);
    const started = now();
    for (const node of fleet) {
      routable.delete(node);
      const response = await fetch(`${internal(node)}/shutdown`, { method: "POST", signal: AbortSignal.timeout(5000) }).catch((error) => error);
      if (!(response instanceof Response) || !response.ok) throw new Error(`POST /shutdown on ${node.name}: ${response.status ?? response}`);
      const exit = await waitExit(node, 90);
      if (exit.code !== 0) throw new Error(`${node.name} exited with ${JSON.stringify(exit)}`);
    }
    for (const node of fleet) startNode(node);
    await until("every node healthy", 120, async () => (await Promise.all(fleet.map((node) => healthy(node)))).every(Boolean), 100);
    for (const node of fleet) routable.add(node);
    perRound.push(now() - started);
    await sleep(10_000);
  }
  loading = false;
  await Promise.all(loops);
  note(`${requests} requests, rounds took ${perRound.map((ms) => `${(ms / 1000).toFixed(1)} s`).join(", ")}`);

  const twice = [];
  for (const [name, list] of acks) {
    const seen = new Map();
    for (const ack of list) {
      if (seen.has(ack.n)) twice.push({ name, n: ack.n, first: seen.get(ack.n), again: ack });
      else seen.set(ack.n, ack);
    }
  }
  const badRounds = new Set(twice.map((entry) => entry.again.round));
  check(
    `no value was acknowledged twice (${rounds} full restarts)`,
    twice.length === 0,
    `${[...acks.values()].reduce((sum, list) => sum + list.length, 0)} acknowledged; ${twice.length} twice, in ${badRounds.size} of ${rounds} restarts ${JSON.stringify(twice.slice(0, 2))}`,
  );
  const lower = [];
  for (const [name, list] of acks) {
    const highest = list.reduce((max, ack) => Math.max(max, ack.n), 0);
    for (const node of fleet) {
      const response = await send(node, `/cell/${name}/count`);
      const n = response.status === 200 ? JSON.parse(response.text).n : null;
      if (n === null || n < highest) lower.push({ name, node: node.name, n, highest });
    }
  }
  check("every node reads every counter at or above its highest acknowledged value", lower.length === 0, JSON.stringify(lower.slice(0, 3)));
}
