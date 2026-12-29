//! Blocking OS authentication for the daemon, isolated from module SDKs.
//!
//! The caller must run both [`prompt`] and [`Withdraw::withdraw`] off its async
//! executor. Publish the withdraw handle promptly: a timeout or disconnect may
//! already have happened while the operating system was being initialized.

#![deny(unsafe_code)]

use std::{sync::Arc, time::Instant};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
pub mod polkit;
mod quick_decline;
mod readiness;
pub use readiness::{password_is_unknown, readiness, Readiness};
#[cfg(windows)]
mod windows;

/// The meaning assigned to an error returned by LocalAuthentication.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalAuthenticationFailure {
    Declined,
    NoPresence,
    ProviderError,
}

/// `reason` of [`Outcome::ProviderErrorWithReason`]: this account has no password,
/// and the system's question needs one. Asking again can't help before the person
/// has set a password.
pub const ACCOUNT_WITHOUT_PASSWORD: &str = "account_without_password";

/// `reason` of [`Outcome::ProviderErrorWithReason`]: the question was shown and
/// ended without the right password, and without the system saying that the person
/// closed it. That is no "no", so it must not count as one.
pub const NOT_AUTHENTICATED: &str = "not_authenticated";

/// Only an explicit OS authorization approves a request.
/// Authorization without an interactive prompt is reported separately.
/// Treat unknown outcomes as provider unavailability, never approval.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Outcome {
    Approved,
    /// The OS authorized the request without asking a person to authenticate.
    /// Linux reports this for policy-rule grants from its polkit preflight.
    AuthorizedWithoutPrompt,
    Declined,
    ProviderError,
    ProviderErrorWithReason {
        reason: &'static str,
    },
    NoPresence,
    UnsupportedPlatform,
    /// The per-user Linux policy must be installed by an administrator.
    SetupRequired,
    LocalAuthenticationError {
        failure: LocalAuthenticationFailure,
        domain: String,
        code: isize,
    },
}

/// Convert a LocalAuthentication callback into an outcome without depending on
/// macOS bindings, so its fail-closed error mapping is exercised on every host.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn local_authentication_outcome(success: bool, error: Option<(&str, isize)>) -> Outcome {
    let Some((domain, code)) = error else {
        return if success {
            Outcome::Approved
        } else {
            Outcome::ProviderError
        };
    };

    // LAErrorDomain and the LAError codes, written out so the mapping compiles
    // and is tested on hosts without the macOS bindings.
    const LA_ERROR_DOMAIN: &str = "com.apple.LocalAuthentication";
    const AUTHENTICATION_FAILED: isize = -1;
    const USER_CANCEL: isize = -2;
    // The system cancelled the prompt, as it does while the screen is locked.
    const SYSTEM_CANCEL: isize = -4;
    const NOT_INTERACTIVE: isize = -1004;
    let failure = if !success && domain == LA_ERROR_DOMAIN {
        match code {
            AUTHENTICATION_FAILED | USER_CANCEL => LocalAuthenticationFailure::Declined,
            SYSTEM_CANCEL | NOT_INTERACTIVE => LocalAuthenticationFailure::NoPresence,
            _ => LocalAuthenticationFailure::ProviderError,
        }
    } else {
        LocalAuthenticationFailure::ProviderError
    };

    Outcome::LocalAuthenticationError {
        failure,
        domain: domain.to_string(),
        code,
    }
}

/// `text` as the reason in the macOS prompt. macOS writes "<program> is trying
/// to " in front of a reason and a period behind it, so a sentence loses its
/// capital letter and its closing period or question mark there. A first word
/// with more capitals, like a product's name, stays as it is.
///
/// Linux and Windows show a text as a sentence of its own, see [`own_sentence`].
#[cfg(any(target_os = "macos", test))]
pub(crate) fn reason_behind_program_name(text: &str) -> String {
    let text = text.strip_suffix(['.', '?']).unwrap_or(text);
    let word = text.split(char::is_whitespace).next().unwrap_or_default();
    let mut letters = word.chars();
    let sentence_case = letters.next().is_some_and(char::is_uppercase)
        && word.chars().nth(1).is_some_and(char::is_lowercase)
        && !letters.any(char::is_uppercase);
    if !sentence_case {
        return text.to_owned();
    }
    let mut rest = text.chars();
    let first = rest.next().into_iter().flat_map(char::to_lowercase);
    first.chain(rest).collect()
}

/// `text` as the sentence that Windows and Linux show by itself. A caller may
/// have written it to go on behind the words of macOS ("approve a request
/// …"), so it gets its capital letter here. A first word with a capital or
/// another sign in it, like a program's name or path, stays as it is.
#[cfg(any(windows, target_os = "linux", test))]
pub(crate) fn own_sentence(text: &str) -> String {
    let word = text.split(char::is_whitespace).next().unwrap_or_default();
    if !word.chars().all(char::is_lowercase) {
        return text.to_owned();
    }
    let mut rest = text.chars();
    let first = rest.next().into_iter().flat_map(char::to_uppercase);
    first.chain(rest).collect()
}

/// What it means that Windows refused the password typed into its credential
/// prompt. `error` is the Win32 error code of that sign-in, if it had one.
///
/// Windows never signs an account without a password in this way, not even when
/// the person rightly types nothing, and answers with an error of its own. That is
/// not a "no". The same error also stands for other restrictions of an account,
/// for example the hours in which it may sign in, but Windows checks those only
/// after the right password. So the error alone proves nothing, and
/// `error_with_nothing` asks Windows about a sign-in with an empty password: an
/// account that has one is refused for the wrong password then. It's asked only
/// if it can decide, because such a refusal counts as a failed sign-in.
#[cfg(any(windows, test))]
pub(crate) fn refused_password_outcome(
    error: Option<u32>,
    error_with_nothing: impl FnOnce() -> Option<u32>,
) -> Outcome {
    // Written out, so that this compiles and is tested without the Windows bindings.
    const ERROR_ACCOUNT_RESTRICTION: Option<u32> = Some(1327);
    if error == ERROR_ACCOUNT_RESTRICTION && error_with_nothing() == ERROR_ACCOUNT_RESTRICTION {
        Outcome::ProviderErrorWithReason {
            reason: ACCOUNT_WITHOUT_PASSWORD,
        }
    } else {
        Outcome::Declined
    }
}

/// May be invoked from another blocking thread, including during setup.
pub trait Withdraw: Send + Sync + 'static {
    fn withdraw(&self);
}

/// The program on this computer that a question belongs to, proven to be that
/// process by the caller. It must belong to the account that asks.
#[cfg(target_os = "linux")]
#[derive(Debug)]
pub struct Program {
    pub pid: u32,
    /// Field 22 of `/proc/<pid>/stat`.
    pub start_time: u64,
    /// The kernel's handle of that process. Not opened here from the pid.
    pub pidfd: std::os::fd::OwnedFd,
}

type Publish = Box<dyn FnOnce(Arc<dyn Withdraw>) + Send>;

/// Whether this program may ask the person at this computer. A program built
/// for tests may not: whoever sits there didn't start the test, and a yes would
/// be given to it. Set `SUBC_TEST_REAL_PROMPT=1` to try a real prompt by hand.
fn may_ask() -> bool {
    let may = !cfg!(feature = "test-support")
        || std::env::var_os("SUBC_TEST_REAL_PROMPT").is_some_and(|value| value == "1");
    if !may {
        tracing::warn!("a test build asks nobody; set SUBC_TEST_REAL_PROMPT=1 for a real prompt");
    }
    may
}

/// Show the sentence and wait for the OS result without an app owner. Write it
/// as a sentence of its own, with a capital letter. macOS puts "<program> is
/// trying to" in front of it, and there this function adapts the first letter
/// and the closing mark.
/// Use [`prompt_with_owner`] to associate the prompt with a Windows app window.
pub fn prompt(text: &str, publish: Box<dyn FnOnce(Arc<dyn Withdraw>) + Send>) -> Outcome {
    prompt_with_owner(text, None, publish)
}

/// Like [`prompt`], for an app that has a window. The optional Windows
/// HWND is borrowed; the caller keeps it alive, and presence never destroys it.
/// Other platforms ignore it. No result is cached; `publish` runs at most once.
pub fn prompt_with_owner(
    text: &str,
    owner: Option<u64>,
    publish: Box<dyn FnOnce(Arc<dyn Withdraw>) + Send>,
) -> Outcome {
    prompt_with_deadline(text, owner, None, publish)
}

/// Like [`prompt_with_owner`], for a caller that will withdraw at `deadline`.
/// This function does not end a prompt at the deadline; the caller still does.
///
/// A decline within 1.2 seconds is most likely a key meant for the window that
/// had the focus before. The same prompt is then shown once more, and its
/// outcome is returned whatever it is. No second prompt appears after a
/// withdrawal or with less than two seconds left before `deadline`. The handle
/// given to `publish` covers both prompts.
pub fn prompt_with_deadline(
    text: &str,
    owner: Option<u64>,
    deadline: Option<Instant>,
    publish: Box<dyn FnOnce(Arc<dyn Withdraw>) + Send>,
) -> Outcome {
    if !may_ask() {
        return Outcome::NoPresence;
    }
    quick_decline::prompt_again_after_quick_decline(
        text,
        deadline,
        &Instant::now,
        publish,
        |text, before_prompt, publish| show_once(text, owner, before_prompt, publish),
    )
}

/// Show an already-worded macOS reason without adapting it as a standalone sentence.
#[cfg(target_os = "macos")]
pub fn prompt_with_system_reason(
    reason: &str,
    deadline: Option<Instant>,
    publish: Box<dyn FnOnce(Arc<dyn Withdraw>) + Send>,
) -> Outcome {
    if !may_ask() {
        return Outcome::NoPresence;
    }
    quick_decline::prompt_again_after_quick_decline(
        reason,
        deadline,
        &Instant::now,
        publish,
        |text, before_prompt, publish| macos::prompt(text, true, before_prompt, publish),
    )
}

/// Languages preferred by the account whose operating system shows the prompt.
#[cfg(target_os = "macos")]
pub fn system_languages() -> Vec<String> {
    objc2_foundation::NSLocale::preferredLanguages()
        .to_vec()
        .iter()
        .map(|tag| tag.to_string())
        .collect()
}

/// The current account's Windows display language (not its number/date locale).
#[cfg(windows)]
pub fn system_languages() -> Vec<String> {
    windows::display_language().into_iter().collect()
}

/// Like [`prompt_with_deadline`], for a question that `program` asked for. It
/// appears where that program runs: in the desktop's window, or in the terminal
/// for which `pkttyagent` was started. If the program's session can't ask at
/// all, the question is asked as if this process had it itself.
#[cfg(target_os = "linux")]
pub fn prompt_for_program(
    text: &str,
    program: &Program,
    deadline: Option<Instant>,
    publish: Box<dyn FnOnce(Arc<dyn Withdraw>) + Send>,
) -> Outcome {
    if !may_ask() {
        return Outcome::NoPresence;
    }
    quick_decline::prompt_again_after_quick_decline(
        text,
        deadline,
        &Instant::now,
        publish,
        |text, before_prompt, publish| linux::prompt(text, Some(program), before_prompt, publish),
    )
}

/// Show one prompt with the current system's provider.
fn show_once(
    text: &str,
    owner: Option<u64>,
    before_prompt: quick_decline::BeforePrompt<'_>,
    publish: Publish,
) -> Outcome {
    #[cfg(not(windows))]
    let _ = owner;
    #[cfg(target_os = "macos")]
    return macos::prompt(text, false, before_prompt, publish);
    #[cfg(windows)]
    return windows::prompt(text, owner, before_prompt, publish);
    #[cfg(target_os = "linux")]
    return linux::prompt(text, None, before_prompt, publish);
    #[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
    {
        let _ = (text, before_prompt, publish);
        Outcome::UnsupportedPlatform
    }
}

/// The Windows pre-check is deliberately a function of only these two facts.
/// Failure to find Hello alone still permits the secure-desktop fallback.
pub fn no_presence(hello_available: bool, input_desktop_available: bool) -> bool {
    !hello_available && !input_desktop_available
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "test-support")]
    #[test]
    fn a_test_build_asks_nobody() {
        let asked = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let shown = std::sync::Arc::clone(&asked);
        let outcome = prompt(
            "A test must not ask this",
            Box::new(move |_| shown.store(true, std::sync::atomic::Ordering::SeqCst)),
        );
        assert_eq!(outcome, Outcome::NoPresence);
        assert!(!asked.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[test]
    fn a_reason_reads_on_behind_the_program_name_that_macos_writes() {
        for (text, reason) in [
            (
                "Update the CortexKit service without a restart — requested by ~/.local/bin/ck",
                "update the CortexKit service without a restart — requested by ~/.local/bin/ck",
            ),
            (
                "Allow ~/.local/bin/ck to restart modules, until it disconnects?",
                "allow ~/.local/bin/ck to restart modules, until it disconnects",
            ),
            (
                "Trust an app.\nApp: ~/Alfonso.app\nOnly approve your own",
                "trust an app.\nApp: ~/Alfonso.app\nOnly approve your own",
            ),
            ("Über alles entscheiden.", "über alles entscheiden"),
            ("CortexKit asks", "CortexKit asks"),
            ("USB access", "USB access"),
            ("", ""),
        ] {
            assert_eq!(reason_behind_program_name(text), reason);
        }
    }

    #[test]
    fn windows_and_linux_show_a_sentence_with_its_capital_letter() {
        for (text, sentence) in [
            (
                "approve a request from Notes: delete a note (requested by Alfonso)",
                "Approve a request from Notes: delete a note (requested by Alfonso)",
            ),
            (
                "Update the CortexKit service",
                "Update the CortexKit service",
            ),
            ("über alles entscheiden", "Über alles entscheiden"),
            ("ck-example wants to start", "ck-example wants to start"),
            ("~/bin/ck wants to start", "~/bin/ck wants to start"),
            ("", ""),
        ] {
            assert_eq!(own_sentence(text), sentence);
        }
    }

    #[test]
    fn a_modules_question_keeps_its_words_on_macos() {
        let text =
            "approve a request from Notes: Delete Every note. Really? (requested by Alfonso)";
        assert_eq!(reason_behind_program_name(text), text);
    }

    #[test]
    fn windows_precheck_covers_all_four_combinations() {
        assert!(no_presence(false, false));
        assert!(!no_presence(false, true));
        assert!(!no_presence(true, false));
        assert!(!no_presence(true, true));
    }

    #[test]
    fn windows_refusing_an_empty_password_by_rule_means_there_is_no_password() {
        assert_eq!(
            refused_password_outcome(Some(1327), || Some(1327)),
            Outcome::ProviderErrorWithReason {
                reason: "account_without_password"
            }
        );
    }

    #[test]
    fn a_restricted_account_that_has_a_password_stays_a_decline() {
        for (case, with_nothing) in [("wrong password", Some(1326)), ("no Win32 code", None)] {
            assert_eq!(
                refused_password_outcome(Some(1327), || with_nothing),
                Outcome::Declined,
                "{case}"
            );
        }
    }

    #[test]
    fn every_other_password_that_windows_refuses_stays_a_decline() {
        for (case, error) in [
            ("wrong password", Some(1326)),
            ("sign-in hours", Some(1328)),
            ("expired password", Some(1330)),
            ("disabled account", Some(1331)),
            ("expired account", Some(1793)),
            ("password must be changed", Some(1907)),
            ("locked account", Some(1909)),
            ("no Win32 code", None),
        ] {
            // A second failed sign-in could lock the account.
            let outcome = refused_password_outcome(error, || panic!("{case}: asked again"));
            assert_eq!(outcome, Outcome::Declined, "{case}");
        }
    }

    #[test]
    fn local_authentication_error_mapping_is_fail_closed() {
        let domain = "com.apple.LocalAuthentication";
        let cases = [
            ("success", true, None, Outcome::Approved),
            (
                "user cancel",
                false,
                Some((domain, -2)),
                Outcome::LocalAuthenticationError {
                    failure: LocalAuthenticationFailure::Declined,
                    domain: domain.into(),
                    code: -2,
                },
            ),
            (
                "authentication failed",
                false,
                Some((domain, -1)),
                Outcome::LocalAuthenticationError {
                    failure: LocalAuthenticationFailure::Declined,
                    domain: domain.into(),
                    code: -1,
                },
            ),
            (
                "system cancel",
                false,
                Some((domain, -4)),
                Outcome::LocalAuthenticationError {
                    failure: LocalAuthenticationFailure::NoPresence,
                    domain: domain.into(),
                    code: -4,
                },
            ),
            (
                "not interactive",
                false,
                Some((domain, -1004)),
                Outcome::LocalAuthenticationError {
                    failure: LocalAuthenticationFailure::NoPresence,
                    domain: domain.into(),
                    code: -1004,
                },
            ),
            (
                "unknown code",
                false,
                Some((domain, 123)),
                Outcome::LocalAuthenticationError {
                    failure: LocalAuthenticationFailure::ProviderError,
                    domain: domain.into(),
                    code: 123,
                },
            ),
            (
                "a cancel code from another error domain",
                false,
                Some(("NSOSStatusErrorDomain", -2)),
                Outcome::LocalAuthenticationError {
                    failure: LocalAuthenticationFailure::ProviderError,
                    domain: "NSOSStatusErrorDomain".into(),
                    code: -2,
                },
            ),
        ];

        for (case, success, error, expected) in cases {
            assert_eq!(
                local_authentication_outcome(success, error),
                expected,
                "{case}"
            );
        }
        assert_eq!(
            local_authentication_outcome(true, Some((domain, -4))),
            Outcome::LocalAuthenticationError {
                failure: LocalAuthenticationFailure::ProviderError,
                domain: domain.into(),
                code: -4,
            },
            "a success flag paired with an error must not approve"
        );
        assert_eq!(
            local_authentication_outcome(false, None),
            Outcome::ProviderError,
            "a failure without an error remains unavailable"
        );
    }

    #[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
    #[test]
    fn unsupported_platform_never_publishes_a_prompt() {
        assert_eq!(
            prompt(
                "approve a request from module: write (requested by a local program)",
                Box::new(|_| { panic!("unsupported platforms must not create a prompt") })
            ),
            Outcome::UnsupportedPlatform
        );
    }
}
