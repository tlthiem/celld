// The Workers Cache API over the node's in-memory cache.
//
// celld has no shared edge cache, and Cloudflare's Cache API is a view of
// exactly that cache. Upstream accepts the surface, validates it with
// Workerd's rules and messages, and misses every match. The fork keeps
// entries in a per-node store (edge_cache.rs) when CELLD_CACHE_MB is set;
// at 0 (the default) every put still stores nothing and every match
// misses, as upstream. Like Cloudflare's cache, which is per data center,
// nothing is shared between nodes, and a put is best effort.
//
// What is kept follows Cloudflare's rules for cache.put: Cache-Control
// no-store, no-cache and private refuse it, `private=Set-Cookie` keeps the
// response without that header, any other Set-Cookie refuses it; the
// lifetime is s-maxage, then max-age, then Expires, then Cloudflare's
// default edge TTL for the status (2 hours for 200, 206 and 301, 20 minutes
// for 302 and 303, 3 minutes for 404 and 410, nothing for others). A match
// honours Vary on the request headers the put saw, answers If-None-Match
// and If-Modified-Since with 304, and adds `cf-cache-status: HIT`. Range
// requests get the whole response.
(function () {
  const kCreate = Symbol("celld.Cache.create");
  const kName = Symbol("celld.Cache.name");
  const DEFAULT_TTL_S = {
    200: 7200, 206: 7200, 301: 7200, 302: 1200, 303: 1200, 404: 180, 410: 180,
  };
  const NULL_BODY = new Set([101, 204, 205, 304]);

  // A key is a Request or URL string, and it must parse as an absolute
  // http(s) URL -- the same rule and message as Workerd's validateUrl.
  const asKey = (request) => {
    const url = request instanceof Request ? request.url : String(request);
    let parsed = null;
    try {
      parsed = new URL(url);
    } catch { /* rejected below */ }
    if (!parsed ||
      (parsed.protocol !== "http:" && parsed.protocol !== "https:")) {
      throw new TypeError(
        "Invalid URL. Cache API keys must be fully-qualified, valid URLs.");
    }
    return request instanceof Request ? request : new Request(url);
  };

  const urlOf = (key) => {
    const url = new URL(key.url);
    url.hash = "";
    return url.href;
  };

  // Cache-Control directives, lower-cased, with unquoted values.
  const directives = (value) => {
    const out = new Map();
    if (!value) return out;
    for (const part of value.match(/(?:[^,"]|"[^"]*")+/g) ?? []) {
      const eq = part.indexOf("=");
      const name = (eq < 0 ? part : part.slice(0, eq)).trim().toLowerCase();
      if (!name) continue;
      let arg = eq < 0 ? null : part.slice(eq + 1).trim();
      if (arg !== null && arg.startsWith('"') && arg.endsWith('"')) {
        arg = arg.slice(1, -1);
      }
      if (!out.has(name)) out.set(name, arg);
    }
    return out;
  };

  const seconds = (value) => {
    if (value === null || !/^\d+$/.test(value)) return null;
    return Number(value);
  };

  // The lifetime in seconds and the headers to keep, or null.
  const storable = (response) => {
    const cc = directives(response.headers.get("cache-control"));
    if (cc.has("no-store") || cc.has("no-cache")) return null;
    const dropped = new Set();
    if (cc.has("private")) {
      const fields = cc.get("private");
      if (!fields) return null;
      for (const field of fields.split(",")) {
        dropped.add(field.trim().toLowerCase());
      }
    }
    if (response.headers.has("set-cookie") && !dropped.has("set-cookie")) {
      return null;
    }
    let ttl = seconds(cc.get("s-maxage") ?? null);
    if (ttl === null) ttl = seconds(cc.get("max-age") ?? null);
    if (ttl === null && response.headers.has("expires")) {
      const at = Date.parse(response.headers.get("expires"));
      ttl = Number.isNaN(at) ? 0 : Math.max(0, Math.floor((at - Date.now()) / 1000));
    }
    if (ttl === null) ttl = DEFAULT_TTL_S[response.status] ?? 0;
    if (ttl <= 0) return null;
    const headers = [];
    for (const [name, value] of response.headers) {
      if (!dropped.has(name)) headers.push([name, value]);
    }
    return { ttl, headers };
  };

  const varyPairs = (response, key) => {
    const vary = response.headers.get("vary");
    if (!vary) return [];
    return vary.split(",").map((name) => name.trim().toLowerCase())
      .filter(Boolean)
      .map((name) => [name, key.headers.get(name) ?? ""]);
  };

  const notModified = (key, headers) => {
    const etag = headers.get("etag");
    const ifNoneMatch = key.headers.get("if-none-match");
    if (ifNoneMatch !== null && etag !== null) {
      const bare = (tag) => tag.trim().replace(/^W\//, "");
      return ifNoneMatch.trim() === "*" ||
        ifNoneMatch.split(",").some((tag) => bare(tag) === bare(etag));
    }
    const since = key.headers.get("if-modified-since");
    const modified = headers.get("last-modified");
    if (since !== null && modified !== null) {
      const a = Date.parse(modified);
      const b = Date.parse(since);
      return !Number.isNaN(a) && !Number.isNaN(b) && a <= b;
    }
    return false;
  };

  class Cache {
    constructor(token = undefined, name = "") {
      if (token !== kCreate) throw new TypeError("Illegal constructor");
      this[kName] = name;
    }

    get [Symbol.toStringTag]() { return "Cache"; }

    async put(request, response) {
      const key = asKey(request);
      if (!(response instanceof Response)) {
        throw new TypeError(
          "Cache.put() requires a Response as its second argument.");
      }
      if (key.method !== "GET") {
        throw new TypeError("Cannot cache response to non-GET request.");
      }
      if (response.status === 206) {
        throw new TypeError(
          "Cannot cache response to a range request (206 Partial Content).");
      }
      const vary = response.headers.get("vary");
      if (vary !== null && vary.includes("*")) {
        throw new TypeError("Cannot cache response with 'Vary: *' header.");
      }
      if (response.bodyUsed) {
        throw new TypeError(
          "Cannot cache a response whose body is already used.");
      }
      // Consume the body whether or not it is stored: put()'s contract is
      // that the response is disturbed when it returns, and a streaming
      // producer must see its stream pulled to completion instead of
      // hanging on a reader that never comes.
      const keep = storable(response);
      const bytes = response.body
        ? new Uint8Array(await response.arrayBuffer())
        : new Uint8Array(0);
      if (keep === null) return;
      const meta = JSON.stringify({
        s: response.status,
        t: response.statusText,
        h: keep.headers,
        v: varyPairs(response, key),
      });
      __cache_put(this[kName], urlOf(key), meta, bytes, keep.ttl * 1000);
    }

    async match(request, options = undefined) {
      const key = asKey(request);
      if (key.method !== "GET" && !options?.ignoreMethod) return undefined;
      const found = __cache_match(this[kName], urlOf(key));
      if (found === undefined) return undefined;
      const [metaJson, bytes] = found;
      const meta = JSON.parse(metaJson);
      for (const [name, value] of meta.v) {
        if ((key.headers.get(name) ?? "") !== value) return undefined;
      }
      const headers = new Headers(meta.h);
      headers.set("cf-cache-status", "HIT");
      if (notModified(key, headers)) {
        return new Response(null, { status: 304, headers });
      }
      return new Response(NULL_BODY.has(meta.s) ? null : bytes, {
        status: meta.s, statusText: meta.t, headers,
      });
    }

    async delete(request, options = undefined) {
      const key = asKey(request);
      if (key.method !== "GET" && !options?.ignoreMethod) return false;
      return __cache_delete(this[kName], urlOf(key));
    }
  }

  class CacheStorage {
    constructor(token = undefined) {
      if (token !== kCreate) throw new TypeError("Illegal constructor");
    }

    get [Symbol.toStringTag]() { return "CacheStorage"; }

    async open(cacheName) {
      if (String(cacheName).length >= 1024) {
        throw new TypeError("Cache name is too long.");
      }
      return new Cache(kCreate, "open:" + String(cacheName));
    }
  }

  const storage = new CacheStorage(kCreate);
  Object.defineProperty(storage, "default", {
    // A name no open() can produce: caches.default is its own cache.
    value: new Cache(kCreate, "default"),
    enumerable: true,
  });

  globalThis.Cache = Cache;
  globalThis.CacheStorage = CacheStorage;
  globalThis.caches = storage;
})();
