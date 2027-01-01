//! Keeps a repeated question out of setup's log.
//!
//! A wait asks the service manager the same thing many times per second, and the
//! log of a failed start was thousands of equal lines. While a [`Wait`] lives,
//! the log keeps the first answer and changes that help explain the wait.

use super::{is_listening, log};
use serde_json::Value;
use std::{cell::RefCell, collections::BTreeMap, time::Instant};

const MAX_REPLY_BYTES: usize = 64 * 1024;

#[derive(PartialEq)]
enum Answer {
    Text(String),
    ModuleList(Value),
}

thread_local! {
    /// The last answer to each command, while this thread waits.
    static ANSWERS: RefCell<Option<BTreeMap<String, Answer>>> = const { RefCell::new(None) };
}

/// A wait for `what`, with a line in the log at its start and at its end.
pub(crate) struct Wait {
    what: String,
    started: Instant,
    /// A wait inside another one belongs to it and writes nothing itself.
    outermost: bool,
    _progress: super::super::restart_wait::elapsed::Step,
}

pub(crate) fn waiting(what: &str) -> Wait {
    let outermost = ANSWERS.with_borrow_mut(|answers| {
        let outermost = answers.is_none();
        answers.get_or_insert_default();
        outermost
    });
    if outermost {
        log(format!("waiting for {what}"));
    }
    Wait {
        what: what.to_owned(),
        started: Instant::now(),
        outermost,
        _progress: super::super::restart_wait::elapsed::step(what),
    }
}

impl Drop for Wait {
    fn drop(&mut self) {
        if self.outermost {
            ANSWERS.set(None);
            log(format!(
                "the wait for {} ended after {:.1} seconds",
                self.what,
                self.started.elapsed().as_secs_f64()
            ));
        }
    }
}

/// Log a captured child command without changing the command's behavior.
pub(crate) fn command_output(program: &str, args: &[String], output: &std::process::Output) {
    if !is_listening() {
        return;
    }
    let command = format!("{program} {}", args.join(" "));
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() || !stderr.is_empty() {
        // Every error gets its own entry. Some commands write errors to stdout.
        ANSWERS.with_borrow_mut(|answers| {
            if let Some(answers) = answers {
                answers.remove(&command);
            }
        });
        log(format!("$ {command} ({})", output.status));
        if !stdout.is_empty() {
            if output.status.success() {
                log_reply(&stdout);
            } else {
                log(stdout);
            }
        }
        if !stderr.is_empty() {
            log(stderr);
        }
        return;
    }
    let module_list = matches!(args, [.., module, list] if module == "module" && list == "list");
    log_command(&command, &stdout, module_list);
}

fn log_command(command: &str, output: &str, module_list: bool) {
    let unchanged = ANSWERS.with_borrow_mut(|answers| {
        let Some(answers) = answers else {
            return false;
        };
        let answer = module_list
            .then(|| module_list_answer(output))
            .flatten()
            .map(Answer::ModuleList)
            .unwrap_or_else(|| Answer::Text(output.to_owned()));
        if answers.get(command) == Some(&answer) {
            true
        } else {
            answers.insert(command.to_owned(), answer);
            false
        }
    });
    if unchanged {
        log(format!("$ {command} (unchanged)"));
    } else {
        log(format!("$ {command}"));
        log_reply(output);
    }
}

fn log_reply(output: &str) {
    let mut end = output.len().min(MAX_REPLY_BYTES);
    while !output.is_char_boundary(end) {
        end -= 1;
    }
    log(&output[..end]);
    if end < output.len() {
        log(format!(
            "{} bytes omitted from the reply.",
            output.len() - end
        ));
    }
}

fn module_list_answer(output: &str) -> Option<Value> {
    let mut answer: Value = serde_json::from_str(output).ok()?;
    for row in answer.get_mut("modules")?.as_array_mut()? {
        // Keep state, identity, health and reasons for failures. The changing
        // countdown, sample readings and ages don't explain a restart.
        ignore_numbers(row, &["last_probe_ms"]);
        if let Some(drain) = row.get_mut("drain") {
            ignore_numbers(drain, &["started_ms_ago", "ends_in_ms"]);
            if let Some(work) = drain.get_mut("waiting").and_then(Value::as_array_mut) {
                for step in work {
                    ignore_numbers(step, &["since_ms"]);
                }
            }
        }
        ignore_samples(row);
        if let Some(tree) = row.get_mut("tree") {
            ignore_samples(tree);
        }
    }
    if let Some(daemon) = answer.get_mut("daemon") {
        ignore_samples(daemon);
    }
    if let Some(commands) = answer
        .get_mut("agent_commands")
        .and_then(Value::as_array_mut)
    {
        for command in commands {
            ignore_samples(command);
        }
    }
    Some(answer)
}

fn ignore_samples(row: &mut Value) {
    let counters = &["cpu_ms", "memory_bytes"];
    ignore_numbers(row, counters);
    ignore_numbers(row, &["measured_at_ms", "process_count"]);
    if let Some(own) = row.get_mut("own") {
        ignore_numbers(own, counters);
    }
    if let Some(hour) = row.get_mut("cpu_last_hour") {
        ignore_numbers(hour, &["cpu_ms", "covered_ms"]);
    }
    if let Some(resources) = row.get_mut("resources") {
        ignore_numbers(
            resources,
            &["cpu_user_ms", "cpu_system_ms", "memory_bytes", "swap_bytes"],
        );
    }
    if let Some(fields) = row.as_object_mut() {
        // The groups are a sample of unrelated programs, sorted by memory.
        fields.remove("groups");
    }
}

fn ignore_numbers(row: &mut Value, fields: &[&str]) {
    for field in fields {
        if let Some(value) = row.get_mut(*field).filter(|v| v.is_number()) {
            *value = Value::Null;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{with_test_sink, SetupEvent};
    use super::*;
    use std::{
        process::{ExitStatus, Output},
        sync::{Arc, Mutex},
    };

    fn logged(run: impl FnOnce()) -> Vec<String> {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&lines);
        with_test_sink(
            Arc::new(move |event, _, _| {
                if let SetupEvent::Log { line } = event {
                    seen.lock().unwrap().push(line);
                }
            }),
            run,
        );
        Arc::try_unwrap(lines).unwrap().into_inner().unwrap()
    }

    fn output(stdout: &str, stderr: &str, success: bool) -> Output {
        #[cfg(unix)]
        use std::os::unix::process::ExitStatusExt;
        #[cfg(windows)]
        use std::os::windows::process::ExitStatusExt;

        Output {
            status: ExitStatus::from_raw(if success { 0 } else { 256 }),
            stdout: stdout.as_bytes().to_vec(),
            stderr: stderr.as_bytes().to_vec(),
        }
    }

    #[test]
    fn a_wait_logs_an_unchanged_reply_on_one_line() {
        let lines = logged(|| {
            {
                let _wait = waiting("the CortexKit service");
                for answer in ["active\n", "active\n", "active\n", "failed\n", "failed\n"] {
                    let _inner = waiting("something inside");
                    log_command("systemctl is-active", answer, false);
                }
            }
            log_command("systemctl is-active", "failed\n", false);
        });
        assert_eq!(
            lines[..8],
            [
                "waiting for the CortexKit service",
                "$ systemctl is-active",
                "active\n",
                "$ systemctl is-active (unchanged)",
                "$ systemctl is-active (unchanged)",
                "$ systemctl is-active",
                "failed\n",
                "$ systemctl is-active (unchanged)",
            ]
        );
        assert!(
            lines[8].starts_with("the wait for the CortexKit service ended after "),
            "{lines:?}"
        );
        // After the wait, every command is logged again.
        assert_eq!(lines[9..], ["$ systemctl is-active", "failed\n"]);
    }

    #[test]
    fn polled_module_replies_log_full_only_for_meaningful_changes() {
        let reply = |time, pid, phase| {
            serde_json::to_string_pretty(&serde_json::json!({"modules": [{
                "module_id": "example", "state": "draining", "pid": pid,
                "last_probe_ms": time,
                "drain": {"started_ms_ago": time, "ends_in_ms": 600_000 - time,
                    "waiting": [{"kind": "chat", "phase": phase, "since_ms": time}]},
                "tree": {"cpu_ms": time, "memory_bytes": time, "groups": [{"cpu_ms": time}]},
                "resources": {"status": "measured", "cpu_user_ms": time}
            }]}))
            .unwrap()
        };
        let first = reply(10, 11, "working");
        let later = reply(20, 11, "working");
        let changed_work = reply(30, 11, "finishing");
        let new_pid = reply(40, 12, "finishing");
        let args = ["--json", "module", "list"].map(str::to_string);
        let lines = logged(|| {
            let _wait = waiting("Model Runner");
            for reply in [&first, &later, &changed_work, &new_pid] {
                command_output("ck", &args, &output(reply, "", true));
            }
        });
        assert_eq!(lines[2], first);
        assert_eq!(lines[3], "$ ck --json module list (unchanged)");
        assert_eq!(lines[5], changed_work);
        assert_eq!(lines[7], new_pid);
    }

    #[test]
    fn command_log_caps_replies_without_hiding_error_text() {
        let big = format!("{}é{}", "x".repeat(MAX_REPLY_BYTES - 1), "y".repeat(10));
        let error = "The process could not start.";
        let args = ["--json", "provenance", "example"].map(str::to_string);
        let lines = logged(|| {
            let _wait = waiting("Model Runner");
            for _ in 0..2 {
                command_output("ck", &args, &output(&big, "", true));
            }
            let failed = format!("{big}\n{error}");
            for _ in 0..2 {
                command_output("ck", &args, &output(&failed, error, false));
            }
            command_output("ck", &args, &output("process ready", "", true));
        });
        assert_eq!(lines[2].len(), MAX_REPLY_BYTES - 1);
        assert_eq!(lines[3], "12 bytes omitted from the reply.");
        assert_eq!(lines[4], "$ ck --json provenance example (unchanged)");
        assert_eq!(lines.iter().filter(|line| line.ends_with(error)).count(), 4);
        assert!(lines.iter().any(|line| line == "process ready"));
    }
}
