//! The modules' names for a person, for the texts of a plan's view.

use std::collections::{BTreeMap, BTreeSet};

use crate::config_gate::runtime::PreparedPlan;
use crate::cortexkit_modules::{display_name, presented_name};
use crate::registry::CatalogModule;

use super::ControlHandler;

impl ControlHandler {
    /// A name for every module whose settings `plan` can change.
    pub(super) fn plan_module_names(&self, plan: &PreparedPlan) -> BTreeMap<String, String> {
        let modules: BTreeSet<&str> = plan
            .candidate
            .modules
            .keys()
            .map(String::as_str)
            .chain(
                plan.project_reviews()
                    .map(|(tuple, _)| tuple.module.as_str()),
            )
            .collect();
        modules
            .into_iter()
            .filter_map(|module| Some((module.to_owned(), self.declared_name(module)?)))
            .collect()
    }

    /// The name that a running or installed module declares, as in the catalog,
    /// or our own name for a CortexKit module that declares none.
    fn declared_name(&self, module: &str) -> Option<String> {
        let declared = match self.registry.catalog_module(module).ok().flatten() {
            Some(CatalogModule::Live { registration, .. }) => registration.manifest.display_name,
            Some(CatalogModule::Installed(_, _, Some(declaration))) => {
                declaration.manifest.display_name
            }
            _ => None,
        };
        let name = declared.as_deref().or_else(|| display_name(module));
        presented_name(module, name).map(str::to_owned)
    }
}

#[cfg(all(test, unix))]
#[path = "plan_texts_tests.rs"]
mod tests;
