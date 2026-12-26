//! Which changes of projects' settings files a person has still to be asked
//! about, and to which ones the person said no.
//!
//! Notes about who changed a file live in memory only. These rows keep what a
//! card needs after the service has started again: whose change it is, and
//! whether there was an answer. They decide about cards and nothing else, never
//! about which settings count. So a damaged file is the same as none.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use subc_config::Digest;
use subc_protocol::consent::ConfigPlanAuthor;

use super::edit_notes::{FileBytes, Who};

const FILE_NAME: &str = "project-settings-cards.json";

/// For all projects together. The oldest go first.
const ROWS_LIMIT: usize = 256;
/// A row stays small. More authors of one file are rare.
const AUTHORS_IN_A_ROW: usize = 8;
/// The file's size in bytes. `ROWS_LIMIT` rows always fit, so a larger file
/// wasn't written by this service and isn't read.
const FILE_LIMIT: u64 = 4 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Asked {
    /// The person has still to be asked.
    Due,
    /// The person kept the approved settings.
    Kept,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct ProjectChange {
    pub(super) project_id: String,
    pub(super) module_id: String,
    /// The digest of the file's bytes, never the bytes. `None` for a file that
    /// was removed.
    pub(super) contents: Option<Digest>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    authors: Vec<ConfigPlanAuthor>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    others: bool,
    pub(super) asked: Asked,
}

impl ProjectChange {
    fn new(project: &str, module: &str, contents: &FileBytes, who: &Who, asked: Asked) -> Self {
        let mut row = Self {
            project_id: project.into(),
            module_id: module.into(),
            contents: contents.clone(),
            authors: Vec::new(),
            others: false,
            asked,
        };
        row.name(who);
        row
    }

    fn is_of(&self, project: &str, module: &str) -> bool {
        self.project_id == project && self.module_id == module
    }

    fn name(&mut self, who: &Who) {
        self.others = who.others;
        self.authors = who
            .authors
            .iter()
            .take(AUTHORS_IN_A_ROW)
            .cloned()
            .map(|mut author| {
                // What an agent wrote about its command isn't its name.
                author.description = None;
                author
            })
            .collect();
    }

    pub(super) fn who(&self) -> Who {
        Who {
            authors: self.authors.clone(),
            others: self.others,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Stored {
    version: u32,
    changes: Vec<ProjectChange>,
}

const VERSION: u32 = 1;

/// The rows, the oldest first.
pub(super) struct ProjectChanges {
    path: PathBuf,
    rows: Vec<ProjectChange>,
    saved: Vec<ProjectChange>,
}

impl ProjectChanges {
    pub(super) fn read(directory: &Path) -> Self {
        let path = directory.join(FILE_NAME);
        let mut rows = read_rows(&path).unwrap_or_else(|error| {
            if error.kind() != io::ErrorKind::NotFound {
                tracing::warn!(path = %path.display(), %error, "the record of changed settings files of projects can't be read, so it starts anew");
            }
            Vec::new()
        });
        rows.drain(..rows.len().saturating_sub(ROWS_LIMIT));
        Self {
            path,
            saved: rows.clone(),
            rows,
        }
    }

    pub(super) fn rows(&self) -> &[ProjectChange] {
        &self.rows
    }

    pub(super) fn asked(&self, project: &str, module: &str, contents: &FileBytes) -> Option<Asked> {
        self.find(project, module, contents).map(|row| row.asked)
    }

    fn find(&self, project: &str, module: &str, contents: &FileBytes) -> Option<&ProjectChange> {
        self.rows
            .iter()
            .find(|row| row.is_of(project, module) && row.contents == *contents)
    }

    /// A person has to be asked about these contents, unless there was an answer
    /// about them already.
    pub(super) fn due(&mut self, project: &str, module: &str, contents: &FileBytes, who: &Who) {
        let known = self
            .rows
            .iter_mut()
            .find(|row| row.is_of(project, module) && row.contents == *contents);
        match known {
            // After a restart the notes name nobody, and the row still does.
            Some(row) if row.asked == Asked::Due && !who.authors.is_empty() => row.name(who),
            Some(_) => {}
            None => self.add(ProjectChange::new(
                project,
                module,
                contents,
                who,
                Asked::Due,
            )),
        }
    }

    /// The person kept the approved settings instead of these contents.
    pub(super) fn keep(&mut self, project: &str, module: &str, contents: &FileBytes) {
        let who = self
            .find(project, module, contents)
            .map(ProjectChange::who)
            .unwrap_or_default();
        self.forget(|row| row.is_of(project, module) && row.contents == *contents);
        self.add(ProjectChange::new(
            project,
            module,
            contents,
            &who,
            Asked::Kept,
        ));
    }

    fn add(&mut self, row: ProjectChange) {
        self.rows.push(row);
        if self.rows.len() > ROWS_LIMIT {
            self.rows.remove(0);
        }
    }

    pub(super) fn forget(&mut self, over: impl Fn(&ProjectChange) -> bool) {
        self.rows.retain(|row| !over(row));
    }

    /// Write the rows if they changed. After a failure the next call tries again.
    pub(super) fn save(&mut self) {
        if self.rows == self.saved {
            return;
        }
        match write_rows(&self.path, &self.rows) {
            Ok(()) => self.saved = self.rows.clone(),
            Err(error) => {
                tracing::debug!(path = %self.path.display(), %error, "the record of changed settings files of projects isn't written yet");
            }
        }
    }
}

fn read_rows(path: &Path) -> io::Result<Vec<ProjectChange>> {
    use io::Read;
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take(FILE_LIMIT + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > FILE_LIMIT {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "too large"));
    }
    let stored: Stored = serde_json::from_slice(&bytes)?;
    if stored.version != VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "written by another version of the service",
        ));
    }
    Ok(stored.changes)
}

fn write_rows(path: &Path, rows: &[ProjectChange]) -> io::Result<()> {
    use io::Write;
    if rows.is_empty() {
        return match fs::remove_file(path) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        };
    }
    let bytes = serde_json::to_vec(&Stored {
        version: VERSION,
        changes: rows.to_vec(),
    })?;
    // Only one service writes here. What an interrupted write left goes first.
    let temporary = path.with_extension("json.new");
    match fs::remove_file(&temporary) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let mut file = create_owner_only(&temporary)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    drop(file);
    subc_os::durable_replace(&temporary, path).map_err(io::Error::other)
}

#[cfg(windows)]
fn create_owner_only(path: &Path) -> io::Result<fs::File> {
    subc_os::windows_acl::create_private_file(path)
}

#[cfg(not(windows))]
fn create_owner_only(path: &Path) -> io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

#[cfg(test)]
#[path = "project_changes_tests.rs"]
mod tests;
