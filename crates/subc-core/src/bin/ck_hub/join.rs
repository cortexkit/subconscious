use std::{
    future::Future,
    time::{SystemTime, UNIX_EPOCH},
};

use cortexkit_causes::Started;
use serde::{Deserialize, Serialize};
use subc_core::causes::{self, hub};

use super::super::ck_terminal_confirm::why_not_asked;
use super::refusal::{
    self, apply_failure, is_busy, join_refusal, pending_writes, refused, still_connecting,
    unconfirmed, Refusal,
};
use super::status::Records;
use super::{
    callosum, format_json_output, json, message, output_line, status, switch_failure, switch_hub,
    terminal_safe_string, time, CallFailure, CkError, Duration, Instant, ModuleCalls, Output,
    Value, Write, DEFAULT_WAIT, HUB_LEAVE, POLL_INTERVAL, REGISTRY, TIMEOUT_EXIT_CODE,
};

pub(super) const REPORT: &str = "hub.join_report";
pub(super) const APPLY: &str = "hub.join_apply";
pub(super) const CANCEL: &str = "hub.join_cancel";
const STATUS: &str = "hub.join_status";
/// A first computer can take more than a minute to bring its projects and
/// Fonsos here, after both computers are on the hub.
const REPORT_WAIT: Duration = Duration::from_secs(3 * 60);
const LONG_WAIT_NOTICE: Duration = Duration::from_secs(5);
/// How many times in a row Agents and Projects has to say that the shared lists went apart.
/// Right after the change to another hub it can look like that for a moment.
const PARTED_LOOKS: u32 = 3;
/// How long the message bus may take to reach a hub that is chosen already.
const LINK_WAIT: Duration = Duration::from_secs(3 * 60);
/// How long a computer that was paired a moment ago may take to name its hub.
const HUB_CLAIM_WAIT: Duration = Duration::from_secs(60);
/// How long the app waits for something that another computer says or does by
/// itself right after a pairing.
const PEER_WAIT: Duration = Duration::from_secs(20);
/// What Connected Devices declares when it can choose a hub without asking again,
/// right after a person has confirmed a pairing.
const AFTER_PAIRING: &str = "hub-set-after-pairing/v1";
const STILL_CONNECTING: &str =
    "This computer is still connecting to your main computer. Try again shortly.";
const SAME_HUB: &str = "Not joined: both computers already use the same main computer.";
const REPORT_TIMEOUT: &str =
    "One of your other computers must be awake and connected. Run `ck hub join` again then.";

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum ReportState {
    Review,
    Applying,
    Done,
}

#[derive(Deserialize)]
pub(super) struct Report {
    state: ReportState,
    hub_id: String,
    report_digest: String,
    summary: Vec<String>,
    #[serde(default)]
    agents: Vec<CarriedAgent>,
    #[serde(default)]
    staying: Vec<StayingAgent>,
    residence: Option<Residence>,
}

#[derive(Deserialize)]
struct CarriedAgent {
    name: String,
    #[serde(default)]
    returning: bool,
}

#[derive(Deserialize)]
struct StayingAgent {
    name: String,
    holder: String,
    holder_name: Option<String>,
}

#[derive(Deserialize)]
struct Residence {
    read_at_ms: u64,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum IdChange {
    Project {
        old_id: String,
        new_id: String,
    },
    Agent {
        old_id: String,
        new_id: String,
    },
    AgentName {
        agent_id: String,
        old_name: String,
        new_name: String,
    },
}

#[derive(Deserialize)]
struct Applied {
    id_changes: Vec<IdChange>,
}

#[derive(Deserialize)]
struct JoinStatus {
    state: JoinState,
    hub_id: Option<String>,
    id_changes: Vec<IdChange>,
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum JoinState {
    None,
    Connecting,
    JoinPending,
    Applying,
    Done,
}

#[derive(Serialize)]
pub(super) struct ResultSnapshot {
    hub_id: Option<String>,
    report: Option<Value>,
    id_changes: Vec<IdChange>,
    state: JoinState,
}

/// Why the command ends before the join is done.
pub(super) enum Stop {
    /// `terminal` names commands, `app` doesn't.
    Refused {
        terminal: Box<CkError>,
        app: Box<Refusal>,
    },
    /// There is nothing to do: this computer has the records of its hub.
    AlreadyJoined(Option<String>),
    /// The other computer chose this one, so this one stays as it is.
    Stays,
    /// The person chose not to join now.
    NotNow,
    /// The time limit was reached, and the join goes on without this command.
    Continues,
    /// The terminal couldn't be written to.
    Output(CkError),
}

impl Stop {
    pub(super) fn into_terminal(self) -> CkError {
        match self {
            Self::Refused { terminal, .. } => *terminal,
            Self::Output(error) => error,
            Self::AlreadyJoined(_) => message(SAME_HUB),
            Self::Stays => message("Not joined: the other computer joins this one."),
            // Only the app is asked.
            Self::NotNow => message("Not joined."),
            Self::Continues => CkError::RenderedExit {
                exit_code: TIMEOUT_EXIT_CODE,
            },
        }
    }
}

/// A computer as the two kinds of output name it. A terminal gets its name with
/// everything escaped that isn't ASCII, the app gets the name itself.
pub(super) struct Name {
    pub(super) terminal: String,
    pub(super) app: String,
    pub(super) this_computer: bool,
    pub(super) id: Option<String>,
    pub(super) given: Option<String>,
}

/// What begins now.
pub(super) enum Step<'a> {
    WaitingForHubClaim(&'a Name),
    /// This computer stays if the other one joins it by itself.
    WaitingToBeJoined(&'a Name),
    /// `asks` is whether "Verify it's you" can come up.
    ChoosingHub {
        name: &'a Name,
        asks: bool,
    },
    /// Both computers chose each other, and this one goes back to itself.
    SteppingBack {
        name: &'a Name,
        asks: bool,
    },
    Connecting(&'a Name),
    /// The hub was chosen before this command ran, and the link isn't there yet.
    StillConnecting(&'a Name),
    ReadingReport,
    Applying(&'a Name),
    Finishing,
}

/// Where a join shows what happens: lines in a terminal, or events for an app.
/// What a terminal doesn't do is the default.
pub(super) trait Front: super::split::Front {
    fn step(&mut self, step: Step<'_>) -> Result<(), Stop>;
    /// Whether a program starts this join by itself right after a pairing, as the app
    /// does, which can also start it twice.
    fn starts_by_itself(&self) -> bool {
        false
    }
    /// Whether nobody is asked, because this computer has nothing of its own.
    fn joins_unasked(&self) -> bool {
        false
    }
    /// Do not fall back to a request that can open a verification prompt.
    fn must_not_ask(&self) -> bool {
        false
    }
    /// Whether this computer may use another hub now.
    fn hub_changed(&mut self, _changed: bool) {}
    /// Asks whether to join, before anything changes. Returns whether a question
    /// was on screen.
    fn ask(&mut self, _name: &Name) -> Result<bool, Stop> {
        Ok(false)
    }
    /// The request that can ask "Verify it's you" was answered.
    fn verified(&mut self) {}
    fn report(&mut self, name: &Name, report: &Report, value: &Value) -> Result<(), Stop>;
    /// Asks about the report. In a terminal, "Verify it's you" is that question.
    fn confirm(&mut self, _name: &Name, _report: &Value) -> Result<(), Stop> {
        Ok(())
    }
    fn arrived(&mut self, name: &Name) -> Result<(), Stop>;
    fn done(&mut self, name: &Name, changes: &[IdChange]) -> Result<(), Stop>;
    /// A time limit was reached. The lines are for a terminal.
    /// The report hasn't come within a few seconds.
    fn report_takes_long(&mut self, _name: &Name) -> Result<(), Stop> {
        Ok(())
    }
    fn bus_takes_long(&mut self, _text: std::fmt::Arguments<'_>) -> Result<(), Stop> {
        Ok(())
    }
    fn timed_out(&mut self, _lines: &[&str]) -> Result<(), Stop> {
        Ok(())
    }
}

pub(super) struct Terminal<'a, O, E> {
    pub(super) output: Output<'a, O, E>,
    /// See [`Front::joins_unasked`].
    unasked: bool,
}

impl<O: Write, E: Write> Terminal<'_, O, E> {
    fn print(&mut self, write: impl FnOnce(&mut O) -> Result<(), CkError>) -> Result<(), Stop> {
        if self.output.json_output.enabled {
            return Ok(());
        }
        write(self.output.out).map_err(Stop::Output)
    }

    fn note(&mut self, text: std::fmt::Arguments<'_>) -> Result<(), Stop> {
        output_line(self.output.err, text).map_err(Stop::Output)
    }
}

impl<O: Write, E: Write> Front for Terminal<'_, O, E> {
    fn step(&mut self, step: Step<'_>) -> Result<(), Stop> {
        match step {
            Step::WaitingForHubClaim(name) => {
                self.note(format_args!("Waiting for {}…", name.terminal))
            }
            Step::StillConnecting(name) => self.note(format_args!(
                "Connecting to your main computer, {}…",
                name.terminal
            )),
            Step::WaitingToBeJoined(name) => self.note(format_args!(
                "Waiting for {} to join this computer…",
                name.terminal
            )),
            Step::ChoosingHub { .. }
            | Step::SteppingBack { .. }
            | Step::Connecting(_)
            | Step::ReadingReport
            | Step::Applying(_)
            | Step::Finishing => Ok(()),
        }
    }

    fn starts_by_itself(&self) -> bool {
        self.unasked
    }

    fn joins_unasked(&self) -> bool {
        self.unasked
    }

    fn report(&mut self, name: &Name, report: &Report, _: &Value) -> Result<(), Stop> {
        self.print(|out| {
            write_report(out, &name.terminal, report)?;
            // The report must be visible before the confirmation prompt appears.
            out.flush().map_err(|error| message(error.to_string()))
        })
    }

    fn arrived(&mut self, name: &Name) -> Result<(), Stop> {
        self.print(|out| {
            let name = &name.terminal;
            let text = "The projects and Fonsos of your other computers are here now.";
            output_line(
                out,
                format_args!("This computer is in sync with {name}. {text}"),
            )
        })
    }

    fn done(&mut self, _: &Name, changes: &[IdChange]) -> Result<(), Stop> {
        self.print(|out| {
            write_id_changes(out, changes)?;
            output_line(out, format_args!("done"))
        })
    }

    fn report_takes_long(&mut self, name: &Name) -> Result<(), Stop> {
        self.note(format_args!(
            "Waiting until {} has let this computer in. This can take three minutes…",
            name.terminal
        ))
    }

    fn bus_takes_long(&mut self, text: std::fmt::Arguments<'_>) -> Result<(), Stop> {
        self.note(text)?;
        self.output
            .err
            .flush()
            .map_err(|error| Stop::Output(message(error.to_string())))
    }

    fn timed_out(&mut self, lines: &[&str]) -> Result<(), Stop> {
        lines
            .iter()
            .try_for_each(|line| self.note(format_args!("{line}")))
    }
}

/// The paired computer that the person named.
pub(super) fn target<'a>(
    roster: &'a status::Roster,
    computer: &str,
) -> Result<&'a status::Computer, Stop> {
    roster.find(computer, false).map_err(|terminal| {
        refused(
            terminal,
            if roster.shares_name(computer) {
                refusal::several_computers()
            } else {
                refusal::not_paired()
            },
        )
    })
}

fn current_hub(roster: &status::Roster) -> Result<Option<&str>, Stop> {
    roster
        .hub_fingerprint()
        .map_err(|terminal| refused(terminal, refusal::devices_unavailable()))
}

/// The hub that joining `computer` leads to, once one of the two named it.
fn fleet_hub<'a>(roster: &'a status::Roster, computer: &str) -> Result<Option<&'a str>, Stop> {
    let computer = target(roster, computer)?;
    let claimed = computer.conflicting_hub().map_err(|terminal| {
        let name = computer.name_for_output();
        refused(
            terminal,
            refusal::hub_unknown(&name.app).with_computer(&name),
        )
    })?;
    let unpaired = roster.unpaired_hub.as_ref();
    Ok(claimed
        .or(current_hub(roster)?)
        .or_else(|| unpaired.and_then(|hub| hub["fingerprint"].as_str())))
}

pub(super) async fn run(
    calls: &mut impl ModuleCalls,
    roster: status::Roster,
    computer: &str,
    unasked: bool,
    output: Output<'_, impl Write, impl Write>,
) -> Result<(), CkError> {
    let mut front = Terminal { output, unasked };
    if super::split::try_named(calls, &roster, computer, &mut front)
        .await
        .map_err(Stop::into_terminal)?
    {
        return Ok(());
    }
    let mut snapshot = None;
    let result = follow(calls, roster, computer, &mut front, &mut snapshot).await;
    let output = front.output;
    if let Some(snapshot) = snapshot.filter(|_| output.json_output.enabled) {
        let value = output.json_output.value(&serde_json::to_value(&snapshot)?);
        output_line(output.out, format_args!("{}", format_json_output(&value)?))?;
    }
    if !output.json_output.enabled {
        match &result {
            Err(Stop::AlreadyJoined(Some(name))) => {
                return output_line(output.out, format_args!("{}", already_uses_hub(name)));
            }
            Err(Stop::Stays) if unasked => {
                return output_line(
                    output.out,
                    format_args!(
                        "The other computer joins this one, so this one is the main computer."
                    ),
                );
            }
            _ => {}
        }
    }
    result.map_err(Stop::into_terminal)
}

pub(in super::super) fn already_uses_hub(name: &str) -> String {
    format!("This computer already uses {name} as its main computer.")
}

pub(in super::super) enum FollowUnasked {
    Joined,
    Question,
    Failed(String),
}

/// A pairing already supplied consent. A join that needs more consent is left to
/// a person, never to the setup window's continuation or the scheduled retry.
pub(in super::super) async fn follow_unasked(
    calls: &mut super::CkClient,
    computer: &str,
) -> FollowUnasked {
    let roster = match status::read_roster(calls).await {
        Ok(roster) => roster,
        Err(error) => return FollowUnasked::Failed(error.to_string()),
    };
    if !super::is_empty(calls).await {
        return FollowUnasked::Question;
    }
    let mut front = Unasked {
        timeout: None,
        changed_hub: false,
    };
    let result = match super::split::try_named(calls, &roster, computer, &mut front).await {
        Ok(false) => follow(calls, roster, computer, &mut front, &mut None).await,
        Ok(true) => Ok(()),
        Err(stop) => Err(stop),
    };
    match result {
        Ok(()) | Err(Stop::AlreadyJoined(Some(_)) | Stop::Stays) => FollowUnasked::Joined,
        Err(Stop::NotNow | Stop::AlreadyJoined(None)) => FollowUnasked::Question,
        Err(stop) => {
            let mut sentence = front
                .timeout
                .unwrap_or_else(|| stop.into_terminal().to_string());
            if front.changed_hub && !sentence.contains("ck hub join --cancel") {
                sentence.push_str(" Run `ck hub status` to check the join, or `ck hub join --cancel` to go back if the join is still pending.");
            }
            FollowUnasked::Failed(sentence)
        }
    }
}

struct Unasked {
    timeout: Option<String>,
    changed_hub: bool,
}

impl Front for Unasked {
    fn step(&mut self, _: Step<'_>) -> Result<(), Stop> {
        Ok(())
    }
    fn starts_by_itself(&self) -> bool {
        true
    }
    fn joins_unasked(&self) -> bool {
        true
    }
    fn must_not_ask(&self) -> bool {
        true
    }
    fn hub_changed(&mut self, changed: bool) {
        self.changed_hub = changed;
    }
    fn report(&mut self, _: &Name, _: &Report, _: &Value) -> Result<(), Stop> {
        Ok(())
    }
    fn confirm(&mut self, _: &Name, _: &Value) -> Result<(), Stop> {
        Err(Stop::NotNow)
    }
    fn arrived(&mut self, _: &Name) -> Result<(), Stop> {
        Ok(())
    }
    fn done(&mut self, _: &Name, _: &[IdChange]) -> Result<(), Stop> {
        Ok(())
    }
    fn timed_out(&mut self, lines: &[&str]) -> Result<(), Stop> {
        self.timeout = Some(lines.join(" "));
        Ok(())
    }
}

impl super::split::Front for Unasked {
    fn preview_split(&mut self, _: super::split::Preview<'_>) -> Result<(), Stop> {
        Err(Stop::NotNow)
    }
    fn ask_split(
        &mut self,
        _: &super::split::report::Report,
        _: std::collections::BTreeMap<String, String>,
        _: &[String],
    ) -> Result<std::collections::BTreeMap<String, String>, Stop> {
        Err(Stop::NotNow)
    }
    fn ask_remove_again(&mut self, _: &str, _: &str) -> Result<(), Stop> {
        Err(Stop::NotNow)
    }
    fn split_phase(
        &mut self,
        _: super::split::Phase<'_>,
        _: Option<(u64, u64)>,
    ) -> Result<(), Stop> {
        Ok(())
    }
    fn split_done(&mut self, _: &str, _: Option<super::split::Paused<'_>>) -> Result<(), Stop> {
        Ok(())
    }
    fn split_read_only(&self) -> bool {
        true
    }
}

/// The whole join. `snapshot` is filled in once the hub change was accepted or a
/// join was found to go on with.
pub(super) async fn follow(
    calls: &mut impl ModuleCalls,
    mut roster: status::Roster,
    computer: &str,
    front: &mut impl Front,
    snapshot: &mut Option<ResultSnapshot>,
) -> Result<(), Stop> {
    // Right after a pairing, the other computer hasn't said yet which hub it uses.
    let mut poll = Poll::new(HUB_CLAIM_WAIT);
    let mut told = false;
    while fleet_hub(&roster, computer)?.is_none() && poll.tick().await {
        if !told {
            told = true;
            let name = target(&roster, computer)?.name_for_output();
            front.step(Step::WaitingForHubClaim(&name))?;
        } else if let Ok(read) = status::read_roster(calls).await {
            roster = read;
        }
    }
    if front.starts_by_itself() {
        wait_for_first_claim(calls, &mut roster, computer, front).await?;
    }
    let Some(fleet) = fleet_hub(&roster, computer)?.map(str::to_owned) else {
        if let Some(first) = status::first_computer_needed(calls, &roster).await {
            let name = first.name_for_output();
            let mut app = refusal::hub_not_named(&name.app).with_computer(&name);
            app.sentence = status::first_computer_sentence(&name.app);
            app.next = "Finish its setup, then try again.".into();
            return Err(refused(
                message(status::first_computer_sentence(&name.terminal)),
                app,
            ));
        }
        let name = target(&roster, computer)?.name_for_output();
        return Err(refused(
            message("Not joined: the other computer hasn't said yet which main computer it uses. Check that it's on and connected, then try again."),
            refusal::hub_not_named(&name.app).with_computer(&name),
        ));
    };
    let hub = roster.computer_by_fingerprint(&fleet).ok_or_else(|| {
        let name = roster
            .unpaired_hub
            .as_ref()
            .filter(|hub| hub["fingerprint"] == fleet)
            .and_then(|hub| hub["name"].as_str());
        let shown = terminal_safe_string(name.unwrap_or(&fleet));
        refused(
            message(format!("Pair with {shown} first.")),
            refusal::pair_with_hub(&fleet, name),
        )
    })?;
    let name = hub.name_for_output();
    if current_hub(&roster)? == Some(&fleet) {
        // A declined or timed-out join leaves the hub selected, and Connected
        // Devices can select it by itself after a pairing. A pending join is
        // resumed only if it belongs to the link we have now.
        front.hub_changed(!hub.this_computer);
        return resume_and_join(calls, &name, front, snapshot).await;
    }

    // Two computers that both have nothing can start this at the same moment.
    // Both then come to the same answer: the one that was there first stays.
    let own = roster.this_computer();
    let may_cross = front.joins_unasked()
        && current_hub(&roster)? == Some(&own.fingerprint)
        && target(&roster, computer)?.fingerprint == fleet;
    let stays_first = may_cross && !own.joins(target(&roster, computer)?);
    if stays_first {
        front.step(Step::WaitingToBeJoined(&name))?;
        let mut poll = Poll::new(PEER_WAIT);
        while poll.tick().await {
            let Ok(read) = status::read_roster(calls).await else {
                continue;
            };
            roster = read;
            match target(&roster, computer)?.conflicting_hub() {
                Ok(None) => return Err(Stop::Stays),
                Ok(Some(hub)) if hub == fleet => {}
                _ => return Err(hub_changed(&name)),
            }
        }
    }
    if front.ask(&name)? {
        // Nobody knows how long the question was open.
        roster = status::read_roster_with_causes(calls)
            .await
            .map_err(|(terminal, origin)| {
                refused(terminal, refusal::devices_unavailable().with_origin(origin))
            })?;
        let current = current_hub(&roster)?;
        if current == Some(&fleet) {
            front.hub_changed(true);
            return resume_and_join(calls, &name, front, snapshot).await;
        }
        let now = fleet_hub(&roster, computer)?;
        if now != Some(&fleet) {
            let joined_here = now == Some(&roster.this_computer().fingerprint);
            return Err(if joined_here {
                Stop::Stays
            } else {
                hub_changed(&name)
            });
        }
    }

    let previous = current_hub(&roster)?.map(|fp| {
        roster.computer_by_fingerprint(fp).map_or_else(
            || Name {
                terminal: fp.to_owned(),
                app: status::UNNAMED.to_owned(),
                this_computer: false,
                id: Some(fp.to_owned()),
                given: None,
            },
            |computer| Name {
                terminal: computer.display_name_or_fingerprint(),
                ..computer.name_for_output()
            },
        )
    });
    let old = report_slow_wait(status::old_hub_id_for_join(calls, LINK_WAIT), || {
        front.bus_takes_long(format_args!(
            "Waiting for this computer to say which main computer it uses."
        ))
    })
    .await?
    .map_err(|(terminal, origin)| {
        refused(terminal, refusal::old_hub_unknown().with_origin(origin))
    })?;
    front.hub_changed(true);
    let choice = json!({"fingerprint": fleet});
    let step = |asks| Step::ChoosingHub { name: &name, asks };
    if let Err(error) = choose_hub(calls, choice, step, front).await? {
        if front.starts_by_itself()
            && matches!(&error, CallFailure::Refused(refusal) if is_busy(refusal))
            && other_start_chose(calls, &fleet).await
        {
            return resume_and_join(calls, &name, front, snapshot).await;
        }
        front.hub_changed(matches!(error, CallFailure::NoReply));
        return Err(refused(
            switch_failure("Not joined", &error),
            refusal::hub_change(&error),
        ));
    }
    let snapshot = snapshot.insert(ResultSnapshot {
        hub_id: None,
        report: None,
        id_changes: Vec::new(),
        state: JoinState::Connecting,
    });
    front.step(Step::Connecting(&name))?;
    let crossing = stays_first.then_some(fleet.as_str());
    let link = report_slow_wait(wait_for_link(calls, old.as_deref(), crossing), || {
        front.bus_takes_long(format_args!(
            "Waiting for this computer to connect to {}.",
            name.terminal
        ))
    })
    .await?;
    let id = match link {
        Link::Up(id) => id,
        Link::Crossed => {
            let choice = json!({"self": true});
            let step = |asks| Step::SteppingBack { name: &name, asks };
            return Err(match choose_hub(calls, choice, step, front).await? {
                Ok(()) => Stop::Stays,
                Err(error) => refused(
                    switch_failure("Not joined", &error),
                    refusal::hub_change(&error),
                ),
            });
        }
        Link::TimedOut => {
            front.timed_out(&[STILL_CONNECTING])?;
            return Err(refused(
                CkError::RenderedExit {
                    exit_code: TIMEOUT_EXIT_CODE,
                },
                still_connecting(&name.app).with_computer(&name),
            ));
        }
    };
    snapshot.hub_id = Some(id);
    snapshot.state = JoinState::JoinPending;
    join(calls, &name, previous.as_ref(), snapshot, front).await
}

fn hub_changed(name: &Name) -> Stop {
    refused(
        message("Not joined: the other computer uses another main computer now."),
        refusal::hub_changed(&name.app).with_computer(name),
    )
}

/// A computer that is its own hub sees no difference between a paired computer
/// that uses it as a hub and one that hasn't said yet which hub it uses. Right
/// after a pairing it is the second, so give the other one time to say it.
async fn wait_for_first_claim(
    calls: &mut impl ModuleCalls,
    roster: &mut status::Roster,
    computer: &str,
    front: &mut impl Front,
) -> Result<(), Stop> {
    let undecided = |roster: &status::Roster| {
        Ok::<_, Stop>(
            current_hub(roster)? == Some(&roster.this_computer().fingerprint)
                && fleet_hub(roster, computer)? == current_hub(roster)?,
        )
    };
    let mut poll = Poll::new(PEER_WAIT);
    let mut told = false;
    while undecided(roster)? && poll.tick().await {
        if !told {
            told = true;
            let name = target(roster, computer)?.name_for_output();
            front.step(Step::WaitingForHubClaim(&name))?;
        } else if let Ok(read) = status::read_roster(calls).await {
            *roster = read;
        }
    }
    let computer = target(roster, computer)?;
    if undecided(roster)? && !computer.is_connected() {
        // It can't have said anything, so don't take its silence for a yes.
        let name = computer.name_for_output();
        return Err(refused(
            message("Not joined: the other computer isn't connected."),
            refusal::hub_not_named(&name.app).with_computer(&name),
        ));
    }
    Ok(())
}

/// Chooses a hub. Right after a pairing Connected Devices can do it without a
/// question, because a person has just confirmed the pairing.
async fn choose_hub<'a>(
    calls: &mut impl ModuleCalls,
    choice: Value,
    step: impl Fn(bool) -> Step<'a>,
    front: &mut impl Front,
) -> Result<Result<(), CallFailure>, Stop> {
    if front.must_not_ask() && !super::is_empty(calls).await {
        return Err(Stop::NotNow);
    }
    if front.joins_unasked() && calls.provides(callosum::MODULE, AFTER_PAIRING).await {
        front.step(step(false))?;
        let mut unasked = choice.clone();
        unasked["after_pairing"] = json!(true);
        match switch_hub(calls, unasked).await {
            Err(CallFailure::Refused(_)) if front.must_not_ask() => return Err(Stop::NotNow),
            Err(CallFailure::Refused(refusal))
                if refusal.code == "fed_hub_confirmation_required" => {}
            answer => return Ok(answer),
        }
    }
    if front.must_not_ask() {
        return Err(Stop::NotNow);
    }
    front.step(step(true))?;
    let answer = switch_hub(calls, choice).await;
    front.verified();
    Ok(answer)
}

/// Another start of this command has the question open. Whether it made this
/// computer use `hub` before the wait was over.
async fn other_start_chose(calls: &mut impl ModuleCalls, hub: &str) -> bool {
    let mut poll = Poll::new(HUB_CLAIM_WAIT);
    while poll.tick().await {
        let roster = status::read_roster(calls).await;
        if roster.is_ok_and(|roster| roster.hub_fingerprint().ok().flatten() == Some(hub)) {
            return true;
        }
    }
    false
}

/// The same for the question about the report.
async fn other_start_applied(calls: &mut impl ModuleCalls, hub_id: &str) -> bool {
    let mut poll = Poll::new(HUB_CLAIM_WAIT);
    while poll.tick().await {
        let status = read_join_status(calls).await;
        if status.is_ok_and(|status| {
            matches!(status.state, JoinState::Applying | JoinState::Done)
                && status.hub_id.as_deref() == Some(hub_id)
        }) {
            return true;
        }
    }
    false
}

/// Goes on with a join on the hub that this computer has chosen already.
async fn resume_and_join(
    calls: &mut impl ModuleCalls,
    name: &Name,
    front: &mut impl Front,
    snapshot: &mut Option<ResultSnapshot>,
) -> Result<(), Stop> {
    let (id, state) = resume(calls, name, front).await?;
    let snapshot = snapshot.insert(ResultSnapshot {
        hub_id: Some(id),
        report: None,
        id_changes: Vec::new(),
        state,
    });
    join(calls, name, None, snapshot, front).await
}

/// Goes on with whatever join there is on this computer, without being told a
/// computer. [`Stop::AlreadyJoined`] means that there is none.
pub(super) async fn follow_running(
    calls: &mut impl ModuleCalls,
    roster: &status::Roster,
    front: &mut impl Front,
    snapshot: &mut Option<ResultSnapshot>,
) -> Result<(), Stop> {
    let hub = current_hub(roster)?.and_then(|hub| roster.computer_by_fingerprint(hub));
    if hub.is_some() && super::split::try_join(calls, front, false).await? {
        return Ok(());
    }
    // A computer that is its own hub, or has none, isn't on its way to another
    // one. It can still have a join to finish.
    if hub.is_none_or(|hub| hub.this_computer) && !is_waiting(calls).await? {
        return Err(Stop::AlreadyJoined(None));
    }
    let name = hub.map_or_else(
        || Name {
            terminal: status::UNNAMED.to_owned(),
            app: status::UNNAMED.to_owned(),
            this_computer: false,
            id: None,
            given: None,
        },
        status::Computer::name_for_output,
    );
    resume_and_join(calls, &name, front, snapshot).await
}

/// Whether an ordinary join waits or is being carried out.
pub(super) async fn is_waiting(calls: &mut impl ModuleCalls) -> Result<bool, Stop> {
    let status = read_join_status(calls).await.map_err(status_unread)?;
    Ok(matches!(
        status.state,
        JoinState::JoinPending | JoinState::Applying
    ))
}

pub(super) async fn cancel(
    calls: &mut impl ModuleCalls,
    can_leave: bool,
    output: Output<'_, impl Write, impl Write>,
    verbose: bool,
) -> Result<(), CkError> {
    const UNCONFIRMED: &str =
        "Could not confirm the cancellation; check `ck hub status` before retrying.";
    let (module, reply) = if can_leave {
        (
            callosum::MODULE,
            calls.call(callosum::MODULE, HUB_LEAVE, json!({})).await,
        )
    } else {
        (REGISTRY, registry_call(calls, CANCEL, json!({})).await)
    };
    let result = match reply {
        Ok(result) => result,
        Err(CallFailure::Refused(refusal)) => {
            let code = refusal.code.as_str();
            let not_asked = (code == "operator_presence_unavailable")
                .then(|| why_not_asked(refusal.detail.as_ref()))
                .flatten()
                .map(|why| format!("Nothing was cancelled: {why}."));
            let pending = can_leave && code == "hub_leave_pending";
            let (reason, definition, started) = match (can_leave, code) {
                (_, "no_join_pending") => (
                    "No join is waiting, so there is nothing to cancel.",
                    hub::NOTHING_TO_CANCEL, Started::NO,
                ),
                (_, "join_not_cancellable") => (
                    "The join has already started changing keys or records and can only finish now. Run `ck hub status` to follow it.",
                    hub::JOIN_NOT_CANCELLABLE, Started::NO,
                ),
                (_, "operator_declined") => (
                    "The join continues: it wasn't confirmed that it's you (the question was declined or closed, or the password was wrong).",
                    hub::CANCEL_VERIFY_DECLINED, Started::NO,
                ),
                (_, "operator_presence_unavailable") => (
                    not_asked.as_deref().unwrap_or("Nothing was cancelled. Verifying it's you didn't complete."),
                    hub::CANCEL_VERIFY_UNAVAILABLE, Started::NO,
                ),
                (false, "hub_unavailable") => (
                    "The connection to your main computer isn't ready yet; try again shortly.",
                    hub::CANCEL_HUB_UNAVAILABLE, Started::NO,
                ),
                (true, "hub_not_ready") => (
                    "The connection to your main computer isn't ready yet. Wait a moment and try again.",
                    hub::CANCEL_HUB_UNAVAILABLE, Started::NO,
                ),
                (true, "hub_has_other_members") => (
                    "This computer can't be its own main computer again. Check which computers use it and whether it still belongs to your other computers.",
                    hub::CANCEL_HUB_HAS_OTHER_MEMBERS, Started::NO,
                ),
                (true, "join_report_changed") => (
                    "The join changed while you were being asked. Run `ck hub join --cancel` again.",
                    hub::CANCEL_JOIN_CHANGED, Started::NO,
                ),
                (true, "hub_move_held") => (
                    "The main computer is being changed. Wait for that to finish, then try again.",
                    hub::CANCEL_HUB_MOVE_HELD, Started::NO,
                ),
                (true, "hub_leave_pending") => (
                    "This computer is becoming its own main computer again. It continues on its own. Run `ck hub join --cancel` again to check the result.",
                    hub::CANCEL_PENDING, Started::YES,
                ),
                (true, "hub_leave_unavailable") => (
                    "This version can't make this computer its own main computer again. Update CortexKit.",
                    hub::CANCEL_UNAVAILABLE, Started::NO,
                ),
                _ => (UNCONFIRMED, hub::CANCEL_UNCONFIRMED, Started::UNKNOWN),
            };
            let setup_error = refusal
                .detail
                .as_ref()
                .filter(|_| pending)
                .and_then(|detail| detail["hub_setup_error"].as_str());
            let exit_code = if pending { TIMEOUT_EXIT_CODE } else { 1 };
            if output.json_output.enabled {
                let cause = causes::new(definition).with_started(started);
                let causes = hub::preceded_by(cause, hub::relayed(refusal.detail.as_ref(), module));
                let mut detail = json!({"causes": causes});
                if let Some(error) = setup_error {
                    detail["hub_setup_error"] = json!(error);
                }
                let value = output
                    .json_output
                    .value(&json!({"code": code, "message": reason, "detail": detail}));
                output_line(output.out, format_args!("{}", format_json_output(&value)?))?;
            } else if verbose || pending {
                output_line(output.err, format_args!("{reason}"))?;
                if let Some(error) = setup_error {
                    let error = subc_core::terminal_text::one_line(error);
                    output_line(output.err, format_args!("{error}"))?;
                }
            } else {
                return Err(message(reason));
            }
            if verbose {
                let code = terminal_safe_string(code);
                output_line(output.err, format_args!("Refusal code: {code}"))?;
            }
            return Err(CkError::RenderedExit { exit_code });
        }
        Err(_) => return Err(message(UNCONFIRMED)),
    };
    if can_leave {
        if !result.as_object().is_some_and(serde_json::Map::is_empty) {
            return Err(message(UNCONFIRMED));
        }
        if output.json_output.enabled {
            let value = output
                .json_output
                .value(&json!({"cancelled": true, "hub": "own"}));
            return output_line(output.out, format_args!("{}", format_json_output(&value)?));
        }
        return output_line(
            output.out,
            format_args!("Join cancelled. This computer is its own main computer again."),
        );
    }
    let hub_id = result["hub_id"]
        .as_str()
        .filter(|id| id.len() == 64 && id.bytes().all(|byte| byte.is_ascii_hexdigit()));
    let Some(hub_id) = hub_id.filter(|_| result["cancelled"] == true) else {
        return Err(message(UNCONFIRMED));
    };
    if output.json_output.enabled {
        let value = output
            .json_output
            .value(&json!({"cancelled": true, "hub_id": hub_id}));
        output_line(output.out, format_args!("{}", format_json_output(&value)?))
    } else {
        output_line(output.out, format_args!("The pending join was forgotten. If `ck hub status` still shows no main computer, update CortexKit to make this computer its own main computer again."))
    }
}

/// The join that belongs to the hub this computer is on. Connected Devices
/// chooses a hub by itself right after a pairing, and the message bus then needs
/// up to a minute to get there.
async fn resume(
    calls: &mut impl ModuleCalls,
    name: &Name,
    front: &mut impl Front,
) -> Result<(String, JoinState), Stop> {
    let mut poll = Poll::new(LINK_WAIT);
    let mut told = false;
    while poll.tick().await {
        if let Some(found) = resume_now(calls, name).await? {
            return Ok(found);
        }
        if !told {
            told = true;
            front.step(Step::StillConnecting(name))?;
        }
    }
    Err(refused(
        message(STILL_CONNECTING),
        still_connecting(&name.app).with_computer(name),
    ))
}

/// `None` while this computer is still on its way to the hub.
async fn resume_now(
    calls: &mut impl ModuleCalls,
    name: &Name,
) -> Result<Option<(String, JoinState)>, Stop> {
    let Ok(bus) = status::read_bus(calls, None).await else {
        return Ok(None);
    };
    let Some(id) = bus.linked_id() else {
        return Ok(None);
    };
    let status = read_join_status(calls).await.map_err(status_unread)?;
    match status.state {
        JoinState::None | JoinState::Done => {
            if status::has_records_of(calls, id).await {
                Err(Stop::AlreadyJoined(Some(name.terminal.clone())))
            } else {
                Ok(Some((id.to_owned(), JoinState::Connecting)))
            }
        }
        JoinState::JoinPending | JoinState::Applying if status.hub_id.as_deref() == Some(id) => {
            Ok(Some((id.to_owned(), status.state)))
        }
        _ => Ok(None),
    }
}

fn status_unread(error: CallFailure) -> Stop {
    refused(
        message("Could not check whether a join is waiting. Try again shortly."),
        refusal::status_unread().with_origin(error.causes(REGISTRY)),
    )
}

pub(super) async fn registry_call(
    calls: &mut impl ModuleCalls,
    method: &str,
    params: Value,
) -> Result<Value, CallFailure> {
    status::result(calls.call(REGISTRY, method, params).await?)
}

async fn read_join_status(calls: &mut impl ModuleCalls) -> Result<JoinStatus, CallFailure> {
    serde_json::from_value(registry_call(calls, STATUS, json!({})).await?)
        .map_err(|_| CallFailure::NoReply)
}

struct Poll {
    deadline: Instant,
    ticker: time::Interval,
}

// Poll the timer even while a status call is waiting for its answer.
async fn report_slow_wait<T>(
    wait: impl Future<Output = T>,
    note: impl FnOnce() -> Result<(), Stop>,
) -> Result<T, Stop> {
    tokio::pin!(wait);
    tokio::select! {
        biased;
        result = &mut wait => Ok(result),
        () = time::sleep(LONG_WAIT_NOTICE) => {
            note()?;
            Ok(wait.await)
        }
    }
}

impl Poll {
    fn new(wait: Duration) -> Self {
        let mut ticker = time::interval(POLL_INTERVAL);
        ticker.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
        Self {
            deadline: Instant::now() + wait,
            ticker,
        }
    }

    async fn tick(&mut self) -> bool {
        time::timeout_at(self.deadline, self.ticker.tick())
            .await
            .is_ok()
            && Instant::now() < self.deadline
    }
}

/// How the wait for the link to a new hub ended.
enum Link {
    Up(String),
    /// The hub has chosen this computer in the meantime.
    Crossed,
    TimedOut,
}

/// `crossing` is the new hub if it can choose this computer at the same moment.
async fn wait_for_link(
    calls: &mut impl ModuleCalls,
    old_id: Option<&str>,
    crossing: Option<&str>,
) -> Link {
    let mut poll = Poll::new(DEFAULT_WAIT);
    while poll.tick().await {
        if let Some(hub) = crossing {
            let roster = time::timeout_at(poll.deadline, status::read_roster(calls)).await;
            if matches!(roster, Ok(Ok(roster)) if roster.is_hub_of(hub)) {
                return Link::Crossed;
            }
        }
        let Ok(sample) = time::timeout_at(poll.deadline, status::read_bus(calls, None)).await
        else {
            break;
        };
        if let Some(id) = sample
            .as_ref()
            .ok()
            .and_then(|bus| bus.linked_id_if_changed(old_id))
        {
            return Link::Up(id.to_owned());
        }
    }
    Link::TimedOut
}

/// How the wait for a join report ended.
enum Awaited {
    Report(Box<Report>, Value),
    /// This computer had no projects or Fonsos of its own, so there was nothing
    /// to merge: Agents and Projects took over the fleet's records by itself and
    /// never writes a report.
    Arrived,
    TimedOut,
}

async fn await_report(
    calls: &mut impl ModuleCalls,
    hub_id: &str,
    name: &Name,
    previous: Option<&Name>,
    front: &mut impl Front,
) -> Result<Awaited, Stop> {
    let unreadable = || {
        refused(
            message("Could not read the join report. Try again shortly."),
            refusal::report_unreadable(),
        )
    };
    let mut poll = Poll::new(REPORT_WAIT);
    let say_so_from = Instant::now() + LONG_WAIT_NOTICE;
    let mut said = false;
    let mut parted = 0;
    while poll.tick().await {
        if !said && Instant::now() >= say_so_from {
            said = true;
            front.report_takes_long(name)?;
        }
        let Ok(reply) =
            time::timeout_at(poll.deadline, registry_call(calls, REPORT, json!({}))).await
        else {
            break;
        };
        match reply {
            Ok(value) if value["state"] == "none" => {}
            Ok(value) => {
                let report = Report::deserialize(&value).map_err(|_| unreadable())?;
                if report.hub_id == hub_id {
                    return Ok(Awaited::Report(Box::new(report), value));
                }
                // The report of the last join stays there until there is a new one.
                if !matches!(report.state, ReportState::Done) {
                    return Err(refused(
                        message("The join report is for another main computer. Check `ck hub status` before retrying."),
                        refusal::report_of_another_hub(),
                    ));
                }
            }
            Err(CallFailure::Refused(refusal)) => match refusal.code.as_str() {
                // Agents and Projects is still taking the other hub's records over,
                // or was too busy for this look. The report comes afterwards.
                "join_keys_pending"
                | "hub_not_ready"
                | "identity_log_contended"
                | "agents_not_imported" => continue,
                "no_join_pending" => {}
                "pending_writes" => return Err(pending_writes(&refusal, previous)),
                "hub_unavailable" => {
                    return Err(refused(
                        message(format!(
                            "{} did not answer. Try again when it reconnects.",
                            name.terminal
                        )),
                        refusal::hub_unavailable(&name.app)
                            .with_computer(name)
                            .with_origin(hub::relayed(refusal.detail.as_ref(), REGISTRY)),
                    ))
                }
                _ => {
                    return Err(join_refusal(&refusal).unwrap_or_else(|| {
                        refusal::with_origin(
                            unreadable(),
                            hub::relayed(refusal.detail.as_ref(), REGISTRY),
                        )
                    }))
                }
            },
            Err(error) => return Err(refusal::with_origin(unreadable(), error.causes(REGISTRY))),
        }
        let records = time::timeout_at(poll.deadline, status::records_on(calls, hub_id)).await;
        match records {
            Ok(Records::Shared) => return Ok(Awaited::Arrived),
            Ok(Records::Parted) => {
                parted += 1;
                if parted == PARTED_LOOKS {
                    return Err(super::split::parted(calls).await);
                }
            }
            Ok(Records::Other) | Err(_) => parted = 0,
        }
    }
    Ok(Awaited::TimedOut)
}

async fn join(
    calls: &mut impl ModuleCalls,
    name: &Name,
    previous: Option<&Name>,
    snapshot: &mut ResultSnapshot,
    front: &mut impl Front,
) -> Result<(), Stop> {
    let hub_id = snapshot.hub_id.as_deref().expect("linked hub");
    for refreshed in [false, true] {
        front.step(Step::ReadingReport)?;
        let (report, value) = match await_report(calls, hub_id, name, previous, front).await? {
            Awaited::Report(report, value) => (*report, value),
            Awaited::Arrived => {
                snapshot.state = JoinState::Done;
                return front.arrived(name);
            }
            Awaited::TimedOut => {
                let stays = format!(
                    "This computer keeps {} as its main computer.",
                    name.terminal
                );
                front.timed_out(&[REPORT_TIMEOUT, &stays])?;
                return Err(refused(
                    CkError::RenderedExit {
                        exit_code: TIMEOUT_EXIT_CODE,
                    },
                    refusal::report_timeout(&name.app).with_computer(name),
                ));
            }
        };
        let value = snapshot.report.insert(value);
        front.report(name, &report, value)?;

        if !matches!(report.state, ReportState::Review) {
            snapshot.state = JoinState::Applying;
            break;
        }
        front.confirm(name, value)?;
        front.step(Step::Applying(name))?;
        let reply =
            registry_call(calls, APPLY, json!({"report_digest": report.report_digest})).await;
        front.verified();
        match reply {
            Ok(value) => {
                snapshot.state = JoinState::Applying;
                let applied: Applied = serde_json::from_value(value).map_err(|_| unconfirmed())?;
                snapshot.id_changes = applied.id_changes;
                break;
            }
            Err(CallFailure::Refused(refusal))
                if refusal.code == "join_report_changed" && !refreshed =>
            {
                continue
            }
            Err(error) => {
                if front.starts_by_itself()
                    && matches!(&error, CallFailure::Refused(refusal) if is_busy(refusal))
                    && other_start_applied(calls, hub_id).await
                {
                    snapshot.state = JoinState::Applying;
                    break;
                }
                return Err(apply_failure(error, previous));
            }
        }
    }

    front.step(Step::Finishing)?;
    let Some(changes) = wait_for_completion(calls, hub_id).await else {
        front.timed_out(&["Stopped waiting. The join carries on by itself; run `ck hub status` to see its progress."])?;
        return Err(Stop::Continues);
    };
    snapshot.state = JoinState::Done;
    snapshot.id_changes = changes;
    front.done(name, &snapshot.id_changes)
}

fn write_report(out: &mut impl Write, name: &str, report: &Report) -> Result<(), CkError> {
    output_line(out, format_args!("Syncing this computer with {name}:"))?;
    for line in &report.summary {
        output_line(out, format_args!("{line}"))?;
    }
    if !report.agents.is_empty() {
        if let Some(residence) = &report.residence {
            let age = location_age(residence.read_at_ms, SystemTime::now());
            output_line(
                out,
                format_args!("Fonsos carried (location checked {age}):"),
            )?;
        } else {
            output_line(out, format_args!("Fonsos carried:"))?;
        }
        for agent in &report.agents {
            let name = terminal_safe_string(&agent.name);
            let returning = if agent.returning { " (returning)" } else { "" };
            output_line(out, format_args!("  {name}{returning}"))?;
        }
    }
    if !report.staying.is_empty() {
        output_line(out, format_args!("These Fonsos stay behind:"))?;
        for agent in &report.staying {
            let name = terminal_safe_string(&agent.name);
            let holder =
                terminal_safe_string(agent.holder_name.as_deref().unwrap_or(&agent.holder));
            output_line(out, format_args!("  {name} (held by {holder})"))?;
        }
    }
    Ok(())
}

fn location_age(read_at_ms: u64, now: SystemTime) -> String {
    let age = now
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .saturating_sub(Duration::from_millis(read_at_ms))
        .as_secs();
    match age {
        0 => "just now".to_owned(),
        1..=59 => format!("{age} sec ago"),
        60..=3_599 => format!("{} min ago", age / 60),
        3_600..=86_399 => format!("{} hr ago", age / 3_600),
        86_400..=172_799 => "1 day ago".to_owned(),
        _ => format!("{} days ago", age / 86_400),
    }
}

pub(super) fn write_id_changes(out: &mut impl Write, changes: &[IdChange]) -> Result<(), CkError> {
    let mut projects = 0;
    let mut agents = 0;
    for change in changes {
        match change {
            IdChange::Project { .. } => projects += 1,
            IdChange::Agent { .. } => agents += 1,
            IdChange::AgentName { .. } => {}
        }
    }
    output_line(
        out,
        format_args!("Project ID changes: {projects}; Fonso ID changes: {agents}."),
    )?;
    for change in changes {
        if let IdChange::AgentName {
            old_name, new_name, ..
        } = change
        {
            let old = terminal_safe_string(old_name);
            let new = terminal_safe_string(new_name);
            output_line(out, format_args!("Fonso {old} is renamed {new}"))?;
        }
    }
    Ok(())
}

async fn wait_for_completion(calls: &mut impl ModuleCalls, hub_id: &str) -> Option<Vec<IdChange>> {
    let mut poll = Poll::new(DEFAULT_WAIT);
    while poll.tick().await {
        let sample = time::timeout_at(poll.deadline, read_join_status(calls))
            .await
            .ok()?;
        if let Ok(status) = sample {
            if status.state == JoinState::Done && status.hub_id.as_deref() == Some(hub_id) {
                return Some(status.id_changes);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_pending_bus_call_gets_one_notice_at_five_seconds() {
        let started = Instant::now();
        let mut told_at = None;
        report_slow_wait(time::sleep(Duration::from_secs(12)), || {
            told_at = Some(started.elapsed());
            Ok(())
        })
        .await
        .ok()
        .expect("the bus wait finished");
        assert_eq!(told_at, Some(Duration::from_secs(5)));
    }

    #[test]
    fn location_age_uses_the_report_timestamp_in_milliseconds() {
        let now = UNIX_EPOCH + Duration::from_millis(182_000);
        assert_eq!(location_age(700, now), "3 min ago");
        assert_eq!(location_age(180_900, now), "1 sec ago");
        assert_eq!(location_age(185_000, now), "just now");
    }
}
