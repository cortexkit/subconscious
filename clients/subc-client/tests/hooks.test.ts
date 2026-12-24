import { describe, expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
  managementSurfaceManifest, readCatalogHooks, SubcProvider, SubcProviderError,
  type CatalogEntry, type ManifestInput, type ModuleHookInput,
} from "../src/index.js";
import { normalizeManifest } from "../src/provider.js";

function golden<T>(crate: "subc-protocol" | "subc-control", name: string): T {
  return JSON.parse(readFileSync(new URL(`../../../crates/${crate}/tests/golden/${name}.json`, import.meta.url), "utf8")) as T;
}

const samples = golden<{ readable: unknown[]; malformed: { hooks: unknown; reason: string }[] }>("subc-protocol", "module_hooks_shapes");
const manifest = managementSurfaceManifest({ moduleId: "chat-notes", operations: ["echo"] });

describe("hooks in the manifest", () => {
  const declared: ModuleHookInput[] = [
    { hook: "pre_user", ops: ["replace"], on_unavailable: "pass" },
    { hook: "post_tool", ops: ["replace", "replace_structured"], tools: ["bash"], reads_structured: true },
    { hook: "pre_tool", phase: "validate", tools: ["bash", "write"] },
  ];

  test("a declared list has the shape of the Rust manifest and stays out when absent", () => {
    const rust = golden<{ hooks: unknown }>("subc-protocol", "module_manifest_with_hooks");
    expect(normalizeManifest({ ...manifest, hooks: declared }, undefined).hooks as unknown).toEqual(rust.hooks);
    expect(normalizeManifest({ ...manifest, hooks: [] }, undefined).hooks).toEqual([]);
    expect(normalizeManifest(manifest, undefined)).not.toHaveProperty("hooks");
  });

  test("a wrong shape is refused with its reason before connecting", async () => {
    expect(samples.malformed.length).toBeGreaterThan(20);
    for (const { hooks, reason } of samples.malformed) {
      let error: unknown;
      try {
        await SubcProvider.connect({
          // The file doesn't exist, so an error about the manifest shows that
          // the list was checked before anything was opened.
          connectionFile: join(tmpdir(), "subc-hooks-no-such-connection-file"),
          manifest: { ...manifest, hooks } as ManifestInput,
          handler: (_route, body) => body,
          launchNonce: "",
        });
      } catch (caught) {
        error = caught;
      }
      expect(error).toBeInstanceOf(SubcProviderError);
      expect(error).toMatchObject({ code: "invalid_manifest", message: `invalid manifest: ${reason}` });
    }
  });
});

describe("hooks in the catalog", () => {
  test("the Rust catalog entries read as declared, malformed and undeclared", () => {
    const entry = golden<CatalogEntry>("subc-control", "catalog_entry_with_hooks");
    expect(readCatalogHooks(entry)).toEqual({ status: "declared", hooks: entry.hooks as never });
    expect((entry.hooks as unknown[]).length).toBeGreaterThan(0);
    expect(readCatalogHooks(golden<CatalogEntry>("subc-control", "catalog_entry_with_malformed_hooks")))
      .toEqual({ status: "malformed", reason: "hooks[1].tools must not be empty; leave it out for every tool" });
    expect(readCatalogHooks(golden<CatalogEntry>("subc-control", "catalog_entry"))).toEqual({ status: "undeclared" });
    expect(readCatalogHooks({ hooks: [] })).toEqual({ status: "declared", hooks: [] });
  });

  test("the shared samples give the same verdicts and reasons as in Rust", () => {
    expect(samples.readable.length).toBeGreaterThan(3);
    for (const hooks of samples.readable) {
      expect(readCatalogHooks({ hooks })).toEqual({ status: "declared", hooks: hooks as never });
    }
    for (const { hooks, reason } of samples.malformed) {
      expect(readCatalogHooks({ hooks })).toEqual({ status: "malformed", reason });
    }
  });

  test("the bounds hold exactly", () => {
    const entry = (tools: string[]) => ({ hook: "pre_tool", phase: "validate", tools });
    const list = (count: number) => Array.from({ length: count }, (_, index) => entry([`t${index}`]));
    const names = (count: number) => Array.from({ length: count }, (_, index) => `t${index}`);
    const status = (hooks: unknown) => readCatalogHooks({ hooks }).status;
    expect(status(list(32))).toBe("declared");
    expect(readCatalogHooks({ hooks: list(33) })).toEqual({ status: "malformed", reason: "hooks has 33 entries, more than 32" });
    expect(status([entry(names(256))])).toBe("declared");
    expect(readCatalogHooks({ hooks: [entry(names(257))] })).toEqual({ status: "malformed", reason: "hooks[0].tools has 257 names, more than 256" });
    expect(status([entry(["ü".repeat(64)])])).toBe("declared");
    expect(readCatalogHooks({ hooks: [entry(["ü".repeat(64) + "x"])] })).toEqual({ status: "malformed", reason: "hooks[0].tools has a name of 129 bytes, more than 128" });
  });
});
