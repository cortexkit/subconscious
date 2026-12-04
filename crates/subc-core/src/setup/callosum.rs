use std::path::{Path, PathBuf};

use serde_json::{json, Value};

pub const MODULE: &str = "callosum";
pub const DEVICES_READ: &str = "callosum.devices_read";

pub(super) fn profile_path(binary_home: &Path) -> PathBuf {
    binary_home
        .with_file_name("callosum")
        .join("fed-profile.json")
}

pub(super) fn initial_profile(path: &Path) -> Value {
    json!({
        "device_key_path": path.with_file_name("legacy-device-key.json"),
        "listen_addr": "0.0.0.0:7841",
        "rendezvous": {
            "account": true,
            "control_url": "wss://rdv.cortexkit.io/v1/ws",
            "relay_base_url": "wss://rdv.cortexkit.io",
            "device_token_path": path.with_file_name("legacy-device-token.json"),
        },
        "peers": [],
        "expose_profiles": {},
    })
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
            None => Err("Connected Devices did not report where the hub is"),
        },
        None => Err("Connected Devices did not report whether a hub is set"),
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
