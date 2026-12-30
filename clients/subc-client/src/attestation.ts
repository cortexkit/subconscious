/** Provider-owned declaration objects; discovery data alone never authorizes a caller. */
export type ProviderDeclarations = Record<string, Record<string, unknown>>;
export type CallerOrigin = "release" | "development" | "other";
export type CallerClaim = "own" | "brokered" | "relay" | "legacy" | "unknown";

export interface CallerAttestation {
  incarnation: string;
  spawn: number;
  authority_epoch: number;
  claim: CallerClaim;
  first_party: boolean;
  origin: CallerOrigin;
  approved_declarations_digest: string;
  declaration?: Record<string, unknown>;
  declaration_digest?: string;
}

/** What the daemon read from the operating system about the process that opened the route. An observation, not an authorization. */
export interface ObservedPeer {
  /** Only `observed` carries facts about the peer; treat every other value as none. */
  status: "observed" | "unobserved" | (string & {});
  /** Effective user id (macOS and Linux). */
  uid?: number;
  /** User SID (Windows). */
  sid?: string;
  exe?: string;
  /** Code-signing identifier, present only when the platform checked a valid signature. */
  signing_id?: string;
}

/** The daemon recognised the opening connection as an operator app. It does not authorize a write: ask with `confirmOperator` first. */
export interface OperatorApp {
  app: string;
  pid: number;
}

/** Facts that the daemon sends beside a bind's own members, each only to a module that provides its capability. */
export interface BindPeerFacts {
  observed_peer?: ObservedPeer;
  operator_app?: OperatorApp;
  peer_build?: string;
  confined?: PeerConfinement;
}

/** A direct opener's confinement status. Only the exact word `no` means no sandbox was found. */
export type PeerConfinement = "yes" | "no" | "unknown" | (string & {});

/** Attestation captured for the target when this route opened, not a live catalog view. */
export interface RouteOpenTarget {
  incarnation: string;
  kind: "spawn" | "prefix" | "unsupervised" | "unknown";
  first_party: boolean;
  spawn?: number;
  authority_epoch?: number;
  approved_declarations_digest?: string;
  /** Optional digest for paired-device grants; never set on non-spawn targets. */
  effective_declarations_digest?: string;
}

function object(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

/** @internal Reject rounded authority identifiers before comparing or exposing them. */
export function attestationInteger(value: unknown, field: string): void {
  if (value !== undefined && value !== null &&
      (typeof value !== "number" || !Number.isSafeInteger(value) || value < 0)) {
    throw new TypeError(`malformed ${field}: expected an integer in 0..${Number.MAX_SAFE_INTEGER}`);
  }
}

/** @internal */
export function callerOrigin(value: unknown): CallerOrigin {
  return value === "release" || value === "development" ? value : "other";
}

/** @internal Incomplete attestations never become partial authorization evidence. */
export function readCaller(value: unknown): CallerAttestation | undefined {
  if (!object(value)) return undefined;
  // Unsafe numeric identifiers are malformed even if another field is missing.
  for (const field of ["spawn", "authority_epoch"] as const) {
    if (typeof value[field] === "number") attestationInteger(value[field], field);
  }
  if (typeof value.incarnation !== "string" || typeof value.spawn !== "number" ||
      typeof value.authority_epoch !== "number" || typeof value.claim !== "string" ||
      typeof value.first_party !== "boolean" || typeof value.origin !== "string" ||
      typeof value.approved_declarations_digest !== "string" ||
      (value.declaration !== undefined && !object(value.declaration)) ||
      (value.declaration_digest !== undefined && typeof value.declaration_digest !== "string") ||
      ((value.declaration !== undefined) !== (value.declaration_digest !== undefined))) return undefined;
  const claim: CallerClaim = ["own", "brokered", "relay", "legacy"].includes(value.claim)
    ? value.claim as CallerClaim : "unknown";
  const first_party = claim === "own" && value.first_party;
  return {
    incarnation: value.incarnation, spawn: value.spawn, authority_epoch: value.authority_epoch,
    claim, first_party, origin: callerOrigin(value.origin),
    approved_declarations_digest: value.approved_declarations_digest,
    ...(first_party && value.declaration !== undefined ? {
      declaration: value.declaration as Record<string, unknown>,
      declaration_digest: value.declaration_digest as string,
    } : {}),
  };
}

/**
 * @internal The facts are read as one value, as in Rust: if one is malformed,
 * all are absent. The bind still reaches the handler, which decides without them.
 */
export function readBindPeerFacts(body: { observed_peer?: unknown; operator_app?: unknown; peer_build?: unknown; confined?: unknown }): BindPeerFacts {
  const { observed_peer: peer, operator_app: app, peer_build: build, confined } = body;
  const absent = (value: unknown): boolean => value === undefined || value === null;
  const isText = (value: unknown): value is string => typeof value === "string";
  const isU32 = (value: unknown): value is number =>
    typeof value === "number" && Number.isInteger(value) && value >= 0 && value <= 0xffff_ffff;
  const facts: BindPeerFacts = {};
  let wrong: string | undefined;
  if (!absent(peer)) {
    if (!object(peer) || !isText(peer.status) || !(absent(peer.uid) || isU32(peer.uid))
      || ![peer.sid, peer.exe, peer.signing_id].every((value) => absent(value) || isText(value))) wrong = "observed_peer";
    else {
      facts.observed_peer = { status: peer.status };
      if (isU32(peer.uid)) facts.observed_peer.uid = peer.uid;
      for (const field of ["sid", "exe", "signing_id"] as const) {
        const value = peer[field];
        if (isText(value)) facts.observed_peer[field] = value;
      }
    }
  }
  if (!absent(app)) {
    if (!object(app) || !isText(app.app) || !isU32(app.pid)) wrong = "operator_app";
    else facts.operator_app = { app: app.app, pid: app.pid };
  }
  if (!absent(build)) {
    if (!isText(build)) wrong = "peer_build";
    else facts.peer_build = build;
  }
  if (!absent(confined)) {
    if (!isText(confined)) wrong = "confined";
    else facts.confined = confined;
  }
  if (wrong === undefined) return facts;
  console.warn(`route.bind ${wrong} is malformed; treating peer facts as absent`);
  return {};
}

/** @internal */
export function readRouteOpenTarget(value: unknown): RouteOpenTarget | undefined {
  if (!object(value)) return undefined;
  if (value.kind === "spawn") {
    attestationInteger(value.spawn, "spawn");
    attestationInteger(value.authority_epoch, "authority_epoch");
  }
  if (typeof value.incarnation !== "string" || typeof value.kind !== "string" ||
      typeof value.first_party !== "boolean") return undefined;
  if (value.kind !== "spawn") return {
    incarnation: value.incarnation,
    kind: value.kind === "prefix" || value.kind === "unsupervised" ? value.kind : "unknown",
    first_party: false,
  };
  if (typeof value.spawn !== "number" || typeof value.authority_epoch !== "number" ||
      typeof value.approved_declarations_digest !== "string") return undefined;
  return {
    incarnation: value.incarnation, kind: "spawn", first_party: value.first_party,
    spawn: value.spawn, authority_epoch: value.authority_epoch,
    approved_declarations_digest: value.approved_declarations_digest,
    ...(typeof value.effective_declarations_digest === "string"
      ? { effective_declarations_digest: value.effective_declarations_digest }
      : {}),
  };
}
