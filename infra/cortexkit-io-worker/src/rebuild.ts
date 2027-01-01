import type { Env, FetchFn } from "./env";
import { canonicalize } from "./canonicalize";
import {
  ALFONSO_DESKTOP_RELEASE,
  COMPONENTS,
  derivedReports,
  parseTag,
  type ChangelogAsset,
  type ComponentEntry,
  type ComponentId,
  type ComponentSpec,
} from "./components";
import { parseSidecar, parseZipName, platformKey, sha256Hex, sha256HexStream } from "./assets";
import {
  githubDownload,
  listReleases,
  pickCurrentRelease,
  type GitHubAsset,
  type GitHubRelease,
} from "./github";
import { compareSemVer, parseSemVer } from "./semver";
import { mainProgram } from "./programs";
import { signIndex, verifyIndex } from "./sign";
import { validRestore, type RestoreDeclaration } from "./restore";
import { validFormats, validStores, type NamedFormats, type StoreFormats } from "./stores";
import { zipMemberDigestFromSource, type ZipMemberSource } from "./zip-member";
import { ANSWER_MS, GitHubSilent, patientFetch } from "./patient-fetch";
import { FileCopies, type SetupFiles } from "./files";
import { makeNotes } from "./changelog";

export const KV_BUNDLE = "index.bundle";
export const KV_REFUSALS = "refusals.json";
/** The list that a rebuild made while the public one was held. */
export const KV_NEXT_BUNDLE = "index.next.bundle";

export interface RebuildStorage {
  get(key: string): Promise<unknown>;
  put(key: string, value: unknown): Promise<void>;
}

export interface RebuildOptions {
  /** Defaults to every published component. */
  components?: readonly ComponentSpec[];
  storage?: RebuildStorage;
  maxRunMs?: number;
  /** How long GitHub may take until an answer begins. */
  answerMs?: number;
  maxNewArchiveBytes?: number;
  now?: () => number;
}

/** Leftover two-key layout; deleted after a successful bundle write. */
const KV_LEGACY_INDEX = "index.json";
const KV_LEGACY_SIG = "index.json.sig";

// A run finishes the archive it is processing, then lets a follow-up alarm
// start the next one. The wall clock is the available proxy for CPU time. It
// starts with the first download: before that, a run mostly waits for GitHub's
// answers about releases that are already checked, and with many of them that
// alone took the whole time, so each run got through only one archive.
const MAX_RUN_MS = 20_000;
const MAX_NEW_ARCHIVE_BYTES_PER_RUN = 256 * 1024 * 1024;
export const MAX_ARCHIVE_BYTES = 2 * 1024 * 1024 * 1024;
const VERIFIED_ASSET_PREFIX = "verified-asset.v1.";
const DEFERRED = Symbol("deferred rebuild");
const MAX_RELEASE_CANDIDATES = 3;

export interface IndexBundle {
  body: string;
  sig: string;
  setup?: SetupFiles;
  partRequirements?: PartRequirements;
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

export type RebuildResult = { ok: true; continuation?: boolean } | { ok: false; error: string };
type PartFloors = Readonly<Record<string, string>>;
type PartRequirements = Partial<Record<string, { tag: string; floors: PartFloors }>>;
type ListedCandidate = { entry: ComponentEntry; floors?: PartFloors };
type IngestedCandidate = { entry: ComponentEntry; floors: PartFloors; release: GitHubRelease; releases: GitHubRelease[] };
type Candidate = ListedCandidate | IngestedCandidate;
type NotesWork = { spec: ComponentSpec; result: IngestedCandidate; known?: ChangelogAsset };

const componentOrder = new Map<string, number>(COMPONENTS.map(({ id }, index) => [id, index]));
if (!componentOrder.has(ALFONSO_DESKTOP_RELEASE.id)) componentOrder.set(ALFONSO_DESKTOP_RELEASE.id, COMPONENTS.length);

/**
 * Opening a GitHub issue on the refused component's repository (once per
 * offending tag) is the next slice. This worker records refusals in KV and
 * logs them; it does not notify the owner.
 */
export async function rebuild(
  env: Env,
  githubFetch: FetchFn = fetch,
  onPublished?: (generatedAtMs: number) => void,
  options: RebuildOptions = {},
): Promise<RebuildResult> {
  const specs = withoutNextOnly(options.components ?? COMPONENTS, env);
  if (!specs) {
    // Going on would put the release that was meant to wait into the public list.
    console.error(`NEXT_ONLY isn't a list of <component>=<tag>: ${env.NEXT_ONLY}`);
    return { ok: false, error: "next_only_invalid" };
  }
  const fetchFn = patientFetch(githubFetch, options.answerMs);
  const budget = new DownloadBudget(options);
  const { doc: previousDoc, setup: previousSetup, partRequirements: previousRequirements } =
    await readPublishedIndex(env.RELEASE_INDEX);
  // While the public list is held, releases that are already on the next list are checked against that one.
  const nextBundle = isListHeld(env) ? parseIndexBundle(await env.RELEASE_INDEX.get(KV_NEXT_BUNDLE) ?? "") : null;
  const listedNow = nextBundle && parseReleaseIndex(nextBundle.body);
  const copies = await FileCopies.open(env, options.storage, (options.now ?? Date.now)());
  const refusals = await readRefusals(env.RELEASE_INDEX);
  const components: Record<string, ComponentEntry> = {};
  const partRequirements: PartRequirements = {};
  const notes: NotesWork[] = [];
  let desktopRelease: GitHubRelease | undefined;

  const selected: { spec: ComponentSpec; candidates: AsyncGenerator<Candidate, void>; choice: Candidate | void }[] = [];
  let coreVersion: string | null | undefined;
  // Keep the normal verification order even when callers supply specs in another order: the archive budget is shared.
  const ordered = [...specs].sort((a, b) => (componentOrder.get(a.id) ?? Infinity) - (componentOrder.get(b.id) ?? Infinity));
  for (const spec of ordered) {
    const listed = previousDoc?.components[spec.id];
    const waiting = listedNow?.components[spec.id];
    const previousEntry = newerEntry(listed, waiting);
    const requirements = previousEntry === waiting ? nextBundle?.partRequirements : previousRequirements;
    const record = requirements?.[spec.id];
    const loggedTags = new Set<string>();
    // An explicitly withheld release cannot serve as last-known-good fallback.
    const previous = previousEntry && !isWithheldRelease(spec, previousEntry.release, loggedTags)
      ? { entry: previousEntry, floors: record?.tag === previousEntry.release
        ? parsePartFloors(spec.id, record.floors) ?? undefined : undefined }
      : undefined;
    const candidates = componentCandidates(env, fetchFn, spec, coreVersion, previous, refusals, loggedTags, options, budget, copies);
    const { value: choice } = await candidates.next();
    if (spec.id === "core") coreVersion = choice?.entry.version;
    selected.push({ spec, candidates, choice });
  }

  for (;;) {
    const current = new Map(selected.map(({ spec, choice }) => [spec.id, choice || undefined]));
    const refused = selected.filter(({ spec, choice }) => choice && !meetsPartFloors(spec.id, choice, current, refusals));
    if (!refused.length) break;
    // Drop all failing releases together so mutually compatible releases can pass together.
    // Each cursor only moves forward: a refused release stays out of this rebuild even if
    // a dependency's fallback later turns out to have a higher version.
    for (const candidate of refused) candidate.choice = (await candidate.candidates.next()).value;
  }

  for (const { spec, choice } of selected) {
    if (!choice) continue;
    const hasOwnNotes = copies?.listsNotes && (spec.id === "core" || spec.repository !== "cortexkit/subconscious");
    if (choice.floors && Object.keys(choice.floors).length) {
      partRequirements[spec.id] = { tag: choice.entry.release, floors: choice.floors };
    }
    if ("release" in choice) {
      components[spec.id] = choice.entry;
      if (spec.id === "alfonso-desktop") desktopRelease = choice.release;
      if (hasOwnNotes) {
        const known = [listedNow?.components[spec.id], previousDoc?.components[spec.id]]
          .filter((entry) => entry?.release === choice.entry.release)
          .map((entry) => FileCopies.ownNotes(entry?.changelog))
          .find((asset) => asset !== undefined);
        notes.push({ spec, result: choice, known });
      }
    } else {
      components[spec.id] = { ...choice.entry, changelog: hasOwnNotes ? FileCopies.ownNotes(choice.entry.changelog) : undefined };
    }
  }

  await copies?.fill(fetchFn, components, budget);
  const setup = desktopRelease
    ? await copies?.fillSetup(fetchFn, desktopRelease.assets ?? [], budget)
    : components["alfonso-desktop"] ? previousSetup : undefined;

  // No durable progress means another alarm would repeat the same work. Let the
  // coordinator apply its ordinary bounded failure retries instead.
  const completed = budget.outcome();
  if (!completed.ok) return completed;

  if (copies && notes.length) await storeNotes(copies, notes, options.answerMs ?? ANSWER_MS);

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

  // Keep the installer and the floors for the selected tags with this exact list,
  // without adding worker-only metadata to the signed index.
  const bundle = canonicalize({ body: canonical, sig: signature, setup,
    partRequirements: Object.keys(partRequirements).length ? partRequirements : undefined,
  });
  const held = isListHeld(env);
  const key = held ? KV_NEXT_BUNDLE : KV_BUNDLE;
  await env.RELEASE_INDEX.put(key, bundle);

  const got = await env.RELEASE_INDEX.get(key);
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
  if (!held) onPublished?.(doc.generated_at_ms);
  await copies?.settle([doc, previousDoc], [setup, previousSetup]);
  await env.RELEASE_INDEX.put(KV_REFUSALS, canonicalize(refusals.slice(0, 100)));
  await env.RELEASE_INDEX.delete(KV_LEGACY_INDEX);
  await env.RELEASE_INDEX.delete(KV_LEGACY_SIG);
  // The other components are published; the coordinator's retry looks again for this one.
  if (budget.githubSilent) return { ok: false, error: "github_silent" };
  return completed;
}

async function storeNotes(copies: FileCopies, notes: NotesWork[], limit: number): Promise<void> {
  // Notes are optional. A slow store can't spend the archive retry budget or
  // prevent the signed list from naming an otherwise verified release.
  let timer: ReturnType<typeof setTimeout> | null = null;
  const expired = new Promise<undefined>((resolve) => { timer = setTimeout(resolve, limit); });
  try {
    await mapConcurrent(notes, 6, async ({ spec, result: { entry, release, releases }, known }) => {
      try {
        const bytes = makeNotes(spec, release, releases);
        if (bytes) entry.changelog = await Promise.race([copies.keepNotes(bytes), expired]) ?? known;
      } catch (error) {
        console.error(`notes store failed: ${spec.id} ${entry.release}: ${String(error)}`);
        entry.changelog = known;
      }
    });
  } finally {
    clearTimeout(timer);
  }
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

function parsePartFloors(component: ComponentId, value: unknown): PartFloors | null {
  if (!value || typeof value !== "object" || Array.isArray(value)) return null;
  const floors = Object.entries(value);
  // The updater installs core first, so core must already work with older parts.
  if (component === "core" && floors.length) return null;
  return floors.every(([id, floor]) => id !== "core" && id !== component && componentOrder.has(id) &&
    typeof floor === "string" && !floor.includes("+") && parseSemVer(floor) !== null)
    ? Object.fromEntries(floors) : null;
}

function meetsPartFloors(
  component: ComponentId,
  candidate: Candidate,
  current: ReadonlyMap<string, Candidate | undefined>,
  refusals: Refusal[],
): boolean {
  for (const [id, floor] of Object.entries(candidate.floors ?? {})) {
    const version = current.get(id)?.entry.version;
    const listed = version == null ? null : parseSemVer(version);
    const required = parseSemVer(floor)!;
    if (listed && compareSemVer(listed, required) >= 0) continue;
    refuse(refusals, component, candidate.entry.release, "release-manifest.json",
      `requires_parts_above_index: needs ${id} ${floor}, index has ${version ?? "missing"}`);
    return false;
  }
  return true;
}

/** The components with the releases of `NEXT_ONLY` withheld, unless this rebuild makes the next list. */
function withoutNextOnly(specs: readonly ComponentSpec[], env: Env): readonly ComponentSpec[] | null {
  const waiting = new Map<string, Record<string, string>>();
  for (const item of (env.NEXT_ONLY ?? "").split(",").filter(Boolean)) {
    const [id, tag, ...rest] = item.split("=");
    if (!tag || rest.length || !specs.some((spec) => spec.id === id)) return null;
    waiting.set(id!, { ...waiting.get(id!), [tag]: "only the next list names it" });
  }
  if (isListHeld(env)) return specs;
  return specs.map((spec) => ({ ...spec, withheldReleases: { ...spec.withheldReleases, ...waiting.get(spec.id) } }));
}

/** The entry with the higher version. A next list can be older than the public one; then the public entry counts. */
function newerEntry(listed: ComponentEntry | undefined, next: ComponentEntry | undefined): ComponentEntry | undefined {
  const [published, waiting] = [listed, next].map((entry) => entry?.version == null ? null : parseSemVer(entry.version));
  return !listed || (published && waiting && compareSemVer(waiting, published) > 0) ? next : listed;
}

function isWithheldRelease(spec: ComponentSpec, tag: string, loggedTags: Set<string>): boolean {
  if (!spec.withheldReleases || !Object.hasOwn(spec.withheldReleases, tag)) return false;
  if (!loggedTags.has(tag)) {
    console.info(`withheld release: component=${spec.id} tag=${tag} reason=${spec.withheldReleases[tag]}`);
    loggedTags.add(tag);
  }
  return true;
}

async function* componentCandidates(
  env: Env,
  fetchFn: FetchFn,
  spec: ComponentSpec,
  coreVersion: string | null | undefined,
  previous: ListedCandidate | undefined,
  refusals: Refusal[],
  loggedTags: Set<string>,
  options: RebuildOptions,
  budget: DownloadBudget,
  copies: FileCopies | null,
): AsyncGenerator<Candidate, void> {
  let releases: GitHubRelease[] | undefined;
  try {
    releases = await listReleases(env, fetchFn, spec.repository);
  } catch (err) {
    if (err instanceof GitHubSilent) budget.wasSilent();
    else {
      const msg = err instanceof Error ? err.message : "github_error";
      refuse(refusals, spec.id, null, null, `github_releases_unavailable:${msg}`);
    }
  }

  const previousTag = previous?.entry.release;
  let previousManifest: ReleaseManifest | null | undefined;
  let offeredPrevious = false;
  let eligible: GitHubRelease[] = [];
  if (releases) {
    eligible = releases.filter(({ tag_name: tag }) => !isWithheldRelease(spec, tag, loggedTags));
    let remaining = eligible;
    for (let tried = 0; tried < MAX_RELEASE_CANDIDATES; tried++) {
      const release = pickCurrentRelease(spec, remaining);
      if (!release) {
        // A repository with no eligible releases is absent, not refused.
        if (tried === 0) return;
        break;
      }
      const tag = release.tag_name;
      remaining = remaining.filter(({ tag_name }) => tag_name !== tag);

      const fields = parseTag(spec.id, tag);
      if (!fields) {
        refuse(refusals, spec.id, tag, null, "tag_shape");
        continue;
      }

      try {
        const manifest = await readReleaseManifest(env, fetchFn, spec, release, refusals);
        if (tag === previousTag) previousManifest = manifest;
        if (!manifest || manifest.floors === null) continue;
        const entry = await buildEntry(env, fetchFn, spec, release, fields, manifest, refusals, options, budget, copies);
        if (entry && (spec.id === "core" || meetsCoreFloor(spec.id, entry, coreVersion, refusals))) {
          if (tag === previousTag) offeredPrevious = true;
          yield { entry, floors: manifest.floors, release, releases };
        }
      } catch (err) {
        if (err === DEFERRED) break;
        if (err instanceof GitHubSilent) {
          budget.wasSilent();
          break;
        }
        const msg = err instanceof Error ? err.message : "ingest_error";
        refuse(refusals, spec.id, tag, null, msg);
      }
    }
  }

  if (!previous || offeredPrevious ||
      (spec.id !== "core" && !meetsCoreFloor(spec.id, previous.entry, coreVersion, refusals))) return;
  const tag = previous.entry.release;
  if (previousManifest === undefined && !previous.floors) {
    // Older bundles did not record floors. Learn them if this exact release is
    // still available, but don't lose a good entry just because the record is missing.
    const release = eligible.find((candidate) => !candidate.draft && candidate.tag_name === tag);
    if (release) {
      try {
        previousManifest = await readReleaseManifest(env, fetchFn, spec, release, refusals);
      } catch (err) {
        if (err instanceof GitHubSilent) budget.wasSilent();
        else refuse(refusals, spec.id, tag, null, err instanceof Error ? err.message : "ingest_error");
      }
    }
  }
  if (previousManifest?.floors !== null) yield { entry: previous.entry, floors: previousManifest?.floors ?? previous.floors };
}

interface ManifestFile {
  min_version?: unknown;
  requires_core?: string | null;
  requires_parts?: unknown;
  stores?: unknown;
  formats?: unknown;
  restore?: unknown;
  binaries?: unknown;
}

interface ReleaseManifest {
  file: ManifestFile | null;
  json: string;
  floors: PartFloors | null;
}

async function readReleaseManifest(
  env: Env,
  fetchFn: FetchFn,
  spec: ComponentSpec,
  release: GitHubRelease,
  refusals: Refusal[],
): Promise<ReleaseManifest | null> {
  const asset = (release.assets ?? []).find(({ name }) => name === "release-manifest.json");
  if (!asset) return { file: null, json: "", floors: {} };
  const res = await githubDownload(env, fetchFn, asset.browser_download_url);
  if (!res.ok) {
    refuse(refusals, spec.id, release.tag_name, asset.name, `manifest_download_${res.status}`);
    return null;
  }
  // A body that didn't arrive isn't a broken manifest; let the caller retry.
  const json = await res.text();
  let file: ManifestFile | null;
  try {
    file = JSON.parse(json) as ManifestFile;
  } catch {
    refuse(refusals, spec.id, release.tag_name, asset.name, "manifest_unparseable");
    return null;
  }
  const floors = file && Object.hasOwn(file, "requires_parts") ? parsePartFloors(spec.id, file.requires_parts) : {};
  if (floors === null) refuse(refusals, spec.id, release.tag_name, asset.name, "requires_parts_malformed");
  return { file, json, floors };
}

type BinaryReports = Record<string, { reports?: string | null }>;

function validBinaries(value: unknown): value is BinaryReports {
  const isObject = (item: unknown) => item !== null && typeof item === "object" && !Array.isArray(item);
  return isObject(value) && Object.values(value as object).every((binary) =>
    isObject(binary) && (binary.reports == null || typeof binary.reports === "string")
  );
}

async function buildEntry(
  env: Env,
  fetchFn: FetchFn,
  spec: ComponentSpec,
  release: GitHubRelease,
  fields: { version: string | null; train: string | null },
  { file: manifest, json: manifestJson }: ReleaseManifest,
  refusals: Refusal[],
  options: RebuildOptions,
  budget: DownloadBudget,
  copies: FileCopies | null,
): Promise<ComponentEntry | null> {
  const assetsByName = new Map((release.assets ?? []).map((asset) => [asset.name, asset]));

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

  // A mistake here mustn't hold back a release with repairs. It's reported, and
  // without the declaration `ck` leaves this module out of a restore and says so.
  let restore: RestoreDeclaration | undefined;
  if (spec.id !== "core" && manifest?.restore != null) {
    if (validRestore(manifest.restore, spec.id)) {
      restore = manifest.restore;
    } else {
      refuse(refusals, spec.id, release.tag_name, "release-manifest.json", "restore_malformed");
    }
  }

  // A value of another type would make the whole list unreadable for `ck`.
  let binaries: BinaryReports = {};
  if (manifest?.binaries != null) {
    if (!validBinaries(manifest.binaries)) {
      refuse(refusals, spec.id, release.tag_name, "release-manifest.json", "binaries_malformed");
      return null;
    }
    binaries = manifest.binaries;
  }

  const zipAssets = (release.assets ?? []).flatMap((asset) => {
    const parsed = parseZipName(asset.name);
    // Alfonso's release also has "Alfonso Setup", which a person downloads for a first
    // installation. `ck` installs only the app itself, so the list doesn't name the other.
    if (parsed && spec.id === "alfonso-desktop" && parsed.binary !== spec.id) return [];
    return parsed ? [{ asset, parsed, sidecar: assetsByName.get(`${asset.name}.sha256`) }] : [];
  });
  // Sidecars are small and independent. Six matches the runtime's documented
  // simultaneous connection limit; archive downloads remain sequential.
  const sidecarReads = await mapConcurrent(zipAssets, 6, async ({ sidecar }) => {
    if (!sidecar) return { status: 0, text: "" };
    const response = await githubDownload(env, fetchFn, sidecar.browser_download_url);
    return { status: response.status, text: response.ok ? await response.text() : "" };
  });

  const assets: ComponentEntry["assets"] = {};
  for (let index = 0; index < zipAssets.length; index++) {
    const { asset, parsed, sidecar } = zipAssets[index];
    if (!sidecar) {
      refuse(refusals, spec.id, release.tag_name, asset.name, "missing_sidecar");
      return null;
    }
    // Release selection, manifests, sidecars and all policy checks run on every
    // attempt. Only the archive download, its SHA-256 comparison and the member
    // hash are remembered, after the exact asset and sidecar identities match.
    const sidecarRead = sidecarReads[index];
    if (sidecarRead.status < 200 || sidecarRead.status >= 300) {
      refuse(refusals, spec.id, release.tag_name, sidecar.name, `sidecar_download_${sidecarRead.status}`);
      return null;
    }
    const expected = parseSidecar(sidecarRead.text);
    if (!expected) {
      refuse(refusals, spec.id, release.tag_name, sidecar.name, "sidecar_unparseable");
      return null;
    }

    const cacheKey = options.storage
      ? await verifiedAssetKey(spec, release, asset, sidecar, sidecarRead.text)
      : null;
    const program = mainProgram(parsed);
    let verified = await readVerifiedAsset(options.storage, cacheKey, expected);
    // A remembered archive without the required checksum was read under another
    // program name, so it is read again. So is one that was read before the
    // program was looked for in apps.
    const missesProgram = verified?.executableSha256 === undefined &&
      (program.required || (program.app !== "ignored" && verified?.appsRead !== true));
    if (!verified || missesProgram) {
      if (asset.size > MAX_ARCHIVE_BYTES) {
        // Streaming bounds memory; this separate cap bounds one attempt's work.
        refuse(refusals, spec.id, release.tag_name, asset.name, "asset_too_large");
        return null;
      }
      if (!budget.canStart(asset.size)) {
        budget.leftoverArchives += 1;
        throw DEFERRED;
      }
      const zipRes = await githubDownload(env, fetchFn, asset.browser_download_url);
      if (!zipRes.ok) {
        refuse(refusals, spec.id, release.tag_name, asset.name, `asset_download_${zipRes.status}`);
        return null;
      }
      const empty = () => new ReadableStream<Uint8Array>({ start(controller) { controller.close(); } });
      const hashed = await sha256HexStream(zipRes.body ?? empty());
      if (hashed.sha256 !== expected) {
        refuse(refusals, spec.id, release.tag_name, asset.name, "sha256_mismatch");
        return null;
      }
      const member = await zipMemberDigestFromSource(
        rangedZipSource(env, fetchFn, asset, hashed.bytes),
        program.path,
        program.app,
      );
      const executableSha256 = member.sha256;
      if ((program.required || member.app) && executableSha256 === undefined) {
        // The service recognises a program in an app only by this checksum, and
        // setup refuses an app without its program or around one that must be plain.
        refuse(refusals, spec.id, release.tag_name, asset.name,
          member.complete ? "program_missing" : "program_unreadable");
        return null;
      }
      if (program.app !== "ignored" && executableSha256 === undefined) {
        console.warn(`no program found: component=${spec.id} tag=${release.tag_name} asset=${asset.name}`);
      }
      verified = {
        schema: 1,
        sha256: hashed.sha256,
        bytes: hashed.bytes,
        ...(executableSha256 === undefined ? {} : { executableSha256 }),
        ...(program.app !== "ignored" ? { appsRead: true } : {}),
      };
      // Persist each archive before starting another. A replacement has another
      // key, so an interrupted attempt can resume without trusting stale bytes.
      if (options.storage && cacheKey && member.complete) await options.storage.put(cacheKey, verified);
      if (options.storage && cacheKey && member.complete) budget.verifiedArchives += 1;
    }

    let reports = derivedReports(spec.id, parsed.binary, fields);
    const override = Object.hasOwn(binaries, parsed.binary) ? binaries[parsed.binary] : undefined;
    if (override && Object.hasOwn(override, "reports")) {
      reports = override.reports ?? null;
    }
    // These assets have no --version probe.
    if (spec.id === "alfonso-desktop" ||
        ["ck-cerebellum-extension", "ck-cerebellum-native-host", "ck-plexus-catalog"].includes(parsed.binary)) {
      reports = null;
    }
    const platform = platformKey(parsed.os, parsed.arch);
    if (!assets[platform]) assets[platform] = {};
    assets[platform][parsed.binary] = {
      url: asset.browser_download_url,
      sha256: verified.sha256,
      ...(verified.executableSha256 === undefined ? {} : { executable_sha256: verified.executableSha256 }),
      bytes: verified.bytes,
      reports,
    };
    copies?.want(assets[platform][parsed.binary], asset);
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
    ...(restore === undefined ? {} : { restore }),
    assets,
  };
}

export async function mapConcurrent<T, U>(
  values: readonly T[],
  limit: number,
  fn: (value: T) => Promise<U>,
): Promise<U[]> {
  const results = new Array<U>(values.length);
  let next = 0;
  const worker = async () => {
    while (next < values.length) {
      const index = next++;
      results[index] = await fn(values[index]);
    }
  };
  await Promise.all(Array.from({ length: Math.min(limit, values.length) }, worker));
  return results;
}

export class DownloadBudget {
  verifiedArchives = 0;
  leftoverArchives = 0;
  copiedFiles = 0;
  leftoverCopies = 0;
  private readonly now: () => number;
  private startedAt: number | undefined;
  private readonly maxRunMs: number;
  private readonly maxNewArchiveBytes: number;
  private newArchiveBytes = 0;
  private newArchives = 0;
  private stoppedByBudget = false;
  githubSilent = false;

  constructor(options: RebuildOptions) {
    this.now = options.now ?? Date.now;
    this.maxRunMs = options.maxRunMs ?? MAX_RUN_MS;
    this.maxNewArchiveBytes = options.maxNewArchiveBytes ?? MAX_NEW_ARCHIVE_BYTES_PER_RUN;
  }

  canStart(size: number): boolean {
    const firstArchive = this.newArchives === 0;
    this.startedAt ??= this.now();
    const outOfTime = this.now() - this.startedAt >= this.maxRunMs;
    // Time and byte limits gate only new archives. Even an old run may verify
    // its first one, ensuring that a continuation always has a chance to advance.
    if (!firstArchive && (this.stoppedByBudget || outOfTime ||
        this.newArchiveBytes + size > this.maxNewArchiveBytes)) {
      this.stoppedByBudget = true;
      return false;
    }
    this.newArchives += 1;
    this.newArchiveBytes += size;
    if (firstArchive && (outOfTime || size > this.maxNewArchiveBytes)) this.stoppedByBudget = true;
    return true;
  }

  /** Keeps the component's earlier entry for now; the coordinator tries again soon. */
  wasSilent(): void {
    this.githubSilent = true;
  }

  outcome(): RebuildResult {
    if (this.leftoverArchives === 0 && this.leftoverCopies === 0) return { ok: true };
    if (this.verifiedArchives + this.copiedFiles > 0) return { ok: true, continuation: true };
    // The list is complete without the copies; the next rebuild tries them again.
    return this.leftoverArchives === 0 ? { ok: true } : { ok: false, error: "rebuild_no_progress" };
  }
}

interface VerifiedAsset {
  schema: 1;
  sha256: string;
  executableSha256?: string;
  /** The program was looked for in apps as well. */
  appsRead?: boolean;
  bytes: number;
}

export function assetIdentity(asset: GitHubAsset) {
  const { id, updated_at: updatedAt, size } = asset;
  if (typeof id !== "number" || !Number.isSafeInteger(id) || id <= 0 ||
      typeof updatedAt !== "string" || updatedAt.length === 0 ||
      !Number.isSafeInteger(size) || size < 0) return null;
  return {
    id,
    updated_at: updatedAt,
    size,
    digest: asset.digest ?? null,
    name: asset.name,
    url: asset.browser_download_url,
  };
}

async function verifiedAssetKey(
  spec: ComponentSpec,
  release: GitHubRelease,
  asset: GitHubAsset,
  sidecar: GitHubAsset,
  sidecarText: string,
): Promise<string | null> {
  const zip = assetIdentity(asset);
  const checksum = assetIdentity(sidecar);
  // Without GitHub's replacement metadata there is no safe reusable identity.
  if (!zip || !checksum) return null;
  const sidecarContentSha256 = await sha256Hex(new TextEncoder().encode(sidecarText));
  const identity = canonicalize({
    schema: 1,
    component: spec.id,
    repository: spec.repository,
    release: release.tag_name,
    zip,
    sidecar: checksum,
    sidecar_content_sha256: sidecarContentSha256,
  });
  return VERIFIED_ASSET_PREFIX + await sha256Hex(new TextEncoder().encode(identity));
}

async function readVerifiedAsset(
  storage: RebuildStorage | undefined,
  key: string | null,
  expected: string,
): Promise<VerifiedAsset | undefined> {
  if (!storage || !key) return;
  const value = await storage.get(key) as Partial<VerifiedAsset> | undefined;
  if (!value || value.schema !== 1 || value.sha256 !== expected ||
      typeof value.bytes !== "number" || !Number.isSafeInteger(value.bytes) || value.bytes < 0 ||
      (value.executableSha256 !== undefined && !/^[0-9a-f]{64}$/.test(value.executableSha256))) return;
  return value as VerifiedAsset;
}

function rangedZipSource(env: Env, fetchFn: FetchFn, asset: GitHubAsset, size: number): ZipMemberSource {
  const getRange = async (start: number, end: number): Promise<Response> => {
    if (!Number.isSafeInteger(start) || !Number.isSafeInteger(end) || start < 0 || end <= start || end > size) {
      throw new Error("invalid ZIP range");
    }
    const res = await githubDownload(env, fetchFn, asset.browser_download_url, { start, end });
    const match = /^bytes (\d+)-(\d+)\/(\d+)$/.exec(res.headers.get("content-range") ?? "");
    if (res.status !== 206 || !match || Number(match[1]) !== start || Number(match[2]) !== end - 1 ||
        Number(match[3]) !== size) {
      await res.body?.cancel();
      throw new Error("ZIP range unsupported");
    }
    return res;
  };
  return {
    size,
    read: async (start, end) => {
      if (start === end) return new Uint8Array();
      return new Uint8Array(await (await getRange(start, end)).arrayBuffer());
    },
    stream: async (start, end) => {
      if (start === end) return new ReadableStream<Uint8Array>({ start(controller) { controller.close(); } });
      const body = (await getRange(start, end)).body;
      if (!body) throw new Error("missing ZIP range body");
      return body;
    },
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
    const parsed = JSON.parse(raw) as { body?: unknown; sig?: unknown; setup?: unknown; partRequirements?: unknown };
    if (!parsed || typeof parsed !== "object") return null;
    if (typeof parsed.body !== "string" || typeof parsed.sig !== "string") return null;
    const { body, sig, setup, partRequirements } = parsed;
    return { body, sig,
      ...(setup && typeof setup === "object" && !Array.isArray(setup) ? { setup: setup as SetupFiles } : {}),
      ...(partRequirements && typeof partRequirements === "object" && !Array.isArray(partRequirements)
        ? { partRequirements: partRequirements as PartRequirements } : {}),
    };
  } catch {
    return null;
  }
}

export function isListHeld(env: Env): boolean {
  return env.HOLD_LIST === "1";
}

export async function loadIndexBundle(
  env: Env,
  key: typeof KV_BUNDLE | typeof KV_NEXT_BUNDLE = KV_BUNDLE,
): Promise<({ ok: true } & IndexBundle) | { ok: false; reason: "missing" | "inconsistent" }> {
  const raw = await env.RELEASE_INDEX.get(key);
  if (raw === null) return { ok: false, reason: "missing" };
  const parsed = parseIndexBundle(raw);
  if (!parsed) return { ok: false, reason: "inconsistent" };
  const verified = await verifyIndex(
    env.RELEASE_INDEX_SIGNING_KEY,
    new TextEncoder().encode(parsed.body),
    parsed.sig,
  );
  if (!verified) return { ok: false, reason: "inconsistent" };
  return { ok: true, ...parsed };
}

async function readPublishedIndex(kv: KVNamespace): Promise<{
  doc: ReleaseIndex | null; setup?: SetupFiles; partRequirements?: PartRequirements;
}> {
  const bundled = await kv.get(KV_BUNDLE);
  if (bundled !== null) {
    const parsed = parseIndexBundle(bundled);
    if (parsed) return { doc: parseReleaseIndex(parsed.body), setup: parsed.setup, partRequirements: parsed.partRequirements };
  }
  const legacy = await kv.get(KV_LEGACY_INDEX);
  return { doc: legacy === null ? null : parseReleaseIndex(legacy) };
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
