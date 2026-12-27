use std::{
    io::{self, IsTerminal, Read},
    path::Path,
    sync::{mpsc, Arc},
    thread,
};

use serde::Serialize;
use subc_presence::{LocalAuthenticationFailure, Outcome, Withdraw};

pub(crate) type Publish = Box<dyn FnOnce(Arc<dyn Withdraw>) + Send>;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Confirmation {
    Approved,
    Declined,
    Cancelled,
    Unavailable,
}

impl Confirmation {
    pub(super) fn fields(self) -> serde_json::Value {
        use subc_core::causes::{doctor::*, new};
        let fields = serde_json::json!({"outcome":self});
        let definition = match self {
            Self::Approved => return fields,
            Self::Declined => VERIFY_DECLINED,
            Self::Cancelled => VERIFY_CANCELLED,
            Self::Unavailable => VERIFY_UNAVAILABLE,
        };
        super::stream::with_cause(
            fields,
            new(definition).with_started(cortexkit_causes::Started::NO),
        )
    }
}

pub(super) const PROMPT_TARGET_LIMIT: usize = 3;

pub(super) fn batch_prompt(
    prefix: &str,
    count: usize,
    mut label: impl FnMut(usize, usize) -> String,
) -> String {
    // Use the operator prompt's 200-character budget, measured in UTF-16
    // units so an astral character cannot take extra space on Windows.
    const LIMIT: usize = 200;
    let shown = count.min(PROMPT_TARGET_LIMIT);
    let suffix = if count > shown {
        format!(" and {} more?", count - shown)
    } else {
        "?".into()
    };
    let budget = (LIMIT - prefix.encode_utf16().count() - suffix.len() - 2 * (shown - 1)) / shown;
    let mut prompt = prefix.to_owned();
    for index in 0..shown {
        if index != 0 {
            prompt.push_str(", ");
        }
        prompt.push_str(&label(index, budget));
    }
    prompt.push_str(&suffix);
    prompt
}

pub(super) fn prompt_label(text: &str, budget: usize) -> String {
    if text.encode_utf16().count() <= budget {
        return text.to_owned();
    }
    let mut remaining = budget - 1;
    let head = text.chars().take_while(|c| {
        let Some(next) = remaining.checked_sub(c.len_utf16()) else {
            return false;
        };
        remaining = next;
        true
    });
    head.chain(Some('…')).collect()
}

#[cfg(test)]
#[test]
fn doctor_confirmation_shortens_long_labels_without_dropping_targets() {
    let prompt = batch_prompt("Confirm: ", 7, |index, budget| {
        prompt_label(&format!("target-{index}-{}", "💡".repeat(100)), budget)
    });
    for index in 0..3 {
        assert!(prompt.contains(&format!("target-{index}")));
    }
    assert!(!prompt.contains("target-3"));
    assert_eq!(prompt.matches('…').count(), 3);
    assert!(prompt.ends_with(" and 4 more?"));
    assert!(prompt.encode_utf16().count() <= 200);
}

pub(super) fn confirm(text: &str, owner: Option<u64>) -> Confirmation {
    confirm_fix(text, owner, None)
}

pub(super) fn confirm_fix(text: &str, owner: Option<u64>, withdraw: Option<&Path>) -> Confirmation {
    let text = text.to_owned();
    let _terminal = subc_client_rs::terminal_confirm::enable();
    wait(
        // A typed password must reach the question. Only an app closes stdin to
        // cancel; at a terminal, Ctrl-C does it.
        (withdraw.is_none() && !io::stdin().is_terminal()).then(io::stdin),
        withdraw,
        move |publish| subc_presence::prompt_with_owner(&text, owner, publish),
    )
}

pub(super) fn confirm_full(
    text: &str,
    owner: Option<u64>,
    interrupt: &subc_core::doctor::Interrupt,
) -> Confirmation {
    let text = text.to_owned();
    let _terminal = subc_client_rs::terminal_confirm::enable();
    wait_with_interrupt(None::<io::Empty>, None, Some(interrupt), move |publish| {
        subc_presence::prompt_with_owner(&text, owner, publish)
    })
}

// Stdin EOF and a talk's withdraw file can cancel, but cannot give consent.
pub(super) fn wait(
    input: Option<impl Read + Send + 'static>,
    withdraw: Option<&Path>,
    prompt: impl FnOnce(Publish) -> Outcome + Send + 'static,
) -> Confirmation {
    wait_with_interrupt(input, withdraw, None, prompt)
}

pub(crate) fn wait_with_interrupt(
    input: Option<impl Read + Send + 'static>,
    withdraw: Option<&Path>,
    interrupt: Option<&subc_core::doctor::Interrupt>,
    prompt: impl FnOnce(Publish) -> Outcome + Send + 'static,
) -> Confirmation {
    enum Signal {
        Closed,
        Published(Arc<dyn Withdraw>),
        Finished(Outcome),
    }

    let withdrawn = || {
        interrupt.is_some_and(|interrupt| interrupt.signal().is_some())
            || withdraw.is_some_and(|path| !matches!(path.try_exists(), Ok(false)))
    };
    if withdrawn() {
        return Confirmation::Cancelled;
    }
    let (send, receive) = mpsc::channel();
    if let Some(mut input) = input {
        let eof = send.clone();
        if thread::Builder::new()
            .name("doctor-stdin".into())
            .spawn(move || {
                let _ = io::copy(&mut input, &mut io::sink());
                let _ = eof.send(Signal::Closed);
            })
            .is_err()
        {
            return Confirmation::Unavailable;
        }
    }
    if thread::Builder::new()
        .name("doctor-presence".into())
        .spawn(move || {
            let result = prompt(Box::new({
                let send = send.clone();
                move |handle| {
                    let _ = send.send(Signal::Published(handle));
                }
            }));
            let _ = send.send(Signal::Finished(result));
        })
        .is_err()
    {
        return Confirmation::Unavailable;
    }

    let mut handle = None;
    let mut closed = false;
    loop {
        let signal = if withdraw.is_some() || interrupt.is_some() {
            match receive.recv_timeout(super::nested::POLL) {
                Ok(signal) => Some(signal),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => return Confirmation::Unavailable,
            }
        } else {
            match receive.recv() {
                Ok(signal) => Some(signal),
                Err(_) => return Confirmation::Unavailable,
            }
        };
        closed |= withdrawn();
        match signal {
            Some(Signal::Closed) => closed = true,
            Some(Signal::Published(published)) => handle = Some(published),
            Some(Signal::Finished(_)) if closed => return Confirmation::Cancelled,
            Some(Signal::Finished(Outcome::Approved)) => return Confirmation::Approved,
            Some(Signal::Finished(
                Outcome::Declined
                | Outcome::LocalAuthenticationError {
                    failure: LocalAuthenticationFailure::Declined,
                    ..
                },
            )) => return Confirmation::Declined,
            Some(Signal::Finished(_)) => return Confirmation::Unavailable,
            None => (),
        }
        if closed {
            if let Some(handle) = handle.take() {
                handle.withdraw();
                // The credential fallback may not return even after withdrawal.
                // Leave the prompt thread detached so the CLI can write end and exit.
                return Confirmation::Cancelled;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    struct Input(mpsc::Receiver<()>);

    impl Read for Input {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            self.0.recv().unwrap();
            Ok(0)
        }
    }

    struct FixtureWithdraw(mpsc::Sender<()>);

    impl Withdraw for FixtureWithdraw {
        fn withdraw(&self) {
            self.0.send(()).unwrap();
        }
    }

    #[test]
    fn doctor_stream_fix_presence_uses_only_explicit_approval() {
        for (outcome, expected) in [
            (Outcome::Approved, Confirmation::Approved),
            (Outcome::Declined, Confirmation::Declined),
            (Outcome::AuthorizedWithoutPrompt, Confirmation::Unavailable),
            (Outcome::NoPresence, Confirmation::Unavailable),
            (Outcome::SetupRequired, Confirmation::Unavailable),
            (Outcome::ProviderError, Confirmation::Unavailable),
            (Outcome::UnsupportedPlatform, Confirmation::Unavailable),
        ] {
            let (close, stdin) = mpsc::channel();
            assert_eq!(wait(Some(Input(stdin)), None, |_| outcome), expected);
            let _ = close.send(());
        }
    }

    #[test]
    fn doctor_presence_reports_local_authentication_declines() {
        use subc_presence::LocalAuthenticationFailure as Failure;

        for (failure, code, expected) in [
            (Failure::Declined, -1, Confirmation::Declined),
            (Failure::Declined, -2, Confirmation::Declined),
            (Failure::NoPresence, -4, Confirmation::Unavailable),
            (Failure::ProviderError, -9, Confirmation::Unavailable),
        ] {
            let outcome = Outcome::LocalAuthenticationError {
                failure,
                domain: "com.apple.LocalAuthentication".into(),
                code,
            };
            assert_eq!(wait(None::<io::Empty>, None, |_| outcome), expected);
        }
    }

    #[test]
    fn doctor_stream_fix_stdin_eof_withdraws_without_waiting_for_the_provider() {
        let (close, stdin) = mpsc::channel();
        let (published, ready) = mpsc::channel();
        let (withdraw, withdrawn) = mpsc::channel();
        let (release, provider) = mpsc::channel();
        let (send, result) = mpsc::channel();
        let wait_thread = thread::spawn(move || {
            let confirmation = wait(Some(Input(stdin)), None, move |publish| {
                publish(Arc::new(FixtureWithdraw(withdraw)));
                published.send(()).unwrap();
                // The provider can still report approval after withdrawal.
                let _ = provider.recv();
                Outcome::Approved
            });
            send.send(confirmation).unwrap();
        });
        let limit = Duration::from_secs(5);
        ready.recv_timeout(limit).unwrap();
        close.send(()).unwrap();
        withdrawn.recv_timeout(limit).unwrap();
        assert_eq!(result.recv_timeout(limit).unwrap(), Confirmation::Cancelled);
        release.send(()).unwrap();
        wait_thread.join().unwrap();
    }
}
