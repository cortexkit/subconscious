use std::{cell::RefCell, fs, future::pending};

use serde_json::{json, Value};

use super::*;
use crate::setup::own_apps::{entries::Parts as OldParts, record::Claim};

/// How the stand-in for Third-Party Harnesses answers a request for the open apps.
enum Part {
    Says(Value),
    Refuses(&'static str),
    Silent,
    /// It is still starting for longer than anybody waits for a sentence.
    NeverReady,
}

struct Wire<'a> {
    part: &'a Part,
    asked: &'a RefCell<usize>,
}

impl Transport for Wire<'_> {
    async fn module(
        &mut self,
        module: &str,
        method: &str,
        _: Value,
        _: Duration,
    ) -> Result<Value, WireFailure> {
        assert_eq!((module, method), ("thalamus-harness", "personal.apps"));
        *self.asked.borrow_mut() += 1;
        match self.part {
            Part::Says(reply) => Ok(reply.clone()),
            Part::Refuses(code) => Err(WireFailure::Refused((*code).into())),
            Part::Silent => pending().await,
            Part::NeverReady => {
                time::sleep(Duration::from_secs(30)).await;
                Err(WireFailure::Refused("module_warming".into()))
            }
        }
    }

    async fn control(&mut self, _: Value, _: Duration) -> Result<Value, WireFailure> {
        Err(WireFailure::Refused("unknown_control_op".into()))
    }

    async fn restart(&mut self, module: &str) -> Result<(), WireFailure> {
        panic!("a look must not restart {module}")
    }
}

struct Home(tempfile::TempDir);

impl Home {
    fn new() -> Self {
        Self(tempfile::tempdir().unwrap())
    }

    fn plugin(&self, app: App) -> String {
        let folder = self.0.path().join("thalamus-harness/personal/app");
        folder.join(app.wire()).to_str().unwrap().into()
    }

    fn settings(&self, app: App) -> std::path::PathBuf {
        self.0.path().join(app.wire()).join(match app {
            App::OpenCode => "opencode.jsonc",
            App::Pi => "settings.json",
        })
    }

    fn connect(&self, app: App) {
        let settings = self.settings(app);
        let folder = settings.parent().unwrap();
        fs::create_dir_all(folder).unwrap();
        let key = self.row(app, json!([]))["entry"]["key"].clone();
        let entries = json!({key.as_str().unwrap(): [self.plugin(app)]});
        fs::write(&settings, entries.to_string()).unwrap();
        let claim = Claim {
            app,
            config_dir: folder.into(),
            parts: OldParts::default(),
        };
        record::publish(self.0.path(), "move", &[claim], Marker::NewPlugin).unwrap();
    }

    fn row(&self, app: App, running: Value) -> Value {
        let settings = self.settings(app);
        let key = match app {
            App::OpenCode => "plugins",
            App::Pi => "packages",
        };
        json!({
            "harness": app.wire(), "version": "1.0", "supported": true,
            "config_dir": settings.parent().unwrap(),
            "entry": {"file": settings, "key": key, "value": self.plugin(app)},
            "running": running,
        })
    }

    /// The sentences, how often the part was asked, and what the log got.
    async fn look(&self, plugin: NextPlugin, part: Part) -> (Vec<String>, usize, Option<String>) {
        let (asked, mut logged) = (RefCell::new(0), None);
        let wire = Wire {
            part: &part,
            asked: &asked,
        };
        let connect = async { Ok(wire) };
        let said = still_open(self.0.path(), false, plugin, connect, |line| {
            logged = Some(line.to_owned());
        })
        .await;
        let asked = *asked.borrow();
        (said, asked, logged)
    }
}

const PI: &str = "Pi is still open. Start it again to use the new version.";

#[tokio::test]
async fn an_open_app_is_named_once_whatever_runs() {
    let home = Home::new();
    home.connect(App::OpenCode);
    home.connect(App::Pi);
    let service = json!([{
        "pid": 7, "kind": "service", "busy": false,
        "stop": ["/bin/opencode", "service", "stop"],
        "start": ["/bin/opencode", "service", "start"],
    }]);
    let windows = json!([{"pid": 1, "kind": "window"}, {"pid": 2, "kind": "server"}]);
    let apps = json!({"apps": [
        home.row(App::Pi, windows),
        {"harness": "another", "version": "1", "supported": true, "config_dir": "/a",
            "entry": {"file": "/a/b", "key": "c", "value": "d"}, "running": [{"kind": "window"}]},
        home.row(App::OpenCode, service),
    ]});
    let (said, asked, logged) = home.look(NextPlugin::New, Part::Says(apps.clone())).await;
    let opencode = "OpenCode is still open. Start it again to use the new version.";
    assert_eq!(said, [PI, opencode]);
    assert_eq!((asked, logged), (1, None));

    let (said, ..) = home.look(NextPlugin::Earlier, Part::Says(apps)).await;
    assert_eq!(
        said,
        [
            "Pi is still open. Start it again to use the version that is back.",
            "OpenCode is still open. Start it again to use the version that is back.",
        ]
    );
}

#[tokio::test]
async fn nobody_is_asked_when_no_app_is_connected() {
    let home = Home::new();
    let look = still_open(
        home.0.path(),
        false,
        NextPlugin::New,
        async { panic!("there is nothing to connect for") as Result<Wire<'_>, WireFailure> },
        |line| panic!("nothing went wrong: {line}"),
    );
    assert_eq!(look.await, Vec::<String>::new());
}

#[tokio::test]
async fn an_app_without_the_plugin_or_without_a_window_is_not_named() {
    let home = Home::new();
    home.connect(App::Pi);
    let open = || json!([{"kind": "window"}]);
    // OpenCode was never connected, and Pi is closed.
    let apps = json!({"apps": [home.row(App::OpenCode, open()), home.row(App::Pi, json!([]))]});
    let (said, asked, _) = home.look(NextPlugin::New, Part::Says(apps)).await;
    assert_eq!((said, asked), (Vec::new(), 1));
    // The part can't see whether Pi is open.
    let apps = json!({"apps": [home.row(App::Pi, Value::Null)]});
    let (said, ..) = home.look(NextPlugin::New, Part::Says(apps)).await;
    assert_eq!(said, Vec::<String>::new());
    // The person took the plugin out again without `ck disconnect`.
    fs::write(home.settings(App::Pi), r#"{"packages":[]}"#).unwrap();
    let apps = json!({"apps": [home.row(App::Pi, open())]});
    let (said, ..) = home.look(NextPlugin::New, Part::Says(apps)).await;
    assert_eq!(said, Vec::<String>::new());
}

#[tokio::test(start_paused = true)]
async fn an_answer_that_does_not_help_is_logged_and_never_waited_for() {
    let home = Home::new();
    home.connect(App::Pi);
    let refused = json!({"error": {"code": "unknown_method", "message": "no"}});
    for (part, reason, waits) in [
        (Part::Refuses("module_not_running"), "module_not_running", 0),
        (Part::Says(refused), "unknown_method", 0),
        (Part::Says(json!({"apps": 3})), "unreadable_reply", 0),
        (Part::Silent, "no answer within 5 seconds", 5),
        (Part::NeverReady, "no answer within 5 seconds", 5),
    ] {
        let began = time::Instant::now();
        let (said, asked, logged) = home.look(NextPlugin::New, part).await;
        assert_eq!((said, asked), (Vec::new(), 1), "{reason}");
        assert!(logged.unwrap().ends_with(reason), "{reason}");
        assert_eq!(began.elapsed().as_secs(), waits, "{reason}");
    }
}
