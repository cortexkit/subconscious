//! The first download behind a proxy. `ck` asks for the real release list here, so
//! every proxy in these tests stops it before it leaves this computer.

use super::*;
use stand_in_proxy::{nobody, StandInProxy, REFUSED, VARIABLES, WANTS_SIGN_IN};

#[test]
fn the_first_download_names_the_proxy_that_stops_it() {
    let (refusing, asking) = (
        StandInProxy::start(REFUSED),
        StandInProxy::start(WANTS_SIGN_IN),
    );
    for (sign_in, place, what) in [
        ("", nobody(), "didn't answer."),
        (
            "",
            refusing.place.clone(),
            "refused the connection (status 403).",
        ),
        ("", asking.place.clone(), "wants a sign-in."),
        (
            "somebody:tr0ub4dor@",
            asking.place.clone(),
            "didn't accept the name and password.",
        ),
    ] {
        for (computer, from) in [
            (false, "HTTPS_PROXY"),
            (true, "this computer's network settings"),
        ] {
            let fixture = EntryFixture::new();
            let mut command = Command::new(env!("CARGO_BIN_EXE_ck-under-test"));
            configure(&mut command, fixture.root.path(), &fixture.index);
            for name in VARIABLES
                .into_iter()
                .chain(["CK_RELEASE_INDEX_URL", "CK_TEST_RELEASE_INDEX_PUBKEY"])
            {
                command.env_remove(name);
            }
            command.env("HTTPS_PROXY", format!("http://{sign_in}{place}"));
            if computer {
                command.env("CK_TEST_COMPUTER_PROXY", "1");
            }
            let output = command.args(ENTRY).output().unwrap();
            let said = text(&output.stdout);
            assert!(!said.contains("tr0ub4dor"), "{said}");
            let sentence = format!("CortexKit couldn't be downloaded. The proxy http://{place} from {from} {what} Check the proxy or ask your network's administrator, then try again.");
            let error = said
                .lines()
                .map(|line| serde_json::from_str::<Value>(line).unwrap())
                .find(|event| event["type"] == "error")
                .unwrap();
            assert_eq!(error["sentence"], json!(sentence), "{said}");
            assert_stream_refusal(output, "download_failed", true, &ENTRY);
            fixture.assert_no_files(&ENTRY);
        }
    }
    let tunnel = "CONNECT cortexkit.io:443 HTTP/1.1\r\n";
    let seen = refusing.seen();
    assert_eq!(seen.len(), 2, "one request each: {seen:?}");
    assert!(seen.iter().all(|head| head.starts_with(tunnel)), "{seen:?}");
}
