//! With settings approval on: which running modules carry the first-party mark
//! because they are a CortexKit release, and when they lose it. Every module
//! here is a real process, and the lists are signed with the test key.

use super::*;
use crate::{
    config_gate::runtime::{DeliverySpawn, SupervisedRelease},
    program_origin::{kept_lists::KeptLists, unstamped::release_index_root},
    spawn_authority::{CapturedProgram, MarkStatus, SpawnAuthorityRecord},
};
use cortexkit_release_index::kept;
use subc_protocol::provider_declarations::ProviderDeclarations;

struct Computer {
    release: SupervisedRelease,
    lists: PathBuf,
    /// The program of every release here, before a release's own bytes.
    original: PathBuf,
}

macro_rules! computer {
    ($test:ident) => {
        match release_test_sandbox(concat!(module_path!(), "::", stringify!($test))) {
            Some(sandbox) => Computer::new(&sandbox),
            None => return,
        }
    };
}

/// A started module. Its process ends with [`Running::stop`].
struct Running {
    child: SupervisedChild,
    spawn: DeliverySpawn,
    record: Arc<SpawnAuthorityRecord>,
}

impl Running {
    /// The module's HELLO over its own channel.
    fn hello(&self, hosts_third_party_code: Option<bool>) {
        let differing = self
            .record
            .freeze_declarations(declared("one"), true, hosts_third_party_code)
            .unwrap();
        assert!(differing.is_empty(), "nobody is asked about {differing:?}");
    }

    fn origin(&self) -> CallerOrigin {
        self.record.capture().unwrap().origin
    }

    #[track_caller]
    fn is_marked(&self) {
        assert!(self.record.first_party(), "{:?}", self.record.mark_status());
        assert_eq!(self.origin(), CallerOrigin::Release);
        assert_eq!(self.record.approved().entries, declared("one"));
    }

    #[track_caller]
    fn is_nobody(&self) {
        assert!(!self.record.first_party());
        assert_eq!(self.origin(), CallerOrigin::Other);
        assert!(self.record.approved().entries.is_empty());
    }

    async fn stop(mut self) {
        let _ = self.child.start_admission_kill();
        self.child.wait().await.unwrap();
    }
}

fn declared(item: &str) -> ProviderDeclarations {
    serde_json::from_value(json!({"provider": {"items": [item]}})).unwrap()
}

impl Computer {
    fn new(sandbox: &std::path::Path) -> Self {
        let release = RuntimeOwner::supervised_release_for_test();
        let original = sandbox.join("original");
        fs::copy(&release.spec.program, &original).unwrap();
        Self {
            release,
            lists: release_index_root().unwrap(),
            original,
        }
    }

    fn owner(&self) -> &Arc<RuntimeOwner> {
        &self.release.owner
    }

    /// Put the program of `release` in place, as an update does.
    fn install(&self, release: &str) {
        let staged = self.release.spec.program.with_file_name("staged");
        fs::copy(&self.original, &staged).unwrap();
        #[cfg(target_os = "linux")]
        {
            use std::io::Write;
            let mut file = fs::OpenOptions::new().append(true).open(&staged).unwrap();
            file.write_all(release.as_bytes()).unwrap();
        }
        #[cfg(target_os = "macos")]
        assert!(std::process::Command::new("/usr/bin/codesign")
            .args(["--force", "--sign", "-", "--identifier"])
            .arg(format!("org.cortexkit.{release}"))
            .arg(&staged)
            .status()
            .unwrap()
            .success());
        fs::rename(staged, &self.release.spec.program).unwrap();
    }

    /// Put the installed program into an app of its own, with a link in its place, as
    /// `ck` does with a module that comes as an app.
    #[cfg(target_os = "macos")]
    fn put_into_app(&self) {
        let program = &self.release.spec.program;
        let name = program.file_name().unwrap().to_str().unwrap();
        let app = program.with_file_name("Module A.app");
        let inside = app.join("Contents/MacOS").join(name);
        fs::create_dir_all(inside.parent().unwrap()).unwrap();
        fs::create_dir(app.join("Contents/Resources")).unwrap();
        fs::write(app.join("Contents/Resources/notices.txt"), "notices").unwrap();
        fs::write(
            app.join("Contents/Info.plist"),
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict><key>CFBundleIdentifier</key><string>org.cortexkit.module-a</string><key>CFBundleExecutable</key><string>{name}</string><key>CFBundlePackageType</key><string>APPL</string></dict></plist>"#
            ),
        )
        .unwrap();
        fs::rename(program, &inside).unwrap();
        assert!(std::process::Command::new("/usr/bin/codesign")
            .args(["--force", "--sign", "-"])
            .arg(&app)
            .status()
            .unwrap()
            .success());
        std::os::unix::fs::symlink(
            PathBuf::from("Module A.app/Contents/MacOS").join(name),
            program,
        )
        .unwrap();
    }

    /// Our list entry for the installed program.
    fn entry(&self, version: serde_json::Value) -> serde_json::Value {
        let program = &self.release.spec.program;
        let hash = format!("{:x}", Sha256::digest(fs::read(program).unwrap()));
        component(
            version,
            program.file_name().unwrap().to_str().unwrap(),
            &hash,
        )
    }

    /// Keep a signed list made at `made`, as `ck` does.
    fn keep(&self, made: u64, components: serde_json::Value) -> PathBuf {
        use base64::Engine;
        use ed25519_dalek::Signer;
        let index = serde_json::to_vec(&json!({
            "schema": 1, "channel": "alpha", "generated_at_ms": made, "components": components,
        }))
        .unwrap();
        let key = crate::program_origin::unstamped::tests::signing_key();
        let signature =
            base64::engine::general_purpose::STANDARD.encode(key.sign(&index).to_bytes());
        let name = kept::stage_generation(&self.lists, &index, &signature).unwrap();
        kept::swap_current(&self.lists, &name).unwrap();
        self.lists.join(name)
    }

    /// The service looks at the lists, as it does all the time.
    fn look_at_lists(&self) {
        self.owner().follow_program_files().unwrap();
        self.owner()
            .origin_rechecks
            .poll_for_test(&Arc::downgrade(self.owner()));
    }

    async fn start(&self) -> Running {
        self.look_at_lists();
        #[allow(unused_mut)]
        let mut child = launch(&self.release.supervisor, &self.release.spec).await;
        #[cfg(target_os = "macos")]
        child.confirm_privacy_exec().await;
        assert!(
            child.try_wait().unwrap().is_none(),
            "{:?}",
            child.spawn_failure
        );
        let spawn = child.config_delivery.clone().unwrap();
        let record = spawn.authority().unwrap().clone();
        finished_image_proof(&record).await;
        Running {
            child,
            spawn,
            record,
        }
    }

    /// Start the installed program and go on until nothing is missing for the
    /// mark.
    async fn start_ready(&self, connection: u64) -> Running {
        let running = self.start().await;
        running.hello(Some(false));
        self.release
            .acknowledge(ConnectionId::new(connection), &running.spawn);
        self.owner().mark_ready(&running.spawn).unwrap();
        running
    }
}

/// codesign writes the hashes of an app's `Info.plist` and of its resources into the
/// app's program. Both files lie outside the program.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn a_release_in_an_app_of_its_own_starts_and_is_marked() {
    let computer = computer!(a_release_in_an_app_of_its_own_starts_and_is_marked);
    computer.install("1.0.0");
    computer.put_into_app();
    computer.keep(10, json!({"widget": computer.entry(json!("1.0.0"))}));
    computer.release.approve_program();

    let running = computer.start_ready(39).await;
    running.is_marked();
    running.stop().await;
}

/// An update: the new version gets its mark with the settings that were active
/// before, and the history names the declarations that came with it.
#[tokio::test]
async fn an_update_is_marked_after_it_took_the_settings_and_is_ready() {
    let computer = computer!(an_update_is_marked_after_it_took_the_settings_and_is_ready);
    computer.install("1.0.0");
    let old = json!({"widget": computer.entry(json!("1.0.0"))});
    computer.keep(10, old);
    computer.release.approve_program();
    let before = computer.release.store();
    computer.install("1.1.0");
    computer.keep(20, json!({"widget": computer.entry(json!("1.1.0"))}));

    let running = computer.start().await;
    let admitted = computer.release.store();
    assert_eq!(
        admitted.generations[&admitted.last_generation].approval_id,
        "CortexKit release: widget 1.1.0"
    );
    assert_eq!(running.origin(), CallerOrigin::Release);
    assert!(running.spawn.stamped());
    running.hello(Some(false));
    computer.owner().mark_ready(&running.spawn).unwrap();
    assert!(!running.record.first_party());
    assert_eq!(
        running.record.mark_status(),
        MarkStatus::AwaitingAcknowledgement
    );
    assert!(running.record.approved().entries.is_empty());
    assert!(
        computer
            .release
            .acknowledge(ConnectionId::new(40), &running.spawn)
            <= before.last_generation
    );
    running.is_marked();

    // The next probe records the declarations, once.
    for _ in 0..2 {
        computer.owner().mark_ready(&running.spawn).unwrap();
    }
    let store = computer.release.store();
    assert_eq!(store.last_generation, admitted.last_generation + 1);
    let entry = &store.generations[&store.last_generation];
    assert!(entry.is_release());
    assert_eq!(entry.approval_id, "CortexKit release: widget 1.1.0");
    assert_eq!(
        entry.generation.changeset.launch_manifests["a"],
        json!({"origin": "release", "release": "widget 1.1.0",
            "provider_declarations": declared("one")})
    );
    assert_eq!(store.releases.modules["a"].declarations.len(), 1);
    assert_eq!(
        store.releases.modules["a"].admitted,
        admitted.releases.modules["a"].admitted
    );
    // A build that isn't a release gets nothing from them.
    assert!(store.approved_declarations.is_empty());
    running.is_marked();
    running.stop().await;

    // The same release again brings nothing new for the history.
    let again = computer.start_ready(41).await;
    again.is_marked();
    assert_eq!(
        computer.release.store().last_generation,
        store.last_generation
    );
    again.stop().await;
}

#[tokio::test]
async fn a_withdrawn_release_loses_the_mark_while_it_runs() {
    let computer = computer!(a_withdrawn_release_loses_the_mark_while_it_runs);
    computer.install("1.0.0");
    let listed = computer.entry(json!("1.0.0"));
    computer.keep(10, json!({"widget": listed}));
    computer.release.approve_program();
    for (made, connection, case) in [(20, 40, "withdrawn"), (40, 41, "no longer listed")] {
        println!("{case}");
        let running = computer.start_ready(connection).await;
        running.is_marked();
        let mut newer = component(json!("2.0.0"), "program", "different");
        computer.keep(made, json!({"widget": newer}));
        computer.look_at_lists();
        running.is_marked();

        newer["min_version"] = json!("1.0.1");
        let newest = if case == "withdrawn" {
            json!({"widget": newer})
        } else {
            json!({})
        };
        computer.keep(made + 1, newest);
        computer.look_at_lists();
        running.is_nobody();
        assert_eq!(running.record.mark_status(), MarkStatus::Lowered);

        // It doesn't come back while it runs. A new start is a new proof.
        computer.keep(made + 2, json!({"widget": listed}));
        computer.look_at_lists();
        computer.owner().mark_ready(&running.spawn).unwrap();
        running.is_nobody();
        running.stop().await;
    }
}

/// Withdrawn between the start and the moment it would get the mark.
#[tokio::test]
async fn a_release_withdrawn_before_it_is_ready_never_gets_the_mark() {
    let computer = computer!(a_release_withdrawn_before_it_is_ready_never_gets_the_mark);
    computer.install("1.0.0");
    computer.keep(10, json!({"widget": computer.entry(json!("1.0.0"))}));
    computer.release.approve_program();
    let running = computer.start().await;
    running.hello(Some(false));
    computer.keep(20, json!({}));
    computer.look_at_lists();
    computer.owner().mark_ready(&running.spawn).unwrap();
    running.is_nobody();
    running.stop().await;
}

#[tokio::test]
async fn only_a_release_that_hosts_no_other_code_is_marked() {
    let computer = computer!(only_a_release_that_hosts_no_other_code_is_marked);
    computer.install("1.0.0");
    computer.keep(10, json!({"widget": computer.entry(json!("1.0.0"))}));
    computer.release.approve_program();
    for hosts in [Some(true), None] {
        let running = computer.start().await;
        running.hello(hosts);
        computer.owner().mark_ready(&running.spawn).unwrap();
        assert!(!running.record.first_party(), "{hosts:?}");
        assert_eq!(running.origin(), CallerOrigin::Release);
        assert!(running.record.approved().entries.is_empty());
        running.stop().await;
    }

    // A person approved a program that no list names.
    computer.install("self-built");
    computer.release.approve_program();
    let running = computer.start().await;
    running.hello(Some(false));
    computer.owner().mark_ready(&running.spawn).unwrap();
    running.is_nobody();
    assert!(computer.release.store().releases.modules["a"]
        .declarations
        .is_empty());
    running.stop().await;
}

#[tokio::test]
async fn a_release_without_a_version_is_marked_while_the_newest_list_names_it() {
    let computer = computer!(a_release_without_a_version_is_marked_while_the_newest_list_names_it);
    computer.install("train");
    let listed = computer.entry(serde_json::Value::Null);
    computer.keep(10, json!({"widget": listed}));
    computer.release.approve_program();
    let running = computer.start_ready(40).await;
    running.is_marked();
    computer.keep(
        20,
        json!({"widget": listed, "other": {"release": "v1", "assets": {}}}),
    );
    computer.look_at_lists();
    running.is_marked();
    computer.keep(
        30,
        json!({"widget": component(serde_json::Value::Null, "program", "different")}),
    );
    computer.look_at_lists();
    running.is_nobody();
    running.stop().await;
}

/// An undo starts the replaced version again. It gets the mark when our lists
/// still name it, and runs without the mark when they don't.
#[tokio::test]
async fn an_undone_update_is_marked_only_while_a_list_names_the_old_version() {
    let computer = computer!(an_undone_update_is_marked_only_while_a_list_names_the_old_version);
    computer.install("1.0.0");
    let old = computer.keep(10, json!({"widget": computer.entry(json!("1.0.0"))}));
    computer.release.approve_program();
    computer.install("1.1.0");
    computer.keep(20, json!({"widget": computer.entry(json!("1.1.0"))}));
    computer.start_ready(40).await.stop().await;
    computer.install("1.0.0");
    let undone = computer.start_ready(41).await;
    undone.is_marked();
    undone.stop().await;

    computer.install("1.1.0");
    computer.start_ready(42).await.stop().await;
    fs::remove_dir_all(old).unwrap();
    computer.install("1.0.0");
    let unlisted = computer.start().await;
    unlisted.hello(Some(false));
    computer.owner().mark_ready(&unlisted.spawn).unwrap();
    unlisted.is_nobody();
    unlisted.stop().await;
}

/// While the new version of a module starts beside the old one, the service
/// already approved the new file. The old one still serves.
#[tokio::test]
async fn admitting_the_next_release_doesnt_take_the_mark_from_the_running_one() {
    let computer = computer!(admitting_the_next_release_doesnt_take_the_mark_from_the_running_one);
    computer.install("1.0.0");
    computer.keep(10, json!({"widget": computer.entry(json!("1.0.0"))}));
    computer.release.approve_program();
    let old = computer.start_ready(40).await;
    old.is_marked();
    computer.install("1.1.0");
    computer.keep(20, json!({"widget": computer.entry(json!("1.1.0"))}));
    let new = computer.start().await;
    assert_eq!(new.origin(), CallerOrigin::Release);
    old.is_marked();
    new.stop().await;
    old.stop().await;
}

#[tokio::test]
async fn turning_approval_on_or_off_keeps_the_mark_of_a_running_release() {
    let computer = computer!(turning_approval_on_or_off_keeps_the_mark_of_a_running_release);
    computer.install("1.0.0");
    let listed = computer.entry(json!("1.0.0"));
    computer.keep(10, json!({"widget": listed}));
    computer.release.approve_program();
    let on = computer.start_ready(40).await;
    on.is_marked();
    // This one waits for its settings, which nobody asks for without approval.
    let waiting = computer.start().await;
    waiting.hello(Some(false));
    computer.owner().mark_ready(&waiting.spawn).unwrap();
    assert!(!waiting.record.first_party());

    computer.release.turn_approval_off();
    on.is_marked();
    computer.owner().mark_ready(&waiting.spawn).unwrap();
    waiting.is_marked();
    let off = computer.start().await;
    assert!(off.spawn.admitted_unstamped());
    off.hello(Some(false));
    computer.owner().mark_ready(&off.spawn).unwrap();
    off.is_marked();

    computer.release.turn_approval_on(ConnectionId::new(41));
    computer.look_at_lists();
    for running in [&on, &waiting, &off] {
        running.is_marked();
    }
    computer
        .release
        .acknowledge(ConnectionId::new(41), &off.spawn);
    off.is_marked();
    // From now on the approved store names the declarations.
    computer.owner().mark_ready(&off.spawn).unwrap();
    assert_eq!(
        computer.release.store().releases.modules["a"]
            .declarations
            .len(),
        1
    );
    computer.keep(20, json!({}));
    computer.look_at_lists();
    for running in [on, waiting, off] {
        running.is_nobody();
        running.stop().await;
    }
}

/// The service works with the newest approved settings as soon as one process of
/// the module took them. An older process that never did loses the mark.
#[tokio::test]
async fn a_release_that_never_took_the_newest_settings_loses_the_mark() {
    let computer = computer!(a_release_that_never_took_the_newest_settings_loses_the_mark);
    computer.install("1.0.0");
    computer.keep(10, json!({"widget": computer.entry(json!("1.0.0"))}));
    computer.release.approve_program();
    let old = computer.start_ready(40).await;
    old.is_marked();
    computer.release.approve_setting(2);
    old.is_marked();
    let new = computer.start_ready(41).await;
    new.is_marked();
    old.is_nobody();
    new.stop().await;
    old.stop().await;
}

/// The file is replaced after the service decided about it and before it starts.
#[test]
fn an_admission_covers_only_the_program_it_checked() {
    let computer = computer!(an_admission_covers_only_the_program_it_checked);
    computer.install("1.0.0");
    computer.release.approve_program();
    let admission = computer.owner().prepare_spawn(&computer.release.spec);
    let admission = admission.unwrap();
    let installed = || {
        let path = &computer.release.spec.program;
        let file = fs::File::open(path).unwrap();
        let identity = subc_os::file_identity(path).unwrap();
        CapturedProgram::read(path, path, &file, identity).unwrap()
    };
    assert!(admission.admits(&installed()));
    computer.install("1.1.0");
    assert!(!admission.admits(&installed()));
}

/// A module that the person took out of the settings still runs for a moment.
/// Nothing that was approved names it any more.
#[tokio::test]
async fn a_release_that_the_approved_settings_dont_name_loses_the_mark() {
    let mut computer = computer!(a_release_that_the_approved_settings_dont_name_loses_the_mark);
    computer.install("1.0.0");
    computer.keep(10, json!({"widget": computer.entry(json!("1.0.0"))}));
    computer.release.approve_program();
    // A module without settings of its own, so only its entry names it.
    computer.release.spec = computer.release.spec_of("b");
    let running = computer.start().await;
    running.hello(Some(false));
    computer.owner().mark_ready(&running.spawn).unwrap();
    running.is_marked();
    computer.release.turn_approval_off();
    running.is_marked();
    computer.release.turn_approval_on_without("b");
    running.is_nobody();
    running.stop().await;
}

/// The approved store remembers a newer list than the ones that are left.
/// Without settings approval the older list still counts.
#[tokio::test]
async fn a_mark_that_only_an_older_list_proves_ends_when_approval_is_turned_on() {
    let computer = computer!(a_mark_that_only_an_older_list_proves_ends_when_approval_is_turned_on);
    computer.install("1.0.0");
    let old = computer.keep(10, json!({"widget": computer.entry(json!("1.0.0"))}));
    let newest = computer.keep(20, json!({}));
    computer.look_at_lists();
    assert_eq!(computer.release.store().releases.newest_list_ms, 20);
    computer.release.turn_approval_off();
    fs::remove_dir_all(newest).unwrap();
    kept::swap_current(
        &computer.lists,
        std::path::Path::new(old.file_name().unwrap()),
    )
    .unwrap();
    let running = computer.start().await;
    running.hello(Some(false));
    computer.owner().mark_ready(&running.spawn).unwrap();
    running.is_marked();
    computer.release.turn_approval_on(ConnectionId::new(40));
    computer.look_at_lists();
    running.is_nobody();
    running.stop().await;
}

/// Loader variables and the programs that run code of others exclude a release
/// here as they do without settings approval.
#[test]
fn loader_variables_scripts_and_code_hosts_exclude_a_release() {
    let computer = computer!(loader_variables_scripts_and_code_hosts_exclude_a_release);
    let rule = computer.owner().release_rule();
    assert!(matches!(rule, ReleaseRule::Lists { .. }));
    let derive = |name: &str, script, loaders: &[&str]| {
        let path = computer.original.with_file_name(name);
        fs::write(&path, b"release").unwrap();
        let hash = format!("{:x}", Sha256::digest(b"release"));
        computer.keep(
            10,
            json!({"widget": component(json!("1.0.0"), name, &hash)}),
        );
        let file = fs::File::open(&path).unwrap();
        let identity = subc_os::retained_file_identity(&file).unwrap();
        let program =
            crate::spawn_authority::CapturedProgram::read(&path, &path, &file, identity).unwrap();
        let loaders = loaders.iter().map(Into::into).collect();
        running_image::derive(&computer.release.spec, Some(program), script, loaders, rule)
            .candidate
    };
    assert_eq!(derive("ck-widget", false, &[]), Some(CallerOrigin::Release));
    assert_eq!(derive("ck-widget", false, &["LD_PRELOAD"]), None);
    assert_eq!(derive("ck-widget", true, &[]), None);
    for host in [
        "ck-script-runner-bun",
        "ck-script-runner-python",
        "ck-subc-mcp",
    ] {
        assert_eq!(derive(host, false, &[]), None, "{host}");
    }
}

/// An in-place upgrade of the service hands over what it proved at the start,
/// and the new service decides again with the lists it has.
#[tokio::test]
async fn a_carried_release_is_decided_again_by_the_new_service() {
    let computer = computer!(a_carried_release_is_decided_again_by_the_new_service);
    computer.install("1.0.0");
    computer.keep(10, json!({"widget": computer.entry(json!("1.0.0"))}));
    computer.release.approve_program();
    let running = computer.start_ready(40).await;
    running.is_marked();
    let evidence = running.record.carried_launch_origin().unwrap();
    let birth = running.child.process_identity.unwrap();
    let resume = || {
        let rule = computer.owner().release_rule();
        running_image::derive_resumed("a", birth, evidence.clone(), rule)
            .and_then(|derived| derived.candidate)
    };
    assert_eq!(resume(), Some(CallerOrigin::Release));

    // The service that takes over has only the record it makes itself.
    let record = SpawnAuthorityRecord::new("next-service", 1, "a");
    let admission = computer
        .owner()
        .prepare_spawn(&computer.release.spec)
        .unwrap();
    let spawn = {
        let owner = computer.owner();
        let wait = crate::config_gate::runtime::delivery::ResumeOwnerWait {
            until: std::time::Instant::now() + Duration::from_secs(5),
            retry: Duration::from_millis(1),
        };
        let prepared = owner.prepare_resume_delivery(wait).unwrap();
        let budget = Duration::from_secs(5);
        let commit = owner.lock_resume_delivery(prepared, wait).unwrap().commit(
            "a",
            &admission,
            Instant::now(),
            budget,
            budget,
            record.clone(),
        );
        commit.unwrap()
    };
    assert!(spawn.stamped());
    record
        .freeze_declarations(declared("one"), true, Some(false))
        .unwrap();
    super::super::super::resume_hello::ResumedOrigin {
        spawn: spawn.clone(),
        birth,
        evidence: Some(evidence.clone()),
    }
    .publish(computer.owner());
    assert_eq!(record.capture().unwrap().origin, CallerOrigin::Release);
    computer.release.acknowledge(ConnectionId::new(41), &spawn);
    computer.owner().mark_ready(&spawn).unwrap();
    assert!(record.first_party());

    computer.keep(20, json!({}));
    assert_eq!(resume(), None, "a withdrawn release isn't one any more");
    computer.look_at_lists();
    assert!(!record.first_party());
    running.stop().await;
}

/// A release that lies in the module's app and is started by the link in
/// `bin/` is as much a release as a plain file: at an update that brings the
/// app, beside the version it replaces, for the service after an in-place
/// upgrade, and after the undo.
#[tokio::test]
async fn a_release_in_an_app_is_marked_like_a_plain_program() {
    use crate::program_place::tests::put_into_app;

    let mut computer = computer!(a_release_in_an_app_is_marked_like_a_plain_program);
    let data = computer.lists.parent().unwrap().to_owned();
    fs::create_dir_all(data.join("bin")).unwrap();
    computer.release.start_by(&data.join("bin/program"));
    computer.install("1.0.0");
    let plain_entry = computer.entry(json!("1.0.0"));
    computer.keep(10, json!({"widget": plain_entry}));
    computer.release.approve_program();
    let plain = computer.start_ready(40).await;
    plain.is_marked();

    computer.install("1.1.0");
    let in_app = put_into_app(&data, "a", "Module A", "program");
    computer.keep(20, json!({"widget": computer.entry(json!("1.1.0"))}));
    let app = computer.start_ready(41).await;
    app.is_marked();
    let launch = app.record.launch_evidence();
    assert_eq!(launch.program.unwrap().path, data.join("bin/program"));
    let birth = app.child.process_identity.unwrap();
    let runs = || {
        let process = subc_os::Process::open(birth.pid).unwrap().unwrap();
        process.observe().unwrap().executable
    };
    let first = subc_os::file_identity(&in_app);
    assert_eq!(runs(), first);
    #[cfg(target_os = "linux")]
    {
        let roster = computer.release.supervisor.child_roster.retained_view();
        assert_eq!(
            roster.image_at_start("a", birth.pid, birth.start_time),
            first
        );
    }

    // The next update replaces the app's folder under the running process.
    let evidence = app.record.carried_launch_origin().unwrap();
    fs::rename(data.join("apps/a/Module A.app"), data.join("apps/a/old")).unwrap();
    fs::remove_file(data.join("bin/program")).unwrap();
    computer.install("1.2.0");
    put_into_app(&data, "a", "Module A", "program");
    fs::remove_dir_all(data.join("apps/a/old")).unwrap();
    computer.keep(30, json!({"widget": computer.entry(json!("1.2.0"))}));
    computer.look_at_lists();
    app.is_marked();
    let resumed =
        running_image::derive_resumed("a", birth, evidence, computer.owner().release_rule());
    assert_eq!(resumed.unwrap().candidate, Some(CallerOrigin::Release));
    let next = computer.start_ready(42).await;
    next.is_marked();

    // The undo of an app to the plain file that was there before it.
    fs::remove_file(data.join("bin/program")).unwrap();
    computer.install("1.3.0");
    computer.keep(40, json!({"widget": computer.entry(json!("1.3.0"))}));
    let back = computer.start_ready(43).await;
    back.is_marked();
    for running in [plain, app, next, back] {
        running.stop().await;
    }
}

/// A list that can't be read just now takes no mark away; a wrong one does.
#[cfg(unix)]
#[test]
fn an_unreadable_list_is_not_a_missing_one() {
    use std::os::unix::fs::PermissionsExt;

    let computer = computer!(an_unreadable_list_is_not_a_missing_one);
    if rustix::process::geteuid().is_root() {
        return;
    }
    computer.install("1.0.0");
    let list = computer.keep(10, json!({"widget": computer.entry(json!("1.0.0"))}));
    let path = &computer.release.spec.program;
    let file = fs::File::open(path).unwrap();
    let identity = subc_os::retained_file_identity(&file).unwrap();
    let program =
        crate::spawn_authority::CapturedProgram::read(path, path, &file, identity).unwrap();
    let matched = crate::program_origin::unstamped::derive_release(&computer.lists, &program)
        .unwrap()
        .matched;
    let still = || {
        KeptLists::read(&computer.lists)
            .still_qualifies(0, &program, &matched)
            .map_err(|_| ())
    };
    assert_eq!(still(), Ok(true));
    let index = list.join("index.json");
    fs::set_permissions(&index, fs::Permissions::from_mode(0o000)).unwrap();
    assert_eq!(still(), Err(()));
    fs::set_permissions(&index, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(&index, b"{}").unwrap();
    assert_eq!(still(), Ok(false));
}
