//! Setup saves the proxy of its terminal, or else the computer's fixed one, for the
//! parts that the service starts. The
//! release list and its programs are on this computer and always go direct.

use std::process::Stdio;

use super::{stand_in_proxy::VARIABLES, *};

const PROXY: &str = "http://proxy.test:8080";
const SAID: &str = "CortexKit's parts use the proxy http://proxy.test:8080, as this terminal does.";

struct Rig {
    fixture: SetupFixture,
    index: SignedIndex,
}

impl Rig {
    /// `works` tells whether the program of the part that Setup adds is the right one.
    fn new(name: &str, works: bool) -> Self {
        let fixture = SetupFixture::installed(name);
        set_setup_managed_modes(&fixture);
        let mc = fixture_archive(fixture._root.path(), "ck-mc", "ck-mc-alpha.22464bf2", 0);
        let index = serve_signed_index(|base| {
            let (mut document, assets) = setup_index(base, Some(&mc));
            if !works {
                document["components"]["mc"]["assets"][host_target()]["ck-mc"]["sha256"] =
                    json!("0".repeat(64));
            }
            (document, assets)
        });
        Self { fixture, index }
    }

    fn settings(&self) -> PathBuf {
        self.fixture.config_home.join("cortexkit/daemon.jsonc")
    }

    fn proxy(&self) -> Value {
        match fs::read_to_string(self.settings()) {
            Ok(text) => {
                let text = subc_jsonc::jsonc_to_json(&text).unwrap();
                serde_json::from_str::<Value>(&text).unwrap()["proxy"].clone()
            }
            Err(_) => Value::Null,
        }
    }

    /// Everything that Setup said, in one line.
    fn setup(&self, args: &[&str], variables: &[(&str, &str)]) -> (bool, String) {
        let mut command = self.fixture.command(&self.index, args);
        for name in VARIABLES {
            command.env_remove(name);
        }
        let output = command
            .envs(variables.iter().copied())
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let said = format!("{}{}", text(&output.stdout), text(&output.stderr));
        assert!(!said.contains("tr0ub4dor"), "{said}");
        let said = said.split_whitespace().collect::<Vec<_>>().join(" ");
        (output.status.success(), said)
    }
}

const ADD: &[&str] = &["setup", "mc", "--yes", "--first-computer"];

#[test]
fn setup_saves_the_proxy_of_its_terminal_once() {
    let rig = Rig::new("setup-saves-proxy", true);
    let variables = [
        ("HTTPS_PROXY", PROXY),
        ("NO_PROXY", "localhost,intranet.test, 10.0.0.0/8,*.test"),
    ];
    let (went_well, said) = rig.setup(ADD, &variables);
    assert!(went_well, "{said}");
    assert_eq!(said.matches(SAID).count(), 1, "{said}");
    let saved = json!({"address": PROXY, "direct": ["intranet.test", "10.0.0.0/8"]});
    assert_eq!(rig.proxy(), saved);

    // Another one in the terminal doesn't replace it.
    let (went_well, said) = rig.setup(ADD, &[("HTTPS_PROXY", "http://other.test:1")]);
    assert!(went_well, "{said}");
    assert!(!said.contains("CortexKit's parts use the proxy"), "{said}");
    assert_eq!(rig.proxy(), saved);
}

#[test]
fn setup_with_nothing_else_to_do_saves_the_proxy_too() {
    let rig = Rig::new("setup-saves-only-proxy", true);
    let (went_well, said) = rig.setup(ADD, &[]);
    assert!(went_well, "{said}");
    assert_eq!(rig.proxy(), Value::Null);
    let (went_well, said) = rig.setup(ADD, &[("ALL_PROXY", "socks5h://proxy.test:1080")]);
    assert!(went_well, "{said}");
    assert!(
        said.contains("use the proxy socks5://proxy.test:1080"),
        "{said}"
    );
    assert_eq!(rig.proxy()["address"], "socks5://proxy.test:1080");
}

#[test]
fn setup_saves_the_proxy_even_when_an_optional_part_fails() {
    let rig = Rig::new("setup-optional-failure-with-proxy", false);
    let mine = "{\n  // Mine.\n  \"question_details\": true\n}\n";
    fs::write(rig.settings(), mine).unwrap();
    let (went_well, said) = rig.setup(ADD, &[("HTTPS_PROXY", PROXY)]);
    assert!(went_well, "{said}");
    assert!(
        said.contains("Context and Memory Manager isn't installed."),
        "{said}"
    );
    assert!(said.contains(SAID), "{said}");
    assert_eq!(rig.proxy()["address"], PROXY);
    assert!(fs::read_to_string(rig.settings())
        .unwrap()
        .contains("// Mine."));
}

#[test]
fn setup_saves_no_sign_in() {
    let rig = Rig::new("setup-proxy-sign-in", true);
    let sign_in = ("HTTPS_PROXY", "http://me:tr0ub4dor@proxy.test:8080");
    let (went_well, said) = rig.setup(ADD, &[sign_in]);
    assert!(went_well, "{said}");
    let sentence = "The proxy needs a name and password, and CortexKit doesn't save those. Its parts go online only if the service gets HTTPS_PROXY, too.";
    assert_eq!(said.matches(sentence).count(), 1, "{said}");
    assert!(!rig.settings().exists());
}

/// Not every part reads the network settings of macOS and Windows by itself.
#[test]
fn setup_saves_the_fixed_proxy_of_the_computer() {
    let rig = Rig::new("setup-computers-proxy", true);
    let variables = [
        ("HTTPS_PROXY", PROXY),
        ("NO_PROXY", "intranet.test"),
        ("CK_TEST_COMPUTER_PROXY", "1"),
    ];
    let (went_well, said) = rig.setup(ADD, &variables);
    assert!(went_well, "{said}");
    let sentence = "CortexKit's parts use the proxy http://proxy.test:8080, as this computer does.";
    assert_eq!(said.matches(sentence).count(), 1, "{said}");
    assert_eq!(
        rig.proxy(),
        json!({"address": PROXY, "direct": ["intranet.test"]})
    );
}

#[test]
fn setup_says_that_a_script_for_the_proxy_does_not_count() {
    let rig = Rig::new("setup-proxy-script", true);
    let script = ("CK_TEST_PROXY_SCRIPT", "1");
    let (went_well, said) = rig.setup(ADD, &[script]);
    assert!(went_well, "{said}");
    let sentence =
        "This computer uses a script to choose its proxy, and CortexKit can't use that yet.";
    assert_eq!(said.matches(sentence).count(), 1, "{said}");
    assert!(!rig.settings().exists());

    // The terminal's own proxy wins, and then nobody needs the script.
    let (went_well, said) = rig.setup(ADD, &[script, ("HTTPS_PROXY", PROXY)]);
    assert!(went_well, "{said}");
    assert!(!said.contains("uses a script"), "{said}");
    assert_eq!(rig.proxy()["address"], PROXY);
}
