//! Setup where a program inspects encrypted connections.

use super::*;
use inspecting_program::{Server, AUTHORITY_FILE, VALID};

const ACCEPTED: &str = "A program on this computer or in its network inspects encrypted connections, and CortexKit accepts it because its certificate is on this computer's list. Whoever runs that program can read what CortexKit sends to the internet, as with your browser.";
const UNKNOWN: &str = "A program on this computer or in its network inspects encrypted connections, but CortexKit can't find that program's certificate on this computer's list, so it can't connect to the internet. Ask the administrator to add the certificate to this computer's list, then try again.";

struct Network(Server);

impl Network {
    fn start() -> Self {
        Self(Server::start(
            VALID,
            "HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok",
        ))
    }

    /// `SSL_CERT_FILE` stands in for the computer's own list. It either has the
    /// authority of this network's certificates or no certificate at all.
    fn surround(&self, command: &mut Command, accepted: bool) {
        command
            .env("CK_TEST_INSPECTED_NETWORK_URL", &self.0.url)
            .env(
                "SSL_CERT_FILE",
                if accepted {
                    AUTHORITY_FILE
                } else {
                    "/dev/null"
                },
            )
            .env_remove("SSL_CERT_DIR");
        for proxy in ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"] {
            command.env_remove(proxy);
        }
    }
}

#[test]
fn setup_ends_well_and_says_once_what_the_inspected_network_means() {
    let network = Network::start();
    for (accepted, note) in [(true, ACCEPTED), (false, UNKNOWN)] {
        let fixture = installed("setup-network-inspected");
        let index = mc_index(&fixture);
        let mut command = stream_command(
            &fixture,
            &index,
            &["setup", "mc", "--yes", "--first-computer"],
        );
        network.surround(&mut command, accepted);
        let output = command.output().unwrap();

        let stdout = String::from_utf8_lossy(&output.stdout);
        assert_eq!(output.status.code(), Some(0), "{stdout}");
        assert_eq!(stdout.matches(note).count(), 1, "{stdout}");
        assert_eq!(
            stdout.matches("inspects encrypted connections").count(),
            1,
            "{stdout}"
        );
        assert!(!stdout.contains("UnknownIssuer"), "{stdout}");
    }
}

#[test]
fn setup_stream_ends_well_and_says_once_what_the_inspected_network_means() {
    let network = Network::start();
    for (accepted, note) in [(true, ACCEPTED), (false, UNKNOWN)] {
        let fixture = installed("setup-stream-network-inspected");
        let index = mc_index(&fixture);
        let mut command = stream_command(
            &fixture,
            &index,
            &["setup", "mc", "--stream", "--first-computer"],
        );
        network.surround(&mut command, accepted);
        let mut run = SetupRun::new(&mut command);
        let start = run.next();
        let question = run.question("confirm_plan");
        run.answer(&question, Some(0));
        let lines = run.finish(0, None);

        let notes = lines
            .iter()
            .filter(|event| event.to_string().contains("inspects encrypted connections"))
            .collect::<Vec<_>>();
        let [found] = notes[..] else {
            panic!("{lines:?}");
        };
        assert_eq!(
            (&found["type"], &found["kind"], &found["text"]),
            (&json!("summary_note"), &json!("text"), &json!(note))
        );
        let log = fs::read_to_string(start["log_path"].as_str().unwrap()).unwrap();
        assert!(log.contains("UnknownIssuer"), "{log}");
    }
}

#[test]
fn setup_that_changes_nothing_does_not_ask_about_the_network() {
    let network = Network::start();
    let fixture = installed("setup-network-unchanged");
    let index = serve_signed_index(|base| setup_index(base, None));
    let mut asked = Vec::new();
    for _ in 0..2 {
        // Whatever the first run still had to change, the second has nothing left.
        let mut command = stream_command(
            &fixture,
            &index,
            &["setup", "claustrum", "--yes", "--first-computer"],
        );
        network.surround(&mut command, true);
        let output = command.output().unwrap();
        assert!(output.status.success(), "{output:?}");
        asked.push(network.0.connections());
    }
    assert_eq!(asked[0], asked[1]);
}

/// Neither the system's `curl` nor the computer's list accepts the server that
/// has the release list.
#[test]
fn setup_that_cannot_download_names_the_administrator() {
    let network = Network::start();
    let fixture = installed("setup-network-unknown-certificate");
    let mut index = mc_index(&fixture);
    index.url = network.0.url.clone();
    let mut command = stream_command(
        &fixture,
        &index,
        &["setup", "mc", "--yes", "--first-computer"],
    );
    network.surround(&mut command, false);
    let output = command.output().unwrap();
    assert!(!output.status.success(), "{output:?}");
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let words = said.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(words.contains(UNKNOWN), "{said}");
}
