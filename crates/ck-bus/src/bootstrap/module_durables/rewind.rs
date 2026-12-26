use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use cortexkit_bus_naming::StreamNames;
use serde_json::json;

use crate::bootstrap::{
    plane::{BoxPlane, DurableConsumer, PlaneError},
    replace_file::remove_leftovers,
    store::{read_json, write_atomic},
};

pub fn supports_stream(streams: &StreamNames, stream: &str) -> bool {
    stream == streams.event || stream == streams.peer || stream == streams.wake
}

pub struct Rewinds {
    root: PathBuf,
    locks: Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>,
}

pub struct RewindResult {
    pub outcome: &'static str,
    pub previous_ack_floor: u64,
    pub from_seq: Option<u64>,
    pub lost: bool,
}

impl Rewinds {
    pub fn new(root: &Path) -> Self {
        Self {
            root: root.into(),
            locks: Mutex::default(),
        }
    }

    pub async fn rewind(
        &self,
        plane: &dyn BoxPlane,
        reader: &DurableConsumer,
        after_seq: u64,
    ) -> Result<RewindResult, PlaneError> {
        let path = intent_path(&self.root, reader);
        let lock = self
            .locks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entry(path.clone())
            .or_default()
            .clone();
        let _guard = lock.lock().await;
        // A timed-out request may have left an intent, even without a process restart.
        recover(self.root.as_path(), plane, reader).await?;

        let old = plane
            .consumer_state(&reader.stream, &reader.durable)
            .await?
            .ok_or_else(|| {
                PlaneError::new(format!("{} on {} is absent", reader.durable, reader.stream))
            })?;
        let position = plane.stream_position(&reader.stream).await?;
        let mut result = RewindResult {
            outcome: "not_behind",
            previous_ack_floor: old.ack_floor_seq,
            from_seq: None,
            lost: false,
        };
        if after_seq > position.last_seq {
            result.outcome = "unknown_position";
            return Ok(result);
        }
        if after_seq >= old.ack_floor_seq {
            return Ok(result);
        }

        let requested = after_seq + 1;
        result.lost = position.messages == 0 || requested < position.first_seq;
        if position.messages == 0 || position.first_seq > old.ack_floor_seq {
            // With no retained sequence at or below the floor, recreating the reader
            // would not take it back. Report the missing history without touching it.
            return Ok(result);
        }
        let from_seq = requested.max(position.first_seq);
        let intent = Intent {
            from_seq,
            replaces: old.created,
        };
        intent.save(&path)?;
        intent.finish(&path, plane, reader).await?;

        result.outcome = if result.lost {
            "rewound_to_oldest"
        } else {
            "rewound"
        };
        result.from_seq = Some(from_seq);
        Ok(result)
    }
}

fn intent_path(root: &Path, reader: &DurableConsumer) -> PathBuf {
    root.join(format!(
        "reader-rewind-{}.{}.json",
        reader.stream, reader.durable
    ))
}

/// Bootstrap calls this before it can create a missing reader with the ordinary policy.
pub async fn recover(
    root: &Path,
    plane: &dyn BoxPlane,
    reader: &DurableConsumer,
) -> Result<(), PlaneError> {
    let path = intent_path(root, reader);
    remove_leftovers(&path);
    if let Some(intent) = Intent::load(&path)? {
        intent.finish(&path, plane, reader).await?;
    }
    Ok(())
}

struct Intent {
    from_seq: u64,
    replaces: String,
}

impl Intent {
    fn save(&self, path: &Path) -> Result<(), PlaneError> {
        write_atomic(
            path,
            &json!({"from_seq": self.from_seq, "replaces": self.replaces}),
        )
        .map_err(|error| store_error(path, error))
    }

    fn load(path: &Path) -> Result<Option<Self>, PlaneError> {
        let Some(value) = read_json(path).map_err(|error| store_error(path, error))? else {
            return Ok(None);
        };
        let from_seq = value["from_seq"].as_u64().filter(|seq| *seq > 0);
        let replaces = value["replaces"].as_str().filter(|id| !id.is_empty());
        match (from_seq, replaces) {
            (Some(from_seq), Some(replaces)) => Ok(Some(Self {
                from_seq,
                replaces: replaces.to_owned(),
            })),
            _ => Err(store_error(path, "invalid rewind intent")),
        }
    }

    async fn finish(
        &self,
        path: &Path,
        plane: &dyn BoxPlane,
        reader: &DurableConsumer,
    ) -> Result<(), PlaneError> {
        let replacement_start = match plane
            .consumer_state(&reader.stream, &reader.durable)
            .await?
        {
            None => {
                plane.create_durable_at(reader, self.from_seq).await?;
                None
            }
            Some(current) if current.created == self.replaces => {
                plane
                    .delete_durable(&reader.stream, &reader.durable)
                    .await?;
                plane.create_durable_at(reader, self.from_seq).await?;
                None
            }
            // Creation may have succeeded before the reply or the intent cleanup. A
            // fresh reader can already have acknowledged messages; never reset it again.
            Some(current)
                if current.deliver_policy == "by_start_sequence"
                    && current.start_seq == Some(self.from_seq) =>
            {
                None
            }
            Some(current) => {
                // An older bus can have started an All reader after the deletion.
                // Its policy includes all retained history, and its cursor may be live.
                let start = match current.deliver_policy.as_str() {
                    "all" => Some(1),
                    "by_start_sequence" => current.start_seq,
                    _ => None,
                };
                Some(start)
            }
        };
        fs::remove_file(path)
            .and_then(|()| {
                cortexkit_lease::sync_dir(path.parent().expect("intent has a store root"))
            })
            .map_err(|error| store_error(path, error))?;
        if let Some(start) = replacement_start {
            let lost = start.is_none_or(|seq| seq > self.from_seq);
            super::super::log_event(
                "ckbus.bootstrap.reader_rewind_recovered",
                json!({
                    "level": if lost { "WARN" } else { "INFO" },
                    "stream": reader.stream,
                    "durable": reader.durable,
                    "requested_from_seq": self.from_seq,
                    "from_seq": start,
                    "lost": lost,
                }),
            );
        }
        Ok(())
    }
}

fn store_error(path: &Path, error: impl std::fmt::Display) -> PlaneError {
    PlaneError::new(format!("rewind intent {}: {error}", path.display()))
}
