import { env } from "cloudflare:workers";
import { describe, expect, it } from "vitest";
import type { Env } from "../src/env";
import worker from "../src/worker";

const PATH = "https://cortexkit.io/.well-known/apple-app-site-association";

describe("GET /.well-known/apple-app-site-association", () => {
  it("serves the pinned bytes as JSON with no redirect and no trailing newline", async () => {
    const response = await worker.fetch(new Request(PATH), env as unknown as Env);
    expect(response.status).toBe(200);
    expect(response.headers.get("content-type")).toBe("application/json");
    const body = await response.text();
    expect(body).toBe('{"applinks":{"details":[{"appIDs":["5R5846NBPW.io.cortexkit.alfonso"],"components":[{"/":"/add"},{"/":"/catalog/@*/*/*","exclude":true},{"/":"/catalog/@*/*"}]}]},"webcredentials":{"apps":["5R5846NBPW.io.cortexkit.alfonso"]}}');
    expect(JSON.parse(body)).toEqual({
      applinks: { details: [{ appIDs: ["5R5846NBPW.io.cortexkit.alfonso"], components: [{ "/": "/add" }, { "/": "/catalog/@*/*/*", exclude: true }, { "/": "/catalog/@*/*" }] }] },
      webcredentials: { apps: ["5R5846NBPW.io.cortexkit.alfonso"] },
    });
  });

  it("does not serve the file for other methods", async () => {
    const response = await worker.fetch(new Request(PATH, { method: "POST" }), env as unknown as Env);
    expect(response.status).toBe(404);
  });
});
