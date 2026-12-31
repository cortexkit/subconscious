import { SELF } from "cloudflare:test";
import { describe, expect, it } from "vitest";

const PAGES = { "/privacy": "Privacy policy", "/terms": "Terms of service", "/support": "Support" };

describe("the legal pages and the support page", () => {
  for (const [path, title] of Object.entries(PAGES)) {
    it(`serves ${path}`, async () => {
      for (const address of [path, `${path}/`]) {
        const response = await SELF.fetch(`https://cortexkit.io${address}`);
        expect(response.status).toBe(200);
        expect(response.headers.get("content-type")).toBe("text/html; charset=utf-8");
        const text = await response.text();
        expect(text).toContain(`<h1>${title}</h1>`);
        expect(text).toContain("privacy@cortexkit.io");
        // A value that nobody filled in would stand in brackets.
        expect(text).not.toMatch(/\[[^\]]*\]/);
      }
    });
  }

  it("links every page from every page", async () => {
    for (const path of Object.keys(PAGES)) {
      const text = await (await SELF.fetch(`https://cortexkit.io${path}`)).text();
      for (const other of Object.keys(PAGES)) expect(text).toContain(`href="${other}"`);
    }
  });

  it("answers HEAD without a body and refuses other methods", async () => {
    const head = await SELF.fetch("https://cortexkit.io/privacy", { method: "HEAD" });
    expect(head.status).toBe(200);
    expect(await head.text()).toBe("");
    expect((await SELF.fetch("https://cortexkit.io/privacy", { method: "POST" })).status).toBe(405);
  });
});

it("leads from www to the same address without it", async () => {
  for (const address of ["/", "/privacy", "/install/win", "/support?from=mail"]) {
    const response = await SELF.fetch(`https://www.cortexkit.io${address}`, { redirect: "manual" });
    expect(response.status).toBe(301);
    expect(response.headers.get("location")).toBe(`https://cortexkit.io${address}`);
  }
});

it("serves the page behind a new computer's code without anything that could read the code", async () => {
  const response = await SELF.fetch("https://cortexkit.io/add");
  expect(response.status).toBe(200);
  expect(response.headers.get("content-security-policy")).toMatch(/^default-src 'none';/);
  expect(response.headers.get("content-security-policy")).not.toContain("script");
  const text = await response.text();
  expect(text).toContain("<h1>Add a computer</h1>");
  expect(text).not.toMatch(/<script|<img|<link|\son[a-z]+=/i);
});
