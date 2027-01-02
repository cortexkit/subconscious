import type { RestoreDeclaration } from "./restore";
import type { NamedFormats, StoreFormats } from "./stores";

export type ComponentId =
  | "core"
  | "aft"
  | "insula"
  | "claustrum"
  | "account"
  | "synapse"
  | "mc"
  | "fusiform"
  | "astrocyte"
  | "striatum"
  | "broca"
  | "cingulate"
  | "entorhinal"
  | "cerebellum"
  | "plexus"
  | "basal"
  | "callosum"
  | "thalamus"
  | "prefrontal"
  | "occipital"
  | "colliculus"
  | "engram"
  | "motor"
  | "wernicke"
  | "alfonso-desktop";

export type ResolveRule = "latest-non-draft" | "newest-ck-mc";

export interface ComponentSpec {
  id: ComponentId;
  repository: string;
  resolve: ResolveRule;
  withheldReleases?: Readonly<Record<string, string>>;
}

// While this is false, no computer is offered the Alfonso app. True with the first
// public Alfonso release: before that exists, the list only lacks the app.
export const ALFONSO_DESKTOP_RELEASE_PUBLISHED = true;
export const ALFONSO_DESKTOP_RELEASE: ComponentSpec = {
  id: "alfonso-desktop", repository: "cortexkit/alfonso-desktop", resolve: "latest-non-draft",
};

export const COMPONENTS: readonly ComponentSpec[] = [
  { id: "core", repository: "cortexkit/subconscious", resolve: "latest-non-draft" },
  {
    id: "aft",
    repository: "cortexkit/aft",
    resolve: "latest-non-draft",
    withheldReleases: {
      "v0.74.0": "its settings use x-ck-safety, which core 0.24.99 refuses (issue #2031); 0.74.1 requires the next core",
    },
  },
  { id: "insula", repository: "cortexkit/insula", resolve: "latest-non-draft" },
  { id: "claustrum", repository: "cortexkit/claustrum", resolve: "latest-non-draft" },
  { id: "account", repository: "cortexkit/cortexkit-account", resolve: "latest-non-draft" },
  { id: "synapse", repository: "cortexkit/synapse", resolve: "latest-non-draft" },
  {
    id: "mc",
    repository: "cortexkit/magic-context",
    resolve: "newest-ck-mc",
    withheldReleases: {
      "ck-mc-alpha.22464bf2": "predates the module contracts the current plugin speaks; the plugin works without the module",
    },
  },
  { id: "fusiform", repository: "cortexkit/fusiform", resolve: "latest-non-draft" },
  { id: "astrocyte", repository: "cortexkit/astrocyte", resolve: "latest-non-draft" },
  { id: "striatum", repository: "cortexkit/striatum", resolve: "latest-non-draft" },
  { id: "broca", repository: "cortexkit/broca", resolve: "latest-non-draft" },
  { id: "cingulate", repository: "cortexkit/cingulate", resolve: "latest-non-draft" },
  { id: "entorhinal", repository: "cortexkit/entorhinal", resolve: "latest-non-draft" },
  { id: "cerebellum", repository: "cortexkit/cerebellum", resolve: "latest-non-draft" },
  { id: "plexus", repository: "cortexkit/plexus", resolve: "latest-non-draft" },
  { id: "basal", repository: "cortexkit/basal", resolve: "latest-non-draft" },
  { id: "callosum", repository: "cortexkit/callosum", resolve: "latest-non-draft" },
  { id: "thalamus", repository: "cortexkit/thalamus", resolve: "latest-non-draft" },
  { id: "prefrontal", repository: "cortexkit/prefrontal", resolve: "latest-non-draft" },
  { id: "occipital", repository: "cortexkit/occipital", resolve: "latest-non-draft" },
  { id: "colliculus", repository: "cortexkit/colliculus", resolve: "latest-non-draft" },
  { id: "engram", repository: "cortexkit/engram", resolve: "latest-non-draft" },
  { id: "motor", repository: "cortexkit/motor", resolve: "latest-non-draft" },
  { id: "wernicke", repository: "cortexkit/wernicke", resolve: "latest-non-draft" },
  ...(ALFONSO_DESKTOP_RELEASE_PUBLISHED ? [ALFONSO_DESKTOP_RELEASE] : []),
];

export interface TagFields {
  version: string | null;
  train: string | null;
}

export interface ChangelogAsset {
  url: string;
  sha256: string;
  bytes: number;
}

export interface AssetEntry extends ChangelogAsset {
  /** GitHub's address of the same file, beside an address of our own. */
  source_url?: string;
  executable_sha256?: string;
  reports: string | null;
}

export interface ComponentEntry {
  repository: string;
  release: string;
  published_at_ms: number;
  version: string | null;
  min_version?: string;
  train: string | null;
  requires_core: string | null;
  stores?: StoreFormats;
  formats?: NamedFormats;
  restore?: RestoreDeclaration;
  changelog?: ChangelogAsset;
  assets: Record<string, Record<string, AssetEntry>>;
}

export type ComponentResult =
  | { kind: "ok"; entry: ComponentEntry }
  | { kind: "absent" }
  | { kind: "refused" }
  | { kind: "deferred" };

/**
 * A refused or not-yet-verified component keeps its previous good entry; a
 * component with no published non-draft release is omitted rather than carried forward.
 */
export function applyComponentResult(
  components: Record<string, ComponentEntry>,
  id: string,
  previous: ComponentEntry | undefined,
  result: ComponentResult,
): void {
  if (result.kind === "ok") {
    components[id] = result.entry;
    return;
  }
  if ((result.kind === "refused" || result.kind === "deferred") && previous) {
    components[id] = previous;
  }
}

export function parseTag(component: ComponentId, tag: string): TagFields | null {
  switch (component) {
    case "core": {
      const m = /^subc-core-v(.+)$/.exec(tag);
      if (!m || m[1].length === 0) return null;
      return { version: m[1], train: null };
    }
    case "alfonso-desktop": {
      const m = /^v((?:0|[1-9]\d*)\.(?:0|[1-9]\d*)\.(?:0|[1-9]\d*)(?:-([0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?)$/.exec(tag);
      if (!m || m[0] !== tag || m[2]?.split(".").some((id) => /^0\d+$/.test(id))) return null;
      return { version: m[1], train: null };
    }
    case "aft":
    case "insula":
    case "claustrum":
    case "account":
    case "synapse":
    case "fusiform":
    case "astrocyte":
    case "striatum":
    case "broca":
    case "cingulate":
    case "entorhinal":
    case "cerebellum":
    case "plexus":
    case "basal":
    case "callosum":
    case "thalamus":
    case "prefrontal":
    case "occipital":
    case "colliculus":
    case "engram":
    case "motor":
    case "wernicke": {
      const m = /^v(.+)$/.exec(tag);
      if (!m || m[1].length === 0) return null;
      return { version: m[1], train: null };
    }
    case "mc": {
      // The repository's plain `v` tags are releases of the plugin.
      const release = /^ck-mc-v(\d.*)$/.exec(tag);
      if (release) return { version: release[1], train: null };
      const m = /^ck-mc-alpha\.(.+)$/.exec(tag);
      if (!m || m[1].length === 0) return null;
      const lastDot = tag.lastIndexOf(".");
      const train = tag.slice(lastDot + 1);
      if (!train) return null;
      return { version: null, train };
    }
  }
}

/**
 * `reports` is the substring `<binary> --version` must print. Core's tag
 * names the core crate, so only `ck` and `ck-subc` inherit that version;
 * sibling binaries in the same archive do not. `v<ver>` tags and train
 * tags apply to every binary unless a release-manifest.json overrides.
 */
export function derivedReports(component: ComponentId, binaryName: string, fields: TagFields): string | null {
  if (component === "mc") return fields.version ?? fields.train;
  if (component === "core") {
    if (binaryName === "ck-subc" || binaryName === "ck") return fields.version;
    return null;
  }
  return fields.version;
}
