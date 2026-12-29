//! Assembling a module's fleet layer from held rows, and adding it to views.

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use serde_json::{Map, Value};
use subc_config::{CarriedSettings, Layer, LayerValue, Schema, ValidationContext};
use subc_protocol::config::{ConfigDeclareRequest, ConfigLayer, ConfigLayerSnapshot, ConfigView};

use super::subject;
use crate::config_gate::{GateError, Result};
use crate::config_store::{ConfigStore, FleetSettings};

/// One applying value: the module, its marked pointer and the value.
#[derive(Clone, Debug, PartialEq)]
struct Entry {
    module: String,
    pointer: String,
    value: Value,
}

/// What the store adds to a module's settings files, shared with the capturer
/// so every captured view has it: the applying fleet values, under the user
/// layer, and the values that an update keeps from before. It is refreshed
/// from the store whenever the store's revision moves.
#[derive(Clone, Default)]
pub struct FleetLayers(Arc<RwLock<Cache>>);

#[derive(Default)]
struct Cache {
    revision: Option<u64>,
    entries: Vec<Entry>,
    carried: Carried,
}

/// By module, with the approved declaration that the values belong to.
pub(crate) type Carried = Arc<BTreeMap<String, (ConfigDeclareRequest, CarriedSettings)>>;

impl FleetLayers {
    /// Re-read the rows when the store published since the last refresh.
    pub(crate) fn refresh(&self, store: &ConfigStore) {
        let revision = store.loaded_status().revision;
        if self
            .0
            .read()
            .is_ok_and(|cache| cache.revision == Some(revision))
        {
            return;
        }
        let entries = entries(store.loaded_fleet_settings());
        let carried = Arc::new(crate::config_gate::runtime::carried_settings(store));
        if let Ok(mut cache) = self.0.write() {
            *cache = Cache {
                revision: Some(revision),
                entries,
                carried,
            };
        }
    }

    pub(crate) fn carried(&self) -> Carried {
        self.0
            .read()
            .map(|cache| cache.carried.clone())
            .unwrap_or_default()
    }

    /// `schema`, which `declaration` declares, with what an update of `module`
    /// keeps from before it.
    pub(crate) fn carrying(
        &self,
        module: &str,
        declaration: &ConfigDeclareRequest,
        schema: Schema,
    ) -> Schema {
        match self.carried().get(module) {
            Some((approved, carried)) if approved == declaration => {
                schema.carrying(carried).unwrap_or(schema)
            }
            _ => schema,
        }
    }

    /// The module's fleet document under `schema`, or `None` when no value applies.
    pub(crate) fn document(&self, module: &str, schema: &Schema) -> Option<Value> {
        let cache = self.0.read().ok()?;
        assemble(
            cache
                .entries
                .iter()
                .filter(|entry| entry.module == module)
                .map(|entry| (entry.pointer.as_str(), &entry.value)),
            module,
            schema,
        )
    }
}

fn entries(rows: Option<&FleetSettings>) -> Vec<Entry> {
    rows.into_iter()
        .flat_map(|rows| rows.rows.values())
        .filter(|row| row.applies())
        .filter_map(|row| {
            Some(Entry {
                module: row.module_id.clone(),
                pointer: row.pointer.clone(),
                value: row.value.clone()?,
            })
        })
        .collect()
}

/// Merge the values that still pass under `schema` into one fleet document.
/// A value whose pointer the schema no longer marks, or that no longer
/// validates, is left out rather than failing the module's whole view.
pub(crate) fn assemble<'a>(
    values: impl Iterator<Item = (&'a str, &'a Value)>,
    module: &str,
    schema: &Schema,
) -> Option<Value> {
    if !subject::schema_has_marks(schema.normalized()) {
        return None;
    }
    let mut document = Value::Object(Map::new());
    let mut any = false;
    for (pointer, value) in values {
        let set = super::subject::FleetValue::Set(value.clone());
        if super::decide::own_refusal(module, schema, pointer, &set).is_some() {
            continue;
        }
        let Some(keys) = subject::pointer_keys(pointer) else {
            continue;
        };
        subject::insert(&mut document, &keys, value.clone());
        any = true;
    }
    any.then(|| subject::sorted(&document))
}

/// The applying documents of `rows` for one module.
pub(crate) fn module_document(
    rows: Option<&FleetSettings>,
    module: &str,
    schema: &Schema,
) -> Option<Value> {
    let rows = rows?;
    assemble(
        rows.module_rows(module)
            .filter_map(|row| Some((row.pointer.as_str(), row.value.as_ref()?))),
        module,
        schema,
    )
}

/// The view snapshot of a fleet document: no path, canonical bytes.
pub(crate) fn snapshot(module: &str, document: &Value) -> Result<ConfigLayerSnapshot> {
    let bytes = serde_json::to_vec(&subject::sorted(document)).map_err(GateError::invalid)?;
    let mut layer = ConfigLayerSnapshot::file(module, ConfigLayer::Fleet, "", Some(bytes));
    layer.path = None;
    Ok(layer)
}

/// The fleet layer value at the bottom of an input list, when there is one.
pub(crate) fn input(document: Option<&Value>) -> Option<LayerValue> {
    document.map(|document| LayerValue::new(Layer::Fleet, document.clone()))
}

/// The user layer of a view, wherever the fleet layer put it.
pub(crate) fn user_layer(view: &ConfigView) -> Option<&ConfigLayerSnapshot> {
    view.layers
        .iter()
        .find(|layer| layer.layer == ConfigLayer::User)
}

/// Replace the fleet layer of a user view (`[fleet?, user]`) and review it again.
pub(crate) fn rebuild_user_view(
    module: &str,
    schema: &Schema,
    view: &ConfigView,
    fleet: Option<&Value>,
) -> Result<ConfigView> {
    let user = user_layer(view)
        .and_then(|layer| layer.bytes.as_deref())
        .map(crate::config_gate::capture::parse_layer)
        .transpose()?;
    let mut inputs: Vec<_> = input(fleet).into_iter().collect();
    let context = ValidationContext::new(module, None);
    let refused = |refusal: subc_config::Refusal| {
        GateError::new(
            crate::config_gate::capture::refusal_code(refusal.code),
            format!("{module}: fleet settings no longer fit: {}", refusal.path),
        )
    };
    if let Some(user) = user {
        let fit = schema
            .fit_local_file(Layer::User, Some(module), &inputs, &user, &context)
            .map_err(|error| refused(error.refusal))?;
        inputs.push(LayerValue::new(Layer::User, fit.document));
    }
    let reviewed = schema.review_tuple(&inputs, &context).map_err(refused)?;
    let mut rebuilt = view.clone();
    rebuilt.effective = reviewed.effective;
    rebuilt.sources = reviewed.sources;
    rebuilt.layers = with_fleet(module, &view.layers, fleet, view.project_id.as_deref())?;
    Ok(rebuilt)
}

/// `layers` with its fleet layer replaced by `fleet`, kept at the bottom.
pub(crate) fn with_fleet(
    module: &str,
    layers: &[ConfigLayerSnapshot],
    fleet: Option<&Value>,
    project: Option<&str>,
) -> Result<Vec<ConfigLayerSnapshot>> {
    let mut out = Vec::with_capacity(layers.len() + 1);
    if let Some(document) = fleet {
        let mut layer = snapshot(module, document)?;
        layer.project_id = project.map(str::to_owned);
        out.push(layer);
    }
    out.extend(
        layers
            .iter()
            .filter(|layer| layer.layer != ConfigLayer::Fleet)
            .cloned(),
    );
    Ok(out)
}

/// The fleet document a view carries, if any.
pub(crate) fn view_document(view: &ConfigView) -> Option<Value> {
    let bytes = view
        .layers
        .iter()
        .find(|layer| layer.layer == ConfigLayer::Fleet)?
        .bytes
        .as_deref()?;
    serde_json::from_slice(bytes).ok()
}
