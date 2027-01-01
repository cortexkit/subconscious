use super::*;
use subc_control::{
    computer::{ComputerNotesReply, ComputerNotesRequest, MAX_NOTES_BYTES},
    UpgradeCheckReport,
};

const NO_UPDATE: (&str, &str) = ("no_update", "There's nothing to update for this part.");
const TOO_LARGE: (&str, &str) = (
    "computer_notes_too_large",
    "The notes for this part don't fit.",
);

impl ControlHandler {
    pub(super) fn computer_notes(&self, frame: Frame) -> Result<Vec<Frame>, RouterError> {
        let Ok(request) = serde_json::from_slice::<ComputerNotesRequest>(&frame.body) else {
            return Ok(vec![control_error_frame(
                &frame,
                "invalid_control_body",
                "malformed computer.notes",
            )?]);
        };
        let status = self.updates.status(false);
        match reply(status.status.report.as_ref(), &request.part) {
            Ok(reply) => Ok(vec![control_response_body_frame(
                &frame,
                &reply,
                ops::COMPUTER_NOTES,
            )?]),
            Err((code, sentence)) => Ok(vec![control_error_frame(&frame, code, sentence)?]),
        }
    }
}

fn reply(
    report: Option<&UpgradeCheckReport>,
    part: &str,
) -> Result<ComputerNotesReply, (&'static str, &'static str)> {
    let row = report
        .and_then(|report| report.updates.iter().find(|row| row.id == part))
        .ok_or(NO_UPDATE)?;
    let mut reply = ComputerNotesReply {
        part: row.id.clone(),
        from: row.from.clone(),
        to: row.to.clone(),
        changelog: row
            .extra
            .get("changelog")
            .filter(|notes| notes.is_object())
            .cloned(),
        changelog_in: row.changelog_in().map(str::to_owned),
    };
    while serde_json::to_vec(&reply).map_or(true, |bytes| bytes.len() > MAX_NOTES_BYTES) {
        let notes = reply
            .changelog
            .as_mut()
            .and_then(Value::as_object_mut)
            .ok_or(TOO_LARGE)?;
        let removed = notes
            .get_mut("entries")
            .and_then(Value::as_array_mut)
            .and_then(Vec::pop);
        if removed.is_none() {
            return Err(TOO_LARGE);
        }
        // The check writes newest first. Removing the whole entry also takes
        // out any translations carried alongside that version's notes.
        notes.insert("earlier_missing".into(), true.into());
    }
    Ok(reply)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::computer::tests::{compare, report, row};

    fn notes_row() -> Value {
        let mut row = row();
        row["from"] = "1.0.0".into();
        row.as_object_mut().unwrap().remove("changelog_in");
        row["changelog"] = json!({"entries":[
            {"version":"2.0.0","published_at":"2027-01-01T04:30:00Z","notes":"The latest release adds an overview."},
            {"version":"1.1.0","published_at":"2026-12-01T04:30:00Z","notes":"An older release adds a detail."},
        ]});
        row
    }

    fn link_row() -> Value {
        let mut row = row();
        row["id"] = "widget".into();
        row["name"] = "Widget".into();
        row["changelog_in"] = "example".into();
        row.as_object_mut().unwrap().remove("changelog");
        row
    }

    #[test]
    fn computer_notes_matches_updates_status_and_refuses_unknown_rows() {
        let status = subc_control::UpdatesStatus::new(Some(report(vec![notes_row()])), false);
        let updates = serde_json::to_value(&status).unwrap();
        let expected = &updates["report"]["updates"][0];
        let notes =
            serde_json::to_value(reply(status.report.as_ref(), "example").unwrap()).unwrap();
        assert_eq!(notes["part"], "example");
        for field in ["from", "to", "changelog", "changelog_in", "earlier_missing"] {
            assert_eq!(notes.get(field), expected.get(field), "{field}");
        }
        assert_eq!(reply(status.report.as_ref(), "missing"), Err(NO_UPDATE));
        let link = serde_json::to_value(
            reply(Some(&report(vec![notes_row(), link_row()])), "widget").unwrap(),
        )
        .unwrap();
        assert_eq!(link["changelog_in"], "example");
        assert!(link.get("changelog").is_none());
    }

    #[test]
    fn computer_notes_vectors_keep_the_newest_entries_under_the_cap() {
        let normal =
            serde_json::to_value(reply(Some(&report(vec![notes_row()])), "example").unwrap())
                .unwrap();
        let mut large = notes_row();
        large["changelog"]["entries"][1]["translations"] =
            json!({"fr":"é".repeat(MAX_NOTES_BYTES / 2)});
        assert!(serde_json::to_vec(&large).unwrap().len() > MAX_NOTES_BYTES);
        let trimmed =
            serde_json::to_value(reply(Some(&report(vec![large])), "example").unwrap()).unwrap();
        assert!(serde_json::to_vec(&trimmed).unwrap().len() <= MAX_NOTES_BYTES);
        assert_eq!(
            trimmed["changelog"]["entries"],
            json!([normal["changelog"]["entries"][0]])
        );
        assert_eq!(trimmed["changelog"]["earlier_missing"], true);
        let refusal = reply(None, "missing").unwrap_err();
        let request = json!({"op":"computer.notes", "part":"example"});
        let reference = reply(Some(&report(vec![notes_row(), link_row()])), "widget").unwrap();
        compare(
            "notes.json",
            &json!({"request":request, "reply":normal, "reference_request":{"op":"computer.notes", "part":"widget"},
            "reference_reply":reference, "cut_reply":trimmed,
            "refusal":{"code":refusal.0,"message":refusal.1}}),
        );
    }
}
