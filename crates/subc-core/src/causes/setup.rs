use super::Definition;
use cortexkit_causes::Group;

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
pub const OTHER_INSTALLER_RUNNING: Definition = Definition::new(
    "other_installer_running",
    Group::WAIT,
    "Another installer is changing this installation. Wait for it to finish and try again.",
);

pub const DEFINITIONS: &[Definition] =
    &[DOWNLOAD_DAMAGED, INSTALLER_TOO_NEW, OTHER_INSTALLER_RUNNING];
