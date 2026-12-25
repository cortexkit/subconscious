//! What setup says when the vault can't use the key file that a person named with
//! `--key-path`. The vault ends with the same exit code when a key store fails,
//! so the words for that file must come from here, before anybody reads the code.

use std::path::Path;

use super::components::display_home_path;

/// `ck auth` ends with this code when it can't get the vault's key.
const NO_KEY: i32 = 4;
/// Begins the line that [`refusal`] puts in front of a technical error.
const REFUSED: &str = "The vault can't use the key file ";
/// The vault's words for a file that holds something else than a key.
const NO_KEY_INSIDE: &str = "stored key material is invalid: ";

/// Put what the vault said about the key file in front of `error`. `code` and
/// `output` are the exit code and the error output of `ck auth bootstrap`.
/// Other failures stay as they are.
pub(super) fn refusal(key_path: &Path, code: Option<i32>, output: &str, error: String) -> String {
    if code != Some(NO_KEY) {
        return error;
    }
    let reason = output
        .lines()
        .find_map(|line| line.trim().strip_prefix("error: "))
        .map(|line| line.strip_prefix("master key: ").unwrap_or(line).trim())
        .filter(|reason| !reason.is_empty())
        .unwrap_or("it didn't say why");
    format!(
        "{REFUSED}{}: {reason}\n{error}",
        display_home_path(key_path)
    )
}

/// The sentences for a person in an error from [`refusal`], in the terminal and
/// in the app.
pub(super) fn sentences(error: &str) -> Option<(String, String)> {
    let line = error.lines().next()?;
    if !line.starts_with(REFUSED) {
        return None;
    }
    // Only a file without a key asks for a new one. A key that the vault refuses
    // for another reason may be the only one that opens it.
    let (line, wrong_content) = match line.split_once(NO_KEY_INSIDE) {
        Some((start, reason)) => (format!("{start}{reason}"), true),
        None => (line.to_owned(), false),
    };
    let line = line.trim_end_matches('.');
    let next = if !wrong_content {
        "Correct that, then run ck setup again."
    } else if cfg!(windows) {
        "Run ck setup again and name a file that doesn't exist yet. The vault then makes the key in it."
    } else {
        "Make a right one with `(umask 077; openssl rand -hex 32 > ~/ck-vault-key)`, then run ck setup again with `--key-path ~/ck-vault-key`."
    };
    Some((
        format!("{line}. {next}"),
        format!("{line}. Correct that, then try again."),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ERROR: &str = "ck auth bootstrap failed with exit status: 4";

    fn said(output: &str) -> String {
        let error = refusal(Path::new("/keys/vault"), Some(4), output, ERROR.into());
        assert!(error.ends_with(ERROR), "{error}");
        sentences(&error).unwrap().0
    }

    #[test]
    fn a_file_without_a_key_names_the_reason_and_how_to_make_a_right_one() {
        let said = said(
            "error: master key: stored key material is invalid: expected 64 hex chars, got 8\n",
        );
        assert!(
            said.starts_with(
                "The vault can't use the key file /keys/vault: expected 64 hex chars, got 8. "
            ),
            "{said}"
        );
        #[cfg(not(windows))]
        assert!(
            said.contains("`(umask 077; openssl rand -hex 32 > ~/ck-vault-key)`"),
            "{said}"
        );
    }

    #[test]
    fn another_reason_never_asks_for_a_new_key() {
        assert_eq!(
            said("error: master key: unsafe operator key file: /keys/vault has group or other permissions; run chmod 600 /keys/vault\n"),
            "The vault can't use the key file /keys/vault: unsafe operator key file: /keys/vault has group or other permissions; run chmod 600 /keys/vault. Correct that, then run ck setup again."
        );
        assert_eq!(
            said(""),
            "The vault can't use the key file /keys/vault: it didn't say why. Correct that, then run ck setup again."
        );
    }

    #[test]
    fn only_the_vaults_missing_key_is_about_the_file() {
        for code in [None, Some(1), Some(3)] {
            let error = refusal(Path::new("/keys/vault"), code, "error: x", ERROR.into());
            assert_eq!(error, ERROR);
            assert_eq!(sentences(&error), None);
        }
    }
}
