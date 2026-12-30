import { env } from "cloudflare:workers";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { sha256Hex } from "../src/assets";
import type { ComponentEntry, ComponentSpec } from "../src/components";
import type { Env, FetchFn } from "../src/env";
import { resetInstallationTokenCache } from "../src/github";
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
  return { result, listed };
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

  it("keeps the validated changelog bytes and uses the archive address switch and fallback", async () => {
    const name = "CHANGELOG.md";
    const body = "## 1.0.0\n- A repair.\n";
    const bytes = new TextEncoder().encode(body);
    const sha256 = await sha256Hex(bytes);
    const source = downloadUrl(REPOSITORY, TAG, name);
    const own = `https://cortexkit.io/releases/v1/files/${sha256}/${name}`;
    const github = fakeGitHub({ capture: { apiAuth: [] }, blobs: { [source]: body }, repos: {
      [REPOSITORY]: [{ tag_name: TAG, draft: false, prerelease: false,
        created_at: "2026-04-01T00:00:00Z", published_at: "2026-04-02T00:00:00Z",
        assets: [zipAsset(REPOSITORY, TAG, name, bytes.length)] }],
    } });
    const storage = memory();
    const notes = async () => JSON.parse(parseIndexBundle((await base.RELEASE_INDEX.get(KV_BUNDLE))!)!.body)
      .components.core.changelog;
    await run(github, { storage }, { ...base, LIST_OWN_FILES: "0" });
    expect(await notes()).toEqual({ url: source, sha256, bytes: bytes.length });
    expect(await stored()).toEqual([`${sha256}/${name}`]);
    await run(github, { storage });
    expect(await notes()).toEqual({ url: own, source_url: source, sha256, bytes: bytes.length });
    const response = await get(own);
    expect(response.headers.get("content-type")).toBe("text/plain; charset=utf-8");
    expect(await response.text()).toBe(body);
    await base.RELEASE_FILES!.delete(`${sha256}/${name}`);
    const redirect = await get(own);
    expect([redirect.status, redirect.headers.get("location")]).toEqual([302, source]);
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
