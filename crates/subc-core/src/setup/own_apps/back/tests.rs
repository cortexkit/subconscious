use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    future::pending,
    time::Duration,
};

use serde_json::{json, Value};

use super::*;
use crate::setup::own_apps::{run::connect_in, ConnectOptions, Event, Question, WireFailure};

const SEARCH_OFF: &str = r#"{"indexes":{"semantic":false}}"#;
const BEFORE: &str =
    "{\r\n // Keep this.\r\n \"packages\":[\"npm:@cortexkit/pi-magic-context@0.12.3\"]\r\n}\r\n";
const OPEN_CODE_BEFORE: &str = r#"{"plugins":["@cortexkit/opencode-magic-context@0.12.3"]}"#;

struct Ui;

impl Presentation for Ui {
    fn terminal(&self) -> bool {
        false
    }
    fn can_ask(&self) -> bool {
        false
    }
    async fn ask(&self, _: Question) -> Option<Vec<usize>> {
        panic!("a script must not be asked")
    }
    fn event(&self, _: Event) {}
}

struct Wire {
    root: PathBuf,
    app: PathBuf,
    state: &'static str,
    checked: bool,
    running: Value,
    went_back: usize,
    refusal: Option<WireFailure>,
    settings_asks: Option<usize>,
    include_open_code: bool,
    running_replies: VecDeque<Value>,
    engine: Option<Engine>,
    downloads: usize,
    download_checks: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Engine {
    Available,
    Unsupported,
    FailedDownload,
}

impl Transport for Wire {
    async fn module(
        &mut self,
        _: &str,
        method: &str,
        params: Value,
        _: Duration,
    ) -> Result<Value, WireFailure> {
        let value = match method {
            "personal.apps" => {
                let running = self
                    .running_replies
                    .pop_front()
                    .unwrap_or_else(|| self.running.clone());
                let mut apps = vec![json!({
                "harness":"pi", "version":"1.0", "supported":true, "config_dir":self.app,
                "entry":{"file":self.app.join("settings.json"),"key":"packages","value":self.root.join("thalamus-harness/personal/app/pi")},
                "running":running,
                })];
                if self.include_open_code {
                    apps.insert(0, json!({
                        "harness":"opencode2", "version":"2.0", "supported":true, "config_dir":self.app,
                        "entry":{"file":self.app.join("opencode.jsonc"),"key":"plugins","value":self.root.join("thalamus-harness/personal/app/opencode2")},
                        "running":[], "default_model":{"provider":"openai","model":"gpt-6.3"},
                    }));
                }
                json!({"apps":apps})
            }
            "personal.ensure_profile" => {
                json!({"profile_id": if params["harness"] == "opencode2" { "opencode-profile" } else { "pi-profile" }})
            }
            "personal.check_app" => json!({"ok":true}),
            "app_move.settings" => json!({"report":null}),
            "models.catalog" => {
                assert_eq!(params, json!({"runnable_here":true}));
                let runnable = !matches!(self.engine, None | Some(Engine::Unsupported));
                json!({"models":[
                    {"id":"qwen3-embedding-0.6b","install_state":"not_installed","download_bytes":200,"backends":[{"runnable":runnable}]},
                    {"id":"qwen3-reranker-0.6b","install_state":"installed","backends":[{"runnable":runnable}]},
                ]})
            }
            "models.download" => {
                assert_eq!(params, json!({"catalog_id":"qwen3-embedding-0.6b"}));
                self.downloads += 1;
                json!({"job_id":"embedding-download"})
            }
            "model.status" => {
                assert_eq!(params, json!({"job_id":"embedding-download"}));
                assert_eq!(self.downloads, 1);
                self.download_checks += 1;
                if self.engine == Some(Engine::FailedDownload) {
                    json!({"state":"failed","error":{"code":"model_download_failed","message":"The model download failed."}})
                } else {
                    json!({"state":"committed"})
                }
            }
            "app_move.start" => {
                self.state = "ready";
                self.checked = false;
                moved(&params, self.state, false)
            }
            "app_move.look_again" => {
                self.checked = true;
                moved(&params, "running", false)
            }
            "app_move.status" => moved(&params, self.state, self.checked),
            "app_move.switched" => {
                self.state = "switched";
                moved(&params, self.state, true)
            }
            "app_move.went_back" => {
                self.went_back += 1;
                if !self.include_open_code {
                    assert_eq!(params["apps"], json!(["pi"]));
                }
                assert!(params["move_id"].is_string());
                if let Some(error) = self.refusal.take() {
                    return Err(error);
                }
                moved(&params, self.state, self.checked)
            }
            _ => panic!("unexpected call {method}"),
        };
        Ok(value)
    }

    async fn control(&mut self, body: Value, _: Duration) -> Result<Value, WireFailure> {
        if body["op"] == "catalog.list" {
            let mut catalog = crate::setup::own_apps::preflight::fixture_reply();
            if self.engine.is_some() {
                catalog["modules"].as_array_mut().unwrap().push(json!({
                    "module_id":"synapse", "control_ops":[], "roles":[{
                        "role":"management_surface", "config_schema":{}, "observability":[], "identity_scope":[],
                        "operations":[{"name":"models.catalog","kind":"query"},{"name":"models.download","kind":"mutate"},{"name":"model.status","kind":"query"}]
                    }]
                }));
            }
            return Ok(catalog);
        }
        if self.engine.is_some() {
            return Ok(match body["op"].as_str().unwrap() {
                "config.status" => {
                    json!({"op":"config.status", "status":{"approval":{"on":false}}})
                }
                "config.modules" => json!({"op":"config.modules", "stamped":true, "modules":[
                    {"module_id":"aft","gated":false,"status":"active","approved_generation":0,"active_generation":0}
                ]}),
                op => panic!("unexpected search settings request {op}"),
            });
        }
        const DIGEST: &str =
            "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let asks = self
            .settings_asks
            .as_mut()
            .expect("unexpected control request");
        let result = match body["op"].as_str().unwrap() {
            "config.status" => json!({"op":"config.status","status":{"approval":{"on":true}}}),
            "config.plan" => {
                json!({"op":"config.plan","view":{"digest":DIGEST,"settings_file_change":{"files":[{"layer":"user","module_id":"striatum","path":self.root.join("striatum.jsonc")}]}}})
            }
            "config.apply" => {
                *asks += 1;
                assert_eq!(
                    std::fs::read_to_string(self.app.join("settings.json")).unwrap(),
                    BEFORE
                );
                assert!(record::marker(&self.root, App::Pi).unwrap().is_none());
                assert!(!self.root.join("striatum.jsonc").exists());
                return Err(WireFailure::Refused("approval_declined".into()));
            }
            "config.history" => json!({"op":"config.history","generations":[],"pruned":[]}),
            "config.plan_discard" => json!({"op":"config.plan_discard"}),
            op => panic!("unexpected setting operation {op}"),
        };
        Ok(result)
    }
    async fn restart(&mut self, _: &str) -> Result<(), WireFailure> {
        panic!("unexpected restart")
    }
}

fn moved(params: &Value, state: &str, checked: bool) -> Value {
    json!({"move":{"move_id":params["move_id"],"state":state,"checked_at_ms":checked.then_some(42)}})
}

fn rig() -> (tempfile::TempDir, Wire) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("cortexkit");
    let app = temp.path().join("pi");
    std::fs::create_dir(&root).unwrap();
    crate::setup::file_modes::make_owned_directory_private(&root).unwrap();
    std::fs::create_dir(&app).unwrap();
    std::fs::create_dir(settings_folder(&root)).unwrap();
    std::fs::write(settings_folder(&root).join("aft.jsonc"), SEARCH_OFF).unwrap();
    std::fs::write(app.join("settings.json"), BEFORE).unwrap();
    (
        temp,
        Wire {
            root,
            app,
            state: "",
            checked: false,
            running: json!([]),
            went_back: 0,
            refusal: None,
            settings_asks: None,
            include_open_code: false,
            running_replies: VecDeque::new(),
            engine: None,
            downloads: 0,
            download_checks: 0,
        },
    )
}

/// The settings folder of the test's rig, with AFT's search by meaning off.
fn settings_folder(root: &Path) -> PathBuf {
    root.with_file_name("config")
}

#[derive(Default)]
struct SearchUi(RefCell<Vec<String>>);

impl Presentation for SearchUi {
    fn terminal(&self) -> bool {
        false
    }
    fn can_ask(&self) -> bool {
        false
    }
    async fn ask(&self, question: Question) -> Option<Vec<usize>> {
        Ui.ask(question).await
    }
    fn event(&self, event: Event) {
        if let Event::Notice { text } = event {
            self.0.borrow_mut().push(text);
        }
    }
}

async fn connect_search(
    engine: Engine,
    from_setup: bool,
    semantic: Value,
) -> (Connect, Value, Vec<String>) {
    let (_temp, mut wire) = rig();
    wire.engine = Some(engine);
    let root = wire.root.clone();
    let config = settings_folder(&root);
    let aft = config.join("aft.jsonc");
    std::fs::write(&aft, json!({"semantic":semantic}).to_string()).unwrap();
    std::fs::write(
        wire.app.join("settings.json"),
        r#"{"packages":["npm:@cortexkit/aft-pi"]}"#,
    )
    .unwrap();
    if from_setup {
        std::fs::create_dir(root.join("setup")).unwrap();
        std::fs::write(
            root.join("setup/use.json"),
            r#"{"schema":"ck.use/v1","alfonso":false,"own_apps":true,"search_by_meaning":true}"#,
        )
        .unwrap();
    }
    let ui = SearchUi::default();
    let outcome = connect_in(
        &root,
        &config,
        ConnectOptions {
            apps: vec![App::Pi],
            yes: true,
            search: Some(crate::setup::own_apps::Search::LocalEngine),
            wait_minutes: 10,
            from_setup,
        },
        &mut wire,
        &ui,
        pending(),
    )
    .await
    .unwrap();
    let expected = usize::from(engine != Engine::Unsupported);
    assert_eq!(wire.downloads, expected);
    assert_eq!(wire.download_checks, expected);
    let aft = std::fs::read_to_string(aft).unwrap();
    let doc: Value = serde_json::from_str(&subc_jsonc::jsonc_to_json(&aft).unwrap()).unwrap();
    (outcome, doc["semantic"].clone(), ui.0.into_inner())
}

#[tokio::test]
async fn connect_search_uses_local_engine_after_model_download() {
    let (outcome, semantic, _) = connect_search(
        Engine::Available,
        false,
        json!({"backend":"fastembed","model":"old-model","preserved":true}),
    )
    .await;
    assert_eq!(outcome.state, "connected", "{}", outcome.sentence);
    assert_eq!(semantic, json!({"preserved":true}));
}

#[tokio::test]
async fn setup_own_apps_search_keeps_small_model_when_engine_cannot_run() {
    let (outcome, semantic, notices) = connect_search(Engine::Unsupported, true, json!({})).await;
    assert_eq!(outcome.state, "connected", "{}", outcome.sentence);
    assert_eq!(semantic["backend"], "fastembed");
    assert!(notices.iter().any(|text| text == "This computer can't run the Local AI Engine. Search by meaning uses the small model instead."), "{notices:?}");
}

#[tokio::test]
async fn setup_own_apps_search_keeps_small_model_when_download_fails() {
    let (outcome, semantic, notices) =
        connect_search(Engine::FailedDownload, true, json!({})).await;
    assert_eq!(outcome.state, "connected", "{}", outcome.sentence);
    assert_eq!(semantic["backend"], "fastembed");
    assert!(notices.iter().any(|text| text == "The model for the Local AI Engine couldn't be downloaded. Search by meaning uses the small model for now."), "{notices:?}");
}

#[tokio::test]
async fn connect_search_refuses_failed_download_outside_setup() {
    let original = json!({"model":"old-model"});
    let (outcome, semantic, notices) =
        connect_search(Engine::FailedDownload, false, original.clone()).await;
    assert_eq!(outcome.state, "rolled_back");
    assert_eq!(outcome.code.as_deref(), Some("model_download_failed"));
    assert_eq!(semantic, original);
    assert!(notices.is_empty(), "{notices:?}");
}

fn options() -> BackOptions {
    BackOptions {
        apps: vec![App::Pi],
        yes: true,
        wait_minutes: 10,
    }
}

async fn connect_pi(wire: &mut Wire) -> String {
    connect_apps(wire, vec![App::Pi]).await
}

async fn connect_both(wire: &mut Wire) -> String {
    wire.include_open_code = true;
    std::fs::write(wire.app.join("opencode.jsonc"), OPEN_CODE_BEFORE).unwrap();
    connect_apps(wire, vec![App::OpenCode, App::Pi]).await
}

async fn connect_apps(wire: &mut Wire, apps: Vec<App>) -> String {
    let root = wire.root.clone();
    let out = connect_in(
        &root,
        &settings_folder(&root),
        ConnectOptions {
            apps,
            yes: true,
            search: None,
            wait_minutes: 10,
            from_setup: false,
        },
        wire,
        &Ui,
        pending(),
    )
    .await
    .unwrap();
    assert_eq!(out.state, "connected", "{}", out.sentence);
    Journal::read(&root).unwrap().completed[0].id.clone()
}

async fn disconnect_pi(wire: &mut Wire) -> Connect {
    disconnect_in(
        &wire.root.clone(),
        &settings_folder(&wire.root),
        options(),
        wire,
        &Ui,
        pending(),
    )
    .await
    .unwrap()
}

fn marker_path(root: &Path, app: App) -> PathBuf {
    journal::directory(root).join(format!("{}.json", app.wire()))
}

#[tokio::test]
async fn last_look_refuses_reopened_or_unobservable_app_before_either_write() {
    for late_running in [json!([{"kind":"window"}]), Value::Null] {
        let (_temp, mut wire) = rig();
        connect_pi(&mut wire).await;
        let root = wire.root.clone();
        let settings = wire.app.join("settings.json");
        let marker = marker_path(&root, App::Pi);
        let switched = std::fs::read(&settings).unwrap();
        let switched_marker = std::fs::read(&marker).unwrap();
        // Discovery, the pre-wait probe and the successful wait all see a
        // closed app. Only the probe at the write boundary sees a change.
        wire.running_replies = [json!([]), json!([]), json!([]), late_running].into();
        let result = disconnect_in(
            &root,
            &settings_folder(&root),
            options(),
            &mut wire,
            &Ui,
            pending(),
        )
        .await;
        assert!(wire.running_replies.is_empty(), "last probe must run");
        assert_eq!(
            std::fs::read(&settings).unwrap(),
            switched,
            "last probe must protect app entries"
        );
        assert_eq!(
            std::fs::read(&marker).unwrap(),
            switched_marker,
            "last probe must protect the marker"
        );
        assert_eq!(
            result.err().map(|error| error.code).as_deref(),
            Some("app_reopened")
        );
        assert_eq!(wire.went_back, 0);

        assert_eq!(disconnect_pi(&mut wire).await.state, "disconnected");
        assert_eq!(std::fs::read_to_string(settings).unwrap(), BEFORE);
        assert!(!marker.exists());
    }
}

#[tokio::test]
async fn a_stale_second_file_refuses_before_changing_first_app_or_marker() {
    let (_temp, mut wire) = rig();
    connect_both(&mut wire).await;
    let root = wire.root.clone();
    let journal = Journal::read(&root).unwrap();
    let mut work = look(&root, &journal, &[], &mut Parts::new(&mut wire, false), &Ui)
        .await
        .unwrap();
    prepare(&root, &mut work).unwrap();
    assert_eq!(work.targets.len(), 2);
    let first = &work.targets[0];
    let second = &work.targets[1];
    let first_marker = marker_path(&root, first.app);
    let second_marker = marker_path(&root, second.app);
    let first_bytes = std::fs::read(&first.path).unwrap();
    let first_record = std::fs::read(&first_marker).unwrap();
    let second_record = std::fs::read(&second_marker).unwrap();
    let mut edited = std::fs::read(&second.path).unwrap();
    edited.extend_from_slice(b"\n ");
    std::fs::write(&second.path, &edited).unwrap();

    let id = journal::new_id().unwrap();
    let error = entries_back(&root, &id, &work, &mut Parts::new(&mut wire, false), &Ui)
        .await
        .unwrap_err();
    assert_eq!(error.code, "app_file_changed");
    assert_eq!(
        std::fs::read(&first.path).unwrap(),
        first_bytes,
        "a stale second file must not switch the first app"
    );
    assert_eq!(std::fs::read(&first_marker).unwrap(), first_record);
    assert_eq!(std::fs::read(&second.path).unwrap(), edited);
    assert_eq!(std::fs::read(&second_marker).unwrap(), second_record);
}

#[tokio::test]
async fn a_data_move_for_both_apps_refuses_to_disconnect_only_open_code() {
    let (_temp, mut wire) = rig();
    let id = connect_both(&mut wire).await;
    let root = wire.root.clone();
    let journal = Journal::read(&root).unwrap();
    assert_eq!(journal.completed[0].id, id);
    assert!(journal.completed[0].moved_data);
    assert_eq!(journal.completed[0].apps, [App::OpenCode, App::Pi]);
    let paths = [
        wire.app.join("opencode.jsonc"),
        wire.app.join("settings.json"),
        marker_path(&root, App::OpenCode),
        marker_path(&root, App::Pi),
        journal::directory(&root).join("journal.json"),
    ];
    let before = paths.each_ref().map(|path| std::fs::read(path).unwrap());

    let only_open_code = BackOptions {
        apps: vec![App::OpenCode],
        ..options()
    };
    let outcome = disconnect_in(
        &root,
        &settings_folder(&root),
        only_open_code,
        &mut wire,
        &Ui,
        pending(),
    )
    .await;
    assert_eq!(
        outcome.err().map(|error| (error.code, error.sentence)),
        Some((
            "disconnect_together".into(),
            "Go back together: `ck disconnect opencode pi`.".into()
        ))
    );
    assert_eq!(
        paths.each_ref().map(|path| std::fs::read(path).unwrap()),
        before
    );
    assert_eq!(wire.went_back, 0);
}

#[tokio::test]
async fn three_round_trips_retry_lost_or_refused_notifications() {
    let (_temp, mut wire) = rig();
    let mut ids = BTreeSet::new();
    for refusal in [
        Some(WireFailure::NoReply),
        Some(WireFailure::Refused("not_switched".into())),
        None,
    ] {
        assert!(ids.insert(connect_pi(&mut wire).await));
        let pending = refusal.is_some();
        wire.refusal = refusal;
        let result = disconnect_pi(&mut wire).await;
        assert_eq!(result.state, "disconnected");
        assert_eq!(
            std::fs::read_to_string(wire.app.join("settings.json")).unwrap(),
            BEFORE
        );
        assert!(record::marker(&wire.root, App::Pi).unwrap().is_none());
        let journal = Journal::read(&wire.root).unwrap();
        assert!(journal.back.is_none());
        assert!(journal.completed.is_empty());
        assert_eq!(!journal.went_back.is_empty(), pending);
    }
    assert_eq!(wire.went_back, 5);
}

thread_local! { static STOP: Cell<usize> = const { Cell::new(0) }; }

fn cut(_: Option<&Back>, _: bool) {
    STOP.with(|count| {
        let next = count
            .get()
            .checked_sub(1)
            .expect("unexpected extra journal write");
        count.set(next);
        assert_ne!(next, 0, "power cut at journal write");
    });
}

#[tokio::test]
async fn every_disconnect_journal_write_can_be_cut_before_and_after() {
    for point in 1..=16 {
        let (temp, mut wire) = rig();
        connect_pi(&mut wire).await;
        let root = wire.root.clone();
        let mut lock = Locked::acquire(&root).ok().unwrap();
        let task = tokio::task::LocalSet::new();
        let join = task.spawn_local(async move {
            STOP.with(|count| count.set(point));
            lock.back_write_hook = Some(cut);
            disconnect_locked(
                &root,
                &root,
                &mut lock,
                options(),
                &mut Parts::new(&mut wire, false),
                &Ui,
                pages::StopApproval::Yes,
            )
            .await
            .unwrap();
        });
        assert!(
            task.run_until(join).await.unwrap_err().is_panic(),
            "point {point}"
        );

        let root = temp.path().join("cortexkit");
        let app = temp.path().join("pi");
        let settings = std::fs::read_to_string(app.join("settings.json")).unwrap();
        let old = settings == BEFORE;
        assert!(old ^ settings.contains("thalamus-harness"), "point {point}");
        if old {
            assert!(
                record::marker(&root, App::Pi).unwrap().is_none(),
                "point {point}"
            );
        }
        let mut wire = Wire {
            root,
            app,
            state: "switched",
            checked: true,
            running: json!([]),
            went_back: 0,
            refusal: None,
            settings_asks: None,
            include_open_code: false,
            running_replies: VecDeque::new(),
            engine: None,
            downloads: 0,
            download_checks: 0,
        };
        assert_eq!(disconnect_pi(&mut wire).await.exit_code, 0);
        assert_eq!(
            std::fs::read_to_string(wire.app.join("settings.json")).unwrap(),
            BEFORE,
            "point {point}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn removal_stops_for_open_or_unobservable_app_before_changing_a_file() {
    let (_temp, mut wire) = rig();
    connect_pi(&mut wire).await;
    let before = std::fs::read(wire.app.join("settings.json")).unwrap();
    let root = wire.root.clone();
    let confirmed = back_summary(&root).unwrap().unwrap();
    wire.running = Value::Null;
    let Err(error) = before_removal(&root, &confirmed, &mut wire, &Ui, pending()).await else {
        panic!("unobservable app accepted")
    };
    assert_eq!(error.code, "app_running_unknown");
    assert_eq!(
        std::fs::read(wire.app.join("settings.json")).unwrap(),
        before
    );
    wire.running = json!([{"kind":"window"}]);
    let (guard, result) = before_removal(&root, &confirmed, &mut wire, &Ui, pending())
        .await
        .unwrap();
    assert_eq!(result.exit_code, 5);
    assert_eq!(
        std::fs::read(wire.app.join("settings.json")).unwrap(),
        before
    );
    drop(guard);
    wire.running = json!([]);
    let (guard, result) = before_removal(&root, &confirmed, &mut wire, &Ui, pending())
        .await
        .unwrap();
    assert_eq!(result.state, "disconnected");
    guard.forget_journal().unwrap();
    assert!(!journal::directory(&root).join("journal.json").exists());
}

#[tokio::test]
async fn a_crash_between_the_marker_and_app_write_leaves_the_loader_working() {
    let (_temp, mut wire) = rig();
    let id = connect_pi(&mut wire).await;
    let root = wire.root.clone();
    let mut lock = Locked::acquire(&root).ok().unwrap();
    let mut work = look(
        &root,
        lock.current(),
        &[App::Pi],
        &mut Parts::new(&mut wire, false),
        &Ui,
    )
    .await
    .unwrap();
    prepare(&root, &mut work).unwrap();
    let back = Back {
        id: journal::new_id().unwrap(),
        apps: vec![App::Pi],
        step: BackStep::Entries,
        after: false,
    };
    driver::save(&move_file(&root, &back.id, "back.json"), &work).unwrap();
    lock.update(|journal| journal.back = Some(back)).unwrap();
    record::erase_switched(&root, App::Pi, Some(&id)).unwrap();
    assert!(std::fs::read_to_string(wire.app.join("settings.json"))
        .unwrap()
        .contains("thalamus-harness"));
    drop(lock);
    assert_eq!(disconnect_pi(&mut wire).await.state, "disconnected");
    assert_eq!(
        std::fs::read_to_string(wire.app.join("settings.json")).unwrap(),
        BEFORE
    );
}

#[tokio::test]
async fn declining_the_only_settings_question_keeps_settings_but_not_the_loader() {
    let (_temp, mut wire) = rig();
    let id = connect_pi(&mut wire).await;
    let root = wire.root.clone();
    let path = root.join("striatum.jsonc");
    let model = r#"{"personal_models":[{"harness":"pi","profile_id":"pi-profile","choices":[],"projects":[]}]}"#;
    std::fs::write(&path, model).unwrap();
    driver::save(&move_file(&root, &id, "settings.json"), &json!({
        "transaction": {"files":[{"module":"striatum", "alternate":false,"edit":{"path":path,"before":null,"after":model}}], "created_keys":[],"phase":"prepared"},
        "aft_keys":{},"context_keys":{},"key_left_in":null,"missing_keys":[]
    })).unwrap();
    wire.settings_asks = Some(0);
    let mut lock = Locked::acquire(&root).ok().unwrap();
    let back = disconnect_locked(
        &root,
        &root,
        &mut lock,
        options(),
        &mut Parts::new(&mut wire, false),
        &Ui,
        pages::StopApproval::Yes,
    )
    .await
    .unwrap();
    assert_eq!(back.state, "disconnected");
    assert_eq!(wire.settings_asks, Some(1));
    assert_eq!(std::fs::read_to_string(path).unwrap(), model);
    assert_eq!(lock.current().settings_back.len(), 1);
    assert!(lock.current().back.is_none());
}

#[tokio::test]
async fn clean_up_keeps_all_assets_when_open_code_one_needs_them() {
    let (_temp, mut wire) = rig();
    let id = connect_pi(&mut wire).await;
    let root = wire.root.clone();
    std::fs::write(
        wire.app.join("opencode.jsonc"),
        r#"{"plugin":["@cortexkit/aft-opencode"]}"#,
    )
    .unwrap();
    wire.include_open_code = true;
    // Without an installed owner program the command would refuse if it got
    // as far as deletion; the old OpenCode entry has to stop it earlier.
    let result = super::super::clean_up(&root, true, &mut wire, &Ui)
        .await
        .unwrap();
    assert_eq!(result.state, "unchanged");
    assert!(result.sentence.contains("OpenCode 1"));
    assert!(move_file(&root, &id, "entries.json").exists());
}
