//! `config.plan_program`, the program rows and `approval` in `config.status`
//! through the real handler, and their samples.

use super::*;
use crate::program_origin::unstamped::tests::{component, release_test_sandbox, signing_key};
use cortexkit_release_index::kept;
use ed25519_dalek::Signer;
use subc_control::config::ConfigApproval;

macro_rules! sandbox {
    ($test:ident) => {
        if release_test_sandbox(concat!(module_path!(), "::", stringify!($test))).is_none() {
            return;
        }
    };
}

#[path = "plan_program_vectors_tests.rs"]
mod plan_program_vectors;

fn write_program(path: &Path, content: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn sha256(content: &str) -> String {
    format!("{:x}", Sha256::digest(content))
}

/// Keep a signed release list with these programs: file name, version and
/// content.
fn keep_list(programs: &[(&str, &str, &str)]) {
    let components: serde_json::Map<String, Value> = programs
        .iter()
        .map(|(name, version, content)| {
            let entry = component(json!(version), name, &sha256(content));
            let component = name.trim_start_matches("ck-");
            (component.to_owned(), entry)
        })
        .collect();
    let list = json!({
        "schema": 1, "channel": "alpha", "generated_at_ms": 10, "components": components,
    });
    let list = serde_json::to_vec(&list).unwrap();
    let signature = {
        use base64::{engine::general_purpose::STANDARD, Engine as _};
        STANDARD.encode(signing_key().sign(&list).to_bytes())
    };
    let lists = crate::daemon_config::default_data_home().join("cortexkit/release-index");
    kept::stage_generation(&lists, &list, &signature).unwrap();
}

fn place_development_record(module: &str, content: &str) {
    let folder = crate::daemon_config::default_data_home().join("cortexkit/run/dev-origin");
    std::fs::create_dir_all(&folder).unwrap();
    let record = json!({"schema": 1, "module_id": module, "program_sha256": sha256(content),
        "published_commit": "a".repeat(40)});
    std::fs::write(folder.join(format!("{module}.json")), record.to_string()).unwrap();
}

/// A switched-off module, so that approving it starts nothing.
fn module(program: Value, more: Value) -> Value {
    let mut entry = json!({"program": program, "enabled": false, "registration_channel": true});
    for (key, value) in more.as_object().unwrap() {
        entry[key] = value.clone();
    }
    entry
}

const AFT: &str = "ck-aft 0.44.1";
const HELPER: &str = "ck-aft-helper 0.44.1";

impl VectorRig {
    /// Approval is on, and `aft` with its two programs is approved.
    async fn with_aft() -> Self {
        let rig = Self::with_modules(true, |home| {
            let bin = home.join("bin");
            write_program(&bin.join("ck-aft"), AFT);
            write_program(&bin.join("ck-aft-helper"), HELPER);
            json!({"aft": module(
                json!(bin.join("ck-aft")),
                json!({"program_files": [bin.join("ck-aft-helper")]}),
            )})
        });
        rig.turn_on().await;
        rig
    }

    async fn turn_on(&self) {
        let stamp = self.response(json!({"op":"config.stamp"})).await;
        self.apply(&stamp, true, None).await;
        self.activate_all(1);
    }

    /// The reply of `config.status`, with the time of the switch replaced by
    /// the one that the samples show.
    async fn approval_status(&self) -> Value {
        let mut status = self.response(json!({"op":"config.status"})).await;
        let since = &mut status["status"]["approval"]["since_ms"];
        if let Some(ms) = since.as_u64() {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis() as u64;
            assert!((now - 60_000..=now).contains(&ms), "{ms}");
            *since = json!(1_798_099_343_400_u64);
        }
        status_exchange(&self.capture, &status)
    }
}

fn plan_aft() -> Value {
    json!({"op":"config.plan_program","module_id":"aft"})
}

#[tokio::test]
async fn program_and_approval_samples_match_real_handler_bytes() {
    sandbox!(program_and_approval_samples_match_real_handler_bytes);
    keep_list(&[
        ("ck-basal", "0.1.12", "ck-basal 0.1.12"),
        ("ck-aft", "0.44.1", AFT),
        ("ck-aft-helper", "0.44.1", HELPER),
    ]);
    place_development_record("aft", "a build of ck-aft");
    let mut stamp_samples = BTreeMap::new();
    let mut plan_samples = BTreeMap::new();

    let origins = VectorRig::with_modules(true, |home| {
        let bin = home.join("bin");
        write_program(&bin.join("ck-basal"), "ck-basal 0.1.12");
        write_program(&bin.join("ck-aft"), "a build of ck-aft");
        write_program(&home.join("notes/notes"), "somebody's notes");
        json!({
            "basal": module(json!(bin.join("ck-basal")), json!({})),
            "aft": module(json!(bin.join("ck-aft")), json!({})),
            "notes": module(json!(home.join("notes/notes")), json!({})),
        })
    });
    let stamp = origins.response(json!({"op":"config.stamp"})).await;
    let mut shown = stamp.clone();
    let rows = shown["view"]["programs"].as_array_mut().unwrap();
    let words: Vec<_> = rows
        .iter()
        .map(|row| [&row["name"], &row["origin"], &row["version"]].map(Value::clone))
        .collect();
    // Only a test build of the service knows development records. The sample
    // shows such a build.
    let placed = if cfg!(feature = "dev-placement") {
        "development"
    } else {
        "other"
    };
    assert_eq!(
        words,
        [
            [
                json!("Agent Foundational Toolkit"),
                json!(placed),
                json!(null)
            ],
            [json!("Automations"), json!("release"), json!("0.1.12")],
            [json!("notes"), json!("other"), json!(null)],
        ]
    );
    rows[0]["origin"] = json!("development");
    insert_plan(
        &mut stamp_samples,
        "stamp-plan.programs.json",
        &origins,
        json!({"op":"config.stamp"}),
        &shown,
    );
    origins.apply(&stamp, true, None).await;
    origins.activate_all(1);
    let on = origins.approval_status().await;
    let approval = &on["reply"]["status"]["approval"];
    assert_eq!(approval["on"], true);
    assert_eq!(approval["channel"], "attested_desktop");
    stamp_samples.insert("status.approval-on.json".into(), on);

    origins
        .capture
        .owner
        .lock()
        .unwrap()
        .store
        .rewrite_as_an_older_daemon_for_test();
    let unknown = origins.approval_status().await;
    assert_eq!(
        unknown["reply"]["status"]["approval"],
        json!(ConfigApproval::new(true, None))
    );
    stamp_samples.insert("status.approval-unknown-since.json".into(), unknown);

    // Turned off from a terminal, while the service couldn't read its approved
    // settings.
    let terminal = VectorRig::with_desktop(false);
    terminal.capture.rig.stamp(&terminal.capture.owner);
    let store = terminal.root().join("store/approved.json");
    std::fs::write(store, b"tampered").unwrap();
    assert!(terminal.capture.owner.check_recovery().unwrap());
    let status = terminal.response(json!({"op":"config.status"})).await;
    assert_eq!(status["status"]["approval"], Value::Null, "{status}");
    let unstamp = terminal.response(json!({"op":"config.unstamp"})).await;
    terminal.apply(&unstamp, true, None).await;
    let mut off = terminal.approval_status().await;
    let approval = &off["reply"]["status"]["approval"];
    assert_eq!(approval["on"], false);
    assert_eq!(approval["channel"], "os_prompt");
    let normalized = normalized_plan_reply(&unstamp, &terminal.capture);
    replace_digest(
        &mut off,
        unstamp["view"]["digest"].as_str().unwrap(),
        normalized["view"]["digest"].as_str().unwrap(),
    );
    stamp_samples.insert("status.approval-off-by-terminal.json".into(), off);

    let aft = VectorRig::with_aft().await;
    let nothing = aft.refusal(plan_aft(), "nothing_to_approve").await;
    plan_samples.insert(
        "plan-program.nothing-to-approve.error.json".into(),
        json!({"request": plan_aft(), "reply": nothing}),
    );
    write_program(
        &aft.root().join("bin/ck-aft"),
        "ck-aft, changed by somebody",
    );
    let changed = aft.response(plan_aft()).await;
    let changes = changed["view"]["program_changes"].as_array().unwrap();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0]["old"]["version"], "0.44.1");
    assert_eq!(changes[0]["new"]["origin"], "other");
    insert_plan(
        &mut plan_samples,
        "plan-program.changed.json",
        &aft,
        plan_aft(),
        &changed,
    );

    // The module's program is looked up by its name, and a file that lies in
    // an earlier folder takes its place.
    let named = VectorRig::with_modules(true, |home| {
        write_program(&home.join("notes/notes"), "somebody's notes");
        let folders = format!("{0}/tools:{0}/notes", home.display());
        json!({"notes": module(json!("notes"), json!({"env": {"PATH": folders}}))})
    });
    named.turn_on().await;
    write_program(&named.root().join("tools/notes"), "somebody's other notes");
    let request = json!({"op":"config.plan_program","module_id":"notes"});
    let new = named.response(request.clone()).await;
    let changes = new["view"]["program_changes"].as_array().unwrap();
    assert_eq!(changes.len(), 2);
    assert!(changes[0]["new"].is_null() && changes[1]["old"].is_null());
    insert_plan(
        &mut plan_samples,
        "plan-program.new-file.json",
        &named,
        request,
        &new,
    );

    write_samples_in("config-stamp-v1", stamp_samples);
    write_samples_in("config-settings-v1", plan_samples);
}

/// A program plan is applied like every other one: a person sees it on a
/// trusted device and confirms it.
#[tokio::test]
async fn a_program_plan_is_approved_only_by_a_person_who_has_seen_it() {
    sandbox!(a_program_plan_is_approved_only_by_a_person_who_has_seen_it);
    let rig = VectorRig::with_aft().await;
    write_program(
        &rig.root().join("bin/ck-aft"),
        "ck-aft, changed by somebody",
    );
    let plan = rig.response(plan_aft()).await;
    // Without the receipt that the app has the whole plan, nothing is asked.
    rig.presence.set(true);
    rig.refusal(apply_request(&plan), "approval_surface_unavailable")
        .await;
    // The daemon looks at this reply for that receipt.
    let request = request_frame(plan_aft());
    assert!(rig.handler.config_desktop_review_request(&request));
    let response = Frame::build(
        FrameType::Response,
        Flags::new(false, Priority::Passive, false),
        0,
        0,
        91,
        serde_json::to_vec(&plan).unwrap(),
    )
    .unwrap();
    let shown = rig
        .handler
        .config_desktop_review_response(CLIENT, &response)
        .await
        .expect("the plan counts as shown");
    assert_eq!(shown, VectorRig::view(&plan));

    rig.apply(&plan, false, Some("approval_declined")).await;
    let applied = rig.apply(&plan, true, None).await;
    assert_eq!(applied["generation"], 2);
    rig.refusal(plan_aft(), "nothing_to_approve").await;
}

/// The same callers as for `config.plan`, and never a module.
#[tokio::test]
async fn a_module_and_another_user_cant_ask_for_a_program_plan() {
    sandbox!(a_module_and_another_user_cant_ask_for_a_program_plan);
    let rig = VectorRig::with_aft().await;
    write_program(
        &rig.root().join("bin/ck-aft"),
        "ck-aft, changed by somebody",
    );
    let caller = |connection: u64| {
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        let ctx = RouteCtx {
            connection_id: ConnectionId::new(connection),
            egress: FrameSink::new(tx),
        };
        (ctx, rx)
    };
    let (stranger, _rx) = caller(999);
    for op in [plan_aft(), json!({"op":"config.plan"})] {
        let (kind, reply) = rig.call_on(&stranger, op).await;
        assert_eq!(kind, FrameType::Error);
        assert_eq!(reply["code"], "owner_required", "{reply}");
    }
    // The module runs as the same user, so only its registration tells.
    let (module, _rx) = caller(998);
    rig.handler
        .record_config_desktop_for_test(module.connection_id, false);
    let (kind, _) = rig.call_on(&module, plan_aft()).await;
    assert_eq!(kind, FrameType::Response);
    let manifest = subc_protocol::manifest::ModuleManifest::builder("aft", "0.44.1").build();
    rig.registry
        .register_with_control_ops(manifest, 1, module.connection_id, vec![])
        .unwrap();
    let (kind, reply) = rig.call_on(&module, plan_aft()).await;
    assert_eq!(kind, FrameType::Error, "{reply}");
    assert_eq!(reply["code"], "unsupported_control_frame", "{reply}");
}

/// What a page or `ck` sees before Settings protection goes on, on a new
/// computer and on a changed one, and when Setup adds a module later.
#[tokio::test]
async fn standard_installation_samples_match_real_handler_bytes() {
    sandbox!(standard_installation_samples_match_real_handler_bytes);
    use crate::config_gate::standard::{self, Installation, System};
    keep_list(&[
        ("ck-basal", "0.1.12", "ck-basal 0.1.12"),
        ("ck-insula", "0.3.2", "ck-insula 0.3.2"),
    ]);
    let rig = VectorRig::with_modules(false, |_| json!({}));
    let installation = Installation {
        system: System::current(),
        data_dir: rig.root().join("cortexkit-data"),
        connections: vec![rig.root().join("run/subc-connection.json")],
    };
    for name in ["ck-basal 0.1.12", "ck-insula 0.3.2"] {
        let program = name.split(' ').next().unwrap();
        write_program(&installation.data_dir.join("bin").join(program), name);
    }
    let owner = &rig.capture.owner;
    owner.remember_installation(installation.clone());
    // The rig's own modules aren't CortexKit's.
    for connection in [10, 20, 21, 22] {
        owner.disconnected(ConnectionId::new(connection));
    }
    let write = |modules: &[&str], change: &dyn Fn(&mut Value)| {
        let entries: serde_json::Map<_, _> = modules
            .iter()
            .map(|id| {
                let module = standard::module(id).unwrap();
                (
                    (*id).to_owned(),
                    standard::tests::example(module, &installation),
                )
            })
            .collect();
        let mut document =
            json!({"version": 1, "storage": {"backend": "sqlite"}, "modules": entries});
        change(&mut document);
        std::fs::write(rig.root().join("subc.jsonc"), document.to_string()).unwrap();
    };
    let stamp = json!({"op":"config.stamp"});
    let mut samples = BTreeMap::new();

    write(&["basal"], &|document| {
        document["modules"]["basal"]["args"] = json!(["--more"]);
        document["port"] = json!(7000);
    });
    std::fs::write(
        rig.root().join("cortexkit/daemon.jsonc"),
        r#"{"settings_changes":"no_prompt"}"#,
    )
    .unwrap();
    let changed = rig.response(stamp.clone()).await;
    assert_eq!(changed["view"]["standard"], false);
    let codes: Vec<_> = changed["view"]["not_standard"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["code"].as_str().unwrap())
        .collect();
    assert_eq!(
        codes,
        ["service_setting", "arguments", "looser_than_balanced"]
    );
    insert_plan(
        &mut samples,
        "stamp-plan.not-standard.json",
        &rig,
        stamp.clone(),
        &changed,
    );

    std::fs::remove_file(rig.root().join("cortexkit/daemon.jsonc")).unwrap();
    write(&["basal"], &|_| {});
    let standard = rig.response(stamp.clone()).await;
    assert_eq!(standard["view"]["standard"], true, "{standard}");
    assert_eq!(standard["view"]["safety_level"], "balanced");
    insert_plan(
        &mut samples,
        "stamp-plan.standard.json",
        &rig,
        stamp,
        &standard,
    );

    rig.capture.rig.stamp(owner);
    write(&["basal", "insula"], &|_| {});
    let request = json!({"op":"config.plan"});
    let added = rig.response(request.clone()).await;
    assert_eq!(added["view"]["module_set"], json!({"added": ["insula"]}));
    insert_plan(&mut samples, "plan.module-set.json", &rig, request, &added);
    write_samples_in("config-stamp-v1", samples);
}
