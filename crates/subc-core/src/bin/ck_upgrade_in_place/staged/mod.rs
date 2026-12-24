use std::{ffi::OsString, path::PathBuf};

use subc_control::DaemonPrepareUpgradeRequest;

mod results;

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod driver;

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod prepare;

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod reconcile;

pub(in super::super) mod release;

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod serving;

pub(in super::super) struct Options {
    #[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]
    path: PathBuf,
    #[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]
    request: DaemonPrepareUpgradeRequest,
}

pub(in super::super) fn invocation(argv: &[OsString]) -> Option<Result<Options, &'static str>> {
    let mut args = argv.get(1..)?.iter().peekable();
    let mut selectors = Vec::new();
    let mut bad_selector = false;
    loop {
        match args.next()?.to_str()? {
            "--subc" => {
                if let Some(path) = path_value(args.peek().copied()) {
                    selectors.push(path);
                    args.next();
                } else {
                    bad_selector = true;
                }
            }
            "--json" | "--verbose" => (),
            "daemon" => break,
            _ => return None,
        }
    }

    let mut tail = args;
    let mut words = Vec::new();
    while let Some(word) = tail.next() {
        if word == "--subc" {
            if let Some(path) = path_value(tail.peek().copied()) {
                selectors.push(path);
                tail.next();
            } else {
                bad_selector = true;
            }
        } else if word != "--json" && word != "--verbose" {
            words.push(word);
        }
    }
    // Detect only the private spelling, without registering it in public help.
    if words.first().is_none_or(|word| *word != "upgrade")
        || !words.iter().any(|word| *word == "--staged-sha256")
    {
        return None;
    }
    Some((|| {
        if bad_selector || selectors.len() != 1 {
            return Err("staged_upgrade_requires_one_explicit_subc");
        }
        let [_, flag, digest_flag, digest] = words.as_slice() else {
            return Err("invalid_staged_upgrade_arguments");
        };
        if *flag != "--in-place" || *digest_flag != "--staged-sha256" {
            return Err("invalid_staged_upgrade_arguments");
        }
        let request = DaemonPrepareUpgradeRequest::new(digest.to_str().unwrap_or_default())
            .map_err(|_| "invalid_staged_upgrade_digest")?;
        if !cfg!(any(target_os = "linux", target_os = "macos")) {
            return Err("staged_upgrade_unsupported");
        }
        Ok(Options {
            path: selectors[0].into(),
            request,
        })
    })())
}

fn path_value(word: Option<&OsString>) -> Option<&OsString> {
    word.filter(|word| {
        !word.is_empty() && (*word == "-" || !word.as_encoded_bytes().starts_with(b"-"))
    })
}

pub(in super::super) async fn run(invocation: Result<Options, &'static str>) -> i32 {
    let result = match invocation {
        Err(reason) => results::Final::refused(reason),
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        Ok(options) => driver::run(options).await,
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        Ok(_) => results::Final::refused("staged_upgrade_unsupported"),
    };
    result.emit().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn staged_spelling_is_private_and_platform_gated() {
        let digest = "f".repeat(64);
        let args = |words: &[&str]| words.iter().map(OsString::from).collect::<Vec<_>>();
        assert!(invocation(&args(&["ck", "daemon", "upgrade", "--in-place"])).is_none());
        assert!(invocation(&args(&[
            "ck",
            "external",
            "daemon",
            "upgrade",
            "--staged-sha256",
            &digest
        ]))
        .is_none());
        let explicit = args(&[
            "ck",
            "daemon",
            "upgrade",
            "--in-place",
            "--staged-sha256",
            &digest,
            "--subc",
            "fixture.json",
        ]);
        let parsed = invocation(&explicit).unwrap();
        if cfg!(any(target_os = "linux", target_os = "macos")) {
            let options = parsed.unwrap();
            assert_eq!(options.path, PathBuf::from("fixture.json"));
            assert_eq!(options.request.executable_sha256(), digest);
        } else {
            assert_eq!(parsed.err(), Some("staged_upgrade_unsupported"));
        }
    }
}
