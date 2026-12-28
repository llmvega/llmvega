// The production entry point: `node entry.mjs` beside the standalone build's server.js.
//
// Next.js fills in `x-forwarded-for` from the socket only when a request arrives without one, so
// by the time a route handler runs, an address a browser made up looks the same as a real one.
// This runs first, where the socket is still known, and replaces the header with the one address
// the dashboard believes: the peer itself, unless the peer is one of LLMVEGA_TRUSTED_PROXIES
// (comma-separated addresses or CIDR ranges, such as a load balancer's), in which case the header
// is read from the right, past every trusted hop, as the gateway does with server.trusted_proxies.
import http from "node:http";
import { clientAddress, trustList } from "./client-address.mjs";

const trusted = trustList(process.env.LLMVEGA_TRUSTED_PROXIES);

const createServer = http.createServer;
http.createServer = function (...args) {
  const at = args.findIndex((a) => typeof a === "function");
  if (at >= 0) {
    const listener = args[at];
    args[at] = function (req, res) {
      const client = clientAddress(trusted, req.socket.remoteAddress, req.headers["x-forwarded-for"]);
      if (client) req.headers["x-forwarded-for"] = client;
      else delete req.headers["x-forwarded-for"];
      return listener.call(this, req, res);
    };
  }
  return createServer.apply(this, args);
};

// Tells the gateway pass-through (src/lib/proxy.ts) that x-forwarded-for can be believed.
process.env.LLMVEGA_CLIENT_ADDRESS_CHECKED = "1";

await import("./server.js");
