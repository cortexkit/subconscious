//! A change of the setting `proxy` in the words of "Verify it's you".
//!
//! The proxy decides through whom all traffic goes, so the question holds the
//! whole new setting as it will be saved. If that doesn't fit, or if another value
//! of the service's settings changes with it, there is no question, and the change
//! needs the review in the app.

use serde_json::Value;
use subc_config::RecordedValue;
use subc_control::config::ConfigDifference;

use super::{daemon_settings::DAEMON_SETTINGS_MODULE, GateSnapshot, InputKey};
use crate::proxy_setting::ProxySetting;

const MEMBER: &str = "proxy";

#[derive(Debug, PartialEq, Eq)]
pub(super) struct ProxyChange {
    old: Option<ProxySetting>,
    new: Option<ProxySetting>,
}

/// The service's own settings file in a snapshot. `None` if it can't be shown.
fn settings(snapshot: &GateSnapshot) -> Option<Value> {
    let input = snapshot.inputs.iter().find_map(|(key, input)| {
        matches!(key, InputKey::Layer { module, .. } if module == DAEMON_SETTINGS_MODULE)
            .then_some(input)
    });
    match input.map(|input| &input.value) {
        None => Some(Value::Object(Default::default())),
        Some(RecordedValue::Value { value }) if value.is_object() => Some(value.clone()),
        Some(RecordedValue::Value { value }) if value.is_null() => {
            Some(Value::Object(Default::default()))
        }
        Some(_) => None,
    }
}

impl ProxyChange {
    /// What happens to the proxy, if the service's settings change in nothing else.
    pub(super) fn between(before: &GateSnapshot, after: &GateSnapshot) -> Option<Self> {
        let (mut before, mut after) = (settings(before)?, settings(after)?);
        let change = Self {
            old: ProxySetting::in_settings(&before),
            new: ProxySetting::in_settings(&after),
        };
        before.as_object_mut()?.remove(MEMBER);
        after.as_object_mut()?.remove(MEMBER);
        (change.old != change.new && before == after).then_some(change)
    }

    /// Turning protection on approves the proxy that is in force already.
    pub(super) fn first_approval(after: &GateSnapshot) -> Option<Self> {
        Some(Self {
            old: None,
            new: Some(ProxySetting::in_settings(&settings(after)?)?),
        })
    }

    pub(super) fn alone(&self) -> Option<String> {
        Some(match (&self.new, &self.old) {
            (Some(new), _) => format!(
                "Use the proxy {} for CortexKit's connections{}",
                new.address(),
                exceptions(new)
            ),
            (None, Some(old)) => format!(
                "Stop using the proxy {} for CortexKit's connections",
                old.address()
            ),
            (None, None) => return None,
        })
    }

    /// The end of a question that is about something else first.
    pub(super) fn beside(&self) -> String {
        match (&self.new, &self.old) {
            (Some(new), _) => format!(", and use the proxy {}{}", new.address(), exceptions(new)),
            (None, Some(old)) => format!(", and stop using the proxy {}", old.address()),
            (None, None) => String::new(),
        }
    }
}

/// Every server that goes direct because of the setting.
fn exceptions(proxy: &ProxySetting) -> String {
    match proxy.direct() {
        [] => String::new(),
        direct => format!(" (not for {})", direct.join(", ")),
    }
}

/// Whether a person's yes is all that is missing before protection goes on.
pub(super) fn takes_a_yes(differences: &[ConfigDifference]) -> bool {
    !differences.is_empty() && differences.iter().all(a_yes_settles)
}

/// The question names the proxy. That protection was off before needs a person,
/// but no look at anything.
pub(super) fn a_yes_settles(difference: &ConfigDifference) -> bool {
    is_proxy(difference) || difference.code == super::standard::codes::TURNED_OFF_BEFORE
}

pub(super) fn is_proxy(difference: &ConfigDifference) -> bool {
    difference.code == super::standard::codes::SETTING_CHANGED
        && difference.module_id.as_deref() == Some(DAEMON_SETTINGS_MODULE)
        && difference.setting.as_deref().is_some_and(is_proxy_setting)
}

pub(super) fn is_proxy_setting(pointer: &str) -> bool {
    pointer
        .strip_prefix("/proxy")
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}
