// The Worker of scripts/fleet-test.sh: a Durable Object with a SQLite table,
// and a D1 database. Every write returns only after celld proved it durable,
// so the test can call a 200 an acknowledged write.
import { DurableObject } from "cloudflare:workers";

export class Probe extends DurableObject {
  constructor(ctx, env) {
    super(ctx, env);
    ctx.storage.sql.exec("CREATE TABLE IF NOT EXISTS item (id TEXT PRIMARY KEY)");
  }

  async fetch(request) {
    const url = new URL(request.url);
    const id = this.ctx.id.toString();
    if (request.headers.get("upgrade")?.toLowerCase() === "websocket") {
      const pair = new WebSocketPair();
      this.ctx.acceptWebSocket(pair[0]);
      return new Response(null, { status: 101, webSocket: pair[1] });
    }
    if (url.pathname.endsWith("/put")) {
      this.ctx.storage.sql.exec("INSERT OR REPLACE INTO item (id) VALUES (?)", url.searchParams.get("id"));
      return Response.json({ ok: true, cell: id });
    }
    if (url.pathname.endsWith("/inc")) {
      // A counter: the answer is the new value, so a value answered twice
      // is an acknowledged write that another writer of the cell lost.
      this.ctx.storage.sql.exec("CREATE TABLE IF NOT EXISTS counter (id INTEGER PRIMARY KEY, n INTEGER NOT NULL)");
      const n = this.ctx.storage.sql
        .exec("INSERT INTO counter (id, n) VALUES (1, 1) ON CONFLICT (id) DO UPDATE SET n = n + 1 RETURNING n")
        .one().n;
      return Response.json({ n });
    }
    if (url.pathname.endsWith("/count")) {
      this.ctx.storage.sql.exec("CREATE TABLE IF NOT EXISTS counter (id INTEGER PRIMARY KEY, n INTEGER NOT NULL)");
      return Response.json({ n: this.ctx.storage.sql.exec("SELECT n FROM counter WHERE id = 1").toArray()[0]?.n ?? 0 });
    }
    if (url.pathname.endsWith("/blob")) {
      // One large row: its bytes travel to the followers in one append.
      const text = await request.text();
      this.ctx.storage.sql.exec("CREATE TABLE IF NOT EXISTS blob (id INTEGER PRIMARY KEY, body TEXT)");
      this.ctx.storage.sql.exec("INSERT OR REPLACE INTO blob (id, body) VALUES (1, ?)", text);
      return Response.json({ ok: true, bytes: text.length });
    }
    if (url.pathname.endsWith("/blob-size")) {
      const row = this.ctx.storage.sql.exec("SELECT length(body) AS bytes FROM blob WHERE id = 1").toArray()[0];
      return Response.json({ bytes: row?.bytes ?? 0 });
    }
    const ids = this.ctx.storage.sql.exec("SELECT id FROM item ORDER BY id").toArray().map((row) => row.id);
    return Response.json({ cell: id, ids });
  }

  // One message is one row. The answer is the acknowledgement: celld holds
  // it until the row is durable.
  async webSocketMessage(ws, message) {
    const { id } = JSON.parse(message);
    this.ctx.storage.sql.exec("INSERT OR REPLACE INTO item (id) VALUES (?)", id);
    ws.send(JSON.stringify({ id }));
  }

  async webSocketClose(ws, code) {
    try {
      ws.close(code === 1005 || code === 1006 ? 1000 : code);
    } catch {}
  }
}

let schema = false;
async function db(env) {
  if (!schema) {
    await env.DB.prepare("CREATE TABLE IF NOT EXISTS item (id TEXT PRIMARY KEY)").run();
    schema = true;
  }
  return env.DB;
}

// A lazy initialization kept in a module variable: the first request of an
// isolate creates the promise, and every request that arrives before it
// settles awaits the same one. Its query only reads, so the test can call a
// failed request a failure of the node.
let ready = null;
function ensureReady(env) {
  ready ??= env.DB.prepare("SELECT 1 AS one")
    .first()
    .then(
      () => undefined,
      (error) => {
        ready = null;
        throw error;
      },
    );
  return ready;
}

export default {
  async fetch(request, env) {
    const url = new URL(request.url);
    const parts = url.pathname.split("/").filter(Boolean);
    if (parts[0] === "lazy") {
      // /lazy answers as soon as the shared promise settles. /lazy/<name>
      // then reads D1 and the cell: the operations of a request that only
      // waited for the promise.
      await ensureReady(env);
      if (!parts[1]) return Response.json({ ok: true });
      const row = await env.DB.prepare("SELECT count(*) AS n FROM item").first();
      const cell = await env.PROBE.get(env.PROBE.idFromName(parts[1])).fetch("http://cell/");
      return Response.json({ rows: row.n, ids: (await cell.json()).ids.length });
    }
    if (parts[0] === "cell" && parts[1]) {
      return env.PROBE.get(env.PROBE.idFromName(parts[1])).fetch(request);
    }
    if (parts[0] === "d1" && parts[1] === "put") {
      await (await db(env)).prepare("INSERT OR REPLACE INTO item (id) VALUES (?)").bind(url.searchParams.get("id")).run();
      return Response.json({ ok: true });
    }
    if (parts[0] === "d1") {
      const { results } = await (await db(env)).prepare("SELECT id FROM item ORDER BY id").all();
      return Response.json({ ids: results.map((row) => row.id) });
    }
    return new Response("not found", { status: 404 });
  },
};
