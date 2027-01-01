//! What an update says about the person's own OpenCode and Pi, which go on with
//! the old plugin until they start again.

use super::{
    upgrade_run::lines,
    upgrade_undo::{command, release, undoable_installation},
    *,
};
use common::kit::ShortRoot;
use std::sync::Mutex;
use subc_daemon::update_runs;
use subc_transport::connection_file::{write_atomic_with_local_endpoint, LocalEndpoint};
use tokio::net::{UnixListener, UnixStream};

const OPENCODE: &str = "OpenCode is still open. Start it again to use the new version.";
const PI: &str = "Pi is still open. Start it again to use the new version.";

#[derive(Clone, Copy, PartialEq)]
enum Answer {
    Open,
    Refusal,
    Silence,
}

/// An installation with the part for the person's own apps, and a stand-in for
/// its service that knows only that part.
struct Rig {
    fixture: UpgradeFixture,
    root: PathBuf,
    answer: Arc<Mutex<Answer>>,
    /// How often the part was asked.
    asked: Arc<Mutex<usize>>,
    _socket: ShortRoot,
}

impl Rig {
    async fn new() -> Self {
        let (fixture, root) = undoable_installation();
        let old = list("0.1.0", false);
        let setup = command(&fixture, &old, &["setup", "thalamus"])
            .output()
            .unwrap();
        assert_exit(&setup, 0);
        let folder = ShortRoot::create_short_socket_root();
        let path = folder.join("o");
        let listener = UnixListener::bind(&path).unwrap();
        let info = subc_transport::read_for_client(&fixture.connection_file).unwrap();
        let endpoint = LocalEndpoint::Unix { path };
        write_atomic_with_local_endpoint(&fixture.connection_file, &info, Some(&endpoint)).unwrap();
        let answer = Arc::new(Mutex::new(Answer::Open));
        let asked = Arc::new(Mutex::new(0));
        let apps = apps(&fixture, &root);
        tokio::spawn({
            let (answer, asked) = (answer.clone(), asked.clone());
            async move {
                while let Ok((stream, _)) = listener.accept().await {
                    let state = (answer.clone(), asked.clone());
                    tokio::spawn(serve(stream, info.clone(), apps.clone(), state));
                }
            }
        });
        Self {
            fixture,
            root,
            answer,
            asked,
            _socket: folder,
        }
    }

    /// The files that `ck connect` leaves.
    fn connect_apps(&self) {
        for row in apps(&self.fixture, &self.root)["apps"].as_array().unwrap() {
            let entry = &row["entry"];
            let file = Path::new(entry["file"].as_str().unwrap());
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            let settings = json!({entry["key"].as_str().unwrap(): [entry["value"]]});
            fs::write(file, settings.to_string()).unwrap();
            let app = row["harness"].as_str().unwrap();
            let folder = self.root.join("setup/own-apps");
            fs::create_dir_all(&folder).unwrap();
            let note = json!({"schema": "ck.own-app/v1", "app": app, "state": "new_plugin",
                "parts": [], "config_dirs": [], "since_ms": 1, "move_id": "earlier"});
            fs::write(folder.join(format!("{app}.json")), note.to_string()).unwrap();
        }
    }

    /// Update to `index`, and return the output, how often the part was asked,
    /// and the lines and the log of the run.
    fn update(&self, index: &SignedIndex, flags: &[&str]) -> (Output, usize, Vec<Value>, String) {
        *self.asked.lock().unwrap() = 0;
        let args = [flags, &["upgrade", "--no-backup"]].concat();
        let output = command(&self.fixture, index, &args)
            .env("XDG_STATE_HOME", self.fixture.home.join("state"))
            .output()
            .unwrap();
        assert_exit(&output, 0);
        let run = update_runs::newest(&self.root).unwrap().unwrap().run;
        let said = lines(&fs::read(update_runs::file(&self.root, &run.run_id)).unwrap());
        assert_eq!(said.last().unwrap()["upgrade"]["result"], "updated");
        let log = fs::read_to_string(said[0]["log_path"].as_str().unwrap()).unwrap();
        let asked = *self.asked.lock().unwrap();
        (output, asked, said, log)
    }
}

/// A release list with this version of the part. `other` also has an update of
/// CortexKit's own programs.
fn list(version: &'static str, other: bool) -> SignedIndex {
    serve_signed_index(move |base| {
        let (mut index, mut archives) = release(base, other, true);
        let program = format!("#!/bin/sh\necho 'ck-thalamus-harness {version}'\n");
        let archive = stored_zip(&[("ck-thalamus-harness", program.as_bytes())]);
        index["components"]["thalamus"] = index_component(
            &format!("v{version}"),
            Some(version),
            &host_target(),
            [(
                "ck-thalamus-harness",
                fixture_asset(
                    format!("{base}/apps.zip"),
                    sha256_hex(&archive),
                    archive.len() as u64,
                    Some(version),
                ),
            )],
        );
        archives.insert("/apps.zip".into(), archive);
        (index, archives)
    })
}

/// A window of Pi, and OpenCode in the background.
fn apps(fixture: &UpgradeFixture, root: &Path) -> Value {
    let row = |app: &str, file: &str, key: &str, running: Value| {
        let folder = fixture.home.join(app);
        json!({
            "harness": app, "version": "1.0", "supported": true, "config_dir": folder,
            "entry": {"file": folder.join(file), "key": key,
                "value": root.join("thalamus-harness/personal/app").join(app)},
            "running": [running],
        })
    };
    json!({"apps": [
        row("opencode2", "opencode.jsonc", "plugins", json!({
            "pid": 7, "kind": "service", "busy": false,
            "stop": ["/bin/false"], "start": ["/bin/false"],
        })),
        row("pi", "settings.json", "packages", json!({"pid": 8, "kind": "window"})),
    ]})
}

async fn serve(
    mut stream: UnixStream,
    info: ConnectionInfo,
    apps: Value,
    (answer, asked): (Arc<Mutex<Answer>>, Arc<Mutex<usize>>),
) {
    let greeting = subc_transport::authenticate_server(
        &mut stream,
        &info.key,
        &info.daemon_id,
        &info.daemon_ver,
        Duration::from_secs(5),
    );
    if greeting.await.is_err() {
        return;
    }
    while let Ok(Some(request)) = read_frame(&mut stream).await {
        if request.header.ty != FrameType::Request {
            continue;
        }
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        let (kind, reply) = if body["op"] == "route.open" {
            assert_eq!(body["target"]["module_id"], "thalamus-harness", "{body}");
            let open = json!({"op": "route.open", "route_channel": 42, "route_epoch": 7});
            (FrameType::Response, open)
        } else if request.header.channel == 42 {
            assert_eq!(body["method"], "personal.apps");
            *asked.lock().unwrap() += 1;
            let answer = *answer.lock().unwrap();
            match answer {
                Answer::Open => (FrameType::Response, json!({"result": apps})),
                Answer::Refusal => (
                    FrameType::Error,
                    json!({"code": "unknown_method", "message": "not known here"}),
                ),
                Answer::Silence => continue,
            }
        } else {
            let unknown = json!({"code": "unknown_control_op", "message": "not supported"});
            (FrameType::Error, unknown)
        };
        let reply = Frame::build_with_version(
            request.header.ver,
            kind,
            request.header.flags,
            request.header.channel,
            request.header.epoch,
            request.header.corr,
            serde_json::to_vec(&reply).unwrap(),
        )
        .unwrap();
        if write_frame(&mut stream, &reply).await.is_err() || stream.flush().await.is_err() {
            return;
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_update_asks_which_apps_are_open_only_if_it_replaced_their_part() {
    let rig = Rig::new().await;
    // Nobody has connected an app, so there is nothing to ask about.
    let (output, asked, ..) = rig.update(&list("0.1.1", false), &[]);
    assert_eq!(asked, 0, "{output:?}");
    assert!(!text(&output.stdout).contains("still open"), "{output:?}");
    // The apps' part stays at its version.
    rig.connect_apps();
    let (output, asked, ..) = rig.update(&list("0.1.1", true), &[]);
    assert_eq!(asked, 0, "{output:?}");
    assert!(!text(&output.stdout).contains("still open"), "{output:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_update_names_the_connected_apps_that_are_open() {
    let rig = Rig::new().await;
    rig.connect_apps();
    let notices = |said: &[Value]| {
        let texts = said.iter().filter(|line| line["type"] == "notice");
        let texts = texts.map(|line| line["text"].as_str().unwrap().to_owned());
        texts
            .filter(|text| text.contains("still open"))
            .collect::<Vec<_>>()
    };
    let (output, asked, said, _) = rig.update(&list("0.1.1", false), &[]);
    assert_eq!(asked, 1);
    let stdout = text(&output.stdout);
    assert!(stdout.ends_with(&format!("{OPENCODE}\n{PI}\n")), "{stdout}");
    assert_eq!(notices(&said), [OPENCODE, PI]);

    // For a program, the sentences are beside the answer, as every other note.
    let (output, _, said, _) = rig.update(&list("0.1.2", false), &["--json"]);
    let answer: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(!answer.to_string().contains("still open"), "{answer}");
    let stderr = text(&output.stderr);
    assert!(stderr.contains(&format!("{OPENCODE}\n{PI}\n")), "{stderr}");
    assert_eq!(notices(&said), [OPENCODE, PI]);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_update_ends_as_ever_when_nobody_can_say_which_apps_are_open() {
    let rig = Rig::new().await;
    rig.connect_apps();
    for (answer, version, reason) in [
        (Answer::Refusal, "0.1.1", "unknown_method"),
        (Answer::Silence, "0.1.2", "no answer within 5 seconds"),
    ] {
        *rig.answer.lock().unwrap() = answer;
        let (output, asked, _, log) = rig.update(&list(version, false), &[]);
        assert_eq!(asked, 1, "{reason}");
        assert!(text(&output.stdout).ends_with("Done.\n"), "{output:?}");
        assert!(output.stderr.is_empty(), "{output:?}");
        assert!(log.contains(reason), "{log}");
    }
}
