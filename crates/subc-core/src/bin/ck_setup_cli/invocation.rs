use std::{ffi::OsString, io};

use subc_core::setup::presentation::{self, SetupEvent, SetupLog, SetupSession, SetupStream};

use super::{parse_setup_options, run_setup};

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
    if args[domain] != "setup" || !args.iter().any(|arg| arg == "--stream") {
        return None;
    }
    let tail = &args[domain + 1..];
    let removing = tail.iter().any(|arg| arg == "--uninstall");
    let dry_run = tail.iter().any(|arg| arg == "--dry-run");
    let refusal = |code, sentence| {
        let stream = SetupStream::new(io::stdout(), None, removing, dry_run);
        stream.start(None);
        stream.error(code, sentence, false);
        stream.end(2);
        Some(2)
    };
    if ckni {
        return refusal("ckni", "Setup needs the interactive CortexKit executable.");
    }
    let Some(options) = (domain == 0).then(|| options(tail, removing)).flatten() else {
        return refusal(
            "bad_args",
            "Those arguments aren't supported by the setup stream.",
        );
    };
    // Setup's interrupt reaches its foreground children. Own the group here
    // so the same interrupt cannot reach the desktop app that launched ck.
    #[cfg(unix)]
    let stop_allowed = rustix::process::setpgid(None, None).is_ok()
        && tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt()).is_ok();
    #[cfg(not(unix))]
    let stop_allowed = true;

    let (request, level) = match parse_setup_options(&options) {
        Ok(parsed) => parsed,
        Err(_) => {
            return refusal(
                "bad_args",
                "Those arguments aren't supported by the setup stream.",
            )
        }
    };
    let (program, log) = match (super::super::running_executable(), SetupLog::create()) {
        (Ok(program), Ok(log)) => (program, log),
        _ => {
            return refusal(
                "setup_unavailable",
                "Setup couldn't open its executable or create its log.",
            )
        }
    };
    let stream = SetupStream::new(io::stdout(), Some(log), removing, dry_run);
    let session = SetupSession::Stream(stream.clone());
    let _events = session.event_scope();
    {
        let stream = stream.clone();
        std::thread::spawn(move || {
            stream.read_commands(io::stdin().lock(), stop_allowed, |defer_exit| {
                #[cfg(unix)]
                subc_core::setup::presentation::signal_setup_group();
                if !defer_exit {
                    std::process::exit(130);
                }
            });
        });
    }
    let code = match run_setup(&program, &request, false, false, &session, None, level).await {
        Ok(_) => 0,
        Err(super::CkError::RenderedExit { exit_code }) => exit_code,
        Err(error) => {
            presentation::log(error.to_string());
            presentation::emit_with_stream(
                SetupEvent::Notice {
                    line: "Setup could not continue. See the log, then run ck setup again.".into(),
                },
                SetupEvent::Notice {
                    line: "Setup could not continue. See the log, then try again.".into(),
                },
            );
            1
        }
    };
    stream.end(code);
    Some(code)
}

fn options(tail: &[OsString], removing: bool) -> Option<Vec<OsString>> {
    let mut args = Vec::new();
    let mut stream = false;
    let mut parent_window = false;
    let mut tail = tail.iter();
    while let Some(arg) = tail.next() {
        match arg.to_str()? {
            "--stream" if !stream => stream = true,
            "--parent-window" if !parent_window => {
                let value = tail.next()?.to_str()?;
                if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                // Setup currently delegates its system prompts to the daemon
                // or child tools. Only in-process Windows prompts may use this handle.
                value.parse::<u64>().ok()?;
                parent_window = true;
            }
            "--dry-run" | "--uninstall" => args.push(arg.clone()),
            "--with" | "--safety-level" | "--key-path" if !removing => {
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
    stream.then_some(args)
}
