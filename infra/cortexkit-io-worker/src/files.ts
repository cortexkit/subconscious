import { sha256Hex } from "./assets";
import type { AssetEntry, ChangelogAsset, ComponentEntry } from "./components";
import type { Env, FetchFn } from "./env";
import { githubDownload, type GitHubAsset } from "./github";
import {
  assetIdentity,
  KV_BUNDLE,
  KV_NEXT_BUNDLE,
  loadIndexBundle,
  mapConcurrent,
  MAX_ARCHIVE_BYTES,
  parseIndexBundle,
  type DownloadBudget,
  type RebuildStorage,
  type ReleaseIndex,
} from "./rebuild";

/** Where our own copies of the released archives are served. */
export const FILES_PATH = "/releases/v1/files/";
export const DOWNLOAD_PATH = "/download/";
const FILES_URL = `https://cortexkit.io${FILES_PATH}`;
const SETUP_REPOSITORY = "cortexkit/alfonso-desktop";
const SETUP_RELEASES = `https://github.com/${SETUP_REPOSITORY}/releases`;
const SETUP_NAMES = new Set([
  "alfonso-setup-darwin-arm64.zip",
  "alfonso-setup-darwin-x64.zip",
  "alfonso-setup-linux-arm64.zip",
  "alfonso-setup-linux-x64.zip",
  "alfonso-setup-windows-arm64.zip",
  "alfonso-setup-windows-x64.zip",
]);
export type SetupFiles = Partial<Record<string, string>>;
const COPIES = "copied-files.v1";
/** An undo or an old list may still ask for a file that the list no longer names. */
const KEPT_MS = 45 * 24 * 60 * 60 * 1000;
const COPIES_AT_ONCE = 4;
const NOTES_NAME = "notes.json";
const FILE = /^([0-9a-f]{64})\/([A-Za-z0-9][A-Za-z0-9._+-]{0,199}\.zip|notes\.json)$/;
const NOTES_CONTENT_TYPE = "application/json";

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

  get listsNotes(): boolean {
    return this.env.LIST_OWN_FILES === "1";
  }

  /** Ignore legacy attachments when carrying forward a previous list entry. */
  static ownNotes(asset: ChangelogAsset | undefined): ChangelogAsset | undefined {
    if (asset && asset.url === `${FILES_URL}${asset.sha256}/${NOTES_NAME}`) {
      return { url: asset.url, sha256: asset.sha256, bytes: asset.bytes };
    }
  }

  async keepNotes(body: Uint8Array<ArrayBuffer>): Promise<ChangelogAsset | undefined> {
    const bucket = this.env.RELEASE_FILES;
    if (!bucket || !this.listsNotes) return;
    const sha256 = await sha256Hex(body);
    const key = `${sha256}/${NOTES_NAME}`;
    if (!Object.hasOwn(this.listed, key)) {
      await bucket.put(key, body, { sha256, httpMetadata: { contentType: NOTES_CONTENT_TYPE } });
      this.listed[key] = this.now;
      await this.storage.put(COPIES, this.listed);
    }
    return { url: FILES_URL + key, sha256, bytes: body.length };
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

  /** Setup uses the budget left after the files in the signed list. */
  async fillSetup(fetchFn: FetchFn, assets: GitHubAsset[], budget: DownloadBudget): Promise<SetupFiles> {
    const byName = new Map(assets.map((asset) => [asset.name, asset]));
    const setup: SetupFiles = {};
    await mapConcurrent([...SETUP_NAMES], COPIES_AT_ONCE, async (name) => {
      const asset = byName.get(name);
      if (!asset) return;
      try {
        const sidecar = byName.get(`${name}.sha256`);
        if (!sidecar) throw new Error("missing_sidecar");
        const response = await githubDownload(this.env, fetchFn, sidecar.browser_download_url);
        if (!response.ok) throw new Error(`sidecar_download_${response.status}`);
        const text = await response.text();
        const match = /^([0-9a-fA-F]{64})  (\S+)(?:\r?\n)?$/.exec(text);
        if (!match || match[0] !== text || match[2] !== name) throw new Error("sidecar_unparseable");
        const sha256 = match[1].toLowerCase();
        const key = `${sha256}/${name}`;
        const identity = assetIdentity(asset);
        const installerAsset = identity ? JSON.stringify(identity) : undefined;
        // A matching hash in a new sidecar does not prove that the new archive has those bytes.
        const known = installerAsset && Object.hasOwn(this.listed, key)
          && (await this.env.RELEASE_FILES?.head(key))?.customMetadata?.installerAsset === installerAsset;
        if (!known) {
          if (!Number.isSafeInteger(asset.size) || asset.size <= 0 || asset.size > MAX_ARCHIVE_BYTES) {
            throw new Error("invalid_archive_size");
          }
          if (budget.leftoverArchives > 0 || !budget.canStart(asset.size)) {
            budget.leftoverCopies += 1;
            return;
          }
          if (!await this.copy(fetchFn, asset, key, { sha256, bytes: asset.size }, installerAsset)) return;
          budget.copiedFiles += 1;
        }
        setup[name] = sha256;
      } catch (error) {
        logFileError("copy", name, error);
      }
    });
    return setup;
  }

  /** Whether the copy is there now. */
  private async copy(
    fetchFn: FetchFn,
    asset: GitHubAsset,
    key: string,
    { sha256, bytes }: Pick<AssetEntry, "sha256" | "bytes">,
    installerAsset?: string,
  ): Promise<boolean> {
    if (!this.env.RELEASE_FILES) return false;
    try {
      const response = await githubDownload(this.env, fetchFn, asset.browser_download_url);
      if (!response.ok || !response.body) throw new Error(`download_${response.status}`);
      // The storage compares the checksum itself and keeps nothing that differs.
      await this.env.RELEASE_FILES.put(key, response.body.pipeThrough(new FixedLengthStream(bytes)), {
        sha256,
        httpMetadata: { contentType: "application/zip" },
        ...(installerAsset ? { customMetadata: { installerAsset } } : {}),
      });
    } catch (error) {
      logFileError("copy", key, error);
      return false;
    }
    this.listed[key] = this.now;
    await this.storage.put(COPIES, this.listed);
    return true;
  }

  /** Keeps the files of the new and public releases; expires copies neither has used for long. */
  async settle(lists: readonly (ReleaseIndex | null)[], setups: readonly (SetupFiles | undefined)[]): Promise<void> {
    for (const list of lists) {
      for (const { asset, name } of listedFiles(list?.components)) {
        const key = `${asset.sha256}/${name}`;
        if (Object.hasOwn(this.listed, key)) this.listed[key] = this.now;
      }
    }
    for (const setup of setups) {
      for (const name of SETUP_NAMES) {
        const key = setupKey(setup, name);
        if (key && Object.hasOwn(this.listed, key)) this.listed[key] = this.now;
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

function logFileError(operation: "copy" | "read", key: string, error: unknown): void {
  console.error(`file ${operation} failed: ${key}: ${error instanceof Error ? error.message : "unknown error"}`);
}

function setupKey(setup: SetupFiles | undefined, name: string): string | undefined {
  const sha256 = setup?.[name];
  const key = typeof sha256 === "string" ? `${sha256}/${name}` : undefined;
  return key && FILE.test(key) ? key : undefined;
}

function setupRelease(components: ReleaseIndex["components"] | undefined): string | undefined {
  const desktop = components?.["alfonso-desktop"];
  if (desktop?.repository === SETUP_REPOSITORY && typeof desktop.release === "string") return desktop.release;
}

/** A stable installer link follows the public list, never the next list. */
export async function serveDownload(request: Request, env: Env, path: string): Promise<Response> {
  if (request.method !== "GET" && request.method !== "HEAD") {
    return new Response("method not allowed\n", { status: 405, headers: { allow: "GET, HEAD" } });
  }
  const name = path.slice(DOWNLOAD_PATH.length);
  if (!SETUP_NAMES.has(name)) return new Response("not found\n", { status: 404 });
  try {
    const bundle = await loadIndexBundle(env);
    if (bundle.ok) {
      const key = setupKey(bundle.setup, name);
      if (key && setupRelease((JSON.parse(bundle.body) as ReleaseIndex).components) && await env.RELEASE_FILES?.head(key)) {
        return new Response(null, {
          status: 302, headers: { location: FILES_URL + key, "cache-control": "public, max-age=300" },
        });
      }
    }
  } catch (error) {
    logFileError("read", name, error);
  }
  return new Response(null, {
    status: 302, headers: { location: `${SETUP_RELEASES}/latest/download/${name}`, "cache-control": "no-store" },
  });
}

function* listedFiles(
  components: Record<string, ComponentEntry> = {},
): Generator<{ asset: ChangelogAsset; name: string; source?: string }> {
  for (const component of Object.values(components)) {
    if (component.changelog) yield { asset: component.changelog, name: NOTES_NAME };
    for (const platform of Object.values(component.assets)) {
      for (const asset of Object.values(platform)) {
        yield { asset, name: asset.url.slice(asset.url.lastIndexOf("/") + 1), source: asset.source_url ?? asset.url };
      }
    }
  }
}

/** One released file. Its address holds its checksum, so its bytes never change. */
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
    if (object) return fileResponse(object, request.method === "GET", name);
  } catch (error) {
    logFileError("read", key, error);
  }
  const source = name === NOTES_NAME ? undefined : await listedSource(env, sha256, name);
  return source
    ? new Response(null, { status: 302, headers: { location: source, "cache-control": "no-store" } })
    : new Response("not found\n", { status: 404 });
}

function fileResponse(object: R2Object | R2ObjectBody, wantsBody: boolean, name: string): Response {
  const headers = new Headers({
    "accept-ranges": "bytes",
    "cache-control": "public, max-age=31536000, immutable",
    "content-type": name === NOTES_NAME ? NOTES_CONTENT_TYPE : "application/zip",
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

/** GitHub's address of a file recorded with one of our lists. */
async function listedSource(env: Env, sha256: string, name: string): Promise<string | undefined> {
  for (const key of [KV_BUNDLE, KV_NEXT_BUNDLE]) {
    const bundle = parseIndexBundle((await env.RELEASE_INDEX.get(key)) ?? "");
    if (!bundle) continue;
    const { components } = JSON.parse(bundle.body) as ReleaseIndex;
    if (SETUP_NAMES.has(name) && setupKey(bundle.setup, name) === `${sha256}/${name}`) {
      const release = setupRelease(components);
      if (release) return `${SETUP_RELEASES}/download/${encodeURIComponent(release)}/${name}`;
    }
    for (const { asset, name: listed, source } of listedFiles(components)) {
      if (asset.sha256 === sha256 && listed === name && source?.startsWith("https://github.com/")) return source;
    }
  }
  return undefined;
}
