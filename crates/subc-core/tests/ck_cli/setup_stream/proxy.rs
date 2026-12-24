//! Setup behind a proxy that lets nothing through.

use super::*;
use stand_in_proxy::{nobody, StandInProxy, REFUSED, VARIABLES};

const PASSWORD: &str = "tr0ub4dor";

/// `curl` with its arguments written down.
fn watch_curl(fixture: &SetupFixture) -> PathBuf {
    let arguments = fixture._root.path().join("curl-arguments");
    write_executable(
        &fixture.tools.join("curl"),
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" >> '{}'\nexec /usr/bin/curl \"$@\"\n",
            arguments.display()
        ),
    );
    arguments
}

#[test]
fn setup_that_a_proxy_stops_names_it_and_never_shows_its_password() {
    let refusing = StandInProxy::start(REFUSED);
    for (place, what) in [
        (nobody(), "didn't answer."),
        (
            refusing.place.clone(),
            "refused the connection (status 403).",
        ),
    ] {
        let sentence = format!("The proxy http://{place} from this computer's network settings {what} Check the proxy or ask your network's administrator, then try again.");
        for args in [
            &["setup", "mc", "--yes", "--first-computer"][..],
            &["setup", "mc", "--yes", "--first-computer", "--verbose"],
            &["setup", "mc", "--stream", "--first-computer"],
        ] {
            let fixture = installed("setup-proxy");
            let arguments = watch_curl(&fixture);
            let mut index = mc_index(&fixture);
            index.url = "https://releases.test/index.json".into();
            let mut command = stream_command(&fixture, &index, args);
            for name in VARIABLES {
                command.env_remove(name);
            }
            command
                .env("HTTPS_PROXY", format!("http://somebody:{PASSWORD}@{place}"))
                .env("CK_TEST_COMPUTER_PROXY", "1");
            let output = command.stdin(Stdio::null()).output().unwrap();
            assert!(!output.status.success(), "{output:?}");
            let said = format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            let words = said.split_whitespace().collect::<Vec<_>>().join(" ");
            assert!(words.contains(&sentence), "{args:?}: {said}");

            let arguments = fs::read_to_string(arguments).unwrap();
            assert!(arguments.contains("--config\n-\n"), "{arguments}");
            for written in files_below(fixture._root.path())
                .iter()
                .map(|file| fs::read(file).unwrap_or_default())
                .chain([said.into_bytes(), arguments.into_bytes()])
            {
                let written = String::from_utf8_lossy(&written);
                assert!(!written.contains(PASSWORD), "{args:?}: {written}");
            }
        }
    }
    let seen = refusing.seen();
    assert!(!seen.is_empty());
    assert!(
        seen.iter()
            .all(|head| head.starts_with("CONNECT releases.test:443 ")),
        "{seen:?}"
    );
}

fn files_below(folder: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
        match entry.file_type() {
            Ok(kind) if kind.is_dir() => files.extend(files_below(&entry.path())),
            Ok(kind) if kind.is_file() => files.push(entry.path()),
            _ => {}
        }
    }
    files
}
