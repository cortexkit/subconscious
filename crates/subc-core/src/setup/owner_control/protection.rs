//! Settings protection, as setup and updates meet it. With it on, the service
//! uses only settings and programs that were approved, so what setup writes into
//! a settings file counts only after `config.plan` and `config.apply`, and
//! `supervisor.rescan` is refused.
//!
//! Replies are read as plain JSON: every member that only a newer service sends
//! is optional here, and an older one simply leaves it out.

use super::*;
use subc_control::config::ConfigControlRequest;

/// Planning reads every program file completely.
const PLAN_TIMEOUT: Duration = Duration::from_secs(60);
/// A module that has just started may not have described its settings yet, and
/// the service then can't plan. This is how long to try again.
const SETTLE: Duration = Duration::from_secs(20);
const PAUSE: Duration = Duration::from_millis(500);
/// How often a plan is made again because a file changed before its approval.
const PLANS: usize = 5;
/// Right after protection went on, the service records the release of each part
/// one after the other, and each record makes a plan stale. On a slow Mac that
/// took half a minute.
const FILES_SETTLE: Duration = Duration::from_secs(if cfg!(test) { 3 } else { 60 });

/// What a person is told after a program under one of CortexKit's modules, such
/// as a Fonso's command, asked for a change.
pub(in crate::setup) const WAITS: &str =
    "The person has to approve this. They get a card; run the same command again afterwards.";
const ELSEWHERE: &str = "Other changes to CortexKit's settings are waiting, too. Look at them with ck config plan. Then run the same command again.";
pub(in crate::setup) const SETTINGS_MOVED: &str =
    "CortexKit's settings changed while Setup was running.";

#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protection {
    On,
    /// It has never been on.
    Off,
    /// Somebody turned it off. A store that was set up anew after damage looks
    /// the same, so it counts as turned off, too: nothing may turn protection
    /// on behind the back of a person who may not want it.
    TurnedOff,
}

/// What became of the settings files as they are now.
#[derive(Debug, PartialEq, Eq)]
pub(in crate::setup) enum Approval {
    /// The files hold only what is approved already.
    Nothing,
    Approved {
        restart_required: bool,
    },
    /// The person gets a card. The files have to stay as they are until then,
    /// because the card is about their lines.
    Waits,
    SettingsMoved,
    Refused(String),
}

struct FilesPlan {
    digest: Value,
    view: Value,
}

enum PlanFilesError {
    Stale,
    Refused(String),
}

/// How an attempt to turn settings protection on ended.
#[doc(hidden)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TurnOn {
    TurnedOn,
    AlreadyOn,
    TurnedOff,
    /// Something here isn't as CortexKit sets it up, so a person has to look at
    /// it first. One sentence for each reason, the first one first.
    NotStandard(Vec<String>),
    /// "Verify it's you" doesn't work here yet, with what helps.
    NobodyToAsk(String),
    Failed(String),
    /// The service is older and has no way to turn it on by itself.
    Unknown,
}

/// Look, and turn nothing on.
#[doc(hidden)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Standing {
    On {
        /// How many changes wait for an approval.
        waiting: u64,
    },
    TurnedOff,
    /// The next setup or update turns it on.
    Ready,
    NotStandard(Vec<String>),
    NobodyToAsk(String),
    /// The service can't read its approved settings, so no module runs.
    Unreadable,
    Unknown,
}

fn protection(status: &Value) -> Option<Protection> {
    let approval = &status["status"]["approval"];
    match (approval["on"].as_bool()?, approval["since_ms"].is_u64()) {
        (true, _) => Some(Protection::On),
        (false, true) => Some(Protection::TurnedOff),
        (false, false) => Some(Protection::Off),
    }
}

/// The policy rows of a plan that a person decides about. After an update, the
/// next plan also has a row for each module whose new version looked at the
/// settings already approved. Such rows change nothing, and the service has no
/// question for a plan that holds nothing else.
pub(in crate::setup) fn decided_policy(changeset: &Value) -> impl Iterator<Item = &Value> {
    let rows = changeset["policy_changes"].as_array().into_iter().flatten();
    rows.filter(|row| row["path"] != "reviewed_program")
}

/// Whether the plan would change anything that is in force.
fn changes_something(view: &Value) -> bool {
    if view["nothing_to_approve"] == true {
        return false;
    }
    let holds = |value: &Value| match value {
        Value::Array(rows) => !rows.is_empty(),
        Value::Object(rows) => !rows.is_empty(),
        _ => false,
    };
    let changes = &view["plan"]["changeset"];
    ["fields", "affected_projects", "launch_manifests"]
        .iter()
        .any(|member| holds(&changes[member]))
        || decided_policy(changes).next().is_some()
}

/// A sentence for each thing that keeps an installation from being a standard one.
fn not_standard(rows: &Value) -> Vec<String> {
    let mut reasons = Vec::new();
    for row in rows.as_array().into_iter().flatten() {
        if let Some(message) = row["message"].as_str().map(str::trim) {
            if !message.is_empty() && !reasons.iter().any(|reason| reason == message) {
                reasons.push(message.to_owned());
            }
        }
    }
    reasons
}

/// Why what a step wrote for `own` modules would have no effect: the service
/// leaves the changed settings of a module that doesn't run out of its plan. An
/// older service refuses such a plan itself.
fn own_settings_wait(view: &Value, own: &impl Fn(&Value) -> bool) -> Option<String> {
    view["waiting_modules"]
        .as_array()?
        .iter()
        .find(|row| own(row))
        .map(|row| {
            let why = row["message"].as_str().unwrap_or(
                "A module that this is about doesn't run, so its changed settings wait.",
            );
            format!("{why} Run the same command again then.")
        })
}

fn has_code(rows: &Value, code: &str) -> bool {
    rows.as_array()
        .is_some_and(|rows| rows.iter().any(|row| row["code"] == code))
}

/// What passes by itself after the service and the modules have started: the
/// service hasn't confirmed yet that a process runs its module's program, a
/// module that is still starting hasn't said which settings it has, and the one
/// that knows the projects doesn't answer yet.
const STARTING: &[&str] = &[
    "process_not_checked",
    "settings_not_declared",
    "projects_unknown",
];

/// Whether nothing else speaks against the installation, so that it's worth
/// asking again.
fn passes_by_itself(rows: &Value) -> bool {
    rows.as_array().is_some_and(|rows| {
        !rows.is_empty()
            && rows.iter().all(|row| {
                row["code"]
                    .as_str()
                    .is_some_and(|code| STARTING.contains(&code))
            })
    })
}

/// The service's judgement of an installation that isn't protected.
enum Judgement {
    /// The digest of a plan that needs no check.
    Standard(Value),
    AlreadyOn,
    /// Only a person turns it on again.
    TurnedOff,
    NotStandard(Vec<String>),
    /// The service is older and doesn't judge.
    Unknown,
}

fn judgement(rows: &Value) -> Judgement {
    if has_code(rows, "already_on") {
        Judgement::AlreadyOn
    } else if has_code(rows, "turned_off_before") {
        Judgement::TurnedOff
    } else {
        Judgement::NotStandard(not_standard(rows))
    }
}

/// The one place that recognises a change that waits for the person's card.
#[doc(hidden)]
pub fn waits_for_approval(code: Option<&str>, reply: &Value) -> bool {
    matches!(
        code,
        Some("waiting_for_approval" | "config_approval_pending")
    ) || reply["waiting"] == true
        || reply["status"] == "waiting_for_approval"
}

fn code(error: &RpcError) -> Option<&str> {
    match error {
        RpcError::Refusal(Some(error), _) => Some(&error.code),
        _ => None,
    }
}

/// The files changed since the plan was made, so a new one may succeed.
fn stale(code: Option<&str>) -> bool {
    matches!(
        code,
        Some("plan_stale" | "config_changed_since_review" | "plan_unknown" | "plan_expired")
    )
}

/// The service can't answer yet, for example because a module is starting.
fn not_yet(code: Option<&str>) -> bool {
    matches!(
        code,
        Some(
            "config_busy"
                | "config_gated"
                | "config_review_timeout"
                | "module_review_unavailable"
                | "not_delivery_target"
        )
    )
}

fn unknown_operation(error: &RpcError) -> bool {
    matches!(
        code(error),
        Some("unknown_control_op" | "config_gate_inactive" | "unsupported")
    )
}

impl Client {
    async fn status(&mut self) -> Option<Value> {
        self.request(ConfigControlRequest::Status {}, CONTROL_RESPONSE_TIMEOUT)
            .await
            .ok()
    }

    async fn protection(&mut self) -> Option<(Protection, Value)> {
        let status = self.status().await?;
        Some((protection(&status)?, status))
    }

    /// Asks again for `patience` while the answer can still change by itself. Each plan
    /// can cost the service seconds of processor time.
    async fn stamp_plan(&mut self, patience: Duration) -> Result<Judgement, RpcError> {
        let started = Instant::now();
        loop {
            let reply = match self
                .request(ConfigControlRequest::Stamp {}, PLAN_TIMEOUT)
                .await
            {
                // Modules may still be taking in a safety level that was just chosen.
                Err(error)
                    if (not_yet(code(&error)) || stale(code(&error)))
                        && started.elapsed() < patience =>
                {
                    time::sleep(PAUSE).await;
                    continue;
                }
                Err(error) if unknown_operation(&error) => return Ok(Judgement::Unknown),
                Err(RpcError::Refusal(Some(error), _)) if error.code == "stamp_needs_review" => {
                    let rows = error.detail.map(|detail| detail["not_standard"].clone());
                    return Ok(judgement(&rows.unwrap_or_default()));
                }
                // A module that the person added keeps protection off, and the
                // service names it. No plan exists then that could say so.
                Err(RpcError::Refusal(Some(error), _))
                    if error.code == subc_control::REGISTRATION_CHANNEL_UNSUPPORTED =>
                {
                    return Ok(Judgement::NotStandard(vec![error.message]));
                }
                reply => reply?,
            };
            let view = &reply["view"];
            let refused = view["refusals"]
                .as_array()
                .is_some_and(|rows| !rows.is_empty());
            match view["standard"].as_bool() {
                None => return Ok(Judgement::Unknown),
                Some(true) if !refused => return Ok(Judgement::Standard(view["digest"].clone())),
                Some(_) => self.discard(&view["digest"]).await,
            }
            let rows = &view["not_standard"];
            if !refused && passes_by_itself(rows) && started.elapsed() < patience {
                time::sleep(PAUSE).await;
                continue;
            }
            let mut judged = judgement(rows);
            if let Judgement::NotStandard(reasons) = &mut judged {
                reasons.extend(not_standard(&view["refusals"]));
            }
            return Ok(judged);
        }
    }

    /// Nobody will answer this plan, so it needn't stay with the service.
    async fn discard(&mut self, digest: &Value) {
        if let Ok(digest) = serde_json::from_value(digest.clone()) {
            let _ = self
                .request(
                    ConfigControlRequest::PlanDiscard { digest },
                    CONTROL_RESPONSE_TIMEOUT,
                )
                .await;
        }
    }

    async fn apply(&mut self, digest: &Value) -> Result<Value, RpcError> {
        let digest = serde_json::from_value(digest.clone())
            .map_err(|error| RpcError::Other(format!("invalid plan: {error}")))?;
        self.request(
            ConfigControlRequest::Apply { digest },
            CONTROL_RESPONSE_TIMEOUT + operator_budget(),
        )
        .await
    }

    /// Plan what the settings files hold now. `None` when that is approved
    /// already. An error if settings of `own` modules would have to wait.
    async fn plan_files(
        &mut self,
        modules: &[&str],
        own: &(impl Fn(&Value) -> bool + Sync),
    ) -> Result<Option<FilesPlan>, PlanFilesError> {
        let started = Instant::now();
        loop {
            let request = ConfigControlRequest::Plan {
                base_generations: None,
                edits: None,
            };
            match self.request(request, PLAN_TIMEOUT).await {
                Ok(reply) => {
                    let view = &reply["view"];
                    if let Some(why) = own_settings_wait(view, own) {
                        self.discard(&view["digest"].clone()).await;
                        return Err(PlanFilesError::Refused(why));
                    }
                    let entries = &view["plan"]["changeset"]["launch_manifests"];
                    if !modules.is_empty()
                        && !modules.iter().any(|module| entries.get(module).is_some())
                    {
                        self.discard(&view["digest"].clone()).await;
                        return Ok(None);
                    }
                    if let Some(message) = view["refusals"][0]["message"].as_str() {
                        return Err(PlanFilesError::Refused(message.to_owned()));
                    }
                    return Ok(changes_something(view).then(|| FilesPlan {
                        digest: view["digest"].clone(),
                        view: view.clone(),
                    }));
                }
                Err(error) if not_yet(code(&error)) && started.elapsed() < SETTLE => {
                    time::sleep(PAUSE).await;
                }
                Err(error) if stale(code(&error)) => return Err(PlanFilesError::Stale),
                Err(error) => return Err(PlanFilesError::Refused(error.text())),
            }
        }
    }

    async fn apply_files(
        &mut self,
        modules: &[&str],
        own: &(impl Fn(&Value) -> bool + Sync),
        asking: &mut impl FnMut(&Value) -> bool,
    ) -> Approval {
        let mut reviewed = None;
        let started = Instant::now();
        let mut again = false;
        while started.elapsed() < FILES_SETTLE {
            if again {
                time::sleep(PAUSE).await;
            }
            again = true;
            let plan = match self.plan_files(modules, own).await {
                Ok(Some(plan)) => plan,
                Ok(None) => return Approval::Nothing,
                Err(PlanFilesError::Stale) => continue,
                Err(PlanFilesError::Refused(error)) => return Approval::Refused(error),
            };
            let changeset = &plan.view["plan"]["changeset"];
            if let Some(reviewed) = &reviewed {
                // The plan can include changes that aren't shown as rows.
                // Retry only if the complete set of changes is unchanged.
                if reviewed != changeset {
                    self.discard(&plan.digest).await;
                    return Approval::SettingsMoved;
                }
            } else {
                if !asking(&plan.view) {
                    self.discard(&plan.digest).await;
                    return Approval::Nothing;
                }
                reviewed = Some(changeset.clone());
            }
            match self.apply(&plan.digest).await {
                Ok(reply) if waits_for_approval(None, &reply) => return Approval::Waits,
                Ok(reply) => {
                    return Approval::Approved {
                        restart_required: reply["restart_required"] == true,
                    }
                }
                Err(error) if waits_for_approval(code(&error), &Value::Null) => {
                    return Approval::Waits
                }
                Err(error) if stale(code(&error)) => {}
                Err(error) => return Approval::Refused(refusal(error)),
            }
        }
        Approval::SettingsMoved
    }
}

/// Why the approval didn't come, for the person.
fn refusal(error: RpcError) -> String {
    let (code, detail) = match &error {
        RpcError::Refusal(Some(error), _)
            if error.code == "approval_declined"
                && error
                    .detail
                    .as_ref()
                    .is_some_and(|detail| detail["reason"] == "timeout") =>
        {
            return error.message.clone();
        }
        RpcError::Refusal(Some(error), _) => (error.code.as_str(), error.detail.as_ref()),
        RpcError::Timeout(_) => return "Nobody answered the question in time.".into(),
        _ => ("", None),
    };
    if [
        error_codes::OPERATOR_PRESENCE_UNAVAILABLE,
        "approval_surface_unavailable",
    ]
    .contains(&code)
    {
        if let Some(why) = subc_control::operator_prompt::refusal_sentence_in(detail) {
            return format!("Nobody could be asked: {why}.");
        }
    }
    match code {
        "approval_declined" | error_codes::OPERATOR_DECLINED
            if detail.is_some_and(|detail| detail["reason"] == "backoff") =>
        {
            error.text()
        }
        "approval_declined" | error_codes::OPERATOR_DECLINED => {
            "It wasn't confirmed that it's you.".into()
        }
        error_codes::OPERATOR_PRESENCE_UNAVAILABLE => {
            "Nobody answered the question in time.".into()
        }
        "approval_surface_unavailable" => ELSEWHERE.into(),
        _ => error.text(),
    }
}

impl Session {
    /// The current connection, without asking for the right to stop and start
    /// modules: reading and changing settings doesn't need it.
    async fn settings_client(&mut self) -> Result<&mut Client, String> {
        if let Some(error) = &self.stopped {
            return Err(error.clone());
        }
        if let (Some(client), Some(path)) = (&mut self.client, &self.path) {
            if !client.current(path).await {
                self.client = None;
            }
        }
        if self.client.is_none() {
            self.connect(Some(service_wait())).await?;
        }
        Ok(self.client.as_mut().expect("connected"))
    }
}

impl ModuleControl {
    /// Whether settings protection is on. `None` when the service doesn't
    /// answer or is too old to say.
    pub(in crate::setup) fn protection(&self) -> Option<Protection> {
        let mut session = self.session.lock().expect("module control state");
        let session: &mut Session = &mut session;
        self.block(async {
            let client = session.settings_client().await.ok()?;
            Some(client.protection().await?.0)
        })
    }

    /// Whether the settings files hold something that isn't approved yet.
    pub(in crate::setup) fn files_wait(&self) -> bool {
        let mut session = self.session.lock().expect("module control state");
        let session: &mut Session = &mut session;
        self.block(async {
            let Ok(client) = session.settings_client().await else {
                return false;
            };
            match client.plan_files(&[], &|_| false).await {
                Ok(Some(plan)) => {
                    client.discard(&plan.digest).await;
                    true
                }
                Ok(None) => false,
                // Something in the files can't even be planned.
                Err(_) => true,
            }
        })
    }

    pub(super) fn approve_instead(
        &self,
        refused: StepError,
        modules: &[&str],
    ) -> Result<Value, StepError> {
        if refused.code.as_deref() != Some("config_gated")
            || self.protection() != Some(Protection::On)
        {
            return Err(refused);
        }
        let text = match self.approve_entries(None, modules, modules) {
            Approval::Nothing | Approval::Approved { .. } => {
                return Ok(serde_json::json!({
                    "added": [], "removed": [], "changed_pending_reload": [],
                    "enabled_changes": [], "unchanged": 0,
                }))
            }
            Approval::Waits => WAITS.into(),
            Approval::SettingsMoved => {
                "CortexKit's settings changed while they were being approved. Run the same command again.".into()
            }
            Approval::Refused(reason) => reason,
        };
        Err(StepError {
            exit: 1,
            text,
            code: refused.code,
        })
    }

    /// Bring what the settings files hold now into force. `question` tells the
    /// person what "Verify it's you" is about. It is announced only if there is
    /// something to approve. `own` names the modules that the caller wrote
    /// something for. If one of them doesn't run, its settings can't come into
    /// force, and that isn't a success.
    pub(in crate::setup) fn approve_files(&self, question: Option<&str>, own: &[&str]) -> Approval {
        self.approve_entries(question, &[], own)
    }

    /// The same if one of `modules` has a new entry in the files, or whatever
    /// they hold if it's empty.
    fn approve_entries(&self, question: Option<&str>, modules: &[&str], own: &[&str]) -> Approval {
        self.review_files(
            question,
            modules,
            |row| {
                row["module_id"]
                    .as_str()
                    .is_some_and(|module| own.contains(&module))
            },
            |_| Some(Vec::new()),
        )
    }

    /// Ask about the complete plan only if it includes Setup's work. The
    /// review returns the other changes to show, or `None` to discard the plan.
    pub(in crate::setup) fn approve_setup(
        &self,
        question: &str,
        own_settings: impl Fn(&Value) -> bool + Sync,
        review: impl FnMut(&Value) -> Option<Vec<String>> + Send,
    ) -> Approval {
        self.review_files(Some(question), &[], own_settings, review)
    }

    fn review_files(
        &self,
        question: Option<&str>,
        modules: &[&str],
        own: impl Fn(&Value) -> bool + Sync,
        mut review: impl FnMut(&Value) -> Option<Vec<String>> + Send,
    ) -> Approval {
        use super::super::presentation;

        let mut session = self.session.lock().expect("module control state");
        let session: &mut Session = &mut session;
        let mut announced = false;
        let mut terminal = None;
        let approval = self.block(async {
            let client = match session.settings_client().await {
                Ok(client) => client,
                Err(error) => return Approval::Refused(error),
            };
            client
                .apply_files(modules, &own, &mut |view| {
                    let Some(other_changes) = review(view) else {
                        return false;
                    };
                    terminal = if let Some(question) = question {
                        announced = true;
                        presentation::settings_prompt(question, other_changes)
                    } else {
                        presentation::terminal_for_question()
                    };
                    true
                })
                .await
        });
        drop(terminal);
        if announced {
            presentation::prompt_ended();
        }
        approval
    }
}

fn with_client<T: Send>(
    connection: Option<&Path>,
    run: impl for<'a> FnOnce(
            &'a mut Client,
        )
            -> std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>
        + Send,
) -> Result<T, String> {
    let owner = ModuleControl::new(connection, "ck setup")?;
    owner.block(async {
        let path = connection_file::discover(connection)
            .map_err(|error| error.to_string())?
            .path;
        let mut client = Client::connect(&path).await?;
        Ok(run(&mut client).await)
    })
}

/// Turn settings protection on if this is a standard installation and nobody
/// has ever turned it off. Nobody is asked: the service itself judges what is
/// standard, and judges again when it applies the plan.
#[doc(hidden)]
pub fn turn_on(connection: Option<&Path>) -> TurnOn {
    turn_on_for_run(connection, None)
}

fn turn_on_for_run(
    connection: Option<&Path>,
    run: Option<&super::super::update_run::UpdateRun>,
) -> TurnOn {
    use super::super::update_run::{UpdateRun, STOPPED_SENTENCE};
    let missing = super::super::operator_prompt::missing().map(|missing| missing.prompt.message);
    let run = run.cloned();
    with_client(connection, |client| Box::pin(async move {
        tokio::select! {
            biased;
            () = UpdateRun::until_stopped(run.as_ref()) => TurnOn::Failed(STOPPED_SENTENCE.into()),
            outcome = client.turn_on(missing, run.as_ref()) => outcome,
        }
    })).unwrap_or_else(|error| {
        // Without an answer nobody knows whether it's on, so nothing is said.
        super::super::presentation::log(format!("settings protection: {error}"));
        TurnOn::Unknown
    })
}

/// The end of an update that went well. Returns the line that says that
/// protection was turned on. Whatever keeps it off is left to `ck doctor`, or
/// every update would repeat it.
#[doc(hidden)]
pub fn turn_on_after_update(connection: Option<&Path>) -> Option<String> {
    turn_on_after_update_for_run(connection, None)
}

#[doc(hidden)]
pub fn turn_on_after_update_for_run(
    connection: Option<&Path>,
    run: Option<&super::super::update_run::UpdateRun>,
) -> Option<String> {
    let outcome = turn_on_for_run(connection, run);
    super::super::presentation::log(outcome.for_log());
    outcome.line().filter(|_| outcome == TurnOn::TurnedOn)
}

/// What [`turn_on`] would find, for `ck doctor`.
#[doc(hidden)]
pub fn standing(connection: Option<&Path>) -> Standing {
    let missing = super::super::operator_prompt::missing().map(|missing| missing.prompt.message);
    with_client(connection, |client| Box::pin(client.standing(missing)))
        .unwrap_or(Standing::Unknown)
}

impl Client {
    async fn turn_on(
        &mut self,
        nobody_to_ask: Option<String>,
        run: Option<&super::super::update_run::UpdateRun>,
    ) -> TurnOn {
        match self.protection().await {
            None => return TurnOn::Unknown,
            Some((Protection::On, _)) => return TurnOn::AlreadyOn,
            Some((Protection::TurnedOff, _)) => return TurnOn::TurnedOff,
            Some((Protection::Off, _)) => {}
        }
        if let Some(message) = nobody_to_ask {
            return TurnOn::NobodyToAsk(message);
        }
        for _ in 0..PLANS {
            let digest = match self.stamp_plan(SETTLE).await {
                Ok(Judgement::Standard(digest)) => digest,
                Ok(Judgement::AlreadyOn) => return TurnOn::AlreadyOn,
                Ok(Judgement::TurnedOff) => return TurnOn::TurnedOff,
                Ok(Judgement::NotStandard(reasons)) => return TurnOn::NotStandard(reasons),
                Ok(Judgement::Unknown) => return TurnOn::Unknown,
                Err(error) => return TurnOn::Failed(error.text()),
            };
            if let Some(run) = run {
                // This standard plan is applied by policy, without a question.
                if let Err(error) = run.before_change() {
                    return TurnOn::Failed(error);
                }
            }
            match self.apply(&digest).await {
                Ok(_) => return TurnOn::TurnedOn,
                Err(error) if stale(code(&error)) => time::sleep(PAUSE).await,
                Err(error) => return TurnOn::Failed(error.text()),
            }
        }
        TurnOn::Failed("the installation kept changing while it was checked".into())
    }

    async fn standing(&mut self, nobody_to_ask: Option<String>) -> Standing {
        let Some(status) = self.status().await else {
            return Standing::Unknown;
        };
        if matches!(
            status["status"]["state"].as_str(),
            Some("store_missing" | "store_unverified")
        ) {
            return Standing::Unreadable;
        }
        match protection(&status) {
            None => return Standing::Unknown,
            Some(Protection::On) => {
                return Standing::On {
                    waiting: status["status"]["pending_proposals"].as_u64().unwrap_or(0),
                }
            }
            Some(Protection::TurnedOff) => return Standing::TurnedOff,
            Some(Protection::Off) => {}
        }
        if let Some(message) = nobody_to_ask {
            return Standing::NobodyToAsk(message);
        }
        // Nothing waits for this answer, and `ck doctor` measures the service meanwhile.
        match self.stamp_plan(Duration::ZERO).await {
            Ok(Judgement::Standard(digest)) => {
                self.discard(&digest).await;
                Standing::Ready
            }
            Ok(Judgement::TurnedOff) => Standing::TurnedOff,
            Ok(Judgement::NotStandard(reasons)) => Standing::NotStandard(reasons),
            Ok(Judgement::AlreadyOn | Judgement::Unknown) | Err(_) => Standing::Unknown,
        }
    }
}

/// Where a person turns settings protection on.
#[doc(hidden)]
pub const WHERE: &str = "Turn it on in Alfonso: Settings, Settings protection.";

/// What turns it on although `reasons` keep it from going on by itself. With only a
/// proxy to look at, the service asks one question that names it.
#[doc(hidden)]
pub fn where_to_turn_on(reasons: &[String]) -> &'static str {
    let only_proxy = !reasons.is_empty()
        && reasons
            .iter()
            .all(|reason| reason == subc_daemon::proxy_setting::UNCONFIRMED);
    if only_proxy {
        "Turn it on with ck config protect on."
    } else {
        WHERE
    }
}

/// The first two reasons, and how many more there are. All of them stand in
/// Alfonso and in the machine-readable answers.
#[doc(hidden)]
pub fn first_two<S: AsRef<str>>(reasons: &[S]) -> String {
    let mut text = reasons
        .iter()
        .take(2)
        .map(AsRef::as_ref)
        .collect::<Vec<_>>()
        .join(" ");
    match reasons.len() {
        0..=2 => {}
        3 => text.push_str(" There is 1 more."),
        all => text += &format!(" There are {} more.", all - 2),
    }
    text
}

impl TurnOn {
    /// Every outcome with all of its reasons, for the log of a setup or an
    /// update.
    pub fn for_log(&self) -> String {
        match self {
            Self::TurnedOn => "settings protection: turned on".into(),
            Self::AlreadyOn => "settings protection: on already".into(),
            Self::TurnedOff => "settings protection: stays off, somebody turned it off".into(),
            Self::NotStandard(reasons) => format!(
                "settings protection: stays off, this isn't a standard installation: {}",
                match reasons.as_slice() {
                    [] => "the service gave no reason".into(),
                    reasons => reasons.join(" "),
                }
            ),
            Self::NobodyToAsk(what_helps) => {
                format!("settings protection: stays off, nobody can be asked yet: {what_helps}")
            }
            Self::Failed(error) => {
                format!("settings protection: could not turn it on: {error}")
            }
            Self::Unknown => {
                "settings protection: the service didn't answer or is too old to turn it on".into()
            }
        }
    }

    /// The line for the end of a setup, or `None` when there is nothing to say.
    pub fn line(&self) -> Option<String> {
        match self {
            Self::TurnedOn => Some("Settings protection is on: when a program or a Fonso changes CortexKit's settings, the change waits for your approval.".into()),
            Self::NotStandard(reasons) => {
                let line = format!(
                    "Settings protection is off. {} {}",
                    where_to_turn_on(reasons),
                    first_two(reasons)
                );
                Some(line.trim_end().into())
            }
            Self::NobodyToAsk(what_helps) => Some(format!(
                "Settings protection is off for now. {what_helps}"
            )),
            Self::Failed(_) => Some(format!("Settings protection is off. {WHERE}")),
            Self::AlreadyOn | Self::TurnedOff | Self::Unknown => None,
        }
    }

    /// Whether protection is on now, with the reason if it isn't. `None` when
    /// the service is too old to say.
    pub fn state(&self) -> Option<(bool, Option<String>)> {
        match self {
            Self::TurnedOn | Self::AlreadyOn => Some((true, None)),
            Self::TurnedOff => Some((
                false,
                Some("Somebody turned it off on this computer.".into()),
            )),
            Self::NotStandard(reasons) => Some((
                false,
                Some(match reasons.as_slice() {
                    [] => "Something here isn't as CortexKit sets it up.".into(),
                    reasons => first_two(reasons),
                }),
            )),
            // What helps names commands, and the parts of the run say it already.
            Self::NobodyToAsk(_) => Some((
                false,
                Some("Nobody can be asked on this computer yet.".into()),
            )),
            Self::Failed(_) => Some((false, Some("The service couldn't turn it on.".into()))),
            Self::Unknown => None,
        }
    }
}

#[cfg(all(test, unix))]
mod tests;
