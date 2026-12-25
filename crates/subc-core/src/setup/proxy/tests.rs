//! Each test runs itself once more as a child, with the variables of its case, so
//! that the variables of the test process stay as they are. The child sends one
//! request and prints what came of it.

use std::{
    fs,
    net::SocketAddr,
    path::Path,
    process::Command,
    time::{Duration, Instant},
};

use cortexkit_test_support::ScratchDir;
use ureq::{
    config::Config,
    http::Uri,
    unversioned::{
        resolver::{ResolvedSocketAddrs, Resolver},
        transport::NextTimeout,
    },
    Agent,
};

use super::*;
use crate::setup::{internet, release_index};
use stand_in_proxy::{
    nobody, PlainServer, Proxy as StandIn, StandInProxy, NONSENSE, REFUSED, VARIABLES,
    WANTS_SIGN_IN, WANTS_WINDOWS_SIGN_IN,
};

#[path = "../../../tests/common/stand_in_proxy/mod.rs"]
mod stand_in_proxy;

const URL: &str = "CK_PROXY_TEST_URL";
const HOW: &str = "CK_PROXY_TEST_HOW";
const SERVER: &str = "CK_PROXY_TEST_SERVER";
const ANSWER: &str = "ANSWER: ";
const PASSWORD: &str = "tr0ub4dor";

/// The two ways of `ck` to the internet: its own requests, and the system's program.
const OWN: &str = "own";
const PROGRAM: &str = "program";

/// One request in a child, and what the child left behind.
struct Request {
    how: &'static str,
    url: String,
    /// Where every name leads in the child, except behind a proxy. So a request
    /// around the proxy arrives there and is counted.
    server: SocketAddr,
    variables: Vec<(&'static str, String)>,
    /// The service's settings file.
    settings: Option<serde_json::Value>,
}

struct Outcome {
    /// `ok`, or the error's text.
    text: String,
    /// The arguments of the download program. Only known on macOS and Linux.
    arguments: String,
    took: Duration,
}

impl Request {
    fn new(how: &'static str, server: &PlainServer) -> Self {
        let port = server.address.port();
        Self {
            how,
            url: format!("http://files.test:{port}/file"),
            server: server.address,
            variables: Vec::new(),
            settings: None,
        }
    }

    fn with_setting(mut self, address: &str, direct: &[&str]) -> Self {
        let proxy = serde_json::json!({"address": address, "direct": direct});
        self.settings = Some(serde_json::json!({"proxy": proxy}));
        self
    }

    fn with(mut self, name: &'static str, value: impl Into<String>) -> Self {
        self.variables.push((name, value.into()));
        self
    }

    fn send(self) -> Outcome {
        let folder = ScratchDir::new("ck-proxy");
        let mut child = Command::new(env::current_exe().unwrap());
        child
            .args([
                "--exact",
                "setup::proxy::tests::the_child_sends_one_request",
                "--nocapture",
            ])
            .env(URL, &self.url)
            .env(HOW, self.how)
            .env(SERVER, self.server.to_string());
        for name in VARIABLES {
            child.env_remove(name);
        }
        // Never the settings of the person who runs the tests.
        let config = folder.path().join("config");
        if let Some(settings) = &self.settings {
            fs::create_dir_all(config.join("cortexkit")).unwrap();
            let file = config.join("cortexkit/daemon.jsonc");
            fs::write(file, settings.to_string()).unwrap();
        }
        child
            .env("XDG_CONFIG_HOME", &config)
            .env_remove(FROM_SETTING);
        child.envs(self.variables);
        if cfg!(unix) {
            watch_curl(&mut child, folder.path(), self.server);
        }
        let start = Instant::now();
        let output = child.output().unwrap();
        let took = start.elapsed();
        let said = String::from_utf8_lossy(&output.stdout).into_owned();
        let text = said
            .split_once(ANSWER)
            .and_then(|(_, rest)| rest.split_once("\nEND\n"))
            .unwrap_or_else(|| panic!("{output:?}"))
            .0
            .to_owned();
        let everything = format!("{said}{}", String::from_utf8_lossy(&output.stderr));
        assert!(!everything.contains(PASSWORD), "{everything}");
        Outcome {
            text,
            arguments: fs::read_to_string(folder.path().join("arguments")).unwrap_or_default(),
            took,
        }
    }
}

/// Puts a program before the real `curl` that writes down its arguments, and lets
/// `curl` find every name of the tests at `server`.
fn watch_curl(child: &mut Command, folder: &Path, server: SocketAddr) {
    let real = ["/usr/bin/curl", "/bin/curl"]
        .into_iter()
        .find(|path| Path::new(path).is_file())
        .unwrap();
    let watcher = folder.join("curl");
    fs::write(
        &watcher,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" >> '{}'\nexec {real} \"$@\"\n",
            folder.join("arguments").display()
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&watcher, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let port = server.port();
    fs::write(
        folder.join(".curlrc"),
        format!("resolve = files.test:{port}:127.0.0.1\nresolve = direct.test:{port}:127.0.0.1\n"),
    )
    .unwrap();
    let mut paths = vec![folder.to_path_buf()];
    paths.extend(env::split_paths(&env::var_os("PATH").unwrap()));
    child
        .env("PATH", env::join_paths(paths).unwrap())
        .env("CURL_HOME", folder);
}

/// Every name leads to one server.
#[derive(Debug)]
struct Names(SocketAddr);

impl Resolver for Names {
    fn resolve(
        &self,
        uri: &Uri,
        _: &Config,
        _: NextTimeout,
    ) -> Result<ResolvedSocketAddrs, ureq::Error> {
        let mut addresses = self.empty();
        // A proxy in these tests is an address, not a name.
        let written = format!("{}:{}", uri.host().unwrap(), uri.port_u16().unwrap());
        addresses.push(written.parse().unwrap_or(self.0));
        Ok(addresses)
    }
}

#[test]
fn the_child_sends_one_request() {
    let Ok(url) = env::var(URL) else {
        return;
    };
    // `ck` does it before its first thread starts. This child runs one test alone.
    take_over_setting();
    let answer = if env::var(HOW).unwrap() == OWN {
        let config = Agent::config_builder()
            .proxy(None)
            .timeout_global(Some(Duration::from_secs(3)))
            .tls_config(internet::tls_config(ureq::tls::RootCerts::WebPki))
            .build();
        let names = Names(env::var(SERVER).unwrap().parse().unwrap());
        internet::agent_with_names(config, names)
            .get(&url)
            .call()
            .map(drop)
            .map_err(|error| error.to_string())
    } else {
        let folder = ScratchDir::new("ck-proxy-download");
        let file = folder.path().join("file");
        fs::write(&file, "").unwrap();
        release_index::download(&url, &file).map(|()| {
            assert_eq!(fs::read_to_string(&file).unwrap(), "ok");
        })
    };
    println!(
        "{ANSWER}{}\nEND\n",
        answer.err().unwrap_or_else(|| "ok".to_owned())
    );
}

#[test]
fn a_request_goes_to_the_proxy_with_its_sign_in_and_not_to_the_server() {
    for how in [OWN, PROGRAM] {
        let server = PlainServer::ok();
        let proxy = StandInProxy::start(StandIn::LeadTo(server.address));
        let request = Request::new(how, &server).with(
            "HTTP_PROXY",
            format!("http://some%40body:{PASSWORD}%25@{}", proxy.place),
        );
        let outcome = request.send();
        assert_eq!(outcome.text, "ok", "{how}");
        let seen = proxy.seen();
        // PowerShell first asks without the sign-in only if the proxy wants one.
        if !(cfg!(windows) && how == PROGRAM) {
            let [head] = &seen[..] else {
                panic!("{how}: {seen:?}");
            };
            // some@body:tr0ub4dor%
            assert!(
                head.contains("Basic c29tZUBib2R5OnRyMHViNGRvciU="),
                "{how}: {head}"
            );
        }
        assert!(seen[0].contains("files.test"), "{how}: {seen:?}");
        assert_eq!(
            server.requests(),
            1,
            "{how}: one request came through the proxy"
        );
        assert!(
            !outcome.arguments.contains(PASSWORD),
            "{}",
            outcome.arguments
        );
        if cfg!(unix) && how == PROGRAM {
            assert!(
                outcome.arguments.ends_with("--config\n-\n"),
                "{}",
                outcome.arguments
            );
        }
    }
}

#[test]
fn a_proxy_that_does_not_answer_ends_the_request_and_is_named() {
    for how in [OWN, PROGRAM] {
        let server = PlainServer::ok();
        let place = nobody();
        for (variable, computer, from) in [
            ("HTTP_PROXY", false, "HTTP_PROXY"),
            ("ALL_PROXY", false, "ALL_PROXY"),
            ("HTTP_PROXY", true, "this computer's network settings"),
        ] {
            if cfg!(windows) && computer && how == PROGRAM {
                // PowerShell reads the real settings of Windows by itself.
                continue;
            }
            let mut request = Request::new(how, &server)
                .with(variable, format!("http://somebody:{PASSWORD}@{place}"));
            if computer {
                request = request.with("CK_TEST_COMPUTER_PROXY", "1");
            }
            let text = request.send().text;
            assert_eq!(
                named_in(&text),
                Some(format!("The proxy http://{place} from {from} didn't answer.").as_str()),
                "{how}: {text}"
            );
            assert_eq!(server.requests(), 0, "{how}: {text}");
        }
    }
}

#[test]
fn a_silent_proxy_is_named_in_time() {
    let server = PlainServer::ok();
    let proxy = StandInProxy::start(StandIn::Silent);
    let outcome = Request::new(OWN, &server)
        .with("HTTP_PROXY", &proxy.place)
        .send();
    assert!(
        named_in(&outcome.text).is_some_and(|said| said.ends_with("didn't answer.")),
        "{}",
        outcome.text
    );
    assert!(outcome.took < Duration::from_secs(20), "{:?}", outcome.took);
    assert_eq!(server.requests(), 0);
}

#[test]
fn what_a_proxy_answers_is_told_apart() {
    for how in [OWN, PROGRAM] {
        for (proxy, sign_in, what) in [
            (REFUSED, "", "refused the connection (status 403)."),
            (WANTS_SIGN_IN, "", "wants a sign-in."),
            (
                WANTS_SIGN_IN,
                "somebody:tr0ub4dor@",
                "didn't accept the name and password.",
            ),
            (
                WANTS_WINDOWS_SIGN_IN,
                "",
                "wants a sign-in that CortexKit doesn't have, such as the one of Windows.",
            ),
            (
                NONSENSE,
                "",
                "gave an answer that CortexKit doesn't understand.",
            ),
        ] {
            let server = PlainServer::ok();
            let proxy = StandInProxy::start(proxy);
            let text = Request::new(how, &server)
                .with("HTTP_PROXY", format!("http://{sign_in}{}", proxy.place))
                .send()
                .text;
            assert_eq!(
                named_in(&text),
                Some(format!("The proxy http://{} from HTTP_PROXY {what}", proxy.place).as_str()),
                "{how}: {text}"
            );
            assert_eq!(server.requests(), 0, "{how}: {text}");
        }
    }
}

#[test]
fn an_encrypted_download_asks_the_proxy_for_a_tunnel() {
    let server = PlainServer::ok();
    let proxy = StandInProxy::start(REFUSED);
    let mut request = Request::new(PROGRAM, &server).with("HTTPS_PROXY", &proxy.place);
    request.url = format!("https://files.test:{}/file", server.address.port());
    let text = request.send().text;
    assert!(text.contains("from HTTPS_PROXY refused"), "{text}");
    let tunnel = format!("CONNECT files.test:{} HTTP/1.1", server.address.port());
    let seen = proxy.seen();
    assert!(
        seen.iter().all(|head| head.starts_with(&tunnel)),
        "{seen:?}"
    );
    // The download itself, and the question why it failed.
    assert!(seen.len() >= 2, "{seen:?}");
    assert_eq!(server.requests(), 0);
}

#[test]
fn a_socks5_proxy_resolves_the_names() {
    for how in [OWN, PROGRAM] {
        for scheme in ["socks5", "socks5h"] {
            let server = PlainServer::ok();
            let proxy = StandInProxy::start(StandIn::LeadTo(server.address));
            let text = Request::new(how, &server)
                .with("ALL_PROXY", format!("{scheme}://{}", proxy.place))
                .send()
                .text;
            if cfg!(windows) && how == PROGRAM {
                assert!(
                    text.contains("can't be used for downloads on Windows"),
                    "{text}"
                );
                assert_eq!((proxy.seen().len(), server.requests()), (0, 0));
                continue;
            }
            assert_eq!(text, "ok", "{how}");
            let name = format!("SOCKS5 files.test:{}", server.address.port());
            assert_eq!(proxy.seen(), [name], "{how}");
        }
    }
}

#[test]
fn a_proxy_of_another_kind_ends_the_request() {
    for how in [OWN, PROGRAM] {
        for proxy in ["socks4://127.0.0.1:9", "http://127.0.0.1:port", "https://"] {
            let server = PlainServer::ok();
            let text = Request::new(how, &server)
                .with("HTTP_PROXY", proxy)
                .send()
                .text;
            assert!(named_in(&text).is_some(), "{how} {proxy}: {text}");
            assert_eq!(server.requests(), 0, "{how} {proxy}: {text}");
        }
    }
}

#[test]
fn this_computer_goes_direct_while_a_proxy_is_set() {
    for how in [OWN, PROGRAM] {
        for computer in [false, true] {
            let server = PlainServer::ok();
            let proxy = StandInProxy::start(REFUSED);
            let mut request = Request::new(how, &server)
                .with("ALL_PROXY", &proxy.place)
                .with("http_proxy", &proxy.place);
            request.url = format!("http://{}/file", server.address);
            if computer {
                request = request.with("CK_TEST_COMPUTER_PROXY", "1");
            }
            assert_eq!(request.send().text, "ok", "{how}");
            assert_eq!(proxy.seen(), [""; 0], "{how}");
        }
    }
}

#[test]
fn private_addresses_go_direct_while_a_proxy_is_set() {
    const CHILD: &str = "CK_PROXY_TEST_PRIVATE";
    if env::var_os(CHILD).is_none() {
        let mut child = Command::new(env::current_exe().unwrap());
        child
            .args([
                "--exact",
                "setup::proxy::tests::private_addresses_go_direct_while_a_proxy_is_set",
            ])
            .env(CHILD, "1");
        for name in VARIABLES {
            child.env_remove(name);
        }
        let output = child
            .env("ALL_PROXY", "http://proxy.test:8080")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        return;
    }
    for host in [
        "127.0.0.1",
        "[::1]",
        "10.1.2.3",
        "172.16.0.1",
        "192.168.1.1",
    ] {
        assert!(for_target("https", host, 443).is_none(), "{host}");
        // The programs are told so, too. Only a redirect elsewhere takes the proxy.
        let told = HandOver::of(&format!("https://{host}/file")).unwrap();
        let bare = host.trim_matches(['[', ']']);
        assert_eq!(told.direct.as_deref(), Some(bare));
        assert!(told
            .for_curl()
            .unwrap()
            .contains(&format!("noproxy = \"{bare}\"")));
        let powershell = told.for_powershell().unwrap();
        assert!(powershell.contains(&("CK_PROXY_NOT_FOR", bare.to_owned())));
    }
    assert!(for_target("https", "files.test", 443).is_some());
}

/// Two servers behind one proxy, and an exception for the second.
#[test]
fn a_redirect_to_another_server_gets_the_way_of_that_server() {
    for how in [OWN, PROGRAM] {
        if cfg!(windows) && how == PROGRAM {
            // PowerShell can't be told where the names of the test lead.
            continue;
        }
        let last = PlainServer::ok();
        let port = last.address.port();
        let first = PlainServer::redirecting_to(&format!("http://direct.test:{port}/file"));
        let proxy = StandInProxy::start(StandIn::LeadTo(first.address));
        let mut request = Request::new(how, &last)
            .with("HTTP_PROXY", &proxy.place)
            .with("NO_PROXY", "direct.test");
        request.url = format!("http://files.test:{port}/file");
        assert_eq!(request.send().text, "ok", "{how}");
        assert_eq!(proxy.seen().len(), 1, "{how}: {:?}", proxy.seen());
        assert_eq!((first.requests(), last.requests()), (1, 1), "{how}");
    }
}

#[test]
fn without_a_proxy_curl_is_told_nothing() {
    let server = PlainServer::ok();
    let mut request = Request::new(PROGRAM, &server);
    request.url = format!("http://{}/file", server.address);
    let outcome = request.send();
    assert_eq!(outcome.text, "ok");
    assert!(
        !outcome.arguments.contains("--config"),
        "{}",
        outcome.arguments
    );
}

#[test]
fn the_sentence_is_found_in_a_longer_text() {
    let sentence = "The proxy http://proxy.example:8080 from HTTPS_PROXY didn't answer.";
    for text in [
        sentence.to_owned(),
        format!("could not download https://a.example/b.zip: {sentence} curl: (7) no. Really"),
        format!("other: {sentence}\nmore. text"),
    ] {
        assert_eq!(named_in(&text), Some(sentence), "{text}");
    }
    assert_eq!(
        named_in("curl: (7) Failed to connect to proxy.example port 80"),
        None
    );
}

#[test]
fn curl_settings_keep_a_value_in_its_quotes() {
    assert_eq!(quoted("a\"\nurl = \"b\\"), r#""a\"url = \"b\\""#);
}

#[test]
fn children_get_the_proxy_of_the_settings_as_variables() {
    const CHILD: &str = "CK_PROXY_TEST_CHILDREN";
    let Some(case) = env::var_os(CHILD) else {
        for (case, variables) in [
            (
                "settings",
                &[("CK_TEST_COMPUTER_PROXY", "1"), ("NO_PROXY", "a.test")][..],
            ),
            ("variable", &[]),
        ] {
            let mut child = Command::new(env::current_exe().unwrap());
            child.args([
                "--exact",
                "setup::proxy::tests::children_get_the_proxy_of_the_settings_as_variables",
            ]);
            for name in VARIABLES {
                child.env_remove(name);
            }
            let output = child
                .env(CHILD, case)
                .env("ALL_PROXY", "http://proxy.test:8080")
                .envs(variables.iter().copied())
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
        }
        return;
    };
    let variables = variables_for_children();
    if case == "settings" {
        let proxy = "http://proxy.test:8080".to_owned();
        assert_eq!(
            variables,
            [
                ("HTTPS_PROXY", proxy.clone()),
                ("HTTP_PROXY", proxy),
                ("NO_PROXY", "a.test,localhost,127.0.0.1,::1".to_owned()),
            ]
        );
    } else {
        // They read the variable by themselves.
        assert_eq!(variables, []);
    }
}

/// A variable of the terminal counts first, then CortexKit's setting, then the
/// settings of the computer.
#[test]
fn the_setting_counts_after_a_variable_and_before_the_computer() {
    for how in [OWN, PROGRAM] {
        let server = PlainServer::ok();
        let (setting, other) = (
            StandInProxy::start(StandIn::LeadTo(server.address)),
            StandInProxy::start(StandIn::LeadTo(server.address)),
        );
        let address = format!("http://{}", setting.place);
        let request = || Request::new(how, &server).with_setting(&address, &[]);
        let seen = || (setting.seen().len(), other.seen().len());

        assert_eq!(request().send().text, "ok", "{how}");
        assert_eq!(seen(), (1, 0), "{how}: alone");
        let computer = request()
            .with("HTTP_PROXY", &other.place)
            .with("CK_TEST_COMPUTER_PROXY", "1");
        assert_eq!(computer.send().text, "ok", "{how}");
        assert_eq!(seen(), (2, 0), "{how}: before the computer's settings");
        for variable in ["HTTP_PROXY", "http_proxy", "ALL_PROXY"] {
            let before = other.seen().len();
            let terminal = request().with(variable, &other.place);
            assert_eq!(terminal.send().text, "ok", "{how}");
            assert_eq!(seen(), (2, before + 1), "{how}: after {variable}");
        }
    }
}

#[test]
fn a_failure_of_the_setting_names_cortexkits_settings() {
    for how in [OWN, PROGRAM] {
        let server = PlainServer::ok();
        let place = nobody();
        let text = Request::new(how, &server)
            .with_setting(&format!("http://{place}"), &[])
            .send()
            .text;
        assert_eq!(
            named_in(&text),
            Some(
                format!("The proxy http://{place} from CortexKit's settings didn't answer.")
                    .as_str()
            ),
            "{how}: {text}"
        );
        assert_eq!(server.requests(), 0, "{how}: nothing goes around it");
    }
}

#[test]
fn the_exceptions_of_the_setting_and_of_the_terminal_go_direct() {
    for how in [OWN, PROGRAM] {
        if cfg!(windows) && how == PROGRAM {
            // PowerShell can't be told where a test's name leads.
            continue;
        }
        for (direct, no_proxy) in [(&["files.test"][..], ""), (&[], "files.test")] {
            let server = PlainServer::ok();
            let proxy = StandInProxy::start(REFUSED);
            let request = Request::new(how, &server)
                .with_setting(&format!("http://{}", proxy.place), direct)
                .with("NO_PROXY", no_proxy);
            assert_eq!(request.send().text, "ok", "{how}");
            assert_eq!((proxy.seen().len(), server.requests()), (0, 1), "{how}");
        }
    }
}

#[test]
fn a_setting_that_cannot_be_used_counts_as_none() {
    let server = PlainServer::ok();
    let proxy = StandInProxy::start(REFUSED);
    let request = Request::new(OWN, &server)
        .with_setting(&format!("http://somebody:{PASSWORD}@{}", proxy.place), &[]);
    assert_eq!(request.send().text, "ok");
    assert!(proxy.seen().is_empty());
}
