use std::cell::RefCell;

use serde::Deserialize;
use serde_json::{json, Value};

use super::*;

/// What a real Backup and Restore answered, as its own tests recorded it.
const RECORDED: &str = include_str!("../../../tests/fixtures/engram-restore-run-v1.json");
const RUN: &str = "rr_confirmed_fixture";

#[derive(Deserialize)]
struct Record {
    name: String,
    call: Call,
    answer: Option<Value>,
    refusal: Option<Value>,
}

#[derive(Deserialize)]
struct Call {
    op: String,
    params: Value,
}

struct Recorded {
    records: Vec<Record>,
    asked: RefCell<Vec<Value>>,
    names: &'static [&'static str],
}

impl Recorded {
    fn new(names: &'static [&'static str]) -> Self {
        Self {
            records: serde_json::from_str(RECORDED).unwrap(),
            asked: RefCell::default(),
            names,
        }
    }
}

impl Route for Recorded {
    async fn call(&self, module: &str, body: Value) -> Result<Value, Refusal> {
        assert_eq!(module, "engram");
        let name = self.names[self.asked.borrow().len()];
        let record = self.records.iter().find(|it| it.name == name).unwrap();
        assert_eq!(body["method"], record.call.op, "{name}");
        let mut expected = record.call.params.clone();
        // Backup and Restore reads a missing `check_only` as false.
        if expected["check_only"] == false {
            expected.as_object_mut().unwrap().remove("check_only");
        }
        assert_eq!(body["params"], expected, "{name}");
        self.asked.borrow_mut().push(body);
        Ok(match (&record.answer, &record.refusal) {
            (Some(answer), None) => json!({"result": answer}),
            (None, Some(refusal)) => json!({"error": refusal}),
            _ => panic!("{name} is neither an answer nor a refusal"),
        })
    }
}

fn row(module: &str, bytes: Option<u64>, entries: &[&str]) -> PlanModule {
    serde_json::from_value(json!({
        "module": module, "version": "1.0.0", "how": "copy", "bytes": bytes, "entries": entries,
    }))
    .unwrap()
}

#[tokio::test]
async fn the_room_check_adds_up_what_the_other_modules_still_miss() {
    let modules = [
        row("first", Some(96_000), &["first/store"]),
        row("claustrum", None, &[]),
        row("second", Some(5_000_000), &["second/store"]),
    ];
    for (names, own, left) in [
        (&["check_only_incomplete_folder"][..], "first", 5_000_000),
        (
            &["check_only_partial_plan_missing_module"],
            "first",
            5_000_000,
        ),
        // The folder is a little smaller than the plan said.
        (&["check_only_all_second_module"], "first", 70_720),
        (
            &["check_only_nothing", "check_only_all_second_module"],
            "other",
            166_720,
        ),
        // What can't be read may have to be fetched again.
        (&["prepare_foreign_folder"], "first", 5_000_000),
    ] {
        let mut route = Recorded::new(names);
        // It was recorded for a real preparation, not for a check.
        for record in &mut route.records {
            if record.name == "prepare_foreign_folder" {
                record.call.params["check_only"] = json!(true);
            }
        }
        assert_eq!(
            missing_of_others(&route, RUN, &modules, own).await,
            left,
            "{names:?}"
        );
        assert_eq!(route.asked.borrow().len(), names.len());
    }
}

#[tokio::test]
async fn recorded_answers_of_a_run_are_read() {
    for name in ["ready_first", "ready_repeated", "ready_reacquired_pin"] {
        ready(&Recorded::new(leak(name)), RUN).await.unwrap();
    }
    for name in ["finish_finished", "finish_repeated"] {
        finish(&Recorded::new(leak(name)), RUN).await.unwrap();
    }
    for (name, module, bytes) in [
        ("prepare_started", "first", Some((0, 0))),
        ("prepare_running_bytes", "first", Some((96_000, 96_000))),
        (
            "prepare_running_sqlite_check",
            "second",
            Some((4_929_280, 4_929_280)),
        ),
        ("prepare_prepared", "first", None),
    ] {
        let read = match prepare(&Recorded::new(leak(name)), RUN, module)
            .await
            .unwrap()
        {
            Preparation::Prepared {} => None,
            Preparation::Preparing {
                bytes_done,
                bytes_total,
            } => bytes_done.zip(bytes_total),
        };
        assert_eq!(read, bytes, "{name}");
    }
}

/// A person reads what helps, never that a list couldn't be read.
#[tokio::test]
async fn every_recorded_refusal_has_its_own_words() {
    let records: Vec<Record> = serde_json::from_str(RECORDED).unwrap();
    let mut seen = 0;
    for record in records {
        // The file also has what Backup and Restore asks the service.
        if !record.call.op.starts_with("engram.") {
            continue;
        }
        let Some(code) = record
            .refusal
            .as_ref()
            .map(|refusal| refusal["code"].clone())
        else {
            continue;
        };
        let run = record.call.params["restore_run"]
            .as_str()
            .unwrap()
            .to_owned();
        let route = Recorded::new(leak(&record.name));
        let refused = match record.call.op.as_str() {
            "engram.restore_ready" => ready(&route, &run).await.unwrap_err(),
            "engram.restore_prepare" => {
                let module = record.call.params["module"].as_str().unwrap();
                match prepare(&route, &run, module).await {
                    Err(refused) => refused,
                    Ok(_) => panic!("{} went on", record.name),
                }
            }
            // What `engram.restore_finish` refuses, nobody is told: the restore is over.
            _ => continue,
        };
        assert_eq!(refused.code, code.as_str().unwrap(), "{}", record.name);
        seen += 1;
    }
    assert!(seen > 6, "{seen}");
}

fn leak(name: &str) -> &'static [&'static str] {
    Box::leak(Box::new([&*name.to_owned().leak()]))
}
