import { env } from "cloudflare:workers";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { Env } from "../src/env";
import { canonicalize } from "../src/canonicalize";
import { sha256Hex } from "../src/assets";
import { COMPONENTS, type ComponentEntry } from "../src/components";
import { resetInstallationTokenCache, type GitHubRelease } from "../src/github";
import { KV_BUNDLE, KV_REFUSALS, parseIndexBundle, rebuild, type Refusal } from "../src/rebuild";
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
  return env as unknown as Env;
}

interface ReleaseFixture {
  repository: string;
  tag: string;
  zips: string[];
  zipBodies?: Record<string, Uint8Array<ArrayBuffer>>;
  sidecarHash?: string;
  draft?: boolean;
  manifest?: unknown;
  manifestJson?: string;
  createdAt?: string;
}

async function rebuildFixtures(fixtures: ReleaseFixture[]) {
  const e = testEnv();
  const blobs: Record<string, string | Uint8Array<ArrayBuffer>> = {};
  const repos: Record<string, GitHubRelease[]> = {};
  for (const fixture of fixtures) {
    const assets = [];
    for (const zipName of fixture.zips) {
      const sidecarName = `${zipName}.sha256`;
      const body = fixture.zipBodies?.[zipName];
      const hash = body ? await sha256Hex(body) : EMPTY_SHA256;
      blobs[downloadUrl(fixture.repository, fixture.tag, zipName)] = body ?? "";
      blobs[downloadUrl(fixture.repository, fixture.tag, sidecarName)] = `${fixture.sidecarHash ?? hash}  ${zipName}\n`;
      assets.push(
        zipAsset(fixture.repository, fixture.tag, zipName, body?.byteLength ?? 0),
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
        assets,
      },
    );
  }
  const result = await rebuild(
    e,
    fakeGitHub({ capture: { apiAuth: [] }, blobs, repos }),
  );
  expect(result).toEqual({ ok: true });
  const bundle = parseIndexBundle((await e.RELEASE_INDEX.get(KV_BUNDLE))!);
  const doc = JSON.parse(bundle!.body) as { components: Record<string, ComponentEntry> };
  const refusals = JSON.parse((await e.RELEASE_INDEX.get(KV_REFUSALS)) ?? "[]") as Refusal[];
  return { doc, refusals, body: bundle!.body, sig: bundle!.sig };
}

describe("rebuild", () => {
  afterEach(() => vi.restoreAllMocks());

  beforeEach(async () => {
    resetInstallationTokenCache();
    const kv = testEnv().RELEASE_INDEX;
    await kv.delete(KV_BUNDLE);
    await kv.delete(KV_REFUSALS);
    await kv.delete("index.json");
    await kv.delete("index.json.sig");
  });

  it("indexes Account's five release archives and requires_core without stores", async () => {
    const repository = "cortexkit/cortexkit-account";
    const targets = ["darwin-arm64", "linux-x64", "linux-arm64", "windows-x64", "windows-arm64"];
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

  it.skipIf(!COMPONENTS.some(({ id }) => id === "alfonso-desktop"))(
    "indexes the newest non-draft Alfonso Desktop release without version probes",
    async () => {
      const repository = "cortexkit/alfonso-desktop";
      const tag = "v1.2.3";
      const targets = ["linux-x64", "linux-arm64"];
      const zips = targets.map((target) => `alfonso-desktop-${target}.zip`);
      const { doc, refusals } = await rebuildFixtures([
        { repository, tag: "v1.2.4", zips: [], draft: true, createdAt: "2026-05-01T00:00:00Z" },
        {
          repository, tag, zips,
          zipBodies: Object.fromEntries(zips.map((zip) => [zip, zipFixture([
            { name: "alfonso-desktop" }, { name: "alfonso-desktop-page-view", contents: "xyz" },
          ])])),
          manifest: { binaries: { "alfonso-desktop": { reports: "must not run the app" } } },
        },
        { repository, tag: "v1.2.2", zips: [], createdAt: "2026-03-01T00:00:00Z" },
      ]);

      expect(refusals).toEqual([]);
      const app = doc.components["alfonso-desktop"];
      expect(app).toMatchObject({ repository, release: tag, version: "1.2.3", train: null });
      expect(Object.keys(app.assets).sort()).toEqual([...targets].sort());
      for (const target of targets) {
        expect(app.assets[target]["alfonso-desktop"]).toMatchObject({ reports: null, executable_sha256: ABC_SHA256 });
      }
    },
  );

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
