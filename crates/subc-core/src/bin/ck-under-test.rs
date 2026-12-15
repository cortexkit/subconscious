#![forbid(unsafe_code)]

mod doctor_cli {
    pub(crate) fn test_settings() -> (Option<std::ffi::OsString>, bool) {
        let (github_api, fail_sigterm) = super::ck::doctor_cli::test_settings();
        (
            std::env::var_os("CK_DOCTOR_TEST_GITHUB_API").or(github_api),
            std::env::var_os("CK_TEST_FAIL_SIGTERM_REGISTRATION").is_some() || fail_sigterm,
        )
    }
}

// Both CLI binaries use the same implementation and forbid unsafe code.
#[path = "ck.rs"]
mod ck;

fn main() {
    ck::main();
}

#[cfg(not(target_os = "linux"))]
use ck::stack_cli;

#[cfg(target_os = "linux")]
mod stack_cli {
    use std::time::Duration;
    use subc_core::stack::{LoginStartPolicy, Stack, StackResult, WindowCheck};

    const _: () = assert!(
        matches!(env!("CARGO_BIN_NAME").as_bytes(), b"ck-under-test"),
        "only ck-under-test may approve presence for a stack fixture"
    );

    pub(crate) fn start(
        stack: Stack,
        timeout: Duration,
        window: impl FnOnce() -> WindowCheck,
    ) -> StackResult {
        if std::env::var_os("CK_TEST_STACK_VECTOR_PRESENCE").is_some_and(|value| value == "1") {
            // Check the installed service binding without showing a desktop
            // prompt for approval to start the fixture stack.
            stack
                .lock("ck stack start")
                .map_or_else(StackResult::refused, |locked| {
                    locked.start(timeout, LoginStartPolicy::Update, window)
                })
        } else {
            super::ck::stack_cli::start(stack, timeout, window)
        }
    }
}
