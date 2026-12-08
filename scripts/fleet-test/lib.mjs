// Helpers of scripts/fleet-test.sh: a local S3 server, celld processes, and
// the small clients the checks need. No dependency beyond Node.js.
import { spawn, spawnSync } from "node:child_process";
import crypto from "node:crypto";
import fs from "node:fs";
import https from "node:https";
import net from "node:net";
import os from "node:os";
import path from "node:path";

export const root = path.resolve(import.meta.dirname, "../..");
export const base = Number(process.env.FLEET_TEST_PORT_BASE ?? 19200);
export const work = process.env.FLEET_TEST_DIR ?? fs.mkdtempSync(path.join(os.tmpdir(), "celld-fleet-test-"));
export const accessKey = "fleettestaccess";
export const secretKey = "fleettestsecret0123456789";
export const endpoint = `http://127.0.0.1:${base}`;
const gateway = process.env.VERSITYGW ?? "versitygw";

fs.mkdirSync(path.join(work, "logs"), { recursive: true });

export const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
export const now = () => Date.now();

// ── Results ────────────────────────────────────────────────────────────────

const results = [];
export function note(text) {
  console.log(`   ${text}`);
}
export function section(title) {
  console.log(`\n== ${title}`);
}
/** Record one assertion. A failed one ends the run after the logs are kept. */
export function check(name, ok, detail = "") {
  results.push({ name, ok });
  console.log(`${ok ? "ok  " : "FAIL"} ${name}${detail ? `: ${detail}` : ""}`);
  if (!ok) throw new Error(`check failed: ${name}`);
}
export function summary() {
  const failed = results.filter((result) => !result.ok).length;
  console.log(`\n${results.length - failed} of ${results.length} checks passed; work directory ${work}`);
  return failed === 0;
}

/** Poll `probe` until it returns a truthy value. */
export async function until(what, seconds, probe, interval = 250) {
  const deadline = now() + seconds * 1000;
  let last;
  for (;;) {
    try {
      last = await probe();
      if (last) return last;
    } catch (error) {
      last = error;
    }
    if (now() > deadline) throw new Error(`timed out after ${seconds}s waiting for ${what}; last: ${String(last)}`);
    await sleep(interval);
  }
}

// ── The S3 server ──────────────────────────────────────────────────────────

let gatewayProcess;
// `FLEET_TEST_S3_IMAGE` runs the S3 server from a versitygw container image
// instead of a binary (a machine without Go). The container is named
// `fcq-s3-<port base>`, freezes with `docker pause` and goes with the run.
const gatewayImage = process.env.FLEET_TEST_S3_IMAGE;
const gatewayContainer = `fcq-s3-${base}`;
const docker = (...args) => spawnSync("docker", args, { encoding: "utf8" });
export function startS3(buckets) {
  if (gatewayImage) {
    docker("rm", "-f", gatewayContainer);
    const mkdirs = buckets.map((bucket) => `/s3/data/${bucket}`).join(" ");
    const started = docker(
      "run", "-d", "--name", gatewayContainer, "-p", `127.0.0.1:${base}:7070`,
      "-e", `ROOT_ACCESS_KEY=${accessKey}`, "-e", `ROOT_SECRET_KEY=${secretKey}`,
      "--entrypoint", "sh", gatewayImage, "-c",
      `mkdir -p /s3/meta ${mkdirs} && exec versitygw --port :7070 --quiet posix --sidecar /s3/meta /s3/data`,
    );
    if (started.status !== 0) {
      console.error(`cannot start the S3 container from ${gatewayImage}: ${started.stderr}`);
      process.exit(2);
    }
    return until("the S3 server", 30, async () => (await fetch(endpoint)).status > 0);
  }
  const data = path.join(work, "s3", "data");
  for (const bucket of buckets) fs.mkdirSync(path.join(data, bucket), { recursive: true });
  fs.mkdirSync(path.join(work, "s3", "meta"), { recursive: true });
  const log = fs.openSync(path.join(work, "logs", "s3.log"), "a");
  gatewayProcess = spawn(
    gateway,
    ["--port", `127.0.0.1:${base}`, "--quiet", "posix", "--sidecar", path.join(work, "s3", "meta"), data],
    { env: { ...process.env, ROOT_ACCESS_KEY: accessKey, ROOT_SECRET_KEY: secretKey }, stdio: ["ignore", log, log] },
  );
  gatewayProcess.on("error", (error) => {
    console.error(`cannot start the S3 server ${gateway}: ${error.message}. Set VERSITYGW to the versitygw binary.`);
    process.exit(2);
  });
  return until("the S3 server", 20, async () => (await fetch(endpoint)).status > 0);
}
/** Freeze or thaw the S3 server: a bucket that does not answer. */
export function freezeS3(frozen) {
  if (gatewayImage) docker(frozen ? "pause" : "unpause", gatewayContainer);
  else process.kill(gatewayProcess.pid, frozen ? "SIGSTOP" : "SIGCONT");
}

const hmac = (key, data) => crypto.createHmac("sha256", key).update(data).digest();
const sha256 = (data) => crypto.createHash("sha256").update(data).digest("hex");
const encodeKey = (key) => key.split("/").map((part) => encodeURIComponent(part).replace(/[!'()*]/g, (c) => `%${c.charCodeAt(0).toString(16).toUpperCase()}`)).join("/");

/** One signed S3 request (path style, SigV4). */
export async function s3(method, bucket, key, body, query = "") {
  const url = new URL(`${endpoint}/${bucket}/${encodeKey(key)}${query ? `?${query}` : ""}`);
  const amzDate = new Date().toISOString().replace(/[-:]|\.\d{3}/g, "");
  const date = amzDate.slice(0, 8);
  const payload = sha256(body ?? "");
  const headers = { host: url.host, "x-amz-content-sha256": payload, "x-amz-date": amzDate };
  const signed = Object.keys(headers).sort().join(";");
  const canonical = [
    method,
    url.pathname,
    [...url.searchParams.entries()].map(([k, v]) => `${encodeURIComponent(k)}=${encodeURIComponent(v)}`).sort().join("&"),
    ...Object.keys(headers).sort().map((name) => `${name}:${headers[name]}`),
    "",
    signed,
    payload,
  ].join("\n");
  const scope = `${date}/us-east-1/s3/aws4_request`;
  const toSign = ["AWS4-HMAC-SHA256", amzDate, scope, sha256(canonical)].join("\n");
  const signingKey = hmac(hmac(hmac(hmac(`AWS4${secretKey}`, date), "us-east-1"), "s3"), "aws4_request");
  const signature = crypto.createHmac("sha256", signingKey).update(toSign).digest("hex");
  return fetch(url, {
    method,
    body,
    headers: { ...headers, authorization: `AWS4-HMAC-SHA256 Credential=${accessKey}/${scope}, SignedHeaders=${signed}, Signature=${signature}` },
  });
}
export async function s3get(bucket, key) {
  const response = await s3("GET", bucket, key);
  return response.ok ? response.text() : null;
}
export async function s3put(bucket, key, body) {
  const response = await s3("PUT", bucket, key, body);
  if (!response.ok) throw new Error(`PUT ${bucket}/${key}: ${response.status} ${await response.text()}`);
}
/** Every key under `prefix`. */
export async function s3list(bucket, prefix) {
  const keys = [];
  let token = "";
  for (;;) {
    const query = `list-type=2&prefix=${encodeURIComponent(prefix)}${token ? `&continuation-token=${encodeURIComponent(token)}` : ""}`;
    const text = await (await s3("GET", bucket, "", undefined, query)).text();
    for (const match of text.matchAll(/<Key>([^<]+)<\/Key>/g)) keys.push(match[1].replaceAll("&amp;", "&"));
    const next = text.match(/<NextContinuationToken>([^<]+)</);
    if (!next) return keys;
    token = next[1];
  }
}

// ── celld nodes ────────────────────────────────────────────────────────────

export const nodes = new Map();
const baseEnv = () => ({
  ...process.env,
  AWS_ACCESS_KEY_ID: accessKey,
  AWS_SECRET_ACCESS_KEY: secretKey,
  AWS_REGION: "us-east-1",
  S3_ENDPOINT: endpoint,
  RUST_LOG: process.env.RUST_LOG ?? "info",
});

export const pub = (node) => `http://127.0.0.1:${base + 1 + node.index}`;
export const internal = (node) => `http://127.0.0.1:${base + 21 + node.index}`;
export const peerPort = (node) => base + 41 + node.index;

/**
 * Define a node. `options`: bin, bucket, region, peer (TLS peer listener),
 * advertise (the plain internal address it publishes), env.
 */
export function defineNode(name, index, options) {
  const node = { name, index, exit: null, process: null, ...options };
  nodes.set(name, node);
  return node;
}

export function startNode(node) {
  const args = [
    "--bucket", `s3://${node.bucket}`,
    "--listen", `127.0.0.1:${base + 1 + node.index}`,
    "--internal-listen", `127.0.0.1:${base + 21 + node.index}`,
    "--advertise", node.advertise ?? `127.0.0.1:${base + 21 + node.index}`,
  ];
  // `peerAdvertise` is a port other than the listener's: a relay in front.
  if (node.peer) args.push("--peer-listen", `127.0.0.1:${peerPort(node)}`, "--peer-advertise", `127.0.0.1:${node.peerAdvertise ?? peerPort(node)}`);
  if (node.region) args.push("--node-region", node.region);
  const log = fs.openSync(path.join(work, "logs", `${node.name}.log`), "a");
  fs.writeSync(log, `\n--- start ${node.name} ${new Date().toISOString()} ${node.bin} ${args.join(" ")}\n`);
  node.exit = null;
  node.process = spawn(node.bin, args, {
    env: { ...baseEnv(), CELLD_NODE: node.name, CELLD_WATCH: path.join(work, "data", node.name), ...node.env },
    stdio: ["ignore", log, log],
  });
  const child = node.process;
  child.on("exit", (code, signal) => {
    if (node.process === child) node.exit = { code, signal };
  });
}

export async function healthy(node) {
  try {
    return (await fetch(`${pub(node)}/.well-known/celld/health`, { signal: AbortSignal.timeout(2000) })).status === 200;
  } catch {
    return false;
  }
}
export async function waitHealthy(node, seconds = 90) {
  await until(`${node.name} to report healthy`, seconds, async () => {
    if (node.exit) throw new Error(`${node.name} exited: ${JSON.stringify(node.exit)}`);
    return healthy(node);
  });
}
export async function state(node) {
  const response = await fetch(`${internal(node)}/state`, { signal: AbortSignal.timeout(3000) });
  return response.json();
}
export function signal(node, name) {
  if (node.process && !node.exit) process.kill(node.process.pid, name);
}
export async function waitExit(node, seconds = 60) {
  await until(`${node.name} to exit`, seconds, () => node.exit !== null, 100);
  return node.exit;
}
export function nodeLog(node) {
  return fs.readFileSync(path.join(work, "logs", `${node.name}.log`), "utf8");
}
export function stopAll() {
  for (const node of nodes.values()) {
    try {
      if (node.process && !node.exit) {
        process.kill(node.process.pid, "SIGCONT");
        process.kill(node.process.pid, "SIGKILL");
      }
    } catch {}
  }
  if (gatewayImage) {
    docker("logs", gatewayContainer).stdout && fs.writeFileSync(path.join(work, "logs", "s3.log"), docker("logs", gatewayContainer).stdout);
    docker("rm", "-f", gatewayContainer);
    return;
  }
  try {
    process.kill(gatewayProcess.pid, "SIGCONT");
    process.kill(gatewayProcess.pid, "SIGKILL");
  } catch {}
}

/** Run a celld subcommand to its end; returns { code, out }. */
export function celld(bin, args, cwd, env = {}) {
  const result = spawnSync(bin, args, { env: { ...baseEnv(), ...env }, cwd, encoding: "utf8", timeout: 120_000 });
  return { code: result.status, out: `${result.stdout ?? ""}${result.stderr ?? ""}` };
}

// ── Requests to the Worker ─────────────────────────────────────────────────

/**
 * GET a Worker path on a node, or POST `body` to it. Returns
 * { status, json, ms } and never throws.
 */
export async function call(node, pathAndQuery, timeoutMs = 20_000, body) {
  const started = now();
  try {
    const response = await fetch(`${pub(node)}${pathAndQuery}`, {
      signal: AbortSignal.timeout(timeoutMs),
      ...(body === undefined ? {} : { method: "POST", body }),
    });
    const text = await response.text();
    let json = null;
    try {
      json = JSON.parse(text);
    } catch {}
    return { status: response.status, json, text, ms: now() - started };
  } catch (error) {
    return { status: 0, json: null, text: String(error), ms: now() - started };
  }
}

/** The node that owns a cell, from its ownership record in the bucket. */
export async function ownerOf(bucket, cell) {
  const record = await s3get(bucket, `cells/Probe:${cell}/own.json`);
  return record ? JSON.parse(record).node : null;
}

// ── Clients for the peer listener ──────────────────────────────────────────

/** Send bytes over plain TCP and return what came back before the close. */
export function plainExchange(port, bytes, waitMs = 3000) {
  return new Promise((resolve) => {
    const chunks = [];
    const socket = net.connect(port, "127.0.0.1", () => socket.write(bytes));
    const done = () => {
      socket.destroy();
      resolve(Buffer.concat(chunks));
    };
    socket.on("data", (chunk) => chunks.push(chunk));
    socket.on("close", done);
    socket.on("error", done);
    setTimeout(done, waitMs);
  });
}

/**
 * One HTTPS request to a peer listener, as a client that trusts any
 * certificate. Returns { status, body, error }.
 */
export function tlsRequest(port, method, pathAndQuery, headers = {}, body, tlsOptions = {}) {
  return new Promise((resolve) => {
    const request = https.request(
      { host: "127.0.0.1", port, method, path: pathAndQuery, headers, agent: false, rejectUnauthorized: false, timeout: 8000, ...tlsOptions },
      (response) => {
        const chunks = [];
        response.on("data", (chunk) => chunks.push(chunk));
        response.on("end", () => resolve({ status: response.statusCode, body: Buffer.concat(chunks).toString(), headers: response.headers }));
      },
    );
    request.on("timeout", () => request.destroy(new Error("timeout")));
    request.on("error", (error) => resolve({ status: 0, body: "", error: error.message }));
    if (body) request.write(body);
    request.end();
  });
}

/** The fleet HMAC headers of a peer request (crates/celld/peer_auth.rs). */
export function peerHeaders(keyHex, { method, pathAndQuery, body = "", source = "fleet-test", target, timestamp = Date.now(), nonce }) {
  const bodyHash = sha256(body);
  nonce ??= crypto.randomBytes(16).toString("hex");
  const canonical = ["cells-peer-request-v1", "5", method, pathAndQuery, bodyHash, source, target, String(timestamp), nonce].join("\n");
  return {
    "x-cells-peer-version": "5",
    "x-cells-peer-source": source,
    "x-cells-peer-target": target,
    "x-cells-peer-timestamp": String(timestamp),
    "x-cells-peer-nonce": nonce,
    "x-cells-peer-body-sha256": bodyHash,
    "x-cells-peer-signature": crypto.createHmac("sha256", Buffer.from(keyHex, "hex")).update(canonical).digest("hex"),
  };
}

// ── A WebSocket client, and a relay that can lose its connections ──────────

/**
 * Open a WebSocket to a cell through `node` and send one message every
 * `everyMs`. Records each id with the socket state at the send, the ids the
 * cell acknowledged, and the close. `closed` resolves with the close code.
 */
export function editor(node, cell, prefix, everyMs = 5) {
  const sent = [];
  const acked = new Set();
  let serial = 0;
  let timer;
  let resolveOpen;
  let resolveClosed;
  const opened = new Promise((resolve) => (resolveOpen = resolve));
  const closed = new Promise((resolve) => (resolveClosed = resolve));
  const socket = new WebSocket(`${pub(node).replace(/^http/, "ws")}/cell/${cell}`);
  socket.onopen = () => {
    resolveOpen(true);
    timer = setInterval(() => {
      const id = `${prefix}-${serial++}`;
      // Only a message sent on an open socket counts: a client knows that a
      // send on a closing socket goes nowhere.
      if (socket.readyState !== WebSocket.OPEN) return;
      sent.push(id);
      socket.send(JSON.stringify({ id }));
    }, everyMs);
  };
  socket.onmessage = (event) => acked.add(JSON.parse(event.data).id);
  socket.onerror = () => resolveOpen(false);
  socket.onclose = (event) => {
    clearInterval(timer);
    resolveOpen(false);
    resolveClosed(event.code);
  };
  return { sent, acked, opened, closed, close: () => socket.close(1000) };
}

/**
 * A TCP relay on `listenPort` to `targetPort`. `blackhole()` makes every
 * connection that is open now silent in both directions without closing
 * it, as a NAT or an ingress that forgot the flow. New connections work.
 * `cut()` also holds every new connection silent until `restore()`, as a
 * site whose link drops every packet: a caller waits for its own timeout.
 */
export function relay(listenPort, targetPort) {
  let generation = 0;
  let cut = false;
  const sockets = new Set();
  const server = net.createServer((client) => {
    if (cut) {
      sockets.add(client);
      client.on("error", () => {});
      client.on("close", () => sockets.delete(client));
      return;
    }
    const born = generation;
    const upstream = net.connect(targetPort, "127.0.0.1");
    for (const socket of [client, upstream]) {
      socket.setNoDelay(true);
      sockets.add(socket);
      socket.on("error", () => {});
    }
    const pipe = (from, to) => {
      from.on("data", (chunk) => {
        if (born === generation && !to.destroyed) to.write(chunk);
      });
      from.on("close", () => {
        sockets.delete(from);
        if (born === generation) to.destroy();
      });
    };
    pipe(client, upstream);
    pipe(upstream, client);
  });
  return new Promise((resolve) => {
    server.listen(listenPort, "127.0.0.1", () =>
      resolve({
        blackhole: () => generation++,
        cut: () => {
          cut = true;
          generation++;
        },
        restore: () => {
          cut = false;
        },
        close: () => {
          server.close();
          for (const socket of sockets) socket.destroy();
        },
      }),
    );
  });
}
