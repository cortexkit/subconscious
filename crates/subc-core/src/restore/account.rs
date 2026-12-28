use std::collections::BTreeSet;

use cortexkit_restore::plan::LostComputer;
use serde::Deserialize;
use serde_json::{json, Value};

use super::{
    backup::{Route, Source},
    Refusal,
};

#[derive(Debug, Deserialize)]
pub(super) struct Account {
    pub account_id: String,
    pub as_of_ms: Option<u64>,
    pub live: bool,
    devices: Vec<Device>,
}

#[derive(Debug, Deserialize)]
struct Device {
    account_device: String,
    name: Option<String>,
    kind: Kind,
    #[serde(default)]
    this_computer: bool,
    machine_id: Option<String>,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Computer,
    Other,
}

pub(super) fn account_refusal(code: &str, detail: Option<&Value>) -> Refusal {
    match (code, detail.and_then(|detail| detail.get("reason")).and_then(Value::as_str)) {
        ("unknown_operation" | "unknown_op", _) => Refusal::new("update_first", "Connected Devices on this computer is too old for this. Update CortexKit first."),
        ("fed_not_ready", Some("not_in_account")) => Refusal::new("not_in_account", "This computer isn't in your CortexKit account yet."),
        ("fed_not_ready", Some("no_device_list")) => Refusal::new("no_device_list", "Connected Devices hasn't read your account's list of computers yet. Check the internet connection."),
        _ => Refusal::new("account_list_unreadable", "CortexKit can't read your account's list of computers. Try again."),
    }
}

pub(super) async fn read(route: &impl Route) -> Result<Account, Refusal> {
    let reply = route
        .call(
            "callosum",
            json!({"method":"callosum.account_devices_read", "params":{}}),
        )
        .await?;
    if let Some(error) = reply.get("error") {
        return Err(account_refusal(
            error
                .get("code")
                .and_then(Value::as_str)
                .unwrap_or_default(),
            error.get("detail"),
        )
        .with_causes_from(Some(error))
        .with_causes_from(error.get("detail")));
    }
    let account: Account = serde_json::from_value(reply.get("result").cloned().unwrap_or(reply))
        .map_err(|_| account_refusal("", None))?;
    account.validate()?;
    Ok(account)
}

impl Account {
    fn validate(&self) -> Result<(), Refusal> {
        let mut keys = BTreeSet::new();
        if self.account_id.len() != 26
            || !self
                .account_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric())
            || self.devices.iter().any(|device| {
                !lower_hex(&device.account_device, 64) || !keys.insert(&device.account_device)
            })
        {
            return Err(account_refusal("", None));
        }
        Ok(())
    }

    pub(super) fn selection(
        &self,
        source: &Source,
        entry: Option<&str>,
        here: &str,
    ) -> Result<(Option<LostComputer>, bool), Refusal> {
        if self.account_id != source.newest.account_id {
            return Err(Refusal::new(
                "wrong_account",
                "The backup is from a different account. Choose a backup from this account.",
            ));
        }
        let entry_changed = || {
            Refusal::new("account_entry_changed", "That computer could not be matched in your account. Choose its account entry again.")
        };
        if let (Some(known), Some(chosen)) = (source.account_device.as_deref(), entry) {
            if known != chosen {
                return Err(entry_changed());
            }
        }
        let key = entry.or(source.account_device.as_deref());
        let lost = key.and_then(|key| self.devices.iter().find(|row| row.account_device == key));
        if entry.is_some() && lost.is_none() {
            return Err(entry_changed());
        }
        if lost.is_some_and(|row| row.kind != Kind::Computer || row.this_computer) {
            return Err(entry_changed());
        }
        let joined = self.devices.iter().any(|device| {
            device.kind == Kind::Computer
                && !device.this_computer
                && device.machine_id.as_deref() != Some(here)
                && Some(device.account_device.as_str()) != key
        });
        Ok((
            lost.map(|device| LostComputer {
                name: device
                    .name
                    .clone()
                    .filter(|name| !name.trim().is_empty())
                    .unwrap_or_else(|| {
                        format!(
                            "a computer without a name ({})",
                            &device.account_device[..8]
                        )
                    }),
                machine_id: device
                    .machine_id
                    .clone()
                    .or_else(|| source.machine_id.clone())
                    .unwrap_or_default(),
                account_device: Some(device.account_device.clone()),
                ..LostComputer::default()
            }),
            joined,
        ))
    }
}

fn lower_hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}
