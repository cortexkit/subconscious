use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::process;

use super::super::ck_external::dispatch_external;
use super::super::{
    ck_hub, ck_setup_cli, ck_terminal_confirm, ck_upgrade_cli, ck_upgrade_in_place::staged,
    doctor_cli, inline_actions, machine_cli, setup,
};
use super::schema::{CommandSpec, OptionSpec, COMMANDS, GLOBALS, HELP, ROOT, VERSION};
use super::{discover_external_domains, is_builtin_domain, topic_help};

enum Early {
    Run,
    Print(String),
    Usage(String),
    ExternalHelp { domain: String, tail: Vec<OsString> },
}

fn specs() -> impl Iterator<Item = &'static CommandSpec> {
    COMMANDS
        .iter()
        .flat_map(|group| group.iter())
        .filter(|spec| super::CONNECT_OFFERED || !matches!(spec.path, "connect" | "disconnect"))
}

fn named_option(options: &'static [OptionSpec], name: &str) -> Option<&'static OptionSpec> {
    options.iter().find(|option| option.matches(name))
}

fn is_help(word: &str) -> bool {
    HELP.split('|').any(|alias| word == alias)
}

fn usage(path: &str, message: impl std::fmt::Display) -> Early {
    let space = if path.is_empty() { "" } else { " " };
    Early::Usage(format!("{message}. Run ck{space}{path} --help."))
}

fn render(spec: &CommandSpec) -> String {
    let path = spec.path;
    let command = if path.is_empty() {
        "ck".to_owned()
    } else {
        format!("ck {path}")
    };
    let children = specs().filter_map(|child| {
        let name = if path.is_empty() {
            child.path
        } else {
            child.path.strip_prefix(path)?.strip_prefix(' ')?
        };
        (!child.hidden && !name.contains(' ')).then_some((name, child.summary))
    });
    let mut text = format!("{command} — {}\n\nusage:\n  {command}", spec.summary);
    if !spec.arguments.is_empty() {
        let _ = write!(text, " {}", spec.arguments);
    }
    if !spec.options.is_empty() || spec.json {
        text.push_str(" [<options>]");
    }
    text.push('\n');

    let mut children = children.peekable();
    let external = if path.is_empty() {
        discover_external_domains()
    } else {
        Vec::new()
    };
    if children.peek().is_some() || !external.is_empty() {
        text.push_str("\ncommands:\n");
        for (name, summary) in children {
            let _ = writeln!(text, "  {name:<16} {summary}");
        }
        for domain in external {
            let _ = writeln!(text, "  {:<9} {}", domain.name, domain.headline);
        }
    }

    let mut options = spec
        .options
        .iter()
        .filter(|option| !option.hidden)
        .peekable();
    if options.peek().is_some() || spec.json {
        text.push_str("\noptions:\n");
        for option in options {
            let mut names = option.names.replace('|', ", ");
            if let Some(value) = option.value {
                let _ = if option.value_optional {
                    write!(names, " [<{value}>]")
                } else {
                    write!(names, " <{value}>")
                };
            }
            let _ = writeln!(text, "  {names:<16} {}", option.summary);
        }
        if spec.json {
            text.push_str("  --json           print JSON instead of text\n");
        }
    }
    if !spec.detail.is_empty() {
        let _ = write!(text, "\n{}", spec.detail.trim_end());
    }
    text.trim_end().to_owned()
}

fn by_path(path: &str) -> Option<&'static CommandSpec> {
    specs().find(|spec| spec.path == path)
}

// Match the path before validating options so errors name the leaf even when
// a global flag is between the verb and its domain.
fn command_path(domain: &str, tail: &[OsString]) -> Option<&'static CommandSpec> {
    let mut words = Vec::new();
    let mut args = tail.iter().peekable();
    while let Some(arg) = args.next() {
        if arg == "--subc" {
            if args.peek().is_some_and(|value| !is_flag(value)) {
                args.next();
            }
        } else if arg != "--json"
            && !(domain == "module" && matches!(arg.to_str(), Some("--wait" | "--no-wait")))
            && !(domain == "machine" && arg == "--verbose")
            && !is_help(&arg.to_string_lossy())
        {
            words.push(arg);
        }
    }

    specs()
        .filter_map(|spec| {
            let (head, rest) = spec.path.split_once(' ').unwrap_or((spec.path, ""));
            if head != domain {
                return None;
            }
            let parts = rest.split_whitespace();
            let count = parts.clone().count();
            let matches = if domain == "doctor" || rest.starts_with("--undo") {
                parts
                    .clone()
                    .all(|part| words.iter().any(|arg| *arg == part))
            } else {
                words.len() >= count && parts.zip(&words).all(|(part, arg)| *arg == part)
            };
            matches.then_some((count, spec))
        })
        .max_by_key(|(count, _)| *count)
        .map(|(_, spec)| spec)
}

fn is_flag(arg: &OsString) -> bool {
    let bytes = arg.as_encoded_bytes();
    bytes.starts_with(b"-") && bytes.len() > 1
}

/// The option's name without any `=value` part. Refusals name the option and
/// never echo what was typed after `=`: the value can be private (a report's
/// own words, a path, a token pasted by mistake).
fn option_name(arg: &OsString) -> String {
    let text = arg.to_string_lossy();
    match text.split_once('=') {
        Some((name, _)) => name.to_owned(),
        None => text.into_owned(),
    }
}

fn help_topic(tail: &[OsString]) -> Early {
    if tail.is_empty() {
        return Early::Print(render(&ROOT));
    }
    let topic = tail
        .iter()
        .map(|arg| arg.to_string_lossy())
        .collect::<Vec<_>>()
        .join(" ");
    if let Some(spec) = by_path(&topic) {
        Early::Print(render(spec))
    } else if tail.len() == 1
        && !matches!(topic.as_str(), "window" | "policy-root" | "uninstall")
        && is_builtin_domain(&topic)
    {
        Early::Print(topic_help(Some(&topic)))
    } else if let Some(flag) = tail.iter().find(|arg| is_flag(arg)) {
        usage(
            "help",
            format_args!("unknown option {:?}", option_name(flag)),
        )
    } else if let Some(domain) = tail[0].to_str().filter(|domain| !is_builtin_domain(domain)) {
        let mut tail = tail[1..].to_vec();
        tail.push("--help".into());
        Early::ExternalHelp {
            domain: domain.to_owned(),
            tail,
        }
    } else {
        usage("help", format_args!("unknown help topic {topic:?}"))
    }
}

fn command_word(arg: &OsString) -> String {
    let word = arg.to_string_lossy();
    if !word.is_empty()
        && word
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-._/:=".contains(&byte))
    {
        word.into_owned()
    } else {
        format!(
            "'{}'",
            word.escape_debug().to_string().replace('\'', "'\\''")
        )
    }
}

fn refuse_external_prefix(prefix: &[OsString], command: &[OsString]) -> Early {
    let command = command
        .iter()
        .map(command_word)
        .collect::<Vec<_>>()
        .join(" ");
    let mut args = prefix.iter();
    let mut messages = Vec::new();
    while let Some(flag) = args.next() {
        let flag = command_word(flag);
        let value = if flag == "--subc" {
            args.next()
                .map(|arg| format!(" {}", command_word(arg)))
                .unwrap_or_default()
        } else {
            String::new()
        };
        messages.push(format!(
            "ck: {flag} before a module command isn't passed to it; put it after: ck {command} {flag}{value}"
        ));
    }
    Early::Usage(messages.join("\n"))
}

/// Handle explicit help and reject malformed flags before an action can open
/// a connection, start a stream, or enter installer placement.
fn operator_request(argv: &[OsString]) -> Early {
    let mut index = 0;
    let mut json = false;
    let mut wait = None;
    while let Some(arg) = argv.get(index).filter(|arg| is_flag(arg)) {
        let name = arg.to_string_lossy();
        match name.as_ref() {
            "--subc" => {
                if argv.get(index + 1).is_none_or(is_flag) {
                    return usage("", "--subc requires a value");
                }
                index += 1;
            }
            "--json" => json = true,
            "--verbose" => (),
            "--wait" | "--no-wait" => {
                if let Err(error) = inline_actions::set_wait(&mut wait, name == "--wait") {
                    return usage("", error);
                }
            }
            "--ck-build-shape" | "--ck-cli-face-reserved-names" | "--ck-domain" => {
                return Early::Run;
            }
            arg if is_help(arg) => {
                return if json && wait == Some(true) {
                    usage("", "--wait cannot be used with --json")
                } else {
                    Early::Print(render(&ROOT))
                };
            }
            arg if VERSION.split('|').any(|alias| arg == alias) => {
                if json || argv[index + 1..].iter().any(|arg| arg == "--json") {
                    return usage("", "--json is not supported for ck --version");
                }
                return Early::Run;
            }
            _ => return usage("", format_args!("unknown flag '{}'", option_name(arg))),
        }
        index += 1;
    }

    let Some(domain_arg) = argv.get(index) else {
        return if json {
            usage(
                "",
                if wait == Some(true) {
                    "--wait cannot be used with --json"
                } else {
                    "--json needs a command"
                },
            )
        } else {
            Early::Run
        };
    };
    let Some(domain) = domain_arg.to_str() else {
        return Early::Run;
    };
    let tail = &argv[index + 1..];
    if domain == "connect" && !super::CONNECT_OFFERED {
        return Early::Run;
    }
    let Some(spec) = command_path(domain, tail) else {
        if index != 0 && !is_builtin_domain(domain) {
            return refuse_external_prefix(&argv[..index], &argv[index..]);
        }
        if !matches!(domain, "window" | "policy-root" | "uninstall")
            && is_builtin_domain(domain)
            && tail.iter().any(|arg| is_help(&arg.to_string_lossy()))
        {
            return Early::Print(topic_help(Some(domain)));
        }
        return Early::Run;
    };
    if tail.iter().any(|arg| is_help(&arg.to_string_lossy()))
        || (domain != "help"
            && spec.path == domain
            && tail.first().is_some_and(|arg| arg == "help"))
    {
        return Early::Print(render(spec));
    }

    let path = spec.path;
    let mut operands = Vec::new();
    let mut topic = Vec::new();
    let mut doctor_flags = BTreeSet::new();
    let mut args = tail.iter().peekable();
    while let Some(arg) = args.next() {
        if !is_flag(arg) {
            operands.push(arg.clone());
            if domain == "help" {
                topic.push(arg.clone());
            }
            continue;
        }
        let flag = arg.to_string_lossy();
        if flag == "--json" {
            json = true;
            continue;
        }
        if path == "setup join" && matches!(flag.as_ref(), "--continue" | "--retry") {
            continue;
        }
        if domain == "help" && flag != "--subc" {
            topic.push(arg.clone());
            continue;
        }
        if domain == "doctor" && flag != "--subc" && !doctor_flags.insert(flag.clone()) {
            return usage(
                path,
                format_args!("unknown or repeated doctor argument {:?}", option_name(arg)),
            );
        }
        let option = named_option(spec.options, &flag)
            .or_else(|| (flag == "--subc" && domain != "__install-bootstrap").then(|| &GLOBALS[0]));
        if let Some(option) = option {
            if option.value.is_some() {
                if args.peek().is_none_or(|value| is_flag(value)) {
                    if option.value_optional {
                        continue;
                    }
                    return usage(path, format_args!("{flag} requires a value"));
                }
                args.next();
            }
        } else if !(path.split_whitespace().skip(1).any(|word| flag == word)
            || (domain == "doctor"
                && !path.contains("--stream")
                && !path.contains("--preview")
                && matches!(flag.as_ref(), "--fix" | "--issue" | "--agent" | "--forget")))
        {
            let name = option_name(arg);
            return match named_option(spec.options, &name) {
                Some(option) if option.value.is_some() => usage(
                    path,
                    format_args!("write {name} <value>, not {name}=<value>"),
                ),
                Some(_) => usage(path, format_args!("{name} takes no value")),
                None => usage(path, format_args!("unknown option {name:?}")),
            };
        }
    }
    if json && !spec.json {
        if path == "doctor --issue" {
            return usage(path, "ck doctor --issue cannot be used with --json");
        }
        return usage(path, format_args!("--json is not supported for ck {path}"));
    }
    if domain == "help" {
        return help_topic(&topic);
    }
    if path == domain && matches!(spec.arguments, "<command>" | "[<command>]") {
        if let Some(operand) = operands.first() {
            return usage(path, format_args!("unknown command {operand:?}"));
        }
        if spec.arguments == "<command>" {
            return Early::Print(render(spec));
        }
    }
    Early::Run
}

pub(in super::super) async fn dispatch_early(argv: &[OsString], ckni: bool) {
    if let Some(code) = ck_upgrade_cli::keeper_invocation(argv).await {
        process::exit(code);
    }
    if let Some(invocation) = staged::invocation(argv) {
        ck_terminal_confirm::prepare_for_request();
        let code = staged::run(invocation).await;
        ck_terminal_confirm::finish();
        process::exit(code);
    }
    // Route setup streams before printing help or errors so even bad
    // arguments receive JSON lines.
    if let Some(code) = ck_setup_cli::stream_invocation(argv, ckni).await {
        process::exit(code);
    }
    if let Some(code) = ck_upgrade_cli::stream::invocation(argv, ckni).await {
        process::exit(code);
    }
    if let Some(code) = ck_hub::stream::invocation(argv, ckni).await {
        process::exit(code);
    }
    if let Some(code) = machine_cli::stream::invocation(argv, ckni).await {
        process::exit(code);
    }
    if !ckni {
        if let Some(code) = subc_core::restore::dispatch(
            argv.get(1..).unwrap_or_default(),
            ck_terminal_confirm::prepare_for_request,
        )
        .await
        {
            ck_terminal_confirm::finish();
            process::exit(code);
        }
    }
    let early = if ckni {
        Early::Run
    } else {
        operator_request(argv.get(1..).unwrap_or_default())
    };
    let usage = match early {
        Early::Run => None,
        Early::Print(text) => {
            println!("{text}");
            process::exit(0);
        }
        Early::Usage(message) => Some(message),
        Early::ExternalHelp { domain, tail } => match dispatch_external(&domain, &tail, false) {
            Ok(()) => process::exit(0),
            Err(error) => {
                eprintln!("{error}");
                process::exit(error.exit_code());
            }
        },
    };
    if let Some(result) = usage
        .is_none()
        .then(|| setup::bootstrap_entry(argv))
        .flatten()
    {
        process::exit(
            result
                .map_err(|error| eprintln!("{error}"))
                .map_or(1, |()| 0),
        );
    }
    // A doctor stream refusal belongs in its event stream, not on stderr.
    doctor_cli::exit_on_stream_invocation(argv, usage.as_deref());
    if let Some(message) = usage {
        eprintln!("{message}");
        process::exit(2);
    }
}
