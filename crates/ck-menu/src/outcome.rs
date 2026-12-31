//! Turn command exits into optional interactive messages, without GUI dependencies.

use serde_json::Value;

const NOT_INSTALLED: &str = "Alfonso is not installed on this computer.";

#[derive(Clone, Copy)]
pub(crate) enum Kind {
    Ck,
    OpenWithCk,
    OpenWithMacOs,
}

pub(crate) fn message(
    kind: Kind,
    exit: Option<i32>,
    stdout: &[u8],
    stderr: &[u8],
) -> Option<String> {
    if exit == Some(0) {
        return None;
    }
    let stderr = String::from_utf8_lossy(stderr);
    if matches!(kind, Kind::OpenWithMacOs) {
        return Some(mac_open_error(exit, &stderr));
    }
    if exit == Some(4) {
        return None;
    }

    let json = serde_json::from_slice::<Value>(stdout).ok();
    let text = if let Some(json) = json {
        let schema = json["schema"].as_str();
        let code = json["code"].as_str();
        if matches!(kind, Kind::OpenWithCk) && code == Some("app_not_installed") {
            return Some(NOT_INSTALLED.into());
        }
        if schema == Some("ck.error/v1") && code == Some("operator_declined") {
            return None;
        }
        if schema == Some("ck.stack.result/v1") {
            if json["refusal"].as_str() == Some("presence_declined") {
                return None;
            }
            stack_message(&json)
        } else {
            // Not-set-up responses and app.open errors also carry a message.
            nonempty(&json["message"]).map(str::to_owned)
        }
    } else {
        stderr
            .lines()
            .rev()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .map(str::to_owned)
    };
    Some(text.unwrap_or_else(|| exit_message("ck", exit)))
}

fn nonempty(value: &Value) -> Option<&str> {
    value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

fn stack_message(json: &Value) -> Option<String> {
    if let Some(message) = nonempty(&json["message"]).or_else(|| nonempty(&json["manager_error"])) {
        return Some(message.to_owned());
    }
    if json["daemon_unreachable"].as_bool() == Some(true) {
        return Some("CortexKit did not answer after starting.".into());
    }
    let labels: Vec<_> = json["unhealthy"]
        .as_array()?
        .iter()
        .filter_map(nonempty)
        .collect();
    (!labels.is_empty()).then(|| format!("Not healthy: {}", labels.join(", ")))
}

fn mac_open_error(exit: Option<i32>, stderr: &str) -> String {
    let stderr = stderr.trim();
    let lower = stderr.to_ascii_lowercase();
    if lower.contains("does not exist")
        || lower.contains("unable to find application")
        || lower.contains("klsapplicationnotfounderr")
        || lower.contains("nsosstatuserrordomain code=-10814")
    {
        NOT_INSTALLED.into()
    } else if stderr.is_empty() {
        exit_message("ck", exit)
    } else {
        stderr.into()
    }
}

fn exit_message(program: &str, exit: Option<i32>) -> String {
    match exit {
        Some(code) => format!("{program} exited with code {code}"),
        None => format!("{program} exited without an exit code"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ck(exit: i32, stdout: &str, stderr: &str) -> Option<String> {
        message(Kind::Ck, Some(exit), stdout.as_bytes(), stderr.as_bytes())
    }

    #[test]
    fn interactive_refusals_and_unknown_exit_are_silent() {
        assert_eq!(
            ck(
                2,
                r#"{"schema":"ck.stack.result/v1","refusal":"presence_declined","message":"declined"}"#,
                "unexpected"
            ),
            None
        );
        assert_eq!(
            ck(
                1,
                r#"{"schema":"ck.error/v1","code":"operator_declined","message":"declined"}"#,
                "unexpected"
            ),
            None
        );
        assert_eq!(
            ck(
                4,
                r#"{"schema":"ck.error/v1","code":null,"message":"timed out"}"#,
                "unexpected"
            ),
            None
        );
        assert_eq!(
            ck(
                2,
                r#"{"schema":"ck.stack.result/v1","refusal":"presence_unavailable","message":"Prompt unavailable"}"#,
                ""
            ),
            Some("Prompt unavailable".into())
        );
    }

    #[test]
    fn stack_errors_use_the_first_nonempty_meaningful_message() {
        for (fields, expected) in [
            (
                r#""message":"Explicit","manager_error":"Manager","daemon_unreachable":true,"unhealthy":["nats"]"#,
                "Explicit",
            ),
            (
                r#""message":"  ","manager_error":"Manager","daemon_unreachable":true,"unhealthy":["nats"]"#,
                "Manager",
            ),
            (
                r#""message":null,"manager_error":null,"daemon_unreachable":true,"unhealthy":["nats"]"#,
                "CortexKit did not answer after starting.",
            ),
            (
                r#""message":null,"manager_error":null,"daemon_unreachable":false,"unhealthy":["nats","bus"]"#,
                "Not healthy: nats, bus",
            ),
            (
                r#""message":null,"manager_error":null,"daemon_unreachable":false,"unhealthy":[]"#,
                "ck exited with code 1",
            ),
            (r#""unhealthy":["  "]"#, "ck exited with code 1"),
        ] {
            let json = format!(r#"{{"schema":"ck.stack.result/v1",{fields}}}"#);
            assert_eq!(
                ck(1, &json, "stderr must not mask a parsed result"),
                Some(expected.into())
            );
        }
    }

    #[test]
    fn error_envelopes_win_and_stderr_is_only_for_unparseable_stdout() {
        for (json, expected) in [
            (
                r#"{"schema":"ck.error/v1","code":null,"message":"Read timed out"}"#,
                "Read timed out",
            ),
            (
                r#"{"code":"not_set_up","message":"Run ck setup"}"#,
                "Run ck setup",
            ),
            (
                r#"{"code":"some_error","message":""}"#,
                "ck exited with code 1",
            ),
            ("null", "ck exited with code 1"),
            ("not json", "use this"),
            ("", "use this"),
        ] {
            assert_eq!(
                ck(1, json, "ignore this\n  use this  \n\n"),
                Some(expected.into())
            );
        }
    }

    #[test]
    fn ck_open_maps_launched() {
        assert_eq!(
            message(
                Kind::OpenWithCk,
                Some(0),
                br#"{"op":"app.open","status":"launched","pid":42}"#,
                b""
            ),
            None
        );
    }

    #[test]
    fn ck_open_maps_already_running() {
        assert_eq!(
            message(
                Kind::OpenWithCk,
                Some(0),
                br#"{"op":"app.open","status":"already_running","pid":42}"#,
                b""
            ),
            None
        );
    }

    #[test]
    fn ck_open_only_translates_not_installed() {
        for (json, expected) in [
            (
                r#"{"code":"app_not_installed","message":"Not found in app directory"}"#,
                NOT_INSTALLED,
            ),
            (
                r#"{"code":"app_verification_failed","message":"Digest mismatch"}"#,
                "Digest mismatch",
            ),
            (
                r#"{"schema":"ck.error/v1","code":null,"message":"The daemon did not reply"}"#,
                "The daemon did not reply",
            ),
        ] {
            assert_eq!(
                message(Kind::OpenWithCk, Some(1), json.as_bytes(), b""),
                Some(expected.into())
            );
        }
    }

    #[test]
    fn mac_open_distinguishes_absence_from_other_errors() {
        for (exit, stderr, expected) in [
            (0, "", None),
            (
                1,
                "The file /Users/sample/Applications/Alfonso.app does not exist.",
                Some(NOT_INSTALLED),
            ),
            (
                1,
                "Error Domain=NSOSStatusErrorDomain Code=-10814",
                Some(NOT_INSTALLED),
            ),
            (
                1,
                "Launch failed\nPermission denied\n",
                Some("Launch failed\nPermission denied"),
            ),
        ] {
            assert_eq!(
                message(Kind::OpenWithMacOs, Some(exit), b"", stderr.as_bytes()).as_deref(),
                expected
            );
        }
    }
}
