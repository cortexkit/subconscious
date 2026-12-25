//! Updates through a proxy. The release list is on this computer and always goes
//! direct; its programs are on `files.test`, which only the test's proxy finds.

use super::{
    stand_in_proxy::{nobody, Proxy, StandInProxy, REFUSED, VARIABLES},
    upgrade_run::{error_codes, lines, Install},
    upgrade_undo::release,
    *,
};

const PASSWORD: &str = "tr0ub4dor";

fn programs_elsewhere() -> SignedIndex {
    serve_signed_index(|_| release("http://files.test", true, true))
}

fn with_proxy(command: &mut Command, variable: &str, proxy: &str) {
    for name in VARIABLES {
        command.env_remove(name);
    }
    command.env(variable, proxy);
}

#[test]
fn an_update_downloads_through_the_proxy() {
    let install = Install::new();
    let index = programs_elsewhere();
    let server = index.url.split('/').nth(2).unwrap().parse().unwrap();
    let proxy = StandInProxy::start(Proxy::LeadTo(server));
    let digest = install.digest(&index);
    let mut command = install.stream(&index, &digest, "--no-backup");
    let address = format!("http://somebody:{PASSWORD}@{}", proxy.place);
    with_proxy(&mut command, "HTTP_PROXY", &address);
    let output = command.output().unwrap();
    assert_exit(&output, 0);
    let seen = proxy.seen();
    assert!(!seen.is_empty(), "nothing went to the proxy");
    assert!(
        seen.iter().all(|head| head.contains("files.test")),
        "{seen:?}"
    );
}

#[test]
fn an_update_that_the_proxy_stops_names_it() {
    let install = Install::new();
    let index = programs_elsewhere();
    let digest = install.digest(&index);
    let refusing = StandInProxy::start(REFUSED);
    for (place, what) in [
        (nobody(), "didn't answer."),
        (
            refusing.place.clone(),
            "refused the connection (status 403).",
        ),
    ] {
        let mut command = install.stream(&index, &digest, "--no-backup");
        let address = format!("http://somebody:{PASSWORD}@{place}");
        with_proxy(&mut command, "HTTP_PROXY", &address);
        let output = command.output().unwrap();
        assert_exit(&output, 1);
        let said = lines(&output.stdout);
        assert_eq!(error_codes(&said), ["download_failed"]);
        let error = said.iter().find(|line| line["type"] == "error").unwrap();
        assert_eq!(
            error["sentence"],
            json!(format!("The download failed, so nothing was changed. The proxy http://{place} from HTTP_PROXY {what} Check the proxy or ask your network's administrator, then try again."))
        );
        let all = format!("{}{}", text(&output.stdout), text(&output.stderr));
        assert!(!all.contains(PASSWORD), "{all}");
    }
    let requests = index.requests.lock().unwrap();
    assert!(
        !requests.iter().any(|path| path.ends_with(".zip")),
        "{requests:?}"
    );
}

#[test]
fn a_review_names_the_proxy_that_keeps_the_list_away() {
    let install = Install::new();
    let mut index = programs_elsewhere();
    index.url = "https://releases.test/index.json".into();
    let place = nobody();
    let mut command = install.command(&index, &["--json", "upgrade", "--dry-run"]);
    with_proxy(
        &mut command,
        "https_proxy",
        &format!("http://somebody:{PASSWORD}@{place}"),
    );
    let output = command.output().unwrap();
    assert_exit(&output, 1);
    let review: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(review["error"]["code"], "offline", "{review}");
    // Windows doesn't tell the two spellings of a variable apart.
    let variable = if cfg!(windows) {
        "HTTPS_PROXY"
    } else {
        "https_proxy"
    };
    assert_eq!(
        review["error"]["sentence"],
        json!(format!("The list of updates couldn't be downloaded. The proxy http://{place} from {variable} didn't answer. Check the proxy or ask your network's administrator, then try again."))
    );
    let all = format!("{}{}", text(&output.stdout), text(&output.stderr));
    assert!(!all.contains(PASSWORD), "{all}");
}
