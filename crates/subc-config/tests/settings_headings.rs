use serde_json::{json, Value};
use std::{collections::BTreeSet, fs, path::Path};
use subc_config::settings_coverage;

fn read_fixture(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

fn read_json(path: &Path) -> Value {
    serde_json::from_str(&read_fixture(path))
        .unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

fn heading_ids(page: &str) -> Vec<Value> {
    // Coverage reports keys, not positions. With an empty schema, a key first
    // reported as unknown marks the line that gets the explicit id.
    let schema = json!({});
    let mut seen = BTreeSet::new();
    let mut ids = Vec::new();
    let mut end = 0;
    for (index, line) in page.split_inclusive('\n').enumerate() {
        end += line.len();
        for id in settings_coverage(&schema, &page[..end]).unwrap().unknown {
            if seen.insert(id.clone()) {
                ids.push(json!({ "line": index + 1, "id": id }));
            }
        }
    }
    ids
}

#[test]
fn settings_heading_fixtures() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/settings-headings");
    let mut cases: Vec<_> = fs::read_dir(root)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_dir())
        .collect();
    assert!(!cases.is_empty(), "no settings heading fixtures found");
    cases.sort_unstable();

    for case in cases {
        let page = read_fixture(&case.join("page.md"));
        let schema = read_json(&case.join("schema.json"));
        let expected = read_json(&case.join("expected.json"));
        let coverage = settings_coverage(&schema, &page)
            .unwrap_or_else(|error| panic!("{}: {error}", case.display()));

        assert_eq!(
            json!({
                "section_found": coverage.section_found,
                "missing": coverage.missing,
                "unknown": coverage.unknown,
                "duplicate": coverage.duplicate,
            }),
            expected["coverage"],
            "{}: coverage",
            case.display(),
        );
        assert_eq!(
            json!(heading_ids(&page)),
            expected["heading_ids"],
            "{}: heading ids",
            case.display(),
        );
    }
}
