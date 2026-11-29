// scripts/fleet-test.sh ops: what a fleet runs besides HTTP, and a gradual
// deployment, on three nodes.
//
// First the `/introspect/` routes against real activity: cron triggers,
// a queue with a dead-letter queue, workflow instances, Durable Objects,
// and the operator actions on them. Then a gradual deployment under load:
// a canary at 10%, a restart of every node, 50%, the promotion, and a
// second canary that is aborted. The load writes to Durable Objects and to
// D1 the whole time, and every acknowledged write is read back at the end.
import fs from "node:fs";
import path from "node:path";
import {
  call, celld, check, defineNode, healthy, internal, note, now, peerHeaders, pub, root, s3get, section, signal, sleep,
  startNode, startS3, state, until, waitExit, waitHealthy, work,
} from "./lib.mjs";

const bin = process.env.CELLD ?? path.join(root, "target/lab/celld");
const bucket = "fleet";
const env = {
  CELLD_IDLE_EVICT_S: "120",
  CELLD_REBALANCE_INTERVAL_MS: "2000",
  CELLD_READY_FLEET_GATE_MS: "30000",
  // A node looks at the deployment pointer every two seconds, so a step of
  // the gradual deployment reaches the fleet without a reload call.
  CELLD_DEPLOY_POLL_S: "2",
};
const fleet = ["node-1", "node-2", "node-3"].map((name, index) => defineNode(name, index, { bin, bucket, env }));
const only = new Set((process.env.FLEET_TEST_ONLY ?? "introspect,gradual").split(","));
// Optional: a binary of the previous release, for the node that joins
// during a canary without knowing what a canary is.
const previous = process.env.CELLD_PREVIOUS;

// ── Clients ────────────────────────────────────────────────────────────────

/** GET a path of a node's internal listener. Returns { status, json }. */
async function ask(node, pathAndQuery) {
  const response = await fetch(`${internal(node)}${pathAndQuery}`, { signal: AbortSignal.timeout(20_000) });
  const text = await response.text();
  let json = null;
  try {
    json = JSON.parse(text);
  } catch {}
  return { status: response.status, json, text };
}

let fleetKey;
/** POST to a node's internal listener, signed with the fleet secret unless `sign` is false. */
async function act(node, pathAndQuery, body, sign = true) {
  fleetKey ??= JSON.parse(await s3get(bucket, "fleet/peer-auth.json")).key;
  const payload = body === undefined ? "" : JSON.stringify(body);
  const headers = sign ? peerHeaders(fleetKey, { method: "POST", pathAndQuery, body: payload, target: node.name }) : {};
  const response = await fetch(`${internal(node)}${pathAndQuery}`, { method: "POST", headers, body: payload, signal: AbortSignal.timeout(90_000) });
  const text = await response.text();
  let json = null;
  try {
    json = JSON.parse(text);
  } catch {}
  return { status: response.status, json, text };
}

/** GET a Worker path with request headers. Returns { status, json, version }. */
async function get(node, pathAndQuery, headers = {}) {
  try {
    const response = await fetch(`${pub(node)}${pathAndQuery}`, { headers, signal: AbortSignal.timeout(20_000) });
    const text = await response.text();
    let json = null;
    try {
      json = JSON.parse(text);
    } catch {}
    return { status: response.status, json, text, version: response.headers.get("x-celld-version") };
  } catch (error) {
    return { status: 0, json: null, text: String(error), version: null };
  }
}

/** Run `work(index)` for 0..count-1, `width` at a time. */
async function pool(count, width, work) {
  let next = 0;
  await Promise.all(
    Array.from({ length: width }, async () => {
      while (next < count) await work(next++);
    }),
  );
}

const param = (value) => encodeURIComponent(JSON.stringify(value));

// ── Introspection ──────────────────────────────────────────────────────────

async function introspection() {
  section("introspection: the routes");
  const index = await ask(fleet[0], "/introspect");
  check("GET /introspect lists the routes", index.status === 200 && index.json.routes.length >= 13, `${index.json?.routes?.length} routes on ${index.json?.node}`);
  const publicSide = await call(fleet[0], "/introspect");
  check("the public listener does not serve them", publicSide.status === 404, `status ${publicSide.status}`);

  section("introspection: cron triggers");
  const cron = (await ask(fleet[1], "/introspect/cron")).json;
  const schedule = cron.scripts[0];
  const minutely = schedule.crons.find((entry) => entry.cron === "* * * * *");
  const yearly = schedule.crons.find((entry) => entry.cron === "0 0 1 1 *");
  check(
    "both triggers are listed with their next run",
    cron.scope === "fleet" && schedule.script === "fleet-ops" && minutely.nextRun > now() - 1000 && minutely.nextRun % 60_000 === 0 && yearly.nextRun > minutely.nextRun,
    `next ${new Date(minutely.nextRun).toISOString()} and ${new Date(yearly.nextRun).toISOString()}; owner ${schedule.node}`,
  );
  const owners = new Set();
  for (const node of fleet) owners.add((await ask(node, "/introspect/cron")).json.scripts[0].node);
  check("every node names the same owner of the schedule", owners.size === 1 && fleet.some((node) => owners.has(node.name)), [...owners].join(","));

  const unsigned = await act(fleet[0], "/introspect/cron/trigger?write=1", { cron: "* * * * *" }, false);
  check("an action without the fleet signature is refused", unsigned.status === 401 && unsigned.json.error.code === "signature_required", `${unsigned.status} ${unsigned.json?.error?.code}`);
  const unflagged = await act(fleet[0], "/introspect/cron/trigger", { cron: "* * * * *" });
  check("a signed action without write=1 is refused", unflagged.status === 403 && unflagged.json.error.code === "write_flag_required", `${unflagged.status} ${unflagged.json?.error?.code}`);
  const direct = await fetch(`${internal(fleet[0])}/do/.cron:fleet-ops`, { method: "POST" });
  check("the cron cell is not reachable over /do/", direct.status === 403, `status ${direct.status}`);
  const unknown = await act(fleet[0], "/introspect/cron/trigger?write=1", { cron: "5 5 5 5 *" });
  check("a trigger the deployment does not have is not found", unknown.status === 404, `status ${unknown.status}`);

  const failed = await act(fleet[2], "/introspect/cron/trigger?write=1", { cron: "0 0 1 1 *" });
  check(
    "a manual run of the failing trigger reports the error",
    failed.status === 200 && failed.json.run.outcome === "error" && failed.json.run.error === "the yearly job failed" && failed.json.run.manual === true,
    JSON.stringify(failed.json?.run),
  );
  const ran = await act(fleet[0], "/introspect/cron/trigger?write=1", { cron: "* * * * *" });
  const ticks = (await call(fleet[1], "/ticks")).json.ticks;
  check(
    "a manual run of the other trigger ran the handler",
    ran.status === 200 && ran.json.run.outcome === "ok" && ticks.some((tick) => tick.at === ran.json.run.scheduledTime),
    `ran on ${ran.json?.run?.node} in ${ran.json?.run?.durationMs} ms; ${ticks.length} tick rows`,
  );
  const history = (await ask(fleet[0], "/introspect/cron")).json.scripts[0].history;
  check("both manual runs are in the history, newest first", history.length >= 2 && history[0].cron === "* * * * *" && history[1].outcome === "error", `${history.length} runs`);

  section("introspection: queues");
  for (const id of ["a", "b", "c", "d", "e"]) await call(fleet[0], `/queue/send?id=${id}`);
  for (const id of ["bad-1", "bad-2"]) await call(fleet[1], `/queue/send?id=${id}&fail`);
  await call(fleet[2], "/queue/send?id=later&delay=900");
  const settled = await until("the queue to settle", 40, async () => {
    const queue = (await ask(fleet[0], "/introspect/queues/ops-jobs")).json;
    // A dead letter is counted when its batch settles and leaves the
    // queue a moment later, when the dead-letter queue has taken it.
    return queue.counters?.acked === 5 && queue.counters?.deadLettered === 2 && queue.inFlightMessages === 0 && queue.movingCount === 0 ? queue : null;
  });
  check(
    "the queue reports its backlog, delayed and in-flight messages and its counters",
    settled.backlogCount === 1 && settled.delayedCount === 1 && settled.waitingCount === 0 && settled.counters.delivered === 9 && settled.counters.retried === 2 &&
      settled.oldestMessageAgeMs > 0 && settled.consumer.maxRetries === 1 && settled.consumer.script === "fleet-ops" && settled.deadLetterQueue === "ops-jobs-dead",
    JSON.stringify({ backlog: settled.backlogCount, delayed: settled.delayedCount, counters: settled.counters, node: settled.node }),
  );
  const listed = (await ask(fleet[1], "/introspect/queues")).json;
  const dead = listed.queues.find((queue) => queue.queue === "ops-jobs-dead");
  check(
    "the dead-letter queue holds the two exhausted messages",
    listed.scope === "fleet" && listed.total === 2 && dead.backlogCount === 2 && dead.deadLetterCount === 2 && dead.deadLetterFor[0] === "ops-jobs" && dead.consumer === null &&
      listed.queues.find((queue) => queue.queue === "ops-jobs").deadLetterBacklogCount === 2,
    JSON.stringify({ backlog: dead.backlogCount, deadLetterFor: dead.deadLetterFor }),
  );
  const firstPage = (await ask(fleet[2], "/introspect/queues?limit=1")).json;
  const secondPage = (await ask(fleet[2], `/introspect/queues?limit=1&cursor=${firstPage.nextCursor}`)).json;
  check(
    "the listing pages, and a page shows the dead letters of a queue on another page",
    firstPage.queues.length === 1 && firstPage.nextCursor === "ops-jobs" && firstPage.queues[0].deadLetterBacklogCount === 2 && secondPage.queues[0].queue === "ops-jobs-dead" && secondPage.nextCursor === null,
    `page 1 ${firstPage.queues[0].queue}, page 2 ${secondPage.queues[0]?.queue}`,
  );

  const paused = await act(fleet[1], "/introspect/queues/ops-jobs/pause?write=1");
  for (const id of ["p1", "p2", "p3"]) await call(fleet[0], `/queue/send?id=${id}`);
  await sleep(3000);
  const held = (await ask(fleet[0], "/introspect/queues/ops-jobs")).json;
  check("a paused queue keeps its messages", paused.status === 200 && held.paused === true && held.waitingCount === 3 && held.counters.acked === 5, `waiting ${held.waitingCount}, acked ${held.counters.acked}`);
  await act(fleet[2], "/introspect/queues/ops-jobs/resume?write=1");
  const resumed = await until("the resumed queue to drain", 30, async () => {
    const queue = (await ask(fleet[0], "/introspect/queues/ops-jobs")).json;
    return queue.counters.acked === 8 && queue.waitingCount === 0 ? queue : null;
  });
  check("a resumed queue delivers them", resumed.paused === false, `acked ${resumed.counters.acked}`);

  const redriven = await act(fleet[0], "/introspect/queues/ops-jobs-dead/redrive?write=1", { limit: 1 });
  const back = await until("the redriven message to fail again", 40, async () => {
    const queue = (await ask(fleet[0], "/introspect/queues/ops-jobs")).json;
    return queue.counters.deadLettered === 3 && queue.movingCount === 0 ? queue : null;
  });
  check("redrive sends a dead letter back to its queue", redriven.status === 200 && redriven.json.result.redriven === 1 && back.counters.deadLettered === 3, `redriven ${redriven.json?.result?.redriven}; dead-lettered ${back.counters.deadLettered}`);
  const purged = await act(fleet[1], "/introspect/queues/ops-jobs-dead/purge?write=1");
  const emptied = (await ask(fleet[2], "/introspect/queues/ops-jobs-dead")).json;
  check("purge empties the dead-letter queue", purged.status === 200 && purged.json.result.deleted === 2 && emptied.backlogCount === 0, `deleted ${purged.json?.result?.deleted}`);

  section("introspection: workflows");
  await call(fleet[0], `/wf/create?id=done&params=${param({ n: 7 })}`);
  await call(fleet[1], `/wf/create?id=waits&params=${param({ wait: true })}`);
  await call(fleet[2], `/wf/create?id=sleeps&params=${param({ sleepMs: 3_600_000 })}`);
  await call(fleet[0], `/wf/create?id=fails&params=${param({ fail: true })}`);
  const counts = await until("the workflow index", 30, async () => {
    const workflow = (await ask(fleet[1], "/introspect/workflows")).json.workflows[0];
    const by = workflow.instances?.byStatus ?? {};
    return by.complete === 1 && by.waiting === 2 && by.errored === 1 ? workflow : null;
  });
  check("the workflow lists its instances by status", counts.name === "pipeline" && counts.class === "Pipeline" && counts.instances.total === 4, JSON.stringify(counts.instances));
  const waiting = (await ask(fleet[2], "/introspect/workflows/pipeline/instances?status=waiting")).json;
  const pageOne = (await ask(fleet[0], "/introspect/workflows/pipeline/instances?limit=3")).json;
  const pageTwo = (await ask(fleet[0], `/introspect/workflows/pipeline/instances?limit=3&cursor=${encodeURIComponent(pageOne.nextCursor)}`)).json;
  check(
    "instances are filtered by status and paged, newest first",
    waiting.instances.map((instance) => instance.id).sort().join() === "sleeps,waits" && pageOne.instances.length === 3 && pageOne.instances[0].id === "fails" && pageTwo.instances.length === 1 &&
      pageTwo.instances[0].id === "done" && pageTwo.nextCursor === null,
    `${pageOne.instances.map((instance) => instance.id).join(",")} | ${pageTwo.instances.map((instance) => instance.id).join(",")}`,
  );
  const errored = (await ask(fleet[1], "/introspect/workflows/pipeline/instances/fails")).json;
  check(
    "an errored instance shows the failed step and the error",
    errored.status === "errored" && errored.error.message === "boom" && errored.steps.length === 2 && errored.steps[0].name === "first" && errored.steps[0].status === "completed" &&
      errored.steps[1].name === "boom" && errored.steps[1].status === "failed" && errored.steps[1].error.message === "boom" && errored.steps[1].startedAt >= errored.createdAt && errored.endedAt >= errored.steps[1].endedAt,
    `${errored.steps.map((step) => `${step.name}:${step.status}`).join(", ")}; ran on ${errored.node}`,
  );
  const waits = (await ask(fleet[0], "/introspect/workflows/pipeline/instances/waits?limit=1")).json;
  const waitsRest = (await ask(fleet[0], `/introspect/workflows/pipeline/instances/waits?limit=1&after=${waits.nextAfter}`)).json;
  check(
    "a waiting instance shows what it waits for, and its steps page",
    waits.status === "waiting" && waits.steps.length === 1 && waits.nextAfter === 1 && waitsRest.steps[0].kind === "event" && waitsRest.steps[0].status === "waiting" && waitsRest.steps[0].eventType === "go" &&
      waitsRest.steps[0].deadline > now(),
    `${waitsRest.steps[0].kind} ${waitsRest.steps[0].eventType} until ${new Date(waitsRest.steps[0].deadline).toISOString()}`,
  );
  check("no parameter or step result is in the answer", !("params" in waits) && !("output" in waits.steps[0]), Object.keys(waits.steps[0]).join(","));
  const missing = await ask(fleet[0], "/introspect/workflows/pipeline/instances/nobody");
  check("an unknown instance is not found", missing.status === 404, `status ${missing.status}`);

  const pause = await act(fleet[0], "/introspect/workflows/pipeline/instances/sleeps/pause?write=1");
  const resume = await act(fleet[1], "/introspect/workflows/pipeline/instances/sleeps/resume?write=1");
  const terminate = await act(fleet[2], "/introspect/workflows/pipeline/instances/waits/terminate?write=1");
  const again = await act(fleet[0], "/introspect/workflows/pipeline/instances/waits/terminate?write=1");
  check(
    "pause, resume and terminate act on an instance",
    pause.json.status === "paused" && resume.json.status === "waiting" && terminate.json.status === "terminated" && again.status === 400 && again.json.error.code === "refused",
    `${pause.json?.status}, ${resume.json?.status}, ${terminate.json?.status}; a second terminate: ${again.status}`,
  );
  const restart = await act(fleet[1], "/introspect/workflows/pipeline/instances/done/restart?write=1");
  const after = await until("the index after the actions", 30, async () => {
    const by = (await ask(fleet[2], "/introspect/workflows")).json.workflows[0].instances.byStatus;
    return by.terminated === 1 && by.complete === 1 && by.waiting === 1 && by.errored === 1 ? by : null;
  });
  check("restart runs an instance again, and the index follows every action", restart.status === 200, JSON.stringify(after));

  section("introspection: Durable Objects");
  const names = Array.from({ length: 25 }, (_, index) => `room-${index}`);
  for (const [index, name] of names.entries()) await call(fleet[index % 3], `/cell/${name}/put?id=first`);
  await call(fleet[0], "/cell/room-0/alarm?in=3600000");
  const classes = await until("the instance count", 45, async () => {
    const answer = (await ask(fleet[0], "/introspect/durable-objects")).json;
    return answer.namespaces[0].instances?.count === names.length ? answer : null;
  }, 2000);
  let owned = 0;
  let resident = 0;
  for (const node of fleet) {
    const namespace = (await ask(node, "/introspect/durable-objects?count=0")).json.namespaces[0];
    owned += namespace.node.owned;
    resident += namespace.node.resident;
  }
  check(
    "the class is listed with the fleet's instance count, and the nodes' own counts add up to it",
    classes.namespaces.length === 1 && classes.namespaces[0].class === "Probe" && classes.namespaces[0].instances.exact === true && owned === names.length && resident === names.length,
    `${classes.namespaces[0].instances.count} instances; owned ${owned}, in memory ${resident}`,
  );
  const seen = new Map();
  let cursor = "";
  let pages = 0;
  do {
    const page = (await ask(fleet[pages % 3], `/introspect/durable-objects/Probe/instances?limit=10${cursor ? `&cursor=${encodeURIComponent(cursor)}` : ""}`)).json;
    for (const instance of page.instances) seen.set(instance.id, instance);
    cursor = page.nextCursor;
    pages++;
  } while (cursor && pages < 10);
  const nodeNames = new Set(fleet.map((node) => node.name));
  check(
    "the instance listing pages through every instance once, each with its owner",
    seen.size === names.length && pages === 3 && [...seen.values()].every((instance) => nodeNames.has(instance.owner) && instance.epoch >= 1 && /^[0-9a-f]{64}$/.test(instance.id)),
    `${seen.size} instances in ${pages} pages`,
  );
  // Each node adds what it knows about the instances it holds.
  const heldBy = new Map();
  for (const node of fleet) {
    for (const instance of (await ask(node, "/introspect/durable-objects/Probe/held?limit=200")).json.instances) heldBy.set(instance.id, { ...instance, node: node.name });
  }
  const alarms = [...heldBy.values()].filter((instance) => instance.alarmAt !== null);
  check(
    "every instance is held by the node its record names, with its state, last activity and size",
    heldBy.size === names.length && [...heldBy.values()].every((instance) => seen.get(instance.id).owner === instance.node && instance.state === "resident" && instance.storageBytes > 0 && instance.lastActiveAt > now() - 120_000),
    `${heldBy.size} held; ${[...heldBy.values()].reduce((sum, instance) => sum + instance.storageBytes, 0)} bytes on disk`,
  );
  check("the one alarm is reported by its owner", alarms.length === 1 && alarms[0].alarmAt > now() + 3_000_000, alarms.map((instance) => new Date(instance.alarmAt).toISOString()).join(","));
  const one = alarms[0];
  const lookups = [];
  for (const node of fleet) lookups.push((await ask(node, `/introspect/durable-objects/Probe/instances/${one.id}`)).json);
  check(
    "one instance is looked up from any node; only its owner adds what it holds",
    lookups.every((lookup) => lookup.owner === one.node && lookup.epoch >= 1) && lookups.filter((lookup) => lookup.held).length === 1 && lookups.find((lookup) => lookup.held).node === one.node,
    `owner ${one.node}; held reported by ${lookups.filter((lookup) => lookup.held).map((lookup) => lookup.node).join(",")}`,
  );
  const nobody = await ask(fleet[0], `/introspect/durable-objects/Probe/instances/${"0".repeat(64)}`);
  const noClass = await ask(fleet[0], "/introspect/durable-objects/Nope/instances");
  check("an unknown instance and an unknown class are not found", nobody.status === 404 && noClass.status === 404, `${nobody.status}, ${noClass.status}`);

  section("introspection: the scheduled run");
  const scheduled = await until("the next cron occurrence", 80, async () => {
    const entry = (await ask(fleet[0], "/introspect/cron")).json.scripts[0].crons.find((cron) => cron.cron === "* * * * *");
    return entry.lastRun ? entry : null;
  }, 1000);
  check(
    "the scheduled run is recorded with its time, outcome, duration and node",
    scheduled.lastRun.outcome === "ok" && scheduled.lastRun.manual === false && scheduled.lastRun.scheduledTime % 60_000 === 0 && scheduled.lastRun.startedAt >= scheduled.lastRun.scheduledTime &&
      nodeNames.has(scheduled.lastRun.node) && scheduled.nextRun === scheduled.lastRun.scheduledTime + 60_000,
    `${new Date(scheduled.lastRun.scheduledTime).toISOString()} on ${scheduled.lastRun.node}, ${scheduled.lastRun.durationMs} ms`,
  );
}

// ── The gradual deployment ─────────────────────────────────────────────────

const cells = Array.from({ length: 24 }, (_, index) => ({ name: `load-${process.pid}-${index}`, acked: [] }));
const d1Acked = [];
const up = new Set();
let running = true;
let counter = 0;
let stats = { ok: 0, retried: 0, failed: 0, failures: {} };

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
    if (last.status === 200) {
      if (attempt > 0) stats.retried++;
      else stats.ok++;
      return true;
    }
    if (last.status !== 503 && last.status !== 0) break;
  }
  stats.failed++;
  const reason = `${last.status} ${String(last.text).slice(0, 80)}`;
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
    await sleep(15);
  }
}

/** Every acknowledged write, read back through every node. */
async function verifyWrites(label) {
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

/**
 * A copy of the Worker with another version label, in its variable and in
 * its static asset. `broken` makes the module throw when it loads: the
 * deploy succeeds, because it only bundles, and no node can build it.
 * Returns its directory.
 */
function variant(label, broken = false) {
  const directory = path.join(work, `worker-${label}`);
  fs.cpSync(path.join(root, "scripts/fleet-test/ops-worker"), directory, { recursive: true });
  const config = path.join(directory, "wrangler.jsonc");
  fs.writeFileSync(config, fs.readFileSync(config, "utf8").replace('"VERSION": "v1"', `"VERSION": "${label}"`));
  fs.writeFileSync(path.join(directory, "public/asset.txt"), `asset of ${label}\n`);
  if (broken) fs.appendFileSync(path.join(directory, "index.js"), '\nthrow new Error("this version does not load");\n');
  return directory;
}

const keys = Array.from({ length: 3000 }, (_, index) => `client-${index}`);

/**
 * Ask for the version of every key, each through a node of its own, and
 * through all three nodes for every tenth key. Returns the version by key,
 * the share of `label`, and the keys two nodes disagreed on.
 */
async function measure(label) {
  const versions = new Map();
  let disagreements = 0;
  let unanswered = 0;
  await pool(keys.length, 32, async (index) => {
    const headers = { "x-celld-version-key": keys[index] };
    const nodes = index % 10 === 0 ? fleet : [fleet[index % 3]];
    const seen = new Set();
    for (const node of nodes) {
      const answer = await get(node, "/version", headers);
      if (answer.status !== 200) {
        unanswered++;
        continue;
      }
      seen.add(answer.json.version);
    }
    if (seen.size > 1) disagreements++;
    versions.set(keys[index], [...seen][0]);
  });
  const share = ([...versions.values()].filter((version) => version === label).length * 100) / keys.length;
  return { versions, share, disagreements, unanswered };
}

/** The version every load cell runs, read through all three nodes. */
async function cellVersions() {
  const versions = new Map();
  let disagreements = 0;
  await pool(cells.length, 8, async (index) => {
    const seen = new Set();
    for (const node of fleet) {
      const read = await call(node, `/cell/${cells[index].name}`);
      if (read.status === 200) seen.add(read.json.version);
    }
    if (seen.size !== 1) disagreements++;
    versions.set(cells[index].name, [...seen][0]);
  });
  return { versions, disagreements };
}

/** The version each of the 300 extra objects runs, each read through one node. */
async function spreadVersions() {
  const versions = new Map();
  await pool(300, 16, async (index) => {
    const read = await until(`spread-${index}`, 30, async () => {
      const answer = await call(fleet[index % 3], `/cell/spread-${index}`);
      return answer.status === 200 ? answer : null;
    });
    versions.set(`spread-${index}`, read.json.version);
  });
  return versions;
}

/** Wait until every node serves what the pointer names; returns the answers. */
async function inStep(what, seconds = 60) {
  return until(`every node to serve ${what}`, seconds, async () => {
    const answers = [];
    for (const node of fleet) {
      const answer = (await ask(node, "/deployment")).json;
      if (!answer?.inSync || answer.serving.cells.moving !== 0) return null;
      answers.push(answer);
    }
    return answers;
  });
}

/** Resident Durable Objects by version, over the fleet. */
function residents(answers) {
  const totals = {};
  for (const answer of answers) {
    for (const [version, count] of Object.entries(answer.serving.cells.byVersion)) totals[version] = (totals[version] ?? 0) + count;
  }
  return totals;
}

/** Restart every node, one at a time. */
async function restartAll() {
  for (const node of fleet) {
    signal(node, "SIGTERM");
    const exit = await waitExit(node, 120);
    if (exit.code !== 0) note(`${node.name} exited ${JSON.stringify(exit)}`);
    startNode(node);
    await waitHealthy(node, 180);
    await sleep(4000);
  }
  await sleep(3000);
}

async function gradual() {
  section("gradual deployment: before");
  healthLoop();
  await until("the health checks", 10, () => up.size === 3);
  // More Durable Objects than the load uses, so the share of instances can
  // be read from a few hundred of them.
  await pool(300, 16, async (index) => {
    await call(fleet[index % 3], `/cell/spread-${index}/put?id=first`);
  });
  for (const cell of cells) {
    if (await balanced(`/cell/${cell.name}/put?id=first`)) cell.acked.push("first");
  }
  loadLoop();
  const before = (await ask(fleet[0], "/deployment")).json;
  const v1 = before.pointer.stable.version;
  check("one version serves everything", before.pointer.canary === null && before.serving.canary === null && before.inSync === true, `stable ${v1}`);
  const first = await measure("v2");
  check("every request is answered by the stable version", first.share === 0 && first.unanswered === 0 && [...first.versions.values()].every((version) => version === "v1"), `${keys.length} keys`);

  section("gradual deployment: a canary at 10%");
  const deployed = celld(bin, ["deploy", ".", "--bucket", `s3://${bucket}`, "--canary", "10"], variant("v2"));
  check("celld deploy --canary uploads the version beside the stable one", deployed.code === 0, deployed.out.trim().split("\n").at(-1));
  const atTen = await inStep("the canary at 10%");
  const v2 = atTen[0].pointer.canary.version;
  check(
    "the pointer names both versions and every node serves both",
    atTen.every((answer) => answer.pointer.stable.version === v1 && answer.serving.stable.version === v1 && answer.serving.canary.version === v2 && answer.serving.canary.percent === 10 && answer.serving.canaryError === null),
    `stable ${v1}, canary ${v2}`,
  );
  const ten = await measure("v2");
  check("10% of the keys get the canary", Math.abs(ten.share - 10) <= 2 && ten.unanswered === 0, `${ten.share.toFixed(2)}% of ${keys.length} keys`);
  check("a key gets the same version from every node", ten.disagreements === 0, `${keys.length / 10} keys asked on all three nodes`);
  const tenCells = residents(atTen);
  const tenCellShare = ((tenCells[v2] ?? 0) * 100) / ((tenCells[v1] ?? 0) + (tenCells[v2] ?? 0));
  check("about 10% of the Durable Objects run the canary", Math.abs(tenCellShare - 10) <= 6, `${tenCells[v2]} of ${(tenCells[v1] ?? 0) + (tenCells[v2] ?? 0)} in memory: ${tenCellShare.toFixed(1)}%`);
  const tenLoad = await cellVersions();
  check("a Durable Object runs one version, whichever node is asked", tenLoad.disagreements === 0, `${cells.length} objects through three nodes each`);
  const tenSpread = await spreadVersions();

  const forcedCanary = await get(fleet[0], "/version", { "x-celld-version": "canary", "x-celld-version-key": "client-0" });
  const forcedStable = await get(fleet[1], "/version", { "x-celld-version": "stable" });
  const forcedById = await get(fleet[2], "/version", { "x-celld-version": v2 });
  const cloudflare = await get(fleet[0], "/version", { "Cloudflare-Workers-Version-Overrides": `fleet-ops="${v2}"` });
  const stranger = await get(fleet[0], "/version", { "x-celld-version": "0000000000000000", "x-celld-version-key": [...ten.versions].find(([, version]) => version === "v1")[0] });
  check(
    "a request can name its version, and the answer says which version served",
    forcedCanary.json.version === "v2" && forcedCanary.version === v2 && forcedStable.json.version === "v1" && forcedStable.version === v1 && forcedById.json.version === "v2" && cloudflare.json.version === "v2" &&
      stranger.json.version === "v1",
    `canary ${forcedCanary.json.version}, stable ${forcedStable.json.version}, by id ${forcedById.json.version}, Cloudflare header ${cloudflare.json.version}, unknown id ${stranger.json.version}`,
  );
  // A static asset comes from the version that serves the request.
  const assets = { v1: 0, v2: 0, mixed: 0 };
  await pool(600, 32, async (index) => {
    const headers = { "x-celld-version-key": keys[index] };
    const node = fleet[index % 3];
    const asset = await get(node, "/asset.txt", headers);
    const expected = ten.versions.get(keys[index]);
    if (asset.text === `asset of ${expected}\n` && asset.version === (expected === "v2" ? v2 : v1)) assets[expected]++;
    else assets.mixed++;
  });
  check("a static asset is the one of the version that serves the key", assets.mixed === 0 && assets.v2 > 30 && assets.v1 > 450, JSON.stringify(assets));

  const byAddress = new Map();
  let addressDisagreements = 0;
  await pool(1500, 32, async (index) => {
    const headers = { "x-forwarded-for": `203.0.${Math.floor(index / 250)}.${index % 250}, 10.0.0.1` };
    const one = (await get(fleet[index % 3], "/version", headers)).json.version;
    const other = (await get(fleet[(index + 1) % 3], "/version", headers)).json.version;
    if (one !== other) addressDisagreements++;
    byAddress.set(index, one);
  });
  const addressShare = ([...byAddress.values()].filter((version) => version === "v2").length * 100) / byAddress.size;
  let keyless = 0;
  await pool(3000, 32, async (index) => {
    if ((await get(fleet[index % 3], "/version")).json.version === "v2") keyless++;
  });
  check(
    "without a key header the client address of X-Forwarded-For keeps a client on one version",
    Math.abs(addressShare - 10) <= 2.5 && addressDisagreements === 0,
    `${addressShare.toFixed(2)}% of 1500 addresses on the canary, each the same on two nodes`,
  );
  check("a request with no key at all is split by a draw", Math.abs(keyless / 30 - 10) <= 2.5, `${(keyless / 30).toFixed(2)}% of 3000 requests from the loopback address`);

  const cookieOn = celld(bin, ["deployment", "canary", "10", "--key-cookie", "session", "--bucket", `s3://${bucket}`]);
  const withCookie = await inStep("the cookie setting");
  const byCookie = new Set();
  for (const node of fleet) byCookie.add((await get(node, "/version", { cookie: "theme=dark; session=abc123" })).json.version);
  const canaryCookie = (() => {
    for (let index = 0; ; index++) if (ten.versions.get(`client-${index}`) === "v2") return `client-${index}`;
  })();
  const viaCookie = await get(fleet[0], "/version", { cookie: `session=${canaryCookie}` });
  check("a cookie the deployment names keeps a client on one version", cookieOn.code === 0 && withCookie.every((answer) => answer.serving.canary.keyCookie === "session") && byCookie.size === 1 && viaCookie.json.version === "v2", `session=abc123 -> ${[...byCookie]}; session=${canaryCookie} -> ${viaCookie.json.version}`);

  await get(fleet[0], "/d1/put?id=by-canary", { "x-celld-version": "canary" });
  const shared = await get(fleet[1], "/d1", { "x-celld-version": "stable" });
  check("both versions use the same D1 database", shared.json.ids.includes("by-canary"), "a row written by the canary is read by the stable version");
  await get(fleet[0], "/queue/send?id=during-canary", { "x-celld-version": "canary" });
  const consumed = await until("the job sent by the canary", 30, async () => (await call(fleet[0], "/queue/done")).json.jobs.find((job) => job.id === "during-canary"));
  const manual = await act(fleet[0], "/introspect/cron/trigger?write=1", { cron: "* * * * *" });
  const tick = (await call(fleet[0], "/ticks")).json.ticks.find((row) => row.at === manual.json.run.scheduledTime);
  check("queue consumers and cron triggers stay on the stable version", consumed.version === "v1" && tick.version === "v1", `job handled by ${consumed.version}, scheduled handler ran ${tick.version}`);

  const counted = (await ask(fleet[0], "/deployment")).json.serving.versions;
  const canaryStats = counted.find((entry) => entry.role === "canary");
  const stableStats = counted.find((entry) => entry.role === "stable");
  await get(fleet[0], "/fail", { "x-celld-version": "canary" });
  const afterFailure = (await ask(fleet[0], "/deployment")).json.serving.versions.find((entry) => entry.role === "canary");
  check(
    "requests, errors and latency are counted by version",
    canaryStats.requests > 0 && stableStats.requests > canaryStats.requests && canaryStats.errors === 0 && afterFailure.errors === 1 && afterFailure.status["5xx"] === 1 &&
      canaryStats.latencyMs.counts.reduce((sum, count) => sum + count, 0) === canaryStats.requests && canaryStats.latencyMs.counts.length === canaryStats.latencyMs.bounds.length + 1,
    `node-1: stable ${stableStats.requests} requests, canary ${canaryStats.requests} requests and ${afterFailure.errors} error after one failing request`,
  );

  const bad = await act(fleet[0], "/deployment/canary?write=1", { version: "ffffffffffffffff", percent: 5 });
  const unsigned = await act(fleet[0], "/deployment/abort?write=1", undefined, false);
  const unflagged = await act(fleet[0], "/deployment/abort");
  const still = (await ask(fleet[0], "/deployment")).json.pointer;
  check(
    "a version that is not in the bucket, an unsigned step and a step without write=1 change nothing",
    bad.status === 409 && unsigned.status === 401 && unflagged.status === 403 && still.canary.version === v2 && still.canary.percent === 10,
    `${bad.status} ${bad.json?.error?.message?.slice(0, 60)}; ${unsigned.status}; ${unflagged.status}`,
  );

  section("gradual deployment: every node restarts during the canary");
  const failedBefore = stats.failed;
  await restartAll();
  await until("the health checks", 20, () => up.size === 3);
  const restarted = await inStep("the canary at 10% after the restarts", 90);
  const again = await measure("v2");
  const changed = keys.filter((key) => again.versions.get(key) !== ten.versions.get(key)).length;
  check("after the restarts every node serves both versions again", restarted.every((answer) => answer.serving.canary?.version === v2 && answer.serving.canary.percent === 10), `canary ${v2} at 10% on three nodes`);
  check("every key is on the version it had before the restarts", changed === 0 && again.disagreements === 0 && again.unanswered === 0, `${again.share.toFixed(2)}% on the canary; ${changed} keys changed`);
  const restartedLoad = await cellVersions();
  // The restarts moved the objects between the nodes. Reading them brings
  // every one back into memory on whichever node owns it now.
  const restartedSpread = await spreadVersions();
  const movedByRestart =
    cells.filter((cell) => restartedLoad.versions.get(cell.name) !== tenLoad.versions.get(cell.name)).length +
    [...tenSpread].filter(([name, version]) => restartedSpread.get(name) !== version).length;
  check(
    "every Durable Object is on the version it had before the restarts, on whichever node owns it now",
    movedByRestart === 0 && restartedLoad.disagreements === 0 && restartedSpread.size === 300,
    `${cells.length + restartedSpread.size} objects, ${movedByRestart} changed; ${[...restartedSpread.values()].filter((version) => version === "v2").length} of 300 on the canary`,
  );
  check("no request failed while the nodes restarted", stats.failed === failedBefore, JSON.stringify({ ok: stats.ok, retried: stats.retried, failed: stats.failed, failures: stats.failures }));

  section("gradual deployment: 50%");
  const moved = await act(fleet[1], "/deployment/canary?write=1", { percent: 50 });
  check("POST /deployment/canary moves the share", moved.status === 200 && moved.json.pointer.canary.percent === 50 && moved.json.pointer.canary.version === v2 && moved.json.pointer.canary.keyCookie === "session", `node-2: ${JSON.stringify(moved.json?.node)}`);
  // The other two nodes are told to look now. Nothing is rebuilt: the
  // stable version is reported unchanged, at the generation it had.
  const followers = [];
  for (const node of [fleet[0], fleet[2]]) {
    const generation = (await ask(node, "/deployment")).json.serving.stable.generation;
    const reply = await (await fetch(`${internal(node)}/reload?soft=1`, { method: "POST" })).json();
    followers.push(reply.ok === true && reply.outcome === "unchanged" && reply.generation === generation && reply.canary?.percent === 50);
  }
  check("POST /reload?soft=1 makes a node follow the pointer at once, without a rebuild", followers.every(Boolean), `node-1 and node-3: ${followers.join(", ")}`);
  const atFifty = await inStep("the canary at 50%");
  const fifty = await measure("v2");
  check("50% of the keys get the canary", Math.abs(fifty.share - 50) <= 3 && fifty.unanswered === 0 && fifty.disagreements === 0, `${fifty.share.toFixed(2)}% of ${keys.length} keys`);
  const left = keys.filter((key) => ten.versions.get(key) === "v2" && fifty.versions.get(key) !== "v2").length;
  check("no key that had the canary at 10% went back to the stable version", left === 0, `${[...ten.versions.values()].filter((version) => version === "v2").length} keys stayed`);
  const fiftyCells = residents(atFifty);
  const fiftyCellShare = ((fiftyCells[v2] ?? 0) * 100) / ((fiftyCells[v1] ?? 0) + (fiftyCells[v2] ?? 0));
  check("about half of the Durable Objects run the canary", Math.abs(fiftyCellShare - 50) <= 7, `${fiftyCells[v2]} of ${(fiftyCells[v1] ?? 0) + (fiftyCells[v2] ?? 0)} in memory: ${fiftyCellShare.toFixed(1)}%`);
  const fiftyLoad = await cellVersions();
  const wentBack = cells.filter((cell) => tenLoad.versions.get(cell.name) === "v2" && fiftyLoad.versions.get(cell.name) !== "v2").length;
  check("a Durable Object still runs one version, and none went back", fiftyLoad.disagreements === 0 && wentBack === 0, `${[...fiftyLoad.versions.values()].filter((version) => version === "v2").length} of ${cells.length} load objects on the canary`);

  section("gradual deployment: promotion");
  const promoted = await act(fleet[2], "/deployment/promote?write=1");
  check("POST /deployment/promote makes the canary the stable version", promoted.status === 200 && promoted.json.pointer.stable.version === v2 && promoted.json.pointer.canary === null, `stable ${promoted.json?.pointer?.stable?.version}`);
  const afterPromotion = await inStep("the promoted version");
  const all = await measure("v2");
  const promotedCells = residents(afterPromotion);
  check("every key and every Durable Object is on the promoted version", all.share === 100 && all.unanswered === 0 && Object.keys(promotedCells).join() === v2, `${all.share}% of the keys; objects ${JSON.stringify(promotedCells)}`);
  const attachment = JSON.parse(await s3get(bucket, "deploy/queues/ops-jobs/consumer.json"));
  const named = JSON.parse(await s3get(bucket, "deploy/fleet-ops/current.json"));
  await call(fleet[0], "/queue/send?id=after-promotion");
  const handled = await until("a job after the promotion", 30, async () => (await call(fleet[0], "/queue/done")).json.jobs.find((job) => job.id === "after-promotion"));
  check(
    "the queue consumer and the script's own pointer moved with the promotion",
    attachment.consumer.version === v2 && named.version === v2 && !("canary" in named) && handled.version === "v2",
    `consumer ${attachment.consumer.version}; job handled by ${handled.version}`,
  );
  const drained = await until("the old version to drain", 90, async () => {
    for (const node of fleet) if ((await state(node)).deployment.draining.length !== 0) return null;
    return true;
  }, 1000);
  check("no node holds the old version any more", drained === true, "deployment.draining is empty on three nodes");

  section("gradual deployment: a second canary, aborted");
  const second = celld(bin, ["deploy", ".", "--bucket", `s3://${bucket}`, "--canary", "20"], variant("v3"));
  const atTwenty = await inStep("the second canary at 20%");
  const v3 = atTwenty[0].pointer.canary.version;
  const twenty = await measure("v3");
  check("a second canary takes its share", second.code === 0 && Math.abs(twenty.share - 20) <= 2.5 && twenty.disagreements === 0, `${twenty.share.toFixed(2)}% of the keys on ${v3}`);
  const overlap = keys.filter((key) => ten.versions.get(key) === "v2" && twenty.versions.get(key) === "v3").length;
  check("it is not the same keys that go first again", overlap < [...ten.versions.values()].filter((version) => version === "v2").length * 0.5, `${overlap} keys were in the first tenth of both canaries`);
  const twentyLoad = await cellVersions();
  if (previous) {
    // A node of the previous release reads the same pointer. It does not
    // know the canary member, so it serves the stable version to every
    // request, also to one that names the canary.
    const old = defineNode("node-old", 3, { bin: previous, bucket, env });
    startNode(old);
    await waitHealthy(old, 180);
    const seenOnOld = new Set();
    let onOld = 0;
    await pool(300, 16, async (index) => {
      const answer = await get(old, "/version", { "x-celld-version-key": keys[index] });
      if (answer.status === 200) {
        onOld++;
        seenOnOld.add(answer.json.version);
      }
    });
    const named = await get(old, "/version", { "x-celld-version": "canary" });
    const oldState = await state(old);
    check(
      "a node of the previous release joins during the canary and serves the stable version",
      onOld === 300 && [...seenOnOld].join() === "v2" && named.json.version === "v2" && oldState.deployment.version === v2,
      `${celld(previous, ["--version"]).out.split("\n").find((line) => line.startsWith("celld "))}: ${onOld} of 300 keys answered by ${[...seenOnOld]}`,
    );
    signal(old, "SIGTERM");
    await waitExit(old, 120);
    await sleep(3000);
  }
  const aborted = celld(bin, ["deployment", "abort", "--bucket", `s3://${bucket}`]);
  check("celld deployment abort removes the canary", aborted.code === 0 && aborted.out.includes(`${v2} at 100%`), aborted.out.split("\n").find((line) => line.includes("at 100%")));
  const afterAbort = await inStep("the stable version alone");
  const none = await measure("v3");
  const abortedCells = residents(afterAbort);
  const abortedLoad = await cellVersions();
  check(
    "after the abort every key and every Durable Object is back on the stable version",
    none.share === 0 && none.unanswered === 0 && Object.keys(abortedCells).join() === v2 && [...abortedLoad.versions.values()].every((version) => version === "v2") && abortedLoad.disagreements === 0,
    `${[...twentyLoad.versions.values()].filter((version) => version === "v3").length} load objects had run the canary; objects now ${JSON.stringify(abortedCells)}`,
  );
  section("gradual deployment: a canary that does not build");
  const brokenDeploy = celld(bin, ["deploy", ".", "--bucket", `s3://${bucket}`, "--canary", "30"], variant("v4", true));
  const refused = await until("every node to report the canary it could not build", 60, async () => {
    const answers = [];
    for (const node of fleet) {
      const answer = (await ask(node, "/deployment")).json;
      if (!answer.serving.canaryError) return null;
      answers.push(answer);
    }
    return answers;
  });
  const broken = await measure("v4");
  const softReload = await (await fetch(`${internal(fleet[0])}/reload?soft=1`, { method: "POST" })).json();
  check(
    "a canary that no node can build is reported by every node, and the stable version serves everything",
    brokenDeploy.code === 0 && refused.every((answer) => answer.inSync === false && answer.serving.canary === null && answer.serving.stable.version === v2 && answer.serving.canaryError.error.includes("this version does not load")) &&
      broken.unanswered === 0 && [...broken.versions.values()].every((version) => version === "v2") && softReload.canaryError.version === refused[0].pointer.canary.version,
    `canaryError on three nodes: ${refused[0].serving.canaryError.error.slice(0, 80)}; ${keys.length} keys on the stable version`,
  );
  const cleared = await act(fleet[0], "/deployment/abort?write=1");
  const afterBroken = await inStep("the stable version after the broken canary");
  check("the abort clears it", cleared.status === 200 && afterBroken.every((answer) => answer.serving.canaryError === null && answer.pointer.canary === null), "canaryError is null on three nodes");

  const status = celld(bin, ["deployment", "status", "--json", "--bucket", `s3://${bucket}`]);
  const pointer = JSON.parse(status.out.split("\n").find((line) => line.startsWith("{")));
  check("celld deployment status reads the pointer", pointer.version === v2 && !("canary" in pointer), `stable ${pointer.version}`);

  section("gradual deployment: results");
  running = false;
  await sleep(500);
  check("no request of the load failed during the gradual deployment", stats.failed === 0, JSON.stringify(stats));
  await verifyWrites("canary at 10%, restarts, 50%, promotion, second canary, abort");
  note(`split accuracy: asked 10%, measured ${ten.share.toFixed(2)}%; asked 50%, measured ${fifty.share.toFixed(2)}%; asked 20%, measured ${twenty.share.toFixed(2)}% (${keys.length} keys each)`);
}

/** `count` parallel GETs of a URL, each on its own connection. Returns the outcomes by status. */
async function burst(url, count) {
  const outcomes = {};
  await Promise.all(
    Array.from({ length: count }, async () => {
      let outcome;
      try {
        const response = await fetch(url, { signal: AbortSignal.timeout(5000), headers: { connection: "close" } });
        await response.arrayBuffer();
        outcome = String(response.status);
      } catch (error) {
        outcome = error.name === "TimeoutError" ? "timeout" : (error.cause?.code ?? error.name);
      }
      outcomes[outcome] = (outcomes[outcome] ?? 0) + 1;
    }),
  );
  return outcomes;
}

/** A node that starts before the first deployment answers, stops on request, and serves the deployment when it arrives. */
async function beforeTheFirstDeployment() {
  section("a node without a deployment");
  const idle = defineNode("node-idle", 4, { bin, bucket, env });
  startNode(idle);
  startNode(fleet[0]);
  const started = now();
  const health = await until("the health path of a node without a deployment", 30, async () => {
    const response = await fetch(`${pub(fleet[0])}/.well-known/celld/health`, { signal: AbortSignal.timeout(2000) });
    return { status: response.status, state: response.headers.get("x-celld-state"), body: await response.json() };
  });
  check(
    "the health path answers at once: not healthy, and why",
    health.status === 503 && health.body.ok === false && health.body.reason === "no_deployment" && health.state === "no-deployment",
    `${health.status} ${JSON.stringify(health.body)} ${now() - started} ms after the start`,
  );
  const other = await call(fleet[0], "/cell/a/put?id=1", 3000);
  const internalState = await ask(fleet[0], "/state");
  const levels = await ask(fleet[0], "/log-level");
  check(
    "every other path answers 503, and the internal listener answers too",
    other.status === 503 && other.json.error === "no_deployment" && internalState.status === 503 && internalState.json.awaiting_deployment === true && levels.status === 200,
    `public ${other.status} ${other.json?.error}; /state ${internalState.status}; /log-level ${levels.status}`,
  );
  const flood = await burst(`${pub(fleet[0])}/.well-known/celld/health`, 600);
  check("600 connections at once are all answered", flood["503"] === 600, JSON.stringify(flood));
  const stopAt = now();
  const stop = await fetch(`${internal(idle)}/shutdown`, { method: "POST", signal: AbortSignal.timeout(5000) });
  const exit = await waitExit(idle, 10);
  check("POST /shutdown is answered and the node stops", stop.status === 200 && exit.code === 0, `200 and exit ${exit.code} in ${now() - stopAt} ms`);

  const pid = fleet[0].process.pid;
  const deployed = celld(bin, ["deploy", ".", "--bucket", `s3://${bucket}`], path.join(root, "scripts/fleet-test/ops-worker"));
  check("deploy", deployed.code === 0, deployed.out.trim().split("\n").at(-1));
  await waitHealthy(fleet[0]);
  const served = await call(fleet[0], "/version");
  check(
    "the waiting node serves the deployment without a restart",
    served.status === 200 && served.json.version === "v1" && fleet[0].exit === null && fleet[0].process.pid === pid,
    `healthy ${now() - started} ms after its start, same process`,
  );
}

export async function run() {
  section("start: three nodes of this build");
  note(celld(bin, ["--version"]).out.split("\n").find((line) => line.startsWith("celld ")));
  await startS3([bucket]);
  await beforeTheFirstDeployment();
  for (const node of fleet.slice(1)) startNode(node);
  for (const node of fleet) await waitHealthy(node);
  if (only.has("introspect")) await introspection();
  if (only.has("gradual")) await gradual();
  running = false;
}
