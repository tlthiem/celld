// The egress guard (fork): a Worker that fetches or connects to a URL its
// client chose must not reach the node's internal listener.
// GET /?target=<url>[&mode=fetch|socket|redirect]
import { connect } from "cloudflare:sockets";

export default {
  async fetch(request) {
    const url = new URL(request.url);
    const target = url.searchParams.get("target");
    const mode = url.searchParams.get("mode") ?? "fetch";
    if (mode === "hello") return new Response("hello");
    if (mode === "bounce") {
      // A redirect to the target, for the redirect check.
      return Response.redirect(target, 302);
    }
    try {
      if (mode === "socket") {
        const { hostname, port } = new URL(target);
        const socket = connect({ hostname, port: Number(port) });
        await socket.opened;
        await socket.close();
        return new Response("connected");
      }
      const response = await fetch(target, { method: url.searchParams.get("method") ?? "GET" });
      await response.arrayBuffer();
      return new Response(`status ${response.status}`);
    } catch (error) {
      return new Response(`refused ${error.message}`, { status: 502 });
    }
  },
};
