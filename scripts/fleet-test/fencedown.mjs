// scripts/fleet-test.sh fencedown: nodes that fence stay down, as containers
// without a restart policy do. One node (a, the lost site) stops answering,
// then the bucket stalls under load: the other three acknowledge writes on
// their followers alone, cannot renew their leases, and fence. They are not
// started again. Long after their leases expired a starts again, alone, and
// clients send every request to it.
//
// A survivor whose followers were the two other survivors holds the only
// copies of its last acknowledged writes on their disks, and both are down.
// a must not restore such a cell from the bucket: that hands out values the
// fleet already acknowledged. Up to 0.6.3-fc.7 recovery counted a follower
// that did not answer and whose lease had expired more than
// max(3 x CELLD_TTL_MS, 20 s) ago as gone, declared a bounded loss and
// restored the cell from the bucket; a three-site rig without a restart
// policy showed duplicate counter values that way (2 December 2026). From
// 0.6.3-fc.8 only an answer settles a follower's fate: the cell waits until
// a follower is back, then answers with every acknowledged write.
import fs from "node:fs";
import http from "node:http";
import path from "node:path";
import {
  celld, check, defineNode, freezeS3, healthy, internal, note, now, ownerOf, pub, root, section, signal, sleep, startNode, startS3,
  state, until, waitExit, work,
} from "./lib.mjs";

const bin = process.env.CELLD ?? path.join(root, "target/lab/celld");
const bucket = "fleet";
const ttlMs = 4000;
// From the survivors' exit to a's start: past fc.7's 20 s grace.
const downMs = Number(process.env.FLEET_TEST_DOWN_MS ?? 40_000);
const env = { CELLD_TTL_MS: String(ttlMs) };
const a = defineNode("site-a", 0, { bin, bucket, env });
const survivors = [
  defineNode("site-b", 1, { bin, bucket, env }),
  defineNode("site-c", 2, { bin, bucket, env }),
  defineNode("site-d", 3, { bin, bucket, env }),
];
const all = [a, ...survivors];

const agents = new Map();
function send(node, pathAndQuery, timeoutMs = 20_000) {
  if (!agents.has(node)) agents.set(node, new http.Agent({ keepAlive: true, maxSockets: 64 }));
  return new Promise((resolve) => {
    const request = http.request(`${pub(node)}${pathAndQuery}`, { agent: agents.get(node) }, (response) => {
      const chunks = [];
      response.on("data", (chunk) => chunks.push(chunk));
      response.on("end", () => resolve({ status: response.statusCode, text: Buffer.concat(chunks).toString() }));
      response.on("error", () => resolve({ status: 0, text: "" }));
    });
    request.setTimeout(timeoutMs, () => request.destroy(new Error("timeout")));
    request.on("error", () => resolve({ status: 0, text: "" }));
    request.end();
  });
}

async function pauseRebalance(node) {
  await until(`${node.name} to pause balancing`, 30, async () => {
    const response = await fetch(`${internal(node)}/rebalance/pause`, { method: "POST", signal: AbortSignal.timeout(3000) });
    return response.ok;
  });
}

/** The followers of a node's current log, from its own state. */
async function followers(node) {
  return (await state(node)).mesh.durability_spread.ensemble.map((member) => member.node);
}

/** A counter whose cell the bucket records on `node`. */
async function counterOn(node, index) {
  for (let attempt = 0; attempt < 40; attempt++) {
    const name = `fencedown-${process.pid}-${index}-${attempt}`;
    const response = await send(node, `/cell/${name}/put?id=first`);
    if (response.status !== 200) continue;
    const cell = JSON.parse(response.text).cell;
    if ((await ownerOf(bucket, cell)) === node.name) return { name, cell, home: node.name };
  }
  throw new Error(`no counter stays on ${node.name}`);
}

export async function run() {
  section("start: S3, deploy, four nodes, lease " + `${ttlMs} ms`);
  await startS3([bucket]);
  const deployed = celld(bin, ["deploy", ".", "--bucket", `s3://${bucket}`], path.join(root, "scripts/fleet-test/worker"));
  check("deploy the Worker", deployed.code === 0, deployed.out.trim().split("\n").at(-1));
  for (const node of all) startNode(node);
  for (const node of all) await until(`${node.name} healthy`, 90, () => healthy(node));
  for (const node of all) await pauseRebalance(node);

  // At least one survivor must ship to the two other survivors only: its
  // writes during the stall then live on nodes that stay down.
  const blind = async () => {
    const found = [];
    for (const node of survivors) {
      const members = await followers(node);
      if (members.length > 0 && !members.includes(a.name)) found.push(node);
    }
    return found;
  };
  for (let attempt = 0; ; attempt++) {
    const found = await until("every survivor's log to have followers", 30, async () => {
      const lists = await Promise.all(survivors.map(followers));
      return lists.every((members) => members.length > 0) ? blind() : null;
    });
    if (found.length > 0) break;
    if (attempt === 5) throw new Error("no survivor ships to survivors only");
    const node = survivors[attempt % survivors.length];
    note(`every survivor ships to site-a; restarting ${node.name}`);
    signal(node, "SIGTERM");
    await waitExit(node, 60);
    startNode(node);
    await until(`${node.name} healthy`, 90, () => healthy(node));
    await pauseRebalance(node);
  }
  const layout = await Promise.all(survivors.map(async (node) => `${node.name} -> ${(await followers(node)).join(" ")}`));
  const blindNodes = (await blind()).map((node) => node.name);
  check("a survivor ships to the two other survivors only", blindNodes.length > 0, layout.join("; "));

  const counters = [];
  for (let index = 0; index < 24; index++) counters.push(await counterOn(survivors[index % survivors.length], index));
  const acks = new Map(counters.map((counter) => [counter.name, []]));
  let targets = survivors;
  let phase = "before";
  let loading = true;
  let requests = 0;
  const loop = async (index) => {
    const counter = counters[index % counters.length];
    while (loading) {
      const live = targets.filter((node) => !node.exit);
      if (live.length === 0) {
        await sleep(50);
        continue;
      }
      const node = live[Math.floor(Math.random() * live.length)];
      const response = await send(node, `/cell/${counter.name}/inc`);
      requests++;
      if (response.status === 200) acks.get(counter.name).push({ n: JSON.parse(response.text).n, node: node.name, phase });
      else await sleep(50);
    }
  };
  const loops = Array.from({ length: 48 }, (_, index) => loop(index));

  section("load, site-a stops answering, the bucket stalls, the survivors fence and stay down");
  await sleep(6000);
  const atStall = await Promise.all(survivors.map(async (node) => `${node.name} -> ${(await followers(node)).join(" ")}`));
  note(`followers at the stall: ${atStall.join("; ")}`);
  signal(a, "SIGSTOP");
  freezeS3(true);
  phase = "stalled";
  const stalledAt = now();
  const fenced = await Promise.all(
    survivors.map(async (node) => {
      try {
        await waitExit(node, 40);
        return `${node.name} exited ${JSON.stringify(node.exit)}`;
      } catch {
        signal(node, "SIGKILL");
        await waitExit(node, 10);
        return `${node.name} killed`;
      }
    }),
  );
  note(`${fenced.join("; ")}; ${now() - stalledAt} ms after the stall`);
  const downAt = now();
  freezeS3(false);
  const stalled = [...acks.values()].reduce((sum, list) => sum + list.filter((ack) => ack.phase === "stalled").length, 0);
  const blindStalled = [...acks.values()].reduce(
    (sum, list) => sum + list.filter((ack) => ack.phase === "stalled" && blindNodes.includes(ack.node)).length,
    0,
  );
  check("writes were acknowledged on followers alone while the bucket stalled", blindStalled > 0, `${stalled} acknowledged, ${blindStalled} by ${blindNodes.join(" ")}`);

  section(`the survivors stay down; site-a starts again ${(downMs / 1000).toFixed(0)} s later, alone`);
  signal(a, "SIGCONT");
  signal(a, "SIGKILL");
  await waitExit(a, 10);
  await sleep(Math.max(0, downAt + downMs - now()));
  phase = "alone";
  targets = [a];
  startNode(a);
  await until("site-a healthy", 120, () => healthy(a), 100);
  // While the survivors stay down, a counter whose acknowledged writes rest
  // on their disks must not answer.
  await sleep(30_000);
  const alone = [...acks.values()].reduce((sum, list) => sum + list.filter((ack) => ack.phase === "alone").length, 0);
  note(`site-a alone: ${alone} increments acknowledged`);

  section("the survivors start again");
  phase = "after";
  for (const node of survivors) startNode(node);
  await until("every node healthy", 180, async () => (await Promise.all(all.map((node) => healthy(node)))).every(Boolean), 100);
  targets = all;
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
  const declared = all.filter((node) => /declared bounded loss/.test(fs.readFileSync(path.join(work, "logs", `${node.name}.log`), "utf8")));
  fs.writeFileSync(path.join(work, "fencedown.json"), JSON.stringify({ layout, atStall, blindNodes, twice, declared: declared.map((node) => node.name) }, null, 2));
  check(
    "no value was acknowledged twice",
    twice.length === 0,
    `${[...acks.values()].reduce((sum, list) => sum + list.length, 0)} acknowledged; ${twice.length} twice in ${new Set(twice.map((dup) => dup.name)).size} counters ${JSON.stringify(twice.slice(0, 2))}`,
  );
  const lower = [];
  for (const [name, list] of acks) {
    const highest = list.reduce((max, ack) => Math.max(max, ack.n), 0);
    for (const node of all) {
      const response = await send(node, `/cell/${name}/count`);
      const n = response.status === 200 ? JSON.parse(response.text).n : null;
      if (n === null || n < highest) lower.push({ name, node: node.name, n, highest });
    }
  }
  check("every node reads every counter at or above its highest acknowledged value", lower.length === 0, JSON.stringify(lower.slice(0, 3)));
  check("no node declared a bounded loss", declared.length === 0, declared.map((node) => node.name).join(", "));
}
