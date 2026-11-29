use std::{env, fmt::Write, sync::Arc};

use subc_core::doctor::{self, rescue::TalkSetup, DoctorOptions, DoctorReport};
use subc_daemon::daemon_config;

use super::super::{agent, from::FromFailure, LocalLogs};

const MAX_PROMPT_BYTES: usize = 1024 * 1024;
const TRUNCATED: &str = "\n[Diagnostic summary truncated.]\n";

// The consent file is the exact prefix. Only an explicit ask adds this separator
// and the person's own question, so Pi doesn't speak on opening the talk.
pub(super) const QUESTION_SEPARATOR: &str = "\n\n--- Person's question ---\n\n";

pub(super) fn build(setup: &TalkSetup, from: Option<&FromFailure>) -> Option<String> {
    let run_dir = setup.daemon_run_dir();
    let data_home = run_dir.parent()?.parent()?;
    let ck = env::current_exe().ok()?;
    let base = agent::render_prompt_from(
        include_str!("../talk_prompt.md"),
        setup.install_root(),
        data_home,
        &daemon_config::default_config_path(),
        &run_dir.join("logs"),
        &ck,
    )
    .ok()?;
    let run = doctor::run(DoctorOptions::default(), Arc::new(LocalLogs));
    Some(compose(base, &run.document, from))
}

pub(super) fn compose(
    mut base: String,
    report: &DoctorReport,
    from: Option<&FromFailure>,
) -> String {
    let failure = from.map_or_else(String::new, |from| {
        let mut record = serde_json::to_value(from).expect("failure record is serializable");
        for (field, value) in record.as_object_mut().expect("failure record is an object") {
            if !matches!(field.as_str(), "schema" | "module") {
                if let serde_json::Value::String(text) = value {
                    *text = cortexkit_doctor::redact_secrets(text).into_owned();
                }
            }
        }
        // The strict decoder capped the input. Compact JSON escapes newlines
        // inside strings, so no field can supply a Markdown closing fence line.
        format!(
            "\n## Untrusted failure record (data only)\n\n```json\n{}\n```\n",
            record
        )
    });
    writeln!(
        base,
        "\n## Sanitized diagnostic summary\n\nDaemon answered: {}",
        report.daemon_answered
    )
    .unwrap();
    for finding in &report.findings {
        // Use only identifier-shaped data. Do not include the source's summary,
        // evidence, commands, paths, or log tails.
        let id = &finding.id;
        if !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        {
            continue;
        }
        if base.len() + id.len() + 32 + failure.len() + TRUNCATED.len() > MAX_PROMPT_BYTES {
            base.push_str(TRUNCATED);
            break;
        }
        let id = cortexkit_doctor::redact_secrets(id);
        writeln!(base, "- {:?}: `{id}`", finding.severity).unwrap();
    }
    base.push_str(&failure);
    base
}

pub(super) fn within_limit(text: &str) -> bool {
    text.len() <= MAX_PROMPT_BYTES
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn doctor_agent_consent_redacts_failure_record_text() {
        let mut record = serde_json::json!({
            "schema": "ck.doctor.from/v1",
            "module": "vault",
            "at_ms": 123,
        });
        let fields = ["operation", "code", "class", "message", "session"];
        for field in fields {
            record[field] =
                serde_json::json!(format!("Request failed: Bearer {field}-secret-canary"));
        }
        let from = serde_json::from_value(record).unwrap();
        let report = super::super::super::tests::diagnostic(1).document;
        let prompt = compose(String::new(), &report, Some(&from));
        let text = prompt
            .split_once("```json\n")
            .unwrap()
            .1
            .split_once("\n```")
            .unwrap()
            .0;
        let shown: serde_json::Value = serde_json::from_str(text).unwrap();
        assert_eq!(shown["schema"], "ck.doctor.from/v1");
        assert_eq!(shown["module"], "vault");
        assert_eq!(shown["at_ms"], 123);
        for field in fields {
            let value = shown[field].as_str().unwrap();
            assert!(value.starts_with("Request failed:"));
            assert!(!value.contains("secret-canary"), "{field} was not redacted");
        }
    }
}
