// Runtime self-test for scripts/smoke.sh. Each check exercises a native
// dependency of celld through the Workers API and compares against a fixed
// vector where one exists. GET /run returns {"ok":true} or the failures.
import { EmailMessage } from "cloudflare:email";

const enc = new TextEncoder();
const dec = new TextDecoder();
const hex = (buf) =>
  [...new Uint8Array(buf)].map((b) => b.toString(16).padStart(2, "0")).join("");

async function gzipRoundTrip(text) {
  const packed = new Response(
    new Blob([text]).stream().pipeThrough(new CompressionStream("gzip")),
  );
  const unpacked = new Response(
    (await packed.blob()).stream().pipeThrough(new DecompressionStream("gzip")),
  );
  return unpacked.text();
}

async function signVerify(algorithm, generate, usages = ["sign", "verify"]) {
  const pair = await crypto.subtle.generateKey(generate, true, usages);
  const data = enc.encode("celld");
  const signature = await crypto.subtle.sign(algorithm, pair.privateKey, data);
  const good = await crypto.subtle.verify(algorithm, pair.publicKey, signature, data);
  const bad = await crypto.subtle.verify(algorithm, pair.publicKey, signature, enc.encode("other"));
  // A key must survive an export and import round trip.
  const jwk = await crypto.subtle.exportKey("jwk", pair.publicKey);
  const again = await crypto.subtle.importKey("jwk", jwk, generate, true, ["verify"]);
  const reimported = await crypto.subtle.verify(algorithm, again, signature, data);
  return good && !bad && reimported;
}

const checks = {
  async sha256() {
    return hex(await crypto.subtle.digest("SHA-256", enc.encode("abc"))) ===
      "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
  },
  async sha1() {
    return hex(await crypto.subtle.digest("SHA-1", enc.encode("abc"))) ===
      "a9993e364706816aba3e25717850c26c9cd0d89d";
  },
  async md5() {
    return hex(await crypto.subtle.digest("MD5", enc.encode("abc"))) ===
      "900150983cd24fb0d6963f7d28e17f72";
  },
  async hmac() {
    // RFC 4231 test case 2.
    const key = await crypto.subtle.importKey(
      "raw", enc.encode("Jefe"), { name: "HMAC", hash: "SHA-256" }, false, ["sign"]);
    const mac = await crypto.subtle.sign("HMAC", key, enc.encode("what do ya want for nothing?"));
    return hex(mac) === "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843";
  },
  async pbkdf2() {
    const key = await crypto.subtle.importKey("raw", enc.encode("password"), "PBKDF2", false, ["deriveBits"]);
    const bits = await crypto.subtle.deriveBits(
      { name: "PBKDF2", hash: "SHA-256", salt: enc.encode("salt"), iterations: 1 }, key, 256);
    return hex(bits) === "120fb6cffcf8b32c43e7225256c4f837a86548c92ccc35480805987cb70be17b";
  },
  async hkdf() {
    // RFC 5869 test case 1.
    const ikm = new Uint8Array(22).fill(0x0b);
    const salt = Uint8Array.from({ length: 13 }, (_, i) => i);
    const info = Uint8Array.from({ length: 10 }, (_, i) => 0xf0 + i);
    const key = await crypto.subtle.importKey("raw", ikm, "HKDF", false, ["deriveBits"]);
    const bits = await crypto.subtle.deriveBits({ name: "HKDF", hash: "SHA-256", salt, info }, key, 336);
    return hex(bits) ===
      "3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf34007208d5b887185865";
  },
  async aesGcm() {
    // NIST GCM test case 2: zero key, zero IV, one zero block.
    const key = await crypto.subtle.importKey("raw", new Uint8Array(16), "AES-GCM", false, ["encrypt", "decrypt"]);
    const iv = new Uint8Array(12);
    const sealed = await crypto.subtle.encrypt({ name: "AES-GCM", iv }, key, new Uint8Array(16));
    const opened = await crypto.subtle.decrypt({ name: "AES-GCM", iv }, key, sealed);
    return hex(sealed) === "0388dace60b6a392f328c2b971b2fe78ab6e47d42cec13bdf53a67b21257bddf" &&
      hex(opened) === "00".repeat(16);
  },
  async aesCbcCtr() {
    const data = enc.encode("sixteen byte msg and a bit more");
    for (const name of ["AES-CBC", "AES-CTR"]) {
      const key = await crypto.subtle.generateKey({ name, length: 256 }, false, ["encrypt", "decrypt"]);
      const params = name === "AES-CBC"
        ? { name, iv: new Uint8Array(16) }
        : { name, counter: new Uint8Array(16), length: 64 };
      const sealed = await crypto.subtle.encrypt(params, key, data);
      const opened = await crypto.subtle.decrypt(params, key, sealed);
      if (dec.decode(opened) !== dec.decode(data)) return false;
    }
    return true;
  },
  ecdsaP256: () => signVerify({ name: "ECDSA", hash: "SHA-256" }, { name: "ECDSA", namedCurve: "P-256" }),
  ed25519: () => signVerify("Ed25519", "Ed25519"),
  rsa: () =>
    signVerify("RSASSA-PKCS1-v1_5", {
      name: "RSASSA-PKCS1-v1_5",
      modulusLength: 2048,
      publicExponent: new Uint8Array([1, 0, 1]),
      hash: "SHA-256",
    }),
  async ecdh() {
    const a = await crypto.subtle.generateKey({ name: "ECDH", namedCurve: "P-256" }, false, ["deriveBits"]);
    const b = await crypto.subtle.generateKey({ name: "ECDH", namedCurve: "P-256" }, false, ["deriveBits"]);
    const ab = await crypto.subtle.deriveBits({ name: "ECDH", public: b.publicKey }, a.privateKey, 256);
    const ba = await crypto.subtle.deriveBits({ name: "ECDH", public: a.publicKey }, b.privateKey, 256);
    return hex(ab) === hex(ba) && ab.byteLength === 32;
  },
  async random() {
    const a = crypto.getRandomValues(new Uint8Array(32));
    const b = crypto.getRandomValues(new Uint8Array(32));
    return hex(a) !== hex(b) &&
      /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/.test(crypto.randomUUID());
  },
  async gzip() {
    const text = "celld ".repeat(1000);
    return (await gzipRoundTrip(text)) === text;
  },
  async htmlRewriter() {
    const out = await new HTMLRewriter()
      .on("a", { element: (el) => el.setAttribute("href", "/new") })
      .on("p", { text: (t) => { if (t.text) t.replace(t.text.toUpperCase()); } })
      .transform(new Response('<a href="/old">x</a><p>hi</p>'))
      .text();
    return out === '<a href="/new">x</a><p>HI</p>';
  },
  async urlPattern() {
    const match = new URLPattern({ pathname: "/users/:id" }).exec("https://example.com/users/42");
    return match?.pathname.groups.id === "42";
  },
  // `cloudflare:email` exports Cloudflare's EmailMessage: an envelope and
  // the raw message, read-only. celld sends nothing; a binding takes it.
  async emailMessage() {
    const raw = "From: a@example.com\r\nTo: b@example.com\r\nSubject: hi\r\n\r\nbody";
    const message = new EmailMessage("a@example.com", "b@example.com", raw);
    const stream = new Response(raw).body;
    const streamed = new EmailMessage("a@example.com", "b@example.com", stream);
    let readOnly = false;
    try {
      message.from = "changed@example.com";
    } catch (error) {
      readOnly = error instanceof TypeError;
    }
    let refused = false;
    try {
      new EmailMessage("a@example.com", "b@example.com");
    } catch (error) {
      refused = error instanceof TypeError;
    }
    const dynamic = await import("cloudflare:email");
    return message instanceof EmailMessage && message.from === "a@example.com" &&
      message.to === "b@example.com" && message.raw === raw && streamed.raw === stream &&
      (await new Response(streamed.raw).text()) === raw && readOnly && refused &&
      dynamic.EmailMessage === EmailMessage;
  },
  async textDecoder() {
    return new TextDecoder("windows-1252").decode(new Uint8Array([0x80, 0xe9])) === "€é";
  },
  // The outbound HTTP client, against this Worker's own listener.
  async fetchSelf(request) {
    const response = await fetch(new URL("/echo", request.url), { method: "POST", body: "ping" });
    return response.status === 200 && (await response.text()) === "echo:ping";
  },
  // Outbound TLS with the bundled roots. ?tls=0 skips it on a host without
  // network access.
  async fetchTls(request) {
    if (new URL(request.url).searchParams.get("tls") === "0") return true;
    const response = await fetch("https://github.com/robots.txt");
    await response.arrayBuffer();
    return response.status < 500;
  },
};

export default {
  async fetch(request) {
    const url = new URL(request.url);
    if (url.pathname === "/echo") {
      return new Response("echo:" + (await request.text()));
    }
    if (url.pathname !== "/run") return new Response("Use /run.", { status: 404 });
    const failed = {};
    for (const [name, check] of Object.entries(checks)) {
      try {
        if ((await check(request)) !== true) failed[name] = "wrong result";
      } catch (error) {
        failed[name] = String(error?.stack ?? error);
      }
    }
    const ok = Object.keys(failed).length === 0;
    return Response.json(ok ? { ok } : { ok, failed }, { status: ok ? 200 : 500 });
  },
};
