//! Gate refusals for invalid settings bytes and non-canonical JSON values.

use serde_json::Value;
use subc_config::{CanonicalError, LayerParseError};

use super::{GateError, Result};

pub(super) fn layer_error(
    error: LayerParseError,
    input_error: impl FnOnce(LayerParseError) -> GateError,
    with_canonical_context: impl FnOnce(GateError) -> GateError,
) -> GateError {
    match error {
        LayerParseError::InvalidUtf8(_) | LayerParseError::InvalidJsonc(_) => input_error(error),
        LayerParseError::DuplicateKeys(message) => {
            GateError::invalid(&message).with_view_problem_detail(message)
        }
        LayerParseError::NonCanonical { number_pointer, .. } => {
            with_canonical_context(invalid_value(number_pointer.as_deref(), ""))
        }
        _ => invalid_value(None, ""),
    }
}

pub(super) fn check_canonical(value: &Value, prefix: &str) -> Result<()> {
    subc_config::canonical_json(value)
        .map(|_| ())
        .map_err(|error| canonical_error(error, value, prefix))
}

pub(super) fn canonical_error(error: CanonicalError, value: &Value, prefix: &str) -> GateError {
    invalid_value(error.number_pointer(value).as_deref(), prefix)
}

fn invalid_value(number_pointer: Option<&str>, prefix: &str) -> GateError {
    if let Some(pointer) = number_pointer {
        let pointer = format!("{prefix}{pointer}");
        return GateError::invalid(format!(
            "number at JSON pointer {pointer:?} is not lossless; use a finite number with any integer in the range -9007199254740991 to 9007199254740991"
        ));
    }
    GateError::invalid("configuration must be JSON with unique keys and lossless finite numbers")
}

#[cfg(test)]
mod tests {
    use super::super::capture::parse_layer as daemon_parse_layer;
    use super::{layer_error, LayerParseError};

    #[test]
    fn config_layer_parser_matches_daemon() {
        let cases: [(&str, &[u8], bool); 8] = [
            ("JSON", br#"{"a":[1,{"b":2}]}"#, true),
            ("JSONC", b"{ // comment\n\"a\": [1,],}", true),
            ("duplicate key", br#"{"a":{"b":1,"b":2}}"#, false),
            ("invalid UTF-8", b"{\"a\":\"\xff\"}", false),
            ("unclosed comment", b"{} /*", false),
            ("trailing text", b"{} {}", false),
            ("lossy integer", br#"{"a":9007199254740993}"#, false),
            ("out-of-range exponent", br#"{"a":1e999}"#, false),
        ];
        for (case, input, accepted) in cases {
            let daemon = daemon_parse_layer(input);
            let helper = subc_config::parse_layer(input);
            // Pin the outcome as well as checking agreement: both call sites
            // could otherwise inherit the same accidental parser change.
            assert_eq!(
                (daemon.is_ok(), helper.is_ok()),
                (accepted, accepted),
                "{case}"
            );
            if let (Ok(daemon), Ok(helper)) = (daemon, helper) {
                assert_eq!(daemon, helper, "{case}");
            }
        }
    }

    #[test]
    fn config_capture_reports_escaped_number_pointer() {
        let error = daemon_parse_layer(br#"{"a/b":[9007199254740991,{"~":9007199254740992}]}"#)
            .unwrap_err();
        assert_eq!(error.code, "value_invalid");
        assert!(error.detail.contains("JSON pointer \"/a~1b/1/~0\""));
    }

    #[test]
    fn config_layer_repeated_keys_keep_code_and_carry_detail_for_views() {
        let message = "/providers/google stands twice; keep one of the two (second on line 7)";
        let gate = layer_error(
            LayerParseError::DuplicateKeys(message.into()),
            |_| panic!("repeated keys are not an input-capture error"),
            |error| error,
        )
        .at_user_file(std::path::Path::new("/tmp/sample.jsonc"), Some(b"{}"));
        assert_eq!(gate.code, "value_invalid");
        assert_eq!(gate.detail, message);
        assert!(gate.settings_pointer().is_none());
        assert!(gate.wire_detail.is_none());

        let view = gate.clone().view_problem(None);
        assert_eq!(view.code, "value_invalid");
        assert_eq!(view.detail.as_deref(), Some(message));
        assert!(view.pointer.is_none());
        assert!(view.rule.is_none());

        let file_error = gate.into_settings_file_error();
        assert_eq!(file_error.code, "value_invalid");
        assert_eq!(file_error.message, message);
        assert!(file_error.pointer.is_none());

        // Through the real layer reader on JSONC text with a comment and a secret value.
        let parsed = daemon_parse_layer(
            b"{\n  // comment\n  \"google\": \"secret-ref\",\n  \"google\": \"secret-other\"\n}",
        )
        .unwrap_err();
        assert_eq!(parsed.code, "value_invalid");
        assert_eq!(
            parsed.detail,
            "/google stands twice; keep one of the two (second on line 4)"
        );
        assert!(!parsed.detail.contains("secret"));
        assert_eq!(
            parsed.view_problem(None).detail.as_deref(),
            Some(parsed.detail.as_str())
        );
    }
}
