use std::collections::BTreeSet;

/// A choice in a terminal checklist. Dependencies refer to other row indexes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChecklistRow {
    pub name: String,
    pub detail: String,
    pub ticked: bool,
    pub locked: bool,
    pub requires: Vec<usize>,
}

/// The rows, cursor and last change in a multi-select setup question.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Checklist {
    pub title: String,
    pub body: Vec<String>,
    pub status: String,
    rows: Vec<ChecklistRow>,
    detail_lines: Vec<Vec<String>>,
    pub(super) selected: usize,
}

impl Checklist {
    pub fn new(title: &str, body: Vec<String>, rows: Vec<ChecklistRow>) -> Self {
        let selected = rows.iter().position(|row| !row.locked).unwrap_or(0);
        Self {
            title: title.into(),
            body,
            status: String::new(),
            rows,
            detail_lines: Vec::new(),
            selected,
        }
    }

    /// Shows explanations beneath their rows rather than on the same line.
    pub fn with_detail_lines(mut self, details: Vec<Vec<String>>) -> Self {
        self.detail_lines = details;
        self
    }

    pub(crate) fn detail_lines(&self, index: usize) -> &[String] {
        self.detail_lines.get(index).map_or(&[], Vec::as_slice)
    }

    pub fn rows(&self) -> &[ChecklistRow] {
        &self.rows
    }

    pub fn selected(&self) -> usize {
        self.selected
    }

    pub fn ticked(&self) -> Vec<usize> {
        self.rows
            .iter()
            .enumerate()
            .filter_map(|(index, row)| row.ticked.then_some(index))
            .collect()
    }

    pub(crate) fn needed_by(&self, index: usize) -> Option<String> {
        let row = &self.rows[index];
        if row.locked || !row.ticked {
            return None;
        }
        let needed = self
            .rows
            .iter()
            .enumerate()
            .filter(|&(other, row)| other != index && row.ticked && row.requires.contains(&index))
            .map(|(_, row)| row.name.as_str());
        let names = names(needed);
        (!names.is_empty()).then(|| format!("needed by {names}"))
    }

    /// Toggles the given row indexes in order, or leaves all ticks unchanged on error.
    pub fn toggle(&mut self, indexes: &[usize]) -> Result<String, String> {
        for &index in indexes {
            let row = self.rows.get(index).ok_or_else(|| self.number_hint())?;
            if row.locked {
                return Err(always_installed(row));
            }
        }
        let mut ticks: BTreeSet<_> = self.ticked().into_iter().collect();
        for &index in indexes {
            let mut pending = vec![index];
            if ticks.contains(&index) {
                while let Some(removed) = pending.pop() {
                    if ticks.remove(&removed) {
                        if self.rows[removed].locked {
                            return Err(always_installed(&self.rows[removed]));
                        }
                        pending.extend(
                            ticks
                                .iter()
                                .copied()
                                .filter(|&other| self.rows[other].requires.contains(&removed)),
                        );
                    }
                }
            } else {
                while let Some(added) = pending.pop() {
                    if let Some(row) = self.rows.get(added) {
                        if ticks.insert(added) {
                            pending.extend(row.requires.iter().copied());
                        }
                    }
                }
            }
        }
        let changed = |ticked| {
            names(self.rows.iter().enumerate().filter_map(|(i, row)| {
                (row.ticked != ticked && ticks.contains(&i) == ticked).then_some(row.name.as_str())
            }))
        };
        let (added, removed) = (changed(true), changed(false));
        for (index, row) in self.rows.iter_mut().enumerate() {
            row.ticked = ticks.contains(&index);
        }
        Ok(match (added.is_empty(), removed.is_empty()) {
            (false, false) => format!("Ticked: {added}. Unticked: {removed}."),
            (false, true) => format!("Ticked: {added}."),
            (true, false) => format!("Unticked: {removed}."),
            (true, true) => "Selection unchanged.".into(),
        })
    }

    pub fn number_hint(&self) -> String {
        format!("Enter a number from 1 to {}.", self.rows.len())
    }
}

fn always_installed(row: &ChecklistRow) -> String {
    format!("{} is always installed.", row.name)
}

fn names<'a>(mut labels: impl Iterator<Item = &'a str>) -> String {
    let mut names = labels.by_ref().take(5).collect::<Vec<_>>().join(", ");
    let remaining = labels.count();
    if remaining != 0 {
        names.push_str(&format!(", and {remaining} more"));
    }
    names
}
