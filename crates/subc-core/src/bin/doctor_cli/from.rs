use std::{io::Read, path::Path};

use serde::{Deserialize, Serialize};

const MAX_BYTES: usize = 16 * 1024;

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct FromFailure {
    schema: Schema,
    pub module: String,
    pub operation: Option<String>,
    pub code: String,
    pub class: Option<String>,
    pub message: Option<String>,
    pub at_ms: u64,
    pub session: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
enum Schema {
    #[serde(rename = "ck.doctor.from/v1")]
    V1,
}

pub(super) fn read(path: &Path) -> Result<FromFailure, &'static str> {
    let file = subc_os::open_regular_nofollow(path)
        .map_err(|_| "The --from input could not be opened as a regular file")?;
    let mut bytes = Vec::new();
    file.take((MAX_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| "The --from file could not be read")?;
    if bytes.len() > MAX_BYTES {
        return Err("The --from file exceeds 16 KiB");
    }
    if bytes.iter().find(|b| !b.is_ascii_whitespace()) != Some(&b'{') {
        return Err("The --from file must contain one JSON object");
    }
    // Do not relay decoder errors: they can quote untrusted content from the file.
    let from: FromFailure = serde_json::from_slice(&bytes)
        .map_err(|_| "The --from file is not a valid ck.doctor.from/v1 object")?;
    subc_protocol::manifest::validate_module_id(&from.module)
        .map_err(|_| "The --from file contains an invalid module id")?;
    Ok(from)
}
