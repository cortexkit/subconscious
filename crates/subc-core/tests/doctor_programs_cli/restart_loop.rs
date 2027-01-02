#[path = "../common/mod.rs"]
mod common;

use super::{document, fs, json, Rig, Tty, Value, RISKY_FIX_PROMPT};
use common::kit::Kit;

const MODULE: &str = "doctor-fixture";
const MAX_RESTARTS: u32 = 2;
const LIST: &[&str] = &["--json", "module", "list"];

#[test]
fn doctor_fix_restores_a_module_in_crash_backoff() {
    repair(Start::Backoff);
}

#[test]
fn doctor_fix_restores_a_module_with_a_spent_crash_budget() {
    repair(Start::BudgetSpent);
}

#[test]
fn doctor_fix_leaves_an_operator_stopped_module_off() {
    repair(Start::OperatorStopped);
}

#[derive(Clone, Copy)]
enum Start {
    Backoff,
    BudgetSpent,
    OperatorStopped,
}

fn repair(start: Start) {
    let mut rig = Rig::new();
    let program = rig.program(
        MODULE,
        json!({
            "repair_damage": true,
            "risky": true,
            "needs_stop": true,
            "clean_after_fix": true,
            "fix_progress": true,
            "wait_stage": "fix",
        }),
    );
    let damage = rig.stage(&program, "damaged");
    fs::write(&damage, "damaged").unwrap();

    // Keep an ordinary retry well outside the test's wait limits. The spent
    // budget case uses short retries so we can observe the real crashes.
    let backoff_ms = match start {
        Start::BudgetSpent => 50,
        Start::Backoff | Start::OperatorStopped => 120_000,
    };
    let entry = json!({
        "program": program,
        "enabled": true,
        "health": {"cadence_ms": 100},
        "restart": {
            "backoff_ms": backoff_ms,
            "max_backoff_ms": backoff_ms,
            "max_restarts": MAX_RESTARTS,
            "window_secs": 600,
        },
        "env": {"XDG_DATA_HOME": rig.root.join("data")},
    });
    let kit = Kit::boot("doctor-restart-loop", &[(MODULE, entry)]);
    kit.assert_answering();
    let crashing_state = match start {
        Start::BudgetSpent => "failed",
        Start::Backoff | Start::OperatorStopped => "restarting",
    };
    let crashing = wait_module(&kit, crashing_state, |row| row["state"] == crashing_state);
    assert_eq!(crashing["enabled"], true, "{crashing}");
    assert_eq!(crashing["live"], false, "{crashing}");
    assert_eq!(crashing["last_exit_code"], 42, "{crashing}");
    if matches!(start, Start::BudgetSpent) {
        assert_eq!(crashing["max_restarts"], MAX_RESTARTS, "{crashing}");
        assert_eq!(crashing["restart_count"], MAX_RESTARTS, "{crashing}");
    }
    let should_restart = !matches!(start, Start::OperatorStopped);
    if !should_restart {
        let stop = kit.ck(&["--json", "module", "stop", MODULE]);
        assert!(stop.status.success(), "{stop:?}");
        wait_module(&kit, "operator stop", stopped);
    }

    let report = rig.root.join("doctor-report.json");
    let mut command = rig.command(&["doctor", "--fix", "--report"]);
    common::kit::isolate_client(&mut command, &kit.client_root());
    // Doctor refuses connection overrides for fixes. Use ordinary discovery
    // with the private daemon's runtime and config, and no real home or temp.
    command
        .env("XDG_RUNTIME_DIR", kit.connection().parent().unwrap())
        .env("XDG_CONFIG_HOME", kit.root().join("daemon/config"))
        .env("APPDATA", kit.root().join("daemon/config"))
        .arg(&report);
    let mut tty = Tty::start(&command);
    tty.expect(RISKY_FIX_PROMPT, 1);
    assert!(tty
        .read_terminal()
        .contains("CortexKit stops this part for the fix and starts it again afterwards."));
    let before = module_row(&kit);
    assert_eq!(
        before["state"],
        if should_restart {
            crashing_state
        } else {
            "disabled"
        }
    );
    let generation = before["spawn_generation"].as_u64().unwrap();
    tty.send("yes\n");
    tty.expect("Checking the fixture. 3 of 5", 1);

    // The fix is inside the module program but has not written to its state
    // yet. In backoff there is already no serving process, so also check that
    // doctor disabled the supervisor's pending retry before running the fix.
    let during = module_row(&kit);
    assert!(stopped(&during), "fix ran without a stop: {during}");
    assert_eq!(during["spawn_generation"], generation, "{during}");
    assert!(damage.exists(), "repair ran before the stop was observed");
    fs::write(rig.stage(&program, "fix.release"), "").unwrap();

    let (stdout, _) = tty.finish(1);
    assert!(
        !damage.exists(),
        "the fix didn't remove the cause of the crash"
    );
    assert!(rig.stage(&program, "recheck.finished").exists(), "{stdout}");
    check_result(&document(&report), &stdout, should_restart);
    if should_restart {
        let after = wait_module(&kit, "registered and healthy after repair", |row| {
            row["state"] == "running" && row["live"] == true && row["health"] == "ok"
        });
        assert_eq!(after["protocol"], "subc", "{after}");
        assert_eq!(after["enabled"], true, "{after}");
        assert_eq!(after["restart_count"], 0, "{after}");
        assert_eq!(after["spawn_generation"], generation + 1, "{after}");
    } else {
        let after = module_row(&kit);
        assert!(stopped(&after), "{after}");
        assert_eq!(after["spawn_generation"], generation, "{after}");
    }
}

fn row(document: &Value) -> &Value {
    document["modules"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["module_id"] == MODULE)
        .unwrap_or_else(|| panic!("missing {MODULE}: {document}"))
}

fn module_row(kit: &Kit) -> Value {
    let output = kit.ck(LIST);
    assert!(output.status.success(), "{output:?}");
    row(&serde_json::from_slice(&output.stdout).unwrap()).clone()
}

fn wait_module(kit: &Kit, what: &str, ready: impl Fn(&Value) -> bool) -> Value {
    let status = kit
        .poll_json(what, LIST, |document| ready(row(document)))
        .unwrap_or_else(|error| panic!("{error}\n{}", kit.daemon_log()));
    row(&status).clone()
}

fn stopped(row: &Value) -> bool {
    row["state"] == "disabled" && row["enabled"] == false && row["live"] == false
}

fn check_result(report: &Value, stdout: &str, should_restart: bool) {
    let fixes = report["fix"]["module_fixes"].as_array().unwrap();
    assert_eq!(fixes.len(), 1, "{fixes:?}");
    let result = &fixes[0];
    assert_eq!(result["result"]["outcome"], "fixed", "{result}");
    let restart = if should_restart {
        " The part was started again."
    } else {
        ""
    };
    assert!(
        stdout
            .lines()
            .any(|line| line.trim() == format!("{MODULE}: The repair worked.{restart}")),
        "{stdout}"
    );
    if !should_restart {
        assert!(result["restart"].is_null(), "{result}");
        assert!(
            stdout
                .lines()
                .any(|line| line.trim() == "0 modules running"),
            "{stdout}"
        );
    } else {
        assert_eq!(result["restart"], "enabled", "{result}");
    }
}
