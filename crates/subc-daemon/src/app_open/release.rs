//! Authenticate the kept release index before selecting an executable digest.

use std::io;

use super::{ImageRefusal, OperatorAppPolicy};
use cortexkit_release_index::verify_and_parse;
use ImageRefusal::*;

pub(super) fn expected_digest(policy: &OperatorAppPolicy) -> Result<String, ImageRefusal> {
    #[cfg(target_os = "linux")]
    let (root, platform) = (&policy.linux_release_index_dir, "linux");
    #[cfg(windows)]
    let (root, platform) = (&policy.windows_release_index_dir, "windows");
    let root = root.as_deref().ok_or(IndexMissing)?;
    let pair = read_kept_pair(root).map_err(|error| match error.kind() {
        io::ErrorKind::NotFound => IndexMissing,
        _ => IndexSignatureInvalid,
    })?;
    let target = match (platform, std::env::consts::ARCH) {
        ("linux", "x86_64") => "linux-x64",
        ("linux", "aarch64") => "linux-arm64",
        ("windows", "x86_64") => "windows-x64",
        ("windows", "aarch64") => "windows-arm64",
        _ => return Err(AssetMissing),
    };
    digest_from_pair(policy, target, &pair.bytes, &pair.signature)
}

fn digest_from_pair(
    policy: &OperatorAppPolicy,
    target: &str,
    bytes: &[u8],
    signature: &str,
) -> Result<String, ImageRefusal> {
    let verify = || {
        #[cfg(test)]
        if let Some(key) = &policy.release_index_test_key {
            return cortexkit_release_index::verify_and_parse_with_key(bytes, signature, key);
        }
        verify_and_parse(bytes, signature)
    };
    let index = verify().map_err(|_| IndexSignatureInvalid)?;
    let id = policy.release_index_identity().ok_or(AssetMissing)?;
    let component = index.components.get(id).ok_or(AssetMissing)?;
    let asset = component
        .assets
        .get(target)
        .and_then(|assets| assets.get(id))
        .ok_or(AssetMissing)?;
    let digest = asset.executable_sha256.clone().ok_or(DigestMissing)?;
    #[cfg(target_os = "linux")]
    let admitted = cortexkit_release_index::linux::meets_linux_release_floor(
        component.version.as_deref(),
        &policy.linux_floor,
    );
    #[cfg(windows)]
    let admitted = crate::operator_apps::meets_release_floor(
        component.version.as_deref(),
        policy.release_floor(),
    );
    if !admitted {
        return Err(BelowFloor);
    }
    Ok(digest)
}

#[cfg(target_os = "linux")]
use cortexkit_release_index::linux::read_kept_pair;

#[cfg(windows)]
struct KeptPair {
    bytes: Vec<u8>,
    signature: String,
}

#[cfg(windows)]
fn read_kept_pair(root: &std::path::Path) -> io::Result<KeptPair> {
    use std::{fs, io::Read};

    // Take one snapshot of the generation pointer; neither file is read via
    // `current` again. The release signature also rejects any mismatched pair.
    let generation = fs::read_link(root.join("current"))?;
    if generation.file_name() != Some(generation.as_os_str())
        || !generation
            .as_os_str()
            .as_encoded_bytes()
            .starts_with(b"gen-")
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid release index generation",
        ));
    }
    let directory = root.join(generation);
    let read = |name, limit: u64| -> io::Result<Vec<u8>> {
        let file =
            subc_os::open_regular_nofollow(&directory.join(name)).map_err(|error| match error {
                subc_os::OpenRegularError::Io(error) => error,
                other => io::Error::other(other),
            })?;
        let mut bytes = Vec::new();
        file.take(limit + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > limit {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "kept release index exceeds its read limit",
            ));
        }
        Ok(bytes)
    };
    let bytes = read("index.json", 64 * 1024 * 1024)?;
    let signature = String::from_utf8(read("index.json.sig", 1024)?)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    Ok(KeptPair { bytes, signature })
}

#[cfg(all(test, windows))]
mod tests {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    use ed25519_dalek::{Signer, SigningKey};

    use super::*;
    use crate::{app_open::verify_held_digest, operator_apps::checksum_builds::hash_image};

    const IMAGE: &[u8] = b"held Windows app image";

    fn signed_digest(version: &str) -> Result<String, ImageRefusal> {
        let key = SigningKey::from_bytes(&[7; 32]);
        let mut policy: OperatorAppPolicy = super::super::tests::test_policy().into();
        policy.release_index_test_key = Some(key.verifying_key().to_bytes());
        let bytes = serde_json::to_vec(&serde_json::json!({
            "schema": 1, "channel": "stable", "generated_at_ms": 1,
            "components": {"alfonso-desktop": {"release": format!("v{version}"), "version": version,
                "assets": {"windows-x64": {"alfonso-desktop": {
                    "url": "https://example.com/desktop.zip", "sha256": "archive-digest",
                    "executable_sha256": hash_image(IMAGE).unwrap()
                }}}
            }}
        }))
        .unwrap();
        let signature = STANDARD.encode(key.sign(&bytes).to_bytes());
        digest_from_pair(&policy, "windows-x64", &bytes, &signature)
    }

    #[test]
    fn windows_release_list_digest_matches_held_image() {
        let digest = signed_digest("1.2.10").unwrap();
        assert!(verify_held_digest(IMAGE, &digest).is_ok());
        assert!(matches!(
            verify_held_digest(b"replacement".as_slice(), &digest),
            Err(DigestMismatch)
        ));
    }

    #[test]
    fn windows_release_list_digest_below_floor_refused() {
        // This is lexically greater than 1.2.10, but lower in SemVer.
        assert!(matches!(signed_digest("1.2.9"), Err(BelowFloor)));
    }
}
