import { SELF } from "cloudflare:test";
import { afterEach, describe, expect, it, vi } from "vitest";

const SCRIPTS = {
  "/install": ["install.sh", "#!/", "text/x-shellscript; charset=utf-8"],
  "/install/win": ["install.ps1", "$ErrorActionPreference", "text/plain; charset=utf-8"],
  "/install.ps1": ["install.ps1", "$ErrorActionPreference", "text/plain; charset=utf-8"],
} as const;

describe("the install line", () => {
  afterEach(() => vi.restoreAllMocks());

  it("gives out the script that is on master now", async () => {
    const asked = vi
      .spyOn(globalThis, "fetch")
      .mockImplementation(async (url) => new Response(`script of ${String(url)}\n`));
    for (const [path, [file, , type]] of Object.entries(SCRIPTS)) {
      const response = await SELF.fetch(`https://cortexkit.io${path}`);
      expect(response.status).toBe(200);
      expect(response.headers.get("content-type")).toBe(type);
      expect(response.headers.get("cache-control")).toBe("public, max-age=300");
      expect(await response.text()).toMatch(new RegExp(`^script of https://raw\\.githubusercontent\\.com/.*/${file}\n$`));
    }
    expect(asked).toHaveBeenCalledTimes(3);
  });

  const failures: Record<string, () => Promise<Response>> = {
    "answers 503": async () => new Response("down\n", { status: 503 }),
    "answers nothing": async () => new Response(""),
    "can't be reached": async () => {
      throw new TypeError("network");
    },
  };
  for (const [failure, answer] of Object.entries(failures)) {
    it(`gives out its own copy while GitHub ${failure}`, async () => {
      vi.spyOn(globalThis, "fetch").mockImplementation(answer);
      for (const [path, [, begins, type]] of Object.entries(SCRIPTS)) {
        const response = await SELF.fetch(`https://cortexkit.io${path}`);
        expect(response.status).toBe(200);
        expect(response.headers.get("content-type")).toBe(type);
        expect(response.headers.get("cache-control")).toBe("no-store");
        const script = await response.text();
        expect(script).toContain(begins);
        expect(script).toContain("cortexkit.io/releases/v1/index.json");
      }
    });
  }
});
