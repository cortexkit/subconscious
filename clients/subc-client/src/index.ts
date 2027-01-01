import "./registration-helper.js";

export * from "./consumer.js";
export type { ComputerNotes, ComputerSnapshot } from "./computer.js";
export {
  discoverConnectionFile, ConnectionFileDiscoveryError,
  type ConnectionFileAttempt, type ConnectionFileDiscoveryCode, type ConnectionFileDiscoveryOptions,
} from "./connection-file-discovery.js";
export {
  ModuleConfig, configLayerBytes,
  type ConfigLayerSnapshot, type ConfigLeftOut, type ConfigView, type ConfigDeclaration,
  type ConfigReviewRequest, type ConfigReviewReply, type ConfigFieldChange, type ConfigRecordedValue,
  type ConfigGetReply, type ConfigDeclarationPending, type ConfigAppliedRequest, type ConfigRefusal,
  type ConfigFileError, type ConfigWatchFileErrorRow, type ConfigStatusFileError,
  type ConfigViewProblem, type ConfigViewProblems,
  type ConfigPendingSettingsStatus, type ConfigSettingsFileChange, type ConfigPlanView, type ConfigPlanRefusal,
  type ConfigRevertRequest, type ConfigRevertReply, type ConfigRevertFile,
  type ConfigAvailability, type ModuleConfigState, type ModuleConfigOptions,
} from "./config.js";
export type {
  ScopeAttributes, FederatedAttributes, FederatedProject, RootKey, RemoteClaim, ScopeParent, ScopeCarrier, ScopeRecord, ScopeEnd,
  ScopeRecordResult, ScopeEndResult, ScopeEnded, ScopeSyncReply, ScopeApplyReply,
} from "./scope.js";
export type { CallMode, ScopeStamp, ScopeStampParent } from "./scope-stamp.js";
export { SCOPE_BILLED_TO_PARENT_CAPABILITY } from "./scope.js";
export {
  SubcProvider,
  SubcProviderError,
  HELLO_CORR,
  managementSurfaceManifest,
  jsonProviderHandler,
  type ProviderRequestContext,
  type ProviderEmitOptions,
  type BindDecision,
  type Principal,
  type BindingsInput,
  type CapabilityDeclarations,
  type CapabilityRequirement,
  type Concurrency,
  type ConsumerRoleInput,
  type EventDeclaration,
  type ExecutionMode,
  type IdentityBindingInput,
  type IdentityScope,
  type InternalTransport,
  type ManagementOperationInput,
  type OperationGroup,
  type ManagementOperationKind,
  type ManagementSurfaceManifestOptions,
  type ManifestInput,
  type ManifestProvenance,
  type RichUiDescriptor,
  machineIdFromHelloAck,
  type ModuleHelloAckBody,
  type ModuleHelloBody,
  type ReconnectOutcome,
  type ResumeScopeSync,
  type ObservabilityKind,
  type ObservabilitySurfaceInput,
  type PipelineAppliesToInput,
  type PipelineStageKind,
  type ProviderConnectionState,
  type HealthCause,
  type HealthReport,
  type HealthStatus,
  type DrainWaitingWork,
  type ProviderHandler,
  type ProviderHealthHandler,
  type ProviderRoleInput,
  type RouteBindRequest,
  type SelfSignalDeclaration,
  type StorageBindingInput,
  type StorageKind,
  type StorageScope,
  type SubcProviderConnectOptions,
  type ToolInput,
  type TrustTier,
  type VaultGrantInput,
} from "./provider.js";
export { prepareHelperClaim, type HelperClaimHandoff } from "./registration-channel.js";
export type { PeerConfinement } from "./attestation.js";
export type { ModuleHookInput } from "./hooks.js";
export type {
  OperatorReview, OperatorReviewSection, OperatorReviewEntry, OperatorReviewConfirmation, OperatorReviewReadyReply,
} from "./operator-review.js";
export type { ConfigEditNote } from "./edit-note.js";
