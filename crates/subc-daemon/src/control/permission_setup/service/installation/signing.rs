use super::facts::hex;

/// The names under which our release signs `program`: its own as a single file,
/// and that of its app when it is the main program of one.
fn signing_names(program: &str) -> [String; 2] {
    let short = program.strip_prefix("ck-").unwrap_or(program);
    [program.to_owned(), format!("io.cortexkit.{short}")]
}

pub(super) fn details(output: &str, program: Option<&str>, hashes: &[[u8; 20]]) -> Option<String> {
    let field = |key| {
        let mut lines = output.lines().filter_map(|line| line.strip_prefix(key));
        let first = lines.next()?;
        lines.next().is_none().then_some(first)
    };
    let team = field("TeamIdentifier=")?;
    let hash = field("CDHash=")?;
    if team.is_empty()
        || !team.bytes().all(|byte| byte.is_ascii_alphanumeric())
        || output.lines().any(|line| line == "Signature=adhoc")
        || !hashes.iter().any(|expected| hex(expected) == hash)
        || program.is_some_and(|program| {
            !signing_names(program)
                .iter()
                .any(|name| field("Identifier=") == Some(name))
        })
    {
        return None;
    }
    Some(team.to_owned())
}

pub(super) fn matches_installation(
    output: &str,
    program: &str,
    team: &str,
    hashes: &[[u8; 20]],
) -> bool {
    details(output, Some(program), hashes).as_deref() == Some(team)
}

#[cfg(target_os = "macos")]
mod macos {
    use std::path::Path;

    use crate::control::upgrade_in_place::bounded_output;
    use subc_os::code_signature::self_cdhash;
    use tokio::{process::Command, runtime::Handle};

    fn codesign() -> Command {
        let mut command = Command::new("/usr/bin/codesign");
        command.env_clear();
        command
    }

    fn detail(path: &Path) -> Option<String> {
        let arch = if cfg!(target_arch = "aarch64") {
            "arm64"
        } else {
            "x86_64"
        };
        let mut command = codesign();
        command
            .args(["-d", "--verbose=4", "-a", arch, "--"])
            .arg(path);
        let result = Handle::current().block_on(bounded_output(command)).ok()?;
        result
            .status
            .success()
            .then(|| String::from_utf8(result.stderr).ok())
            .flatten()
    }

    /// The requirement in codesign's own language. The equals sign says that this
    /// is the text itself; without it, codesign looks for a file of that name.
    fn requirement(program: Option<&str>, team: &str, hashes: &[[u8; 20]]) -> String {
        let hashes = hashes
            .iter()
            .map(|hash| format!("cdhash H\"{}\"", super::hex(hash)))
            .collect::<Vec<_>>()
            .join(" or ");
        let mut requirement = format!(
            "=anchor apple generic and certificate leaf[subject.OU] = \"{team}\" and ({hashes})"
        );
        if let Some(program) = program {
            let [file, app] = super::signing_names(program);
            requirement.push_str(&format!(
                " and (identifier \"{file}\" or identifier \"{app}\")"
            ));
        }
        requirement
    }

    fn verify(path: &Path, program: Option<&str>, team: &str, hashes: &[[u8; 20]]) -> bool {
        let mut command = codesign();
        let requirement = requirement(program, team, hashes);
        // Check the signer, identifier and retained CodeDirectory hashes in the
        // static validation itself, not just in a separate description of the path.
        command.args(["--verify", "--strict", "-R", &requirement]);
        if program.is_some() {
            command.arg("--all-architectures");
        }
        command.arg("--").arg(path);
        Handle::current()
            .block_on(bounded_output(command))
            .is_ok_and(|output| output.status.success())
    }

    pub(in super::super) fn daemon_team() -> Option<String> {
        let path = std::env::current_exe().ok()?;
        let hash = self_cdhash().ok()?.0;
        let team = super::details(&detail(&path)?, None, &[hash])?;
        verify(&path, None, &team, &[hash]).then_some(team)
    }

    pub(in super::super) fn installed(
        path: &Path,
        program: &str,
        team: &str,
        hashes: &[[u8; 20]],
    ) -> bool {
        detail(path)
            .is_some_and(|output| super::matches_installation(&output, program, team, hashes))
            && verify(path, Some(program), team, hashes)
    }

    #[cfg(test)]
    mod tests {
        /// codesign answers 3 when it understood the requirement and the program,
        /// whose signature is fine, doesn't meet it. Anything else it doesn't
        /// understand ends with another number.
        #[test]
        fn codesign_understands_our_requirements() {
            for program in [None, Some("ck-cerebellum")] {
                let requirement = super::requirement(program, "5R5846NBPW", &[[1; 20], [2; 20]]);
                let output = std::process::Command::new("/usr/bin/codesign")
                    .args(["--verify", "--strict", "-R", &requirement, "--", "/bin/ls"])
                    .output()
                    .unwrap();
                assert_eq!(
                    output.status.code(),
                    Some(3),
                    "{requirement}: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
            }
        }
    }
}

#[cfg(target_os = "macos")]
pub(super) use macos::{daemon_team, installed};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_identifier_team_and_held_code_directory_all_must_match() {
        let name = "ck-cerebellum-fda";
        let team = "OURTEAM";
        let hashes = [[7; 20]];
        let valid = format!(
            "Identifier={name}\nTeamIdentifier={team}\nCDHash={}\n",
            hex(hashes[0])
        );
        let check = |text: &str| matches_installation(text, name, team, &hashes);
        assert!(check(&valid));
        assert!(!check(&valid.replace(name, "ck-cerebellum-fda-other")));
        // As the main program of its app, and not as that of another one.
        assert!(check(&valid.replace(name, "io.cortexkit.cerebellum-fda")));
        assert!(!check(&valid.replace(name, "io.cortexkit.cerebellum")));
        assert!(!check(
            &valid.replace(name, "io.cortexkit.ck-cerebellum-fda")
        ));
        assert!(!check(&valid.replace(team, "OTHERTEAM")));
        assert!(!check(&valid.replace(team, "not set")));
        assert!(!check(&valid.replace("TeamIdentifier=OURTEAM\n", "")));
        assert!(!check(&format!("{valid}Signature=adhoc\n")));
        assert!(!check(&valid.replace(&hex(hashes[0]), &hex([8; 20]))));
    }
}
