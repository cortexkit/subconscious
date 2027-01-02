//! What a refused join says. Every refusal has two texts: the one for a terminal
//! names the command that helps, and the one for the Alfonso app says the same
//! to a person who has no terminal in front of them. The app shows its text as
//! it is, so no command, option or module ID belongs there. It says "main
//! computer" for the hub.

use cortexkit_causes::Cause;
use subc_control::operator_prompt;
use subc_core::{
    causes::{self, hub},
    setup::presentation::plain,
};
use subc_protocol::error_codes::FRAME_TOO_LARGE;

use super::super::ck_terminal_confirm::{reason_here, why_not_asked};
use super::join::{Name, Stop};
use super::{callosum, message, said_by, CallFailure, CkError, ErrorBody, Value, REGISTRY};

/// A refusal for the app.
#[derive(Debug)]
pub(super) struct Refusal {
    pub(super) code: &'static str,
    pub(super) sentence: String,
    /// What the person can do.
    pub(super) next: String,
    /// Whether the same command can succeed later.
    pub(super) retry: bool,
    /// The refusing module's own code, where `code` stands for more than one.
    pub(super) refused_with: Option<String>,
    pub(super) blocked_parts: Option<(&'static str, Vec<super::split::details::Part>)>,
    cause: Cause,
    origin: Vec<Value>,
    use_origin: bool,
}

impl Refusal {
    pub(super) fn with_computer(mut self, name: &Name) -> Self {
        if let Some(id) = &name.id {
            self.cause = hub::with_computer(self.cause, id, name.given.as_deref());
        }
        self
    }

    pub(super) fn with_origin(mut self, origin: Vec<Value>) -> Self {
        self.origin = origin;
        self
    }

    pub(super) fn causes(&self, started: &str) -> Vec<Value> {
        if self.use_origin {
            if let Some(entry) = self.origin.iter().find(|entry| entry["module"] == REGISTRY) {
                return vec![entry.clone()];
            }
        }
        hub::preceded_by(
            self.cause.clone().with_started(started),
            self.origin.clone(),
        )
    }
}

const NEWER_VERSION: &str = "Update CortexKit as soon as there's a new version, then try again.";
const TRY_AGAIN: &str = "Wait a moment, then try again.";
const UP_TO_DATE: &str =
    "Check that CortexKit is up to date on all your computers, then try again.";
const REPORT_IT: &str = "Send a problem report, so that we can help.";
/// The join itself says where it stands, so a second start is always safe.
const GOES_ON: &str = "Wait a moment, then try again. It goes on where it stopped.";

fn later(code: &'static str, sentence: impl Into<String>, next: impl Into<String>) -> Refusal {
    let definition = hub::DEFINITIONS
        .iter()
        .chain(causes::setup::DEFINITIONS)
        .find(|definition| definition.code == code)
        .expect("each join refusal has a cause definition");
    Refusal {
        code,
        sentence: sentence.into(),
        next: next.into(),
        retry: true,
        refused_with: None,
        blocked_parts: None,
        cause: causes::new(*definition),
        origin: Vec::new(),
        use_origin: false,
    }
}

fn never(code: &'static str, sentence: impl Into<String>, next: impl Into<String>) -> Refusal {
    Refusal {
        retry: false,
        ..later(code, sentence, next)
    }
}

pub(super) fn refused(terminal: CkError, app: Refusal) -> Stop {
    Stop::Refused {
        terminal: Box::new(terminal),
        app: Box::new(app),
    }
}

pub(super) fn bad_args() -> Refusal {
    never(
        "bad_args",
        "This version of CortexKit doesn't understand the request.",
        "Update CortexKit and Alfonso, then try again.",
    )
}

pub(super) fn ckni() -> Refusal {
    never(
        "ckni",
        "Joining asks questions, and the program for scripts can't ask any.",
        "Join from Alfonso instead.",
    )
}

pub(super) fn not_installed() -> Refusal {
    never(
        "not_installed",
        "CortexKit isn't set up on this computer yet.",
        "Finish setup first, then join.",
    )
}

pub(super) fn service_not_running() -> Refusal {
    later(
        "service_not_running",
        "The CortexKit service isn't running on this computer.",
        "Start it, then try again.",
    )
}

pub(super) fn devices_unavailable() -> Refusal {
    later(
        "devices_unavailable",
        "Connected Devices didn't answer on this computer.",
        TRY_AGAIN,
    )
}

pub(super) fn contents_unread() -> Refusal {
    later(
        "contents_unread",
        "CortexKit couldn't read which Fonsos and projects this computer has.",
        TRY_AGAIN,
    )
}

pub(super) fn not_paired() -> Refusal {
    never(
        "not_paired",
        "That computer isn't paired with this one.",
        "Pair the two computers first, then join.",
    )
}

pub(super) fn already_main() -> Stop {
    let sentence = "This computer is your main computer already.";
    let mut app = not_paired();
    app.sentence = sentence.into();
    app.next = "Choose another computer only if you want it to be your main computer.".into();
    refused(message(sentence), app)
}

pub(super) fn several_computers() -> Refusal {
    never(
        "several_computers",
        "More than one paired computer has that name.",
        "Give one of them another name, then try again.",
    )
}

pub(super) fn hub_unknown(name: &str) -> Refusal {
    later(
        "hub_unknown",
        format!("{name} didn't say clearly which main computer it uses."),
        UP_TO_DATE,
    )
}

pub(super) fn hub_not_named(name: &str) -> Refusal {
    later(
        "hub_not_named",
        format!("{name} hasn't said yet which main computer it uses."),
        "Check that it's on and connected, then try again.",
    )
}

pub(super) fn hub_changed(name: &str) -> Refusal {
    later(
        "hub_changed",
        format!("{name} uses another main computer now than when the question came."),
        "Try again and look at the question once more.",
    )
}

pub(super) fn pair_with_hub(id: &str, name: Option<&str>) -> Refusal {
    let mut app = match name {
        Some(name) => never(
            "pair_with_hub",
            format!("The main computer is {name}, and this computer isn't paired with it."),
            format!("Pair with {name} first, then join."),
        ),
        None => never(
            "pair_with_hub",
            "This computer isn't paired with the main computer of your other computers.",
            "Pair with that one first, then join.",
        ),
    };
    app.cause = hub::computer(hub::PAIR_WITH_HUB, id, name);
    app
}

pub(super) fn old_hub_unknown() -> Refusal {
    later(
        "old_hub_unknown",
        "This computer couldn't say which main computer it uses now.",
        TRY_AGAIN,
    )
}

/// Why Connected Devices didn't change the hub.
pub(super) fn hub_change(error: &CallFailure) -> Refusal {
    let refusal = match error {
        CallFailure::Refused(refusal) => refusal,
        CallFailure::RouteRefused(_) => {
            return devices_unavailable().with_origin(error.causes(callosum::MODULE))
        }
        CallFailure::NoReply => {
            return later(
                "hub_change_unconfirmed",
                "It isn't clear whether this computer uses the other main computer now.",
                GOES_ON,
            )
        }
    };
    let detail = refusal.detail.as_ref();
    let mut app = match refusal.code.as_str() {
        "fed_operator_confirmation_refused" => {
            match detail.and_then(|detail| detail["reason"].as_str()) {
                None | Some("declined") => declined(),
                reason => cannot_verify(reason),
            }
        }
        "fed_operator_confirmation_backoff" => later(
            "asked_too_often",
            "The question was declined a moment ago, so this computer doesn't ask again yet.",
            match detail.and_then(|detail| detail["retry_after_ms"].as_u64()) {
                Some(ms) => format!("Try again in {} seconds.", ms.div_ceil(1000)),
                None => TRY_AGAIN.into(),
            },
        ),
        "fed_operator_app_only" => app_only(),
        "fed_not_ready" => devices_unavailable(),
        "fed_not_paired" => not_paired(),
        code => {
            let said = said_by(refusal)
                .filter(|_| code == super::TARGET_UNAVAILABLE || !code.starts_with("fed_"));
            let mut app = match said.as_deref().map(|said| said.split_once(". ")) {
                None if code == super::TARGET_UNAVAILABLE => later(
                    "hub_change_refused",
                    "A part of CortexKit on this computer didn't answer.",
                    TRY_AGAIN,
                ),
                None => later(
                    "hub_change_refused",
                    "Connected Devices didn't let this computer use the other main computer.",
                    UP_TO_DATE,
                ),
                Some(Some((said, next))) => later("hub_change_refused", format!("{said}."), next),
                Some(None) => later(
                    "hub_change_refused",
                    said.unwrap_or_default(),
                    "Then try again.",
                ),
            };
            app.refused_with = Some(code.to_owned());
            app
        }
    };
    if app.code == "asked_too_often" {
        app.cause = hub::with_number(
            app.cause,
            "wait",
            detail.and_then(|detail| detail["retry_after_ms"].as_u64()),
        );
    }
    app.with_origin(error.causes(callosum::MODULE))
}

/// Whether nobody was asked because another question is open on this computer.
pub(super) fn is_busy(refusal: &ErrorBody) -> bool {
    refusal.code == "operator_confirmation_busy"
        || refusal
            .detail
            .as_ref()
            .is_some_and(|detail| detail["reason"] == "busy")
}

fn declined() -> Refusal {
    later(
        "declined",
        "It wasn't confirmed that it's you.",
        "To join, try again and verify it's you when this computer asks.",
    )
}

fn app_only() -> Refusal {
    never(
        "app_only",
        "This computer's safety level doesn't allow the join from here.",
        "Choose another safety level in Settings, then try again.",
    )
}

/// Why the computer didn't ask whether it's you. `None` when the module left the
/// reason out and nothing on this computer explains it.
fn cannot_verify(reason: Option<&str>) -> Refusal {
    let here = reason.is_none().then(reason_here).flatten();
    let (definition, sentence, next) = match reason.or(here.as_deref()) {
        Some("app_only") => return app_only(),
        Some("setup_required" | "operator_prompt_setup_required") => (
            hub::VERIFY_NEEDS_SETUP,
            "This computer isn't set up yet to ask whether it's you.",
            "Go through setup once more and choose \"Do it now\" for \"Verify it's you\", then try again.",
        ),
        Some(operator_prompt::NO_POLKIT) => (
            hub::VERIFY_NEEDS_SERVICE,
            "The part of Linux that asks whether it's you isn't running on this computer.",
            "Ask the administrator to install polkit, then try again.",
        ),
        Some(operator_prompt::ROOT_USER) => (
            hub::VERIFY_ROOT_USER,
            "The CortexKit service runs as root here, and then nobody can be asked whether it's you.",
            "Let the service use your own account, then try again.",
        ),
        Some(operator_prompt::ACCOUNT_WITHOUT_PASSWORD) => (
            hub::VERIFY_NEEDS_PASSWORD,
            "This account has no password, and \"Verify it's you\" needs one.",
            "Set a password for your account in the system's settings, then try again.",
        ),
        Some("no_presence") => (
            hub::VERIFY_NO_PRESENCE,
            "This computer couldn't show the question whether it's you.",
            "Unlock its screen, then try again there.",
        ),
        Some("timeout" | "timed_out") => (
            hub::VERIFY_TIMED_OUT,
            "Nobody answered the question whether it's you.",
            "Try again and answer it on this computer.",
        ),
        Some("busy") => (
            hub::VERIFY_BUSY,
            "This computer is asking another question right now.",
            "Answer that one first, then try again.",
        ),
        _ => (
            hub::CANNOT_VERIFY,
            "This computer couldn't verify that it's you.",
            "Try again when you're at this computer.",
        ),
    };
    let mut app = later("cannot_verify", sentence, next);
    app.cause = causes::new(definition);
    app
}

pub(super) fn still_connecting(name: &str) -> Refusal {
    later(
        "still_connecting",
        format!("This computer is still connecting to {name}."),
        format!("Check that {name} is on and connected, then try again."),
    )
}

pub(super) fn status_unread() -> Refusal {
    later(
        "status_unread",
        "CortexKit couldn't check whether a join is waiting.",
        TRY_AGAIN,
    )
}

pub(super) fn report_unreadable() -> Refusal {
    later(
        "report_unreadable",
        "CortexKit couldn't read what comes along.",
        TRY_AGAIN,
    )
}

pub(super) fn report_of_another_hub() -> Refusal {
    later(
        "report_of_another_hub",
        "The list of what comes along is for another main computer.",
        TRY_AGAIN,
    )
}

pub(super) fn report_timeout(name: &str) -> Refusal {
    later(
        "report_timeout",
        format!("This computer uses {name} as its main computer now, but none of your other computers has let it in yet."),
        format!("Check that {name} is awake and connected, then try again."),
    )
}

/// This computer and the others have a list of shared changes with the same beginning, and
/// both wrote to it while they were apart. A new start comes to the same end. The version
/// that can put them together may not be out yet, so nobody is told that one is waiting.
pub(super) fn lists_parted() -> Stop {
    const OUT_OF_SYNC: &str = "This computer is out of sync with your other computers, because Fonsos and projects were changed on both sides. Nothing is lost.";
    refused(
        message(format!("{OUT_OF_SYNC} {NEWER_VERSION}")),
        later("lists_parted", OUT_OF_SYNC, NEWER_VERSION),
    )
}

pub(super) fn split_unread() -> Stop {
    refused(
        message(
            "Could not check whether your computers are in sync. Wait a moment, then try again.",
        ),
        report_unreadable(),
    )
}

pub(super) fn split_needs_terminal() -> Stop {
    refused(
        message("Syncing again needs a terminal. Nothing was changed."),
        report_unreadable(),
    )
}

pub(super) fn split_retry() -> Stop {
    refused(
        message("This computer is out of sync with your main computer. To see the differences, run `ck hub join` with its name."),
        later("split_blocked", "This computer is out of sync with your main computer.", "Try again with your main computer."),
    )
}

pub(super) fn split_report_changed() -> Stop {
    let sentence = "Something changed again. Look at the new differences before syncing.";
    refused(
        message(sentence),
        later(
            "split_report_changed",
            sentence,
            "Try again and look at the new differences.",
        ),
    )
}

pub(super) fn split_blocked(sentence: &str, kind: &str) -> Stop {
    let sentence = super::super::terminal_safe_string(sentence);
    let (terminal, next) = match kind {
        "open_moves_or_archives" => (sentence.clone(), TRY_AGAIN),
        "computers_too_old" => (
            format!("{sentence} Nothing was changed. Update CortexKit there with `ck upgrade`, then try again."),
            "Update CortexKit there, then try again.",
        ),
        _ => (
            format!("{sentence} Nothing was changed. Ask for help with: ck doctor --issue"),
            REPORT_IT,
        ),
    };
    refused(message(terminal), later("split_blocked", sentence, next))
}

pub(super) fn split_remove_unavailable(name: &str) -> Stop {
    let name = super::super::terminal_safe_string(name);
    refused(
        message(format!(
            "Could not select \"{name}\" safely. Check `ck callosum devices`, then try again."
        )),
        later(
            "split_blocked",
            format!("Could not select \"{name}\" safely."),
            "Check your list of computers, then try again.",
        ),
    )
}

pub(super) fn split_remove_exit(exit_code: i32) -> Stop {
    split_remove_failed(CkError::RenderedExit { exit_code })
}

pub(super) fn split_remove_failed(error: CkError) -> Stop {
    refused(
        error,
        later(
            "split_blocked",
            "The computer wasn't removed again.",
            "Check your list of computers, then try again.",
        ),
    )
}

pub(super) fn split_failed() -> Stop {
    refused(
        message("Your computers could not be synced again. Ask for help with: ck doctor --issue"),
        never(
            "split_blocked",
            "Your computers could not be synced again.",
            REPORT_IT,
        ),
    )
}

pub(super) fn split_status_lost() -> Stop {
    refused(
        message("Could not check the join. Run `ck hub join` again to see where it stands."),
        status_unread(),
    )
}

pub(super) fn split_interrupted() -> Stop {
    refused(CkError::RenderedExit { exit_code: 130 }, status_unread())
}

pub(super) fn permission_recovery_unavailable() -> Stop {
    let sentence = "This needs a newer version of Connected Devices. Nothing was changed.";
    refused(
        message(format!("{sentence} {NEWER_VERSION}")),
        later("permission_recovery_unavailable", sentence, NEWER_VERSION),
    )
}

/// A join waits until every part that gives out shared permissions has paused
/// them. An older version of such a part can't do that.
pub(super) fn guards_pending(kind: &'static str, parts: Vec<super::split::details::Part>) -> Stop {
    let sentence = super::split::details::parts_sentence(&parts);
    let mut app = later(
        "guards_pending",
        &sentence,
        "Update CortexKit on this computer, then try again.",
    );
    app.blocked_parts = Some((kind, parts));
    refused(
        message(format!(
            "{} Update CortexKit here with `ck upgrade`, then try again.",
            super::super::terminal_safe_string(&sentence)
        )),
        app,
    )
}

pub(super) fn hub_unavailable(name: &str) -> Refusal {
    later(
        "hub_unavailable",
        format!("{name} didn't answer."),
        "Check that it's on and connected, then try again.",
    )
}

pub(super) fn join_unconfirmed() -> Refusal {
    later(
        "join_unconfirmed",
        "It isn't clear whether the join has begun.",
        GOES_ON,
    )
}

pub(super) fn unconfirmed() -> Stop {
    refused(
        message("Could not confirm the join. Check `ck hub status` before retrying."),
        join_unconfirmed(),
    )
}

pub(super) fn with_origin(mut stop: Stop, origin: Vec<Value>) -> Stop {
    if let Stop::Refused { app, .. } = &mut stop {
        app.origin = origin;
    }
    stop
}

pub(super) fn apply_failure(error: CallFailure, previous: Option<&Name>) -> Stop {
    let origin = error.causes(REGISTRY);
    let CallFailure::Refused(refusal) = error else {
        return with_origin(unconfirmed(), origin);
    };
    known_apply_refusal(&refusal, previous, origin.clone())
        .unwrap_or_else(|| with_origin(unconfirmed(), origin))
}

/// Why two shared lists weren't joined. Every refusal comes before the join
/// begins, also one with a code that this version doesn't know. Only when the
/// answer is missing can nobody say whether it began.
pub(super) fn split_apply_failure(error: CallFailure) -> Stop {
    let origin = error.causes(REGISTRY);
    let refusal = match error {
        CallFailure::NoReply => return unconfirmed(),
        CallFailure::RouteRefused(error) => {
            let app = later(
                "split_blocked",
                "Not synced: a part of CortexKit on this computer didn't answer.",
                TRY_AGAIN,
            );
            return split_not_joined(app, error.map(|error| error.code), origin);
        }
        CallFailure::Refused(refusal) => refusal,
    };
    match refusal.code.as_str() {
        // The service puts this in the place of an answer that is too long.
        FRAME_TOO_LARGE => return unconfirmed(),
        "fed_not_ready" => {
            let app = later(
                "devices_unavailable",
                "Not synced: Connected Devices on this computer isn't ready yet.",
                "Wait a minute, then try again.",
            );
            return split_not_joined(app, None, origin);
        }
        "operator_confirmation_busy" => {
            let mut app = cannot_verify(Some("busy"));
            app.sentence = "Not synced: this computer is asking another question right now.".into();
            return split_not_joined(app, None, origin);
        }
        _ => {}
    }
    if let Some(stop) = known_apply_refusal(&refusal, None, origin.clone()) {
        return stop;
    }
    let sentence = match said_by(&refusal).map(|said| plain(&said, 400)) {
        Some(said) if said.ends_with(['.', '!', '?', '…']) => format!("Not synced: {said}"),
        Some(said) => format!("Not synced: {said}."),
        None => "Not synced: Fonsos and Projects on this computer refused it.".into(),
    };
    let app = later("split_blocked", sentence, TRY_AGAIN);
    split_not_joined(app, Some(refusal.code), origin)
}

/// For refusals that say the same in a terminal and in the app.
fn split_not_joined(mut app: Refusal, refused_with: Option<String>, origin: Vec<Value>) -> Stop {
    app.refused_with = refused_with;
    refused(
        message(format!("{} {}", app.sentence, app.next)),
        app.with_origin(origin),
    )
}

/// `None` for a code that `ck` has no words for.
fn known_apply_refusal(
    refusal: &ErrorBody,
    previous: Option<&Name>,
    origin: Vec<Value>,
) -> Option<Stop> {
    let detail = refusal.detail.as_ref();
    let (terminal, app) = match refusal.code.as_str() {
        "pending_writes" => return Some(pending_writes(refusal, previous)),
        "no_join_pending" => (
            "No join is waiting for confirmation. Run `ck hub status` to see your main computer.".into(),
            later(
                "no_join_pending",
                "No join is waiting for you any more.",
                "Try again to begin a new one.",
            ),
        ),
        "join_report_changed" => (
            "The join report changed again. Run `ck hub join` again to review it.".into(),
            later(
                "report_changed",
                "What comes along changed once more in the meantime.",
                "Try again and look at the new list.",
            ),
        ),
        "operator_declined" => (
            "Not joined. This computer uses the other main computer already, but its own projects and Fonsos wait until you run `ck hub join` again.".into(),
            declined(),
        ),
        "operator_presence_unavailable" => (
            match why_not_asked(detail) {
                Some(why) => format!("Not joined: {why}. Run `ck hub join` again when you can verify it's you on this computer."),
                None => "Not joined. Verifying it's you didn't complete. Try again when you can verify it's you on this computer.".into(),
            },
            cannot_verify(detail.and_then(|detail| detail["reason"].as_str())),
        ),
        "operator_confirmation_busy" => {
            return Some(refused(
                message("Could not confirm the join. Check `ck hub status` before retrying."),
                cannot_verify(Some("busy")).with_origin(origin),
            ))
        }
        _ => return join_refusal(refusal).map(|stop| with_origin(stop, origin)),
    };
    Some(refused(message(terminal), app.with_origin(origin)))
}

/// How many names one sentence has at most.
const NAMES_SHOWN: usize = 5;

/// Which Fonsos have no known place. Only the former main computer could still say where
/// they run, so waiting doesn't help. `None` where Fonsos and Projects named none: an older
/// version may only need a moment then.
fn fonsos_without_a_place(detail: Option<&Value>) -> Option<Stop> {
    let fonsos = detail?["fonsos"].as_array()?;
    let mut shown: Vec<_> = fonsos
        .iter()
        .filter_map(|fonso| fonso["name"].as_str())
        .map(|name| plain(name, 160))
        .filter(|name| !name.is_empty())
        .take(NAMES_SHOWN)
        .collect();
    if shown.is_empty() {
        return None;
    }
    if fonsos.len() > shown.len() {
        shown.push(format!("and {} more", fonsos.len() - shown.len()));
    }
    let which = if fonsos.len() == 1 {
        "This Fonso has"
    } else {
        "These Fonsos have"
    };
    let sentence = format!(
        "{which} no known place, and the computer that was your main one before can't be reached: {}.",
        shown.join(", ")
    );
    let next = "Turn that computer on and try again.";
    Some(refused(
        message(format!(
            "{} {next}",
            super::super::terminal_safe_string(&sentence)
        )),
        later("join_residence_unknown", sentence, next),
    ))
}

pub(super) fn join_refusal(refusal: &ErrorBody) -> Option<Stop> {
    if refusal.code == "join_residence_unknown" {
        if let Some(mut stop) = fonsos_without_a_place(refusal.detail.as_ref()) {
            if let Stop::Refused { app, .. } = &mut stop {
                app.use_origin = true;
            }
            return Some(with_origin(
                stop,
                hub::relayed(refusal.detail.as_ref(), REGISTRY),
            ));
        }
    }
    let (terminal, mut app) = match refusal.code.as_str() {
        "join_residence_unknown" => (
            "This computer hasn't confirmed where its Fonsos run yet, so run `ck hub join` again shortly.",
            later(
                "join_residence_unknown",
                "This computer hasn't confirmed yet where its Fonsos run.",
                TRY_AGAIN,
            ),
        ),
        "join_agent_retired_in_fleet" => (
            "A Fonso that's live on this computer is already retired on your other computers.",
            later(
                "join_agent_retired_in_fleet",
                "A Fonso that is active on this computer is retired on your other computers.",
                "A retired Fonso can't come back, so retire it on this computer too. Then try again.",
            ),
        ),
        "join_archived_agents_present" => (
            "A Fonso is archived on this computer. Restore it first, then join. Its archive couldn't be restored afterwards.",
            later(
                "join_archived_agents_present",
                "A Fonso is archived on this computer. Its archive couldn't be restored after joining.",
                "Restore the Fonso first, then try again.",
            ),
        ),
        "join_agent_archived_in_fleet" => (
            "A Fonso of this computer is archived on one of your other computers. Restore it there first, then join.",
            later(
                "join_agent_archived_in_fleet",
                "A Fonso of this computer is archived on one of your other computers.",
                "Restore the Fonso there first, then try again.",
            ),
        ),
        "join_agent_conflict" => (
            "A Fonso has another role or other relationships here than on your other computers.",
            never(
                "join_agent_conflict",
                "A Fonso has another role or other relationships here than on your other computers.",
                REPORT_IT,
            ),
        ),
        "join_agent_held_in_fleet" => (
            "A Fonso that would come along runs on another of your computers already.",
            never(
                "join_agent_held_in_fleet",
                "A Fonso that would come along runs on another of your computers already.",
                REPORT_IT,
            ),
        ),
        "join_agent_name_unavailable" => (
            "One of this computer's Fonsos has a name that your other computers use too, and no free one was found.",
            later(
                "join_agent_name_unavailable",
                "One of this computer's Fonsos has a name that your other computers use too, and no free one was found.",
                "Give that Fonso another name on this computer, then try again.",
            ),
        ),
        "join_record_refused" => (
            "Your other computers wouldn't accept something that this computer brings along.",
            never(
                "join_record_refused",
                "Your other computers wouldn't accept something that this computer brings along.",
                REPORT_IT,
            ),
        ),
        "join_hub_replaced" => (
            "This computer uses another main computer now than the one that this join was for. Choose the earlier one again, then try once more.",
            later(
                "join_hub_replaced",
                "This computer uses another main computer now than the one that this join was for.",
                "Choose the earlier one again, then try once more.",
            ),
        ),
        "join_not_cancellable" => (
            "The join has already started changing this computer and can only finish.",
            later(
                "join_not_cancellable",
                "The join has already begun and can only finish.",
                GOES_ON,
            ),
        ),
        "join_member_removed" => (
            "This computer was removed from your other computers earlier. Let it in again on one of them, then try again.",
            later(
                "join_member_removed",
                "This computer was removed from your other computers earlier.",
                "Let it in again on one of them, then try again.",
            ),
        ),
        _ => return None,
    };
    app.use_origin = true;
    Some(refused(
        message(terminal),
        app.with_origin(hub::relayed(refusal.detail.as_ref(), REGISTRY)),
    ))
}

pub(super) fn pending_writes(refusal: &ErrorBody, previous: Option<&Name>) -> Stop {
    let count = refusal
        .detail
        .as_ref()
        .and_then(|detail| detail["count"].as_u64());
    let shown = match count {
        Some(1) => "1 change".to_owned(),
        Some(count) => format!("{count} changes"),
        None => "changes".to_owned(),
    };
    let switch_back = match previous {
        Some(previous) => format!(
            "Switch back to it with `ck callosum hub set {}`",
            previous.terminal
        ),
        None => "Switch back to the computer that was its main computer before with `ck callosum hub set`"
            .to_owned(),
    };
    let terminal = message(format!("This computer has {shown} that its previous main computer hasn't confirmed yet. {switch_back}, wait a moment, then run `ck hub join` again."));

    let changes = match count {
        Some(1) => "1 change that isn't".to_owned(),
        Some(count) => format!("{count} changes that aren't"),
        None => "changes that aren't".to_owned(),
    };
    let next = match previous {
        Some(previous) if previous.this_computer => {
            "Make this computer its own main computer again, wait a moment, then join once more."
                .to_owned()
        }
        Some(previous) => format!(
            "Choose {} as the main computer again, wait a moment, then join once more.",
            previous.app
        ),
        None => "Choose the computer again that was the main computer before, wait a moment, then join once more.".to_owned(),
    };
    let mut app = later(
        "pending_writes",
        format!("This computer has {changes} saved yet with the main computer it used before."),
        next,
    );
    app.cause = hub::with_number(app.cause, "count", count);
    if let Some(previous) = previous {
        app = app.with_computer(previous);
    }
    refused(
        terminal,
        app.with_origin(hub::relayed(refusal.detail.as_ref(), REGISTRY)),
    )
}
