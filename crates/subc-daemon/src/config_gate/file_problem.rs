//! What a person reads about a settings file that CortexKit doesn't use. `ck`
//! and the service take the sentence from here, so it's the same everywhere.

use std::path::{Path, PathBuf};

use subc_control::config::ConfigFileError;

use super::{daemon_settings::DAEMON_SETTINGS_MODULE, standard};
use crate::privileged_prompt::{home_folders, path_from_home};

/// The end of an error's message when the refused value holds `{env:` or
/// `{file:`. The value itself is never in the message.
pub(super) const NOT_FILLED_IN: &str = "{env:…} and {file:…} aren't filled in";

/// The module's name for a person.
pub fn module_name(module: &str) -> &str {
    if module == DAEMON_SETTINGS_MODULE {
        return crate::cortexkit_modules::SERVICE_DISPLAY_NAME;
    }
    standard::plain_name(module)
}

/// Which setting CortexKit doesn't accept in which file, or why it can't read
/// the file, as a finished sentence.
pub fn settings_file_problem(module: &str, error: &ConfigFileError) -> String {
    sentence(module, error, home_folders())
}

fn sentence(module: &str, error: &ConfigFileError, homes: &[PathBuf]) -> String {
    let file = match &error.path {
        Some(path) => path_from_home(Path::new(path), homes)
            .to_string_lossy()
            .into_owned(),
        None => format!("the settings file of {}", module_name(module)),
    };
    let pointer = error.pointer.as_deref().unwrap_or_default();
    // The message can start with what the sentence names already.
    let mut why = error.message.as_str();
    for known in [module, error.path.as_deref().unwrap_or_default(), pointer] {
        why = without_start(why, known);
    }
    let why = why.trim().trim_end_matches('.');
    let mut text = if pointer.is_empty() {
        format!("CortexKit can't read {file}")
    } else {
        format!("CortexKit doesn't accept `{}` in {file}", setting(pointer))
    };
    if why == NOT_FILLED_IN {
        text.push_str(", because it doesn't fill in {env:…} or {file:…}");
    } else if !why.is_empty() {
        text.push_str(": ");
        text.push_str(why);
    }
    text.push('.');
    text
}

fn without_start<'a>(text: &'a str, start: &str) -> &'a str {
    match text.strip_prefix(start) {
        Some(rest) if !start.is_empty() && (rest.is_empty() || rest.starts_with([':', ' '])) => {
            rest.trim_start_matches(':').trim_start()
        }
        _ => text,
    }
}

/// `/semantic/api_key` as `semantic.api_key`.
fn setting(pointer: &str) -> String {
    pointer
        .trim_start_matches('/')
        .split('/')
        .map(|name| name.replace("~1", "/").replace("~0", "~"))
        .collect::<Vec<_>>()
        .join(".")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn said(message: &str, pointer: Option<&str>) -> String {
        let home = std::env::temp_dir();
        let path = home.join("config").join("aft.jsonc");
        let mut error = ConfigFileError::new(
            "value_invalid",
            message.replace("FILE", &path.to_string_lossy()),
        );
        error.path = Some(path.to_string_lossy().into_owned());
        error.pointer = pointer.map(str::to_owned);
        sentence("aft", &error, &[home]).replace('\\', "/")
    }

    #[test]
    fn a_refused_setting_is_named_with_its_file_below_the_home_folder() {
        assert_eq!(
            said("aft: /format_on_edits", Some("/format_on_edits")),
            "CortexKit doesn't accept `format_on_edits` in ~/config/aft.jsonc."
        );
        assert_eq!(
            said("aft: /a~1b/~0c", Some("/a~1b/~0c")),
            "CortexKit doesn't accept `a/b.~c` in ~/config/aft.jsonc."
        );
        // A reason that the message has beside the place isn't lost.
        assert_eq!(
            said("aft: /port must be above 1.", Some("/port")),
            "CortexKit doesn't accept `port` in ~/config/aft.jsonc: must be above 1."
        );
    }

    #[test]
    fn a_reference_that_isnt_filled_in_is_the_reason() {
        let message = format!("aft: /semantic/api_key: {NOT_FILLED_IN}");
        assert_eq!(
            said(&message, Some("/semantic/api_key")),
            "CortexKit doesn't accept `semantic.api_key` in ~/config/aft.jsonc, because it doesn't fill in {env:…} or {file:…}."
        );
    }

    #[test]
    fn a_file_without_a_setting_at_fault_has_the_services_reason() {
        for message in ["it isn't JSON", "aft: FILE: it isn't JSON"] {
            assert_eq!(
                said(message, None),
                "CortexKit can't read ~/config/aft.jsonc: it isn't JSON."
            );
        }
        // The first part of a longer place isn't the place.
        assert_eq!(
            said("/ports stands twice", None),
            "CortexKit can't read ~/config/aft.jsonc: /ports stands twice."
        );
        let error = ConfigFileError::new("value_invalid", "");
        assert_eq!(
            sentence("aft", &error, &[]),
            "CortexKit can't read the settings file of Agent Foundational Toolkit."
        );
    }
}
