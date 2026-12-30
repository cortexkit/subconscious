//! Shared report emitted by `ck --json upgrade --check --report`.

use std::collections::BTreeMap;

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

/// The only schema accepted by [`UpgradeCheckReport`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum UpgradeCheckSchema {
    #[serde(rename = "ck.upgrade.check/v1")]
    V1,
}

/// A read-only upgrade check. Nullable keys must still be present on the wire.
/// Each `extra` map retains fields from newer writers. Producers put only what has a
/// method of its own there, such as [`UpgradeCheckRow::set_changelog`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpgradeCheckReport {
    pub schema: UpgradeCheckSchema,
    pub checked_at_ms: u64,
    pub index: UpgradeCheckIndex,
    #[serde(deserialize_with = "required_option")]
    pub plan_digest: Option<String>,
    pub updates: Vec<UpgradeCheckRow>,
    pub held: Vec<UpgradeCheckHeld>,
    /// Null when the inventory could not be read, not when the app is uninstalled.
    #[serde(deserialize_with = "required_option")]
    pub app: Option<UpgradeCheckApp>,
    pub unmanaged: Vec<UpgradeCheckUnmanaged>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpgradeCheckIndex {
    pub state: UpgradeCheckIndexState,
    #[serde(deserialize_with = "required_option")]
    pub signed_at_ms: Option<u64>,
    #[serde(deserialize_with = "required_option")]
    pub reason: Option<UpgradeCheckReason>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpgradeCheckIndexState {
    Ok,
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpgradeCheckReason {
    /// Open string: newer writers can explain new unavailability reasons.
    pub code: String,
    pub message: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpgradeCheckRow {
    pub id: String,
    pub name: String,
    #[serde(deserialize_with = "required_option")]
    pub from: Option<String>,
    pub to: String,
    /// Open string; currently `module_restart`, `service_restart`, or `app_restart`.
    pub finish: String,
    #[serde(deserialize_with = "required_option")]
    pub notes_url: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

const CHANGELOG: &str = "changelog";
const CHANGELOG_IN: &str = "changelog_in";

/// The release notes lie in [`UpgradeCheckRow::extra`]: a public field would break
/// every program that builds a row.
impl UpgradeCheckRow {
    /// What is new since the installed version. `None` also for a shape that this
    /// reader doesn't know: notes are optional, and the row counts without them.
    pub fn changelog(&self) -> Option<UpgradeChangelog> {
        serde_json::from_value(self.extra.get(CHANGELOG)?.clone()).ok()
    }

    /// The id of the row that carries the notes for this one, too.
    pub fn changelog_in(&self) -> Option<&str> {
        self.extra.get(CHANGELOG_IN)?.as_str()
    }

    pub fn set_changelog(&mut self, notes: Option<&UpgradeChangelog>) {
        self.set(
            CHANGELOG,
            notes.and_then(|it| serde_json::to_value(it).ok()),
        );
    }

    pub fn set_changelog_in(&mut self, id: Option<&str>) {
        self.set(CHANGELOG_IN, id.map(Value::from));
    }

    fn set(&mut self, key: &str, value: Option<Value>) {
        match value {
            Some(value) => self.extra.insert(key.into(), value),
            None => self.extra.remove(key),
        };
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpgradeChangelog {
    pub entries: Vec<UpgradeChangelogEntry>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub earlier_missing: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpgradeChangelogEntry {
    pub version: String,
    pub published_at: String,
    pub notes: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpgradeCheckHeld {
    pub id: String,
    pub name: String,
    /// Open string: newer writers can explain new reasons for holding a target.
    pub code: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpgradeCheckApp {
    #[serde(deserialize_with = "required_option")]
    pub installed: Option<String>,
    #[serde(deserialize_with = "required_option")]
    pub staged: Option<UpgradeCheckStagedApp>,
    pub restart_needed: bool,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpgradeCheckStagedApp {
    pub version: String,
    pub sha256: String,
    pub verified_at_ms: u64,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpgradeCheckUnmanaged {
    pub id: String,
    pub name: String,
    #[serde(deserialize_with = "required_option")]
    pub version: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

// Serde otherwise treats an absent Option field as null. A custom deserializer
// without a default is called for present keys only and makes absence an error.
pub(super) fn required_option<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    Option::deserialize(deserializer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn report() -> Value {
        json!({
            "schema": "ck.upgrade.check/v1",
            "checked_at_ms": 11,
            "index": {"state": "ok", "signed_at_ms": 10, "reason": null},
            "plan_digest": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "updates": [{
                "id": "example", "name": "Example", "from": null, "to": "2.0.0",
                "finish": "module_restart", "notes_url": null
            }],
            "held": [{"id": "example", "name": "Example", "code": "version_unknown"}],
            "app": {"installed": null, "staged": null, "restart_needed": false},
            "unmanaged": [{"id": "external", "name": "External", "version": null}]
        })
    }

    #[test]
    fn requires_exact_schema() {
        let report = report();
        let parsed: UpgradeCheckReport = serde_json::from_value(report.clone()).unwrap();
        assert_eq!(parsed.schema, UpgradeCheckSchema::V1);

        for schema in [
            json!("ck.upgrade.check/v2"),
            json!("ck.upgrade/v1"),
            Value::Null,
        ] {
            let mut bad = report.clone();
            bad["schema"] = schema;
            assert!(serde_json::from_value::<UpgradeCheckReport>(bad).is_err());
        }
        let mut missing = report;
        missing.as_object_mut().unwrap().remove("schema");
        assert!(serde_json::from_value::<UpgradeCheckReport>(missing).is_err());
    }

    #[test]
    fn upgrade_check_notes_are_optional_and_bad_notes_do_not_refuse_a_row() {
        let old = report();
        let parsed: UpgradeCheckReport = serde_json::from_value(old.clone()).unwrap();
        assert!(parsed.updates[0].changelog().is_none());
        assert!(parsed.updates[0].changelog_in().is_none());
        let mut bad = old.clone();
        bad["updates"][0]["changelog"] = json!({"entries":"not a list"});
        bad["updates"][0]["changelog_in"] = json!(7);
        let mut parsed: UpgradeCheckReport = serde_json::from_value(bad.clone()).unwrap();
        assert!(parsed.updates[0].changelog().is_none());
        assert!(parsed.updates[0].changelog_in().is_none());
        assert_eq!(serde_json::to_value(&parsed).unwrap(), bad);
        parsed.updates[0].set_changelog(None);
        parsed.updates[0].set_changelog_in(None);
        assert_eq!(serde_json::to_value(parsed).unwrap(), old);
    }

    #[test]
    fn requires_each_nullable_key_and_writes_explicit_nulls() {
        let report = report();
        for (parent, key) in [
            ("", "plan_digest"),
            ("", "app"),
            ("/index", "signed_at_ms"),
            ("/index", "reason"),
            ("/updates/0", "from"),
            ("/updates/0", "notes_url"),
            ("/app", "installed"),
            ("/app", "staged"),
            ("/unmanaged/0", "version"),
        ] {
            let mut explicit = report.clone();
            explicit.pointer_mut(parent).unwrap()[key] = Value::Null;
            let parsed: UpgradeCheckReport = serde_json::from_value(explicit.clone()).unwrap();
            assert_eq!(serde_json::to_value(parsed).unwrap(), explicit);

            let mut missing = explicit;
            missing
                .pointer_mut(parent)
                .unwrap()
                .as_object_mut()
                .unwrap()
                .remove(key);
            let err = serde_json::from_value::<UpgradeCheckReport>(missing).unwrap_err();
            assert_eq!(
                err.to_string(),
                format!("missing field `{key}`"),
                "at {parent}"
            );
        }
    }

    #[test]
    fn round_trips_future_fields_and_codes() {
        let mut ok = report();
        ok["extra"] = json!({"object": [true, null, 2]});
        ok["index"]["source"] = json!("mirror");
        ok["updates"][0]["finish"] = json!("future_restart");
        ok["updates"][0]["target_count"] = json!(3);
        ok["held"][0]["code"] = json!("future_hold");
        ok["held"][0]["details"] = json!(["one", "two"]);
        ok["app"]["managed"] = json!(true);
        ok["app"]["staged"] = json!({
            "version": "3.0.0", "sha256": "sha256", "verified_at_ms": 8, "receipt": {"id": 12}
        });
        ok["unmanaged"][0]["description"] = json!("external");

        let parsed: UpgradeCheckReport = serde_json::from_value(ok.clone()).unwrap();
        assert_eq!(parsed.updates[0].finish, "future_restart");
        assert_eq!(parsed.held[0].code, "future_hold");
        let staged = parsed.app.as_ref().unwrap().staged.as_ref().unwrap();
        assert_eq!(staged.version, "3.0.0");
        assert_eq!(staged.sha256, "sha256");
        assert_eq!(staged.verified_at_ms, 8);
        assert_eq!(serde_json::to_value(parsed).unwrap(), ok);

        let mut unavailable = ok;
        unavailable["index"]["state"] = json!("unavailable");
        unavailable["index"]["signed_at_ms"] = Value::Null;
        unavailable["index"]["reason"] = json!({
            "code": "future_reason", "message": "Index unavailable", "retry_after_ms": 50
        });
        unavailable["updates"] = json!([]);
        unavailable["held"] = json!([]);
        unavailable["plan_digest"] = Value::Null;
        let parsed: UpgradeCheckReport = serde_json::from_value(unavailable.clone()).unwrap();
        assert_eq!(parsed.index.reason.as_ref().unwrap().code, "future_reason");
        assert_eq!(serde_json::to_value(parsed).unwrap(), unavailable);
    }
}
