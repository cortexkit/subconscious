import type { AssetEntry, ComponentEntry } from "./components";
import type { Env, FetchFn } from "./env";
import { githubDownload, type GitHubAsset } from "./github";
import {
  KV_BUNDLE,
  KV_NEXT_BUNDLE,
  mapConcurrent,
  parseIndexBundle,
  type DownloadBudget,
  type RebuildStorage,
  type ReleaseIndex,
} from "./rebuild";

/** Where our own copies of the released archives are served. */
export const FILES_PATH = "/releases/v1/files/";
const FILES_URL = `https://cortexkit.io${FILES_PATH}`;
const COPIES = "copied-files.v1";
/** An undo or an old list may still ask for a file that the list no longer names. */
const KEPT_MS = 45 * 24 * 60 * 60 * 1000;
const COPIES_AT_ONCE = 4;
const FILE = /^([0-9a-f]{64})\/([A-Za-z0-9][A-Za-z0-9._+-]{0,199}\.zip)$/;

/**
 * Copies of released archives in our own storage. Downloads from there are many times
 * faster than from GitHub, which stays the source: every address in the list has GitHub's
 * beside it, and a copy that is missing is answered with a redirect there.
 *
 * What was copied is remembered with the time when a list last named it.
 */
export class FileCopies {
  private readonly wanted: { entry: AssetEntry; asset: GitHubAsset }[] = [];

  private readonly env: Env;
  private readonly storage: RebuildStorage;
  private readonly now: number;
  private readonly listed: Record<string, number>;

  private constructor(env: Env, storage: RebuildStorage, now: number, listed: Record<string, number>) {
    this.env = env;
    this.storage = storage;
    this.now = now;
    this.listed = listed;
  }

  static async open(env: Env, storage: RebuildStorage | undefined, now: number): Promise<FileCopies | null> {
    if (!env.RELEASE_FILES || !storage) return null;
    const known = await storage.get(COPIES) as Record<string, number> | undefined;
    return new FileCopies(env, storage, now, { ...known });
  }

  private static key(asset: GitHubAsset, sha256: string): string | null {
    const key = `${sha256}/${asset.name}`;
    return FILE.test(key) ? key : null;
  }

  /** Remembers a file of this rebuild for `fill`. */
  want(entry: AssetEntry, asset: GitHubAsset): void {
    this.wanted.push({ entry, asset });
  }

  /**
   * Copies what the new list names and names the copies in it. It runs after every release
   * was checked: a file without a copy is listed with GitHub's address, and no release waits.
   */
  async fill(
    fetchFn: FetchFn,
    components: Record<string, ComponentEntry>,
    budget: DownloadBudget,
  ): Promise<void> {
    const named = new Set([...listedFiles(components)].map(({ asset }) => asset));
    // The storage takes the bytes as they come from GitHub, so several files at once cost no memory.
    await mapConcurrent(this.wanted, COPIES_AT_ONCE, async ({ entry, asset }) => {
      const key = FileCopies.key(asset, entry.sha256);
      if (!key || !named.has(entry)) return;
      if (!Object.hasOwn(this.listed, key)) {
        if (budget.leftoverArchives > 0 || !budget.canStart(entry.bytes)) {
          budget.leftoverCopies += 1;
          return;
        }
        if (!await this.copy(fetchFn, asset, key, entry)) return;
        budget.copiedFiles += 1;
      }
      if (this.env.LIST_OWN_FILES !== "1") return;
      entry.source_url = entry.url;
      entry.url = FILES_URL + key;
    });
  }

  /** Whether the copy is there now. */
  private async copy(
    fetchFn: FetchFn,
    asset: GitHubAsset,
    key: string,
    { sha256, bytes }: AssetEntry,
  ): Promise<boolean> {
    if (!this.env.RELEASE_FILES) return false;
    try {
      const response = await githubDownload(this.env, fetchFn, asset.browser_download_url);
      if (!response.ok || !response.body) throw new Error(`download_${response.status}`);
      // The storage compares the checksum itself and keeps nothing that differs.
      await this.env.RELEASE_FILES.put(key, response.body.pipeThrough(new FixedLengthStream(bytes)), {
        sha256,
        httpMetadata: { contentType: "application/zip" },
      });
    } catch (error) {
      console.error(`file copy failed: ${key}: ${error instanceof Error ? error.message : "unknown error"}`);
      return false;
    }
    this.listed[key] = this.now;
    await this.storage.put(COPIES, this.listed);
    return true;
  }

  /** Notes what the new and the public list name, and deletes copies that none has named for long. */
  async settle(lists: readonly (ReleaseIndex | null)[]): Promise<void> {
    for (const list of lists) {
      for (const { asset, name } of listedFiles(list?.components)) {
        const key = `${asset.sha256}/${name}`;
        if (Object.hasOwn(this.listed, key)) this.listed[key] = this.now;
      }
    }
    const old = Object.keys(this.listed).filter((key) => this.now - this.listed[key] > KEPT_MS);
    for (const key of old) {
      await this.env.RELEASE_FILES?.delete(key);
      delete this.listed[key];
    }
    await this.storage.put(COPIES, this.listed);
  }
}

function* listedFiles(
  components: Record<string, ComponentEntry> = {},
): Generator<{ asset: AssetEntry; name: string }> {
  for (const component of Object.values(components)) {
    for (const platform of Object.values(component.assets)) {
      for (const asset of Object.values(platform)) {
        yield { asset, name: asset.url.slice(asset.url.lastIndexOf("/") + 1) };
      }
    }
  }
}

/** One released archive. Its address holds its checksum, so its bytes never change. */
export async function serveFile(request: Request, env: Env, path: string): Promise<Response> {
  if (request.method !== "GET" && request.method !== "HEAD") {
    return new Response("method not allowed\n", { status: 405, headers: { allow: "GET, HEAD" } });
  }
  const file = FILE.exec(path.slice(FILES_PATH.length));
  if (!file) return new Response("not found\n", { status: 404 });
  const [key, sha256, name] = file;
  try {
    const object = request.method === "HEAD"
      ? await env.RELEASE_FILES?.head(key)
      : await env.RELEASE_FILES?.get(key, { range: request.headers, onlyIf: request.headers });
    if (object) return fileResponse(object, request.method === "GET");
  } catch (error) {
    console.error(`file read failed: ${key}: ${error instanceof Error ? error.message : "unknown error"}`);
  }
  const source = await listedSource(env, sha256, name);
  return source
    ? new Response(null, { status: 302, headers: { location: source, "cache-control": "no-store" } })
    : new Response("not found\n", { status: 404 });
}

function fileResponse(object: R2Object | R2ObjectBody, wantsBody: boolean): Response {
  const headers = new Headers({
    "accept-ranges": "bytes",
    "cache-control": "public, max-age=31536000, immutable",
    "content-type": "application/zip",
    etag: object.httpEtag,
    "x-content-type-options": "nosniff",
  });
  if (!("body" in object) || !object.body) {
    // Asked for the bytes and got none: the caller has this file already.
    if (wantsBody) return new Response(null, { status: 304, headers });
    headers.set("content-length", String(object.size));
    return new Response(null, { headers });
  }
  const range = object.range as { offset?: number; length?: number; suffix?: number } | undefined;
  const start = range?.suffix === undefined ? range?.offset ?? 0 : Math.max(0, object.size - range.suffix);
  const length = Math.min(range?.length ?? object.size - start, object.size - start);
  headers.set("content-length", String(length));
  if (start === 0 && length === object.size) return new Response(object.body, { headers });
  headers.set("content-range", `bytes ${start}-${start + length - 1}/${object.size}`);
  return new Response(object.body, { status: 206, headers });
}

/** GitHub's address of a file that one of our lists names. No other address is ever answered. */
async function listedSource(env: Env, sha256: string, name: string): Promise<string | undefined> {
  for (const key of [KV_BUNDLE, KV_NEXT_BUNDLE]) {
    const bundle = parseIndexBundle((await env.RELEASE_INDEX.get(key)) ?? "");
    if (!bundle) continue;
    for (const { asset, name: listed } of listedFiles((JSON.parse(bundle.body) as ReleaseIndex).components)) {
      const source = asset.source_url ?? asset.url;
      if (asset.sha256 === sha256 && listed === name && source.startsWith("https://github.com/")) return source;
    }
  }
  return undefined;
}
