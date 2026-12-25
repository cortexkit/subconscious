//! Setup only adds what is missing. An installed vault or service that is too
//! old for that has to be updated first, as `ck upgrade` does it. This decides
//! when that is so, and what setup will find afterwards.

use std::collections::BTreeSet;

use serde_json::Value;

use super::{
    local_mcp,
    model::{Component, ComponentState, CoreVersion, SetupObserved, SetupRequest},
    planner::{parts_too_old, plan_setup},
    presentation::{part_name, SetupEvent, SetupPart},
};

/// An update that has to come before setup can do what it was asked to do.
#[derive(Clone, Debug)]
pub struct UpdateFirst {
    too_old: BTreeSet<Component>,
    what: Versions,
    after: SetupObserved,
}

/// What the sentence about the update names.
#[derive(Clone, Debug)]
enum Versions {
    Core { from: String, to: String },
    Vault { from: String, to: String },
    Unknown,
}

impl UpdateFirst {
    /// `None` when nothing that setup installed is too old for `request`, and
    /// when an update alone wouldn't let setup go on. Then the plan itself says
    /// what is in the way.
    pub fn needed(observed: &SetupObserved, request: &SetupRequest) -> Option<Self> {
        let too_old = parts_too_old(observed, request);
        if too_old.is_empty() {
            return None;
        }
        let after = after_update(observed);
        if !parts_too_old(&after, request).is_empty()
            || !plan_setup(&after, request).is_authorized()
        {
            return None;
        }
        Some(Self {
            what: Versions::of(observed),
            too_old,
            after,
        })
    }

    /// What setup finds once everything that is installed has the version of the
    /// release list, as far as that can be told in advance.
    pub fn after(&self) -> &SetupObserved {
        &self.after
    }

    /// Whether an update of the parts in `rows`, the rows of its review, is the
    /// one that setup needs. The update can hold a part back.
    pub fn is_done_by(&self, rows: &[Value]) -> bool {
        self.too_old
            .iter()
            .all(|part| rows.iter().any(|row| row["component"] == part.label()))
    }

    /// `preview` for a run that changes nothing.
    pub fn sentence(&self, preview: bool) -> String {
        let updates = if preview {
            "Setup would update"
        } else {
            "Setup updates"
        };
        let goes_on = if preview { "go on" } else { "goes on" };
        match &self.what {
            Versions::Core { from, to } => format!(
                "This computer has CortexKit {from}. {updates} it to {to} first, then {goes_on}."
            ),
            Versions::Vault { from, to } => format!(
                "The Credential Vault on this computer has version {from}. {updates} it to {to} first, then {goes_on}."
            ),
            Versions::Unknown => format!(
                "A part of CortexKit on this computer is older than setup needs. {updates} CortexKit first, then {goes_on}."
            ),
        }
    }

    /// Put the rows of the update's review into setup's own plan, so that the
    /// person sees everything that this run changes at once.
    pub fn add_to_plan(plan: &mut SetupEvent, rows: &[Value]) {
        let SetupEvent::Started {
            parts,
            total_download_bytes,
            ..
        } = plan
        else {
            return;
        };
        for row in rows {
            let Some(component) = row["component"].as_str().and_then(row_component) else {
                continue;
            };
            let bytes = row["download_bytes"].as_u64().unwrap_or(0);
            *total_download_bytes += bytes;
            let at = parts
                .iter()
                .position(|part| part.component >= component)
                .unwrap_or(parts.len());
            if parts.get(at).is_none_or(|part| part.component != component) {
                parts.insert(
                    at,
                    SetupPart {
                        component,
                        name: part_name(component),
                        planned: String::new(),
                        download_bytes: 0,
                        limit: None,
                        action: "keep",
                        version: None,
                        from_version: None,
                    },
                );
            }
            let part = &mut parts[at];
            part.download_bytes += bytes;
            // The programs for local MCP servers have versions of their own.
            if row["component"] != component.label() {
                if part.action != "update" {
                    part.action = "update";
                    part.planned = "would update".into();
                }
                continue;
            }
            let version = |key: &str| row[key].as_str().map(str::to_owned);
            (part.from_version, part.version) = (version("from_version"), version("version"));
            part.action = "update";
            part.planned = match (&part.from_version, &part.version) {
                (Some(from), Some(to)) if from != to => format!("would update {from} → {to}"),
                _ => "would update".into(),
            };
        }
    }
}

/// The part of setup's plan that stands for the row `id` of an update. Setup
/// shows the programs for local MCP servers with Service Connections.
#[doc(hidden)]
pub fn row_component(id: &str) -> Option<Component> {
    if id == local_mcp::MODULE {
        return Some(Component::Plexus);
    }
    Component::ALL
        .into_iter()
        .find(|component| component.label() == id)
}

impl Versions {
    fn of(observed: &SetupObserved) -> Self {
        let core = observed
            .installed_core_version
            .as_ref()
            .zip(observed.available_core_version.as_ref());
        let release = |text| CoreVersion::from_release(text).ok();
        if let Some((from, to)) = core
            .filter(|(from, to)| matches!((release(from), release(to)), (Some(from), Some(to)) if from < to))
        {
            return Self::Core {
                from: from.clone(),
                to: to.clone(),
            };
        }
        match (observed.owned_auth_version, &observed.claustrum_release) {
            (Some(Ok(from)), Some((_, Some(to)))) => Self::Vault {
                from: from.to_string(),
                to: to.to_string(),
            },
            _ => Self::Unknown,
        }
    }
}

fn after_update(observed: &SetupObserved) -> SetupObserved {
    let mut after = observed.clone();
    after.installed_core_version = observed.available_core_version.clone();
    if observed.owned_auth_version.is_some() {
        after.owned_auth_version = observed
            .claustrum_release
            .as_ref()
            .map(|(_, version)| version.ok_or(()));
    }
    // An update also places the programs that a newer release added to a part.
    for (component, partial) in std::mem::take(&mut after.partial_installs) {
        after.components.insert(component, partial.module_state);
    }
    for (component, version) in &observed.release_versions {
        if let Some(installed) = after.installed_versions.get_mut(component) {
            version.clone_into(installed);
        }
    }
    if after.component_state(Component::Plexus) != ComponentState::Missing
        && after.local_mcp == local_mcp::Status::Due
    {
        after.local_mcp = local_mcp::Status::Current;
    }
    after
}

#[cfg(test)]
mod tests;
