use crate::{digest, CanonicalError, Digest, PURPOSE_PLAN, PURPOSE_VALUE};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

/// A settings layer. Later layers in precedence order win: default, fleet,
/// user, workspace, project. Precedence comes from [`Layer::rank`], not from
/// declaration order, so adding a layer keeps existing variants' discriminants.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Layer {
    Default,
    User,
    Workspace,
    Project,
    /// A value set for every computer; below this computer's own value.
    Fleet,
}

impl Layer {
    /// Merge precedence: a higher rank overrides a lower one.
    pub const fn rank(self) -> u8 {
        match self {
            Self::Default => 0,
            Self::Fleet => 1,
            Self::User => 2,
            Self::Workspace => 3,
            Self::Project => 4,
        }
    }
}

impl PartialOrd for Layer {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Layer {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.rank().cmp(&other.rank())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ApplyKind {
    Live,
    ModuleRestart,
    DaemonRestart,
    NextSupervision,
    RouteRebind,
    /// Delivered at once like `Live`, but the module applies the new value
    /// only to sessions that start after the change.
    NewSessions,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Bound {
    RaiseOnly,
    LowerOnly,
    SubsetOnly,
}

/// Serializable refusals deliberately contain no submitted values or schema text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum RefusalCode {
    SchemaInvalid,
    LayerForbidden,
    ValueInvalid,
    BoundViolated,
    CredentialShared,
    PlanStale,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Refusal {
    pub code: RefusalCode,
    pub path: String,
    pub project_id: Option<String>,
    /// The rule broken at `path`, when validation can name a single one.
    /// It can hold schema text, so it is never serialized: a
    /// serialized refusal keeps only the code and the pointer. Boxed so the
    /// many `Result<_, Refusal>` returns stay small.
    #[serde(skip)]
    pub rule: Option<Box<RefusalRule>>,
}
impl Refusal {
    pub fn new(code: RefusalCode, path: impl Into<String>, project_id: Option<String>) -> Self {
        Self {
            code,
            path: path.into(),
            project_id,
            rule: None,
        }
    }

    /// The same refusal, naming the rule that failed.
    pub fn with_rule(mut self, rule: RefusalRule) -> Self {
        self.rule = Some(Box::new(rule));
        self
    }
}

/// The rule a refused setting or declaration broke, with the bound or the allowed
/// values the schema declares. It never holds the refused value itself.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum RefusalRule {
    /// `type`: the value, or a null, is not one of these JSON types.
    Type { expected: Vec<String> },
    /// `const`: only this value is allowed.
    Const { value: Value },
    /// `enum`: only these values are allowed.
    Enum { values: Vec<Value> },
    /// `x-ck-options` with `closed`: the value is not among the offered options.
    ClosedOption,
    /// `x-ck-kind: credential_ref`: only a vault reference is allowed.
    Credential,
    /// `oneOf`: the value matches none of the tagged variants.
    Variant,
    /// Text holds an `{env:...}` or `{file:...}` expansion.
    Expansion,
    /// An object is the old `{"env": ...}` or `{"file": ...}` reference form.
    Reference,
    /// `minLength`, counted in characters.
    MinLength { bound: u64 },
    /// `maxLength`, counted in characters.
    MaxLength { bound: u64 },
    /// `pattern`: text must match this regular expression.
    Pattern { pattern: String },
    /// `minimum`, or `exclusiveMinimum` when `exclusive`.
    Minimum {
        bound: serde_json::Number,
        exclusive: bool,
    },
    /// `maximum`, or `exclusiveMaximum` when `exclusive`.
    Maximum {
        bound: serde_json::Number,
        exclusive: bool,
    },
    /// `minItems`.
    MinItems { bound: u64 },
    /// `maxItems`.
    MaxItems { bound: u64 },
    /// `uniqueItems`: two list items are the same value.
    UniqueItems,
    /// Two list items carry the same `id`.
    DuplicateId,
    /// The object key is not declared by the schema.
    Undeclared,
    /// `required` or `x-ck-required`: the key is missing.
    Required { key: String },
    /// `x-ck-bound`: a workspace or project value moves the inherited value
    /// the way the bound forbids.
    Bound { bound: Bound },
    /// `oneOf`: the declared titled string values are malformed. Added last so
    /// the earlier variants keep their discriminants.
    TitledValuesSchema { message: &'static str },
    /// `x-ck-kind: schedule`: the text is neither `""` (off) nor a cron
    /// expression the scheduler can run. `problem` says what is wrong in plain
    /// words, such as "day-of-week must be between 0 and 7", without
    /// repeating the refused text.
    Schedule { problem: String },
}
impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{:?} at {} ({:?})",
            self.code, self.path, self.project_id
        )?;
        match self.rule.as_deref() {
            Some(RefusalRule::TitledValuesSchema { message }) => write!(f, ": {message}")?,
            Some(RefusalRule::Schedule { problem }) => write!(f, ": schedule: {problem}")?,
            _ => {}
        }
        Ok(())
    }
}
impl std::error::Error for Refusal {}

/// A rejected literal and an accepted vault reference use the same redacted
/// record. Neither the opaque reference id nor a literal is retained in views.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum RecordedValue {
    Value { value: Value },
    Redacted { digest: Digest, redacted: bool },
}
impl RecordedValue {
    pub fn new(value: Value) -> Self {
        Self::Value { value }
    }
    pub fn redacted(value: &Value) -> Result<Self, CanonicalError> {
        Ok(Self::Redacted {
            digest: digest(PURPOSE_VALUE, value)?,
            redacted: true,
        })
    }
}

/// Missing files are inputs, distinct from the digest of an empty document.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
#[non_exhaustive]
pub enum InputState {
    Absent,
    Present { digest: Digest },
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct InputVector {
    pub inputs: BTreeMap<String, InputState>,
}
impl InputVector {
    pub fn new(inputs: BTreeMap<String, InputState>) -> Self {
        Self { inputs }
    }
    /// Compare the saved read set only. Unrelated writes do not stale a plan.
    pub fn matches(&self, current: &Self) -> bool {
        self.inputs
            .iter()
            .all(|(key, state)| current.inputs.get(key) == Some(state))
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct FieldChange {
    pub module_id: String,
    pub project_id: Option<String>,
    pub path: String,
    pub old: RecordedValue,
    pub new: RecordedValue,
    pub old_source: Layer,
    pub new_source: Layer,
    pub apply: ApplyKind,
    pub reasons: Vec<String>,
}
impl FieldChange {
    pub fn new(
        module_id: impl Into<String>,
        path: impl Into<String>,
        old: RecordedValue,
        new: RecordedValue,
        apply: ApplyKind,
    ) -> Self {
        Self {
            module_id: module_id.into(),
            path: path.into(),
            project_id: None,
            old,
            new,
            old_source: Layer::Default,
            new_source: Layer::Default,
            apply,
            reasons: Vec::new(),
        }
    }
}

/// Whether one changed setting loosens a protection. For display only, and not
/// part of the plan's digest.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ConfigFieldDirection {
    pub module_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    pub path: String,
    pub direction: FieldDirection,
}

impl ConfigFieldDirection {
    pub fn new(field: &FieldChange, direction: FieldDirection) -> Self {
        Self::of(
            field.module_id.clone(),
            field.project_id.clone(),
            field.path.clone(),
            direction,
        )
    }
    pub fn of(
        module_id: String,
        project_id: Option<String>,
        path: String,
        direction: FieldDirection,
    ) -> Self {
        Self {
            module_id,
            project_id,
            path,
            direction,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum FieldDirection {
    Tightens,
    Loosens,
    /// The approved declaration says that changing this setting can't let
    /// anything do more (`x-ck-guards: false`). Its discriminant keeps
    /// `Unknown` at the number it had before.
    Ordinary = 3,
    #[serde(other)]
    Unknown = 2,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Changeset {
    pub fields: Vec<FieldChange>,
    pub affected_projects: Vec<String>,
    pub policy_changes: Vec<Value>,
    pub launch_manifests: BTreeMap<String, Value>,
    pub apply_plan: Value,
}
impl Changeset {
    pub fn new() -> Self {
        Self::default()
    }
}

/// Immutable approval payload. The input vector includes subc.jsonc and every
/// touched module's layers, declaration and covered program identities.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Plan {
    pub base_revision: u64,
    pub base_generation: u64,
    pub active_generations: BTreeMap<String, u64>,
    pub daemon_incarnation: String,
    pub input_vector: InputVector,
    pub changeset: Changeset,
}
impl Plan {
    pub fn new(
        base_revision: u64,
        base_generation: u64,
        daemon_incarnation: impl Into<String>,
        input_vector: InputVector,
        changeset: Changeset,
    ) -> Self {
        Self {
            base_revision,
            base_generation,
            daemon_incarnation: daemon_incarnation.into(),
            active_generations: BTreeMap::new(),
            input_vector,
            changeset,
        }
    }
    pub fn digest(&self) -> Result<Digest, CanonicalError> {
        digest(
            PURPOSE_PLAN,
            &serde_json::to_value(self).map_err(|_| CanonicalError::Serialization)?,
        )
    }
    pub fn check_fresh(&self, base_revision: u64, current: &InputVector) -> Result<(), Refusal> {
        if self.base_revision != base_revision || !self.input_vector.matches(current) {
            return Err(Refusal::new(RefusalCode::PlanStale, "", None));
        }
        Ok(())
    }
}

/// Requests are strict; stored records and replies tolerate added fields.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct ApplyRequest {
    pub digest: Digest,
}
impl ApplyRequest {
    pub fn new(digest: Digest) -> Self {
        Self { digest }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum GenerationState {
    Planned,
    Approved,
    Pending,
    Warming,
    Active,
    Failed,
}

/// How an approval was recorded, not a claim supplied by its requester.
/// A development desktop approval does not verify the desktop app's identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ApprovalChannel {
    OsPrompt,
    PhoneCard,
    AttestedDesktop,
    UnverifiedDevelopmentDesktop,
    /// A development placement under the compiled switch committed without
    /// any approval surface.
    DevelopmentPlacement,
    /// The active settings policy allowed the commit without a check.
    NoCheckBySetting,
    /// A fleet setting record, signed by a person's registered device, was
    /// verified and applied. The generation's approval id names the record.
    /// Its explicit discriminant keeps `Unrecognized` at 6, the value earlier
    /// releases gave it, so the enum's numbering doesn't change for existing
    /// users; the variant can't simply go first because serde requires the
    /// `other` variant to stay last.
    FleetRecord = 7,
    /// The program is a CortexKit release from the signed list, so the daemon
    /// recorded it without asking anybody. No setting changed.
    Release = 8,
    /// Settings protection was turned on for a standard installation. Nothing
    /// on the computer differed from what `ck setup` installs, so there was
    /// nothing for a person to look at.
    StandardInstallation = 9,
    /// A channel from a newer writer. This is not a valid channel for new approvals.
    #[serde(other)]
    Unrecognized = 6,
}

impl ApprovalChannel {
    pub const fn description(self) -> &'static str {
        match self {
            Self::OsPrompt => "Verify it's you",
            Self::PhoneCard => "phone card",
            Self::AttestedDesktop => "attested desktop",
            Self::UnverifiedDevelopmentDesktop => "development desktop (unverified)",
            Self::DevelopmentPlacement => "development placement (no approval)",
            Self::NoCheckBySetting => "no check by setting",
            Self::Unrecognized => "unrecognized",
            Self::FleetRecord => "fleet setting record",
            Self::Release => "CortexKit release",
            Self::StandardInstallation => "standard installation",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Generation {
    pub id: u64,
    pub approval_channel: ApprovalChannel,
    /// Reason OS presence was not required for this approval, when recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presence_skipped: Option<String>,
    pub plan_digest: Digest,
    pub input_vector: InputVector,
    pub declaration_digests: BTreeMap<String, Digest>,
    pub module_states: BTreeMap<String, GenerationState>,
    pub active_generations: BTreeMap<String, u64>,
    pub never_redeliver: Vec<String>,
    pub development: bool,
    pub changeset: Changeset,
}
impl Generation {
    pub fn new(
        id: u64,
        approval_channel: ApprovalChannel,
        plan_digest: Digest,
        input_vector: InputVector,
        changeset: Changeset,
    ) -> Self {
        Self {
            id,
            approval_channel,
            presence_skipped: None,
            plan_digest,
            input_vector,
            changeset,
            declaration_digests: BTreeMap::new(),
            module_states: BTreeMap::new(),
            active_generations: BTreeMap::new(),
            never_redeliver: Vec::new(),
            development: false,
        }
    }
}

#[cfg(test)]
mod approval_channel_tests {
    use super::*;

    #[test]
    fn approval_channel_is_required_and_preserves_known_wording() {
        for (channel, wire, words) in [
            (
                ApprovalChannel::DevelopmentPlacement,
                "development_placement",
                "development placement (no approval)",
            ),
            (ApprovalChannel::OsPrompt, "os_prompt", "Verify it's you"),
            (ApprovalChannel::PhoneCard, "phone_card", "phone card"),
            (
                ApprovalChannel::AttestedDesktop,
                "attested_desktop",
                "attested desktop",
            ),
            (
                ApprovalChannel::UnverifiedDevelopmentDesktop,
                "unverified_development_desktop",
                "development desktop (unverified)",
            ),
            (
                ApprovalChannel::NoCheckBySetting,
                "no_check_by_setting",
                "no check by setting",
            ),
            (
                ApprovalChannel::FleetRecord,
                "fleet_record",
                "fleet setting record",
            ),
            (ApprovalChannel::Release, "release", "CortexKit release"),
        ] {
            assert_eq!(serde_json::to_value(channel).unwrap(), wire);
            assert_eq!(
                serde_json::from_value::<ApprovalChannel>(serde_json::json!(wire)).unwrap(),
                channel
            );
            assert_eq!(channel.description(), words);
            let generation = Generation::new(
                1,
                channel,
                crate::raw_digest(b"plan"),
                InputVector::default(),
                Changeset::new(),
            );
            let mut encoded = serde_json::to_value(&generation).unwrap();
            assert_eq!(
                serde_json::from_value::<Generation>(encoded.clone()).unwrap(),
                generation
            );
            encoded.as_object_mut().unwrap().remove("approval_channel");
            assert!(serde_json::from_value::<Generation>(encoded).is_err());
        }
    }

    #[test]
    fn approval_channel_unrecognized_string_does_not_imply_attestation() {
        let wire = serde_json::json!("verified_development_desktop");
        let channel = serde_json::from_value::<ApprovalChannel>(wire.clone()).unwrap();
        assert_eq!(channel, ApprovalChannel::Unrecognized);
        assert_eq!(serde_json::to_value(channel).unwrap(), "unrecognized");
        assert!(serde_json::from_value::<ApprovalChannel>(serde_json::json!(42)).is_err());

        let mut generation = serde_json::to_value(Generation::new(
            1,
            ApprovalChannel::AttestedDesktop,
            crate::raw_digest(b"plan"),
            InputVector::default(),
            Changeset::new(),
        ))
        .unwrap();
        generation["approval_channel"] = wire;
        let decoded = serde_json::from_value::<Generation>(generation).unwrap();
        assert_eq!(decoded.approval_channel, ApprovalChannel::Unrecognized);
        assert_eq!(
            serde_json::to_value(decoded).unwrap()["approval_channel"],
            "unrecognized"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn records_contract_plan_binding_and_evolution() {
        let d = digest(PURPOSE_VALUE, &json!(1)).unwrap();
        let input = InputVector::new(BTreeMap::from([
            ("subc.jsonc".into(), InputState::Absent),
            ("project".into(), InputState::Present { digest: d }),
        ]));
        let plan = Plan::new(7, 2, "incarnation", input.clone(), Changeset::new());
        let mut current = input.clone();
        current
            .inputs
            .insert("unrelated".into(), InputState::Absent);
        assert!(plan.check_fresh(7, &current).is_ok());
        current.inputs.insert("project".into(), InputState::Absent);
        assert_eq!(
            plan.check_fresh(7, &current).unwrap_err().code,
            RefusalCode::PlanStale
        );
        assert!(plan.check_fresh(8, &input).is_err());
        let mut changed = plan.clone();
        changed.base_revision += 1;
        assert_ne!(plan.digest().unwrap(), changed.digest().unwrap());
        let mut wire = serde_json::to_value(&plan).unwrap();
        wire["future"] = json!(true);
        assert!(serde_json::from_value::<Plan>(wire).is_ok());
        let request = json!({"digest":plan.digest().unwrap(), "future":true});
        assert!(serde_json::from_value::<ApplyRequest>(request).is_err());
    }
}

#[cfg(test)]
mod layer_order_tests {
    use super::Layer;

    #[test]
    fn layers_order_by_precedence_not_declaration() {
        let mut layers = vec![
            Layer::Project,
            Layer::Fleet,
            Layer::Workspace,
            Layer::Default,
            Layer::User,
        ];
        layers.sort();
        assert_eq!(
            layers,
            [
                Layer::Default,
                Layer::Fleet,
                Layer::User,
                Layer::Workspace,
                Layer::Project
            ]
        );
    }
}
