use super::*;
use crate::operator_confirm::{OperatorLimits, OperatorProvider, OperatorWithdraw, ProviderResult};
use crate::{ControlHandler, FrameSink, RouteCtx, SupervisorHandle};
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use std::sync::atomic::{AtomicBool, Ordering};
use subc_protocol::{Flags, Frame, FrameType, Priority};

const CLIENT: ConnectionId = ConnectionId::new(73);
const PROJECT: &str = "project-one";
const SAVED_KEY: &str = "example-saved-key";

#[cfg(feature = "test-support")]
#[path = "program_vectors_tests.rs"]
mod programs;

/// Answers the system's question and keeps its last text.
struct Presence(AtomicBool, std::sync::Mutex<String>);

impl Presence {
    fn set(&self, approved: bool) {
        self.0.store(approved, Ordering::Relaxed);
    }
}

impl OperatorProvider for Presence {
    fn config_gate_ready(&self) -> bool {
        true
    }

    fn prompt(
        &self,
        text: &str,
        _: Box<dyn FnOnce(Arc<dyn OperatorWithdraw>) + Send>,
    ) -> ProviderResult {
        text.clone_into(&mut self.1.lock().unwrap());
        if self.0.load(Ordering::Relaxed) {
            ProviderResult::Approved
        } else {
            ProviderResult::Declined
        }
    }

    fn prompt_gate(
        &self,
        text: &str,
        withdraw: Box<dyn FnOnce(Arc<dyn OperatorWithdraw>) + Send>,
    ) -> ProviderResult {
        self.prompt(text, withdraw)
    }
}

struct VectorRig {
    capture: CaptureRig,
    #[cfg(feature = "test-support")]
    registry: Arc<crate::Registry>,
    handler: ControlHandler,
    ctx: RouteCtx,
    presence: Arc<Presence>,
    _rx: tokio::sync::mpsc::Receiver<crate::router::OutboundFrame>,
}

impl VectorRig {
    fn new() -> Self {
        Self::with_desktop(true)
    }

    fn with_desktop(desktop: bool) -> Self {
        // Settings declarations do not need launch entries. Keeping the launch
        // set empty makes the supervisor reconciliation in apply a no-op.
        Self::with_modules(desktop, |_| json!({}))
    }

    /// `modules` gets the home folder and gives the launch entries.
    fn with_modules(desktop: bool, modules: impl FnOnce(&Path) -> Value) -> Self {
        let capture = CaptureRig::with_state(true, RootIoPool::new().unwrap(), false);
        std::fs::write(
            capture.rig.path.join("subc.jsonc"),
            json!({"version":1,"modules":modules(&capture.rig.path)}).to_string(),
        )
        .unwrap();
        std::fs::write(&capture.rig.declaration.user_file, br#"{"limit":2}"#).unwrap();
        for (index, module) in ["b", "c", "d"].into_iter().enumerate() {
            let credential = module == "b";
            let mut properties = json!({
                "limit":{"type":"integer","description":"Result limit","default":1}
            });
            if credential {
                properties["credential"] = json!({
                    "type":"object","description":"Saved key reference",
                    "x-ck-kind":"credential_ref","x-ck-required":true
                });
            }
            let path = capture.rig.path.join(format!("cortexkit/{module}.jsonc"));
            capture
                .owner
                .declare(
                    ConnectionId::new(20 + index as u64),
                    module,
                    ConfigDeclareRequest::new(
                        json!({
                            "$schema":"https://json-schema.org/draft/2020-12/schema",
                            "type":"object","unevaluatedProperties":false,
                            "x-ck-layers":["user"],"x-ck-apply":"live",
                            "properties":properties
                        }),
                        path.to_string_lossy(),
                        vec![],
                    ),
                    true,
                )
                .unwrap();
            let mut settings = json!({"limit":3 + index});
            if credential {
                settings["credential"] = json!({"vault_ref":SAVED_KEY});
            }
            std::fs::write(path, serde_json::to_vec(&settings).unwrap()).unwrap();
        }
        let project = root(&capture.project_scratch, "project");
        rig_set_project(&capture, &project);

        let registry = Arc::new(crate::Registry::default());
        let handle = SupervisorHandle::new();
        let supervisor = crate::supervise::Supervisor::new_for_test(
            registry.clone(),
            crate::supervise::RestartPolicy::default(),
        )
        .with_handle(handle.clone());
        let mut handler = ControlHandler::new(registry.clone())
            .with_supervisor(handle)
            .with_supervisor_rescan(supervisor, capture.rig.path.join("subc.jsonc"), None)
            .with_config_runtime(capture.owner.clone());
        // Capture plans use the daemon's own changed-field list. An empty fixed
        // reviewer reply therefore accepts every module without starting one.
        handler.config_review_test_reply = Some(ConfigReviewReply::new(vec![], vec![]));
        handler.record_config_desktop_for_test(CLIENT, desktop);
        capture.owner.set_os_prompt_policy_for_tests();
        // The samples show each approval by itself. With this step, the service
        // would add a generation of its own after the one of `config.stamp`.
        capture.owner.project_carry_test.lock().unwrap().off = true;
        let presence = Arc::new(Presence(AtomicBool::new(true), Default::default()));
        handler
            .forwarding()
            .operator_confirms()
            .configure(presence.clone(), OperatorLimits::default());
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        let ctx = RouteCtx {
            connection_id: CLIENT,
            egress: FrameSink::new(tx),
        };
        Self {
            capture,
            #[cfg(feature = "test-support")]
            registry,
            handler,
            ctx,
            presence,
            _rx: rx,
        }
    }

    fn root(&self) -> &Path {
        &self.capture.rig.path
    }

    fn user_file(&self, module: &str) -> PathBuf {
        self.root().join(format!("cortexkit/{module}.jsonc"))
    }

    async fn call_on(&self, ctx: &RouteCtx, body: Value) -> (FrameType, Value) {
        let frames = Box::pin(self.handler.handle_control_frame(ctx, request_frame(body)))
            .await
            .unwrap();
        assert_eq!(frames.len(), 1);
        let reply = serde_json::from_slice(&frames[0].body).unwrap();
        (frames[0].header.ty, reply)
    }

    async fn response(&self, body: Value) -> Value {
        let (kind, reply) = self.call_on(&self.ctx, body).await;
        assert_eq!(kind, FrameType::Response, "{reply}");
        reply
    }

    async fn refusal(&self, body: Value, code: &str) -> Value {
        let (kind, reply) = self.call_on(&self.ctx, body).await;
        assert_eq!(kind, FrameType::Error, "{reply}");
        assert_eq!(reply["code"], code, "{reply}");
        reply
    }

    fn view(reply: &Value) -> ConfigPlanView {
        serde_json::from_value(reply["view"].clone()).unwrap()
    }

    fn deliver(&self, reply: &Value) {
        self.capture
            .owner
            .desktop_view_delivered(CLIENT, &Self::view(reply))
            .unwrap();
    }

    async fn apply(&self, plan: &Value, approved: bool, code: Option<&str>) -> Value {
        self.deliver(plan);
        self.presence.set(approved);
        let request = apply_request(plan);
        match code {
            Some(code) => self.refusal(request, code).await,
            None => self.response(request).await,
        }
    }

    fn activate_all(&self, generation: u64) {
        let tuples = self
            .capture
            .owner
            .lock()
            .unwrap()
            .store
            .body()
            .unwrap()
            .versions
            .iter()
            .map(|(tuple, _)| tuple.clone())
            .collect::<Vec<_>>();
        for tuple in tuples {
            self.capture
                .owner
                .lock()
                .unwrap()
                .store
                .record_delivery(&tuple, generation, true)
                .unwrap();
        }
    }
}

fn rig_set_project(capture: &CaptureRig, project: &Path) {
    let file = project.join(".cortexkit/a.jsonc");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, br#"{"limit":9}"#).unwrap();
    capture.set_projects(vec![member(PROJECT, None, &[project])]);
}

fn request_frame(body: Value) -> Frame {
    Frame::build(
        FrameType::Request,
        Flags::new(false, Priority::Passive, false),
        0,
        0,
        91,
        serde_json::to_vec(&body).unwrap(),
    )
    .unwrap()
}

fn apply_request(plan: &Value) -> Value {
    json!({"op":"config.apply","digest":plan["view"]["digest"]})
}

fn normalize(value: Value, capture: &CaptureRig, fingerprints: bool) -> Value {
    let user_root = capture.rig.path.canonicalize().unwrap();
    let project_root = capture.project_scratch.canonicalize().unwrap();
    let path = |text: &str| {
        text.replace(capture.rig.path.to_str().unwrap(), "/home/example")
            .replace(user_root.to_str().unwrap(), "/home/example")
            .replace(
                capture.project_scratch.to_str().unwrap(),
                "/home/example/repos",
            )
            .replace(project_root.to_str().unwrap(), "/home/example/repos")
    };
    normalize_value(value, &path, fingerprints)
}

fn normalize_value(value: Value, path: &impl Fn(&str) -> String, fingerprints: bool) -> Value {
    match value {
        Value::Object(fields) => {
            let file_id = fields.get("platform").and_then(Value::as_str) == Some("unix");
            Value::Object(
                fields
                    .into_iter()
                    .map(|(key, value)| {
                        let fingerprint = fingerprints
                            || matches!(
                                key.as_str(),
                                "input_vector"
                                    | "reviewed_programs"
                                    | "registry_revision"
                                    | "edit_registry"
                                    | "project_approval_digests"
                            )
                            || (key == "state" && value.is_object());
                        let value = if file_id && matches!(key.as_str(), "device" | "inode") {
                            json!("1")
                        } else {
                            normalize_value(value, path, fingerprint)
                        };
                        (path(&key), value)
                    })
                    .collect(),
            )
        }
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .map(|item| normalize_value(item, path, fingerprints))
                .collect(),
        ),
        Value::String(text) if fingerprints && text.starts_with("sha256:") => {
            json!(format!("sha256:{}", "a".repeat(64)))
        }
        Value::String(text) => Value::String(path(&text)),
        other => other,
    }
}

fn normalized_plan_reply(reply: &Value, capture: &CaptureRig) -> Value {
    let mut reply = normalize(reply.clone(), capture, false);
    reply["view"]["plan"]["daemon_incarnation"] = json!("example-daemon");
    let plan: subc_config::Plan = serde_json::from_value(reply["view"]["plan"].clone()).unwrap();
    reply["view"]["digest"] = json!(plan.digest().unwrap());
    // These samples are older than the texts, which `plan-field-texts.json` shows.
    reply["view"].as_object_mut().unwrap().remove("field_texts");
    reply
}

fn plan_exchange(capture: &CaptureRig, mut request: Value, reply: &Value) -> Value {
    let reply = normalized_plan_reply(reply, capture);
    if request.get("digest").is_some() {
        request["digest"] = reply["view"]["digest"].clone();
    }
    json!({"request":request,"reply":reply})
}

fn apply_exchange(capture: &CaptureRig, plan: &Value, reply: &Value) -> Value {
    let plan = normalized_plan_reply(plan, capture);
    json!({
        "request":apply_request(&plan),
        "reply":normalize(reply.clone(), capture, false)
    })
}

fn status_exchange(capture: &CaptureRig, reply: &Value) -> Value {
    let mut reply = normalize(reply.clone(), capture, false);
    // A development build can list its desktop approval switch. The recorded
    // caller is the trusted-desktop path in a build without that switch.
    reply["status"]["development_switches"] = json!([]);
    json!({"request":{"op":"config.status"},"reply":reply})
}

/// These samples are older than `approval`, so they show the reply of a
/// service without it. The `status.approval-*` samples have it.
fn without_approval(mut reply: Value) -> Value {
    let status = reply["status"].as_object_mut().unwrap();
    assert!(status.remove("approval").is_some());
    reply
}

fn replace_digest(value: &mut Value, raw: &str, normalized: &str) {
    match value {
        Value::Object(fields) => {
            for value in fields.values_mut() {
                replace_digest(value, raw, normalized);
            }
        }
        Value::Array(items) => {
            for value in items {
                replace_digest(value, raw, normalized);
            }
        }
        Value::String(text) if text == raw => *text = normalized.into(),
        _ => {}
    }
}

fn assert_clean_status(reply: &Value, state: &str) {
    assert_eq!(reply["status"]["state"], state, "{reply}");
    assert_eq!(reply["status"]["file_errors"], Value::Null, "{reply}");
}

fn insert_plan(
    samples: &mut BTreeMap<String, Value>,
    name: &str,
    rig: &VectorRig,
    request: Value,
    reply: &Value,
) {
    let mut sample = plan_exchange(&rig.capture, request, reply);
    if !SHOW_JUDGEMENT.contains(&name) {
        // The other samples are older than these members, so they show the
        // reply of a service without them.
        let view = sample["reply"]["view"].as_object_mut().unwrap();
        for member in ["standard", "not_standard", "safety_level", "module_set"] {
            view.remove(member);
        }
    }
    samples.insert(name.into(), sample);
}

/// The samples that show whether an installation is a standard one, and which
/// modules a plan adds.
const SHOW_JUDGEMENT: [&str; 3] = [
    "stamp-plan.standard.json",
    "stamp-plan.not-standard.json",
    "plan.module-set.json",
];

fn insert_apply(
    samples: &mut BTreeMap<String, Value>,
    name: &str,
    rig: &VectorRig,
    plan: &Value,
    reply: &Value,
) {
    samples.insert(name.into(), apply_exchange(&rig.capture, plan, reply));
}

#[tokio::test]
async fn config_stamp_vectors_match_real_handler_bytes() {
    let mut samples = BTreeMap::new();
    let main = VectorRig::new();

    let status = main.response(json!({"op":"config.status"})).await;
    assert_clean_status(&status, "unstamped");
    samples.insert(
        "status-unstamped.json".into(),
        status_exchange(&main.capture, &without_approval(status)),
    );

    // Establish the unstamped project view before stamping. Project tuples have
    // their own capture approval; the initial stamp still binds the user files.
    let project = main
        .response(json!({
            "op":"config.show","module_id":"a","project_id":PROJECT
        }))
        .await;
    assert_eq!(project["effective"]["limit"], 9, "{project}");
    assert!(project["layers"]
        .as_array()
        .unwrap()
        .iter()
        .any(|layer| layer["layer"] == "project"));

    let unreadable = main.user_file("d");
    std::fs::remove_file(&unreadable).unwrap();
    std::fs::create_dir(&unreadable).unwrap();
    let stamp_request = json!({"op":"config.stamp"});
    let refusal = main.refusal(stamp_request.clone(), "path_invalid").await;
    samples.insert(
        "stamp-unreadable.json".into(),
        json!({"request":stamp_request,"reply":refusal}),
    );
    std::fs::remove_dir(&unreadable).unwrap();
    std::fs::write(&unreadable, br#"{"limit":5}"#).unwrap();

    let stamp = main.response(json!({"op":"config.stamp"})).await;
    assert_eq!(stamp["view"]["unstamped"], true, "{stamp}");
    assert_eq!(stamp["view"]["refusals"], Value::Null, "{stamp}");
    insert_plan(
        &mut samples,
        "stamp.json",
        &main,
        json!({"op":"config.stamp"}),
        &stamp,
    );

    let get_request = json!({"op":"config.plan_get","digest":stamp["view"]["digest"]});
    let get = main.response(get_request.clone()).await;
    assert_eq!(get["view"], stamp["view"]);
    insert_plan(
        &mut samples,
        "plan-get-stamp.json",
        &main,
        get_request,
        &get,
    );

    let applied = main.apply(&stamp, true, None).await;
    assert_eq!(
        applied,
        json!({"op":"config.apply","generation":1,"restart_required":false})
    );
    insert_apply(
        &mut samples,
        "apply-stamp-approved.json",
        &main,
        &stamp,
        &applied,
    );
    main.activate_all(1);
    let status = main.response(json!({"op":"config.status"})).await;
    assert_clean_status(&status, "stamped");
    // This plan doesn't hold the project's file, so that one waits.
    assert_eq!(status["status"]["pending_proposals"], 1, "{status}");
    let waiting = &status["status"]["waiting_project_files"];
    assert_eq!(waiting.as_array().map(Vec::len), Some(1), "{status}");
    assert_eq!(waiting[0]["project_id"], PROJECT, "{status}");
    samples.insert(
        "status-stamped.json".into(),
        status_exchange(&main.capture, &without_approval(status)),
    );

    std::fs::write(main.user_file("a"), br#"{"limit":5}"#).unwrap();
    let status = main.response(json!({"op":"config.status"})).await;
    assert_clean_status(&status, "stamped");
    // The person's own file and the project's.
    assert_eq!(status["status"]["pending_proposals"], 2, "{status}");
    samples.insert(
        "status-hand-edited.json".into(),
        status_exchange(&main.capture, &without_approval(status)),
    );
    let shown = main
        .response(json!({"op":"config.show","module_id":"a"}))
        .await;
    assert_eq!(shown["effective"]["limit"], 2, "{shown}");

    let pending_request = json!({"op":"config.plan"});
    let pending = main.response(pending_request.clone()).await;
    assert_eq!(pending["view"]["unstamped"], false, "{pending}");
    assert!(pending["view"]["plan"]["changeset"]["fields"]
        .as_array()
        .unwrap()
        .iter()
        .any(|field| field["module_id"] == "a" && field["new"]["value"] == 5));
    insert_plan(
        &mut samples,
        "pending-proposal.json",
        &main,
        pending_request,
        &pending,
    );

    std::fs::write(main.user_file("a"), br#"{"limit":6}"#).unwrap();
    let changed = main
        .apply(&pending, true, Some("config_changed_since_review"))
        .await;
    insert_apply(
        &mut samples,
        "apply-changed-since-review.json",
        &main,
        &pending,
        &changed,
    );
    main.response(json!({
        "op":"config.plan_discard","digest":pending["view"]["digest"]
    }))
    .await;

    let unstamp_request = json!({"op":"config.unstamp"});
    let unstamp = main.response(unstamp_request.clone()).await;
    assert_eq!(unstamp["view"]["unstamped"], false, "{unstamp}");
    insert_plan(
        &mut samples,
        "unstamp.json",
        &main,
        unstamp_request,
        &unstamp,
    );
    let get_request = json!({"op":"config.plan_get","digest":unstamp["view"]["digest"]});
    let get = main.response(get_request.clone()).await;
    assert_eq!(get["view"], unstamp["view"]);
    insert_plan(
        &mut samples,
        "plan-get-unstamp.json",
        &main,
        get_request,
        &get,
    );
    let applied = main.apply(&unstamp, true, None).await;
    assert_eq!(
        applied,
        json!({"op":"config.apply","generation":2,"restart_required":false})
    );
    insert_apply(
        &mut samples,
        "apply-unstamp-approved.json",
        &main,
        &unstamp,
        &applied,
    );
    let status = main.response(json!({"op":"config.status"})).await;
    assert_clean_status(&status, "unstamped");
    let mut status = status;
    let raw_digest = unstamp["view"]["digest"].as_str().unwrap();
    let normalized_unstamp = normalized_plan_reply(&unstamp, &main.capture);
    let normalized_digest = normalized_unstamp["view"]["digest"].as_str().unwrap();
    replace_digest(&mut status, raw_digest, normalized_digest);
    samples.insert(
        "status-after-unstamp.json".into(),
        status_exchange(&main.capture, &without_approval(status)),
    );

    let stale = VectorRig::new();
    let plan = stale.response(json!({"op":"config.stamp"})).await;
    std::fs::write(stale.user_file("b"), br#"{"limit":30}"#).unwrap();
    let reply = stale.apply(&plan, true, Some("plan_stale")).await;
    insert_apply(&mut samples, "apply-stale.json", &stale, &plan, &reply);

    let declined = VectorRig::new();
    let plan = declined.response(json!({"op":"config.stamp"})).await;
    let reply = declined
        .apply(&plan, false, Some("approval_declined"))
        .await;
    insert_apply(
        &mut samples,
        "apply-declined.json",
        &declined,
        &plan,
        &reply,
    );
    let still_pending = declined
        .response(json!({"op":"config.plan_get","digest":plan["view"]["digest"]}))
        .await;
    assert_eq!(still_pending["view"], plan["view"]);

    let terminal = VectorRig::with_desktop(false);
    let plan = terminal.response(json!({"op":"config.stamp"})).await;
    let reply = terminal
        .apply(&plan, true, Some("approval_surface_unavailable"))
        .await;
    insert_apply(
        &mut samples,
        "apply-terminal.json",
        &terminal,
        &plan,
        &reply,
    );
    let (tx, _rx) = tokio::sync::mpsc::channel(1);
    let other = RouteCtx {
        connection_id: ConnectionId::new(999),
        egress: FrameSink::new(tx),
    };
    let (kind, reply) = terminal.call_on(&other, apply_request(&plan)).await;
    assert_eq!(kind, FrameType::Error, "{reply}");
    assert_eq!(reply["code"], "owner_required", "{reply}");
    insert_apply(
        &mut samples,
        "apply-non-owner.json",
        &terminal,
        &plan,
        &reply,
    );

    // Open sets `settings_changes` to `no_prompt`. That exemption is only for
    // client-authored edit plans; a direct file edit still needs its own review.
    let open = VectorRig::new();
    std::fs::write(
        open.root().join("cortexkit/daemon.jsonc"),
        br#"{"settings_changes":"no_prompt"}"#,
    )
    .unwrap();
    let open_stamp = open.response(json!({"op":"config.stamp"})).await;
    open.apply(&open_stamp, true, None).await;
    open.activate_all(1);
    std::fs::write(open.user_file("a"), br#"{"limit":5}"#).unwrap();
    let open_pending = open.response(json!({"op":"config.plan"})).await;
    open.apply(&open_pending, false, Some("approval_declined"))
        .await;
    let open_shown = open
        .response(json!({"op":"config.show","module_id":"a"}))
        .await;
    assert_eq!(open_shown["effective"]["limit"], 2, "{open_shown}");

    assert_eq!(samples.len(), 17);
    write_samples(samples);
}

fn write_samples(samples: BTreeMap<String, Value>) {
    write_samples_in("config-stamp-v1", samples);
}

/// Compare the samples with those in this folder of `vectors`, or write them
/// with UPDATE_GOLDEN=1. Other tests' samples in the folder stay as they are.
/// The folder with all samples. `CONFIG_VECTOR_ROOT` names a copy of it to
/// record in where the checkout can't be written, as on a build server.
fn vector_root(update: bool) -> PathBuf {
    update
        .then(|| std::env::var_os("CONFIG_VECTOR_ROOT"))
        .flatten()
        .map_or_else(
            || Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vectors"),
            PathBuf::from,
        )
}

fn write_samples_in(folder: &str, samples: BTreeMap<String, Value>) {
    let update = std::env::var_os("UPDATE_GOLDEN").is_some();
    let directory = vector_root(update).join(folder);
    let sums_file = directory.join("SHA256SUMS");
    let read_sums = || -> BTreeMap<String, String> {
        std::fs::read_to_string(&sums_file)
            .unwrap()
            .lines()
            .map(|row| row.split_once("  ").unwrap())
            .map(|(sum, name)| (name.to_owned(), sum.to_owned()))
            .collect()
    };
    let mut sums = read_sums();
    for (name, sample) in samples {
        let canonical = subc_config::canonical_json(&sample).unwrap();
        let value: Value = serde_json::from_slice(&canonical).unwrap();
        let mut bytes = serde_json::to_vec_pretty(&value).unwrap();
        bytes.push(b'\n');
        assert!(
            !String::from_utf8_lossy(&bytes).contains(SAVED_KEY),
            "{name} exposed the saved key name"
        );
        if update {
            std::fs::write(directory.join(&name), &bytes).unwrap();
        }
        assert_eq!(
            std::fs::read(directory.join(&name)).unwrap(),
            bytes,
            "{name}; regenerate with UPDATE_GOLDEN=1"
        );
        sums.insert(name, format!("{:x}", Sha256::digest(&bytes)));
    }
    if update {
        let rows: Vec<_> = sums
            .iter()
            .map(|(name, sum)| format!("{sum}  {name}\n"))
            .collect();
        std::fs::write(&sums_file, rows.concat()).unwrap();
    }
    assert_eq!(read_sums(), sums);
}
