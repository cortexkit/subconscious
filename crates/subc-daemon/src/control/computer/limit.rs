use serde_json::Value;
use subc_control::computer::MAX_BYTES;

// Reserve the larger of the read and watch wrappers so the same object fits
// either wire response. The JSON body, not the transport header, is bounded.
const BUDGET: usize = MAX_BYTES - b"{\"kind\":\"status\",\"status\":}".len();

pub(super) fn fit(mut snapshot: Value) -> Option<Value> {
    let size = |value: &Value| serde_json::to_vec(value).map_or(usize::MAX, |bytes| bytes.len());
    let mut excess = size(&snapshot).saturating_sub(BUDGET);
    if excess == 0 {
        return Some(snapshot);
    }
    let mut lines = Vec::new();
    sentences(&mut snapshot, &mut lines);
    // Measure escaped JSON bytes, not just UTF-8 bytes: both a newline and a
    // quote can use more space on the wire than they do in the source string.
    let mut lines: Vec<_> = lines
        .into_iter()
        .map(|line| (encoded_len(line), line))
        .collect();
    lines.sort_by_key(|(length, _)| std::cmp::Reverse(*length));
    for (length, line) in lines {
        if length <= encoded_len("…") {
            continue;
        }
        *line = shortened(line, length.saturating_sub(excess));
        excess = excess.saturating_sub(length - encoded_len(line));
        if excess == 0 {
            break;
        }
    }
    if size(&snapshot) <= BUDGET {
        return Some(snapshot);
    }
    for part in snapshot["parts"].as_array_mut()? {
        part["causes"] = Value::Array(Vec::new());
    }
    if size(&snapshot) <= BUDGET {
        return Some(snapshot);
    }
    for part in snapshot["parts"].as_array_mut()? {
        let part = part.as_object_mut()?;
        part.remove("resources");
        part.remove("cpu_last_hour");
    }
    (size(&snapshot) <= BUDGET).then_some(snapshot)
}

fn sentences<'a>(value: &'a mut Value, lines: &mut Vec<&'a mut String>) {
    match value {
        Value::Array(items) => items.iter_mut().for_each(|item| sentences(item, lines)),
        Value::Object(object) => {
            for (key, value) in object {
                if matches!(key.as_str(), "health_line" | "sentence" | "message") {
                    if let Value::String(line) = value {
                        lines.push(line);
                    }
                } else if key != "causes" {
                    sentences(value, lines);
                }
            }
        }
        _ => {}
    }
}

fn encoded_len(line: &str) -> usize {
    serde_json::to_vec(line)
        .expect("JSON string serializes")
        .len()
}

fn shortened(line: &str, budget: usize) -> String {
    let mut shortened = String::new();
    let mut left = budget.saturating_sub(encoded_len("…"));
    for ch in line.chars() {
        let mut utf8 = [0; 4];
        let text = ch.encode_utf8(&mut utf8);
        let len = match ch {
            '"' | '\\' | '\n' | '\r' | '\t' | '\u{08}' | '\u{0c}' => 2,
            '\u{00}'..='\u{1f}' => 6,
            _ => text.len(),
        };
        if len > left {
            break;
        }
        left -= len;
        shortened.push(ch);
    }
    shortened.push('…');
    shortened
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn computer_read_drops_cause_details_before_resource_figures_and_never_drops_a_part() {
        let mut input = json!({"parts":[{"module_id":"example", "health_line":"Working normally",
            "causes":[{"code":"test","value":"x".repeat(MAX_BYTES)}],
            "resources":{"memory_bytes":42}, "cpu_last_hour":{"cpu_ms":7}}]});
        let fit_causes = fit(input.clone()).unwrap();
        assert_eq!(fit_causes["parts"][0]["causes"], json!([]));
        assert_eq!(fit_causes["parts"][0]["resources"]["memory_bytes"], 42);
        input["parts"][0]["resources"]["value"] = "x".repeat(MAX_BYTES).into();
        let fit_figures = fit(input.clone()).unwrap();
        assert_eq!(fit_figures["parts"][0]["module_id"], "example");
        assert!(fit_figures["parts"][0].get("resources").is_none());
        assert!(fit_figures["parts"][0].get("cpu_last_hour").is_none());
        input["parts"][0]["module_id"] = "x".repeat(MAX_BYTES).into();
        assert!(fit(input).is_none());
    }
}
