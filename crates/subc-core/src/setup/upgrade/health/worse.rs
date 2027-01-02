use super::{
    health_status, module_health, modules, modules_not_ready, not_ready, Fitness, ModuleHealth,
    NotReady, SystemUpgradeBackend, LOOK_AGAIN,
};
use crate::setup::{parts_off::time_to_finish_starting, presentation, PartsOff};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Instant,
};

pub(super) fn well_before(
    list: &Value,
    not_ready: &BTreeMap<String, NotReady>,
) -> BTreeSet<String> {
    modules(list, |row| {
        !switched_off(row)
            && health_status(row, row["health"].as_str()) == ModuleHealth::Healthy
            && row["module_id"]
                .as_str()
                .is_some_and(|id| !not_ready.contains_key(id))
    })
}

fn switched_off(row: &Value) -> bool {
    row["enabled"] == false
        || row["state"] == "disabled"
        || crate::machine::Held::in_list(std::slice::from_ref(row)).is_some()
}

#[derive(Default)]
pub(in crate::setup) struct ComparedHealth {
    pub well_before: Vec<String>,
    pub worse: Vec<String>,
}

impl SystemUpgradeBackend {
    pub(in crate::setup) fn worse_after_update(
        &mut self,
        waited: Option<&PartsOff>,
    ) -> Option<ComparedHealth> {
        let mut well = self.health_before.well.clone()?;
        well.retain(|id| !self.left_stopped.contains(id));
        let mut compared = ComparedHealth::default();
        if well.is_empty() || self.person_stopped() {
            return Some(compared);
        }

        let _quiet = presentation::waiting("the final health check");
        // Most runs need only a list and a catalog for all parts together.
        // Read a part's full status only when that first look finds trouble.
        let list = self.module_list()?;
        let rows = list["modules"].as_array()?;
        let catalog = self.read_catalog()?;
        let not_ready_by_id = modules_not_ready(&catalog);
        let started = Instant::now();
        for id in well {
            let Some(row) = rows.iter().find(|row| row["module_id"] == id) else {
                compared.worse.push(id.clone());
                compared.well_before.push(id);
                continue;
            };
            let health = health_status(row, row["health"].as_str());
            let fit = self
                .health_before
                .fitness(Some(&id), health, not_ready_by_id.get(&id));
            if switched_off(row) {
                continue;
            }
            let worse = if fit == Fitness::Fit {
                Some(false)
            } else {
                let already_waited = waited.is_some_and(|off| off.contains(&id));
                self.part_is_worse(&id, row, fit, started, already_waited)
            };
            if let Some(worse) = worse {
                if worse {
                    compared.worse.push(id.clone());
                }
                compared.well_before.push(id);
            }
        }
        Some(compared)
    }

    /// `None` means the part was switched off while we were checking it.
    fn part_is_worse(
        &mut self,
        id: &str,
        first: &Value,
        first_fit: Fitness,
        started: Instant,
        already_waited: bool,
    ) -> Option<bool> {
        let _waiting = presentation::waiting(super::super::super::comeback::part_name(id));
        let target = self
            .targets
            .values()
            .map(|item| item.target)
            .find(|target| target.module_id() == Some(id));
        let mut latest = None;
        loop {
            if let Ok(Some(status)) = self.status_of(id) {
                latest = Some(status);
            }
            let (row, fit) = if let Some(status) = latest.as_ref() {
                let fit = target
                    .and_then(|target| self.fitness_with_status(target, Some(status)).ok())
                    .unwrap_or_else(|| {
                        self.health_before.fitness(
                            Some(id),
                            module_health(Some(status)),
                            not_ready(Some(status)).as_ref(),
                        )
                    });
                (&status["module"], fit)
            } else {
                (first, first_fit)
            };
            if switched_off(row) {
                return None;
            }
            if fit == Fitness::Fit {
                return Some(false);
            }
            let patience = if fit == Fitness::NotReady {
                Some(self.health_before.settle)
            } else {
                time_to_finish_starting(row, self.health_before.patience).or_else(|| {
                    // Every part starts again with the service, also one that got no
                    // new version, and some then wait for the vault. The service asks
                    // each one only every half minute, so its last answer can be old.
                    // A part with a new version has had this time already.
                    (row["live"] == true && !self.health_before.reports.contains(id))
                        .then_some(self.health_before.report_stays)
                })
            };
            // A failed update may have waited for this part already. Read its
            // present status, but don't give it a second start budget.
            if already_waited || patience.is_none_or(|limit| started.elapsed() >= limit) {
                return Some(true);
            }
            std::thread::sleep(LOOK_AGAIN);
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::setup::{
        runtime::{CommandResult, CommandRunner},
        update_run::{Begin, Recorder, UpdateRun},
        upgrade::tests as fixture,
        upgrade_chrome::Refreshed,
        upgrade_preview::sample::preview,
        UpgradeExecutionReport, UpgradePlan,
    };
    use serde_json::json;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct Answers {
        list: Value,
        catalog: Value,
        status: BTreeMap<String, Vec<Value>>,
        commands: Vec<String>,
    }

    #[derive(Clone, Default)]
    struct Service(Arc<Mutex<Answers>>);

    impl CommandRunner for Service {
        fn run(&mut self, _: &str, args: &[String]) -> Result<CommandResult, String> {
            let mut replies = self.0.lock().unwrap();
            replies.commands.push(args.join(" "));
            let args = args.iter().map(String::as_str).collect::<Vec<_>>();
            let answer = match args.as_slice() {
                ["--json", "module", "list"] => replies.list.clone(),
                ["--json", "catalog"] => replies.catalog.clone(),
                ["--json", "module", "status", id] => {
                    let statuses = replies
                        .status
                        .get_mut(*id)
                        .expect("unexpected status check");
                    if statuses.len() > 1 {
                        statuses.remove(0)
                    } else {
                        statuses[0].clone()
                    }
                }
                _ => panic!("unexpected command: {args:?}"),
            };
            Ok(CommandResult {
                success: true,
                stdout: answer.to_string(),
                ..Default::default()
            })
        }
    }

    fn row(id: &str, health: &str) -> Value {
        json!({"module_id": id, "live": true, "enabled": true, "state": "running", "health": health})
    }

    fn status(row: Value) -> Value {
        json!({"health": {"status": row["health"]}, "module": row})
    }

    #[test]
    fn upgrade_worse_is_relative_to_one_known_baseline_and_excludes_intended_stops() {
        let root = fixture::fixture_dir("upgrade-worse");
        let mut backend = fixture::managed_backend(
            root.path(),
            fixture::upgrade_target("ck-aft"),
            &root.join("ck-aft"),
        );
        backend.health_before.report_stays = std::time::Duration::ZERO;
        let service = Service::default();
        backend.runner = Box::new(service.clone());
        {
            let mut answers = service.0.lock().unwrap();
            answers.list = json!({"modules": [row("broca", "ok"), row("aft", "ok"), row("kept-off", "ok"), row("old-trouble", "degraded"), row("unknown-before", "unknown"), row("not-ready-before", "ok"), row("still-well", "ok")]});
            answers.catalog = json!([{"module_id": "not-ready-before", "ready": false, "not_ready":{"reason":"missing_capability"}}]);
        }
        backend.note_health_before();
        {
            let mut answers = service.0.lock().unwrap();
            let mut aft = row("aft", "ok");
            aft["enabled"] = json!(false);
            aft["live"] = json!(false);
            answers.list = json!({"modules": [row("broca", "degraded"), aft, row("old-trouble", "failing"), row("unknown-before", "failing"), row("not-ready-before", "failing"), row("still-well", "ok")]});
            answers.catalog = json!([]);
            answers
                .status
                .insert("broca".into(), vec![status(row("broca", "degraded"))]);
            answers.commands.clear();
        }
        backend.left_stopped.insert("kept-off".into());
        backend.note_health_before();
        let Begin::Started(run) = UpdateRun::begin(root.path()).unwrap() else {
            panic!("expected a new run")
        };
        let plan = UpgradePlan {
            operations: Vec::new(),
            outcomes: Vec::new(),
        };
        run.start(None, None);
        let mut preview = preview();
        preview.parts.clear();
        let mut recorder = Recorder::new(run.clone(), &plan, &preview);
        let mut chrome = Refreshed::default();
        chrome.changed = true;
        recorder.chrome_refreshed(&chrome);
        recorder.finish(
            &Ok(UpgradeExecutionReport::default()),
            &mut backend,
            None,
            None,
        );
        let record =
            std::fs::read_to_string(subc_daemon::update_runs::file(root.path(), run.id())).unwrap();
        let end: Value = serde_json::from_str(record.lines().last().unwrap()).unwrap();
        assert_eq!(end["upgrade"]["worse"], json!(["broca"]));
        assert_eq!(
            end["upgrade"]["well_before"],
            json!(["broca", "still-well"])
        );
        assert_eq!(
            service.0.lock().unwrap().commands,
            [
                "--json module list",
                "--json catalog",
                "--json module status broca"
            ]
        );
    }

    /// Model Catalog got no new version, but the service had restarted, and it waited
    /// for the vault a moment longer than the update took. Another computer then read
    /// that it needs attention.
    #[test]
    fn upgrade_worse_gives_a_restarted_part_time_for_its_next_report() {
        let root = fixture::fixture_dir("upgrade-worse-report");
        let target = fixture::upgrade_target("ck-aft");
        let mut backend = fixture::managed_backend(root.path(), target, &root.join("ck-aft"));
        let service = Service::default();
        backend.runner = Box::new(service.clone());
        {
            let mut answers = service.0.lock().unwrap();
            answers.list = json!({"modules": [row("fusiform", "ok")]});
            answers.catalog = json!([]);
        }
        backend.note_health_before();
        {
            let mut answers = service.0.lock().unwrap();
            let waits = row("fusiform", "degraded");
            answers.list = json!({"modules": [waits]});
            answers.status.insert(
                "fusiform".into(),
                vec![
                    status(waits.clone()),
                    status(waits),
                    status(row("fusiform", "ok")),
                ],
            );
        }
        let compared = backend.worse_after_update(None).unwrap();
        assert!(compared.worse.is_empty(), "{:?}", compared.worse);
        assert_eq!(compared.well_before, ["fusiform"]);

        // It had its time when its own new version came.
        backend.health_before.reports.insert("fusiform".into());
        let stays = status(row("fusiform", "degraded"));
        service
            .0
            .lock()
            .unwrap()
            .status
            .insert("fusiform".into(), vec![stays]);
        assert_eq!(
            backend.worse_after_update(None).unwrap().worse,
            ["fusiform"]
        );
    }

    #[test]
    fn upgrade_worse_waits_for_a_start_and_omits_an_unreadable_baseline() {
        let root = fixture::fixture_dir("upgrade-worse-start");
        let target = fixture::upgrade_target("ck-aft");
        let mut backend = fixture::managed_backend(root.path(), target, &root.join("ck-aft"));
        let service = Service::default();
        backend.runner = Box::new(service.clone());
        backend.note_health_before();
        assert!(backend.worse_after_update(None).is_none());

        let mut backend = fixture::managed_backend(root.path(), target, &root.join("ck-aft"));
        backend.runner = Box::new(service.clone());
        {
            let mut answers = service.0.lock().unwrap();
            answers.list = json!({"modules": [row("aft", "ok")]});
            answers.catalog = json!([]);
        }
        backend.note_health_before();
        {
            let mut answers = service.0.lock().unwrap();
            let mut starting = row("aft", "unknown");
            starting["state"] = json!("starting");
            starting["live"] = json!(false);
            answers.list = json!({"modules": [starting]});
            answers.status.insert(
                "aft".into(),
                vec![status(starting), status(row("aft", "ok"))],
            );
            answers.commands.clear();
        }
        assert!(backend.worse_after_update(None).unwrap().worse.is_empty());
        assert_eq!(
            service.0.lock().unwrap().commands,
            [
                "--json module list",
                "--json catalog",
                "--json module status aft",
                "--json module status aft"
            ]
        );

        let already_waited = PartsOff::new(BTreeMap::from([("aft".into(), true)])).unwrap();
        let starting = service.0.lock().unwrap().list["modules"][0].clone();
        service.0.lock().unwrap().status.insert(
            "aft".into(),
            vec![status(starting), status(row("aft", "ok"))],
        );
        assert_eq!(
            backend
                .worse_after_update(Some(&already_waited))
                .unwrap()
                .worse,
            ["aft"]
        );
    }
}
