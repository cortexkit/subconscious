//! Optional Markdown release notes carried by the signed release index.

use semver::Version;
use serde::Deserialize;

use crate::IndexComponent;

pub const MAX_BYTES: usize = 256 * 1024;
const MAX_NOTES_BYTES: usize = 16 * 1024;

/// A checked declaration. The file itself still needs its length and digest verified.
#[derive(Clone, Debug, Deserialize)]
pub struct Asset {
    pub url: String,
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
}

#[derive(Clone, Debug, Deserialize)]
pub struct Section {
    #[serde(deserialize_with = "parse_version")]
    pub version: Version,
    pub published_at: String,
    pub notes: String,
    #[serde(default)]
    pub truncated: bool,
}

fn parse_version<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Version, D::Error> {
    String::deserialize(deserializer)?
        .parse()
        .map_err(serde::de::Error::custom)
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

/// Parse notes for the component that declared the asset in the signed list.
pub fn parse(bytes: &[u8], expected_component: &str) -> Result<Changelog, ParseError> {
    #[derive(Deserialize)]
    struct File {
        schema: u32,
        component: String,
        versions: Vec<Section>,
    }
    let file_error = |reason| ParseError { reason };
    if bytes.len() > MAX_BYTES {
        return Err(file_error("too_large"));
    }
    let file: File = serde_json::from_slice(bytes).map_err(|_| file_error("json"))?;
    if file.schema != 1 {
        return Err(file_error("schema"));
    }
    if file.component != expected_component {
        return Err(file_error("component"));
    }
    for section in &file.versions {
        if !section.version.build.is_empty() {
            return Err(file_error("version"));
        }
        if section.notes.trim().is_empty() || !notes_fit(section) {
            return Err(file_error("notes"));
        }
    }
    if file
        .versions
        .windows(2)
        .any(|pair| pair[0].version <= pair[1].version)
    {
        return Err(file_error("order"));
    }
    Ok(Changelog(file.versions))
}

fn notes_fit(section: &Section) -> bool {
    if section.notes.len() <= MAX_NOTES_BYTES {
        return true;
    }
    let Some((body, closing)) = section.notes.rsplit_once('\n') else {
        return false;
    };
    if !section.truncated || body.len() > MAX_NOTES_BYTES {
        return false;
    }
    // The writer may append the matching marker to complete a truncated code block.
    let mut open = None;
    for line in body.split('\n') {
        if let Some((marker, tail)) = fence(line) {
            match open {
                Some(active)
                    if marker.starts_with(active) && tail.trim_matches([' ', '\t']).is_empty() =>
                {
                    open = None
                }
                None if !marker.starts_with('`') || !tail.contains('`') => open = Some(marker),
                _ => {}
            }
        }
    }
    open == Some(closing)
}

fn fence(line: &str) -> Option<(&str, &str)> {
    let trimmed = line.trim_start_matches(' ');
    if line.len() - trimmed.len() > 3 {
        return None;
    }
    let line = trimmed;
    let marker = *line.as_bytes().first()?;
    if !matches!(marker, b'`' | b'~') {
        return None;
    }
    let count = line.bytes().take_while(|&b| b == marker).count();
    (count >= 3).then(|| line.split_at(count))
}

#[cfg(test)]
mod tests;
