//! Setup where only the system's `curl` accepts the network's certificates.

use super::*;

#[path = "../../common/inspecting_program/mod.rs"]
mod inspecting_program;
use inspecting_program::{Server, VALID};

const NOTE: &str = "A program on this computer or in its network inspects encrypted connections. CortexKit doesn't support that yet, so signing in and answers from AI providers fail. Exclude CortexKit's programs from the inspection (antivirus programs call it \"HTTPS scanning\"), or ask your company's IT for an exception.";

struct Network(Server);

impl Network {
    fn start() -> Self {
        Self(Server::start(
            VALID,
            "HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok",
        ))
    }

    /// `curl` trusts the authority of this network's certificates only when
    /// `CURL_CA_BUNDLE` names it, as if it were on the computer's list.
    fn surround(&self, command: &mut Command, inspected: bool) {
        command.env("CK_TEST_INSPECTED_NETWORK_URL", &self.0.url);
        if inspected {
            command.env(
                "CURL_CA_BUNDLE",
                concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/tests/common/inspecting_program/ca.pem"
                ),
            );
        }
        for proxy in ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"] {
            command.env_remove(proxy);
        }
    }
}

#[test]
fn setup_ends_well_and_says_once_that_the_network_is_inspected() {
    let network = Network::start();
    for inspected in [false, true] {
        let fixture = installed("setup-network-inspected");
        let index = mc_index(&fixture);
        let mut command = stream_command(
            &fixture,
            &index,
            &["setup", "mc", "--yes", "--first-computer"],
        );
        network.surround(&mut command, inspected);
        let output = command.output().unwrap();

        let stdout = String::from_utf8_lossy(&output.stdout);
        assert_eq!(output.status.code(), Some(0), "{stdout}");
        assert_eq!(
            stdout.matches(NOTE).count(),
            usize::from(inspected),
            "{stdout}"
        );
        assert!(!stdout.contains("UnknownIssuer"), "{stdout}");
    }
}

#[test]
fn setup_stream_ends_well_and_says_once_that_the_network_is_inspected() {
    let network = Network::start();
    for inspected in [false, true] {
        let fixture = installed("setup-stream-network-inspected");
        let index = mc_index(&fixture);
        let mut command = stream_command(
            &fixture,
            &index,
            &["setup", "mc", "--stream", "--first-computer"],
        );
        network.surround(&mut command, inspected);
        let mut run = SetupRun::new(&mut command);
        let start = run.next();
        let question = run.question("confirm_plan");
        run.answer(&question, Some(0));
        let lines = run.finish(0, None);

        let notes = lines
            .iter()
            .filter(|event| event.to_string().contains("inspects encrypted connections"))
            .collect::<Vec<_>>();
        assert_eq!(notes.len(), usize::from(inspected), "{lines:?}");
        for note in notes {
            assert_eq!(
                (&note["type"], &note["kind"], &note["text"]),
                (&json!("summary_note"), &json!("text"), &json!(NOTE))
            );
        }
        let log = fs::read_to_string(start["log_path"].as_str().unwrap()).unwrap();
        assert_eq!(log.contains("UnknownIssuer"), inspected, "{log}");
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
