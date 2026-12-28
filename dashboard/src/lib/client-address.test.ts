// @ts-expect-error: a plain ES module beside the production entry point, without types.
import { clientAddress, trustList } from "../../server/client-address.mjs";

describe("the address a request comes from", () => {
  const none = trustList("");
  const lb = trustList("10.0.0.0/8, 2001:db8::/32, 192.168.1.5");

  it("is the peer when the peer is not a trusted proxy, whatever the header says", () => {
    expect(clientAddress(none, "203.0.113.9", "6.6.6.6")).toBe("203.0.113.9");
    expect(clientAddress(lb, "203.0.113.9", "6.6.6.6")).toBe("203.0.113.9");
  });

  it("is read from the right past trusted hops when the peer is trusted", () => {
    expect(clientAddress(lb, "10.1.2.3", "6.6.6.6, 198.51.100.7")).toBe("198.51.100.7");
    expect(clientAddress(lb, "10.1.2.3", "6.6.6.6, 198.51.100.7, 10.9.9.9")).toBe("198.51.100.7");
    expect(clientAddress(lb, "192.168.1.5", ["198.51.100.7", "10.0.0.1"])).toBe("198.51.100.7");
    expect(clientAddress(lb, "2001:db8::1", "2001:db8::2, 2001:4860::8888")).toBe("2001:4860::8888");
  });

  it("stops at what is not an address, and falls back to the last trusted hop", () => {
    expect(clientAddress(lb, "10.1.2.3", "nonsense")).toBe("10.1.2.3");
    expect(clientAddress(lb, "10.1.2.3", "198.51.100.7, garbage, 10.0.0.2")).toBe("10.0.0.2");
    expect(clientAddress(lb, "10.1.2.3", "10.0.0.2, 10.0.0.3")).toBe("10.0.0.2");
    expect(clientAddress(lb, "10.1.2.3", undefined)).toBe("10.1.2.3");
  });

  it("treats IPv4-mapped IPv6 peers as IPv4", () => {
    expect(clientAddress(lb, "::ffff:10.1.2.3", "198.51.100.7")).toBe("198.51.100.7");
    expect(clientAddress(none, "::ffff:203.0.113.9", "")).toBe("203.0.113.9");
  });

  it("refuses a trust list it cannot read", () => {
    expect(() => trustList("10.0.0.0/33")).toThrow(/not an address or a range/);
    expect(() => trustList("example.com")).toThrow(/not an address or a range/);
    expect(() => trustList("10.0.0.0/8/1")).toThrow(/not an address or a range/);
  });
});
