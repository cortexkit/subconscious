use super::*;
use subc_control::{
    AppTrustReply, AppTrustRequest, AppTrustedReply, AppTrustedRequest, AppUntrustReply,
    AppUntrustRequest, TrustedAppBuild,
};

pub(super) const HELP: &str = "ck app — trusted macOS desktop development builds\n\nusage:\n  ck [--json] app trust <path to .app>\n  ck [--json] app trusted\n  ck [--json] app untrust <cdhash>\n\nTrust requires a macOS presence prompt for each new build.";

#[derive(Debug)]
pub(super) enum Action {
    Trust(PathBuf),
    Trusted,
    Untrust(String),
}

pub(super) fn parse(args: &[OsString]) -> Result<Command, CkError> {
    let action = match args {
        [] => return Ok(Command::Help(HELP.into())),
        [verb] if matches!(verb.to_str(), Some("help" | "-h" | "--help")) => {
            return Ok(Command::Help(HELP.into()))
        }
        [verb, path] if verb == "trust" => Action::Trust(path.into()),
        [verb] if verb == "trusted" => Action::Trusted,
        [verb, hash] if verb == "untrust" => {
            let hash = hash
                .to_str()
                .filter(|hash| {
                    hash.len() == 40 && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
                })
                .ok_or_else(|| {
                    CkError::Usage("cdhash must contain exactly 40 hexadecimal characters.".into())
                })?;
            Action::Untrust(hash.to_ascii_lowercase())
        }
        _ => return Err(CkError::Usage(HELP.into())),
    };
    Ok(Command::App(action))
}

pub(super) async fn run(
    client: &mut CkClient,
    action: Action,
    output: JsonOutput,
) -> Result<(), CkError> {
    match action {
        Action::Trust(path) => {
            let path = std::path::absolute(path)
                .map_err(|err| CkError::Message(format!("resolve app bundle path: {err}")))?
                .into_os_string()
                .into_string()
                .map_err(|_| CkError::Usage("the app bundle path must be UTF-8".into()))?;
            let request = AppTrustRequest::new(path);
            let reply = match client
                .rpc_value_with_timeout(
                    request,
                    CONTROL_RESPONSE_TIMEOUT.saturating_add(OPERATOR_RESPONSE_BUDGET),
                )
                .await
            {
                Err(CkError::ResponseTimeout { timeout }) => {
                    return Err(CkError::OutcomeUnknown {
                        operation: "app trust".into(),
                        verify_command: "ck app trusted".into(),
                        timeout,
                    })
                }
                result => result?,
            };
            let parsed: AppTrustReply = serde_json::from_value(reply.clone())?;
            if output.enabled {
                return print_json(&reply);
            }
            println!("Trusted development build:");
            print_entry(&parsed.entry);
        }
        Action::Trusted => {
            let reply = client
                .rpc_value_with_timeout(AppTrustedRequest::new(), CONTROL_RESPONSE_TIMEOUT)
                .await?;
            let parsed: AppTrustedReply = serde_json::from_value(reply.clone())?;
            if output.enabled {
                return print_json(&reply);
            }
            if parsed.entries.is_empty() {
                println!("No trusted development builds.");
            } else {
                for entry in &parsed.entries {
                    print_entry(entry);
                }
            }
        }
        Action::Untrust(cdhash) => {
            let reply = client
                .rpc_value_with_timeout(
                    AppUntrustRequest::new(cdhash.clone()),
                    CONTROL_RESPONSE_TIMEOUT,
                )
                .await?;
            let parsed: AppUntrustReply = serde_json::from_value(reply.clone())?;
            if output.enabled {
                return print_json(&reply);
            }
            if parsed.removed {
                println!("Untrusted {cdhash}.");
            } else {
                println!("No trusted build matched {cdhash}.");
            }
        }
    }
    Ok(())
}

/// One line per trusted build. Two times are shown and labelled: when the bundle
/// was built (from its own Info.plist) and when the operator trusted it here. The
/// build time alone once read as the trust time and misled a check of whether a
/// running build was trusted yet.
fn print_entry(entry: &TrustedAppBuild) {
    println!("{}", format_entry(entry));
}

fn format_entry(entry: &TrustedAppBuild) -> String {
    let trusted = super::utc_parts_from_epoch_secs(entry.added_ms / 1000);
    format!(
        "{}  {}  {}  built {}  trusted {:04}-{:02}-{:02} {:02}:{:02} UTC",
        entry.cdhash,
        entry.identifier,
        entry.version,
        entry.build_time.as_deref().unwrap_or("unknown"),
        trusted.year,
        trusted.month,
        trusted.day,
        trusted.hour,
        trusted.minute,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trusted_list_labels_build_and_trust_times() {
        let entry: TrustedAppBuild = serde_json::from_value(serde_json::json!({
            "identifier": "dev.example.app",
            "cdhash": "9266ffcbdeb54447b453af5216860b6543e24c1b",
            "version": "0.1.0",
            "build_time": "2026-12-01T05:11:56Z",
            "added_ms": 1_796_121_729_000u64
        }))
        .unwrap();
        assert_eq!(
            format_entry(&entry),
            "9266ffcbdeb54447b453af5216860b6543e24c1b  dev.example.app  0.1.0  \
             built 2026-12-01T05:11:56Z  trusted 2026-12-01 10:42 UTC"
        );
    }

    #[test]
    fn app_cli_parses_trust_list_untrust_and_json() {
        let args =
            parse_args(["ck", "app", "trust", "with spaces.app", "--json"].map(OsString::from))
                .unwrap();
        assert!(args.json);
        assert!(
            matches!(args.command, Command::App(Action::Trust(path)) if path == Path::new("with spaces.app"))
        );
        let args = parse_args(["ck", "app", "trusted"].map(OsString::from)).unwrap();
        assert!(matches!(args.command, Command::App(Action::Trusted)));
        let input = "AA0123456789abcdef0123456789abcdef012345";
        let args = parse_args(["ck", "app", "untrust", input].map(OsString::from)).unwrap();
        assert!(
            matches!(args.command, Command::App(Action::Untrust(hash)) if hash == input.to_ascii_lowercase())
        );
        assert!(parse_args(["ck", "app", "untrust", "not-a-hash"].map(OsString::from)).is_err());
        assert!(parse_args(["ck", "app", "trust"].map(OsString::from)).is_err());
    }
}
