// Smoke Worker for the Cache API and request.cf (fork). GET /put?ttl=N
// stores a response under /item for N seconds, /get answers it from the
// cache or with "miss", /del deletes it, /nostore puts a Cache-Control:
// no-store response, /open puts through caches.open("x") and reads both,
// /cf returns request.cf as JSON.
export default {
  async fetch(request) {
    const url = new URL(request.url);
    const item = new URL("/item", url).href;
    const cache = caches.default;
    switch (url.pathname) {
      case "/put": {
        const ttl = url.searchParams.get("ttl") ?? "60";
        await cache.put(item, new Response(`body at ${Date.now()}`, {
          headers: { "cache-control": `max-age=${ttl}`, etag: '"v1"' },
        }));
        return new Response("put");
      }
      case "/get": {
        const hit = await cache.match(new Request(item, { headers: request.headers }));
        if (!hit) return new Response("miss");
        return new Response(`${hit.status} ${hit.headers.get("cf-cache-status")} ${await hit.text()}`);
      }
      case "/del":
        return new Response(String(await cache.delete(item)));
      case "/nostore": {
        const key = new URL("/nostore-item", url).href;
        await cache.put(key, new Response("x", { headers: { "cache-control": "no-store" } }));
        return new Response((await cache.match(key)) ? "stored" : "not stored");
      }
      case "/open": {
        const key = new URL("/open-item", url).href;
        const named = await caches.open("x");
        await named.put(key, new Response("named", { headers: { "cache-control": "max-age=60" } }));
        const fromNamed = await named.match(key);
        const fromDefault = await cache.match(key);
        return new Response(`${fromNamed ? await fromNamed.text() : "miss"} ${fromDefault ? "leak" : "separate"}`);
      }
      case "/cf":
        return Response.json(request.cf ?? null);
      default:
        return new Response("not found", { status: 404 });
    }
  },
};
