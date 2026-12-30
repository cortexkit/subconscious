//! Optional plain-text release notes carried by the signed release index.

use semver::Version;
use serde::Deserialize;

use crate::IndexComponent;

pub const MAX_BYTES: usize = 32 * 1024;

/// A checked declaration. The file itself still needs its length and digest verified.
#[derive(Clone, Debug, Deserialize)]
pub struct Asset {
    pub url: String,
    #[serde(default)]
    pub source_url: Option<String>,
    pub sha256: String,
    pub bytes: usize,
}

impl IndexComponent {
    pub fn changelog_asset(&self) -> Option<Asset> {
        let mut asset: Asset = serde_json::from_str(self.changelog.as_ref()?.get()).ok()?;
        if asset.bytes == 0
            || asset.bytes > MAX_BYTES
            || asset.sha256.len() != 64
            || !asset.sha256.bytes().all(|b| b.is_ascii_hexdigit())
            || asset.url.is_empty()
        {
            return None;
        }
        asset.sha256.make_ascii_lowercase();
        Some(asset)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct ParseError {
    pub reason: &'static str,
    /// One-based line number, or none for an error with the entire file.
    pub line: Option<usize>,
}

#[derive(Clone, Debug)]
pub struct Section {
    pub version: Version,
    pub changes: Vec<String>,
}

#[derive(Debug)]
pub struct Changelog(Vec<Section>);

pub struct Selection<'a> {
    pub entries: Vec<&'a Section>,
    pub earlier_missing: bool,
}

impl Changelog {
    /// Select `from < version <= to`, or just `to` when there is no installed version.
    pub fn select(&self, from: Option<&Version>, to: &Version) -> Selection<'_> {
        let entries = self
            .0
            .iter()
            .filter(|section| {
                let version = &section.version;
                match from {
                    Some(from) => {
                        version.cmp_precedence(from).is_gt() && !version.cmp_precedence(to).is_gt()
                    }
                    None => version.cmp_precedence(to).is_eq(),
                }
            })
            .collect();
        let earlier_missing = from.is_some_and(|from| {
            self.0
                .last()
                .is_some_and(|oldest| oldest.version.cmp_precedence(from).is_gt())
        });
        Selection {
            entries,
            earlier_missing,
        }
    }
}

/// Parse the full file and require the first heading to name its release exactly.
pub fn parse(bytes: &[u8], expected_version: &str) -> Result<Changelog, ParseError> {
    let file_error = |reason| ParseError { reason, line: None };
    if bytes.len() > MAX_BYTES {
        return Err(file_error("too_large"));
    }
    if bytes.is_empty() || bytes.starts_with(b"\xef\xbb\xbf") || bytes.contains(&b'\r') {
        return Err(file_error("encoding"));
    }
    let text = std::str::from_utf8(bytes).map_err(|_| file_error("encoding"))?;
    let mut lines = text
        .strip_suffix('\n')
        .unwrap_or(text)
        .split('\n')
        .enumerate()
        .peekable();
    let mut sections: Vec<Section> = Vec::new();
    let mut heading = 0;
    while let Some((index, line)) = lines.next() {
        let at = |reason| ParseError {
            reason,
            line: Some(index + 1),
        };
        if let Some(version) = line.strip_prefix("## ") {
            if sections.last().is_some_and(|s| s.changes.is_empty()) {
                return Err(at("entry"));
            }
            let parsed = Version::parse(version).map_err(|_| at("heading"))?;
            if !parsed.build.is_empty() {
                return Err(at("heading"));
            }
            match sections.last() {
                None if version != expected_version => return Err(at("version_mismatch")),
                Some(previous) if parsed >= previous.version => return Err(at("order")),
                _ => {}
            }
            sections.push(Section {
                version: parsed,
                changes: Vec::new(),
            });
            heading = index + 1;
        } else {
            let section = sections.last_mut().ok_or_else(|| at("preamble"))?;
            if line.is_empty()
                && !section.changes.is_empty()
                && lines
                    .peek()
                    .is_some_and(|(_, next)| next.starts_with("## "))
            {
                continue;
            }
            let entry = line.strip_prefix("- ").ok_or_else(|| at("entry"))?;
            if section.changes.len() == 10 {
                return Err(at("too_many_entries"));
            }
            validate_entry(entry).map_err(at)?;
            section.changes.push(entry.into());
        }
    }
    if sections.last().is_some_and(|s| s.changes.is_empty()) {
        return Err(ParseError {
            reason: "entry",
            line: Some(heading),
        });
    }
    Ok(Changelog(sections))
}

fn validate_entry(text: &str) -> Result<(), &'static str> {
    if text.is_empty() || text.starts_with(' ') || text.ends_with(' ') || text.chars().count() > 200
    {
        return Err("entry");
    }
    if text.chars().any(|c| {
        c.is_control() || matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    }) || text.contains("](") || text.contains("![")
        || text.as_bytes().windows(2).any(|w| w[0] == b'<' && (w[1].is_ascii_alphabetic() || matches!(w[1], b'/' | b'!')))
    {
        return Err("text_not_plain");
    }
    let lower = text.to_ascii_lowercase();
    if lower.contains("http://") || lower.contains("https://") {
        return Err("text_not_plain");
    }
    Ok(())
}

#[cfg(test)]
mod tests;
