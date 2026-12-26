//! A file of lines that goes on after a failed write. The activity history and the
//! terminal journal are written through it.
//!
//! A write can break off in the middle of a line, for example on a full disk. The file is
//! then closed, and the next line opens it again: that ends the half line, so that it can't
//! swallow the line after it.

use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};

use cortexkit_log::{LineSink, Retention};

/// The shortest time between two tries to open the file again. Without it, a disk that
/// stays full would cost a try for every line.
const RETRY_MS: u64 = 5_000;

/// Times are milliseconds on the caller's monotonic clock.
pub(crate) struct LineFile {
    /// What the log calls it.
    name: &'static str,
    path: PathBuf,
    retention: Retention,
    sink: Option<LineSink>,
    /// The file isn't opened again before this time. A first failure after a while without
    /// one costs only the line that failed, because the next line may try at once.
    retry_at_ms: u64,
    /// The lines that couldn't be written since the last one that could.
    lost: u64,
}

impl LineFile {
    pub(crate) fn open(
        name: &'static str,
        path: PathBuf,
        retention: Retention,
        now_ms: u64,
    ) -> Self {
        let opened = open_sink(&path, retention);
        if let Err(error) = &opened {
            tracing::warn!(path = %path.display(), %error, "the {name} can't be opened; it is tried again");
        }
        Self {
            name,
            path,
            retention,
            retry_at_ms: if opened.is_ok() { 0 } else { now_ms + RETRY_MS },
            sink: opened.ok(),
            lost: 0,
        }
    }

    pub(crate) fn is_open(&self) -> bool {
        self.sink.is_some()
    }

    /// Opens the file again if a failure closed it. `Ok(true)` when this call opened it.
    pub(crate) fn ensure_open(&mut self, now_ms: u64) -> io::Result<bool> {
        if self.sink.is_some() {
            return Ok(false);
        }
        if now_ms < self.retry_at_ms {
            return Err(io::Error::other("closed after an earlier failure"));
        }
        self.retry_at_ms = now_ms + RETRY_MS;
        self.sink = Some(open_sink(&self.path, self.retention)?);
        Ok(true)
    }

    /// Goes on with another retention. After an error everything is as before.
    pub(crate) fn set_retention(&mut self, retention: Retention) -> io::Result<()> {
        self.sink = Some(open_sink(&self.path, retention)?);
        self.retention = retention;
        Ok(())
    }

    /// Writes one line. After an error the file is closed until [`Self::ensure_open`].
    pub(crate) fn write(&mut self, line: &[u8]) -> io::Result<()> {
        let sink = self
            .sink
            .as_mut()
            .ok_or_else(|| io::Error::other("the file isn't open"))?;
        #[cfg(test)]
        let written = full_disk::write(&self.path, line).and_then(|()| sink.write_line(line));
        #[cfg(not(test))]
        let written = sink.write_line(line);
        if let Err(error) = written {
            self.close();
            return Err(error);
        }
        if self.lost > 0 {
            tracing::warn!(
                path = %self.path.display(),
                lost = self.lost,
                "the {} can be written again; the lines since the failure are lost",
                self.name
            );
            self.lost = 0;
        }
        Ok(())
    }

    pub(crate) fn close(&mut self) {
        self.sink = None;
    }

    /// Counts a line that couldn't be written. The log names only the first one after a
    /// success, and [`Self::write`] says how many there were once a line is written again.
    pub(crate) fn lose(&mut self, what: &str, error: &io::Error) {
        if self.lost == 0 {
            tracing::warn!(
                path = %self.path.display(),
                what,
                %error,
                "a line of the {} couldn't be written; further ones are only counted",
                self.name
            );
        }
        self.lost += 1;
    }
}

fn open_sink(path: &Path, retention: Retention) -> io::Result<LineSink> {
    let mut sink = LineSink::open(path, retention)?;
    let torn = ends_in_a_half_line(path)?;
    #[cfg(test)]
    full_disk::open(path, torn)?;
    if torn {
        sink.write_line(b"")?;
    }
    Ok(sink)
}

fn ends_in_a_half_line(path: &Path) -> io::Result<bool> {
    let mut file = File::open(path)?;
    if file.metadata()?.len() == 0 {
        return Ok(false);
    }
    file.seek(SeekFrom::End(-1))?;
    let mut last = [0];
    file.read_exact(&mut last)?;
    Ok(last[0] != b'\n')
}

/// Makes the disk full for one file. Tests run in parallel, so each names its own file.
#[cfg(test)]
pub(crate) mod full_disk {
    use std::{
        collections::HashMap,
        io::{self, Write},
        path::{Path, PathBuf},
        sync::{Mutex, MutexGuard},
    };

    /// The full files, each with the number of times it was opened since.
    static FULL: Mutex<Option<HashMap<PathBuf, u64>>> = Mutex::new(None);

    fn full() -> MutexGuard<'static, Option<HashMap<PathBuf, u64>>> {
        FULL.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn fill(path: &Path) {
        full().get_or_insert_default().insert(path.to_owned(), 0);
    }

    /// Answers how often the file was opened while it was full.
    pub(crate) fn free(path: &Path) -> u64 {
        full()
            .get_or_insert_default()
            .remove(path)
            .expect("the disk was full")
    }

    /// A file can be opened on a full disk, but its half line can't be ended.
    pub(super) fn open(path: &Path, torn: bool) -> io::Result<()> {
        match full().get_or_insert_default().get_mut(path) {
            Some(opened) => {
                *opened += 1;
                if torn {
                    Err(io::ErrorKind::StorageFull.into())
                } else {
                    Ok(())
                }
            }
            None => Ok(()),
        }
    }

    /// There is room for half of the line.
    pub(super) fn write(path: &Path, line: &[u8]) -> io::Result<()> {
        if !full().get_or_insert_default().contains_key(path) {
            return Ok(());
        }
        std::fs::OpenOptions::new()
            .append(true)
            .open(path)?
            .write_all(&line[..line.len() / 2])?;
        Err(io::ErrorKind::StorageFull.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cortexkit_test_support::ScratchDir;

    const RETENTION: Retention = Retention {
        max_file_mb: 1,
        keep: 1,
        max_age_days: 30,
    };

    fn put(file: &mut LineFile, now_ms: u64, line: &str) -> bool {
        let written = file
            .ensure_open(now_ms)
            .and_then(|_| file.write(line.as_bytes()));
        if let Err(error) = &written {
            file.lose(line, error);
        }
        written.is_ok()
    }

    #[test]
    fn a_full_disk_costs_few_tries_and_one_message_and_leaves_whole_lines() {
        let scratch = ScratchDir::new("line-file-full");
        let path = scratch.path().join("lines");
        let events = crate::test_logs::capture(module_path!().trim_end_matches("::tests"), || {
            let mut file = LineFile::open("test file", path.clone(), RETENTION, 0);
            assert!(put(&mut file, 0, "before"));

            full_disk::fill(&path);
            for now_ms in 0..12_000 {
                assert!(!put(&mut file, now_ms, &format!("lost-{now_ms}")));
            }
            assert_eq!(
                full_disk::free(&path),
                3,
                "at once, then every five seconds"
            );
            assert!(!put(&mut file, 12_000, "lost-too"));
            assert!(put(&mut file, 15_001, "after"));
            assert!(put(&mut file, 15_002, "more"));
        });

        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "before\nlos\nafter\nmore\n"
        );
        let [(_, first), (_, last)] = events.as_slice() else {
            panic!("one message at the first loss and one at the end: {events:?}");
        };
        assert_eq!(first["what"], "lost-0");
        assert_eq!(last["lost"], "12001");
    }

    #[test]
    fn one_failure_costs_only_its_own_line() {
        let scratch = ScratchDir::new("line-file-once");
        let path = scratch.path().join("lines");
        let mut file = LineFile::open("test file", path.clone(), RETENTION, 0);
        full_disk::fill(&path);
        assert!(!put(&mut file, 1, "lost"));
        full_disk::free(&path);
        assert!(put(&mut file, 2, "after"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "lo\nafter\n");
    }

    #[test]
    fn a_file_that_could_not_be_opened_at_first_is_opened_later() {
        let scratch = ScratchDir::new("line-file-late");
        let path = scratch.path().join("lines");
        std::fs::create_dir(&path).unwrap();
        let mut file = LineFile::open("test file", path.clone(), RETENTION, 0);
        assert!(!file.is_open());
        std::fs::remove_dir(&path).unwrap();
        assert!(!put(&mut file, 4_999, "early"));
        assert!(put(&mut file, 5_000, "line"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "line\n");
    }
}
