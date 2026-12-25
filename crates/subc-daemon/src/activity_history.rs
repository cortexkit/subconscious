//! What the writer remembers about the history files, so that a
//! module start doesn't have to read all of them again.

use super::*;

/// The last `subc.module_started` entry of one module in one file.
struct Start {
    seq: u64,
    evidence: Option<serde_json::Value>,
}

#[derive(Default)]
struct KnownFile {
    /// The rest holds only while the file has this length.
    len: u64,
    highest_seq: u64,
    starts: HashMap<String, Start>,
}

impl KnownFile {
    fn add(&mut self, entry: &ActivityEntry) {
        self.highest_seq = self.highest_seq.max(entry.seq);
        if entry.kind != "subc.module_started" {
            return;
        }
        let Some(subject) = &entry.subject else {
            return;
        };
        if subject.subject_type != "module"
            || self
                .starts
                .get(&subject.id)
                .is_some_and(|start| start.seq >= entry.seq)
        {
            return;
        }
        self.starts.insert(
            subject.id.clone(),
            Start {
                seq: entry.seq,
                evidence: entry.details.get("new_evidence").cloned(),
            },
        );
    }
}

/// One slot for each generation, the active file first. An empty slot means
/// that the file is missing or has to be read.
#[derive(Default)]
pub(super) struct History {
    files: VecDeque<Option<KnownFile>>,
}

impl History {
    /// Forget the files that retention removed, and read those that aren't
    /// known. Normally that is none, and this only looks up their lengths.
    pub(super) fn refresh(
        &mut self,
        path: &Path,
        keep: u8,
        read_errors: &AtomicU64,
    ) -> io::Result<()> {
        self.files.resize_with(usize::from(keep) + 1, || None);
        for (generation, slot) in (0..=keep).zip(&mut self.files) {
            let path = generation_path(path, generation);
            let len = match std::fs::metadata(&path) {
                Ok(metadata) => metadata.len(),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    *slot = None;
                    continue;
                }
                Err(error) => return Err(error),
            };
            if slot.as_ref().is_some_and(|known| known.len == len) {
                continue;
            }
            *slot = None;
            let mut known = KnownFile {
                len,
                ..Default::default()
            };
            for_each_entry(File::open(&path)?, len, read_errors, |entry| {
                known.add(&entry);
            })?;
            *slot = Some(known);
        }
        Ok(())
    }

    /// Take over an entry that was just written as `written` bytes.
    pub(super) fn appended(&mut self, path: &Path, entry: &ActivityEntry, written: u64) {
        let len = std::fs::metadata(path).map(|metadata| metadata.len()).ok();
        match (self.files.front_mut(), len) {
            (Some(Some(active)), Some(len)) if active.len + written == len => {
                active.len = len;
                active.add(entry);
            }
            // The sink doesn't say when it starts a new file. If the active one
            // holds nothing but this entry, every older file moved up by one.
            (Some(Some(_)), Some(len)) if written == len => {
                let mut active = KnownFile {
                    len,
                    ..Default::default()
                };
                active.add(entry);
                let slots = self.files.len();
                self.files.push_front(Some(active));
                self.files.truncate(slots);
            }
            _ => self.files.clear(),
        }
    }

    pub(super) fn highest_seq(&self) -> Option<u64> {
        self.files
            .iter()
            .flatten()
            .map(|known| known.highest_seq)
            .max()
    }

    /// The build in the module's last start entry, if that entry is still kept.
    /// Call `refresh` first.
    pub(super) fn last_build(&self, module: &str) -> Option<&serde_json::Value> {
        let mut latest: Option<&Start> = None;
        for start in self
            .files
            .iter()
            .flatten()
            .filter_map(|known| known.starts.get(module))
        {
            if latest.is_none_or(|old| start.seq > old.seq) {
                latest = Some(start);
            }
        }
        latest?.evidence.as_ref()
    }
}

fn for_each_entry(
    file: File,
    len: u64,
    read_errors: &AtomicU64,
    mut visit: impl FnMut(ActivityEntry),
) -> io::Result<()> {
    for line in BufReader::new(file.take(len)).split(b'\n') {
        match serde_json::from_slice(&line?) {
            Ok(entry) => visit(entry),
            Err(error) => {
                read_errors.fetch_add(1, Ordering::Relaxed);
                tracing::warn!(%error, "skipping unparseable activity line");
            }
        }
    }
    Ok(())
}
