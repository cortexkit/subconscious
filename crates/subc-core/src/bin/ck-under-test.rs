#![forbid(unsafe_code)]
// The unit tests of this code run in `ck`. Here they would be the same tests a
// second time, in a program as large as `ck`.
#![cfg(not(test))]

mod doctor_cli {
    use std::{io, sync::Arc, thread, time::Duration};

    use subc_core::doctor::Interrupt;

    use super::ck::doctor_cli::presence::{self, Confirmation};

    const _: () = assert!(matches!(
        env!("CARGO_BIN_NAME").as_bytes(),
        b"ck-under-test"
    ));

    pub(crate) fn test_settings() -> (Option<std::ffi::OsString>, bool) {
        let (github_api, fail_sigterm) = super::ck::doctor_cli::test_settings();
        (
            std::env::var_os("CK_DOCTOR_TEST_GITHUB_API").or(github_api),
            std::env::var_os("CK_TEST_FAIL_SIGTERM_REGISTRATION").is_some() || fail_sigterm,
        )
    }

    pub(crate) fn confirm_full_check(
        text: &str,
        owner: Option<u64>,
        interrupt: &Interrupt,
    ) -> Confirmation {
        let answer = match std::env::var("CK_TEST_DOCTOR_FULL_PRESENCE").as_deref() {
            Ok("approve") => Some(subc_presence::Outcome::Approved),
            Ok("decline") => Some(subc_presence::Outcome::Declined),
            Ok("hold") => None,
            _ => return super::ck::doctor_cli::confirm_full_check(text, owner, interrupt),
        };
        presence::wait_with_interrupt(None::<io::Empty>, None, Some(interrupt), |publish| {
            if let Some(answer) = answer {
                return answer;
            }
            struct Release(thread::Thread);
            impl subc_presence::Withdraw for Release {
                fn withdraw(&self) {
                    // This file is written only if the simulated prompt really was withdrawn.
                    std::fs::write("full-prompt.withdrawn", []).unwrap();
                    self.0.unpark();
                }
            }
            publish(Arc::new(Release(thread::current())));
            std::fs::write("full-prompt.published", []).unwrap();
            thread::park_timeout(Duration::from_secs(15));
            subc_presence::Outcome::NoPresence
        })
    }
}

// Both CLI binaries use the same implementation and forbid unsafe code.
#[path = "ck.rs"]
mod ck;

fn main() {
    ck::main();
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod ck_upgrade_in_place {
    pub(crate) mod staged_clock {
        use std::time::Duration;
        use tokio::time::Instant;

        const _: () = assert!(matches!(
            env!("CARGO_BIN_NAME").as_bytes(),
            b"ck-under-test"
        ));

        pub(crate) fn deadline(wait: Duration) -> Instant {
            // Change only the RPC budget, not the clock that measures grant expiry.
            let override_ms = |variable: &str| {
                std::env::var(variable)
                    .ok()
                    .and_then(|value| value.parse::<u64>().ok())
                    .map(Duration::from_millis)
            };
            // The last look at what is running may also take longer than
            // shipped: a debug daemon on a busy runner starts slowly.
            if wait.as_secs() == 10 {
                let wait = override_ms("CK_FIXTURE_STAGED_SERVING_WAIT_MS").unwrap_or(wait);
                return crate::ck::ck_upgrade_in_place::staged_clock::deadline(wait);
            }
            let variable = match wait.as_secs() {
                300 => "CK_FIXTURE_STAGED_PREPARE_WAIT_MS",
                60 => "CK_FIXTURE_STAGED_POLL_WAIT_MS",
                _ => return crate::ck::ck_upgrade_in_place::staged_clock::deadline(wait),
            };
            let wait = override_ms(variable).map_or(wait, |shorter| wait.min(shorter));
            crate::ck::ck_upgrade_in_place::staged_clock::deadline(wait)
        }
    }
}

#[cfg(not(target_os = "linux"))]
use ck::stack_cli;

#[cfg(target_os = "linux")]
mod stack_cli {
    use std::time::Duration;
    use subc_core::stack::{
        LoginStartPolicy, RestartAnswer, RestartRequest, Stack, StackResult, WindowCheck,
    };

    const _: () = assert!(
        matches!(env!("CARGO_BIN_NAME").as_bytes(), b"ck-under-test"),
        "only ck-under-test may approve presence for a stack fixture"
    );

    fn person_agrees() -> bool {
        std::env::var_os("CK_TEST_STACK_VECTOR_PRESENCE").is_some_and(|value| value == "1")
    }

    pub(crate) fn request_restart(stack: &Stack) -> Result<RestartRequest, RestartAnswer> {
        if person_agrees() {
            stack.request_restart_unasked()
        } else {
            super::ck::stack_cli::request_restart(stack)
        }
    }

    pub(crate) fn start(
        stack: Stack,
        timeout: Duration,
        window: impl FnOnce() -> WindowCheck,
    ) -> StackResult {
        if person_agrees() {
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
