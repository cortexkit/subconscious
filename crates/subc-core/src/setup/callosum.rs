use std::path::PathBuf;

use serde_json::Value;

use super::inventory::Inventory;

pub const MODULE: &str = "callosum";
pub const DEVICES_READ: &str = "callosum.devices_read";
pub(super) const LEGACY_PROFILE_RECEIPT: &str = "settings-receipt";
const PROFILE_PATH: &str = "callosum/fed-profile.json";

pub(super) fn owned_profiles(inventory: &Inventory) -> impl Iterator<Item = PathBuf> {
    inventory
        .paths_for_kind(LEGACY_PROFILE_RECEIPT)
        .into_iter()
        .filter(|path| path.ends_with(PROFILE_PATH))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Hub {
    Missing,
    ThisComputer,
    Other,
}

pub fn hub(body: &Value) -> Result<Hub, &'static str> {
    let body = body.get("result").unwrap_or(body);
    match body.get("hub") {
        Some(Value::Null) => Ok(Hub::Missing),
        Some(hub) => match hub.get("source").and_then(Value::as_str) {
            Some("self") => Ok(Hub::ThisComputer),
            Some(_) => Ok(Hub::Other),
            None => Err("Connected Devices did not report which computer is the main computer"),
        },
        None => Err("Connected Devices did not report whether there is a main computer"),
    }
}

pub fn has_other_computer(body: &Value) -> Result<bool, &'static str> {
    const INVALID: &str = "Connected Devices did not report the other devices";
    let body = body.get("result").unwrap_or(body);
    let devices = body["devices"].as_array().ok_or(INVALID)?;
    for row in devices {
        // The list excludes this computer. A fleet member can temporarily
        // have an unknown class or no longer be verified; still leave it alone.
        if matches!(
            row["device_class"].as_str().ok_or(INVALID)?,
            "computer" | "unknown"
        ) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// What `ck hub status` and the doctor say about a computer whose shared records and
/// those of the main computer were changed separately. `name` is the main computer's.
#[doc(hidden)]
pub fn out_of_sync(name: Option<&str>) -> String {
    format!(
        "This computer is out of sync with {}. See the differences with: {}",
        safe_name(name).unwrap_or("your main computer"),
        split_list_remedy(name)
    )
}

#[doc(hidden)]
pub fn out_of_sync_with_earlier_state(fingerprint: &str) -> String {
    format!(
        "This computer is out of sync with an earlier state of this computer. See the differences with: {}",
        split_list_remedy(Some(fingerprint))
    )
}

/// The suggestion can be pasted into a shell. Only insert a name verbatim when it is
/// safe in both Unix shells and Windows consoles.
fn safe_name(name: Option<&str>) -> Option<&str> {
    name.filter(|name| {
        !name.starts_with('-')
            && !name.trim().is_empty()
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b" -_.".contains(&byte))
    })
}

pub(crate) fn split_list_remedy(name: Option<&str>) -> String {
    match safe_name(name) {
        Some(name) if name.contains(' ') => format!("ck hub join \"{name}\""),
        Some(name) => format!("ck hub join {name}"),
        None => "ck hub join <main computer>".into(),
    }
}
