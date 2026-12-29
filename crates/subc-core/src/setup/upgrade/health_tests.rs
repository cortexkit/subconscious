use super::*;
use crate::setup::runtime::{CommandResult, CommandRunner};
use serde_json::json;
use std::sync::{Arc, Mutex};

const BUDGET: Duration = Duration::from_millis(1200);

/// What the service says about the module: its health, and whether the running
/// program is the one at the destination.
#[derive(Clone)]
struct Service(Arc<Mutex<(&'static str, bool)>>, Option<&'static str>);

impl Service {
    fn says(&self, health: &'static str, new_program_runs: bool) {
        *self.0.lock().unwrap() = (health, new_program_runs);
    }
}

impl CommandRunner for Service {
    fn run(&mut self, _: &str, args: &[String]) -> Result<CommandResult, String> {
        let (health, new_program_runs) = *self.0.lock().unwrap();
        let args = args.iter().map(String::as_str).collect::<Vec<_>>();
        let answer = match args.as_slice() {
            ["--json", "module", "list"] => {
                json!({"modules": [{"module_id": "aft", "live": true, "health": health}]})
            }
            ["--json", "catalog"] => json!([{"module_id": "aft"}]),
            ["--json", "module", "status", "aft"] => {
                json!({"module": {"live": true}, "health": {"status": health, "summary": self.1}})
            }
            ["--json", "provenance", "aft"] => {
                let status = if new_program_runs {
                    "match"
                } else {
                    "mismatch"
                };
                json!({"modules": [{"module_id": "aft", "daemon_observed": {
                    "pid": 1, "running_image": {"status": status},
                }}]})
            }
            _ => panic!("unexpected command {args:?}"),
        };
        Ok(CommandResult {
            success: true,
            stdout: answer.to_string(),
            ..Default::default()
        })
    }
}

/// Updates one module that was in the state `before`, and returns what the
/// wait for its restart and the check after it say.
fn update(before: &'static str, after: &'static str, new_program_runs: bool) -> [bool; 2] {
    update_saying(before, after, new_program_runs, None).0
}

/// The same for a module with a sentence for the person, and the lines of the update.
fn update_saying(
    before: &'static str,
    after: &'static str,
    new_program_runs: bool,
    summary: Option<&'static str>,
) -> ([bool; 2], Vec<String>) {
    let root = tests::fixture_dir("upgrade-health");
    let target = tests::upgrade_target("ck-aft");
    let mut backend = tests::managed_backend(root.path(), target, &root.join("ck-aft"));
    let service = Service(Arc::new(Mutex::new((before, true))), summary);
    backend.runner = Box::new(service.clone());
    backend.note_health_before();
    service.says(after, new_program_runs);
    // A later part of the same update must not take this state for the old one.
    backend.note_health_before();
    let started = Instant::now();
    let mut lines = Vec::new();
    let waited = backend.poll_module_restart_completion(target, BUDGET, &mut |event| {
        if let ck_ui::upgrade::StageStatus::Waiting(line) = event {
            lines.push(line);
        }
    });
    if let Ok(detail) = &waited {
        let word = match after {
            "ok" => "healthy",
            _ if before == after => after,
            _ => "reports something",
        };
        assert!(detail.contains(word), "{detail}");
        // The program is new; it may only need a moment to get well.
        let settled = started.elapsed() >= BUDGET / 2;
        assert_eq!(settled, after != "ok", "{:?}", started.elapsed());
    }
    (
        [waited.is_ok(), backend.module_ready(target).unwrap()],
        lines,
    )
}

#[test]
fn a_module_that_was_degraded_before_its_update_may_be_so_after_it() {
    assert_eq!(update("degraded", "degraded", true), [true, true]);
    assert_eq!(update("degraded", "ok", true), [true, true]);
}

#[test]
fn an_update_that_makes_a_module_worse_fails() {
    assert_eq!(update("ok", "degraded", true), [false, false]);
    assert_eq!(update("degraded", "failing", true), [false, false]);
    assert_eq!(update("unknown", "degraded", true), [false, false]);
}

#[test]
fn the_old_programs_own_trouble_is_no_result_of_its_restart() {
    assert!(!update("degraded", "degraded", false)[0]);
}

/// The old version said nothing about this trouble, so it isn't in the health
/// before the update.
#[test]
fn a_module_that_runs_and_says_what_is_wrong_is_updated() {
    let summary = Some("DigitalOcean needs a new sign-in.");
    let (counts, lines) = update_saying("ok", "degraded", true, summary);
    assert_eq!(counts, [true, true]);
    assert_eq!(
        lines,
        ["Agent Foundational Toolkit is updated and runs. It says: DigitalOcean needs a new sign-in."]
    );
    // Without a new program, or with one that fails, a sentence changes nothing.
    assert_eq!(
        update_saying("ok", "degraded", false, summary),
        ([false, false], vec![])
    );
    assert_eq!(
        update_saying("ok", "failing", true, summary),
        ([false, false], vec![])
    );
}
