// scripts/fleet-test.sh outage: the bucket stalls while counters in Durable
// Objects keep answering, so the last acknowledged writes exist only on the
// nodes' disks. Then every node dies at once (SIGKILL, as at a power loss)
// and the fleet stays down for longer than the recovery grace of 0.6.3-fc.7,
// three lease lifetimes after the leases expired. The nodes start one after
// the other, as hosts do after an outage.
//
// The first node to start recovers its predecessor's node log before it
// serves, and the followers of that log are the nodes that have not started
// yet. Up to 0.6.3-fc.7 recovery took a follower whose lease had expired more
// than three lifetimes ago and that did not answer for gone, declared a
// bounded loss, and restored the cells without the writes that the followers'
// disks still held: a value answered twice. A follower that does not answer
// must keep recovery waiting, however long ago its lease expired.
import path from "node:path";
import http from "node:http";
import fs from "node:fs";
import {
  check, defineNode, freezeS3, healthy, note, now, pub, root, section, signal, sleep, startNode, startS3, until, waitExit,
  celld, work,
} from "./lib.mjs";

const bin = process.env.CELLD ?? path.join(root, "target/lab/celld");
const bucket = "fleet";
const ttlMs = 4000;
// fc.7 judged a follower gone 3 x TTL (at least 20 s) after its lease expired.
const outageMs = Number(process.env.FLEET_TEST_OUTAGE_MS ?? ttlMs + 20_000 + 8_000);
const env = {
  CELLD_TTL_MS: String(ttlMs),
  CELLD_PEER_TLS: "cross-region",
};
const fleet = [
  defineNode("fra-a", 0, { bin, bucket, peer: true, region: "fra", env }),
  defineNode("fra-b", 1, { bin, bucket, peer: true, region: "fra", env }),
  defineNode("fra-c", 2, { bin, bucket, peer: true, region: "fra", env }),
];

const counters = Array.from({ length: 24 }, (_, index) => `outage-${process.pid}-${index}`);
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
  section("start: S3, deploy, three nodes");
  await startS3([bucket]);
  const deployed = celld(bin, ["deploy", ".", "--bucket", `s3://${bucket}`], path.join(root, "scripts/fleet-test/worker"));
  check("deploy the Worker", deployed.code === 0, deployed.out.trim().split("\n").at(-1));
  for (const node of fleet) {
    startNode(node);
    await sleep(500);
  }
  for (const node of fleet) await until(`${node.name} healthy`, 90, () => healthy(node));

  const acks = new Map(counters.map((name) => [name, []]));
  const routable = new Set(fleet);
  let phase = "before";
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
      if (response.status === 200) acks.get(name).push({ n: JSON.parse(response.text).n, node: node.name, phase });
      else await sleep(50);
    }
  };
  const loops = Array.from({ length: 48 }, (_, index) => loop(index));

  section("load, then the bucket stalls and every node dies");
  await sleep(8000);
  freezeS3(true);
  phase = "stalled";
  await sleep(1500);
  for (const node of fleet) {
    routable.delete(node);
    signal(node, "SIGKILL");
  }
  for (const node of fleet) await waitExit(node, 10);
  const killed = now();
  phase = "down";
  freezeS3(false);
  const stalled = [...acks.values()].reduce((sum, list) => sum + list.filter((ack) => ack.phase === "stalled").length, 0);
  check("writes were acknowledged while the bucket stalled", stalled > 0, `${stalled} acknowledged`);

  section(`the fleet stays down ${(outageMs / 1000).toFixed(0)} s, then the nodes start one after the other`);
  await sleep(Math.max(0, killed + outageMs - now()));
  phase = "after";
  startNode(fleet[0]);
  await sleep(3000);
  for (const node of fleet.slice(1)) startNode(node);
  await until("every node healthy", 180, async () => (await Promise.all(fleet.map((node) => healthy(node)))).every(Boolean), 100);
  for (const node of fleet) routable.add(node);
  await sleep(10_000);
  loading = false;
  await Promise.all(loops);
  note(`${requests} requests`);

  const twice = [];
  for (const [name, list] of acks) {
    const seen = new Map();
    for (const ack of list) {
      if (seen.has(ack.n)) twice.push({ name, n: ack.n, first: seen.get(ack.n), again: ack });
      else seen.set(ack.n, ack);
    }
  }
  check(
    "no value was acknowledged twice",
    twice.length === 0,
    `${[...acks.values()].reduce((sum, list) => sum + list.length, 0)} acknowledged; ${twice.length} twice ${JSON.stringify(twice.slice(0, 2))}`,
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
  const declared = fleet.filter((node) => /declared bounded loss/.test(fs.readFileSync(path.join(work, "logs", `${node.name}.log`), "utf8")));
  check("no node declared a bounded loss", declared.length === 0, declared.map((node) => node.name).join(", "));
}
