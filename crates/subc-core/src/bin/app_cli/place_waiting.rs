//! `ck app place-waiting`: put the new version in place that waits until the
//! app is closed.

use super::*;
use subc_core::setup::waiting_app::{self, Outcome, StillWaiting};

const NAME: &str = "place-waiting";
/// The flag of the process that `--wait` starts, followed by its token.
const HELPER: &str = "--helper";
const REFRESH_LIMIT: Duration = Duration::from_secs(5);

#[derive(Debug, Default, PartialEq, Eq)]
pub(in super::super) struct Options {
    wait: bool,
    reopen: bool,
    helper: Option<String>,
}

pub(super) fn parse(flags: &[OsString]) -> Option<Options> {
    let mut options = Options::default();
    let mut flags = flags.iter();
    while let Some(flag) = flags.next() {
        match flag.to_str()? {
            "--wait" if !options.wait => options.wait = true,
            "--reopen" if !options.reopen => options.reopen = true,
            HELPER if options.helper.is_none() => {
                let token = flags.next()?.to_str()?;
                let plain = |byte: u8| byte.is_ascii_hexdigit() || byte == b'-';
                if token.is_empty() || token.len() > 64 || !token.bytes().all(plain) {
                    return None;
                }
                options.helper = Some(token.into());
            }
            _ => return None,
        }
    }
    Some(options)
}

pub(super) async fn run(
    options: Options,
    connection: Option<&Path>,
    output: JsonOutput,
) -> Result<(), CkError> {
    let Options {
        wait,
        reopen,
        helper,
    } = options;
    let ck = running_executable()?;
    let mut args: Vec<OsString> = Vec::new();
    if let Some(connection) = connection {
        args.extend(["--subc".into(), connection.into()]);
    }
    args.extend(["app", NAME].map(OsString::from));
    if reopen {
        args.push("--reopen".into());
    }
    args.push(HELPER.into());
    let may_ask = std::io::IsTerminal::is_terminal(&std::io::stdin());
    let outcome = blocking(move || {
        // The answer is one line, so what the installer says on its way goes to
        // stderr.
        setup::with_upgrade_output(true, || match helper {
            Some(token) => waiting_app::wait_and_place(&token),
            None if wait => waiting_app::start_helper(&ck, &args),
            None => waiting_app::place_now_with_prompt(may_ask),
        })
    })
    .await?;
    if waiting_app::tell_service_after(&outcome) {
        tell_service(connection).await;
    }
    // The helper opens the app after it has started.
    let reopened = reopen
        && !matches!(outcome, Outcome::Started(_))
        && open_unless_running(connection.map(Path::to_owned)).await?;
    let report = outcome.report(reopened);
    if output.enabled {
        println!("{}", serde_json::to_string(&report)?);
    } else {
        println!("{}", report.sentence);
    }
    if let Outcome::Waiting(_, StillWaiting::AppStateUnknown(cause)) = &outcome {
        eprintln!("ck app {NAME}: {cause}");
    }
    if let Outcome::Failed(_, _, cause) = &outcome {
        eprintln!("ck app {NAME}: {cause}");
        return Err(CkError::RenderedExit { exit_code: 1 });
    }
    Ok(())
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, CkError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| CkError::Message(format!("the app update stopped: {error}")))
}

/// Whatever became of the new version, the person has an open app again. A
/// running one is left alone.
async fn open_unless_running(connection: Option<PathBuf>) -> Result<bool, CkError> {
    let service = tokio::runtime::Handle::current();
    blocking(move || {
        if waiting_app::app_is_running() {
            return false;
        }
        let opened = super::after_setup::open_app(service, connection);
        if let Err(error) = &opened {
            eprintln!("ck app {NAME}: could not open Alfonso: {error}");
        }
        opened.is_ok()
    })
    .await
}

/// Ask the service to show the new state. It reads the records itself, so a
/// service that doesn't answer only shows it later.
pub(in super::super) async fn tell_service(connection: Option<&Path>) {
    let ask = async {
        let resolved = discover_connection_file(connection)?;
        let mut client = CkClient::connect(resolved).await?;
        client
            .rpc_value_with_timeout(subc_control::UpdatesStatusRequest::new(true), REFRESH_LIMIT)
            .await
    };
    if let Err(error) = time::timeout(REFRESH_LIMIT, ask)
        .await
        .map_err(|error| error.to_string())
        .and_then(|asked| asked.map_err(|error| error.to_string()))
    {
        tracing::debug!(%error, "the service was not told about the app's new version");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn place_waiting_flags_are_exact() {
        let parse =
            |flags: &[&str]| super::parse(&flags.iter().map(OsString::from).collect::<Vec<_>>());
        assert_eq!(parse(&[]), Some(Options::default()));
        let both = parse(&["--reopen", "--wait"]).unwrap();
        assert!(both.wait && both.reopen && both.helper.is_none());
        assert_eq!(
            parse(&["--reopen", "--helper", "1f-2a"]).unwrap().helper,
            Some("1f-2a".into())
        );
        for wrong in [
            &["--wait", "--wait"][..],
            &["--later"],
            &["--helper"],
            &["--helper", "../up"],
            &["alfonso-desktop"],
        ] {
            assert!(parse(wrong).is_none(), "{wrong:?}");
        }
    }
}
