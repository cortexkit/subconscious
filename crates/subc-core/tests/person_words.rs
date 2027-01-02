//! People read "main computer" and "in sync". The words that CortexKit uses inside for
//! the same things, such as "hub" and "registry", meant nothing to them, so they stay in
//! code, commands, codes and logs. This test reads the sources, because most sentences
//! are only shown in states that no single test reaches.

use std::{
    fs,
    path::{Path, PathBuf},
};

/// Where sentences for people stand, from the repository's root.
const SOURCES: &[&str] = &[
    "crates/subc-core/src",
    "crates/ck-ui/src",
    "crates/ck-nats-server/src",
    "crates/ck-bus/src/doctor.rs",
    "crates/ck-bus/src/roaming.rs",
    "crates/subc-daemon/src/causes.rs",
    "crates/subc-daemon/src/operator_confirm",
    "crates/subc-daemon/src/restore",
    "crates/subc-daemon/src/updates",
];

/// Files that mix a few sentences for people with many short answers for other parts.
/// A sentence for people begins with a capital letter there.
const MIXED_SOURCES: &[&str] = &["crates/ck-bus/src/federation"];

const PAGES: &str = "docs/site";

const WORDS: &[&str] = &[
    "hub",
    "hubs",
    "registry",
    "registries",
    "federation",
    "carrier",
];
const PHRASES: &[&str] = &[
    "shared list",
    "the lists",
    "these lists",
    "split list",
    "their lists",
    "your lists",
];

/// Part of a text, and why it may stay.
const ALLOWED: &[(&str, &str)] = &[
    (
        "Message Bus Hub",
        "the name of a part, which the product's owner chose like every part's name",
    ),
    ("readiness timed out", "a line in the setup log"),
    (
        "the shared registry's last state",
        "a line in the setup log",
    ),
    ("the message hub retry file", "a line in the setup log"),
    ("the message hub join", "a line in the service's log"),
    (
        "message hub configuration is not implemented",
        "never shown: every real installer implements the step",
    ),
    ("another program uses port", "a line in the server's log"),
    ("the hub keeps port", "a line in the server's log"),
    (
        "CortexKit hub",
        "the name in a certificate, which only programs read",
    ),
    ("so it doesn't get a hub", "a line in the setup log"),
    ("linked hub", "a panic message"),
    ("the hub is a standard module", "a panic message"),
    (
        "in-flight registry lock",
        "a panic message of a test program",
    ),
    (
        "hub       show or change your main computer",
        "the command's name in the first help page",
    ),
    (
        "the main computer is the hub that the message buses",
        "explains once why the commands are called `ck hub`",
    ),
    (
        "the hub for all your computers?",
        "quotes the question of a released app",
    ),
    ("unsupported registry path", "the registry of Windows"),
    ("Registry Editor", "a program of Windows"),
];

/// Commands keep their names, so `ck hub status` may stand in every sentence. These are
/// what begins such a command, also where a table leaves out `ck`.
const COMMANDS: &[&str] = &[
    "ck hub",
    "ck callosum hub",
    "hub move",
    "hub join",
    "hub status",
    "hub help",
];

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn files(path: &Path, extension: &str, found: &mut Vec<PathBuf>) {
    if path.is_dir() {
        for entry in fs::read_dir(path).unwrap() {
            files(&entry.unwrap().path(), extension, found);
        }
    } else if path.extension().is_some_and(|other| other == extension) {
        found.push(path.to_owned());
    }
}

fn is_test_source(path: &Path) -> bool {
    path.components().any(|part| {
        let name = part.as_os_str().to_string_lossy();
        let name = name.trim_end_matches(".rs");
        name == "tests" || name.ends_with("_tests") || name.starts_with("tests_")
    })
}

/// The string literals of a Rust source with the lines they begin in, up to its test
/// module. Escapes other than line continuations stay as they are written.
fn literals(source: &str) -> Vec<(usize, String)> {
    let source = source.replace("\r\n", "\n");
    let end = source
        .find("\n#[cfg(test)]\nmod tests {")
        .unwrap_or(source.len());
    let text = &source[..end];
    let mut found = Vec::new();
    let mut at = 0;
    while let Some(next) = text[at..].chars().next() {
        let rest = &text[at..];
        if rest.starts_with("//") {
            at += rest.find('\n').unwrap_or(rest.len());
        } else if rest.starts_with("/*") {
            at += rest.find("*/").map_or(rest.len(), |end| end + 2);
        } else if let Some(hashes) = raw_string(rest) {
            let begin = hashes + 2;
            let close = format!("\"{}", "#".repeat(hashes));
            let length = rest[begin..].find(&close).expect("a raw string ends");
            found.push((at, rest[begin..begin + length].to_owned()));
            at += begin + length + close.len();
        } else if next == '"' {
            let mut escaped = false;
            let length = rest[1..]
                .find(|c| {
                    let closes = c == '"' && !escaped;
                    escaped = c == '\\' && !escaped;
                    closes
                })
                .expect("a string ends");
            found.push((at, join_lines(&rest[1..=length])));
            at += length + 2;
        } else if next == '\'' {
            at += quoted_char(rest).unwrap_or(1);
        } else {
            at += next.len_utf8();
        }
    }
    found
        .into_iter()
        .map(|(at, literal)| (text[..at].matches('\n').count() + 1, literal))
        .collect()
}

/// How many `#` a raw string that begins here has.
fn raw_string(rest: &str) -> Option<usize> {
    let after = rest.strip_prefix('r')?;
    let hashes = after.len() - after.trim_start_matches('#').len();
    after[hashes..].starts_with('"').then_some(hashes)
}

/// The length of a character literal. `None` for a lifetime.
fn quoted_char(rest: &str) -> Option<usize> {
    let inner = &rest[1..];
    if let Some(escape) = inner.strip_prefix('\\') {
        let first = escape.chars().next()?.len_utf8();
        return Some(2 + first + escape[first..].find('\'')? + 1);
    }
    let first = inner.chars().next()?.len_utf8();
    inner[first..].starts_with('\'').then_some(first + 2)
}

/// Joins what a backslash at the end of a line continues.
fn join_lines(literal: &str) -> String {
    let mut parts = literal.split("\\\n");
    let mut joined = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        joined.push_str(part.trim_start());
    }
    joined
}

/// The first word in `text` that people shouldn't read.
fn unwanted(text: &str) -> Option<&'static str> {
    if ALLOWED.iter().any(|(allowed, _)| text.contains(allowed)) {
        return None;
    }
    let mut text = text.replace("\\n", "\n").to_lowercase();
    for command in COMMANDS {
        text = text.replace(command, "");
    }
    let words: Vec<_> = text
        // `nats-hub` and `hub_status` are names in code and count as one word each.
        .split(|c: char| !c.is_alphanumeric() && !matches!(c, '-' | '_' | '.' | '/' | ':'))
        .map(|word| word.trim_matches(|c: char| !c.is_alphanumeric()))
        .collect();
    let line = words.join(" ");
    WORDS
        .iter()
        .find(|word| words.contains(word))
        .or_else(|| PHRASES.iter().find(|phrase| line.contains(*phrase)))
        .copied()
}

fn sentences_in(paths: &[&str], only_capitals: bool, problems: &mut Vec<String>) -> usize {
    let mut seen = 0;
    for path in paths {
        let mut sources = Vec::new();
        files(&root().join(path), "rs", &mut sources);
        assert!(!sources.is_empty(), "{path} has no sources any more");
        for source in sources.iter().filter(|path| !is_test_source(path)) {
            for (line, literal) in literals(&fs::read_to_string(source).unwrap()) {
                let begins = literal.starts_with(char::is_uppercase);
                if !literal.trim().contains([' ', '\n']) || (only_capitals && !begins) {
                    continue;
                }
                seen += 1;
                if let Some(word) = unwanted(&literal) {
                    problems.push(format!("{}:{line}: {word:?}: {literal}", source.display()));
                }
            }
        }
    }
    seen
}

#[test]
fn people_read_main_computer_and_in_sync() {
    let mut problems = Vec::new();
    let seen = sentences_in(SOURCES, false, &mut problems)
        + sentences_in(MIXED_SOURCES, true, &mut problems);
    assert!(seen > 5_000, "only {seen} texts were found");
    assert!(
        problems.is_empty(),
        "write \"main computer\" and \"in sync\", or add a log line to ALLOWED:\n{}",
        problems.join("\n")
    );
}

#[test]
fn the_pages_say_main_computer_and_in_sync() {
    let mut pages = Vec::new();
    files(&root().join(PAGES), "md", &mut pages);
    assert!(pages.len() > 10, "only {} pages were found", pages.len());
    let mut problems = Vec::new();
    for page in pages {
        for (index, line) in fs::read_to_string(&page).unwrap().lines().enumerate() {
            // Code and the targets of links aren't prose.
            let prose: String = line.split('`').step_by(2).collect::<Vec<_>>().join(" ");
            let prose: String = prose
                .split("](")
                .enumerate()
                .map(|(index, part)| match part.split_once(')') {
                    Some((_, after)) if index > 0 => after,
                    _ => part,
                })
                .collect();
            if let Some(word) = unwanted(&prose) {
                problems.push(format!(
                    "{}:{}: {word:?}: {line}",
                    page.display(),
                    index + 1
                ));
            }
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

#[test]
fn the_scan_finds_the_words_in_a_source() {
    let source = r##"
// "the hub" in a comment
const A: &str = "Joining \"{name}\"'s \
                 message hub…";
const B: &str = r#"the "shared lists" differ"#;
const C: char = '"';
const D: &str = "Run `ck hub status`, or stop nats-hub.";
#[cfg(test)]
mod tests {
    const E: &str = "the hub";
}
"##;
    let found: Vec<_> = literals(source)
        .into_iter()
        .map(|(line, literal)| (line, unwanted(&literal)))
        .collect();
    assert_eq!(
        found,
        [(3, Some("hub")), (5, Some("shared list")), (7, None)]
    );
    assert_eq!(unwanted("lifetime 'a of the registry"), Some("registry"));
    assert_eq!(unwanted("move or inspect the message-bus hub"), Some("hub"));
}
