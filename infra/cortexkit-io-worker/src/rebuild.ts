import type { Env, FetchFn } from "./env";
import { canonicalize } from "./canonicalize";
import {
  applyComponentResult,
  COMPONENTS,
  derivedReports,
  parseTag,
  type ComponentEntry,
  type ComponentId,
  type ComponentResult,
  type ComponentSpec,
} from "./components";
import { parseSidecar, parseZipName, platformKey, sha256Hex } from "./assets";
import {
  githubDownload,
  listReleases,
  pickCurrentRelease,
  type GitHubAsset,
  type GitHubRelease,
} from "./github";
import { compareSemVer, parseSemVer } from "./semver";
import { signIndex, verifyIndex } from "./sign";
import { validFormats, validStores, type NamedFormats, type StoreFormats } from "./stores";
import { zipMemberSha256 } from "./zip-member";

export const KV_BUNDLE = "index.bundle";
export const KV_REFUSALS = "refusals.json";

/** Leftover two-key layout; deleted after a successful bundle write. */
const KV_LEGACY_INDEX = "index.json";
const KV_LEGACY_SIG = "index.json.sig";

// Checking a candidate can require downloading every archive and sidecar.
const MAX_RELEASE_CANDIDATES = 3;

export interface IndexBundle {
  body: string;
  sig: string;
}

export interface ReleaseIndex {
  schema: number;
  channel: string;
  generated_at_ms: number;
  components: Record<string, ComponentEntry>;
}

export interface Refusal {
  component: string;
  tag: string | null;
  asset: string | null;
  reason: string;
  at_ms: number;
}

export type RebuildResult = { ok: true } | { ok: false; error: string };

/**
 * Opening a GitHub issue on the refused component's repository (once per
 * offending tag) is the next slice. This worker records refusals in KV and
 * logs them; it does not notify the owner.
 */
export async function rebuild(
  env: Env,
  fetchFn: FetchFn = fetch,
  onPublished?: (generatedAtMs: number) => void,
): Promise<RebuildResult> {
  const previousDoc = await readIndex(env.RELEASE_INDEX);
  const refusals = await readRefusals(env.RELEASE_INDEX);
  const components: Record<string, ComponentEntry> = {};

  for (const spec of COMPONENTS) {
    const loggedTags = new Set<string>();
    const previousEntry = previousDoc?.components[spec.id];
    // An explicitly withheld release cannot serve as last-known-good fallback.
    const previous = previousEntry && !isWithheldRelease(spec, previousEntry.release, loggedTags)
      ? previousEntry
      : undefined;
    // Core is resolved first. Both a new entry and its fallback must be
    // compatible with the core selected for this rebuild, not yesterday's core.
    const coreVersion = components.core?.version;
    const result = await ingestComponent(env, fetchFn, spec, coreVersion, refusals, loggedTags);
    const fallback = result.kind === "refused" && previous &&
      (spec.id === "core" || meetsCoreFloor(spec.id, previous, coreVersion, refusals))
      ? previous : undefined;
    applyComponentResult(components, spec.id, fallback, result);
  }

  const doc: ReleaseIndex = {
    schema: 1,
    channel: "alpha",
    generated_at_ms: Date.now(),
    components,
  };
  const canonical = canonicalize(doc);
  let signature: string;
  try {
    signature = await signIndex(env.RELEASE_INDEX_SIGNING_KEY, new TextEncoder().encode(canonical));
  } catch (err) {
    const msg = err instanceof Error ? err.message : "sign_failed";
    console.error(`index sign failed: ${msg}`);
    return { ok: false, error: "index_sign_failed" };
  }

  // Body and signature are one KV value so the two public URLs cannot be
  // read torn against independent cache/propagation clocks.
  const bundle = canonicalize({ body: canonical, sig: signature });
  await env.RELEASE_INDEX.put(KV_BUNDLE, bundle);

  const got = await env.RELEASE_INDEX.get(KV_BUNDLE);
  if (got !== bundle) {
    console.error("read-your-write mismatch after index bundle put");
    return { ok: false, error: "index_read_your_write_failed" };
  }
  const parsed = parseIndexBundle(got);
  if (!parsed) {
    console.error("index bundle unparseable after put");
    return { ok: false, error: "index_sign_verify_failed" };
  }
  const verified = await verifyIndex(
    env.RELEASE_INDEX_SIGNING_KEY,
    new TextEncoder().encode(parsed.body),
    parsed.sig,
  );
  if (!verified) {
    console.error("signature verify failed after index bundle put");
    return { ok: false, error: "index_sign_verify_failed" };
  }
  // The index is already served from the bundle even if the remaining KV writes fail.
  onPublished?.(doc.generated_at_ms);
  await env.RELEASE_INDEX.put(KV_REFUSALS, canonicalize(refusals.slice(0, 100)));
  await env.RELEASE_INDEX.delete(KV_LEGACY_INDEX);
  await env.RELEASE_INDEX.delete(KV_LEGACY_SIG);
  return { ok: true };
}

function meetsCoreFloor(
  component: ComponentId,
  entry: ComponentEntry,
  coreVersion: string | null | undefined,
  refusals: Refusal[],
): boolean {
  const floor = entry.requires_core;
  if (floor == null) return true;

  const core = coreVersion == null ? null : parseSemVer(coreVersion);
  const triplet = /^\d+\.\d+\.\d+$/.exec(floor);
  let reason: string;
  if (triplet?.[0] !== floor) {
    reason = "requires_core_malformed";
  } else if (!core) {
    reason = `requires_core_unverifiable: requires_core ${floor}, index core ${coreVersion ?? "missing"}`;
  } else {
    // Like ck, compare only the numeric triplet, even for prerelease core builds.
    const required = triplet[0].split(".").map(BigInt);
    const order = core.core.map((part, i) => BigInt(part) - required[i]).find((delta) => delta !== 0n);
    if (order === undefined || order > 0n) return true;
    reason = `requires_core_above_index_core: requires_core ${floor}, index core ${coreVersion}`;
  }
  refuse(refusals, component, entry.release, "release-manifest.json", reason);
  return false;
}

function isWithheldRelease(spec: ComponentSpec, tag: string, loggedTags: Set<string>): boolean {
  if (!spec.withheldReleases || !Object.hasOwn(spec.withheldReleases, tag)) return false;
  if (!loggedTags.has(tag)) {
    console.info(`withheld release: component=${spec.id} tag=${tag} reason=${spec.withheldReleases[tag]}`);
    loggedTags.add(tag);
  }
  return true;
}

async function ingestComponent(
  env: Env,
  fetchFn: FetchFn,
  spec: ComponentSpec,
  coreVersion: string | null | undefined,
  refusals: Refusal[],
  loggedTags: Set<string>,
): Promise<ComponentResult> {
  let releases: GitHubRelease[];
  try {
    releases = await listReleases(env, fetchFn, spec.repository);
  } catch (err) {
    const msg = err instanceof Error ? err.message : "github_error";
    refuse(refusals, spec.id, null, null, `github_releases_unavailable:${msg}`);
    return { kind: "refused" };
  }

  let eligibleReleases = releases.filter(({ tag_name: tag }) => !isWithheldRelease(spec, tag, loggedTags));
  for (let tried = 0; tried < MAX_RELEASE_CANDIDATES; tried++) {
    const release = pickCurrentRelease(spec, eligibleReleases);
    if (!release) return tried === 0 ? { kind: "absent" } : { kind: "refused" };
    eligibleReleases = eligibleReleases.filter(({ tag_name: tag }) => tag !== release.tag_name);

    const fields = parseTag(spec.id, release.tag_name);
    if (!fields) {
      refuse(refusals, spec.id, release.tag_name, null, "tag_shape");
      continue;
    }

    try {
      const entry = await buildEntry(env, fetchFn, spec, release, fields, refusals);
      if (entry && (spec.id === "core" || meetsCoreFloor(spec.id, entry, coreVersion, refusals))) {
        return { kind: "ok", entry };
      }
    } catch (err) {
      const msg = err instanceof Error ? err.message : "ingest_error";
      refuse(refusals, spec.id, release.tag_name, null, msg);
    }
  }
  return { kind: "refused" };
}

interface ManifestFile {
  min_version?: unknown;
  requires_core?: string | null;
  stores?: unknown;
  formats?: unknown;
  binaries?: Record<string, { reports?: string | null }>;
}

async function buildEntry(
  env: Env,
  fetchFn: FetchFn,
  spec: ComponentSpec,
  release: GitHubRelease,
  fields: { version: string | null; train: string | null },
  refusals: Refusal[],
): Promise<ComponentEntry | null> {
  const assetsByName = new Map<string, GitHubAsset>();
  for (const asset of release.assets ?? []) {
    assetsByName.set(asset.name, asset);
  }

  let manifest: ManifestFile | null = null;
  let manifestJson = "";
  const manifestAsset = assetsByName.get("release-manifest.json");
  if (manifestAsset) {
    const res = await githubDownload(env, fetchFn, manifestAsset.browser_download_url);
    if (!res.ok) {
      refuse(refusals, spec.id, release.tag_name, "release-manifest.json", `manifest_download_${res.status}`);
      return null;
    }
    try {
      manifestJson = await res.text();
      manifest = JSON.parse(manifestJson) as ManifestFile;
    } catch {
      refuse(refusals, spec.id, release.tag_name, "release-manifest.json", "manifest_unparseable");
      return null;
    }
  }

  let minVersion: string | undefined;
  if (manifest && Object.hasOwn(manifest, "min_version")) {
    const value = typeof manifest.min_version === "string" ? manifest.min_version : "";
    const floor = parseSemVer(value);
    const version = parseSemVer(fields.version ?? "");
    if (!floor) {
      refuse(refusals, spec.id, release.tag_name, "release-manifest.json", "min_version_malformed");
    } else if (!version) {
      refuse(refusals, spec.id, release.tag_name, "release-manifest.json", "min_version_without_version");
    } else if (compareSemVer(floor, version) > 0) {
      refuse(refusals, spec.id, release.tag_name, "release-manifest.json", "min_version_above_version");
    } else {
      minVersion = value;
    }
  }

  let requiresCore: string | null = null;
  if (spec.id !== "core" && manifest?.requires_core != null) {
    if (typeof manifest.requires_core !== "string" || !/^\d+\.\d+\.\d+$/.test(manifest.requires_core)) {
      refuse(refusals, spec.id, release.tag_name, "release-manifest.json", "requires_core_malformed");
      return null;
    }
    requiresCore = manifest.requires_core;
  }

  let stores: StoreFormats | undefined;
  if (spec.id !== "core" && manifest?.stores != null) {
    if (!validStores(manifest.stores, manifestJson)) {
      refuse(refusals, spec.id, release.tag_name, "release-manifest.json", "stores_malformed");
      return null;
    }
    stores = manifest.stores;
  }

  let formats: NamedFormats | undefined;
  if (spec.id !== "core" && manifest?.formats != null) {
    if (!validFormats(manifest.formats, manifestJson) ||
        (stores && Object.keys(manifest.formats).some((name) => Object.hasOwn(stores, name)))) {
      refuse(refusals, spec.id, release.tag_name, "release-manifest.json", "formats_malformed");
      return null;
    }
    formats = manifest.formats;
  }

  const assets: ComponentEntry["assets"] = {};
  for (const asset of release.assets ?? []) {
    const parsed = parseZipName(asset.name);
    if (!parsed) continue;
    const sidecar = assetsByName.get(`${asset.name}.sha256`);
    if (!sidecar) {
      refuse(refusals, spec.id, release.tag_name, asset.name, "missing_sidecar");
      return null;
    }
    const zipRes = await githubDownload(env, fetchFn, asset.browser_download_url);
    if (!zipRes.ok) {
      refuse(refusals, spec.id, release.tag_name, asset.name, `asset_download_${zipRes.status}`);
      return null;
    }
    const zipBytes = await zipRes.arrayBuffer();
    const sideRes = await githubDownload(env, fetchFn, sidecar.browser_download_url);
    if (!sideRes.ok) {
      refuse(refusals, spec.id, release.tag_name, sidecar.name, `sidecar_download_${sideRes.status}`);
      return null;
    }
    const expected = parseSidecar(await sideRes.text());
    if (!expected) {
      refuse(refusals, spec.id, release.tag_name, sidecar.name, "sidecar_unparseable");
      return null;
    }
    const actual = await sha256Hex(zipBytes);
    if (actual !== expected) {
      refuse(refusals, spec.id, release.tag_name, asset.name, "sha256_mismatch");
      return null;
    }
    let reports = derivedReports(spec.id, parsed.binary, fields);
    const override = manifest?.binaries?.[parsed.binary];
    if (override && Object.prototype.hasOwnProperty.call(override, "reports")) {
      reports = override.reports ?? null;
    }
    // These assets have no --version probe.
    if (spec.id === "alfonso-desktop" ||
        ["ck-cerebellum-extension", "ck-cerebellum-native-host", "ck-plexus-catalog"].includes(parsed.binary)) {
      reports = null;
    }
    const executableName = parsed.os === "windows" ? `${parsed.binary}.exe` : parsed.binary;
    const executableSha256 = await zipMemberSha256(zipBytes, executableName);
    const platform = platformKey(parsed.os, parsed.arch);
    if (!assets[platform]) assets[platform] = {};
    assets[platform][parsed.binary] = {
      url: asset.browser_download_url,
      sha256: actual,
      ...(executableSha256 === undefined ? {} : { executable_sha256: executableSha256 }),
      bytes: zipBytes.byteLength,
      reports,
    };
  }

  const publishedAt = release.published_at ?? release.created_at;
  return {
    repository: spec.repository,
    release: release.tag_name,
    published_at_ms: Date.parse(publishedAt),
    version: fields.version,
    ...(minVersion === undefined ? {} : { min_version: minVersion }),
    train: fields.train,
    requires_core: requiresCore,
    ...(stores === undefined ? {} : { stores }),
    ...(formats === undefined ? {} : { formats }),
    assets,
  };
}

function refuse(
  refusals: Refusal[],
  component: ComponentId,
  tag: string | null,
  asset: string | null,
  reason: string,
): void {
  console.error(`refusal component=${component} tag=${tag ?? "-"} asset=${asset ?? "-"} reason=${reason}`);
  refusals.unshift({
    component,
    tag,
    asset,
    reason,
    at_ms: Date.now(),
  });
}

export function parseIndexBundle(raw: string): IndexBundle | null {
  try {
    const parsed = JSON.parse(raw) as { body?: unknown; sig?: unknown };
    if (!parsed || typeof parsed !== "object") return null;
    if (typeof parsed.body !== "string" || typeof parsed.sig !== "string") return null;
    return { body: parsed.body, sig: parsed.sig };
  } catch {
    return null;
  }
}

export async function loadIndexBundle(
  env: Env,
): Promise<{ ok: true; body: string; sig: string } | { ok: false; reason: "missing" | "inconsistent" }> {
  const raw = await env.RELEASE_INDEX.get(KV_BUNDLE);
  if (raw === null) return { ok: false, reason: "missing" };
  const parsed = parseIndexBundle(raw);
  if (!parsed) return { ok: false, reason: "inconsistent" };
  const verified = await verifyIndex(
    env.RELEASE_INDEX_SIGNING_KEY,
    new TextEncoder().encode(parsed.body),
    parsed.sig,
  );
  if (!verified) return { ok: false, reason: "inconsistent" };
  return { ok: true, body: parsed.body, sig: parsed.sig };
}

export async function readIndex(kv: KVNamespace): Promise<ReleaseIndex | null> {
  const bundled = await kv.get(KV_BUNDLE);
  if (bundled !== null) {
    const parsed = parseIndexBundle(bundled);
    if (parsed) return parseReleaseIndex(parsed.body);
  }
  const legacy = await kv.get(KV_LEGACY_INDEX);
  if (legacy === null) return null;
  return parseReleaseIndex(legacy);
}

function parseReleaseIndex(raw: string): ReleaseIndex | null {
  try {
    const parsed = JSON.parse(raw) as ReleaseIndex;
    if (!parsed || typeof parsed !== "object" || typeof parsed.components !== "object" || parsed.components === null) {
      return null;
    }
    return parsed;
  } catch {
    return null;
  }
}

export async function readRefusals(kv: KVNamespace): Promise<Refusal[]> {
  const raw = await kv.get(KV_REFUSALS);
  if (raw === null) return [];
  try {
    const parsed = JSON.parse(raw) as unknown;
    return Array.isArray(parsed) ? (parsed as Refusal[]) : [];
  } catch {
    return [];
  }
}
