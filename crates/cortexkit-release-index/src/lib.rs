//! The signed CortexKit release index and its on-disk layout.

use std::collections::BTreeMap;

use base64::Engine;
use ed25519_dalek::{Signature, VerifyingKey};
use hex_literal::hex;
use semver::Version;
use serde::Deserialize;
use serde_json::value::RawValue;

pub mod changelog;

#[cfg(any(unix, windows))]
pub mod kept;

#[cfg(target_os = "linux")]
pub mod linux;

/// A new verifying key ships in readers before the index producer switches keys.
pub const RELEASE_INDEX_PUBKEY: [u8; 32] =
    hex!("abee088dcc7cc2a0ddcf979ae75b58437fb50c8a0f931306b6f9db055d676897");

/// Key generation expected when verifying `index.json.sig`.
pub const RELEASE_INDEX_KEY_GENERATION: u32 = 1;

/// A floor that admits no release at all. A build with it recognises no
/// released Alfonso, so a real CortexKit release must not ship it.
pub const RESERVED_RELEASE_FLOOR: Version = Version::new(u64::MAX, u64::MAX, u64::MAX);

/// The oldest Alfonso release that the CortexKit service recognises, on every
/// system. Everything that was signed with the release certificate before the
/// first public version stays out: 0.1.x, and 0.2.0, which only testers got.
pub const RELEASE_FLOOR: Version = Version::new(0, 2, 1);

/// Compare SemVer precedence, ignoring build metadata. An absent or unreadable
/// version does not pass, and [`RESERVED_RELEASE_FLOOR`] admits nothing,
/// including itself.
pub fn meets_release_floor(version: Option<&str>, floor: &Version) -> bool {
    *floor != RESERVED_RELEASE_FLOOR
        && version
            .and_then(|version| Version::parse(version).ok())
            .is_some_and(|version| version.cmp_precedence(floor).is_ge())
}

/// The signed release document. Unknown fields are ignored so that new fields
/// can be added without breaking existing readers.
#[derive(Clone, Debug, Deserialize)]
pub struct ReleaseIndex {
    pub schema: u32,
    pub channel: String,
    pub generated_at_ms: u64,
    #[serde(default)]
    pub components: BTreeMap<String, IndexComponent>,
}

impl ReleaseIndex {
    /// Whether this list still allows `version` of `component`: it isn't newer
    /// than the listed version and isn't below the lowest allowed one. An
    /// installed program or a kept download from an older list may be used only
    /// while the current list admits it.
    pub fn admits(&self, component: &str, version: &str) -> bool {
        let parse = |version: &str| Version::parse(version).ok();
        let Some(version) = parse(version) else {
            return false;
        };
        let Some(component) = self.components.get(component) else {
            return false;
        };
        let Some(listed) = component.version.as_deref().and_then(parse) else {
            return false;
        };
        !version.cmp_precedence(&listed).is_gt()
            && component.min_version.as_deref().is_none_or(|floor| {
                parse(floor).is_some_and(|floor| !version.cmp_precedence(&floor).is_lt())
            })
    }
}

#[derive(Clone, Debug, Deserialize)]
#[non_exhaustive]
pub struct IndexComponent {
    pub release: String,
    #[serde(default)]
    pub version: Option<String>,
    /// An omitted floor is allowed, but an explicitly supplied floor must be a string.
    #[serde(default, deserialize_with = "deserialize_present_string")]
    pub min_version: Option<String>,
    #[serde(default)]
    pub requires_core: Option<String>,
    /// Decode this declaration separately so malformed data only refuses its component.
    #[serde(default)]
    pub stores: Option<Box<RawValue>>,
    /// Named data formats; validate separately so a malformed map only refuses its component.
    #[serde(default)]
    pub formats: Option<Box<RawValue>>,
    /// How this release is brought back from a backup. Decode it separately, so a
    /// declaration that this program can't read only leaves the module out.
    #[serde(default)]
    pub restore: Option<Box<RawValue>>,
    /// Optional release notes; bad metadata does not make the component unreadable.
    #[serde(default)]
    pub changelog: Option<Box<RawValue>>,
    /// The source repository in `owner/project` form, when declared.
    #[serde(default)]
    pub repository: Option<String>,
    #[serde(default)]
    pub assets: BTreeMap<String, BTreeMap<String, IndexAsset>>,
}

fn deserialize_present_string<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    String::deserialize(deserializer).map(Some)
}

/// The release target label for this host, if it is supported by setup.
pub fn current_target() -> Option<&'static str> {
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    let mac_has_arm64 = *MAC_HAS_ARM64.get_or_init(|| {
        std::process::Command::new("/usr/sbin/sysctl")
            .args(["-n", "hw.optional.arm64"])
            .output()
            .is_ok_and(|output| output.status.success() && output.stdout.trim_ascii() == b"1")
    });
    #[cfg(not(all(target_os = "macos", target_arch = "x86_64")))]
    let mac_has_arm64 = false;
    target_for(std::env::consts::OS, std::env::consts::ARCH, mac_has_arm64)
}

#[cfg(all(target_os = "macos", target_arch = "x86_64"))]
static MAC_HAS_ARM64: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

fn target_for(os: &str, process_arch: &str, mac_has_arm64: bool) -> Option<&'static str> {
    match (os, process_arch) {
        ("macos", "aarch64") => Some("darwin-arm64"),
        // Rosetta runs an x86_64 process on a Mac that needs arm64 packages.
        ("macos", "x86_64") if mac_has_arm64 => Some("darwin-arm64"),
        ("macos", "x86_64") => Some("darwin-x64"),
        ("linux", "x86_64") => Some("linux-x64"),
        ("linux", "aarch64") => Some("linux-arm64"),
        ("windows", "x86_64") => Some("windows-x64"),
        ("windows", "aarch64") => Some("windows-arm64"),
        _ => None,
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct IndexAsset {
    pub url: String,
    /// Alternate location for the archive identified by `sha256`.
    #[serde(default)]
    pub source_url: Option<String>,
    pub sha256: String,
    #[serde(default)]
    pub bytes: u64,
    #[serde(default)]
    pub reports: Option<String>,
    /// SHA-256 of the executable itself, distinct from the archive's `sha256`.
    #[serde(default)]
    pub executable_sha256: Option<String>,
}

#[derive(Debug)]
pub enum VerifyError {
    SignatureInvalid,
    Malformed(serde_json::Error),
}

impl std::fmt::Display for VerifyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SignatureInvalid => f.write_str("release index signature is invalid"),
            Self::Malformed(error) => write!(f, "release index is malformed: {error}"),
        }
    }
}

impl std::error::Error for VerifyError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Malformed(error) => Some(error),
            Self::SignatureInvalid => None,
        }
    }
}

/// Return the compiled release key. Only test builds can override it at runtime.
pub fn release_index_pubkey() -> [u8; 32] {
    #[cfg(feature = "test-support")]
    if let Some(key) = std::env::var("CK_TEST_RELEASE_INDEX_PUBKEY")
        .ok()
        .and_then(|encoded| {
            base64::engine::general_purpose::STANDARD
                .decode(encoded)
                .ok()
        })
        .and_then(|decoded| decoded.try_into().ok())
    {
        return key;
    }
    RELEASE_INDEX_PUBKEY
}

/// Verify the exact index bytes before parsing. Freshness is a caller policy:
/// a kept index can describe an installed app long after it was downloaded.
pub fn verify_and_parse(bytes: &[u8], signature_base64: &str) -> Result<ReleaseIndex, VerifyError> {
    verify_and_parse_with_key(bytes, signature_base64, &release_index_pubkey())
}

/// Verify with an explicitly supplied key, rather than the compiled policy.
pub fn verify_and_parse_with_key(
    bytes: &[u8],
    signature_base64: &str,
    pubkey: &[u8; 32],
) -> Result<ReleaseIndex, VerifyError> {
    let signature = base64::engine::general_purpose::STANDARD
        .decode(signature_base64)
        .map_err(|_| VerifyError::SignatureInvalid)?;
    let signature =
        Signature::try_from(signature.as_slice()).map_err(|_| VerifyError::SignatureInvalid)?;
    let key = VerifyingKey::from_bytes(pubkey).map_err(|_| VerifyError::SignatureInvalid)?;
    key.verify_strict(bytes, &signature)
        .map_err(|_| VerifyError::SignatureInvalid)?;
    serde_json::from_slice(bytes).map_err(VerifyError::Malformed)
}

#[cfg(test)]
mod tests;
