use std::{fs, future::pending, time::Duration};

use serde_json::{json, Value};

use super::*;
use crate::setup::own_apps::{journal::Locked, machine};

struct Parts {
    root: PathBuf,
    oc: PathBuf,
    pi: PathBuf,
    calls: Vec<String>,
    moved: bool,
    checked: bool,
    given_up: bool,
    switched: bool,
    fail_proof: bool,
}

impl OwnAppsParts for Parts {
    async fn call(
        &mut self,
        module: &str,
        method: &str,
        params: Value,
        _: Duration,
    ) -> Result<Value, Refusal> {
        self.calls.push(method.into());
        match method {
            "personal.apps" => {
                assert_eq!(module, "thalamus-harness");
                assert_eq!(params, json!({}));
                let apps: Vec<_> = [(App::OpenCode, &self.oc, "plugins"), (App::Pi, &self.pi, "packages")].into_iter().map(|(app, file, key)| {
                    json!({"harness": app.wire(), "version": "1.12.0", "config_dir": file.parent(), "supported": true, "entry": {"file": file, "key": key, "value": self.root.join("thalamus-harness/personal/app").join(app.wire())}, "running": []})
                }).collect();
                Ok(json!({"apps": apps}))
            }
            "personal.ensure_profile" => Ok(json!({"profile_id": params["harness"]})),
            "personal.check_app" if params["profile_id"] == "pi" && self.fail_proof => Ok(
                json!({"ok": false, "reason":"not_loaded", "message":"Pi didn't load the new plugin."}),
            ),
            "personal.check_app" => Ok(json!({"ok": true, "version": "1.12.0"})),
            method => {
                assert_eq!(module, "magic-context");
                let state = match method {
                    "app_move.start" => {
                        assert_eq!(params["apps"], json!(["opencode2", "pi"]));
                        self.moved = true;
                        "running"
                    }
                    "app_move.status" => {
                        assert!(self.moved);
                        if self.switched {
                            "switched"
                        } else {
                            "ready"
                        }
                    }
                    "app_move.look_again" => {
                        assert!(self.moved);
                        self.checked = true;
                        "running"
                    }
                    "app_move.give_up" => {
                        assert!(!self.switched);
                        self.given_up = true;
                        "given_up"
                    }
                    "app_move.switched" => {
                        assert!(self.checked);
                        self.switched = true;
                        "switched"
                    }
                    _ => panic!("unexpected method {method}"),
                };
                Ok(
                    json!({"move": {"move_id":params["move_id"], "state":state, "checked_at_ms": self.checked.then_some(123)}}),
                )
            }
        }
    }
}

impl SettingsParts for Parts {
    async fn settings(&mut self, plan: SettingsPlan<'_>) -> Result<Option<Approved>, Failure> {
        assert_eq!(
            plan.profiles,
            &[(App::OpenCode, "opencode2".into()), (App::Pi, "pi".into())]
        );
        assert!(plan.moves_data);
        assert!(!plan.old_plugin_stays);
        self.calls.push("apply settings".into());
        Ok(Some(Approved {
            generation: 1,
            files: Vec::new(),
        }))
    }

    async fn undo_unapproved_settings(&mut self, _: &str) -> Result<(), Refusal> {
        self.calls.push("undo unapproved settings".into());
        Ok(())
    }
}

struct Ui;

impl Interaction for Ui {
    fn terminal(&self) -> bool {
        false
    }
    async fn choose(
        &mut self,
        _: &[Claim],
        _: Option<Search>,
        _: Survey,
    ) -> Result<Search, Refusal> {
        Ok(Search::SmallModel)
    }
    fn waiting(&mut self, _: &[Waiting]) {
        panic!("the apps are closed");
    }
    fn progress(&mut self, _: &Movement) {}
    fn changed(&mut self, _: &Path) {
        panic!("the files were never changed by the person");
    }
}

#[tokio::test(start_paused = true)]
async fn both_entries_and_records_are_restored_if_the_second_app_fails_proof() {
    for fail_proof in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        crate::setup::file_modes::make_owned_directory_private(root).unwrap();
        let oc = root.join("opencode.jsonc");
        let pi = root.join("settings.json");
        let old_oc = b"{\r\n\"plugins\": [\"@cortexkit/opencode-magic-context@0.80.0\"]\r\n}\r\n";
        let old_pi = b"{\"packages\":[\"npm:@cortexkit/pi-magic-context\"]}\n";
        fs::write(&oc, old_oc).unwrap();
        fs::write(&pi, old_pi).unwrap();
        let mut parts = Parts {
            root: root.into(),
            oc: oc.clone(),
            pi: pi.clone(),
            calls: Vec::new(),
            moved: false,
            checked: false,
            given_up: false,
            switched: false,
            fail_proof,
        };
        let mut lock = Locked::acquire(root).ok().unwrap();
        let mut driver = Driver {
            root,
            manifest: &root.join("manifest.json"),
            parts: &mut parts,
            ui: &mut Ui,
            search: None,
            wait_minutes: 10,
            lease: None,
            approved: None,
        };
        let result = machine::run(
            &mut lock,
            vec![App::OpenCode, App::Pi],
            &mut driver,
            pending(),
            || {},
        )
        .await;
        if fail_proof {
            assert!(
                matches!(result, machine::Outcome::RolledBack(Some(error)) if error.code == "not_loaded")
            );
            assert_eq!(fs::read(&oc).unwrap(), old_oc);
            assert_eq!(fs::read(&pi).unwrap(), old_pi);
            assert!(record::marker(root, App::OpenCode).unwrap().is_none());
            assert!(record::marker(root, App::Pi).unwrap().is_none());
            assert!(parts.given_up);
            assert!(!parts.switched);
            assert_eq!(
                &parts.calls[parts.calls.len() - 3..],
                [
                    "personal.check_app",
                    "undo unapproved settings",
                    "app_move.give_up"
                ]
            );
        } else {
            assert!(matches!(result, machine::Outcome::Completed), "{result:?}");
            assert_ne!(fs::read(&oc).unwrap(), old_oc);
            assert_ne!(fs::read(&pi).unwrap(), old_pi);
            assert!(record::marker(root, App::OpenCode).unwrap() == Some(Marker::NewPlugin));
            assert!(record::marker(root, App::Pi).unwrap() == Some(Marker::NewPlugin));
            assert!(!parts.given_up);
            assert!(parts.switched);
        }
    }
}
