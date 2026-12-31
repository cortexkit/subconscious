import { env } from "cloudflare:workers";
import { describe, expect, it } from "vitest";
import type { Env } from "../src/env";
import worker from "../src/worker";

const PATH = "https://cortexkit.io/.well-known/assetlinks.json";

describe("GET /.well-known/assetlinks.json", () => {
  it("names the released Android app and its certificate, and nothing else", async () => {
    const response = await worker.fetch(new Request(PATH), env as unknown as Env);
    expect(response.status).toBe(200);
    expect(response.headers.get("content-type")).toBe("application/json");
    expect(await response.json()).toEqual([
      {
        relation: ["delegate_permission/common.get_login_creds", "delegate_permission/common.handle_all_urls"],
        target: {
          namespace: "android_app",
          package_name: "io.cortexkit.alfonso",
          sha256_cert_fingerprints: [
            "34:2C:61:27:5F:6B:FA:E5:3C:85:72:01:4B:22:59:BE:EB:FF:B1:35:00:3C:EC:E9:F2:74:AC:6A:1C:67:3C:0D",
          ],
        },
      },
    ]);
  });

  it("does not serve the file for other methods", async () => {
    const response = await worker.fetch(new Request(PATH, { method: "POST" }), env as unknown as Env);
    expect(response.status).toBe(404);
  });
});
