//! Adds this computer to the person's others: it shows a code, a device that is
//! theirs already reads it and says yes, and here the person confirms the account.
//!
//! `ck account` does the work and says in lines how far it is. This draws the pages
//! from them, on setup's screen or as text.

mod accept;
mod browser;
mod front;
mod lines;
mod pages;
mod program;
pub(super) use accept::{accept, AcceptNotice, Acceptance, Refusal as AcceptRefusal};

use std::{
    path::Path,
    sync::mpsc::{self, Receiver, RecvTimeoutError, Sender},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use ck_ui::setup::Page;
use subc_control::operator_prompt::OperatorPromptState;
use subc_core::setup::presentation::SetupSession;

use super::super::ck_terminal_confirm;

use front::{AsLines, Front, OnScreen};
pub(super) use lines::Added;
use lines::{parse, Event, Refusal};
use pages::Shows;
use program::{Caller, Program};

/// How often the page looks whether its code has got too old. The clock can be set
/// meanwhile, so one long wait wouldn't do.
const LOOK_AGAIN: Duration = Duration::from_secs(1);
/// Without a question, `ck account` promises `done` within 20 seconds after `accepted`.
const CONNECTS_WITHIN: Duration = Duration::from_secs(30);
/// The child doesn't report when the question closes, so allow both the time to
/// answer and the time to connect before expecting its last line.
const ASKS_AND_CONNECTS_WITHIN: Duration =
    Duration::from_secs(5 * 60).saturating_add(CONNECTS_WITHIN);

/// What the program is started for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Way {
    Code,
    SignIn,
    /// The person said that the account is theirs.
    Accept,
    /// Take this computer out of its account.
    Leave,
}

impl Way {
    fn args(self) -> &'static [&'static str] {
        match self {
            Way::Code => &["account", "login", "--pair", "--json", "--new"],
            Way::SignIn => &["account", "login", "--pair", "--json", "--sign-in"],
            Way::Accept => &["account", "devices", "accept", "--json"],
            Way::Leave => &["account", "devices", "leave", "--json"],
        }
    }
}

enum Happened {
    /// A line of the run with this number.
    Said(u64, Event),
    /// That run says nothing more.
    Ended(u64),
    /// The choice on the page with this number, or `None` when the person left it.
    Chose(u64, Option<usize>),
}

/// The program that makes the code, from its start on. Dropping it ends the program.
pub(in super::super) struct Adding {
    caller: Caller,
    tell: Sender<Happened>,
    happened: Receiver<Happened>,
    run: u64,
    program: Option<(Way, Program)>,
}

pub(in super::super) enum AddCode {
    InAccount,
    Code(Adding),
    Unavailable,
}

pub(super) fn skip_code_for_account(
    devices: &serde_json::Value,
    status: &serde_json::Value,
) -> bool {
    use ck_ui::computer::Rendezvous;

    let own = &devices.get("result").unwrap_or(devices)["self"];
    let in_account = match Rendezvous::from_devices(devices) {
        Rendezvous::Connected => true,
        Rendezvous::Unreachable => {
            own["account_joined_ms"].is_u64() && own["account_name"].is_string()
        }
        _ => false,
    };
    // Older versions don't distinguish a computer still waiting for Continue.
    in_account
        && status
            .get("added_not_used")
            .is_some_and(serde_json::Value::is_null)
}

async fn already_in_account(caller: &Caller, calls: &mut impl super::ModuleCalls) -> bool {
    let read = calls.call(
        super::callosum::MODULE,
        super::callosum::DEVICES_READ,
        super::json!({}),
    );
    let Ok(Ok(devices)) = tokio::time::timeout(super::STATUS_TIMEOUT, read).await else {
        return false;
    };
    if matches!(
        ck_ui::computer::Rendezvous::from_devices(&devices),
        ck_ui::computer::Rendezvous::NotEnrolled | ck_ui::computer::Rendezvous::WaitingForApproval
    ) {
        return false;
    }
    caller
        .account_status()
        .is_some_and(|status| skip_code_for_account(&devices, &status))
}

impl Adding {
    /// Ask only what the account program supports and the computer still needs.
    pub(in super::super) async fn window_way(
        program: &Path,
        subc: Option<&Path>,
        calls: &mut super::CkClient,
    ) -> Option<&'static str> {
        let caller = Caller::new(program, subc);
        if already_in_account(&caller, calls).await {
            return None;
        }
        if caller.knows_the_code() {
            Some("code")
        } else {
            caller.is_running_program().then_some("sign_in")
        }
    }

    pub(super) async fn find(program: &Path, subc: Option<&Path>) -> AddCode {
        let caller = Caller::new(program, subc);
        if let Ok(mut calls) = super::connect(subc).await {
            if already_in_account(&caller, &mut calls).await {
                return AddCode::InAccount;
            }
        }
        if caller.knows_the_code() {
            AddCode::Code(Self::new(caller))
        } else {
            AddCode::Unavailable
        }
    }

    /// The same, and starts to make the code, which can take a minute on a new
    /// computer. Not where "Verify it's you" would ask in this terminal: that can
    /// come first, and setup still uses the terminal for other things.
    pub(in super::super) async fn begin(program: &Path, subc: Option<&Path>) -> AddCode {
        let mut found = Self::find(program, subc).await;
        if let AddCode::Code(adding) = &mut found {
            if !ck_terminal_confirm::asks_here_first() {
                adding.start(Way::Code);
            }
        }
        found
    }

    fn new(caller: Caller) -> Self {
        let (tell, happened) = mpsc::channel();
        Self {
            caller,
            tell,
            happened,
            run: 0,
            program: None,
        }
    }

    fn start(&mut self, way: Way) {
        self.stop();
        self.run += 1;
        let run = self.run;
        let tell = self.tell.clone();
        let read = move |line: Option<&[u8]>| {
            let said = match line.map(parse) {
                Some(Ok(None)) => return true,
                Some(Ok(Some(event))) => Happened::Said(run, event),
                // What comes after a line that makes no sense counts as little.
                None | Some(Err(())) => Happened::Ended(run),
            };
            let more = matches!(said, Happened::Said(..));
            tell.send(said).is_ok() && more
        };
        match Program::start(self.caller.command(way.args()), read) {
            Ok(program) => self.program = Some((way, program)),
            Err(error) => {
                super::presentation::log(format!("ck account could not run: {error}"));
                let _ = self.tell.send(Happened::Ended(run));
            }
        }
    }

    fn stop(&mut self) {
        // Its last lines are about nothing any more.
        self.run += 1;
        if let Some((_, mut program)) = self.program.take() {
            program.stop();
        }
    }

    fn runs(&self, way: Way) -> bool {
        self.program
            .as_ref()
            .is_some_and(|(running, _)| *running == way)
    }
}

/// How it ended for the person.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Outcome {
    /// `ck account` or the account service can't add a computer with a code. The
    /// person signs in and pairs each computer instead.
    WithoutCode,
    /// Signed in and approved. The pairing is still to come.
    SignedIn,
    /// The account counts, and this computer may work with the others.
    Added(Added),
    /// It was in the account and connected before.
    AlreadyAdded(Option<String>),
    /// In the account, but nobody here has said that it's the right one.
    NotConfirmed,
    /// Setup can't take it out of its account. The text names the command that does.
    LeavesByCommand(String),
    Later,
}

/// How taking this computer out of its account ended.
enum Leaving {
    Out,
    GivenUp,
    /// See [`Outcome::LeavesByCommand`].
    ByCommand(String),
}

/// How one run of the program ended.
enum End {
    Done(Added),
    Refused(Refusal),
    /// Without `done` or `refused`.
    Broken,
    /// Nobody can be asked "Verify it's you" on this computer. The text says what helps.
    CannotAsk(String),
    Chose(Option<usize>),
}

/// What the flow needs to know of the computer around it.
struct Around {
    now_ms: fn() -> u64,
    open: fn(&str) -> bool,
    /// "Verify it's you" asks in this terminal, so the page has to leave it.
    asks_here: bool,
    cannot_ask: fn() -> Option<String>,
}

struct Flow<'a, F> {
    adding: Adding,
    front: &'a mut F,
    around: Around,
    page: u64,
    connect_only: bool,
    /// The computer isn't fresh: CortexKit wanted to know that it's the person.
    was_verified: bool,
    added: Option<Added>,
    started_devices: bool,
    /// What "Verify it's you" is for while the computer leaves an account.
    verify: &'static str,
}

pub(super) fn run(session: &SetupSession, adding: Adding) -> Outcome {
    let screen = session.screen();
    let around = Around {
        now_ms,
        open: browser::open,
        asks_here: ck_terminal_confirm::a_child_asks_here(screen.is_some()),
        cannot_ask,
    };
    match screen {
        Some(screen) => Flow::new(&mut OnScreen::new(screen), adding, around).run(),
        None => Flow::new(&mut AsLines::on_terminal(), adding, around).run(),
    }
}

/// What a person has to do first, with the command, if this computer can't check
/// whether it's them. This can take up to three seconds.
fn cannot_ask() -> Option<String> {
    subc_core::setup::operator_prompt::missing()
        .map(|missing| missing.prompt)
        .filter(|prompt| prompt.state != OperatorPromptState::Ready)
        .map(|prompt| prompt.message)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |now| now.as_millis() as u64)
}

impl<'a, F: Front> Flow<'a, F> {
    fn new(front: &'a mut F, adding: Adding, around: Around) -> Self {
        Self {
            adding,
            front,
            around,
            page: 0,
            connect_only: false,
            was_verified: false,
            added: None,
            started_devices: false,
            verify: pages::VERIFY_TO_UNDO,
        }
    }

    fn run(mut self) -> Outcome {
        let outcome = self.until_it_ends();
        self.adding.stop();
        self.front.close();
        outcome
    }

    fn until_it_ends(&mut self) -> Outcome {
        // Setup went on between the start of the program and this page. What broke
        // it then, such as a restart of a part, is over.
        let mut again_unasked = self.adding.runs(Way::Code);
        let mut way = Way::Code;
        loop {
            let end = self.follow(way);
            let again = match end {
                End::Done(_) if way == Way::SignIn => return Outcome::SignedIn,
                End::Done(added) => {
                    self.added = Some(added.clone());
                    match self.last_page(&added) {
                        LastPage::GoOn(added) => return Outcome::Added(added),
                        LastPage::Left => return Outcome::NotConfirmed,
                        LastPage::Out => {
                            self.added = None;
                            self.new_code_after(pages::OUT)
                        }
                        LastPage::Gone(message) => {
                            self.added = None;
                            self.new_code_after(&message)
                        }
                        LastPage::ByCommand(message) => return Outcome::LeavesByCommand(message),
                    }
                }
                End::Refused(refusal) => {
                    self.added = None;
                    match refusal.code.as_str() {
                        "new_computer_unsupported" => return Outcome::WithoutCode,
                        "already_added" => return Outcome::AlreadyAdded(refusal.account_name),
                        "in_other_account" => {
                            if self.choose(pages::in_other_account()) == Some(0) {
                                match self.leave(pages::VERIFY_TO_TAKE_OUT, "Later") {
                                    Leaving::Out => true,
                                    Leaving::GivenUp => false,
                                    Leaving::ByCommand(message) => {
                                        return Outcome::LeavesByCommand(message)
                                    }
                                }
                            } else {
                                false
                            }
                        }
                        "connected_devices_unavailable" if self.start_devices() => true,
                        _ => self.try_again(&refusal.message, refusal.retry_after_s),
                    }
                }
                End::CannotAsk(help) => self.try_again(&help, None),
                End::Broken if again_unasked => true,
                End::Broken => self.try_again(pages::NOT_FINISHED, None),
                End::Chose(choice) => {
                    // The code goes at once, also while the program takes its time.
                    self.show(pages::one_moment(self.connect_only));
                    self.adding.stop();
                    way = match way {
                        Way::SignIn => Way::Code,
                        _ => Way::SignIn,
                    };
                    choice == Some(0)
                }
            };
            again_unasked = false;
            if !again {
                return match self.added.take() {
                    Some(added) if added.accepted => Outcome::Added(added),
                    Some(_) => Outcome::NotConfirmed,
                    None => Outcome::Later,
                };
            }
        }
    }

    /// Reads the program's lines and shows what they mean, until it ends or the
    /// person decides otherwise.
    fn follow(&mut self, way: Way) -> End {
        if !self.adding.runs(way) {
            self.adding.start(way);
        }
        let mut shows = Shows::Starting;
        let mut drawn = None;
        let mut acceptance_deadline = None;
        let mut lent = false;
        // Where "Verify it's you" asks in this terminal, it can come right behind the
        // line that announces it. The page would still be there then, and would take
        // the first letters of the password. So it stays away from the start.
        let may_ask = self.around.asks_here && matches!(way, Way::Code | Way::Leave);
        let mut heard = false;
        let end = loop {
            if matches!(&shows, Shows::Code { expires_at_ms, .. } if (self.around.now_ms)() >= *expires_at_ms)
            {
                shows = Shows::Starting;
            }
            // Only the newest state gets onto the page.
            let happened = match self.adding.happened.try_recv() {
                Ok(happened) => happened,
                Err(_) => {
                    let mut page = pages::follow(way, &shows, self.connect_only, self.verify);
                    if shows == Shows::Starting && !self.front.may_ask_early() {
                        page.choices.clear();
                    }
                    if drawn.as_ref() != Some(&page) {
                        drawn = Some(page.clone());
                        if (may_ask && (!heard || matches!(shows, Shows::Confirm { .. })))
                            || (self.around.asks_here && shows == Shows::EarlierWork)
                        {
                            lent = true;
                            self.front.lend(&page.lines.join("\n"));
                        } else {
                            if std::mem::take(&mut lent) {
                                self.front.take_back();
                            }
                            self.show(page);
                        }
                    }
                    match self.adding.happened.recv_timeout(LOOK_AGAIN) {
                        Ok(happened) => happened,
                        Err(RecvTimeoutError::Timeout) => {
                            if acceptance_deadline.is_some_and(|end| Instant::now() >= end) {
                                break End::Broken;
                            }
                            continue;
                        }
                        Err(RecvTimeoutError::Disconnected) => break End::Broken,
                    }
                }
            };
            let event = match happened {
                Happened::Said(run, event) if run == self.adding.run => event,
                Happened::Ended(run) if run == self.adding.run => break End::Broken,
                Happened::Chose(page, choice) if page == self.page => break End::Chose(choice),
                _ => continue,
            };
            heard = true;
            match event {
                Event::Add {
                    code,
                    expires_at_ms,
                    connect_only,
                } => {
                    self.connect_only = connect_only;
                    shows = Shows::Code {
                        code,
                        expires_at_ms,
                    };
                }
                Event::Taken => shows = Shows::Taken,
                Event::Confirm { last_approver } if way != Way::Accept => {
                    self.was_verified |= way == Way::Code;
                    shows = Shows::Confirm { last_approver };
                }
                Event::ConfirmEarlierWork if way == Way::Accept => shows = Shows::EarlierWork,
                Event::Confirm { .. } | Event::ConfirmEarlierWork => {}
                Event::WaitsForDevice { by } => shows = Shows::WaitsForDevice { by },
                Event::Resumed => shows = Shows::GoesOn,
                Event::Added(added) => {
                    self.added = Some(added.clone());
                    shows = Shows::Added(added);
                }
                Event::Accepted { asks } if acceptance_deadline.is_none() => {
                    let wait = if asks {
                        shows = Shows::EarlierWork;
                        ASKS_AND_CONNECTS_WITHIN
                    } else {
                        CONNECTS_WITHIN
                    };
                    acceptance_deadline = Some(Instant::now() + wait);
                    if let Some(added) = &mut self.added {
                        added.accepted = true;
                    }
                }
                Event::Accepted { .. } => {}
                Event::Done(added) => break End::Done(added),
                Event::Refused(refusal) => {
                    // Not at `confirm` already: it can turn out that nobody has to be
                    // asked. Where nobody can be asked, the refusal comes quickly.
                    if refusal.code == "not_confirmed" {
                        if let Some(help) = (self.around.cannot_ask)() {
                            break End::CannotAsk(help);
                        }
                    }
                    break End::Refused(refusal);
                }
                Event::Link { url, open, phrase } => {
                    let opened = (self.around.open)(&open.0);
                    shows = Shows::Link {
                        address: if opened { url } else { open },
                        opened,
                        phrase,
                    };
                }
                Event::SignedIn { account_name } => shows = Shows::SignedIn { account_name },
                Event::ApprovalCode(digits) => shows = Shows::ApprovalCode { digits },
            }
        };
        if !matches!(end, End::Chose(_)) {
            self.adding.stop();
        }
        if lent {
            self.front.take_back();
        }
        end
    }

    /// The page on which the person says whether the account is theirs. This
    /// computer works with nobody before "Continue", because a stranger could have been
    /// the first to read the code from the screen.
    fn last_page(&mut self, added: &Added) -> LastPage {
        loop {
            match self.choose(pages::last(added, self.connect_only)) {
                Some(0) | None if added.accepted => return LastPage::GoOn(added.clone()),
                Some(0) => match self.accept(added) {
                    Some(end) => return end,
                    None => return LastPage::Left,
                },
                Some(_) => {
                    let question = pages::undo(added, self.was_verified);
                    if self.choose(question) == Some(0) {
                        match self.leave(pages::VERIFY_TO_UNDO, "Go back") {
                            Leaving::Out => return LastPage::Out,
                            Leaving::GivenUp => {}
                            Leaving::ByCommand(message) => return LastPage::ByCommand(message),
                        }
                    }
                }
                // Leaving the page isn't a yes.
                None => return LastPage::Left,
            }
        }
    }

    fn accept(&mut self, added: &Added) -> Option<LastPage> {
        loop {
            let again = match self.follow(Way::Accept) {
                End::Done(done) => {
                    return Some(LastPage::GoOn(Added {
                        by: added.by.clone(),
                        account_name: done.account_name.or_else(|| added.account_name.clone()),
                        accepted: true,
                        ..done
                    }))
                }
                End::Refused(refusal) if refusal.code == "not_in_account" => {
                    return Some(LastPage::Gone(refusal.message))
                }
                End::Refused(refusal) if refusal.code == "connected_devices_unavailable" => {
                    self.start_devices() || self.try_again(&refusal.message, None)
                }
                End::Refused(refusal) => self.try_again(&refusal.message, refusal.retry_after_s),
                // It counts already; only the state of the others is missing.
                _ if self.added.as_ref().is_some_and(|added| added.accepted) => {
                    return Some(LastPage::GoOn(Added {
                        accepted: true,
                        ..added.clone()
                    }))
                }
                _ => self.try_again(pages::NOT_FINISHED, None),
            };
            if !again {
                // A refusal can come after the yes was saved. Then this computer stays
                // in the account, and only its connection is missing.
                return self
                    .added
                    .as_ref()
                    .filter(|added| added.accepted)
                    .map(|added| LastPage::GoOn(added.clone()));
            }
        }
    }

    /// Takes this computer out of its account. `back` is the choice to give up.
    fn leave(&mut self, verify: &'static str, back: &str) -> Leaving {
        self.verify = verify;
        loop {
            let message = match self.follow(Way::Leave) {
                End::Done(_) => return Leaving::Out,
                End::Refused(refusal) if refusal.code == "not_in_account" => return Leaving::Out,
                // The same call would be refused again.
                End::Refused(refusal) if refusal.code == "needs_terminal" => {
                    self.choose(Page::new(pages::ADD, &[&refusal.message], &["Close"]));
                    return Leaving::ByCommand(refusal.message);
                }
                End::Refused(refusal) => refusal.message,
                End::CannotAsk(help) => help,
                _ => pages::NOT_TAKEN_OUT.to_owned(),
            };
            let page = Page::new(pages::ADD, &[&message], &["Try again", back]);
            if self.choose(page) != Some(0) {
                return Leaving::GivenUp;
            }
        }
    }

    fn new_code_after(&mut self, message: &str) -> bool {
        let page = Page::new(pages::ADD, &[message], &["Show a new code", "Later"]);
        self.choose(page) == Some(0)
    }

    /// Says why it ended, and whether the person wants another try. With
    /// `after_s`, that is possible only later.
    fn try_again(&mut self, message: &str, after_s: Option<u64>) -> bool {
        let title = pages::title(self.connect_only);
        if let Some(seconds) = after_s {
            self.show(Page::new(title, &[message], &["Later"]));
            let wait = Duration::from_secs(seconds);
            if self.chosen_within(Some(wait)).is_some() {
                return false;
            }
        }
        self.choose(Page::new(title, &[message], &["Try again", "Later"])) == Some(0)
    }

    /// Connected Devices can be stopped. Once per setup, start it as the person would.
    fn start_devices(&mut self) -> bool {
        if std::mem::replace(&mut self.started_devices, true) {
            return false;
        }
        let mut command = self.adding.caller.command(&["module", "start", "callosum"]);
        let null = std::process::Stdio::null;
        command.stdin(null()).stdout(null()).stderr(null());
        command.status().is_ok_and(|status| status.success())
    }

    fn show(&mut self, page: Page) {
        self.page += 1;
        let number = self.page;
        let tell = self.adding.tell.clone();
        let answer = Box::new(move |choice| {
            let _ = tell.send(Happened::Chose(number, choice));
        });
        if !self.front.show(page, answer) {
            let _ = self.adding.tell.send(Happened::Chose(number, None));
        }
    }

    fn choose(&mut self, page: Page) -> Option<usize> {
        self.show(page);
        self.chosen_within(None).flatten()
    }

    /// The choice on the page that shows now, or `None` when the time is over.
    fn chosen_within(&mut self, limit: Option<Duration>) -> Option<Option<usize>> {
        let end = limit.and_then(|limit| Instant::now().checked_add(limit));
        loop {
            let happened = match end {
                None => self.adding.happened.recv().ok(),
                Some(end) => {
                    let left = end.saturating_duration_since(Instant::now());
                    self.adding.happened.recv_timeout(left).ok()
                }
            };
            match happened {
                Some(Happened::Chose(page, choice)) if page == self.page => return Some(choice),
                Some(_) => {}
                None => return None,
            }
        }
    }
}

/// How the page about the account ended.
enum LastPage {
    /// The account is the person's.
    GoOn(Added),
    /// Nobody has said so.
    Left,
    /// The person took this computer out of the account again.
    Out,
    /// Somebody else did.
    Gone(String),
    /// See [`Outcome::LeavesByCommand`].
    ByCommand(String),
}

/// What setup says at its end about a computer that is in the account.
pub(super) fn summary(added: &Added) -> String {
    pages::summary(added)
}

pub(super) fn waiting_time(added: &Added) -> Option<String> {
    pages::waits_sentence(added)
}

pub(super) fn already_in(account_name: Option<&str>) -> String {
    pages::already_in(account_name)
}

#[cfg(test)]
mod tests;
