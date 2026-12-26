//! What the writer remembers about the history files, so that a query or a
//! module start doesn't have to read all of them again.

use super::*;
use std::ops::ControlFlow;

/// The `seq` values in one file.
#[derive(Clone, Copy, Default)]
pub(super) struct Sequence {
    /// Lowest and highest. `None` if the file holds no readable entry.
    range: Option<(u64, u64)>,
    /// How many readable entries the file holds.
    entries: u64,
    /// A later line doesn't have a higher `seq` than every line before it.
    disordered: bool,
}

impl Sequence {
    fn add(&mut self, seq: u64) {
        self.entries += 1;
        self.range = Some(match self.range {
            None => (seq, seq),
            Some((low, high)) => {
                self.disordered |= seq <= high;
                (low.min(seq), high.max(seq))
            }
        });
    }
}

/// The last `subc.module_started` entry of one module in one file.
struct Start {
    seq: u64,
    evidence: Option<serde_json::Value>,
}

#[derive(Default)]
struct KnownFile {
    /// The rest holds only while the file has this length.
    len: u64,
    sequence: Sequence,
    starts: HashMap<String, Start>,
}

impl KnownFile {
    fn add(&mut self, entry: &ActivityEntry) {
        self.sequence.add(entry.seq);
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
                ControlFlow::Continue(())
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
            .filter_map(|known| known.sequence.range)
            .map(|(_, high)| high)
            .max()
    }

    /// Whether the numbers rise throughout the files that are known.
    pub(super) fn in_order(&self) -> bool {
        in_order(
            self.files
                .iter()
                .flatten()
                .map(|known| Some(known.sequence)),
        )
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

    /// `None` if the file isn't known at this length.
    pub(super) fn sequence(&self, generation: u8, len: u64) -> Option<Sequence> {
        self.files
            .get(usize::from(generation))?
            .as_ref()
            .filter(|known| known.len == len)
            .map(|known| known.sequence)
    }
}

/// One file as a query finds it.
pub(super) struct KeptFile {
    pub(super) generation: u8,
    pub(super) len: u64,
    /// `None` if the file isn't known at this length.
    pub(super) sequence: Option<Sequence>,
}

/// The files that a query has to read, out of all `files`, the active one first.
/// If the entries aren't known to be in order, that is every file.
pub(super) fn needed(mut files: Vec<KeptFile>, request: &ActivityQueryRequest) -> Vec<KeptFile> {
    if !in_order(files.iter().map(|file| file.sequence)) {
        return files;
    }
    // Without a filter every entry below the cursor counts, so the files that
    // fill the page are known before one of them is read.
    let every_entry = request.agent.is_none()
        && request.project.is_none()
        && request.module.is_none()
        && request.kind.is_none()
        && request.since_ms.is_none()
        && request.until_ms.is_none();
    let mut found = 0;
    files.retain(|file| {
        let Some(sequence) = file.sequence else {
            return false;
        };
        let Some((lowest, highest)) = sequence.range else {
            return false;
        };
        if found >= u64::from(request.limit)
            || request.cursor.is_some_and(|cursor| lowest >= cursor)
        {
            return false;
        }
        if every_entry && request.cursor.is_none_or(|cursor| highest < cursor) {
            found += sequence.entries;
        }
        true
    });
    files
}

/// One file of a query. The writer may append to it or remove it meanwhile, so
/// it stays open and is read only up to the length it had.
pub(super) struct PinnedFile {
    pub(super) file: File,
    pub(super) kept: KeptFile,
}

/// The newest `limit` entries that match, newest first, out of the files that
/// `needed` left. `files` starts with the active file.
pub(super) fn newest_matching(
    files: Vec<PinnedFile>,
    request: &ActivityQueryRequest,
    read_errors: &AtomicU64,
) -> io::Result<Vec<ActivityEntry>> {
    let limit = request.limit as usize;
    if !in_order(files.iter().map(|pinned| pinned.kept.sequence)) {
        return newest_of_all(files, request, read_errors);
    }
    let mut entries = Vec::new();
    for PinnedFile { file, kept } in files {
        let missing = limit - entries.len();
        if missing == 0 {
            break;
        }
        let mut page = VecDeque::new();
        for_each_entry(file, kept.len, read_errors, |entry| {
            if request.cursor.is_some_and(|cursor| entry.seq >= cursor) {
                return ControlFlow::Break(());
            }
            if matches(request, &entry) {
                if page.len() == missing {
                    page.pop_front();
                }
                page.push_back(entry);
            }
            ControlFlow::Continue(())
        })?;
        entries.extend(page.into_iter().rev());
    }
    Ok(entries)
}

/// Whether every entry has a higher `seq` than all entries before it, across
/// all files. That fails if an older service version couldn't read the last
/// entries of a newer one and gave their numbers out again, or if somebody
/// changed a file.
fn in_order(files: impl IntoIterator<Item = Option<Sequence>>) -> bool {
    let mut lowest_so_far = None;
    files.into_iter().all(|sequence| {
        let Some(sequence) = sequence.filter(|sequence| !sequence.disordered) else {
            return false;
        };
        let Some((low, high)) = sequence.range else {
            return true;
        };
        let older = lowest_so_far.is_none_or(|lowest| high < lowest);
        lowest_so_far = Some(low);
        older
    })
}

/// The same out of files in any order, where two services may have given out one
/// number. The next page starts below the last number of this one, so entries
/// with that number stay together: the page then holds a few more than `limit`.
fn newest_of_all(
    files: Vec<PinnedFile>,
    request: &ActivityQueryRequest,
    read_errors: &AtomicU64,
) -> io::Result<Vec<ActivityEntry>> {
    let mut entries = Vec::new();
    for PinnedFile { file, kept } in files {
        for_each_entry(file, kept.len, read_errors, |entry| {
            if matches(request, &entry) {
                entries.push(entry);
            }
            ControlFlow::Continue(())
        })?;
    }
    entries.sort_unstable_by_key(|entry| std::cmp::Reverse(entry.seq));
    let mut end = entries.len().min(request.limit as usize);
    while end > 0 && end < entries.len() && entries[end].seq == entries[end - 1].seq {
        end += 1;
    }
    entries.truncate(end);
    Ok(entries)
}

fn matches(request: &ActivityQueryRequest, entry: &ActivityEntry) -> bool {
    request
        .agent
        .as_ref()
        .is_none_or(|v| entry.actor.agent_id.as_ref() == Some(v))
        && request
            .project
            .as_ref()
            .is_none_or(|v| entry.actor.project_root.as_ref() == Some(v))
        && request.module.as_ref().is_none_or(|v| &entry.module == v)
        && request.kind.as_ref().is_none_or(|v| &entry.kind == v)
        && request.since_ms.is_none_or(|v| entry.at_ms >= v)
        && request.until_ms.is_none_or(|v| entry.at_ms <= v)
        && request.cursor.is_none_or(|v| entry.seq < v)
}

fn for_each_entry(
    file: File,
    len: u64,
    read_errors: &AtomicU64,
    mut visit: impl FnMut(ActivityEntry) -> ControlFlow<()>,
) -> io::Result<()> {
    for line in BufReader::new(file.take(len)).split(b'\n') {
        match serde_json::from_slice(&line?) {
            Ok(entry) => {
                if visit(entry).is_break() {
                    break;
                }
            }
            Err(error) => {
                read_errors.fetch_add(1, Ordering::Relaxed);
                tracing::warn!(%error, "skipping unparseable activity line");
            }
        }
    }
    Ok(())
}
