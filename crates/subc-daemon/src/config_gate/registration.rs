//! Channel support is approved configuration, not a fact inferred from HELLO.

use super::{GateError, GateSnapshot, InputKey, Result};
use subc_config::RecordedValue;

pub(super) fn declaration(snapshot: &GateSnapshot, module: &str) -> &'static str {
    let entry = snapshot
        .inputs
        .get(&InputKey::Entry(module.into()))
        .and_then(|input| match &input.value {
            RecordedValue::Value { value } => Some(value),
            _ => None,
        });
    if entry
        .and_then(|entry| entry.get("protocol"))
        .and_then(|value| value.as_str())
        == Some("none")
    {
        "not_applicable"
    } else if entry
        .and_then(|entry| entry.get("registration_channel"))
        .and_then(|value| value.as_bool())
        == Some(true)
    {
        "declared"
    } else {
        "undeclared"
    }
}

pub(super) fn require_channel_declaration(snapshot: &GateSnapshot, module: &str) -> Result<()> {
    if declaration(snapshot, module) == "undeclared" {
        return Err(GateError::new(
            subc_control::REGISTRATION_CHANNEL_UNSUPPORTED,
            format!("{module}: approved module entry lacks registration_channel: true"),
        ));
    }
    Ok(())
}

pub(super) fn check_stamp(snapshot: &GateSnapshot) -> Result<()> {
    let unsupported: Vec<_> = snapshot
        .inputs
        .iter()
        .filter_map(|(key, input)| {
            let InputKey::Entry(module) = key else {
                return None;
            };
            let RecordedValue::Value { value } = &input.value else {
                return None;
            };
            (value.get("enabled").and_then(|value| value.as_bool()) != Some(false)
                && declaration(snapshot, module) == "undeclared")
                .then_some(module.as_str())
        })
        .collect();
    if !unsupported.is_empty() {
        return Err(GateError::new(
            subc_control::REGISTRATION_CHANNEL_UNSUPPORTED,
            unsupported_in_words(&unsupported),
        ));
    }
    Ok(())
}

/// For the person: `ck` and Alfonso show it as it is. An update adds the line for
/// CortexKit's own modules, so an entry without it was written by hand or is old. The
/// person can only write the line for modules that they added themselves.
fn unsupported_in_words(modules: &[&str]) -> String {
    let (ours, theirs): (Vec<&str>, Vec<&str>) = modules
        .iter()
        .copied()
        .partition(|module| crate::cortexkit_modules::display_name(module).is_some());
    let mut sentences = Vec::new();
    if !ours.is_empty() {
        let names = ours
            .iter()
            .filter_map(|module| crate::cortexkit_modules::display_name(module))
            .collect::<Vec<_>>()
            .join(", ");
        let what = match ours.as_slice() {
            [_] => "needs newer lines",
            _ => "need newer lines",
        };
        sentences.push(format!(
            "{names} {what} in CortexKit's settings before Settings protection can go on. ck upgrade writes them. Run it, then try again."
        ));
    }
    if !theirs.is_empty() {
        let names = theirs.join(", ");
        let (entry, line, them) = match theirs.as_slice() {
            [_] => ("its entry in subc.jsonc has no line", "line", "it"),
            _ => ("their entries in subc.jsonc have no line", "lines", "them"),
        };
        let stop = theirs
            .iter()
            .map(|module| format!("ck module stop {module}"))
            .collect::<Vec<_>>()
            .join(", ");
        sentences.push(format!(
            "{names} can't start with Settings protection on: {entry} \"registration_channel\": true. Add the {line} if the module supports it, or switch {them} off: {stop}."
        ));
    }
    sentences.join(" ")
}

#[cfg(test)]
#[test]
fn a_refused_switch_names_our_parts_for_people_and_sends_nobody_into_the_file_for_them() {
    let ours = unsupported_in_words(&["broca", "ckbus"]);
    assert_eq!(
        ours,
        "Model Runner, Message Bus need newer lines in CortexKit's settings before Settings protection can go on. ck upgrade writes them. Run it, then try again."
    );
    let mixed = unsupported_in_words(&["broca", "my-weather"]);
    assert!(
        mixed.starts_with("Model Runner needs newer lines"),
        "{mixed}"
    );
    assert!(
        mixed.ends_with("switch it off: ck module stop my-weather."),
        "{mixed}"
    );
    assert!(!mixed.contains("stop broca"), "{mixed}");
}
