use std::{ffi::OsString, io};

use subc_core::setup::presentation::{self, SetupEvent, SetupLog, SetupSession, SetupStream};

use super::{interaction::CKNI_CHOOSE, parse_choice_options, parse_setup_options, run_setup};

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
    let choosing = tail.iter().any(|arg| arg == "--choose");
    if !args.iter().any(|arg| arg == "--stream") {
        // Check the original arguments before help or dispatcher flags can
        // hide a disallowed argument from the setup parser.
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
    let removing = !choosing && tail.iter().any(|arg| arg == "--uninstall");
    let dry_run = tail.iter().any(|arg| arg == "--dry-run");
    let refusal = |code, sentence| {
        let stream = SetupStream::new(io::stdout(), None, removing, dry_run);
        stream.start(None);
        stream.error(code, sentence, false);
        stream.end(2);
        Some(2)
    };
    if ckni {
        return refusal(
            "ckni",
            if choosing {
                CKNI_CHOOSE
            } else {
                "Setup needs the interactive CortexKit executable."
            },
        );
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
    let (interrupt, stop_allowed) = {
        let owns_group = rustix::process::setpgid(None, None).is_ok();
        let interrupt = (owns_group || choosing)
            .then(|| tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt()).ok())
            .flatten();
        let stop_allowed = owns_group && interrupt.is_some();
        (interrupt, stop_allowed)
    };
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
    {
        let stream = stream.clone();
        std::thread::spawn(move || {
            stream.read_commands(io::stdin().lock(), stop_allowed || choosing, |defer_exit| {
                #[cfg(unix)]
                if stop_allowed {
                    subc_core::setup::presentation::signal_setup_group();
                }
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
    Some(stream.finish(code))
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
            "--choose" | "--dry-run" | "--uninstall" => args.push(arg.clone()),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_choose_stream_allows_only_dry_run_and_a_parent_window() {
        let parse = |tail: &[&str]| {
            let tail = tail.iter().map(OsString::from).collect::<Vec<_>>();
            options(&tail, false).and_then(|args| parse_setup_options(&args).ok())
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
