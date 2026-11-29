//! Check what the on-disk service definition launches, not its other settings.

use std::io::Cursor;

use plist::{Dictionary, Value};
use roxmltree::{Document, Node};

use crate::setup::runtime::RuntimePlatform;

pub(super) fn check(
    platform: RuntimePlatform,
    actual: &[u8],
    expected: &str,
) -> Result<(), String> {
    fn text(bytes: &[u8]) -> Result<&str, String> {
        std::str::from_utf8(bytes)
            .map_err(|error| format!("is not readable as UTF-8 text: {error}"))
    }

    match platform {
        RuntimePlatform::Macos => macos(actual, expected.as_bytes())?,
        RuntimePlatform::Linux => {
            let actual = exec_start(text(actual)?)?;
            let expected = exec_start(expected)?;
            if actual != expected {
                return Err(format!(
                    "has ExecStart={actual}, not this install's ExecStart={expected}"
                ));
            }
        }
        RuntimePlatform::Windows => {
            let (command, arguments) = windows_start(text(actual)?)?;
            let (expected_command, expected_arguments) = windows_start(expected)?;
            check_program(&command, &expected_command)?;
            if arguments != expected_arguments {
                return Err(format!(
                    "passes {arguments:?}, not this install's startup arguments {expected_arguments:?}"
                ));
            }
        }
    }
    Ok(())
}

fn check_program(actual: &str, expected: &str) -> Result<(), String> {
    if actual == expected {
        Ok(())
    } else {
        Err(format!(
            "starts {actual:?}, not this install's {expected:?}"
        ))
    }
}

fn macos(actual: &[u8], expected: &[u8]) -> Result<(), String> {
    fn dictionary(bytes: &[u8]) -> Result<Dictionary, String> {
        match Value::from_reader(Cursor::new(bytes)) {
            Ok(Value::Dictionary(dict)) => Ok(dict),
            Ok(_) => Err("does not contain a LaunchAgent dictionary".into()),
            Err(error) => Err(format!("is not a readable property list: {error}")),
        }
    }

    fn label(dict: &Dictionary) -> Result<&str, String> {
        dict.get("Label")
            .and_then(Value::as_string)
            .ok_or_else(|| "does not have a text Label".into())
    }

    fn arguments(dict: &Dictionary) -> Result<Vec<&str>, String> {
        dict.get("ProgramArguments")
            .and_then(Value::as_array)
            .filter(|args| !args.is_empty())
            .and_then(|args| args.iter().map(Value::as_string).collect())
            .ok_or_else(|| "does not list a program and text arguments in ProgramArguments".into())
    }

    let actual = dictionary(actual)?;
    let expected = dictionary(expected)?;
    let actual_label = label(&actual)?;
    let expected_label = label(&expected)?;
    if actual_label != expected_label {
        return Err(format!(
            "has Label {actual_label:?}, not this install's {expected_label:?}"
        ));
    }
    let args = arguments(&actual)?;
    let expected_args = arguments(&expected)?;
    // launchd uses Program as the executable when present, even if argv[0] differs.
    if let Some(program) = actual.get("Program") {
        let program = program.as_string().ok_or("does not have a text Program")?;
        if program != expected_args[0] {
            return Err(format!(
                "sets Program to {program:?}, which starts it instead of this install's {:?}",
                expected_args[0]
            ));
        }
    }
    check_program(args[0], expected_args[0])?;
    if args != expected_args {
        return Err(match (&args[1..], &expected_args[1..]) {
            (["--config-store-root", store], ["--config-store-root", expected_store]) => {
                format!("uses config store {store:?}, not this install's {expected_store:?}")
            }
            (actual, expected) => {
                format!("passes {actual:?}, not this install's startup arguments {expected:?}")
            }
        });
    }
    Ok(())
}

fn exec_start(text: &str) -> Result<String, String> {
    fn trim(text: &str) -> &str {
        text.trim_matches([' ', '\t', '\r', '\n'])
    }

    let mut in_service = false;
    let mut commands = Vec::new();
    let mut continued = String::new();
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    // An empty line ends a continuation, as does the end of the file.
    for line in text.lines().chain(std::iter::once("")) {
        if trim(line).starts_with(['#', ';']) {
            continue;
        }
        // An unescaped trailing backslash joins the next non-comment line.
        let trailing_slashes = line.bytes().rev().take_while(|&byte| byte == b'\\').count();
        if !trailing_slashes.is_multiple_of(2) {
            continued.push_str(&line[..line.len() - 1]);
            continued.push(' ');
            continue;
        }
        continued.push_str(line);
        let line = trim(&continued);
        if let Some(section) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            in_service = section == "Service";
        } else if in_service {
            if let Some(("ExecStart", value)) =
                line.split_once('=').map(|(k, v)| (trim(k), trim(v)))
            {
                if value.is_empty() {
                    commands.clear();
                } else {
                    commands.push(value.to_owned());
                }
            }
        }
        continued.clear();
    }
    match commands.len() {
        0 => Err("does not have an ExecStart command in [Service]".into()),
        1 => Ok(commands.pop().unwrap()),
        _ => Err("has more than one ExecStart command in [Service]".into()),
    }
}

fn windows_start(text: &str) -> Result<(String, String), String> {
    const NS: &str = "http://schemas.microsoft.com/windows/2004/02/mit/task";

    fn child<'a, 'input>(node: Node<'a, 'input>, name: &str) -> Result<Node<'a, 'input>, String> {
        let mut children = node.children().filter(|node| node.has_tag_name((NS, name)));
        let first = children
            .next()
            .ok_or_else(|| format!("is missing {name} in its scheduled task"))?;
        if children.next().is_some() {
            return Err(format!("has more than one {name} in its scheduled task"));
        }
        Ok(first)
    }

    let document =
        Document::parse(text).map_err(|error| format!("is not readable task XML: {error}"))?;
    let task = document.root_element();
    if !task.has_tag_name((NS, "Task")) {
        return Err("does not contain a Windows scheduled task".into());
    }
    let exec = child(child(task, "Actions")?, "Exec")?;
    let text = |name| {
        let node = child(exec, name)?;
        if node.children().any(|part| part.is_element()) {
            return Err(format!("does not have text in the task's {name} element"));
        }
        Ok(node
            .children()
            .filter(Node::is_text)
            .filter_map(|part| part.text())
            .collect::<String>())
    };
    Ok((text("Command")?, text("Arguments")?))
}
