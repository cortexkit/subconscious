//! Errors from the small bootstrap that downloads and starts the installed `ck`.
//!
//! The stream needs a stable, person-facing class while logs and existing callers
//! retain the technical explanation. Keeping the class beside that explanation
//! avoids recovering either one by parsing display text.

use std::{borrow::Cow, error::Error, fmt, io, path::Path};

use super::{download_clock::ClockWrong, proxy};
use crate::causes::{self, setup as words};

/// What a person reads when another installer holds the install lock.
pub const SETUP_RUNNING: &str =
    "Another installer is changing this installation. Wait for it to finish, then try again.";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BootstrapErrorClass {
    DownloadFailed,
    /// Neither the built-in list nor the computer's knows who signed the
    /// server's certificate.
    UnknownCertificate,
    ListUnusable,
    SetupTooNew,
    DownloadDamaged,
    NoSpace,
    CannotWrite,
    UnsupportedComputer,
    IntelPackagesPending,
    IntelLocalAiUnavailable,
    OtherCk,
    OtherApp,
    /// Another installer command holds the install lock.
    SetupRunning,
    /// The install folder isn't one that this setup may use.
    UnknownFiles,
    SetupUnavailable,
}

#[derive(Debug, Eq, PartialEq)]
pub struct BootstrapError {
    class: BootstrapErrorClass,
    detail: String,
    folder: Option<String>,
    pending_parts: Vec<&'static str>,
    clock: Option<ClockWrong>,
}

impl BootstrapError {
    pub fn new(class: BootstrapErrorClass, detail: impl Into<String>) -> Self {
        Self {
            class,
            detail: detail.into(),
            folder: None,
            pending_parts: Vec::new(),
            clock: None,
        }
    }

    pub(super) fn intel_pending(parts: Vec<&'static str>) -> Self {
        Self {
            detail: parts.join(", "),
            pending_parts: parts,
            ..Self::new(BootstrapErrorClass::IntelPackagesPending, "")
        }
    }

    pub(super) fn clock_wrong(detail: impl Into<String>, clock: ClockWrong) -> Self {
        Self {
            clock: Some(clock),
            ..Self::new(BootstrapErrorClass::DownloadFailed, detail)
        }
    }

    pub fn local(detail: impl Into<String>) -> Self {
        Self::new(BootstrapErrorClass::CannotWrite, detail)
    }

    pub fn unavailable(detail: impl Into<String>) -> Self {
        Self::new(BootstrapErrorClass::SetupUnavailable, detail)
    }

    /// An error of the code that ordinary setup shares. It reports a second
    /// installer only in its text.
    pub fn install(detail: impl Into<String>) -> Self {
        let detail = detail.into();
        let class = if detail.starts_with(super::install_lock::BUSY) {
            BootstrapErrorClass::SetupRunning
        } else {
            BootstrapErrorClass::CannotWrite
        };
        Self::new(class, detail)
    }

    /// Preserve the operating-system cause through the journal's existing text
    /// boundary so a full disk is not reported as a generic permission failure.
    pub fn from_io(detail: impl Into<String>, error: &io::Error) -> Self {
        let class = if is_disk_full(error) {
            BootstrapErrorClass::NoSpace
        } else {
            BootstrapErrorClass::CannotWrite
        };
        Self::new(class, detail)
    }

    /// Install errors wrap several platform error types. Inspect their typed
    /// source chain rather than looking for an OS number in formatted text.
    pub fn from_cause(detail: impl Into<String>, mut error: &(dyn Error + 'static)) -> Self {
        loop {
            if let Some(error) = error.downcast_ref::<io::Error>() {
                return Self::from_io(detail, error);
            }
            match error.source() {
                Some(source) => error = source,
                None => return Self::local(detail),
            }
        }
    }

    pub fn with_context(self, context: impl FnOnce(&str) -> String) -> Self {
        Self {
            detail: context(&self.detail),
            ..self
        }
    }

    pub(super) fn with_install_folder(mut self, root: &Path) -> Self {
        if self.class == BootstrapErrorClass::UnknownFiles {
            self.folder = Some(super::components::display_home_path(root));
        }
        self
    }

    pub fn class(&self) -> BootstrapErrorClass {
        self.class
    }

    pub fn code(&self) -> &'static str {
        match self.class {
            BootstrapErrorClass::DownloadFailed | BootstrapErrorClass::UnknownCertificate => {
                "download_failed"
            }
            BootstrapErrorClass::ListUnusable => "list_unusable",
            BootstrapErrorClass::SetupTooNew => "setup_too_new",
            BootstrapErrorClass::DownloadDamaged => "download_damaged",
            BootstrapErrorClass::NoSpace => "no_space",
            BootstrapErrorClass::CannotWrite => "cannot_write",
            BootstrapErrorClass::UnsupportedComputer => "unsupported_computer",
            BootstrapErrorClass::IntelPackagesPending => "intel_packages_pending",
            BootstrapErrorClass::IntelLocalAiUnavailable => "intel_local_ai_unavailable",
            BootstrapErrorClass::OtherCk => "other_ck",
            BootstrapErrorClass::OtherApp => "other_app",
            BootstrapErrorClass::SetupRunning => "setup_running",
            BootstrapErrorClass::UnknownFiles | BootstrapErrorClass::SetupUnavailable => {
                "setup_unavailable"
            }
        }
    }

    pub fn cause(&self) -> cortexkit_causes::Cause {
        if let Some(clock) = &self.clock {
            return clock.cause();
        }
        use BootstrapErrorClass as Class;
        let cause = causes::new(match self.class {
            Class::DownloadFailed | Class::UnknownCertificate => words::DOWNLOAD_FAILED,
            Class::ListUnusable => words::LIST_NOT_USABLE,
            Class::SetupTooNew => words::INSTALLER_TOO_NEW,
            Class::DownloadDamaged => words::DOWNLOAD_DAMAGED,
            Class::NoSpace => words::DISK_TOO_FULL,
            Class::CannotWrite => words::FILES_NOT_SAVED,
            Class::UnsupportedComputer => words::COMPUTER_NOT_SUPPORTED,
            Class::IntelPackagesPending => words::INTEL_PACKAGES_PENDING,
            Class::IntelLocalAiUnavailable => words::INTEL_LOCAL_AI_UNAVAILABLE,
            Class::OtherCk => words::OTHER_CK_IN_THE_WAY,
            Class::OtherApp => words::OTHER_APP_IN_THE_WAY,
            Class::SetupRunning => words::OTHER_INSTALLER_RUNNING,
            Class::UnknownFiles => words::FOLDER_HAS_UNKNOWN_FILES,
            Class::SetupUnavailable => words::SETUP_DID_NOT_START,
        });
        if self.class == Class::IntelPackagesPending {
            return cause.with_value(
                "parts",
                cortexkit_causes::Value::names(
                    self.pending_parts
                        .iter()
                        .copied()
                        .take(cortexkit_causes::MAX_NAMES),
                    self.pending_parts.len() as u64,
                ),
            );
        }
        if let Some(folder) = self.folder.as_deref() {
            let named = cause
                .clone()
                .with_value("folder", cortexkit_causes::Value::name(folder));
            if named.check().is_ok() {
                return named;
            }
        }
        cause
    }

    pub fn sentence(&self) -> Cow<'static, str> {
        if self.class == BootstrapErrorClass::IntelPackagesPending {
            return super::intel::pending_sentence(&self.detail).into();
        }
        if let Some(clock) = &self.clock {
            return clock.sentence().into();
        }
        if self.class == BootstrapErrorClass::DownloadFailed {
            if let Some(proxy) = proxy::explained(&self.detail) {
                return format!("CortexKit couldn't be downloaded. {proxy}").into();
            }
        }
        self.class_sentence().into()
    }

    fn class_sentence(&self) -> &'static str {
        match self.class {
            BootstrapErrorClass::DownloadFailed => {
                "CortexKit couldn't be downloaded. Check the internet connection and try again."
            }
            BootstrapErrorClass::UnknownCertificate => {
                "CortexKit couldn't be downloaded. A program on this computer or in its network inspects encrypted connections, but its certificate can't be found on this computer's list. Ask the administrator to add it there, then try again."
            }
            BootstrapErrorClass::ListUnusable => {
                "CortexKit's download list can't be used right now. Try again later."
            }
            BootstrapErrorClass::SetupTooNew => {
                "This Alfonso Setup is newer than the CortexKit it can download. Try again later."
            }
            BootstrapErrorClass::DownloadDamaged => {
                "The download arrived damaged, so it was deleted. Try again."
            }
            BootstrapErrorClass::NoSpace => {
                "There isn't enough free space to set up CortexKit. Free some space and try again."
            }
            BootstrapErrorClass::CannotWrite => {
                "Setup couldn't save its files on this computer. Try again."
            }
            BootstrapErrorClass::UnsupportedComputer => {
                "CortexKit doesn't run on this kind of computer yet."
            }
            BootstrapErrorClass::IntelPackagesPending => unreachable!("pending parts are named"),
            BootstrapErrorClass::IntelLocalAiUnavailable => super::intel::ENGINE_NOT_AVAILABLE,
            BootstrapErrorClass::OtherCk => {
                "A program named ck that CortexKit didn't install is in the way. Move it aside, then try again. Setup changed nothing."
            }
            BootstrapErrorClass::OtherApp => {
                "An Alfonso app that CortexKit didn't install is in the way. Move it aside, then try again. Setup changed nothing."
            }
            BootstrapErrorClass::SetupRunning => SETUP_RUNNING,
            BootstrapErrorClass::UnknownFiles => {
                "CortexKit's folder on this computer holds files that Setup doesn't know, so it changed nothing."
            }
            // Unclassified failures still have a stable plain sentence; the old
            // technical explanation is available separately as `detail`.
            BootstrapErrorClass::SetupUnavailable => {
                "Setup couldn't start on this computer. Restart the computer, then open Alfonso Setup again."
            }
        }
    }

    pub fn retry(&self) -> bool {
        !matches!(
            self.class,
            BootstrapErrorClass::UnsupportedComputer
                | BootstrapErrorClass::UnknownFiles
                | BootstrapErrorClass::SetupUnavailable
        )
    }

    pub fn detail(&self) -> &str {
        &self.detail
    }
}

impl fmt::Display for BootstrapError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.detail)
    }
}

impl Error for BootstrapError {}

/// Ordinary setup keeps its public String error border. Only the desktop
/// bootstrap needs the additional class, so converting it must not alter text.
impl From<BootstrapError> for String {
    fn from(error: BootstrapError) -> Self {
        error.detail
    }
}

#[cfg(test)]
pub(in crate::setup) fn disk_full_error() -> io::Error {
    io::Error::from_raw_os_error(if cfg!(windows) { 112 } else { 28 })
}

fn is_disk_full(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::setup::{
        presentation::{write_first_download, SetupStream},
        DesktopBootstrapError,
    };
    use serde_json::Value;
    use std::{
        fs,
        path::{Path, PathBuf},
        sync::{Arc, Mutex},
    };

    #[derive(Clone, Default)]
    struct Capture(Arc<Mutex<Vec<u8>>>);

    impl io::Write for Capture {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn sample(class: BootstrapErrorClass, detail: &str) {
        let output = Capture::default();
        let stream = SetupStream::new(output.clone(), None, false, false);
        let error = DesktopBootstrapError::NoChange(
            BootstrapError::new(class, detail)
                .with_install_folder(Path::new("/example/state/cortexkit")),
        );
        stream.start(None);
        stream.error_with_detail(
            error.code(),
            &error.sentence(),
            error.retry(),
            error.detail(),
            &error.causes(),
        );
        assert_eq!(stream.finish(i32::from(error.exit_code())), 2);
        let recorded = String::from_utf8(output.0.lock().unwrap().clone()).unwrap();
        let events = recorded
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(events.len(), 3);
        assert_eq!(events[1]["type"], "error");
        assert_eq!(events[1]["code"], error.code());
        assert_eq!(events[1]["sentence"], &*error.sentence());
        assert_eq!(events[1]["retry"], error.retry());
        assert_eq!(events[1]["detail"], detail);

        let filename = format!("bootstrap-{}.jsonl", error.code().replace('_', "-"));
        compare_or_record(&filename, &recorded);
    }

    fn compare_or_record(filename: &str, recorded: &str) {
        let vectors =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vectors/ck-setup-stream-v1");
        if let Some(directory) = std::env::var_os("CK_RECORD_SETUP_STREAM") {
            fs::write(PathBuf::from(directory).join(filename), recorded).unwrap();
        } else {
            assert_eq!(
                recorded,
                fs::read_to_string(vectors.join(filename)).unwrap()
            );
        }
    }

    #[test]
    fn a_full_disk_is_found_below_other_errors() {
        #[derive(Debug)]
        struct Wrapped(Box<dyn Error + 'static>);
        impl std::fmt::Display for Wrapped {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("could not place a file")
            }
        }
        impl Error for Wrapped {
            fn source(&self) -> Option<&(dyn Error + 'static)> {
                Some(&*self.0)
            }
        }

        let full = io::Error::from(io::ErrorKind::StorageFull);
        let error = Wrapped(Box::new(Wrapped(Box::new(full))));
        assert_eq!(
            BootstrapError::from_cause("detail", &error).code(),
            "no_space"
        );
    }

    #[test]
    fn bootstrap_stream_samples_contain_every_new_code() {
        for (class, detail) in [
            (
                BootstrapErrorClass::DownloadFailed,
                "could not fetch the signed ck archive: the release source returned 503 Service Unavailable",
            ),
            (
                BootstrapErrorClass::ListUnusable,
                "the release index has no valid signature header",
            ),
            (
                BootstrapErrorClass::SetupTooNew,
                "the signed core release is older than this bootstrap",
            ),
            (
                BootstrapErrorClass::DownloadDamaged,
                "the downloaded ck archive does not match its signed SHA-256",
            ),
            (
                BootstrapErrorClass::NoSpace,
                "could not stage the ck archive: No space left on device (os error 28)",
            ),
            (
                BootstrapErrorClass::CannotWrite,
                "could not create private bootstrap staging: Permission denied (os error 13)",
            ),
            (
                BootstrapErrorClass::UnsupportedComputer,
                "this computer has no supported release",
            ),
            (
                BootstrapErrorClass::OtherCk,
                "refusal: first install at /example/state/cortexkit/cmd/ck: unexpected entry in first-install command directory",
            ),
            (
                BootstrapErrorClass::OtherApp,
                "Setup did not install ~/Applications/Alfonso.app, so it won't replace it. Move it aside, then try again. Nothing was changed.",
            ),
            (
                BootstrapErrorClass::SetupRunning,
                "refusal: another installer command (pid 4242, ck setup) is changing the install at /example/state/cortexkit; it still held /example/state/cortexkit/installer.lock after 30 s. Wait for it to finish and run the command again",
            ),
            (
                BootstrapErrorClass::UnknownFiles,
                "refusal: first install at /example/state/cortexkit/notes.txt: unexpected entry in first-install root; it can't be continued either: setup has no record of this installation",
            ),
        ] {
            sample(class, detail);
        }
    }

    /// The app that carries this `ck` shows the download, then follows the
    /// stream of the downloaded one, which starts with `start`.
    #[test]
    fn bootstrap_download_sample_goes_back_to_zero_and_ends_with_the_other_programs_start() {
        const TOTAL: u64 = 17_461_376;
        let output = Capture::default();
        for done in [0, 4_194_304, 0, 9_437_184, TOTAL] {
            write_first_download(&mut output.clone(), done, TOTAL);
        }
        SetupStream::new(output.clone(), None, false, false).start(Some("1.0"));
        let recorded = String::from_utf8(output.0.lock().unwrap().clone()).unwrap();
        let events = recorded
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(events.len(), 6);
        assert!(events[..5]
            .iter()
            .all(|event| event["type"] == "download" && event["seq"] == 0));
        assert_eq!(events[5]["type"], "start");
        assert_eq!(events[5]["seq"], 1);
        compare_or_record("bootstrap-download-progress.jsonl", &recorded);
    }

    #[test]
    fn disk_full_codes_have_their_own_retryable_class() {
        let code = if cfg!(windows) {
            112
        } else if cfg!(any(target_os = "linux", target_os = "android")) {
            122
        } else {
            69
        };
        assert_eq!(
            BootstrapError::from_io("full", &io::Error::from_raw_os_error(code)).class(),
            BootstrapErrorClass::NoSpace
        );
        assert_eq!(
            BootstrapError::from_io("denied", &io::Error::from_raw_os_error(5)).class(),
            BootstrapErrorClass::CannotWrite
        );
    }

    #[test]
    fn every_classified_sentence_is_short_plain_and_actionable() {
        for class in [
            BootstrapErrorClass::DownloadFailed,
            BootstrapErrorClass::UnknownCertificate,
            BootstrapErrorClass::ListUnusable,
            BootstrapErrorClass::SetupTooNew,
            BootstrapErrorClass::DownloadDamaged,
            BootstrapErrorClass::NoSpace,
            BootstrapErrorClass::CannotWrite,
            BootstrapErrorClass::UnsupportedComputer,
            BootstrapErrorClass::OtherCk,
            BootstrapErrorClass::OtherApp,
            BootstrapErrorClass::SetupRunning,
            BootstrapErrorClass::UnknownFiles,
            BootstrapErrorClass::SetupUnavailable,
        ] {
            let sentence = BootstrapError::new(class, "technical detail").sentence();
            assert!(sentence.chars().count() <= 300, "{class:?}: {sentence}");
            assert!(
                !sentence.contains(['\n', '\r', '/', '\\', '`']),
                "{class:?}: {sentence}"
            );
            assert!(!sentence.contains("ck setup"), "{class:?}: {sentence}");
        }
    }
}
