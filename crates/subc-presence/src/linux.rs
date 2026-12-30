//! One-shot authorization on the system bus; only our own reply grants anything.

use std::collections::HashMap;
use std::future::Future;
use std::os::fd::OwnedFd;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::task::{Context, Poll, Wake, Waker};
use std::time::{Duration, Instant};

use rustix::process::{geteuid, getpid, pidfd_open, PidfdFlags};
use zbus::blocking::connection::Builder;
use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::{Fd, Value};
use zbus::Address;

use crate::{polkit, quick_decline::BeforePrompt, Outcome, Program, Publish, Withdraw};

const AUTHORITY: &str = "org.freedesktop.PolicyKit1";
const AUTHORITY_PATH: &str = "/org/freedesktop/PolicyKit1/Authority";
const AUTHORITY_INTERFACE: &str = "org.freedesktop.PolicyKit1.Authority";
type Subject = (&'static str, HashMap<&'static str, Value<'static>>);
type Reply = ((bool, bool, HashMap<String, String>),);
/// For one answer of the bus itself, which has it ready. Without a limit, a bus that
/// hangs would hold every reader of `readiness` forever.
const BUS_ANSWER: Duration = Duration::from_secs(1);
const WITHDRAW_BUDGET: Duration = Duration::from_secs(5);
const WITHDRAW_RETRY_INTERVAL: Duration = Duration::from_millis(100);

fn authority(connection: &Connection) -> zbus::Result<Proxy<'_>> {
    Proxy::new(connection, AUTHORITY, AUTHORITY_PATH, AUTHORITY_INTERFACE)
}

fn connect_system_bus<T>(mut connect: impl FnMut(Address) -> zbus::Result<T>) -> zbus::Result<T> {
    // An address supplied by the caller does not establish system authority.
    connect("unix:path=/run/dbus/system_bus_socket".try_into()?)
        .or_else(|_| connect("unix:path=/var/run/dbus/system_bus_socket".try_into()?))
}

/// Whether polkit runs here or would be started for a question. This only asks
/// the bus, never polkit.
pub(crate) fn polkit_available() -> bool {
    let Ok(bus) = connect_system_bus(|address| {
        Builder::address(address)?
            .method_timeout(BUS_ANSWER)
            .build()
    }) else {
        return false;
    };
    let names = |method| {
        bus.call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            method,
            &(),
        )
        .and_then(|reply| reply.body().deserialize::<Vec<String>>())
        .is_ok_and(|names| names.iter().any(|name| name == AUTHORITY))
    };
    names("ListNames") || names("ListActivatableNames")
}

/// What the desktop's accounts service says about an account.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct AccountOnTheBus {
    pub(crate) name: String,
    /// Whether somebody could log in with a password.
    pub(crate) has_password: bool,
}

/// The name, `Locked` and `PasswordMode` of the interface
/// `org.freedesktop.Accounts.User`. The service sets `Locked` when the entry in
/// `/etc/shadow` begins with `!`, also for an account that never got a password.
type AccountProperties = (String, bool, i32);

const ACCOUNTS: &str = "org.freedesktop.Accounts";
const ACCOUNTS_USER: &str = "org.freedesktop.Accounts.User";
/// `PasswordMode` of an account that is let in without any password.
const PASSWORD_MODE_NONE: i32 = 2;
/// The service runs already where somebody is logged in at a desktop. Without its
/// answer, polkit still asks, and refuses an account that has no password.
const ACCOUNTS_BUDGET: Duration = Duration::from_millis(700);

/// Any account may read these properties, and asking changes nothing. `None`
/// without the service, as on most servers.
pub(crate) fn account_on_the_bus(uid: u32) -> Option<AccountOnTheBus> {
    let bus = connect_system_bus(|address| Builder::address(address)?.build()).ok()?;
    let deadline = Instant::now() + ACCOUNTS_BUDGET;
    poll_until(account_properties(bus.inner(), uid), deadline)?
        .ok()
        .map(account_from)
}

async fn account_properties(bus: &zbus::Connection, uid: u32) -> zbus::Result<AccountProperties> {
    let found = bus
        .call_method(
            Some(ACCOUNTS),
            "/org/freedesktop/Accounts",
            Some(ACCOUNTS),
            "FindUserById",
            &(i64::from(uid),),
        )
        .await?;
    let path: zbus::zvariant::OwnedObjectPath = found.body().deserialize()?;
    let property = async |name: &str| {
        let reply = bus
            .call_method(
                Some(ACCOUNTS),
                &path,
                Some("org.freedesktop.DBus.Properties"),
                "Get",
                &(ACCOUNTS_USER, name),
            )
            .await?;
        let value: zbus::zvariant::OwnedValue = reply.body().deserialize()?;
        zbus::Result::Ok(value)
    };
    Ok((
        String::try_from(property("UserName").await?)?,
        bool::try_from(property("Locked").await?)?,
        i32::try_from(property("PasswordMode").await?)?,
    ))
}

fn account_from((name, locked, mode): AccountProperties) -> AccountOnTheBus {
    AccountOnTheBus {
        name,
        has_password: !locked && mode != PASSWORD_MODE_NONE,
    }
}

#[derive(Default)]
struct State {
    withdrawn: bool,
    finished: bool,
    interactive: bool,
}

struct Pending {
    connection: Connection,
    id: String,
    state: Mutex<State>,
    finished: Condvar,
}

impl Withdraw for Pending {
    fn withdraw(&self) {
        withdraw_until(
            &self.state,
            &self.finished,
            WITHDRAW_BUDGET,
            |interactive, deadline| {
                let id = if interactive {
                    self.id.clone()
                } else {
                    format!("{}-probe", self.id)
                };
                // Use the checking connection, but deadline-bound the underlying
                // async cancellation call so an unresponsive authority cannot trap
                // this blocking worker. The prompt itself still awaits its reply.
                let _ = poll_until(
                    self.connection.inner().call_method(
                        Some(AUTHORITY),
                        AUTHORITY_PATH,
                        Some(AUTHORITY_INTERFACE),
                        "CancelCheckAuthorization",
                        &(id,),
                    ),
                    deadline,
                );
            },
        );
    }
}

struct WakeThread(std::thread::Thread);

impl Wake for WakeThread {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
}

/// Unlike the authorization check, cancellation must not wait forever for a
/// method reply. Dropping its future at the deadline leaves the checking
/// connection and the independently waiting authorization call alive.
fn poll_until<F: Future>(future: F, deadline: Instant) -> Option<F::Output> {
    let waker = Waker::from(Arc::new(WakeThread(std::thread::current())));
    let mut context = Context::from_waker(&waker);
    let mut future = std::pin::pin!(future);
    loop {
        let remaining = deadline.checked_duration_since(Instant::now())?;
        match future.as_mut().poll(&mut context) {
            Poll::Ready(result) => return Some(result),
            Poll::Pending => std::thread::park_timeout(remaining),
        }
    }
}

fn withdraw_until(
    state: &Mutex<State>,
    finished: &Condvar,
    budget: Duration,
    mut cancel: impl FnMut(bool, Instant),
) {
    let deadline = Instant::now() + budget;
    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
    guard.withdrawn = true;
    while !guard.finished && Instant::now() < deadline {
        let interactive = guard.interactive;
        drop(guard);
        // Cancellation may beat the initial method dispatch. Retry only within
        // the shared budget; withdrawn remains set even if the authority hangs.
        cancel(interactive, deadline);
        guard = state.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.finished {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            guard = finished
                .wait_timeout(guard, remaining.min(WITHDRAW_RETRY_INTERVAL))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
}

/// Whom polkit asks about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Asked {
    /// The program that the question belongs to.
    Program,
    /// This process.
    Own,
}

/// polkit's answer to one check.
#[derive(Clone, Copy, Debug, Default)]
struct Answer {
    authorized: bool,
    challenge: bool,
    dismissed: bool,
}

/// polkit's systemd session monitor takes the session a process belongs to. A
/// process outside any session, such as a user service or a terminal window on
/// GNOME, counts as part of the account's display session. The agent of that
/// session asks, or an agent registered for exactly this process.
/// See polkit 126, polkitbackendsessionmonitor-systemd.c:345-428 and
/// polkitbackendinteractiveauthority.c:1722-1787. The pidfd keeps the process
/// pinned, so that no session id from a caller has to be trusted.
fn subject(uid: u32, pid: u32, start_time: u64, pidfd: Option<OwnedFd>) -> Option<Subject> {
    // polkit 122 ignores pidfd; newer authorities prefer it when present
    // (polkit 126, polkitsubject.c:435-469). Carry both representations.
    let mut values = HashMap::from([
        ("uid", Value::from(i32::try_from(uid).ok()?)),
        ("pid", Value::from(pid)),
        ("start-time", Value::from(start_time)),
    ]);
    if let Some(pidfd) = pidfd {
        values.insert("pidfd", Value::from(Fd::from(pidfd)));
    }
    Some(("unix-process", values))
}

fn own_subject(uid: u32) -> Option<Subject> {
    let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
    let start_time = stat
        .rsplit_once(')')?
        .1
        .split_whitespace()
        .nth(19)?
        .parse()
        .ok()?;
    let pidfd = pidfd_open(getpid(), PidfdFlags::empty()).ok();
    subject(uid, std::process::id(), start_time, pidfd)
}

/// Ask polkit, first without and then with a question to the person.
///
/// When nobody was asked because the program's session has no agent, the same
/// question is asked once more about this process. That is how a command over
/// SSH on a computer with a desktop reaches the desktop's window. Only that
/// answer leads there: a wrong password, a closed window, a time limit and an
/// error all end the question.
fn ask(
    has_program: bool,
    rule: polkit::RuleState,
    before_prompt: BeforePrompt<'_>,
    set_interactive: &mut dyn FnMut(bool) -> bool,
    check: &mut dyn FnMut(Asked, bool) -> zbus::Result<Answer>,
) -> zbus::Result<Outcome> {
    let mut asked = if has_program {
        Asked::Program
    } else {
        Asked::Own
    };
    loop {
        if !set_interactive(false) {
            return Ok(Outcome::Declined);
        }
        let answer = check(asked, false)?;
        // A policy denial without a challenge asked nobody. Do not report
        // it as a person's refusal (e.g. a session-less headless service).
        if let Some(outcome) = polkit::preflight_outcome(answer.authorized, answer.challenge, rule)
        {
            return Ok(outcome);
        }
        if !before_prompt() || !set_interactive(true) {
            return Ok(Outcome::Declined);
        }
        let answer = check(asked, true)?;
        let outcome = polkit::outcome(answer.authorized, answer.challenge, answer.dismissed);
        if asked == Asked::Program && outcome == Outcome::NoPresence {
            asked = Asked::Own;
            continue;
        }
        return Ok(outcome);
    }
}

pub(crate) fn prompt(
    text: &str,
    program: Option<&Program>,
    before_prompt: BeforePrompt<'_>,
    publish: Publish,
) -> Outcome {
    prompt_as_user(geteuid().as_raw(), text, program, before_prompt, publish)
}

fn prompt_as_user(
    uid: u32,
    text: &str,
    program: Option<&Program>,
    before_prompt: BeforePrompt<'_>,
    publish: Publish,
) -> Outcome {
    // polkit 126, polkitbackendinteractiveauthority.c:1135-1139 grants root
    // subjects unconditionally, without authentication. Never treat that
    // shortcut as operator presence, even when an action file is installed.
    if uid == 0 {
        return Outcome::ProviderErrorWithReason {
            reason: "root_user",
        };
    }
    if text.is_empty() || text.contains('\0') {
        return Outcome::ProviderError;
    }
    let rule = polkit::rule_state(uid);
    if rule == polkit::RuleState::Missing {
        return Outcome::SetupRequired;
    }
    let Ok(connection) = connect_system_bus(|address| Builder::address(address)?.build()) else {
        return Outcome::ProviderError;
    };
    let Some(own) = own_subject(uid) else {
        return Outcome::ProviderError;
    };
    // Without its handle, a program can't be told from one that got its pid.
    let program = program.and_then(|program| {
        let pidfd = program.pidfd.try_clone().ok()?;
        subject(uid, program.pid, program.start_time, Some(pidfd))
    });
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let pending = Arc::new(Pending {
        connection,
        id: format!(
            "subc-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ),
        state: Mutex::new(State::default()),
        finished: Condvar::new(),
    });
    publish(pending.clone());
    let text = polkit::shown_text(&crate::own_sentence(text));
    // Without a desktop, only the terminal of the asking command can show this.
    let in_terminal = polkit::terminal_text(&text);
    let has_desktop = subc_os::login_session::has_graphical_session(uid);
    let result = authority(&pending.connection)
        .and_then(|proxy| {
            ask(
                program.is_some(),
                rule,
                before_prompt,
                &mut |interactive| {
                    let mut state = pending.state.lock().unwrap_or_else(|e| e.into_inner());
                    state.interactive = interactive;
                    !state.withdrawn
                },
                &mut |asked, interactive| {
                    let (subject, text) = match (asked, &program) {
                        (Asked::Program, Some(program)) if !has_desktop => (program, &in_terminal),
                        (Asked::Program, Some(program)) => (program, &text),
                        _ => (&own, &text),
                    };
                    let id = if interactive {
                        pending.id.clone()
                    } else {
                        format!("{}-probe", pending.id)
                    };
                    let ((authorized, challenge, details),): Reply = proxy.call(
                        "CheckAuthorization",
                        &(
                            subject,
                            polkit::action_id(uid),
                            polkit::details(text),
                            u32::from(interactive),
                            id,
                        ),
                    )?;
                    Ok(Answer {
                        authorized,
                        challenge,
                        dismissed: details.contains_key("polkit.dismissed"),
                    })
                },
            )
        })
        .unwrap_or(Outcome::ProviderError);
    let mut state = pending.state.lock().unwrap_or_else(|e| e.into_inner());
    state.finished = true;
    pending.finished.notify_all();
    if state.withdrawn {
        Outcome::Declined
    } else {
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_locked_or_absent_password_is_none() {
        let has_password = |locked, mode| account_from(("ada".into(), locked, mode)).has_password;
        assert!(has_password(false, 0));
        // The person sets a new one at the next login, and has one now.
        assert!(has_password(false, 1));
        assert!(!has_password(true, 0));
        assert!(!has_password(false, PASSWORD_MODE_NONE));
    }

    #[test]
    fn linux_presence_ignores_caller_system_bus_address() {
        const TEST: &str = "linux::tests::linux_presence_ignores_caller_system_bus_address";
        const CHILD: &str = "CK_TEST_SYSTEM_BUS_ADDRESS_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST])
                .env(CHILD, "1")
                .env("DBUS_SYSTEM_BUS_ADDRESS", "unix:path=/not-the-system-bus")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stdout)
            );
            return;
        }

        let mut attempts = Vec::new();
        connect_system_bus(|address| {
            attempts.push(address.to_string());
            if attempts.len() == 1 {
                assert_eq!(attempts[0], "unix:path=/run/dbus/system_bus_socket");
                Err(std::io::Error::from(std::io::ErrorKind::NotFound).into())
            } else {
                Ok(())
            }
        })
        .unwrap();
        assert_eq!(
            attempts,
            [
                "unix:path=/run/dbus/system_bus_socket",
                "unix:path=/var/run/dbus/system_bus_socket"
            ]
        );
    }

    #[test]
    fn root_user_is_provider_error_before_setup_or_bus() {
        assert_eq!(
            prompt_as_user(
                0,
                "do not authenticate root",
                None,
                &mut || panic!("root must never be asked"),
                Box::new(|_| panic!("root must never publish a prompt"))
            ),
            Outcome::ProviderErrorWithReason {
                reason: "root_user"
            }
        );
    }

    #[test]
    fn withdraw_bounds_a_hung_cancel_without_finishing_the_prompt() {
        assert_eq!(WITHDRAW_BUDGET, Duration::from_secs(5));
        assert_eq!(WITHDRAW_RETRY_INTERVAL, Duration::from_millis(100));
        let state = Mutex::new(State::default());
        let finished = Condvar::new();
        let start = Instant::now();
        let mut attempts = 0;
        withdraw_until(
            &state,
            &finished,
            Duration::from_millis(20),
            |interactive, deadline| {
                assert!(!interactive);
                attempts += 1;
                assert!(poll_until(std::future::pending::<()>(), deadline).is_none());
            },
        );
        assert_eq!(attempts, 1);
        assert!(start.elapsed() < Duration::from_secs(1));
        let state = state.lock().unwrap();
        assert!(state.withdrawn);
        assert!(
            !state.finished,
            "only the actual authorization reply ends the prompt"
        );
    }

    #[test]
    fn completed_prompt_needs_no_cancel() {
        let state = Mutex::new(State {
            finished: true,
            ..State::default()
        });
        withdraw_until(&state, &Condvar::new(), WITHDRAW_BUDGET, |_, _| {
            panic!("completed prompt must not cancel")
        });
        assert!(state.lock().unwrap().withdrawn);
    }

    #[test]
    fn cancellation_reply_wakes_the_deadline_bounded_worker() {
        let mut polled = false;
        let reply = std::future::poll_fn(|context| {
            if polled {
                Poll::Ready(7)
            } else {
                polled = true;
                context.waker().wake_by_ref();
                Poll::Pending
            }
        });
        assert_eq!(
            poll_until(reply, Instant::now() + Duration::from_secs(1)),
            Some(7)
        );
    }

    const NOT_ASKED: Answer = Answer {
        authorized: false,
        challenge: true,
        dismissed: false,
    };
    const REFUSED: Answer = Answer {
        authorized: false,
        challenge: false,
        dismissed: false,
    };
    const APPROVED: Answer = Answer {
        authorized: true,
        challenge: false,
        dismissed: false,
    };

    /// Run `ask` with scripted answers. Returns its outcome and every check.
    fn asked(
        has_program: bool,
        answers: impl IntoIterator<Item = zbus::Result<Answer>>,
    ) -> (Outcome, Vec<(Asked, bool)>) {
        let mut answers = answers.into_iter();
        let mut checks = Vec::new();
        let outcome = ask(
            has_program,
            polkit::RuleState::Current,
            &mut || true,
            &mut |_| true,
            &mut |who, interactive| {
                checks.push((who, interactive));
                answers.next().expect("no check beyond the script")
            },
        )
        .unwrap_or(Outcome::ProviderError);
        assert!(answers.next().is_none(), "every scripted check is made");
        (outcome, checks)
    }

    #[test]
    fn a_programs_question_is_asked_about_that_program() {
        let (outcome, checks) = asked(true, [Ok(NOT_ASKED), Ok(APPROVED)]);
        assert_eq!(outcome, Outcome::Approved);
        assert_eq!(checks, [(Asked::Program, false), (Asked::Program, true)]);
        let (outcome, checks) = asked(false, [Ok(NOT_ASKED), Ok(APPROVED)]);
        assert_eq!(outcome, Outcome::Approved);
        assert_eq!(checks, [(Asked::Own, false), (Asked::Own, true)]);
    }

    #[test]
    fn only_a_program_without_an_agent_is_asked_about_as_this_process_too() {
        let program = [(Asked::Program, false), (Asked::Program, true)];
        let (outcome, checks) = asked(
            true,
            [Ok(NOT_ASKED), Ok(NOT_ASKED), Ok(NOT_ASKED), Ok(APPROVED)],
        );
        assert_eq!(outcome, Outcome::Approved);
        assert_eq!(checks[..2], program);
        assert_eq!(checks[2..], [(Asked::Own, false), (Asked::Own, true)]);
        // On a server, this process has no agent either. Nobody confirms.
        let (outcome, checks) = asked(true, [NOT_ASKED; 4].map(Ok));
        assert_eq!(outcome, Outcome::NoPresence);
        assert_eq!(checks.len(), 4);
        // This process's own question is never asked twice.
        assert_eq!(asked(false, [NOT_ASKED; 2].map(Ok)).0, Outcome::NoPresence);
    }

    #[test]
    fn a_wrong_password_asks_nobody_else() {
        let (outcome, checks) = asked(true, [Ok(NOT_ASKED), Ok(REFUSED)]);
        let wrong = Outcome::ProviderErrorWithReason {
            reason: crate::NOT_AUTHENTICATED,
        };
        assert_eq!((outcome, checks.len()), (wrong, 2));
    }

    #[test]
    fn a_closed_window_asks_nobody_else() {
        for challenge in [false, true] {
            let closed = Answer {
                challenge,
                dismissed: true,
                ..REFUSED
            };
            let (outcome, checks) = asked(true, [Ok(NOT_ASKED), Ok(closed)]);
            assert_eq!((outcome, checks.len()), (Outcome::Declined, 2));
        }
    }

    #[test]
    fn an_error_asks_nobody_else() {
        let failed = || Err(std::io::Error::other("the authority went away").into());
        let (outcome, checks) = asked(true, [Ok(NOT_ASKED), failed()]);
        assert_eq!((outcome, checks.len()), (Outcome::ProviderError, 2));
        let (outcome, checks) = asked(true, [failed()]);
        assert_eq!((outcome, checks.len()), (Outcome::ProviderError, 1));
    }

    #[test]
    fn a_question_withdrawn_at_its_time_limit_asks_nobody_else() {
        // The limit can pass while polkit answers that nobody was asked.
        let withdrawn = std::cell::Cell::new(false);
        let mut checks = 0;
        let outcome = ask(
            true,
            polkit::RuleState::Current,
            &mut || true,
            &mut |_| !withdrawn.get(),
            &mut |_, interactive| {
                checks += 1;
                withdrawn.set(interactive);
                Ok(NOT_ASKED)
            },
        )
        .unwrap();
        assert_eq!((outcome, checks), (Outcome::Declined, 2));
    }

    fn assert_wire_signature(message: &zbus::Message, expected: &str) {
        // The parsed signature normalizes single-argument structs. Check the
        // encoded header to retain the distinction between bb... and (bb...).
        let mut encoded = vec![u8::try_from(expected.len()).unwrap()];
        encoded.extend_from_slice(expected.as_bytes());
        encoded.push(0);
        assert!(message
            .data()
            .bytes()
            .windows(encoded.len())
            .any(|bytes| bytes == encoded));
    }

    #[test]
    fn process_subject_uses_wire_types_and_keeps_legacy_fallback() {
        let (kind, values) = own_subject(geteuid().as_raw()).unwrap();
        assert_eq!(kind, "unix-process");
        assert_eq!(values["uid"].value_signature().to_string(), "i");
        assert_eq!(values["pid"].value_signature().to_string(), "u");
        assert_eq!(values["start-time"].value_signature().to_string(), "t");
        if let Some(fd) = values.get("pidfd") {
            assert_eq!(fd.value_signature().to_string(), "h");
        }
    }

    #[test]
    fn authorization_wire_signature_and_struct_reply_match_polkit() {
        let subject = own_subject(geteuid().as_raw()).unwrap();
        let call = zbus::Message::method_call(AUTHORITY_PATH, "CheckAuthorization")
            .unwrap()
            .build(&(
                subject,
                polkit::action_id(1234),
                polkit::details("literal $(x)"),
                1u32,
                "test-id",
            ))
            .unwrap();
        assert_wire_signature(&call, "(sa{sv})sa{ss}us");
        let reply = zbus::Message::method_return(&call.header())
            .unwrap()
            .build(&((true, false, HashMap::<String, String>::new()),))
            .unwrap();
        assert_wire_signature(&reply, "(bba{ss})");
        let ((authorized, challenge, details),): Reply = reply.body().deserialize().unwrap();
        assert!(authorized);
        assert!(!challenge);
        assert!(details.is_empty());
    }
}
