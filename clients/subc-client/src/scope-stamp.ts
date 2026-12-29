import type { Principal } from "./provider.js";
import type { FederatedAttributes, FederatedProject, RemoteClaim, RootKey, ScopeAttributes } from "./scope.js";

/**
 * How the calls on a route are made. The daemon derives it from the route's
 * scope, never from a request body. Refuse a value you don't know: it must not
 * silently behave like `classic`.
 */
export type CallMode = "classic" | "codemode" | "flow" | (string & {});

/** The scope that a stamped scope hangs under, pinned to one epoch. */
export interface ScopeStampParent {
  owner: Principal;
  ref: string;
  scope_epoch: number;
}

/**
 * The daemon's record of the scope a route was opened under, in the daemon's
 * wire field names. It comes from the scope owner's registration, never from
 * the opener, and doesn't change while the route is open: a change that takes
 * authority away closes the route.
 *
 * Act for an agent only when `owner_authorized` is true, `attributes.agent_id`
 * names it and `attributes.delegates` is true. `attributes.agent_id` alone says
 * who is calling, not what the caller may do, and
 * `attributes.on_behalf_of_agent` is attribution only.
 *
 * The daemon sends some members only to a module that lists a matching
 * capability in its manifest's `capabilities.provides`: `workdir` and
 * `project_id` need `scope-workdir/v1`, `expires_at_ms` needs `call-modes/v1`,
 * and `attributes.on_behalf_of_agent` needs `scope-on-behalf-of/v1`.
 */
export interface ScopeStamp {
  /** Who registered the scope. */
  owner: Principal;
  /** The owner's name for the scope, unique within the owner. */
  ref: string;
  scope_epoch: number;
  /** `head` is an agent's main session and `worker` is a session working for one. */
  kind: "head" | "worker" | "ephemeral" | "federated";
  /** Canonical session folder. */
  workdir?: string;
  /** For attribution, never authority. */
  project_id?: string;
  /** For attribution, never authority. */
  root_key?: RootKey;
  parent?: ScopeStampParent;
  /** `pending` is an unverified link, and like `ended` it grants nothing. */
  parent_state?: "linked" | "pending" | "ended";
  /** Billing is taken from the linked parent; this grants no authority. */
  billed_to_parent?: boolean;
  /** Empty when the daemon sent none. A missing `delegates` means false. */
  attributes: ScopeAttributes;
  /** Whether the daemon's configuration lets this owner set agent, flow and run attributes. */
  owner_authorized: boolean;
  /** When this scope epoch ends, in Unix milliseconds. */
  expires_at_ms?: number;
}

type Wire = Record<string, unknown>;

function malformed(field: string, expected: string): never {
  throw new TypeError(`malformed ${field}: expected ${expected}`);
}

/** An object holding only `allowed` members, or any members when `allowed` is left out. */
function object(value: unknown, field: string, allowed?: readonly string[]): Wire {
  if (value === null || typeof value !== "object" || Array.isArray(value)) malformed(field, "an object");
  if (allowed) {
    for (const key of Object.keys(value)) {
      if (!allowed.includes(key)) throw new TypeError(`malformed ${field}: unknown member ${JSON.stringify(key)}`);
    }
  }
  return value as Wire;
}

function text(value: unknown, field: string): string {
  return typeof value === "string" ? value : malformed(field, "a string");
}

/** A rounded epoch would name a different session, so an integer JavaScript can't hold exactly is malformed. */
function integer(value: unknown, field: string): number {
  return typeof value === "number" && Number.isSafeInteger(value) && value >= 0
    ? value : malformed(field, `an integer in 0..${Number.MAX_SAFE_INTEGER}`);
}

function flag(value: unknown, field: string): boolean {
  return typeof value === "boolean" ? value : malformed(field, "a boolean");
}

function oneOf<T extends string>(value: unknown, field: string, allowed: readonly T[]): T {
  return allowed.includes(value as T) ? value as T : malformed(field, `one of ${allowed.join(", ")}`);
}

/** Copies `field` into `into` when it is present. Null reads as absent, as it does in Rust. */
function optional<T>(from: Wire, into: object, field: string, path: string, read: (value: unknown, field: string) => T): void {
  const value = from[field];
  if (value !== undefined && value !== null) (into as Wire)[field] = read(value, `${path}.${field}`);
}

/** The route's principal is open to later members; one inside a scope's links is not. */
function principal(value: unknown, field: string, strict: boolean): Principal {
  const from = object(value, field);
  const kind = oneOf(from.kind, `${field}.kind`, ["reserved", "direct", "unverified"]);
  if (strict) object(value, field, kind === "reserved" ? ["kind", "module_id"] : ["kind"]);
  return kind === "reserved" ? { kind, module_id: text(from.module_id, `${field}.module_id`) } : { kind };
}

function linkedPrincipal(value: unknown, field: string): Principal {
  return principal(value, field, true);
}

function parent(value: unknown, field: string): ScopeStampParent {
  const from = object(value, field, ["owner", "ref", "scope_epoch"]);
  return {
    owner: linkedPrincipal(from.owner, `${field}.owner`),
    ref: text(from.ref, `${field}.ref`),
    scope_epoch: integer(from.scope_epoch, `${field}.scope_epoch`),
  };
}

function rootKey(value: unknown, field: string): RootKey {
  const from = object(value, field, ["kind", "key"]);
  return { kind: oneOf(from.kind, `${field}.kind`, ["remote", "label"]), key: text(from.key, `${field}.key`) };
}

function federatedProject(value: unknown, field: string): FederatedProject {
  const from = object(value, field, ["project_id", "root_key"]);
  return {
    project_id: text(from.project_id, `${field}.project_id`),
    root_key: rootKey(from.root_key, `${field}.root_key`),
  };
}

/** A name is only for display, so an unusable one is left out instead of making the stamp malformed. */
function displayName(from: Wire, into: object, field: string): void {
  const value = from[field];
  // Control, line-separator and invisible formatting characters, as in Rust's `is_display_safe_char`.
  if (typeof value !== "string" || value === "" || [...value].length > 80
    || /[\p{Cc}\p{Cs}\u061c\u180e\u200b-\u200f\u2028-\u202e\u2060-\u206f\ufeff\ufff9-\ufffb]/u.test(value)) return;
  (into as Wire)[field] = value;
}

function remoteClaim(value: unknown, field: string): RemoteClaim {
  const kind = oneOf(object(value, field).kind, `${field}.kind`, ["agent", "run", "worker", "flow"]);
  let claim: RemoteClaim;
  switch (kind) {
    case "agent": {
      const from = object(value, field, ["kind", "agent_id", "agent_name"]);
      claim = { kind, agent_id: text(from.agent_id, `${field}.agent_id`) };
      displayName(from, claim, "agent_name");
      return claim;
    }
    case "run": {
      const from = object(value, field, ["kind", "agent_id", "run_id", "agent_name"]);
      claim = { kind, agent_id: text(from.agent_id, `${field}.agent_id`) };
      optional(from, claim, "run_id", field, text);
      displayName(from, claim, "agent_name");
      return claim;
    }
    case "worker": {
      const from = object(value, field, ["kind", "owner_module_id", "worker_ref", "on_behalf_of", "agent_name"]);
      claim = {
        kind,
        owner_module_id: text(from.owner_module_id, `${field}.owner_module_id`),
        worker_ref: text(from.worker_ref, `${field}.worker_ref`),
      };
      optional(from, claim, "on_behalf_of", field, text);
      displayName(from, claim, "agent_name");
      return claim;
    }
    case "flow": {
      const from = object(value, field, ["kind", "flow_id", "flow_version", "flow_install_id", "flow_code_hash", "agent_id", "flow_name"]);
      claim = {
        kind,
        flow_id: text(from.flow_id, `${field}.flow_id`),
        flow_version: integer(from.flow_version, `${field}.flow_version`),
        flow_install_id: text(from.flow_install_id, `${field}.flow_install_id`),
        flow_code_hash: text(from.flow_code_hash, `${field}.flow_code_hash`),
      };
      optional(from, claim, "agent_id", field, text);
      displayName(from, claim, "flow_name");
      return claim;
    }
  }
}

function federated(value: unknown, field: string): FederatedAttributes {
  const from = object(value, field, ["stamp_required", "peer_class", "peer_fingerprint", "peer_box_id", "pairing_id",
    "peer_name", "origin_principal", "project", "remote_claim"]);
  // An instruction from the scope owner to the daemon, which removes it before
  // stamping. It says nothing about the peer, so a provider never sees it.
  if (from.stamp_required !== undefined) flag(from.stamp_required, `${field}.stamp_required`);
  const facts: FederatedAttributes = {
    peer_class: oneOf(from.peer_class, `${field}.peer_class`, ["computer", "app", "phone", "sim", "unknown"]),
    peer_fingerprint: text(from.peer_fingerprint, `${field}.peer_fingerprint`),
    pairing_id: text(from.pairing_id, `${field}.pairing_id`),
    peer_name: text(from.peer_name, `${field}.peer_name`),
  };
  optional(from, facts, "peer_box_id", field, text);
  optional(from, facts, "origin_principal", field, linkedPrincipal);
  optional(from, facts, "project", field, federatedProject);
  optional(from, facts, "remote_claim", field, remoteClaim);
  return facts;
}

function scopeAttributes(value: unknown, field: string): ScopeAttributes {
  const from = object(value, field, ["federated", "agent_id", "on_behalf_of_agent", "delegates", "flow_id",
    "flow_version", "flow_code_hash", "flow_install_id", "run_id", "personal"]);
  const attributes: ScopeAttributes = {};
  optional(from, attributes, "federated", field, federated);
  optional(from, attributes, "agent_id", field, text);
  optional(from, attributes, "on_behalf_of_agent", field, text);
  if (from.delegates !== undefined) attributes.delegates = flag(from.delegates, `${field}.delegates`);
  optional(from, attributes, "flow_id", field, text);
  optional(from, attributes, "flow_version", field, integer);
  optional(from, attributes, "flow_code_hash", field, text);
  optional(from, attributes, "flow_install_id", field, text);
  optional(from, attributes, "run_id", field, text);
  if (from.personal !== undefined && flag(from.personal, `${field}.personal`)) attributes.personal = true;
  return attributes;
}

/**
 * @internal Reads a bind's `scope` with the strictness of Rust's `ScopeStamp`:
 * unknown members are ignored at the top level but malformed inside `parent`,
 * `root_key` and `attributes`, where one may limit what the scope allows.
 * Absent stays absent. Throws a TypeError naming the member that is wrong.
 */
export function readScopeStamp(value: unknown): ScopeStamp | undefined {
  if (value === undefined || value === null) return undefined;
  const from = object(value, "scope");
  const stamp: ScopeStamp = {
    owner: principal(from.owner, "scope.owner", false),
    ref: text(from.ref, "scope.ref"),
    scope_epoch: integer(from.scope_epoch, "scope.scope_epoch"),
    kind: oneOf(from.kind, "scope.kind", ["head", "worker", "ephemeral", "federated"]),
    attributes: from.attributes === undefined ? {} : scopeAttributes(from.attributes, "scope.attributes"),
    owner_authorized: flag(from.owner_authorized, "scope.owner_authorized"),
  };
  optional(from, stamp, "workdir", "scope", text);
  optional(from, stamp, "project_id", "scope", text);
  optional(from, stamp, "root_key", "scope", rootKey);
  optional(from, stamp, "parent", "scope", parent);
  optional(from, stamp, "parent_state", "scope", (state, field) => oneOf(state, field, ["linked", "pending", "ended"]));
  if (from.billed_to_parent !== undefined) stamp.billed_to_parent = flag(from.billed_to_parent, "scope.billed_to_parent");
  optional(from, stamp, "expires_at_ms", "scope", integer);
  return stamp;
}

/** @internal Reads a bind's `role_versions`; a map holding anything but strings is malformed. */
export function readRoleVersions(value: unknown): Record<string, string> | undefined {
  if (value === undefined || value === null) return undefined;
  return Object.fromEntries(Object.entries(object(value, "role_versions"))
    .map(([role, version]) => [role, text(version, `role_versions.${role}`)]));
}

/**
 * @internal The daemon's call mode. A daemon that doesn't send one still sends
 * the scope the mode comes from: a run is `codemode`, a flow is `flow`, and
 * everything else is `classic`.
 */
export function readCallMode(value: unknown, scope: ScopeStamp | undefined): CallMode {
  if (value !== undefined && value !== null) return text(value, "call_mode");
  if (scope?.attributes.run_id !== undefined) return "codemode";
  return scope?.attributes.flow_id !== undefined ? "flow" : "classic";
}
