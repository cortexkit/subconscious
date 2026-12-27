use std::{ffi::OsString, io};

use subc_core::setup::{
    presentation::{write_first_download, SetupStream},
    run_desktop_bootstrap,
};

use super::{parent_window_value, CONTINUE_DESKTOP_SETUP, EXPECT_BOOTSTRAP_ARCHIVE, PARENT_WINDOW};

pub(super) const BOOTSTRAP_DESKTOP: &str = "--bootstrap-desktop";

pub(super) struct DesktopBootstrap {
    parent_window: Option<String>,
}

impl DesktopBootstrap {
    pub(super) fn parse(tail: &[OsString]) -> Option<Self> {
        let mut stream = false;
        let mut bootstrap = false;
        let mut parent_window = None;
        let mut args = tail.iter();
        while let Some(arg) = args.next() {
            match arg.to_str()? {
                "--stream" if !stream => stream = true,
                BOOTSTRAP_DESKTOP if !bootstrap => bootstrap = true,
                PARENT_WINDOW if cfg!(windows) && parent_window.is_none() => {
                    parent_window = Some(parent_window_value(args.next()?)?.to_owned());
                }
                _ => return None,
            }
        }
        (stream && bootstrap).then_some(Self { parent_window })
    }

    /// Build the installed invocation from the verified signed ZIP digest, not
    /// the digest of the executable extracted from it. A continued setup has no
    /// new archive to compare with.
    fn child_argv(&self, archive_sha256: Option<&str>) -> Vec<OsString> {
        let mut args = vec!["setup".into(), "--stream".into()];
        if let Some(parent_window) = &self.parent_window {
            args.extend([PARENT_WINDOW.into(), OsString::from(parent_window)]);
        }
        match archive_sha256 {
            Some(sha256) => args.extend([EXPECT_BOOTSTRAP_ARCHIVE.into(), OsString::from(sha256)]),
            None => args.push(CONTINUE_DESKTOP_SETUP.into()),
        }
        args
    }

    pub(super) fn run(self) -> i32 {
        match run_desktop_bootstrap(
            env!("CARGO_BIN_NAME") == "ck-under-test",
            |archive| self.child_argv(archive),
            &mut |done, total| write_first_download(&mut io::stdout(), done, total),
        ) {
            Ok(code) => code,
            Err(error) => {
                let stream = SetupStream::new(io::stdout(), None, false, false);
                stream.start(None);
                stream.error_with_detail(
                    error.code(),
                    &error.sentence(),
                    error.retry(),
                    error.detail(),
                    &error.causes(),
                );
                stream.finish(i32::from(error.exit_code()))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_desktop_bootstrap_child_argv_is_fixed() {
        let archive = "a0bcdef9".repeat(8);
        let request = DesktopBootstrap::parse(&["--stream".into(), "--bootstrap-desktop".into()])
            .expect("the explicit first-install syntax must parse");
        assert_eq!(
            request.child_argv(Some(&archive)),
            ["setup", "--stream", "--expect-bootstrap-archive", &archive]
        );
        assert_eq!(
            request.child_argv(None),
            ["setup", "--stream", "--continue-desktop-setup"]
        );

        let windows_request = DesktopBootstrap {
            parent_window: Some("0042".into()),
        };
        assert_eq!(
            windows_request.child_argv(Some(&archive)),
            [
                "setup",
                "--stream",
                "--parent-window",
                "0042",
                "--expect-bootstrap-archive",
                &archive,
            ]
        );
        assert_eq!(
            windows_request.child_argv(None),
            [
                "setup",
                "--stream",
                "--parent-window",
                "0042",
                "--continue-desktop-setup",
            ]
        );
    }
}
