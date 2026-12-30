import { Buffer } from "node:buffer";

import { AuthError, authenticateClient } from "./auth.js";
import {
  DEFAULT_RECONNECT_BACKOFF,
  isEstablishedRouteDead,
  isValidCapabilityIdentifier,
  parseRouteCloseReason,
  type RouteCloseReason,
  SUBC_MODULE_ID_ENV,
  type BindIdentity,
  type ReconnectBackoff,
  type RequestOptions,
  type RouteTarget,
  type SubcCallErrorKind,
} from "./client.js";
import { ConnectionFileError, readConnectionFile, readConnectionFileWithLocalEndpoint, type ConnectionInfo } from "./connection-file.js";
import {
  readBindPeerFacts, readCaller,
  type CallerAttestation, type ObservedPeer, type OperatorApp, type PeerConfinement, type ProviderDeclarations,
} from "./attestation.js";
import { presentClaim, registrationOwner } from "./registration-channel.js";
import { ClaimError } from "./claim.js";
import {
  scopeEndWire, scopeInteger, scopeRecordWire,
  type ScopeApplyReply, type ScopeEnd, type ScopeEndResult, type ScopeRecord, type ScopeSyncReply,
} from "./scope.js";
import { readCallMode, readRoleVersions, readScopeStamp, type CallMode, type ScopeStamp } from "./scope-stamp.js";
import {
  AdmissionClass,
  buildFlags,
  buildFrame,
  buildFrameWithVersion,
  encodeFrame,
  FrameType,
  Priority,
  PROTOCOL_VERSION,
  type Frame,
} from "./envelope.js";
import {
  isLaunchNonceError,
  launchNonceAsync as processLaunchNonce,
  launchNonceOrUndefinedAsync,
  launchNonceOrUndefined,
  type LaunchNonceError,
  type LaunchNonceSource,
} from "./launch-nonce.js";
import {
  belongsToConnection,
  createRouteHandle,
  newConnectionToken,
  RouteHandle,
  StaleRouteHandleError,
} from "./route-handle.js";
import {
  SocketClosedError,
  SocketTimeoutError,
  SocketWriteNotQueuedError,
  SocketWriteQueuedError,
  SubcSocket,
  writeBorrowed,
} from "./socket.js";

import { ModuleConfig, type ModuleConfigOptions } from "./config.js";
import type { ConfigEditNote } from "./edit-note.js";
import { hooksProblem, type ModuleHookInput } from "./hooks.js";
import { LIVE_UPGRADE_CAPABILITY, LOCAL_ENDPOINT_CLIENTS_ONLY, RESUME_REFUSED,
  raceAbort, resumeDeadline, untilResumeDeadline } from "./live-upgrade.js";
import {
  OPERATOR_CONFIRM_REVIEW_CAPABILITY, readOperatorReviewConfirmation,
  type OperatorReview, type OperatorReviewConfirmation, type OperatorReviewReadyReply,
} from "./operator-review.js";

const DEFAULT_HANDSHAKE_TIMEOUT_MS = 10_000;
const CONTROL_REQUEST_TIMEOUT_MS = 10_000;
// The service ends a question after at most 290 seconds. Waiting a little longer
// leaves time for the answer that nobody answered.
const OPERATOR_CONFIRM_TIMEOUT_MS = 295_000;
const BODY_READ_TIMEOUT_MS = 30_000;
const WRITE_TIMEOUT_MS = 30_000;
const DEFAULT_RESTORED_DEBOUNCE_MS = 250;
const DEFAULT_PROVIDER_HANDLER_CAPACITY = 64;
// At most this many onBind calls run at once. Requests have other slots, so a
// busy module still answers binds.
const BIND_CAPACITY = 16;
// The end of a connection waits at most this long for the module's callbacks.
const HOOK_WAIT_LIMIT_MS = 2_000;
const HEALTH_CHECK_OP = "health.check";
// A route can end while its bind is still being answered. Then both the bind and
// the end report it, and only the first report reaches the module.
const routesReportedGone = new WeakSet<RouteHandle>();
// Requests that still wait for their route's setup or for a slot, by their
// abort controller. Their handler never saw them.
const waitingRequests = new WeakSet<AbortController>();
const legacyRegistrationOwnerWarning = Symbol.for("@cortexkit/subc-client.legacy-registration-owner-warning");
export const HELLO_CORR = 1n;

export type TrustTier = "first_party" | "reviewed" | "untrusted";
export type ExecutionMode = "pure" | "mutating" | "unfenceable";
export type Concurrency = "serial" | "module_managed" | "stateless_parallel";
export type IdentityScope = "session" | "project";
export type PipelineStageKind = "transform" | "codec" | "auth";
export type ManagementOperationKind = "query" | "mutate";
export type ObservabilityKind = "snapshot" | "stream";
export type InternalTransport = "bulk";
export type StorageKind = "sqlite";
export type StorageScope = "project";
export type HealthStatus = "ok" | "degraded" | "failing";

/** A fact about what went wrong, following the {@link https://github.com/cortexkit/commons/blob/master/crates/cortexkit-causes/CONTRACT.md | causes contract}. */
export interface HealthCause {
  code: string;
  group: string;
  module?: string;
  values?: Record<string, unknown>;
  started?: "no" | "unknown" | "yes";
}

export interface HealthReport {
  status: HealthStatus;
  /** The module's note for operators. It may hold ids, counters and JSON. */
  detail?: string;
  metrics?: unknown;
  /**
   * One plain sentence for a person: what the state means for them and what to
   * do, if anything. At most 200 characters, no control characters or line
   * breaks, no JSON (`{` or `[`), and no backticks except one `ck …` command in
   * backticks at the end. The daemon drops a summary that breaks the rule and
   * still counts the rest of the report. Omitted from the reply when undefined.
   */
  summary?: string;
  /** One to eight causes, most important first. Send `summary` for readers that do not use them. */
  causes?: readonly HealthCause[];
}

function isHealthCauseList(value: unknown): value is readonly HealthCause[] {
  return Array.isArray(value) && value.length >= 1 && value.length <= 8 &&
    Array.from(value).every((entry) => entry !== null && typeof entry === "object" && !Array.isArray(entry));
}

export interface RichUiDescriptor {
  schema: string;
  manifest_digest: string;
  bytes: number;
  chunks: number;
}

/** One capability that a module uses, and whether it can work without it. */
export interface CapabilityRequirement {
  capability: string;
  need: "required" | "optional";
}

/**
 * The versioned capabilities a module declares. Names look like
 * `tool-provider/v1`: lowercase letters, digits and single hyphens, then `/v`
 * and a number. The daemon and other modules act on these claims, so
 * `connect()` rejects an unknown member, a name that breaks the rule and a name
 * listed twice with code `invalid_manifest`, before it connects.
 */
export interface CapabilityDeclarations {
  /** What this module offers. A module that serves agent tools is found by `tool-provider/v1`. */
  provides?: string[];
  /** While a `required` one is missing, the daemon refuses routes to this module. */
  requires?: CapabilityRequirement[];
  /** The daemon refuses this module's routes to a module that provides one of these. */
  must_never_reach?: string[];
}

/** A bus event this module publishes. The daemon refuses HELLO when one is invalid. */
export interface EventDeclaration {
  /** One to four dot-separated tokens of lowercase letters, digits and underscores. */
  name: string;
  /** At least 1. */
  version: number;
  /** Header names a notice may carry, for filtering only. */
  headers: string[];
  /** One line for a person, at most 200 characters. */
  summary?: string;
  /** JSON Schema of the event's body, at most 8192 bytes of compact JSON. */
  body_schema?: Record<string, unknown>;
}

/** Something this module does on its own, periodically or on an event, that others can observe. */
export interface SelfSignalDeclaration {
  name: string;
  /** The daemon waits for the gauges of a `busy` signal to reach zero before it stops the module. */
  kind: "keepalive" | "busy" | "poller" | "cron" | "sweep" | "watchdog" | "heartbeat" | (string & {});
  effect: "observe" | "mutate";
  /** For `busy`, name the health metrics that count the work: `{ health_gauges: { gauges: [...] } }`. */
  anchored_to: "fixed_interval" | { event: { event: string } } | { health_gauges: { gauges: string[] } };
  /** The interval in force, or where its value comes from. */
  cadence?: { literal: { interval_ms: number } } | { derived: { source: string } };
  /** The external surface it affects. */
  domain?: string;
  note?: string;
}

export interface ManifestInput {
  registration_channel?: boolean;
  /** Human-readable name. Apps fall back to `module_id` without it. */
  display_name?: string;
  /** The module's own name, with its original spelling and capitalization. */
  module_name?: string;
  /** Lucide icon name. Older daemons ignore it. */
  icon?: string;
  module_id: string;
  /** Only an explicit false says the module does not host third-party code. */
  hosts_third_party_code?: boolean;
  module_version: string;
  protocol_ver: number;
  trust_tier: TrustTier;
  provides: ProviderRoleInput[];
  consumes: ConsumerRoleInput[];
  bindings: BindingsInput;
  /** Left out of HELLO when it isn't declared. */
  capabilities?: CapabilityDeclarations;
  /** An empty list says that the module publishes no events; leaving it out says nothing. */
  events?: EventDeclaration[];
  /** An empty list says that the module has none to declare; leaving it out says nothing. */
  self_signals?: SelfSignalDeclaration[];
  /**
   * Facts about the running build, sent in HELLO only when declared. When it is
   * declared without `launch_nonce_source`, the provider fills that field in
   * from the launch nonce it sends.
   */
  provenance?: ManifestProvenance;
  /** Open delivery strings by management operation; only `"watch"` on a query is subscribable. */
  operation_delivery?: Record<string, string>;
  /** Human-readable titles keyed by declared management operation name. */
  operation_titles?: Record<string, string>;
  /** Groups of declared management operations, keyed by group id. */
  operation_groups?: Record<string, OperationGroup>;
  /** Required local operation names or foreign module_id/operation references. */
  operation_requires?: Record<string, string[]>;
  /**
   * The management operations this module accepts from a flow. An empty list
   * accepts none; leaving it out says nothing. It needs `flow-scopes/v1` or
   * `call-modes/v1` in `capabilities.provides`. The daemon drops an invalid list.
   */
  flow_operations?: string[];
  /**
   * Operations that are safe to run later, when a paired computer reconnects,
   * keyed by `tool:<name>` or `management:<name>`. It needs `scope-federated/v1`
   * in `capabilities.provides`. The daemon drops an invalid map.
   */
  operation_deferral?: Record<string, true>;
  /**
   * Management operations that the daemon may confirm without asking the person,
   * depending on its settings. Leaving it out says nothing. The daemon drops an
   * invalid list.
   */
  confirm_operations?: string[];
  /**
   * The part of `confirm_operations` that may also skip the question for a
   * terminal or a script. List only what the person can undo and what grants no
   * access. The daemon refuses HELLO when a name is missing from `confirm_operations`.
   */
  routine_operations?: string[];
  /** Entries this module asks other providers for, by provider. The provider owns each entry's schema. */
  provider_declarations?: ProviderDeclarations;
  /** Opaque rich-UI manifest descriptor relayed to `catalog.list`. */
  rich_ui?: RichUiDescriptor;
  /** Opaque per-role objects; each role owns its schema, and older daemons drop this field. */
  role_declarations?: Record<string, Record<string, unknown>>;
  /**
   * What the module does in chats, for the person to allow before anything
   * happens. An empty list says that it takes no part; leaving it out says
   * nothing. `SubcProvider.connect()` refuses a wrong shape with
   * `invalid_manifest`. Older daemons drop this field.
   */
  hooks?: ModuleHookInput[];
}

/**
 * Build provenance a module declares in its manifest; mirrors
 * `ManifestProvenance` in subc-protocol. Every field is optional and is left
 * off the wire when unset. Omit a field you cannot know rather than sending a
 * placeholder such as "unknown".
 */
export interface ManifestProvenance {
  build_git_sha?: string;
  /** Why `build_git_sha` is unavailable; an open set of reasons. */
  build_git_sha_absence_reason?: string;
  build_lock_digest?: string;
  /** The subc-protocol crate version this module's wire vocabulary matches. */
  wire_crate_version?: string;
  store_schema_version?: string;
  /**
   * Where the running module read its launch nonce from: `fd` (the pipe the
   * daemon hands over as descriptor 3) or `env` (the environment variable kept
   * while modules move to the pipe). A fact about the running process, not
   * the build. Filled in by the provider when left unset.
   */
  launch_nonce_source?: LaunchNonceSource;
}

export type ProviderRoleInput =
  | {
      role: "tool_provider";
      tools: ToolInput[];
      identity_scope: IdentityScope[];
      concurrency: Concurrency;
      emits_push: boolean;
      sub_supervises: boolean;
    }
  | {
      role: "pipeline_stage";
      stage: PipelineStageKind;
      applies_to: PipelineAppliesToInput;
      interface: string;
      declares_frozen_floor: boolean;
      needs_signals: string[];
      conformance_class: string;
    }
  | {
      role: "management_surface";
      operations: Omit<ManagementOperationInput, "title">[];
      config_schema: unknown;
      observability: ObservabilitySurfaceInput[];
      identity_scope: IdentityScope[];
      concurrency: Concurrency;
    }
  | {
      role: "internal_service";
      service_id: string;
      transport: InternalTransport;
      agent_facing: boolean;
      operations: string[];
    };

export interface ToolInput {
  name: string;
  description?: string;
  execution_mode: ExecutionMode;
  schema: unknown;
}

export interface PipelineAppliesToInput {
  provider: string;
  model: string;
}

export interface ManagementOperationInput {
  name: string;
  kind: ManagementOperationKind;
  /** Title emitted by managementSurfaceManifest in the top-level operation_titles map. */
  title?: string;
  /** One plain sentence saying what the operation does for the person. */
  description?: string;
}

export interface OperationGroup {
  title: string;
  description?: string;
  operations: string[];
}

export interface ObservabilitySurfaceInput {
  name: string;
  kind: ObservabilityKind;
}

export type ConsumerRoleInput =
  | { role: "tool_client"; of: string[] }
  | { role: "llm_client"; via: string; auth: string }
  | { role: "service_client"; of: string[] };

export interface BindingsInput {
  storage: StorageBindingInput;
  vault_grants: VaultGrantInput[];
  identity: IdentityBindingInput;
}

export interface StorageBindingInput {
  kind: StorageKind;
  scope: StorageScope;
  owns_schema: boolean;
}


export interface VaultGrantInput {
  secret: string;
  reason: string;
}

export interface IdentityBindingInput {
  requires: IdentityScope[];
  optional: IdentityScope[];
}

export interface ManagementSurfaceManifestOptions {
  moduleId: string;
  /** The module's own name to send in HELLO. */
  moduleName?: string;
  /** Lucide icon name to send in HELLO. */
  icon?: string;
  operations: Array<string | ManagementOperationInput>;
  moduleVersion?: string;
  concurrency?: Concurrency;
  operationGroups?: Record<string, OperationGroup>;
  operationRequires?: Record<string, string[]>;
}

/**
 * Per-request context handed to a provider handler. A unary handler ignores it and
 * just returns its response bytes; a streaming handler uses `emit` to push interim
 * events and `signal` to learn when the consumer cancelled or the route went away.
 */
export interface ProviderRequestContext {
  /** The immutable route generation that received this request. */
  readonly handle: RouteHandle;
  /**
   * Emit an interim event as a StreamData frame on this request's (channel, corr).
   * The consumer receives it via its subscription `onEvent`. A no-op once the
   * request has been aborted (cancelled or route-gone).
   */
  emit(body: Uint8Array, opts?: ProviderEmitOptions): Promise<void>;
  /** Aborts when the consumer sends Cancel for this request, or the route is torn down. */
  signal: AbortSignal;
  /**
   * The provider's current transport connection epoch: 1 on the initial connection,
   * +1 on each successful reconnect + re-registration. Read at the moment the handler
   * calls it (so it reflects any reconnect that happened while the handler ran). A
   * handler that reports connection liveness to its consumer (e.g. stamping the epoch
   * on a response so the consumer can detect a reconnect) should read it from here —
   * this is the single authoritative source of the transport epoch, so it can never
   * drift from a separately-maintained counter.
   */
  currentEpoch(): number;
}

/**
 * A request handler. Return a `Uint8Array` for a single Response (unary), or
 * `void` to end a streaming subscription with a StreamEnd terminal (after emitting
 * events via `ctx.emit`). Throwing produces an Error terminal.
 */
export type ProviderHandler = (
  handle: RouteHandle,
  body: Uint8Array,
  ctx: ProviderRequestContext,
) => Promise<Uint8Array | void> | Uint8Array | void;

export type ProviderHealthHandler = () => Promise<HealthReport> | HealthReport;

export type Principal =
  | { kind: "reserved"; module_id: string }
  | { kind: "direct" }
  | { kind: "unverified" };

export interface RouteBindRequest {
  handle: RouteHandle;
  target: RouteTarget;
  identity: BindIdentity;
  principal?: Principal;
  /** Absent on older daemons and for incomplete attestations; never infer caller.first_party from principal. */
  caller?: CallerAttestation;
  /** Consumer-declared reverse-request capabilities for this bind. This is a declaration, not a verified privilege; providers must treat an omitted field as no reverse-request capability. Known MCP method-family values today are "elicitation", "sampling", and "roots". */
  consumer_capabilities?: string[];
  /**
   * The versions of provider roles that the caller says it speaks, such as
   * `{ "tool-provider": "v1" }`. Use it to choose the wire shape. It is the
   * caller's own claim and grants nothing. Absent when the caller declared none.
   * The bind is refused, as described for `scope`, when a value isn't a string.
   */
  role_versions?: Record<string, string>;
  /** What the daemon's configured carrier module says about this route, unchanged. */
  admission_facts?: unknown;
  /**
   * Who is calling, stamped by the daemon: which agent, and whether the session
   * is a `head` or a `worker`. Absent means that the route has no attested
   * scope: it was opened without one, the daemon predates scopes, or the call
   * comes from a paired computer and this module doesn't provide
   * `scope-federated/v1`. The SDK never fills it in, so don't derive one from
   * `identity`, which the caller chooses. A module that needs a scope refuses
   * the bind.
   *
   * When the stamp is present but malformed, `onBind` isn't called: the SDK
   * refuses the bind with code `invalid_request`, names the wrong member in the
   * message, and keeps serving the other routes, as the Rust SDK does.
   */
  scope?: ScopeStamp;
  /**
   * How calls on this route are made. The SDK sets it on every bind; it is
   * optional only for requests you build yourself. The daemon sends it to
   * modules that provide `call-modes/v1`; otherwise it is derived from `scope`.
   * Refuse a value you don't know.
   */
  call_mode?: CallMode;
  /** Sent only to a module that provides `observed-peer/v1`. */
  observed_peer?: ObservedPeer;
  /** Sent only to a module that provides `operator-app/v1`. */
  operator_app?: OperatorApp;
  /** `production` for an attested phone build. Sent only to a module that provides `peer-build/v1`. */
  peer_build?: string;
  /** Sent on direct binds to a provider declaring `peer-confined/v1`. */
  confined?: PeerConfinement;
}

/** The members of a daemon's `route.bind` body as they arrive, before any of them is checked. */
interface RawRouteBind {
  route_channel?: unknown;
  epoch?: unknown;
  target?: unknown;
  identity?: unknown;
  principal?: unknown;
  caller?: unknown;
  consumer_capabilities?: unknown;
  role_versions?: unknown;
  admission_facts?: unknown;
  scope?: unknown;
  call_mode?: unknown;
  observed_peer?: unknown;
  operator_app?: unknown;
  peer_build?: unknown;
  confined?: unknown;
}

export interface ProviderEmitOptions {
  priority?: Priority;
  admissionClass?: AdmissionClass;
}

export type BindDecision =
  | boolean
  | {
      accept: boolean;
      code?: string;
      message?: string;
      /**
       * Machine-readable fields for a rejection code that defines them, such
       * as `bind_busy`'s `reason` and `retry_after_ms`. Sent as the error's
       * `detail`; the daemon relays it to the opener, so never put secrets here.
       */
      detail?: Record<string, unknown>;
    };

export type ProviderConnectionState =
  | { state: "connected"; epoch: number }
  | { state: "down"; cause: Error }
  | { state: "reconnecting"; attempt: number }
  | { state: "restored"; epoch: number };

export interface ResumeScopeSync {
  generation: number;
  scopes: readonly ScopeRecord[];
}

/** `undefined` means that no scope sync was attempted on this reconnect. */
export type ReconnectOutcome =
  | undefined
  | { ok: true; reply: ScopeSyncReply }
  | { ok: false; error: Error };

export interface SubcProviderConnectOptions {
  connectionFile: string;
  manifest: ManifestInput;
  handler: ProviderHandler;
  health?: ProviderHealthHandler;
  handshakeTimeoutMs?: number;
  controlOps?: string[] | null;
  /** Opt into configuration delivery without changing the module manifest. */
  config?: ModuleConfigOptions;
  /**
   * Accept or refuse a route. It may use the connection, for example to read a
   * setting: `onBind`, `onBound` and `onRouteGone` run beside the frame reader.
   * They run one after another for each route channel. For different channels
   * they can overlap, with at most 16 `onBind` calls at a time. A new connection
   * doesn't wait for callbacks of the one before it, so these can overlap, too.
   * It isn't called for a route that the daemon gave up before its turn came.
   */
  onBind?: (request: RouteBindRequest) => Promise<BindDecision> | BindDecision;
  /**
   * Runs only after an accepted bind ack is queued and the handle is installed.
   * The route's requests reach `handler` once it has finished, so it can prepare
   * what they need. Start work that goes on for the route's life without
   * returning its promise.
   */
  onBound?: (handle: RouteHandle) => void | Promise<void>;
  /**
   * The route is gone, or its bind failed after `onBind` was called. It runs only
   * after `onBind` and `onBound` of that route have finished, also when the
   * connection has ended in the meantime. When the daemon ends the connection,
   * the SDK waits up to 2 s for calls still running.
   */
  onRouteGone?: (handle: RouteHandle) => void | Promise<void>;
  /**
   * The daemon is draining the module. Normally it has stopped admitting routes.
   * When `accepting` is true, work still arrives: persist it before answering,
   * and call `drainReady()` when the long work has finished. Called once per
   * notice, independently of the frame reader; throws and rejections are contained.
   * GOODBYE and connection-end reporting wait at most 2 s for hooks to start,
   * not for them to finish. Hooks may still be running after serving ends.
   * The wall-clock deadline is "no later than", never a grant of time: the
   * daemon enforces its own monotonic ceiling, which can expire earlier.
   *
   * Background work the daemon cannot see holds a non-accepting drain open only when the
   * manifest declares a Busy self-signal anchored to health gauges. Report
   * those gauges above zero in health metrics until that work finishes. During
   * draining the daemon waits for every declared gauge to reach zero (a missing
   * gauge counts as busy), or for its deadline. A pending hook alone is not busy.
   */
  onDraining?: (reason: RouteCloseReason, deadline: Date, accepting: boolean) => void | Promise<void>;
  /** Opt a supervised Linux or macOS provider into announced daemon upgrades.
   * Every SDK copy in a process shares one registration owner. If an older copy created it without the
   * `rebind` and `unbind` methods a resume needs, opt-in is turned off and the daemon restarts the module instead. */
  liveUpgrade?: boolean;
  /** Return the full scope set to send first after resume. Outbound calls are still fenced here. */
  resumeScopeSync?: (provider: SubcProvider) => Promise<ResumeScopeSync | undefined>;
  /** Rebuild connection-local state after resume, while dispatch and configuration delivery run. */
  onReconnected?: (provider: SubcProvider, outcome: ReconnectOutcome) => void | Promise<void>;
  /** Backoff for provider reconnect after an unexpected socket drop. */
  reconnectBackoff?: ReconnectBackoff;
  /** Injectable sleep for timer-free reconnect and debounce tests. */
  sleep?: (ms: number) => Promise<void>;
  /** Milliseconds to wait before emitting restored after the provider re-registers following a reconnect. */
  restoredDebounceMs?: number;
  /**
   * Deadline budget (ms) without progress for reading a frame body after its
   * header arrives. Each incoming chunk pushes the deadline out again.
   * Defaults to 30,000 ms.
   */
  bodyReadTimeoutMs?: number;
  /** Callback that receives ProviderConnectionState events one at a time and in order. */
  onConnectionState?: (event: ProviderConnectionState) => void | Promise<void>;
  /**
   * The one-time launch nonce to echo in HELLO for a reserved module. Defaults to
   * the process's launch nonce (see `launchNonce`: the descriptor subc hands
   * over, or the `SUBC_LAUNCH_NONCE` environment copy), and `connect()` rejects
   * with code `launch_nonce_unavailable` when a named descriptor is refused.
   * Pass explicitly to override. Omitted from the wire when empty
   * (non-reserved modules).
   */
  launchNonce?: string;
  /**
   * Whether an unexpected connection drop starts a reconnect-and-re-register
   * cycle (`true`) or ends serving and resolves {@link SubcProvider.closed}
   * (`false`). Defaults to `false` when the process runs under the daemon's
   * supervision (`SUBC_MODULE_ID` is set and the process has a launch nonce,
   * the pair the daemon injects at spawn), since
   * the daemon owns a supervised module's restarts and waits for it to exit;
   * `true` otherwise, so plugins and other self-connecting providers keep
   * reconnecting. A daemon GOODBYE and `close()` end serving regardless.
   */
  reconnectOnDrop?: boolean;
}

interface NormalizedSubcProviderConnectOptions {
  connectionFile: string;
  manifest: ManifestInput;
  handler: ProviderHandler;
  health: ProviderHealthHandler;
  handshakeTimeoutMs?: number;
  controlOps?: string[] | null;
  config?: ModuleConfigOptions;
  onBind?: (request: RouteBindRequest) => Promise<BindDecision> | BindDecision;
  /** Runs only after an accepted bind ack is queued and the handle is installed. */
  onBound?: (handle: RouteHandle) => void | Promise<void>;
  onRouteGone?: (handle: RouteHandle) => void | Promise<void>;
  onDraining?: (reason: RouteCloseReason, deadline: Date, accepting: boolean) => void | Promise<void>;
  liveUpgrade: boolean;
  resumeScopeSync?: SubcProviderConnectOptions["resumeScopeSync"];
  onReconnected?: SubcProviderConnectOptions["onReconnected"];
  reconnectBackoff: ReconnectBackoff;
  sleep: (ms: number) => Promise<void>;
  restoredDebounceMs: number;
  bodyReadTimeoutMs?: number;
  onConnectionState?: (event: ProviderConnectionState) => void | Promise<void>;
  /** The launch nonce to echo in HELLO, already resolved against the environment. */
  launchNonce?: string;
  registrationChannel: boolean;
  prefixRegistration: boolean;
  reconnectOnDrop: boolean;
}

/** What one connection's frame reader shares with the work it starts. */
interface ControlState {
  undecodablePushLogged: boolean;
  drainingHooks: Set<Promise<void>>;
  /** Reports of closed routes that the module hasn't finished handling. */
  goneHooks: Set<Promise<void>>;
  /** One turn at a time for each route channel that has unfinished work. */
  routeWork: Map<unknown, AsyncPermitPool>;
  /** Bounds the `onBind` calls that run at the same time. */
  bindSlots: AsyncPermitPool;
  /** Binds whose `onBind` hasn't started, by channel and epoch. An abort gives one up. */
  unstartedBinds: Map<string, AbortController>;
}

interface OpenedProviderConnection {
  sock: SubcSocket;
  conn: ConnectionInfo;
  ack: ModuleHelloAckBody;
}

interface PendingProviderRequest {
  resolve: (frame: Frame) => void;
  reject: (error: Error) => void;
  timer: ReturnType<typeof setTimeout>;
  privateRefusal?: boolean;
}

interface ReconnectCycle {
  readonly generation: number;
  socket: SubcSocket | null;
  socketDied: boolean;
  superseded: boolean;
}

export interface ModuleHelloBody {
  manifest: Pick<ManifestInput, "module_id" | "module_version" | "protocol_ver" | "provides">
    & Partial<ManifestInput>;
  protocol_ver: number;
  control_ops: string[] | null;
  launch_nonce?: string;
  module_capabilities?: string[];
  /** Credential carried in place of a launch nonce on resume. Do not log. */
  resume_token?: string;
}

export interface ModuleHelloAckBody {
  negotiated_ver: number;
  subc_ops: string[];
  subc_capabilities: string[];
  /**
   * The module's resolved storage descriptor, present when the daemon's central
   * config configures managed storage. Carried opaquely (the wire crate has no
   * storage dependency); a module using managed storage reads this and hands it to
   * the storage library. Absent when no storage is configured.
   */
  storage?: unknown;
  /**
   * The daemon's machine id: 32 lowercase hex characters naming this machine.
   * A name, never an authority: nothing may admit a peer, grant trust or skip a
   * check because two messages carry the same value. Absent from a daemon that
   * predates the machine id.
   */
  machine_id?: string;
  /** Single-use credential for the next announced upgrade. Do not log. */
  resume_token?: string;
}

const MACHINE_ID_PATTERN = /^[0-9a-f]{32}$/;

/**
 * The machine id carried by a HELLO_ACK, or `undefined` when the daemon sent
 * none or sent a value that is not 32 lowercase hex characters. Never a
 * substitute: a module that sees `undefined` has no machine id to report.
 */
export function machineIdFromHelloAck(ack: ModuleHelloAckBody): string | undefined {
  const value: unknown = ack.machine_id;
  return typeof value === "string" && MACHINE_ID_PATTERN.test(value) ? value : undefined;
}

function newControlState(): ControlState {
  return {
    undecodablePushLogged: false,
    drainingHooks: new Set(),
    goneHooks: new Set(),
    routeWork: new Map(),
    bindSlots: new AsyncPermitPool(BIND_CAPACITY),
    unstartedBinds: new Map(),
  };
}

class AsyncPermitPool {
  private available: number;
  private readonly waiters = new Set<() => void>();

  constructor(private readonly capacity: number) {
    if (!Number.isInteger(capacity) || capacity <= 0) {
      throw new SubcProviderError("provider handler capacity must be a positive integer", "invalid_handler_capacity");
    }
    this.available = capacity;
  }

  /** Whether no permit is held. Nobody waits then either. */
  get idle(): boolean {
    return this.available === this.capacity;
  }

  /**
   * An abort ends the wait at once and leaves nothing of the waiter behind. It
   * can still come just after the permit was handed over, so check the signal.
   */
  async acquire(signal?: AbortSignal): Promise<() => void> {
    if (this.available > 0) {
      this.available -= 1;
      return this.releaseOnce();
    }

    await new Promise<void>((resolve, reject) => {
      const leave = (): void => {
        this.waiters.delete(proceed);
        reject(signal!.reason);
      };
      const proceed = (): void => {
        signal?.removeEventListener("abort", leave);
        resolve();
      };
      if (signal?.aborted) {
        leave();
        return;
      }
      this.waiters.add(proceed);
      signal?.addEventListener("abort", leave, { once: true });
    });
    return this.releaseOnce();
  }

  private releaseOnce(): () => void {
    let released = false;
    return () => {
      if (released) return;
      released = true;
      const [next] = this.waiters;
      if (next) {
        this.waiters.delete(next);
        next();
      } else {
        this.available += 1;
      }
    };
  }
}

export class SubcProviderError extends Error {
  constructor(
    message: string,
    readonly code?: string,
    readonly kind: SubcCallErrorKind = "terminal",
    /** Wire `ErrorBody.detail` carried verbatim (typed refusal payloads). */
    readonly detail?: unknown,
  ) {
    super(message);
  }
}

export function managementSurfaceManifest(opts: ManagementSurfaceManifestOptions): ManifestInput {
  const titles: [string, string][] = [];
  const operations = opts.operations.map((operation) => {
    if (typeof operation === "string") return { name: operation, kind: "query" as const };
    if (operation.title !== undefined) titles.push([operation.name, operation.title]);
    return {
      name: operation.name, kind: operation.kind,
      ...(operation.description === undefined ? {} : { description: operation.description }),
    };
  });

  return {
    module_id: opts.moduleId,
    ...(opts.moduleName === undefined ? {} : { module_name: opts.moduleName }),
    ...(opts.icon === undefined ? {} : { icon: opts.icon }),
    module_version: opts.moduleVersion ?? "0.0.0",
    protocol_ver: PROTOCOL_VERSION,
    trust_tier: "first_party",
    ...(titles.length > 0 ? { operation_titles: Object.fromEntries(titles) } : {}),
    ...(opts.operationGroups && Object.keys(opts.operationGroups).length > 0
      ? { operation_groups: opts.operationGroups } : {}),
    ...(opts.operationRequires && Object.keys(opts.operationRequires).length > 0
      ? { operation_requires: opts.operationRequires } : {}),
    provides: [
      {
        role: "management_surface",
        operations,
        config_schema: { type: "object" },
        observability: [],
        identity_scope: [],
        concurrency: opts.concurrency ?? "module_managed",
      },
    ],
    consumes: [],
    bindings: {
      storage: {
        kind: "sqlite",
        scope: "project",
        owns_schema: false,
      },
      vault_grants: [],
      identity: {
        requires: [],
        optional: [],
      },
    },
  };
}

export function jsonProviderHandler<Request = unknown, Response = unknown>(
  handler: (handle: RouteHandle, request: Request) => Promise<Response> | Response,
): ProviderHandler {
  return async (handle, body) => {
    const request = JSON.parse(Buffer.from(body).toString("utf8")) as Request;
    const response = await handler(handle, request);
    return encodeJson(response);
  };
}

export class SubcProvider {
  /**
   * Resolves exactly once, when this provider will serve no more: after the
   * daemon sends a channel-0 GOODBYE without an upgrade announcement, after
   * `close()`, and after a connection loss the provider will
   * not recover from (a drop under `reconnectOnDrop: false`, which is the
   * default for a supervised module, or a permanent reconnect failure). It
   * never rejects and stays pending while the provider is reconnecting.
   *
   * A supervised module should keep its process alive on this promise and
   * exit when it resolves, typically `await provider.closed; process.exit(0)`,
   * so the daemon's restart or shutdown does not wait for its drain deadline.
   * The SDK never exits the process itself.
   */
  readonly closed: Promise<void>;
  private resolveClosed: () => void = () => undefined;
  private closeStarted = false;
  private locallyClosed = false;
  private closedErr: Error | null = null;
  // Only the current connection's handlers are keyed by route and correlation
  // id. Retired upgrade handlers keep their cancellation signals but no routes.
  private readonly inflight = new Map<string, AbortController>();
  private readonly pending = new Map<string, PendingProviderRequest>();
  private readonly liveRoutes = new Map<number, RouteHandle>();
  /** Belongs to the current connection's frame reader. */
  private control = newControlState();
  private connectionToken = newConnectionToken();
  private nextCorr = HELLO_CORR + 1n;
  private subcOps: string[];
  /** Capabilities from the current connection's HELLO_ACK, including config.gate. */
  private currentSubcCapabilities: readonly string[];
  get subcCapabilities(): readonly string[] { return this.currentSubcCapabilities; }
  readonly config: ModuleConfig | undefined;
  private ingressEpochDropCount = 0;
  private requestGate = new AsyncPermitPool(DEFAULT_PROVIDER_HANDLER_CAPACITY);
  private reconnecting: ReconnectCycle | null = null;
  #resumeToken: string | undefined;
  private upgradeDeadline: number | undefined;
  private upgradeStop: AbortController | undefined;
  private resumedRegistrationOwner?: ReturnType<typeof registrationOwner>;
  private retiredData?: Set<AbortController>;
  private generation = 1;
  private connectionEpoch = 1;
  private stateQueue: Array<{ event: ProviderConnectionState; generation?: number; reconnect?: ReconnectCycle }> = [];
  private drainingStateQueue = false;
  private restoredDebounceToken = 0;

  /**
   * The resolved storage descriptor the daemon delivered in HELLO_ACK, or
   * `undefined` when no managed storage is configured. A module that persists
   * hands this to the storage library.
   */
  storage: unknown;

  /**
   * The daemon's machine id from HELLO_ACK, or `undefined` when the daemon did
   * not send one (it predates the machine id) or sent a malformed value. Read
   * `undefined` as "the daemon has not named this machine", never as "no
   * machine", and never mint a substitute. The id is a name, never an
   * authority: nothing may grant trust because two parties report the same one.
   */
  machineId: string | undefined;

  private constructor(
    private sock: SubcSocket,
    private currentConn: ConnectionInfo,
    private readonly opts: NormalizedSubcProviderConnectOptions,
    ack: ModuleHelloAckBody,
  ) {
    this.subcOps = ack.subc_ops;
    this.currentSubcCapabilities = Object.freeze([...(ack.subc_capabilities ?? [])]);
    this.config = opts.config ? new ModuleConfig({
      capabilities: () => this.subcCapabilities,
      epoch: () => this.currentEpoch(),
      request: (body) => this.controlCall(body),
      checkSendAllowed: () => this.checkUpgradeFence(),
    }, opts.config) : undefined;
    this.storage = ack.storage;
    this.machineId = machineIdFromHelloAck(ack);
    this.#resumeToken = opts.liveUpgrade ? resumeTokenFromAck(ack) : undefined;
    this.closed = new Promise<void>((resolve) => {
      this.resolveClosed = resolve;
    });
    void this.readLoop(sock, this.generation);
    this.enqueueConnectionState({ state: "connected", epoch: this.connectionEpoch });
  }

  /** Number of nonzero-channel ingress frames rejected by endpoint validation. */
  get droppedIngressFrames(): number {
    return this.ingressEpochDropCount;
  }

  get conn(): ConnectionInfo {
    return this.currentConn;
  }

  currentEpoch(): number {
    return this.connectionEpoch;
  }

  /** Whether the current connection advertised support for structured operator reviews. */
  supportsOperatorReview(): boolean {
    return !this.closeStarted && !this.closedErr && !this.reconnecting && this.upgradeDeadline === undefined
      && this.advertisesControlOp(OPERATOR_CONFIRM_REVIEW_CAPABILITY);
  }

  /** Read the daemon's current review surface hints. */
  async operatorReviewReady(): Promise<OperatorReviewReadyReply> {
    this.checkControlSendAllowed();
    const op = "operator.review_ready";
    if (!this.advertisesControlOp(op)) {
      throw new SubcProviderError(`${op} is not supported by the daemon`, "not_supported", "not_sent");
    }
    const reply = await this.controlCall({ op }) as Partial<OperatorReviewReadyReply>;
    if (typeof reply.desktop !== "boolean" || typeof reply.paired_devices !== "boolean") {
      throw new SubcProviderError(`invalid ${op} reply`, "protocol_error");
    }
    return { op, desktop: reply.desktop, paired_devices: reply.paired_devices };
  }

  /**
   * Tell the service who changed a settings file, so that the person who approves the change
   * sees the name. Only the Agent Foundational Toolkit may send this; the service refuses others with
   * `caller_forbidden`. `false` means that the service doesn't watch the file, or that the note
   * changes nothing. Never retried: a change whose note is lost counts as somebody else's.
   */
  async configEditNote(note: ConfigEditNote): Promise<boolean> {
    this.checkControlSendAllowed();
    const op = "config.edit_note";
    if (!this.advertisesControlOp(op)) {
      throw new SubcProviderError(`${op} is not supported by the daemon`, "not_supported", "not_sent");
    }
    const { recorded } = await this.controlCall({ ...note, op }) as { recorded?: unknown };
    if (typeof recorded !== "boolean") {
      throw new SubcProviderError(`invalid ${op} reply`, "protocol_error");
    }
    return recorded;
  }

  /**
   * Confirm one unchanged write on this route using only the legacy summary. Never retried.
   * `words` is the same question as a phrase object of `cortexkit-causes`, for the person's language.
   * Its English text must be exactly the summary. A service that doesn't read phrases isn't sent any.
   */
  async confirmOperator(summary: string, route: RouteHandle, operation?: string, words?: unknown): Promise<void> {
    await this.confirmOperatorRequest(route, operation, { summary }, words);
  }

  /**
   * Confirm one unchanged review on this route. Never retried or downgraded to a summary.
   * `words` is the review's title as a phrase object, as for `confirmOperator`.
   */
  async confirmOperatorReview(
    review: OperatorReview, route: RouteHandle, operation?: string, words?: unknown,
  ): Promise<OperatorReviewConfirmation> {
    this.checkControlSendAllowed();
    if (!this.supportsOperatorReview()) {
      throw new SubcProviderError("operator review is not supported by the daemon", "not_supported", "not_sent");
    }

    let snapshot: OperatorReview;
    try {
      snapshot = JSON.parse(JSON.stringify(review)) as OperatorReview;
      if (typeof snapshot?.title !== "string") throw new Error();
    } catch {
      // An omitted review (including one removed by toJSON) would ask for a different confirmation.
      throw new SubcProviderError("invalid operator review document", "invalid_control_body", "not_sent");
    }

    const reply = await this.confirmOperatorRequest(route, operation, { summary: snapshot.title, review: snapshot }, words);
    const confirmed = readOperatorReviewConfirmation(reply);
    if (!confirmed) throw new SubcProviderError("invalid operator review confirmation", "protocol_error");
    return confirmed;
  }

  private async confirmOperatorRequest(
    route: RouteHandle,
    operation: string | undefined,
    content: { summary: string; review?: OperatorReview },
    words: unknown,
  ): Promise<unknown> {
    this.checkControlSendAllowed();
    this.assertLiveHandle(route);
    const op = "operator.confirm";
    const isReview = content.review !== undefined;
    if (!isReview && !this.advertisesControlOp(op)) {
      throw new SubcProviderError(`${op} is not supported by the daemon`, "not_supported", "not_sent");
    }
    if (operation !== undefined && (typeof operation !== "string" || operation.length === 0)) {
      throw new SubcProviderError("invalid operator confirmation operation", "invalid_control_body", "not_sent");
    }
    const bytes = encodeJson({
      op, route_channel: route.channel, route_epoch: route.epoch, ...content,
      ...(operation === undefined ? {} : { kind: "operation", operation }),
      ...(words !== undefined && this.subcCapabilities.includes("operator-confirm-words/v1") ? { words } : {}),
    });
    const response = await this.sendControlRequest(op, bytes, {
      timeoutMs: OPERATOR_CONFIRM_TIMEOUT_MS, withdrawOnTimeout: true, privateRefusal: isReview,
    });
    try {
      if (response.header.ty === FrameType.Response) {
        const reply = parseJson(response.body) as { op?: unknown; outcome?: unknown } | null;
        if (reply?.op === op && reply.outcome === "confirmed") return reply;
      }
    } catch {
      // A malformed reply can contain review text; never include its body in the error.
    }
    throw new SubcProviderError(`invalid ${op} reply`, "protocol_error");
  }

  private advertisesControlOp(op: string): boolean {
    return Array.isArray(this.subcOps) && this.subcOps.includes(op);
  }

  /** Replace this owner's scope set. Omitted scopes end; per-record refusals remain reply data. */
  async scopeSync(generation: number, scopes: readonly ScopeRecord[]): Promise<ScopeSyncReply> {
    return this.sendScopeSync({ generation, scopes });
  }

  private async sendScopeSync({ generation, scopes }: ResumeScopeSync, firstAfterResume = false): Promise<ScopeSyncReply> {
    const reply = await this.scopeControl("scope.sync", () => ({
      op: "scope.sync", generation: scopeInteger(generation), scopes: scopes.map(scopeRecordWire),
    }), firstAfterResume);
    return { generation: reply.generation, results: reply.results, ended: reply.ended ?? [] };
  }

  /** Apply a delta after scopeSync on this connection; unnamed scopes remain live. */
  async scopeApply(generation: number, upsert: readonly ScopeRecord[], end: readonly ScopeEnd[]): Promise<ScopeApplyReply> {
    const reply = await this.scopeControl("scope.apply", () => ({
      op: "scope.apply", generation: scopeInteger(generation), upsert: upsert.map(scopeRecordWire), end: end.map(scopeEndWire),
    }));
    return { generation: reply.generation, results: reply.results, end_results: reply.end_results!, ended: reply.ended ?? [] };
  }

  private async scopeControl(op: "scope.sync" | "scope.apply", body: () => object, firstAfterResume = false): Promise<ScopeSyncReply & { end_results?: ScopeEndResult[] }> {
    if (!firstAfterResume) this.checkUpgradeFence();
    if (this.closedErr) throw this.closedErr;
    if (this.reconnecting) throw new SubcProviderError("provider is reconnecting", "connection_lost", "not_sent");
    if (!this.subcOps.includes(op)) throw new SubcProviderError(`${op} is not supported by the daemon`, "not_supported", "not_sent");
    let bytes: Uint8Array;
    try {
      bytes = encodeJson(body());
    } catch (error) {
      throw new SubcProviderError(String(error), "invalid_control_body", "not_sent");
    }
    const corr = this.allocateCorr();
    const key = `0:0:${corr}`;
    const frame = buildFrame(FrameType.Request, controlFlags(), 0, 0, corr, bytes);
    const response = await new Promise<Frame>((resolve, reject) => {
      const timer = setTimeout(() => {
        if (this.pending.delete(key)) reject(new SubcProviderError(`${op} timed out; the mutation may have applied`, "request_timeout"));
      }, CONTROL_REQUEST_TIMEOUT_MS);
      const pending = { resolve, reject, timer };
      this.pending.set(key, pending);
      this.sendOn(this.sock, this.generation, frame).catch((error) => {
        if (this.pending.get(key) !== pending) return;
        this.pending.delete(key);
        clearTimeout(pending.timer);
        reject(error instanceof Error ? error : new SubcProviderError(String(error)));
      });
    });
    try {
      const reply = parseJson(response.body) as ScopeSyncReply & { op: string; end_results?: ScopeEndResult[] };
      if (reply.op !== op || !Number.isSafeInteger(reply.generation) || !Array.isArray(reply.results)
        || (op === "scope.apply" && !Array.isArray(reply.end_results))
        || (reply.ended !== undefined && !Array.isArray(reply.ended))) throw new Error("unexpected scope reply");
      return reply;
    } catch {
      throw new SubcProviderError(`invalid ${op} reply`, "protocol_error");
    }
  }

  /** Tell the daemon an accepting drain is ready to close admission and restart. */
  async drainReady(): Promise<void> {
    if (!this.subcCapabilities.includes("accepting-drain/v1")) {
      throw new SubcProviderError("accepting drains are not supported by the daemon", "not_supported", "not_sent");
    }
    await this.controlCall({ op: "module.drain_ready" });
  }

  /** Replace the work summary, at most once per second. An older daemon receives nothing. */
  async drainWaiting(waiting: readonly DrainWaitingWork[], more?: number): Promise<boolean> {
    if (!this.subcCapabilities.includes("drain-waiting/v1")) return false;
    await this.controlCall({ op: "module.drain_waiting", waiting, more });
    return true;
  }

  /**
   * Ask the daemon for one planned restart of this module. Use
   * `declaration_changed` for new settings, or `os_permission_granted` when
   * only a new process can use a permission a person granted. Reasons are open
   * strings of at most 64 bytes. The restart's record keeps the latest reason.
   *
   * `true` means that the restart is scheduled. The module goes on working and
   * must not exit by itself: the daemon drains and restarts it when nothing
   * stands in the way. Permission requests allow three restarts in ten minutes,
   * apart from the one allowed for other reasons. Several waiting requests
   * become one restart that counts toward each limit they use. Older daemons
   * that support the operation accept the permission reason but apply the old
   * limit of one restart in ten minutes for all reasons. `false` means that the
   * daemon doesn't support the operation. Nothing was sent. A refusal throws
   * with the daemon's code, such as `restart_self_refused`.
   *
   * Don't use this to get rid of a fault. Exit instead, so that the daemon
   * counts it.
   */
  async restartSelf(reason: "declaration_changed" | "os_permission_granted" | (string & {})): Promise<boolean> {
    this.checkControlSendAllowed();
    const op = "module.restart_self";
    if (!this.advertisesControlOp(op)) return false;
    const reply = await this.controlCall({ op, reason }) as { state?: unknown };
    if (typeof reply.state !== "string") throw new SubcProviderError(`invalid ${op} reply`, "protocol_error");
    return true;
  }

  private checkControlSendAllowed(): void {
    this.checkUpgradeFence();
    if (this.closedErr) throw this.closedErr;
    if (this.reconnecting) throw new SubcProviderError("provider is reconnecting", "connection_lost", "not_sent");
  }

  private async controlCall(body: object): Promise<unknown> {
    this.checkControlSendAllowed();
    const op = (body as { op: string }).op;
    const response = await this.sendControlRequest(op, encodeJson(body));
    const reply = parseJson(response.body) as { op?: string };
    if (!reply || reply.op !== op) throw new SubcProviderError(`invalid ${op} reply`, "protocol_error");
    return reply;
  }

  private sendControlRequest(
    op: string,
    bytes: Uint8Array,
    { timeoutMs = CONTROL_REQUEST_TIMEOUT_MS, withdrawOnTimeout = false, privateRefusal = false } = {},
  ): Promise<Frame> {
    const { sock, generation } = this;
    const corr = this.allocateCorr();
    const key = `0:0:${corr}`;
    const frame = buildFrame(FrameType.Request, controlFlags(), 0, 0, corr, bytes);
    return new Promise<Frame>((resolve, reject) => {
      const timer = setTimeout(() => {
        if (this.pending.get(key) !== pending) return;
        this.pending.delete(key);
        if (withdrawOnTimeout) {
          const cancel = buildFrame(FrameType.Cancel, controlFlags(), 0, 0, corr, new Uint8Array(0));
          void this.sendOn(sock, generation, cancel).catch(() => undefined);
        }
        reject(new SubcProviderError(`${op} timed out`, "request_timeout"));
      }, timeoutMs);
      const pending = { resolve, reject, timer, privateRefusal };
      this.pending.set(key, pending);
      this.sendOn(sock, generation, frame).catch((error) => {
        if (this.pending.get(key) !== pending) return;
        this.pending.delete(key);
        clearTimeout(timer);
        reject(error);
      });
    });
  }

  /**
   * Send a reverse request on exactly one installed route generation. If no
   * answer comes in time, the consumer is told to withdraw the question.
   */
  async request(handle: RouteHandle, body: Uint8Array, opts: RequestOptions = {}): Promise<Uint8Array> {
    this.checkUpgradeFence();
    this.assertLiveHandle(handle);
    const { sock, generation } = this;
    const corr = this.allocateCorr();
    const key = routeKey(handle, corr);
    const timeoutMs = opts.timeoutMs ?? WRITE_TIMEOUT_MS;
    const frame = buildFrame(
      FrameType.Request,
      buildFlags(
        false,
        opts.priority ?? Priority.Interactive,
        false,
        opts.admissionClass ?? AdmissionClass.Normal,
      ),
      handle.channel,
      handle.epoch,
      corr,
      body,
    );
    return await new Promise<Uint8Array>((resolve, reject) => {
      const timer = setTimeout(() => {
        if (this.pending.get(key) !== pending) return;
        this.pending.delete(key);
        // Take the question back, so that nobody answers what no longer counts.
        const cancel = buildFrame(FrameType.Cancel, controlFlags(), handle.channel, handle.epoch, corr, new Uint8Array(0));
        void this.sendOn(sock, generation, cancel).catch(() => undefined);
        reject(new SubcProviderError("reverse request timed out", "request_timeout"));
      }, timeoutMs);
      const pending = {
        resolve: (response: Frame) => resolve(response.body),
        reject,
        timer,
      };
      this.pending.set(key, pending);
      this.sendOn(sock, generation, frame).catch((error) => {
        if (this.pending.get(key) !== pending) return;
        this.pending.delete(key);
        clearTimeout(pending.timer);
        reject(error instanceof Error ? error : new SubcProviderError(String(error)));
      });
    });
  }

  /** Emit an unsolicited Push after onBound has published the route. */
  async push(handle: RouteHandle, body: Uint8Array, opts: ProviderEmitOptions = {}): Promise<void> {
    this.checkUpgradeFence();
    this.assertLiveHandle(handle);
    await this.sendOn(
      this.sock,
      this.generation,
      buildFrame(
        FrameType.Push,
        buildFlags(
          false,
          opts.priority ?? Priority.Interactive,
          false,
          opts.admissionClass ?? AdmissionClass.Normal,
        ),
        handle.channel,
        handle.epoch,
        0n,
        body,
      ),
    );
  }

  cancel(handle: RouteHandle, corr: bigint): void {
    this.checkUpgradeFence();
    this.assertLiveHandle(handle);
    this.sendOn(
      this.sock,
      this.generation,
      buildFrame(FrameType.Cancel, controlFlags(), handle.channel, handle.epoch, corr, new Uint8Array(0)),
    ).catch(() => undefined);
  }

  closeRoute(handle: RouteHandle): void {
    this.checkUpgradeFence();
    this.assertLiveHandle(handle);
    this.liveRoutes.delete(handle.channel);
    this.abortHandle(handle);
    this.sendOn(
      this.sock,
      this.generation,
      buildFrame(FrameType.Goodbye, controlFlags(), handle.channel, handle.epoch, 0n, new Uint8Array(0)),
    ).catch(() => undefined);
  }

  /** Read the connection file, authenticate as a client, register the manifest with HELLO, and serve frames. */
  static async connect(opts: SubcProviderConnectOptions): Promise<SubcProvider> {
    if (opts.manifest.protocol_ver !== PROTOCOL_VERSION) {
      throw new SubcProviderError(
        `manifest protocol_ver ${opts.manifest.protocol_ver} does not match client protocol ${PROTOCOL_VERSION}`,
        "invalid_manifest",
      );
    }

    // HELLO is built after the socket opens; refuse bad declarations before that.
    if (opts.manifest.capabilities !== undefined) normalizeCapabilities(opts.manifest.capabilities);
    if (opts.manifest.hooks !== undefined) normalizeHooks(opts.manifest.hooks);

    const normalized = await normalizeProviderConnectOptions(opts);
    const opened = await SubcProvider.openConnection(normalized);
    const provider = new SubcProvider(opened.sock, opened.conn, normalized, opened.ack);
    const owner = registrationOwner();
    if (normalized.registrationChannel) {
      owner.bind((body) => provider.controlCall(body), () => provider.checkUpgradeFence());
      void provider.closed.then(() => {
        owner.broker?.close();
        if (!provider.locallyClosed) {
          // An unrequested clean exit is a stop to the supervisor. Only the
          // daemon's channel-0 GOODBYE should stop rather than restart a module.
          const goodbye = provider.closedErr instanceof SubcProviderError && provider.closedErr.code === "connection_closed";
          setImmediate(() => process.exit(goodbye ? 0 : 1));
        }
      });
    }
    if (provider.upgradeDeadline === undefined) await provider.config?.refresh();
    return provider;
  }

  async close(): Promise<void> {
    if (!this.closeStarted) {
      this.locallyClosed = true;
      this.endServing(new SubcProviderError("provider closed", "provider_closed"));
      const sock = this.sock;
      try {
        await sendFrame(sock, buildFrame(FrameType.Goodbye, controlFlags(), 0, 0, 0n, new Uint8Array(0)));
      } catch {
        // The daemon may already have closed the connection; close() remains best-effort.
      } finally {
        sock.close();
        this.finishClosed();
      }
    }
    await this.closed;
  }

  private static async openConnection(
    opts: NormalizedSubcProviderConnectOptions,
    onSocket?: (sock: SubcSocket) => void,
  ): Promise<OpenedProviderConnection> {
    const conn = await readConnectionFile(opts.connectionFile);
    const deadline = Date.now() + (opts.handshakeTimeoutMs ?? DEFAULT_HANDSHAKE_TIMEOUT_MS);
    const endpoint = conn.endpoints[0]!;
    let claim: string | undefined;
    if (opts.prefixRegistration) {
      try { claim = await registrationOwner().mintPrefix(opts.manifest.module_id, deadline); }
      catch (error) {
        if (!(error instanceof ClaimError) || error.code !== "claim_prefix_refused") {
          const code = (error as {code?: string}).code ?? "unknown";
          throw new SubcProviderError(`prefix registration for module ${JSON.stringify(opts.manifest.module_id)} failed: ${code}`, code);
        }
        // The daemon alone decides prefix membership. An unrelated id remains
        // a plain TCP provider only when the owner explicitly refuses its prefix.
      }
    }
    const inherited = opts.registrationChannel ? registrationOwner().take(opts.manifest.module_id) : undefined;
    const sock = inherited ?? await SubcSocket.connect(endpoint.host, endpoint.port, deadline);
    try {
      onSocket?.(sock);
      await authenticateClient(sock, conn, deadline);
      if (claim !== undefined) await presentClaim(sock, claim, deadline);
      await sendFrame(sock, buildHelloFrame(opts));
      const ack = await expectHelloAck(sock, deadline);
      return { sock, conn, ack };
    } catch (err) {
      sock.close();
      throw err;
    }
  }

  private async readLoop(sock: SubcSocket, generation: number): Promise<void> {
    const control = this.control = newControlState();
    try {
      for (;;) {
        const frame = await sock.readFrame(Number.POSITIVE_INFINITY, {
          afterHeaderMs: this.opts.bodyReadTimeoutMs ?? BODY_READ_TIMEOUT_MS,
        });
        const keepGoing = await this.dispatch(frame, sock, generation, control);
        if (!keepGoing) {
          if (this.sock === sock && this.generation === generation) {
            if (!this.handleUpgradeEnd(sock, generation, control)) {
              this.endServing(new SubcProviderError("daemon closed provider connection", "connection_closed"));
            }
          }
          break;
        }
      }
    } catch (error) {
      await this.handleConnectionError(error, sock, generation, control);
    } finally {
      // Nobody waits for these binds any more, and their bodies shouldn't stay.
      for (const bind of control.unstartedBinds.values()) bind.abort();
      if (this.sock === sock && this.generation === generation) {
        sock.close();
        if (this.closeStarted) this.finishClosed();
      }
    }
  }

  private async handleConnectionError(error: unknown, sock: SubcSocket, generation: number, control: ControlState): Promise<void> {
    await this.waitForHooks(control.drainingHooks);
    await this.waitForHooks(control.goneHooks);
    if (this.sock !== sock || this.generation !== generation || this.closeStarted) return;
    if ((error instanceof SocketClosedError || errorCode(error) === "ECONNRESET" || errorCode(error) === "EPIPE")
      && this.handleUpgradeEnd(sock, generation, control)) return;
    this.handleUnexpectedDrop(sock, generation, error instanceof Error ? error : new SubcProviderError(String(error)));
  }

  private async dispatch(frame: Frame, sock: SubcSocket, generation: number, control: ControlState = newControlState()): Promise<boolean> {
    let handle: RouteHandle | null = null;
    if (frame.header.channel !== 0) {
      handle = this.liveRoutes.get(frame.header.channel) ?? null;
      if (!handle || handle.epoch !== frame.header.epoch) {
        if (frame.header.ty === FrameType.Goodbye) {
          const unstarted = control.unstartedBinds.get(bindKey(frame.header.channel, frame.header.epoch));
          if (unstarted) {
            unstarted.abort();
            // The bind also proves that the channel's older route has ended.
            if (handle && handle.epoch < frame.header.epoch) this.endRoute(handle, control);
            return true;
          }
          if (control.routeWork.has(frame.header.channel)) {
            this.closeRouteAfterBind(frame, sock, generation, control);
            return true;
          }
        }
        this.ingressEpochDropCount += 1;
        return true;
      }
    }

    {
      const pendingKey = handle ? routeKey(handle, frame.header.corr) : `0:${frame.header.epoch}:${frame.header.corr}`;
      const pending = this.pending.get(pendingKey);
      if (pending) {
        if (handle && (frame.header.ty === FrameType.Push || frame.header.ty === FrameType.StreamData)) return true;
        if (frame.header.ty === FrameType.Response || frame.header.ty === FrameType.StreamEnd) {
          this.pending.delete(pendingKey);
          clearTimeout(pending.timer);
          pending.resolve(frame);
          return true;
        }
        if (frame.header.ty === FrameType.Error) {
          this.pending.delete(pendingKey);
          clearTimeout(pending.timer);
          pending.reject(providerErrorFromFrame(frame, pending.privateRefusal));
          return true;
        }
      }
    }

    switch (frame.header.ty) {
      case FrameType.Ping:
        if (frame.header.channel === 0) {
          await this.sendOn(
            sock,
            generation,
            buildFrameWithVersion(
              frame.header.ver,
              FrameType.Pong,
              frame.header.flags,
              0,
              0,
              frame.header.corr,
              new Uint8Array(0),
            ),
          );
        }
        return true;
      case FrameType.Push:
        if (frame.header.channel === 0) this.handleControlPush(frame, control);
        return true;
      case FrameType.Goodbye:
        await this.waitForHooks(control.drainingHooks);
        if (!handle) {
          await this.waitForHooks(control.goneHooks);
          return false;
        }
        this.endRoute(handle, control);
        return true;
      case FrameType.Cancel:
        if (handle) this.inflight.get(routeKey(handle, frame.header.corr))?.abort();
        return true;
      case FrameType.Request:
        if (frame.header.channel === 0) {
          // The reader goes on, because the module's callbacks may wait for a frame
          // that only the reader can deliver.
          void this.handleControlRequest(frame, sock, generation, control)
            .catch((error) => this.handleConnectionError(error, sock, generation, control));
        } else if (handle) {
          void this.handleDataRequest(frame, handle, sock, generation, control).catch((error) => {
            if (!this.closeStarted && this.sock === sock && this.generation === generation) {
              console.warn("SubcProvider handler failed after its request was dispatched", error);
            }
          });
        }
        return true;
      default:
        return true;
    }
  }

  private handleControlPush(frame: Frame, control: ControlState): void {
    let body: { op?: unknown; reason?: unknown; deadline_ms?: unknown; project_id?: unknown; reconnect_by_ms?: unknown; accepting?: unknown };
    try {
      body = JSON.parse(Buffer.from(frame.body).toString("utf8"));
      if (body?.op === "module.upgrading") {
        if (this.#resumeToken !== undefined) this.upgradeDeadline ??= resumeDeadline(body.reconnect_by_ms);
        return;
      }
      if (body?.op === "config.changed" && this.config) {
        if (body.project_id !== undefined && typeof body.project_id !== "string") {
          throw new Error("invalid config.changed project_id");
        }
        if (this.upgradeDeadline === undefined) void this.config.refresh(body.project_id);
        return;
      }
      if (body === null || body.op !== "module.draining" || typeof body.reason !== "string" ||
          typeof body.deadline_ms !== "number" || !Number.isInteger(body.deadline_ms) || body.deadline_ms < 0) {
        throw new Error("invalid module control command");
      }
    } catch (error) {
      if (!control.undecodablePushLogged) {
        control.undecodablePushLogged = true;
        console.warn("SubcProvider ignoring undecodable channel-0 Push; further warnings suppressed on this connection", error);
      }
      return;
    }
    const deadline = new Date(body.deadline_ms as number);
    // Out-of-range wall clocks expire now rather than granting extra drain time.
    if (Number.isNaN(deadline.getTime())) deadline.setTime(Date.now());
    let markStarted!: () => void;
    const started = new Promise<void>((resolve) => { markStarted = resolve; });
    control.drainingHooks.add(started);
    // A separate microtask runs the hook through its first await, without waiting
    // for its completion on the reader. JavaScript hooks must not block synchronously.
    void Promise.resolve().then(() => {
      try {
        const result = this.opts.onDraining?.(parseRouteCloseReason(body.reason), deadline, body.accepting === true);
        void Promise.resolve(result).catch((error) => {
          console.warn("SubcProvider draining callback failed", error);
        });
      } catch (error) {
        console.warn("SubcProvider draining callback failed", error);
      } finally {
        markStarted();
        control.drainingHooks.delete(started);
      }
    });
  }

  private async waitForHooks(hooks: Set<Promise<void>>): Promise<void> {
    if (hooks.size === 0) return;
    let timer: ReturnType<typeof setTimeout> | undefined;
    try {
      await Promise.race([
        Promise.all(hooks),
        new Promise<void>((resolve) => { timer = setTimeout(resolve, HOOK_WAIT_LIMIT_MS); }),
      ]);
    } finally {
      clearTimeout(timer);
    }
  }

  /**
   * Runs a route's callbacks beside the frame reader, after all earlier work of
   * the same channel. Channels don't wait for each other. An abort of `signal`
   * takes work that is still waiting out of the queue.
   */
  private async queueRouteWork(
    control: ControlState,
    channel: unknown,
    work: () => Promise<void>,
    signal?: AbortSignal,
  ): Promise<void> {
    let turns = control.routeWork.get(channel);
    if (!turns) control.routeWork.set(channel, turns = new AsyncPermitPool(1));
    const release = await turns.acquire(signal);
    try {
      await work();
    } finally {
      release();
      if (turns.idle) control.routeWork.delete(channel);
    }
  }

  private endRoute(handle: RouteHandle, control: ControlState): void {
    this.liveRoutes.delete(handle.channel);
    this.abortHandle(handle);
    this.queueRouteGone(handle, control);
  }

  private queueRouteGone(handle: RouteHandle, control: ControlState): void {
    this.trackGoneHook(control, this.queueRouteWork(control, handle.channel, () => this.reportRouteGone(handle)));
  }

  /** A GOODBYE that arrives while the module's `onBind` is still deciding about the route. */
  private closeRouteAfterBind(frame: Frame, sock: SubcSocket, generation: number, control: ControlState): void {
    const { channel, epoch } = frame.header;
    this.trackGoneHook(control, this.queueRouteWork(control, channel, async () => {
      const handle = this.liveRoutes.get(channel);
      if (handle?.epoch !== epoch || !this.isCurrentConnection(sock, generation)) {
        this.ingressEpochDropCount += 1;
        return;
      }
      this.liveRoutes.delete(channel);
      this.abortHandle(handle);
      await this.reportRouteGone(handle);
    }));
  }

  private trackGoneHook(control: ControlState, hook: Promise<void>): void {
    control.goneHooks.add(hook);
    void hook.finally(() => control.goneHooks.delete(hook));
  }

  /** Contain callback failures so consumer setup cannot tear down unrelated routes. */
  private async reportRouteBound(handle: RouteHandle): Promise<void> {
    if (!this.opts.onBound) return;
    try {
      await this.opts.onBound(handle);
    } catch (error) {
      console.warn("SubcProvider bound callback failed", error);
    }
  }

  /** Contain callback failures so route teardown cannot end the connection. */
  private async reportRouteGone(handle: RouteHandle): Promise<void> {
    if (!this.opts.onRouteGone || routesReportedGone.has(handle)) return;
    routesReportedGone.add(handle);
    try {
      await this.opts.onRouteGone(handle);
    } catch (error) {
      console.warn("SubcProvider route-gone callback failed", error);
    }
  }

  private abortHandle(handle: RouteHandle): void {
    const prefix = `${handle.channel}:${handle.epoch}:`;
    for (const [key, controller] of this.inflight) {
      if (key.startsWith(prefix)) controller.abort();
    }
    for (const [key, pending] of this.pending) {
      if (!key.startsWith(prefix)) continue;
      this.pending.delete(key);
      clearTimeout(pending.timer);
      pending.reject(new StaleRouteHandleError(handle));
    }
  }

  private abortGeneration(): void {
    this.abortAllInflight();
    this.rejectPendingRequests(new SubcProviderError("provider connection dropped", "connection_dropped"));
    const routes = [...this.liveRoutes.values()];
    this.liveRoutes.clear();
    // In the lost connection's own order, because an `onBound` can still be running.
    for (const route of routes) this.queueRouteGone(route, this.control);
  }

  private rejectPendingRequests(error: Error): void {
    for (const [key, pending] of this.pending) {
      this.pending.delete(key);
      clearTimeout(pending.timer);
      pending.reject(error);
    }
  }

  private abortAllInflight(): void {
    for (const controller of this.inflight.values()) controller.abort();
    for (const controller of this.retiredData ?? []) controller.abort();
    this.retiredData?.clear();
  }

  /** Settles when a bind has been answered and its `onBound` has finished. Never await it on the reader. */
  private async handleControlRequest(frame: Frame, sock: SubcSocket, generation: number, control: ControlState = newControlState()): Promise<void> {
    const request = parseJson(frame.body) as RawRouteBind & { op?: string };
    if (request.op === HEALTH_CHECK_OP) {
      void this.handleHealthRequest(frame, sock, generation).catch((error) => {
        if (!this.closeStarted && this.sock === sock && this.generation === generation) {
          console.warn("SubcProvider health handler failed after its request was dispatched", error);
        }
      });
      return;
    }
    if (request.op === "config.review" && this.config) {
      // Review callbacks must not block the reader that resolves module RPCs.
      void this.config.review(request).then(
        (reply) => this.sendOn(sock, generation, buildFrameWithVersion(frame.header.ver,
          FrameType.Response, controlFlags(), 0, 0, frame.header.corr, encodeJson(reply))),
        () => this.sendError(frame, "config_review_failed", "configuration review failed", controlFlags(), sock, generation),
      ).catch(() => undefined);
      return;
    }
    if (request.op !== "route.bind") {
      throw new SubcProviderError(`unsupported module control request ${request.op ?? "<missing op>"}`);
    }
    const key = bindKey(request.route_channel, request.epoch);
    const unstarted = new AbortController();
    control.unstartedBinds.set(key, unstarted);
    const started = (): void => {
      if (control.unstartedBinds.get(key) === unstarted) control.unstartedBinds.delete(key);
    };
    try {
      await this.queueRouteWork(control, request.route_channel,
        () => this.bindRoute(frame, sock, generation, request, control, unstarted.signal, started), unstarted.signal);
    } catch (error) {
      if (!unstarted.signal.aborted) throw error;
    } finally {
      started();
    }
  }

  /** `givenUp` can only abort until `started` is called. */
  private async bindRoute(
    frame: Frame,
    sock: SubcSocket,
    generation: number,
    request: RawRouteBind,
    control: ControlState,
    givenUp: AbortSignal,
    started: () => void,
  ): Promise<void> {
    if (givenUp.aborted || !this.isCurrentConnection(sock, generation)) return;
    // Read before the stale route below is torn down, so a refused bind changes nothing.
    let stamped: Pick<RouteBindRequest, "role_versions" | "scope" | "call_mode">;
    try {
      const role_versions = readRoleVersions(request.role_versions);
      const scope = readScopeStamp(request.scope);
      stamped = {
        ...(role_versions === undefined ? {} : { role_versions }),
        ...(scope === undefined ? {} : { scope }),
        call_mode: readCallMode(request.call_mode, scope),
      };
    } catch (error) {
      await this.sendError(
        frame,
        "invalid_request",
        `route.bind could not be decoded by this module: ${error instanceof Error ? error.message : String(error)}`,
        controlFlags(),
        sock,
        generation,
      );
      return;
    }
    const boundChannel = numberField(request.route_channel, "route_channel");
    const boundEpoch = numberField(request.epoch, "epoch");
    // Implicit-replace rule (wire spec 3.3.0): the daemon never rebinds a live
    // channel, but its route-gone GOODBYE to modules is best-effort, so a bind can
    // arrive for a channel this endpoint still believes installed. A strictly
    // higher epoch proves the daemon freed the old binding: tear the stale install
    // down locally and proceed. Equal or lower epoch is a protocol violation the
    // daemon cannot produce: reject the bind.
    const stale = this.liveRoutes.get(boundChannel);
    if (stale) {
      if (boundEpoch <= stale.epoch) {
        await this.sendError(
          frame,
          "route_rejected",
          `route.bind epoch ${boundEpoch} does not supersede installed epoch ${stale.epoch} on channel ${boundChannel}`,
          controlFlags(),
          sock,
          generation,
        );
        return;
      }
      this.liveRoutes.delete(stale.channel);
      this.abortHandle(stale);
      await this.reportRouteGone(stale);
      if (!this.isCurrentConnection(sock, generation)) return;
    }
    const tentative = createRouteHandle(boundChannel, boundEpoch, this.connectionToken);
    const bindRequest: RouteBindRequest = {
      handle: tentative,
      target: request.target as RouteTarget,
      identity: request.identity as BindIdentity,
      principal: request.principal as Principal | undefined,
      caller: readCaller(request.caller),
      consumer_capabilities: request.consumer_capabilities as string[] | undefined,
      ...(request.admission_facts === undefined || request.admission_facts === null
        ? {}
        : { admission_facts: request.admission_facts }),
      ...stamped,
      ...readBindPeerFacts(request),
    };

    const releaseSlot = await control.bindSlots.acquire(givenUp);
    if (givenUp.aborted || !this.isCurrentConnection(sock, generation)) {
      releaseSlot();
      return;
    }
    started();
    let decision: BindDecision | undefined;
    try {
      // Also awaited after the connection has ended: onBind may still prepare
      // what onRouteGone has to clean up.
      decision = await (async () => this.opts.onBind?.(bindRequest))().finally(releaseSlot);
    } catch (error) {
      try {
        await this.sendError(
          frame,
          "route_rejected",
          error instanceof Error ? error.message : String(error),
          controlFlags(),
          sock,
          generation,
        );
      } finally {
        await this.reportRouteGone(tentative);
      }
      return;
    }
    if (!this.isCurrentConnection(sock, generation)) {
      await this.reportRouteGone(tentative);
      return;
    }
    const rejection = bindRejection(decision);
    if (rejection) {
      try {
        await this.sendError(
          frame,
          rejection.code,
          rejection.message,
          controlFlags(),
          sock,
          generation,
          rejection.detail,
        );
      } finally {
        await this.reportRouteGone(tentative);
      }
      return;
    }

    // The reader keeps reading, and the route's first frame can arrive before the
    // write below is reported finished. It must find the route installed.
    this.liveRoutes.set(tentative.channel, tentative);
    try {
      await this.sendOn(
        sock,
        generation,
        buildFrameWithVersion(
          frame.header.ver,
          FrameType.Response,
          controlFlags(),
          0,
          0,
          frame.header.corr,
          encodeJson({ op: "route.bind" }),
        ),
      );
    } catch (error) {
      if (this.isLiveHandle(tentative)) {
        this.liveRoutes.delete(tentative.channel);
        this.abortHandle(tentative);
      }
      await this.reportRouteGone(tentative);
      throw error;
    }

    if (!this.isLiveHandle(tentative)) {
      await this.reportRouteGone(tentative);
      return;
    }
    await this.reportRouteBound(tentative);
  }

  private async handleDataRequest(
    frame: Frame,
    handle: RouteHandle,
    sock: SubcSocket,
    generation: number,
    control?: ControlState,
  ): Promise<void> {
    const { corr, ver } = frame.header;
    const key = routeKey(handle, corr);
    const controller = new AbortController();
    this.inflight.set(key, controller);
    const context: ProviderRequestContext = {
      handle,
      signal: controller.signal,
      currentEpoch: () => this.connectionEpoch,
      emit: async (eventBody, options = {}) => {
        if (!this.isCurrentConnection(sock, generation)) return;
        this.assertLiveHandle(handle);
        if (controller.signal.aborted) return;
        await this.sendOn(
          sock,
          generation,
          buildFrameWithVersion(
            ver,
            FrameType.StreamData,
            buildFlags(
              false,
              options.priority ?? Priority.Interactive,
              false,
              options.admissionClass ?? AdmissionClass.Normal,
            ),
            handle.channel,
            handle.epoch,
            corr,
            eventBody,
          ),
        );
      },
    };
    const dataFlags = buildFlags(false, Priority.Interactive, false);
    let releasePermit: (() => void) | undefined;
    waitingRequests.add(controller);
    try {
      // onBound may still be preparing what the handler needs. A cancelled
      // request, or one whose route has ended, waits for neither of the two.
      if (control?.routeWork.has(handle.channel)) {
        await this.queueRouteWork(control, handle.channel, async () => undefined, controller.signal);
      }
      releasePermit = await (this.requestGate ?? new AsyncPermitPool(DEFAULT_PROVIDER_HANDLER_CAPACITY)).acquire(controller.signal);
      waitingRequests.delete(controller);
      if (controller.signal.aborted) {
        await this.sendError(frame, "cancelled", "request cancelled", dataFlags, sock, generation);
        return;
      }
      const body = await this.opts.handler(handle, frame.body, context);
      if (controller.signal.aborted) {
        await this.sendError(frame, "cancelled", "request cancelled", dataFlags, sock, generation);
        return;
      }
      this.assertLiveHandle(handle);
      if (body === undefined) {
        await this.sendOn(
          sock,
          generation,
          buildFrameWithVersion(
            ver,
            FrameType.StreamEnd,
            dataFlags,
            handle.channel,
            handle.epoch,
            corr,
            new Uint8Array(0),
          ),
        );
      } else if (body instanceof Uint8Array) {
        await this.sendOn(
          sock,
          generation,
          buildFrameWithVersion(
            ver,
            FrameType.Response,
            dataFlags,
            handle.channel,
            handle.epoch,
            corr,
            body,
          ),
        );
      } else {
        throw new SubcProviderError("provider handler must return a Uint8Array or void", "invalid_handler_response");
      }
    } catch (error) {
      if (error instanceof StaleRouteHandleError) return;
      if (controller.signal.aborted) {
        await this.sendError(frame, "cancelled", "request cancelled", dataFlags, sock, generation);
        return;
      }
      await this.sendError(
        frame,
        error instanceof SubcProviderError && error.code ? error.code : "handler_error",
        error instanceof Error ? error.message : String(error),
        dataFlags,
        sock,
        generation,
      );
    } finally {
      releasePermit?.();
      if (this.inflight.get(key) === controller) this.inflight.delete(key);
      this.retiredData?.delete(controller);
    }
  }

  private async handleHealthRequest(frame: Frame, sock: SubcSocket, generation: number): Promise<void> {
    const { corr, ver } = frame.header;
    const key = `control:${generation}:${corr}`;
    const controller = new AbortController();
    this.inflight.set(key, controller);
    // No slot is taken: the daemon restarts a module that doesn't answer in time,
    // and full slots only mean that the module is busy.
    try {
      const report = await this.opts.health();
      if (controller.signal.aborted) return;
      await this.sendOn(
        sock,
        generation,
        buildFrameWithVersion(
          ver,
          FrameType.Response,
          controlFlags(),
          0,
          0,
          corr,
          encodeJson({
            op: HEALTH_CHECK_OP,
            status: report.status,
            ...(report.detail === undefined ? {} : { detail: report.detail }),
            ...(report.metrics === undefined ? {} : { metrics: report.metrics }),
            ...(report.summary === undefined ? {} : { summary: report.summary }),
            ...(isHealthCauseList(report.causes) ? { causes: report.causes } : {}),
          }),
        ),
      );
    } catch (error) {
      if (controller.signal.aborted) return;
      await this.sendError(
        frame,
        error instanceof SubcProviderError && error.code ? error.code : "health_error",
        error instanceof Error ? error.message : String(error),
        controlFlags(),
        sock,
        generation,
      );
    } finally {
      if (this.inflight.get(key) === controller) this.inflight.delete(key);
    }
  }

  private async sendError(
    frame: Frame,
    code: string,
    message: string,
    flags: number,
    sock: SubcSocket,
    generation: number,
    detail?: Record<string, unknown>,
  ): Promise<void> {
    if (frame.header.channel !== 0) {
      const handle = this.liveRoutes.get(frame.header.channel);
      if (!handle || handle.epoch !== frame.header.epoch || !this.isLiveHandle(handle)) return;
    }
    await this.sendOn(
      sock,
      generation,
      buildFrameWithVersion(
        frame.header.ver,
        FrameType.Error,
        flags,
        frame.header.channel,
        frame.header.epoch,
        frame.header.corr,
        // Omitted detail keeps the error body's bytes unchanged.
        encodeJson(detail === undefined ? { code, message } : { code, message, detail }),
      ),
    );
  }

  private async sendOn(sock: SubcSocket, generation: number, frame: Frame): Promise<void> {
    if (!this.isCurrentConnection(sock, generation)) return;
    await sendFrame(sock, frame);
  }

  private isCurrentConnection(sock: SubcSocket, generation: number): boolean {
    return this.sock === sock && this.generation === generation && !this.closeStarted && !this.closedErr;
  }

  private checkUpgradeFence(): void {
    if (this.upgradeDeadline !== undefined && !this.closeStarted) {
      throw new SubcProviderError("provider is reconnecting after a daemon upgrade", "daemon_upgrade", "not_sent");
    }
  }

  private handleUpgradeEnd(sock: SubcSocket, generation: number, control: ControlState): boolean {
    const deadline = this.upgradeDeadline;
    const token = this.#resumeToken;
    if (deadline === undefined || token === undefined || !this.isCurrentConnection(sock, generation)) return false;

    this.upgradeStop?.abort();
    const stop = new AbortController();
    this.upgradeStop = stop;
    this.cancelRestoredDebounce();
    const nextGeneration = ++this.generation;
    sock.close();
    // Written calls that received a terminal frame already settled in dispatch.
    // Still-pending calls cannot be retried: the old daemon may have delivered them.
    const cause = new SubcProviderError("provider connection dropped for a daemon upgrade", "connection_dropped", "outcome_unknown");
    this.rejectPendingRequests(cause);
    this.config?.pauseForUpgrade();
    for (const [key, controller] of this.inflight) {
      if (key.startsWith(`control:${generation}:`) || waitingRequests.has(controller)) controller.abort();
      else (this.retiredData ??= new Set()).add(controller);
    }
    this.inflight.clear();
    const routes = [...this.liveRoutes.values()];
    this.liveRoutes.clear();
    for (const route of routes) this.queueRouteGone(route, control);
    this.enqueueConnectionState({ state: "down", cause });
    void this.resumeUpgrade(deadline, token, stop, nextGeneration);
    return true;
  }

  private async resumeUpgrade(deadline: number, token: string, stop: AbortController, generation: number): Promise<void> {
    try {
      const owner = registrationOwner();
      if (!registrationOwnerSupportsResume(owner)) throw new Error("registration owner does not support resume");
      const hello = buildHelloFrame(this.opts, token);
      const opened = await untilResumeDeadline(deadline, stop.signal, async (signal) => {
        for (let attempt = 1; ; attempt++) {
          signal.throwIfAborted();
          this.enqueueConnectionState({ state: "reconnecting", attempt }, generation);
          const next = performance.now() + 100;
          try {
            return await SubcProvider.openResume(this.opts, hello, deadline, signal);
          } catch (error) {
            signal.throwIfAborted();
            if (!isRetryableResumeError(error)) throw error;
          }
          const remaining = next - performance.now();
          if (remaining > 0) await raceAbort(this.opts.sleep(remaining), signal);
        }
      });
      if (stop.signal.aborted || this.closeStarted || this.generation !== generation) {
        opened.sock.close();
        return;
      }
      const epoch = this.replaceConnection(opened);
      this.requestGate = new AsyncPermitPool(DEFAULT_PROVIDER_HANDLER_CAPACITY);
      owner.rebind((body) => this.controlCall(body), () => this.checkUpgradeFence());
      this.resumedRegistrationOwner = owner;

      let outcome: Promise<ReconnectOutcome> = Promise.resolve(undefined);
      try {
        const sync = this.opts.resumeScopeSync && await raceAbort(this.opts.resumeScopeSync(this), stop.signal);
        if (!this.isCurrentConnection(opened.sock, generation)) return;
        if (sync) {
          // sendScopeSync hands the frame to the socket synchronously, before
          // dispatch can send a Pong or configuration can declare itself.
          outcome = this.sendScopeSync(sync, true).then(
            (reply) => ({ ok: true, reply }),
            (error) => ({ ok: false, error: asError(error) }),
          );
        }
      } catch (error) {
        outcome = Promise.resolve({ ok: false, error: asError(error) });
      }
      if (!this.isCurrentConnection(opened.sock, generation)) return;
      this.upgradeDeadline = undefined;
      void this.readLoop(opened.sock, generation);
      this.config?.resumeAfterUpgrade();
      void this.config?.refresh();
      this.scheduleRestored(generation, epoch);
      const result = await outcome;
      if (this.isCurrentConnection(opened.sock, generation)) {
        try {
          if (this.opts.onReconnected) await raceAbort(Promise.resolve(this.opts.onReconnected(this, result)), stop.signal);
        } catch {
          if (!stop.signal.aborted) console.warn("SubcProvider reconnect callback failed");
        }
      }
    } catch {
      // Don't print errors from a handshake that carried a resume credential.
      if (!this.closeStarted && this.generation === generation) {
        this.failFatal(new SubcProviderError("provider could not resume after a daemon upgrade", "connection_dropped"));
      }
    } finally {
      if (this.upgradeStop === stop) this.upgradeStop = undefined;
    }
  }

  private static async openResume(
    opts: NormalizedSubcProviderConnectOptions, hello: Frame, deadline: number, signal: AbortSignal,
  ): Promise<OpenedProviderConnection> {
    const conn = await readConnectionFileWithLocalEndpoint(opts.connectionFile);
    signal.throwIfAborted();
    if (conn.localEndpoint?.kind !== "unix") throw new SubcProviderError("no Unix endpoint", LOCAL_ENDPOINT_CLIENTS_ONLY);
    const remaining = () => deadline - performance.now();
    if (remaining() <= 0) throw new SocketTimeoutError("resume deadline expired");
    const wallDeadline = Date.now() + Math.min(remaining(), opts.handshakeTimeoutMs ?? DEFAULT_HANDSHAKE_TIMEOUT_MS);
    const sock = await SubcSocket.connectLocal(conn.localEndpoint.path, wallDeadline, signal);
    const abort = () => sock.close();
    signal.addEventListener("abort", abort, { once: true });
    try {
      signal.throwIfAborted();
      await authenticateClient(sock, conn, wallDeadline);
      await writeBorrowed(sock, encodeFrame(hello), wallDeadline);
      const ack = await expectHelloAck(sock, wallDeadline, true);
      signal.throwIfAborted();
      if (remaining() <= 0) throw new SocketTimeoutError("resume deadline expired");
      return { sock, conn, ack };
    } catch (error) {
      sock.close();
      throw error;
    } finally {
      signal.removeEventListener("abort", abort);
    }
  }

  private handleUnexpectedDrop(sock: SubcSocket, generation: number, cause: Error): void {
    if (this.closeStarted || this.sock !== sock || this.generation !== generation) return;
    if (!this.opts.reconnectOnDrop || this.resumedRegistrationOwner || this.upgradeDeadline !== undefined) {
      // Serving ends with the connection: resolve `closed` so the module can
      // exit instead of re-registering behind its supervisor's back.
      this.failFatal(cause);
      return;
    }
    this.cancelRestoredDebounce();
    this.abortGeneration();
    this.generation += 1;
    sock.close();
    this.scheduleReconnectAfterDrop(cause, this.generation, sock);
  }

  private scheduleReconnectAfterDrop(cause: Error, generation: number, droppedSocket: SubcSocket): void {
    if (this.closeStarted) return;

    const previous = this.reconnecting;
    if (previous) {
      if (!this.shouldSupersedeReconnect(previous, generation, droppedSocket)) return;
      previous.superseded = true;
      previous.socket?.close();
    }

    const cycle: ReconnectCycle = {
      generation,
      socket: null,
      socketDied: false,
      superseded: false,
    };
    this.reconnecting = cycle;
    this.enqueueConnectionState({ state: "down", cause });
    void this.reconnectWithRetry(cycle)
      .catch((err) => {
        if (this.isCurrentReconnect(cycle) && !this.closeStarted) {
          this.failFatal(err instanceof Error ? err : new SubcProviderError(String(err)));
        }
      })
      .finally(() => {
        if (this.isCurrentReconnect(cycle)) this.reconnecting = null;
      });
  }

  private async reconnectWithRetry(cycle: ReconnectCycle): Promise<void> {
    let attempt = 0;
    let delay = this.opts.reconnectBackoff.baseMs;

    for (;;) {
      if (!this.isCurrentReconnect(cycle)) return;
      if (this.closeStarted) throw new SubcProviderError("provider closed");

      cycle.socket = null;
      cycle.socketDied = false;
      attempt += 1;
      this.enqueueReconnectState(cycle, attempt);
      try {
        const opened = await SubcProvider.openConnection(this.opts, (sock) => {
          if (!this.isCurrentReconnect(cycle)) {
            sock.close();
            return;
          }
          cycle.socket = sock;
        });
        if (!this.isCurrentReconnect(cycle) || this.closeStarted) {
          opened.sock.close();
          if (this.closeStarted) throw new SubcProviderError("provider closed");
          return;
        }

        const epoch = this.replaceConnection(opened);
        void this.readLoop(opened.sock, cycle.generation);
        this.reconnecting = null;
        void this.config?.refresh();
        if (this.reconnecting !== null) {
          throw new SubcProviderError("reconnect state must clear before restored", "reconnect_state");
        }
        this.scheduleRestored(cycle.generation, epoch);
        return;
      } catch (err) {
        if (!this.isCurrentReconnect(cycle)) return;
        if (cycle.socket) cycle.socketDied = true;
        if (this.closeStarted) throw err;
        if (!isProviderReconnectTransient(err)) throw err;
        // Providers retry transient failures indefinitely by design (a module
        // keeps trying until closed; only permanent errors fail-fatal), so an
        // auth mismatch heals as soon as the daemon settles and a retry re-reads
        // the rotated connection file.
        await this.opts.sleep(delay);
        delay = Math.min(delay * 2, this.opts.reconnectBackoff.capMs);
      }
    }
  }

  private isCurrentReconnect(cycle: ReconnectCycle): boolean {
    return !cycle.superseded && this.reconnecting === cycle && this.generation === cycle.generation;
  }

  private shouldSupersedeReconnect(cycle: ReconnectCycle, generation: number, droppedSocket: SubcSocket): boolean {
    return cycle.generation < generation || cycle.socketDied || cycle.socket === droppedSocket;
  }

  private enqueueReconnectState(cycle: ReconnectCycle, attempt: number): void {
    if (!this.isCurrentReconnect(cycle)) return;
    this.enqueueConnectionState({ state: "reconnecting", attempt }, cycle.generation, cycle);
  }

  private replaceConnection(opened: OpenedProviderConnection): number {
    this.sock.close();
    this.sock = opened.sock;
    this.currentConn = opened.conn;
    this.storage = opened.ack.storage;
    this.machineId = machineIdFromHelloAck(opened.ack);
    this.#resumeToken = this.opts.liveUpgrade ? resumeTokenFromAck(opened.ack) : undefined;
    this.subcOps = opened.ack.subc_ops;
    this.currentSubcCapabilities = Object.freeze([...(opened.ack.subc_capabilities ?? [])]);
    this.closedErr = null;
    this.connectionEpoch += 1;
    this.connectionToken = newConnectionToken();
    this.liveRoutes.clear();
    this.nextCorr = HELLO_CORR + 1n;
    return this.connectionEpoch;
  }

  private scheduleRestored(generation: number, epoch: number): void {
    if (!this.opts.onConnectionState) return;
    const token = ++this.restoredDebounceToken;
    void this.opts
      .sleep(this.opts.restoredDebounceMs)
      .then(() => {
        if (
          token === this.restoredDebounceToken &&
          !this.closeStarted &&
          this.sock &&
          this.generation === generation &&
          this.connectionEpoch === epoch
        ) {
          this.enqueueConnectionState({ state: "restored", epoch }, generation);
        }
      })
      .catch((err) => {
        if (token === this.restoredDebounceToken && !this.closeStarted) {
          console.warn("SubcProvider restored debounce timer failed", err);
        }
      });
  }

  private cancelRestoredDebounce(): void {
    this.restoredDebounceToken += 1;
  }

  private enqueueConnectionState(event: ProviderConnectionState, generation?: number, reconnect?: ReconnectCycle): void {
    if (!this.opts.onConnectionState) return;
    this.stateQueue.push({ event, generation, reconnect });
    if (!this.drainingStateQueue) void this.drainConnectionStateQueue();
  }

  private async drainConnectionStateQueue(): Promise<void> {
    if (this.drainingStateQueue) return;
    this.drainingStateQueue = true;
    try {
      while (this.stateQueue.length > 0) {
        const queued = this.stateQueue[0]!;
        if (
          this.closeStarted ||
          (queued.generation !== undefined && queued.generation !== this.generation) ||
          queued.reconnect?.superseded
        ) {
          this.stateQueue.shift();
          continue;
        }

        const { event } = queued;
        try {
          await this.opts.onConnectionState?.(event);
          this.stateQueue.shift();
        } catch (err) {
          if (event.state === "restored") {
            console.warn("SubcProvider restored callback failed; retrying delivery", err);
            await pauseBeforeStateRetry();
            continue;
          }
          console.warn("SubcProvider connection-state callback failed", err);
          this.stateQueue.shift();
        }
      }
    } finally {
      this.drainingStateQueue = false;
      if (this.stateQueue.length > 0) void this.drainConnectionStateQueue();
    }
  }

  private isLiveHandle(handle: RouteHandle): boolean {
    return belongsToConnection(handle, this.connectionToken) && this.liveRoutes.get(handle.channel) === handle;
  }

  private assertLiveHandle(handle: RouteHandle): void {
    if (!this.isLiveHandle(handle)) throw new StaleRouteHandleError(handle);
  }

  private allocateCorr(): bigint {
    const maximum = 0xffff_ffff_ffff_ffffn;
    if (this.nextCorr > maximum) {
      const error = new SubcProviderError("channel-0 correlation id allocator exhausted", "corr_exhausted");
      this.handleUnexpectedDrop(this.sock, this.generation, error);
      throw error;
    }
    const corr = this.nextCorr;
    this.nextCorr += 1n;
    return corr;
  }

  private failFatal(err: Error): void {
    this.endServing(err);
    this.sock.close();
    this.finishClosed();
  }

  /** End work before closing the socket, which cannot settle requests on its own. */
  private endServing(err: Error): void {
    this.config?.close();
    this.upgradeStop?.abort();
    this.#resumeToken = undefined;
    this.resumedRegistrationOwner?.unbind();
    if (!this.closedErr) this.closedErr = err;
    this.closeStarted = true;
    this.cancelRestoredDebounce();
    this.rejectPendingRequests(this.closedErr);
    this.abortAllInflight();
    this.liveRoutes.clear();
  }

  private finishClosed(): void {
    this.resolveClosed();
  }
}

/** Also takes the members of a bind that hasn't been checked yet. */
function bindKey(channel: unknown, epoch: unknown): string {
  return `${channel}:${epoch}`;
}

function routeKey(handle: RouteHandle, corr: bigint): string {
  return `${handle.channel}:${handle.epoch}:${corr}`;
}

function asError(error: unknown): Error {
  return error instanceof Error ? error : new Error(String(error));
}

function providerErrorFromFrame(frame: Frame, privateRefusal = false): SubcProviderError {
  try {
    const body = parseJson(frame.body) as { code?: string; message?: string; detail?: unknown };
    return new SubcProviderError(
      privateRefusal ? "operator review was refused" : body.message ?? "subc error",
      body.code,
      isEstablishedRouteDead(frame.header.flags, body.code) ? "not_sent" : "terminal",
      body.detail,
    );
  } catch {
    if (privateRefusal) return new SubcProviderError("invalid operator review refusal", "protocol_error");
    return new SubcProviderError(Buffer.from(frame.body).toString("utf8") || "subc error");
  }
}

function nonEmpty(value: string | undefined): string | undefined {
  return value && value.length > 0 ? value : undefined;
}

function registrationOwnerSupportsResume(owner: ReturnType<typeof registrationOwner>): boolean {
  // SDK copies share one registration owner even when they come from different releases.
  return typeof owner.rebind === "function" && typeof owner.unbind === "function";
}

function warnLegacyRegistrationOwner(): void {
  const globals = globalThis as typeof globalThis & { [legacyRegistrationOwnerWarning]?: boolean };
  if (globals[legacyRegistrationOwnerWarning]) return;
  globals[legacyRegistrationOwnerWarning] = true;
  console.warn("SubcProvider live upgrade disabled: an older SDK copy owns the registration channel");
}

async function normalizeProviderConnectOptions(opts: SubcProviderConnectOptions): Promise<NormalizedSubcProviderConnectOptions> {
  if (opts.config?.anchorRetryMs !== undefined && (!Number.isInteger(opts.config.anchorRetryMs)
    || opts.config.anchorRetryMs < 1 || opts.config.anchorRetryMs > 30000)) throw new Error("anchorRetryMs must be 1..30000");
  const owner = registrationOwner();
  const envModuleId = nonEmpty(process.env[SUBC_MODULE_ID_ENV]);
  // Adoption is process-wide, but only the launched id takes the channel.
  // Extra providers use its broker, even when they start before the owner.
  const launchIdentity = envModuleId === undefined || envModuleId === opts.manifest.module_id;
  owner.adopt();
  const registrationChannel = launchIdentity && owner.supervised;
  const prefixRegistration = !launchIdentity && owner.supervised;
  // The nonce comes from the process-wide accessor, which reads the daemon's
  // descriptor at most once. A refused descriptor fails the connect, unless the
  // caller supplied the nonce itself, in which case it only means "not
  // supervised".
  let processNonce: string | undefined;
  if (owner.supervised) {
    if (opts.launchNonce !== undefined) throw new SubcProviderError("channel registration cannot override identity", "claim_identity_conflict");
  } else if (opts.launchNonce === undefined) {
    try {
      processNonce = (await processLaunchNonce())?.value;
    } catch (error) {
      if (isLaunchNonceError(error)) throw launchNonceUnavailable(error);
      throw error;
    }
  } else {
    processNonce = (await launchNonceOrUndefinedAsync())?.value;
  }
  const envLaunchNonce = nonEmpty(processNonce);
  const launchNonce = nonEmpty(opts.launchNonce ?? envLaunchNonce);
  // Every provider in a launched process keeps the no-reconnect default.
  const supervised = owner.supervised || !launchIdentity || (envModuleId !== undefined && envLaunchNonce !== undefined);
  let liveUpgrade = opts.liveUpgrade === true && launchIdentity && (registrationChannel || launchNonce !== undefined)
    && (process.platform === "linux" || process.platform === "darwin");
  if (liveUpgrade && !registrationOwnerSupportsResume(owner)) {
    warnLegacyRegistrationOwner();
    liveUpgrade = false;
  }
  return {
    connectionFile: opts.connectionFile,
    manifest: opts.manifest,
    handler: opts.handler,
    health: opts.health ?? (() => ({ status: "ok" })),
    handshakeTimeoutMs: opts.handshakeTimeoutMs,
    controlOps: opts.config ? [...new Set([...(opts.controlOps ?? []), "config.review"])] : opts.controlOps,
    config: opts.config,
    onBind: opts.onBind,
    onBound: opts.onBound,
    onRouteGone: opts.onRouteGone,
    onDraining: opts.onDraining,
    liveUpgrade,
    resumeScopeSync: opts.resumeScopeSync,
    onReconnected: opts.onReconnected,
    reconnectBackoff: opts.reconnectBackoff ?? DEFAULT_RECONNECT_BACKOFF,
    sleep: opts.sleep ?? ((ms) => new Promise((resolve) => setTimeout(resolve, ms))),
    restoredDebounceMs: opts.restoredDebounceMs ?? DEFAULT_RESTORED_DEBOUNCE_MS,
    bodyReadTimeoutMs: opts.bodyReadTimeoutMs,
    onConnectionState: opts.onConnectionState,
    launchNonce,
    registrationChannel,
    prefixRegistration,
    reconnectOnDrop: registrationChannel ? false : opts.reconnectOnDrop ?? !supervised,
  };
}

function normalizedControlOps(controlOps: string[] | null | undefined): string[] | null {
  if (controlOps === null) return null;
  const merged = new Set(controlOps ?? []);
  merged.add(HEALTH_CHECK_OP);
  return [...merged];
}

/**
 * The typed HELLO failure for a refused launch-nonce descriptor. The message
 * matches the Rust SDK's `SubcModuleError::LaunchNonce`; `detail.kind` and
 * `cause` carry the accessor's error.
 */
function launchNonceUnavailable(error: LaunchNonceError): SubcProviderError {
  const wrapped = new SubcProviderError(
    `launch nonce unavailable: ${error.message}`,
    "launch_nonce_unavailable",
    "terminal",
    { kind: error.kind },
  );
  wrapped.cause = error;
  return wrapped;
}

function buildHelloFrame(opts: NormalizedSubcProviderConnectOptions, resumeToken?: string): Frame {
  return buildFrame(
    FrameType.Hello,
    controlFlags(),
    0,
    0,
    HELLO_CORR,
    encodeModuleHello({
      manifest: normalizeManifest(opts.manifest, opts.launchNonce),
      protocol_ver: PROTOCOL_VERSION,
      control_ops: normalizedControlOps(opts.controlOps),
      launch_nonce: resumeToken === undefined ? opts.launchNonce : undefined,
      module_capabilities: opts.liveUpgrade ? [LIVE_UPGRADE_CAPABILITY] : undefined,
      resume_token: resumeToken,
    }),
  );
}

/** @internal Keep the old field order and omit empty capabilities, as Rust does. */
export function encodeModuleHello(body: ModuleHelloBody): Uint8Array {
  return encodeJson({
    manifest: body.manifest,
    protocol_ver: body.protocol_ver,
    control_ops: body.control_ops,
    launch_nonce: body.launch_nonce,
    module_capabilities: body.module_capabilities?.length ? body.module_capabilities : undefined,
    resume_token: body.resume_token,
  });
}

function resumeTokenFromAck(ack: ModuleHelloAckBody): string | undefined {
  return typeof ack.resume_token === "string" && /^[A-Za-z0-9_-]{43}$/.test(ack.resume_token) ? ack.resume_token : undefined;
}

function isRetryableResumeError(err: unknown): boolean {
  if (err instanceof SubcProviderError) return err.code === LOCAL_ENDPOINT_CLIENTS_ONLY;
  if (err instanceof AuthError || err instanceof SocketClosedError || err instanceof SocketTimeoutError) return true;
  const code = errorCode(err);
  return code === "ENOENT" || code === "ECONNREFUSED" || code === "ECONNRESET" || code === "EPIPE";
}

function isProviderReconnectTransient(err: unknown): boolean {
  if (err instanceof SubcProviderError) return err.code === "duplicate_module_id";
  if (err instanceof SocketClosedError || err instanceof SocketTimeoutError) return true;
  if (err instanceof SocketWriteNotQueuedError || err instanceof SocketWriteQueuedError) return true;
  // AuthError is transient during reconnect: the daemon rotates its key on every
  // restart, and with a fixed port a client racing the restart can read the
  // pre-rotation file yet still connect — proof mismatch then means "stale key
  // mid-rotation", not "impostor". Each retry re-reads the connection file, and
  // server-proves-first protects every attempt. First-connect auth failures stay
  // permanent in serve()'s initial openConnection (never routed through here).
  if (err instanceof AuthError) return true;
  if (err instanceof ConnectionFileError) return false;

  const code = errorCode(err);
  return code === "ECONNREFUSED" || code === "ECONNRESET" || code === "EPIPE" || code === "ETIMEDOUT" || code === "ENOENT";
}

function errorCode(err: unknown): string | undefined {
  if (typeof err === "object" && err !== null && "code" in err) {
    const code = (err as { code?: unknown }).code;
    if (typeof code === "string") return code;
  }
  return undefined;
}

async function pauseBeforeStateRetry(): Promise<void> {
  await new Promise((resolve) => setTimeout(resolve, 0));
}

function controlFlags(): number {
  return buildFlags(false, Priority.Passive, false);
}

async function sendFrame(sock: SubcSocket, frame: Frame): Promise<void> {
  await writeBorrowed(sock, encodeFrame(frame), Date.now() + WRITE_TIMEOUT_MS);
}

async function expectHelloAck(sock: SubcSocket, deadline: number, resuming = false): Promise<ModuleHelloAckBody> {
  const frame = await sock.readFrame(deadline, deadline);
  switch (frame.header.ty) {
    case FrameType.HelloAck: {
      let ack: ModuleHelloAckBody;
      try { ack = parseJson(frame.body) as ModuleHelloAckBody; }
      catch { throw new SubcProviderError("invalid HELLO_ACK body", "protocol_error"); }
      if (!ack || typeof ack.negotiated_ver !== "number") {
        throw new SubcProviderError("invalid HELLO_ACK body", "protocol_error");
      }
      if (ack.negotiated_ver !== PROTOCOL_VERSION) {
        throw new SubcProviderError(
          `subc negotiated protocol ${ack.negotiated_ver}; expected exactly ${PROTOCOL_VERSION}`,
          "unsupported_version",
        );
      }
      return ack;
    }
    case FrameType.Error: {
      const error = parseJson(frame.body) as { code?: string; message?: string };
      if (resuming) {
        const code = error?.code;
        throw new SubcProviderError("subc rejected resume HELLO",
          code === LOCAL_ENDPOINT_CLIENTS_ONLY || code === RESUME_REFUSED ? code : undefined);
      }
      throw new SubcProviderError(
        `subc rejected HELLO: ${error.code ?? "unknown"} — ${error.message ?? "subc error"}`,
        error.code,
      );
    }
    default:
      throw new SubcProviderError(`unexpected frame ${FrameType[frame.header.ty]} awaiting HELLO_ACK`);
  }
}

function encodeJson(value: unknown): Uint8Array {
  return new Uint8Array(Buffer.from(JSON.stringify(value), "utf8"));
}

function parseJson(bytes: Uint8Array): unknown {
  return JSON.parse(Buffer.from(bytes).toString("utf8"));
}

function numberField(value: unknown, field: string): number {
  if (typeof value !== "number" || !Number.isInteger(value)) {
    throw new SubcProviderError(`route.bind ${field} must be an integer`);
  }
  return value;
}

function bindRejection(
  decision: BindDecision | undefined,
): { code: string; message: string; detail?: Record<string, unknown> } | null {
  if (decision === undefined || decision === true) return null;
  if (decision === false) {
    return { code: "route_rejected", message: "route.bind rejected by provider" };
  }
  if (decision.accept) return null;
  return {
    code: decision.code ?? "route_rejected",
    message: decision.message ?? "route.bind rejected by provider",
    ...(decision.detail === undefined ? {} : { detail: decision.detail }),
  };
}

/**
 * The manifest exactly as HELLO sends it. Exported for the conformance tests,
 * not from the package entry.
 */
export function normalizeManifest(manifest: ManifestInput, sentNonce: string | undefined): ManifestInput {
  return {
    module_id: manifest.module_id,
    ...(manifest.display_name === undefined ? {} : { display_name: manifest.display_name }),
    ...(manifest.module_name === undefined ? {} : { module_name: manifest.module_name }),
    ...(manifest.icon === undefined ? {} : { icon: manifest.icon }),
    ...(manifest.hosts_third_party_code === undefined ? {} : { hosts_third_party_code: manifest.hosts_third_party_code }),
    ...(manifest.registration_channel === undefined ? {} : {registration_channel: manifest.registration_channel}),
    module_version: manifest.module_version,
    protocol_ver: manifest.protocol_ver,
    trust_tier: manifest.trust_tier,
    provides: manifest.provides.map(normalizeProviderRole),
    consumes: manifest.consumes.map(normalizeConsumerRole),
    bindings: {
      storage: {
        kind: manifest.bindings.storage.kind,
        scope: manifest.bindings.storage.scope,
        owns_schema: manifest.bindings.storage.owns_schema,
      },
      vault_grants: manifest.bindings.vault_grants.map((grant) => ({
        secret: grant.secret,
        reason: grant.reason,
      })),
      identity: {
        requires: [...manifest.bindings.identity.requires],
        optional: [...manifest.bindings.identity.optional],
      },
    },
    ...(manifest.capabilities === undefined ? {} : { capabilities: normalizeCapabilities(manifest.capabilities) }),
    ...(manifest.events === undefined ? {} : { events: manifest.events.map((event) => ({ ...event })) }),
    ...(manifest.self_signals === undefined ? {} : { self_signals: manifest.self_signals.map((signal) => ({ ...signal })) }),
    ...(manifest.provenance === undefined
      ? {}
      : { provenance: normalizeProvenance(manifest.provenance, sentNonce) }),
    ...(manifest.operation_delivery === undefined || Object.keys(manifest.operation_delivery).length === 0
      ? {}
      : { operation_delivery: { ...manifest.operation_delivery } }),
    ...(manifest.operation_titles === undefined || Object.keys(manifest.operation_titles).length === 0
      ? {}
      : { operation_titles: { ...manifest.operation_titles } }),
    ...(manifest.operation_groups === undefined || Object.keys(manifest.operation_groups).length === 0
      ? {}
      : { operation_groups: Object.fromEntries(Object.entries(manifest.operation_groups).map(([id, group]) => [id, {
        title: group.title,
        ...(group.description === undefined ? {} : { description: group.description }),
        operations: [...group.operations],
      }])) }),
    ...(manifest.operation_requires === undefined || Object.keys(manifest.operation_requires).length === 0
      ? {}
      : { operation_requires: Object.fromEntries(Object.entries(manifest.operation_requires).map(([name, requires]) => [name, [...requires]])) }),
    ...(manifest.flow_operations === undefined ? {} : { flow_operations: [...manifest.flow_operations] }),
    ...(manifest.operation_deferral === undefined ? {} : { operation_deferral: { ...manifest.operation_deferral } }),
    ...(manifest.confirm_operations === undefined ? {} : { confirm_operations: [...manifest.confirm_operations] }),
    ...(manifest.routine_operations === undefined ? {} : { routine_operations: [...manifest.routine_operations] }),
    ...(manifest.rich_ui === undefined ? {} : { rich_ui: { ...manifest.rich_ui } }),
    ...(manifest.role_declarations === undefined || Object.keys(manifest.role_declarations).length === 0
      ? {}
      : { role_declarations: { ...manifest.role_declarations } }),
    ...(manifest.provider_declarations === undefined ? {} : { provider_declarations: { ...manifest.provider_declarations } }),
    ...(manifest.hooks === undefined ? {} : { hooks: normalizeHooks(manifest.hooks) }),
  };
}

/**
 * Refuses a list that the service would serve as malformed, so that the author
 * sees it here and not on the person's card.
 */
function normalizeHooks(hooks: ModuleHookInput[]): ModuleHookInput[] {
  const problem = hooksProblem(hooks);
  if (problem !== undefined) {
    throw new SubcProviderError(`invalid manifest: ${problem}`, "invalid_manifest", undefined, { field: "hooks" });
  }
  return hooks.map((entry) => ({ ...entry }));
}

/** The value isn't quoted in the message, because a misplaced credential could be in it. */
function invalidCapabilities(field: string, rule: string): SubcProviderError {
  return new SubcProviderError(`invalid manifest: ${field} ${rule}`, "invalid_manifest", undefined, { field });
}

function capabilityObject(value: unknown, field: string, allowed: readonly string[]): Record<string, unknown> {
  if (value === null || typeof value !== "object" || Array.isArray(value)) throw invalidCapabilities(field, "must be an object");
  for (const key of Object.keys(value)) {
    if (!allowed.includes(key)) throw invalidCapabilities(`${field}.${key}`, "is not a known member");
  }
  return value as Record<string, unknown>;
}

function capabilityName(value: unknown, field: string): string {
  if (typeof value === "string" && isValidCapabilityIdentifier(value)) return value;
  throw invalidCapabilities(field, "must be a capability name such as \"tool-provider/v1\"");
}

/** Reads one list and refuses a name that appears in it twice. An undeclared list is sent empty. */
function capabilityList<T>(value: unknown, field: string, read: (entry: unknown, field: string) => T, nameOf: (entry: T) => string): T[] {
  if (value === undefined) return [];
  if (!Array.isArray(value)) throw invalidCapabilities(field, "must be a list");
  const seen = new Set<string>();
  return Array.from(value, (raw: unknown, index) => {
    const entry = read(raw, `${field}[${index}]`);
    if (seen.has(nameOf(entry))) throw invalidCapabilities(`${field}[${index}]`, "repeats a capability");
    seen.add(nameOf(entry));
    return entry;
  });
}

/**
 * The declarations as Rust serializes them, with all three lists present.
 * Applies the daemon's own rules, so the caller learns which member is wrong
 * instead of having HELLO refused.
 */
function normalizeCapabilities(declared: CapabilityDeclarations): Required<CapabilityDeclarations> {
  const from = capabilityObject(declared, "capabilities", ["provides", "requires", "must_never_reach"]);
  const name = (entry: string): string => entry;
  return {
    provides: capabilityList(from.provides, "capabilities.provides", capabilityName, name),
    requires: capabilityList(from.requires, "capabilities.requires", (raw, field): CapabilityRequirement => {
      const entry = capabilityObject(raw, field, ["capability", "need"]);
      const capability = capabilityName(entry.capability, `${field}.capability`);
      if (entry.need !== "required" && entry.need !== "optional") {
        throw invalidCapabilities(`${field}.need`, "must be \"required\" or \"optional\"");
      }
      return { capability, need: entry.need };
    }, (entry) => entry.capability),
    must_never_reach: capabilityList(from.must_never_reach, "capabilities.must_never_reach", capabilityName, name),
  };
}

function normalizeProvenance(provenance: ManifestProvenance, sentNonce: string | undefined): ManifestProvenance {
  const out: ManifestProvenance = {};
  if (provenance.build_git_sha !== undefined) out.build_git_sha = provenance.build_git_sha;
  if (provenance.build_git_sha_absence_reason !== undefined) {
    out.build_git_sha_absence_reason = provenance.build_git_sha_absence_reason;
  }
  if (provenance.build_lock_digest !== undefined) out.build_lock_digest = provenance.build_lock_digest;
  if (provenance.wire_crate_version !== undefined) out.wire_crate_version = provenance.wire_crate_version;
  if (provenance.store_schema_version !== undefined) out.store_schema_version = provenance.store_schema_version;
  const source = provenance.launch_nonce_source ?? launchNonceSourceOf(sentNonce);
  if (source !== undefined) out.launch_nonce_source = source;
  return out;
}

/**
 * Where the nonce HELLO sends came from, as the Rust SDK reports it: the
 * accessor's source when the accessor holds that same nonce, and nothing when
 * HELLO sends none or the caller supplied a different one.
 */
function launchNonceSourceOf(sentNonce: string | undefined): LaunchNonceSource | undefined {
  if (sentNonce === undefined) return undefined;
  const nonce = launchNonceOrUndefined();
  return nonce !== undefined && nonce.value === sentNonce ? nonce.source : undefined;
}

function normalizeProviderRole(role: ProviderRoleInput): ProviderRoleInput {
  switch (role.role) {
    case "tool_provider":
      return {
        role: "tool_provider",
        tools: role.tools.map((tool) => ({
          name: tool.name,
          ...(tool.description === undefined ? {} : { description: tool.description }),
          execution_mode: tool.execution_mode,
          schema: tool.schema,
        })),
        identity_scope: [...role.identity_scope],
        concurrency: role.concurrency,
        emits_push: role.emits_push,
        sub_supervises: role.sub_supervises,
      };
    case "pipeline_stage":
      return {
        role: "pipeline_stage",
        stage: role.stage,
        applies_to: {
          provider: role.applies_to.provider,
          model: role.applies_to.model,
        },
        interface: role.interface,
        declares_frozen_floor: role.declares_frozen_floor,
        needs_signals: [...role.needs_signals],
        conformance_class: role.conformance_class,
      };
    case "management_surface":
      return {
        role: "management_surface",
        operations: role.operations.map((operation) => ({
          name: operation.name,
          kind: operation.kind,
          ...(operation.description === undefined ? {} : { description: operation.description }),
        })),
        config_schema: role.config_schema,
        observability: role.observability.map((surface) => ({
          name: surface.name,
          kind: surface.kind,
        })),
        identity_scope: [...role.identity_scope],
        concurrency: role.concurrency,
      };
    case "internal_service":
      return {
        role: "internal_service",
        service_id: role.service_id,
        transport: role.transport,
        agent_facing: role.agent_facing,
        operations: [...role.operations],
      };
  }
}

function normalizeConsumerRole(role: ConsumerRoleInput): ConsumerRoleInput {
  switch (role.role) {
    case "tool_client":
      return { role: "tool_client", of: [...role.of] };
    case "llm_client":
      return { role: "llm_client", via: role.via, auth: role.auth };
    case "service_client":
      return { role: "service_client", of: [...role.of] };
  }
}

/** An anonymous step in an accepting drain, ordered oldest first in a report. */
export interface DrainWaitingWork {
  kind: string;
  phase?: string;
  since_ms: number;
}
