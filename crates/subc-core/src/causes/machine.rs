//! Causes reported by `ck machine`, where the person says which of two computers counts.

use cortexkit_causes::Group;

use super::Definition;

macro_rules! definitions {
    ($($key:ident, $code:literal, $group:ident, $about:literal;)*) => {
        $(pub const $key: Definition = Definition::new($code, Group::$group, $about);)*
        pub const DEFINITIONS: &[Definition] = &[$($key),*];
    };
}

definitions! {
    BAD_ARGS, "machine_bad_args", INPUT, "This version does not understand the request about which computer counts. Check for updates.";
    KEEP_BOTH_NOT_YET, "machine_keep_both_not_yet", UPDATE, "This version cannot keep both computers yet. Nothing runs on the copied one until then.";
    NEEDS_PERSON, "machine_needs_person", INPUT, "The saved keys need a recovery key or a password, and nobody could be asked for it here.";
    NOT_WAITING, "machine_not_waiting", OTHER, "This computer is not waiting for a decision about which computer counts.";
    SERVICE_UNREADABLE, "machine_service_unreadable", CONNECTION, "The service did not say whether this computer was copied. Check that it runs, then try again.";
    SERVICE_TOO_OLD, "machine_service_too_old", UPDATE, "The running service is too old to ask which computer counts. Install the update.";
    STATE_CHANGED, "machine_state_changed", OTHER, "This computer's state has changed since the person was asked. Show the question again.";
    USE_AGAIN_NOT_YET, "machine_use_again_not_yet", UPDATE, "This version cannot use a computer again after another one took its place, because its Fonsos and their chats would be deleted. Nothing was changed.";
    VAULT_CLOSED, "machine_vault_closed", VAULT_LOCKED, "The saved keys do not open on this computer. Use the recovery key or the password.";
    VAULT_NOT_OPENED, "machine_vault_not_opened", VAULT_LOCKED, "The saved keys could not be opened from here. Use the terminal on this computer.";
    VAULT_TOO_OLD, "machine_vault_too_old", UPDATE, "The Credential Vault is too old to say whether the saved keys open here. Install the update.";
    VAULT_UNSURE, "machine_vault_unsure", OTHER, "The Credential Vault could not say whether the saved keys open here. Try again.";
}
