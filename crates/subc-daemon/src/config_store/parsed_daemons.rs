//! The service's own settings of the generations in use, parsed once.

use std::sync::{Arc, Mutex};

use subc_protocol::config::ConfigLayerSnapshot;

use crate::daemon_config::DaemonConfig;

/// Every module is admitted with the settings of its own generation, and few
/// generations are in use at once.
const KEPT: usize = 8;

struct Parsed {
    path: String,
    bytes: Vec<u8>,
    config: Arc<DaemonConfig>,
}

/// Found by their exact bytes, so another text is always parsed anew.
#[derive(Default)]
pub(super) struct ParsedDaemons(Mutex<Vec<Parsed>>);

impl ParsedDaemons {
    pub(super) fn get(&self, layer: &ConfigLayerSnapshot) -> Option<Arc<DaemonConfig>> {
        let (path, bytes) = layer.path.as_deref().zip(layer.bytes.as_deref())?;
        let mut kept = self.0.lock().unwrap_or_else(|poisoned| {
            let mut kept = poisoned.into_inner();
            kept.clear();
            kept
        });
        if let Some(index) = kept
            .iter()
            .position(|parsed| parsed.path == path && parsed.bytes == bytes)
        {
            let parsed = kept.remove(index);
            let config = parsed.config.clone();
            kept.push(parsed);
            return Some(config);
        }
        let (config, _) =
            crate::daemon_config::parse_with_activity(std::str::from_utf8(bytes).ok()?, path)
                .ok()?;
        let config = Arc::new(config);
        if kept.len() == KEPT {
            kept.remove(0);
        }
        kept.push(Parsed {
            path: path.to_owned(),
            bytes: bytes.to_vec(),
            config: config.clone(),
        });
        Some(config)
    }
}
