// scripts/fleet-test.sh siteloss: a whole site stops answering while its
// nodes hold acknowledged writes that the bucket does not have yet. The
// nodes are paused (SIGSTOP), not killed: their ports accept connections and
// never answer, as a site behind a dead link does.
//
// Each lost node's log has one follower on the lost site, which stays
// silent, and one on the surviving site, which answers with the complete
// retained range. One complete follower decides the recovery (write-all), so
// the survivors must seal without waiting for the silent one. Up to
// 0.6.3-fc.8 recovery asked the members one after the other and waited the
// whole peer request timeout (10 s) for the silent one: a real three-site
// fleet logged members_ms=10122 and served the lost site's cells after about
// 23 s with a 12 s lease.
import fs from "node:fs";
import http from "node:http";
import path from "node:path";
import {
  celld, check, defineNode, freezeS3, healthy, note, now, ownerOf, pub, root, section, signal, sleep, startNode, startS3, state,
  until, waitExit, work,
} from "./lib.mjs";

const bin = process.env.CELLD ?? path.join(root, "target/lab/celld");
const bucket = "fleet";
const ttlMs = Number(process.env.FLEET_TEST_TTL_MS ?? 12_000);
const env = { CELLD_TTL_MS: String(ttlMs), CELLD_PEER_TLS: "cross-region" };
const a1 = defineNode("lon-a1", 0, { bin, bucket, peer: true, region: "lon", env });
const a2 = defineNode("lon-a2", 1, { bin, bucket, peer: true, region: "lon", env });
const b1 = defineNode("waw-b1", 2, { bin, bucket, peer: true, region: "waw", env });
const b2 = defineNode("waw-b2", 3, { bin, bucket, peer: true, region: "waw", env });
const lost = [a1, a2];
const survivors = [b1, b2];
const all = [...lost, ...survivors];

const agents = new Map();
function send(node, pathAndQuery, timeoutMs = 60_000) {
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

/** A counter whose cell the bucket records on `node`. */
async function counterOn(node, index) {
  for (let attempt = 0; attempt < 40; attempt++) {
    const name = `siteloss-${process.pid}-${index}-${attempt}`;
    const response = await send(node, `/cell/${name}/put?id=first`);
    if (response.status !== 200) continue;
    const cell = JSON.parse(response.text).cell;
    if ((await ownerOf(bucket, cell)) === node.name) return { name, cell, home: node.name };
  }
  throw new Error(`no counter stays on ${node.name}`);
}

export async function run() {
  section("start: S3, deploy, four nodes (lon: a1 a2, waw: b1 b2), lease " + `${ttlMs} ms`);
  await startS3([bucket]);
  const deployed = celld(bin, ["deploy", ".", "--bucket", `s3://${bucket}`], path.join(root, "scripts/fleet-test/worker"));
  check("deploy the Worker", deployed.code === 0, deployed.out.trim().split("\n").at(-1));
  for (const node of all) startNode(node);
  for (const node of all) await until(`${node.name} healthy`, 90, () => healthy(node));

  // The lost nodes' logs must have one follower on each site: the lon one
  // stays silent, the waw one is the complete witness. A node that opened
  // its log before its region peer was up holds two waw followers; a
  // restart opens a new ensemble with the peer live.
  const mixed = async (node) => {
    const ensemble = (await state(node)).mesh.durability_spread.ensemble;
    return ensemble.some((member) => member.region === "lon") && ensemble.some((member) => member.region === "waw");
  };
  for (const node of lost) {
    for (let attempt = 0; ; attempt++) {
      try {
        await until(`${node.name} to hold a follower on each site`, 15, () => mixed(node));
        break;
      } catch (error) {
        if (attempt === 3) throw error;
        note(`${node.name} holds no follower in lon; restarting it`);
        signal(node, "SIGTERM");
        await waitExit(node, 60);
        startNode(node);
        await until(`${node.name} healthy`, 90, () => healthy(node));
      }
    }
  }
  const ensembles = await Promise.all(lost.map(async (node) => `${node.name}: ${(await state(node)).mesh.durability_spread.ensemble.map((member) => member.node).join(" ")}`));
  check("each lon node's log has a follower in lon and one in waw", (await Promise.all(lost.map(mixed))).every(Boolean), ensembles.join("; "));

  const counters = [];
  for (let index = 0; index < 8; index++) counters.push(await counterOn(lost[index % 2], index));
  for (let index = 8; index < 12; index++) counters.push(await counterOn(survivors[index % 2], index));
  check("twelve counters: eight owned in lon, four in waw", true);

  // Clients reach the surviving site only, as they would after DNS moved;
  // every request to a lon counter crosses to its owner.
  const acks = new Map(counters.map((counter) => [counter.name, []]));
  let loading = true;
  let requests = 0;
  const loop = async (index) => {
    const counter = counters[index % counters.length];
    while (loading) {
      const node = survivors[Math.floor(Math.random() * survivors.length)];
      const started = now();
      const response = await send(node, `/cell/${counter.name}/inc`);
      requests++;
      if (response.status === 200) acks.get(counter.name).push({ n: JSON.parse(response.text).n, started, done: now() });
      else await sleep(50);
    }
  };
  const loops = Array.from({ length: 36 }, (_, index) => loop(index));

  section("load, the bucket stalls, then lon stops answering");
  await sleep(6000);
  // From here the bucket holds nothing new: lon's last acknowledgements rest
  // on its followers alone.
  freezeS3(true);
  await sleep(1500);
  for (const node of lost) signal(node, "SIGSTOP");
  const cut = now();
  freezeS3(false);
  const stalled = [...acks.values()].reduce((sum, list) => sum + list.filter((ack) => ack.done > cut - 1500 && ack.done <= cut).length, 0);
  check("writes were acknowledged while the bucket stalled", stalled > 0, `${stalled} acknowledged`);

  // A request forwarded to a lon owner before the cut waits for that owner
  // without a bound (it may be running there), so the load loops tell little
  // about recovery. Fresh probes every 500 ms do: one that starts after the
  // lease expired routes to waw, waits for the recovery and the restore,
  // and answers.
  const lonCounters = counters.filter((counter) => counter.home.startsWith("lon"));
  const probes = [];
  let probing = true;
  const prober = async (counter) => {
    const inflight = [];
    while (probing) {
      const node = survivors[probes.length % survivors.length];
      const started = now();
      inflight.push(
        send(node, `/cell/${counter.name}/inc`, 60_000).then((response) => {
          const probe = { name: counter.name, started, done: now(), ok: response.status === 200 };
          probes.push(probe);
          if (probe.ok) acks.get(counter.name).push({ n: JSON.parse(response.text).n, started, done: probe.done });
        }),
      );
      await sleep(500);
    }
    await Promise.all(inflight);
  };
  const probers = lonCounters.map(prober);
  const back = await until("every lon counter to answer a fresh request from waw", 120, () => {
    const firsts = lonCounters.map((counter) => probes.filter((probe) => probe.ok && probe.name === counter.name).sort((x, y) => x.done - y.done)[0]);
    return firsts.every(Boolean) ? firsts : null;
  }, 100);
  probing = false;
  const served = back.map((probe) => probe.done - cut);
  const answered = probes.filter((probe) => probe.ok);
  const slowest = Math.max(...answered.map((probe) => probe.done - probe.started));
  await sleep(5000);

  // The paused site comes back: its queued requests and any late follower
  // answer reach a fleet that sealed their logs already.
  section("lon resumes after the seal");
  for (const node of lost) signal(node, "SIGCONT");
  await sleep(10_000);
  loading = false;
  await Promise.all([...loops, ...probers]);
  note(`${requests} requests, ${probes.length} probes`);

  const recoveries = [];
  for (const node of survivors) {
    const log = fs.readFileSync(path.join(work, "logs", `${node.name}.log`), "utf8");
    for (const match of log.matchAll(/^(\S+)\s+INFO \S+ node log recovered and sealed dead="(lon-a\d)\/[0-9a-f]+".*?members_ms=(\d+).*?total_ms=(\d+)/gm)) {
      const sealed = Date.parse(match[1]) - cut;
      recoveries.push({ by: node.name, dead: match[2], members_ms: Number(match[3]), total_ms: Number(match[4]), sealed_ms: sealed });
    }
  }
  const timing = `lon counters answer fresh requests ${Math.min(...served)}-${Math.max(...served)} ms after the cut; slowest answered probe ${slowest} ms; recoveries (sealed_ms after the cut) ${JSON.stringify(recoveries)}`;
  note(timing);
  fs.writeFileSync(path.join(work, "siteloss.json"), JSON.stringify({ ttlMs, served, slowest, recoveries, probes }, null, 2));

  const twice = [];
  for (const [name, list] of acks) {
    const seen = new Set();
    for (const ack of list) {
      if (seen.has(ack.n)) twice.push({ name, n: ack.n });
      seen.add(ack.n);
    }
  }
  check("no value was acknowledged twice", twice.length === 0, `${[...acks.values()].reduce((sum, list) => sum + list.length, 0)} acknowledged; ${JSON.stringify(twice.slice(0, 3))}`);
  const lower = [];
  for (const counter of counters) {
    const highest = acks.get(counter.name).reduce((max, ack) => Math.max(max, ack.n), 0);
    for (const node of survivors) {
      const response = await send(node, `/cell/${counter.name}/count`);
      const n = response.status === 200 ? JSON.parse(response.text).n : null;
      if (n === null || n < highest) lower.push({ name: counter.name, node: node.name, n, highest });
    }
  }
  check("waw reads every counter at or above its highest acknowledged value", lower.length === 0, JSON.stringify(lower.slice(0, 3)));
  const declared = all.filter((node) => /declared bounded loss/.test(fs.readFileSync(path.join(work, "logs", `${node.name}.log`), "utf8")));
  check("no node declared a bounded loss", declared.length === 0, declared.map((node) => node.name).join(", "));
  const lostSeen = new Set(recoveries.map((recovery) => recovery.dead));
  check("waw recovered both lon logs", lost.every((node) => lostSeen.has(node.name)), [...lostSeen].join(", "));
  // The silent follower must not hold the pass: the peer request timeout is
  // 10 s, and a complete witness answers in milliseconds.
  const waited = recoveries.filter((recovery) => recovery.members_ms >= 5000);
  check("recovery sealed without waiting for the silent follower", waited.length === 0, timing);
}
