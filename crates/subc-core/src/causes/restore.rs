//! Causes reported by `ck restore`, and its list of what the person still has to do.

use cortexkit_causes::{Group, StaticValueSpec, ThingOf, ValueType};

use super::Definition;

const MODULE: StaticValueSpec = StaticValueSpec::thing("module", ThingOf::MODULE);
const COMPUTER: StaticValueSpec = StaticValueSpec::thing("computer", ThingOf::COMPUTER);
const NEEDED_BYTES: StaticValueSpec = StaticValueSpec::new("needed_bytes", ValueType::Size);
const FREE_BYTES: StaticValueSpec = StaticValueSpec::new("free_bytes", ValueType::Size);
const OCCUPIED_PATH: StaticValueSpec = StaticValueSpec::new("path", ValueType::Name);
const UNDO_PATH: StaticValueSpec = StaticValueSpec::new("undo", ValueType::Name).optional();
const STAGE_PATH: StaticValueSpec = StaticValueSpec::new("stage", ValueType::Name).optional();
const AFFECTED_MODULE: StaticValueSpec = MODULE.optional();
const PARTS: StaticValueSpec = StaticValueSpec::new("parts", ValueType::Names).optional();

macro_rules! definitions {
    ($($key:ident, $code:literal, $group:ident, $about:literal $(, [$($value:ident),+])?;)*) => {
        $(pub const $key: Definition = Definition::new($code, Group::$group, $about)
            $(.with_values(&[$($value),+]))?;)*
        pub const DEFINITIONS: &[Definition] = &[$($key),*];
    };
}

definitions! {
    ACCOUNT_ENTRY_CHANGED, "account_entry_changed", SIGN_IN, "The chosen computer does not match an entry in the account's list.";
    ACCOUNT_LIST_UNREADABLE, "account_list_unreadable", SIGN_IN, "CortexKit could not read the account's list of computers.";
    BACKUP_CHANGED, "backup_changed", OTHER, "The selected backup is no longer available and must be chosen again.";
    BACKUP_NEEDED, "backup_needed", OTHER, "The person has not selected a backup to bring back.";
    BACKUP_NOT_READY, "backup_not_ready", CONNECTION, "Backup and Restore could not verify and pin the selected backup.";
    BACKUP_UNREADABLE, "backup_unreadable", OTHER, "Backup and Restore did not provide a complete list or inventory.";
    DATA_ON_OTHER_DISK, "data_on_other_disk", DISK, "This part's data is on a different disk and cannot be moved to its undo folder.", [MODULE];
    DELETE_LAST_BACKUP, "delete_last_backup", SETTINGS, "When you no longer need the old computer's last backup, delete it: open Backup and Restore in Alfonso.", [COMPUTER];
    DESTINATION_UNREADABLE, "destination_unreadable", DISK, "CortexKit could not check the destination data folder.";
    DISMISS_NOT_ALLOWED, "dismiss_not_allowed", OTHER, "The restore is running or still holds data that needs a decision, so it cannot be put away.";
    DOWNLOAD_MODELS, "download_models", SETTINGS, "Search or voice messages need a local model that isn't on this computer. Run ck setup to download it.";
    DOWNLOAD_TIMED_OUT, "download_timed_out", CONNECTION, "The backup's download did not move for five minutes.";
    FOLDER_UNREADABLE, "folder_unreadable", DISK, "CortexKit could not verify the prepared backup files or their destination.";
    HERE_UNREADABLE, "here_unreadable", DEFECT, "CortexKit could not check which data would be lost on this computer.";
    INSTALLER_BUSY, "installer_busy", WAIT, "Another installer or restore operation holds the installation lock.";
    INTERRUPTED, "interrupted", OTHER, "The restore was cut off while it placed this part's data.";
    LOOK_AT_PERMISSIONS, "look_at_permissions", PERMISSION, "Look at the permissions on this computer, and give the ones again that you still want: open Permissions in Alfonso.";
    LOSS_CHANGED, "loss_changed", PERMISSION, "The set of data that would be deleted no longer matches the plan.";
    MODULE_RESTORE_FAILED, "module_restore_failed", DEFECT, "This part's restore program did not return a valid answer.";
    MODULE_START_FAILED, "module_start_failed", DEFECT, "This part failed when starting with the backup's data.";
    NEEDS_RECOVERY_KEY, "needs_recovery_key", PERMISSION, "The backup needs the account's recovery key.";
    NEEDS_SIGN_IN, "needs_sign_in", SIGN_IN, "The person needs to sign in to their CortexKit account.";
    NEW_PLAN_NEEDED, "new_plan_needed", PERMISSION, "This stopped restore needs a fresh plan before the person can approve it again.";
    NEW_RECOVERY_KEY, "new_recovery_key", SETTINGS, "Make a new recovery key: open Sign-ins & keys in Alfonso.";
    NO_DEVICE_LIST, "no_device_list", CONNECTION, "Connected Devices has not read the account's list of computers yet.";
    NO_ROOM, "no_room", DISK, "The disk does not have enough room for the planned data.", [NEEDED_BYTES, FREE_BYTES];
    NOT_IN_ACCOUNT, "not_in_account", SIGN_IN, "This computer has not joined the account.";
    OPERATOR_DECLINED, "operator_declined", PERMISSION, "The person did not approve the restore or take-back.";
    OPERATOR_PRESENCE_UNAVAILABLE, "operator_presence_unavailable", PERMISSION, "The service could not get confirmation from the person.";
    OUTPUT_UNAVAILABLE, "output_unavailable", OTHER, "CortexKit could not print the restore details.";
    PAIR_PHONE, "pair_phone", SIGN_IN, "If you use Alfonso on a phone, pair the phone with this computer: run ck callosum pair --qr here, then scan the code with the phone.";
    PLAN_INVALID, "plan_invalid", DEFECT, "CortexKit could not encode a valid plan for this backup.";
    PLAN_NOT_CONFIRMED, "plan_not_confirmed", CONNECTION, "CortexKit could not confirm the backup or the computers in the account.";
    PROGRAMS_CHANGED, "programs_changed", UPDATE, "An installed program no longer matches the one verified when this restore began.";
    RECOVERY_KEY_WRONG, "recovery_key_wrong", PERMISSION, "The recovery key did not open the account's backup.";
    RECOVERY_NOT_SET_UP, "recovery_not_set_up", SETTINGS, "The account has no recovery key, so its backup cannot be opened here.";
    RECOVERY_INCOMPLETE, "recovery_incomplete", DEFECT, "The recovery copy of the account lacks a key. Another recovery key does not help.";
    RECOVERY_OTHER_KEY, "recovery_other_key", PERMISSION, "The recovery key is valid, but belongs to something else than this account's backups. The person must keep it.";
    RECOVERY_USES_OLD_CODE, "recovery_uses_old_code", SETTINGS, "The account's backups still open with the old recovery code, not with the 24 words.";
    RECOVERY_UNAVAILABLE, "recovery_unavailable", OTHER, "The vault could not check the recovery key.";
    RECOVERY_UNREACHABLE, "recovery_unreachable", CONNECTION, "The account service could not be reached to check the recovery key.";
    REMOVE_LOST_COMPUTER, "remove_lost_computer", SIGN_IN, "The backup doesn't say which computer it is from. If you no longer use the old computer, remove it from your account: open Computers in Alfonso, or run ck account devices remove.";
    REMOVE_LOST_UNAVAILABLE, "remove_lost_unavailable", SIGN_IN, "The lost computer must be removed under Computers before this version can restore its backup.";
    RESTORE_DATA_MOVED, "restore_data_moved", DISK, "The data folder has moved since the restore. Nothing was moved. Put the setting back, then try again.", [MODULE];
    RESTORE_INTERRUPTED, "restore_interrupted", OTHER, "The restore worker is no longer running and did not report an outcome.";
    RESTORE_NAME_TAKEN, "restore_name_taken", DISK, "Something else already uses a name the restore needs.", [OCCUPIED_PATH, UNDO_PATH, STAGE_PATH, AFFECTED_MODULE];
    RESTORE_OPEN, "restore_open", WAIT, "The account already has an open restore on this computer.";
    RESTORE_RECORD_UNREADABLE, "restore_record_unreadable", DISK, "CortexKit could not record or verify a local folder operation.", [UNDO_PATH, STAGE_PATH, AFFECTED_MODULE];
    RESTORE_RUNNING, "restore_running", WAIT, "Another worker already has the restore record locked.";
    RESUME_NOT_ALLOWED, "resume_not_allowed", OTHER, "The restore cannot go on from its current state.";
    REVIEW_TOO_LONG, "review_too_long", PERMISSION, "The restore would delete more things than one question can show.";
    RUN_UNKNOWN, "run_unknown", DEFECT, "The service could not verify the selected restore run.";
    SERVICE_UNAVAILABLE, "service_unavailable", OTHER, "The CortexKit service could not be reached or did not confirm an operation.";
    SETTINGS_UNAVAILABLE, "settings_unavailable", SETTINGS, "This CortexKit cannot apply settings from the confirmed restore plan.";
    SPACE_UNKNOWN, "space_unknown", DISK, "CortexKit could not measure or represent the disk space needed for a restore.";
    START_TIMED_OUT, "start_timed_out", WAIT, "This part did not finish starting with the restored data.";
    STILL_WRITING, "still_writing", WAIT, "This part's program from an earlier attempt still changes its data.";
    TOO_MANY_FONSOS, "too_many_fonsos", PERMISSION, "The restore would delete more Fonsos than the person can review by name.";
    UNDO_NOT_ALLOWED, "undo_not_allowed", OTHER, "The restore has nothing that can be taken back now.";
    UPDATE_FIRST, "update_first", UPDATE, "An installed program or service needs an update before the restore can proceed.", [PARTS];
    UPDATE_REQUIRED, "update_required", UPDATE, "An installed part is too old for a format in the backup.";
    WRONG_ACCOUNT, "wrong_account", SIGN_IN, "The selected backup belongs to a different account.";
}
