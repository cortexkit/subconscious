use std::io::{self, BufRead, IsTerminal, Write};

use super::super::{
    format_json_output,
    join::{Stop, Terminal},
    message, output_line, terminal_safe_string, CkError, Output,
};
use super::report::{Category, Item, Report, MOVED_FILES};
use super::{parts_not_paused, Choices, Front, Paused, Phase, Preview};
use serde_json::{json, Value};

pub(super) fn interactive(output: &Output<'_, impl Write, impl Write>) -> bool {
    !output.json_output.enabled
        && !output.json_output.ckni
        && io::stdin().is_terminal()
        && io::stdout().is_terminal()
}

pub(super) fn escaped_names(names: &[String]) -> String {
    names
        .iter()
        .map(|name| terminal_safe_string(name))
        .collect::<Vec<_>>()
        .join(", ")
}

/// What to do when parts on this computer hold up the permissions as well.
/// Waiting for the other computers alone wouldn't help then.
pub(super) fn blocked_sentence(parts: &[String]) -> Option<String> {
    (!parts.is_empty()).then(|| {
        format!(
            "{} yet, so update CortexKit here with `ck upgrade`.",
            terminal_safe_string(&parts_not_paused(parts))
        )
    })
}

pub(super) fn output_json(
    output: &mut Output<'_, impl Write, impl Write>,
    value: Value,
) -> Result<(), CkError> {
    let value = output.json_output.value(&value);
    output_line(output.out, format_args!("{}", format_json_output(&value)?))
}

pub(super) fn permissions_note(
    out: &mut impl Write,
    report: &Report,
    offline: &[String],
) -> Result<(), CkError> {
    if let Some(note) = &report.permission_witnesses_note {
        output_line(out, format_args!("{}", terminal_safe_string(note)))?;
    }
    if !offline.is_empty() {
        output_line(
            out,
            format_args!(
                "Permissions stay paused until these computers have reported: {}.",
                escaped_names(offline)
            ),
        )?;
    }
    Ok(())
}

fn subject(item: &Item) -> String {
    let kind = item.subject.kind();
    item.subject
        .name
        .as_deref()
        .filter(|name| !name.trim().is_empty())
        .map_or_else(
            || format!("{kind} without a name"),
            |name| format!("{kind} \"{}\"", terminal_safe_string(name)),
        )
}

fn group<'a>(
    out: &mut impl Write,
    title: &str,
    origin: &str,
    items: impl Iterator<Item = &'a Item>,
    more: usize,
) -> Result<bool, CkError> {
    let mut items = items.peekable();
    if items.peek().is_none() && more == 0 {
        return Ok(false);
    }
    output_line(out, format_args!("{title}"))?;
    for item in items.by_ref().take(20) {
        let sign = match item.action.as_str() {
            "added" => "+",
            "removed" | "retired" | "deleted" => "-",
            "changed" => "~",
            _ => "?",
        };
        let name = subject(item);
        let renamed = item.renamed_to.as_ref().map_or_else(String::new, |name| {
            format!(
                " (called \"{}\" there, because the name is taken)",
                terminal_safe_string(name)
            )
        });
        let from = item.writer(origin).map_or_else(String::new, |name| {
            format!(" (from \"{}\")", terminal_safe_string(name))
        });
        output_line(out, format_args!("{sign} {name}{renamed}{from}"))?;
    }
    let more = more + items.count();
    if more > 0 {
        output_line(out, format_args!("and {more} more"))?;
    }
    Ok(true)
}

pub(in super::super) fn preview(out: &mut impl Write, view: Preview<'_>) -> Result<(), CkError> {
    let Preview {
        report,
        previous,
        blockers,
        earlier,
        ..
    } = view;
    let introduction = if previous.is_some() {
        super::CHANGED
    } else {
        report.cause.sentence(earlier)
    };
    output_line(out, format_args!("{introduction}"))?;
    for (category, title) in [
        (Category::OwnChange, "Keep from this computer"),
        (Category::OwnDestructive, "Removals made here"),
        (
            Category::OtherComputerChange,
            "From other computers, not kept",
        ),
        (Category::Review, "Changes to review"),
    ] {
        if group(
            out,
            title,
            &report.origin,
            report.visible(previous, category),
            0,
        )? && category == Category::OtherComputerChange
        {
            output_line(out, format_args!("{MOVED_FILES}"))?;
        }
    }
    group(
        out,
        if earlier {
            "Added from an earlier state of this computer"
        } else {
            "Added from your main computer"
        },
        &report.origin,
        report.added(previous),
        report.added_more(previous),
    )?;
    for blocker in blockers {
        output_line(out, format_args!("{}", terminal_safe_string(blocker)))?;
    }
    Ok(())
}

fn ask(input: &mut impl BufRead, out: &mut impl Write, question: &str) -> Result<String, Stop> {
    output_line(out, format_args!("{question}")).map_err(Stop::Output)?;
    out.flush().map_err(io_error)?;
    let mut answer = String::new();
    if input.read_line(&mut answer).map_err(io_error)? == 0 {
        return Err(Stop::NotNow);
    }
    Ok(answer.trim().to_ascii_lowercase())
}

fn io_error(error: io::Error) -> Stop {
    Stop::Output(message(error.to_string()))
}

fn yes(input: &mut impl BufRead, out: &mut impl Write, question: &str) -> Result<(), Stop> {
    loop {
        match ask(input, out, question)?.as_str() {
            "yes" | "y" => return Ok(()),
            "" | "no" | "n" => return Err(Stop::NotNow),
            _ => (),
        }
    }
}

fn select_item(
    input: &mut impl BufRead,
    out: &mut impl Write,
    item: &Item,
) -> Result<String, Stop> {
    let subject = subject(item);
    if item.category == Category::OwnDestructive
        && item.selection("apply_again").is_some()
        && item.selection("leave").is_some()
    {
        let question = item.destructive_question(&subject);
        loop {
            match ask(input, out, &question)?.as_str() {
                "yes" => return Ok("apply_again".into()),
                "no" => return Ok("leave".into()),
                _ => (),
            }
        }
    }
    let choices: Vec<_> = item.choices().collect();
    if choices.is_empty()
        || choices
            .iter()
            .any(|choice| item.selection(choice).is_none())
    {
        return Err(super::super::refusal::split_blocked(
            super::BLOCKED,
            "unknown",
        ));
    }
    let labels: Vec<_> = choices
        .iter()
        .map(|choice| {
            if *choice == "apply_again" {
                "apply again"
            } else {
                choice
            }
        })
        .collect();
    let question = format!("What should happen to {subject}? [{}]", labels.join("/"));
    loop {
        let answer = ask(input, out, &question)?;
        if answer.is_empty() && item.category == Category::Review {
            return Err(Stop::NotNow);
        }
        let answer = if answer == "apply again" {
            "apply_again".into()
        } else {
            answer
        };
        if choices.contains(&answer.as_str()) {
            return Ok(answer);
        }
    }
}

pub(in super::super) fn ask_split(
    input: &mut impl BufRead,
    out: &mut impl Write,
    report: &Report,
    mut answers: Choices,
    offline: &[String],
) -> Result<Choices, Stop> {
    let keep: Vec<_> = report
        .items
        .iter()
        .filter(|item| {
            item.category == Category::OwnChange && !answers.contains_key(&item.entry_id)
        })
        .collect();
    if !keep.is_empty() {
        let count = keep.len();
        let noun = if count == 1 { "item" } else { "items" };
        let question = format!("Keep the {count} {noun} from this computer? [Y/n/choose]");
        loop {
            let choice = match ask(input, out, &question)?.as_str() {
                "" | "y" | "yes" => Some("keep"),
                "n" | "no" => Some("leave"),
                "choose" => None,
                _ => continue,
            };
            for item in keep {
                let choice = match choice.filter(|choice| item.selection(choice).is_some()) {
                    Some(choice) => choice.to_owned(),
                    None => select_item(input, out, item)?,
                };
                answers.insert(item.entry_id.clone(), choice);
            }
            break;
        }
    }
    for item in &report.items {
        if item.required() && !answers.contains_key(&item.entry_id) {
            answers.insert(item.entry_id.clone(), select_item(input, out, item)?);
        }
    }
    permissions_note(out, report, offline).map_err(Stop::Output)?;
    yes(
        input,
        out,
        "Sync this computer again? A copy of what it has now is kept. [y/N]",
    )?;
    Ok(answers)
}

impl<O: Write, E: Write> Front for Terminal<'_, O, E> {
    fn preview_split(&mut self, view: Preview<'_>) -> Result<(), Stop> {
        if self.output.json_output.enabled || self.output.json_output.ckni {
            let split = view.report.event(view);
            return output_json(&mut self.output, json!({"split": split})).map_err(Stop::Output);
        }
        let read_only = self.split_read_only();
        let report = view.report;
        let offline = view.offline;
        preview(self.output.out, view).map_err(Stop::Output)?;
        if read_only {
            permissions_note(self.output.out, report, offline).map_err(Stop::Output)?;
        }
        self.output.out.flush().map_err(io_error)
    }

    fn ask_split(
        &mut self,
        report: &Report,
        retained: Choices,
        offline: &[String],
    ) -> Result<Choices, Stop> {
        ask_split(
            &mut io::stdin().lock(),
            self.output.out,
            report,
            retained,
            offline,
        )
    }

    fn ask_remove_again(&mut self, name: &str, _: &str) -> Result<(), Stop> {
        yes(
            &mut io::stdin().lock(),
            self.output.out,
            &format!("Remove \"{}\" again now? [y/N]", terminal_safe_string(name)),
        )
    }

    fn split_phase(&mut self, phase: Phase<'_>, counts: Option<(u64, u64)>) -> Result<(), Stop> {
        if self.output.json_output.enabled || self.output.json_output.ckni {
            return Ok(());
        }
        let (_, text) = phase.description();
        let text = terminal_safe_string(&text);
        let out = &mut self.output.err;
        if let Some((done, total)) = counts {
            output_line(out, format_args!("{text} {done} of {total}"))
        } else {
            output_line(out, format_args!("{text}"))
        }
        .map_err(Stop::Output)
    }

    fn split_done(&mut self, backup: &str, paused: Option<Paused<'_>>) -> Result<(), Stop> {
        if self.output.json_output.enabled || self.output.json_output.ckni {
            let mut value = json!({"result":"joined_again", "backup_path":backup,
                "permissions": if paused.is_some() { "paused" } else { "on" },
                "offline": paused.map(|paused| paused.offline)});
            if let Some(paused) = paused.filter(|paused| !paused.blocked_parts.is_empty()) {
                value["blocked_parts"] = json!(paused.blocked_parts);
            }
            return output_json(&mut self.output, value).map_err(Stop::Output);
        }
        let out = &mut self.output.out;
        if let Some(Paused { offline, only_here, blocked_parts }) = paused {
            let until = if only_here { "until this computer has reported too".into() }
                else if offline.is_empty() { "until the other computers have reported".into() }
                else { format!("until {} {} reported", escaped_names(offline), if offline.len() == 1 { "has" } else { "have" }) };
            let blocked = blocked_sentence(blocked_parts)
                .map_or_else(String::new, |sentence| format!("{sentence} "));
            output_line(out, format_args!("In sync again. Permissions stay paused {until}. {blocked}Resume now: ck hub join --resume-permissions"))
        } else {
            output_line(out, format_args!("In sync again. What this computer had before is kept at {}.", terminal_safe_string(backup)))
        }.map_err(Stop::Output)
    }

    fn split_interrupted(&mut self) -> Result<(), Stop> {
        output_line(
            self.output.err,
            format_args!("Stopped looking. Syncing goes on without this command."),
        )
        .map_err(Stop::Output)
    }

    fn split_read_only(&self) -> bool {
        !interactive(&self.output)
    }
}
