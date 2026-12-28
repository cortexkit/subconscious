//! The plain set of characters for the older Windows console: which terminals
//! get it, and that it leaves out no character the app can draw.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use ck_ui::draw::{pad_right, trunc, width};
use ck_ui::glyphs::{self, choose, plain, use_on_this_thread, Glyphs};

/// The characters of Microsoft's WGL4 set, which Consolas has all of, as
/// inclusive ranges. Source: "WGL4 Unicode Range U+2013 through U+FB02" and
/// "WGL4 Unicode Range U+0020 through U+2010" in the OpenType specification.
const WGL4: &[(u32, u32)] = &[
    (0x0020, 0x007E),
    (0x00A0, 0x017F),
    (0x0192, 0x0192),
    (0x01FA, 0x01FF),
    (0x02C6, 0x02C7),
    (0x02C9, 0x02C9),
    (0x02D8, 0x02DD),
    (0x0384, 0x038A),
    (0x038C, 0x038C),
    (0x038E, 0x03A1),
    (0x03A3, 0x03CE),
    (0x0400, 0x045F),
    (0x0490, 0x0491),
    (0x1E80, 0x1E85),
    (0x1EF2, 0x1EF3),
    (0x2013, 0x2015),
    (0x2017, 0x201E),
    (0x2020, 0x2022),
    (0x2026, 0x2026),
    (0x2030, 0x2030),
    (0x2032, 0x2033),
    (0x2039, 0x203A),
    (0x203C, 0x203C),
    (0x203E, 0x203E),
    (0x2044, 0x2044),
    (0x207F, 0x207F),
    (0x20A3, 0x20A4),
    (0x20A7, 0x20A7),
    (0x20AC, 0x20AC),
    (0x2105, 0x2105),
    (0x2113, 0x2113),
    (0x2116, 0x2116),
    (0x2122, 0x2122),
    (0x2126, 0x2126),
    (0x212E, 0x212E),
    (0x215B, 0x215E),
    (0x2190, 0x2195),
    (0x21A8, 0x21A8),
    (0x2202, 0x2202),
    (0x2206, 0x2206),
    (0x220F, 0x220F),
    (0x2211, 0x2212),
    (0x2215, 0x2215),
    (0x2219, 0x221A),
    (0x221E, 0x221F),
    (0x2229, 0x2229),
    (0x222B, 0x222B),
    (0x2248, 0x2248),
    (0x2260, 0x2261),
    (0x2264, 0x2265),
    (0x2302, 0x2302),
    (0x2310, 0x2310),
    (0x2320, 0x2321),
    (0x2500, 0x2500),
    (0x2502, 0x2502),
    (0x250C, 0x250C),
    (0x2510, 0x2510),
    (0x2514, 0x2514),
    (0x2518, 0x2518),
    (0x251C, 0x251C),
    (0x2524, 0x2524),
    (0x252C, 0x252C),
    (0x2534, 0x2534),
    (0x253C, 0x253C),
    (0x2550, 0x256C),
    (0x2580, 0x2580),
    (0x2584, 0x2584),
    (0x2588, 0x2588),
    (0x258C, 0x258C),
    (0x2590, 0x2593),
    (0x25A0, 0x25A1),
    (0x25AA, 0x25AC),
    (0x25B2, 0x25B2),
    (0x25BA, 0x25BA),
    (0x25BC, 0x25BC),
    (0x25C4, 0x25C4),
    (0x25CA, 0x25CB),
    (0x25CF, 0x25CF),
    (0x25D8, 0x25D9),
    (0x25E6, 0x25E6),
    (0x263A, 0x263C),
    (0x2640, 0x2640),
    (0x2642, 0x2642),
    (0x2660, 0x2660),
    (0x2663, 0x2663),
    (0x2665, 0x2666),
    (0x266A, 0x266B),
    (0xFB01, 0xFB02),
];

fn in_wgl4(ch: char) -> bool {
    let code = u32::from(ch);
    WGL4.iter()
        .any(|&(first, last)| (first..=last).contains(&code))
}

/// The characters in the string and character literals of Rust source, each
/// with its line. Comments and items behind `#[cfg(test)]` are left out.
fn literal_chars(source: &str) -> Vec<(usize, char)> {
    const TEST_ITEM: &str = "#[cfg(test)]";
    let chars: Vec<char> = source.chars().collect();
    let at = |i: usize| chars.get(i).copied().unwrap_or('\0');
    let starts = |i: usize, text: &str| text.chars().enumerate().all(|(k, c)| at(i + k) == c);
    let mut found = Vec::new();
    let mut i = 0;
    let mut line = 1;
    let mut depth = 0;
    // The bracket depth at which a test-only item began, until the item ends.
    let mut test_item = None;
    let mut test_body = false;
    while i < chars.len() {
        let from = i;
        let word_before = i > 0 && (chars[i - 1].is_alphanumeric() || chars[i - 1] == '_');
        // How many `#` a raw string starting here has, if one does.
        let raw = (chars[i] == 'r' && (!word_before || chars[i - 1] == 'b'))
            .then(|| chars[i + 1..].iter().take_while(|c| **c == '#').count())
            .filter(|hashes| at(i + 1 + hashes) == '"');
        let mut literal = Vec::new();
        if starts(i, "//") {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
        } else if starts(i, "/*") {
            let mut nested = 0;
            loop {
                if starts(i, "/*") {
                    nested += 1;
                    i += 2;
                } else if starts(i, "*/") {
                    nested -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
                if nested == 0 || i >= chars.len() {
                    break;
                }
            }
        } else if let Some(hashes) = raw {
            let end = format!("\"{}", "#".repeat(hashes));
            i += hashes + 2;
            while i < chars.len() && !starts(i, &end) {
                literal.push(chars[i]);
                i += 1;
            }
            i += end.len();
        } else if chars[i] == '"' || (chars[i] == '\'' && (at(i + 1) == '\\' || at(i + 2) == '\''))
        {
            let quote = chars[i];
            i += 1;
            while i < chars.len() && chars[i] != quote {
                if chars[i] != '\\' {
                    literal.push(chars[i]);
                    i += 1;
                } else if at(i + 1) == 'u' && at(i + 2) == '{' {
                    let digits: String = chars[i + 3..].iter().take_while(|c| **c != '}').collect();
                    literal.extend(
                        u32::from_str_radix(&digits.replace('_', ""), 16)
                            .ok()
                            .and_then(char::from_u32),
                    );
                    i += digits.len() + 4;
                } else {
                    i += 2;
                }
            }
            i += 1;
        } else if test_item.is_none() && starts(i, TEST_ITEM) {
            test_item = Some(depth);
            test_body = false;
            i += TEST_ITEM.len();
        } else {
            match chars[i] {
                '{' => {
                    test_body = true;
                    depth += 1;
                }
                '(' | '[' => depth += 1,
                ')' | ']' => depth -= 1,
                '}' => {
                    depth -= 1;
                    // The item's own body ended, or what the item is in.
                    if test_item.is_some_and(|item| depth < item || (test_body && depth == item)) {
                        test_item = None;
                    }
                }
                // An import or a struct's field has no body.
                ';' | ',' if test_item == Some(depth) => test_item = None,
                _ => {}
            }
            i += 1;
        }
        if test_item.is_none() {
            found.extend(literal.into_iter().map(|ch| (line, ch)));
        }
        let end = i.min(chars.len());
        line += chars[from..end].iter().filter(|c| **c == '\n').count();
    }
    found
}

fn sources(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_str().unwrap().to_string();
        if path.is_dir() {
            if name != "tests" {
                sources(&path, out);
            }
        } else if name.ends_with(".rs") && name != "tests.rs" && !name.ends_with("_tests.rs") {
            out.push(path);
        }
    }
}

/// Characters the programs look for or remove in text, and never draw: control
/// characters, and the invisible ones that direct how text is laid out.
fn never_drawn(ch: char) -> bool {
    ch.is_control()
        || matches!(ch, '\u{61C}' | '\u{200B}'..='\u{200F}' | '\u{2028}'..='\u{202E}' | '\u{2060}'..='\u{206F}'
            | '\u{FEFF}' | '\u{FFF9}'..='\u{FFFB}' | '\u{E0000}'..='\u{E0FFF}')
}

#[test]
fn every_character_the_programs_draw_is_in_the_older_consoles_font_or_replaced() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut files = Vec::new();
    // `ck`'s own output, and the setup texts that its screens show.
    for dir in ["ck-ui/src", "subc-core/src"] {
        sources(&crates.join(dir), &mut files);
    }
    let mut drawn = BTreeMap::new();
    for file in files {
        let source = std::fs::read_to_string(&file).unwrap();
        for (line, ch) in literal_chars(&source) {
            if !ch.is_ascii() {
                let place = file.strip_prefix(crates).unwrap().display().to_string();
                drawn.entry(ch).or_insert(format!("{place}:{line}"));
            }
        }
    }
    // Characters that are certainly drawn, so a scan that finds nothing fails.
    for known in ['⏎', '●', '◐', '❯', '⠋', '✦', '·', '╭'] {
        assert!(drawn.contains_key(&known), "the scan missed {known}");
    }
    let missing: Vec<String> = drawn
        .iter()
        .filter(|(ch, _)| !in_wgl4(**ch) && plain(**ch).is_none() && !never_drawn(**ch))
        .map(|(ch, place)| format!("{ch} (U+{:04X}) at {place}", u32::from(*ch)))
        .collect();
    assert!(
        missing.is_empty(),
        "the older Windows console shows an empty box for these; give each a replacement \
         in ck-ui/src/glyphs.rs, or draw another character:\n{}",
        missing.join("\n")
    );
}

#[test]
fn the_scan_reads_literals_and_skips_comments_and_tests() {
    let source = r##"
// ①
/* ② /* ③ */ ④ */
const A: &str = "⑤\u{2465}\"⑦"; // ⑧
const B: char = '⑨';
fn f<'a>(x: &'a str) { g(r#"⑩"#, '\'', "⑪"); }
#[cfg(test)]
use x::{y, z};
#[cfg(test)]
mod tests { fn t(a: A, b: B) { g("⑫"); } }
struct S {
    #[cfg(test)]
    field: T,
}
const C: &str = "⑬";
"##;
    let found: Vec<(usize, char)> = literal_chars(source)
        .into_iter()
        .filter(|(_, ch)| !ch.is_ascii())
        .collect();
    assert_eq!(
        found,
        [
            (4, '⑤'),
            (4, '⑥'),
            (4, '⑦'),
            (5, '⑨'),
            (6, '⑩'),
            (6, '⑪'),
            (15, '⑬')
        ]
    );
}

#[test]
fn every_replacement_is_in_the_older_consoles_font() {
    for ch in (0x80..=0x10FFFF).filter_map(char::from_u32) {
        let Some(instead) = plain(ch) else { continue };
        assert!(!in_wgl4(ch), "{ch} needs no replacement");
        assert!(
            !instead.is_empty() && instead.chars().all(in_wgl4),
            "{ch} becomes {instead:?}"
        );
    }
}

/// Marks that say different things may stand in one list, so no two of them
/// may look the same.
#[test]
fn marks_that_say_different_things_stay_different() {
    let marks = [
        "●", "○", "◐", "◉", "◌", "▲", "✓", "✕", "↻", "·", "-", "!", "►", "▼",
    ];
    let _plain = use_on_this_thread(Glyphs::Plain);
    let mut seen = BTreeMap::new();
    for mark in marks {
        let drawn = glyphs::text(mark).into_owned();
        assert_eq!(width(&drawn), 1, "{mark} takes one column");
        if let Some(other) = seen.insert(drawn.clone(), mark) {
            panic!("{other} and {mark} are both drawn as {drawn}");
        }
    }
}

#[test]
fn the_plain_set_is_for_a_windows_console_that_nothing_vouches_for() {
    let set = [None, Some(""), Some("value")];
    let says = |v: Option<&str>| v == Some("value");
    for wt_session in set {
        for term_program in set {
            for (term, capable) in [
                (None, false),
                (Some(""), false),
                (Some("dumb"), false),
                (Some("cygwin"), false),
                (Some("xterm-256color"), true),
                (Some("alacritty"), true),
            ] {
                let expected = if says(wt_session) || says(term_program) || capable {
                    Glyphs::Full
                } else {
                    Glyphs::Plain
                };
                let case = format!("{wt_session:?} {term_program:?} {term:?}");
                assert_eq!(
                    choose(true, wt_session, term_program, term),
                    expected,
                    "Windows, {case}"
                );
                assert_eq!(
                    choose(false, wt_session, term_program, term),
                    Glyphs::Full,
                    "another system, {case}"
                );
            }
        }
    }
}

#[test]
fn a_replacement_counts_with_its_own_width() {
    assert_eq!((width("⏎ open"), width("🔒")), (6, 2));
    assert_eq!(glyphs::text("⏎ open"), "⏎ open");
    let _plain = use_on_this_thread(Glyphs::Plain);
    assert_eq!(glyphs::text("⏎ open"), "Enter open");
    assert_eq!(width("⏎ open"), 10);
    assert_eq!(trunc("⏎ open", 10), "⏎ open");
    assert_eq!(width(&trunc("⏎ open", 9)), 9);
    assert_eq!(width(&pad_right("⏎", 8)), 8);
}
