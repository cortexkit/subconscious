//! Who signed a program file, as Apple's `codesign` tells it. Each question
//! has a time limit, and none of them starts the program.

use subc_control::config::{ConfigProgramSigner, ConfigSignerState};

pub(crate) struct Signature {
    /// The name in the certificate that the file is signed with.
    pub(crate) name: Option<String>,
    pub(crate) team: Option<String>,
    /// The signature protects the content, but names nobody.
    nameless: bool,
    cdhash: Option<String>,
}

fn parse(details: &str) -> Signature {
    let field = |key| details.lines().find_map(|line| line.strip_prefix(key));
    let owned = |text: &str| text.to_owned();
    Signature {
        // The signer's own certificate comes first, then those above it.
        name: field("Authority=")
            .filter(|name| *name != "(unavailable)")
            .map(owned),
        // Without a team, codesign writes "not set".
        team: field("TeamIdentifier=")
            .filter(|team| !team.is_empty() && team.bytes().all(|b| b.is_ascii_alphanumeric()))
            .map(owned),
        nameless: field("Signature=") == Some("adhoc"),
        cdhash: field("CDHash=").map(owned),
    }
}

/// What to say about a file with this signature. `hashes` name the content
/// that the caller has read, and `fits` is whether `codesign` found that the
/// signature fits the file. The path can lead to another file by now, and then
/// nothing said about it holds for the one the caller read.
fn verdict(signature: Signature, hashes: &[String], fits: bool) -> ConfigProgramSigner {
    if !signature
        .cdhash
        .is_some_and(|cdhash| hashes.contains(&cdhash))
    {
        return ConfigProgramSigner::new(ConfigSignerState::NotChecked);
    }
    if !fits {
        return ConfigProgramSigner::new(ConfigSignerState::Invalid);
    }
    if signature.nameless {
        return ConfigProgramSigner::new(ConfigSignerState::Unsigned);
    }
    let mut signer = ConfigProgramSigner::new(ConfigSignerState::Signed);
    signer.name = signature.name;
    signer.team = signature.team;
    signer
}

#[cfg(target_os = "macos")]
pub(crate) use codesign::{describe, signer};

#[cfg(target_os = "macos")]
mod codesign {
    use super::*;
    use crate::control::upgrade_in_place::bounded_output;
    use std::path::Path;

    async fn ask(arguments: &[&str], path: &Path) -> Option<std::process::Output> {
        let mut command = tokio::process::Command::new("/usr/bin/codesign");
        command.args(arguments).arg("--").arg(path);
        bounded_output(command).await.ok()
    }

    /// The signature of the file, not yet checked against its content.
    pub(crate) async fn describe(path: &Path) -> Option<Signature> {
        let output = ask(&["-d", "--verbose=4"], path).await?;
        output
            .status
            .success()
            .then(|| std::str::from_utf8(&output.stderr).ok().map(parse))
            .flatten()
    }

    pub(crate) async fn signer(path: &Path, hashes: &[String]) -> ConfigProgramSigner {
        let checked = async {
            let signature = describe(path).await?;
            // 1 says that the signature doesn't fit. Any other end of codesign
            // says nothing about the file.
            // Without `--all-architectures` it looks only at the part of the
            // file that this Mac would run.
            let check = ["--verify", "--strict", "--all-architectures"];
            let fits = match ask(&check, path).await?.status.code()? {
                0 => true,
                1 => false,
                _ => return None,
            };
            Some(verdict(signature, hashes, fits))
        };
        checked
            .await
            .unwrap_or_else(|| ConfigProgramSigner::new(ConfigSignerState::NotChecked))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DETAILS: &str = "Executable=/Applications/demo\n\
        Identifier=demo\n\
        CandidateCDHash sha256=0123\n\
        CDHash=0123\n\
        Authority=Developer ID Application: Example (EXAMPLE123)\n\
        Authority=Developer ID Certification Authority\n\
        TeamIdentifier=EXAMPLE123\n";

    #[test]
    fn a_signer_is_named_only_for_the_file_that_was_read_and_fits() {
        let check = |details: &str, fits| verdict(parse(details), &["0123".into()], fits);
        let signed = check(DETAILS, true);
        assert_eq!(signed.state, ConfigSignerState::Signed);
        assert_eq!(
            signed.name.as_deref(),
            Some("Developer ID Application: Example (EXAMPLE123)")
        );
        assert_eq!(signed.team.as_deref(), Some("EXAMPLE123"));

        let nameless = |signer: ConfigProgramSigner, state| {
            assert_eq!(signer, ConfigProgramSigner::new(state));
        };
        nameless(check(DETAILS, false), ConfigSignerState::Invalid);
        nameless(
            check(&DETAILS.replace("CDHash=0123", "CDHash=4567"), true),
            ConfigSignerState::NotChecked,
        );
        nameless(
            check(
                "CDHash=0123\nSignature=adhoc\nTeamIdentifier=not set\n",
                true,
            ),
            ConfigSignerState::Unsigned,
        );
        let without_team = check(&DETAILS.replace("=EXAMPLE123\n", "=not set\n"), true);
        assert_eq!(without_team.state, ConfigSignerState::Signed);
        assert_eq!(without_team.team, None);
    }
}
