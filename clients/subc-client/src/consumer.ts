/**
 * Everything a program needs that only calls the service: an app, a plugin, a script. It leaves
 * out `SubcProvider` and with it the native helper, which only the service's own modules use and
 * which would put megabytes of native files into a bundle.
 */
export {
  SubcClient,
  SubcError,
  SubcCallError,
  DaemonUnavailableError,
  UNKNOWN_CHANNEL,
  STALE_ROUTE_EPOCH,
  isEstablishedRouteDead,
  isRouteDead,
  isRouteBusyRetryable,
  isRetryableRouteOpenCode,
  isRetryableRouteOpenRefusal,
  DEFAULT_RECONNECT_BACKOFF,
  SUBC_MODULE_ID_ENV,
  SUBC_LAUNCH_NONCE_ENV,
  isConsumerReconnectTransient,
  parseRouteCloseReason,
  classifyRouteCloseReason,
  routeCloseReason,
  isValidCapabilityIdentifier,
  isCatalogEntryRunning,
  connectionFileExists,
  type BindIdentity,
  type RouteTarget,
  type ManagedRouteKind,
  type ConsumerIdentity,
  type RouteScope,
  type RouteOpenOptions,
  type CatalogCapabilities,
  type CatalogCapabilityRequirement,
  type CatalogEventDeclaration,
  type CatalogRichUiDescriptor,
  type CatalogEntry,
  type CatalogSnapshot,
  type CapabilityProvider,
  type RequestOptions,
  type ManagedCallOptions,
  type ManagedToolCallOptions,
  type ToolCallMessagePosition,
  type ToolCallOrigin,
  type ConnectOptions,
  type ControlPush,
  type KnownRouteCloseReason,
  type RouteCloseReason,
  type RouteEndReason,
  type RouteCloseDisposition,
  type ReconnectBackoff,
  type SubcCallErrorKind,
  type SubscribeOptions,
  type Subscription,
  type SubscriptionEnd,
  type CloseRouteOptions,
  type ManagedCloseRouteOptions,
  type RoutePollKind,
  type RoutePollResult,
} from "./client.js";
export {
  ReverseRequestRegistry,
  ReverseRequestRegistrationError,
  RouteHandle,
  StaleRouteHandleError,
  type ReverseRequestContext,
  type ReverseRequestHandler,
} from "./route-handle.js";
export {
  readConnectionFile,
  readConnectionFileWithLocalEndpoint,
  ConnectionFileError,
  type ConnectionInfo,
  type ConnectionInfoWithLocalEndpoint,
  type LocalEndpoint,
  type Endpoint,
} from "./connection-file.js";
export {
  FrameType,
  Priority,
  AdmissionClass,
  DAEMON_ORIGIN_FLAG,
  SUBSCRIPTION_FLAG,
  PROTOCOL_VERSION,
  HEADER_LEN,
  MAX_DELIVERED_FRAME_LEN,
  buildFrame,
  buildFrameWithVersion,
  buildFlags,
  encodeFrame,
  decodeHeader,
  hasBinary,
  hasDaemonOrigin,
  encodeHeader,
  DecodeError,
  type DecodeErrorCode,
  type Frame,
  type EnvelopeHeader,
} from "./envelope.js";
export {
  authenticateClient,
  computeProof,
  AuthError,
  NONCE_LEN,
  PROOF_LEN,
  SERVER_PROOF_DOMAIN,
  CLIENT_AUTH_DOMAIN,
} from "./auth.js";
export { SubcSocket, SocketClosedError, SocketTimeoutError } from "./socket.js";
export {
  launchNonce,
  launchNonceOrUndefined,
  launchNonceAsync,
  launchNonceOrUndefinedAsync,
  isLaunchNonceError,
  LaunchNonceError,
  LAUNCH_NONCE_FD,
  SUBC_LAUNCH_NONCE_FD_ENV,
  SUBC_LAUNCH_NONCE_PIPE_ENV,
  SUBC_LAUNCH_NONCE_PIPE_FALLBACK_ENV,
  type LaunchNonce,
  type LaunchNonceErrorKind,
  type LaunchNonceSource,
} from "./launch-nonce.js";
export { readCatalogHooks, type CatalogHook, type CatalogHooks } from "./hooks.js";
export {
  LIVE_UPGRADE_CAPABILITY,
  RESUME_REFUSED,
  type ModuleUpgrading,
  type ResumeRefusedBody,
  type UpgradeFailedBody,
  type DaemonUpgradeReloadingBody,
} from "./live-upgrade.js";
export type { CallerAttestation, CallerClaim, CallerOrigin, ObservedPeer, OperatorApp, ProviderDeclarations, RouteOpenTarget } from "./attestation.js";
export { ACCEPTS_CLOSE_REASONS, CAPABILITY_PROBE_TIMEOUT } from "./client.js";
export * from "./restore.js";
export type { ApproverDevice, ApproverList, ApproverRow } from "./approver.js";
export type { RegistrationErrorCode } from "./registration-channel.js";
export { isRetryableClaimCode, ClaimError, readClaimMintRequest, readClaimMintReply, readClaimPresentRequest, readClaimPresentReply, readClaimRefusal } from "./claim.js";
export type { ClaimPurpose, ClaimMintRequest, ClaimMintReply, ClaimPresentRequest, ClaimPresentReply, ClaimRateLimitedDetail, ClaimRefusalCode } from "./claim.js";
