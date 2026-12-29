use std::{
    ffi::{OsStr, OsString},
    io,
};

use subc_core::setup::{
    self,
    presentation::{self, SetupEvent, SetupLog, SetupSession, SetupStream},
    MacosTooOld,
};

use super::{
    interaction::CKNI_CHOOSE, operator_prompt, parse_choice_options, parse_setup_options,
    run_setup, SetupRunOptions,
};

mod bootstrap;
use bootstrap::{DesktopBootstrap, BOOTSTRAP_DESKTOP};

const EXPECT_BOOTSTRAP_ARCHIVE: &str = "--expect-bootstrap-archive";
/// The small downloaded app started this setup on an existing installation.
const CONTINUE_DESKTOP_SETUP: &str = "--continue-desktop-setup";
const PARENT_WINDOW: &str = "--parent-window";
const BAD_STREAM_ARGS: &str = "Those arguments aren't supported by the setup stream.";
const CKNI_STREAM: &str = "Setup needs the interactive CortexKit executable.";
const CANNOT_OPEN: &str = "Setup couldn't open its executable or create its log.";

/// Route before ordinary help, bootstrap and daemon discovery so even bad
/// arguments get the setup envelope instead of human output.
pub(in super::super) async fn stream_invocation(argv: &[OsString], ckni: bool) -> Option<i32> {
    let args = argv.get(1..)?;
    let mut domain = 0;
    loop {
        let arg = args.get(domain)?;
        if !arg.to_string_lossy().starts_with('-') {
            break;
        }
        domain += if arg == "--subc"
            && args
                .get(domain + 1)
                .is_some_and(|value| !value.to_string_lossy().starts_with('-'))
        {
            2
        } else {
            1
        };
    }
    if args[domain] != "setup" {
        return None;
    }
    let tail = &args[domain + 1..];
    let bootstrap = args.iter().any(|arg| arg == BOOTSTRAP_DESKTOP);
    let choosing = !bootstrap && tail.iter().any(|arg| arg == "--choose");
    if !args.iter().any(|arg| arg == "--stream") {
        // Check the original arguments before help or dispatcher flags can
        // hide a disallowed argument from the setup parser.
        if bootstrap {
            eprintln!("ck setup {BOOTSTRAP_DESKTOP} requires --stream");
            return Some(2);
        }
        for flag in [EXPECT_BOOTSTRAP_ARCHIVE, CONTINUE_DESKTOP_SETUP] {
            if tail.iter().any(|arg| arg == flag) {
                eprintln!("ck setup {flag} requires --stream");
                return Some(2);
            }
        }
        if choosing {
            let refusal = if ckni {
                Some(CKNI_CHOOSE)
            } else if domain != 0 || parse_choice_options(tail).is_err() {
                Some(super::CHOICE_OPTIONS)
            } else {
                None
            };
            if let Some(sentence) = refusal {
                eprintln!("{sentence}");
                return Some(2);
            }
        }
        return None;
    }
    if !bootstrap && !choosing && tail.iter().any(|arg| arg == "operator-prompt") {
        // `--stream` is one of the two words.
        return operator_prompt_alone(domain == 0 && tail.len() == 2, ckni).await;
    }
    let removing = !bootstrap && !choosing && tail.iter().any(|arg| arg == "--uninstall");
    let dry_run = !bootstrap && tail.iter().any(|arg| arg == "--dry-run");
    let refusal = |code, sentence: &str, cause| {
        let stream = SetupStream::new(io::stdout(), None, removing, dry_run);
        stream_refusal(&stream, code, sentence, cause)
    };
    if ckni {
        return refusal("ckni", CKNI_STREAM, None);
    }
    if bootstrap {
        let Some(request) = (domain == 0)
            .then(|| DesktopBootstrap::parse(tail))
            .flatten()
        else {
            return refusal("bad_args", BAD_STREAM_ARGS, None);
        };
        if let Some(old) = setup::macos_too_old() {
            return refusal(MacosTooOld::CODE, &old.for_setup(), Some(old.cause()));
        }
        if let Some(held) = subc_core::machine::look(None).await {
            return refusal(held.code(), held.line(), Some(held.cause()));
        }
        return Some(request.run());
    }
    let Some(options) = (domain == 0).then(|| options(tail, removing)).flatten() else {
        return refusal("bad_args", BAD_STREAM_ARGS, None);
    };
    #[cfg(unix)]
    let (interrupt, stop_allowed) = own_interrupts(choosing);
    #[cfg(not(unix))]
    let stop_allowed = true;

    let (mut request, level) = match parse_setup_options(&options.args) {
        Ok(parsed) => parsed,
        Err(_) => return refusal("bad_args", BAD_STREAM_ARGS, None),
    };
    if let Some(old) = super::unsupported_macos(&request) {
        return refusal(MacosTooOld::CODE, &old.for_setup(), Some(old.cause()));
    }
    if super::installs(&request) {
        if let Some(held) = subc_core::machine::look(None).await {
            return refusal(held.code(), held.line(), Some(held.cause()));
        }
    }
    request.first_install = options.expected_archive.is_some() || options.continues;
    let checked_index = if options.expected_archive.is_some() {
        None
    } else {
        match setup::intel_setup_preflight(&request) {
            Ok(index) => index,
            Err(error) => {
                return refusal(
                    error.code(),
                    &error.sentence(),
                    Some(error.cause().with_started("no")),
                )
            }
        }
    };
    let log = if options.expected_archive.is_some() {
        Ok(None)
    } else {
        SetupLog::create().map(Some)
    };
    let (program, log) = match (super::super::running_executable(), log) {
        (Ok(program), Ok(log)) => (program, log),
        _ => return refusal("setup_unavailable", CANNOT_OPEN, Some(cannot_open())),
    };
    let stream = SetupStream::new(io::stdout(), log, removing, dry_run);
    if request.choose {
        stream.defer_stop_for_choice();
        let stream = stream.clone();
        #[cfg(unix)]
        if let Some(mut interrupt) = interrupt {
            tokio::spawn(async move {
                if interrupt.recv().await.is_some() {
                    stream.stop_choice();
                }
            });
        }
        #[cfg(not(unix))]
        tokio::spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                stream.stop_choice();
            }
        });
    }
    let session = SetupSession::Stream(stream.clone());
    let _events = session.event_scope();
    if let Some(note) = options
        .continues
        .then(subc_core::setup::replaced_ck_note)
        .flatten()
    {
        presentation::log(note);
    }
    read_stdin(&stream, stop_allowed, choosing);
    let code = match run_setup(
        &program,
        &request,
        &session,
        SetupRunOptions {
            ckni: false,
            json: false,
            connection: None,
            level,
            expected_archive: options.expected_archive.as_deref(),
            checked_index: checked_index.as_ref(),
            updated: None,
            chosen: None,
            fresh_start: None,
        },
    )
    .await
    {
        Ok(_) => 0,
        Err(super::CkError::RenderedExit { exit_code }) => exit_code,
        Err(error) => {
            // A handover opens its log only after its first checks. The reader
            // is about to be sent to that log.
            if let Err(error) = stream.enable_log() {
                eprintln!("could not create the setup log: {error}");
            }
            let error = error.to_string();
            presentation::log(&error);
            let proxy = subc_core::setup::proxy::explained(&error);
            let notice = |advice: &str| SetupEvent::Notice {
                line: format!(
                    "Setup could not continue. {}",
                    proxy.as_deref().unwrap_or(advice)
                ),
            };
            presentation::emit_with_stream(
                notice("See the log, then run ck setup again."),
                notice("See the log, then try again."),
            );
            1
        }
    };
    Some(stream.finish(code))
}

/// An interrupt goes to setup's whole process group, so that it reaches the programs
/// that setup started. The app that launched ck must not be in that group. Also says
/// whether a `stop` line may interrupt the run.
#[cfg(unix)]
fn own_interrupts(choosing: bool) -> (Option<tokio::signal::unix::Signal>, bool) {
    use tokio::signal::unix::{signal, SignalKind};
    let owns_group = rustix::process::setpgid(None, None).is_ok();
    let interrupt = (owns_group || choosing)
        .then(|| signal(SignalKind::interrupt()).ok())
        .flatten();
    let stop_allowed = owns_group && interrupt.is_some();
    (interrupt, stop_allowed)
}

fn read_stdin(stream: &SetupStream, stop_allowed: bool, choosing: bool) {
    let stream = stream.clone();
    std::thread::spawn(move || {
        stream.read_commands(io::stdin().lock(), stop_allowed || choosing, |defer_exit| {
            #[cfg(unix)]
            if stop_allowed {
                presentation::signal_setup_group();
            }
            if !defer_exit {
                std::process::exit(130);
            }
        });
    });
}

/// `ck setup operator-prompt --stream`.
async fn operator_prompt_alone(good_args: bool, ckni: bool) -> Option<i32> {
    let refusal = |code, sentence, cause| {
        let stream = SetupStream::for_operator_prompt(io::stdout(), None);
        stream_refusal(&stream, code, sentence, cause)
    };
    if ckni {
        return refusal("ckni", CKNI_STREAM, None);
    }
    if !good_args {
        return refusal("bad_args", BAD_STREAM_ARGS, None);
    }
    #[cfg(unix)]
    let (_interrupt, stop_allowed) = own_interrupts(false);
    #[cfg(not(unix))]
    let stop_allowed = true;
    let Ok(log) = SetupLog::create() else {
        return refusal("setup_unavailable", CANNOT_OPEN, Some(cannot_open()));
    };
    let stream = SetupStream::for_operator_prompt(io::stdout(), Some(log));
    let session = SetupSession::Stream(stream.clone());
    let _events = session.event_scope();
    read_stdin(&stream, stop_allowed, false);
    let code = operator_prompt::alone_in_the_app(&session, &stream).await;
    Some(stream.finish(code))
}

fn cannot_open() -> cortexkit_causes::Cause {
    use subc_core::causes;
    causes::new(causes::setup::SETUP_DID_NOT_START).with_started("no")
}

fn stream_refusal(
    stream: &SetupStream,
    code: &'static str,
    sentence: &str,
    cause: Option<cortexkit_causes::Cause>,
) -> Option<i32> {
    stream.start(None);
    if let Some(cause) = cause {
        stream.error_with_causes(code, sentence, false, &subc_core::causes::one(cause));
    } else {
        stream.error(code, sentence, false);
    }
    stream.end(2);
    Some(2)
}

struct StreamOptions {
    args: Vec<OsString>,
    expected_archive: Option<String>,
    continues: bool,
}

fn options(tail: &[OsString], removing: bool) -> Option<StreamOptions> {
    let mut args = Vec::new();
    let mut stream = false;
    let mut parent_window = false;
    let mut expected_archive = None;
    let mut continues = false;
    let mut tail = tail.iter();
    while let Some(arg) = tail.next() {
        match arg.to_str()? {
            "--stream" if !stream => stream = true,
            EXPECT_BOOTSTRAP_ARCHIVE if expected_archive.is_none() => {
                let value = tail.next()?.to_str()?;
                if value.len() != 64
                    || !value
                        .bytes()
                        .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
                {
                    return None;
                }
                expected_archive = Some(value.to_owned());
            }
            CONTINUE_DESKTOP_SETUP if !continues => continues = true,
            PARENT_WINDOW if !parent_window => {
                // Setup currently delegates its system prompts to the daemon
                // or child tools. Only in-process Windows prompts may use this handle.
                parent_window_value(tail.next()?)?;
                parent_window = true;
            }
            "--choose" | "--dry-run" | "--uninstall" => args.push(arg.clone()),
            "--with" | "--safety-level" | "--key-path" | "--for"
                if !removing && (arg != "--for" || setup::installation_use::OWN_APPS_OFFERED) =>
            {
                let value = tail.next()?;
                if value.is_empty() || value.to_string_lossy().starts_with('-') {
                    return None;
                }
                args.extend([arg.clone(), value.clone()]);
            }
            "--first-computer" | "--add-computer" if !removing => args.push(arg.clone()),
            name if !removing
                && !name.starts_with('-')
                && super::parse_setup_component(name).is_ok() =>
            {
                args.push(arg.clone())
            }
            _ => return None,
        }
    }
    let desktop = expected_archive.is_some() || continues;
    if (expected_archive.is_some() && continues)
        || desktop && (!args.is_empty() || (parent_window && !cfg!(windows)))
    {
        return None;
    }
    stream.then_some(StreamOptions {
        args,
        expected_archive,
        continues,
    })
}

pub(in super::super) fn parent_window_value(value: &OsStr) -> Option<&str> {
    let value = value.to_str()?;
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    value.parse::<u64>().ok()?;
    Some(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_choose_stream_allows_only_dry_run_and_a_parent_window() {
        let parse = |tail: &[&str]| {
            let tail = tail.iter().map(OsString::from).collect::<Vec<_>>();
            options(&tail, false).and_then(|options| parse_setup_options(&options.args).ok())
        };
        let (request, level) =
            parse(&["--stream", "--parent-window", "42", "--choose", "--dry-run"]).unwrap();
        assert!(request.choose && request.dry_run && !request.uninstall && level.is_none());
        for extra in [
            &["--uninstall"][..],
            &["--with", "aft"],
            &["aft"],
            &["--yes"],
            &["--json"],
            &["--help"],
            &["--verbose"],
            &["--parent-window", "-1"],
            &["--parent-window"],
        ] {
            let tail = [&["--stream", "--choose"][..], extra].concat();
            assert!(parse(&tail).is_none(), "{tail:?}");
        }
    }
}
