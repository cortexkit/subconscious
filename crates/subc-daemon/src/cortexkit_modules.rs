//! Built-in names and settings capabilities of CortexKit modules.

struct Module {
    id: &'static str,
    name: &'static str,
    provides: &'static [&'static str],
}

impl Module {
    const fn new(id: &'static str, name: &'static str, provides: &'static [&'static str]) -> Self {
        Self { id, name, provides }
    }
}

const MODULES: &[Module] = &[
    Module::new("aft", "Agent Foundational Toolkit", &[]),
    Module::new("astrocyte", "Spending Tracker", &[]),
    Module::new("basal", "Automations", &[]),
    Module::new("broca", "Model Runner", &[]),
    Module::new("callosum", "Connected Devices", &["connected-devices/v1"]),
    Module::new("cerebellum", "Browser and Computer Use", &[]),
    Module::new("cingulate", "Approvals", &[]),
    Module::new("ckbus", "Message Bus", &["message-bus/v1"]),
    Module::new("claustrum", "Credential Vault", &[]),
    Module::new("colliculus", "Voice and Media", &[]),
    Module::new("engram", "Backup and Restore", &["backup/v1"]),
    Module::new("entorhinal", "Agents and Projects", &[]),
    Module::new("fusiform", "Model Catalog", &[]),
    Module::new("inspect", "Process Inspector", &[]),
    Module::new("insula", "Usage Limits", &[]),
    Module::new("magic-context", "Context and Memory Manager", &[]),
    Module::new("motor", "Remote Builds", &[]),
    Module::new("nats-hub", "Message Bus Hub", &[]),
    Module::new("nats-server", "Message Bus Server", &[]),
    Module::new("occipital", "Chat Views", &[]),
    Module::new("plexus", "Service Connections", &["web-search/v1"]),
    Module::new("prefrontal", "Agent Coordination", &[]),
    Module::new("striatum", "AI Model Routing", &[]),
    Module::new("subc-mcp", "MCP Gateway", &[]),
    Module::new("synapse", "Local AI Engine", &[]),
    Module::new("thalamus-harness", "Third-Party Harnesses", &[]),
    Module::new("wernicke", "Chat Bots", &[]),
];

/// A built-in display name, independent of whether the module is installed.
pub const fn display_name(id: &str) -> Option<&'static str> {
    let mut i = 0;
    while i < MODULES.len() {
        let module = &MODULES[i];
        if same_id(module.id.as_bytes(), id.as_bytes()) {
            return Some(module.name);
        }
        i += 1;
    }
    None
}

// Setup also looks up names in const functions, where string equality isn't available.
const fn same_id(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut i = 0;
    while i < left.len() {
        if left[i] != right[i] {
            return false;
        }
        i += 1;
    }
    true
}

pub(crate) fn providers_for(
    unmet: &[String],
) -> impl Iterator<Item = (&'static str, &'static str)> + '_ {
    MODULES
        .iter()
        .filter(move |module| {
            unmet
                .iter()
                .any(|cap| module.provides.contains(&cap.as_str()))
        })
        .map(|module| (module.id, module.name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn looks_up_built_in_module_names_and_settings_capabilities() {
        for (capability, id, name) in [
            ("backup/v1", "engram", "Backup and Restore"),
            ("connected-devices/v1", "callosum", "Connected Devices"),
            ("message-bus/v1", "ckbus", "Message Bus"),
            ("web-search/v1", "plexus", "Service Connections"),
        ] {
            assert_eq!(display_name(id), Some(name));
            assert_eq!(
                providers_for(&[capability.to_owned()]).collect::<Vec<_>>(),
                [(id, name)]
            );
        }
        assert_eq!(display_name("motor"), Some("Remote Builds"));
        assert_eq!(display_name("other"), None);
        assert_eq!(providers_for(&["message-bus/v2".into()]).next(), None);
    }
}
