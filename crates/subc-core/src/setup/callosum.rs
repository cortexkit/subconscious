use serde_json::Value;

pub const MODULE: &str = "callosum";
pub const DEVICES_READ: &str = "callosum.devices_read";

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
            None => Err("Callosum did not report where the hub is"),
        },
        None => Err("Callosum did not report whether a hub is set"),
    }
}

pub fn has_other_computer(body: &Value) -> Result<bool, &'static str> {
    const INVALID: &str = "Callosum did not report the other devices";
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
