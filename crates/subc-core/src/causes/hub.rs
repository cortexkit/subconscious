//! Causes reported by the hub and stack commands.

use cortexkit_causes::{Cause, Group, StaticValueSpec, ThingOf, Value, ValueType, MAX_CAUSES};
use serde_json::Value as Json;

use super::{new, Definition};
// Setup and these commands run into the same thing.
pub use super::setup::{CANNOT_VERIFY, NOT_INSTALLED, SERVICE_NOT_RUNNING};

const COMPUTER: StaticValueSpec = StaticValueSpec::thing("computer", ThingOf::COMPUTER).optional();
/// In causes that also speak of this computer.
const MAIN_COMPUTER: StaticValueSpec =
    StaticValueSpec::thing("main_computer", ThingOf::COMPUTER).optional();
const COUNT: StaticValueSpec = StaticValueSpec::new("count", ValueType::Count).optional();
const WAIT: StaticValueSpec = StaticValueSpec::new("wait", ValueType::Duration).optional();
const VERSION: StaticValueSpec = StaticValueSpec::new("version", ValueType::Count).optional();
const FONSO: StaticValueSpec = StaticValueSpec::thing("fonso", ThingOf::FONSO).optional();
const NAME: StaticValueSpec = StaticValueSpec::new("name", ValueType::Name).optional();
const COMPUTER_NAME: StaticValueSpec =
    StaticValueSpec::new("computer_name", ValueType::Name).optional();
const PROGRAM: StaticValueSpec = StaticValueSpec::thing("program", ThingOf::PROGRAM).optional();

macro_rules! definitions {
    ($($key:ident, $code:literal, $group:ident, $about:literal $(, [$($value:ident),+])?;)*) => {
        $(pub const $key: Definition = Definition::new($code, Group::$group, $about)
            $(.with_values(&[$($value),+]))?;)*
        pub const DEFINITIONS: &[Definition] = &[$($key),*];
    };
}

definitions! {
    APP_ONLY, "app_only", PERMISSION, "This safety level does not allow the join from here. Use the app or review the safety level.";
    ASKED_TOO_OFTEN, "asked_too_often", WAIT, "A recent decline paused the question. Wait for the pause to end.", [WAIT];
    BAD_ARGS, "bad_args", UPDATE, "This version does not understand the join request. Check for updates.";
    VERIFY_BUSY, "hub_verify_busy", WAIT, "A verification question is already open. Answer it before trying again.";
    VERIFY_NEEDS_PASSWORD, "hub_verify_needs_password", SIGN_IN, "The account on this computer has no password. Set a password to allow verification.";
    VERIFY_NEEDS_SERVICE, "hub_verify_needs_service", SETTINGS, "Linux is missing the part that asks for a password. Ask the administrator to install it.";
    VERIFY_NEEDS_SETUP, "hub_verify_needs_setup", SETTINGS, "This computer is not set up to ask whether it is you. Finish verification setup.";
    VERIFY_NO_PRESENCE, "hub_verify_no_presence", PERMISSION, "The verification question could not be shown. Unlock the screen and try again there.";
    VERIFY_ROOT_USER, "hub_verify_root_user", PERMISSION, "The service is running as the administrator account and cannot verify you. Let it run under your own account.";
    VERIFY_TIMED_OUT, "hub_verify_timed_out", PERMISSION, "Nobody answered the verification question. Try again and answer it at this computer.";
    CANCEL_HUB_HAS_OTHER_MEMBERS, "cancel_hub_has_other_members", SETTINGS, "This computer cannot be its own main computer again. Check which computers use it and whether it still belongs to your other computers.";
    CANCEL_HUB_MOVE_HELD, "cancel_hub_move_held", WAIT, "The main computer is being changed. Wait for that to finish, then try again.";
    CANCEL_HUB_UNAVAILABLE, "cancel_hub_unavailable", CONNECTION, "The connection to the main computer was not ready for cancellation. Wait a moment and try again.";
    CANCEL_JOIN_CHANGED, "cancel_join_changed", WAIT, "The join changed while you were being asked. Run `ck hub join --cancel` again.";
    CANCEL_PENDING, "cancel_pending", WAIT, "This computer is becoming its own main computer again. Run `ck hub join --cancel` again to check the result.";
    CANCEL_UNAVAILABLE, "cancel_unavailable", UPDATE, "This version cannot make this computer its own main computer again. Update CortexKit.";
    CANCEL_UNCONFIRMED, "cancel_unconfirmed", CONNECTION, "The cancellation could not be confirmed. Check which main computer this one uses before retrying.";
    CANCEL_VERIFY_DECLINED, "cancel_verify_declined", PERMISSION, "Verification did not approve cancelling the join. Try again when you can verify.";
    CANCEL_VERIFY_UNAVAILABLE, "cancel_verify_unavailable", PERMISSION, "Verification could not be completed to cancel the join. Try again when you are at this computer.";
    CKNI, "ckni", INPUT, "The program for scripts cannot ask the questions needed to join. Join from the app instead.";
    COMPUTER_UNAVAILABLE, "computer_unavailable", CONNECTION, "The chosen computer cannot be reached. Check that it is on and connected.", [COMPUTER];
    CONTENTS_UNREAD, "contents_unread", CONNECTION, "The records on this computer could not be read before joining. Wait a moment and try again.";
    DECLINED, "declined", PERMISSION, "The verification question did not approve joining. Try again when you can verify.";
    DEVICES_UNAVAILABLE, "devices_unavailable", CONNECTION, "Connected Devices did not answer or is not ready. Wait a moment and try again.";
    FONSO_STAYS_BEHIND, "fonso_stays_behind", OTHER, "A Fonso stays behind because it runs on another computer. Review what will come along before joining.", [FONSO, NAME, COMPUTER, COMPUTER_NAME];
    GUARDS_PENDING, "guards_pending", UPDATE, "A part of CortexKit on this computer has not paused its shared permissions. Check that it is up to date.";
    HUB_CHANGED, "hub_changed", SETTINGS, "The other computer changed its main computer while you were joining. Review the new choice before trying again.", [COMPUTER];
    HUB_CHANGE_REFUSED, "hub_change_refused", OTHER, "Connected Devices refused to select the other main computer. Check for updates on all computers.";
    HUB_CHANGE_UNCONFIRMED, "hub_change_unconfirmed", CONNECTION, "The change of main computer could not be confirmed. Check which one is used before trying again.";
    HUB_NOT_NAMED, "hub_not_named", CONNECTION, "The other computer has not yet said which main computer it uses. Check that it is on and connected.", [COMPUTER];
    HUB_PEER_AWAY, "hub_peer_away", CONNECTION, "This computer cannot reach the main computer. Shared projects do not change here until it reconnects.", [MAIN_COMPUTER];
    HUB_SIGNED_OUT, "hub_signed_out", SIGN_IN, "This computer is signed out and can only reach computers on the same network. Sign in on this computer.", [MAIN_COMPUTER];
    HUB_UNAVAILABLE, "hub_unavailable", CONNECTION, "The main computer did not answer. Check that it is on and connected.", [COMPUTER];
    HUB_UNKNOWN, "hub_unknown", UPDATE, "The other computer did not say clearly which main computer it uses. Check for updates on all computers.", [COMPUTER];
    JOIN_AGENT_ARCHIVED_IN_FLEET, "join_agent_archived_in_fleet", SETTINGS, "A Fonso is archived on one of your other computers. Restore it there before joining.";
    JOIN_AGENT_CONFLICT, "join_agent_conflict", OTHER, "A Fonso's role or relationships disagree between the computers. Send a problem report.";
    JOIN_AGENT_HELD_IN_FLEET, "join_agent_held_in_fleet", OTHER, "Another of your computers already runs a Fonso that would come along. Send a problem report.";
    JOIN_AGENT_NAME_UNAVAILABLE, "join_agent_name_unavailable", INPUT, "No free name was found for a Fonso that would come along. Rename it on this computer.";
    JOIN_AGENT_RETIRED_IN_FLEET, "join_agent_retired_in_fleet", SETTINGS, "A Fonso active here is retired on your other computers. Retire it here before trying again.";
    JOIN_ARCHIVED_AGENTS_PRESENT, "join_archived_agents_present", SETTINGS, "An archived Fonso on this computer cannot come along. Restore it before joining.";
    JOIN_HUB_REPLACED, "join_hub_replaced", SETTINGS, "This join belongs to the main computer you used before. Select it again before retrying.";
    JOIN_MEMBER_REMOVED, "join_member_removed", PERMISSION, "This computer was removed from your other computers. Let it in again there before retrying.";
    JOIN_NOT_CANCELLABLE, "join_not_cancellable", WAIT, "The join has begun and can only finish. Wait for it to finish.";
    JOIN_RECORD_REFUSED, "join_record_refused", OTHER, "Your other computers would not accept a record from this one. Send a problem report.";
    JOIN_RESIDENCE_UNKNOWN, "join_residence_unknown", WAIT, "This computer has not confirmed where its Fonsos run. Wait a moment and try again.";
    JOIN_UNCONFIRMED, "join_unconfirmed", CONNECTION, "The join could not be confirmed. Check which main computer this one uses before trying again.";
    LISTS_PARTED, "lists_parted", UPDATE, "This computer is out of sync, because it and the others were changed separately. Look at the differences before syncing again.", [COMPUTER];
    SPLIT_REPORT_CHANGED, "split_report_changed", WAIT, "Something changed again while you looked at the differences. Look at the new ones before syncing.";
    SPLIT_BLOCKED, "split_blocked", SETTINGS, "This computer cannot sync again until the changes in the way are resolved.";
    PERMISSION_RECOVERY_UNAVAILABLE, "permission_recovery_unavailable", UPDATE, "Connected Devices could not help recover permissions. Check that it is up to date.";
    MOVE_WAITS_FOR_JOIN, "move_waits_for_join", SETTINGS, "The move cannot finish because the new main computer does not know the computers belong together. You can move back.", [COMPUTER];
    MOVE_WAIT_EXPIRED, "move_wait_expired", WAIT, "The change of main computer is still going on after the wait ended. Give it more time.";
    NEEDS_PAIRING_AGAIN, "needs_pairing_again", CONNECTION, "This computer was removed from the account and came back. Pair it again to reconnect.", [COMPUTER];
    NOTHING_TO_CANCEL, "nothing_to_cancel", NOT_FOUND, "No join is waiting to be cancelled.";
    NO_JOIN_PENDING, "no_join_pending", NOT_FOUND, "No join is waiting for confirmation any more. Start a new join if needed.";
    NOT_PAIRED, "not_paired", CONNECTION, "The chosen computer is not paired with this one. Pair the computers before joining.";
    OLD_HUB_UNKNOWN, "old_hub_unknown", CONNECTION, "This computer could not say which main computer it uses. Wait a moment and try again.";
    PAIR_WITH_HUB, "pair_with_hub", CONNECTION, "This computer is not paired with the main computer of the others. Pair with it before joining.", [MAIN_COMPUTER];
    PENDING_WRITES, "pending_writes", WAIT, "The earlier main computer has not confirmed some changes. Select it again and let the changes reach it before joining.", [COMPUTER, COUNT];
    REPORT_CHANGED, "report_changed", WAIT, "What comes along changed after the report was shown. Review the new list before trying again.";
    REPORT_OF_ANOTHER_HUB, "report_of_another_hub", SETTINGS, "The report of what comes along is for another main computer. Check which one this computer uses before retrying.";
    REPORT_TIMEOUT, "report_timeout", CONNECTION, "This computer uses the new main computer, but the other computers have not let it in. Check that the main computer is awake and connected.", [MAIN_COMPUTER];
    REPORT_UNREADABLE, "report_unreadable", CONNECTION, "The report of what comes along could not be read. Wait a moment and try again.";
    SEVERAL_COMPUTERS, "several_computers", INPUT, "Several paired computers have that name. Rename one and try again.";
    STATUS_UNREAD, "status_unread", CONNECTION, "CortexKit could not check for a waiting join. Wait a moment and try again.";
    STILL_CONNECTING, "still_connecting", WAIT, "This computer is still connecting to the main computer. Check that it is on and connected.", [MAIN_COMPUTER];
    STACK_CONTAINER_UNPROVEN, "stack_container_unproven", OTHER, "A program was not stopped because CortexKit could not verify that it still runs inside this installation.", [PROGRAM];
    STACK_EXECUTABLE_CHANGED, "stack_executable_changed", OTHER, "A program was not stopped because it no longer matches the one CortexKit started.", [PROGRAM];
    STACK_IDENTITY_UNREADABLE, "stack_identity_unreadable", OTHER, "A program was not stopped because CortexKit could not read its identity.", [PROGRAM];
    STACK_MANAGER_ERROR, "stack_manager_error", OTHER, "The system service manager did not report or perform what CortexKit asked. Check whether it is available.";
    STACK_PRESENCE_DECLINED, "stack_presence_declined", PERMISSION, "Verification did not approve the request to start or stop CortexKit. Try again when you can verify.";
    STACK_PRESENCE_UNAVAILABLE, "stack_presence_unavailable", PERMISSION, "The computer could not complete verification for the stack command. Try where you can verify.";
    STACK_ROSTER_MALFORMED, "stack_roster_malformed", DISK, "The record of processes CortexKit started is damaged. Let CortexKit check this installation.";
    STACK_ROSTER_UNREADABLE, "stack_roster_unreadable", DISK, "The record of processes CortexKit started could not be read. Let CortexKit check this installation.";
    STACK_ROSTER_UNKNOWN_VERSION, "stack_roster_unknown_version", UPDATE, "This version does not understand the record of processes CortexKit started. Check whether CortexKit is up to date.", [VERSION];
    UNFINISHED_APP_PROTECTION, "unfinished_app_protection", PERMISSION, "System protection is off, so the app does not connect and commands cannot use saved keys. Finish setup to enable protection.";
    UNFINISHED_COMMAND_LIMITS, "unfinished_command_limits", PERMISSION, "A program needed to enforce command limits is missing. Finish setup to get that protection.";
    UNFINISHED_COMPUTER_ADDED, "unfinished_computer_added", SETTINGS, "This computer was added to your account and is not used yet. Press Continue on it to finish.";
    UNFINISHED_CONFIRM_NEEDS_PASSWORD, "unfinished_confirm_needs_password", SIGN_IN, "This system account has no password to verify. Set a password on this computer.";
    UNFINISHED_CONFIRM_NEEDS_SERVICE, "unfinished_confirm_needs_service", SETTINGS, "The part of Linux that asks for a password is not available. Ask the administrator to install it.";
    UNFINISHED_CONFIRM_NOT_SET_UP, "unfinished_confirm_not_set_up", SETTINGS, "This computer cannot ask whether it is you yet. Finish verification setup.";
    UNFINISHED_CONFIRM_OUTDATED, "unfinished_confirm_outdated", SETTINGS, "You can confirm only at this computer's own screen until verification setup is updated. Finish setting it up.";
    UNFINISHED_POWERSHELL, "unfinished_powershell", NOT_FOUND, "PowerShell 7 is missing, so CortexKit cannot keep the commands of your Fonsos within their limits. Finish setup to install it.";
    UNFINISHED_RANKING_MODEL, "unfinished_ranking_model", NOT_FOUND, "Search finds by meaning but cannot use its second model to sort results. Finish setup to download it.";
    UNFINISHED_RECOVERY_KEY_CHANGE, "unfinished_recovery_key_change", WAIT, "A recovery key change is not finished yet. Review your recovery key.";
    UNFINISHED_RECOVERY_KEY_CONFLICT, "unfinished_recovery_key_conflict", SETTINGS, "Your computers keep different recovery keys. Review which keys are kept.";
    UNFINISHED_RECOVERY_KEY_ELSEWHERE, "unfinished_recovery_key_elsewhere", SETTINGS, "This computer has no recovery key, but another one does. Use the existing key here.";
    UNFINISHED_RECOVERY_KEY_MISSING, "unfinished_recovery_key_missing", NOT_FOUND, "None of your computers has a recovery key. Make one to recover the vault if its saved key is lost.";
    UNFINISHED_RECOVERY_KEY_UNHEARD, "unfinished_recovery_key_unheard", CONNECTION, "This computer has no recovery key and another computer has not answered. Check your other computers before making a key.";
    UNFINISHED_SAFETY_LEVEL, "unfinished_safety_level", SETTINGS, "No safety level is chosen. Finish setup to choose what your Fonsos can do.";
    UNFINISHED_SEARCH_MODELS, "unfinished_search_models", NOT_FOUND, "Search works by exact words only because models for search by meaning are missing. Finish setup to download them.";
    UNFINISHED_SETUP_CUT_OFF, "unfinished_setup_cut_off", SETTINGS, "Setup ended before it finished and parts may be missing. Finish setup.";
    UNFINISHED_SETTINGS_PROTECTION, "unfinished_settings_protection", PERMISSION, "Settings protection is not on yet. Finish setup to turn it on.";
    UNFINISHED_VAULT_CLOSED, "unfinished_vault_closed", VAULT_LOCKED, "The vault is closed for a reason other than needing its password. Check what the vault reports.";
    UNFINISHED_VAULT_LOCKED, "unfinished_vault_locked", VAULT_LOCKED, "The vault has been locked since this computer started. Enter its password on this computer.";
    UNFINISHED_VAULT_MISSING, "unfinished_vault_missing", NOT_FOUND, "The vault is not set up, so Fonsos cannot use saved keys here. Finish setup.";
    UNFINISHED_VAULT_PROTECTION, "unfinished_vault_protection", PERMISSION, "System protection is off, so commands cannot use saved keys. Finish setup to enable protection.";
}

/// A name is a hint, not an identifier. A bad hint must not hide the cause.
pub fn thing(mut cause: Cause, key: &str, id: &str, name: Option<&str>) -> Cause {
    if let Some(name) = name.filter(|name| !name.trim().is_empty()) {
        let named = cause.clone().with_value(key, Value::thing_named(id, name));
        if named.check().is_ok() {
            return named;
        }
    }
    cause = cause.with_value(key, Value::thing(id));
    if cause.check().is_err() {
        cause.values.remove(key);
    }
    cause
}

pub fn computer(definition: Definition, id: &str, name: Option<&str>) -> Cause {
    with_computer(new(definition), id, name)
}

/// Name the computer that `cause` is about, in the value that its definition has.
pub fn with_computer(cause: Cause, id: &str, name: Option<&str>) -> Cause {
    let main = DEFINITIONS.iter().any(|definition| {
        definition.code == cause.code
            && (definition.values.iter()).any(|value| value.name == MAIN_COMPUTER.name)
    });
    let key = if main { MAIN_COMPUTER } else { COMPUTER }.name;
    thing(cause, key, id, name)
}

pub fn with_number(cause: Cause, key: &str, number: Option<u64>) -> Cause {
    match number.filter(|number| *number <= cortexkit_causes::MAX_SAFE_INTEGER) {
        Some(number) => cause.with_value(key, Value::Integer(number)),
        None => cause,
    }
}

pub fn with_name(cause: Cause, key: &str, name: Option<&str>) -> Cause {
    if let Some(name) = name.filter(|name| !name.trim().is_empty()) {
        let named = cause.clone().with_value(key, Value::name(name));
        if named.check().is_ok() {
            return named;
        }
    }
    cause
}

/// Keep fields a newer cause producer might send, even if `Cause` does not read them yet.
pub fn relayed(object: Option<&Json>, module: &str) -> Vec<Json> {
    object
        .and_then(|object| object.get("causes"))
        .and_then(Json::as_array)
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let mut entry = entry.clone();
            let map = entry.as_object_mut()?;
            map.entry("module").or_insert_with(|| Json::from(module));
            if !map["module"].is_string()
                || map.get("started").is_some_and(|value| !value.is_string())
                || map.get("values").is_some_and(|value| !value.is_object())
            {
                return None;
            }
            let parsed: Cause = serde_json::from_value(entry.clone()).ok()?;
            parsed.check().ok()?;
            Some(entry)
        })
        .take(MAX_CAUSES)
        .collect()
}

pub fn preceded_by(own: Cause, origin: Vec<Json>) -> Vec<Json> {
    std::iter::once(own.to_json_value())
        .chain(origin)
        .take(MAX_CAUSES)
        .collect()
}
