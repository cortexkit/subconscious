//! Built-in names and settings capabilities of CortexKit modules.

pub(crate) const SERVICE_DISPLAY_NAME: &str = "CortexKit";
pub(crate) const GENERIC_MODULE_DISPLAY_NAME: &str = "a module";
pub(crate) const CORTEXKIT_PROGRAM_ADVICE: &str = "Run ck upgrade to put CortexKit's version back.";
/// What helps if this computer can't ask about a whole change of a project's or a
/// workspace's settings. No device gets a card for a change that no Fonso made.
/// The middle of a sentence, like the ones below.
pub const PROJECT_WITHOUT_A_QUESTION: &str = "make the change on the part's page in Alfonso with the project selected, change fewer settings at a time, or take it back with ck config revert";
/// The same for `subc.jsonc`, which `ck config revert` doesn't write and which
/// never gets a card.
pub(crate) const STARTUP_WITHOUT_A_QUESTION: &str = "change fewer settings at a time, change subc.jsonc back, or run ck config protect off, keep the change, and turn Settings protection on again in Alfonso";

pub(crate) fn program_approval_advice(id: &str) -> String {
    if display_name(id).is_some() {
        CORTEXKIT_PROGRAM_ADVICE.into()
    } else {
        format!("Approve it with ck config approve-program {id}.")
    }
}

/// Keep the daemon's display name for daemon-authored requests only. This
/// projection does not change module identifiers or registration authority.
pub(crate) fn presented_name<'a>(id: &'a str, name: Option<&'a str>) -> Option<&'a str> {
    match name {
        Some(name) if !reserved_name(name) => Some(name),
        _ if reserved_name(id) => Some(GENERIC_MODULE_DISPLAY_NAME),
        Some(_) => Some(id),
        None => None,
    }
}

fn reserved_name(name: &str) -> bool {
    // NFKC maps lunate sigma to ordinary sigma, which no longer looks like C.
    let lunate;
    let name = if name.contains(['Ϲ', 'ϲ']) {
        lunate = name.replace(['Ϲ', 'ϲ'], "c");
        lunate.as_str()
    } else {
        name
    };
    icu_normalizer::ComposingNormalizer::new_nfkc()
        .normalize(name)
        .chars()
        // Invisible characters (a soft hyphen in a display name, a zero-width
        // space in a module id) must not split the reserved word.
        .filter(|&c| !c.is_whitespace() && !default_ignorable(c))
        .flat_map(|c| {
            // Fold look-alikes of the letters in CortexKit, not arbitrary names.
            match c {
                'С' | 'с' => 'c',
                'Ο' | 'ο' | 'О' | 'о' => 'o',
                'Г' | 'г' => 'r',
                'Τ' | 'τ' | 'Т' | 'т' => 't',
                'Ε' | 'ε' | 'Е' | 'е' => 'e',
                'Χ' | 'χ' | 'Х' | 'х' => 'x',
                'Κ' | 'κ' | 'К' | 'к' => 'k',
                'Ι' | 'ι' | 'І' | 'і' | 'Ӏ' | 'ӏ' | 'ı' => 'i',
                _ => c,
            }
            .to_lowercase()
        })
        .eq("cortexkit".chars())
}

/// Unicode default-ignorable code points: rendered as nothing by most text views.
fn default_ignorable(c: char) -> bool {
    matches!(c as u32,
        0x00AD | 0x034F | 0x061C | 0x115F | 0x1160 | 0x17B4 | 0x17B5 | 0x180B..=0x180F
        | 0x200B..=0x200F | 0x202A..=0x202E | 0x2060..=0x206F | 0x3164 | 0xFE00..=0xFE0F
        | 0xFEFF | 0xFFA0 | 0xFFF0..=0xFFF8 | 0x1BCA0..=0x1BCA3 | 0x1D173..=0x1D17A
        | 0xE0000..=0xE0FFF)
}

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
    Module::new("entorhinal", "Fonsos and Projects", &[]),
    Module::new("fusiform", "Model Catalog", &[]),
    Module::new("inspect", "Process Inspector", &[]),
    Module::new("insula", "Usage Limits", &[]),
    Module::new("magic-context", "Context and Memory Manager", &[]),
    Module::new("mcp-stdio-adapter", "Local MCP Servers", &[]),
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

/// The parts that the service starts first, in this order. It reads every program
/// completely before it starts it, one after the other, which takes seconds for each on
/// a slow disk. First come those that the others wait for, then what a chat needs.
const FIRST_STARTS: &[&str] = &[
    "claustrum",
    "nats-server",
    "ckbus",
    "entorhinal",
    "prefrontal",
    "striatum",
    "astrocyte",
    "broca",
    "thalamus-harness",
    "magic-context",
    "aft",
    "occipital",
    "cingulate",
    "callosum",
];

/// Sorts what the service starts. Modules without a place in [`FIRST_STARTS`] keep
/// their order and come last.
pub(crate) fn sort_starts<T>(modules: &mut [T], id: impl Fn(&T) -> &str) {
    modules.sort_by_key(|module| {
        let id = id(module);
        FIRST_STARTS
            .iter()
            .position(|first| *first == id)
            .unwrap_or(FIRST_STARTS.len())
    });
}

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
    fn what_others_wait_for_starts_first() {
        // Every name in the list is one of a real module.
        assert!(FIRST_STARTS.iter().all(|id| display_name(id).is_some()));
        let mut starts = [
            "aft",
            "basal",
            "claustrum",
            "my-weather",
            "prefrontal",
            "ckbus",
        ];
        sort_starts(&mut starts, |id| id);
        assert_eq!(
            starts,
            [
                "claustrum",
                "ckbus",
                "prefrontal",
                "aft",
                "basal",
                "my-weather"
            ]
        );
    }

    #[test]
    fn service_review_reserves_the_daemon_display_name_after_folding() {
        for name in [
            "CortexKit",
            "  cORtEX kIT  ",
            "ＣｏｒｔｅｘＫｉｔ",
            "СοrтеΧКіт",
            "ϹοrτεΧΚιτ",
            "Cortex\u{200B}Kit",
            "Cor\u{00AD}texKit",
        ] {
            assert_eq!(presented_name("example", Some(name)), Some("example"));
            assert_eq!(
                presented_name(name, Some(name)),
                Some(GENERIC_MODULE_DISPLAY_NAME)
            );
        }
        assert_eq!(
            presented_name("CortexKit", None),
            Some(GENERIC_MODULE_DISPLAY_NAME)
        );
        assert_eq!(
            presented_name("example", Some("CortexKit Tools")),
            Some("CortexKit Tools")
        );
        assert!(MODULES.iter().all(|module| !reserved_name(module.name)));
    }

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
