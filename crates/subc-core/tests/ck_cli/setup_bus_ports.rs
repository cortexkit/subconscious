use super::*;
use std::net::{Ipv4Addr, TcpListener};

fn stuck_bus(fixture: &SetupFixture, hand_set: bool) -> (TcpListener, PathBuf, PathBuf) {
    let data = fixture.data_home.join("cortexkit");
    let config = fixture.config_home.join("cortexkit/subc.jsonc");
    let server = data.join("nats/server.conf");
    let listener = (14222..=15212)
        .step_by(10)
        .find_map(|port| TcpListener::bind((Ipv4Addr::LOCALHOST, port)).ok())
        .expect("a socket for the test to hold");
    let port = listener.local_addr().unwrap().port();
    fs::write(&server, format!(
        "# Written by `ck-bus install-apply`; re-run it rather than editing this file.\nlisten: \"127.0.0.1:{port}\"\nhttp: \"127.0.0.1:{}\"\n",
        port + 4000,
    )).unwrap();
    let (_, mut settings) = subc_jsonc::read_document(&config).unwrap();
    let url_port = port + u16::from(hand_set);
    settings["modules"]["ckbus"]["env"]["CKBUS_NATS_URL"] =
        json!(format!("nats://127.0.0.1:{url_port}"));
    fs::write(&config, serde_json::to_vec(&settings).unwrap()).unwrap();
    let manifest = data.join("installer-manifest.json");
    let mut inventory: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    let trust = inventory["mutations"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|row| row["kind"] == "bus-trust")
        .unwrap();
    trust["activation_pending"] = json!(true);
    fs::write(manifest, serde_json::to_vec(&inventory).unwrap()).unwrap();
    (listener, config, server)
}

#[test]
fn setup_repairs_a_stuck_message_bus_while_a_real_listener_holds_its_port() {
    let fixture = SetupFixture::installed("setup-stuck-bus");
    let (listener, config, server) = stuck_bus(&fixture, false);
    let old = listener.local_addr().unwrap().port();
    let index = serve_signed_index(|base| setup_index(base, None));
    let output = fixture
        .command(&index, &["setup"])
        .env(
            "CK_TEST_SETUP_BUS_PORTS",
            fixture.data_home.join("cortexkit"),
        )
        .output()
        .unwrap();

    assert_exit(&output, 0);
    let (_, settings) = subc_jsonc::read_document(&config).unwrap();
    let url = settings["modules"]["ckbus"]["env"]["CKBUS_NATS_URL"]
        .as_str()
        .unwrap();
    let new = url
        .strip_prefix("nats://127.0.0.1:")
        .unwrap()
        .parse::<u16>()
        .unwrap();
    assert_ne!(old, new);
    assert!(text(&output.stdout).contains(&format!(
        "switched from ports {old} and {} to {new}",
        old + 4000
    )));
    let rendered = fs::read_to_string(server).unwrap();
    assert!(rendered.contains(&format!("listen: \"127.0.0.1:{new}\"")));
    assert!(rendered.contains(&format!("http: \"127.0.0.1:{}\"", new + 4000)));
}

#[test]
fn setup_summary_names_the_message_bus_and_the_taken_port() {
    let fixture = SetupFixture::installed("setup-bus-summary");
    let (listener, _, _) = stuck_bus(&fixture, true);
    let port = listener.local_addr().unwrap().port();
    let index = serve_signed_index(|base| setup_index(base, None));
    let output = fixture
        .command(&index, &["setup"])
        .env(
            "CK_TEST_SETUP_BUS_PORTS",
            fixture.data_home.join("cortexkit"),
        )
        .output()
        .unwrap();

    assert_exit(&output, 1);
    let stdout = text(&output.stdout);
    assert!(stdout.contains("Not finished:"), "{stdout}");
    assert!(
        stdout.contains("The message bus could not start."),
        "{stdout}"
    );
    assert!(stdout.contains(&format!("uses port {port}.")), "{stdout}");
    assert!(
        !stdout.contains("This part could not be installed."),
        "{stdout}"
    );
}
