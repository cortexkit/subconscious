use super::{new, Definition};
use cortexkit_causes::{Cause, Group, StaticValueSpec, Value, ValueType};

const SYSTEM: &[StaticValueSpec] = &[
    StaticValueSpec::choice("system", &["macos", "linux"]),
    StaticValueSpec::new("has", ValueType::Name).optional(),
    StaticValueSpec::new("needs", ValueType::Name).optional(),
];

const DRAIN_MODULE: StaticValueSpec =
    StaticValueSpec::thing("module", cortexkit_causes::ThingOf::MODULE);
const DRAIN_COUNT: StaticValueSpec = StaticValueSpec::new("count", ValueType::Count);
const DRAIN_LEFT: StaticValueSpec = StaticValueSpec::new("left", ValueType::Name);
const DRAIN_TIME: Definition = Definition::new(
    "drain_time",
    Group::WAIT,
    "A duration in seconds or minutes, with a singular or plural unit.",
)
.with_values(&[
    DRAIN_COUNT,
    StaticValueSpec::choice("unit", &["second", "minute"]),
]);
const DRAIN_WORK_COUNT: Definition = Definition::new("drain_work_count", Group::WAIT,
    "A count of turns, workers, consultations, side questions, automations, summaries, or items of other work.")
    .with_values(&[DRAIN_COUNT, StaticValueSpec::choice("kind", &["chat", "worker", "consultation", "side_question", "automation", "summary", "other"])]);
const DRAIN_WORK_MORE: Definition =
    Definition::new("drain_work_more", Group::WAIT, "{count} more").with_values(&[DRAIN_COUNT]);
const DRAIN_WAIT_NAMED: Definition = Definition::new("drain_wait_named", Group::WAIT,
    "{module} waits for the current step of {work} before it restarts. It has been running for {age}; {left} are left at most. Name the oldest answer or tool call when its phase is known.")
    .with_values(&[DRAIN_MODULE, StaticValueSpec::new("work", ValueType::Name),
        StaticValueSpec::choice("phase", &["answer", "tool", "other"]), StaticValueSpec::new("age", ValueType::Name), DRAIN_LEFT]);
const DRAIN_WAIT_GENERAL: Definition = Definition::new(
    "drain_wait_general",
    Group::WAIT,
    "{module} finishes the work it's doing before it restarts. {left} are left at most.",
)
.with_values(&[DRAIN_MODULE, DRAIN_LEFT]);
const DRAIN_WAIT_LEGACY: Definition = Definition::new(
    "drain_wait_legacy",
    Group::WAIT,
    "{module} finishes the work it's doing before it restarts. This can take up to {limit}.",
)
.with_values(&[
    StaticValueSpec::new("module", ValueType::Name),
    StaticValueSpec::new("limit", ValueType::Name),
]);
const DRAIN_PRESS_R: Definition =
    Definition::new("drain_press_r", Group::WAIT, "Press R to restart it now.");
const DRAIN_RESTARTING_NOW: Definition = Definition::new(
    "drain_restarting_now",
    Group::WAIT,
    "Restarting {module} now. Only what it is writing is written again.",
)
.with_values(&[DRAIN_MODULE]);

pub const ALREADY_OPENED: Definition = Definition::new(
    "already_opened",
    Group::OTHER,
    "The app was opened once already and the installer no longer has the download. Open the installed app yourself.",
);
pub const APP_BEING_PLACED: Definition = Definition::new(
    "app_being_placed",
    Group::WAIT,
    "Another command is putting the waiting version in place. Wait for it to finish.",
);
pub const APP_DID_NOT_OPEN: Definition = Definition::new(
    "app_did_not_open",
    Group::OTHER,
    "The app passed the checks but did not open. Try opening it again.",
);
pub const APP_FILES_DIFFER: Definition = Definition::new(
    "app_files_differ",
    Group::OTHER,
    "The installed app files differ from the checked download. Repair the installation before opening the app.",
);
pub const APP_IS_OPEN: Definition = Definition::new(
    "app_is_open",
    Group::WAIT,
    "The app or one of its helpers is still running. Close it so the new version can be installed.",
);
pub const APP_NOT_PLACED: Definition = Definition::new(
    "app_not_placed",
    Group::OTHER,
    "The waiting version could not be put in place. Check the update and try again.",
);
pub const APP_STATE_UNKNOWN: Definition = Definition::new(
    "app_state_unknown",
    Group::OTHER,
    "The installer cannot tell whether the app is running and leaves it alone. The next update can try again.",
);

pub const DOWNLOAD_DAMAGED: Definition = Definition::new(
    "download_damaged",
    Group::CONNECTION,
    "The download is damaged or differs from the release list. Download it again.",
);
pub const INSTALLER_TOO_NEW: Definition = Definition::new(
    "installer_too_new",
    Group::WAIT,
    "The available release is older than this installer can use. Try again later.",
);
pub const DOWNLOAD_MISSING: Definition = Definition::new(
    "download_missing",
    Group::NOT_FOUND,
    "The installer no longer has the download to check the app against. Open the installed app yourself.",
);
pub const OTHER_APP_IN_THE_WAY: Definition = Definition::new(
    "other_app_in_the_way",
    Group::OTHER,
    "The app in the installer's way was not installed by CortexKit. Move it aside before trying again.",
);
pub const OTHER_COPY_IS_OPEN: Definition = Definition::new(
    "other_copy_is_open",
    Group::OTHER,
    "Another copy of the app is open. Quit that copy and try again.",
);
pub const OTHER_INSTALLATION: Definition = Definition::new(
    "other_installation",
    Group::OTHER,
    "The checks found a different installation from the one that was just set up. Open the app yourself.",
);
pub const OTHER_INSTALLER_RUNNING: Definition = Definition::new(
    "other_installer_running",
    Group::WAIT,
    "Another installer is changing this installation. Wait for it to finish and try again.",
);
pub const RELEASE_WITHDRAWN: Definition = Definition::new(
    "release_withdrawn",
    Group::UPDATE,
    "The waiting version is no longer offered. The next update brings the current release.",
);
pub const SIGNATURE_NOT_ACCEPTED: Definition = Definition::new(
    "signature_not_accepted",
    Group::OTHER,
    "The installed app did not pass its signature or identity check. Repair the installation before opening the app.",
);
pub const SYSTEM_TOO_OLD: Definition = Definition::new(
    "system_too_old",
    Group::UPDATE,
    "The system is too old for this release. Update the system or use a supported computer.",
)
.with_values(SYSTEM);
pub const TOOK_TOO_LONG: Definition = Definition::new(
    "took_too_long",
    Group::WAIT,
    "Checking the app took too long, so it was not opened. Try again.",
);
pub const DOWNLOAD_FAILED: Definition = Definition::new(
    "download_failed", Group::CONNECTION,
    "A release download did not finish. Check the connection and any more specific reason, then try again.",
);
pub const CLOCK_WRONG: Definition = Definition::new(
    "network_clock_wrong",
    Group::CONNECTION,
    "This computer's clock may be wrong. Set the clock, then try again.",
)
.with_values(&[StaticValueSpec::new("at", ValueType::Time).optional()]);
pub const LIST_NOT_USABLE: Definition = Definition::new(
    "list_not_usable", Group::PROVIDER,
    "The release list is missing, unverified, or unusable. Try again when a usable release is available.",
);
pub const COMPUTER_NOT_SUPPORTED: Definition = Definition::new(
    "computer_not_supported",
    Group::OTHER,
    "There is no release for this kind of computer. Use a supported computer.",
);
pub const INTEL_PACKAGES_PENDING: Definition = Definition::new(
    "intel_packages_pending",
    Group::PROVIDER,
    "CortexKit for Intel Macs is coming, but some parts do not have downloads yet.",
)
.with_values(PART_NAMES);
pub const INTEL_LOCAL_AI_UNAVAILABLE: Definition = Definition::new(
    "intel_local_ai_unavailable",
    Group::PROVIDER,
    "The Local AI Engine needs a Mac with Apple silicon. Search finds words here, and speech goes to a provider.",
);
pub const DISK_TOO_FULL: Definition = Definition::new(
    "disk_too_full",
    Group::DISK,
    "There is not enough room to save the files. Free some space before trying again.",
)
.with_values(&[StaticValueSpec::new("needed", ValueType::Size).optional()]);
pub const FILES_NOT_SAVED: Definition = Definition::new(
    "files_not_saved", Group::DISK,
    "A file needed for the installation could not be saved. Check that the installer can write its files, then try again.",
);
pub const OTHER_CK_IN_THE_WAY: Definition = Definition::new(
    "other_ck_in_the_way", Group::OTHER,
    "There is already a copy of the command that Setup did not install. Move it aside before trying again.",
);
pub const FOLDER_HAS_UNKNOWN_FILES: Definition = Definition::new(
    "folder_has_unknown_files", Group::OTHER,
    "The install folder is not empty and Setup does not recognize it as an installation it can continue.",
).with_values(&[StaticValueSpec::new("folder", ValueType::Name).optional()]);
pub const SETUP_DID_NOT_START: Definition = Definition::new(
    "setup_did_not_start", Group::DEFECT,
    "Setup could not start on this computer. Try again and check the log or ask for help if it still fails.",
);
pub const PLAN_CHANGED: Definition = Definition::new(
    "plan_changed", Group::OTHER,
    "The approved plan no longer matches this installation. Review the current plan before trying again.",
).with_values(&[StaticValueSpec::choice("earlier_update", &["finished", "put_back"]).optional()]);
pub const NOT_INSTALLED: Definition = Definition::new(
    "not_installed",
    Group::NOT_FOUND,
    "CortexKit is not set up on this computer yet. Finish Setup, then try again.",
);
pub const SERVICE_NOT_RUNNING: Definition = Definition::new(
    "service_not_running",
    Group::CONNECTION,
    "The CortexKit service is not running on this computer. Start it, then try again.",
);
pub const INSTALLATION_NEEDS_REPAIR: Definition = Definition::new(
    "installation_needs_repair",
    Group::OTHER,
    "This installation needs repair before Setup can change it. Repair it and try again.",
);
pub const BOOTSTRAP_RELEASE_MISMATCH: Definition = Definition::new(
    "bootstrap_release_mismatch", Group::OTHER,
    "Setup could not match the installation to the release it expected. Start with a current installer.",
);
pub const VAULT_WAITS_FOR_PASSWORD: Definition = Definition::new(
    "vault_waits_for_password",
    Group::VAULT_LOCKED,
    "The vault is locked. Unlock it before trying again.",
);
pub const VAULT_DID_NOT_RESTART: Definition = Definition::new(
    "vault_did_not_restart",
    Group::OTHER,
    "The vault was stopped and did not restart. Check the log and try to start it again.",
);
pub const UPDATE_RUN_NOT_FOUND: Definition = Definition::new(
    "update_run_not_found",
    Group::NOT_FOUND,
    "The update run is no longer available. Check the latest update instead.",
);
pub const UPDATE_STOP_TOO_LATE: Definition = Definition::new(
    "update_stop_too_late",
    Group::UPDATE,
    "The update passed the point where it can be stopped without changes. Let it finish.",
);
pub const UPDATE_ALREADY_ENDED: Definition = Definition::new(
    "update_already_ended",
    Group::UPDATE,
    "This update has already ended. Check how it finished.",
);
pub const UPDATE_DID_NOT_START: Definition = Definition::new(
    "update_did_not_start", Group::OTHER,
    "The updater did not report a run that could be followed. Check the latest update before trying again.",
);
const PART_NAMES: &[StaticValueSpec] = &[StaticValueSpec::new("parts", ValueType::Names)];
pub const PARTS_ARE_NEEDED: Definition = Definition::new(
    "parts_are_needed",
    Group::INPUT,
    "The selection omits parts that are required. Include those parts to continue.",
)
.with_values(PART_NAMES);
pub const PARTS_CANNOT_BE_CHOSEN: Definition = Definition::new(
    "parts_cannot_be_chosen",
    Group::INPUT,
    "The selection contains parts that this setup does not offer. Leave them out to continue.",
)
.with_values(PART_NAMES);
pub(crate) const REMOTE_BUILDS_DESCRIPTION: &str =
    "Runs builds and tests on CortexKit's build servers. Your account needs access to them.";
pub const REMOTE_BUILDS_DETAIL: Definition = Definition::new(
    "remote_builds_detail",
    Group::OTHER,
    REMOTE_BUILDS_DESCRIPTION,
);
pub(crate) const CHAT_BOTS_DESCRIPTION: &str =
    "Lets your Fonsos answer in Slack, Discord and Telegram.";
pub const CHAT_BOTS_DETAIL: Definition =
    Definition::new("chat_bots_detail", Group::OTHER, CHAT_BOTS_DESCRIPTION);
pub const SETUP_PART_FAILED: Definition = Definition::new(
    "setup_part_failed",
    Group::OTHER,
    "Setup could not finish this part. Check the setup log for what stopped it.",
);
pub const SETUP_PART_LIMITED: Definition = Definition::new(
    "setup_part_limited",
    Group::OTHER,
    "This part has limited use after setup. Check its status to see what is still needed.",
);
pub const SETUP_PART_SKIPPED: Definition = Definition::new(
    "setup_part_skipped",
    Group::OTHER,
    "Setup left this part alone. Check the installation before trying to change it again.",
);
pub const ADMINISTRATOR_NEEDED: Definition = Definition::new(
    "administrator_needed",
    Group::PERMISSION,
    "The current account cannot make this change. An administrator on this computer can finish it.",
);
pub const OPERATOR_SETUP_LEFT_FOR_LATER: Definition = Definition::new(
    "operator_setup_left_for_later",
    Group::OTHER,
    "The person left the last setup step for later. Run setup again when ready to finish it.",
);
pub const OPERATOR_SETUP_NOT_FINISHED: Definition = Definition::new(
    "operator_setup_not_finished",
    Group::OTHER,
    "The last setup step could not finish. Check what still needs to be set up and try again.",
);
pub const ACCOUNT_HAS_NO_PASSWORD: Definition = Definition::new(
    "account_has_no_password", Group::SIGN_IN,
    "The local account has no password that can be used to confirm changes. Set one before trying again.",
);
pub const OPERATOR_INSTALL_TIMED_OUT: Definition = Definition::new(
    "operator_install_timed_out", Group::WAIT,
    "Setup stopped installing a required program after waiting too long. Wait a little and try again.",
);
pub const PROTECTION_TURNED_OFF: Definition = Definition::new(
    "protection_turned_off", Group::SETTINGS,
    "Settings protection was turned off on this computer. Turn it on if settings changes should wait for approval.",
);
pub const PROTECTION_NEEDS_REVIEW: Definition = Definition::new(
    "protection_needs_review",
    Group::SETTINGS,
    "Settings protection is off because this installation needs review before it can be turned on.",
);
pub const PROTECTION_CANNOT_CONFIRM: Definition = Definition::new(
    "protection_cannot_confirm", Group::PERMISSION,
    "Settings protection is off because this computer cannot yet ask for confirmation. Finish setting up confirmation first.",
);
pub const PROTECTION_NOT_ENABLED: Definition = Definition::new(
    "protection_not_enabled",
    Group::SETTINGS,
    "The service could not turn on settings protection. Check the settings and try again.",
);
pub const NOT_APPROVED: Definition = Definition::new(
    "not_approved",
    Group::PERMISSION,
    "A change did not have approval. Review the change before trying to apply it.",
);
pub const APPROVAL_TIMED_OUT: Definition = Definition::new(
    "approval_timed_out",
    Group::PERMISSION,
    "Nobody answered the confirmation question in time. Try again when somebody can answer it.",
);
pub const SAFETY_LEVEL_UNAVAILABLE: Definition = Definition::new(
    "safety_level_unavailable", Group::PERMISSION,
    "The safety level could not be changed from here. Make the change from an app that can ask for confirmation.",
);
pub const SAFETY_LEVEL_FAILED: Definition = Definition::new(
    "safety_level_failed",
    Group::SETTINGS,
    "The chosen safety level could not be saved. Check the settings and try again.",
);
pub const SETTINGS_CHANGE_REFUSED: Definition = Definition::new(
    "settings_change_refused", Group::PERMISSION,
    "The service did not recognize the caller as allowed to change settings. Use the account that runs the service.",
);
const MODULE: &[StaticValueSpec] = &[StaticValueSpec::thing(
    "module",
    cortexkit_causes::ThingOf::MODULE,
)];
const MODULE_WITH_DATA: &[StaticValueSpec] = &[
    StaticValueSpec::thing("module", cortexkit_causes::ThingOf::MODULE),
    StaticValueSpec::choice("data_updated", &["yes", "no"]),
];
pub const NEW_VERSION_PUT_BACK: Definition = Definition::new(
    "new_version_put_back", Group::UPDATE,
    "The new version did not work here, so the part went back to its old version. Try a later release.",
).with_values(MODULE);
pub const NEW_VERSION_NOT_RUNNING: Definition = Definition::new(
    "new_version_not_running", Group::UPDATE,
    "The new version is installed but does not work here. Check the part; when its data changed the old version cannot read it.",
).with_values(MODULE_WITH_DATA);
pub const NEW_VERSION_NOT_PROVED: Definition = Definition::new(
    "new_version_not_proved",
    Group::UPDATE,
    "The updater could not confirm that the new version works. Start the update again to check it.",
)
.with_values(MODULE);
pub const OLD_VERSION_KEPT: Definition = Definition::new(
    "old_version_kept", Group::UPDATE,
    "The update left this part at its old version. Check why the update stopped before trying again.",
);
pub const PART_NOT_RUNNING: Definition = Definition::new(
    "part_not_running",
    Group::OTHER,
    "A part still does not work after the update. Check it to see what is wrong.",
)
.with_values(MODULE);
pub const PART_CANNOT_BE_USED: Definition = Definition::new(
    "part_cannot_be_used", Group::OTHER,
    "An updated part cannot be used yet because a part that it needs is unavailable. Check which parts are running.",
);
pub const BACKUP_NOT_POSSIBLE: Definition = Definition::new(
    "backup_not_possible", Group::DISK,
    "The update could not make a backup. Check the reason before choosing whether to update without a backup.",
);
pub const PERMISSIONS_WENT_BACK: Definition = Definition::new(
    "permissions_went_back", Group::PERMISSION,
    "The update restored an earlier copy of a permissions database. Review permissions that may have come back.",
);
pub const UPDATE_FAILED: Definition = Definition::new(
    "update_failed",
    Group::UPDATE,
    "No part kept its updated version. Check the reason and try again later.",
);
const UPDATE_PARTS: &[StaticValueSpec] = &[
    StaticValueSpec::new("updated", ValueType::Names).optional(),
    StaticValueSpec::new("not_updated", ValueType::Names).optional(),
];
pub const UPDATE_NOT_FINISHED: Definition = Definition::new(
    "update_not_finished", Group::UPDATE,
    "The update did not finish and parts may be at different versions. Start it again to finish the update.",
).with_values(UPDATE_PARTS);
pub const CORE_UPDATE_INCOMPLETE: Definition = Definition::new(
    "core_update_incomplete", Group::UPDATE,
    "The CortexKit service is updated, but the ck command still has the old version. Start the update again to finish it.",
).with_values(UPDATE_PARTS);
pub const CANNOT_VERIFY: Definition = Definition::new(
    "cannot_verify", Group::PERMISSION,
    "Nobody could be asked to verify the change, so nothing was approved. Check that confirmation works, then try again.",
);
pub const RELEASE_LIST_TOO_OLD: Definition = Definition::new(
    "release_list_too_old",
    Group::PROVIDER,
    "The release list is out of date. Wait for a current list before updating.",
);
pub const RELEASE_NOT_PUBLISHED: Definition = Definition::new(
    "release_not_published",
    Group::PROVIDER,
    "The update has not been published completely for this system. Try again later.",
);
pub const INSTALL_RECORDS_UNREADABLE: Definition = Definition::new(
    "install_records_unreadable", Group::DISK,
    "The updater could not read what was installed on the computer. Check the installation before updating.",
);
pub const UPDATE_PLAN_NOT_POSSIBLE: Definition = Definition::new(
    "update_plan_not_possible", Group::OTHER,
    "The updater could not make a safe plan for this installation. Check the installation before trying again.",
);
pub const SERVICE_NOT_INSTALLED_BY_SETUP: Definition = Definition::new(
    "service_not_installed_by_setup",
    Group::UPDATE,
    "CortexKit Setup did not install this service, so ck cannot update it. Starting the update again will not help.",
);
pub const UPDATE_RECOVERY_FAILED: Definition = Definition::new(
    "update_recovery_failed", Group::UPDATE,
    "The updater could not finish recovering an earlier update. Try again and check the log if it still fails.",
);
pub const UPDATE_RECOVERED: Definition = Definition::new(
    "update_recovered", Group::UPDATE,
    "The updater finished or undid the earlier update that stopped. Continue with the remaining updates.",
);
pub const MODULE_WAITS_FOR_APPROVAL: Definition = Definition::new(
    "module_waits_for_approval", Group::PERMISSION,
    "The service will not start this version of a part until the person approves it. Review the waiting change.",
).with_values(MODULE);
pub const MODULE_RELEASE_WITHDRAWN: Definition = Definition::new(
    "module_release_withdrawn", Group::UPDATE,
    "The service will not start this version of a part because the release was withdrawn. Wait for a newer release.",
).with_values(MODULE);
pub const MODULE_NEEDS_SERVICE_UPDATE: Definition = Definition::new(
    "module_needs_service_update", Group::UPDATE,
    "This part needs a newer version of the service that the update has not put in place. Update the service first.",
).with_values(MODULE);

pub const DEFINITIONS: &[Definition] = &[
    DRAIN_TIME,
    DRAIN_WORK_COUNT,
    DRAIN_WORK_MORE,
    DRAIN_WAIT_NAMED,
    DRAIN_WAIT_GENERAL,
    DRAIN_WAIT_LEGACY,
    DRAIN_PRESS_R,
    DRAIN_RESTARTING_NOW,
    ALREADY_OPENED,
    APP_BEING_PLACED,
    APP_DID_NOT_OPEN,
    APP_FILES_DIFFER,
    APP_IS_OPEN,
    APP_NOT_PLACED,
    APP_STATE_UNKNOWN,
    DOWNLOAD_DAMAGED,
    DOWNLOAD_MISSING,
    INSTALLER_TOO_NEW,
    OTHER_APP_IN_THE_WAY,
    OTHER_COPY_IS_OPEN,
    OTHER_INSTALLATION,
    OTHER_INSTALLER_RUNNING,
    RELEASE_WITHDRAWN,
    SIGNATURE_NOT_ACCEPTED,
    SYSTEM_TOO_OLD,
    TOOK_TOO_LONG,
    DOWNLOAD_FAILED,
    CLOCK_WRONG,
    LIST_NOT_USABLE,
    COMPUTER_NOT_SUPPORTED,
    INTEL_PACKAGES_PENDING,
    INTEL_LOCAL_AI_UNAVAILABLE,
    DISK_TOO_FULL,
    FILES_NOT_SAVED,
    OTHER_CK_IN_THE_WAY,
    FOLDER_HAS_UNKNOWN_FILES,
    SETUP_DID_NOT_START,
    PLAN_CHANGED,
    NOT_INSTALLED,
    SERVICE_NOT_RUNNING,
    INSTALLATION_NEEDS_REPAIR,
    BOOTSTRAP_RELEASE_MISMATCH,
    VAULT_WAITS_FOR_PASSWORD,
    VAULT_DID_NOT_RESTART,
    UPDATE_RUN_NOT_FOUND,
    UPDATE_STOP_TOO_LATE,
    UPDATE_ALREADY_ENDED,
    UPDATE_DID_NOT_START,
    PARTS_ARE_NEEDED,
    PARTS_CANNOT_BE_CHOSEN,
    REMOTE_BUILDS_DETAIL,
    CHAT_BOTS_DETAIL,
    SETUP_PART_FAILED,
    SETUP_PART_LIMITED,
    SETUP_PART_SKIPPED,
    ADMINISTRATOR_NEEDED,
    OPERATOR_SETUP_LEFT_FOR_LATER,
    OPERATOR_SETUP_NOT_FINISHED,
    ACCOUNT_HAS_NO_PASSWORD,
    OPERATOR_INSTALL_TIMED_OUT,
    PROTECTION_TURNED_OFF,
    PROTECTION_NEEDS_REVIEW,
    PROTECTION_CANNOT_CONFIRM,
    PROTECTION_NOT_ENABLED,
    NOT_APPROVED,
    APPROVAL_TIMED_OUT,
    SAFETY_LEVEL_UNAVAILABLE,
    SAFETY_LEVEL_FAILED,
    SETTINGS_CHANGE_REFUSED,
    NEW_VERSION_PUT_BACK,
    NEW_VERSION_NOT_RUNNING,
    NEW_VERSION_NOT_PROVED,
    OLD_VERSION_KEPT,
    PART_NOT_RUNNING,
    PART_CANNOT_BE_USED,
    BACKUP_NOT_POSSIBLE,
    PERMISSIONS_WENT_BACK,
    UPDATE_FAILED,
    UPDATE_NOT_FINISHED,
    CORE_UPDATE_INCOMPLETE,
    CANNOT_VERIFY,
    RELEASE_LIST_TOO_OLD,
    RELEASE_NOT_PUBLISHED,
    INSTALL_RECORDS_UNREADABLE,
    UPDATE_PLAN_NOT_POSSIBLE,
    SERVICE_NOT_INSTALLED_BY_SETUP,
    UPDATE_RECOVERY_FAILED,
    UPDATE_RECOVERED,
    MODULE_WAITS_FOR_APPROVAL,
    MODULE_RELEASE_WITHDRAWN,
    MODULE_NEEDS_SERVICE_UPDATE,
];

pub fn system_too_old(system: &str, has: Option<String>, needs: Option<String>) -> Cause {
    let mut cause = new(SYSTEM_TOO_OLD).with_value("system", Value::choice(system));
    if let Some(has) = has {
        cause = cause.with_value("has", Value::name(has));
    }
    if let Some(needs) = needs {
        cause = cause.with_value("needs", Value::name(needs));
    }
    cause
}

pub fn for_module(definition: Definition, id: &str, name: &str) -> Cause {
    new(definition).with_value("module", Value::thing_named(id, name))
}
