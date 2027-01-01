//! What a person at a terminal sees while an update downloads. On a slow
//! connection that takes minutes, and nothing else is printed in that time.

use std::io::{self, IsTerminal as _, Write};

use subc_core::{
    setup::{presentation::rough_size, restart_wait::elapsed, BackupProgress},
    window::UndoStep,
};

/// One line that is written over again, or only its first form where stdout
/// isn't a terminal.
pub(super) struct Downloads<W: Write> {
    out: W,
    terminal: bool,
    /// How much of each part is there, and how large it is.
    parts: Vec<(u64, u64)>,
    shown: String,
}

impl Downloads<io::Stdout> {
    pub(super) fn at_stdout(sizes: impl IntoIterator<Item = u64>) -> Self {
        let stdout = io::stdout();
        let terminal = stdout.is_terminal();
        Self::new(stdout, terminal, sizes)
    }
}

impl<W: Write> Downloads<W> {
    fn new(out: W, terminal: bool, sizes: impl IntoIterator<Item = u64>) -> Self {
        let mut downloads = Self {
            out,
            terminal,
            parts: sizes.into_iter().map(|size| (0, size)).collect(),
            shown: String::new(),
        };
        let total = downloads.total();
        if total > 0 {
            downloads.show(format!("Downloading {}.", rough_size(total)));
            if !terminal {
                downloads.end_line();
            }
        }
        downloads
    }

    fn total(&self) -> u64 {
        self.parts.iter().map(|(_, size)| size).sum()
    }

    pub(super) fn part(&mut self, part: usize, done: u64, size: u64) {
        let Some(row) = self.parts.get_mut(part) else {
            return;
        };
        *row = (done, size);
        if self.terminal {
            let done = self.parts.iter().map(|(done, _)| done).sum();
            let text = format!(
                "Downloading: {} of {}.",
                rough_size(done),
                rough_size(self.total())
            );
            self.show(text);
        }
    }

    /// A line of its own. What is there already is shown again below it.
    pub(super) fn say(&mut self, sentence: &str) {
        elapsed::heard();
        if self.terminal && !self.shown.is_empty() {
            self.end_line();
            self.shown.clear();
        }
        let _ = writeln!(self.out, "{sentence}");
    }

    /// Everything is there, or a download failed. The next line starts anew.
    pub(super) fn end(mut self, complete: bool) {
        if self.terminal && !self.shown.is_empty() {
            if complete {
                self.show(format!("Downloaded {}.", rough_size(self.total())));
            }
            self.end_line();
        }
    }

    /// What the terminal shows is never worth failing an update for.
    fn show(&mut self, text: String) {
        if self.shown != text {
            if self.terminal {
                elapsed::heard_inline();
            } else {
                elapsed::heard();
            }
        }
        overwrite(&mut self.out, &mut self.shown, text);
    }

    fn end_line(&mut self) {
        elapsed::heard();
        let _ = writeln!(self.out);
    }
}

pub(super) struct Backup {
    out: io::Stdout,
    terminal: bool,
    shown: String,
    started: bool,
}

impl Backup {
    pub(super) fn at_stdout() -> Self {
        let out = io::stdout();
        Self {
            terminal: out.is_terminal(),
            out,
            shown: String::new(),
            started: false,
        }
    }

    pub(super) fn progress(&mut self, progress: BackupProgress) {
        let total = rough_size(progress.total_bytes);
        if let Some(elapsed_ms) = progress.elapsed_ms {
            let seconds = elapsed_ms as f64 / 1000.0;
            let text = format!("Saved a backup of {total} in {seconds:.1} s.");
            if self.terminal {
                if self.shown != text {
                    elapsed::heard();
                }
                overwrite(&mut self.out, &mut self.shown, text);
                let _ = writeln!(self.out);
                self.shown.clear();
            } else {
                let _ = writeln!(self.out, "{text}");
            }
        } else if self.terminal {
            let done = rough_size(progress.done_bytes);
            let part = progress.component.map_or("", |component| {
                component.display_name().unwrap_or(component.label())
            });
            let text = if part.is_empty() {
                format!("Saving a backup: {done} of {total}.")
            } else {
                format!("Saving a backup: {done} of {total} ({part}).")
            };
            if self.shown != text {
                elapsed::heard_inline();
            }
            overwrite(&mut self.out, &mut self.shown, text);
        } else if !self.started {
            elapsed::heard();
            let _ = writeln!(self.out, "Saving a backup of {total}.");
            let _ = self.out.flush();
        }
        self.started = true;
    }
}

impl Drop for Backup {
    fn drop(&mut self) {
        if !self.shown.is_empty() {
            elapsed::heard();
            let _ = writeln!(self.out);
        }
    }
}

/// The steps of an undo at a terminal. The count of files is one line that is
/// written over again.
pub(super) struct Steps<W: Write> {
    out: W,
    shown: String,
}

impl<W: Write> Steps<W> {
    pub(super) fn new(out: W) -> Self {
        Self {
            out,
            shown: String::new(),
        }
    }

    pub(super) fn show(&mut self, step: UndoStep) {
        let line = match step {
            UndoStep::Restoring { current, total } => {
                let text =
                    format!("Putting the earlier versions and files back ({current} of {total}).");
                elapsed::heard_inline();
                overwrite(&mut self.out, &mut self.shown, text);
                return;
            }
            UndoStep::Stopping => "Stopping CortexKit.",
            UndoStep::Starting => "Starting CortexKit.",
            UndoStep::HandingBack => "Handing CortexKit back to the earlier version.",
            UndoStep::WaitingForHealth => "Waiting for CortexKit's parts to be healthy.",
            _ => return,
        };
        self.end();
        elapsed::heard();
        let _ = writeln!(self.out, "{line}");
    }

    pub(super) fn end(&mut self) {
        if !self.shown.is_empty() {
            let _ = writeln!(self.out);
            self.shown.clear();
        }
    }
}

fn overwrite(out: &mut impl Write, shown: &mut String, text: String) {
    if text == *shown {
        return;
    }
    let start = if shown.is_empty() { "" } else { "\r" };
    // Spaces cover what a longer text left behind.
    let _ = write!(out, "{start}{text:<width$}", width = shown.len());
    let _ = out.flush();
    *shown = text;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn printed(terminal: bool, sizes: &[u64], complete: bool, steps: &[(usize, u64)]) -> String {
        let mut out = Vec::new();
        let mut downloads = Downloads::new(&mut out, terminal, sizes.iter().copied());
        for &(part, done) in steps {
            downloads.part(part, done, sizes[part]);
        }
        downloads.end(complete);
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn a_terminal_shows_one_line_with_what_is_there_already() {
        let sizes = [34_000_000, 6_000_000];
        let steps = [(0, 10_000_000), (1, 6_000_000), (0, 34_000_000)];
        let text = printed(true, &sizes, true, &steps);
        let lines: Vec<_> = text.split('\r').map(str::trim_end).collect();
        assert_eq!(
            lines,
            [
                "Downloading 40 MB.",
                "Downloading: 10 MB of 40 MB.",
                "Downloading: 16 MB of 40 MB.",
                "Downloading: 40 MB of 40 MB.",
                "Downloaded 40 MB.",
            ]
        );
        assert_eq!(text.matches('\n').count(), 1);
        // Nothing of the longer line before it stays on the screen.
        assert!(text.ends_with(&format!("{:<28}\n", "Downloaded 40 MB.")));
    }

    #[test]
    fn a_log_file_gets_one_plain_line() {
        let text = printed(
            false,
            &[34_000_000],
            true,
            &[(0, 10_000_000), (0, 34_000_000)],
        );
        assert_eq!(text, "Downloading 34 MB.\n");
    }

    #[test]
    fn a_download_that_stands_still_says_so_on_a_line_of_its_own() {
        let said = |terminal| {
            let mut out = Vec::new();
            let mut downloads = Downloads::new(&mut out, terminal, [34_000_000]);
            downloads.part(0, 10_000_000, 34_000_000);
            downloads.say("The download stands still. Trying again.");
            downloads.part(0, 11_000_000, 34_000_000);
            downloads.end(false);
            String::from_utf8(out).unwrap()
        };
        assert_eq!(
            said(false),
            "Downloading 34 MB.\nThe download stands still. Trying again.\n"
        );
        assert!(said(true).ends_with(
            "10 MB of 34 MB.\nThe download stands still. Trying again.\nDownloading: 11 MB of 34 MB.\n"
        ));
    }

    #[test]
    fn an_undo_counts_its_files_on_one_line() {
        let mut out = Vec::new();
        let mut steps = Steps::new(&mut out);
        steps.show(UndoStep::Stopping);
        for current in 1..=3 {
            steps.show(UndoStep::Restoring { current, total: 3 });
        }
        steps.show(UndoStep::Starting);
        steps.end();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "Stopping CortexKit.\nPutting the earlier versions and files back (1 of 3).\rPutting the earlier versions and files back (2 of 3).\rPutting the earlier versions and files back (3 of 3).\nStarting CortexKit.\n"
        );
    }

    #[test]
    fn a_failed_download_leaves_a_new_line_for_its_reason() {
        let text = printed(true, &[34_000_000], false, &[(0, 10_000_000)]);
        assert!(text.ends_with("Downloading: 10 MB of 34 MB.\n"), "{text:?}");
        assert_eq!(printed(true, &[], true, &[]), "");
    }
}
