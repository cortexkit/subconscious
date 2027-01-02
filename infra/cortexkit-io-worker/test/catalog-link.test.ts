import { env } from "cloudflare:workers";
import { describe, expect, it } from "vitest";
import type { Env } from "../src/env";
import worker from "../src/worker";

const get = (path: string, method = "GET") =>
  worker.fetch(new Request(`https://cortexkit.io${path}`, { method, redirect: "manual" }), env as unknown as Env);

describe("GET /catalog/@scope/name", () => {
  it.each(["/catalog/@cortexkit/plugin-notion", "/catalog/@cortexkit/plugin-notion/"])(
    "sends a browser without the app to the package's page: %s",
    async (path) => {
      for (const method of ["GET", "HEAD"]) {
        const response = await get(path, method);
        expect(response.status).toBe(302);
        expect(response.headers.get("location")).toBe("https://catalog.cortexkit.io/@cortexkit/plugin-notion");
      }
    },
  );

  it.each([
    "/catalog",
    "/catalog/@cortexkit",
    "/catalog/cortexkit/plugin-notion",
    "/catalog/@cortexkit/Plugin-Notion",
    "/catalog/@cortexkit/plugin_notion",
    "/catalog/@cortexkit/plugin-notion/versions",
    "/catalog/@cortexkit/%2F%2Fevil.example",
    "/catalog/@cortexkit/..%2F..",
    "/catalog//evil.example/@a/b",
  ])("doesn't lead anywhere for %s", async (path) => {
    const response = await get(path);
    expect(response.status).toBe(404);
    expect(response.headers.get("location")).toBeNull();
  });

  it("answers only reads", async () => {
    expect((await get("/catalog/@cortexkit/plugin-notion", "POST")).status).toBe(404);
  });
});
