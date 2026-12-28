//! Text from settings, modules and files as `ck` writes it on a terminal.

/// The text on one line, readable in every script, without what a terminal obeys or
/// what hides or reorders other text. Those characters are named instead.
pub fn one_line(text: &str) -> String {
    let mut line = String::with_capacity(text.len());
    for ch in text.chars() {
        if matches!(ch, '\n' | '\r' | '\t') {
            line.extend(ch.escape_default());
        } else if ch.is_ascii_control() {
            line.push_str(&format!(r"\x{:02x}", ch as u32));
        } else if misleads(ch) {
            line.extend(ch.escape_unicode());
        } else {
            line.push(ch);
        }
    }
    line
}

/// Joiners and variation selectors stay: names in Persian or Hindi and many emoji need them.
fn misleads(ch: char) -> bool {
    ch.is_control()
        || matches!(ch,
            '\u{ad}' | '\u{61c}' | '\u{200b}' | '\u{200e}' | '\u{200f}'
            | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}'
            | '\u{fff9}'..='\u{fffb}' | '\u{e0000}'..='\u{e0fff}')
}

#[cfg(test)]
mod tests {
    use super::one_line;

    #[test]
    fn names_stay_readable_and_nothing_steers_the_terminal() {
        for name in [
            "/Users/Jörg Müller/Projekt Äpfel & Öl",
            "東京",
            "می‌خواهم",
            "👩‍💻 ⚙️",
            "",
        ] {
            assert_eq!(one_line(name), name);
        }
        assert_eq!(one_line("a\u{1b}[2J\u{7}\t\r\n"), r"a\x1b[2J\x07\t\r\n");
        assert_eq!(one_line("x\u{85}\u{9b}2J"), r"x\u{85}\u{9b}2J");
        assert_eq!(
            one_line("exe\u{202e}txt\u{200b}"),
            r"exe\u{202e}txt\u{200b}"
        );
    }
}
