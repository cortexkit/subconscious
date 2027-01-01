//! Updating a module that didn't run before.

use super::*;
use crate::setup::{
    bus::{BusControl, BusRescan, BusStatus},
    execute_upgrade,
    install_journal::Journal,
    runtime::{CommandResult, CommandRunner},
    UpgradeOperation,
};
use serde_json::json;
use std::sync::{Arc, Mutex};

pub(super) const SETTLE: Duration = Duration::from_millis(300);
/// The same as for a real update, only shorter.
pub(super) const PATIENCE: crate::setup::parts_off::Patience = crate::setup::parts_off::Patience {
    down: SETTLE,
    start: BUDGET,
    after_stop: BUDGET,
    total: Duration::from_secs(5),
};
pub(super) const BUDGET: Duration = Duration::from_millis(1500);
const LINE: &str = "Agent Foundational Toolkit is updated. It isn't running, as before the update.";

fn fixture(aft: &str) -> switched_off_tests::Fixture {
    let mut fixture = switched_off_tests::Fixture::new(aft);
    fixture.backend.health_before.settle = SETTLE;
    fixture
}

#[test]
fn an_update_goes_on_past_a_module_that_did_not_run_before_it() {
    let mut fixture = fixture("broken");
    let started = Instant::now();
    let report = execute_upgrade(&fixture.plan(), &mut fixture.backend).unwrap();

    assert!(started.elapsed() < Duration::from_secs(60));
    // The new program had its start and stays.
    assert!(fixture.root.join("restart-aft").exists());
    assert_ne!(fixture.bytes(fixture.aft), switched_off_tests::OLD);
    // The next part had its turn.
    assert_eq!(fixture.bytes(fixture.mc), fixture.bytes(fixture.aft));
    assert!(fixture.root.join("restart-magic-context").exists());
    assert!(!Journal::exists(fixture.backend.inventory.manifest()).unwrap());

    let down = report.still_down();
    assert_eq!(down.len(), 1, "{down:?}");
    assert_eq!(down[0].module_id, "aft");
    assert_eq!(
        down[0].sentence,
        "Agent Foundational Toolkit still isn't running, as before the update."
    );
    assert_eq!(
        down[0].advice(),
        "Agent Foundational Toolkit still isn't running. Run ck doctor to see why and what you can do."
    );
    assert_eq!(report.left_stopped().count(), 0);
    let printed = &fixture.backend.lines.printed;
    assert!(printed.iter().any(|line| line == LINE), "{printed:?}");
    assert!(
        printed
            .iter()
            .any(|line| line.starts_with("upgraded ck-mc") && line.ends_with(", restarted")),
        "{printed:?}"
    );
}

#[test]
fn a_new_version_that_repairs_the_module_is_an_ordinary_update() {
    let mut fixture = fixture("repairable");
    let report = execute_upgrade(&fixture.plan(), &mut fixture.backend).unwrap();
    assert_eq!(report.still_down(), []);
    let printed = &fixture.backend.lines.printed;
    assert!(
        printed
            .iter()
            .any(|line| line.starts_with("upgraded ck-aft") && line.ends_with(", restarted")),
        "{printed:?}"
    );
}

#[test]
fn a_module_that_stays_down_still_needs_the_verified_file() {
    let mut fixture = fixture("broken");
    let target = fixture.aft;
    let backend = &mut fixture.backend;
    backend.create_rollback_copy(target).unwrap();
    backend.replace_destination(target).unwrap();
    backend.initiate_module_restart(target).unwrap();
    let waited = backend
        .poll_module_restart_completion(target, BUDGET, &mut |_| {})
        .unwrap();
    assert!(
        waited.contains("isn't running, as before the update"),
        "{waited}"
    );
    fs::write(
        fixture.root.join("bin").join(target.label()),
        "#!/bin/sh\necho 'fixture 0.2.0' # changed\n",
    )
    .unwrap();
    let error = backend.post_verify(target).unwrap_err();
    assert!(
        error.contains("no longer matches the verified replacement"),
        "{error}"
    );
}

/// The service's answers about one module, as a list of times and states.
#[derive(Clone, Default)]
pub(super) struct Service(Arc<Mutex<Answers>>);

struct Answers {
    since: Instant,
    /// From this time on, the module is so. `None` is no answer.
    states: Vec<(Duration, Option<State>)>,
    /// From this time on, the module's entry in the catalog has these members.
    entries: Vec<(Duration, Value)>,
    summary: Option<&'static str>,
}

impl Default for Answers {
    fn default() -> Self {
        Self {
            since: Instant::now(),
            states: Vec::new(),
            entries: Vec::new(),
            summary: None,
        }
    }
}

pub(super) type State = (&'static str, bool, &'static str);
pub(super) const HEALTHY: State = ("running", true, "ok");
pub(super) const DEGRADED: State = ("running", true, "degraded");
pub(super) const FAILED: State = ("failed", false, "unknown");
/// Its process lives and hasn't registered.
const STARTING: State = ("running", false, "unknown");

impl Service {
    fn says(&self, states: &[(u64, Option<State>)]) {
        let mut answers = self.0.lock().unwrap();
        answers.since = Instant::now();
        answers.states = states
            .iter()
            .map(|(ms, state)| (Duration::from_millis(*ms), *state))
            .collect();
    }

    /// The members of the module's catalog entry from the next answer on.
    pub(super) fn lists(&self, entries: &[(u64, Value)], summary: Option<&'static str>) {
        let mut answers = self.0.lock().unwrap();
        answers.summary = summary;
        answers.entries = entries
            .iter()
            .map(|(ms, entry)| (Duration::from_millis(*ms), entry.clone()))
            .collect();
    }

    fn entry(&self, module: &str) -> Value {
        let answers = self.0.lock().unwrap();
        let elapsed = answers.since.elapsed();
        let now = answers
            .entries
            .iter()
            .rev()
            .find(|(from, _)| *from <= elapsed);
        let mut entry = now.map_or_else(|| json!({}), |(_, entry)| entry.clone());
        entry["module_id"] = json!(module);
        entry
    }

    fn now(&self) -> Option<State> {
        let answers = self.0.lock().unwrap();
        let elapsed = answers.since.elapsed();
        answers
            .states
            .iter()
            .rev()
            .find(|(from, _)| *from <= elapsed)
            .and_then(|(_, state)| *state)
    }

    fn row(&self, module: &str) -> Option<Value> {
        let (state, live, health) = self.now()?;
        Some(
            json!({"module_id": module, "enabled": true, "state": state, "live": live,
            "health": health, "restart_count": 0}),
        )
    }

    fn status(&self, module: &str) -> Option<Value> {
        let row = self.row(module)?;
        let summary = self.0.lock().unwrap().summary;
        Some(json!({
            "module": row,
            "health": {"status": row["health"], "summary": summary},
            "catalog": self.entry(module),
        }))
    }
}

impl CommandRunner for Service {
    fn run(&mut self, _: &str, args: &[String]) -> Result<CommandResult, String> {
        let args = args.iter().map(String::as_str).collect::<Vec<_>>();
        let answer = match args.as_slice() {
            ["--json", "module", "list"] => {
                let rows = ["aft", "claustrum", "ckbus", "nats-server"].map(|id| self.row(id));
                rows[0].as_ref().map(|_| json!({"modules": rows}))
            }
            // The other module isn't there any more. The service keeps what it offered.
            ["--json", "catalog"] => Some(json!([
                self.entry("aft"),
                {"module_id": "entorhinal", "state": "stopped", "ready": false,
                 "capabilities": {"provides": ["project-identity/v1"]}},
            ])),
            ["--json", "module", "status", id] => self.status(id),
            ["--json", "provenance", id] => self.now().map(|(_, live, _)| {
                let observed = if live {
                    json!({"pid": 1, "spawned_at_ms": 1, "running_image": {"status": "match"}})
                } else {
                    json!({"running_image": {"reason": "not_running"}})
                };
                json!({"modules": [{"module_id": id, "daemon_observed": observed}]})
            }),
            _ => panic!("unexpected command {args:?}"),
        };
        Ok(CommandResult {
            success: answer.is_some(),
            stdout: answer.unwrap_or_default().to_string(),
            ..Default::default()
        })
    }
}

pub(super) struct Update {
    _root: cortexkit_test_support::ScratchDir,
    pub(super) backend: SystemUpgradeBackend,
    pub(super) target: UpgradeTarget,
    pub(super) service: Service,
}

/// An update of one module that was in the states `before` while it began.
fn begun(before: &[(u64, Option<State>)]) -> Update {
    begun_with(before, |_| {})
}

/// The same, with more that the service says from the beginning.
pub(super) fn begun_with(before: &[(u64, Option<State>)], also: impl FnOnce(&Service)) -> Update {
    let root = tests::fixture_dir("upgrade-still-down");
    let target = tests::upgrade_target("ck-aft");
    let mut backend = tests::managed_backend(root.path(), target, &root.join("ck-aft"));
    backend.health_before.settle = SETTLE;
    backend.health_before.patience = PATIENCE;
    let service = Service::default();
    service.says(before);
    also(&service);
    backend.runner = Box::new(service.clone());
    backend.note_health_before();
    Update {
        _root: root,
        backend,
        target,
        service,
    }
}

impl Update {
    /// How the wait for the restart ends when the module then goes through
    /// `after`, and how long it took.
    pub(super) fn restarted(
        &mut self,
        after: &[(u64, Option<State>)],
    ) -> (Result<String, String>, Duration) {
        self.service.says(after);
        let started = Instant::now();
        let waited = self
            .backend
            .poll_module_restart_completion(self.target, BUDGET, &mut |_| {});
        (waited, started.elapsed())
    }

    pub(super) fn is_down(&self) -> bool {
        self.backend.module_still_down(self.target).is_some()
    }
}

/// `ck doctor` must not blame an update for what was so before it.
#[test]
fn the_updates_record_names_the_modules_that_did_not_run_before() {
    use crate::window::{update::UpdateMetadata, upgrade_recording, Windows};

    for (state, down) in [(FAILED, true), (DEGRADED, false)] {
        let scratch = cortexkit_test_support::ScratchDir::new("upgrade-down-before");
        let root = scratch.path().canonicalize().unwrap();
        let set = Windows::at(&root, None).unwrap().lock_updates().unwrap();
        let staging = set.stage("Update".into(), 1_700_000_000_000).unwrap();
        let (_, recording) = upgrade_recording::record_during(staging.publish().unwrap(), || {
            begun(&[(0, Some(state))])
        });
        let record = root.join("windows").join(recording.id());
        let record = UpdateMetadata::read(&record).unwrap().unwrap();
        assert_eq!(
            record.down_before.unwrap().contains("aft"),
            down,
            "{state:?}"
        );
    }
}

#[test]
fn only_a_module_that_did_not_run_before_may_stay_down() {
    let after = [(0, Some(FAILED))];
    let mut update = begun(&[(0, Some(FAILED))]);
    let (waited, took) = update.restarted(&after);
    waited.unwrap();
    assert!(update.is_down());
    assert!(took >= SETTLE && took < BUDGET, "{took:?}");

    // Healthy before, worse than before, and nobody knows how it was.
    for before in [Some(HEALTHY), Some(DEGRADED), None] {
        let mut update = begun(&[(0, before)]);
        let (waited, took) = update.restarted(&after);
        let error = waited.unwrap_err();
        assert!(
            error.contains("did not become healthy"),
            "{before:?}: {error}"
        );
        assert!(took >= BUDGET, "{before:?}: {took:?}");
        assert!(!update.is_down(), "{before:?}");
    }
}

#[test]
fn a_repaired_module_may_start_slowly() {
    let mut update = begun(&[(0, Some(FAILED))]);
    let slow = SETTLE.as_millis() as u64 * 3;
    let (waited, took) = update.restarted(&[(0, Some(STARTING)), (slow, Some(HEALTHY))]);
    assert!(waited.unwrap().contains("live and healthy"));
    assert!(took >= SETTLE * 3, "{took:?}");
    assert!(!update.is_down());

    // One that never gets further is no failure of the update either.
    let mut update = begun(&[(0, Some(FAILED))]);
    let (waited, took) = update.restarted(&[(0, Some(STARTING))]);
    waited.unwrap();
    assert!(took >= BUDGET && update.is_down(), "{took:?}");

    // Without an answer nobody knows whether it runs.
    let mut update = begun(&[(0, Some(FAILED))]);
    update.restarted(&[(0, None)]).0.unwrap_err();
}

/// The update may begin right after the computer has started.
#[test]
fn a_module_in_the_middle_of_its_start_did_not_fail_before() {
    let mut update = begun(&[(0, Some(STARTING)), (100, Some(HEALTHY))]);
    update.restarted(&[(0, Some(FAILED))]).0.unwrap_err();

    let mut update = begun(&[(0, Some(STARTING))]);
    update.restarted(&[(0, Some(FAILED))]).0.unwrap();
    assert!(update.is_down());
}

/// It answers once and is gone again before the last check.
#[test]
fn a_module_that_falls_back_into_its_old_trouble_does_not_fail_the_update() {
    for (before, excused) in [(FAILED, true), (HEALTHY, false)] {
        let mut update = begun(&[(0, Some(before))]);
        update.restarted(&[(0, Some(HEALTHY))]).0.unwrap();
        assert_eq!(update.backend.fell_back(update.target), Ok(false));
        update.service.says(&[(0, Some(FAILED))]);
        assert_eq!(update.backend.fell_back(update.target), Ok(excused));
        assert_eq!(update.is_down(), excused);
    }
}

#[test]
fn a_start_that_fails_at_once_is_the_old_trouble_only_for_a_module_that_had_it() {
    for (before, now, excused) in [
        (Some(FAILED), Some(FAILED), true),
        (Some(HEALTHY), Some(FAILED), false),
        (Some(FAILED), None, false),
    ] {
        let mut update = begun(&[(0, before)]);
        update.service.says(&[(0, now)]);
        let answer = update
            .backend
            .start_failed_as_before(update.target, "no such driver".into());
        assert_eq!(answer.is_ok(), excused, "{before:?} {now:?}");
    }
}

/// Without the vault nobody can give the message bus its keys.
#[test]
fn the_message_bus_waits_for_a_vault_that_did_not_run_before() {
    let mut update = begun(&[(0, Some(FAILED))]);
    let (changed, detail) = update.backend.grant_message_keys(update.target).unwrap();
    assert!(!changed);
    assert!(
        detail.starts_with("The Credential Vault isn't running"),
        "{detail}"
    );
    let (changed, _) = update.backend.configure_message_bus(update.target).unwrap();
    assert!(!changed);
    let down = update.backend.still_down();
    assert_eq!(down.len(), 1);
    assert_eq!(down[0].name, "Credential Vault");
}

const VAULT_FAILING: State = ("running", true, "failing");

fn vault_update() -> Update {
    let root = tests::fixture_dir("upgrade-vault-health");
    let target = tests::upgrade_target("ck-claustrum");
    let mut backend = tests::managed_backend(root.path(), target, &root.join(target.label()));
    let auth = tests::upgrade_target("ck-auth");
    backend.targets.insert(
        auth.label().into(),
        ManagedUpgradeTarget {
            target: auth,
            destination: root.join(auth.label()),
            ..backend.targets[target.label()].clone()
        },
    );
    backend.health_before.settle = SETTLE;
    let service = Service::default();
    service.says(&[(0, Some(VAULT_FAILING))]);
    backend.runner = Box::new(service.clone());
    backend.note_health_before();
    Update {
        _root: root,
        backend,
        target,
        service,
    }
}

struct VaultCommands {
    service: Service,
    auth: PathBuf,
    grants: Arc<Mutex<Vec<Vec<String>>>>,
    keyring_is_closed: bool,
}

impl CommandRunner for VaultCommands {
    fn run(&mut self, program: &str, args: &[String]) -> Result<CommandResult, String> {
        if Path::new(program) != self.auth {
            return self.service.run(program, args);
        }
        if self.keyring_is_closed {
            assert_eq!(args, ["list", "--json"]);
            return Ok(CommandResult {
                success: false,
                exit_code: Some(4),
                stderr: "The system key store could not be reached".into(),
                ..Default::default()
            });
        }
        let names = args.iter().map(String::as_str).collect::<Vec<_>>();
        let stdout = match names.as_slice() {
            ["list", "--json"] => r#"{"v":1,"credentials":[]}"#,
            ["mint-signing-key", "--id", "signing:msgsig"] => "",
            ["grants"] => "no grants\n",
            ["grant", ..] => {
                self.grants.lock().unwrap().push(args.to_vec());
                "granted"
            }
            _ => panic!("unexpected vault command: {args:?}"),
        };
        Ok(CommandResult {
            success: true,
            exit_code: Some(0),
            stdout: stdout.into(),
            ..Default::default()
        })
    }
}

#[test]
fn a_repaired_vault_gives_the_message_bus_its_keys_after_update() {
    let mut update = vault_update();
    let auth = tests::upgrade_target("ck-auth");
    let grants = Arc::new(Mutex::new(Vec::new()));
    update.backend.runner = Box::new(VaultCommands {
        service: update.service.clone(),
        auth: update.backend.targets[auth.label()].destination.clone(),
        grants: grants.clone(),
        keyring_is_closed: false,
    });
    let waited = update.restarted(&[(0, Some(HEALTHY))]).0.unwrap();
    assert!(waited.contains("live and healthy"), "{waited}");
    assert_eq!(
        update.backend.grant_message_keys(auth),
        Ok((true, "The message bus may use its keys now".into()))
    );
    assert!(grants.lock().unwrap().iter().any(|args| args
        == &[
            "grant",
            "--principal",
            "reserved:ckbus",
            "--selector-kind",
            "exact",
            "--selector",
            "kem:bus-seal:1",
            "--operation",
            "open",
        ]));
    assert!(update.backend.still_down().is_empty());
    assert!(!update
        .backend
        .lines
        .printed
        .iter()
        .any(|line| line.contains("isn't")));
}

/// On a desktop that logs in by itself, the keyring is closed and the vault runs
/// without its key. The update goes on with the parts that come after this step.
#[test]
fn a_closed_keyring_does_not_end_the_update() {
    let mut update = vault_update();
    let auth = tests::upgrade_target("ck-auth");
    update.backend.runner = Box::new(VaultCommands {
        service: update.service.clone(),
        auth: update.backend.targets[auth.label()].destination.clone(),
        grants: Arc::default(),
        keyring_is_closed: true,
    });
    update.restarted(&[(0, Some(HEALTHY))]).0.unwrap();
    let (changed, said) = update.backend.grant_message_keys(auth).unwrap();
    assert!(!changed);
    assert!(
        said.contains("Log out, log in with your password, then run ck setup"),
        "{said}"
    );
    assert!(update.backend.lines.printed.contains(&said));
    // The bus needs the vault, too. Its step asks no program.
    let bus = tests::upgrade_target("ck-bus");
    let (changed, said) = update.backend.configure_message_bus(bus).unwrap();
    assert!(!changed);
    assert!(said.contains("can't read its key"), "{said}");
}

#[test]
fn a_vault_that_still_fails_after_update_is_not_called_healthy() {
    let mut update = vault_update();
    let waited = update.restarted(&[(0, Some(VAULT_FAILING))]).0.unwrap();
    assert!(
        waited.contains("isn't working properly, as before the update"),
        "{waited}"
    );
    assert_eq!(
        update.backend.grant_message_keys(tests::upgrade_target("ck-auth")),
        Ok((false, "The Credential Vault isn't running, so the message bus could not be given its keys. Run ck setup when it runs again".into()))
    );
    let down = update.backend.still_down();
    assert_eq!(down.len(), 1);
    assert_eq!(
        down[0].result_line(),
        "Credential Vault is updated. It isn't working properly, as before the update."
    );
    assert_eq!(
        down[0].advice(),
        "Credential Vault still isn't working properly. Run ck doctor to see why and what you can do."
    );
}

/// The service of a computer that is held: it lists its modules and starts none that is.
struct HeldComputer(Value);

impl CommandRunner for HeldComputer {
    fn run(&mut self, _: &str, args: &[String]) -> Result<CommandResult, String> {
        let stdout = match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
            ["--json", "module", "list"] => json!({"modules": self.0}),
            ["--json", "catalog"] => json!([]),
            _ => panic!("nothing else is asked or done: {args:?}"),
        };
        Ok(CommandResult {
            success: true,
            stdout: stdout.to_string(),
            ..Default::default()
        })
    }
}

/// On a copied computer the vault is stopped on purpose, and `ck setup` or `ck doctor`
/// wouldn't start it. Before the sign-in the vault runs, and the message bus doesn't.
#[test]
fn an_update_of_a_held_computer_leaves_the_message_bus_alone() {
    use crate::machine::Held;
    let stopped = |module, code| json!({"module_id": module, "state": "stopped", "live": false, "stopped": {"code": code}});
    let runs = |module| json!({"module_id": module, "state": "running", "live": true});
    for (held, modules) in [
        (
            Held::Copied,
            json!([stopped("claustrum", "copied_computer")]),
        ),
        (
            Held::NeedsSignIn,
            json!([
                runs("claustrum"),
                runs("callosum"),
                stopped("ckbus", "computer_needs_sign_in")
            ]),
        ),
    ] {
        let mut update = begun(&[(0, Some(HEALTHY))]);
        update.backend.health_before = Default::default();
        update.backend.runner = Box::new(HeldComputer(modules));
        let printed = update.backend.lines.printed.len();
        let target = update.target;
        for done in [
            update.backend.grant_message_keys(target),
            update.backend.configure_message_bus(target),
        ] {
            assert_eq!(done.unwrap(), (false, held.line().to_owned()));
        }
        assert_eq!(update.backend.lines.printed.len(), printed);
        assert!(update.backend.still_down().is_empty());
    }
}

struct Bus(Service);

impl BusControl for Bus {
    fn full_status(&mut self, module: &str) -> Option<Value> {
        self.0.status(module)
    }
    fn account(&self) -> u32 {
        unreachable!()
    }
    fn port_is_free(&mut self, _: u16) -> bool {
        unreachable!()
    }
    fn status(&mut self, _: &str) -> Result<Option<BusStatus>, String> {
        unreachable!()
    }
    fn provenance(&mut self, _: &str) -> Result<Option<u32>, String> {
        unreachable!()
    }
    fn rescan(&mut self) -> Result<BusRescan, String> {
        unreachable!()
    }
    fn restart(&mut self, _: &str, _: Duration) -> Result<(), String> {
        unreachable!()
    }
    fn now(&mut self) -> Instant {
        Instant::now()
    }
    fn sleep(&mut self, _: Duration) {
        unreachable!()
    }
}

#[test]
fn a_part_of_the_message_bus_may_stay_down_only_if_it_did_not_run_before() {
    for (before, expected) in [(FAILED, true), (HEALTHY, false)] {
        let mut update = begun(&[(0, Some(before))]);
        update.service.says(&[(0, Some(FAILED))]);
        let mut inner = Bus(update.service.clone());
        let health = &mut update.backend.health_before;
        let mut bus = health::BusAsBefore::new(&mut inner, health);
        assert!(!bus.stays_down("ckbus"), "it gets time to start");
        thread::sleep(SETTLE);
        assert_eq!(bus.stays_down("ckbus"), expected);
        let down = bus.finish(health);
        let names: Vec<_> = down.iter().map(|down| down.name.as_str()).collect();
        assert_eq!(names, ["Message Bus"][..usize::from(expected)]);
    }
}

/// The service of the fixture. From the time when the second part has its new
/// program, that one doesn't work, and the first part is in `states`: the first
/// one, and after a second the other one, if there is one.
struct GoesDown {
    service: Box<dyn CommandRunner>,
    root: PathBuf,
    states: (&'static str, Option<&'static str>),
    since: Option<Instant>,
}

impl CommandRunner for GoesDown {
    fn run(&mut self, program: &str, args: &[String]) -> Result<CommandResult, String> {
        if self.root.join("restart-magic-context").exists() {
            let since = *self.since.get_or_insert_with(Instant::now);
            let late = since.elapsed() >= Duration::from_secs(1);
            let state = self.states.1.filter(|_| late).unwrap_or(self.states.0);
            fs::write(self.root.join("aft"), state).unwrap();
            if fs::read(self.root.join("bin/ck-mc")).unwrap() != switched_off_tests::OLD {
                fs::write(self.root.join("magic-context"), "failed").unwrap();
            }
        }
        self.service.run(program, args)
    }
}

/// What the person reads about the parts after an update of the second one that
/// didn't work. The first part was in the state `before` when it began.
fn read_after_a_failed_update(
    before: &str,
    states: (&'static str, Option<&'static str>),
) -> Vec<String> {
    let mut fixture = fixture(before);
    fixture.backend.runner = Box::new(GoesDown {
        service: switched_off_tests::service(fixture.root.path()),
        root: fixture.root.path().to_owned(),
        states,
        since: None,
    });
    let mut plan = fixture.plan();
    let mc = fixture.mc;
    // The last check finds the failure without the wait of three minutes.
    plan.operations.retain(|op| {
        op.target() == Some(mc)
            && !matches!(op, UpgradeOperation::PollModuleRestartCompletion { .. })
    });
    let failure = execute_upgrade(&plan, &mut fixture.backend).unwrap_err();
    assert_eq!(fixture.bytes(mc), switched_off_tests::OLD, "{failure:?}");
    failure.report.advice()
}

#[test]
fn a_part_that_is_off_after_the_old_versions_are_back_is_named() {
    assert_eq!(
        read_after_a_failed_update("running", ("restarting", None)),
        ["Agent Foundational Toolkit is still off. Run `ck stack restart` to start CortexKit again; your Fonsos pause for about a minute."]
    );
}

#[test]
fn a_part_that_the_person_had_stopped_before_a_failed_update_is_not_named() {
    let nothing: [&str; 0] = [];
    for state in ["stopped", "disabled"] {
        assert_eq!(read_after_a_failed_update(state, (state, None)), nothing);
    }
}

#[test]
fn a_part_that_comes_up_slowly_after_a_failed_update_is_not_named() {
    let nothing: [&str; 0] = [];
    assert_eq!(
        read_after_a_failed_update("running", ("restarting", Some("running"))),
        nothing
    );
}
