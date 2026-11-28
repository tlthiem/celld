// The Worker of the smoke test's `shared` check: a promise that one request
// creates and other requests of the same isolate await, as a lazy
// initialization in a module variable does.
//
//   /reset                 forget the shared promise
//   /creator?hold=MS       create the shared promise (a Durable Object call
//                          that takes MS), await it, answer
//   /waiter?kind=K&ms=MS   await the shared promise, then start one more
//                          operation of kind K (rpc, fetch, timer, none)
//                          that takes MS, and answer when it ends
import { DurableObject } from "cloudflare:workers";

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

export class Slow extends DurableObject {
  async wait(ms) {
    await sleep(ms);
    return ms;
  }
  async fetch(request) {
    const ms = Number(new URL(request.url).searchParams.get("ms") ?? 0);
    await sleep(ms);
    return new Response(String(ms));
  }
}

let shared = null;
const slow = (env, name) => env.SLOW.get(env.SLOW.idFromName(name));

export default {
  async fetch(request, env) {
    const url = new URL(request.url);
    const ms = Number(url.searchParams.get("ms") ?? 100);
    if (url.pathname === "/reset") {
      shared = null;
      return new Response("reset");
    }
    if (url.pathname === "/creator") {
      shared ??= slow(env, "gate").wait(Number(url.searchParams.get("hold") ?? 200));
      await shared;
      return new Response("creator done");
    }
    if (url.pathname === "/waiter") {
      if (!shared) return new Response("no shared promise", { status: 409 });
      await shared;
      const kind = url.searchParams.get("kind") ?? "rpc";
      if (kind === "rpc") await slow(env, "after").wait(ms);
      else if (kind === "fetch") await (await slow(env, "after").fetch(`http://do/?ms=${ms}`)).text();
      else if (kind === "timer") await sleep(ms);
      return new Response(`waiter done ${kind}`);
    }
    return new Response("ready");
  },
};
