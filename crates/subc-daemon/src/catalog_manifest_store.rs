//! Durable discovery metadata. These records are never used for admission.

use std::{
    collections::BTreeMap,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::Arc,
};

use serde::{Deserialize, Serialize};
use subc_protocol::manifest::ModuleManifest;
use tokio::sync::watch;

// One record is bounded by the 4 MiB delivered frame limit. The durable index
// is at most 16 MiB; under pressure evict older probes before registrations.
const MAX_RECORD_BYTES: usize = subc_protocol::MAX_DELIVERED_FRAME_LEN;
const MAX_STORE_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Declaration {
    pub(crate) manifest: ModuleManifest,
    pub(crate) control_ops: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "source", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Record {
    Registration {
        #[serde(default)]
        sequence: u64,
        declaration: Box<Declaration>,
    },
    Probe {
        #[serde(default)]
        sequence: u64,
        identity: String,
        declaration: Option<Box<Declaration>>,
    },
}

impl Record {
    pub(crate) fn sequence(&self) -> u64 {
        match self {
            Self::Registration { sequence, .. } | Self::Probe { sequence, .. } => *sequence,
        }
    }

    fn valid_for(&self, id: &str) -> bool {
        let declaration = match self {
            Self::Registration { declaration, .. } => Some(declaration.as_ref()),
            Self::Probe {
                identity,
                declaration,
                ..
            } => {
                if !identity.strip_prefix("sha256:").is_some_and(|digest| {
                    digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
                }) {
                    return false;
                }
                declaration.as_deref()
            }
        };
        subc_protocol::manifest::validate_module_id(id).is_ok()
            && declaration.is_none_or(|declaration| declaration.manifest.module_id == id)
    }
}

pub(crate) type Records = BTreeMap<String, Arc<Record>>;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct LoadedFile {
    version: u8,
    modules: BTreeMap<String, Record>,
}

#[derive(Debug, Clone)]
pub(crate) struct Writer {
    updates: watch::Sender<(u64, Records)>,
    completed: watch::Receiver<u64>,
}

impl Writer {
    pub(crate) fn publish(&self, records: &Records) {
        self.updates.send_modify(|(revision, pending)| {
            *revision = revision.saturating_add(1);
            *pending = records.clone();
        });
    }

    pub(crate) async fn flush(mut self) {
        let revision = self.updates.borrow().0;
        let _ = self.completed.wait_for(|done| *done >= revision).await;
    }
}

pub(crate) async fn open(path: PathBuf) -> (Records, Writer) {
    let read_path = path.clone();
    let records = match tokio::task::spawn_blocking(move || read(&read_path)).await {
        Ok(Ok(records)) => records,
        Ok(Err(err)) if err.kind() == io::ErrorKind::NotFound => Records::new(),
        result => {
            tracing::warn!(?result, path = %path.display(), "could not read catalog manifests");
            Records::new()
        }
    };
    let (writer, mut updates) = watch::channel((0, Records::new()));
    let (complete, completed) = watch::channel(0);
    tokio::spawn(async move {
        // A writer owns the path for the life of the daemon. Replacements can
        // coalesce, but an older write can never overtake a newer write.
        while updates.changed().await.is_ok() {
            let (revision, records) = updates.borrow_and_update().clone();
            let destination = path.clone();
            if let Err(error) = tokio::task::spawn_blocking(move || write(&destination, records))
                .await
                .map_err(io::Error::other)
                .and_then(|result| result)
            {
                tracing::warn!(%error, path = %path.display(), "could not persist catalog manifests");
            }
            complete.send_replace(revision);
        }
    });
    (
        records,
        Writer {
            updates: writer,
            completed,
        },
    )
}

fn read(path: &Path) -> io::Result<Records> {
    let file = subc_os::open_regular_nofollow(path).map_err(|error| match error {
        subc_os::OpenRegularError::Io(error) => error,
        error => io::Error::other(error),
    })?;
    let metadata = file.metadata()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.uid() != subc_os::effective_uid() || metadata.mode() & 0o077 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "catalog manifest store is not owner-only",
            ));
        }
    }
    #[cfg(windows)]
    subc_os::windows_acl::verify_owner_only(&file)?;
    let too_large = || io::Error::other("catalog manifest store exceeds its size bound");
    if metadata.len() > MAX_STORE_BYTES as u64 {
        return Err(too_large());
    }
    let mut bytes = Vec::new();
    file.take(MAX_STORE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_STORE_BYTES {
        return Err(too_large());
    }
    let contents: LoadedFile = serde_json::from_slice(&bytes)?;
    if contents.version != 1 {
        return Err(io::Error::other(
            "unsupported catalog manifest store version",
        ));
    }
    Ok(contents
        .modules
        .into_iter()
        .filter(|(id, record)| {
            record.valid_for(id) && serde_json::to_writer(RecordBytes::default(), record).is_ok()
        })
        .map(|(id, record)| (id, Arc::new(record)))
        .collect())
}

#[derive(Default)]
struct RecordBytes(Vec<u8>);

impl Write for RecordBytes {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > MAX_RECORD_BYTES - self.0.len() {
            return Err(io::Error::other(
                "catalog declaration exceeds the delivered frame limit",
            ));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn encode(modules: &Records, limit: usize) -> io::Result<Vec<u8>> {
    const END: &[u8] = b"}}\n";
    let mut out = br#"{"version":1,"modules":{"#.to_vec();
    let mut ordered: Vec<_> = modules.iter().collect();
    let newest = ordered.iter().map(|(_, record)| record.sequence()).max();
    ordered.sort_by_key(|(id, record)| {
        (
            Some(record.sequence()) != newest,
            matches!(record.as_ref(), Record::Probe { .. }),
            std::cmp::Reverse(record.sequence()),
            id.as_str(),
        )
    });
    let mut first = true;
    for (id, record) in ordered {
        let mut bytes = RecordBytes::default();
        if let Err(error) = serde_json::to_writer(&mut bytes, record.as_ref()) {
            // This should only arise from an invalid or out-of-budget record.
            // Never strand unrelated accepted manifests behind it.
            tracing::warn!(module_id = %id, %error, "could not retain catalog declaration");
            continue;
        }
        let id = serde_json::to_vec(id)?;
        let required = id.len() + 1 + bytes.0.len() + usize::from(!first);
        if out.len() + required + END.len() > limit {
            break;
        }
        if !first {
            out.push(b',');
        }
        first = false;
        out.extend_from_slice(&id);
        out.push(b':');
        out.extend_from_slice(&bytes.0);
    }
    out.extend_from_slice(END);
    Ok(out)
}

fn write(path: &Path, modules: Records) -> io::Result<()> {
    let bytes = encode(&modules, MAX_STORE_BYTES)?;
    let mut random = [0; 16];
    getrandom::getrandom(&mut random).map_err(|error| io::Error::other(error.to_string()))?;
    let temp = path.with_file_name(format!(
        ".catalog-manifests-{:032x}.tmp",
        u128::from_be_bytes(random)
    ));
    let result = (|| {
        #[cfg(windows)]
        let mut file = subc_os::windows_acl::create_private_file(&temp)?;
        #[cfg(unix)]
        let mut file = {
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(&temp)?
        };
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        subc_os::durable_replace(&temp, path).map_err(io::Error::other)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(temp);
    }
    result
}

#[cfg(test)]
mod tests {
    include!("catalog_manifest_store_tests.rs");
}
