// The Worker of `scripts/fleet-test.sh ops`: everything a deployment runs
// besides HTTP, and a version label for the gradual deployment checks.
//
// A Durable Object with a SQLite table, a D1 database, a queue with a
// dead-letter queue, a workflow, two cron triggers, and one static asset. Every write returns
// only after celld proved it durable, so the test can call a 200 an
// acknowledged write. `env.VERSION` comes from the config: the test deploys
// the same code under two labels.
import { DurableObject, WorkflowEntrypoint } from "cloudflare:workers";

export class Probe extends DurableObject {
  constructor(ctx, env) {
    super(ctx, env);
    ctx.storage.sql.exec("CREATE TABLE IF NOT EXISTS item (id TEXT PRIMARY KEY, version TEXT)");
  }

  async fetch(request) {
    const url = new URL(request.url);
    const version = this.env.VERSION;
    if (url.pathname.endsWith("/put")) {
      this.ctx.storage.sql.exec("INSERT OR REPLACE INTO item (id, version) VALUES (?, ?)", url.searchParams.get("id"), version);
      return Response.json({ ok: true, version });
    }
    if (url.pathname.endsWith("/alarm")) {
      await this.ctx.storage.setAlarm(Date.now() + Number(url.searchParams.get("in") ?? 3600000));
      return Response.json({ ok: true, version });
    }
    const ids = this.ctx.storage.sql.exec("SELECT id FROM item ORDER BY id").toArray().map((row) => row.id);
    return Response.json({ version, ids });
  }

  async alarm() {}
}

export class Pipeline extends WorkflowEntrypoint {
  async run(event, step) {
    const params = event.payload ?? {};
    const first = await step.do("first", async () => ({ n: params.n ?? 0 }));
    if (params.sleepMs) await step.sleep("pause", params.sleepMs);
    if (params.wait) await step.waitForEvent("go", { type: "go", timeout: "1 hour" });
    if (params.fail) {
      await step.do("boom", { retries: { limit: 0, delay: 1000 } }, async () => {
        throw new Error("boom");
      });
    }
    return { done: first.n };
  }
}

let schema = false;
async function db(env) {
  if (!schema) {
    await env.DB.batch([
      env.DB.prepare("CREATE TABLE IF NOT EXISTS item (id TEXT PRIMARY KEY)"),
      env.DB.prepare("CREATE TABLE IF NOT EXISTS job (id TEXT PRIMARY KEY, version TEXT)"),
      env.DB.prepare("CREATE TABLE IF NOT EXISTS tick (at INTEGER, cron TEXT, version TEXT)"),
    ]);
    schema = true;
  }
  return env.DB;
}

export default {
  async fetch(request, env) {
    const url = new URL(request.url);
    const parts = url.pathname.split("/").filter(Boolean);
    const version = env.VERSION;
    if (parts[0] === "version") return Response.json({ version });
    if (parts[0] === "fail") return new Response("failed on purpose", { status: 500 });
    if (parts[0] === "cell" && parts[1]) {
      return env.PROBE.get(env.PROBE.idFromName(parts[1])).fetch(request);
    }
    if (parts[0] === "d1" && parts[1] === "put") {
      await (await db(env)).prepare("INSERT OR REPLACE INTO item (id) VALUES (?)").bind(url.searchParams.get("id")).run();
      return Response.json({ ok: true, version });
    }
    if (parts[0] === "d1") {
      const { results } = await (await db(env)).prepare("SELECT id FROM item ORDER BY id").all();
      return Response.json({ ids: results.map((row) => row.id) });
    }
    if (parts[0] === "queue" && parts[1] === "send") {
      await db(env);
      await env.JOBS.send(
        { id: url.searchParams.get("id"), fail: url.searchParams.has("fail") },
        { delaySeconds: Number(url.searchParams.get("delay") ?? 0) },
      );
      return Response.json({ ok: true });
    }
    if (parts[0] === "queue" && parts[1] === "done") {
      const { results } = await (await db(env)).prepare("SELECT id, version FROM job ORDER BY id").all();
      return Response.json({ jobs: results });
    }
    if (parts[0] === "ticks") {
      const { results } = await (await db(env)).prepare("SELECT at, cron, version FROM tick ORDER BY at").all();
      return Response.json({ ticks: results });
    }
    if (parts[0] === "wf" && parts[1] === "create") {
      const params = JSON.parse(url.searchParams.get("params") ?? "{}");
      const instance = await env.PIPELINE.create({ id: url.searchParams.get("id"), params });
      return Response.json({ id: instance.id });
    }
    if (parts[0] === "wf" && parts[1] === "status") {
      const instance = await env.PIPELINE.get(url.searchParams.get("id"));
      return Response.json(await instance.status());
    }
    if (parts[0] === "wf" && parts[1] === "event") {
      const instance = await env.PIPELINE.get(url.searchParams.get("id"));
      await instance.sendEvent({ type: "go", payload: {} });
      return Response.json({ ok: true });
    }
    return new Response("not found", { status: 404 });
  },

  // A job marked `fail` is retried once and then moves to the dead-letter
  // queue, which has no consumer: its messages stay there.
  async queue(batch, env) {
    const database = await db(env);
    for (const message of batch.messages) {
      if (message.body.fail) {
        message.retry();
        continue;
      }
      await database.prepare("INSERT OR REPLACE INTO job (id, version) VALUES (?, ?)").bind(message.body.id, env.VERSION).run();
      message.ack();
    }
  },

  // The yearly trigger exists to be run by hand, and it fails.
  async scheduled(controller, env) {
    if (controller.cron === "0 0 1 1 *") throw new Error("the yearly job failed");
    await (await db(env)).prepare("INSERT INTO tick (at, cron, version) VALUES (?, ?, ?)").bind(controller.scheduledTime, controller.cron, env.VERSION).run();
  },
};
