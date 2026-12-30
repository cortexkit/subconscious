import { env } from "cloudflare:workers";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { sha256Hex } from "../src/assets";
import { canonicalize } from "../src/canonicalize";
import type { ComponentEntry, ComponentSpec } from "../src/components";
import type { Env, FetchFn } from "../src/env";
import { resetInstallationTokenCache, type GitHubRelease } from "../src/github";
import { KV_BUNDLE, KV_NEXT_BUNDLE, parseIndexBundle, rebuild, type RebuildOptions, type RebuildStorage } from "../src/rebuild";
import worker from "../src/worker";
import { downloadUrl, fakeGitHub, zipAsset } from "./fake-github";
import { zipFixture } from "./zip-fixture";

const REPOSITORY = "cortexkit/subconscious";
const TAG = "subc-core-v1.0.0";
const DAY = 24 * 60 * 60 * 1000;
const components = [{ id: "core", repository: REPOSITORY }] as unknown as readonly ComponentSpec[];

function memory(): RebuildStorage {
  const values = new Map<string, unknown>();
  return {
    get: async (key) => structuredClone(values.get(key)),
    put: async (key, value) => void values.set(key, structuredClone(value)),
  };
}

const PUBLISHED = "2026-04-02T00:00:00Z";

function fromBodies(...releases: [tag: string, body: string][]) {
  return fakeGitHub({ capture: { apiAuth: [] }, blobs: {}, repos: {
    [REPOSITORY]: releases.map(([tag_name, body]): GitHubRelease => ({
      tag_name, body, draft: false, prerelease: false,
      created_at: "2026-04-01T00:00:00Z", published_at: PUBLISHED, assets: [],
    })),
  } });
}

async function release(names: string[], tag = TAG) {
  const blobs: Record<string, string | Uint8Array<ArrayBuffer>> = {};
  const files: Record<string, { bytes: Uint8Array<ArrayBuffer>; sha256: string; source: string; own: string }> = {};
  const assets = [];
  for (const name of names) {
    const bytes = zipFixture([{ name: "ck" }], `${tag} ${name}`);
    const sha256 = await sha256Hex(bytes);
    const source = downloadUrl(REPOSITORY, tag, name);
    blobs[source] = bytes;
    blobs[`${source}.sha256`] = `${sha256}  ${name}\n`;
    files[name] = { bytes, sha256, source, own: `https://cortexkit.io/releases/v1/files/${sha256}/${name}` };
    assets.push(zipAsset(REPOSITORY, tag, name, bytes.byteLength), zipAsset(REPOSITORY, tag, `${name}.sha256`, 80));
  }
  const entry = {
    tag_name: tag, draft: false, prerelease: false,
    created_at: "2026-04-01T00:00:00Z", published_at: "2026-04-02T00:00:00Z", assets,
  };
  return { files, github: fakeGitHub({ capture: { apiAuth: [] }, blobs, repos: { [REPOSITORY]: [entry] } }) };
}

const base = env as unknown as Env;
const listing: Env = { ...base, LIST_OWN_FILES: "1" };

async function run(github: FetchFn, options: RebuildOptions, e = listing) {
  const result = await rebuild(e, github, undefined, { components, ...options });
  const key = e.HOLD_LIST === "1" ? KV_NEXT_BUNDLE : KV_BUNDLE;
  const doc = JSON.parse(parseIndexBundle((await base.RELEASE_INDEX.get(key))!)!.body) as {
    components: Record<string, ComponentEntry>;
  };
  const listed = Object.fromEntries(Object.values(doc.components.core.assets).flatMap((platform) =>
    Object.values(platform).map((asset) => [asset.sha256, asset])));
  return { result, listed, entry: doc.components.core };
}

const get = (url: string, init?: RequestInit) => worker.fetch(new Request(url, init), listing);
const stored = async () => (await base.RELEASE_FILES!.list()).objects.map((object) => object.key).sort();

describe("our own copies of the archives", () => {
  beforeEach(async () => {
    vi.restoreAllMocks();
    resetInstallationTokenCache();
    for (const key of [KV_BUNDLE, KV_NEXT_BUNDLE]) await base.RELEASE_INDEX.delete(key);
    for (const key of await stored()) await base.RELEASE_FILES!.delete(key);
  });

  it("copies an archive, names it with GitHub's address beside it, and serves its bytes", async () => {
    const name = "ck-linux-x64.zip";
    const { files, github } = await release([name]);
    const file = files[name];
    const { result, listed } = await run(github, { storage: memory() });
    expect(result).toEqual({ ok: true });
    expect(listed[file.sha256]).toMatchObject({ url: file.own, source_url: file.source, sha256: file.sha256 });

    const whole = await get(file.own);
    expect(whole.status).toBe(200);
    expect(new Uint8Array(await whole.arrayBuffer())).toEqual(file.bytes);
    expect(whole.headers.get("content-length")).toBe(String(file.bytes.byteLength));
    expect(whole.headers.get("cache-control")).toContain("immutable");

    const rest = await get(file.own, { headers: { range: "bytes=5-" } });
    expect(rest.status).toBe(206);
    expect(rest.headers.get("content-range")).toBe(`bytes 5-${file.bytes.byteLength - 1}/${file.bytes.byteLength}`);
    expect(new Uint8Array(await rest.arrayBuffer())).toEqual(file.bytes.slice(5));

    const head = await get(file.own, { method: "HEAD" });
    expect([head.status, head.headers.get("content-length")]).toEqual([200, String(file.bytes.byteLength)]);
    const known = await get(file.own, { headers: { "if-none-match": whole.headers.get("etag")! } });
    expect(known.status).toBe(304);
    expect((await get(file.own, { method: "POST" })).status).toBe(405);
  });

  it("copies but still names GitHub until the switch is on", async () => {
    const name = "ck-linux-x64.zip";
    const { files, github } = await release([name]);
    const storage = memory();
    const { listed } = await run(github, { storage }, { ...base, LIST_OWN_FILES: "0" });
    expect(listed[files[name].sha256].url).toBe(files[name].source);
    expect(listed[files[name].sha256]).not.toHaveProperty("source_url");
    expect(await stored()).toEqual([`${files[name].sha256}/${name}`]);
    const second = await run(github, { storage });
    expect(second.listed[files[name].sha256].url).toBe(files[name].own);
  });

  it("stores and serves canonical notes once per digest, without a GitHub fallback", async () => {
    const markdown = "### Fixed\n\n- **Preserve** [links](https://example.test).";
    const body = canonicalize({ schema: 1, component: "core", versions: [
      { version: "1.0.0", published_at: PUBLISHED, notes: markdown },
      { version: "0.9.9", published_at: PUBLISHED, notes: "- Earlier repair." },
    ] });
    const github = fromBodies([TAG, `# Release title\n\n## What's new\n\n${markdown}\n\n## Checksums`],
      ["subc-core-v0.9.9", "- Earlier repair."]);
    const bytes = new TextEncoder().encode(body);
    const sha256 = await sha256Hex(bytes);
    const key = `${sha256}/notes.json`;
    const own = `https://cortexkit.io/releases/v1/files/${key}`;
    const storage = memory();
    const put = vi.fn(base.RELEASE_FILES!.put.bind(base.RELEASE_FILES!));
    const withPut = { ...listing, RELEASE_FILES: { put } as unknown as R2Bucket };
    expect((await run(github, { storage }, { ...withPut, LIST_OWN_FILES: "0" })).entry.changelog).toBeUndefined();
    expect((await run(github, {}, withPut)).entry.changelog).toBeUndefined();
    expect(put).not.toHaveBeenCalled();
    const expected = { url: own, sha256, bytes: bytes.length };
    expect((await run(github, { storage }, withPut)).entry.changelog).toEqual(expected);
    expect((await run(github, { storage }, withPut)).entry.changelog).toEqual(expected);
    expect(put).toHaveBeenCalledTimes(1);
    expect(await stored()).toEqual([key]);
    const response = await get(own);
    expect(response.headers.get("content-type")).toBe("application/json");
    expect(await response.text()).toBe(body);
    await base.RELEASE_FILES!.delete(key);
    const missing = await get(own);
    expect([missing.status, missing.headers.get("location")]).toEqual([404, null]);
  });

  it("keeps notes on a failed store only for the same release, including a held list", async () => {
    const storage = memory();
    const publicEntry = (await run(fromBodies([TAG, "- Public fix."]), { storage })).entry;
    const held = { ...listing, HOLD_LIST: "1" };
    const tag = "subc-core-v1.0.1";
    const first = (await run(fromBodies([tag, "- Pending fix."]), { storage }, held)).entry;
    expect(first.changelog).toBeDefined();
    expect(first.changelog).not.toEqual(publicEntry.changelog);
    const put = vi.fn(async () => { throw new Error("object store offline"); });
    const failing = { ...held, RELEASE_FILES: { put } as unknown as R2Bucket };
    const stale = await run(fromBodies([tag, "- Edited pending fix."]), { storage }, failing);
    expect(stale.result).toEqual({ ok: true });
    expect(stale.entry.changelog).toEqual(first.changelog);
    const laterTag = "subc-core-v1.0.2";
    const later = await run(fromBodies([laterTag, "- Later fix."]), { storage }, failing);
    expect(later.result).toEqual({ ok: true });
    expect(later.entry.release).toBe(laterTag);
    expect(later.entry.changelog).toBeUndefined();
    expect(put).toHaveBeenCalledTimes(2);
    const publicList = JSON.parse(parseIndexBundle((await base.RELEASE_INDEX.get(KV_BUNDLE))!)!.body);
    expect(publicList.components.core).toEqual(publicEntry);
  });

  it("publishes at once with GitHub's address when a copy has to wait, and copies in the next run", async () => {
    const names = ["ck-darwin-arm64.zip", "ck-linux-arm64.zip", "ck-linux-x64.zip"];
    const { files, github } = await release(names);
    const storage = memory();
    const urls = async (options: RebuildOptions) => {
      const { result, listed } = await run(github, { storage, ...options });
      return { result, own: names.filter((name) => listed[files[name].sha256].url === files[name].own).length };
    };
    // Reads all three archives without room for a copy, except what the first download is always allowed.
    await run(github, { storage }, { ...base, RELEASE_FILES: undefined });
    for (const own of [1, 2]) {
      expect(await urls({ maxNewArchiveBytes: 1 })).toEqual({ result: { ok: true, continuation: true }, own });
    }
    expect(await urls({ maxNewArchiveBytes: 1 })).toEqual({ result: { ok: true }, own: 3 });
  });

  it("checks a new release before it copies an older file", async () => {
    const names = ["ck-darwin-arm64.zip", "ck-linux-x64.zip"];
    const { github } = await release(names);
    // One archive was read, the other one waits, and the copies wait for both.
    expect(await rebuild(listing, github, undefined, { components, storage: memory(), maxNewArchiveBytes: 1 }))
      .toEqual({ ok: true, continuation: true });
    expect(await stored()).toEqual([]);
  });

  it("keeps GitHub's address and the release when a file can't be copied", async () => {
    const name = "ck-linux-x64.zip";
    const { files, github } = await release([name]);
    const broken = { put: async () => { throw new Error("storage is away"); }, delete: async () => {} } as unknown as R2Bucket;
    vi.spyOn(console, "error").mockImplementation(() => {});
    const { result, listed } = await run(github, { storage: memory() }, { ...listing, RELEASE_FILES: broken });
    expect(result).toEqual({ ok: true });
    expect(listed[files[name].sha256].url).toBe(files[name].source);
  });

  it("stores nothing when GitHub's second answer has other bytes", async () => {
    const name = "ck-linux-x64.zip";
    const { files, github } = await release([name]);
    const storage = memory();
    await run(github, { storage }, { ...base, RELEASE_FILES: undefined });
    vi.spyOn(console, "error").mockImplementation(() => {});
    const other: FetchFn = async (input, init) => {
      const url = input instanceof Request ? input.url : String(input);
      if (url !== files[name].source) return github(input, init);
      return new Response(new Uint8Array(files[name].bytes.byteLength));
    };
    const { listed } = await run(other, { storage });
    expect(listed[files[name].sha256].url).toBe(files[name].source);
    expect(await stored()).toEqual([]);
  });

  it("leads to GitHub for a listed file whose copy is gone, and to nothing else", async () => {
    const name = "ck-linux-x64.zip";
    const { files, github } = await release([name]);
    const file = files[name];
    await run(github, { storage: memory() });
    await base.RELEASE_FILES!.delete(`${file.sha256}/${name}`);
    const answer = await get(file.own);
    expect([answer.status, answer.headers.get("location")]).toEqual([302, file.source]);
    for (const path of [
      `${"0".repeat(64)}/${name}`,
      `${file.sha256}/ck-windows-x64.zip`,
      `${file.sha256}/..%2f${name}`,
      file.sha256,
      "",
    ]) {
      expect((await get(`https://cortexkit.io/releases/v1/files/${path}`)).status, path).toBe(404);
    }
  });

  it("deletes a copy 45 days after a list last named it, also when only the held list moved on", async () => {
    const name = "ck-linux-x64.zip";
    const old = await release([name]);
    const next = await release([name], "subc-core-v1.0.1");
    const storage = memory();
    const at = (days: number) => ({ storage, now: () => 1_000_000 * DAY + days * DAY });
    await run(old.github, at(0));
    // The public list still names the old file while the next one is held.
    await run(next.github, at(50), { ...listing, HOLD_LIST: "1" });
    expect(await stored()).toHaveLength(2);
    await run(next.github, at(51));
    await run(next.github, at(95));
    expect(await stored()).toHaveLength(2);
    await run(next.github, at(97));
    expect(await stored()).toEqual([`${next.files[name].sha256}/${name}`]);
  });
});
