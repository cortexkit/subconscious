use ck_ui::setup::Question;
use serde_json::json;
use subc_core::setup::presentation::{MapChoices, StreamQuestion};

use super::super::{join::Stop, stream::Events};
use super::{
    app_text, parts_not_paused, Choices, ComputerDetail, Front, Paused, Phase, Preview, Report,
};

impl Front for Events<'_> {
    fn preview_split(&mut self, view: Preview<'_>) -> Result<(), Stop> {
        self.stream.send("split", view.report.event(view));
        Ok(())
    }

    fn ask_split(
        &mut self,
        report: &Report,
        mut retained: Choices,
        _: &[String],
    ) -> Result<Choices, Stop> {
        let offered = report
            .items
            .iter()
            .filter(|item| item.interactive())
            .map(|item| {
                let choices = item
                    .choices()
                    .filter(|choice| item.selection(choice).is_some())
                    .map(str::to_owned)
                    .collect();
                (item.entry_id.clone(), choices)
            })
            .collect();
        let required = report
            .items
            .iter()
            .filter(|item| item.required() && !retained.contains_key(&item.entry_id))
            .map(|item| item.entry_id.clone())
            .collect();
        let answer = self
            .stream
            .confirm_map(
                json!({
                    "kind": "confirm_split",
                    "title": "Sync this computer again?",
                    "body": ["A copy of what this computer has now is kept."],
                    "choices": [
                        {"label":"Sync again", "detail":[], "tone":null},
                        {"label":"Not now", "detail":[], "tone":null}
                    ],
                    "selected": 1,
                    "leave": "Not now",
                    "retained": retained,
                }),
                MapChoices { offered, required },
            )
            .ok_or(Stop::NotNow)?;
        retained.extend(answer);
        Ok(retained)
    }

    fn ask_remove_again(&mut self, name: &str, fingerprint: &str) -> Result<(), Stop> {
        let title = format!("Remove \"{}\" again now?", app_text(name));
        let mut question = Question::new(&title, &[], &["Remove", "Not now"]);
        question.selected = 1;
        let computer = ComputerDetail::identified(name, fingerprint).map(|row| json!(row));
        match self.stream.ask_with_computer(
            question,
            StreamQuestion::new("remove_again", "Not now"),
            computer,
        ) {
            Some(0) => Ok(()),
            _ => Err(Stop::NotNow),
        }
    }

    fn split_phase(&mut self, phase: Phase<'_>, counts: Option<(u64, u64)>) -> Result<(), Stop> {
        let (kind, text) = phase.description();
        let mut fields = json!({"phase": kind, "text": text});
        if let Some((done, total)) = counts {
            fields["done"] = json!(done);
            fields["total"] = json!(total);
        }
        self.stream.send("phase", fields);
        if matches!(phase, Phase::Confirming | Phase::RemovingAgain) {
            self.stream.send(
                "prompt",
                json!({"sentence": "Verify it's you on this computer."}),
            );
        }
        Ok(())
    }

    fn split_started(&mut self) {
        self.split_started = true;
        self.stream.set_stop_fields(
            json!({"changed": self.changed, "text": "Stopped looking. Syncing goes on by itself."}),
        );
    }

    fn split_verified(&mut self) {
        self.stream.send("prompt_end", json!({}));
    }

    fn split_done(&mut self, backup: &str, paused: Option<Paused<'_>>) -> Result<(), Stop> {
        let mut fields = json!({"result": "joined_again", "backup_path": backup, "permissions": "on",
            "text": "In sync again. A copy of what this computer had before is kept."});
        if let Some(Paused {
            offline,
            only_here,
            blocked_parts,
        }) = paused
        {
            fields["permissions"] = json!("paused");
            fields["offline"] = json!(offline
                .iter()
                .map(|name| app_text(name))
                .collect::<Vec<_>>());
            let mut text = if only_here {
                "In sync again. Permissions stay paused until this computer has reported too."
            } else {
                "In sync again. Permissions stay paused until the other computers have reported."
            }
            .to_owned();
            if !blocked_parts.is_empty() {
                fields["blocked_parts"] = json!(blocked_parts);
                text.push_str(&format!(
                    " {} yet, so update CortexKit here.",
                    parts_not_paused(blocked_parts)
                ));
            }
            fields["text"] = json!(text);
        }
        self.stream.send("done", fields);
        Ok(())
    }

    fn split_read_only(&self) -> bool {
        false
    }
    fn split_is_stream(&self) -> bool {
        true
    }
}
