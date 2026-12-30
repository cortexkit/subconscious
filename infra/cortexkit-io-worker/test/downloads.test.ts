import { env } from "cloudflare:workers";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { sha256Hex } from "../src/assets";
import { COMPONENTS } from "../src/components";
import type { Env } from "../src/env";
import { resetInstallationTokenCache, type GitHubRelease } from "../src/github";
import { KV_BUNDLE, KV_NEXT_BUNDLE, parseIndexBundle, rebuild, type RebuildOptions, type RebuildStorage } from "../src/rebuild";
import worker from "../src/worker";
import { downloadUrl, fakeGitHub, zipAsset, type FakeGitHubCapture } from "./fake-github";
import { zipFixture } from "./zip-fixture";

const REPO = "cortexkit/alfonso-desktop";
const APP = "alfonso-desktop-linux-x64.zip";
const NAME = "alfonso-setup-linux-x64.zip";
const DAY = 24 * 60 * 60 * 1000;
const components = COMPONENTS.filter((component) => component.repository === REPO);
const base: Env = { ...env as unknown as Env, LIST_OWN_FILES: "1" };
const bucket = base.RELEASE_FILES!;

function memory(): RebuildStorage {
  const values = new Map<string, unknown>();
  return {
    get: async (key) => structuredClone(values.get(key)),
    put: async (key, value) => void values.set(key, structuredClone(value)),
  };
}

async function release(tag = "v1.0.0", names = [NAME]) {
  const blobs: Record<string, string | Uint8Array<ArrayBuffer>> = {};
  const files: Record<string, { bytes: Uint8Array<ArrayBuffer>; sha256: string; source: string; key: string }> = {};
  const assets = [];
  for (const name of [APP, ...names]) {
    const bytes = zipFixture([{ name: name === APP ? "alfonso-desktop" : "alfonso-setup" }], `${tag} ${name}`);
    const sha256 = await sha256Hex(bytes);
    const source = downloadUrl(REPO, tag, name);
    const sidecar = `${sha256}  ${name}\n`;
    blobs[source] = bytes;
    blobs[`${source}.sha256`] = sidecar;
    files[name] = { bytes, sha256, source, key: `${sha256}/${name}` };
    assets.push(zipAsset(REPO, tag, name, bytes.byteLength), zipAsset(REPO, tag, `${name}.sha256`, sidecar.length));
  }
  const entry: GitHubRelease = {
    tag_name: tag, draft: false, prerelease: false,
    created_at: "2026-04-01T00:00:00Z", published_at: "2026-04-02T00:00:00Z", assets,
  };
  const capture: FakeGitHubCapture = { apiAuth: [], downloads: [] };
  const github = fakeGitHub({ capture, blobs, repos: { [REPO]: [entry] } });
  return { github, entry, files, blobs, capture };
}

const run = (fixture: Awaited<ReturnType<typeof release>>, storage: RebuildStorage, e = base, options?: RebuildOptions) =>
  rebuild(e, fixture.github, undefined, { components, storage, ...options });
const bundle = async (key = KV_BUNDLE) => parseIndexBundle((await base.RELEASE_INDEX.get(key))!)!;
const get = (path: string, e = base, method = "GET") =>
  worker.fetch(new Request(`https://cortexkit.io${path}`, { method }), e);
const latest = (name = NAME) => `https://github.com/${REPO}/releases/latest/download/${name}`;
const download = `/download/${NAME}`;
const ownPath = (key: string) => `/releases/v1/files/${key}`;
const own = (key: string) => `https://cortexkit.io${ownPath(key)}`;

async function expectRedirect(response: Response, location: string, cache: string): Promise<void> {
  expect(response.status).toBe(302);
  expect(response.headers.get("location")).toBe(location);
  expect(response.headers.get("cache-control")).toBe(cache);
  expect(await response.text()).toBe("");
}

describe("Alfonso Setup downloads", () => {
  beforeEach(async () => {
    vi.restoreAllMocks();
    resetInstallationTokenCache();
    for (const key of [KV_BUNDLE, KV_NEXT_BUNDLE]) await base.RELEASE_INDEX.delete(key);
    for (const { key } of (await bucket.list()).objects) await bucket.delete(key);
  });

  it("redirects GET and HEAD to the copy and serves its verified bytes", async () => {
    const fixture = await release();
    const file = fixture.files[NAME];
    expect(await run(fixture, memory())).toEqual({ ok: true });
    expect((await bundle()).setup).toEqual({ [NAME]: file.sha256 });
    for (const method of ["GET", "HEAD"]) {
      await expectRedirect(await get(download, base, method), own(file.key), "public, max-age=300");
    }
    const archive = await get(ownPath(file.key));
    expect(archive.status).toBe(200);
    expect(new Uint8Array(await archive.arrayBuffer())).toEqual(file.bytes);
  });

  it.each([
    "alfonso-setup-darwin-arm64.zip",
    "alfonso-setup-darwin-x64.zip",
    "alfonso-setup-linux-arm64.zip",
    "alfonso-setup-linux-x64.zip",
    "alfonso-setup-windows-arm64.zip",
    "alfonso-setup-windows-x64.zip",
  ])("redirects a known name without a public bundle to GitHub: %s", async (name) => {
    await expectRedirect(await get(`/download/${name}`), latest(name), "no-store");
  });

  it("serves a verified Intel Mac setup ZIP without putting it in the signed parts list", async () => {
    const name = "alfonso-setup-darwin-x64.zip";
    const fixture = await release("v2.0.0", [name]);
    const file = fixture.files[name];
    expect(await run(fixture, memory())).toEqual({ ok: true });
    const published = await bundle();
    expect(published.setup).toEqual({ [name]: file.sha256 });
    expect(published.body).not.toContain(name);
    await expectRedirect(await get(`/download/${name}`), own(file.key), "public, max-age=300");
    await bucket.delete(file.key);
    await expectRedirect(await get(ownPath(file.key)), file.source, "no-store");
  });

  it("redirects a known name without a copy to GitHub and an old copy URL to the exact release", async () => {
    const fixture = await release("v2.0.0");
    const file = fixture.files[NAME];
    expect(await run(fixture, memory())).toEqual({ ok: true });
    await bucket.delete(file.key);
    await expectRedirect(await get(download), latest(), "no-store");
    await expectRedirect(await get(ownPath(file.key)), file.source, "no-store");
    expect((await get(ownPath(`${"0".repeat(64)}/${NAME}`))).status).toBe(404);
  });

  it("redirects to GitHub if KV or R2 throws", async () => {
    expect(await run(await release(), memory())).toEqual({ ok: true });
    const fail = async () => { throw new Error("unavailable"); };
    vi.spyOn(console, "error").mockImplementation(() => {});
    await expectRedirect(await get(download, { ...base, RELEASE_INDEX: { get: fail } as unknown as KVNamespace }),
      latest(), "no-store");
    const e = { ...base, RELEASE_FILES: { head: fail } as unknown as R2Bucket };
    await expectRedirect(await get(download, e, "HEAD"), latest(), "no-store");
  });

  it("returns 404 for other names and 405 with Allow for other methods", async () => {
    for (const name of ["alfonso-setup-darwin-i386.zip", APP, "toString", `${NAME}/`]) {
      expect((await get(`/download/${name}`)).status, name).toBe(404);
    }
    const unsupported = await get(download, base, "POST");
    expect(unsupported.status).toBe(405);
    expect(unsupported.headers.get("allow")).toBe("GET, HEAD");
  });

  it("does not record an archive whose bytes differ from its sidecar, even if the claimed copy exists", async () => {
    const storage = memory();
    const old = await release();
    const oldFile = old.files[NAME];
    expect(await run(old, storage)).toEqual({ ok: true });
    const next = await release("v2.0.0");
    const nextFile = next.files[NAME];
    next.blobs[`${nextFile.source}.sha256`] = `${oldFile.sha256}  ${NAME}\n`;
    const log = vi.spyOn(console, "error").mockImplementation(() => {});

    expect(await run(next, storage)).toEqual({ ok: true });
    const published = await bundle();
    expect(JSON.parse(published.body).components["alfonso-desktop"].release).toBe("v2.0.0");
    expect(published.setup?.[NAME]).toBeUndefined();
    expect(log).toHaveBeenCalledWith(expect.stringContaining(`file copy failed: ${oldFile.key}:`));
    const retained = await bucket.get(oldFile.key);
    expect(new Uint8Array(await retained!.arrayBuffer())).toEqual(oldFile.bytes);
    await expectRedirect(await get(download), latest(), "no-store");
  });

  it.each([undefined, "not a checksum", `${"0".repeat(64)}  wrong.zip\n`])(
    "does not record an installer with a missing or malformed sidecar (%s)", async (sidecar) => {
      const fixture = await release();
      const file = fixture.files[NAME];
      const sidecarUrl = `${file.source}.sha256`;
      if (sidecar === undefined) {
        fixture.entry.assets = fixture.entry.assets.filter((asset) => asset.browser_download_url !== sidecarUrl);
      } else {
        fixture.blobs[sidecarUrl] = sidecar;
      }
      const log = vi.spyOn(console, "error").mockImplementation(() => {});
      expect(await run(fixture, memory())).toEqual({ ok: true });
      expect((await bundle()).setup?.[NAME]).toBeUndefined();
      expect(log).toHaveBeenCalledWith(expect.stringContaining(`file copy failed: ${NAME}:`));
      expect(fixture.capture.downloads?.some(({ url }) => url === file.source)).toBe(false);
    },
  );

  it("keeps the public installer while held and switches only when the new list is published", async () => {
    const storage = memory();
    const old = await release();
    const next = await release("v2.0.0");
    const held = { ...base, HOLD_LIST: "1" };
    expect(await run(old, storage)).toEqual({ ok: true });
    expect(await run(next, storage, held)).toEqual({ ok: true });
    expect((await bundle(KV_NEXT_BUNDLE)).setup).toEqual({ [NAME]: next.files[NAME].sha256 });
    await expectRedirect(await get(download, held), own(old.files[NAME].key), "public, max-age=300");
    await expectRedirect(await get(download), own(old.files[NAME].key), "public, max-age=300");
    expect(await run(next, storage)).toEqual({ ok: true });
    await expectRedirect(await get(download), own(next.files[NAME].key), "public, max-age=300");
  });

  it("keeps the installer of the last good release when the next app is refused", async () => {
    const storage = memory();
    const old = await release();
    const bad = await release("v2.0.0");
    bad.blobs[`${bad.files[APP].source}.sha256`] = `${"0".repeat(64)}  ${APP}\n`;
    vi.spyOn(console, "error").mockImplementation(() => {});
    expect(await run(old, storage)).toEqual({ ok: true });
    expect(await run(bad, storage)).toEqual({ ok: true });
    expect(JSON.parse((await bundle()).body).components["alfonso-desktop"].release).toBe("v1.0.0");
    await expectRedirect(await get(download), own(old.files[NAME].key), "public, max-age=300");
    expect(await bucket.head(bad.files[NAME].key)).toBeNull();
  });

  it("keeps the signed body and signature byte-identical with or without installer assets", async () => {
    const storage = memory();
    vi.spyOn(Date, "now").mockReturnValue(1_800_000_000_000);
    expect(await run(await release("v1.0.0", []), storage)).toEqual({ ok: true });
    const without = await bundle();
    const fixture = await release();
    expect(await run(fixture, storage)).toEqual({ ok: true });
    const withSetup = await bundle();
    expect(withSetup.setup).toEqual({ [NAME]: fixture.files[NAME].sha256 });
    expect(withSetup.body).toBe(without.body);
    expect(withSetup.sig).toBe(without.sig);
  });

  it("uses the same budget only after the listed copies have been made", async () => {
    const storage = memory();
    const fixture = await release();
    const noCopies = { ...base, RELEASE_FILES: undefined };
    expect(await run(fixture, storage, noCopies)).toEqual({ ok: true });
    expect(await run(fixture, storage, base, { maxNewArchiveBytes: 1 })).toEqual({ ok: true, continuation: true });
    expect(await bucket.head(fixture.files[APP].key)).not.toBeNull();
    expect((await bundle()).setup?.[NAME]).toBeUndefined();
    expect(fixture.capture.downloads?.some(({ url }) => url === fixture.files[NAME].source)).toBe(false);
    expect(await run(fixture, storage, base, { maxNewArchiveBytes: 1 })).toEqual({ ok: true });
    expect((await bundle()).setup).toEqual({ [NAME]: fixture.files[NAME].sha256 });
  });

  it("keeps installers of both lists past 45 days, then expires the one no longer named", async () => {
    const storage = memory();
    const old = await release();
    const next = await release("v2.0.0");
    const oldKey = old.files[NAME].key;
    const newKey = next.files[NAME].key;
    const held = { ...base, HOLD_LIST: "1" };
    const at = (days: number) => ({ now: () => (1_000_000 + days) * DAY });
    expect(await run(old, storage, base, at(0))).toEqual({ ok: true });
    expect(await run(next, storage, held, at(1))).toEqual({ ok: true });
    expect(await run(next, storage, held, at(50))).toEqual({ ok: true });
    expect(await bucket.head(oldKey)).not.toBeNull();
    expect(await bucket.head(newKey)).not.toBeNull();
    expect(await run(next, storage, base, at(51))).toEqual({ ok: true });
    expect(await run(next, storage, base, at(97))).toEqual({ ok: true });
    expect(await bucket.head(oldKey)).toBeNull();
    expect(await bucket.head(newKey)).not.toBeNull();
    expect(next.capture.downloads?.filter(({ url }) => url === next.files[NAME].source)).toHaveLength(1);
  });
});
