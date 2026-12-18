use std::io::{self, Write};

use serde_json::Value;

pub(crate) fn append_event(mut output: impl Write, value: &Value) -> io::Result<()> {
    // The fixture's callbacks can append concurrently. Format the entire line
    // before writing so their small records reach the append-only file intact.
    output.write_all(format!("{value}\n").as_bytes())
}
