use super::*;

mod after_setup;
mod catalog_link;
mod place_waiting;

pub(super) use place_waiting::tell_service;

#[cfg(not(any(windows, target_os = "linux")))]
use subc_control::AppUntrustRequest;
#[cfg(any(windows, target_os = "linux"))]
use subc_control::AppUntrustSelectorRequest;
use subc_control::{
    AppBuildEntry, AppOpenReply, AppOpenRequest, AppOpenStatus, AppTrustReply, AppTrustRequest,
    AppTrustedReply, AppTrustedRequest, AppUntrustReply, TrustedAppBuild,
};

pub(super) const HELP: &str = "ck app — open desktop apps and manage trusted development builds\n\nusage:\n  ck [--json] app open [<app>]           Alfonso, if you name none\n  ck [--json] app place-waiting [--wait] [--reopen]\n  ck [--json] app trust <path>\n  ck [--json] app trusted\n  ck [--json] app untrust <digest prefix or path; cdhash on macOS>\n\nTrusting each new build asks you to verify it's you on this computer. Select the .app bundle on macOS, Alfonso.exe on Windows, or the app executable on Linux.\n\n`ck upgrade` never changes Alfonso while it may be open: it downloads a new version and keeps it. place-waiting installs that version once Alfonso is closed. With --wait it goes on in the background for up to two minutes, and with --reopen Alfonso is opened afterwards.";

const ALFONSO: &str = "alfonso-desktop";
const AFTER_SETUP: &str = "--after-setup";
const BOOTSTRAP_DESKTOP: &str = "--bootstrap-desktop";
/// The service first puts a waiting version in place, for up to a minute.
const OPEN_TIMEOUT: Duration = Duration::from_secs(90);

#[derive(Debug)]
pub(super) enum Action {
    Open(String),
    OpenLink(subc_control::AppShow),
    InvalidLink,
    /// Open the app that a first install placed, after checking it.
    OpenAfterSetup {
        pair: String,
        /// This is the small Alfonso's own `ck`, which hands over to the
        /// installed one.
        bundled: bool,
    },
    /// Put a new version in place that waits until the app is closed.
    PlaceWaiting(place_waiting::Options),
    Trust(PathBuf),
    Trusted,
    Untrust(String),
}

pub(super) fn has_catalog_link_tail(args: &[OsString]) -> bool {
    let [verb, app, rest @ ..] = args else {
        return false;
    };
    if verb != "open" || app != ALFONSO {
        return false;
    }
    // Keep existing plain-open forms such as `ck app open alfonso-desktop
    // --json`. Once a link is present, none of its extra arguments are options.
    let mut args = rest.iter();
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--json") => {}
            Some("--subc") => {
                args.next();
            }
            // An option that isn't known here is a mistake in the command, not a link.
            Some(option) if option.starts_with("--") => return false,
            _ => return true,
        }
    }
    false
}

pub(super) fn parse(args: &[OsString]) -> Result<Command, CkError> {
    let action = match args {
        [] => return Ok(Command::Help(HELP.into())),
        [verb] if matches!(verb.to_str(), Some("help" | "-h" | "--help")) => {
            return Ok(Command::Help(HELP.into()))
        }
        // What a person types. `alfonso` isn't the id of any app, so this takes no name away.
        [verb] if verb == "open" => Action::Open(ALFONSO.into()),
        [verb, app] if verb == "open" && app == "alfonso" => Action::Open(ALFONSO.into()),
        [verb, app] if verb == "open" => Action::Open(
            app.to_str()
                .filter(|app| !app.is_empty())
                .ok_or_else(|| CkError::Usage("the app ID must be nonempty UTF-8".into()))?
                .into(),
        ),
        [verb, app, flag, pair, rest @ ..] if verb == "open" && flag == AFTER_SETUP => {
            let pair = pair.to_str().filter(|pair| {
                pair.len() == 64
                    && pair
                        .bytes()
                        .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
            });
            let bundled = match rest {
                [] => false,
                [flag] if flag == BOOTSTRAP_DESKTOP => true,
                _ => return Err(CkError::Usage(HELP.into())),
            };
            match pair {
                Some(pair) if app == ALFONSO => Action::OpenAfterSetup {
                    pair: pair.into(),
                    bundled,
                },
                _ => return Err(CkError::Usage(HELP.into())),
            }
        }
        [verb, flags @ ..] if verb == "place-waiting" => place_waiting::parse(flags)
            .map(Action::PlaceWaiting)
            .ok_or_else(|| CkError::Usage(HELP.into()))?,
        [verb, path] if verb == "trust" => Action::Trust(path.into()),
        [verb] if verb == "trusted" || verb == "list" => Action::Trusted,
        [verb, selector] if verb == "untrust" => Action::Untrust(untrust_selector(selector)?),
        [verb, app, link, ..]
            if verb == "open"
                && app == ALFONSO
                && link.to_str().is_some_and(|link| link.starts_with("--")) =>
        {
            return Err(CkError::Usage(HELP.into()))
        }
        [verb, app, rest @ ..] if verb == "open" && app == ALFONSO => {
            match catalog_link::parse(rest) {
                Some(show) => Action::OpenLink(show),
                None => Action::InvalidLink,
            }
        }
        _ => return Err(CkError::Usage(HELP.into())),
    };
    Ok(Command::App(action))
}

#[cfg(not(any(windows, target_os = "linux")))]
fn untrust_selector(selector: &OsStr) -> Result<String, CkError> {
    selector
        .to_str()
        .filter(|hash| hash.len() == 40 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .map(str::to_ascii_lowercase)
        .ok_or_else(|| {
            CkError::Usage("cdhash must contain exactly 40 hexadecimal characters.".into())
        })
}

#[cfg(any(windows, target_os = "linux"))]
fn untrust_selector(selector: &OsStr) -> Result<String, CkError> {
    let selector = selector
        .to_str()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            CkError::Usage("Use a SHA-256 digest prefix or a UTF-8 executable path.".into())
        })?;
    if selector.len() <= 64 && selector.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Ok(selector.to_ascii_lowercase());
    }
    std::path::absolute(selector)
        .map_err(|error| CkError::Message(format!("resolve app executable path: {error}")))?
        .into_os_string()
        .into_string()
        .map_err(|_| CkError::Usage("The app executable path must be UTF-8.".into()))
}

pub(super) async fn run(
    action: Action,
    connection: Option<&Path>,
    output: JsonOutput,
) -> Result<(), CkError> {
    let connected = async {
        let resolved = discover_connection_file(connection)?;
        CkClient::connect_owner_local(resolved, "app").await
    };
    if let Action::OpenAfterSetup { pair, bundled } = action {
        return after_setup::run(pair, bundled, connection, output).await;
    }
    if let Action::PlaceWaiting(options) = action {
        return place_waiting::run(options, connection, output).await;
    }
    let request = match action {
        Action::Open(app) => AppOpenRequest::new(app),
        Action::OpenLink(show) => AppOpenRequest::new(ALFONSO).with_show(show),
        Action::InvalidLink => return Err(catalog_link::refuse()),
        action => {
            return async {
                let mut client = connected.await?;
                run_on_client(&mut client, action, output).await
            }
            .await
            .map_err(|error| decorate_error(error, output.enabled, connection));
        }
    };
    // On macOS the system opens the app, and the service recognises it by its
    // signature. The service refuses `app.open` there, which a program that
    // asked for JSON can handle, but a person only wants the app.
    if cfg!(target_os = "macos")
        && request.app == ALFONSO
        && request.show.is_none()
        && !output.enabled
    {
        let service = tokio::runtime::Handle::current();
        let connection = connection.map(Path::to_owned);
        tokio::task::spawn_blocking(move || after_setup::open_app(service, connection))
            .await
            .map_err(|error| CkError::Message(format!("opening Alfonso stopped: {error}")))?
            .map_err(CkError::Message)?;
        println!("Alfonso is open.");
        return Ok(());
    }
    let reply = async {
        let mut client = connected.await?;
        request_open_with_release_repair(&mut client, &request, setup::refresh_damaged_release_list)
            .await
    }
    .await
    .map_err(|error| ck_startup::or_not_set_up(error, output.enabled, connection))
    .map_err(|error| match error {
        CkError::Discovery { .. } | CkError::Connection { .. } => CkError::Message(format!(
            "Could not reach the local CortexKit service: {error}"
        )),
        other => other,
    })
    .inspect_err(|error| {
        if output.enabled && !output.ckni {
            error.print_json_error();
        }
    })?;
    // A refusal frame already carries its own JSON error body.
    write_open_reply(reply, output.enabled, &mut io::stdout().lock())
}

async fn run_on_client(
    client: &mut CkClient,
    action: Action,
    output: JsonOutput,
) -> Result<(), CkError> {
    match action {
        Action::Open(_)
        | Action::OpenLink(_)
        | Action::InvalidLink
        | Action::OpenAfterSetup { .. }
        | Action::PlaceWaiting(_) => {
            unreachable!("handled before dispatch")
        }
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
            let parsed: AppTrustReply<AppBuildEntry> = serde_json::from_value(reply.clone())?;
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
            let parsed: AppTrustedReply<AppBuildEntry> = serde_json::from_value(reply.clone())?;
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
            #[cfg(any(windows, target_os = "linux"))]
            let request = AppUntrustSelectorRequest::new(cdhash.clone());
            #[cfg(not(any(windows, target_os = "linux")))]
            let request = AppUntrustRequest::new(cdhash.clone());
            let reply = client
                .rpc_value_with_timeout(request, CONTROL_RESPONSE_TIMEOUT)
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

async fn request_open(
    client: &mut CkClient,
    request: &AppOpenRequest,
    limit: Duration,
) -> Result<Frame, CkError> {
    match client.rpc_frame_with_timeout(request, limit).await {
        Err(CkError::ResponseTimeout { timeout }) => Err(CkError::Message(format!(
            "App open outcome unknown: the CortexKit service did not reply within {} seconds.",
            timeout.as_secs()
        ))),
        result => result,
    }
}

async fn request_open_with_release_repair(
    client: &mut CkClient,
    request: &AppOpenRequest,
    repair: impl FnOnce() -> Result<(), String> + Send + 'static,
) -> Result<Frame, CkError> {
    let mut reply = request_open(client, request, OPEN_TIMEOUT).await?;
    let release_list_refusal = |reply: &Frame| {
        (reply.header.ty == FrameType::Error)
            .then(|| serde_json::from_slice::<subc_protocol::ErrorBody>(&reply.body).ok())
            .flatten()
            .filter(|error| {
                error.code == subc_control::APP_VERIFICATION_FAILED
                    && error.message.starts_with("index_signature_invalid:")
            })
    };
    let Some(mut error) = release_list_refusal(&reply) else {
        return Ok(reply);
    };
    match tokio::task::spawn_blocking(repair).await {
        Ok(Ok(())) => {
            reply = request_open(client, request, OPEN_TIMEOUT).await?;
            let Some(repeated) = release_list_refusal(&reply) else {
                return Ok(reply);
            };
            error = repeated;
        }
        Ok(Err(detail)) => tracing::debug!(%detail, "could not repair the release list"),
        Err(detail) => tracing::debug!(%detail, "release list repair did not finish"),
    }
    error.message =
        "CortexKit can't check its list of releases. Run `ck upgrade`, then try again.".into();
    reply.body = serde_json::to_vec(&error)?;
    Ok(reply)
}

fn write_open_reply(reply: Frame, json: bool, out: &mut impl io::Write) -> Result<(), CkError> {
    let print_error =
        |error| CkError::Message(format!("Could not print the app open reply: {error}"));
    if json {
        out.write_all(&reply.body).map_err(print_error)?;
        writeln!(out).map_err(print_error)?;
    }
    if reply.header.ty == FrameType::Error {
        return Err(if json {
            CkError::RenderedExit { exit_code: 1 }
        } else {
            let refusal: subc_protocol::ErrorBody = serde_json::from_slice(&reply.body)?;
            CkError::Message(refusal.message)
        });
    }
    let opened: AppOpenReply = serde_json::from_slice(&reply.body)?;
    let status = match opened.status {
        AppOpenStatus::Launched => "launched",
        AppOpenStatus::AlreadyRunning => "already running",
        AppOpenStatus::Unknown(other) => {
            return Err(if json {
                CkError::RenderedExit { exit_code: 1 }
            } else {
                CkError::Message(format!(
                    "The CortexKit service reported an unknown app open status: {other}."
                ))
            });
        }
    };
    if !json {
        writeln!(out, "{status} (pid {})", opened.pid).map_err(print_error)?;
    }
    Ok(())
}

/// One line per trusted build. Two times are shown and labelled: when the bundle
/// was built (from its own Info.plist) and when the operator trusted it here. The
/// build time alone once read as the trust time and misled a check of whether a
/// running build was trusted yet.
fn print_entry(entry: &AppBuildEntry) {
    match entry {
        AppBuildEntry::CodeDirectory(entry) => println!("{}", format_entry(entry)),
        AppBuildEntry::Checksum(entry) => println!(
            "{}",
            checksum_line(
                &entry.sha256,
                &entry.path,
                entry.version.as_deref(),
                entry.trusted_at
            )
        ),
        _ => {}
    }
}

fn checksum_line(sha256: &str, path: &str, version: Option<&str>, trusted_at_ms: u64) -> String {
    let trusted = super::utc_parts_from_epoch_secs(trusted_at_ms / 1000);
    format!(
        "{sha256}  {}  {}  trusted {:04}-{:02}-{:02} {:02}:{:02} UTC",
        super::safety_cli::plain_text(path),
        version.unwrap_or("unknown"),
        trusted.year,
        trusted.month,
        trusted.day,
        trusted.hour,
        trusted.minute
    )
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
    fn app_cli_parses_open_and_json() {
        let args =
            parse_args(["ck", "app", "open", "alfonso-desktop", "--json"].map(OsString::from))
                .unwrap();
        assert!(args.json);
        assert!(
            matches!(args.command, Command::App(Action::Open(app)) if app == "alfonso-desktop")
        );
        for typed in [
            &["ck", "app", "open"][..],
            &["ck", "app", "open", "alfonso"],
        ] {
            let args = typed.iter().map(OsString::from);
            assert!(
                matches!(
                    parse_args(args).unwrap().command,
                    Command::App(Action::Open(app)) if app == ALFONSO
                ),
                "{typed:?}"
            );
        }
    }

    #[test]
    fn app_cli_open_renders_both_successes_and_refusal() {
        let cases = [
            (
                FrameType::Response,
                r#"{"op":"app.open","status":"launched","pid":7,"extra":true}"#,
                "launched (pid 7)\n",
                0,
            ),
            (
                FrameType::Response,
                r#"{"op":"app.open","status":"already_running","pid":9}"#,
                "already running (pid 9)\n",
                0,
            ),
            (
                FrameType::Error,
                r#"{"code":"app_open_disabled","message":"Operator apps are disabled on this service."}"#,
                "Operator apps are disabled on this service.",
                1,
            ),
        ];
        for (ty, body, text, code) in cases {
            let frame = || {
                Frame::build(
                    ty,
                    Flags::new(false, Priority::Interactive, false),
                    0,
                    0,
                    1,
                    body.as_bytes().to_vec(),
                )
                .unwrap()
            };
            let mut plain = Vec::new();
            match write_open_reply(frame(), false, &mut plain) {
                Ok(()) => {
                    assert_eq!(code, 0);
                    assert_eq!(plain, text.as_bytes());
                }
                Err(error) => {
                    assert_eq!(error.exit_code(), code);
                    assert_eq!(error.to_string(), text);
                    assert!(plain.is_empty());
                }
            }
            let mut raw = Vec::new();
            let result = write_open_reply(frame(), true, &mut raw);
            assert_eq!(result.map_or_else(|error| error.exit_code(), |()| 0), code);
            assert_eq!(raw, format!("{body}\n").into_bytes());
        }
    }

    fn app_client(stream: tokio::io::DuplexStream) -> CkClient {
        CkClient {
            path: PathBuf::new(),
            info: ConnectionInfo {
                schema: connection_file::SCHEMA_VERSION,
                wire_version: Some(subc_protocol::PROTOCOL_VERSION),
                endpoints: vec![],
                key: connection_file::generate_key().unwrap(),
                daemon_id: connection_file::generate_daemon_id().unwrap(),
                pid: process::id(),
                daemon_ver: "app-open-test".into(),
            },
            stream: Box::new(stream),
            next_corr: 1,
        }
    }

    #[tokio::test]
    async fn app_cli_open_retries_only_once_after_repairing_the_release_list() {
        for repair_ok in [false, true] {
            for opens in [false, true]
                .into_iter()
                .filter(|opens| repair_ok || !opens)
            {
                let (stream, mut server) = tokio::io::duplex(4096);
                let mut client = app_client(stream);
                tokio::join!(
                    async {
                        let reply = request_open_with_release_repair(
                            &mut client,
                            &AppOpenRequest::new(ALFONSO),
                            move || {
                                if repair_ok {
                                    Ok(())
                                } else {
                                    Err("download failed".into())
                                }
                            },
                        )
                        .await
                        .unwrap();
                        drop(client);
                        if opens {
                            assert_eq!(reply.header.ty, FrameType::Response);
                        } else {
                            let refusal: subc_protocol::ErrorBody =
                                serde_json::from_slice(&reply.body).unwrap();
                            assert_eq!(refusal.message, "CortexKit can't check its list of releases. Run `ck upgrade`, then try again.");
                        }
                    },
                    async {
                        for attempt in 0..=usize::from(repair_ok) {
                            let request = read_frame(&mut server).await.unwrap().unwrap();
                            let (kind, body) = if attempt == 1 && opens {
                                (
                                    FrameType::Response,
                                    json!({"op":"app.open", "status":"launched", "pid":7}),
                                )
                            } else {
                                (
                                    FrameType::Error,
                                    json!({"code":subc_control::APP_VERIFICATION_FAILED,
                                    "message":"index_signature_invalid: kept release index did not verify; not_trusted: no test build is trusted"}),
                                )
                            };
                            let reply = Frame::build(
                                kind,
                                request.header.flags,
                                0,
                                0,
                                request.header.corr,
                                serde_json::to_vec(&body).unwrap(),
                            )
                            .unwrap();
                            write_frame(&mut server, &reply).await.unwrap();
                        }
                        assert!(read_frame(&mut server).await.unwrap().is_none());
                    },
                );
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn app_cli_open_sends_only_the_app_id_and_times_out_after_ninety_seconds() {
        let (stream, mut server) = tokio::io::duplex(4096);
        let mut client = app_client(stream);
        let ((), ()) = tokio::join!(
            async {
                let start = time::Instant::now();
                let error = request_open(&mut client, &AppOpenRequest::new(ALFONSO), OPEN_TIMEOUT)
                    .await
                    .unwrap_err();
                assert_eq!(time::Instant::now() - start, Duration::from_secs(90));
                assert_eq!(error.exit_code(), 1);
                assert!(error.to_string().contains("outcome unknown"));
            },
            async {
                let request = read_frame(&mut server).await.unwrap().unwrap();
                assert_eq!(request.header.ty, FrameType::Request);
                assert_eq!(
                    serde_json::from_slice::<Value>(&request.body).unwrap(),
                    json!({
                        "op": "app.open", "app": "alfonso-desktop"
                    })
                );
                time::sleep(Duration::from_secs(91)).await;
            }
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn app_cli_open_exits_one_when_daemon_is_not_running() {
        let temp = tempfile::tempdir().unwrap();
        let result = super::super::run([
            OsString::from("ck"),
            OsString::from("--subc"),
            temp.path().join("connection.json").into_os_string(),
            OsString::from("app"),
            OsString::from("open"),
            OsString::from("alfonso-desktop"),
        ])
        .await;
        let error = result.unwrap_err();
        assert_eq!(error.exit_code(), 1);
        assert!(error
            .to_string()
            .starts_with("Could not reach the local CortexKit service:"));
    }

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
    fn a_trusted_builds_path_reads_as_in_windows_and_cannot_move_the_cursor() {
        assert_eq!(
            checksum_line(
                "04cb",
                "C:\\Users\\Jörg\\Al\u{1b}fonso.exe",
                None,
                1_796_121_729_000
            ),
            "04cb  C:\\Users\\Jörg\\Al\\u001Bfonso.exe  unknown  trusted 2026-12-01 10:42 UTC"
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
        let args = parse_args(["ck", "app", "list"].map(OsString::from)).unwrap();
        assert!(matches!(args.command, Command::App(Action::Trusted)));
        let input = "AA0123456789abcdef0123456789abcdef012345";
        let args = parse_args(["ck", "app", "untrust", input].map(OsString::from)).unwrap();
        assert!(
            matches!(args.command, Command::App(Action::Untrust(hash)) if hash == input.to_ascii_lowercase())
        );
        #[cfg(not(any(windows, target_os = "linux")))]
        assert!(parse_args(["ck", "app", "untrust", "not-a-hash"].map(OsString::from)).is_err());
        #[cfg(any(windows, target_os = "linux"))]
        {
            let args = parse_args(["ck", "app", "untrust", "A0b"].map(OsString::from)).unwrap();
            assert!(matches!(args.command, Command::App(Action::Untrust(hash)) if hash == "a0b"));
            let args =
                parse_args(["ck", "app", "untrust", "./Alfonso.exe"].map(OsString::from)).unwrap();
            assert!(matches!(args.command, Command::App(Action::Untrust(path))
                if Path::new(&path).is_absolute() && Path::new(&path).ends_with("Alfonso.exe")));
        }
        assert!(parse_args(["ck", "app", "trust"].map(OsString::from)).is_err());
    }
}
