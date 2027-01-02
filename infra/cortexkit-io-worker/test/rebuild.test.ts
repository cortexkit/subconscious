import { env } from "cloudflare:workers";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { Env, FetchFn } from "../src/env";
import { canonicalize } from "../src/canonicalize";
import { sha256Hex } from "../src/assets";
import { ALFONSO_DESKTOP_RELEASE, COMPONENTS, type ComponentEntry, type ComponentId, type ComponentSpec } from "../src/components";
import programs from "../src/programs.json";
import { resetInstallationTokenCache, type GitHubRelease } from "../src/github";
import { KV_BUNDLE, KV_NEXT_BUNDLE, KV_REFUSALS, parseIndexBundle, rebuild, type Refusal, type RebuildOptions, type RebuildResult, type RebuildStorage } from "../src/rebuild";
import { verifyIndex } from "../src/sign";
import worker from "../src/worker";
import { downloadUrl, fakeGitHub, zipAsset, type FakeGitHubCapture } from "./fake-github";
import { TEST_ED25519_PKCS8_PEM, TEST_INSTALLATION_TOKEN } from "./keys";
import { zipFixture } from "./zip-fixture";

const ABC = "abc";
const ABC_SHA256 = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
const EMPTY_SHA256 = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

const PREVIOUS_AFT: ComponentEntry = {
  repository: "cortexkit/aft",
  release: "v0.9.0",
  published_at_ms: 1_111,
  version: "0.9.0",
  train: null,
  requires_core: null,
  assets: {
    "linux-x64": {
      "ck-aft": {
        url: "https://example.invalid/previous-ck-aft-linux-x64.zip",
        sha256: "ab".repeat(32),
        bytes: 9,
        reports: "0.9.0",
      },
    },
  },
};

const PREVIOUS_MC: ComponentEntry = {
  repository: "cortexkit/magic-context",
  release: "ck-mc-alpha.22464bf2",
  published_at_ms: 1,
  version: null,
  train: "22464bf2",
  requires_core: null,
  assets: {},
};

function testEnv(): Env {
  // `files.test.ts` covers the copies; here they would only add downloads.
  return { ...(env as unknown as Env), RELEASE_FILES: undefined };
}

interface ReleaseFixture {
  repository: string;
  tag: string;
  zips: string[];
  zipBodies?: Record<string, Uint8Array<ArrayBuffer>>;
  sidecarHash?: string;
  sidecarText?: string;
  draft?: boolean;
  manifest?: unknown;
  manifestJson?: string;
  createdAt?: string;
  assetIds?: Record<string, number>;
  assetSizes?: Record<string, number>;
  body?: string;
}

async function rebuildFixtures(
  fixtures: ReleaseFixture[],
  options: RebuildOptions & {
    capture?: FakeGitHubCapture;
    wrapFetch?: (fetchFn: FetchFn) => FetchFn;
    expectResult?: RebuildResult;
    held?: boolean;
    nextOnly?: string;
    onPublished?: (generatedAtMs: number) => void;
  } = {},
) {
  const { capture = { apiAuth: [] }, wrapFetch, expectResult = { ok: true }, held = false, nextOnly, onPublished, ...rebuildOptions } = options;
  const e: Env = {
    ...testEnv(), ...(held ? { HOLD_LIST: "1" } : {}), ...(nextOnly === undefined ? {} : { NEXT_ONLY: nextOnly }),
  };
  const blobs: Record<string, string | Uint8Array<ArrayBuffer>> = {};
  const repos: Record<string, GitHubRelease[]> = {};
  for (const fixture of fixtures) {
    const assets = [];
    for (const zipName of fixture.zips) {
      const sidecarName = `${zipName}.sha256`;
      const body = fixture.zipBodies?.[zipName];
      const hash = body ? await sha256Hex(body) : EMPTY_SHA256;
      blobs[downloadUrl(fixture.repository, fixture.tag, zipName)] = body ?? "";
      blobs[downloadUrl(fixture.repository, fixture.tag, sidecarName)] = fixture.sidecarText ??
        `${fixture.sidecarHash ?? hash}  ${zipName}\n`;
      const zip = zipAsset(fixture.repository, fixture.tag, zipName, fixture.assetSizes?.[zipName] ?? body?.byteLength ?? 0);
      assets.push(
        { ...zip, id: fixture.assetIds?.[zipName] ?? zip.id },
        zipAsset(fixture.repository, fixture.tag, sidecarName, 80),
      );
    }
    if (fixture.manifestJson !== undefined || fixture.manifest !== undefined) {
      assets.push(zipAsset(fixture.repository, fixture.tag, "release-manifest.json", 80));
      blobs[downloadUrl(fixture.repository, fixture.tag, "release-manifest.json")] =
        fixture.manifestJson ?? JSON.stringify(fixture.manifest);
    }
    (repos[fixture.repository] ??= []).push(
      {
        tag_name: fixture.tag,
        draft: fixture.draft ?? false,
        prerelease: false,
        created_at: fixture.createdAt ?? "2026-04-01T00:00:00Z",
        published_at: "2026-04-02T00:00:00Z",
        body: fixture.body,
        assets,
      },
    );
  }
  const github = fakeGitHub({ capture, blobs, repos });
  const result = await rebuild(
    e,
    wrapFetch ? wrapFetch(github) : github,
    onPublished,
    rebuildOptions,
  );
  expect(result).toMatchObject(expectResult);
  const bundle = parseIndexBundle((await e.RELEASE_INDEX.get(KV_BUNDLE))!);
  const doc = JSON.parse(bundle!.body) as { components: Record<string, ComponentEntry> };
  const refusals = JSON.parse((await e.RELEASE_INDEX.get(KV_REFUSALS)) ?? "[]") as Refusal[];
  return { doc, refusals, body: bundle!.body, sig: bundle!.sig, capture, result };
}

function partRelease(id: ComponentId, tag: string, requires_parts?: unknown): ReleaseFixture {
  return { repository: `cortexkit/${id}`, tag, zips: [], manifest: { requires_parts } };
}

class MemoryStorage implements RebuildStorage {
  private readonly values = new Map<string, unknown>();

  async get(key: string): Promise<unknown> {
    return this.values.get(key);
  }

  async put(key: string, value: unknown): Promise<void> {
    this.values.set(key, value);
  }

  keys(): string[] {
    return [...this.values.keys()];
  }
}

describe("rebuild", () => {
  afterEach(() => vi.restoreAllMocks());

  beforeEach(async () => {
    resetInstallationTokenCache();
    const kv = testEnv().RELEASE_INDEX;
    await kv.delete(KV_BUNDLE);
    await kv.delete(KV_NEXT_BUNDLE);
    await kv.delete(KV_REFUSALS);
    await kv.delete("index.json");
    await kv.delete("index.json.sig");
  });

  it("lists a release but not its notes without own storage", async () => {
    const repository = "cortexkit/aft";
    const tag = "v1.0.0";
    const component = { id: "aft", repository, resolve: "latest-non-draft" } as const;
    const { doc, refusals } = await rebuildFixtures([{ repository, tag, zips: [], body: "## What's new\n- A fix." }], {
      components: [component], storage: new MemoryStorage(),
    });
    expect(doc.components.aft.release).toBe(tag);
    expect(doc.components.aft.changelog).toBeUndefined();
    expect(refusals).toEqual([]);
  });

  it.each(["absent", "draft", "published"] as const)("lists Chat Bots only with a published release: %s", async (state) => {
    const repository = "cortexkit/wernicke";
    const targets = ["darwin-arm64", "darwin-x64", "linux-arm64", "linux-x64", "windows-arm64", "windows-x64"];
    const zips = targets.map((target) => `ck-wernicke-${target}.zip`);
    const zipBodies = Object.fromEntries(zips.map((zip) => [zip, zipFixture([
      { name: zip.includes("-windows-") ? "ck-wernicke.exe" : "ck-wernicke" },
    ])]));
    const { doc, refusals } = await rebuildFixtures(state === "absent" ? [] : [
      { repository, tag: "v1.2.3", draft: state === "draft", zips, zipBodies },
    ], { components: COMPONENTS.filter((component) => component.id === "wernicke") });
    if (state === "published") {
      const entry = doc.components.wernicke;
      expect(entry).toMatchObject({ repository, release: "v1.2.3", version: "1.2.3" });
      expect(Object.keys(entry.assets).sort()).toEqual(targets);
      for (const target of targets) {
        expect(entry.assets[target]["ck-wernicke"].reports).toBe("1.2.3");
      }
    } else {
      expect(doc.components).not.toHaveProperty("wernicke");
    }
    expect(refusals).toEqual([]);
  });

  describe("requires_parts", () => {
    const parts: ComponentSpec[] = (["cerebellum", "entorhinal", "broca"] as const).map((id) => ({
      id, repository: `cortexkit/${id}`, resolve: "latest-non-draft",
    }));

    it("accepts a higher prerelease and keeps the floor out of the signed body", async () => {
      const { doc, body, sig, refusals } = await rebuildFixtures([
        partRelease("entorhinal", "v0.1.189-alpha.10", {}),
        partRelease("entorhinal", "v0.1.189-alpha.9"),
        partRelease("cerebellum", "v0.5.0", { entorhinal: "0.1.189-alpha.9" }),
      ], { components: parts });
      expect(doc.components.entorhinal.version).toBe("0.1.189-alpha.10");
      expect(doc.components.cerebellum.version).toBe("0.5.0");
      expect(body).not.toContain("requires_parts");
      expect(await verifyIndex(TEST_ED25519_PKCS8_PEM, new TextEncoder().encode(body), sig)).toBe(true);
      expect(refusals).toEqual([]);
    });

    it("tries the newest earlier release that fits and names both versions", async () => {
      const { doc, refusals } = await rebuildFixtures([
        partRelease("cerebellum", "v0.3.0"),
        partRelease("cerebellum", "v0.5.0", { broca: "0.1.0", entorhinal: "0.1.189" }),
        partRelease("cerebellum", "v0.4.0", { entorhinal: "0.1.188" }),
        partRelease("entorhinal", "v0.1.188"),
        partRelease("broca", "v0.1.0"),
      ], { components: parts });
      expect(doc.components.cerebellum.version).toBe("0.4.0");
      expect(refusals).toMatchObject([{
        component: "cerebellum", tag: "v0.5.0", asset: "release-manifest.json",
        reason: "requires_parts_above_index: needs entorhinal 0.1.189, index has 0.1.188",
      }]);
    });

    it("refuses a missing but known part and does not invent an entry", async () => {
      const { doc, refusals } = await rebuildFixtures([
        partRelease("cerebellum", "v0.5.0", { entorhinal: "0.1.189" }),
      ], { components: [parts[0]] });
      expect(doc.components).toEqual({});
      expect(refusals).toMatchObject([{
        reason: "requires_parts_above_index: needs entorhinal 0.1.189, index has missing",
      }]);
    });

    it.each([
      ["null", null], ["array", []], ["string", "entorhinal"], ["number", 1], ["boolean", false],
      ["unknown id", { imaginary: "0.1.189" }], ["own id", { cerebellum: "0.1.189" }],
      ["core id", { core: "0.1.189" }], ["non-string version", { entorhinal: 1 }],
      ["incomplete version", { entorhinal: "0.1" }], ["tag instead of version", { entorhinal: "v0.1.189" }],
      ["build suffix", { entorhinal: "0.1.189+build" }],
    ])("refuses a malformed declaration: %s", async (_label, value) => {
      const { doc, refusals } = await rebuildFixtures([
        partRelease("cerebellum", "v0.5.0", value),
        partRelease("cerebellum", "v0.4.0"),
        partRelease("entorhinal", "v0.1.189"),
      ], { components: parts });
      expect(doc.components.cerebellum.version).toBe("0.4.0");
      expect(refusals).toMatchObject([{ component: "cerebellum", tag: "v0.5.0", reason: "requires_parts_malformed" }]);
    });

    it("refuses core declaring a part floor even when the needed release is present", async () => {
      const { doc, refusals } = await rebuildFixtures([
        { repository: "cortexkit/subconscious", tag: "subc-core-v2.0.0", zips: [], manifest: { requires_parts: { entorhinal: "0.1.189" } } },
        { repository: "cortexkit/subconscious", tag: "subc-core-v1.0.0", zips: [] },
        partRelease("entorhinal", "v0.1.189"),
      ]);
      expect(doc.components.core.version).toBe("1.0.0");
      expect(refusals).toMatchObject([{ component: "core", reason: "requires_parts_malformed" }]);
    });

    it("rechecks a three-part chain after a downgrade, regardless of component order", async () => {
      const releases = [
        partRelease("cerebellum", "v2.0.0", { entorhinal: "2.0.0" }), partRelease("cerebellum", "v1.0.0"),
        partRelease("entorhinal", "v2.0.0", { broca: "2.0.0" }), partRelease("entorhinal", "v1.0.0"),
        partRelease("broca", "v1.0.0"),
      ];
      for (const components of [parts, [...parts].reverse()]) {
        await testEnv().RELEASE_INDEX.delete(KV_BUNDLE);
        await testEnv().RELEASE_INDEX.delete(KV_REFUSALS);
        const { doc, refusals } = await rebuildFixtures(releases, { components });
        expect(Object.values(doc.components).map(({ version }) => version)).toEqual(["1.0.0", "1.0.0", "1.0.0"]);
        expect(refusals).toMatchObject([
          { component: "cerebellum", reason: "requires_parts_above_index: needs entorhinal 2.0.0, index has 1.0.0" },
          { component: "entorhinal", reason: "requires_parts_above_index: needs broca 2.0.0, index has 1.0.0" },
        ]);
      }
    });

    it.each([["fits", "2.0.0", "2.0.0"], ["does not fit", "3.0.0", "1.0.0"]])(
      "offers both releases in a circle that %s, or neither",
      async (_label, floor, expected) => {
        const { doc, refusals } = await rebuildFixtures([
          partRelease("cerebellum", "v2.0.0", { entorhinal: "2.0.0" }), partRelease("cerebellum", "v1.0.0"),
          partRelease("entorhinal", "v2.0.0", { cerebellum: floor }), partRelease("entorhinal", "v1.0.0"),
        ], { components: parts });
        expect(doc.components.cerebellum.version).toBe(expected);
        expect(doc.components.entorhinal.version).toBe(expected);
        expect(refusals).toHaveLength(expected === "2.0.0" ? 0 : 2);
      },
    );

    it("refuses a round together, even when a fallback newly supplies a version", async () => {
      const { doc, refusals } = await rebuildFixtures([
        { repository: "cortexkit/magic-context", tag: "ck-mc-alpha.new", createdAt: "2026-04-03T00:00:00Z", zips: [],
          manifest: { requires_parts: { entorhinal: "2.0.0" } } },
        { repository: "cortexkit/magic-context", tag: "ck-mc-v1.0.0", zips: [] },
        partRelease("broca", "v2.0.0", { mc: "1.0.0" }), partRelease("broca", "v1.0.0"),
        partRelease("entorhinal", "v1.0.0"),
      ], { components: [{ id: "mc", repository: "cortexkit/magic-context", resolve: "newest-ck-mc" }, ...parts] });
      expect(doc.components.mc.version).toBe("1.0.0");
      expect(doc.components.broca.version).toBe("1.0.0");
      expect(refusals).toMatchObject([
        { component: "broca", reason: "requires_parts_above_index: needs mc 1.0.0, index has missing" },
        { component: "mc", reason: "requires_parts_above_index: needs entorhinal 2.0.0, index has 1.0.0" },
      ]);
    });

    it("allows matching releases on next but holds both back from public", async () => {
      const releases = [
        partRelease("entorhinal", "v0.1.188"), partRelease("entorhinal", "v0.1.189"),
        partRelease("cerebellum", "v0.4.0"), partRelease("cerebellum", "v0.5.0", { entorhinal: "0.1.189" }),
      ];
      const nextOnly = "entorhinal=v0.1.189";
      const first = await rebuildFixtures(releases, { components: parts, nextOnly });
      await rebuildFixtures(releases, { components: parts, nextOnly, held: true });
      const next = parseIndexBundle((await testEnv().RELEASE_INDEX.get(KV_NEXT_BUNDLE))!)!;
      expect(JSON.parse(next.body).components).toMatchObject({ cerebellum: { version: "0.5.0" }, entorhinal: { version: "0.1.189" } });
      const publicList = await rebuildFixtures(releases, { components: parts, nextOnly });
      for (const doc of [first.doc, publicList.doc]) {
        expect(doc.components).toMatchObject({ cerebellum: { version: "0.4.0" }, entorhinal: { version: "0.1.188" } });
      }
      expect(publicList.refusals[0].reason).toBe("requires_parts_above_index: needs entorhinal 0.1.189, index has 0.1.188");
    });

    const unavailableCerebellum = (fetchFn: FetchFn): FetchFn => (input, init) =>
      new Request(input, init).url.includes("api.github.com/repos/cortexkit/cerebellum/releases")
        ? Promise.resolve(new Response(null, { status: 503 })) : fetchFn(input, init);

    it("keeps a previously listed release during an outage only while its recorded floor fits", async () => {
      const recent = partRelease("entorhinal", "v0.1.189");
      await rebuildFixtures([partRelease("cerebellum", "v0.5.0", { entorhinal: "0.1.189" }), recent], { components: parts });
      const options = { components: parts, wrapFetch: unavailableCerebellum };
      const fitting = await rebuildFixtures([recent], options);
      expect(fitting.doc.components.cerebellum.release).toBe("v0.5.0");
      const tooOld = await rebuildFixtures([partRelease("entorhinal", "v0.1.188")], options);
      expect(tooOld.doc.components.cerebellum).toBeUndefined();
      expect(tooOld.refusals).toContainEqual(expect.objectContaining({
        tag: "v0.5.0", reason: "requires_parts_above_index: needs entorhinal 0.1.189, index has 0.1.188",
      }));
    });

    it.each(["absent", "wrong tag"])("learns a fallback's floor when its stored record is %s", async (record) => {
      const release = partRelease("cerebellum", "v0.5.0", { entorhinal: "0.1.189" });
      const entorhinal = partRelease("entorhinal", "v0.1.189");
      const { body, sig } = await rebuildFixtures([release, entorhinal], { components: parts });
      const kv = testEnv().RELEASE_INDEX;
      await kv.put(KV_BUNDLE, canonicalize({ body, sig, ...(record === "wrong tag" ? {
        partRequirements: { cerebellum: { tag: "v0.4.0", floors: { entorhinal: "1.0.0" } } },
      } : {}) }));
      const outage = await rebuildFixtures([entorhinal], { components: parts, wrapFetch: unavailableCerebellum });
      expect(outage.doc.components.cerebellum.release).toBe("v0.5.0");
      // The listed release is past the three-candidate limit; try its manifest without re-verifying its archives.
      const newer = ["v0.8.0", "v0.7.0", "v0.6.0"].map((tag) => partRelease("cerebellum", tag, { entorhinal: "1.0.0" }));
      const learned = await rebuildFixtures([release, entorhinal, ...newer], { components: parts });
      expect(learned.doc.components.cerebellum.release).toBe("v0.5.0");
      expect(parseIndexBundle((await kv.get(KV_BUNDLE))!)?.partRequirements?.cerebellum).toEqual({
        tag: "v0.5.0", floors: { entorhinal: "0.1.189" },
      });
    });
  });

  it("indexes Account's six release archives and requires_core without stores", async () => {
    const repository = "cortexkit/cortexkit-account";
    const targets = ["darwin-arm64", "darwin-x64", "linux-x64", "linux-arm64", "windows-x64", "windows-arm64"];
    const { doc } = await rebuildFixtures([
      { repository: "cortexkit/subconscious", tag: "subc-core-v0.24.125", zips: [] },
      {
        repository,
        tag: "v0.1.0",
        zips: targets.map((target) => `ck-account-${target}.zip`),
        manifest: { requires_core: "0.24.124" },
      },
    ]);

    const entry = doc.components.account;
    expect(entry).toMatchObject({ repository, version: "0.1.0", requires_core: "0.24.124" });
    expect(entry).not.toHaveProperty("stores");
    expect(Object.keys(entry.assets).sort()).toEqual([...targets].sort());
    for (const target of targets) {
      expect(entry.assets[target]["ck-account"]).toMatchObject({
        url: downloadUrl(repository, "v0.1.0", `ck-account-${target}.zip`),
        sha256: EMPTY_SHA256,
        reports: "0.1.0",
      });
    }
  });

  it("ingests a good release, keeps the previous entry on sidecar mismatch, and omits a draft-only repo", async () => {
    const e = testEnv();
    await e.RELEASE_INDEX.put(
      KV_BUNDLE,
      canonicalize({
        body: canonicalize({
          schema: 1,
          channel: "alpha",
          generated_at_ms: 1,
          components: { aft: PREVIOUS_AFT },
        }),
        sig: "placeholder-previous",
      }),
    );

    const coreTag = "subc-core-v0.14.1";
    const aftTag = "v1.0.0";
    const insulaTag = "v9.9.9";
    const capture: FakeGitHubCapture = { apiAuth: [] };
    const blobs: Record<string, string> = {};

    const addZip = (repo: string, tag: string, name: string, sidecarHash: string) => {
      const zip = zipAsset(repo, tag, name, ABC.length);
      blobs[zip.browser_download_url] = ABC;
      blobs[downloadUrl(repo, tag, `${name}.sha256`)] = `${sidecarHash}  ${name}\n`;
      return [zip, zipAsset(repo, tag, `${name}.sha256`, 80)];
    };

    const coreAssets = [
      ...addZip("cortexkit/subconscious", coreTag, "ck-subc-darwin-arm64.zip", ABC_SHA256),
      ...addZip("cortexkit/subconscious", coreTag, "ck-darwin-arm64.zip", ABC_SHA256),
      ...addZip("cortexkit/subconscious", coreTag, "ck-subc-mcp-darwin-arm64.zip", ABC_SHA256),
      ...addZip("cortexkit/subconscious", coreTag, "ck-script-runner-bun-darwin-arm64.zip", ABC_SHA256),
      ...addZip("cortexkit/subconscious", coreTag, "ck-other-darwin-arm64.zip", ABC_SHA256),
      {
        name: "release-manifest.json",
        browser_download_url: downloadUrl("cortexkit/subconscious", coreTag, "release-manifest.json"),
        size: 80,
      },
      {
        name: "NOTES.md",
        browser_download_url: downloadUrl("cortexkit/subconscious", coreTag, "NOTES.md"),
        size: 12,
      },
    ];
    blobs[downloadUrl("cortexkit/subconscious", coreTag, "release-manifest.json")] = JSON.stringify({
      requires_core: "not-a-version",
      binaries: { "ck-subc-mcp": { reports: "mcp-from-manifest" } },
    });
    blobs[downloadUrl("cortexkit/subconscious", coreTag, "NOTES.md")] = "ignore me";

    const fetchFn = fakeGitHub({
      capture,
      blobs,
      repos: {
        "cortexkit/subconscious": [
          {
            tag_name: coreTag,
            draft: false,
            prerelease: false,
            created_at: "2026-01-01T00:00:00Z",
            published_at: "2026-01-02T00:00:00Z",
            assets: coreAssets,
          },
        ],
        "cortexkit/aft": [
          {
            tag_name: aftTag,
            draft: false,
            prerelease: false,
            created_at: "2026-02-01T00:00:00Z",
            published_at: "2026-02-02T00:00:00Z",
            assets: [
              ...addZip("cortexkit/aft", aftTag, "ck-aft-linux-x64.zip", EMPTY_SHA256),
            ],
          },
        ],
        "cortexkit/insula": [
          {
            tag_name: insulaTag,
            draft: true,
            prerelease: false,
            created_at: "2026-03-01T00:00:00Z",
            published_at: null,
            assets: [...addZip("cortexkit/insula", insulaTag, "ck-insula-linux-x64.zip", ABC_SHA256)],
          },
        ],
        "cortexkit/claustrum": [],
        "cortexkit/synapse": [],
        "cortexkit/magic-context": [],
      },
    });

    const result = await rebuild(e, fetchFn);
    expect(result).toEqual({ ok: true });

    expect(capture.jwt).toBeTruthy();
    const jwtParts = capture.jwt!.split(".");
    expect(jwtParts.length).toBe(3);
    expect(capture.apiAuth.every((h) => h === `Bearer ${TEST_INSTALLATION_TOKEN}`)).toBe(true);
    expect(capture.apiAuth.length).toBeGreaterThan(0);

    const rawBundle = await e.RELEASE_INDEX.get(KV_BUNDLE);
    expect(rawBundle).not.toBeNull();
    const bundle = parseIndexBundle(rawBundle!);
    expect(bundle).not.toBeNull();
    expect(Object.keys(JSON.parse(rawBundle!) as object).sort()).toEqual(["body", "sig"]);
    expect(await verifyIndex(TEST_ED25519_PKCS8_PEM, new TextEncoder().encode(bundle!.body), bundle!.sig)).toBe(true);
    expect(bundle!.body).toBe(canonicalize(JSON.parse(bundle!.body)));

    const indexRes = await worker.fetch(new Request("https://cortexkit.io/releases/v1/index.json"), e);
    const sigRes = await worker.fetch(new Request("https://cortexkit.io/releases/v1/index.json.sig"), e);
    expect(indexRes.status).toBe(200);
    expect(sigRes.status).toBe(200);
    expect(indexRes.headers.get("content-type")).toBe("application/json");
    expect(indexRes.headers.get("cache-control")).toBe("public, max-age=60");
    expect(sigRes.headers.get("content-type")).toBe("text/plain");
    expect(sigRes.headers.get("cache-control")).toBe("public, max-age=60");
    const servedBody = await indexRes.text();
    const headerSig = indexRes.headers.get("X-CortexKit-Signature-Ed25519");
    const sigBody = await sigRes.text();
    expect(servedBody).toBe(bundle!.body);
    expect(headerSig).toBe(bundle!.sig);
    expect(sigBody).toBe(bundle!.sig);
    expect(headerSig).toBe(sigBody);
    const servedBytes = new TextEncoder().encode(servedBody);
    expect(await verifyIndex(TEST_ED25519_PKCS8_PEM, servedBytes, headerSig!)).toBe(true);
    expect(await verifyIndex(TEST_ED25519_PKCS8_PEM, servedBytes, sigBody)).toBe(true);

    const doc = JSON.parse(bundle!.body) as {
      schema: number;
      channel: string;
      generated_at_ms: number;
      components: Record<string, ComponentEntry>;
    };
    expect(doc.schema).toBe(1);
    expect(doc.channel).toBe("alpha");
    expect(doc.generated_at_ms).toBeGreaterThan(1_700_000_000_000);

    const core = doc.components.core;
    expect(core.repository).toBe("cortexkit/subconscious");
    expect(core.release).toBe(coreTag);
    expect(core.version).toBe("0.14.1");
    expect(core.train).toBeNull();
    expect(core.requires_core).toBeNull();
    expect(core.published_at_ms).toBe(Date.parse("2026-01-02T00:00:00Z"));
    const darwin = core.assets["darwin-arm64"];
    expect(darwin["ck-subc"]).toEqual({
      url: downloadUrl("cortexkit/subconscious", coreTag, "ck-subc-darwin-arm64.zip"),
      sha256: ABC_SHA256,
      bytes: 3,
      reports: "0.14.1",
    });
    expect(darwin["ck"].reports).toBe("0.14.1");
    expect(darwin["ck-subc-mcp"].reports).toBe("mcp-from-manifest");
    expect(darwin["ck-script-runner-bun"]).toEqual({
      url: downloadUrl("cortexkit/subconscious", coreTag, "ck-script-runner-bun-darwin-arm64.zip"),
      sha256: ABC_SHA256,
      bytes: 3,
      reports: null,
    });
    expect(darwin["ck-other"].reports).toBeNull();
    expect(darwin["ck-other"].sha256).toBe(ABC_SHA256);

    expect(doc.components.aft).toEqual(PREVIOUS_AFT);
    expect(doc.components.insula).toBeUndefined();
    expect(doc.components.claustrum).toBeUndefined();
    expect(doc.components.synapse).toBeUndefined();
    expect(doc.components.mc).toBeUndefined();

    const refusals = JSON.parse((await e.RELEASE_INDEX.get(KV_REFUSALS)) ?? "[]") as Refusal[];
    const aftRefusal = refusals.find((r) => r.component === "aft" && r.reason === "sha256_mismatch");
    expect(aftRefusal?.tag).toBe(aftTag);
    expect(aftRefusal?.asset).toBe("ck-aft-linux-x64.zip");
    expect(await e.RELEASE_INDEX.get("index.json")).toBeNull();
    expect(await e.RELEASE_INDEX.get("index.json.sig")).toBeNull();
  });

  it("indexes the new components' assets with platform-specific version reports", async () => {
    const tag = "v1.2.3";
    const programsByComponent = {
      fusiform: ["ck-fusiform", "ck-models"],
      astrocyte: ["ck-astrocyte"],
      striatum: ["ck-striatum"],
      broca: ["ck-broca", "broca-session"],
      cingulate: ["ck-cingulate"],
      entorhinal: ["ck-entorhinal"],
      cerebellum: ["ck-cerebellum"],
    };
    const platforms = ["darwin-arm64", "linux-x64"];
    const { doc, refusals } = await rebuildFixtures(
      Object.entries(programsByComponent).map(([id, programs]) => {
        const zips = platforms.flatMap((platform) => programs.map((program) => `${program}-${platform}.zip`));
        const fixture: ReleaseFixture = { repository: `cortexkit/${id}`, tag, zips };
        if (id === "cerebellum") {
          zips.push("ck-cerebellum-native-host-darwin-arm64.zip", "ck-cerebellum-extension-darwin-arm64.zip");
          fixture.manifest = {
            binaries: {
              "ck-cerebellum-native-host": { reports: "9.9.9" },
              "ck-cerebellum-extension": { reports: "9.9.9" },
            },
          };
        }
        return fixture;
      }),
    );

    expect(refusals).toEqual([]);
    for (const [id, programs] of Object.entries(programsByComponent)) {
      const component = doc.components[id];
      expect(component.repository).toBe(`cortexkit/${id}`);
      expect(component.release).toBe(tag);
      expect(component.version).toBe("1.2.3");
      for (const platform of platforms) {
        const expectedReports: Record<string, string | null> = Object.fromEntries(
          programs.map((program) => [program, "1.2.3"]),
        );
        if (id === "cerebellum" && platform === "darwin-arm64") {
          expectedReports["ck-cerebellum-native-host"] = null;
          expectedReports["ck-cerebellum-extension"] = null;
        }
        const reports = Object.fromEntries(
          Object.entries(component.assets[platform]).map(([name, asset]) => [name, asset.reports]),
        );
        expect(reports, `${id}/${platform}`).toEqual(expectedReports);
      }
    }
  });

  it("indexes Plexus programs and the catalog on all published targets", async () => {
    const platforms = ["darwin-arm64", "darwin-x64", "linux-arm64", "linux-x64"];
    const programs = ["ck-plexus", "ck-plexus-admin", "ck-plexus-catalog"];
    const { doc, refusals } = await rebuildFixtures([{
      repository: "cortexkit/plexus",
      tag: "v0.1.0",
      zips: platforms.flatMap((platform) => programs.map((name) => `${name}-${platform}.zip`)),
    }]);
    expect(refusals).toEqual([]);
    const plexus = doc.components.plexus;
    expect(plexus.release).toBe("v0.1.0");
    expect(Object.keys(plexus.assets).sort()).toEqual(platforms);
    for (const platform of platforms) {
      const assets = plexus.assets[platform];
      expect(Object.keys(assets).sort()).toEqual(programs);
      expect(assets["ck-plexus"].reports).toBe("0.1.0");
      expect(assets["ck-plexus-admin"].reports).toBe("0.1.0");
      expect(assets["ck-plexus-catalog"].reports).toBeNull();
      expect(assets["ck-plexus-catalog"].sha256).toBe(EMPTY_SHA256);
    }
  });

  it.each([
    { layout: "one stored member", members: [{ name: "ck-aft" }], digest: ABC_SHA256 },
    { layout: "one deflated member", members: [{ name: "ck-aft", deflated: true }], digest: ABC_SHA256 },
    {
      layout: "a helper before the deflated main member with a data descriptor",
      members: [{ name: "helper", contents: "xyz" }, { name: "ck-aft", deflated: true, descriptor: true }],
      digest: ABC_SHA256,
    },
    { layout: "no main member", members: [{ name: "helper" }], digest: undefined },
    { layout: "a nested main member", members: [{ name: "bin/ck-aft" }], digest: undefined },
    {
      layout: "duplicate root main members",
      members: [{ name: "ck-aft" }, { name: "ck-aft", contents: "xyz" }],
      digest: undefined,
    },
  ] as const)("sets the executable digest only for a unique root member ($layout)", async ({ members, digest }) => {
    const repository = "cortexkit/aft";
    const tag = "v1.0.0";
    const zip = "ck-aft-linux-x64.zip";
    const body = zipFixture(members, "ZIP comment");
    const { doc, refusals } = await rebuildFixtures([{ repository, tag, zips: [zip], zipBodies: { [zip]: body } }]);

    expect(refusals).toEqual([]);
    expect(doc.components.aft.assets["linux-x64"]["ck-aft"]).toEqual({
      url: downloadUrl(repository, tag, zip),
      sha256: await sha256Hex(body),
      bytes: body.byteLength,
      reports: "1.0.0",
      ...(digest === undefined ? {} : { executable_sha256: digest }),
    });
  });

  it("signs the Windows root .exe digest under the extensionless asset key", async () => {
    const zip = "ck-foo-windows-x64.zip";
    const archive = zipFixture([{ name: "ck-foo.exe" }, { name: "ck-foo", contents: "xyz" }]);
    const { doc, refusals, body, sig } = await rebuildFixtures([{
      repository: "cortexkit/aft",
      tag: "v1.0.0",
      zips: [zip],
      zipBodies: { [zip]: archive },
    }]);

    const assets = doc.components.aft.assets["windows-x64"];
    expect(Object.keys(assets)).toEqual(["ck-foo"]);
    expect(assets["ck-foo"].executable_sha256).toBe(ABC_SHA256);
    expect(refusals).toEqual([]);
    expect(await verifyIndex(TEST_ED25519_PKCS8_PEM, new TextEncoder().encode(body), sig)).toBe(true);
  });

  describe("a program on macOS", () => {
    const repository = "cortexkit/callosum";
    const program = "Connected Devices.app/Contents/MacOS/ck-callosum";
    const resources = "Connected Devices.app/Contents/Resources/THIRD-PARTY-NOTICES.md";
    const mac = "ck-callosum-darwin-arm64.zip";
    const release = (zip: string, names: readonly string[]): ReleaseFixture => ({
      repository, tag: "v1.0.0", zips: [zip],
      zipBodies: { [zip]: zipFixture(names.map((name) => ({
        name, contents: name.endsWith("ck-callosum") ? "abc" as const : "xyz" as const,
      }))) },
    });

    it.each([
      { layout: "in an app", names: ["Connected Devices.app/", resources, program] },
      { layout: "at the root", names: ["ck-callosum", "README"] },
    ])("gets the checksum of its program $layout", async ({ names }) => {
      const intel = "ck-callosum-darwin-x64.zip";
      const fixture = release(mac, names);
      fixture.zips.push(intel);
      fixture.zipBodies = { ...fixture.zipBodies, ...release(intel, names).zipBodies };
      const { doc, refusals } = await rebuildFixtures([fixture]);
      expect(refusals).toEqual([]);
      expect(doc.components.callosum.assets["darwin-arm64"]["ck-callosum"].executable_sha256).toBe(ABC_SHA256);
      expect(doc.components.callosum.assets["darwin-x64"]["ck-callosum"].executable_sha256).toBe(ABC_SHA256);
    });

    it.each([
      { layout: "another program in the app", names: ["Connected Devices.app/Contents/MacOS/other", resources] },
      { layout: "a second program in the app", names: [program, "Connected Devices.app/Contents/MacOS/other"] },
      { layout: "two apps", names: [program, "Other.app/Contents/MacOS/ck-callosum"] },
      { layout: "an app that setup wouldn't place", names: ["App 2.app/Contents/MacOS/ck-callosum"] },
      { layout: "a file beside the app", names: [program, "README"] },
      { layout: "the plain program beside the app", names: ["ck-callosum", resources] },
      { layout: "a second app without the program", names: [program, "Other.app/Contents/Info.plist"] },
    ])("isn't listed without its checksum ($layout)", async ({ names }) => {
      const { doc, refusals } = await rebuildFixtures([release(mac, names)]);
      expect(doc.components.callosum).toBeUndefined();
      expect(refusals).toMatchObject([{ component: "callosum", asset: mac, reason: "program_missing" }]);
    });

    it.each([
      { binary: "ck-cerebellum-pim", listed: true },
      { binary: "ck-cerebellum-native-host", listed: false },
    ])("can lie in an app only if it's on the list ($binary)", async ({ binary, listed }) => {
      const zip = `${binary}-darwin-arm64.zip`;
      const { doc, refusals } = await rebuildFixtures([{
        repository: "cortexkit/cerebellum", tag: "v1.0.0", zips: [zip],
        zipBodies: { [zip]: zipFixture([{ name: `Calendar Access.app/Contents/MacOS/${binary}` }]) },
      }]);
      expect(doc.components.cerebellum?.assets["darwin-arm64"][binary].executable_sha256)
        .toBe(listed ? ABC_SHA256 : undefined);
      expect(refusals.map(({ reason }) => reason)).toEqual(listed ? [] : ["program_missing"]);
    });

    it("is looked for in an app only there", async () => {
      const zip = "ck-callosum-linux-x64.zip";
      const { doc, refusals } = await rebuildFixtures([release(zip, [program])]);
      expect(refusals).toEqual([]);
      expect(doc.components.callosum.assets["linux-x64"]["ck-callosum"]).not.toHaveProperty("executable_sha256");
    });

    it("is read once more if its archive was remembered before apps were known", async () => {
      const storage = new MemoryStorage();
      const fixture = release(mac, [program]);
      await rebuildFixtures([fixture], { storage });
      for (const key of storage.keys()) {
        const { executableSha256: _, appsRead: __, ...rest } = await storage.get(key) as Record<string, unknown>;
        await storage.put(key, rest);
      }
      const { doc } = await rebuildFixtures([fixture], { storage });
      expect(doc.components.callosum.assets["darwin-arm64"]["ck-callosum"].executable_sha256).toBe(ABC_SHA256);
    });
  });

  describe("the Alfonso app", () => {
    const repository = "cortexkit/alfonso-desktop";
    const app = "alfonso-desktop";
    const components = [ALFONSO_DESKTOP_RELEASE];
    const targets = ["darwin-arm64", "darwin-x64", "linux-arm64", "linux-x64", "windows-arm64", "windows-x64"];
    // The archives as the app's own release scripts pack them.
    const members = (target: string) => target.startsWith("windows")
      ? ["Alfonso.exe", "alfonso-desktop-pdf.exe", "alfonso-launcher.exe"]
      : target.startsWith("linux")
        ? ["alfonso-desktop", "alfonso-desktop-page-view", "alfonso-desktop-pdf"]
        : ["Alfonso.app/Contents/MacOS/alfonso-desktop", "Alfonso.app/Contents/Helpers/alfonso-desktop-pdf"];
    const release = (without?: string): ReleaseFixture => {
      const zips = targets.map((target) => `${app}-${target}.zip`);
      return {
        repository, tag: "v1.2.3", zips,
        zipBodies: Object.fromEntries(targets.map((target, index) => [zips[index], zipFixture(
          members(target).slice(target === without ? 1 : 0).map((name, at) => ({
            name,
            contents: at === 0 && target !== without ? "abc" as const : "xyz" as const,
            // The macOS packer writes sizes after each file.
            descriptor: target.startsWith("darwin"),
          })),
        )])),
        manifest: { binaries: { [app]: { reports: "must not run the app" } } },
      };
    };

    it("is indexed with the checksum of its main program on every system", async () => {
      const { doc, refusals } = await rebuildFixtures([
        { repository, tag: "v1.2.4", zips: [], draft: true, createdAt: "2026-05-01T00:00:00Z" },
        release(),
        { repository, tag: "v1.2.2", zips: [], createdAt: "2026-03-01T00:00:00Z" },
      ], { components });
      expect(refusals).toEqual([]);
      const entry = doc.components[app];
      expect(entry).toMatchObject({ repository, release: "v1.2.3", version: "1.2.3", train: null });
      expect(Object.keys(entry.assets).sort()).toEqual(targets);
      for (const target of targets) {
        expect(entry.assets[target][app], target).toMatchObject({ reports: null, executable_sha256: ABC_SHA256 });
      }
    });

    it("is listed alone when its release also has the app for a first installation", async () => {
      const fixture = release();
      fixture.zips = [...fixture.zips, ...targets.map((target) => `alfonso-setup-${target}.zip`)];
      const { doc, refusals } = await rebuildFixtures([fixture], { components });
      expect(refusals).toEqual([]);
      for (const target of targets) {
        expect(Object.keys(doc.components[app].assets[target]), target).toEqual([app]);
      }
    });

    it.each(targets)("is refused as a whole when the %s archive has no main program", async (target) => {
      const { doc, refusals } = await rebuildFixtures([release(target)], { components });
      expect(doc.components[app]).toBeUndefined();
      expect(refusals).toMatchObject([{
        component: app, tag: "v1.2.3", asset: `${app}-${target}.zip`, reason: "program_missing",
      }]);
    });

    it("reads an archive again that was remembered without its program's checksum", async () => {
      const storage = new MemoryStorage();
      await rebuildFixtures([release()], { components, storage });
      for (const key of storage.keys()) {
        const { executableSha256: _, ...rest } = await storage.get(key) as Record<string, unknown>;
        await storage.put(key, rest);
      }
      const { doc, refusals } = await rebuildFixtures([release()], { components, storage });
      expect(refusals).toEqual([]);
      expect(doc.components[app].assets["windows-x64"][app].executable_sha256).toBe(ABC_SHA256);
    });

    it("names a program for every system", () => {
      expect(Object.keys(programs[app]).sort()).toEqual(["darwin", "linux", "windows"]);
    });
  });

  it("indexes Basal's two binaries with their manifest expectations and no Windows assets", async () => {
    const platforms = ["darwin-arm64", "darwin-x64", "linux-arm64", "linux-x64"];
    const programs = ["ck-basal", "ck-basal-worker"];
    const revision = "0123456789abcdef0123456789abcdef01234567";
    const { doc, refusals } = await rebuildFixtures([{
      repository: "cortexkit/basal",
      tag: "v0.2.0",
      zips: platforms.flatMap((platform) => programs.map((name) => `${name}-${platform}.zip`)),
      manifest: { binaries: { "ck-basal": { reports: revision }, "ck-basal-worker": { reports: null } } },
    }]);
    expect(refusals).toEqual([]);
    const basal = doc.components.basal;
    expect(basal.release).toBe("v0.2.0");
    expect(Object.keys(basal.assets).sort()).toEqual(platforms);
    for (const platform of platforms) {
      expect(Object.keys(basal.assets[platform]).sort()).toEqual(programs);
      for (const name of programs) {
        expect(basal.assets[platform][name]).toMatchObject({
          reports: name === "ck-basal" ? revision : null,
          sha256: EMPTY_SHA256,
        });
      }
    }
  });

  it("skips a withheld-only release, omits the previous component, and logs once per rebuild", async () => {
    const tag = PREVIOUS_MC.release;
    await testEnv().RELEASE_INDEX.put(KV_BUNDLE, canonicalize({
      body: canonicalize({
        schema: 1,
        channel: "alpha",
        generated_at_ms: 1,
        components: { mc: PREVIOUS_MC },
      }),
      sig: "placeholder-previous",
    }));
    const log = vi.spyOn(console, "info").mockImplementation(() => {});
    const fixture = { repository: "cortexkit/magic-context", tag, zips: ["ck-mc-linux-x64.zip"] };

    for (let count = 1; count <= 2; count++) {
      const { doc, refusals } = await rebuildFixtures([fixture, fixture]);
      expect(doc.components.mc).toBeUndefined();
      expect(refusals).toEqual([]);
      expect(log).toHaveBeenCalledTimes(count);
      expect(log).toHaveBeenLastCalledWith(
        `withheld release: component=mc tag=${tag} reason=predates the module contracts the current plugin speaks; the plugin works without the module`,
      );
    }
  });

  it.each([
    { state: "withheld", previous: PREVIOUS_MC, retained: false },
    {
      state: "non-withheld",
      previous: { ...PREVIOUS_MC, release: "ck-mc-alpha.11223344", train: "11223344" },
      retained: true,
    },
  ])("uses only non-withheld previous entries when a replacement is refused ($state previous entry)", async ({ previous, retained }) => {
    await testEnv().RELEASE_INDEX.put(KV_BUNDLE, canonicalize({
      body: canonicalize({
        schema: 1,
        channel: "alpha",
        generated_at_ms: 1,
        components: { mc: previous },
      }),
      sig: "placeholder-previous",
    }));
    const log = vi.spyOn(console, "info").mockImplementation(() => {});
    const { doc, refusals } = await rebuildFixtures([
      { repository: "cortexkit/magic-context", tag: PREVIOUS_MC.release, zips: ["ck-mc-linux-x64.zip"] },
      {
        repository: "cortexkit/magic-context",
        tag: "ck-mc-alpha.33445566",
        zips: ["ck-mc-linux-x64.zip"],
        createdAt: "2026-09-02T00:00:00Z",
        manifest: { requires_core: "v0.17.20" },
      },
    ]);

    if (retained) {
      expect(doc.components.mc).toEqual(previous);
    } else {
      expect(doc.components.mc).toBeUndefined();
    }
    expect(refusals).toEqual([
      expect.objectContaining({ component: "mc", tag: "ck-mc-alpha.33445566", reason: "requires_core_malformed" }),
    ]);
    expect(log).toHaveBeenCalledExactlyOnceWith(
      `withheld release: component=mc tag=${PREVIOUS_MC.release} reason=predates the module contracts the current plugin speaks; the plugin works without the module`,
    );
  });

  it.each([
    ["newer", "2026-09-02T00:00:00Z"],
    ["older", "2026-08-31T00:00:00Z"],
  ])("chooses the %s non-withheld release instead of the withheld preview", async (_, createdAt) => {
    const { doc, refusals } = await rebuildFixtures([
      {
        repository: "cortexkit/magic-context",
        tag: "ck-mc-alpha.22464bf2",
        zips: ["ck-mc-linux-x64.zip"],
        createdAt: "2026-09-01T00:00:00Z",
      },
      {
        repository: "cortexkit/magic-context",
        tag: "ck-mc-alpha.33445566",
        zips: ["ck-mc-linux-x64.zip"],
        createdAt,
      },
    ]);

    expect(doc.components.mc.release).toBe("ck-mc-alpha.33445566");
    expect(doc.components.mc.train).toBe("33445566");
    expect(doc.components.mc.assets["linux-x64"]["ck-mc"].reports).toBe("33445566");
    expect(refusals).toEqual([]);
  });

  it("keeps the canonical index bytes unchanged for components without withheld releases", async () => {
    vi.spyOn(Date, "now").mockReturnValue(1_800_000_000_000);
    const { body } = await rebuildFixtures([
      { repository: "cortexkit/subconscious", tag: "subc-core-v1.0.0", zips: ["ck-linux-x64.zip"] },
      { repository: "cortexkit/aft", tag: "v1.0.0", zips: ["ck-aft-linux-x64.zip"] },
      { repository: "cortexkit/insula", tag: "v1.0.0", zips: ["ck-insula-linux-x64.zip"] },
      { repository: "cortexkit/claustrum", tag: "v1.0.0", zips: ["ck-claustrum-linux-x64.zip"] },
      { repository: "cortexkit/synapse", tag: "v1.0.0", zips: ["ck-synapse-linux-x64.zip"] },
    ]);

    expect(body).toBe(
      '{"channel":"alpha","components":{' +
      '"aft":{"assets":{"linux-x64":{"ck-aft":{"bytes":0,"reports":"1.0.0","sha256":"e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855","url":"https://github.com/cortexkit/aft/releases/download/v1.0.0/ck-aft-linux-x64.zip"}}},"published_at_ms":1775088000000,"release":"v1.0.0","repository":"cortexkit/aft","requires_core":null,"train":null,"version":"1.0.0"},' +
      '"claustrum":{"assets":{"linux-x64":{"ck-claustrum":{"bytes":0,"reports":"1.0.0","sha256":"e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855","url":"https://github.com/cortexkit/claustrum/releases/download/v1.0.0/ck-claustrum-linux-x64.zip"}}},"published_at_ms":1775088000000,"release":"v1.0.0","repository":"cortexkit/claustrum","requires_core":null,"train":null,"version":"1.0.0"},' +
      '"core":{"assets":{"linux-x64":{"ck":{"bytes":0,"reports":"1.0.0","sha256":"e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855","url":"https://github.com/cortexkit/subconscious/releases/download/subc-core-v1.0.0/ck-linux-x64.zip"}}},"published_at_ms":1775088000000,"release":"subc-core-v1.0.0","repository":"cortexkit/subconscious","requires_core":null,"train":null,"version":"1.0.0"},' +
      '"insula":{"assets":{"linux-x64":{"ck-insula":{"bytes":0,"reports":"1.0.0","sha256":"e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855","url":"https://github.com/cortexkit/insula/releases/download/v1.0.0/ck-insula-linux-x64.zip"}}},"published_at_ms":1775088000000,"release":"v1.0.0","repository":"cortexkit/insula","requires_core":null,"train":null,"version":"1.0.0"},' +
      '"synapse":{"assets":{"linux-x64":{"ck-synapse":{"bytes":0,"reports":"1.0.0","sha256":"e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855","url":"https://github.com/cortexkit/synapse/releases/download/v1.0.0/ck-synapse-linux-x64.zip"}}},"published_at_ms":1775088000000,"release":"v1.0.0","repository":"cortexkit/synapse","requires_core":null,"train":null,"version":"1.0.0"}' +
      '},"generated_at_ms":1800000000000,"schema":1}',
    );
  });

  it("reuses a verified asset without changing the signed body or signature", async () => {
    vi.spyOn(Date, "now").mockReturnValue(1_800_000_000_000);
    const storage = new MemoryStorage();
    const repository = "cortexkit/aft";
    const tag = "v1.0.0";
    const zip = "ck-aft-linux-x64.zip";
    const fixture = {
      repository,
      tag,
      zips: [zip],
      zipBodies: { [zip]: zipFixture([{ name: "ck-aft", deflated: true }]) },
    };
    const firstCapture: FakeGitHubCapture = { apiAuth: [], downloads: [] };
    const secondCapture: FakeGitHubCapture = { apiAuth: [], downloads: [] };

    const first = await rebuildFixtures([fixture], { storage, capture: firstCapture });
    const second = await rebuildFixtures([fixture], { storage, capture: secondCapture });

    expect(second.body).toBe(first.body);
    expect(second.sig).toBe(first.sig);
    expect(second.doc.components.aft.assets["linux-x64"]["ck-aft"].executable_sha256).toBe(ABC_SHA256);
    const zipUrl = downloadUrl(repository, tag, zip);
    expect(firstCapture.downloads?.filter((d) => d.url === zipUrl && d.range === null)).toHaveLength(1);
    expect(secondCapture.downloads?.filter((d) => d.url === zipUrl)).toEqual([]);
    const sidecarUrl = downloadUrl(repository, tag, `${zip}.sha256`);
    expect(secondCapture.downloads?.filter((d) => d.url === sidecarUrl && d.range === null)).toHaveLength(1);
  });

  it("includes the exact sidecar bytes in a remembered asset's identity", async () => {
    const storage = new MemoryStorage();
    const repository = "cortexkit/aft";
    const tag = "v1.0.0";
    const zip = "ck-aft-linux-x64.zip";
    const body = new TextEncoder().encode(ABC);
    const fixture = { repository, tag, zips: [zip], zipBodies: { [zip]: body } };
    await rebuildFixtures([fixture], { storage });
    const capture: FakeGitHubCapture = { apiAuth: [], downloads: [] };

    await rebuildFixtures(
      [{ ...fixture, sidecarText: `${ABC_SHA256}\n` }],
      { storage, capture },
    );

    expect(capture.downloads?.filter((d) => d.url === downloadUrl(repository, tag, zip) && d.range === null))
      .toHaveLength(1);
  });

  it("caps independent sidecar reads within one component at six", async () => {
    const repository = "cortexkit/aft";
    const tag = "v1.0.0";
    const zips = Array.from({ length: 8 }, (_, index) => `ck-aft-${index}-linux-x64.zip`);
    let active = 0;
    let maximum = 0;

    const { doc } = await rebuildFixtures([{ repository, tag, zips }], {
      wrapFetch: (github) => async (input, init) => {
        const request = new Request(input, init);
        if (!request.url.endsWith(".sha256")) return github(request);
        active += 1;
        maximum = Math.max(maximum, active);
        try {
          await new Promise((resolve) => setTimeout(resolve, 2));
          return await github(request);
        } finally {
          active -= 1;
        }
      },
    });

    expect(maximum).toBe(6);
    expect(active).toBe(0);
    expect(Object.keys(doc.components.aft.assets["linux-x64"])).toHaveLength(8);
  });

  it("verifies and publishes a first 300 MiB archive in one run despite the smaller byte budget", async () => {
    const repository = "cortexkit/synapse";
    const tag = "v1.0.0";
    const zip = "ck-synapse-worker-cuda-windows-x64.zip";
    const capture: FakeGitHubCapture = { apiAuth: [], downloads: [] };
    const body = new TextEncoder().encode(ABC);

    const { doc, result } = await rebuildFixtures([{
      repository,
      tag,
      zips: [zip],
      zipBodies: { [zip]: body },
      assetSizes: { [zip]: 300 * 1024 * 1024 },
    }], { storage: new MemoryStorage(), capture });

    expect(result.ok).toBe(true);
    expect(doc.components.synapse.release).toBe(tag);
    expect(doc.components.synapse.assets["windows-x64"]["ck-synapse-worker-cuda"]).toMatchObject({
      bytes: ABC.length,
      sha256: ABC_SHA256,
    });
    expect(capture.downloads?.filter((d) => d.url === downloadUrl(repository, tag, zip) && d.range === null))
      .toHaveLength(1);
  });

  it("defers 300 MiB after a small archive, then admits it as the next run's first new archive", async () => {
    const storage = new MemoryStorage();
    const repository = "cortexkit/synapse";
    const smallZip = "ck-synapse-linux-x64.zip";
    const largeZip = "ck-synapse-worker-cuda-windows-x64.zip";
    const body = new TextEncoder().encode(ABC);
    await rebuildFixtures([{ repository, tag: "v0.9.0", zips: [] }], { storage });
    const fixture = {
      repository,
      tag: "v1.0.0",
      zips: [smallZip, largeZip],
      zipBodies: { [smallZip]: body, [largeZip]: body },
      assetSizes: { [largeZip]: 300 * 1024 * 1024 },
    };
    const firstCapture: FakeGitHubCapture = { apiAuth: [], downloads: [] };
    const secondCapture: FakeGitHubCapture = { apiAuth: [], downloads: [] };

    const first = await rebuildFixtures([fixture], { storage, capture: firstCapture });
    expect(first.result).toEqual({ ok: true, continuation: true });
    expect(first.doc.components.synapse.release).toBe("v0.9.0");
    expect(firstCapture.downloads?.filter((d) => d.url === downloadUrl(repository, fixture.tag, largeZip)))
      .toEqual([]);

    const second = await rebuildFixtures([fixture], { storage, capture: secondCapture });
    expect(second.result.ok).toBe(true);
    expect(second.doc.components.synapse.release).toBe(fixture.tag);
    expect(Object.keys(second.doc.components.synapse.assets)).toHaveLength(2);
    expect(secondCapture.downloads?.filter((d) =>
      d.url === downloadUrl(repository, fixture.tag, largeZip) && d.range === null)).toHaveLength(1);
    expect(secondCapture.downloads?.filter((d) =>
      d.url === downloadUrl(repository, fixture.tag, smallZip) && d.range === null)).toEqual([]);
  });

  it("refuses an archive over 2 GiB by name without downloading it", async () => {
    const repository = "cortexkit/aft";
    const tag = "v1.0.0";
    const zip = "ck-aft-linux-x64.zip";
    const capture: FakeGitHubCapture = { apiAuth: [], downloads: [] };

    const { doc, refusals } = await rebuildFixtures([{
      repository,
      tag,
      zips: [zip],
      assetSizes: { [zip]: 2 * 1024 * 1024 * 1024 + 1 },
    }], { storage: new MemoryStorage(), capture });

    expect(doc.components.aft).toBeUndefined();
    expect(refusals).toEqual([
      expect.objectContaining({ component: "aft", tag, asset: zip, reason: "asset_too_large" }),
    ]);
    expect(capture.downloads?.filter((d) => d.url === downloadUrl(repository, tag, zip))).toEqual([]);
  });

  it("does not reuse a remembered result for a replacement with the same name and sidecar", async () => {
    const storage = new MemoryStorage();
    const repository = "cortexkit/aft";
    const tag = "v1.0.0";
    const zip = "ck-aft-linux-x64.zip";
    const originalArchive = zipFixture([{ name: "ck-aft" }]);
    const originalSha256 = await sha256Hex(originalArchive);
    await rebuildFixtures([{
      repository,
      tag,
      zips: [zip],
      zipBodies: { [zip]: originalArchive },
      sidecarHash: originalSha256,
      assetIds: { [zip]: 1_001 },
    }], { storage });
    const capture: FakeGitHubCapture = { apiAuth: [], downloads: [] };

    const { doc, refusals } = await rebuildFixtures([{
      repository,
      tag,
      zips: [zip],
      zipBodies: { [zip]: zipFixture([{ name: "ck-aft", contents: "xyz" }]) },
      sidecarHash: originalSha256,
      assetIds: { [zip]: 1_002 },
    }], { storage, capture });

    expect(refusals).toEqual([
      expect.objectContaining({ component: "aft", tag, asset: zip, reason: "sha256_mismatch" }),
    ]);
    expect(doc.components.aft.assets["linux-x64"]["ck-aft"].sha256).toBe(originalSha256);
    expect(capture.downloads?.filter((d) => d.url === downloadUrl(repository, tag, zip) && d.range === null))
      .toHaveLength(1);
  });

  it("downloads an archive again when its remembered checksum is another one", async () => {
    const storage = new MemoryStorage();
    const repository = "cortexkit/aft";
    const tag = "v1.0.0";
    const zip = "ck-aft-linux-x64.zip";
    const fixture = {
      repository,
      tag,
      zips: [zip],
      zipBodies: { [zip]: zipFixture([{ name: "ck-aft", deflated: true }]) },
    };
    const { body } = await rebuildFixtures([fixture], { storage });
    let altered = 0;
    for (const key of storage.keys()) {
      const value = await storage.get(key) as { sha256?: unknown };
      if (typeof value?.sha256 !== "string") continue;
      await storage.put(key, { ...value, sha256: "0".repeat(64), executableSha256: "0".repeat(64) });
      altered += 1;
    }
    expect(altered).toBe(1);
    const capture: FakeGitHubCapture = { apiAuth: [], downloads: [] };

    const second = await rebuildFixtures([fixture], { storage, capture });

    expect(capture.downloads?.filter((d) => d.url === downloadUrl(repository, tag, zip) && d.range === null))
      .toHaveLength(1);
    expect(second.doc.components.aft.assets).toEqual(JSON.parse(body).components.aft.assets);
  });

  it("names and remembers no program digest from a range whose archive has another total size", async () => {
    const storage = new MemoryStorage();
    const repository = "cortexkit/aft";
    const tag = "v1.0.0";
    const zip = "ck-aft-linux-x64.zip";
    const fixture = {
      repository,
      tag,
      zips: [zip],
      zipBodies: { [zip]: zipFixture([{ name: "ck-aft", deflated: true }]) },
    };
    let ranges = 0;
    const { doc } = await rebuildFixtures([fixture], {
      storage,
      wrapFetch: (fetchFn) => async (input, init) => {
        const response = await fetchFn(input, init);
        const range = response.headers.get("Content-Range");
        if (!range) return response;
        ranges += 1;
        const headers = new Headers(response.headers);
        headers.set("Content-Range", range.replace(/\d+$/, (total) => String(Number(total) + 1)));
        return new Response(response.body, { status: response.status, headers });
      },
    });

    expect(ranges).toBeGreaterThan(0);
    expect(doc.components.aft.assets["linux-x64"]["ck-aft"]).not.toHaveProperty("executable_sha256");
    const next = await rebuildFixtures([fixture], { storage });
    expect(next.doc.components.aft.assets["linux-x64"]["ck-aft"].executable_sha256).toBe(ABC_SHA256);
  });

  it("still applies manifest refusals when every archive is remembered", async () => {
    const storage = new MemoryStorage();
    const repository = "cortexkit/aft";
    const tag = "v1.0.0";
    const zips = ["ck-aft-linux-x64.zip"];
    const first = await rebuildFixtures([{ repository, tag, zips, manifest: { min_version: "1.0.0" } }], { storage });
    const capture: FakeGitHubCapture = { apiAuth: [], downloads: [] };

    const { doc, refusals } = await rebuildFixtures(
      [{ repository, tag, zips, manifest: { requires_core: "invalid" } }],
      { storage, capture },
    );

    expect(doc.components.aft).toEqual(first.doc.components.aft);
    expect(refusals).toEqual([
      expect.objectContaining({ component: "aft", asset: "release-manifest.json", reason: "requires_core_malformed" }),
    ]);
    expect(capture.downloads?.filter((d) => d.url === downloadUrl(repository, tag, zips[0]))).toEqual([]);
  });

  it("publishes a fallback after the byte budget and finishes from per-asset progress on the next run", async () => {
    const storage = new MemoryStorage();
    const repository = "cortexkit/aft";
    const zips = ["ck-aft-darwin-arm64.zip", "ck-aft-linux-x64.zip"];
    const body = new TextEncoder().encode(ABC);
    await rebuildFixtures([{ repository, tag: "v0.9.0", zips: [] }], { storage });
    const fixture = { repository, tag: "v1.0.0", zips, zipBodies: Object.fromEntries(zips.map((zip) => [zip, body])) };
    const firstCapture: FakeGitHubCapture = { apiAuth: [], downloads: [] };
    const secondCapture: FakeGitHubCapture = { apiAuth: [], downloads: [] };

    const first = await rebuildFixtures(
      [fixture],
      { storage, capture: firstCapture, maxNewArchiveBytes: ABC.length },
    );
    expect(first.result).toEqual({ ok: true, continuation: true });
    expect(first.doc.components.aft.release).toBe("v0.9.0");
    expect(firstCapture.downloads?.filter((d) => d.range === null && d.url.endsWith(".zip"))).toHaveLength(1);

    const second = await rebuildFixtures(
      [fixture],
      { storage, capture: secondCapture, maxNewArchiveBytes: ABC.length },
    );
    expect(second.result).toEqual({ ok: true });
    expect(second.doc.components.aft.release).toBe("v1.0.0");
    expect(Object.keys(second.doc.components.aft.assets)).toHaveLength(2);
    expect(secondCapture.downloads?.filter((d) => d.range === null && d.url.endsWith(".zip"))).toHaveLength(1);
  });

  it("finishes every remembered component after 60 seconds of sidecar reads without continuation", async () => {
    const storage = new MemoryStorage();
    const body = new TextEncoder().encode(ABC);
    const fixtures: ReleaseFixture[] = [
      { repository: "cortexkit/subconscious", tag: "subc-core-v1.0.0", zips: ["ck-linux-x64.zip"] },
      { repository: "cortexkit/aft", tag: "v1.0.0", zips: ["ck-aft-linux-x64.zip"] },
      { repository: "cortexkit/insula", tag: "v1.0.0", zips: ["ck-insula-linux-x64.zip"] },
    ];
    for (const fixture of fixtures) fixture.zipBodies = Object.fromEntries(fixture.zips.map((zip) => [zip, body]));
    await rebuildFixtures(fixtures, { storage });
    let now = 0;
    const capture: FakeGitHubCapture = { apiAuth: [], downloads: [] };

    const run = await rebuildFixtures(fixtures, {
      storage,
      capture,
      now: () => now,
      wrapFetch: (github) => async (input, init) => {
        const request = new Request(input, init);
        if (request.url.endsWith(".sha256")) now += 20_000;
        return github(request);
      },
    });

    expect(now).toBe(60_000);
    expect(run.result).toEqual({ ok: true });
    expect(run.doc.components.core.release).toBe("subc-core-v1.0.0");
    expect(run.doc.components.aft.release).toBe("v1.0.0");
    expect(run.doc.components.insula.release).toBe("v1.0.0");
    expect(capture.downloads?.filter((d) => d.range === null && d.url.endsWith(".zip"))).toEqual([]);
  });

  it("verifies several new archives in one run however long the finished components took to read", async () => {
    const storage = new MemoryStorage();
    const body = new TextEncoder().encode(ABC);
    const core: ReleaseFixture = { repository: "cortexkit/subconscious", tag: "subc-core-v1.0.0", zips: ["ck-linux-x64.zip"] };
    const others: ReleaseFixture[] = [
      { repository: "cortexkit/aft", tag: "v1.0.0", zips: ["ck-aft-linux-x64.zip"] },
      { repository: "cortexkit/insula", tag: "v1.0.0", zips: ["ck-insula-linux-x64.zip"] },
    ];
    for (const fixture of [core, ...others]) {
      fixture.zipBodies = Object.fromEntries(fixture.zips.map((zip) => [zip, body]));
    }
    await rebuildFixtures([core], { storage });
    let now = 0;

    const run = await rebuildFixtures([core, ...others], {
      storage,
      now: () => now,
      wrapFetch: (github) => async (input, init) => {
        const request = new Request(input, init);
        if (request.url.endsWith("ck-linux-x64.zip.sha256")) now += 60_000;
        return github(request);
      },
    });

    expect(now).toBe(60_000);
    expect(run.result).toEqual({ ok: true });
    expect(run.doc.components.aft.release).toBe("v1.0.0");
    expect(run.doc.components.insula.release).toBe("v1.0.0");
  });

  it("publishes one of three clock-limited new archives in each of exactly three runs", async () => {
    const storage = new MemoryStorage();
    const body = new TextEncoder().encode(ABC);
    await rebuildFixtures([
      { repository: "cortexkit/subconscious", tag: "subc-core-v0.9.0", zips: [] },
      { repository: "cortexkit/aft", tag: "v0.9.0", zips: [] },
      { repository: "cortexkit/insula", tag: "v0.9.0", zips: [] },
    ], { storage });
    const fixtures: ReleaseFixture[] = [
      { repository: "cortexkit/subconscious", tag: "subc-core-v1.0.0", zips: ["ck-linux-x64.zip"] },
      { repository: "cortexkit/aft", tag: "v1.0.0", zips: ["ck-aft-linux-x64.zip"] },
      { repository: "cortexkit/insula", tag: "v1.0.0", zips: ["ck-insula-linux-x64.zip"] },
    ];
    for (const fixture of fixtures) fixture.zipBodies = Object.fromEntries(fixture.zips.map((zip) => [zip, body]));
    let now = 0;
    const capture: FakeGitHubCapture = { apiAuth: [], downloads: [] };
    const run = () => rebuildFixtures(fixtures, {
      storage,
      capture,
      now: () => now,
      wrapFetch: (github) => async (input, init) => {
        const request = new Request(input, init);
        if (request.url.endsWith(".zip") && !request.headers.has("Range")) now += 21_000;
        return github(request);
      },
    });

    const first = await run();
    expect(first.result).toEqual({ ok: true, continuation: true });
    expect(first.doc.components.core.release).toBe("subc-core-v1.0.0");
    expect(first.doc.components.aft.release).toBe("v0.9.0");
    expect(first.doc.components.insula.release).toBe("v0.9.0");

    const second = await run();
    expect(second.result).toEqual({ ok: true, continuation: true });
    expect(second.doc.components.core.release).toBe("subc-core-v1.0.0");
    expect(second.doc.components.aft.release).toBe("v1.0.0");
    expect(second.doc.components.insula.release).toBe("v0.9.0");

    const third = await run();
    expect(third.result).toEqual({ ok: true });
    expect(third.doc.components.core.release).toBe("subc-core-v1.0.0");
    expect(third.doc.components.aft.release).toBe("v1.0.0");
    expect(third.doc.components.insula.release).toBe("v1.0.0");
    expect(capture.downloads?.filter((d) => d.range === null && d.url.endsWith(".zip")).map((d) => d.url))
      .toEqual(fixtures.map((fixture) => downloadUrl(fixture.repository, fixture.tag, fixture.zips[0])));
  });

  it("fails instead of continuing when deferred archives made no durable progress", async () => {
    const storage = new MemoryStorage();
    const repository = "cortexkit/aft";
    await rebuildFixtures([{ repository, tag: "v0.9.0", zips: [] }], { storage });
    const firstZip = "ck-aft-darwin-arm64.zip";
    const secondZip = "ck-aft-linux-x64.zip";
    const archive = zipFixture([{ name: "ck-aft" }]);
    const capture: FakeGitHubCapture = { apiAuth: [], downloads: [] };

    const run = await rebuildFixtures([{
      repository,
      tag: "v1.0.0",
      zips: [firstZip, secondZip],
      zipBodies: { [firstZip]: archive, [secondZip]: archive },
    }], {
      storage,
      capture,
      maxRunMs: 0,
      now: () => 0,
      expectResult: { ok: false, error: "rebuild_no_progress" },
      wrapFetch: (github) => async (input, init) => {
        const request = new Request(input, init);
        if (request.url === downloadUrl(repository, "v1.0.0", firstZip) && request.headers.has("Range")) {
          return new Response("range unavailable", { status: 500 });
        }
        return github(request);
      },
    });

    expect(run.result).toEqual({ ok: false, error: "rebuild_no_progress" });
    expect(run.doc.components.aft.release).toBe("v0.9.0");
    expect(capture.downloads?.filter((d) =>
      d.url === downloadUrl(repository, "v1.0.0", secondZip) && d.range === null)).toEqual([]);
  });

  it("checks a deferred fallback's core floor against the newly selected core", async () => {
    const storage = new MemoryStorage();
    const core = { repository: "cortexkit/subconscious", tag: "subc-core-v0.24.123", zips: [] };
    const aft = {
      repository: "cortexkit/aft",
      tag: "v1.0.0",
      zips: [],
      manifest: { requires_core: "0.24.123" },
    };
    await rebuildFixtures([core, aft], { storage });
    const body = new TextEncoder().encode(ABC);
    const firstZip = "ck-aft-darwin-arm64.zip";
    const zip = "ck-aft-linux-x64.zip";

    const { doc, refusals, result } = await rebuildFixtures([
      { ...core, tag: "subc-core-v0.24.99" },
      {
        ...aft,
        tag: "v1.1.0",
        zips: [firstZip, zip],
        zipBodies: { [firstZip]: body, [zip]: body },
      },
    ], { storage, maxNewArchiveBytes: 0 });

    expect(result).toEqual({ ok: true, continuation: true });
    expect(doc.components.core.version).toBe("0.24.99");
    expect(doc.components.aft).toBeUndefined();
    expect(refusals).toEqual([
      expect.objectContaining({
        component: "aft",
        tag: "v1.0.0",
        reason: "requires_core_above_index_core: requires_core 0.24.123, index core 0.24.99",
      }),
    ]);
  });

  it("never uses a withheld previous entry for a deferred release", async () => {
    await testEnv().RELEASE_INDEX.put(KV_BUNDLE, canonicalize({
      body: canonicalize({
        schema: 1,
        channel: "alpha",
        generated_at_ms: 1,
        components: { mc: PREVIOUS_MC },
      }),
      sig: "placeholder-previous",
    }));
    const storage = new MemoryStorage();
    const firstZip = "ck-mc-darwin-arm64.zip";
    const zip = "ck-mc-linux-x64.zip";
    const body = new TextEncoder().encode(ABC);

    const { doc, refusals, result } = await rebuildFixtures([{
      repository: "cortexkit/magic-context",
      tag: "ck-mc-alpha.33445566",
      zips: [firstZip, zip],
      zipBodies: { [firstZip]: body, [zip]: body },
    }], { storage, maxNewArchiveBytes: 0 });

    expect(result).toEqual({ ok: true, continuation: true });
    expect(doc.components.mc).toBeUndefined();
    expect(refusals).toEqual([]);
  });

  it("copies a valid module requires_core and writes null when it is absent", async () => {
    const { doc, refusals } = await rebuildFixtures([
      { repository: "cortexkit/subconscious", tag: "subc-core-v0.17.20-rc.1", zips: [] },
      {
        repository: "cortexkit/aft",
        tag: "v1.0.0",
        zips: ["ck-aft-linux-x64.zip"],
        manifest: { requires_core: "0.17.20" },
      },
      {
        repository: "cortexkit/synapse",
        tag: "v1.0.0",
        zips: ["ck-synapse-linux-x64.zip"],
      },
    ]);

    expect(doc.components.aft.requires_core).toBe("0.17.20");
    expect(doc.components.synapse.requires_core).toBeNull();
    expect(refusals).toEqual([]);
  });

  it("refuses an above-core release and keeps its compatible previous entry", async () => {
    const core = { repository: "cortexkit/subconscious", tag: "subc-core-v0.24.99", zips: [] };
    const vault = {
      repository: "cortexkit/claustrum", tag: "v0.4.0", zips: ["ck-claustrum-linux-x64.zip"],
      manifest: { requires_core: "0.24.99" },
    };
    const previous = await rebuildFixtures([core, vault]);
    const { doc, refusals } = await rebuildFixtures([
      core,
      { ...vault, tag: "v0.5.0", manifest: { requires_core: "0.24.123" } },
    ]);

    expect(doc.components.claustrum).toEqual(previous.doc.components.claustrum);
    expect(refusals).toEqual([
      expect.objectContaining({
        component: "claustrum",
        tag: "v0.5.0",
        asset: "release-manifest.json",
        reason: "requires_core_above_index_core: requires_core 0.24.123, index core 0.24.99",
      }),
    ]);
  });

  it("recovers the newest compatible Claustrum when the previous index lacked it", async () => {
    const core = { repository: "cortexkit/subconscious", tag: "subc-core-v0.24.99", zips: [] };
    const vault = {
      repository: "cortexkit/claustrum", tag: "v0.4.0", zips: ["ck-claustrum-linux-x64.zip"],
      manifest: { requires_core: "0.24.99" },
    };
    const previous = await rebuildFixtures([core]);
    expect(previous.doc.components.claustrum).toBeUndefined();

    const { doc, refusals } = await rebuildFixtures([
      core,
      { ...vault, tag: "v0.6.0", draft: true },
      { ...vault, tag: "v0.5.0", manifest: { requires_core: "0.24.123" } },
      vault,
      { ...vault, tag: "v0.3.0" },
    ]);

    expect(doc.components.claustrum).toMatchObject({
      release: "v0.4.0", requires_core: "0.24.99",
      assets: { "linux-x64": { "ck-claustrum": { sha256: EMPTY_SHA256 } } },
    });
    expect(refusals).toEqual([
      expect.objectContaining({ tag: "v0.5.0", reason: expect.stringMatching(/^requires_core_above_index_core:/) }),
    ]);
  });

  it("keeps Claustrum absent when no release passes the floor and checksum checks", async () => {
    const vault = { repository: "cortexkit/claustrum", tag: "v0.4.0", zips: ["ck-claustrum-linux-x64.zip"] };
    const { doc, refusals } = await rebuildFixtures([
      { repository: "cortexkit/subconscious", tag: "subc-core-v0.24.99", zips: [] },
      { ...vault, tag: "v0.5.0", manifest: { requires_core: "0.24.123" } },
      { ...vault, manifest: { requires_core: "0.24.99" }, sidecarHash: ABC_SHA256 },
    ]);

    expect(doc.components.claustrum).toBeUndefined();
    expect(refusals).toEqual([
      expect.objectContaining({ tag: "v0.4.0", reason: "sha256_mismatch" }),
      expect.objectContaining({ tag: "v0.5.0", reason: expect.stringMatching(/^requires_core_above_index_core:/) }),
    ]);
  });

  it("skips withheld releases when searching past a refused mc release", async () => {
    const mc = { repository: "cortexkit/magic-context", zips: ["ck-mc-linux-x64.zip"] };
    const { doc, refusals } = await rebuildFixtures([
      { ...mc, tag: "ck-mc-alpha.11111111", createdAt: "2026-08-01T00:00:00Z" },
      { ...mc, tag: PREVIOUS_MC.release, createdAt: "2026-09-01T00:00:00Z" },
      { ...mc, tag: "ck-mc-alpha.22222222", createdAt: "2026-08-31T00:00:00Z" },
      { ...mc, tag: "ck-mc-alpha.33333333", createdAt: "2026-09-02T00:00:00Z", sidecarHash: ABC_SHA256 },
    ]);

    expect(doc.components.mc?.release).toBe("ck-mc-alpha.22222222");
    expect(refusals).toEqual([
      expect.objectContaining({ tag: "ck-mc-alpha.33333333", reason: "sha256_mismatch" }),
    ]);
  });

  it("stops after three eligible tags even when a fourth would pass", async () => {
    const vault = { repository: "cortexkit/claustrum", zips: [], manifest: { requires_core: "0.24.99" } };
    const { doc, refusals } = await rebuildFixtures([
      { repository: "cortexkit/subconscious", tag: "subc-core-v0.24.99", zips: [] },
      ...["v0.7.0", "v0.6.0", "v0.5.0"].map((tag) => ({
        ...vault, tag, manifest: { requires_core: "0.24.123" },
      })),
      { ...vault, tag: "v0.4.0" },
    ]);

    expect(doc.components.claustrum).toBeUndefined();
    expect(refusals.map(({ tag }) => tag)).toEqual(["v0.5.0", "v0.6.0", "v0.7.0"]);
  });

  it("omits a previous release when its floor exceeds the rebuilt core", async () => {
    const core = { repository: "cortexkit/subconscious", tag: "subc-core-v0.24.123", zips: [] };
    const aft = {
      repository: "cortexkit/aft", tag: "v1.0.0", zips: ["ck-aft-linux-x64.zip"],
      manifest: { requires_core: "0.24.123" },
    };
    const previous = await rebuildFixtures([core, aft]);
    expect(previous.doc.components.aft.release).toBe("v1.0.0");
    const { doc, refusals } = await rebuildFixtures([
      { ...core, tag: "subc-core-v0.24.99" },
      { ...aft, tag: "v1.1.0", manifest: { requires_core: "invalid" } },
    ]);

    expect(doc.components.aft).toBeUndefined();
    expect(refusals).toEqual([
      expect.objectContaining({
        component: "aft", tag: "v1.0.0",
        reason: "requires_core_above_index_core: requires_core 0.24.123, index core 0.24.99",
      }),
      expect.objectContaining({ component: "aft", tag: "v1.1.0", reason: "requires_core_malformed" }),
    ]);
  });

  it("refuses a module floor when there is no indexed core version", async () => {
    const { doc, refusals } = await rebuildFixtures([{
      repository: "cortexkit/aft", tag: "v1.0.0", zips: ["ck-aft-linux-x64.zip"],
      manifest: { requires_core: "0.24.123" },
    }]);

    expect(doc.components.aft).toBeUndefined();
    expect(refusals).toEqual([
      expect.objectContaining({
        component: "aft", tag: "v1.0.0",
        reason: "requires_core_unverifiable: requires_core 0.24.123, index core missing",
      }),
    ]);
  });

  it("refuses a malformed module requires_core by manifest name and reason", async () => {
    const { doc, refusals } = await rebuildFixtures([
      {
        repository: "cortexkit/aft",
        tag: "v1.0.0",
        zips: ["ck-aft-linux-x64.zip"],
        manifest: { requires_core: "v0.17.20" },
      },
    ]);

    expect(doc.components.aft).toBeUndefined();
    expect(refusals).toEqual([
      expect.objectContaining({
        component: "aft",
        tag: "v1.0.0",
        asset: "release-manifest.json",
        reason: "requires_core_malformed",
      }),
    ]);
  });

  it("signs each release's own min_version using SemVer precedence", async () => {
    const { doc, refusals, body, sig } = await rebuildFixtures([
      {
        repository: "cortexkit/subconscious", tag: "subc-core-v1.10.0", zips: [],
        manifest: { min_version: "1.9.0" },
      },
      {
        repository: "cortexkit/aft", tag: "v2.0.0-rc.10", zips: [],
        manifest: { min_version: "2.0.0-rc.9" },
      },
      {
        repository: "cortexkit/synapse", tag: "v3.0.0+a", zips: [],
        manifest: { min_version: "3.0.0+z" },
      },
      { repository: "cortexkit/insula", tag: "v4.0.0", zips: [] },
    ]);

    expect(doc.components.core.min_version).toBe("1.9.0");
    expect(doc.components.aft.min_version).toBe("2.0.0-rc.9");
    expect(doc.components.synapse.min_version).toBe("3.0.0+z");
    expect(doc.components.insula).not.toHaveProperty("min_version");
    expect(doc).not.toHaveProperty("floors");
    expect(refusals).toEqual([]);
    expect(await verifyIndex(TEST_ED25519_PKCS8_PEM, new TextEncoder().encode(body), sig)).toBe(true);
  });

  it.each([
    { layout: "no top-level key", manifest: { binaries: { "ck-aft": { min_version: "1.0.0" } } } },
    { layout: "no manifest", manifest: undefined },
  ])("does not inherit min_version when a later release has $layout", async ({ manifest }) => {
    const repository = "cortexkit/aft";
    const zips = ["ck-aft-linux-x64.zip"];
    const previous = await rebuildFixtures([{ repository, zips, tag: "v1.0.0", manifest: { min_version: "1.0.0" } }]);
    expect(previous.doc.components.aft.min_version).toBe("1.0.0");

    const { doc, refusals } = await rebuildFixtures([{ repository, zips, tag: "v2.0.0", manifest }]);
    expect(doc.components.aft.release).toBe("v2.0.0");
    expect(doc.components.aft).not.toHaveProperty("min_version");
    expect(refusals).toEqual([]);
  });

  it.each([
    { component: "aft", tag: "v1.9.0", floor: null, reason: "min_version_malformed" },
    { component: "aft", tag: "v1.9.0", floor: 1, reason: "min_version_malformed" },
    { component: "aft", tag: "v1.9.0", floor: "1.0.0-01", reason: "min_version_malformed" },
    { component: "aft", tag: "v1.9.0", floor: "1.0.0\n", reason: "min_version_malformed" },
    { component: "aft", tag: "v1.9.0", floor: "1.10.0", reason: "min_version_above_version" },
    { component: "aft", tag: "v1.0.0-rc.1", floor: "1.0.0", reason: "min_version_above_version" },
    { component: "mc", tag: "ck-mc-alpha.33445566", floor: "1.0.0", reason: "min_version_without_version" },
  ])("records $reason for $component $tag floor $floor and publishes the new release", async ({ component, tag, floor, reason }) => {
    const repository = component === "mc" ? "cortexkit/magic-context" : "cortexkit/aft";
    const previousTag = component === "mc" ? "ck-mc-alpha.22556677" : "v0.9.0";
    const zips = [`ck-${component}-linux-x64.zip`];
    await rebuildFixtures([{ repository, tag: previousTag, zips }]);
    const log = vi.spyOn(console, "error");

    const { doc, refusals } = await rebuildFixtures([{ repository, tag, zips, manifest: { min_version: floor } }]);
    expect(doc.components[component].release).toBe(tag);
    expect(doc.components[component]).not.toHaveProperty("min_version");
    expect(refusals).toEqual([
      expect.objectContaining({ component, tag, asset: "release-manifest.json", reason }),
    ]);
    expect(log).toHaveBeenCalledWith(`refusal component=${component} tag=${tag} asset=release-manifest.json reason=${reason}`);
  });

  it("preserves the republished last-known-good entry's own min_version when a replacement lacks a sidecar", async () => {
    const repository = "cortexkit/aft";
    const zips = ["ck-aft-linux-x64.zip"];
    const previous = await rebuildFixtures([{ repository, zips, tag: "v1.0.0", manifest: { min_version: "0.9.0" } }]);
    expect(previous.doc.components.aft.min_version).toBe("0.9.0");

    const tag = "v2.0.0";
    const result = await rebuild(testEnv(), fakeGitHub({
      capture: { apiAuth: [] },
      blobs: {},
      repos: { [repository]: [{
        tag_name: tag,
        draft: false,
        prerelease: false,
        created_at: "2026-04-03T00:00:00Z",
        published_at: "2026-04-03T00:00:00Z",
        assets: [zipAsset(repository, tag, zips[0], 0)],
      }] },
    }));
    expect(result).toEqual({ ok: true });
    const bundle = parseIndexBundle((await testEnv().RELEASE_INDEX.get(KV_BUNDLE))!);
    expect(JSON.parse(bundle!.body).components.aft).toEqual(previous.doc.components.aft);
  });

  it.each([
    ["the list of releases", (url: string) => url.includes("/repos/cortexkit/aft/releases")],
    ["a manifest", (url: string) => url.includes("/aft/") && url.endsWith("release-manifest.json")],
  ])("publishes the others and asks for another try when GitHub hangs at %s", async (_what, hangsAt) => {
    const aft = (tag: string) =>
      ({ repository: "cortexkit/aft", tag, zips: ["ck-aft-linux-x64.zip"], manifest: {} });
    const insula = (tag: string) => ({ repository: "cortexkit/insula", tag, zips: ["ck-insula-linux-x64.zip"] });
    await rebuildFixtures([aft("v1.0.0"), insula("v1.0.0")]);

    const { doc, refusals } = await rebuildFixtures([aft("v2.0.0"), aft("v1.0.0"), insula("v2.0.0")], {
      answerMs: 20,
      expectResult: { ok: false, error: "github_silent" },
      wrapFetch: (fetchFn) => (input, init) => hangsAt(new Request(input).url)
        ? new Promise((_resolve, reject) => {
          init?.signal?.addEventListener("abort", () => reject(init.signal?.reason));
        })
        : fetchFn(input, init),
    });

    expect(doc.components.insula.version).toBe("2.0.0");
    // Neither missing nor refused: nobody knows anything about the new release yet.
    expect(doc.components.aft.version).toBe("1.0.0");
    expect(refusals).toEqual([]);
  });

  it("copies valid stores into the signed index, and ignores core's stores", async () => {
    const stores = { "db/index.sqlite": 2_147_483_647, ["__proto__"]: 1 };
    const { doc, refusals } = await rebuildFixtures([
      { repository: "cortexkit/aft", tag: "v1.0.0", zips: ["ck-aft-linux-x64.zip"], manifest: { stores } },
      { repository: "cortexkit/subconscious", tag: "subc-core-v1.0.0", zips: ["ck-linux-x64.zip"], manifest: { stores: 0 } },
      { repository: "cortexkit/synapse", tag: "v1.0.0", zips: ["ck-synapse-linux-x64.zip"], manifest: { stores: {} } },
      { repository: "cortexkit/insula", tag: "v1.0.0", zips: ["ck-insula-linux-x64.zip"], manifest: { stores: null } },
      { repository: "cortexkit/claustrum", tag: "v1.0.0", zips: ["ck-claustrum-linux-x64.zip"] },
    ]);

    expect(doc.components.aft.stores).toEqual(stores);
    expect(doc.components.synapse.stores).toEqual({});
    for (const component of ["core", "insula", "claustrum"]) {
      expect(Object.hasOwn(doc.components[component], "stores")).toBe(false);
    }
    expect(refusals).toEqual([]);
  });

  it.each([
    ['non-object', '42'],
    ['array', '[]'],
    ['zero', '{"db":0}'],
    ['negative', '{"db":-1}'],
    ['fraction', '{"db":1.5}'],
    ['overflow', '{"db":2147483648}'],
    ['string format', '{"db":"1"}'],
    ['empty key', '{"":1}'],
    ['dot segment', '{"data/./db":1}'],
    ['parent segment', '{"data/../db":1}'],
    ['empty segment', '{"data//db":1}'],
    ['absolute', '{"/db":1}'],
    ['backslash', '{"data\\\\db":1}'],
    ['drive prefix', '{"C:db":1}'],
    ['duplicate key', '{"db":1,"db":2}'],
    ['escaped duplicate key', '{"db":1,"\\u0064b":2}'],
  ])("refuses malformed stores (%s) without refusing other components", async (_, raw) => {
    const { doc, refusals } = await rebuildFixtures([
      { repository: "cortexkit/aft", tag: "v1.0.0", zips: ["ck-aft-linux-x64.zip"], manifestJson: `{"stores":${raw}}` },
      { repository: "cortexkit/synapse", tag: "v1.0.0", zips: ["ck-synapse-linux-x64.zip"], manifest: { stores: { db: 1 } } },
    ]);
    expect(doc.components.aft).toBeUndefined();
    expect(doc.components.synapse.stores).toEqual({ db: 1 });
    expect(refusals).toEqual([
      expect.objectContaining({ component: "aft", asset: "release-manifest.json", reason: "stores_malformed" }),
    ]);
  });

  it("copies named formats, keeping them separate from stores", async () => {
    const formats = { "agent-grants": 1, "7.state_v2": 2_147_483_647, ["a".repeat(64)]: 2 };
    const stores = { "db/state.sqlite": 3 };
    const { doc, refusals } = await rebuildFixtures([
      { repository: "cortexkit/aft", tag: "v1.0.0", zips: ["ck-aft-linux-x64.zip"], manifest: { formats, stores } },
      { repository: "cortexkit/subconscious", tag: "subc-core-v1.0.0", zips: ["ck-linux-x64.zip"], manifest: { formats: 0 } },
      { repository: "cortexkit/synapse", tag: "v1.0.0", zips: ["ck-synapse-linux-x64.zip"], manifest: { formats: {} } },
      { repository: "cortexkit/insula", tag: "v1.0.0", zips: ["ck-insula-linux-x64.zip"], manifest: { formats: null } },
      { repository: "cortexkit/claustrum", tag: "v1.0.0", zips: ["ck-claustrum-linux-x64.zip"] },
    ]);
    expect(doc.components.aft.formats).toEqual(formats);
    expect(doc.components.aft.stores).toEqual(stores);
    expect(doc.components.synapse.formats).toEqual({});
    for (const component of ["core", "insula", "claustrum"]) {
      expect(Object.hasOwn(doc.components[component], "formats")).toBe(false);
    }
    expect(refusals).toEqual([]);
  });

  it.each([
    ["non-object", '"grants"'],
    ["array", "[]"],
    ["empty name", '{"":1}'],
    ["too long", `{"${"a".repeat(65)}":1}`],
    ["punctuation first", '{"-grants":1}'],
    ["uppercase", '{"Grants":1}'],
    ["non-ASCII", '{"gréants":1}'],
    ["path", '{"data/grants":1}'],
    ["trailing newline", '{"grants\\n":1}'],
    ["zero", '{"grants":0}'],
    ["negative", '{"grants":-1}'],
    ["fraction", '{"grants":1.5}'],
    ["overflow", '{"grants":2147483648}'],
    ["numeric string", '{"grants":"1"}'],
    ["duplicate", '{"grants":1,"grants":2}'],
    ["escaped duplicate", '{"grants":1,"\\u0067rants":2}'],
    ["store overlap", '{"db":1}'],
  ])("refuses malformed formats (%s) without refusing other components", async (_, raw) => {
    const { doc, refusals } = await rebuildFixtures([
      { repository: "cortexkit/aft", tag: "v1.0.0", zips: ["ck-aft-linux-x64.zip"], manifestJson: `{"stores":{"\\u0064b":2},"formats":${raw}}` },
      { repository: "cortexkit/synapse", tag: "v1.0.0", zips: ["ck-synapse-linux-x64.zip"], manifest: { formats: { grants: 1 } } },
    ]);
    expect(doc.components.aft).toBeUndefined();
    expect(doc.components.synapse.formats).toEqual({ grants: 1 });
    expect(refusals).toEqual([
      expect.objectContaining({ component: "aft", asset: "release-manifest.json", reason: "formats_malformed" }),
    ]);
  });

  it("copies how a module is brought back from a backup, with members that it doesn't know", async () => {
    const restore = {
      how: "command", how_joined: "running", after: ["entorhinal"], replaces: "entries", copies: true,
      aside: ["agent-data", "a/b.json"], entries: { "example/local-history": "this_computer" },
      secrets: ["example-service.", "oauth-"], keep_settings: ["/port", "/a~1b/c"], later: { any: [1] },
    };
    const { doc, refusals } = await rebuildFixtures([
      { repository: "cortexkit/aft", tag: "v1.0.0", zips: ["ck-aft-linux-x64.zip"], manifest: { restore } },
      { repository: "cortexkit/subconscious", tag: "subc-core-v1.0.0", zips: ["ck-linux-x64.zip"], manifest: { restore: 0 } },
      { repository: "cortexkit/synapse", tag: "v1.0.0", zips: ["ck-synapse-linux-x64.zip"], manifest: { restore: { how: "nothing" } } },
      { repository: "cortexkit/insula", tag: "v1.0.0", zips: ["ck-insula-linux-x64.zip"], manifest: { restore: null } },
    ]);
    expect(doc.components.aft.restore).toEqual(restore);
    expect(doc.components.synapse.restore).toEqual({ how: "nothing" });
    for (const component of ["core", "insula"]) {
      expect(Object.hasOwn(doc.components[component], "restore")).toBe(false);
    }
    expect(refusals).toEqual([]);
  });

  it.each([
    ["no mode", {}],
    ["unknown mode", { how: "script" }],
    ["unknown joined mode", { how: "copy", how_joined: "later" }],
    ["unknown replaces", { how: "copy", replaces: "all" }],
    ["itself in after", { how: "copy", after: ["aft"] }],
    ["a path in after", { how: "copy", after: ["../aft"] }],
    ["too many in after", { how: "copy", after: Array.from({ length: 33 }, (_, i) => `m${i}`) }],
    ["the same twice", { how: "copy", after: ["a", "a"] }],
    ["aside without entries", { how: "copy", aside: ["agent-data"] }],
    ["aside outside the folder", { how: "copy", replaces: "entries", aside: ["../other"] }],
    ["absolute aside", { how: "copy", replaces: "entries", aside: ["/etc"] }],
    ["a prefix with an open end", { how: "command", secrets: ["slack"] }],
    ["a prefix of nothing", { how: "command", secrets: ["."] }],
    ["a long prefix", { how: "command", secrets: ["a".repeat(128) + "."] }],
    ["a prefix with a line break", { how: "command", secrets: ["slack.\n"] }],
    ["a pointer without a slash", { how: "copy", keep_settings: ["port"] }],
    ["a pointer with a bad escape", { how: "copy", keep_settings: ["/a~2"] }],
    ["an unknown place", { how: "copy", entries: { history: "every_computer" } }],
    ["too large", { how: "copy", note: "x".repeat(33_000) }],
    ["not an object", ["copy"]],
  ])("leaves out a malformed restore declaration (%s) and keeps the release", async (_, restore) => {
    const { doc, refusals } = await rebuildFixtures([
      { repository: "cortexkit/aft", tag: "v1.0.0", zips: ["ck-aft-linux-x64.zip"], manifest: { restore } },
    ]);
    expect(doc.components.aft.version).toBe("1.0.0");
    expect(Object.hasOwn(doc.components.aft, "restore")).toBe(false);
    expect(refusals).toEqual([
      expect.objectContaining({ component: "aft", asset: "release-manifest.json", reason: "restore_malformed" }),
    ]);
  });

  it.each([
    ["number", '{"ck-aft":{"reports":42}}'],
    ["object", '{"ck-aft":{"reports":{}}}'],
    ["another program's", '{"ck-aft":{"reports":"ck-aft 2.0.0"},"other":{"reports":false}}'],
    ["no object for the program", '{"ck-aft":"ck-aft 2.0.0"}'],
    ["array", "[]"],
  ])("a release whose programs report no text (%s) gives way to the one before it", async (_, raw) => {
    const zips = ["ck-aft-linux-x64.zip"];
    const { doc, refusals } = await rebuildFixtures([
      { repository: "cortexkit/aft", tag: "v2.0.0", zips, manifestJson: `{"binaries":${raw}}` },
      { repository: "cortexkit/aft", tag: "v1.0.0", zips, manifest: { binaries: { "ck-aft": { reports: null } } } },
      { repository: "cortexkit/synapse", tag: "v1.0.0", zips: ["ck-synapse-linux-x64.zip"] },
    ]);
    expect(doc.components.aft).toMatchObject({ release: "v1.0.0", assets: { "linux-x64": { "ck-aft": { reports: null } } } });
    expect(doc.components.synapse.release).toBe("v1.0.0");
    expect(refusals).toEqual([
      expect.objectContaining({ component: "aft", tag: "v2.0.0", asset: "release-manifest.json", reason: "binaries_malformed" }),
    ]);
  });

  it("makes the next list while the public one is held, and publishes it in one run afterwards", async () => {
    const storage = new MemoryStorage();
    const repository = "cortexkit/aft";
    const zips = ["ck-aft-darwin-arm64.zip", "ck-aft-linux-x64.zip"];
    const body = new TextEncoder().encode(ABC);
    const old = { repository, tag: "v0.9.0", zips: [] };
    const released = { repository, tag: "v1.0.0", zips, zipBodies: Object.fromEntries(zips.map((zip) => [zip, body])) };
    const list = async (e: Env, name: string) => worker.fetch(new Request(`https://cortexkit.io/releases/v1/${name}`), e);
    const holding: Env = { ...testEnv(), HOLD_LIST: "1" };
    const before = await rebuildFixtures([old], { storage });

    // One archive per run, as for a large release.
    const published: number[] = [];
    for (const continuation of [true, undefined]) {
      const held = await rebuildFixtures([released], {
        storage, held: true, maxNewArchiveBytes: ABC.length, onPublished: (at) => published.push(at),
      });
      expect(held.result).toEqual(continuation ? { ok: true, continuation } : { ok: true });
      expect(held.body).toBe(before.body);
    }
    expect(published).toEqual([]);
    expect(await (await list(holding, "index.json")).text()).toBe(before.body);

    const next = await list(holding, "next/index.json");
    const signed = await next.text();
    expect(JSON.parse(signed).components.aft.release).toBe("v1.0.0");
    const signature = await (await list(holding, "next/index.json.sig")).text();
    expect(signature).toBe(next.headers.get("X-CortexKit-Signature-Ed25519"));
    expect(await verifyIndex(testEnv().RELEASE_INDEX_SIGNING_KEY, new TextEncoder().encode(signed), signature)).toBe(true);

    expect((await list(testEnv(), "next/index.json")).status).toBe(404);
    const capture: FakeGitHubCapture = { apiAuth: [], downloads: [] };
    const lifted = await rebuildFixtures([released], { storage, capture, maxNewArchiveBytes: ABC.length });
    expect(lifted.result).toEqual({ ok: true });
    expect(lifted.doc.components).toEqual(JSON.parse(signed).components);
    expect(capture.downloads?.filter((d) => d.url.endsWith(".zip"))).toEqual([]);
  });

  it("keeps what the next list names while a newer release is still being checked", async () => {
    const storage = new MemoryStorage();
    const repository = "cortexkit/aft";
    const zips = ["ck-aft-darwin-arm64.zip", "ck-aft-linux-x64.zip"];
    const body = new TextEncoder().encode(ABC);
    const release = (tag: string, zips: string[]) =>
      ({ repository, tag, zips, zipBodies: Object.fromEntries(zips.map((zip) => [zip, body])) });
    const holding: Env = { ...testEnv(), HOLD_LIST: "1" };
    const named = async () => {
      const listed = await worker.fetch(new Request("https://cortexkit.io/releases/v1/next/index.json"), holding);
      return JSON.parse(await listed.text()).components.aft.release;
    };
    await rebuildFixtures([release("v0.9.0", [])], { storage });
    await rebuildFixtures([release("v1.0.0", [])], { storage, held: true });
    expect(await named()).toBe("v1.0.0");

    const seen: string[] = [];
    for (const continuation of [true, undefined]) {
      const run = await rebuildFixtures([release("v1.1.0", zips)], { storage, held: true, maxNewArchiveBytes: ABC.length });
      expect(run.result).toEqual(continuation ? { ok: true, continuation } : { ok: true });
      seen.push(await named());
    }
    expect(seen).toEqual(["v1.0.0", "v1.1.0"]);

    // A next list from before the last public one doesn't bring its older versions back.
    await rebuildFixtures([release("v1.2.0", [])], { storage });
    await rebuildFixtures([release("v1.3.0", zips)], { storage, held: true, maxNewArchiveBytes: ABC.length });
    expect(await named()).toBe("v1.2.0");
  });

  it("names a release that waits only in the next list, and stops at a list of them that it can't read", async () => {
    const repository = "cortexkit/aft";
    const releases = [
      { repository, tag: "v1.1.0", zips: [] },
      { repository, tag: "v1.0.0", zips: [] },
    ];
    const nextOnly = "aft=v1.1.0";
    const waiting = await rebuildFixtures(releases, { nextOnly });
    expect(waiting.doc.components.aft?.release).toBe("v1.0.0");

    const next = await rebuildFixtures(releases, { nextOnly, held: true });
    expect(next.body).toBe(waiting.body);
    const listed = await worker.fetch(
      new Request("https://cortexkit.io/releases/v1/next/index.json"), { ...testEnv(), HOLD_LIST: "1" });
    expect(JSON.parse(await listed.text()).components.aft.release).toBe("v1.1.0");

    for (const wrong of ["aft:v1.1.0", "nothing=v1.1.0", "aft=", "aft=v1.1.0=x"]) {
      const { body } = await rebuildFixtures(releases, {
        nextOnly: wrong, expectResult: { ok: false, error: "next_only_invalid" },
      });
      expect(body).toBe(waiting.body);
    }
    expect((await rebuildFixtures(releases)).doc.components.aft?.release).toBe("v1.1.0");
  });

  it("serves 503 index_inconsistent when the bundle signature does not verify the body", async () => {
    const e = testEnv();
    const body = canonicalize({ schema: 1, channel: "alpha", generated_at_ms: 1, components: {} });
    await e.RELEASE_INDEX.put(KV_BUNDLE, canonicalize({ body, sig: "not-a-signature" }));
    const res = await worker.fetch(new Request("https://cortexkit.io/releases/v1/index.json"), e);
    expect(res.status).toBe(503);
    expect(res.headers.get("content-type")).toBe("application/json");
    const text = await res.text();
    expect(text).toBe('{"error":"index_inconsistent"}');
    expect(text).not.toBe(body);
  });
});
