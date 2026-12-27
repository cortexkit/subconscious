//! What it does to permissions when a module's older data comes back.

use std::{collections::BTreeMap, io::Read, path::Path};

use serde::Deserialize;

const COUNT_AGAIN: &str = "Permissions you removed since then may count again, and new ones may be gone. Look at Permissions.";
const ASKED_AGAIN: &str = "Questions you answered since then may be asked again. To take back a yes, remove it under Permissions.";

/// The module with the questions and answers.
const APPROVALS: &str = "cingulate";

/// The service's limit for the file with the manifests.
const MAX_BYTES: u64 = 16 * 1024 * 1024;

/// What the person has to know when the data of `modules` goes back. The caller's
/// text before it must say what "since then" means.
///
/// Of a module that `holders` doesn't know, this says that a permission may count
/// again.
pub(crate) fn sentences<'a>(
    modules: impl IntoIterator<Item = &'a str>,
    holders: &Holders,
) -> Vec<&'static str> {
    let (mut count_again, mut asked_again) = (false, false);
    for module in modules {
        asked_again |= module == APPROVALS;
        count_again |= module == APPROVALS || holders.0.get(module).copied().unwrap_or(true);
    }
    let mut said = Vec::new();
    said.extend(count_again.then_some(COUNT_AGAIN));
    said.extend(asked_again.then_some(ASKED_AGAIN));
    said
}

/// Which modules keep permissions, for each one that told the service about
/// itself.
#[derive(Clone, Default)]
pub(crate) struct Holders(BTreeMap<String, bool>);

/// The service keeps the modules' manifests in a file, so this also works while
/// it is stopped. No module is known if that file can't be read.
///
/// The names of capabilities are all that is read here. With the service's own
/// strict types, one field that this `ck` doesn't know would hide every module.
pub(crate) fn holders(root: &Path) -> Holders {
    let mut bytes = Vec::new();
    let read = subc_os::open_regular_nofollow(&root.join("run/catalog-manifests.json"))
        .ok()
        .and_then(|file| file.take(MAX_BYTES).read_to_end(&mut bytes).ok());
    let manifests: Manifests = read
        .and_then(|_| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    let known = manifests.modules.into_iter().filter_map(|(id, module)| {
        let declared = module.declaration?.manifest.capabilities;
        let holds = declared
            .is_some_and(|declared| declared.provides.iter().any(|name| is_of_a_holder(name)));
        Some((id, holds))
    });
    Holders(known.collect())
}

/// Such a module offers a list of its permissions, or takes one back when asked.
fn is_of_a_holder(capability: &str) -> bool {
    capability.starts_with("permissions/") || capability.starts_with("grant-")
}

#[derive(Default, Deserialize)]
struct Manifests {
    modules: BTreeMap<String, Module>,
}

#[derive(Deserialize)]
struct Module {
    declaration: Option<Declaration>,
}

#[derive(Deserialize)]
struct Declaration {
    manifest: Manifest,
}

#[derive(Deserialize)]
struct Manifest {
    capabilities: Option<Capabilities>,
}

#[derive(Deserialize)]
struct Capabilities {
    #[serde(default)]
    provides: Vec<String>,
}

/// Write the file of the service for modules that provide these capabilities.
#[cfg(test)]
pub(crate) fn write_manifests(root: &Path, modules: &[(&str, &[&str])]) {
    use subc_protocol::manifest::{CapabilityDeclarations, ModuleManifest};
    let modules: serde_json::Map<_, _> = modules
        .iter()
        .map(|(id, provides)| {
            let mut manifest = ModuleManifest::builder(*id, "1.0.0").build();
            manifest.capabilities = Some(CapabilityDeclarations {
                provides: provides.iter().map(ToString::to_string).collect(),
                requires: Vec::new(),
                must_never_reach: Vec::new(),
            });
            let record = serde_json::json!({
                "source": "registration", "sequence": 1,
                "declaration": {"manifest": manifest, "control_ops": []},
            });
            (id.to_string(), record)
        })
        .collect();
    std::fs::create_dir_all(root.join("run")).unwrap();
    std::fs::write(
        root.join("run/catalog-manifests.json"),
        serde_json::json!({"version": 1, "modules": modules}).to_string(),
    )
    .unwrap();
}
