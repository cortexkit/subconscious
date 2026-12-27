use std::{
    collections::BTreeSet,
    ffi::OsString,
    path::{Path, PathBuf},
};

use serde::Serialize;

use super::super::invoked_as_ckni;
use super::{agent_talk, fix_stream, from, full_stream, issue, nested, stream, valid_path_arg};
use subc_core::doctor::rescue::{TALK_EVENTS_ENV, TALK_WINDOW_ENV};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Mode {
    Check,
    Full,
    Fix,
    Agent,
    Issue,
}

#[derive(Debug)]
pub(super) struct Refusal<'a> {
    code: &'static str,
    message: &'a str,
}

impl<'a> Refusal<'a> {
    fn usage(message: &'a str) -> Self {
        Self {
            code: "usage",
            message,
        }
    }
}

#[derive(Debug, Default)]
struct Options {
    flags: BTreeSet<&'static str>,
    from: Option<PathBuf>,
    only: Vec<(String, String)>,
    module: Option<String>,
    parent_window: Option<u64>,
    submit: Option<String>,
}

impl Options {
    fn has(&self, flag: &str) -> bool {
        self.flags.contains(flag)
    }
}

/// A stream refusal must not escape through the dispatcher's human usage path.
/// The emitted exit code applies even under ckni, which remaps other exits.
pub(in super::super) fn exit_on_stream_invocation(argv: &[OsString], usage: Option<&str>) {
    if let Some(code) = route(argv, usage) {
        std::process::exit(code);
    }
}

// Locate the doctor domain before parsing flags, including a misplaced flag.
pub(super) fn route(argv: &[OsString], usage: Option<&str>) -> Option<i32> {
    let (program, args) = argv.split_first()?;
    let mut index = 0;
    let domain = loop {
        let arg = args.get(index)?;
        if arg == "--subc"
            && args
                .get(index + 1)
                .is_some_and(|value| valid_path_arg(value))
        {
            index += 2;
        } else if arg.to_string_lossy().starts_with('-') {
            index += 1;
        } else {
            break arg;
        }
    };
    if domain != "doctor" {
        return None;
    }
    let flags: Vec<_> = args[..index].iter().chain(&args[index + 1..]).collect();
    let has = |flag: &str| flags.iter().any(|arg| *arg == flag);
    let streaming = has("--stream");
    let nested_path = std::env::var_os(TALK_EVENTS_ENV).filter(|_| has("--fix"));
    if !streaming && nested_path.is_some() {
        eprintln!("{}", nested::FORM);
        return Some(2);
    }
    if !streaming && !has("--preview") {
        return None;
    }
    let mode = if streaming && has("--full") {
        Some(Mode::Full)
    } else {
        match (has("--fix"), has("--agent"), has("--issue")) {
            (true, false, false) => Some(Mode::Fix),
            (false, true, false) => Some(Mode::Agent),
            (false, false, true) => Some(Mode::Issue),
            (false, false, false) if has("--json") => Some(Mode::Check),
            _ => None,
        }
    };
    let env_connection = std::env::var_os("SUBC_CONNECTION_FILE");
    let ckni = invoked_as_ckni(Path::new(program));
    let outcome = (|| {
        if let Some(message) = usage {
            return Err(Refusal::usage(message));
        }
        if nested_path.is_some() && !nested::exact_form(argv) {
            return Err(Refusal::usage(nested::FORM));
        }
        let options = parse(flags.into_iter())?;
        validate(
            &options,
            mode,
            streaming,
            env_connection.as_deref(),
            ckni,
            std::env::var_os("CK_RESCUE_SESSION").is_some(),
        )?;
        let from = options
            .from
            .as_deref()
            .map(from::read)
            .transpose()
            .map_err(|message| Refusal {
                code: "from_refused",
                message,
            })?;
        Ok((options, from))
    })();
    if !streaming {
        return Some(match outcome {
            Ok((options, _)) => match issue::preview(
                &mut std::io::stdout().lock(),
                options
                    .has("--words-stdin")
                    .then(|| std::io::stdin().lock()),
            ) {
                Ok(()) => 0,
                Err(error) => {
                    eprintln!("Could not preview the doctor issue report: {error}");
                    2
                }
            },
            Err(refusal) => {
                eprintln!("{}", refusal.message);
                2
            }
        });
    }

    if let (Some(path), Ok(_)) = (&nested_path, &outcome) {
        match nested::Relay::prepare(Path::new(path), argv) {
            Ok(relay) => {
                return Some(
                    relay
                        .stream(std::io::stdout().lock())
                        .unwrap_or_else(|error| {
                            eprintln!("Could not relay the nested doctor fix: {error}");
                            1
                        }),
                );
            }
            Err(error) => {
                let mut events = stream::Events::new(std::io::stdout().lock());
                let sentence = if error.kind() == std::io::ErrorKind::WouldBlock {
                    "Another nested doctor fix is already running."
                } else {
                    "The nested doctor fix could not contact its talk."
                };
                let _ = events.refuse(Some(Mode::Fix), "nested_fix", sentence);
                return Some(2);
            }
        }
    }

    let mut events = stream::Events::new(std::io::BufWriter::new(std::io::stdout().lock()));
    let result = match outcome {
        Ok((options, _)) if mode == Some(Mode::Full) => full_stream::run(
            &mut events,
            options.module.as_deref().expect("validated module"),
            options.has("--evidence"),
            options.parent_window,
        ),
        Ok((options, _)) if mode == Some(Mode::Issue) => issue::submit(
            &mut events,
            options.submit.as_deref().expect("validated submit digest"),
            options.parent_window,
        ),
        Ok((options, _)) if mode == Some(Mode::Fix) => match nested::Worker::open() {
            Ok(worker) => {
                let owner = if worker.is_some() {
                    std::env::var(TALK_WINDOW_ENV)
                        .ok()
                        .and_then(|value| value.parse().ok())
                } else {
                    options.parent_window
                };
                let withdraw = worker.as_ref().map(nested::Worker::withdraw_path);
                events.mirror_to(worker);
                fix_stream::run(
                    &mut events,
                    &options.only,
                    options.has("--force"),
                    options.has("--evidence"),
                    owner,
                    withdraw,
                )
            }
            Err(_) => events
                .refuse(
                    Some(Mode::Fix),
                    "nested_fix",
                    "The nested doctor fix could not take its run lock.",
                )
                .map(|()| 2),
        },
        Ok((options, from)) if mode == Some(Mode::Agent) => {
            agent_talk::run(&mut events, from.as_ref(), options.parent_window)
        }
        Ok((options, from)) => stream::check(
            &mut events,
            env_connection
                .filter(|path| !path.is_empty())
                .map(PathBuf::from),
            from.as_ref(),
            options.has("--evidence"),
        ),
        Err(refusal) => events
            .refuse(mode, refusal.code, refusal.message)
            .map(|()| 2),
    };
    Some(match result {
        Ok(exit_code) => exit_code,
        Err(error) => {
            eprintln!("Could not write the doctor stream: {error}");
            1
        }
    })
}

fn parse<'a>(mut flags: impl Iterator<Item = &'a OsString>) -> Result<Options, Refusal<'static>> {
    let mut options = Options::default();
    while let Some(arg) = flags.next() {
        let arg = match arg.to_str() {
            Some("--stream") => "--stream",
            Some("--json") => "--json",
            Some("--fix") => "--fix",
            Some("--full") => "--full",
            Some("--module") => "--module",
            Some("--agent") => "--agent",
            Some("--issue") => "--issue",
            Some("--force") => "--force",
            Some("--evidence") => "--evidence",
            Some("--preview") => "--preview",
            Some("--words-stdin") => "--words-stdin",
            Some("--from") => "--from",
            Some("--only") => "--only",
            Some("--parent-window") => "--parent-window",
            Some("--submit") => "--submit",
            Some("--subc") => {
                return Err(Refusal::usage("Doctor --stream cannot be used with --subc"))
            }
            Some("--report") => {
                return Err(Refusal::usage(
                    "Doctor --stream cannot be used with --report",
                ))
            }
            Some("--verbose") => {
                return Err(Refusal::usage(
                    "Doctor --stream cannot be used with --verbose",
                ))
            }
            Some("--forget") => {
                return Err(Refusal::usage(
                    "Doctor --stream cannot be used with --forget",
                ))
            }
            _ => return Err(Refusal::usage("Unknown doctor option")),
        };
        if !options.flags.insert(arg) {
            return Err(Refusal::usage(
                "A doctor option was specified more than once",
            ));
        }
        match arg {
            "--module" => {
                options.module = Some(
                    flags
                        .next()
                        .filter(|value| valid_path_arg(value))
                        .and_then(|value| value.to_str())
                        .ok_or_else(|| Refusal::usage("Doctor --module requires a module id"))?
                        .to_owned(),
                );
            }
            "--from" => {
                let path = flags
                    .next()
                    .filter(|path| valid_path_arg(path))
                    .ok_or_else(|| Refusal::usage("Doctor --from requires a file path"))?;
                options.from = Some(PathBuf::from(path));
            }
            "--only" => {
                options.only = only(
                    flags
                        .next()
                        .and_then(|value| value.to_str())
                        .unwrap_or_default(),
                )?;
            }
            "--parent-window" => {
                options.parent_window = flags
                    .next()
                    .and_then(|value| value.to_str())
                    .filter(|value| value.bytes().all(|b| b.is_ascii_digit()))
                    .and_then(|value| value.parse().ok());
                if options.parent_window.is_none() {
                    return Err(Refusal::usage(
                        "Doctor --parent-window requires a decimal handle",
                    ));
                }
            }
            "--submit" => {
                options.submit = flags
                    .next()
                    .and_then(|value| value.to_str())
                    .filter(|value| valid_digest(value))
                    .map(str::to_owned);
                if options.submit.is_none() {
                    return Err(Refusal::usage("Doctor --submit requires a SHA-256 digest"));
                }
            }
            _ => (),
        }
    }
    Ok(options)
}

fn validate(
    options: &Options,
    mode: Option<Mode>,
    streaming: bool,
    connection: Option<&std::ffi::OsStr>,
    ckni: bool,
    rescue: bool,
) -> Result<(), Refusal<'static>> {
    let override_path = connection.is_some_and(|path| !path.is_empty());
    match mode {
        Some(Mode::Full) if override_path || ckni => {
            return Err(Refusal::usage(
                "The full doctor stream cannot be used with SUBC_CONNECTION_FILE or ckni",
            ))
        }
        Some(Mode::Fix) if override_path => {
            return Err(Refusal::usage(
                "Doctor --fix cannot be used with SUBC_CONNECTION_FILE",
            ))
        }
        Some(Mode::Issue) if connection.is_some() || ckni => {
            return Err(Refusal::usage(
                "Doctor --issue cannot be used with SUBC_CONNECTION_FILE or ckni",
            ))
        }
        Some(Mode::Agent) if override_path => {
            return Err(Refusal::usage(
                "Doctor --agent cannot be used with SUBC_CONNECTION_FILE",
            ))
        }
        Some(Mode::Agent) if ckni => {
            return Err(Refusal::usage("Doctor --agent cannot run under ckni"))
        }
        Some(Mode::Agent) if rescue => {
            return Err(Refusal::usage(
                "Doctor --agent cannot run inside a rescue session",
            ))
        }
        _ => (),
    }
    let allowed: &[_] = match mode {
        Some(Mode::Full) if streaming && options.has("--json") && options.module.is_some() => &[
            "--full",
            "--json",
            "--stream",
            "--module",
            "--evidence",
            "--parent-window",
        ],
        Some(Mode::Check) if streaming => &["--json", "--stream", "--from", "--evidence"],
        Some(Mode::Fix) if streaming && options.has("--json") && options.has("--only") => &[
            "--fix",
            "--json",
            "--stream",
            "--only",
            "--force",
            "--evidence",
            "--parent-window",
        ],
        Some(Mode::Agent) if streaming => &["--agent", "--stream", "--from", "--parent-window"],
        Some(Mode::Issue) if streaming && options.has("--json") && options.has("--submit") => &[
            "--issue",
            "--stream",
            "--json",
            "--submit",
            "--parent-window",
        ],
        Some(Mode::Issue) if !streaming && options.has("--json") && options.has("--preview") => {
            &["--issue", "--json", "--preview", "--words-stdin"]
        }
        _ => {
            return Err(Refusal::usage(
                "Choose a supported doctor invocation; run ck doctor --help",
            ))
        }
    };
    if options.flags.iter().any(|flag| !allowed.contains(flag)) {
        return Err(Refusal::usage(
            "A doctor option is not allowed in this mode",
        ));
    }
    Ok(())
}

pub(super) fn only(value: &str) -> Result<Vec<(String, String)>, Refusal<'static>> {
    let mut seen = BTreeSet::new();
    let malformed =
        || Refusal::usage("Doctor --only requires comma-separated owner/id@sha256:digest entries");
    value
        .split(',')
        .map(|entry| {
            let (key, digest) = entry.split_once('@').ok_or_else(malformed)?;
            let (owner, id) = key.split_once('/').ok_or_else(malformed)?;
            let (id, suffix) = id
                .split_once('~')
                .map_or((id, None), |(id, n)| (id, Some(n)));
            if subc_protocol::manifest::validate_module_id(owner).is_err()
                || id.is_empty()
                || !id.bytes().all(|b| {
                    b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
                })
                || suffix.is_some_and(|n| {
                    n.starts_with('0')
                        || !n.bytes().all(|b| b.is_ascii_digit())
                        || !n.parse::<u64>().is_ok_and(|n| n >= 2)
                })
                || !valid_digest(digest)
            {
                return Err(malformed());
            }
            if !seen.insert(key) {
                return Err(Refusal::usage(
                    "Doctor --only contains a repeated finding key",
                ));
            }
            Ok((key.to_owned(), digest.to_owned()))
        })
        .collect()
}

pub(super) fn valid_digest(value: &str) -> bool {
    value.strip_prefix("sha256:").is_some_and(|hex| {
        hex.len() == 64
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}
