use crate::{
    canonical_json, digest, ApplyKind, Bound, Digest, Layer, RecordedValue, Refusal, RefusalCode,
    RefusalRule, PURPOSE_SCHEMA, PURPOSE_VALUE,
};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex};

mod carried;
mod fleet;
mod guards;
mod opaque;
mod project_fit;
mod safety;
mod schedule;
mod texts;
mod titled_values;

pub use carried::{setting_path, BuiltInChange, CarriedSettings, IgnoredSetting, SchemaChanges};
pub use project_fit::{Misfit, MisfitKind, ProjectFit, MOST_NAMED_MISFITS};
pub use safety::safety_line_forbidden;
pub use texts::{
    field_texts, setting_names, value_text, ChangedSetting, ConfigFieldText, SettingView,
};

fn schema_regex(pattern: &str) -> Option<Arc<Regex>> {
    const CACHE_LIMIT: usize = 256;
    static CACHE: LazyLock<Mutex<HashMap<String, Option<Arc<Regex>>>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));

    let mut cache = CACHE.lock().expect("schema regex cache lock");
    if let Some(regex) = cache.get(pattern) {
        return regex.clone();
    }
    // The same declared patterns recur on every validation. Keep those entries
    // (including refusals), but compile overflow patterns without retaining them.
    if cache.len() >= CACHE_LIMIT {
        drop(cache);
        return Regex::new(pattern).ok().map(Arc::new);
    }
    let regex = Regex::new(pattern).ok().map(Arc::new);
    cache.insert(pattern.to_owned(), regex.clone());
    regex
}

pub const VOCABULARY_META_SCHEMA: &str = include_str!("../vocabulary.schema.json");

/// Approved schema, with local references expanded and use-site policies inherited.
/// Full draft 2020-12 and cross-field validation remain the module's review duty.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Schema {
    normalized: Value,
    /// Lines of settings files that this schema leaves out; see [`Schema::carrying`].
    ignored: Vec<IgnoredSetting>,
}

#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct ValidationContext {
    pub module_id: String,
    pub project_id: Option<String>,
    /// Closed picker sets are pinned local evidence, never fetched during review.
    pub closed_options: BTreeMap<String, Vec<Value>>,
    /// Project-scoped credentials, attested for this module and project by the caller.
    pub project_credentials: BTreeSet<Digest>,
    /// Credential/destination relationships are module policy, not inferred from key names.
    pub credential_destinations: BTreeMap<String, Vec<String>>,
}
impl ValidationContext {
    pub fn new(module_id: impl Into<String>, project_id: Option<String>) -> Self {
        Self {
            module_id: module_id.into(),
            project_id,
            ..Self::default()
        }
    }
}

/// Immutable layer proposal input. A project id is mandatory for project reviews.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct LayerValue {
    pub layer: Layer,
    pub value: Value,
}
impl LayerValue {
    pub fn new(layer: Layer, value: Value) -> Self {
        Self { layer, value }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ReviewedTuple {
    pub effective: Value,
    pub sources: BTreeMap<String, Layer>,
}
impl ReviewedTuple {
    pub fn new(effective: Value, sources: BTreeMap<String, Layer>) -> Self {
        Self { effective, sources }
    }
}

/// A tuple review refusal with the input layer, if a single layer was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct AttributedRefusal {
    pub refusal: Refusal,
    /// Absent when validation of the merged tuple fails.
    pub layer: Option<Layer>,
}

struct MergedLayers {
    effective: Value,
    sources: BTreeMap<String, Layer>,
    user_credentials: BTreeSet<Digest>,
}

impl Schema {
    pub fn new(schema: Value) -> Result<Self, Refusal> {
        if schema.get("$schema").and_then(Value::as_str)
            != Some("https://json-schema.org/draft/2020-12/schema")
        {
            return Err(schema_error(""));
        }
        let normalized = normalize(&schema, &schema, None, &mut Vec::new(), "")?;
        if is_opaque(&normalized)
            || normalized.get("type").and_then(Value::as_str) != Some("object")
        {
            return Err(schema_error(""));
        }
        validate_setting_hints(
            &normalized,
            &normalized,
            "",
            HintLocation::Other,
            None,
            false,
            None,
        )?;
        validate_table_groups(&normalized, "", &mut BTreeMap::new())?;
        fleet::check_independent_marks(&normalized, "", false, false)?;
        guards::check(&normalized)?;
        let result = Self {
            normalized,
            ignored: Vec::new(),
        };
        // A malformed or out-of-picker default is a declaration error, not a late
        // runtime surprise. Dynamic closed sets are checked when supplied to review.
        validate_defaults(&result.normalized, "")?;
        validate_setup(&result.normalized, "", 0, false, &mut BTreeSet::new())?;
        Ok(result)
    }
    pub fn normalized(&self) -> &Value {
        &self.normalized
    }

    /// Compare complete effective values validated against this declaration.
    /// Equal values are allowed. Existing keys must remain, and changed leaves
    /// must move in their bound's direction. New keys are allowed only on objects
    /// marked `x-ck-absent: "loosest"`.
    pub fn permits_tightening(&self, current: &Value, candidate: &Value) -> bool {
        permits_tightening(&self.normalized, current, candidate)
    }

    pub fn digest(&self) -> Result<Digest, crate::CanonicalError> {
        digest(PURPOSE_SCHEMA, &self.normalized)
    }
    pub fn defaults(&self) -> Value {
        defaults(&self.normalized).unwrap_or_else(|| Value::Object(Map::new()))
    }
    /// Defaults and their sources for a settings reader, without tuple validation.
    pub fn settings_defaults(&self) -> ReviewedTuple {
        let effective = self.defaults();
        let sources = self.settings_sources(&effective, &[], self.default_sources(&effective));
        ReviewedTuple::new(effective, sources)
    }

    /// Overlay an already applied fleet document on the defaults for a settings
    /// preview. This is not a validated tuple: required settings may be supplied
    /// only by the local layers that the preview excludes.
    pub fn settings_through_fleet(
        &self,
        fleet: Option<&Value>,
        context: &ValidationContext,
    ) -> Result<ReviewedTuple, Refusal> {
        let Some(fleet) = fleet else {
            return Ok(self.settings_defaults());
        };
        let mut effective = self.defaults();
        let mut sources = self.default_sources(&effective);
        merge(
            &self.normalized,
            &mut effective,
            fleet,
            "",
            Layer::Fleet,
            &mut sources,
            context,
        )?;
        let sources = self.settings_sources(&effective, &[(Layer::Fleet, fleet)], sources);
        Ok(ReviewedTuple::new(effective, sources))
    }

    /// Add empty-object attribution for display only. `layers` contains the
    /// contributing documents in ascending precedence. Do not use the returned
    /// map for review or approval digests.
    pub fn settings_sources(
        &self,
        effective: &Value,
        layers: &[(Layer, &Value)],
        mut sources: BTreeMap<String, Layer>,
    ) -> BTreeMap<String, Layer> {
        sources.remove("");
        mark_empty_sources(&self.normalized, effective, "", layers, &mut sources);
        sources
    }

    fn default_sources(&self, effective: &Value) -> BTreeMap<String, Layer> {
        let mut sources = BTreeMap::new();
        mark_sources(
            &self.normalized,
            effective,
            "",
            Layer::Default,
            &mut sources,
        );
        sources
    }

    pub fn validate_layer(
        &self,
        layer: Layer,
        value: &Value,
        context: &ValidationContext,
    ) -> Result<(), Refusal> {
        if layer == Layer::Default {
            return Err(refusal(RefusalCode::LayerForbidden, "", context));
        }
        if layer == Layer::Fleet {
            validate_fleet(&self.normalized, value, "", context)?;
        }
        validate(&self.normalized, value, "", Some(layer), true, context)
    }
    /// Module-side helper for the normative merge table. Call separately for
    /// every affected approved project, including projects not edited by a plan.
    pub fn review_tuple(
        &self,
        layers: &[LayerValue],
        context: &ValidationContext,
    ) -> Result<ReviewedTuple, Refusal> {
        self.review_tuple_attributed(layers, context)
            .map_err(|error| error.refusal)
    }

    /// Review a tuple, retaining the input layer on failures during its application.
    pub fn review_tuple_attributed(
        &self,
        layers: &[LayerValue],
        context: &ValidationContext,
    ) -> Result<ReviewedTuple, AttributedRefusal> {
        let layers = self.one_unit_layers(&self.without_ignored_layers(layers));
        let merged = self.merge_layers(&layers, context)?;
        validate(
            &self.normalized,
            &merged.effective,
            "",
            None,
            false,
            context,
        )
        .map_err(|refusal| AttributedRefusal {
            refusal,
            layer: None,
        })?;
        Ok(ReviewedTuple::new(merged.effective, merged.sources))
    }

    fn without_ignored_layers(&self, layers: &[LayerValue]) -> Vec<LayerValue> {
        layers
            .iter()
            .map(|layer| {
                let value = self.without_ignored(layer.layer, &layer.value);
                LayerValue::new(layer.layer, value.into_owned())
            })
            .collect()
    }

    /// A marked setting takes the fleet value or this computer's own values,
    /// never both; see the `fleet` module.
    fn one_unit_layers(&self, layers: &[LayerValue]) -> Vec<LayerValue> {
        let locals: Vec<&Value> = layers
            .iter()
            .filter(|layer| matches!(layer.layer, Layer::User | Layer::Workspace | Layer::Project))
            .map(|layer| &layer.value)
            .collect();
        layers
            .iter()
            .map(|layer| match layer.layer {
                Layer::Fleet if !locals.is_empty() => {
                    LayerValue::new(Layer::Fleet, self.fleet_for_tuple(&layer.value, &locals))
                }
                _ => layer.clone(),
            })
            .collect()
    }

    /// Check each layer and merge them over the defaults. The result as a
    /// whole isn't checked.
    fn merge_layers(
        &self,
        layers: &[LayerValue],
        context: &ValidationContext,
    ) -> Result<MergedLayers, AttributedRefusal> {
        let mut effective = self.defaults();
        let mut sources = self.default_sources(&effective);
        let mut previous = Layer::Default;
        let mut user_credentials = BTreeSet::new();
        for proposal in layers {
            let at_layer = |refusal| AttributedRefusal {
                refusal,
                layer: Some(proposal.layer),
            };
            if proposal.layer <= previous
                || (proposal.layer == Layer::Project && context.project_id.is_none())
            {
                return Err(at_layer(refusal(RefusalCode::LayerForbidden, "", context)));
            }
            previous = proposal.layer;
            if proposal.layer == Layer::Fleet {
                validate_fleet(&self.normalized, &proposal.value, "", context).map_err(at_layer)?;
            }
            validate(
                &overlay_schema(&self.normalized, &effective, &proposal.value),
                &proposal.value,
                "",
                Some(proposal.layer),
                true,
                context,
            )
            .map_err(at_layer)?;
            if proposal.layer == Layer::User {
                collect_credentials(&self.normalized, &proposal.value, &mut user_credentials);
            }
            if matches!(proposal.layer, Layer::Project | Layer::Workspace) {
                check_credentials(
                    &overlay_schema(&self.normalized, &effective, &proposal.value),
                    &proposal.value,
                    "",
                    &user_credentials,
                    context,
                )
                .map_err(at_layer)?;
                for (credential_path, destinations) in &context.credential_destinations {
                    if effective
                        .pointer(credential_path)
                        .is_some_and(is_vault_reference)
                        && sources.get(credential_path) == Some(&Layer::User)
                        && proposal.value.pointer(credential_path).is_none()
                        && destinations
                            .iter()
                            .any(|p| proposal.value.pointer(p).is_some())
                    {
                        return Err(at_layer(refusal(
                            RefusalCode::CredentialShared,
                            credential_path,
                            context,
                        )));
                    }
                }
            }
            merge(
                &self.normalized,
                &mut effective,
                &proposal.value,
                "",
                proposal.layer,
                &mut sources,
                context,
            )
            .map_err(at_layer)?;
        }
        Ok(MergedLayers {
            effective,
            sources,
            user_credentials,
        })
    }

    /// Finds the vault reference IDs named by credential fields in an approved
    /// effective value. The same ID can appear more than once.
    pub fn credential_refs<'a>(&self, value: &'a Value) -> Vec<&'a str> {
        let mut refs = Vec::new();
        if !schema_contains_credential(&self.normalized) {
            return refs;
        }
        visit_credentials(&self.normalized, value, &mut |value| {
            if let Some(reference) = vault_reference(value) {
                refs.push(reference);
            }
        });
        refs
    }

    /// The only schema-aware value projection intended for durable views and
    /// refusal records. Call before recording even invalid credential literals.
    pub fn record(&self, value: &Value) -> Result<Value, crate::CanonicalError> {
        record(&self.normalized, value)
    }
}

fn schema_error(path: &str) -> Refusal {
    Refusal::new(RefusalCode::SchemaInvalid, path, None)
}
fn refusal(code: RefusalCode, path: &str, c: &ValidationContext) -> Refusal {
    Refusal::new(code, path, c.project_id.clone())
}
pub(super) fn pointer(path: &str, key: &str) -> String {
    format!("{path}/{}", key.replace('~', "~0").replace('/', "~1"))
}
fn credential(s: &Value) -> bool {
    s.get("x-ck-kind").and_then(Value::as_str) == Some("credential_ref")
}
fn is_opaque(s: &Value) -> bool {
    s.get("x-ck-kind").and_then(Value::as_str) == Some("json")
}
/// `live` and `new_sessions` both deliver a change at once without restarting
/// anything, so neither is a stronger transition than the other. A node with
/// either apply kind may hold children of any apply kind; any other parent
/// admits only its own kind or `daemon_restart` below it.
fn delivers_live(apply: &Value) -> bool {
    matches!(apply.as_str(), Some("live" | "new_sessions"))
}

/// References contain opaque ids, not secret material, paths or env expansions.
pub fn is_vault_reference(value: &Value) -> bool {
    vault_reference(value).is_some()
}

fn vault_reference(value: &Value) -> Option<&str> {
    value
        .as_object()
        .filter(|o| o.len() == 1)
        .and_then(|o| o.get("vault_ref"))
        .and_then(Value::as_str)
        .filter(|s| {
            !s.is_empty() && s.len() <= 256 && s.bytes().all(|b| (0x21..=0x7e).contains(&b))
        })
}

fn normalize(
    root: &Value,
    input: &Value,
    parent: Option<&Value>,
    stack: &mut Vec<String>,
    path: &str,
) -> Result<Value, Refusal> {
    let mut node = input
        .as_object()
        .cloned()
        .ok_or_else(|| schema_error(path))?;
    let opaque = is_opaque(input);
    if let Some(reference) = (!opaque).then(|| node.remove("$ref")).flatten() {
        let reference = reference.as_str().ok_or_else(|| schema_error(path))?;
        if !reference.starts_with("#/") || stack.iter().any(|s| s == reference) {
            return Err(schema_error(path));
        }
        let target = root
            .pointer(&reference[1..])
            .ok_or_else(|| schema_error(path))?;
        stack.push(reference.to_owned());
        let resolved = normalize(root, target, parent, stack, path)?;
        let mut expanded = resolved
            .as_object()
            .cloned()
            .ok_or_else(|| schema_error(path))?;
        for (key, value) in node {
            if key == "x-ck-layers" {
                if let Some(allowed) = expanded.get(&key).and_then(Value::as_array) {
                    if value
                        .as_array()
                        .is_none_or(|a| a.iter().any(|v| !allowed.contains(v)))
                    {
                        return Err(schema_error(path));
                    }
                }
            }
            if key == "x-ck-apply" {
                if let Some(existing) = expanded.get(&key) {
                    if existing != &value && !delivers_live(existing) && value != "daemon_restart" {
                        return Err(schema_error(path));
                    }
                }
            }
            if expanded.get(&key).is_some_and(|v| v != &value)
                && !key.starts_with("x-ck-")
                && !["description", "default", "$schema"].contains(&key.as_str())
            {
                return Err(schema_error(path));
            }
            expanded.insert(key, value);
        }
        let result = normalize(root, &Value::Object(expanded), parent, stack, path);
        stack.pop();
        return result;
    }
    if !opaque
        && [
            "allOf",
            "anyOf",
            "if",
            "then",
            "else",
            "$dynamicRef",
            "propertyNames",
            "not",
        ]
        .iter()
        .any(|k| node.contains_key(*k))
    {
        // Ordinary validation does not enforce these keywords.
        return Err(schema_error(path));
    }
    if let Some(parent) = parent {
        for key in ["x-ck-layers", "x-ck-apply"] {
            if !node.contains_key(key) {
                if let Some(v) = parent.get(key) {
                    node.insert(key.to_owned(), v.clone());
                }
            }
        }
        if let (Some(p), Some(c)) = (
            parent.get("x-ck-layers").and_then(Value::as_array),
            node.get("x-ck-layers").and_then(Value::as_array),
        ) {
            if c.iter().any(|v| !p.contains(v)) {
                return Err(schema_error(path));
            }
        }
        if let (Some(p), Some(c)) = (parent.get("x-ck-apply"), node.get("x-ck-apply")) {
            if p != c && !delivers_live(p) && c != "daemon_restart" {
                return Err(schema_error(path));
            }
        }
    }
    let policy = Value::Object(node.clone());
    validate_vocabulary(&policy, path)?;
    validate_unit(&policy, parent, path)?;
    if !opaque {
        titled_values::check_declaration(&policy, path)?;
        validate_display_hints(&policy, path)?;
    }
    if let Some(layers) = node.get("x-ck-layers") {
        let values = layers.as_array().ok_or_else(|| schema_error(path))?;
        if values.is_empty()
            || values.iter().any(|v| {
                ![
                    Value::from("user"),
                    Value::from("workspace"),
                    Value::from("project"),
                ]
                .contains(v)
            })
            || values
                .iter()
                .enumerate()
                .any(|(i, v)| values[..i].contains(v))
        {
            return Err(schema_error(path));
        }
    }
    if opaque {
        let layers = node.get("x-ck-layers").and_then(Value::as_array);
        if layers.is_none_or(|allowed| !allowed.iter().any(|layer| layer == "user")) {
            return Err(schema_error(path));
        }
        node.insert("x-ck-layers".into(), serde_json::json!(["user"]));
    }
    if let Some(apply) = node.get("x-ck-apply") {
        serde_json::from_value::<ApplyKind>(apply.clone()).map_err(|_| schema_error(path))?;
        if ["module_restart", "daemon_restart"].contains(&apply.as_str().unwrap_or_default())
            && node.get("x-ck-layers") != Some(&serde_json::json!(["user"]))
        {
            return Err(schema_error(path));
        }
    }
    let types = node.get("type").and_then(Value::as_array);
    if let Some(types) = types.filter(|_| !opaque) {
        if credential(&policy)
            || node.contains_key("oneOf")
            || types.is_empty()
            || types.iter().enumerate().any(|(i, t)| {
                !matches!(
                    t.as_str(),
                    Some("string" | "number" | "integer" | "boolean")
                ) || types[..i].contains(t)
            })
        {
            return Err(schema_error(path));
        }
    }
    if node.contains_key("x-ck-absent")
        && !opaque
        && (policy["type"] != "object"
            || credential(&policy)
            || node.contains_key("oneOf")
            || !(node.contains_key("properties") || node.contains_key("patternProperties")))
    {
        return Err(schema_error(path));
    }
    if let Some(branches) = node
        .get_mut("oneOf")
        .filter(|_| !opaque && policy["type"] != "string")
    {
        let branches = branches.as_array_mut().ok_or_else(|| schema_error(path))?;
        if branches.len() < 2 {
            return Err(schema_error(path));
        }
        for branch in branches.iter_mut() {
            *branch = normalize(root, branch, Some(&policy), stack, path)?;
        }
        if branches.iter().any(is_opaque) || discriminator(branches).is_none() {
            return Err(schema_error(path));
        }
        return Ok(Value::Object(node));
    }
    let kind = node
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let is_credential = credential(&policy);
    let types = node.get("type").and_then(Value::as_array);
    if !opaque
        && types.is_none()
        && !matches!(
            kind.as_str(),
            "object" | "array" | "string" | "number" | "integer" | "boolean"
        )
    {
        return Err(schema_error(path));
    }
    let structural = kind == "object" && !is_credential && !opaque;
    if !structural
        && (node
            .get("description")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
            || (!is_credential
                && !node.contains_key("default")
                && !node.contains_key("x-ck-required"))
            || !node.contains_key("x-ck-apply")
            || !node.contains_key("x-ck-layers"))
    {
        return Err(schema_error(path));
    }
    if let Some(bound) = node.get("x-ck-bound") {
        let bound: Bound = serde_json::from_value(bound.clone()).map_err(|_| schema_error(path))?;
        if bound == Bound::SubsetOnly && kind != "array" {
            return Err(schema_error(path));
        }
        let numeric = |kind: &str| matches!(kind, "number" | "integer");
        if bound != Bound::SubsetOnly
            && !numeric(&kind)
            && !types.is_some_and(|types| {
                !types.is_empty() && types.iter().all(|t| t.as_str().is_some_and(numeric))
            })
        {
            let order = node
                .get("x-ck-ordering")
                .and_then(Value::as_array)
                .ok_or_else(|| schema_error(path))?;
            let boolean_values = [Value::Bool(false), Value::Bool(true)];
            let values: Vec<&Value> = if kind == "boolean" {
                boolean_values.iter().collect()
            } else if let Some(constants) = titled_values::constants(&policy) {
                constants.collect()
            } else {
                node.get("enum")
                    .and_then(Value::as_array)
                    .ok_or_else(|| schema_error(path))?
                    .iter()
                    .collect()
            };
            if (kind == "boolean" && order.as_slice() != boolean_values)
                || order.len() != values.len()
                || order.iter().any(|v| !values.contains(&v))
                || order
                    .iter()
                    .enumerate()
                    .any(|(i, v)| order[..i].contains(v))
            {
                return Err(schema_error(path));
            }
        }
    }
    if opaque {
        let mut schema = Value::Object(node);
        opaque::normalize(root, &mut schema, stack, path, true)?;
        return Ok(schema);
    }
    if structural {
        if node.get("unevaluatedProperties") != Some(&Value::Bool(false)) {
            return Err(schema_error(path));
        }
        if let Some(properties) = node.get_mut("properties") {
            for (key, child) in properties
                .as_object_mut()
                .ok_or_else(|| schema_error(path))?
            {
                *child = normalize(root, child, Some(&policy), stack, &pointer(path, key))?;
            }
        }
        if let Some(patterns) = node.get_mut("patternProperties") {
            let patterns = patterns.as_object_mut().ok_or_else(|| schema_error(path))?;
            if patterns.len() != 1 || node_has_open_map(&policy) {
                return Err(schema_error(path));
            }
            for (pattern, child) in patterns {
                schema_regex(pattern).ok_or_else(|| schema_error(path))?;
                *child = normalize(root, child, Some(&policy), stack, &pointer(path, "*"))?;
            }
        }
        if node
            .get("additionalProperties")
            .is_some_and(|v| v != &Value::Bool(false))
        {
            return Err(schema_error(path));
        }
    }
    if kind == "array" {
        let child = node.get_mut("items").ok_or_else(|| schema_error(path))?;
        *child = normalize(root, child, Some(&policy), stack, &pointer(path, "*"))?;
    }
    if let Some(pattern) = node.get("pattern") {
        schema_regex(pattern.as_str().ok_or_else(|| schema_error(path))?)
            .ok_or_else(|| schema_error(path))?;
    }
    node.remove("$defs");
    Ok(Value::Object(node))
}
fn node_has_open_map(node: &Value) -> bool {
    node.get("additionalProperties")
        .is_some_and(|v| v != &Value::Bool(false))
}

/// The only `patternProperties` key a map with `x-ck-key-kind: "project_ref"`
/// may declare: the exact form of a project id.
const PROJECT_KEY_PATTERN: &str = "^pj-[0-9a-f]{16}$";

/// `x-ck-unit` tells the Settings app what one step of a plain number means,
/// so `600000` with `"ms"` can be shown as 10 minutes. It only describes a
/// single-typed numeric leaf whose kind is `duration` or `bytes`, and each kind
/// has its own units. A union branch, a node with `oneOf`, or any other node
/// may not carry it. Opaque JSON settings are always refused here, because
/// their kind is `json`.
fn validate_unit(node: &Value, parent: Option<&Value>, path: &str) -> Result<(), Refusal> {
    let Some(unit) = node.get("x-ck-unit") else {
        return Ok(());
    };
    let units: &[&str] = match node["x-ck-kind"].as_str() {
        Some("duration") => &["ms", "s", "min", "h", "d"],
        Some("bytes") => &["bytes", "KiB", "MiB", "GiB"],
        _ => return Err(schema_error(path)),
    };
    if !unit.as_str().is_some_and(|unit| units.contains(&unit))
        || !matches!(node["type"].as_str(), Some("integer" | "number"))
        || node.get("oneOf").is_some()
        || parent.is_some_and(|parent| parent.get("oneOf").is_some())
    {
        return Err(schema_error(path));
    }
    Ok(())
}

fn validate_display_hints(node: &Value, path: &str) -> Result<(), Refusal> {
    if (node.get("x-ck-table").is_some() || node.get("x-ck-key-kind").is_some())
        && (node["type"] != "object"
            || node.get("oneOf").is_some()
            || credential(node)
            || node.get("patternProperties").is_none()
            || node
                .get("properties")
                .is_some_and(|p| p.as_object().is_none_or(|named| !named.is_empty())))
    {
        return Err(schema_error(path));
    }
    // A map keyed by project ids holds the user's own per-project choices: only
    // the user's settings file may set it, never a file inside a repository,
    // and its keys must be exactly the project id form.
    if node["x-ck-key-kind"] == "project_ref"
        && (node.get("x-ck-layers") != Some(&serde_json::json!(["user"]))
            || node["patternProperties"]
                .as_object()
                .is_none_or(|patterns| {
                    patterns.len() != 1 || !patterns.contains_key(PROJECT_KEY_PATTERN)
                }))
    {
        return Err(schema_error(path));
    }
    if node.get("x-ck-path").is_some() && (node["type"] != "string" || node["x-ck-kind"] != "path")
    {
        return Err(schema_error(path));
    }
    // A schedule is cron text, so only a plain text leaf may carry the kind.
    if node["x-ck-kind"] == "schedule" && (node["type"] != "string" || node.get("oneOf").is_some())
    {
        return Err(schema_error(path));
    }
    if node.get("x-ck-ordered").is_some()
        && (node["x-ck-ordered"] != true || node["type"] != "array" || node.get("oneOf").is_some())
    {
        return Err(schema_error(path));
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HintLocation {
    Setting,
    NestedProperty,
    ItemOrVariant,
    TitledValue,
    Other,
}

fn validate_setting_hints(
    root: &Value,
    node: &Value,
    path: &str,
    location: HintLocation,
    inherited: Option<u8>,
    ancestor_hidden: bool,
    ancestor_fleet: Option<&str>,
) -> Result<(), Refusal> {
    let setting = location == HintLocation::Setting;
    let hidden = ancestor_hidden || node.get("x-ck-hidden").is_some();
    let fleet = if let Some(mark) = node.get("x-ck-fleet") {
        if !setting || mark != true || ancestor_fleet.is_some() {
            return Err(schema_error(path));
        }
        Some(path)
    } else {
        ancestor_fleet
    };
    if let Some(marked_path) = fleet {
        // Fleet values cannot carry credentials, paths on this computer's disk,
        // or settings that only workspace or project files may set.
        let local_only = node["x-ck-kind"] == "path"
            || node
                .get("x-ck-layers")
                .and_then(Value::as_array)
                .is_some_and(|layers| !layers.iter().any(|layer| layer == "user"));
        if credential(node) || local_only {
            return Err(schema_error(marked_path));
        }
    }
    if let Some(mark) = node.get("x-ck-safety") {
        if !setting || hidden {
            return Err(schema_error(path));
        }
        safety::validate_mark(node, mark, path)?;
    }
    // Compare levels after resolving local references and applying their overrides.
    // Keep undeclared levels out of the schema; readers apply the fallback.
    let mut level = inherited;
    if let Some(value) = node.get("x-ck-level") {
        let declared = match value.as_str() {
            Some("simple") => 0,
            Some("advanced") => 1,
            Some("expert") => 2,
            _ => return Err(schema_error(path)),
        };
        if !setting || inherited.is_some_and(|parent| declared < parent) {
            return Err(schema_error(path));
        }
        level = Some(declared);
    }

    if let Some(value) = node.get("x-ck-requires") {
        if !matches!(location, HintLocation::Setting | HintLocation::TitledValue)
            || value.as_array().is_none_or(|roles| {
                roles.is_empty()
                    || roles
                        .iter()
                        .any(|role| !role.as_str().is_some_and(valid_role))
            })
        {
            return Err(schema_error(path));
        }
    }
    if let Some(value) = node.get("x-ck-platforms") {
        if !setting
            || value.as_array().is_none_or(|platforms| {
                platforms.is_empty()
                    || platforms.iter().enumerate().any(|(i, platform)| {
                        !matches!(platform.as_str(), Some("macos" | "linux" | "windows"))
                            || platforms[..i].contains(platform)
                    })
            })
        {
            return Err(schema_error(path));
        }
    }
    for hint in ["x-ck-hidden", "x-ck-needs-fleet"] {
        if node
            .get(hint)
            .is_some_and(|value| !setting || value != true)
        {
            return Err(schema_error(path));
        }
    }
    if let Some(value) = node.get("x-ck-shown-when") {
        if !setting
            || value.as_object().is_none_or(|members| members.len() != 2)
            || !value["equals"].is_string()
                && !value["equals"].is_number()
                && !value["equals"].is_boolean()
            || !value["setting"].as_str().is_some_and(|target| {
                target != path && valid_pointer(target) && points_to_visible_leaf(root, target)
            })
        {
            return Err(schema_error(path));
        }
    }
    if let Some(value) = node.get("x-ck-inherits") {
        if !matches!(
            location,
            HintLocation::Setting | HintLocation::NestedProperty
        ) || node.get("default").is_some()
            || !value
                .as_str()
                .and_then(|target| fixed_setting(root, target))
                .is_some_and(|target| {
                    !std::ptr::eq(node, target)
                        && target.get("x-ck-inherits").is_none()
                        && ["type", "enum", "x-ck-ordering"]
                            .iter()
                            .all(|key| node.get(*key) == target.get(*key))
                })
        {
            return Err(schema_error(path));
        }
    }

    let managed = path.is_empty()
        || matches!(
            location,
            HintLocation::Setting | HintLocation::NestedProperty | HintLocation::ItemOrVariant
        );
    let has_properties = managed && can_contain_named_settings(node);
    let named_settings = (setting || path.is_empty()) && has_properties;
    // Only descend into schema positions, not literal defaults or examples.
    for keyword in ["properties", "patternProperties", "dependentSchemas"] {
        if let Some(children) = node.get(keyword).and_then(Value::as_object) {
            let named = keyword == "properties" && named_settings;
            for (key, child) in children {
                let path = if named {
                    pointer(path, key)
                } else {
                    pointer(&pointer(path, keyword), key)
                };
                let location = if named {
                    HintLocation::Setting
                } else if has_properties && matches!(keyword, "properties" | "patternProperties") {
                    HintLocation::NestedProperty
                } else {
                    HintLocation::Other
                };
                validate_setting_hints(root, child, &path, location, level, hidden, fleet)?;
            }
        }
    }
    for keyword in ["oneOf", "anyOf", "allOf", "prefixItems"] {
        if let Some(children) = node.get(keyword).and_then(Value::as_array) {
            let location = if managed && keyword == "oneOf" && !is_opaque(node) {
                if setting && titled_values::constants(node).is_some() {
                    HintLocation::TitledValue
                } else if node["type"] != "string" {
                    HintLocation::ItemOrVariant
                } else {
                    HintLocation::Other
                }
            } else {
                HintLocation::Other
            };
            let path = pointer(path, keyword);
            for (i, child) in children.iter().enumerate() {
                validate_setting_hints(
                    root,
                    child,
                    &pointer(&path, &i.to_string()),
                    location,
                    level,
                    hidden,
                    fleet,
                )?;
            }
        }
    }
    for keyword in [
        "items",
        "additionalProperties",
        "unevaluatedItems",
        "unevaluatedProperties",
        "contains",
        "propertyNames",
        "not",
        "if",
        "then",
        "else",
        "contentSchema",
    ] {
        if let Some(child) = node.get(keyword) {
            let location = if managed
                && keyword == "items"
                && node["type"] == "array"
                && node.get("oneOf").is_none()
                && !is_opaque(node)
            {
                HintLocation::ItemOrVariant
            } else {
                HintLocation::Other
            };
            validate_setting_hints(
                root,
                child,
                &pointer(path, keyword),
                location,
                level,
                hidden,
                fleet,
            )?;
        }
    }
    Ok(())
}

fn can_contain_named_settings(node: &Value) -> bool {
    node["type"] == "object" && node.get("oneOf").is_none() && !credential(node) && !is_opaque(node)
}

fn fixed_setting<'a>(mut node: &'a Value, path: &str) -> Option<&'a Value> {
    let keys = path.strip_prefix('/').filter(|_| valid_pointer(path))?;
    for key in keys.split('/') {
        if !can_contain_named_settings(node) {
            return None;
        }
        let key = key.replace("~1", "/").replace("~0", "~");
        node = node["properties"].get(&key)?;
    }
    Some(node)
}

fn points_to_visible_leaf(mut node: &Value, path: &str) -> bool {
    let Some(path) = path.strip_prefix('/') else {
        return false;
    };
    for key in path.split('/') {
        if !can_contain_named_settings(node) {
            return false;
        }
        let key = key.replace("~1", "/").replace("~0", "~");
        let Some(child) = node["properties"].get(&key) else {
            return false;
        };
        if child["x-ck-hidden"] == true {
            return false;
        }
        node = child;
    }
    !can_contain_named_settings(node)
        || (node.get("patternProperties").is_some()
            && node["properties"]
                .as_object()
                .is_none_or(|named| named.is_empty()))
}

fn valid_role(role: &str) -> bool {
    // Match subc-protocol's manifest capability grammar without depending on
    // subc-protocol, which already uses this crate for settings types.
    let Some((name, version)) = role.split_once("/v") else {
        return false;
    };
    name.len() <= 64
        && schema_regex(r"\A[a-z](?:[a-z0-9]|-[a-z0-9])*\z")
            .expect("capability name pattern")
            .is_match(name)
        && !version.starts_with('0')
        && version.bytes().all(|byte| byte.is_ascii_digit())
        && version.parse::<u32>().is_ok()
}

fn validate_table_groups<'a>(
    node: &'a Value,
    path: &str,
    tables: &mut BTreeMap<&'a str, (&'a str, Option<&'a str>)>,
) -> Result<(), Refusal> {
    if is_opaque(node) {
        return Ok(());
    }
    // Group maps after resolving references, which may override table ids or
    // key hints. Unused definitions do not contribute columns.
    if let Some(id) = node["x-ck-table"].as_str() {
        let pattern = node["patternProperties"]
            .as_object()
            .and_then(|patterns| patterns.keys().next())
            .ok_or_else(|| schema_error(path))?;
        let signature = (pattern.as_str(), node["x-ck-key-kind"].as_str());
        if *tables.entry(id).or_insert(signature) != signature {
            return Err(schema_error(path));
        }
    }
    if let Some(branches) = tagged_branches(node) {
        for branch in branches {
            validate_table_groups(branch, path, tables)?;
        }
    } else if node["type"] == "object" && !credential(node) {
        if let Some(properties) = node["properties"].as_object() {
            // Report the same conflicting column even with serde_json's preserve_order feature.
            let mut sorted: Vec<_> = properties.iter().collect();
            sorted.sort_unstable_by_key(|(key, _)| *key);
            for (key, child) in sorted {
                validate_table_groups(child, &pointer(path, key), tables)?;
            }
        }
        if let Some(patterns) = node["patternProperties"].as_object() {
            for child in patterns.values() {
                validate_table_groups(child, &pointer(path, "*"), tables)?;
            }
        }
    } else if node["type"] == "array" {
        validate_table_groups(&node["items"], &pointer(path, "*"), tables)?;
    }
    Ok(())
}

fn tagged_branches(schema: &Value) -> Option<&[Value]> {
    if is_opaque(schema) || schema["type"] == "string" {
        return None;
    }
    schema.get("oneOf")?.as_array().map(Vec::as_slice)
}

fn discriminator(branches: &[Value]) -> Option<String> {
    let first = branches.first()?.get("properties")?.as_object()?;
    let candidates: Vec<_> = first
        .iter()
        .filter(|(key, v)| {
            v.get("const").is_some()
                && branches.iter().all(|b| {
                    b.get("required")
                        .and_then(Value::as_array)
                        .is_some_and(|r| r.contains(&Value::String((*key).clone())))
                })
        })
        .filter(|(key, _)| {
            let constants: Vec<_> = branches
                .iter()
                .filter_map(|b| b.get("properties")?.get(*key)?.get("const"))
                .collect();
            constants.len() == branches.len()
                && constants
                    .iter()
                    .enumerate()
                    .all(|(i, v)| !constants[..i].contains(v))
        })
        .collect();
    if candidates.len() == 1 {
        Some(candidates[0].0.clone())
    } else {
        None
    }
}
fn variant<'a>(s: &'a Value, value: &Value) -> Option<&'a Value> {
    let branches = tagged_branches(s)?;
    let key = discriminator(branches)?;
    branches.iter().find(|b| {
        value
            .get(&key)
            .is_some_and(|v| b["properties"][&key]["const"] == *v)
    })
}
/// Returns the schema for an object key, looking first in `properties` and then
/// using the first matching `patternProperties` pattern. Returns `None` if neither matches.
pub fn child_schema<'a>(s: &'a Value, key: &str) -> Option<&'a Value> {
    s.get("properties").and_then(|p| p.get(key)).or_else(|| {
        s.get("patternProperties")?
            .as_object()?
            .iter()
            .find(|(pattern, _)| schema_regex(pattern).is_some_and(|r| r.is_match(key)))
            .map(|(_, v)| v)
    })
}
fn defaults(s: &Value) -> Option<Value> {
    if credential(s) {
        return None;
    }
    if let Some(v) = s.get("default") {
        return Some(v.clone());
    }
    if is_opaque(s) {
        return None;
    }
    // An optional object with no default of its own stays absent until a
    // layer sets it; its members' defaults apply only once it exists.
    if s.get("x-ck-required") == Some(&Value::Bool(false)) {
        return None;
    }
    member_defaults(s)
}
fn member_defaults(s: &Value) -> Option<Value> {
    let properties = s.get("properties")?.as_object()?;
    Some(Value::Object(
        properties
            .iter()
            .filter_map(|(key, schema)| defaults(schema).map(|v| (key.clone(), v)))
            .collect(),
    ))
}
fn validate_defaults(s: &Value, path: &str) -> Result<(), Refusal> {
    if let Some(value) = s.get("default") {
        let mut declaration_schema = s.clone();
        strip_options(&mut declaration_schema);
        validate(
            &declaration_schema,
            value,
            path,
            Some(Layer::Default),
            false,
            &ValidationContext::default(),
        )
        .map_err(|_| schema_error(path))?;
    }
    if is_opaque(s) {
        return Ok(());
    }
    if let Some(props) = s.get("properties").and_then(Value::as_object) {
        for (key, child) in props {
            validate_defaults(child, &pointer(path, key))?;
        }
    }
    if let Some(patterns) = s.get("patternProperties").and_then(Value::as_object) {
        for child in patterns.values() {
            validate_defaults(child, path)?;
        }
    }
    if let Some(items) = s.get("items") {
        validate_defaults(items, path)?;
    }
    if let Some(branches) = tagged_branches(s) {
        for branch in branches {
            validate_defaults(branch, path)?;
        }
    }
    Ok(())
}

fn validate_setup(
    s: &Value,
    path: &str,
    depth: usize,
    named_property: bool,
    features: &mut BTreeSet<String>,
) -> Result<(), Refusal> {
    if let Some(setup) = s.get("x-ck-setup") {
        // Only top-level named objects are features, so one feature's section can
        // never contain another's. Allowing nested sections later only admits
        // schemas that are refused today, so a client built for top-level
        // features keeps reading every schema it can read now.
        if depth != 1
            || !named_property
            || s.get("type").and_then(Value::as_str) != Some("object")
            || s.get("oneOf").is_some()
            || credential(s)
            || is_opaque(s)
        {
            return Err(schema_error(path));
        }
        let setup = setup.as_object().ok_or_else(|| schema_error(path))?;
        let feature = setup
            .get("feature")
            .and_then(Value::as_str)
            .filter(|f| {
                schema_regex("^[a-z][a-z0-9_]{0,63}$")
                    .expect("feature pattern")
                    .is_match(f)
            })
            .ok_or_else(|| schema_error(path))?;
        if setup.len() != 3
            || setup
                .keys()
                .any(|key| !["feature", "order", "recommended"].contains(&key.as_str()))
            || !setup.get("order").is_some_and(|n| n.is_i64() || n.is_u64())
            || !features.insert(feature.to_owned())
        {
            return Err(schema_error(path));
        }
        let recommended = setup
            .get("recommended")
            .and_then(Value::as_object)
            .ok_or_else(|| schema_error(path))?;
        for (target, value) in recommended {
            let relative = target
                .strip_prefix(path)
                .filter(|p| p.starts_with('/'))
                .filter(|_| valid_pointer(target))
                .ok_or_else(|| schema_error(path))?;
            let mut field = s;
            for token in relative[1..].split('/') {
                if field.get("type").and_then(Value::as_str) != Some("object")
                    || tagged_branches(field).is_some()
                    || credential(field)
                    || is_opaque(field)
                {
                    return Err(schema_error(path));
                }
                let key = token.replace("~1", "/").replace("~0", "~");
                field = field
                    .get("properties")
                    .and_then(|props| props.get(&key))
                    .ok_or_else(|| schema_error(path))?;
            }
            if !is_opaque(field)
                && (field.get("type").and_then(Value::as_str) == Some("object")
                    || tagged_branches(field).is_some()
                    || schema_contains_credential(field))
            {
                return Err(schema_error(path));
            }
            // Like defaults, recommendations do not check membership in dynamic
            // x-ck-options catalogs at declaration. They are wizard proposals,
            // never daemon-applied default values.
            let mut declaration_schema = field.clone();
            strip_options(&mut declaration_schema);
            validate(
                &declaration_schema,
                value,
                target,
                None,
                false,
                &ValidationContext::default(),
            )
            .map_err(|_| schema_error(path))?;
        }
    }
    if is_opaque(s) {
        return Ok(());
    }
    for keyword in ["properties", "patternProperties"] {
        if let Some(properties) = s.get(keyword).and_then(Value::as_object) {
            // Visit keys in sorted order: serde_json keeps document order when
            // another crate in the build enables `preserve_order`, and the
            // duplicate-feature refusal must name the same section either way.
            let mut sorted: Vec<_> = properties.iter().collect();
            sorted.sort_unstable_by(|left, right| left.0.cmp(right.0));
            for (key, child) in sorted {
                validate_setup(
                    child,
                    &pointer(path, key),
                    depth + 1,
                    keyword == "properties",
                    features,
                )?;
            }
        }
    }
    if let Some(items) = s.get("items") {
        validate_setup(items, path, depth + 1, false, features)?;
    }
    if let Some(branches) = tagged_branches(s) {
        for branch in branches {
            validate_setup(branch, path, depth + 1, false, features)?;
        }
    }
    Ok(())
}

fn schema_contains_credential(s: &Value) -> bool {
    credential(s)
        || ["properties", "patternProperties"].iter().any(|key| {
            s.get(*key)
                .and_then(Value::as_object)
                .is_some_and(|props| props.values().any(schema_contains_credential))
        })
        || s.get("items").is_some_and(schema_contains_credential)
        || tagged_branches(s)
            .is_some_and(|branches| branches.iter().any(schema_contains_credential))
}

fn validate_fleet(
    s: &Value,
    value: &Value,
    path: &str,
    c: &ValidationContext,
) -> Result<(), Refusal> {
    if s["x-ck-fleet"] == true {
        return Ok(());
    }
    // Structural ancestors carry the overlay to a named setting. An empty root
    // has no edits; an empty object at a setting can create that object.
    if let Some(object) = value
        .as_object()
        .filter(|object| can_contain_named_settings(s) && (path.is_empty() || !object.is_empty()))
    {
        // Report the same first forbidden key even in builds using preserve_order.
        for (key, value) in object.iter().collect::<BTreeMap<_, _>>() {
            validate_fleet(
                child_schema(s, key).unwrap_or(&Value::Null),
                value,
                &pointer(path, key),
                c,
            )?;
        }
        Ok(())
    } else {
        Err(refusal(RefusalCode::LayerForbidden, path, c))
    }
}

fn validate(
    s: &Value,
    value: &Value,
    path: &str,
    layer: Option<Layer>,
    partial: bool,
    c: &ValidationContext,
) -> Result<(), Refusal> {
    let invalid = || refusal(RefusalCode::ValueInvalid, path, c);
    let broke = |rule| invalid().with_rule(rule);
    let opaque = is_opaque(s);
    if opaque && matches!(layer, Some(Layer::Workspace | Layer::Project)) {
        return Err(refusal(RefusalCode::LayerForbidden, path, c));
    }
    if value.is_null() {
        return Err(match type_names(&s["type"]) {
            Some(expected) if !matches_type(&s["type"], value) => {
                broke(RefusalRule::Type { expected })
            }
            _ => invalid(),
        });
    }
    if canonical_json(value).is_err() {
        return Err(invalid());
    }
    if contains_expansion(value) {
        return Err(broke(RefusalRule::Expansion));
    }
    // Fleet uses x-ck-fleet, not the file-layer allowlist.
    if let Some(layer) = layer.filter(|&layer| !matches!(layer, Layer::Default | Layer::Fleet)) {
        if let Some(layers) = s.get("x-ck-layers").and_then(Value::as_array) {
            if !layers.contains(&serde_json::to_value(layer).expect("layer enum")) {
                return Err(refusal(RefusalCode::LayerForbidden, path, c));
            }
        }
    }
    if credential(s) {
        // A schema default cannot supply a vault reference, even inside an object or array.
        return if layer != Some(Layer::Default) && is_vault_reference(value) {
            Ok(())
        } else {
            Err(broke(RefusalRule::Credential))
        };
    }
    if let Some(branches) = tagged_branches(s) {
        if let Some(branch) = variant(s, value) {
            return validate(branch, value, path, layer, partial, c);
        }
        if partial {
            let key = discriminator(branches).expect("normalized discriminator");
            if value.get(&key).is_none() {
                // Without an inherited variant, a standalone layer check accepts
                // only overlays valid under every branch. Tuple review selects the
                // actual inherited branch before checking its policies again.
                for branch in branches {
                    validate(branch, value, path, layer, true, c)?;
                }
                return Ok(());
            }
        }
        return Err(broke(RefusalRule::Variant));
    }
    if opaque {
        if !opaque::matches(s, value) {
            return Err(invalid());
        }
    } else {
        if !matches_type(&s["type"], value) {
            return Err(match type_names(&s["type"]) {
                Some(expected) => broke(RefusalRule::Type { expected }),
                None => invalid(),
            });
        }
        if let Some(constant) = s.get("const").filter(|v| !same_scalar(v, value)) {
            return Err(broke(RefusalRule::Const {
                value: constant.clone(),
            }));
        }
        if let Some(values) = s
            .get("enum")
            .and_then(Value::as_array)
            .filter(|a| !a.iter().any(|v| same_scalar(v, value)))
        {
            return Err(broke(RefusalRule::Enum {
                values: values.clone(),
            }));
        }
        if let Some(constants) = titled_values::constants(s)
            .filter(|constants| !constants.clone().any(|constant| constant == value))
        {
            return Err(broke(RefusalRule::Enum {
                values: constants.cloned().collect(),
            }));
        }
    }
    if let Some(options) = s.get("x-ck-options") {
        if options.get("closed") == Some(&Value::Bool(true)) {
            // Runtime closed-picker checks require pinned caller-supplied evidence;
            // a schema enum cannot substitute for an unavailable catalog.
            let set = c.closed_options.get(path);
            if set.is_none_or(|values| !values.iter().any(|v| same_scalar(v, value))) {
                return Err(broke(RefusalRule::ClosedOption));
            }
        }
    }
    if opaque {
        return Ok(());
    }
    if let Some(text) = value.as_str() {
        if text.contains("{env:") || text.contains("{file:") {
            return Err(broke(RefusalRule::Expansion));
        }
        let len = text.chars().count() as u64;
        if let Some(bound) = s
            .get("minLength")
            .and_then(Value::as_u64)
            .filter(|&n| len < n)
        {
            return Err(broke(RefusalRule::MinLength { bound }));
        }
        if let Some(bound) = s
            .get("maxLength")
            .and_then(Value::as_u64)
            .filter(|&n| len > n)
        {
            return Err(broke(RefusalRule::MaxLength { bound }));
        }
        if let Some(pattern) = s
            .get("pattern")
            .and_then(Value::as_str)
            .filter(|p| !schema_regex(p).expect("normalized pattern").is_match(text))
        {
            return Err(broke(RefusalRule::Pattern {
                pattern: pattern.into(),
            }));
        }
        if s["x-ck-kind"] == "schedule" {
            schedule::check(text).map_err(|problem| broke(RefusalRule::Schedule { problem }))?;
        }
    }
    if let Some(n) = value.as_f64() {
        for (key, fails) in [
            ("minimum", false),
            ("maximum", false),
            ("exclusiveMinimum", true),
            ("exclusiveMaximum", true),
        ] {
            let Some(declared) = s.get(key).and_then(Value::as_number) else {
                continue;
            };
            let Some(bound) = declared.as_f64() else {
                continue;
            };
            let is_min = key.ends_with("Minimum") || key == "minimum";
            if if is_min {
                n < bound || (fails && n == bound)
            } else {
                n > bound || (fails && n == bound)
            } {
                let (bound, exclusive) = (declared.clone(), fails);
                return Err(broke(if is_min {
                    RefusalRule::Minimum { bound, exclusive }
                } else {
                    RefusalRule::Maximum { bound, exclusive }
                }));
            }
        }
    }
    if let Some(object) = value.as_object() {
        // `{"env": "NAME"}` and `{"file": "path"}` are the old value-reference
        // forms: a module expanding them would read input nobody approved. Only
        // that exact shape is refused; a lone `env` or `file` key holding a
        // map or list is ordinary data, such as a declared map of shell
        // environment variables.
        if object.len() == 1
            && object
                .iter()
                .any(|(k, v)| (k == "env" || k == "file") && v.is_string())
        {
            return Err(broke(RefusalRule::Reference));
        }
        for (key, child) in object {
            let child_path = pointer(path, key);
            let schema = child_schema(s, key).ok_or_else(|| {
                refusal(RefusalCode::ValueInvalid, &child_path, c)
                    .with_rule(RefusalRule::Undeclared)
            })?;
            validate(schema, child, &child_path, layer, partial, c)?;
        }
        if !partial {
            if let Some(required) = s.get("required").and_then(Value::as_array) {
                for key in required {
                    let key = key.as_str().ok_or_else(invalid)?;
                    if !object.contains_key(key) {
                        return Err(refusal(RefusalCode::ValueInvalid, &pointer(path, key), c)
                            .with_rule(RefusalRule::Required { key: key.into() }));
                    }
                }
            }
            if let Some(props) = s.get("properties").and_then(Value::as_object) {
                for (key, schema) in props {
                    if schema.get("x-ck-required") == Some(&Value::Bool(true))
                        && !object.contains_key(key)
                    {
                        return Err(refusal(RefusalCode::ValueInvalid, &pointer(path, key), c)
                            .with_rule(RefusalRule::Required { key: key.clone() }));
                    }
                }
            }
        }
    }
    if let Some(array) = value.as_array() {
        let count = array.len() as u64;
        if let Some(bound) = s
            .get("minItems")
            .and_then(Value::as_u64)
            .filter(|&n| count < n)
        {
            return Err(broke(RefusalRule::MinItems { bound }));
        }
        if let Some(bound) = s
            .get("maxItems")
            .and_then(Value::as_u64)
            .filter(|&n| count > n)
        {
            return Err(broke(RefusalRule::MaxItems { bound }));
        }
        if s.get("uniqueItems") == Some(&Value::Bool(true)) {
            let mut seen = HashSet::with_capacity(array.len());
            if array
                .iter()
                .filter_map(|v| canonical_json(v).ok())
                .any(|v| !seen.insert(v))
            {
                return Err(broke(RefusalRule::UniqueItems));
            }
        }
        let ids_declared = s["items"]["properties"].get("id").is_some();
        let mut ids = HashSet::new();
        for (i, child) in array.iter().enumerate() {
            if ids_declared {
                if let Some(id) = child.get("id") {
                    if !ids.insert(id.to_string()) {
                        return Err(broke(RefusalRule::DuplicateId));
                    }
                }
            }
            validate(
                &s["items"],
                child,
                &pointer(path, &i.to_string()),
                layer,
                false,
                c,
            )?;
        }
    }
    Ok(())
}
/// The JSON type names a `type` keyword declares, or `None` when it declares none.
fn type_names(kind: &Value) -> Option<Vec<String>> {
    match kind {
        Value::String(kind) => Some(vec![kind.clone()]),
        Value::Array(kinds) => Some(
            kinds
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
        ),
        _ => None,
    }
}
fn matches_type(kind: &Value, value: &Value) -> bool {
    match kind.as_str() {
        Some("object") => value.is_object(),
        Some("array") => value.is_array(),
        Some("string") => value.is_string(),
        Some("boolean") => value.is_boolean(),
        Some("number") => value.is_number(),
        Some("integer") => value.as_f64().is_some_and(|n| n.fract() == 0.0),
        Some("null") => value.is_null(),
        _ => kind
            .as_array()
            .is_some_and(|types| types.iter().any(|kind| matches_type(kind, value))),
    }
}
fn same_scalar(a: &Value, b: &Value) -> bool {
    match (canonical_json(a), canonical_json(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}
fn permits_tightening(schema: &Value, current: &Value, candidate: &Value) -> bool {
    if current == candidate {
        return true;
    }
    if !is_opaque(schema) && !credential(schema) {
        if let (Some(old), Some(new)) = (current.as_object(), candidate.as_object()) {
            let schema = if tagged_branches(schema).is_some() {
                match (variant(schema, current), variant(schema, candidate)) {
                    (Some(before), Some(after)) if std::ptr::eq(before, after) => before,
                    _ => return false,
                }
            } else {
                schema
            };
            return (old.len() == new.len() || schema.get("x-ck-absent").is_some())
                && old.iter().all(|(key, value)| {
                    new.get(key).is_some_and(|next| {
                        child_schema(schema, key)
                            .is_some_and(|child| permits_tightening(child, value, next))
                    })
                });
        }
    }
    schema
        .get("x-ck-bound")
        .and_then(|value| Bound::deserialize(value).ok())
        .is_some_and(|bound| bound_ok(schema, bound, current, candidate))
}

fn bound_ok(s: &Value, bound: Bound, lower: &Value, higher: &Value) -> bool {
    if bound == Bound::SubsetOnly {
        let (Some(a), Some(b)) = (lower.as_array(), higher.as_array()) else {
            return false;
        };
        let allowed: HashSet<_> = a.iter().filter_map(|v| canonical_json(v).ok()).collect();
        return a
            .iter()
            .chain(b)
            .all(|v| !v.is_object() && !v.is_array() && !v.is_null())
            && b.iter()
                .all(|v| canonical_json(v).is_ok_and(|v| allowed.contains(&v)));
    }
    let comparison = if let Some(order) = s.get("x-ck-ordering").and_then(Value::as_array) {
        order
            .iter()
            .position(|v| same_scalar(v, higher))
            .zip(order.iter().position(|v| same_scalar(v, lower)))
            .map(|(h, l)| h.cmp(&l))
    } else {
        higher
            .as_f64()
            .zip(lower.as_f64())
            .and_then(|(h, l)| h.partial_cmp(&l))
    };
    comparison.is_some_and(|cmp| {
        if bound == Bound::RaiseOnly {
            !cmp.is_lt()
        } else {
            !cmp.is_gt()
        }
    })
}
fn merge(
    s: &Value,
    lower: &mut Value,
    higher: &Value,
    path: &str,
    layer: Layer,
    sources: &mut BTreeMap<String, Layer>,
    c: &ValidationContext,
) -> Result<(), Refusal> {
    if let Some(hint) = s
        .get("x-ck-bound")
        .filter(|_| matches!(layer, Layer::Workspace | Layer::Project))
    {
        let refused = || refusal(RefusalCode::BoundViolated, path, c);
        let bound = Bound::deserialize(hint).map_err(|_| refused())?;
        if !bound_ok(s, bound, lower, higher) {
            return Err(refused().with_rule(RefusalRule::Bound { bound }));
        }
    }
    if credential(s) || is_opaque(s) {
        *lower = higher.clone();
        sources.insert(path.into(), layer);
        return Ok(());
    }
    let schema = if let Some(branches) = tagged_branches(s) {
        let key = discriminator(branches).expect("normalized union");
        if lower.get(&key).is_some()
            && higher.get(&key).is_some()
            && lower.get(&key) != higher.get(&key)
        {
            // Editing any field fixes the variant, even without an explicit
            // discriminator. A fleet value never meets a local layer here: the
            // one-unit merge leaves it out of any setting a local layer sets.
            let fixes_variant = |&source| source != Layer::Default;
            let prefix = format!("{path}/");
            if sources.get(path).is_some_and(fixes_variant)
                || sources
                    .range(prefix.clone()..)
                    .take_while(|(p, _)| p.starts_with(&prefix))
                    .any(|(_, source)| fixes_variant(source))
            {
                return Err(refusal(RefusalCode::ValueInvalid, &pointer(path, &key), c));
            }
            *lower = higher.clone();
            remove_sources(sources, path);
            mark_sources(s, higher, path, layer, sources);
            return Ok(());
        }
        variant(s, higher)
            .or_else(|| variant(s, lower))
            .ok_or_else(|| refusal(RefusalCode::ValueInvalid, path, c))?
    } else {
        s
    };
    if let Some(object) = higher.as_object() {
        if !lower.is_object() {
            return Err(refusal(RefusalCode::ValueInvalid, path, c));
        }
        let target = lower.as_object_mut().expect("object");
        for (key, value) in object {
            let child = child_schema(schema, key)
                .ok_or_else(|| refusal(RefusalCode::ValueInvalid, &pointer(path, key), c))?;
            let child_path = pointer(path, key);
            if let Some(existing) = target.get_mut(key) {
                merge(child, existing, value, &child_path, layer, sources, c)?;
            } else {
                let default = defaults(child);
                if default.is_none()
                    && child.get("x-ck-required") == Some(&Value::Bool(false))
                    && (!value.is_object() || is_opaque(child) || credential(child))
                {
                    // An optional field has no lower value for a bound to compare.
                    mark_sources(child, value, &child_path, layer, sources);
                    target.insert(key.clone(), value.clone());
                    continue;
                }
                let initial = default.or_else(|| {
                    // The first layer to set an optional object starts
                    // from its members' defaults.
                    if value.is_object() && !is_opaque(child) && !credential(child) {
                        member_defaults(child)
                    } else {
                        None
                    }
                });
                if let Some(default) = &initial {
                    mark_sources(child, default, &child_path, Layer::Default, sources);
                }
                let mut initial = initial.unwrap_or_else(|| {
                    if value.is_object() {
                        serde_json::json!({})
                    } else {
                        value.clone()
                    }
                });
                merge(child, &mut initial, value, &child_path, layer, sources, c)?;
                target.insert(key.clone(), initial);
            }
        }
    } else {
        if lower.is_object() || lower.is_array() != higher.is_array() {
            return Err(refusal(RefusalCode::ValueInvalid, path, c));
        }
        *lower = higher.clone();
        remove_sources(sources, path);
        mark_sources(s, higher, path, layer, sources);
    }
    Ok(())
}
/// Forget the sources of `path` and of everything inside it. This looks only at
/// those entries, because it runs once for each value of a file.
fn remove_sources(sources: &mut BTreeMap<String, Layer>, path: &str) {
    sources.remove(path);
    let prefix = format!("{path}/");
    let inside: Vec<_> = sources
        .range(prefix.clone()..)
        .map(|(place, _)| place)
        .take_while(|place| place.starts_with(&prefix))
        .cloned()
        .collect();
    for place in inside {
        sources.remove(&place);
    }
}
fn mark_sources(
    s: &Value,
    v: &Value,
    path: &str,
    layer: Layer,
    sources: &mut BTreeMap<String, Layer>,
) {
    if is_opaque(s) {
        sources.insert(path.into(), layer);
        return;
    }
    let s = variant(s, v).unwrap_or(s);
    if let Some(object) = v.as_object() {
        if is_vault_reference(v) {
            sources.insert(path.into(), layer);
        } else {
            for (key, value) in object {
                mark_sources(
                    child_schema(s, key).unwrap_or(&Value::Null),
                    value,
                    &pointer(path, key),
                    layer,
                    sources,
                );
            }
        }
    } else {
        sources.insert(path.into(), layer);
    }
}

fn mark_empty_sources(
    s: &Value,
    v: &Value,
    path: &str,
    layers: &[(Layer, &Value)],
    sources: &mut BTreeMap<String, Layer>,
) {
    let Some(object) = v.as_object() else { return };
    if is_opaque(s) || is_vault_reference(v) {
        return;
    }
    if object.is_empty() {
        if !path.is_empty() {
            // No document holding this path means an optional object's member
            // default materialized it, so the default layer supplied it.
            let layer = layers
                .iter()
                .rev()
                .find(|(_, document)| document.pointer(path).is_some_and(Value::is_object))
                .map_or(Layer::Default, |(layer, _)| *layer);
            sources.insert(path.into(), layer);
        }
    } else {
        let s = variant(s, v).unwrap_or(s);
        for (key, value) in object {
            mark_empty_sources(
                child_schema(s, key).unwrap_or(&Value::Null),
                value,
                &pointer(path, key),
                layers,
                sources,
            );
        }
    }
}

fn collect_credentials(s: &Value, value: &Value, out: &mut BTreeSet<Digest>) {
    visit_credentials(s, value, &mut |credential| {
        if let Ok(d) = digest(PURPOSE_VALUE, credential) {
            out.insert(d);
        }
    });
}

fn visit_credentials<'a>(s: &Value, value: &'a Value, visit: &mut impl FnMut(&'a Value)) {
    if is_opaque(s) {
        return;
    }
    let s = variant(s, value).unwrap_or(s);
    if credential(s) {
        visit(value);
    } else if let Some(o) = value.as_object() {
        for (key, v) in o {
            if let Some(child) = child_schema(s, key) {
                visit_credentials(child, v, visit);
            }
        }
    } else if let Some(a) = value.as_array() {
        for v in a {
            visit_credentials(&s["items"], v, visit);
        }
    }
}
fn check_credentials(
    s: &Value,
    value: &Value,
    path: &str,
    user: &BTreeSet<Digest>,
    c: &ValidationContext,
) -> Result<(), Refusal> {
    if is_opaque(s) {
        return Ok(());
    }
    let s = variant(s, value).unwrap_or(s);
    if credential(s) {
        let d = digest(PURPOSE_VALUE, value)
            .map_err(|_| refusal(RefusalCode::ValueInvalid, path, c))?;
        if c.project_id.is_none() || user.contains(&d) || !c.project_credentials.contains(&d) {
            return Err(refusal(RefusalCode::CredentialShared, path, c));
        }
    } else if let Some(o) = value.as_object() {
        for (key, v) in o {
            if let Some(child) = child_schema(s, key) {
                check_credentials(child, v, &pointer(path, key), user, c)?;
            }
        }
    } else if let Some(a) = value.as_array() {
        for (i, v) in a.iter().enumerate() {
            check_credentials(&s["items"], v, &pointer(path, &i.to_string()), user, c)?;
        }
    }
    Ok(())
}
fn record(s: &Value, value: &Value) -> Result<Value, crate::CanonicalError> {
    if is_opaque(s) {
        return Ok(value.clone());
    }
    if credential(s) {
        return serde_json::to_value(RecordedValue::redacted(value)?)
            .map_err(|_| crate::CanonicalError::Serialization);
    }
    let schema = variant(s, value).unwrap_or(s);
    match value {
        Value::Object(o) => Ok(Value::Object(
            o.iter()
                .map(|(key, v)| {
                    // Unknown keys have no trusted type. Redact them rather than letting
                    // a rejected literal escape through an unrecognized schema path.
                    let v = if let Some(child) = child_schema(schema, key) {
                        record(child, v)?
                    } else {
                        serde_json::to_value(RecordedValue::redacted(v)?)
                            .map_err(|_| crate::CanonicalError::Serialization)?
                    };
                    Ok((key.clone(), v))
                })
                .collect::<Result<_, crate::CanonicalError>>()?,
        )),
        Value::Array(a) => Ok(Value::Array(
            a.iter()
                .map(|v| record(&schema["items"], v))
                .collect::<Result<_, _>>()?,
        )),
        other => Ok(other.clone()),
    }
}

fn strip_options(s: &mut Value) {
    let opaque = is_opaque(s);
    let tagged = tagged_branches(s).is_some();
    let Some(node) = s.as_object_mut() else {
        return;
    };
    node.remove("x-ck-options");
    // Walk schema children, not literals such as defaults and enum values.
    if opaque {
        return;
    }
    for key in ["properties", "patternProperties"] {
        if let Some(children) = node.get_mut(key).and_then(Value::as_object_mut) {
            children.values_mut().for_each(strip_options);
        }
    }
    if let Some(items) = node.get_mut("items") {
        strip_options(items);
    }
    if let Some(branches) = node
        .get_mut("oneOf")
        .filter(|_| tagged)
        .and_then(Value::as_array_mut)
    {
        branches.iter_mut().for_each(strip_options);
    }
}
fn validate_vocabulary(node: &Value, path: &str) -> Result<(), Refusal> {
    let vocabulary: Value =
        serde_json::from_str(VOCABULARY_META_SCHEMA).expect("committed vocabulary");
    for (key, value) in node.as_object().expect("schema object") {
        if !key.starts_with("x-ck-") {
            continue;
        }
        let definition = vocabulary["properties"]
            .get(key)
            .ok_or_else(|| schema_error(path))?;
        if let Some(values) = definition.get("enum").and_then(Value::as_array) {
            if !values.contains(value) {
                return Err(schema_error(path));
            }
        }
        if let Some(t) = definition.get("type").and_then(Value::as_str) {
            let valid = match t {
                "object" => value.is_object(),
                "array" => value.is_array(),
                "string" => value.is_string(),
                "boolean" => value.is_boolean(),
                "number" => value.is_number(),
                _ => false,
            };
            if !valid {
                return Err(schema_error(path));
            }
        }
        if let Some(pattern) = definition["pattern"].as_str() {
            let regex = schema_regex(pattern).expect("committed vocabulary pattern");
            if !value.as_str().is_some_and(|s| regex.is_match(s)) {
                return Err(schema_error(path));
            }
        }
    }
    if let Some(options) = node.get("x-ck-options") {
        let o = options.as_object().ok_or_else(|| schema_error(path))?;
        if o.keys().any(|k| {
            ![
                "source",
                "items_pointer",
                "value_pointer",
                "label_pointer",
                "depends_on",
                "closed",
                "items_from_parent_pointer",
            ]
            .contains(&k.as_str())
        }) {
            return Err(schema_error(path));
        }
        for p in ["items_pointer", "value_pointer", "label_pointer"] {
            if !options
                .get(p)
                .and_then(Value::as_str)
                .is_some_and(valid_pointer)
            {
                return Err(schema_error(path));
            }
        }
        if options
            .get("items_from_parent_pointer")
            .is_some_and(|v| !v.as_str().is_some_and(valid_pointer))
        {
            return Err(schema_error(path));
        }
        if !options.get("closed").is_some_and(Value::is_boolean) {
            return Err(schema_error(path));
        }
        let deps = options
            .get("depends_on")
            .and_then(Value::as_array)
            .ok_or_else(|| schema_error(path))?;
        if deps.iter().any(|p| !p.as_str().is_some_and(valid_pointer)) {
            return Err(schema_error(path));
        }
        let source = options
            .get("source")
            .and_then(Value::as_object)
            .ok_or_else(|| schema_error(path))?;
        if source
            .keys()
            .any(|k| !["module", "op", "params"].contains(&k.as_str()))
            || !["module", "op"].iter().all(|k| {
                source
                    .get(*k)
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty())
            })
            || !source.get("params").is_some_and(Value::is_object)
        {
            return Err(schema_error(path));
        }
    }
    if let Some(order) = node.get("x-ck-ordering").and_then(Value::as_array) {
        if order.len() < 2
            || order
                .iter()
                .any(|v| v.is_null() || v.is_array() || v.is_object())
            || order
                .iter()
                .enumerate()
                .any(|(i, v)| order[..i].iter().any(|x| same_scalar(x, v)))
        {
            return Err(schema_error(path));
        }
    }
    Ok(())
}
fn valid_pointer(s: &str) -> bool {
    if !s.is_empty() && !s.starts_with('/') {
        return false;
    }
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '~' && !matches!(chars.next(), Some('0' | '1')) {
            return false;
        }
    }
    true
}

fn overlay_schema(s: &Value, lower: &Value, higher: &Value) -> Value {
    if is_opaque(s) {
        return s.clone();
    }
    let selected = variant(s, higher)
        .or_else(|| variant(s, lower))
        .unwrap_or(s);
    let mut result = selected.clone();
    if let Some(properties) = result.get_mut("properties").and_then(Value::as_object_mut) {
        for (key, child) in properties {
            *child = overlay_schema(child, &lower[key], &higher[key]);
        }
    }
    result
}

fn contains_expansion(v: &Value) -> bool {
    match v {
        Value::String(s) => s.contains("{env:") || s.contains("{file:"),
        Value::Array(a) => a.iter().any(contains_expansion),
        Value::Object(o) => o
            .iter()
            .any(|(k, v)| k.contains("{env:") || k.contains("{file:") || contains_expansion(v)),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn field(kind: &str, default: Value) -> Value {
        json!({"type":kind,"description":"A configurable value", "default":default,"x-ck-apply":"live","x-ck-layers":["user","workspace","project"]})
    }
    fn credential_field() -> Value {
        json!({
            "type":"object",
            "description":"A credential reference",
            "x-ck-kind":"credential_ref",
            "x-ck-apply":"live",
            "x-ck-layers":["user","workspace","project"]
        })
    }
    fn object(properties: Value) -> Value {
        json!({"type":"object","properties":properties,"unevaluatedProperties":false})
    }
    fn schema(properties: Value) -> Schema {
        let mut value = object(properties);
        value["$schema"] = json!("https://json-schema.org/draft/2020-12/schema");
        Schema::new(value).unwrap()
    }
    fn context() -> ValidationContext {
        ValidationContext::new("module", Some("project-one".into()))
    }

    fn display_map(pattern: &str) -> Value {
        json!({
            "type":"object","unevaluatedProperties":false,
            "patternProperties":{pattern: field("integer", json!(1))}
        })
    }

    fn display_schema(properties: Value) -> Value {
        let mut declaration = object(properties);
        declaration["$schema"] = json!("https://json-schema.org/draft/2020-12/schema");
        declaration
    }

    fn display_refused_at(declaration: Value, path: &str) {
        let refusal = Schema::new(declaration).unwrap_err();
        assert_eq!(refusal.code, RefusalCode::SchemaInvalid);
        assert_eq!(refusal.path, path);
    }

    #[test]
    fn fleet_overlay_sets_only_marked_settings_and_user_wins() {
        let mut leaf = field("integer", json!(1));
        leaf["x-ck-fleet"] = json!(true);
        leaf["x-ck-layers"] = json!(["user"]);
        leaf["x-ck-apply"] = json!("module_restart");
        let mut group = object(json!({"value": field("integer", json!(2))}));
        group["x-ck-fleet"] = json!(true);
        let s = schema(json!({"group": {
            "type":"object", "unevaluatedProperties":false,
            "properties":{
                "marked/leaf~": leaf, "shared": group,
                "local": field("integer", json!(3)), "z": field("boolean", json!(false))
            }
        }}));
        let c = context();
        let fleet = LayerValue::new(
            Layer::Fleet,
            json!({"group":{"marked/leaf~": 10, "shared":{"value":20}}}),
        );
        s.validate_layer(Layer::Fleet, &fleet.value, &c).unwrap();
        let reviewed = s.review_tuple(std::slice::from_ref(&fleet), &c).unwrap();
        assert_eq!(reviewed.effective["group"]["marked/leaf~"], 10);
        assert_eq!(reviewed.sources["/group/marked~1leaf~0"], Layer::Fleet);

        let user = LayerValue::new(Layer::User, json!({"group":{"marked/leaf~":11,"local":4}}));
        let reviewed = s.review_tuple(&[fleet.clone(), user.clone()], &c).unwrap();
        assert_eq!(
            reviewed.effective,
            json!({"group":{"marked/leaf~":11,"shared":{"value":20},"local":4,"z":false}})
        );
        assert_eq!(reviewed.sources["/group/marked~1leaf~0"], Layer::User);
        assert_eq!(reviewed.sources["/group/shared/value"], Layer::Fleet);
        assert_eq!(reviewed.sources["/group/z"], Layer::Default);
        assert_eq!(
            s.review_tuple(&[user, fleet], &c).unwrap_err().code,
            RefusalCode::LayerForbidden
        );

        let bad = json!({"group":{"marked/leaf~":10, "z":true, "local":4}});
        let error = s
            .review_tuple_attributed(&[LayerValue::new(Layer::Fleet, bad.clone())], &c)
            .unwrap_err();
        assert_eq!(error.layer, Some(Layer::Fleet));
        assert_eq!(error.refusal.code, RefusalCode::LayerForbidden);
        assert_eq!(error.refusal.path, "/group/local");
        assert_eq!(s.validate_layer(Layer::Fleet, &bad, &c), Err(error.refusal));

        let invalid = LayerValue::new(Layer::Fleet, json!({"group":{"shared":{"value":false}}}));
        let error = s.review_tuple(&[invalid], &c).unwrap_err();
        assert_eq!(error.code, RefusalCode::ValueInvalid);
        assert_eq!(error.path, "/group/shared/value");
    }

    #[test]
    fn settings_through_fleet_excludes_required_local_settings() {
        let mut marked = object(json!({
            "limit": field("integer", json!(1)),
            "enabled": field("boolean", json!(true))
        }));
        marked["x-ck-fleet"] = json!(true);
        let mut name = field("string", Value::Null);
        name.as_object_mut().unwrap().remove("default");
        name["x-ck-required"] = json!(true);
        let s = schema(json!({
            "marked": marked,
            "name": name
        }));
        let c = context();
        let fleet = LayerValue::new(Layer::Fleet, json!({"marked":{"limit":7}}));
        let preview = s.settings_through_fleet(Some(&fleet.value), &c).unwrap();
        let user = LayerValue::new(Layer::User, json!({"name":"local"}));
        let full = s.review_tuple(&[fleet, user], &c).unwrap();

        assert_eq!(
            preview.effective,
            json!({"marked":{"limit":7,"enabled":true}})
        );
        assert_eq!(preview.effective["marked"], full.effective["marked"]);
        assert_eq!(preview.sources["/marked/limit"], Layer::Fleet);
        assert_eq!(preview.sources["/marked/enabled"], Layer::Default);
    }

    #[test]
    fn fleet_hint_changes_schema_digest_and_resolves_named_use_sites() {
        let mut declaration = display_schema(json!({"limit":{"$ref":"#/$defs/limit"}}));
        declaration["$defs"] = json!({"limit":field("integer", json!(1))});
        let baseline = Schema::new(declaration.clone()).unwrap();
        declaration["$defs"]["limit"]["x-ck-fleet"] = json!(true);
        let marked = Schema::new(declaration).unwrap();
        assert_eq!(
            marked.normalized()["properties"]["limit"]["x-ck-fleet"],
            true
        );
        assert_ne!(baseline.digest().unwrap(), marked.digest().unwrap());
        assert_eq!(baseline.settings_defaults(), marked.settings_defaults());
    }

    #[test]
    fn fleet_hint_requires_true_on_a_named_setting() {
        let mut leaf = field("integer", json!(1));
        for value in [json!(false), json!("true"), Value::Null] {
            leaf["x-ck-fleet"] = value;
            display_refused_at(display_schema(json!({"limit":leaf})), "/limit");
        }
        let mut root = display_schema(json!({}));
        root["x-ck-fleet"] = json!(true);
        display_refused_at(root, "");

        leaf["x-ck-fleet"] = json!(true);
        let mut list = field("array", json!([]));
        list["items"] = leaf.clone();
        display_refused_at(display_schema(json!({"list": list})), "/list/items");
        let map =
            json!({"type":"object","unevaluatedProperties":false,"patternProperties":{"^a":leaf}});
        display_refused_at(
            display_schema(json!({"map":map})),
            "/map/patternProperties/^a",
        );

        let mut group = object(json!({"nested":leaf}));
        group["x-ck-fleet"] = json!(true);
        display_refused_at(display_schema(json!({"group":group})), "/group/nested");
    }

    #[test]
    fn fleet_hint_refuses_credentials_on_or_below_the_mark() {
        let mut credential = credential_field();
        let mut list = field("array", json!([]));
        list["items"] = object(json!({"restricted":credential}));
        list["x-ck-fleet"] = json!(true);
        display_refused_at(display_schema(json!({"list":list})), "/list");

        credential["x-ck-fleet"] = json!(true);
        display_refused_at(
            display_schema(json!({"restricted":credential})),
            "/restricted",
        );
    }

    #[test]
    fn fleet_opaque_setting_is_validated_as_a_whole() {
        let mut opaque = field("object", json!({"number":1}));
        opaque["x-ck-kind"] = json!("json");
        opaque["x-ck-fleet"] = json!(true);
        opaque["properties"] = json!({"number":{"type":"integer"}});
        let s = schema(json!({"opaque":opaque}));
        let good = LayerValue::new(Layer::Fleet, json!({"opaque":{"number":2}}));
        let result = s.review_tuple(&[good], &context()).unwrap();
        assert_eq!(result.effective["opaque"], json!({"number":2}));
        assert_eq!(result.sources["/opaque"], Layer::Fleet);
        let bad = LayerValue::new(Layer::Fleet, json!({"opaque":{"number":"bad"}}));
        assert_eq!(
            s.review_tuple(&[bad], &context()).unwrap_err().code,
            RefusalCode::ValueInvalid
        );
        opaque["properties"]["number"]["x-ck-fleet"] = json!(true);
        display_refused_at(
            display_schema(json!({"opaque":opaque})),
            "/opaque/properties/number",
        );
    }

    #[test]
    fn fleet_variant_can_be_replaced_by_every_local_layer() {
        let branch = |tag: &str, member: &str| {
            let mut kind = field("string", json!(tag));
            kind["const"] = json!(tag);
            let mut b = object(json!({"kind":kind, member:field("integer", json!(1))}));
            b["required"] = json!(["kind"]);
            b
        };
        let s = schema(json!({"choice":{
            "oneOf":[branch("a", "left"), branch("b", "right")],
            "default":{"kind":"a","left":1}, "x-ck-fleet":true
        }}));
        let fleet = LayerValue::new(Layer::Fleet, json!({"choice":{"kind":"b","right":2}}));
        let replacement = json!({"choice":{"kind":"a","left":3}});
        let user = LayerValue::new(Layer::User, replacement.clone());
        let reviewed = s
            .review_tuple(&[fleet.clone(), user.clone()], &context())
            .unwrap();
        assert_eq!(reviewed.effective, replacement);
        assert_eq!(reviewed.sources["/choice/kind"], Layer::User);
        assert!(!reviewed.sources.contains_key("/choice/right"));

        for layer in [Layer::Workspace, Layer::Project] {
            // Workspace and project values win over a fleet-chosen variant.
            let reviewed = s
                .review_tuple(
                    &[fleet.clone(), LayerValue::new(layer, replacement.clone())],
                    &context(),
                )
                .unwrap();
            assert_eq!(reviewed.effective, replacement);
            assert_eq!(reviewed.sources["/choice/kind"], layer);
            assert!(!reviewed.sources.contains_key("/choice/right"));
            // A variant the user chose stays fixed for the layers above it.
            let error = s
                .review_tuple_attributed(
                    &[
                        LayerValue::new(Layer::User, fleet.value.clone()),
                        LayerValue::new(layer, replacement.clone()),
                    ],
                    &context(),
                )
                .unwrap_err();
            assert_eq!(error.layer, Some(layer));
            assert_eq!(error.refusal.code, RefusalCode::ValueInvalid);
            assert_eq!(error.refusal.path, "/choice/kind");
        }
    }

    #[test]
    fn fleet_preserves_workspace_and_project_credential_checks() {
        let mut enabled = field("boolean", json!(false));
        enabled["x-ck-fleet"] = json!(true);
        let s = schema(json!({"enabled":enabled, "key":credential_field()}));
        let fleet = LayerValue::new(Layer::Fleet, json!({"enabled":true}));
        let key = json!({"vault_ref":"user-key"});
        let user = LayerValue::new(Layer::User, json!({"key":key}));
        let mut c = context();
        c.project_credentials
            .insert(digest(PURPOSE_VALUE, &key).unwrap());
        for layer in [Layer::Workspace, Layer::Project] {
            let error = s
                .review_tuple_attributed(
                    &[
                        fleet.clone(),
                        user.clone(),
                        LayerValue::new(layer, user.value.clone()),
                    ],
                    &c,
                )
                .unwrap_err();
            assert_eq!(error.layer, Some(layer));
            assert_eq!(error.refusal.code, RefusalCode::CredentialShared);
            assert_eq!(error.refusal.path, "/key");
        }
    }

    fn inherits_field() -> Value {
        json!({
            "type":"string", "description":"Account strategy override",
            "x-ck-required":false,"x-ck-apply":"live","x-ck-layers":["user"],
            "enum":["ordered","rotate"], "x-ck-ordering":["ordered","rotate"]
        })
    }

    fn inherits_schema() -> Value {
        let mut target = inherits_field();
        target["default"] = json!("ordered");
        let mut local = inherits_field();
        local["x-ck-inherits"] = json!("/accounts/strat~1egy~0");
        display_schema(json!({
            "accounts": object(json!({"strat/egy~": target})),
            "local": local,
        }))
    }

    #[test]
    fn inherits_preserves_hint_but_not_as_an_effective_value_or_source() {
        let mut declaration = inherits_schema();
        let local = declaration["properties"]
            .as_object_mut()
            .unwrap()
            .remove("local")
            .unwrap();
        declaration["properties"]["providers"] = json!({
            "type":"object", "unevaluatedProperties":false,
            "patternProperties":{"^[a-z]+$": object(json!({
                "accounts": object(json!({"strategy": local})),
            }))}
        });
        let schema = Schema::new(declaration.clone()).unwrap();
        let hint_path = "/properties/providers/patternProperties/^[a-z]+$/properties/accounts/properties/strategy";
        assert_eq!(
            schema.normalized().pointer(hint_path).unwrap()["x-ck-inherits"],
            "/accounts/strat~1egy~0"
        );
        declaration
            .pointer_mut(hint_path)
            .unwrap()
            .as_object_mut()
            .unwrap()
            .remove("x-ck-inherits");
        let baseline = Schema::new(declaration).unwrap();
        assert_ne!(schema.digest().unwrap(), baseline.digest().unwrap());

        for accounts in [json!({}), json!({"strategy":"ordered"})] {
            let layers = [LayerValue::new(
                Layer::User,
                json!({
                    "accounts":{"strat/egy~":"rotate"},
                    "providers":{"example":{"accounts":accounts}},
                }),
            )];
            assert_eq!(
                schema.review_tuple(&layers, &context()).unwrap(),
                baseline.review_tuple(&layers, &context()).unwrap()
            );
        }
    }

    #[test]
    fn inherits_requires_an_absolute_json_pointer_to_a_fixed_property() {
        let mut declaration = inherits_schema();
        declaration["properties"]["map"] = json!({
            "type":"object", "unevaluatedProperties":false,
            "patternProperties":{"^[a-z]+$": inherits_field()},
        });
        declaration["properties"]["sequence"] = json!({
            "type":"array","description":"Sequence of accounts", "default":[],
            "x-ck-apply":"live", "x-ck-layers":["user"],"items":inherits_field(),
        });
        for target in [
            json!(false),
            json!(""),
            json!("accounts/strategy"),
            json!("#/accounts/strategy"),
            json!("/accounts/strat~1egy~2"),
            json!("/accounts/strat~1egy~"),
            json!("/missing"),
            json!("/map/example"),
            json!("/sequence/0"),
        ] {
            declaration["properties"]["local"]["x-ck-inherits"] = target;
            display_refused_at(declaration.clone(), "/local");
        }
    }

    #[test]
    fn inherits_requires_identical_type_enum_and_ordering_members() {
        let declaration = inherits_schema();
        Schema::new(declaration.clone()).unwrap();
        for (key, value) in [
            ("type", Some(json!("number"))),
            ("enum", Some(json!(["rotate", "ordered"]))),
            ("enum", None),
            ("x-ck-ordering", Some(json!(["rotate", "ordered"]))),
            ("x-ck-ordering", None),
        ] {
            let mut bad = declaration.clone();
            let local = bad["properties"]["local"].as_object_mut().unwrap();
            if let Some(value) = value {
                local.insert(key.into(), value);
            } else {
                local.remove(key);
            }
            display_refused_at(bad, "/local");
        }
    }

    #[test]
    fn inherits_refuses_self_chains_and_defaults() {
        let declaration = inherits_schema();
        let mut self_reference = declaration.clone();
        self_reference["properties"]["local"]["x-ck-inherits"] = json!("/local");
        display_refused_at(self_reference, "/local");

        let mut chain = declaration.clone();
        chain["properties"]["local"]["x-ck-inherits"] = json!("/middle");
        chain["properties"]["middle"] = declaration["properties"]["local"].clone();
        display_refused_at(chain, "/local");

        let mut with_default = declaration;
        with_default["properties"]["local"]["default"] = json!("ordered");
        display_refused_at(with_default, "/local");
    }

    #[test]
    fn inherits_refuses_non_property_schema_locations() {
        let declaration = inherits_schema();
        let local = declaration["properties"]["local"].clone();
        let mut root_hint = declaration.clone();
        root_hint["x-ck-inherits"] = json!("/accounts");
        display_refused_at(root_hint, "");

        let mut item_hint = declaration;
        item_hint["properties"]["sequence"] = json!({
            "type":"array","description":"Sequence of accounts", "default":[],
            "x-ck-apply":"live", "x-ck-layers":["user"],"items":local,
        });
        display_refused_at(item_hint, "/sequence/items");
    }

    #[test]
    fn display_hints_table_accepts_matching_columns() {
        let id = "a0_".repeat(13) + "z";
        let mut column = display_map("^[a-z]+$");
        column["x-ck-table"] = json!(id);
        column["x-ck-key-kind"] = json!("model_ref");
        column["properties"] = json!({});

        let mut other = display_map("^[0-9]+$");
        other["x-ck-table"] = json!("other");
        let mut declaration = display_schema(json!({
            "limit": {"$ref":"#/$defs/column"},
            "retries": {"$ref":"#/$defs/column"},
            "other": other
        }));
        declaration["$defs"] = json!({"column": column});
        let schema = Schema::new(declaration).unwrap();
        for field in ["limit", "retries"] {
            assert_eq!(schema.normalized()["properties"][field]["x-ck-table"], id);
        }
    }

    #[test]
    fn display_hints_table_refuses_malformed_ids() {
        for id in [
            json!(""),
            json!("Model"),
            json!("1model"),
            json!("_model"),
            json!("model-id"),
            json!("model\n"),
            json!("a".repeat(41)),
            json!(42),
        ] {
            let mut map = display_map("^[a-z]+$");
            map["x-ck-table"] = id;
            display_refused_at(display_schema(json!({"models":map})), "/models");
        }
    }

    fn assert_display_hint_requires_dynamic_map(hint: &str, value: Value) {
        let mut mixed = display_map("^[a-z]+$");
        mixed["properties"] = json!({"fixed":field("integer", json!(1))});
        for mut node in [
            mixed,
            object(json!({})),
            field("string", json!("example")),
            field("integer", json!(1)),
        ] {
            node[hint] = value.clone();
            display_refused_at(display_schema(json!({"models":node})), "/models");
        }
    }

    #[test]
    fn display_hints_table_requires_a_dynamic_map() {
        assert_display_hint_requires_dynamic_map("x-ck-table", json!("models"));
    }

    #[test]
    fn display_hints_table_refuses_different_pattern_strings() {
        let mut first = display_map("^[a-z]+$");
        let mut second = display_map("^(?:[a-z]+)$");
        first["x-ck-table"] = json!("models");
        second["x-ck-table"] = json!("models");
        let declaration = display_schema(json!({
            "later":{"type":"object","unevaluatedProperties":false,"properties":{"map":second}},
            "earlier":first
        }));
        display_refused_at(declaration, "/later/map");
    }

    #[test]
    fn display_hints_table_refuses_inconsistent_key_kind() {
        let mut plain = display_map("^[a-z]+$");
        plain["x-ck-table"] = json!("models");
        let mut model_keys = plain.clone();
        model_keys["x-ck-key-kind"] = json!("model_ref");
        for (first, second) in [(&plain, &model_keys), (&model_keys, &plain)] {
            display_refused_at(
                display_schema(json!({"first":first,"second":second})),
                "/second",
            );
        }
    }

    #[test]
    fn display_hints_key_kind_does_not_validate_keys_against_a_catalog() {
        let mut map = display_map("^[a-z]+$");
        map["x-ck-key-kind"] = json!("model_ref");
        let schema = schema(json!({"limits":map}));
        assert_eq!(
            schema.normalized()["properties"]["limits"]["x-ck-key-kind"],
            "model_ref"
        );
        schema
            .validate_layer(Layer::User, &json!({"limits":{"unlisted":9}}), &context())
            .unwrap();
    }

    #[test]
    fn display_hints_key_kind_refuses_unknown_values() {
        let mut map = display_map("^[a-z]+$");
        map["x-ck-key-kind"] = json!("branch_ref");
        display_refused_at(display_schema(json!({"models":map})), "/models");
    }

    #[test]
    fn display_hints_key_kind_requires_a_dynamic_map() {
        assert_display_hint_requires_dynamic_map("x-ck-key-kind", json!("model_ref"));
    }

    /// A user-only map keyed by project ids. Its value schema is user-only on its
    /// own, so a map that widens or omits its layers is refused only by the
    /// project key rule, not by layer narrowing.
    fn project_map() -> Value {
        let mut value = field("boolean", json!(false));
        value["x-ck-layers"] = json!(["user"]);
        json!({
            "type":"object","unevaluatedProperties":false,
            "x-ck-key-kind":"project_ref","x-ck-layers":["user"],
            "patternProperties":{"^pj-[0-9a-f]{16}$": value}
        })
    }

    #[test]
    fn display_hints_project_key_kind_accepts_a_user_only_project_map() {
        let schema = schema(json!({"maintenance":project_map()}));
        assert_eq!(
            schema.normalized()["properties"]["maintenance"]["x-ck-key-kind"],
            "project_ref"
        );
        schema
            .validate_layer(
                Layer::User,
                &json!({"maintenance":{"pj-0123456789abcdef":true}}),
                &context(),
            )
            .unwrap();
    }

    #[test]
    fn display_hints_project_key_kind_accepts_inherited_user_only_layers() {
        let mut map = project_map();
        map.as_object_mut().unwrap().remove("x-ck-layers");
        let mut group = object(json!({"maintenance":map}));
        group["x-ck-layers"] = json!(["user"]);
        let schema = schema(json!({"projects":group}));
        assert_eq!(
            schema.normalized()["properties"]["projects"]["properties"]["maintenance"]
                ["x-ck-layers"],
            json!(["user"])
        );
    }

    #[test]
    fn display_hints_project_key_kind_accepts_table_columns() {
        let mut first = project_map();
        first["x-ck-table"] = json!("projects");
        let second = first.clone();
        let schema = schema(json!({"maintenance":first,"branches":second}));
        assert_eq!(
            schema.normalized()["properties"]["branches"]["x-ck-table"],
            "projects"
        );
    }

    #[test]
    fn display_hints_project_key_kind_refuses_layers_beyond_user() {
        for layers in [
            json!(["user", "workspace"]),
            json!(["user", "project"]),
            json!(["user", "workspace", "project"]),
        ] {
            let mut map = project_map();
            map["x-ck-layers"] = layers;
            display_refused_at(display_schema(json!({"maintenance":map})), "/maintenance");
        }
    }

    #[test]
    fn display_hints_project_key_kind_refuses_missing_layers_beyond_user() {
        let mut map = project_map();
        map.as_object_mut().unwrap().remove("x-ck-layers");
        display_refused_at(
            display_schema(json!({"maintenance":map.clone()})),
            "/maintenance",
        );
        let mut group = object(json!({"maintenance":map}));
        group["x-ck-layers"] = json!(["user", "workspace", "project"]);
        display_refused_at(
            display_schema(json!({"projects":group})),
            "/projects/maintenance",
        );
    }

    #[test]
    fn display_hints_project_key_kind_refuses_other_patterns() {
        for pattern in [
            "^[a-z]+$",
            "^pj-[0-9a-f]+$",
            "^pj-[0-9a-f]{16}",
            "^(?:pj-[0-9a-f]{16})$",
        ] {
            let mut map = project_map();
            let value = map["patternProperties"]["^pj-[0-9a-f]{16}$"].clone();
            map["patternProperties"] = json!({pattern: value});
            display_refused_at(display_schema(json!({"maintenance":map})), "/maintenance");
        }
    }

    #[test]
    fn display_hints_project_key_kind_refuses_two_patterns() {
        let mut map = project_map();
        let value = map["patternProperties"]["^pj-[0-9a-f]{16}$"].clone();
        map["patternProperties"]["^[a-z]+$"] = value;
        display_refused_at(display_schema(json!({"maintenance":map})), "/maintenance");
    }

    #[test]
    fn display_hints_project_key_kind_requires_a_dynamic_map() {
        assert_display_hint_requires_dynamic_map("x-ck-key-kind", json!("project_ref"));
        let mut mixed = project_map();
        mixed["properties"] =
            json!({"fixed":project_map()["patternProperties"]["^pj-[0-9a-f]{16}$"]});
        display_refused_at(display_schema(json!({"maintenance":mixed})), "/maintenance");
    }

    #[test]
    fn display_hints_project_key_kind_must_match_every_table_column() {
        let mut projects = project_map();
        projects["x-ck-table"] = json!("projects");
        let mut plain = projects.clone();
        plain.as_object_mut().unwrap().remove("x-ck-key-kind");
        display_refused_at(
            display_schema(json!({"first":projects,"second":plain})),
            "/second",
        );
    }

    #[test]
    fn display_hints_path_accepts_files_and_folder_items() {
        let mut file = field("string", json!("settings.json"));
        file["x-ck-kind"] = json!("path");
        file["x-ck-path"] = json!("file");
        let mut folder = file.clone();
        folder["default"] = json!("/workspace");
        folder["x-ck-path"] = json!("folder");
        let mut folders = field("array", json!([]));
        folders["items"] = folder;
        let schema = schema(json!({"file":file,"folders":folders}));
        let fields = &schema.normalized()["properties"];
        assert_eq!(fields["file"]["x-ck-path"], "file");
        assert_eq!(fields["folders"]["items"]["x-ck-path"], "folder");
    }

    #[test]
    fn display_hints_path_refuses_unknown_values() {
        let mut path = field("string", json!("/workspace"));
        path["x-ck-kind"] = json!("path");
        path["x-ck-path"] = json!("directory");
        display_refused_at(display_schema(json!({"path":path})), "/path");
    }

    #[test]
    fn display_hints_path_requires_path_kind() {
        let mut path = field("string", json!("/workspace"));
        path["x-ck-path"] = json!("folder");
        display_refused_at(display_schema(json!({"path":path})), "/path");
        path["x-ck-kind"] = json!("model_ref");
        display_refused_at(display_schema(json!({"path":path})), "/path");
    }

    #[test]
    fn display_hints_path_requires_a_string_leaf() {
        let mut integer = field("integer", json!(1));
        let mut array = field("array", json!([]));
        array["items"] = field("string", json!("/workspace"));
        let mut union = field("string", json!("/workspace"));
        union["type"] = json!(["string", "boolean"]);
        for node in [&mut integer, &mut array, &mut union] {
            node["x-ck-kind"] = json!("path");
            node["x-ck-path"] = json!("folder");
            display_refused_at(display_schema(json!({"path":node})), "/path");
        }
    }

    fn schedule_field(default: &str) -> Value {
        let mut node = field("string", json!(default));
        node["x-ck-kind"] = json!("schedule");
        node
    }

    #[test]
    fn schedule_kind_checks_values_at_every_layer_and_in_review() {
        let s = schema(json!({"run": schedule_field("0 2 * * *")}));
        for text in ["", "0 4 * * 0", "0 9-17/2 * * 1-5", "0 0 31 2 1"] {
            s.validate_layer(Layer::User, &json!({"run": text}), &context())
                .unwrap();
        }
        let bad = json!({"run": "0 0 * * 8"});
        let problem = RefusalRule::Schedule {
            problem: "day-of-week must be between 0 and 7".into(),
        };
        for layer in [Layer::User, Layer::Workspace, Layer::Project] {
            let refusal = s.validate_layer(layer, &bad, &context()).unwrap_err();
            assert_eq!(refusal.code, RefusalCode::ValueInvalid);
            assert_eq!(refusal.path, "/run");
            assert_eq!(refusal.rule.as_deref(), Some(&problem));
            assert!(refusal
                .to_string()
                .ends_with(": schedule: day-of-week must be between 0 and 7"));
        }
        let refusal = s
            .review_tuple(&layers(json!({"run": "0 0 31 2 *"}), json!({})), &context())
            .unwrap_err();
        assert_eq!(refusal.code, RefusalCode::ValueInvalid);
        assert_eq!(refusal.path, "/run");
        assert_eq!(
            refusal.rule.as_deref(),
            Some(&RefusalRule::Schedule {
                problem: "day-of-month never falls in any of the chosen months".into()
            })
        );
    }

    #[test]
    fn schedule_kind_refuses_an_invalid_default() {
        display_refused_at(
            display_schema(json!({"run": schedule_field("0 2 * * MON")})),
            "/run",
        );
        let mut list = field("array", json!(["0 2 * * *", "60 * * * *"]));
        list["items"] = schedule_field("");
        display_refused_at(display_schema(json!({"run": list})), "/run");
    }

    #[test]
    fn schedule_kind_requires_a_plain_string_leaf() {
        let mut integer = field("integer", json!(1));
        let mut array = field("array", json!([]));
        array["items"] = field("string", json!(""));
        let mut union = field("string", json!(""));
        union["type"] = json!(["string", "boolean"]);
        let mut titled = field("string", json!(""));
        titled["oneOf"] = json!([
            {"const": "", "title": "Off"},
            {"const": "0 2 * * *", "title": "Nightly"}
        ]);
        for node in [&mut integer, &mut array, &mut union, &mut titled] {
            node["x-ck-kind"] = json!("schedule");
            display_refused_at(display_schema(json!({"run":node})), "/run");
        }
    }

    #[test]
    fn display_hints_ordered_accepts_an_array_marked_true() {
        let mut ladder = field("array", json!(["first", "second"]));
        ladder["x-ck-ordered"] = json!(true);
        ladder["items"] = field("string", json!("first"));
        let schema = schema(json!({"ladder":ladder}));
        assert_eq!(
            schema.normalized()["properties"]["ladder"]["x-ck-ordered"],
            true
        );
        schema
            .validate_layer(Layer::User, &json!({"ladder":["second"]}), &context())
            .unwrap();
        let reviewed = schema
            .review_tuple(
                &[
                    LayerValue::new(Layer::User, json!({"ladder":["second"]})),
                    LayerValue::new(Layer::Workspace, json!({"ladder":["third"]})),
                ],
                &context(),
            )
            .unwrap();
        assert_eq!(reviewed.effective["ladder"], json!(["third"]));
    }

    #[test]
    fn display_hints_ordered_refuses_anything_but_true() {
        for value in [json!(false), json!(0), json!("true"), json!([])] {
            let mut ladder = field("array", json!([]));
            ladder["items"] = field("string", json!("first"));
            ladder["x-ck-ordered"] = value;
            display_refused_at(display_schema(json!({"ladder":ladder})), "/ladder");
        }
    }

    #[test]
    fn display_hints_ordered_requires_an_array() {
        for mut node in [
            field("string", json!("first")),
            field("integer", json!(1)),
            object(json!({})),
            display_map("^[a-z]+$"),
        ] {
            node["x-ck-ordered"] = json!(true);
            display_refused_at(display_schema(json!({"ladder":node})), "/ladder");
        }
        let mut union = field("string", json!("first"));
        union["type"] = json!(["string", "boolean"]);
        union["x-ck-ordered"] = json!(true);
        display_refused_at(display_schema(json!({"ladder":union})), "/ladder");
    }

    fn with_unit(kind: &str, json_type: &str, unit: &str) -> Value {
        let mut node = field(json_type, json!(600));
        node["x-ck-kind"] = json!(kind);
        node["x-ck-unit"] = json!(unit);
        node
    }

    const DURATION_UNITS: [&str; 5] = ["ms", "s", "min", "h", "d"];
    const BYTES_UNITS: [&str; 4] = ["bytes", "KiB", "MiB", "GiB"];

    #[test]
    fn display_hints_unit_accepts_every_unit_of_its_kind_and_keeps_values_and_digest_meaning() {
        let kinds = [
            ("duration", &DURATION_UNITS[..]),
            ("bytes", &BYTES_UNITS[..]),
        ];
        for (kind, units) in kinds {
            for unit in units {
                for json_type in ["integer", "number"] {
                    let node = with_unit(kind, json_type, unit);
                    let admitted = schema(json!({"limit": node.clone()}));
                    assert_eq!(
                        admitted.normalized()["properties"]["limit"]["x-ck-unit"],
                        *unit,
                        "{kind} {json_type} {unit}"
                    );
                    admitted
                        .validate_layer(Layer::User, &json!({"limit": 7}), &context())
                        .unwrap();
                    let mut plain = node;
                    plain.as_object_mut().unwrap().remove("x-ck-unit");
                    assert_ne!(
                        admitted.digest().unwrap(),
                        schema(json!({"limit": plain})).digest().unwrap(),
                        "the digest covers {kind} {unit}"
                    );
                }
            }
        }
    }

    #[test]
    fn display_hints_unit_refuses_a_unit_from_the_other_kind() {
        for (kind, units) in [
            ("duration", &BYTES_UNITS[..]),
            ("bytes", &DURATION_UNITS[..]),
        ] {
            for unit in units {
                let node = with_unit(kind, "integer", unit);
                display_refused_at(display_schema(json!({"limit": node})), "/limit");
            }
        }
        for unit in ["minutes", "MB", "", "MS"] {
            let node = with_unit("duration", "integer", unit);
            display_refused_at(display_schema(json!({"limit": node})), "/limit");
        }
        let mut numeric = with_unit("duration", "integer", "ms");
        numeric["x-ck-unit"] = json!(1000);
        display_refused_at(display_schema(json!({"limit": numeric})), "/limit");
    }

    #[test]
    fn display_hints_unit_requires_a_duration_or_bytes_kind() {
        let mut bare = field("integer", json!(600));
        bare["x-ck-unit"] = json!("ms");
        display_refused_at(display_schema(json!({"limit": bare})), "/limit");
        for kind in ["percent", "model_ref"] {
            let node = with_unit(kind, "integer", "ms");
            display_refused_at(display_schema(json!({"limit": node})), "/limit");
        }
    }

    #[test]
    fn display_hints_unit_requires_a_single_numeric_type() {
        for kind in ["duration", "bytes"] {
            let unit = if kind == "duration" { "s" } else { "KiB" };
            let mut text = with_unit(kind, "string", unit);
            text["default"] = json!("10");
            let mut union = with_unit(kind, "integer", unit);
            union["type"] = json!(["integer", "string"]);
            let mut list = with_unit(kind, "array", unit);
            list["default"] = json!([]);
            list["items"] = field("integer", json!(1));
            let mut group = object(json!({"value": field("integer", json!(1))}));
            group["x-ck-kind"] = json!(kind);
            group["x-ck-unit"] = json!(unit);
            let mut map = display_map("^[a-z]+$");
            map["x-ck-kind"] = json!(kind);
            map["x-ck-unit"] = json!(unit);
            for node in [text, union, list, group, map] {
                display_refused_at(display_schema(json!({"limit": node})), "/limit");
            }
        }
    }

    #[test]
    fn display_hints_unit_refuses_union_branches_but_not_their_fields() {
        let mut short_kind = field("string", json!("short"));
        short_kind["const"] = json!("short");
        let mut long_kind = field("string", json!("long"));
        long_kind["const"] = json!("long");
        let mut short = object(json!({"kind": short_kind}));
        short["required"] = json!(["kind"]);
        let mut long = object(json!({
            "kind": long_kind,
            "wait": with_unit("duration", "integer", "min")
        }));
        long["required"] = json!(["kind"]);
        let union = json!({"oneOf": [short.clone(), long.clone()], "default": {"kind": "short"}});
        let admitted = schema(json!({"timeout": union.clone()}));
        assert_eq!(
            admitted.normalized()["properties"]["timeout"]["oneOf"][1]["properties"]["wait"]
                ["x-ck-unit"],
            "min"
        );

        let mut branch = short;
        branch["x-ck-kind"] = json!("duration");
        branch["x-ck-unit"] = json!("ms");
        let refused = json!({"oneOf": [branch, long], "default": {"kind": "short"}});
        display_refused_at(display_schema(json!({"timeout": refused})), "/timeout");

        let mut marked = union;
        marked["x-ck-kind"] = json!("duration");
        marked["x-ck-unit"] = json!("ms");
        display_refused_at(display_schema(json!({"timeout": marked})), "/timeout");

        let mut titled = with_unit("duration", "integer", "s");
        titled["oneOf"] = json!([{"const": 30, "title": "Short"}, {"const": 600, "title": "Long"}]);
        display_refused_at(display_schema(json!({"timeout": titled})), "/timeout");
    }

    #[test]
    fn display_hints_unit_is_refused_on_and_inside_opaque_settings() {
        let mut opaque = field("object", json!({}));
        opaque["x-ck-kind"] = json!("json");
        let mut leaf = opaque.clone();
        leaf["x-ck-unit"] = json!("ms");
        display_refused_at(display_schema(json!({"opaque": leaf})), "/opaque");
        let mut inner = opaque;
        inner["properties"] = json!({"wait": {"type": "integer", "x-ck-unit": "ms"}});
        display_refused_at(
            display_schema(json!({"opaque": inner})),
            "/opaque/properties/wait/x-ck-unit",
        );
    }

    fn with_level(mut node: Value, level: &str) -> Value {
        node["x-ck-level"] = json!(level);
        node
    }

    #[test]
    fn display_hints_dependencies_preserve_schema_and_do_not_restrict_values() {
        let mut declaration = display_schema(json!({
            "controls": object(json!({"on/~": field("boolean", json!(false))})),
            "choice": {
                "type":"string", "description":"Playback mode", "default":"local",
                "x-ck-apply":"live", "x-ck-layers":["user"],
                "oneOf":[{"const":"local","title":"Local"}, {"const":"online","title":"Online"}]
            }
        }));
        let baseline = Schema::new(declaration.clone()).unwrap().digest().unwrap();
        let hints = [
            (
                "/properties/controls",
                "x-ck-requires",
                json!(["speech2-io/v4294967295"]),
            ),
            (
                "/properties/choice",
                "x-ck-shown-when",
                json!({"setting":"/controls/on~1~0","equals":true}),
            ),
            (
                "/properties/choice",
                "x-ck-platforms",
                json!(["macos", "windows"]),
            ),
            (
                "/properties/choice/oneOf/1",
                "x-ck-requires",
                json!(["speech/v1"]),
            ),
            ("/properties/choice", "x-ck-hidden", json!(true)),
            ("/properties/choice", "x-ck-needs-fleet", json!(true)),
            ("/properties/controls", "x-ck-needs-fleet", json!(true)),
        ];
        for (path, key, hint) in &hints {
            let mut only_hint = declaration.clone();
            only_hint.pointer_mut(path).unwrap()[*key] = hint.clone();
            let schema = Schema::new(only_hint).unwrap();
            assert_ne!(schema.digest().unwrap(), baseline, "{path}/{key}");
            assert_eq!(schema.normalized().pointer(path).unwrap()[*key], *hint);
        }
        for (path, key, hint) in hints {
            declaration.pointer_mut(path).unwrap()[key] = hint;
        }
        let schema = Schema::new(declaration).unwrap();
        let value = json!({"choice":"online","controls":{"on/~":false}});
        let reviewed = schema
            .review_tuple(&[LayerValue::new(Layer::User, value.clone())], &context())
            .unwrap();
        assert_eq!(reviewed.effective, value);
    }

    #[test]
    fn display_hints_hidden_requires_true_on_a_named_setting() {
        let declaration = display_schema(json!({
            "group": object(json!({"leaf":field("integer", json!(1))})),
            "choice": {
                "type":"string", "description":"Choice", "default":"a",
                "x-ck-apply":"live", "x-ck-layers":["user"],
                "oneOf":[{"const":"a","title":"A"},{"const":"b","title":"B"}]
            }
        }));
        let mut hidden_group = declaration.clone();
        hidden_group["properties"]["group"]["x-ck-hidden"] = json!(true);
        Schema::new(hidden_group).unwrap();
        for value in [json!(false), json!(1), json!("true"), json!(null)] {
            let mut bad = declaration.clone();
            bad["properties"]["group"]["x-ck-hidden"] = value;
            display_refused_at(bad, "/group");
        }
        let mut root = declaration.clone();
        root["x-ck-hidden"] = json!(true);
        display_refused_at(root, "");
        let mut branch = declaration;
        branch["properties"]["choice"]["oneOf"][0]["x-ck-hidden"] = json!(true);
        display_refused_at(branch, "/choice");
    }

    #[test]
    fn display_hints_needs_fleet_refuses_anything_but_true() {
        let mut opaque = field("object", json!({}));
        opaque["x-ck-kind"] = json!("json");
        let declaration = display_schema(json!({
            "leaf": field("integer", json!(1)),
            "opaque": opaque
        }));
        for value in [json!(false), json!(1), json!("true"), json!(null)] {
            for name in ["leaf", "opaque"] {
                let mut bad = declaration.clone();
                bad["properties"][name]["x-ck-needs-fleet"] = value.clone();
                display_refused_at(bad, &format!("/{name}"));
            }
        }
    }

    #[test]
    fn display_hints_needs_fleet_refuses_locations_other_than_named_settings() {
        let mut array = field("array", json!([]));
        array["items"] = field("integer", json!(1));
        let mut opaque = field("object", json!({}));
        opaque["x-ck-kind"] = json!("json");
        opaque["properties"] = json!({"nested":{"type":"string"}});
        opaque["x-ck-needs-fleet"] = json!(true);
        let declaration = display_schema(json!({
            "array": array,
            "map": display_map("^[a-z]+$"),
            "union": level_union(),
            "opaque": opaque,
            "choice": {
                "type":"string", "description":"Choice", "default":"a",
                "x-ck-apply":"live", "x-ck-layers":["user"],
                "oneOf":[{"const":"a","title":"A"},{"const":"b","title":"B"}]
            }
        }));
        Schema::new(declaration.clone()).unwrap();
        for (target, path) in [
            ("", ""),
            ("/properties/array/items", "/array/items"),
            (
                "/properties/map/patternProperties/^[a-z]+$",
                "/map/patternProperties/^[a-z]+$",
            ),
            ("/properties/union/oneOf/0", "/union/oneOf/0"),
            (
                "/properties/union/oneOf/0/properties/mode",
                "/union/oneOf/0/properties/mode",
            ),
            (
                "/properties/opaque/properties/nested",
                "/opaque/properties/nested/x-ck-needs-fleet",
            ),
            ("/properties/choice/oneOf/0", "/choice"),
        ] {
            let mut bad = declaration.clone();
            bad.pointer_mut(target).unwrap()["x-ck-needs-fleet"] = json!(true);
            display_refused_at(bad, path);
        }
    }

    #[test]
    fn display_hints_dependencies_refuse_bad_requirements_and_platforms() {
        for value in [
            json!("speech/v1"),
            json!([]),
            json!([1]),
            json!(["speech"]),
            json!(["Speech/v1"]),
            json!(["speech--io/v1"]),
            json!(["speech-/v1"]),
            json!(["speech/v0"]),
            json!(["speech/v01"]),
            json!(["speech/v4294967296"]),
            json!([format!("{}/v1", "a".repeat(65))]),
        ] {
            let mut declaration = display_schema(json!({"leaf":field("integer", json!(1))}));
            declaration["properties"]["leaf"]["x-ck-requires"] = value.clone();
            display_refused_at(declaration, "/leaf");
            let mut declaration = display_schema(json!({"choice":{
                "type":"string", "description":"Choice", "default":"a",
                "x-ck-apply":"live", "x-ck-layers":["user"],
                "oneOf":[{"const":"a","title":"A"},{"const":"b","title":"B","x-ck-requires":value}]
            }}));
            display_refused_at(declaration.clone(), "/choice/oneOf/1");
            declaration["properties"]["choice"]["oneOf"][1] =
                json!({"const":"b","title":"B","x-ck-platforms":["linux"]});
            display_refused_at(declaration, "/choice");
        }
        for value in [
            json!("linux"),
            json!([]),
            json!(["Linux"]),
            json!(["freebsd"]),
            json!([true]),
            json!(["linux", "linux"]),
        ] {
            let mut declaration = display_schema(json!({"leaf":field("integer", json!(1))}));
            declaration["properties"]["leaf"]["x-ck-platforms"] = value;
            display_refused_at(declaration, "/leaf");
        }
    }

    #[test]
    fn display_hints_dependencies_shown_when_requires_another_named_leaf_and_scalar() {
        let declaration = display_schema(json!({
            "leaf": field("integer", json!(1)),
            "source": field("boolean", json!(false)),
            "group": object(json!({"nested":field("integer", json!(1))})),
            "map": display_map("^[a-z]+$")
        }));
        for (target, equals) in [
            ("/source", json!(true)),
            ("/source", json!("yes")),
            ("/group/nested", json!(4)),
            ("/map", json!(1)),
        ] {
            let mut declared = declaration.clone();
            declared["properties"]["leaf"]["x-ck-shown-when"] =
                json!({"setting":target,"equals":equals});
            Schema::new(declared).unwrap();
        }
        for hint in [
            json!(null),
            json!({"setting":"/source"}),
            json!({"equals":true}),
            json!({"setting":"/source","equals":true,"extra":true}),
            json!({"setting":"/source","equals":null}),
            json!({"setting":"/source","equals":[]}),
            json!({"setting":"/source","equals":{}}),
            json!({"setting":1,"equals":true}),
            json!({"setting":"source","equals":true}),
            json!({"setting":"","equals":true}),
            json!({"setting":"/source~2","equals":true}),
            json!({"setting":"/leaf","equals":true}),
            json!({"setting":"/group","equals":true}),
            json!({"setting":"/missing","equals":true}),
            json!({"setting":"/map/runtime","equals":true}),
            json!({"setting":"/properties/source","equals":true}),
        ] {
            let mut declared = declaration.clone();
            declared["properties"]["leaf"]["x-ck-shown-when"] = hint;
            display_refused_at(declared, "/leaf");
        }
        for hidden in ["/properties/group", "/properties/group/properties/nested"] {
            let mut declared = declaration.clone();
            declared.pointer_mut(hidden).unwrap()["x-ck-hidden"] = json!(true);
            declared["properties"]["leaf"]["x-ck-shown-when"] =
                json!({"setting":"/group/nested","equals":4});
            display_refused_at(declared, "/leaf");
        }
    }

    fn level_union() -> Value {
        let branch = |tag: &str| {
            let mut discriminator = field("string", json!(tag));
            discriminator["const"] = json!(tag);
            let mut variant = object(json!({"mode":discriminator}));
            variant["required"] = json!(["mode"]);
            variant
        };
        json!({"oneOf":[branch("local"),branch("remote")]})
    }

    #[test]
    fn display_hints_level_accepts_named_settings_and_keeps_absence() {
        let mut array = field("array", json!([]));
        array["items"] = field("integer", json!(1));
        let schema = schema(json!({
            "plain":with_level(field("integer", json!(1)), "simple"),
            "group":with_level(object(json!({
                "inherited":field("integer", json!(1)),
                "same":with_level(field("integer", json!(1)), "advanced"),
                "more":with_level(field("integer", json!(1)), "expert")
            })), "advanced"),
            "untagged":object(json!({"simple":with_level(field("integer", json!(1)), "simple")})),
            "union":with_level(level_union(), "simple"),
            "array":with_level(array, "advanced"),
            "map":with_level(display_map("^[a-z]+$"), "expert"),
            "absent":field("integer", json!(1))
        }));
        let fields = &schema.normalized()["properties"];
        for (key, level) in [
            ("plain", "simple"),
            ("group", "advanced"),
            ("union", "simple"),
            ("array", "advanced"),
            ("map", "expert"),
        ] {
            assert_eq!(fields[key]["x-ck-level"], level);
        }
        let group = &fields["group"]["properties"];
        assert_eq!(group["same"]["x-ck-level"], "advanced");
        assert_eq!(group["more"]["x-ck-level"], "expert");
        assert!(group["inherited"].get("x-ck-level").is_none());
        assert!(fields["absent"].get("x-ck-level").is_none());
        assert!(fields["untagged"].get("x-ck-level").is_none());
    }

    #[test]
    fn display_hints_level_refuses_unknown_and_non_string_values() {
        for value in [
            json!("intermediate"),
            json!("Expert"),
            json!(2),
            json!(null),
        ] {
            let mut leaf = field("integer", json!(1));
            leaf["x-ck-level"] = value;
            display_refused_at(display_schema(json!({"leaf/~":leaf})), "/leaf~1~0");
        }
    }

    #[test]
    fn display_hints_level_refuses_the_schema_root() {
        display_refused_at(with_level(display_schema(json!({})), "simple"), "");
    }

    #[test]
    fn display_hints_level_refuses_a_simpler_descendant_through_untagged_groups() {
        let leaf = with_level(field("integer", json!(1)), "simple");
        let group = with_level(
            object(json!({"middle":object(json!({"leaf":leaf}))})),
            "expert",
        );
        display_refused_at(display_schema(json!({"group":group})), "/group/middle/leaf");
    }

    #[test]
    fn display_hints_level_checks_the_nearest_declaration_after_ref_overrides() {
        let mut declaration = display_schema(json!({"group":{
            "$ref":"#/$defs/group","x-ck-level":"advanced"
        }}));
        declaration["$defs"] = json!({"group":with_level(object(json!({
            "leaf":with_level(field("integer", json!(1)), "advanced")
        })), "expert")});
        assert!(Schema::new(declaration.clone()).is_ok());
        declaration["properties"]["group"]["x-ck-level"] = json!("expert");
        display_refused_at(declaration, "/group/leaf");
    }

    #[test]
    fn display_hints_level_refuses_union_branches_and_their_properties() {
        let mut union = level_union();
        union["oneOf"][0]["x-ck-level"] = json!("advanced");
        display_refused_at(display_schema(json!({"union":union})), "/union/oneOf/0");

        let mut union = level_union();
        union["oneOf"][1]["properties"]["mode"]["x-ck-level"] = json!("simple");
        display_refused_at(
            display_schema(json!({"union":union})),
            "/union/oneOf/1/properties/mode",
        );

        // Managed anyOf is already refused at the setting before level checks.
        let mut union = level_union();
        let mut branches = union.as_object_mut().unwrap().remove("oneOf").unwrap();
        branches[0]["x-ck-level"] = json!("expert");
        union["anyOf"] = branches;
        display_refused_at(display_schema(json!({"union":union})), "/union");
    }

    #[test]
    fn display_hints_level_refuses_items_and_prefix_items() {
        let tagged = with_level(field("integer", json!(1)), "expert");
        let mut array = field("array", json!([]));
        array["items"] = tagged.clone();
        display_refused_at(
            display_schema(json!({"array":array.clone()})),
            "/array/items",
        );

        array["items"] = field("integer", json!(1));
        array["prefixItems"] = json!([object(json!({"nested":tagged}))]);
        display_refused_at(
            display_schema(json!({"array":array})),
            "/array/prefixItems/0/properties/nested",
        );
    }

    #[test]
    fn display_hints_level_refuses_dynamic_map_values() {
        let pattern = "^[a-z/]+$";
        let tagged = with_level(field("integer", json!(1)), "simple");
        let mut map = display_map(pattern);
        map["patternProperties"][pattern] = tagged.clone();
        display_refused_at(
            display_schema(json!({"map":map})),
            "/map/patternProperties/^[a-z~1]+$",
        );

        // Managed open maps are already refused before level checks.
        let mut map = object(json!({}));
        map["additionalProperties"] = tagged;
        display_refused_at(display_schema(json!({"map":map})), "/map");
    }

    #[test]
    fn display_hints_level_accepts_an_opaque_leaf_but_not_its_subschemas() {
        let mut opaque = with_level(
            field("object", json!({"x-ck-level":"literal data"})),
            "expert",
        );
        opaque["x-ck-kind"] = json!("json");
        let admitted = schema(json!({"opaque":opaque.clone()}));
        assert_eq!(
            admitted.normalized()["properties"]["opaque"]["x-ck-level"],
            "expert"
        );
        opaque["properties"] = json!({"nested":with_level(json!({"type":"string"}), "expert")});
        display_refused_at(
            display_schema(json!({"opaque":opaque})),
            "/opaque/properties/nested/x-ck-level",
        );
    }

    #[test]
    fn display_hints_are_refused_in_opaque_schemas() {
        let mut opaque = field("object", json!({}));
        opaque["x-ck-kind"] = json!("json");
        for (hint, value, mut inner) in [
            ("x-ck-table", json!("models"), display_map("^[a-z]+$")),
            ("x-ck-key-kind", json!("model_ref"), display_map("^[a-z]+$")),
            ("x-ck-path", json!("folder"), json!({"type":"string"})),
            (
                "x-ck-ordered",
                json!(true),
                json!({"type":"array","items":{"type":"string"}}),
            ),
        ] {
            inner
                .as_object_mut()
                .unwrap()
                .remove("unevaluatedProperties");
            inner[hint] = value.clone();
            let mut declaration = opaque.clone();
            declaration["properties"] = json!({"inner":inner});
            display_refused_at(
                display_schema(json!({"opaque":declaration})),
                &format!("/opaque/properties/inner/{hint}"),
            );

            let mut declaration = opaque.clone();
            declaration[hint] = value.clone();
            display_refused_at(
                display_schema(json!({"opaque":declaration})),
                &format!("/opaque/{hint}"),
            );
        }
    }

    /// A one-field schema whose structural parent declares `parent` and whose
    /// leaf declares `child`, both user-only so restart kinds are admissible.
    fn nested_apply(parent: &str, child: &str) -> Result<Schema, Refusal> {
        Schema::new(json!({
            "$schema":"https://json-schema.org/draft/2020-12/schema",
            "type":"object","unevaluatedProperties":false,
            "properties":{"group":{
                "type":"object","unevaluatedProperties":false,
                "x-ck-layers":["user"],"x-ck-apply":parent,
                "properties":{"value":{
                    "type":"integer","description":"A configurable value","default":1,
                    "x-ck-apply":child
                }}
            }}
        }))
    }

    #[test]
    fn apply_new_sessions_is_accepted_at_every_layer_and_unknown_kinds_are_refused() {
        let mut value = field("integer", json!(1));
        value["x-ck-apply"] = json!("new_sessions");
        let admitted = schema(json!({"value": value.clone()}));
        assert_eq!(
            admitted.normalized()["properties"]["value"]["x-ck-apply"],
            "new_sessions"
        );
        assert_eq!(
            serde_json::from_value::<ApplyKind>(json!("new_sessions")).unwrap(),
            ApplyKind::NewSessions
        );
        value["x-ck-apply"] = json!("next_session");
        let mut refused = object(json!({"value": value}));
        refused["$schema"] = json!("https://json-schema.org/draft/2020-12/schema");
        let refusal = Schema::new(refused).unwrap_err();
        assert_eq!(refusal.code, RefusalCode::SchemaInvalid);
        assert_eq!(refusal.path, "/value");
    }

    #[test]
    fn apply_new_sessions_nests_like_live() {
        // `live` and `new_sessions` parents hold children of any kind.
        for (parent, child) in [
            ("live", "new_sessions"),
            ("new_sessions", "live"),
            ("new_sessions", "module_restart"),
            ("new_sessions", "next_supervision"),
            ("new_sessions", "daemon_restart"),
            ("module_restart", "daemon_restart"),
        ] {
            assert!(
                nested_apply(parent, child).is_ok(),
                "{parent} parent should admit a {child} child"
            );
        }
        // Any other parent admits only its own kind or `daemon_restart`.
        for (parent, child) in [
            ("module_restart", "new_sessions"),
            ("next_supervision", "new_sessions"),
            ("route_rebind", "new_sessions"),
            ("module_restart", "live"),
        ] {
            let refusal = nested_apply(parent, child).unwrap_err();
            assert_eq!(refusal.path, "/group/value", "{parent} over {child}");
        }
        // A use site may override a referenced definition's kind under the
        // same rule.
        let referenced = |defined: &str, used: &str| {
            Schema::new(json!({
                "$schema":"https://json-schema.org/draft/2020-12/schema",
                "type":"object","unevaluatedProperties":false,
                "$defs":{"count":{
                    "type":"integer","description":"A configurable value","default":1,
                    "x-ck-layers":["user"],"x-ck-apply":defined
                }},
                "properties":{"value":{"$ref":"#/$defs/count","x-ck-apply":used}}
            }))
        };
        assert!(referenced("new_sessions", "module_restart").is_ok());
        assert!(referenced("live", "new_sessions").is_ok());
        assert!(referenced("module_restart", "new_sessions").is_err());
    }

    #[test]
    fn schema_regex_reuses_compiled_patterns_and_refuses_invalid_patterns() {
        let pattern = r"^config-[0-9]+$";
        let compiled = schema_regex(pattern).unwrap();
        let repeat = schema_regex(pattern).unwrap();
        assert!(
            Arc::ptr_eq(&compiled, &repeat),
            "compiled pattern was not reused"
        );
        for (text, matches) in [
            ("config-42", true),
            ("config-", false),
            ("xconfig-42", false),
            ("config-42x", false),
        ] {
            assert_eq!(compiled.is_match(text), matches);
        }

        for _ in 0..2 {
            assert!(schema_regex("[").is_none());
        }
        let mut invalid_field = field("string", json!(""));
        invalid_field["pattern"] = json!("[");
        let mut invalid_schema = object(json!({"value": invalid_field}));
        invalid_schema["$schema"] = json!("https://json-schema.org/draft/2020-12/schema");
        let refusal = Schema::new(invalid_schema).unwrap_err();
        assert_eq!(refusal.path, "/value");
    }

    #[test]
    fn attributed_tuple_review_distinguishes_input_and_merged_failures() {
        let user_only = json!({"type":"integer","description":"Count","default":1,
            "x-ck-apply":"live","x-ck-layers":["user"]});
        let required = json!({"type":"integer","description":"Required value",
            "x-ck-apply":"live","x-ck-layers":["user","workspace","project"],"x-ck-required":true});
        let schema = schema(json!({"count":user_only,"needed":required}));
        let context = context();
        let layers = [
            LayerValue::new(Layer::Workspace, json!({"count":2})),
            LayerValue::new(Layer::Project, json!({"needed":3})),
        ];
        let input = schema
            .review_tuple_attributed(&layers, &context)
            .unwrap_err();
        assert_eq!(input.layer, Some(Layer::Workspace));
        assert_eq!(input.refusal.code, RefusalCode::LayerForbidden);
        assert_eq!(input.refusal.path, "/count");
        assert_eq!(
            schema.review_tuple(&layers, &context).unwrap_err(),
            input.refusal
        );

        let layers = [LayerValue::new(Layer::Project, json!({}))];
        let merged = schema
            .review_tuple_attributed(&layers, &context)
            .unwrap_err();
        assert_eq!(merged.layer, None);
        assert_eq!(merged.refusal.path, "/needed");
        assert_eq!(
            schema.review_tuple(&layers, &context).unwrap_err(),
            merged.refusal
        );
    }

    fn layers(user: Value, project: Value) -> Vec<LayerValue> {
        vec![
            LayerValue::new(Layer::User, user),
            LayerValue::new(Layer::Project, project),
        ]
    }

    fn proposed_schema(field: Value) -> Result<Schema, Refusal> {
        let mut root = object(json!({"setting": field}));
        root["$schema"] = json!("https://json-schema.org/draft/2020-12/schema");
        Schema::new(root)
    }

    fn scalar_type_list() -> Value {
        let mut value = field("number", json!(30));
        value["type"] = json!(["string", "number"]);
        value
    }

    fn opaque_field() -> Value {
        json!({
            "description": "A configurable JSON value",
            "default": true,
            "x-ck-kind": "json",
            "x-ck-apply": "live",
            "x-ck-layers": ["user"],
            "oneOf": [
                {"type": "boolean"},
                {"type": "object", "required": ["a"], "properties": {"a": {"type": "number"}}}
            ]
        })
    }

    #[test]
    fn scalar_type_list_replaces_scalar_and_refuses_unlisted_values() {
        let s = proposed_schema(scalar_type_list()).unwrap();
        let result = s
            .review_tuple(
                &layers(json!({"setting":30}), json!({"setting":"1m"})),
                &context(),
            )
            .unwrap();
        assert_eq!(result.effective, json!({"setting":"1m"}));
        assert_eq!(result.sources["/setting"], Layer::Project);
        let error = s
            .validate_layer(Layer::User, &json!({"setting":true}), &context())
            .unwrap_err();
        assert_eq!(error.code, RefusalCode::ValueInvalid);
        assert_eq!(error.path, "/setting");
    }

    #[test]
    fn scalar_type_list_refuses_object_array_and_null_members() {
        let valid = scalar_type_list();
        assert!(proposed_schema(valid.clone()).is_ok());
        for forbidden in ["object", "array", "null"] {
            let mut invalid = valid.clone();
            invalid["type"][0] = json!(forbidden);
            let error = proposed_schema(invalid).unwrap_err();
            assert_eq!(error.code, RefusalCode::SchemaInvalid);
            assert_eq!(error.path, "/setting");
        }
    }

    #[test]
    fn ordinary_schema_refuses_property_names_on_an_object() {
        let mut setting = object(json!({"Bad": field("boolean", json!(true))}));
        setting["propertyNames"] = json!({"pattern": "^[a-z]+$"});
        let error = proposed_schema(setting).unwrap_err();
        assert_eq!(error.code, RefusalCode::SchemaInvalid);
        assert_eq!(error.path, "/setting");
    }

    #[test]
    fn ordinary_schema_refuses_not_on_a_leaf() {
        let mut setting = field("string", json!("allowed"));
        setting["not"] = json!({"const": "forbidden"});
        let error = proposed_schema(setting).unwrap_err();
        assert_eq!(error.code, RefusalCode::SchemaInvalid);
        assert_eq!(error.path, "/setting");
    }

    #[test]
    fn opaque_json_enforces_property_names_and_not() {
        let mut names = field("object", json!({}));
        names["propertyNames"] = json!({"pattern": "^[a-z]+$"});
        let mut negated = field("string", json!("allowed"));
        negated["not"] = json!({"const": "forbidden"});

        for (mut setting, valid, invalid) in [
            (names, json!({"good": true}), json!({"Bad": true})),
            (negated, json!("allowed"), json!("forbidden")),
        ] {
            setting["x-ck-kind"] = json!("json");
            let schema = proposed_schema(setting).unwrap();
            schema
                .validate_layer(Layer::User, &json!({"setting": valid}), &context())
                .unwrap();
            let error = schema
                .validate_layer(Layer::User, &json!({"setting": invalid}), &context())
                .unwrap_err();
            assert_eq!(error.code, RefusalCode::ValueInvalid);
            assert_eq!(error.path, "/setting");
        }
    }

    #[test]
    fn opaque_json_replaces_atomically_and_refuses_non_user_layers() {
        let s = proposed_schema(opaque_field()).unwrap();
        assert_eq!(s.defaults(), json!({"setting":true}));
        let user = LayerValue::new(Layer::User, json!({"setting":{"a":1,"Module Owned!":null}}));
        let result = s
            .review_tuple(std::slice::from_ref(&user), &context())
            .unwrap();
        assert_eq!(result.effective, user.value);
        assert_eq!(
            result.sources,
            BTreeMap::from([("/setting".into(), Layer::User)])
        );
        assert_eq!(s.record(&result.effective).unwrap(), result.effective);
        let mut with_object_default = opaque_field();
        with_object_default["default"] = json!({"a":0,"default_only":true});
        let merged = proposed_schema(with_object_default)
            .unwrap()
            .review_tuple(std::slice::from_ref(&user), &context())
            .unwrap();
        assert_eq!(merged.effective, user.value);
        for layer in [Layer::Workspace, Layer::Project] {
            for value in [json!(false), json!({"a":2}), Value::Null] {
                let error = s
                    .review_tuple(
                        &[
                            user.clone(),
                            LayerValue::new(layer, json!({"setting":value})),
                        ],
                        &context(),
                    )
                    .unwrap_err();
                assert_eq!(error.code, RefusalCode::LayerForbidden);
                assert_eq!(error.path, "/setting");
            }
        }
    }

    #[test]
    fn opaque_json_refuses_invalid_values_and_defaults() {
        let valid = opaque_field();
        let s = proposed_schema(valid.clone()).unwrap();
        for invalid in [json!("true"), json!({}), json!({"a":"1"}), json!(null)] {
            let error = s
                .validate_layer(Layer::User, &json!({"setting":invalid}), &context())
                .unwrap_err();
            assert_eq!(error.code, RefusalCode::ValueInvalid);
            assert_eq!(error.path, "/setting");
        }
        assert_eq!(
            s.validate_layer(
                Layer::User,
                &json!({"setting":{"a":1,"value":"{env:X}"}}),
                &context()
            )
            .unwrap_err()
            .code,
            RefusalCode::ValueInvalid
        );
        let mut invalid_default = valid;
        invalid_default["default"] = json!({"a":false});
        let error = proposed_schema(invalid_default).unwrap_err();
        assert_eq!(error.code, RefusalCode::SchemaInvalid);
        assert_eq!(error.path, "/setting");
    }

    #[test]
    fn opaque_json_refuses_policy_annotations_below_the_leaf() {
        let valid = opaque_field();
        assert!(proposed_schema(valid.clone()).is_ok());
        for (keyword, value) in [
            ("x-ck-kind", json!("credential_ref")),
            ("x-ck-kind", json!("json")),
            ("x-ck-bound", json!("raise_only")),
            ("x-ck-absent", json!("loosest")),
            ("x-ck-options", json!({})),
            ("x-ck-action", json!({})),
        ] {
            let mut invalid = valid.clone();
            invalid["oneOf"][1]["properties"]["a"][keyword] = value;
            let error = proposed_schema(invalid).unwrap_err();
            assert_eq!(error.code, RefusalCode::SchemaInvalid);
            assert!(error.path.starts_with("/setting/"));
            assert!(error.path.ends_with(keyword));
        }
    }

    #[test]
    fn opaque_json_refuses_unimplemented_assertions() {
        let valid = opaque_field();
        assert!(proposed_schema(valid.clone()).is_ok());
        let mut invalid = valid;
        invalid["oneOf"][1]["dependentRequired"] = json!({"a":["b"]});
        let error = proposed_schema(invalid).unwrap_err();
        assert_eq!(error.code, RefusalCode::SchemaInvalid);
        assert_eq!(error.path, "/setting/oneOf/1/dependentRequired");
    }

    #[test]
    fn opaque_json_accepts_object_type_lists_and_normalizes_layers_to_user_only() {
        let mut field = opaque_field();
        field.as_object_mut().unwrap().remove("oneOf");
        field["type"] = json!(["boolean", "object"]);
        field["x-ck-layers"] = json!(["user", "workspace", "project"]);
        let s = proposed_schema(field.clone()).unwrap();
        assert_eq!(
            s.normalized()["properties"]["setting"]["x-ck-layers"],
            json!(["user"])
        );
        for value in [
            json!(true),
            json!({"Module Key":{"env":{"LANG":"C"}},"more":null}),
            json!({"file":"settings.json"}),
        ] {
            let overlay = json!({"setting":value});
            assert!(s.validate_layer(Layer::User, &overlay, &context()).is_ok());
            assert_eq!(
                s.validate_layer(Layer::Workspace, &overlay, &context())
                    .unwrap_err()
                    .code,
                RefusalCode::LayerForbidden
            );
        }
        field["type"] = json!(["boolean", "null"]);
        let error = proposed_schema(field.clone()).unwrap_err();
        assert_eq!(error.code, RefusalCode::SchemaInvalid);
        assert_eq!(error.path, "/setting/type");
        field["type"] = json!("number");
        field["default"] = json!(1);
        field["x-ck-bound"] = json!("raise_only");
        let normalized = proposed_schema(field.clone()).unwrap();
        field["x-ck-layers"] = json!(["user"]);
        let s = proposed_schema(field).unwrap();
        assert_eq!(normalized.normalized(), s.normalized());
        assert_eq!(
            s.normalized()["properties"]["setting"]["x-ck-bound"],
            json!("raise_only")
        );
        let result = s
            .review_tuple(
                &[LayerValue::new(Layer::User, json!({"setting":0}))],
                &context(),
            )
            .unwrap();
        assert_eq!(result.effective, json!({"setting":0}));
    }

    #[test]
    fn opaque_json_does_not_change_managed_singleton_expansion_object_refusal() {
        let ordinary = proposed_schema(object(json!({"env":field("string", json!("C"))}))).unwrap();
        let error = ordinary
            .validate_layer(Layer::User, &json!({"setting":{"env":"C"}}), &context())
            .unwrap_err();
        assert_eq!(error.code, RefusalCode::ValueInvalid);
        assert_eq!(error.path, "/setting");
    }

    #[test]
    fn declared_env_map_and_file_list_are_data_not_value_references() {
        let mut env = object(json!({}));
        env["patternProperties"] = json!({"^[A-Z_]+$": field("string", json!(""))});
        let mut file = field("array", json!([]));
        file["items"] = field("string", json!(""));
        let s = schema(
            json!({"bash": object(json!({"env": env})), "inputs": object(json!({"file": file}))}),
        );
        s.validate_layer(
            Layer::User,
            &json!({"bash":{"env":{"PATH":"/usr/bin"}}}),
            &context(),
        )
        .unwrap();
        s.validate_layer(
            Layer::User,
            &json!({"inputs":{"file":["a.txt"]}}),
            &context(),
        )
        .unwrap();
    }

    #[test]
    fn opaque_json_enforces_local_ref_siblings_and_object_and_array_constraints() {
        let mut field = opaque_field();
        field.as_object_mut().unwrap().remove("oneOf");
        field["$defs"] = json!({"number_or_null":{"anyOf":[{"type":"number"},{"type":"null"}]}});
        field["type"] = json!("object");
        field["properties"] = json!({
            "Items": {"type":"array", "items":{"$ref":"#/properties/setting/$defs/number_or_null","minimum":0},"minItems":2,"uniqueItems":true}
        });
        field["additionalProperties"] = json!(false);
        field["required"] = json!(["Items"]);
        field["default"] = json!({"Items":[0,null]});
        let s = proposed_schema(field.clone()).unwrap();
        assert_eq!(s.defaults(), json!({"setting":{"Items":[0,null]}}));
        for invalid in [
            json!({"Items":[1]}),
            json!({"Items":[false,1]}),
            json!({"Items":[-1,null]}),
            json!({"Items":[1,1.0]}),
            json!({"Items":[0,null],"more":null}),
        ] {
            let error = s
                .validate_layer(Layer::User, &json!({"setting":invalid}), &context())
                .unwrap_err();
            assert_eq!(error.code, RefusalCode::ValueInvalid);
            assert_eq!(error.path, "/setting");
        }
        field["$defs"]["number_or_null"]["x-ck-kind"] = json!("credential_ref");
        assert!(proposed_schema(field)
            .unwrap_err()
            .path
            .ends_with("/x-ck-kind"));
    }

    #[test]
    fn scalar_type_list_numeric_and_ordered_bounds() {
        let mut field = scalar_type_list();
        field["x-ck-bound"] = json!("raise_only");
        assert_eq!(proposed_schema(field.clone()).unwrap_err().path, "/setting");
        field["enum"] = json!([30, "1m"]);
        field["x-ck-ordering"] = json!([30, "1m"]);
        let s = proposed_schema(field).unwrap();
        assert!(s
            .review_tuple(
                &layers(json!({"setting":30}), json!({"setting":"1m"})),
                &context()
            )
            .is_ok());
        assert_eq!(
            s.review_tuple(
                &layers(json!({"setting":"1m"}), json!({"setting":30})),
                &context()
            )
            .unwrap_err()
            .code,
            RefusalCode::BoundViolated
        );

        let mut numeric = scalar_type_list();
        numeric["type"] = json!(["number", "integer"]);
        numeric["x-ck-bound"] = json!("raise_only");
        let s = proposed_schema(numeric).unwrap();
        assert!(s
            .review_tuple(
                &layers(json!({"setting":30}), json!({"setting":30.5})),
                &context()
            )
            .is_ok());
    }

    #[test]
    fn optional_fields_work_in_maps_and_variants() {
        let mut optional = field("number", json!(0));
        optional.as_object_mut().unwrap().remove("default");
        optional["x-ck-required"] = json!(false);
        let mut a = field("string", json!("a"));
        a["const"] = json!("a");
        let mut b = field("string", json!("b"));
        b["const"] = json!("b");
        let mut first = object(json!({"kind":a,"number":optional}));
        first["required"] = json!(["kind"]);
        let mut second = object(json!({"kind":b}));
        second["required"] = json!(["kind"]);
        let s = schema(json!({
            "map":{"type":"object","unevaluatedProperties":false,"patternProperties":{"^key_":optional}},
            "choice":{"oneOf":[first,second],"default":{"kind":"a"}}
        }));
        assert_eq!(
            s.review_tuple(&[], &context()).unwrap().effective,
            json!({"choice":{"kind":"a"}})
        );
        let overlay = json!({"map":{"key_a":1},"choice":{"number":2}});
        assert_eq!(
            s.review_tuple(&layers(json!({}), overlay), &context())
                .unwrap()
                .effective,
            json!({"map":{"key_a":1},"choice":{"kind":"a","number":2}})
        );
    }

    #[test]
    fn credential_refs_follow_maps_arrays_and_selected_variants_but_not_opaque_json() {
        let mut credential = credential_field();
        credential["x-ck-required"] = json!(false);
        let mut array = field("array", json!([]));
        array["items"] = object(json!({"key":credential}));
        let mut plain = field("string", json!("plain"));
        plain["const"] = json!("plain");
        let mut vault = field("string", json!("vault"));
        vault["const"] = json!("vault");
        let mut plain = object(json!({"kind":plain}));
        plain["required"] = json!(["kind"]);
        let mut vault = object(json!({"kind":vault,"key":credential}));
        vault["required"] = json!(["kind"]);
        let s = schema(json!({
            "map":{"type":"object","unevaluatedProperties":false,"patternProperties":{"^group-":array}},
            "choice":{"oneOf":[plain,vault],"default":{"kind":"plain"}},
            "opaque":{"type":"object","default":{"vault_ref":"not-a-credential"},
                "description":"Opaque data", "x-ck-kind":"json", "x-ck-apply":"live",
                "x-ck-layers":["user"]}
        }));
        let reviewed = s
            .review_tuple(
                &[LayerValue::new(
                    Layer::User,
                    json!({
                        "map":{"group-one":[{"key":{"vault_ref":"array-key"}}, {}]},
                        "choice":{"kind":"vault","key":{"vault_ref":"variant-key"}}
                    }),
                )],
                &context(),
            )
            .unwrap();
        let mut refs = s.credential_refs(&reviewed.effective);
        refs.sort_unstable();
        assert_eq!(refs, ["array-key", "variant-key"]);
    }

    #[test]
    fn optional_object_without_default_stays_absent_until_set() {
        let mut model = field("string", json!(""));
        model.as_object_mut().unwrap().remove("default");
        model["x-ck-required"] = json!(false);
        let mut pin = object(json!({"model": model, "variant": field("string", json!("high"))}));
        pin["required"] = json!(["model"]);
        pin["x-ck-required"] = json!(false);
        let s = schema(json!({"pin": pin, "n": field("number", json!(1))}));
        assert_eq!(s.defaults(), json!({"n": 1}));
        assert_eq!(
            s.review_tuple(&[], &context()).unwrap().effective,
            json!({"n": 1})
        );
        s.validate_layer(Layer::User, &json!({"n": 2}), &context())
            .unwrap();
        let reviewed = s
            .review_tuple(
                &layers(json!({"pin": {"model": "m"}}), json!({})),
                &context(),
            )
            .unwrap();
        assert_eq!(
            reviewed.effective,
            json!({"n": 1, "pin": {"model": "m", "variant": "high"}})
        );
        assert_eq!(reviewed.sources["/pin/model"], Layer::User);
        assert_eq!(reviewed.sources["/pin/variant"], Layer::Default);
    }

    #[test]
    fn optional_object_defaults_do_not_create_absent_optional_children() {
        let mut child = object(json!({"extra": field("integer", json!(0))}));
        child["x-ck-required"] = json!(false);
        let mut parent = object(json!({"enabled": field("boolean", json!(true)), "child": child}));
        parent["x-ck-required"] = json!(false);
        let s = schema(json!({"parent": parent}));

        let user = LayerValue::new(Layer::User, json!({"parent": {"enabled": false}}));
        let reviewed = s
            .review_tuple(std::slice::from_ref(&user), &context())
            .unwrap();
        assert_eq!(reviewed.effective, user.value);
        assert_eq!(
            reviewed.sources,
            BTreeMap::from([("/parent/enabled".into(), Layer::User)])
        );

        for (child, extra, source) in [
            (json!({}), 0, Layer::Default),
            (json!({"extra": 3}), 3, Layer::Project),
        ] {
            let project = LayerValue::new(Layer::Project, json!({"parent": {"child": child}}));
            let reviewed = s
                .review_tuple(&[user.clone(), project], &context())
                .unwrap();
            assert_eq!(
                reviewed.effective,
                json!({"parent": {"enabled": false, "child": {"extra": extra}}})
            );
            assert_eq!(reviewed.sources["/parent/child/extra"], source);
        }
    }

    #[test]
    fn optional_fields_absent_without_defaults_and_inherit_when_not_set() {
        let mut number = field("number", json!(0));
        number.as_object_mut().unwrap().remove("default");
        let error = proposed_schema(number.clone()).unwrap_err();
        assert_eq!(error.code, RefusalCode::SchemaInvalid);
        assert_eq!(error.path, "/setting");
        number["x-ck-required"] = json!(false);
        let s = proposed_schema(number.clone()).unwrap();
        assert_eq!(s.defaults(), json!({}));
        assert_eq!(
            s.review_tuple(&[], &context()).unwrap().effective,
            json!({})
        );
        let user = s
            .review_tuple(&layers(json!({"setting":3}), json!({})), &context())
            .unwrap();
        assert_eq!(user.effective, json!({"setting":3}));
        assert_eq!(user.sources["/setting"], Layer::User);
        let project = s
            .review_tuple(&layers(json!({}), json!({"setting":2})), &context())
            .unwrap();
        assert_eq!(project.effective, json!({"setting":2}));
        assert_eq!(project.sources["/setting"], Layer::Project);
        assert_eq!(
            s.validate_layer(Layer::User, &json!({"setting":null}), &context())
                .unwrap_err()
                .code,
            RefusalCode::ValueInvalid
        );
        number["default"] = json!(1);
        assert_eq!(
            proposed_schema(number).unwrap().defaults(),
            json!({"setting":1})
        );
    }

    #[test]
    fn optional_object_materializes_default_map_key_sources() {
        let mut map = field("object", json!({"default": 65}));
        map["unevaluatedProperties"] = json!(false);
        map["patternProperties"] = json!({"^[a-z/]+$": field("integer", json!(0))});
        let mut optional = object(json!({"map": map}));
        optional["x-ck-required"] = json!(false);
        let s = schema(json!({"optional": optional}));
        assert_eq!(s.defaults(), json!({}));

        let reviewed = s
            .review_tuple(
                &layers(
                    json!({"optional": {"map": {"user/key": 70, "shared": 1}}}),
                    json!({"optional": {"map": {"project/key": 60, "shared": 2}}}),
                ),
                &context(),
            )
            .unwrap();
        assert_eq!(
            reviewed.effective,
            json!({"optional": {"map": {"default": 65, "user/key": 70, "project/key": 60, "shared": 2}}})
        );
        assert_eq!(
            reviewed.sources,
            BTreeMap::from([
                ("/optional/map/default".into(), Layer::Default),
                ("/optional/map/user~1key".into(), Layer::User),
                ("/optional/map/project~1key".into(), Layer::Project),
                ("/optional/map/shared".into(), Layer::Project),
            ])
        );
    }

    #[test]
    fn optional_fields_distinguish_empty_array_and_skip_bounds_without_a_lower_value() {
        let mut list = field("array", json!([]));
        list.as_object_mut().unwrap().remove("default");
        list["x-ck-required"] = json!(false);
        list["x-ck-bound"] = json!("subset_only");
        list["items"] = object(json!({"a":field("number", json!(0))}));
        let s = proposed_schema(list).unwrap();
        assert_eq!(s.defaults(), json!({}));
        let overlay = json!({"setting":[{"a":1}]});
        assert_eq!(
            s.review_tuple(&layers(json!({}), overlay.clone()), &context())
                .unwrap()
                .effective,
            overlay
        );
        assert_eq!(
            s.review_tuple(&layers(json!({"setting":[]}), json!({})), &context())
                .unwrap()
                .effective,
            json!({"setting":[]})
        );
        let error = s
            .review_tuple(&layers(json!({"setting":[]}), overlay), &context())
            .unwrap_err();
        assert_eq!(error.code, RefusalCode::BoundViolated);
        assert_eq!(error.path, "/setting");
    }

    #[test]
    fn tightening_only_comparison_uses_each_bound_and_requires_existing_keys() {
        let mut raise = field("integer", json!(3));
        raise["x-ck-bound"] = json!("raise_only");
        let mut lower = field("boolean", json!(true));
        lower["x-ck-bound"] = json!("lower_only");
        lower["x-ck-ordering"] = json!([false, true]);
        let mut subset = field("array", json!(["a", "b"]));
        subset["x-ck-bound"] = json!("subset_only");
        subset["items"] = field("string", json!("a"));

        for (field, tighter) in [
            (raise, json!(4)),
            (lower, json!(false)),
            (subset, json!(["b"])),
        ] {
            let schema = proposed_schema(field).unwrap();
            let old = schema.defaults();
            let tighter = json!({"setting":tighter});
            assert!(schema.permits_tightening(&old, &old));
            assert!(schema.permits_tightening(&old, &tighter));
            assert!(!schema.permits_tightening(&tighter, &old));
            assert!(!schema.permits_tightening(&old, &json!({})));
            assert!(!schema.permits_tightening(&json!({}), &old));
        }
        let schema = proposed_schema(field("integer", json!(3))).unwrap();
        assert!(!schema.permits_tightening(&schema.defaults(), &json!({"setting":4})));
    }

    #[test]
    fn absent_loosest_tightening_allows_only_new_or_tighter_entries() {
        let mut limit = field("integer", json!(3));
        limit.as_object_mut().unwrap().remove("default");
        limit["x-ck-required"] = json!(false);
        limit["x-ck-bound"] = json!("lower_only");
        let map = json!({
            "type": "object", "unevaluatedProperties": false,
            "patternProperties": {"^[a-z]+$": limit}
        });
        let fixed_keys = object(json!({"first": limit, "second": limit}));
        let old = json!({"setting": {"first": 3}});
        let added = json!({"setting": {"first": 3, "second": 2}});
        for mut setting in [map, fixed_keys] {
            let unmarked = proposed_schema(setting.clone()).unwrap();
            assert!(!unmarked.permits_tightening(&old, &added));

            setting["x-ck-absent"] = json!("loosest");
            let marked = proposed_schema(setting).unwrap();
            assert!(marked.permits_tightening(&old, &added));
            assert!(!marked.permits_tightening(&added, &old));
            assert!(!marked.permits_tightening(&old, &json!({"setting": {"second": 2}})));
            let lowered = json!({"setting": {"first": 2, "second": 2}});
            assert!(marked.permits_tightening(&old, &lowered));
            assert!(!marked.permits_tightening(&lowered, &added));

            assert_eq!(
                marked.normalized()["properties"]["setting"]["x-ck-absent"],
                "loosest"
            );
            assert_ne!(marked.digest().unwrap(), unmarked.digest().unwrap());
        }
    }

    #[test]
    fn absent_loosest_rejects_misplaced_marks_and_other_values() {
        let properties = json!({"limit": field("integer", json!(3))});
        let mut opaque = field("object", json!({}));
        opaque["x-ck-kind"] = json!("json");
        opaque["properties"] = json!({"entry": {"type": "number"}});
        let mut credential = credential_field();
        credential["properties"] = properties.clone();
        for mut setting in [
            field("integer", json!(3)),
            json!({"type": "object", "unevaluatedProperties": false}),
            opaque,
            credential,
        ] {
            assert!(proposed_schema(setting.clone()).is_ok(), "{setting}");
            setting["x-ck-absent"] = json!("loosest");
            let error = proposed_schema(setting).unwrap_err();
            assert_eq!(error.code, RefusalCode::SchemaInvalid);
        }
        for value in [json!("tightest"), json!(true)] {
            let mut setting = object(properties.clone());
            setting["x-ck-absent"] = value;
            let error = proposed_schema(setting).unwrap_err();
            assert_eq!(error.code, RefusalCode::SchemaInvalid);
            assert_eq!(error.path, "/setting");
        }
    }

    #[test]
    fn policy_contract_bounds_exempt_user_but_restrict_workspace_and_project() {
        let mut lower = field("boolean", json!(false));
        lower["x-ck-bound"] = json!("lower_only");
        lower["x-ck-ordering"] = json!([false, true]);
        let mut raise = field("boolean", json!(true));
        raise["x-ck-bound"] = json!("raise_only");
        raise["x-ck-ordering"] = json!([false, true]);
        let mut subset = field("array", json!([]));
        subset["x-ck-bound"] = json!("subset_only");
        subset["items"] = field("string", json!("a"));

        for (field, user_value) in [
            (lower, json!(true)),
            (raise, json!(false)),
            (subset, json!(["a"])),
        ] {
            let s = proposed_schema(field).unwrap();
            let default = s.defaults();
            let user_value = json!({"setting":user_value});
            let user = s
                .review_tuple(&layers(user_value.clone(), json!({})), &context())
                .unwrap();
            assert_eq!(user.effective, user_value);
            assert_eq!(user.sources["/setting"], Layer::User);

            let project = s
                .review_tuple(&layers(user_value.clone(), default.clone()), &context())
                .unwrap();
            assert_eq!(project.effective, default);
            assert_eq!(project.sources["/setting"], Layer::Project);

            for layer in [Layer::Workspace, Layer::Project] {
                let error = s
                    .review_tuple_attributed(
                        &[
                            LayerValue::new(Layer::User, json!({})),
                            LayerValue::new(layer, user_value.clone()),
                        ],
                        &context(),
                    )
                    .unwrap_err();
                assert_eq!(error.layer, Some(layer));
                assert_eq!(error.refusal.code, RefusalCode::BoundViolated);
                assert_eq!(error.refusal.path, "/setting");
                assert_eq!(error.refusal.project_id.as_deref(), Some("project-one"));
            }

            let error = s
                .review_tuple_attributed(
                    &[
                        LayerValue::new(Layer::User, user_value.clone()),
                        LayerValue::new(Layer::Workspace, default),
                        LayerValue::new(Layer::Project, user_value),
                    ],
                    &context(),
                )
                .unwrap_err();
            assert_eq!(error.layer, Some(Layer::Project));
            assert_eq!(error.refusal.code, RefusalCode::BoundViolated);
            assert_eq!(error.refusal.path, "/setting");
            assert_eq!(error.refusal.project_id.as_deref(), Some("project-one"));
        }
    }

    #[test]
    fn policy_contract_raise_only_golden_names_affected_project() {
        let mut n = field("number", json!(5));
        n["x-ck-bound"] = json!("raise_only");
        let s = schema(json!({"n":n}));
        let valid = s
            .review_tuple(&layers(json!({"n":10}), json!({"n":15})), &context())
            .unwrap();
        assert_eq!(valid.effective, json!({"n":15}));
        assert_eq!(valid.sources["/n"], Layer::Project);
        let refusal = s
            .review_tuple(&layers(json!({"n":20}), json!({"n":15})), &context())
            .unwrap_err();
        assert_eq!(refusal.code, RefusalCode::BoundViolated);
        assert_eq!(refusal.path, "/n");
        assert_eq!(refusal.project_id.as_deref(), Some("project-one"));
        assert_eq!(
            refusal.rule.as_deref(),
            Some(&RefusalRule::Bound {
                bound: Bound::RaiseOnly
            })
        );
        assert!(s
            .review_tuple(&layers(json!({"n":20}), json!({"n":25})), &context())
            .is_ok());
        assert!(s
            .review_tuple(&layers(json!({"n":20}), json!({})), &context())
            .is_ok());
    }
    #[test]
    fn policy_contract_lower_subset_and_ordered_bounds() {
        let mut n = field("number", json!(20));
        n["x-ck-bound"] = json!("lower_only");
        let s = schema(json!({"n":n}));
        assert!(s
            .review_tuple(&layers(json!({"n":10}), json!({"n":8})), &context())
            .is_ok());
        assert_eq!(
            s.review_tuple(&layers(json!({"n":10}), json!({"n":12})), &context())
                .unwrap_err()
                .code,
            RefusalCode::BoundViolated
        );
        let mut list = field("array", json!(["a", "b"]));
        list["items"] = field("string", json!("a"));
        list["x-ck-bound"] = json!("subset_only");
        let s = schema(json!({"list":list}));
        assert!(s
            .review_tuple(
                &layers(json!({"list":["b","a"]}), json!({"list":["b"]})),
                &context()
            )
            .is_ok());
        assert_eq!(
            s.review_tuple(
                &layers(json!({"list":["b"]}), json!({"list":["a"]})),
                &context()
            )
            .unwrap_err()
            .code,
            RefusalCode::BoundViolated
        );
        let mut on = field("boolean", json!(false));
        on["x-ck-bound"] = json!("raise_only");
        on["x-ck-ordering"] = json!([false, true]);
        let s = schema(json!({"on":on}));
        assert_eq!(
            s.review_tuple(&layers(json!({"on":true}), json!({"on":false})), &context())
                .unwrap_err()
                .code,
            RefusalCode::BoundViolated
        );
    }
    #[test]
    fn policy_contract_picker_and_secret_redaction() {
        let mut choice = field("string", json!("small"));
        choice["enum"] = json!(["small", "large"]);
        let s = schema(json!({"choice":choice,"key":credential_field()}));
        assert_eq!(
            s.validate_layer(Layer::User, &json!({"choice":"huge"}), &context())
                .unwrap_err()
                .code,
            RefusalCode::ValueInvalid
        );
        let literal = json!({"key":"must-never-be-retained"});
        let error = s
            .validate_layer(Layer::User, &literal, &context())
            .unwrap_err();
        assert_eq!(error.code, RefusalCode::ValueInvalid);
        let recorded = s.record(&literal).unwrap();
        let text = serde_json::to_string(&(recorded.clone(), error)).unwrap();
        assert!(!text.contains("must-never-be-retained"));
        assert!(text.contains("redacted"));
        assert_eq!(
            recorded["key"]["digest"],
            json!(digest(PURPOSE_VALUE, &literal["key"]).unwrap())
        );
        let accepted =
            serde_json::to_string(&s.record(&json!({"key":{"vault_ref":"user-key"}})).unwrap())
                .unwrap();
        assert!(!accepted.contains("user-key"));
        for invalid in [
            json!({"vault_ref":""}),
            json!({"vault_ref":"has spaces"}),
            json!({"vault_ref":"ok","secret":"bad"}),
            json!({"env":"KEY"}),
        ] {
            assert!(!is_vault_reference(&invalid));
        }
    }
    #[test]
    fn policy_contract_closed_picker_requires_pinned_evidence() {
        let mut choice = field("string", json!("small"));
        choice["x-ck-options"] = json!({"source":{"module":"catalog","op":"list","params":{}},"items_pointer":"/items","value_pointer":"/id","label_pointer":"/label","depends_on":[],"closed":true});
        let s = schema(json!({"choice":choice}));
        assert!(s
            .validate_layer(Layer::User, &json!({"choice":"small"}), &context())
            .is_err());
        let mut c = context();
        c.closed_options
            .insert("/choice".into(), vec![json!("small")]);
        assert!(s
            .validate_layer(Layer::User, &json!({"choice":"small"}), &c)
            .is_ok());
        assert!(s
            .validate_layer(Layer::User, &json!({"choice":"huge"}), &c)
            .is_err());
    }
    #[test]
    fn policy_contract_credential_shared_is_not_entitlement() {
        let s =
            schema(json!({"key":credential_field(),"endpoint":field("string",json!("approved"))}));
        let mut c = context();
        c.credential_destinations
            .insert("/key".into(), vec!["/endpoint".into()]);
        let copied = layers(
            json!({"key":{"vault_ref":"user-key"}}),
            json!({"key":{"vault_ref":"user-key"}}),
        );
        c.project_credentials
            .insert(digest(PURPOSE_VALUE, &json!({"vault_ref":"user-key"})).unwrap());
        assert_eq!(
            s.review_tuple(&copied, &c).unwrap_err().code,
            RefusalCode::CredentialShared
        );
        let redirected = layers(
            json!({"key":{"vault_ref":"user-key"}}),
            json!({"endpoint":"other"}),
        );
        assert_eq!(
            s.review_tuple(&redirected, &c).unwrap_err().code,
            RefusalCode::CredentialShared
        );
        let owned = layers(
            json!({"key":{"vault_ref":"user-key"}}),
            json!({"key":{"vault_ref":"project-key"}}),
        );
        assert_eq!(
            s.review_tuple(&owned, &c).unwrap_err().code,
            RefusalCode::CredentialShared
        );
        c.project_credentials
            .insert(digest(PURPOSE_VALUE, &json!({"vault_ref":"project-key"})).unwrap());
        assert!(s.review_tuple(&owned, &c).is_ok());
    }
    #[test]
    fn policy_contract_optional_credential_has_no_default() {
        let mut key = credential_field();
        key["properties"] = json!({"vault_ref":{"type":"string"}});
        let s = schema(json!({"key":key}));

        let empty = s
            .review_tuple(&[LayerValue::new(Layer::User, json!({}))], &context())
            .unwrap();
        assert_eq!(empty.effective, json!({}));
        assert!(empty.sources.is_empty());

        let user = json!({"key":{"vault_ref":"user-key"}});
        let supplied = s
            .review_tuple(&[LayerValue::new(Layer::User, user.clone())], &context())
            .unwrap();
        assert_eq!(supplied.effective, user);
        assert_eq!(
            supplied.sources,
            BTreeMap::from([("/key".into(), Layer::User)])
        );
    }

    #[test]
    fn policy_contract_credential_defaults_are_refused() {
        let mut declaration = object(json!({"key":credential_field()}));
        declaration["$schema"] = json!("https://json-schema.org/draft/2020-12/schema");
        let mut direct = declaration.clone();
        direct["properties"]["key"]["default"] = json!({"vault_ref":"example"});
        let error = Schema::new(direct).unwrap_err();
        assert_eq!(error.code, RefusalCode::SchemaInvalid);
        assert_eq!(error.path, "/key");

        declaration["default"] = json!({"key":{"vault_ref":"example"}});
        assert_eq!(
            Schema::new(declaration).unwrap_err().code,
            RefusalCode::SchemaInvalid
        );
    }

    #[test]
    fn policy_contract_other_fields_still_need_a_default_or_required() {
        let mut name = field("string", Value::Null);
        name.as_object_mut().unwrap().remove("default");
        let mut declaration = object(json!({"name":name}));
        declaration["$schema"] = json!("https://json-schema.org/draft/2020-12/schema");
        let error = Schema::new(declaration).unwrap_err();
        assert_eq!(error.code, RefusalCode::SchemaInvalid);
        assert_eq!(error.path, "/name");
    }

    #[test]
    fn empty_objects_have_sources_only_while_effectively_empty() {
        let mut projects = object(json!({"sample": field("boolean", json!(false))}));
        projects["default"] = json!({});
        let entries = object(json!({"projects": projects}));
        let mut consumers = object(json!({}));
        consumers["patternProperties"] = json!({"^example/": entries});
        consumers["default"] = json!({"example/default": {"projects": {}}});
        let s = schema(json!({"consumers": consumers}));
        let context = context();

        let defaults = s.settings_defaults();
        assert_eq!(
            defaults.sources,
            BTreeMap::from([(
                "/consumers/example~1default/projects".into(),
                Layer::Default
            )])
        );
        assert!(schema(json!({})).settings_defaults().sources.is_empty());

        let user = LayerValue::new(
            Layer::User,
            json!({"consumers": {
                "example/user": {"projects": {}},
                "example/default": {"projects": {"sample": true}},
                "example/implicit": {}
            }}),
        );
        let workspace = LayerValue::new(
            Layer::Workspace,
            json!({"consumers": {"example/user": {"projects": {}}}}),
        );
        let project = LayerValue::new(
            Layer::Project,
            json!({"consumers": {"example/user": {"projects": {}}}}),
        );
        let layers = [user, workspace, project];
        for (index, layer) in [Layer::User, Layer::Workspace, Layer::Project]
            .into_iter()
            .enumerate()
        {
            let reviewed = s.review_tuple(&layers[..=index], &context).unwrap();
            assert_eq!(
                reviewed.effective,
                json!({"consumers": {
                    "example/default": {"projects": {"sample": true}},
                    "example/implicit": {"projects": {}},
                    "example/user": {"projects": {}}
                }})
            );
            let documents: Vec<_> = layers[..=index]
                .iter()
                .map(|layer| (layer.layer, &layer.value))
                .collect();
            assert_eq!(
                s.settings_sources(&reviewed.effective, &documents, reviewed.sources),
                BTreeMap::from([
                    (
                        "/consumers/example~1default/projects/sample".into(),
                        Layer::User
                    ),
                    (
                        "/consumers/example~1implicit/projects".into(),
                        Layer::Default
                    ),
                    ("/consumers/example~1user/projects".into(), layer),
                ])
            );
        }
    }

    #[test]
    fn empty_object_sources_do_not_change_union_refusals() {
        let mut disk_kind = field("string", json!("disk"));
        disk_kind["const"] = json!("disk");
        let mut memory_kind = field("string", json!("memory"));
        memory_kind["const"] = json!("memory");
        let mut disk = object(json!({
            "kind": disk_kind,
            "options": object(json!({"path": field("string", json!("a"))})),
        }));
        disk["required"] = json!(["kind"]);
        let mut memory = object(json!({"kind": memory_kind}));
        memory["required"] = json!(["kind"]);
        let s = schema(json!({"storage": {
            "oneOf": [disk, memory], "default": {"kind": "disk", "options": {}}
        }}));

        let switch = json!({"storage": {"kind": "memory"}});
        let reviewed = s
            .review_tuple(
                &layers(json!({"storage": {"options": {}}}), switch.clone()),
                &context(),
            )
            .unwrap();
        assert_eq!(reviewed.effective, switch);
        assert_eq!(
            reviewed.sources,
            BTreeMap::from([("/storage/kind".into(), Layer::Project)])
        );

        let refusal = s
            .review_tuple(
                &layers(json!({"storage": {"options": {"path": "b"}}}), switch),
                &context(),
            )
            .unwrap_err();
        assert_eq!(refusal.code, RefusalCode::ValueInvalid);
        assert_eq!(refusal.path, "/storage/kind");
    }

    #[test]
    fn policy_contract_merge_absent_empty_arrays_maps_null_and_unknown() {
        let mut array = field("array", json!([1, 2]));
        array["items"] = field("number", json!(0));
        let mut map = object(json!({}));
        map["patternProperties"] = json!({"^[a-z]+$":field("string",json!(""))});
        let s = schema(
            json!({"n":field("number",json!(4)),"on":field("boolean",json!(true)),"section":object(json!({"a":field("number",json!(1)),"b":field("number",json!(2))})),"v":array,"tags":map}),
        );
        let result = s
            .review_tuple(
                &layers(
                    json!({"tags":{"a":"x"}}),
                    json!({"on":false,"section":{"a":3},"v":[],"tags":{"b":"y"}}),
                ),
                &context(),
            )
            .unwrap();
        assert_eq!(
            result.effective,
            json!({"n":4,"on":false,"section":{"a":3,"b":2},"v":[],"tags":{"a":"x","b":"y"}})
        );
        assert_eq!(result.sources["/n"], Layer::Default);
        for invalid in [
            json!({"n":null}),
            json!({"unknown":1}),
            json!({"n":"4"}),
            json!({"tags":{"BAD":"x"}}),
        ] {
            assert!(s
                .validate_layer(Layer::Project, &invalid, &context())
                .is_err());
        }
    }

    #[test]
    fn policy_contract_first_layer_can_replace_a_union_default() {
        let mut auto_kind = field("string", json!("auto"));
        auto_kind["const"] = json!("auto");
        let mut tokens_kind = field("string", json!("tokens"));
        tokens_kind["const"] = json!("tokens");
        let mut auto = object(json!({
            "kind": auto_kind,
            "floor": field("integer", json!(1000)),
            "ceiling": field("integer", json!(6000))
        }));
        auto["required"] = json!(["kind"]);
        let mut tokens = object(json!({"kind":tokens_kind,"tokens":field("integer",json!(4000))}));
        tokens["required"] = json!(["kind", "tokens"]);
        let s = schema(json!({"protected_tokens":{
            "oneOf":[auto,tokens],
            "default":{"kind":"auto","floor":1000,"ceiling":6000}
        }}));

        let user = json!({"protected_tokens":{"kind":"tokens","tokens":8000}});
        let accepted = s
            .review_tuple(&[LayerValue::new(Layer::User, user.clone())], &context())
            .unwrap();
        assert_eq!(accepted.effective, user);
        assert_eq!(
            accepted.sources,
            BTreeMap::from([
                ("/protected_tokens/kind".into(), Layer::User),
                ("/protected_tokens/tokens".into(), Layer::User),
            ])
        );

        let refusal = s
            .review_tuple(
                &layers(user, json!({"protected_tokens":{"kind":"auto"}})),
                &context(),
            )
            .unwrap_err();
        assert_eq!(refusal.code, RefusalCode::ValueInvalid);
        assert_eq!(refusal.path, "/protected_tokens/kind");

        let partial = json!({"protected_tokens":{"kind":"auto","floor":1200}});
        let merged = s
            .review_tuple(&[LayerValue::new(Layer::User, partial)], &context())
            .unwrap();
        assert_eq!(
            merged.effective,
            json!({"protected_tokens":{"kind":"auto","floor":1200,"ceiling":6000}})
        );
        assert_eq!(merged.sources["/protected_tokens/floor"], Layer::User);
        assert_eq!(merged.sources["/protected_tokens/ceiling"], Layer::Default);
    }

    #[test]
    fn policy_contract_union_inheritance_and_complete_array_items() {
        let mut disk_kind = field("string", json!("disk"));
        disk_kind["const"] = json!("disk");
        let mut memory_kind = field("string", json!("memory"));
        memory_kind["const"] = json!("memory");
        let mut disk = object(json!({"kind":disk_kind,"path":field("string",json!("a"))}));
        disk["required"] = json!(["kind", "path"]);
        let mut memory = object(json!({"kind":memory_kind,"capacity":field("number",json!(1))}));
        memory["required"] = json!(["kind", "capacity"]);
        let union = json!({"oneOf":[disk,memory],"default":{"kind":"disk","path":"a"}});
        let s = schema(json!({"storage":union}));
        let result = s
            .review_tuple(
                &layers(json!({}), json!({"storage":{"path":"b"}})),
                &context(),
            )
            .unwrap();
        assert_eq!(
            result.effective,
            json!({"storage":{"kind":"disk","path":"b"}})
        );
        let refusal = s
            .review_tuple(
                &layers(
                    json!({"storage":{"path":"b"}}),
                    json!({"storage":{"kind":"memory","capacity":2}}),
                ),
                &context(),
            )
            .unwrap_err();
        assert_eq!(refusal.code, RefusalCode::ValueInvalid);
        assert_eq!(refusal.path, "/storage/kind");
        let mut item =
            object(json!({"id":field("string",json!("a")),"n":field("number",json!(1))}));
        item["required"] = json!(["id", "n"]);
        let mut list = field("array", json!([]));
        list["items"] = item;
        let s = schema(json!({"list":list}));
        assert!(s
            .validate_layer(Layer::Project, &json!({"list":[{"id":"a"}]}), &context())
            .is_err());
        assert!(s
            .validate_layer(
                Layer::Project,
                &json!({"list":[{"id":"a","n":1},{"id":"a","n":2}]}),
                &context()
            )
            .is_err());
    }
    #[test]
    fn policy_contract_references_narrowing_and_bad_schemas() {
        let mut root = object(json!({"n":{"$ref":"#/$defs/n","x-ck-layers":["user"]}}));
        root["$schema"] = json!("https://json-schema.org/draft/2020-12/schema");
        root["$defs"] = json!({"n":field("number",json!(5))});
        let s = Schema::new(root.clone()).unwrap();
        assert_eq!(
            s.validate_layer(Layer::Project, &json!({"n":6}), &context())
                .unwrap_err()
                .code,
            RefusalCode::LayerForbidden
        );
        root["properties"]["n"]["$ref"] = json!("https://example.invalid/schema");
        assert!(Schema::new(root.clone()).is_err());
        root["properties"]["n"]["$ref"] = json!("#/$defs/n");
        root["$defs"]["n"] = json!({"$ref":"#/$defs/n"});
        assert!(Schema::new(root).is_err());
        let mut boolean = field("boolean", json!(false));
        boolean["x-ck-bound"] = json!("raise_only");
        let mut root = object(json!({"on":boolean}));
        root["$schema"] = json!("https://json-schema.org/draft/2020-12/schema");
        assert!(Schema::new(root).is_err());
        let mut root = object(json!({"n":field("number",json!(5))}));
        root["$schema"] = json!("https://json-schema.org/draft/2020-12/schema");
        root["x-ck-layers"] = json!(["user"]);
        assert!(Schema::new(root).is_err());
    }

    #[test]
    fn policy_contract_optional_annotation_values_are_checked() {
        for (keyword, value) in [
            ("x-ck-action", json!("not an operation object")),
            ("x-ck-ordering", json!([false, false])),
            ("x-ck-ordering", json!([null, true])),
            ("x-ck-kind", json!("unknown")),
            ("x-ck-required", json!("yes")),
        ] {
            let mut n = field("number", json!(5));
            n[keyword] = value;
            let mut root = object(json!({"n":n}));
            root["$schema"] = json!("https://json-schema.org/draft/2020-12/schema");
            assert_eq!(
                Schema::new(root).unwrap_err().code,
                RefusalCode::SchemaInvalid,
                "{keyword}"
            );
        }
    }

    fn rule(s: &Schema, value: Value) -> Option<RefusalRule> {
        s.validate_layer(Layer::User, &value, &context())
            .unwrap_err()
            .rule
            .map(|rule| *rule)
    }

    fn bounded(kind: &str, default: Value, bounds: Value) -> Value {
        let mut node = field(kind, default);
        node.as_object_mut()
            .unwrap()
            .extend(bounds.as_object().unwrap().clone());
        node
    }

    #[test]
    fn refusal_rule_names_type_const_enum_and_numeric_bounds() {
        let s = schema(json!({
            "pct": bounded("integer", json!(50), json!({"minimum": 20, "maximum": 90})),
            "ratio": bounded("number", json!(0.5), json!({"exclusiveMinimum": 0, "exclusiveMaximum": 1.5})),
            "mode": bounded("string", json!("fast"), json!({"enum": ["fast", "slow"]})),
            "switch": bounded("string", json!("on"), json!({"const": "on"})),
            "step": bounded("number", json!(2), json!({"enum": [1, 2], "minimum": 1.5})),
        }));
        let number = |n: f64| serde_json::Number::from_f64(n).unwrap();
        assert_eq!(
            rule(&s, json!({"pct": 95})),
            Some(RefusalRule::Maximum {
                bound: 90.into(),
                exclusive: false
            })
        );
        assert_eq!(
            rule(&s, json!({"pct": 5})),
            Some(RefusalRule::Minimum {
                bound: 20.into(),
                exclusive: false
            })
        );
        let integer = Some(RefusalRule::Type {
            expected: vec!["integer".into()],
        });
        assert_eq!(rule(&s, json!({"pct": "x"})), integer);
        assert_eq!(rule(&s, json!({"pct": null})), integer);
        assert_eq!(
            rule(&s, json!({"ratio": 0})),
            Some(RefusalRule::Minimum {
                bound: 0.into(),
                exclusive: true
            })
        );
        assert_eq!(
            rule(&s, json!({"ratio": 1.5})),
            Some(RefusalRule::Maximum {
                bound: number(1.5),
                exclusive: true
            })
        );
        assert_eq!(
            rule(&s, json!({"mode": "warp"})),
            Some(RefusalRule::Enum {
                values: vec![json!("fast"), json!("slow")]
            })
        );
        assert_eq!(
            rule(&s, json!({"switch": "off"})),
            Some(RefusalRule::Const { value: json!("on") })
        );
        // Enum membership uses canonical JSON, where 1.0 is the value 1, so the
        // enum passes and the minimum is what fails. Plain JSON value equality
        // would wrongly blame the enum.
        assert_ne!(json!(1.0), json!(1));
        assert_eq!(
            rule(&s, json!({"step": 1.0})),
            Some(RefusalRule::Minimum {
                bound: number(1.5),
                exclusive: false
            })
        );
        assert_eq!(
            rule(&s, json!({"step": 3})),
            Some(RefusalRule::Enum {
                values: vec![json!(1), json!(2)]
            })
        );
    }

    #[test]
    fn refusal_rule_names_text_rules_and_closed_options() {
        let mut choice = field("string", json!("small"));
        choice["x-ck-options"] = json!({"source":{"module":"catalog","op":"list","params":{}},"items_pointer":"/items","value_pointer":"/id","label_pointer":"/label","depends_on":[],"closed":true});
        let s = schema(json!({
            "name": bounded("string", json!("ab"), json!({"minLength": 2, "maxLength": 4, "pattern": "^[a-z]+$"})),
            "choice": choice,
        }));
        assert_eq!(
            rule(&s, json!({"name": "a"})),
            Some(RefusalRule::MinLength { bound: 2 })
        );
        assert_eq!(
            rule(&s, json!({"name": "abcde"})),
            Some(RefusalRule::MaxLength { bound: 4 })
        );
        // "ab1" passes both lengths, so only the declared pattern refuses it.
        assert_eq!(
            rule(&s, json!({"name": "ab1"})),
            Some(RefusalRule::Pattern {
                pattern: "^[a-z]+$".into()
            })
        );
        assert_eq!(
            rule(&s, json!({"name": "{env:NAME}"})),
            Some(RefusalRule::Expansion)
        );
        assert_eq!(
            rule(&s, json!({"choice": "small"})),
            Some(RefusalRule::ClosedOption)
        );
    }

    #[test]
    fn refusal_rule_names_list_rules() {
        let mut tags = bounded(
            "array",
            json!(["a"]),
            json!({"minItems": 1, "maxItems": 2, "uniqueItems": true}),
        );
        tags["items"] = field("string", json!(""));
        let mut counts = bounded("array", json!([]), json!({"uniqueItems": true}));
        counts["items"] = field("number", json!(0));
        let mut entries = field("array", json!([]));
        entries["items"] = object(json!({"id": field("string", json!(""))}));
        let s = schema(json!({"tags": tags, "counts": counts, "entries": entries}));
        assert_eq!(
            rule(&s, json!({"tags": []})),
            Some(RefusalRule::MinItems { bound: 1 })
        );
        assert_eq!(
            rule(&s, json!({"tags": ["a", "b", "c"]})),
            Some(RefusalRule::MaxItems { bound: 2 })
        );
        assert_eq!(
            rule(&s, json!({"tags": ["a", "a"]})),
            Some(RefusalRule::UniqueItems)
        );
        // 1 and 1.0 are the same value under canonical JSON.
        assert_eq!(
            rule(&s, json!({"counts": [1, 1.0]})),
            Some(RefusalRule::UniqueItems)
        );
        assert_eq!(
            rule(&s, json!({"entries": [{"id": "x"}, {"id": "x"}]})),
            Some(RefusalRule::DuplicateId)
        );
        let refusal = s
            .validate_layer(Layer::User, &json!({"tags": [3]}), &context())
            .unwrap_err();
        assert_eq!(refusal.path, "/tags/0");
        assert_eq!(
            refusal.rule.as_deref(),
            Some(&RefusalRule::Type {
                expected: vec!["string".into()]
            })
        );
    }

    #[test]
    fn refusal_rule_names_object_variant_and_credential_rules() {
        let mut map = object(json!({}));
        map["patternProperties"] = json!({"^[a-z]+$": field("string", json!(""))});
        let mut disk_kind = field("string", json!("disk"));
        disk_kind["const"] = json!("disk");
        let mut memory_kind = field("string", json!("memory"));
        memory_kind["const"] = json!("memory");
        let mut disk = object(json!({"kind": disk_kind}));
        disk["required"] = json!(["kind"]);
        let mut memory = object(json!({"kind": memory_kind}));
        memory["required"] = json!(["kind"]);
        let mut name = field("string", Value::Null);
        name.as_object_mut().unwrap().remove("default");
        name["x-ck-required"] = json!(true);
        let s = schema(json!({
            "map": map,
            "key": credential_field(),
            "storage": {"oneOf": [disk, memory], "default": {"kind": "disk"}},
            "name": name,
        }));
        let refusal = s
            .validate_layer(Layer::User, &json!({"unknown": 1}), &context())
            .unwrap_err();
        assert_eq!(refusal.path, "/unknown");
        assert_eq!(refusal.rule.as_deref(), Some(&RefusalRule::Undeclared));
        assert_eq!(
            rule(&s, json!({"map": {"env": "HOME"}})),
            Some(RefusalRule::Reference)
        );
        assert_eq!(
            rule(&s, json!({"key": "literal secret"})),
            Some(RefusalRule::Credential)
        );
        assert_eq!(
            rule(&s, json!({"storage": {"kind": "tape"}})),
            Some(RefusalRule::Variant)
        );
        let missing = s
            .review_tuple(&[LayerValue::new(Layer::User, json!({}))], &context())
            .unwrap_err();
        assert_eq!(missing.path, "/name");
        assert_eq!(
            missing.rule.as_deref(),
            Some(&RefusalRule::Required { key: "name".into() })
        );
    }

    #[test]
    fn refusal_rule_stays_off_the_wire() {
        let s = schema(json!({"pct": bounded("integer", json!(50), json!({"maximum": 90}))}));
        let refusal = s
            .validate_layer(Layer::User, &json!({"pct": 95}), &context())
            .unwrap_err();
        assert!(refusal.rule.is_some());
        let wire = serde_json::to_value(&refusal).unwrap();
        assert_eq!(
            wire,
            json!({"code": "value_invalid", "path": "/pct", "project_id": "project-one"})
        );
        let read: Refusal = serde_json::from_value(wire).unwrap();
        assert_eq!(
            read,
            Refusal::new(
                RefusalCode::ValueInvalid,
                "/pct",
                Some("project-one".into())
            )
        );
    }
}
