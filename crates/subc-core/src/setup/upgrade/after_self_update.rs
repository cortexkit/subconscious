use std::{collections::BTreeSet, path::Path};

use semver::Version;
use serde_json::Value;

use super::{
    components::OWNED_BINARY_KINDS, inventory::Inventory, upgrade::load_current_inventory,
    Component, SignedIndex, UpgradeExecutionReport,
};

/// A newer ck may know how to update components that this one cannot plan.
pub fn updates_left_for_next_ck(
    report: &UpgradeExecutionReport,
    index: &SignedIndex,
) -> Vec<String> {
    if !report
        .evidence
        .iter()
        .any(|step| step.target.is_self_replacing() && step.stage == "destination-replacement")
    {
        return Vec::new();
    }
    load_current_inventory()
        .map(|inventory| remaining(&inventory, index))
        .unwrap_or_default()
}

fn remaining(inventory: &Inventory, index: &SignedIndex) -> Vec<String> {
    let names = serde_json::from_slice::<Value>(&index.bytes).unwrap_or_default();
    let mut left = BTreeSet::new();
    for row in inventory.mutations() {
        let Some((id, kind, path, installed)) = (|| {
            Some((
                row["component"].as_str()?,
                row["kind"].as_str()?,
                Path::new(row["path"].as_str()?),
                Version::parse(row["version"].as_str()?).ok()?,
            ))
        })() else {
            continue;
        };
        if Component::ALL.into_iter().any(|part| part.label() == id)
            || !OWNED_BINARY_KINDS.contains(&kind)
            || !path.is_file()
        {
            continue;
        }
        let Some(listed) = index.components.get(id).and_then(|component| {
            component
                .version
                .as_deref()
                .and_then(|version| Version::parse(version).ok())
        }) else {
            continue;
        };
        if listed.cmp_precedence(&installed).is_gt() {
            left.insert(id);
        }
    }
    left.into_iter()
        .map(|id| {
            let name = names["components"][id]["display_name"]
                .as_str()
                .map(|name| crate::setup::presentation::plain(name, 100))
                .filter(|name| !name.trim().is_empty())
                .unwrap_or_else(|| crate::setup::presentation::plain(id, 100));
            format!("Run ck upgrade again: {name} has a newer version, too.")
        })
        .collect()
}
