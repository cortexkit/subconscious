import { SELF } from "cloudflare:test";
import { describe, expect, it } from "vitest";
import { bytesToHex } from "../src/hex";

const ADDRESS = "https://cortexkit.io/.well-known/cortexkit-keys.json";

describe("the signed list of signing keys", () => {
  it("has the bytes that its ETag names", async () => {
    const response = await SELF.fetch(ADDRESS);
    expect(response.status).toBe(200);
    expect(response.headers.get("content-type")).toBe("application/json");
    expect(response.headers.get("cache-control")).toBe("public, max-age=60, must-revalidate");
    const digest = bytesToHex(new Uint8Array(await crypto.subtle.digest("SHA-256", await response.arrayBuffer())));
    expect(response.headers.get("etag")).toBe(`"${digest}"`);
  });

  it("isn't sent again to a reader that has it", async () => {
    const etag = (await SELF.fetch(ADDRESS)).headers.get("etag") ?? "";
    const known = await SELF.fetch(ADDRESS, { headers: { "if-none-match": etag } });
    expect(known.status).toBe(304);
    expect(known.headers.get("etag")).toBe(etag);
    expect(await known.text()).toBe("");
    const other = await SELF.fetch(ADDRESS, { headers: { "if-none-match": `"${"0".repeat(64)}"` } });
    expect(other.status).toBe(200);
  });
});
