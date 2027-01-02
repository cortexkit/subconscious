//! A computer as `ck setup` leaves it, and every way in which it can differ.
//! Each test runs in a process of its own, because the release lists come from
//! the environment's data folder and are signed with a test key.

use super::*;
use crate::caller_identity::CallerIdentity;
use crate::config_gate::{
    capture::{ConfigCapturer, OfflineProjectRegistry, ProjectRegistry},
    project_registry::{RegistryBatchFuture, RegistryFuture, RegistryRevision},
    root_io::RootIoPool,
    standard::tests::example,
    ApprovalFacts, ApprovalReply, PresenceDecision,
};
use crate::config_store::StoreRoot;
use crate::program_origin::unstamped::tests::{release_test_sandbox, signing_key};
use crate::program_origin::{kept_lists, unstamped::ReleaseLookup};
use crate::spawn_authority::{CapturedProgram, SpawnAuthorityRecord};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use cortexkit_release_index::{current_target, kept};
use ed25519_dalek::Signer;
use serde_json::json;
use sha2::Digest as _;
use std::path::PathBuf;
use std::sync::Arc;
use subc_config::ApprovalChannel;

#[cfg(unix)]
#[path = "take_over_tests.rs"]
mod take_over;

macro_rules! computer {
    ($test:ident) => {
        match release_test_sandbox(concat!(module_path!(), "::", stringify!($test))) {
            Some(root) => Computer::new(root),
            None => return,
        }
    };
}
pub(in super::super) use computer;

pub(in super::super) struct Computer {
    pub(in super::super) root: PathBuf,
    pub(in super::super) installation: Installation,
}

fn captured(program: &Path) -> CapturedProgram {
    let file = std::fs::File::open(program).unwrap();
    let identity = subc_os::retained_file_identity(&file).unwrap();
    CapturedProgram::read(program, program, &file, identity).unwrap()
}

/// Runs on a runtime of its own, because each test first starts itself again.
pub(in super::super) fn wait<T>(future: impl std::future::Future<Output = T>) -> T {
    tokio::runtime::Runtime::new().unwrap().block_on(future)
}

pub(in super::super) fn person(prompt: bool) -> ApprovalFacts {
    ApprovalFacts {
        connection: 7,
        owner_uid: true,
        desktop_app: false,
        attested_operator_app: false,
        os_prompt_available: prompt,
        phone: None,
        caller: CallerIdentity::default(),
    }
}

impl Computer {
    /// Every module that Setup can install, with the settings of Balanced.
    pub(in super::super) fn new(root: PathBuf) -> Self {
        let root = root.canonicalize().unwrap();
        let data = if cfg!(windows) {
            "windows-data"
        } else {
            "data"
        };
        let computer = Self {
            installation: Installation {
                system: standard::System::current(),
                data_dir: root.join(data).join("cortexkit"),
                connections: vec![root.join("run/subc-connection.json")],
            },
            root,
        };
        std::fs::create_dir_all(computer.installation.data_dir.join("bin")).unwrap();
        std::fs::create_dir_all(computer.root.join("config/cortexkit")).unwrap();
        std::fs::create_dir_all(computer.root.join("store")).unwrap();
        let modules: serde_json::Map<_, _> = standard::MODULES
            .iter()
            .map(|module| {
                (
                    module.id.to_owned(),
                    example(module, &computer.installation),
                )
            })
            .collect();
        for module in standard::MODULES {
            for path in computer.programs(module) {
                std::fs::write(&path, format!("\u{7f}ELF {}", path.display())).unwrap();
            }
        }
        computer.write_service(&json!({
            "version": 1, "storage": {"backend": "sqlite"}, "modules": modules,
            "reserved_capabilities": {"app-server/v1": "occipital", "tool-display/v1": "occipital"},
        }));
        computer.write_settings("aft", r#"{"asks": "sometimes"}"#);
        computer.write_settings("cerebellum", standard::settings_file("cerebellum").unwrap());
        computer.keep_list(1);
        computer
    }

    fn programs(&self, module: &StandardModule) -> Vec<PathBuf> {
        let mut programs = module.companion_paths(&self.installation);
        programs.push(module.program_path(&self.installation));
        programs
    }

    fn service_path(&self) -> PathBuf {
        self.root.join("subc.jsonc")
    }

    pub(in super::super) fn service(&self) -> Value {
        serde_json::from_slice(&std::fs::read(self.service_path()).unwrap()).unwrap()
    }

    pub(in super::super) fn write_service(&self, document: &Value) {
        let bytes = serde_json::to_vec_pretty(document).unwrap();
        std::fs::write(self.service_path(), bytes).unwrap();
    }

    pub(in super::super) fn edit(&self, edit: impl FnOnce(&mut Value)) {
        let mut document = self.service();
        edit(&mut document);
        self.write_service(&document);
    }

    pub(in super::super) fn settings_path(&self, module: &str) -> PathBuf {
        self.root.join(format!("config/cortexkit/{module}.jsonc"))
    }

    pub(in super::super) fn write_settings(&self, module: &str, text: &str) {
        std::fs::write(self.settings_path(module), text).unwrap();
    }

    /// Sign a list that names every program as it is now.
    pub(in super::super) fn keep_list(&self, made: u64) -> PathBuf {
        self.keep_list_with(made, |_| {})
    }

    fn keep_list_with(&self, made: u64, change: impl FnOnce(&mut Value)) -> PathBuf {
        let mut components = json!({});
        for module in standard::MODULES {
            for path in self.programs(module) {
                let digest = format!("{:x}", sha2::Sha256::digest(std::fs::read(&path).unwrap()));
                let binary = path
                    .file_name()
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .replace(".exe", "");
                let component = &mut components[module.component];
                component["release"] = json!("v1");
                component["version"] = json!("1.0.0");
                component["assets"][current_target().unwrap()][binary] = json!({
                    "url": "https://example.invalid/program", "sha256": digest,
                    "executable_sha256": digest,
                });
            }
        }
        change(&mut components);
        let index = serde_json::to_vec(&json!({
            "schema": 1, "channel": "alpha", "generated_at_ms": made, "components": components,
        }))
        .unwrap();
        let signature = STANDARD.encode(signing_key().sign(&index).to_bytes());
        let lists = self.installation.data_dir.join("release-index");
        std::fs::create_dir_all(&lists).unwrap();
        lists.join(kept::stage_generation(&lists, &index, &signature).unwrap())
    }

    pub(in super::super) fn owner(&self) -> Arc<RuntimeOwner> {
        self.owner_with(Arc::new(NoProjects))
    }

    fn owner_with(&self, projects: Arc<dyn ProjectRegistry>) -> Arc<RuntimeOwner> {
        let owner = self.owner_before_registrations(projects);
        self.declare(&owner, 10, "aft", AFT);
        self.declare(&owner, 11, "cerebellum", BROWSER);
        owner
    }

    fn owner_before_registrations(&self, projects: Arc<dyn ProjectRegistry>) -> Arc<RuntimeOwner> {
        let owner = RuntimeOwner::new(
            "standard-installation".into(),
            ConfigStore::open_digest_only_for_tests(
                StoreRoot::from_service_definition(self.root.join("store")).unwrap(),
            ),
            ConfigCapturer {
                fleet: Default::default(),
                daemon_path: self.service_path(),
                config_home: self.root.join("config"),
                projects,
            },
        )
        .with_installation(Some(self.installation.clone()));
        Arc::new(owner)
    }

    pub(in super::super) fn declare(
        &self,
        owner: &RuntimeOwner,
        connection: u64,
        module: &str,
        properties: &str,
    ) {
        let connection = ConnectionId::new(connection);
        let declaration = self.declaration(module, properties);
        owner
            .declare(connection, module, declaration, true)
            .unwrap();
        let program = standard::module(module)
            .unwrap()
            .program_path(&self.installation);
        self.run(owner, connection, module, &program, true);
    }

    pub(in super::super) fn declaration(
        &self,
        module: &str,
        properties: &str,
    ) -> ConfigDeclareRequest {
        let schema = json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object", "unevaluatedProperties": false,
            "x-ck-layers": ["user", "project"], "x-ck-apply": "live",
            "properties": serde_json::from_str::<Value>(properties).unwrap(),
        });
        let path = self.settings_path(module);
        ConfigDeclareRequest::new(schema, path.to_string_lossy(), vec![])
    }

    /// The service starts `module` while Settings protection is on, and the
    /// module says which settings it has.
    pub(in super::super) fn start(
        &self,
        owner: &RuntimeOwner,
        connection: u64,
        module: &str,
        properties: &str,
        is_release: bool,
    ) {
        let connection = ConnectionId::new(connection);
        let path = standard::module(module)
            .unwrap()
            .program_path(&self.installation);
        let program = captured(&path);
        let record = SpawnAuthorityRecord::new("computer", connection.get(), module);
        let lists = self.installation.data_dir.join("release-index");
        let release = match kept_lists::look_up(owner.release_rule(), &lists, &program) {
            ReleaseLookup::Match(evidence) if is_release => Some(evidence),
            _ => None,
        };
        let candidate = is_release.then_some(subc_protocol::peer::CallerOrigin::Release);
        assert_eq!(release.is_some(), is_release);
        record.record_launch_origin(
            &owner.origin_rechecks,
            Some(program),
            true,
            release,
            #[cfg(feature = "dev-placement")]
            None,
            candidate,
        );
        record.record_admission(false);
        {
            let mut state = owner.lock().unwrap();
            let admitted = admission::AdmissionCache::from_state(&state).admitted_program(module);
            assert!(admitted.is_some());
            let spawn = delivery::spawn_for_test(&mut state, module, record, admitted);
            state.delivery.run_for_test(connection, spawn);
        }
        let declaration = self.declaration(module, properties);
        owner
            .declare(connection, module, declaration, true)
            .unwrap();
    }

    /// The program of `module` runs on `connection`, and says neither which
    /// settings it has nor yet that it works.
    pub(in super::super) fn run_without_settings(
        &self,
        owner: &RuntimeOwner,
        connection: u64,
        module: &str,
    ) {
        let program = standard::module(module)
            .unwrap()
            .program_path(&self.installation);
        self.run(owner, ConnectionId::new(connection), module, &program, true);
    }

    /// The process on `connection` was started by the service from the file at
    /// `program`.
    fn run(
        &self,
        owner: &RuntimeOwner,
        connection: ConnectionId,
        module: &str,
        program: &Path,
        proven: bool,
    ) {
        let record = SpawnAuthorityRecord::new("computer", connection.get(), module);
        let program = captured(program);
        let runs_others_code = crate::program_origin::unstamped::runs_others_code(&program);
        record.record_launch_origin(
            &owner.origin_rechecks,
            Some(program),
            !runs_others_code,
            None,
            #[cfg(feature = "dev-placement")]
            None,
            (!runs_others_code).then_some(subc_protocol::peer::CallerOrigin::Release),
        );
        if runs_others_code {
            record.prove_program_without_origin();
        }
        record.record_admission(true);
        record.complete_image_proof(proven);
        let mut state = owner.lock().unwrap();
        let spawn = delivery::spawn_for_test(&mut state, module, record, None);
        if runs_others_code {
            // The others have no release list evidence here, so their mark would
            // be ruled out where a real one stays.
            state.delivery.track_mark(&spawn);
        }
        state.delivery.run_for_test(connection, spawn);
    }
}

/// Built-in values: `asks` is Balanced's, `reach` is only Open's.
const AFT: &str = r#"{
    "asks": {"type": "string", "description": "Asks", "default": "sometimes",
        "enum": ["never", "sometimes", "always"], "x-ck-bound": "raise_only",
        "x-ck-ordering": ["never", "sometimes", "always"],
        "x-ck-safety": {
            "open": {"value": "never", "line": "Never asks"},
            "balanced": {"value": "sometimes", "line": "Asks sometimes"},
            "careful": {"value": "sometimes", "line": "Asks sometimes"},
            "locked": {"value": "always", "line": "Always asks"}}},
    "lines": {"type": "integer", "description": "Lines", "default": 40},
    "$schema": {"type": "string", "description": "For editors", "x-ck-required": false},
    "labels": {"type": "object", "unevaluatedProperties": false, "patternProperties": {
        "^[a-z]+$": {"type": "string", "description": "Label", "x-ck-required": false}}}
}"#;
pub(in super::super) const BROWSER: &str = r#"{"browser": {"type": "object", "unevaluatedProperties": false,
    "properties": {
        "mode": {"type": "string", "description": "Mode", "default": "off",
            "enum": ["off", "automatic", "manual"]},
        "path": {"type": "string", "description": "Path", "default": "", "x-ck-kind": "path"}
    }}}"#;

struct NoProjects;
impl ProjectRegistry for NoProjects {
    fn provider_configured(&self) -> bool {
        false
    }
    fn snapshot_scoped<'a>(
        &'a self,
        module: &'a str,
        scope: &'a RegistryScope,
    ) -> RegistryFuture<'a> {
        OfflineProjectRegistry.snapshot_scoped(module, scope)
    }
}

struct OneProject {
    pool: RootIoPool,
    reply: cortexkit_project_identity::EnumerateReply,
}

impl OneProject {
    fn new(root: &Path) -> Self {
        let handle = subc_os::open_directory_nofollow_all(root).unwrap();
        #[cfg(unix)]
        let id = {
            let id = subc_os::retained_file_identity(&handle).unwrap();
            format!("unix:{}:{}", id.device, id.inode)
        };
        #[cfg(windows)]
        let id = {
            let id = subc_os::retained_file_index(&handle).unwrap();
            format!("windows:{}:{}", id.volume_serial, id.file_index)
        };
        let approval = json!({"state": "approved", "journalSeq": 1});
        Self {
            pool: RootIoPool::new().unwrap(),
            reply: serde_json::from_value(json!({
                "generation": 7, "incarnation": "one-project", "workspaces": [],
                "projects": [{"projectId": "site", "name": "Site", "roots": [root],
                    "implicit": false, "refKind": "local", "workspaceId": null,
                    "rootRecords": [{"root": root, "remotes": [],
                        "incarnation": {"kind": "token", "value": "checkout"},
                        "registrationEpoch": null, "identity": "bound",
                        "approval": approval, "fileId": id}]}],
            }))
            .unwrap(),
        }
    }
}

impl ProjectRegistry for OneProject {
    fn snapshot_scoped<'a>(
        &'a self,
        module: &'a str,
        scope: &'a RegistryScope,
    ) -> RegistryFuture<'a> {
        Box::pin(RegistryRevision::from_scope(
            &self.pool,
            &self.reply,
            module,
            scope,
        ))
    }
    fn capture_batch<'a>(
        &'a self,
        scopes: &'a BTreeMap<String, RegistryScope>,
    ) -> RegistryBatchFuture<'a> {
        Box::pin(async move {
            let mut captured = BTreeMap::new();
            for (module, scope) in scopes {
                captured.insert(module.clone(), self.snapshot_scoped(module, scope).await?);
            }
            Ok((Some(self.reply.clone()), captured))
        })
    }
}

/// What the registry says about the ready modules.
pub(in super::super) type Ready = BTreeMap<String, ConnectionId>;

/// The process on `connection` answers a health check.
pub(in super::super) fn answers_health(owner: &RuntimeOwner, connection: u64) {
    let state = owner.lock().unwrap();
    let spawn = state.delivery.spawn_on(ConnectionId::new(connection));
    spawn.unwrap().authority().unwrap().note_ready();
}

/// The plan that `config.stamp` makes.
pub(in super::super) fn plan(owner: &Arc<RuntimeOwner>, kind: PlanKind) -> ConfigPlanView {
    plan_with(owner, kind, &Ready::new())
}

pub(in super::super) fn plan_with(
    owner: &Arc<RuntimeOwner>,
    kind: PlanKind,
    ready: &Ready,
) -> ConfigPlanView {
    wait(async {
        let prepared = owner.prepare_capture(kind).await.unwrap();
        let prepared = if matches!(kind, PlanKind::Stamp | PlanKind::Change) {
            owner
                .judge_installation(prepared, ready.clone())
                .await
                .unwrap()
        } else {
            prepared
        };
        owner.finish_plan(prepared, daemon_review).unwrap()
    })
}

pub(in super::super) fn begin(
    owner: &RuntimeOwner,
    view: &ConfigPlanView,
    facts: &ApprovalFacts,
) -> Result<ApplyChallenge> {
    let order = owner.next_settings_request_order();
    owner.begin_approval_inner(
        &view.digest,
        facts,
        None,
        Some((order, super::ApplyPresence::Local)),
    )
}

pub(in super::super) fn finish(
    owner: &Arc<RuntimeOwner>,
    challenge: &ApplyChallenge,
    facts: &ApprovalFacts,
    before: impl FnOnce(),
) -> Result<u64> {
    finish_with(owner, challenge, facts, &Ready::new(), before)
}

pub(in super::super) fn finish_with(
    owner: &Arc<RuntimeOwner>,
    challenge: &ApplyChallenge,
    facts: &ApprovalFacts,
    ready: &Ready,
    before: impl FnOnce(),
) -> Result<u64> {
    let attempt = challenge.attempt();
    wait(owner.recheck_standard(attempt, ready.clone()))?;
    before();
    let reply = match challenge {
        ApplyChallenge::WithoutPresence { .. } => ApplyReply::WithoutPresence,
        ApplyChallenge::Interactive(_) | ApplyChallenge::SettingsPresence { .. } => {
            ApprovalReply::Presence(PresenceDecision::InteractiveApproval).into()
        }
    };
    let request = ApprovalRequest::for_attempt(attempt);
    owner.finish_approval_with_commit_window(attempt, facts, reply, 5, None, request, None)
}

fn turn_on(owner: &Arc<RuntimeOwner>) -> Result<u64> {
    let view = plan(owner, PlanKind::Stamp);
    let facts = person(false);
    let challenge = begin(owner, &view, &facts)?;
    assert!(matches!(challenge, ApplyChallenge::WithoutPresence { .. }));
    finish(owner, &challenge, &facts, || {})
}

type Reasons = Vec<(String, Option<String>, Option<String>)>;

fn reasons(view: &ConfigPlanView) -> Reasons {
    view.not_standard
        .iter()
        .map(|row| (row.code.clone(), row.module_id.clone(), row.setting.clone()))
        .collect()
}

#[track_caller]
fn assert_differs(owner: &Arc<RuntimeOwner>, expected: &[(&str, Option<&str>, Option<&str>)]) {
    let view = plan(owner, PlanKind::Stamp);
    let expected: Reasons = expected
        .iter()
        .map(|(code, module, setting)| {
            (
                (*code).into(),
                module.map(str::to_owned),
                setting.map(str::to_owned),
            )
        })
        .collect();
    assert_eq!(reasons(&view), expected, "{:#?}", view.not_standard);
    assert_eq!(view.standard, Some(false));
    assert!(view
        .not_standard
        .iter()
        .all(|row| row.message.ends_with('.')));
    // It can't be applied by a program without a check, and also not with
    // "Verify it's you": it needs the review.
    let error = begin(owner, &view, &person(true)).err().unwrap();
    assert_eq!(error.code, "approval_surface_unavailable");
    assert!(owner.plan_needs_a_person(&view.digest).unwrap());
}

#[test]
fn a_new_computer_turns_it_on_without_a_question() {
    let computer = computer!(a_new_computer_turns_it_on_without_a_question);
    let owner = computer.owner();
    let view = plan(&owner, PlanKind::Stamp);
    assert_eq!(reasons(&view), []);
    assert_eq!(view.standard, Some(true));
    assert_eq!(view.safety_level, Some(SafetyLevel::Balanced));
    // A setup without a terminal can apply it, too.
    assert!(!owner.plan_needs_a_person(&view.digest).unwrap());

    assert_eq!(turn_on(&owner).unwrap(), 1);
    let (history, _) = owner.history().unwrap();
    assert_eq!(
        history[0].approval_channel,
        ApprovalChannel::StandardInstallation
    );
    assert_eq!(
        history[0].presence_skipped.as_deref(),
        Some("standard_installation")
    );
    let status = owner.status().unwrap();
    let approval = status.approval.clone().unwrap();
    assert!(approval.on);
    assert_eq!(
        approval.channel,
        Some(ApprovalChannel::StandardInstallation)
    );
    // Nothing waits, and nothing is held back.
    for status in [status, owner.polled_status().unwrap()] {
        assert_eq!(status.pending_proposals, 0);
        assert_eq!(status.gated_modules, Vec::<String>::new());
    }
}

#[test]
fn remote_builds_is_standard_with_a_listed_program_or_when_absent() {
    let computer = computer!(remote_builds_is_standard_with_a_listed_program_or_when_absent);
    let view = plan(&computer.owner(), PlanKind::Stamp);
    assert_eq!(view.standard, Some(true), "{:?}", reasons(&view));
    let program = standard::module("motor")
        .unwrap()
        .program_path(&computer.installation);
    std::fs::write(&program, "a program that is not listed").unwrap();
    assert_differs(
        &computer.owner(),
        &[(codes::NOT_A_RELEASE, Some("motor"), None)],
    );
    std::fs::remove_file(program).unwrap();
    computer.edit(|service| {
        service["modules"]
            .as_object_mut()
            .unwrap()
            .remove("motor")
            .unwrap();
    });
    let view = plan(&computer.owner(), PlanKind::Stamp);
    assert_eq!(view.standard, Some(true), "{:?}", reasons(&view));
}

#[test]
fn chat_bots_is_standard_with_its_program_from_a_signed_release() {
    let computer = computer!(chat_bots_is_standard_with_its_program_from_a_signed_release);
    let name = if cfg!(windows) {
        "ck-wernicke.exe"
    } else {
        "ck-wernicke"
    };
    let program = computer.installation.data_dir.join("bin").join(name);
    let bytes = b"\x7fELF Chat Bots release 1.0.0";
    std::fs::write(&program, bytes).unwrap();
    computer.edit(|service| {
        service["modules"]["wernicke"] = json!({
            "program": program, "reserved": true, "registration_channel": true,
        });
    });
    let view = plan(&computer.owner(), PlanKind::Stamp);
    assert_eq!(view.standard, Some(false));

    let digest = format!("{:x}", sha2::Sha256::digest(bytes));
    computer.keep_list_with(2, |components| {
        components["wernicke"] = json!({
            "repository": "cortexkit/wernicke", "release": "v1.0.0", "version": "1.0.0",
            "assets": {current_target().unwrap(): {"ck-wernicke": {
                "url": "https://example.invalid/ck-wernicke.zip",
                "sha256": digest, "executable_sha256": digest,
            }}},
        });
    });
    let view = plan(&computer.owner(), PlanKind::Stamp);
    assert_eq!(view.standard, Some(true), "{:?}", reasons(&view));
}

/// Without this, a program could change a setting while protection is on and
/// have it approved by turning on what is on already.
/// Setup writes the chosen safety level into the settings files, the service's own
/// among them, before it turns protection on.
#[test]
fn the_services_own_settings_wait_for_nothing_once_they_are_approved() {
    let computer = computer!(the_services_own_settings_wait_for_nothing_once_they_are_approved);
    let owner = computer.owner();
    computer.write_settings("daemon", r#"{"settings_changes": "prompt_loosening"}"#);
    assert_eq!(turn_on(&owner).unwrap(), 1);
    let status = owner.polled_status().unwrap();
    assert_eq!(status.pending_proposals, 0);
    assert_eq!(status.gated_modules, Vec::<String>::new());

    computer.write_settings("daemon", r#"{"settings_changes": "no_prompt"}"#);
    assert_eq!(owner.polled_status().unwrap().pending_proposals, 1);
}

#[test]
fn it_never_approves_a_change_while_it_is_on() {
    let computer = computer!(it_never_approves_a_change_while_it_is_on);
    let owner = computer.owner();
    turn_on(&owner).unwrap();
    computer.write_settings("aft", r#"{"asks": "always"}"#);
    assert_differs(&owner, &[(codes::ALREADY_ON, None, None)]);
}

#[test]
fn a_changed_entry_needs_the_review() {
    let computer = computer!(a_changed_entry_needs_the_review);
    let before = computer.service();
    let aft = Some("aft");
    for (edit, expected) in [
        (
            json!({"args": ["--more"]}),
            vec![(codes::ARGUMENTS, aft, Some("/modules/aft/args"))],
        ),
        (
            json!({"env": {"LD_PRELOAD": "/tmp/x"}}),
            vec![(codes::ENVIRONMENT, aft, Some("/modules/aft/env"))],
        ),
        (
            json!({"reserved": null}),
            vec![(
                codes::DECLARATION_MISSING,
                aft,
                Some("/modules/aft/reserved"),
            )],
        ),
        (
            json!({"overlap": "safe"}),
            vec![(codes::LAUNCH_SETTING, aft, Some("/modules/aft/overlap"))],
        ),
    ] {
        computer.write_service(&before);
        computer.edit(|service| {
            for (member, value) in edit.as_object().unwrap() {
                if value.is_null() {
                    let entry = service["modules"]["aft"].as_object_mut().unwrap();
                    entry.remove(member);
                } else {
                    service["modules"]["aft"][member] = value.clone();
                }
            }
        });
        assert_differs(&computer.owner(), &expected);
    }

    computer.write_service(&before);
    computer.edit(|service| service["port"] = json!(7000));
    assert_differs(
        &computer.owner(),
        &[(codes::SERVICE_SETTING, None, Some("/port"))],
    );

    computer.write_service(&before);
    computer.edit(|service| {
        let mut own = service["modules"]["aft"].clone();
        own["reserved"] = json!(true);
        service["modules"]["mine"] = own;
    });
    assert_differs(
        &computer.owner(),
        &[
            (codes::NOT_A_RELEASE, Some("mine"), None),
            (codes::UNKNOWN_MODULE, Some("mine"), Some("/modules/mine")),
        ],
    );
}

#[test]
fn a_program_that_is_no_release_needs_the_review() {
    let computer = computer!(a_program_that_is_no_release_needs_the_review);
    let program = |id: &str| {
        standard::module(id)
            .unwrap()
            .program_path(&computer.installation)
    };
    // Another place for the same file.
    let elsewhere = computer.root.join(program("aft").file_name().unwrap());
    std::fs::copy(program("aft"), &elsewhere).unwrap();
    let before = computer.service();
    computer.edit(|service| service["modules"]["aft"]["program"] = json!(elsewhere));
    assert_differs(
        &computer.owner(),
        &[(
            codes::OTHER_PROGRAM,
            Some("aft"),
            Some("/modules/aft/program"),
        )],
    );
    computer.write_service(&before);

    // The file of another module is a release, but not of this one.
    let original = std::fs::read(program("aft")).unwrap();
    std::fs::copy(program("insula"), program("aft")).unwrap();
    assert_differs(
        &computer.owner(),
        &[(codes::NOT_A_RELEASE, Some("aft"), None)],
    );
    std::fs::write(program("aft"), "\u{7f}ELF my own build").unwrap();
    assert_differs(
        &computer.owner(),
        &[(codes::NOT_A_RELEASE, Some("aft"), None)],
    );
    std::fs::write(program("aft"), original).unwrap();

    // A program that a module starts itself.
    let companion = standard::module("claustrum")
        .unwrap()
        .companion_paths(&computer.installation);
    let original = std::fs::read(&companion[0]).unwrap();
    std::fs::write(&companion[0], "\u{7f}ELF my own build").unwrap();
    assert_differs(
        &computer.owner(),
        &[(codes::NOT_A_RELEASE, Some("claustrum"), None)],
    );
    std::fs::write(&companion[0], original).unwrap();
    assert_eq!(
        plan(&computer.owner(), PlanKind::Stamp).standard,
        Some(true)
    );

    // CortexKit withdrew the version.
    computer.keep_list_with(2, |components| {
        components["aft"]["min_version"] = json!("1.0.1")
    });
    assert_differs(
        &computer.owner(),
        &[(codes::NOT_A_RELEASE, Some("aft"), None)],
    );
}

#[test]
fn a_changed_setting_needs_the_review() {
    let computer = computer!(a_changed_setting_needs_the_review);
    let owner = computer.owner();
    let aft = Some("aft");
    let changed = |setting| [(codes::SETTING_CHANGED, aft, Some(setting))];
    for (settings, setting) in [
        (r#"{"lines": 41}"#, "/lines"),
        (r#"{"labels": {"a": "b"}}"#, "/labels/a"),
    ] {
        computer.write_settings("aft", settings);
        assert_differs(&owner, &changed(setting));
    }
    computer.write_settings("aft", r#"{"unknown": 1}"#);
    assert_differs(
        &owner,
        &[(codes::SETTINGS_FILE_REFUSED, aft, Some("/unknown"))],
    );
    let file = computer.settings_path("aft");
    assert_eq!(
        plan(&owner, PlanKind::Stamp).not_standard[0].message,
        format!(
            "CortexKit doesn't accept `unknown` in {}.",
            crate::privileged_prompt::path_from_home(
                &file,
                crate::privileged_prompt::home_folders()
            )
            .display()
        )
    );
    computer.write_settings("aft", "{");
    let view = plan(&owner, PlanKind::Stamp);
    assert_eq!(view.not_standard[0].code, codes::SETTINGS_FILE_REFUSED);

    // The built-in values, written down or not, and the stricter levels.
    for settings in [
        r#"{}"#,
        r#"{"lines": 40, "asks": "sometimes"}"#,
        r#"{"asks": "always"}"#,
        // For an editor, written by older installers.
        r#"{"$schema": "https://example.com/aft.schema.json"}"#,
    ] {
        computer.write_settings("aft", settings);
        assert_eq!(
            plan(&owner, PlanKind::Stamp).standard,
            Some(true),
            "{settings}"
        );
    }
    std::fs::remove_file(computer.settings_path("aft")).unwrap();
    assert_eq!(plan(&owner, PlanKind::Stamp).standard, Some(true));

    // Setup's own value, and another one next to it.
    computer.write_settings("cerebellum", r#"{"browser": {"mode": "manual"}}"#);
    assert_differs(
        &owner,
        &[(
            codes::SETTING_CHANGED,
            Some("cerebellum"),
            Some("/browser/mode"),
        )],
    );
    computer.write_settings(
        "cerebellum",
        r#"{"browser": {"mode": "automatic", "path": "/tmp/x"}}"#,
    );
    assert_differs(
        &owner,
        &[(
            codes::SETTING_CHANGED,
            Some("cerebellum"),
            Some("/browser/path"),
        )],
    );

    // A module that didn't run yet says nothing about its file.
    std::fs::remove_file(computer.settings_path("cerebellum")).unwrap();
    computer.write_settings("insula", r#"{"send": true}"#);
    assert_differs(
        &owner,
        &[(codes::SETTINGS_NOT_DECLARED, Some("insula"), None)],
    );
}

/// Until a module has run, the judge looks at the file that the module is going to
/// declare: its own one where that exists, however the other one looks.
#[test]
fn the_file_of_a_module_that_hasnt_run_is_its_own_one_if_there_is_one() {
    let computer = computer!(the_file_of_a_module_that_hasnt_run_is_its_own_one_if_there_is_one);
    let owner = computer.owner();
    computer.write_settings("insula", r#"{"send": true}"#);
    computer.write_settings("insula.module", r#"{"send": true}"#);
    let row = plan(&owner, PlanKind::Stamp).not_standard.remove(0);
    assert_eq!(row.code, codes::SETTINGS_NOT_DECLARED);
    assert!(row.file.unwrap().ends_with("insula.module.jsonc"));
}

/// The module of a plugin that is older than CortexKit leaves the plugin's
/// settings file alone and declares no settings. Its file has no effect here, so
/// it keeps nothing from going on. But that counts only from the module's own
/// program, and once it works: until then it can still declare settings.
#[test]
fn a_settings_file_of_a_module_that_takes_no_settings_doesnt_count() {
    let computer = computer!(a_settings_file_of_a_module_that_takes_no_settings_doesnt_count);
    let owner = computer.owner();
    let module = "magic-context";
    computer.write_settings(module, r#"{"plugin": {"own": "setting"}}"#);
    let connection = ConnectionId::new(20);
    let ready = Ready::from([(module.to_owned(), connection)]);
    let found = |ready: &Ready| reasons(&plan_with(&owner, PlanKind::Stamp, ready));
    let waits = [(
        codes::SETTINGS_NOT_DECLARED.to_owned(),
        Some(module.to_owned()),
        None,
    )];
    assert_eq!(found(&ready), waits, "it doesn't run");
    computer.run_without_settings(&owner, 20, module);
    assert_eq!(found(&ready), waits, "it hasn't answered yet");
    answers_health(&owner, 20);
    assert_eq!(found(&Ready::new()), waits, "it says that it still starts");

    let program = standard::module(module)
        .unwrap()
        .program_path(&computer.installation);
    let other = computer.root.join("other");
    std::fs::write(&other, "\u{7f}ELF mine").unwrap();
    for (program, proven) in [(&program, false), (&other, true)] {
        computer.run(&owner, connection, module, program, proven);
        answers_health(&owner, 20);
        assert_eq!(found(&ready), waits, "{} {proven}", program.display());
    }
    computer.run_without_settings(&owner, 20, module);
    answers_health(&owner, 20);

    // The process that is about to replace it has settings.
    let replacement = ConnectionId::new(21);
    let declaration = computer.declaration(module, AFT);
    owner
        .declare(replacement, module, declaration, false)
        .unwrap();
    assert_eq!(found(&ready), waits, "its replacement declares settings");
    owner.disconnected(replacement);

    let view = plan_with(&owner, PlanKind::Stamp, &ready);
    assert_eq!(reasons(&view), []);
    assert_eq!(view.standard, Some(true));
    // It's looked at again when the plan is applied.
    let facts = person(false);
    let challenge = begin(&owner, &view, &facts).unwrap();
    let error = finish_with(&owner, &challenge, &facts, &Ready::new(), || {}).unwrap_err();
    assert_eq!(error.code, "plan_stale");
    let view = plan_with(&owner, PlanKind::Stamp, &ready);
    let challenge = begin(&owner, &view, &facts).unwrap();
    finish_with(&owner, &challenge, &facts, &ready, || {}).unwrap();
    assert_eq!(owner.status().unwrap().pending_proposals, 0);
}

/// Open's values protect less than what a new computer has. A program could
/// write them, turn protection on, and be asked nothing from then on.
#[test]
fn values_that_only_open_has_need_the_review_also_as_built_in_ones() {
    let computer = computer!(values_that_only_open_has_need_the_review_also_as_built_in_ones);
    let owner = computer.owner();
    computer.write_settings("aft", r#"{"asks": "never"}"#);
    assert_differs(
        &owner,
        &[(codes::LOOSER_THAN_BALANCED, Some("aft"), Some("/asks"))],
    );
    std::fs::remove_file(computer.settings_path("aft")).unwrap();
    computer.write_settings("daemon", r#"{"settings_changes": "no_prompt"}"#);
    assert_differs(
        &owner,
        &[(
            codes::LOOSER_THAN_BALANCED,
            Some("daemon"),
            Some("/settings_changes"),
        )],
    );
    std::fs::remove_file(computer.settings_path("daemon")).unwrap();

    let reach = |levels: &str| {
        format!(
            r#"{{"reach": {{"type": "integer", "description": "Reach", "default": 9,
                "x-ck-bound": "lower_only", "x-ck-safety": {levels}}}}}"#
        )
    };
    let open_is_built_in = r#"{"open": {"value": 9, "line": "Far"},
        "balanced": {"value": 5, "line": "Near"}}"#;
    computer.declare(&owner, 12, "insula", &reach(open_is_built_in));
    assert_differs(
        &owner,
        &[(codes::LOOSER_THAN_BALANCED, Some("insula"), Some("/reach"))],
    );
    computer.write_settings("insula", r#"{"reach": 5}"#);
    assert_eq!(plan(&owner, PlanKind::Stamp).standard, Some(true));
    // Balanced leaves this setting alone, so the built-in value is its value.
    std::fs::remove_file(computer.settings_path("insula")).unwrap();
    computer.declare(
        &owner,
        13,
        "insula",
        &reach(r#"{"locked": {"value": 1, "line": "None"}}"#),
    );
    assert_eq!(plan(&owner, PlanKind::Stamp).standard, Some(true));
}

#[test]
fn settings_protection_turns_on_with_only_the_parts_for_own_apps() {
    let computer = computer!(settings_protection_turns_on_with_only_the_parts_for_own_apps);
    let installed = [
        "aft",
        "magic-context",
        "claustrum",
        "fusiform",
        "entorhinal",
        "striatum",
        "thalamus-harness",
        "subc-mcp",
        "ckbus",
        "nats-server",
        "nats-hub",
    ];
    computer.edit(|document| {
        document["modules"]
            .as_object_mut()
            .unwrap()
            .retain(|id, _| installed.contains(&id.as_str()));
        document
            .as_object_mut()
            .unwrap()
            .remove("reserved_capabilities");
    });
    for module in standard::MODULES
        .iter()
        .filter(|module| !installed.contains(&module.id))
    {
        for program in computer.programs(module) {
            std::fs::remove_file(program).unwrap();
        }
    }
    std::fs::remove_file(computer.settings_path("cerebellum")).unwrap();

    let owner = computer.owner_before_registrations(Arc::new(NoProjects));
    computer.declare(&owner, 10, "aft", AFT);
    let view = plan(&owner, PlanKind::Stamp);
    assert_eq!(view.standard, Some(true), "{:#?}", view.not_standard);
    assert_eq!(turn_on(&owner).unwrap(), 1);
}

/// The MCP gateway runs the code of others, so it never counts as ours. Every
/// standard installation has it, and Settings protection must go on there.
#[test]
fn the_mcp_gateway_needs_the_proof_of_its_file_but_no_origin() {
    let computer = computer!(the_mcp_gateway_needs_the_proof_of_its_file_but_no_origin);
    let owner = computer.owner();
    let gateway = standard::module("subc-mcp")
        .unwrap()
        .program_path(&computer.installation);
    let connection = ConnectionId::new(12);
    computer.declare(&owner, 12, "subc-mcp", AFT);
    let origin = || {
        let state = owner.lock().unwrap();
        let spawn = state.delivery.spawn_on(connection).unwrap();
        spawn.authority().unwrap().capture().unwrap().origin
    };
    assert_eq!(origin(), subc_protocol::peer::CallerOrigin::Other);
    assert_eq!(plan(&owner, PlanKind::Stamp).standard, Some(true));

    let expected = [(codes::PROCESS_NOT_CHECKED, Some("subc-mcp"), None)];
    computer.run(&owner, connection, "subc-mcp", &gateway, false);
    assert_differs(&owner, &expected);
    let other = computer.root.join("ck-subc-mcp");
    std::fs::write(&other, "\u{7f}ELF mine").unwrap();
    computer.run(&owner, connection, "subc-mcp", &other, true);
    assert_differs(&owner, &expected);

    // Its program stays known when protection goes on, off and on again.
    computer.run(&owner, connection, "subc-mcp", &gateway, true);
    turn_on(&owner).unwrap();
    turn_off(&owner);
    asks_a_person(&owner);
}

/// Somebody could start another program in a module's place, let it declare
/// weaker values as the built-in ones, and put the genuine file back.
#[test]
fn a_declaration_counts_only_from_a_process_that_runs_the_approved_file() {
    let computer = computer!(a_declaration_counts_only_from_a_process_that_runs_the_approved_file);
    let owner = computer.owner();
    let program = standard::module("aft")
        .unwrap()
        .program_path(&computer.installation);
    let connection = ConnectionId::new(10);
    let expected = [(codes::PROCESS_NOT_CHECKED, Some("aft"), None)];
    let other = computer.root.join("other");
    std::fs::write(&other, "\u{7f}ELF mine").unwrap();
    computer.run(&owner, connection, "aft", &other, true);
    assert_differs(&owner, &expected);
    // The right file, but the running image wasn't confirmed.
    computer.run(&owner, connection, "aft", &program, false);
    assert_differs(&owner, &expected);
    computer.run(&owner, connection, "aft", &program, true);
    let view = plan(&owner, PlanKind::Stamp);
    assert_eq!(view.standard, Some(true));
    // The same between the plan and the request to apply it.
    let facts = person(false);
    let challenge = begin(&owner, &view, &facts).unwrap();
    computer.run(&owner, connection, "aft", &other, true);
    let error = finish(&owner, &challenge, &facts, || {}).unwrap_err();
    assert_eq!(error.code, "plan_stale");
}

#[test]
fn a_project_with_settings_needs_the_review() {
    let computer = computer!(a_project_with_settings_needs_the_review);
    let project = computer.root.join("site");
    std::fs::create_dir_all(project.join(".cortexkit")).unwrap();
    let owner = computer.owner_with(Arc::new(OneProject::new(&project)));
    assert_eq!(plan(&owner, PlanKind::Stamp).standard, Some(true));
    let file = project.join(".cortexkit/aft.jsonc");
    std::fs::write(&file, "{}").unwrap();
    assert_eq!(plan(&owner, PlanKind::Stamp).standard, Some(true));
    std::fs::write(&file, r#"{"lines": 41}"#).unwrap();
    let view = plan(&owner, PlanKind::Stamp);
    assert_eq!(view.not_standard.len(), 1);
    assert_eq!(view.not_standard[0].code, codes::PROJECT_SETTINGS);
    assert_eq!(view.not_standard[0].file.as_deref(), file.to_str());

    // Nobody answers for the projects.
    let owner = computer.owner_with(Arc::new(OfflineProjectRegistry));
    assert_differs(&owner, &[(codes::PROJECTS_UNKNOWN, None, None)]);
}

#[test]
fn a_person_who_turned_it_off_is_asked_from_then_on() {
    let computer = computer!(a_person_who_turned_it_off_is_asked_from_then_on);
    let owner = computer.owner();
    turn_on(&owner).unwrap();
    turn_off(&owner);
    // Every module still runs since before, so its program is still known.
    asks_a_person(&owner);
    turn_off(&owner);
    drop(owner);
    // After a restart, and after an older service wrote the store.
    let owner = computer.owner();
    asks_a_person(&owner);
    turn_off(&owner);
    drop(owner);
    let path = computer
        .root
        .join("store")
        .join(crate::config_store::STORE_FILE);
    let mut store: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert!(store["body"]
        .as_object_mut()
        .unwrap()
        .remove("approval_switch")
        .is_some());
    std::fs::write(&path, serde_json::to_vec(&store).unwrap()).unwrap();
    asks_a_person(&computer.owner());
}

/// Turn protection off, as the person who is asked for it.
fn turn_off(owner: &Arc<RuntimeOwner>) {
    let view = plan(owner, PlanKind::Unstamp);
    let facts = person(true);
    let challenge = begin(owner, &view, &facts).unwrap();
    finish(owner, &challenge, &facts, || {}).unwrap();
    assert!(!owner.status().unwrap().approval.unwrap().on);
}

/// Protection was turned off before, and nothing else speaks against it. No
/// program turns it on alone, but a person's yes does.
#[track_caller]
fn asks_a_person(owner: &Arc<RuntimeOwner>) {
    let view = plan(owner, PlanKind::Stamp);
    assert_eq!(
        reasons(&view),
        [(codes::TURNED_OFF_BEFORE.to_owned(), None, None)]
    );
    let error = begin(owner, &view, &person(false)).err().unwrap();
    assert_eq!(error.code, "approval_surface_unavailable");
    let facts = person(true);
    let challenge = begin(owner, &view, &facts).unwrap();
    let ApplyChallenge::Interactive(ApprovalChallenge::OsPrompt { prompt, .. }) = &challenge else {
        panic!("expected the question")
    };
    assert!(
        prompt.starts_with("Turn on Settings protection"),
        "{prompt}"
    );
    assert!(!prompt.contains("proxy"), "{prompt}");
    finish(owner, &challenge, &facts, || {}).unwrap();
    assert!(owner.status().unwrap().approval.unwrap().on);
}

#[test]
fn a_yes_after_it_was_off_excuses_no_other_difference() {
    let computer = computer!(a_yes_after_it_was_off_excuses_no_other_difference);
    let owner = computer.owner();
    turn_on(&owner).unwrap();
    turn_off(&owner);
    let view = plan(&owner, PlanKind::Stamp);
    let facts = person(true);
    let challenge = begin(&owner, &view, &facts).unwrap();
    // The installed program of a module is withdrawn while the question is open.
    computer.keep_list_with(2, |components| {
        components["aft"]["min_version"] = json!("1.0.1")
    });
    let error = finish(&owner, &challenge, &facts, || {}).unwrap_err();
    assert_eq!(error.code, "plan_stale");
    assert!(!owner.status().unwrap().approval.unwrap().on);
    // And before the question.
    let view = plan(&owner, PlanKind::Stamp);
    assert!(view.not_standard.len() > 1, "{:#?}", view.not_standard);
    let error = begin(&owner, &view, &facts).err().unwrap();
    assert_eq!(error.code, "approval_surface_unavailable");
}

/// Everything that changes after the plan makes it stale, also what isn't part
/// of the approved bytes.
#[test]
fn a_change_after_the_plan_makes_it_stale() {
    let computer = computer!(a_change_after_the_plan_makes_it_stale);
    let program = |id: &str| {
        standard::module(id)
            .unwrap()
            .program_path(&computer.installation)
    };
    let service = computer.service();
    let bytes = std::fs::read(program("insula")).unwrap();
    type Step<'a> = (&'a str, Box<dyn Fn() + 'a>, Box<dyn Fn() + 'a>);
    let steps: Vec<Step<'_>> = vec![
        (
            "a setting, also to another standard value",
            Box::new(|| computer.write_settings("aft", r#"{"asks": "always"}"#)),
            Box::new(|| computer.write_settings("aft", r#"{"asks": "sometimes"}"#)),
        ),
        (
            "an entry",
            Box::new(|| computer.edit(|service| service["modules"]["aft"]["args"] = json!(["x"]))),
            Box::new(|| computer.write_service(&service)),
        ),
        (
            "a program",
            Box::new(|| std::fs::write(program("insula"), "\u{7f}ELF mine").unwrap()),
            Box::new(|| std::fs::write(program("insula"), &bytes).unwrap()),
        ),
        (
            "the settings file of a module that didn't run yet",
            Box::new(|| computer.write_settings("insula", "{\"send\": true}")),
            Box::new(|| std::fs::remove_file(computer.settings_path("insula")).unwrap()),
        ),
    ];
    for (name, change, back) in &steps {
        let owner = computer.owner();
        let facts = person(false);
        // Between the plan and the request to apply it.
        let view = plan(&owner, PlanKind::Stamp);
        assert_eq!(view.standard, Some(true), "{name}");
        change();
        let error = begin(&owner, &view, &facts)
            .and_then(|challenge| finish(&owner, &challenge, &facts, || {}))
            .unwrap_err();
        assert_eq!(error.code, "plan_stale", "{name}");
        back();
        // While the request runs, after everything was looked at.
        let view = plan(&owner, PlanKind::Stamp);
        let challenge = begin(&owner, &view, &facts).unwrap();
        let error = finish(&owner, &challenge, &facts, change).unwrap_err();
        assert_eq!(error.code, "plan_stale", "{name}");
        back();
        assert!(!owner.status().unwrap().approval.unwrap().on);
    }

    // A release that was withdrawn in the meantime.
    let owner = computer.owner();
    let facts = person(false);
    let view = plan(&owner, PlanKind::Stamp);
    let challenge = begin(&owner, &view, &facts).unwrap();
    computer.keep_list_with(2, |components| {
        components["aft"]["min_version"] = json!("1.0.1")
    });
    let error = finish(&owner, &challenge, &facts, || {}).unwrap_err();
    assert_eq!(error.code, "plan_stale");
}

/// The person agrees to turn protection on and to use the proxy, and to nothing else.
/// The release list changes after the question. No settings file and no program does,
/// so only the second check of the installation, before the approval counts, sees it.
#[test]
fn a_proxy_in_the_question_excuses_no_other_change() {
    let computer = computer!(a_proxy_in_the_question_excuses_no_other_change);
    computer.write_settings(
        DAEMON_SETTINGS_MODULE,
        r#"{"proxy": {"address": "http://proxy.example:8080"}}"#,
    );
    let owner = computer.owner();
    let facts = person(true);
    let view = plan(&owner, PlanKind::Stamp);
    let challenge = begin(&owner, &view, &facts).unwrap();
    let ApplyChallenge::Interactive(ApprovalChallenge::OsPrompt { prompt, .. }) = &challenge else {
        panic!("expected the question that names the proxy")
    };
    assert!(
        prompt.starts_with(
            "Turn on Settings protection, and use the proxy http://proxy.example:8080"
        ),
        "{prompt}"
    );
    // The installed program of a module is withdrawn, so it's no current release.
    computer.keep_list_with(2, |components| {
        components["aft"]["min_version"] = json!("1.0.1")
    });
    let error = finish(&owner, &challenge, &facts, || {}).unwrap_err();
    assert_eq!(error.code, "plan_stale");
    assert!(!owner.status().unwrap().approval.unwrap().on);
}

#[test]
fn the_evidence_belongs_to_one_attempt() {
    let computer = computer!(the_evidence_belongs_to_one_attempt);
    let owner = computer.owner();
    let view = plan(&owner, PlanKind::Stamp);
    let facts = person(false);
    let challenge = begin(&owner, &view, &facts).unwrap();
    let request = ApprovalRequest::for_attempt(challenge.attempt());
    // Nobody looked again before the locks were taken.
    let error = owner
        .finish_approval_with_commit_window(
            challenge.attempt(),
            &facts,
            ApplyReply::WithoutPresence,
            5,
            None,
            request,
            None,
        )
        .unwrap_err();
    assert_eq!(error.code, "plan_stale");
    // Another account's program has nothing to say here.
    let mut other = person(false);
    other.owner_uid = false;
    let view = plan(&owner, PlanKind::Stamp);
    assert_eq!(
        begin(&owner, &view, &other).err().unwrap().code,
        "approval_surface_unavailable"
    );
}
