//! Prepares every app edit before publishing any of them. The file pins make
//! repeats safe: an interrupted switch can recognize either its old bytes or
//! its own new bytes, but cannot take ownership of someone else's edit.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use super::entries::{self, App, BackAction, Fingerprint, Parts, Record, Refusal};

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Target {
    pub(super) app: App,
    pub(super) settings: PathBuf,
    pub(super) source: String,
    pub(super) parts: Parts,
    pub(super) pin: Option<Fingerprint>,
}

#[derive(Deserialize, Serialize)]
pub(super) struct Edit {
    pub(super) target: Target,
    pub(super) record: Record,
}

#[derive(Debug)]
pub(super) struct Problem {
    pub(super) path: PathBuf,
    pub(super) reason: Refusal,
}

impl Target {
    fn problem(&self, reason: Refusal) -> Problem {
        Problem {
            path: self.settings.clone(),
            reason,
        }
    }

    fn read(&self) -> Result<Option<Vec<u8>>, Problem> {
        entries::read(&self.settings).map_err(|error| self.problem(error))
    }

    pub(super) fn prepare(self) -> Result<Edit, Problem> {
        let current = self.read()?;
        if pin(current.as_deref()) != self.pin {
            return Err(self.problem(Refusal::Changed));
        }
        let new = serde_json::Value::String(self.source.clone()).to_string();
        let switch = entries::plan_switch(current.as_deref(), self.app, &new, &self.parts)
            .map_err(|error| self.problem(error))?;
        Ok(Edit {
            target: self,
            record: switch.record,
        })
    }
}

pub(super) fn pin(bytes: Option<&[u8]>) -> Option<Fingerprint> {
    bytes.map(entries::fingerprint)
}

impl Edit {
    fn verify(&self) -> Result<Option<Vec<u8>>, Problem> {
        let current = self.target.read()?;
        let before = pin(current.as_deref());
        if before == self.target.pin || before == Some(self.record.installed_file()) {
            Ok(current)
        } else {
            Err(self.target.problem(Refusal::Changed))
        }
    }

    fn apply(&self, current: Option<&[u8]>) -> Result<(), Problem> {
        if pin(current) == Some(self.record.installed_file()) {
            return Ok(());
        }
        let new = serde_json::Value::String(self.target.source.clone()).to_string();
        let switch = entries::plan_switch(current, self.target.app, &new, &self.target.parts)
            .map_err(|error| self.target.problem(error))?;
        if switch.record.installed_file() != self.record.installed_file() {
            return Err(self.target.problem(Refusal::Changed));
        }
        entries::apply(&self.target.settings, current, &switch.text)
            .map_err(|error| self.target.problem(error))
    }

    pub(super) fn undo(&self) -> Result<(), Problem> {
        let current = self.verify()?;
        let bytes = current.as_deref();
        if pin(bytes) == self.target.pin {
            return Ok(());
        }
        let back =
            entries::plan_back(bytes, &self.record).map_err(|error| self.target.problem(error))?;
        let path = &self.target.settings;
        match back.action {
            BackAction::Write(text) if pin(Some(text.as_bytes())) == self.target.pin => {
                entries::apply(path, bytes, &text)
            }
            BackAction::Delete if self.target.pin.is_none() => {
                bytes.map_or(Ok(()), |bytes| entries::apply_delete(path, bytes))
            }
            _ => Err(Refusal::InvalidJsonc),
        }
        .map_err(|error| self.target.problem(error))
    }
}

/// A durable recovery record for the whole batch must already exist. On any
/// error, `undo` must run for all rows, including the row whose write errored.
pub(super) fn apply_all(edits: &[Edit]) -> Result<(), Problem> {
    let current = edits
        .iter()
        .map(Edit::verify)
        .collect::<Result<Vec<_>, _>>()?;
    for (edit, bytes) in edits.iter().zip(&current) {
        edit.apply(bytes.as_deref())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn round_trip_recognizes_each_side_of_publication_and_leaves_a_persons_edit_alone() {
        let dir = tempfile::tempdir().unwrap();
        let oc = dir.path().join("opencode.jsonc");
        let pi = dir.path().join("settings.json");
        let old = b"{\r\n // Keep this.\r\n \"plugins\": [\"@cortexkit/aft-opencode\"]\r\n}\r\n";
        fs::write(&oc, old).unwrap();
        let edits = vec![
            Target {
                app: App::OpenCode,
                settings: oc.clone(),
                source: "/plugin/opencode2".into(),
                parts: Parts {
                    aft: true,
                    ..Parts::default()
                },
                pin: pin(Some(old)),
            }
            .prepare()
            .unwrap(),
            Target {
                app: App::Pi,
                settings: pi.clone(),
                source: "/plugin/pi".into(),
                parts: Parts::default(),
                pin: None,
            }
            .prepare()
            .unwrap(),
        ];
        let bytes = serde_json::to_vec(&edits).unwrap();
        let reopened: Vec<Edit> = serde_json::from_slice(&bytes).unwrap();
        apply_all(&reopened).unwrap();
        apply_all(&reopened).unwrap();
        assert_ne!(fs::read(&oc).unwrap(), old);
        let person = b"{\"packages\":[\"/other\"]}";
        fs::write(&pi, person).unwrap();
        assert!(matches!(
            reopened[1].undo(),
            Err(Problem {
                reason: Refusal::Changed,
                ..
            })
        ));
        assert_eq!(fs::read(&pi).unwrap(), person);
        reopened[0].undo().unwrap();
        reopened[0].undo().unwrap();
        assert_eq!(fs::read(&oc).unwrap(), old);
        assert!(matches!(
            apply_all(&reopened),
            Err(Problem {
                reason: Refusal::Changed,
                ..
            })
        ));
        assert_eq!(fs::read(&oc).unwrap(), old);
    }

    #[test]
    fn a_damaged_inverse_does_not_overwrite_the_switched_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("opencode.jsonc");
        let old = br#"{"plugins":["@cortexkit/aft-opencode"]}"#;
        fs::write(&path, old).unwrap();
        let edit = Target {
            app: App::OpenCode,
            settings: path.clone(),
            source: "/plugin/opencode2".into(),
            parts: Parts {
                aft: true,
                ..Parts::default()
            },
            pin: pin(Some(old)),
        }
        .prepare()
        .unwrap();
        let mut damaged = serde_json::to_value(&edit).unwrap();
        apply_all(&[edit]).unwrap();
        let switched = fs::read(&path).unwrap();
        damaged["record"]["inverse"][0][1] = serde_json::json!(100_000);
        let reopened: Edit = serde_json::from_value(damaged).unwrap();
        assert!(matches!(
            reopened.undo(),
            Err(Problem {
                reason: Refusal::InvalidJsonc,
                ..
            })
        ));
        assert_eq!(fs::read(&path).unwrap(), switched);
    }
}
