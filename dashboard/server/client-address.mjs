// Which address a request comes from, given its socket and x-forwarded-for: the peer itself, unless
// the peer is a trusted proxy, in which case the header is read from the right past every trusted
// hop (as the gateway does with server.trusted_proxies). Used by entry.mjs; tested in
// src/lib/client-address.test.ts.
import net from "node:net";

/** A list of addresses and CIDR ranges, comma-separated, such as "10.0.0.0/8, ::1". */
export function trustList(text) {
  const list = new net.BlockList();
  for (const entry of (text ?? "").split(",").map((s) => s.trim()).filter(Boolean)) {
    const [address, bits, extra] = entry.split("/");
    const family = net.isIPv6(address) ? "ipv6" : net.isIPv4(address) ? "ipv4" : null;
    const prefix = bits === undefined ? null : Number(bits);
    const max = family === "ipv6" ? 128 : 32;
    if (!family || extra !== undefined || (prefix !== null && !(Number.isInteger(prefix) && prefix >= 0 && prefix <= max))) {
      throw new Error(`LLMVEGA_TRUSTED_PROXIES: \`${entry}\` is not an address or a range`);
    }
    if (prefix === null) list.addAddress(address, family);
    else list.addSubnet(address, prefix, family);
  }
  return list;
}

function plain(address) {
  // IPv4 peers on a dual-stack socket arrive as ::ffff:a.b.c.d.
  return address?.startsWith("::ffff:") && net.isIPv4(address.slice(7)) ? address.slice(7) : address;
}

function isTrusted(list, address) {
  const family = net.isIPv6(address) ? "ipv6" : net.isIPv4(address) ? "ipv4" : null;
  return family !== null && list.check(address, family);
}

export function clientAddress(list, peer, forwardedFor) {
  let client = plain(peer);
  if (!client || !isTrusted(list, client)) return client;
  const hops = (Array.isArray(forwardedFor) ? forwardedFor.join(",") : (forwardedFor ?? ""))
    .split(",")
    .map((s) => plain(s.trim()))
    .filter(Boolean);
  for (let i = hops.length - 1; i >= 0; i--) {
    const hop = hops[i];
    if (net.isIP(hop) === 0) return client; // Not an address: stop at the last one that was.
    client = hop;
    if (!isTrusted(list, hop)) return hop;
  }
  return client;
}
