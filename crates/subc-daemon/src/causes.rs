use cortexkit_causes::{
    Cause, Causes, Group, StaticCauseDefinition as Definition, StaticValueSpec, ThingOf, Value,
    ValueType,
};
use serde_json::Value as Json;

/// The service's public cause list, also shipped next to the release archives.
pub const CAUSES_JSON: &str = include_str!("../causes-subc.json");
const OWNER: &str = "subc";
const MODULE: &[StaticValueSpec] = &[StaticValueSpec::thing("module", ThingOf::MODULE)];
const UNTIL: &[StaticValueSpec] = &[StaticValueSpec::new("until", ValueType::Time)];

pub(crate) const COPIED_COMPUTER_MESSAGE: &str =
    "This CortexKit was copied from another computer. Say which one counts: ck machine";
pub(crate) const REPLACED_COMPUTER_MESSAGE: &str =
    "Another computer took this one's place. Go on with the other computer.";
pub(crate) const COPIED_COMPUTER: Definition = Definition::new(
    subc_control::machine::COPIED_COMPUTER,
    Group::OTHER,
    COPIED_COMPUTER_MESSAGE,
);
pub(crate) const REPLACED_COMPUTER: Definition = Definition::new(
    subc_control::machine::REPLACED_COMPUTER,
    Group::OTHER,
    REPLACED_COMPUTER_MESSAGE,
);
pub(crate) const COMPUTER_NEEDS_SIGN_IN: Definition = Definition::new(
    subc_control::machine::COMPUTER_NEEDS_SIGN_IN,
    Group::OTHER,
    subc_control::machine::COMPUTER_NEEDS_SIGN_IN_SENTENCE,
);

pub(crate) const UPDATE_CUT_OFF: Definition = Definition::new(
    "update_cut_off",
    Group::OTHER,
    "The updater stopped without reporting an outcome. Start the update again to finish or undo what was left.",
);

pub(crate) const CONTINUE_NO_PROGRESS: Definition = Definition::new(
    "continue_no_progress",
    Group::DEFECT,
    "A restore was started again three times and finished no step. Continue it, or take it back.",
);
pub(crate) const HELPERS_NOT_ENDED: Definition = Definition::new(
    "helpers_not_ended",
    Group::OTHER,
    "CortexKit could not confirm that the programs the module had started have ended. Its data was not changed.",
);
pub(crate) const MODULE_NOT_STOPPED: Definition = Definition::new(
    "module_not_stopped",
    Group::DEFECT,
    "A part of CortexKit didn't stop, so its data could not be exchanged. Continue the restore to try again.",
);

pub(crate) const PART_BUSY: Definition = Definition::new(
    "part_busy", Group::WAIT,
    "The part cannot take this request while other work or recovery is in progress. Try again shortly.",
).with_values(MODULE);
pub(crate) const PART_COMING_BACK: Definition = Definition::new(
    "part_coming_back", Group::WAIT,
    "A backup is being brought back on this computer, and the part starts again when its data is back. Requests to it are refused until then.",
).with_values(MODULE);
pub(crate) const PART_NEEDS_UPDATE: Definition = Definition::new(
    "part_needs_update", Group::UPDATE,
    "The requested feature is unavailable because a required capability is missing. Check that the necessary parts are installed and up to date.",
).with_values(MODULE);
pub(crate) const PART_NOT_INSTALLED: Definition = Definition::new(
    "part_not_installed",
    Group::NOT_FOUND,
    "The part is not installed on this computer or was removed. Install it to use it here.",
)
.with_values(MODULE);
pub(crate) const PART_NOT_WORKING: Definition = Definition::new(
    "part_not_working",
    Group::OTHER,
    "{name} can't work right now.",
)
.with_values(MODULE);
pub(crate) const PART_SETTINGS_UNREADABLE: Definition = Definition::new(
    "part_settings_unreadable", Group::SETTINGS,
    "The service cannot read its record of approved settings, so it starts no part. The person can approve the settings again or let CortexKit check itself.",
).with_values(MODULE);
pub(crate) const PART_STARTING: Definition = Definition::new(
    "part_starting",
    Group::WAIT,
    "The part has not finished starting or is not ready to serve requests yet. Try again shortly.",
)
.with_values(MODULE);
pub(crate) const PART_STOPPED: Definition = Definition::new(
    "part_stopped", Group::OTHER,
    "The part stopped or could not start, so it cannot accept this request. Check the part's status and start it again if available.",
).with_values(MODULE);
pub(crate) const PART_SWITCHED_OFF: Definition = Definition::new(
    "part_switched_off",
    Group::SETTINGS,
    "The part is switched off in settings. Turn it on to send requests to it.",
)
.with_values(MODULE);
pub(crate) const PART_WAITS_FOR_SETTINGS: Definition = Definition::new(
    "part_waits_for_settings", Group::PERMISSION,
    "Settings protection is on, and the part does not start until a change of its settings or its program is approved. Review the waiting changes.",
).with_values(MODULE);

pub(crate) const VERIFY_ANOTHER_OPEN: Definition = Definition::new(
    "verify_another_open", Group::WAIT,
    "The service has no room to ask another question or is waiting for an earlier question to close. Let it finish and try again.",
);
pub(crate) const ANSWERED_ELSEWHERE: Definition = Definition::new(
    "answered_elsewhere",
    Group::OTHER,
    "The question was answered somewhere else or had already ended. This answer did not count.",
);
pub(crate) const APPROVAL_KEY_UNKNOWN: Definition = Definition::new(
    "approval_key_unknown", Group::PERMISSION,
    "This device's approval key is not on this computer's list. Use another device or answer on this computer.",
);
pub(crate) const APPROVAL_KEY_WAITS: Definition = Definition::new(
    "approval_key_waits",
    Group::PERMISSION,
    "This device is waiting for permission to approve on this computer.",
);
pub(crate) const APPROVAL_PROOF_INVALID: Definition = Definition::new(
    "approval_proof_invalid",
    Group::PERMISSION,
    "This device's yes could not be verified. Use another device or answer on this computer.",
);
pub(crate) const VERIFY_DECLINED: Definition = Definition::new(
    "verify_declined",
    Group::PERMISSION,
    "The person declined the 'Verify it's you' question, so the requested action was not approved.",
);
pub(crate) const VERIFY_FAILED: Definition = Definition::new(
    "verify_failed", Group::DEFECT,
    "The service could not complete the verification check. Try again, and contact support if it keeps failing.",
);
pub(crate) const VERIFY_NEEDS_SETUP: Definition = Definition::new(
    "verify_needs_setup", Group::SETTINGS,
    "The computer is not set up to show the verification question. Complete the verification setup and try again.",
);
pub(crate) const VERIFY_NO_PASSWORD: Definition = Definition::new(
    "verify_no_password", Group::SIGN_IN,
    "This local account has no password to verify. Set a password on the computer before trying again.",
);
pub(crate) const VERIFY_NOBODY_HERE: Definition = Definition::new(
    "verify_nobody_here", Group::PERMISSION,
    "No one is signed in at a screen that can show the verification question. Sign in at such a screen and try again.",
);
pub(crate) const VERIFY_NOT_FOR_ROOT: Definition = Definition::new(
    "verify_not_for_root", Group::OTHER,
    "CortexKit runs under the root account, which has nobody to ask. Install and use it with a regular account.",
);
pub(crate) const VERIFY_NOT_POSSIBLE: Definition = Definition::new(
    "verify_not_possible", Group::OTHER,
    "Verification does not work on this system. Try from a computer whose system CortexKit can use for it.",
);
pub(crate) const VERIFY_ONLY_IN_APP: Definition = Definition::new(
    "verify_only_in_app", Group::PERMISSION,
    "The verification question cannot be asked from the terminal for this action. Start the action from the app.",
);
pub(crate) const VERIFY_TIMED_OUT: Definition = Definition::new(
    "verify_timed_out", Group::PERMISSION,
    "Nobody answered the 'Verify it's you' question in time, so nothing was done. The person can start it again.",
);
pub(crate) const VERIFY_WAIT_A_MOMENT: Definition = Definition::new(
    "verify_wait_a_moment", Group::WAIT,
    "Too many recent declines paused new verification questions. Wait until the pause ends and try again.",
).with_values(UNTIL);
pub(crate) const VERIFY_WITHDRAWN: Definition = Definition::new(
    "verify_withdrawn", Group::OTHER,
    "The verification question was taken back before an answer counted. Start the action again if it is still needed.",
);
pub(crate) const VERIFY_WRONG_PASSWORD: Definition = Definition::new(
    "verify_wrong_password", Group::SIGN_IN,
    "The password did not verify or the password question was closed. Try again with the computer account's password.",
);

pub(crate) fn new(definition: Definition) -> Cause {
    Cause::new(definition.code, definition.group).with_module(OWNER)
}

pub(crate) fn with_cause(detail: Option<Json>, cause: Cause) -> Option<Json> {
    match Causes::new(vec![cause]) {
        Ok(causes) => Some(causes.add_to_detail(detail)),
        Err(_) => detail,
    }
}

pub(crate) fn module(definition: Definition, id: &str, name: Option<&str>) -> Cause {
    let value = match name {
        Some(name) => Value::thing_named(id, name),
        None => Value::thing(id),
    };
    new(definition).with_value("module", value)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use cortexkit_causes::{CauseList, StaticCauseList};

    pub(crate) fn pin(code: &str, body: &Json) {
        let detail = &body["detail"];
        let causes = Causes::from_detail(detail).expect("refusal has a valid cause list");
        assert_eq!(detail["causes"].as_array().unwrap().len(), 1);
        assert_eq!(causes.first().code, code);
        assert_eq!(causes.first().module.as_deref(), Some(OWNER));
        CauseList::parse(CAUSES_JSON)
            .unwrap()
            .allows(causes.first())
            .unwrap();
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../vectors/service-causes-v1");
        let path = root.join(format!("{code}.json"));
        let sorted = serde_json::from_str::<std::collections::BTreeMap<String, Json>>(
            &serde_json::to_string(body).unwrap(),
        )
        .unwrap();
        if std::env::var_os("UPDATE_SERVICE_CAUSES").is_some() {
            std::fs::write(
                &path,
                format!("{}\n", serde_json::to_string_pretty(&sorted).unwrap()),
            )
            .unwrap();
        }
        let recorded: Json = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(body, &recorded, "{}", path.display());
    }

    /// `body` as it is for a reader that doesn't know causes, after a check that it
    /// has exactly the cause `code`.
    pub(crate) fn without_cause(mut body: Json, code: &str) -> Json {
        let detail = body["detail"].as_object_mut().expect("a refusal detail");
        let causes = detail.remove("causes").expect("a cause");
        assert_eq!(causes.as_array().unwrap().len(), 1, "{causes}");
        assert_eq!(causes[0]["code"], code);
        if detail.is_empty() {
            body.as_object_mut().unwrap().remove("detail");
        }
        body
    }

    pub(crate) fn pin_route(code: &str, body: &Json) {
        pin(code, body);
        let error = serde_json::from_value(body.clone()).unwrap();
        if body["detail"]["causes"][0]["group"] == Group::WAIT {
            assert!(
                subc_protocol::error_codes::is_retryable_route_open_refusal(&error),
                "{body}"
            );
        }
    }

    #[test]
    fn service_causes_catalog_matches_definitions() {
        const LIST: StaticCauseList = StaticCauseList::new(
            OWNER,
            &[
                ANSWERED_ELSEWHERE,
                APPROVAL_KEY_UNKNOWN,
                APPROVAL_KEY_WAITS,
                APPROVAL_PROOF_INVALID,
                COMPUTER_NEEDS_SIGN_IN,
                CONTINUE_NO_PROGRESS,
                COPIED_COMPUTER,
                HELPERS_NOT_ENDED,
                MODULE_NOT_STOPPED,
                PART_BUSY,
                PART_COMING_BACK,
                PART_NEEDS_UPDATE,
                PART_NOT_INSTALLED,
                PART_NOT_WORKING,
                PART_SETTINGS_UNREADABLE,
                PART_STARTING,
                PART_STOPPED,
                PART_SWITCHED_OFF,
                PART_WAITS_FOR_SETTINGS,
                REPLACED_COMPUTER,
                UPDATE_CUT_OFF,
                VERIFY_ANOTHER_OPEN,
                VERIFY_DECLINED,
                VERIFY_FAILED,
                VERIFY_NEEDS_SETUP,
                VERIFY_NO_PASSWORD,
                VERIFY_NOBODY_HERE,
                VERIFY_NOT_FOR_ROOT,
                VERIFY_NOT_POSSIBLE,
                VERIFY_ONLY_IN_APP,
                VERIFY_TIMED_OUT,
                VERIFY_WAIT_A_MOMENT,
                VERIFY_WITHDRAWN,
                VERIFY_WRONG_PASSWORD,
            ],
        );
        let compiled = LIST.to_list();
        compiled.check().unwrap();
        let published = CauseList::parse(CAUSES_JSON).unwrap();
        assert_eq!(published.owner, compiled.owner);
        assert_eq!(published.schema, compiled.schema);
        assert_eq!(published.causes, compiled.causes);
        assert!(compiled
            .causes
            .iter()
            .all(|definition| definition.group.known()));
    }
}
