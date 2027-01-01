use super::*;
use crate::setup::{
    install_journal::{bootstrap::FileRecovery, Journal},
    model::AlphaTarget,
};
use cortexkit_test_support::ScratchDir;
use std::{collections::VecDeque, time::Duration};

pub(super) const TARGET: &str = "darwin-arm64";

pub(super) fn inventory(root: &Path) -> Inventory {
    Inventory::load_locked(
        root.join("installer-manifest.json"),
        TARGET,
        "setup test",
        Duration::from_secs(2),
    )
    .unwrap()
}

pub(super) fn restart(root: &Path) -> Inventory {
    let inventory = inventory(root);
    if let Some(journal) = Journal::open(inventory.manifest()).unwrap() {
        journal.recover(&mut FileRecovery).unwrap();
    }
    inventory
}

#[cfg(feature = "test-support")]
pub(super) fn crash_at(root: &Path, test: &str, cut: &str, extra_env: &[(&str, &str)]) {
    let marker = root.join("crash-marker");
    let (_, test) = test.split_once("::").expect("crate-qualified test name");
    let mut child = Command::new(env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture"])
        .env("CK_TEST_INSTALL_CRASH_POINT", cut)
        .env("CK_TEST_INSTALL_CRASH_MARKER", &marker)
        .env("CK_MODULE_STEP_TEST_ROOT", root)
        .env("XDG_DATA_HOME", root.join("data"))
        .env("XDG_RUNTIME_DIR", root.join("run"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .envs(extra_env.iter().copied())
        .spawn()
        .unwrap();
    // A hang guard only: the child must start the whole test binary and run the
    // step up to `cut`, which took over 15 s on a loaded CI runner.
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while !marker.is_file() {
        assert!(
            child.try_wait().unwrap().is_none(),
            "child exited before reaching {cut}"
        );
        if std::time::Instant::now() >= deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("timed out before reaching {cut}");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(fs::read_to_string(&marker).unwrap(), cut);
    child.kill().unwrap();
    assert!(!child.wait().unwrap().success());
    fs::remove_file(marker).unwrap();
}

#[derive(Default)]
struct Fake {
    calls: Vec<(String, Vec<String>)>,
    answers: VecDeque<(i32, &'static str)>,
}

impl CommandRunner for Fake {
    fn run(&mut self, program: &str, args: &[String]) -> Result<runtime::CommandResult, String> {
        self.calls.push((program.into(), args.to_vec()));
        let (exit, stdout) = self.answers.pop_front().expect("scripted command result");
        Ok(runtime::CommandResult {
            success: exit == 0,
            exit_code: Some(exit),
            stdout: stdout.into(),
            stderr: String::new(),
        })
    }
}

#[test]
fn fresh_module_grant_steps_use_only_the_declared_tuples() {
    let mut runner = Fake {
        answers: VecDeque::from(vec![(0, "already granted (no change) reserved:prefrontal read exact:x\n  reaches 1 credential\n"); 25]),
        ..Default::default()
    };
    let mut auth = vault::Auth {
        program: Path::new("ck-auth"),
        runner: &mut runner,
        wait: |_| panic!("unexpected retry"),
    };
    for component in [
        Component::Astrocyte,
        Component::Striatum,
        Component::Broca,
        Component::Cerebellum,
        Component::Plexus,
        Component::Entorhinal,
        Component::Callosum,
        Component::Thalamus,
        Component::Occipital,
        Component::Colliculus,
        Component::Engram,
        Component::Aft,
        Component::Mc,
    ] {
        assert!(!auth.ensure_component(component).unwrap());
    }
    let tuples = [
        ("reserved:astrocyte", "category", "llm-provider", "list"),
        ("reserved:striatum", "category", "llm-provider", "list"),
        ("reserved:striatum", "category", "llm-gateway", "list"),
        ("reserved:striatum", "category", "media-provider", "list"),
        ("reserved:broca", "category", "llm-provider", "read"),
        ("reserved:broca", "category", "llm-gateway", "read"),
        ("reserved:broca", "category", "llm-gateway", "list"),
        ("reserved:broca", "category", "llm-runner", "read"),
        (
            "reserved:cerebellum",
            "category",
            "browser-session",
            "deposit",
        ),
        ("reserved:plexus", "category", "web-search", "read"),
        ("reserved:callosum", "exact", "kem:bus-seal:1", "read"),
        (
            "reserved:callosum",
            "exact",
            "kem:fleet-epoch-wrap:1",
            "read",
        ),
        ("reserved:callosum", "exact", "kem:vault-transfer:1", "read"),
        (
            "reserved:callosum",
            "exact",
            "signing:fleet-record:1",
            "read",
        ),
        ("reserved:callosum", "exact", "signing:msgsig", "read"),
        (
            "reserved:callosum",
            "exact",
            "signing:ck-account-machine:1",
            "read",
        ),
        (
            "reserved:thalamus-harness",
            "category",
            "llm-provider",
            "read",
        ),
        (
            "reserved:thalamus-harness",
            "category",
            "llm-gateway",
            "read",
        ),
        (
            "reserved:thalamus-harness",
            "category",
            "llm-runner",
            "read",
        ),
        ("reserved:colliculus", "category", "media-provider", "read"),
        ("reserved:engram", "exact", "kem:bus-seal:1", "open"),
        ("reserved:aft", "category", "embedding-provider", "list"),
        ("reserved:aft", "category", "embedding-provider", "read"),
        (
            "reserved:magic-context",
            "category",
            "embedding-provider",
            "list",
        ),
        (
            "reserved:magic-context",
            "category",
            "embedding-provider",
            "read",
        ),
    ];
    assert_eq!(runner.calls.len(), tuples.len());
    for ((program, args), (principal, kind, selector, op)) in runner.calls.iter().zip(tuples) {
        assert_eq!(program, "ck-auth");
        assert_eq!(
            *args,
            [
                "grant",
                "--principal",
                principal,
                "--selector-kind",
                kind,
                "--selector",
                selector,
                "--operation",
                op
            ]
        );
    }
}

#[test]
fn prefrontal_mints_only_missing_keys_before_granting_exact_access() {
    const KEYS: &str = r#"{"v":1,"credentials":[{"id":"kem:mac-push:1","state":"active"},{"id":"signing:agent-assertion:1","state":"active"}]}"#;
    for (list, mints) in [(r#"{"v":1,"credentials":[]}"#, true), (KEYS, false)] {
        let mut runner = Fake::default();
        runner.answers.push_back((0, list));
        if mints {
            runner.answers.extend([(0, "minted"); 2]);
        }
        runner
            .answers
            .extend([(0, "already granted (no change)"); 4]);
        let mut auth = vault::Auth {
            program: Path::new("ck-auth"),
            runner: &mut runner,
            wait: |_| panic!("unexpected retry"),
        };
        assert_eq!(auth.ensure_component(Component::Prefrontal).unwrap(), mints);
        assert_eq!(runner.calls[0].1, ["list", "--json"]);
        let grant_calls = if mints {
            assert_eq!(
                runner.calls[1].1,
                ["mint-kem-key", "--id", "kem:mac-push:1"]
            );
            assert_eq!(
                runner.calls[2].1,
                ["mint-signing-key", "--id", "signing:agent-assertion:1"]
            );
            &runner.calls[3..]
        } else {
            &runner.calls[1..]
        };
        assert_eq!(grant_calls.len(), 4);
        for ((_, args), (id, op)) in grant_calls.iter().zip([
            ("kem:mac-push:1", "read"),
            ("kem:mac-push:1", "seal"),
            ("signing:agent-assertion:1", "read"),
            ("signing:agent-assertion:1", "sign"),
        ]) {
            assert_eq!(
                *args,
                [
                    "grant",
                    "--principal",
                    "reserved:prefrontal",
                    "--selector-kind",
                    "exact",
                    "--selector",
                    id,
                    "--operation",
                    op
                ]
            );
        }
    }
}

#[test]
fn module_grant_retries_only_documented_codes_and_reports_uncertain_retry_as_ensured() {
    for (codes, success, last_exit) in [
        (vec![5, 0], true, ""),
        (vec![5, 5], false, "exit 5"),
        (vec![3; 11], false, "exit 3"),
        (vec![4], false, "exit 4"),
        (vec![5, 3], false, "exit 3"),
    ] {
        let mut runner = Fake {
            answers: codes
                .iter()
                .map(|&code| {
                    (
                        code,
                        if code == 0 {
                            "already granted (no change)"
                        } else {
                            ""
                        },
                    )
                })
                .collect(),
            ..Default::default()
        };
        let mut auth = vault::Auth {
            program: Path::new("ck-auth"),
            runner: &mut runner,
            wait: |delay| assert_eq!(delay, Duration::from_secs(2)),
        };
        let result = auth.ensure_component(Component::Astrocyte);
        if success {
            assert_eq!(vault::report(result.unwrap()), "ensured");
        } else {
            let error = result.unwrap_err();
            assert!(
                error.contains(last_exit)
                    && error.contains("reserved:astrocyte, category, llm-provider, list"),
                "{error}"
            );
        }
        assert_eq!(runner.calls.len(), codes.len());
        assert!(runner.calls.windows(2).all(|pair| pair[0] == pair[1]));
    }
}

#[test]
fn native_host_register_runs_everywhere_and_only_macos_looks_for_chrome() {
    let root = ScratchDir::new("native-host-register");
    let mut backend = tests::backend_without_user_manager(&root);
    struct Register(std::sync::Arc<std::sync::atomic::AtomicBool>);
    impl CommandRunner for Register {
        fn run(
            &mut self,
            program: &str,
            args: &[String],
        ) -> Result<runtime::CommandResult, String> {
            assert!(program.ends_with(&components::platform_binary("ck-cerebellum-native-host")));
            assert_eq!(args, ["--register"]);
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(runtime::CommandResult {
                success: true,
                exit_code: Some(0),
                ..Default::default()
            })
        }
    }
    let called = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    backend.runner = Box::new(Register(called.clone()));
    for platform in [RuntimePlatform::Linux, RuntimePlatform::Windows] {
        backend.platform = platform;
        backend
            .apply_module_step(&SetupOperation::RegisterCerebellumNativeHost)
            .unwrap();
        assert!(called.swap(false, std::sync::atomic::Ordering::SeqCst));
    }
    backend.platform = RuntimePlatform::Macos;
    backend
        .apply_module_step(&SetupOperation::RegisterCerebellumNativeHost)
        .unwrap();
    // Registration needs a Chrome that was open once; without it the step succeeds
    // without running the host, so the module still installs.
    assert_eq!(
        called.load(std::sync::atomic::Ordering::SeqCst),
        chrome_here_is_ready()
    );
}

fn chrome_here_is_ready() -> bool {
    let program = "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome";
    module_steps::mac_chrome(Path::new(program), &super::user_home().unwrap())
        == module_steps::MacChrome::Ready
}

/// macOS lets only Chrome create its folder, so before that Setup doesn't try.
#[test]
fn a_mac_registers_only_with_a_chrome_that_was_open_once() {
    let root = ScratchDir::new("mac-chrome");
    let (program, home) = (root.join("Google Chrome"), root.join("home"));
    assert_eq!(
        module_steps::mac_chrome(&program, &home),
        module_steps::MacChrome::Missing
    );
    fs::write(&program, "").unwrap();
    fs::create_dir_all(home.join("Library/Application Support/Google")).unwrap();
    assert_eq!(
        module_steps::mac_chrome(&program, &home),
        module_steps::MacChrome::NeverOpened
    );
    fs::create_dir(home.join("Library/Application Support/Google/Chrome")).unwrap();
    assert_eq!(
        module_steps::mac_chrome(&program, &home),
        module_steps::MacChrome::Ready
    );
}

#[test]
fn a_failed_registration_is_one_sentence_and_no_failure() {
    struct Failing(Result<runtime::CommandResult, String>);
    impl CommandRunner for Failing {
        fn run(&mut self, _: &str, _: &[String]) -> Result<runtime::CommandResult, String> {
            self.0.clone()
        }
    }
    let exit = |code, stderr: &str| {
        Ok(runtime::CommandResult {
            exit_code: Some(code),
            stderr: stderr.into(),
            ..Default::default()
        })
    };
    for (result, reason) in [
        (
            exit(1, "/home/p/.config is a symbolic link\n"),
            "/home/p/.config is a symbolic link",
        ),
        (exit(2, "unknown option\n"), "unknown option"),
        (
            exit(2, ""),
            "ck-cerebellum-native-host --register failed with exit 2",
        ),
        (Err("could not start it".into()), "could not start it"),
    ] {
        assert_eq!(
            module_steps::registration_problem(&result),
            Some(format!("A Fonso can't use your own Chrome yet: {reason}"))
        );
        let root = ScratchDir::new("native-host-register-failed");
        let mut backend = tests::backend_without_user_manager(&root);
        backend.runner = Box::new(Failing(result));
        for platform in [
            RuntimePlatform::Linux,
            RuntimePlatform::Windows,
            RuntimePlatform::Macos,
        ] {
            backend.platform = platform;
            backend
                .apply_module_step(&SetupOperation::RegisterCerebellumNativeHost)
                .unwrap();
        }
    }
    assert_eq!(module_steps::registration_problem(&exit(0, "")), None);
}

#[test]
fn only_the_macos_text_names_macos_permissions() {
    assert_eq!(mac_permissions(false), "");
    assert!(mac_permissions(true).contains("macOS permissions: "));
    let step = SetupOperation::EnsureCerebellumExtension {
        path: "extension-folder".into(),
        url: String::new(),
        sha256: String::new(),
    }
    .to_string();
    assert!(step.contains("extension-folder"), "{step}");
    assert_eq!(step.contains("macOS"), cfg!(target_os = "macos"), "{step}");
}

/// Serve `body` once and return its address.
fn serve_once(body: Vec<u8>) -> String {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/extension.zip", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _ = stream.read(&mut [0; 4096]).unwrap();
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .unwrap();
        stream.write_all(&body).unwrap();
    });
    url
}

#[test]
fn linux_and_windows_set_up_chrome_when_the_release_has_its_parts_and_stay_silent_without() {
    use crate::setup::release_index::{fixture_component, IndexAsset, ReleaseIndex};
    use std::io::Write;

    let component = Component::Cerebellum;
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    zip.start_file("manifest.json", zip::write::SimpleFileOptions::default())
        .unwrap();
    zip.write_all(b"{}").unwrap();
    let zip = zip.finish().unwrap().into_inner();
    let digest = format!("{:x}", <sha2::Sha256 as sha2::Digest>::digest(&zip));
    let asset = |url: &str, sha256: &str| IndexAsset {
        url: url.into(),
        source_url: None,
        sha256: sha256.into(),
        bytes: 1,
        reports: None,
        executable_sha256: None,
    };
    let others = CEREBELLUM_PLATFORMS
        .into_iter()
        .filter(|(platform, _)| *platform != RuntimePlatform::Macos);
    for ((platform, target), listed) in others.flat_map(|other| [(other, true), (other, false)]) {
        let root = ScratchDir::new("setup-chrome-parts");
        let mut backend = cerebellum_backend(&root, platform);
        let mut assets = BTreeMap::from([(
            "ck-cerebellum".to_owned(),
            asset("https://example.invalid/a.zip", &"1".repeat(64)),
        )]);
        if listed {
            assets.insert(
                components::NATIVE_HOST.into(),
                asset("https://example.invalid/b.zip", &"2".repeat(64)),
            );
            assets.insert(
                extension::ASSET.into(),
                asset(&serve_once(zip.clone()), &digest),
            );
        }
        let release = fixture_component(
            "v1.0.0",
            "1.0.0",
            BTreeMap::from([(target.label().into(), assets)]),
        );
        let index = ReleaseIndex {
            schema: 1,
            channel: "alpha".into(),
            generated_at_ms: 0,
            components: BTreeMap::from([(component.label().into(), release)]),
        };
        let mut observed = installed_observation();
        observed.platform = PlatformObservation::Supported(target);
        observed
            .components
            .insert(component, ComponentState::Missing);
        let request = SetupRequest::install(vec![component]);
        backend.observe_module_steps(&request, &index, &mut observed);
        assert_eq!(observed.module_notes.get(&component), None, "{target}");
        // The same plan is what a dry run prints.
        let plan = crate::setup::plan_setup(&observed, &request);
        let rendered = plan.render();
        assert!(plan.is_authorized(), "{target}: {rendered}");
        let position =
            |wanted: fn(&SetupOperation) -> bool| plan.operations.iter().position(wanted);
        let extension_step =
            position(|step| matches!(step, SetupOperation::EnsureCerebellumExtension { .. }));
        let register =
            position(|step| matches!(step, SetupOperation::RegisterCerebellumNativeHost));
        if !listed {
            assert_eq!((extension_step, register), (None, None), "{target}");
            assert!(!rendered.contains("Chrome"), "{target}: {rendered}");
            continue;
        }
        let install = plan
            .operations
            .iter()
            .position(|step| step == &SetupOperation::InstallComponent { component });
        // Chrome is told about the host when both parts are in place.
        assert!(install.is_some() && install < extension_step, "{target}");
        assert!(extension_step < register, "{target}: {rendered}");

        let live = extension::Paths::new(&backend.paths.data_dir).live;
        assert!(rendered.contains(&live.display().to_string()));
        fs::create_dir_all(&backend.paths.data_dir).unwrap();
        backend
            .apply_module_step(&plan.operations[extension_step.unwrap()])
            .unwrap();
        assert!(live.join("manifest.json").is_file(), "{target}");
    }
}

/// An installed module of another release keeps its programs until `ck upgrade`,
/// so there may be no host yet that could register itself.
#[test]
fn a_module_of_another_release_registers_no_native_host() {
    use crate::setup::{
        model::PartialInstall,
        release_index::{fixture_component, IndexAsset, ReleaseIndex},
    };

    let component = Component::Cerebellum;
    for (platform, target) in CEREBELLUM_PLATFORMS {
        for module_matches_release in [true, false] {
            let root = ScratchDir::new("setup-chrome-other-release");
            let mut backend = cerebellum_backend(&root, platform);
            let assets = ["ck-cerebellum", components::NATIVE_HOST].map(|name| {
                let asset = IndexAsset {
                    url: format!("https://example.invalid/{name}.zip"),
                    source_url: None,
                    sha256: "1".repeat(64),
                    bytes: 1,
                    reports: None,
                    executable_sha256: None,
                };
                (name.to_owned(), asset)
            });
            let release = fixture_component(
                "v1.0.0",
                "1.0.0",
                BTreeMap::from([(target.label().into(), assets.into())]),
            );
            let index = ReleaseIndex {
                schema: 1,
                channel: "alpha".into(),
                generated_at_ms: 0,
                components: BTreeMap::from([(component.label().into(), release)]),
            };
            let mut observed = installed_observation();
            observed.platform = PlatformObservation::Supported(target);
            observed.partial_installs.insert(
                component,
                PartialInstall {
                    missing_commands: vec![components::NATIVE_HOST],
                    module_matches_release,
                    module_state: ComponentState::Correct,
                },
            );
            let request = SetupRequest::install(vec![component]);
            backend.observe_module_steps(&request, &index, &mut observed);
            let registers = observed
                .module_steps
                .get(&component)
                .is_some_and(|steps| steps.contains(&SetupOperation::RegisterCerebellumNativeHost));
            assert_eq!(registers, module_matches_release, "{target}");
        }
    }
}

fn cerebellum_backend(root: &ScratchDir, platform: RuntimePlatform) -> SetupBackend {
    let mut backend = tests::backend_without_user_manager(root);
    backend.inventory = inventory(root.path());
    backend.runner = Box::new(Fake::default());
    backend.platform = platform;
    backend
}

fn observe_cerebellum(backend: &mut SetupBackend, target: AlphaTarget) -> SetupObserved {
    let component = Component::Cerebellum;
    let index = backend.artifacts.cloned_index().unwrap();
    let mut observed = installed_observation();
    observed.platform = PlatformObservation::Supported(target);
    observed
        .components
        .insert(component, ComponentState::Missing);
    backend.observe_module_steps(
        &SetupRequest::install(vec![component]),
        &index,
        &mut observed,
    );
    observed
}

const CEREBELLUM_PLATFORMS: [(RuntimePlatform, AlphaTarget); 5] = [
    (RuntimePlatform::Macos, AlphaTarget::DarwinArm64),
    (RuntimePlatform::Linux, AlphaTarget::LinuxX64),
    (RuntimePlatform::Linux, AlphaTarget::LinuxArm64),
    (RuntimePlatform::Windows, AlphaTarget::WindowsX64),
    (RuntimePlatform::Windows, AlphaTarget::WindowsArm64),
];

#[test]
fn cerebellum_writes_automatic_settings_everywhere_and_only_macos_needs_chrome_parts() {
    use crate::setup::install_journal::bootstrap::FileRecovery;
    let component = Component::Cerebellum;
    for (platform, target) in CEREBELLUM_PLATFORMS {
        let root = ScratchDir::new("setup-cerebellum-steps-per-platform");
        let mut backend = cerebellum_backend(&root, platform);
        let path = root.join("cerebellum.jsonc");
        let observed = observe_cerebellum(&mut backend, target);
        // Setup checks nothing about Chrome before writing the settings: the
        // module finds Chrome itself. This release has no Chrome parts, which
        // only macOS requires.
        let mut expected = vec![SetupOperation::GrantComponentVault { component }];
        if platform == RuntimePlatform::Macos {
            expected.push(SetupOperation::RegisterCerebellumNativeHost);
        }
        expected.push(SetupOperation::WriteModuleSettings {
            component,
            path: path.clone(),
        });
        assert_eq!(
            observed.module_steps.get(&component),
            Some(&expected),
            "{target}"
        );
        assert_eq!(observed.module_notes.get(&component), None, "{target}");

        let request = SetupRequest::install(vec![component]);
        let plan = crate::setup::plan_setup(&observed, &request);
        assert!(plan.is_authorized(), "{target}: {}", plan.render());
        for step in [
            SetupOperation::InstallComponent { component },
            SetupOperation::WriteModuleSettings {
                component,
                path: path.clone(),
            },
            SetupOperation::EnableComponent { component },
        ] {
            assert!(plan.operations.contains(&step), "{target}: {step}");
        }
        if platform != RuntimePlatform::Macos {
            assert!(
                !plan.operations.iter().any(|step| matches!(
                    step,
                    SetupOperation::RegisterCerebellumNativeHost
                        | SetupOperation::EnsureCerebellumExtension { .. }
                )),
                "{target}: {}",
                plan.render()
            );
        }
        assert!(
            !plan.render().contains("Google Chrome"),
            "{target}: {}",
            plan.render()
        );

        backend.inventory.start_transaction().unwrap();
        backend
            .apply_module_step(&SetupOperation::WriteModuleSettings {
                component,
                path: path.clone(),
            })
            .unwrap();
        backend
            .inventory
            .commit_transaction(&mut FileRecovery)
            .unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "{\"browser\":{\"mode\":\"automatic\"}}\n",
            "{target}"
        );
        assert!(
            backend.inventory.owns_path("settings-receipt", &path),
            "{target}"
        );
        // The receipt makes the written file setup's own, so the next setup
        // neither rewrites it nor calls it a file someone else left.
        let observed = observe_cerebellum(&mut backend, target);
        assert!(
            !observed.module_steps[&component]
                .iter()
                .any(|step| matches!(step, SetupOperation::WriteModuleSettings { .. })),
            "{target}"
        );
        assert_eq!(observed.module_notes.get(&component), None, "{target}");
    }
}

#[test]
fn cerebellum_leaves_an_existing_settings_file_byte_for_byte_unchanged() {
    use crate::setup::install_journal::bootstrap::FileRecovery;
    let component = Component::Cerebellum;
    let before: &[u8] =
        b"// mine\n{\"browser\":{\"executable_path\":\"/opt/chrome\",\"expected_identity\":\"x\"}}";
    for (platform, target) in CEREBELLUM_PLATFORMS {
        let root = ScratchDir::new("setup-cerebellum-existing-settings");
        let mut backend = cerebellum_backend(&root, platform);
        let path = root.join("cerebellum.jsonc");
        fs::write(&path, before).unwrap();
        let observed = observe_cerebellum(&mut backend, target);
        assert!(
            !observed.module_steps[&component]
                .iter()
                .any(|step| matches!(step, SetupOperation::WriteModuleSettings { .. })),
            "{target}"
        );
        assert_eq!(
            observed.module_notes.get(&component),
            Some(&vec![format!("{} left as it is", path.display())]),
            "{target}"
        );
        // Even a write step that reaches the file after planning keeps it.
        backend.inventory.start_transaction().unwrap();
        backend
            .apply_module_step(&SetupOperation::WriteModuleSettings {
                component,
                path: path.clone(),
            })
            .unwrap();
        backend
            .inventory
            .commit_transaction(&mut FileRecovery)
            .unwrap();
        assert_eq!(fs::read(&path).unwrap(), before, "{target}");
        assert!(
            !backend.inventory.owns_path("settings-receipt", &path),
            "{target}"
        );
    }
}

#[test]
fn remedy_excludes_failed_component_and_dependents_and_keeps_optional_roots() {
    let plan = SetupPlan {
        operations: Vec::new(),
        outcomes: Vec::new(),
        validation: vec![
            Component::Core,
            Component::Claustrum,
            Component::Fusiform,
            Component::Striatum,
            Component::Broca,
            Component::Cingulate,
            Component::Entorhinal,
            Component::Cerebellum,
        ],
        permission_repair: false,
    };
    let error = module_steps::refusal_remedy(&plan, Component::Fusiform, "settings refused");
    assert!(error.ends_with("ck setup --with cerebellum"), "{error}");
    let plan = SetupPlan {
        validation: vec![Component::Core, Component::Fusiform],
        ..plan
    };
    let error = module_steps::refusal_remedy(&plan, Component::Fusiform, "settings refused");
    assert!(
        error.contains("rerun the same ck setup command") && !error.contains("--with"),
        "{error}"
    );
}

fn installed_observation() -> SetupObserved {
    let mut observed = SetupObserved::unconfigured_current_host();
    observed.platform = PlatformObservation::Supported(AlphaTarget::LinuxX64);
    observed.runtime = super::super::model::RuntimeState::Correct;
    observed
        .components
        .values_mut()
        .for_each(|state| *state = ComponentState::Correct);
    observed
}

#[test]
fn new_steps_follow_component_order_and_defer_list_when_vault_bootstrap_is_pending() {
    let root = ScratchDir::new("setup-module-plan-order");
    let mut backend = tests::backend_without_user_manager(&root);
    fs::write(
        &backend.paths.config_path,
        serde_json::json!({"version":1,"storage":{"backend":"sqlite","data_home":root.path()}})
            .to_string(),
    )
    .unwrap();
    backend.runner = Box::new(Fake::default());
    let mut observed = installed_observation();
    for component in [Component::Broca, Component::Fusiform, Component::Cerebellum] {
        observed
            .components
            .insert(component, ComponentState::Missing);
    }
    observed
        .components
        .insert(Component::Claustrum, ComponentState::Configured);
    let request = SetupRequest::install(Vec::new());
    let index = backend.artifacts.cloned_index().unwrap();
    backend.observe_module_steps(&request, &index, &mut observed);
    let plan = crate::setup::plan_setup(&observed, &request);
    let operations = &plan.operations;
    let position =
        |predicate: fn(&SetupOperation) -> bool| operations.iter().position(predicate).unwrap();
    // Fusiform ships its model-store settings, so setup writes no settings
    // file for it: only the install step remains.
    assert!(
        !operations.iter().any(|op| matches!(
            op,
            SetupOperation::WriteModuleSettings {
                component: Component::Fusiform,
                ..
            }
        )),
        "{operations:?}"
    );
    assert!(operations.contains(&SetupOperation::InstallComponent {
        component: Component::Fusiform
    }));
    let key = position(|op| matches!(op, SetupOperation::EnsureBrocaKey { .. }));
    assert_eq!(
        operations[key - 1],
        SetupOperation::ConfigureComponent {
            component: Component::Broca
        }
    );
    assert_eq!(
        operations[key + 1],
        SetupOperation::GrantComponentVault {
            component: Component::Broca
        }
    );
    assert!(operations[key]
        .to_string()
        .contains("reads the vault when this step runs"));
    let vault_enabled = position(|op| {
        matches!(
            op,
            SetupOperation::EnableComponent {
                component: Component::Claustrum
            }
        )
    });
    let broca_enabled = position(|op| {
        matches!(
            op,
            SetupOperation::EnableComponent {
                component: Component::Broca
            }
        )
    });
    assert!(vault_enabled < key && key < broca_enabled);
    assert!(!operations.contains(&SetupOperation::RegisterCerebellumNativeHost));
}

/// Somebody may start again with an empty vault only in a run whose plan gives
/// that vault everything back that setup had put into the old one.
#[test]
fn a_run_that_may_replace_the_vault_plans_everything_that_was_in_it() {
    let bare = SetupRequest::install(Vec::new());
    let one = SetupRequest::install(vec![Component::Claustrum]);
    let mut choose = SetupRequest::install(Vec::new());
    choose.choose = true;
    assert!(crate::setup::renews_vault(&bare));
    assert!(!crate::setup::renews_vault(&one));
    assert!(!crate::setup::renews_vault(&choose));

    // The vault is installed and was locked, or setup is just placing it.
    for vault in [ComponentState::Correct, ComponentState::Missing] {
        for request in [&bare, &one] {
            let root = ScratchDir::new("setup-renews-vault");
            let mut backend = tests::backend_without_user_manager(&root);
            backend.runner = Box::new(Fake {
                answers: VecDeque::from([(0, r#"{"v":1,"credentials":[]}"#)]),
                ..Default::default()
            });
            let mut observed = installed_observation();
            observed.components.insert(Component::Claustrum, vault);
            observed.claustrum_release = Some(("claustrum-v0.5.0".into(), "0.5.0".parse().ok()));
            let index = backend.artifacts.cloned_index().unwrap();
            backend.observe_module_steps(request, &index, &mut observed);
            let plan = crate::setup::plan_setup(&observed, request);
            assert!(plan.is_authorized(), "{}", plan.render());
            let has = |wanted: SetupOperation| plan.operations.contains(&wanted);
            let every_permission = Component::ALL
                .into_iter()
                .filter(|component| !vault::component_grants(*component).is_empty())
                .all(|component| has(SetupOperation::GrantComponentVault { component }));
            let deployment_key = plan
                .operations
                .iter()
                .any(|op| matches!(op, SetupOperation::EnsureBrocaKey { .. }));
            let everything = every_permission
                && deployment_key
                && has(SetupOperation::GrantMessageKeys)
                && has(SetupOperation::ConfigureMessageBus)
                // The recovery key's step follows the vault's.
                && plan.validation.contains(&Component::Claustrum);
            assert_eq!(
                everything,
                crate::setup::renews_vault(request),
                "{vault:?}: {}",
                plan.render()
            );
        }
    }
}

#[cfg(unix)]
const HEALTHY_CK: &[u8] =
    b"#!/bin/sh\nif [ \"$1 $2\" = '--json health' ]; then echo '{\"status\":\"ok\"}'; fi\nexit 0\n";

#[cfg(unix)]
#[test]
fn setup_failing_grant_undoes_only_its_part_and_installs_the_next_one() {
    use crate::setup::{
        components::{component_binaries, host_alpha_target},
        release_index::{fixture_component, IndexAsset, ReleaseIndex},
        test_exec::write_executable,
    };
    use sha2::{Digest, Sha256};
    use std::io::Write;
    fn asset(root: &ScratchDir, name: &str) -> IndexAsset {
        let path = root.join(format!("{name}.zip"));
        let mut zip = zip::ZipWriter::new(fs::File::create(&path).unwrap());
        zip.start_file(name, zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(b"#!/bin/sh\nprintf '1.0.0\\n'\n").unwrap();
        zip.finish().unwrap();
        let bytes = fs::read(&path).unwrap();
        IndexAsset {
            url: format!("file://{}", path.display()),
            source_url: None,
            sha256: format!("{:x}", Sha256::digest(&bytes)),
            bytes: bytes.len() as u64,
            reports: Some("1.0.0".into()),
            executable_sha256: None,
        }
    }
    let root = ScratchDir::new("setup-component-local-refusal");
    let mut backend = tests::backend_without_user_manager(&root);
    backend.inventory = inventory(root.path());
    let broca_file = root.join("broca.jsonc");
    backend
        .inventory
        .persist_retained(
            "broca-key-intent",
            &broca_file,
            Map::from_iter([("deployment_key_id".into(), Value::String("42".into()))]),
        )
        .unwrap();
    fs::create_dir_all(&backend.paths.binary_home).unwrap();
    write_executable(&backend.executable, HEALTHY_CK);
    let mut index = ReleaseIndex {
        schema: 1,
        channel: "alpha".into(),
        generated_at_ms: 0,
        components: BTreeMap::new(),
    };
    // Installing a component fetches the host's program set (Cerebellum on
    // macOS also ships its native-messaging host), so the index publishes
    // exactly that set for the host's target.
    let target = host_alpha_target();
    let installs = [Component::Broca, Component::Cerebellum, Component::Engram];
    for component in installs {
        index.components.insert(
            component.label().into(),
            fixture_component(
                "v1.0.0",
                "1.0.0",
                BTreeMap::from([(
                    target.label().into(),
                    component_binaries(component)
                        .iter()
                        .map(|name| (name.to_string(), asset(&root, name)))
                        .collect(),
                )]),
            ),
        );
    }
    backend.artifacts = ReleaseArtifactSource::from_index(index, target);
    let mut operations = Vec::new();
    for component in installs {
        operations.extend([
            SetupOperation::InstallComponent { component },
            SetupOperation::ConfigureComponent { component },
        ]);
        if component == Component::Broca {
            operations.push(SetupOperation::EnsureBrocaKey {
                path: broca_file.clone(),
                observation: "adopts intent".into(),
            });
        }
        if component != Component::Engram {
            operations.push(SetupOperation::GrantComponentVault { component });
        }
    }
    const KEY_LIST: &str =
        r#"{"v":1,"credentials":[{"id":"opaque:broca-deployment:42","state":"active"}]}"#;
    backend.runner = Box::new(Fake {
        answers: VecDeque::from([
            (0, KEY_LIST),
            (0, "already granted (no change)"),
            (0, "already granted (no change)"),
            (0, "already granted (no change)"),
            (0, "already granted (no change)"),
            (0, "already granted (no change)"),
            (4, ""),
        ]),
        ..Default::default()
    });
    let plan = SetupPlan {
        operations,
        outcomes: Vec::new(),
        validation: installs.to_vec(),
        permission_repair: false,
    };
    // The failed grant should still take back the program, ownership and
    // settings, but it no longer refuses the whole plan or tells the person
    // to select a smaller set on a second run.
    backend.execute_transactions(&plan, false).unwrap();
    assert!(backend.part_install_failed(Component::Cerebellum));
    assert!(backend.paths.binary_home.join("ck-engram").is_file());
    assert!(!broca_file.exists());
    assert!(!backend.inventory.owns_path("settings-receipt", &broca_file));
    assert!(!backend.inventory.owns_path("broca-key-intent", &broca_file));
    let broca = backend.paths.binary_home.join("ck-broca");
    let cerebellum = backend.paths.binary_home.join("ck-cerebellum");
    assert!(broca.is_file());
    assert!(components::owned_binary_paths(&backend.inventory).contains(&broca));
    assert!(!cerebellum.exists());
    assert!(!components::owned_binary_paths(&backend.inventory).contains(&cerebellum));
    let config = fs::read_to_string(&backend.paths.config_path).unwrap();
    assert!(
        config.contains("ck-broca")
            && !config.contains("ck-cerebellum")
            && config.contains("ck-engram"),
        "{config}"
    );
}

#[cfg(unix)]
#[test]
fn second_bare_setup_plans_ensures_but_leaves_files_and_inventory_unchanged() {
    use crate::setup::test_exec::write_executable;
    struct UnchangedVault;
    impl CommandRunner for UnchangedVault {
        fn run(
            &mut self,
            program: &str,
            args: &[String],
        ) -> Result<runtime::CommandResult, String> {
            let stdout = match args[0].as_str() {
                "list" => {
                    assert!(program.ends_with("ck-auth"));
                    r#"{"v":1,"credentials":[{"id":"opaque:broca-deployment:1","state":"active"},{"id":"kem:mac-push:1","state":"active"},{"id":"signing:agent-assertion:1","state":"active"},{"id":"signing:msgsig","state":"active"}]}"#
                }
                "grant" => {
                    assert!(program.ends_with("ck-auth"));
                    "already granted (no change)"
                }
                "--json" => {
                    assert!(program.ends_with("ck"));
                    r#"{"module":{"live":true}}"#
                }
                "--register" => {
                    assert!(program
                        .ends_with(&components::platform_binary("ck-cerebellum-native-host")));
                    ""
                }
                _ => panic!("unexpected command {program} {args:?}"),
            };
            Ok(runtime::CommandResult {
                success: true,
                exit_code: Some(0),
                stdout: stdout.into(),
                stderr: String::new(),
            })
        }
    }
    fn files(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut snapshot = BTreeMap::new();
        for entry in fs::read_dir(root).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                snapshot.extend(files(&path));
            } else {
                snapshot.insert(path.clone(), fs::read(&path).unwrap());
            }
        }
        snapshot
    }
    let root = ScratchDir::new("setup-second-bare-no-disk-change");
    let mut backend = tests::backend_without_user_manager(&root);
    backend.inventory = inventory(root.path());
    backend.platform = RuntimePlatform::Macos;
    backend.runner = Box::new(UnchangedVault);
    fs::create_dir_all(&backend.paths.binary_home).unwrap();
    write_executable(&backend.executable, HEALTHY_CK);
    fs::write(
        &backend.paths.config_path,
        "{\"version\":1,\"modules\":{\"ckbus\":{}}}\n",
    )
    .unwrap();
    let auth = backend.auth_path();
    backend
        .inventory
        .record("managed-binary", &auth, Map::new());
    backend.inventory.start_transaction().unwrap();
    backend.apply(&SetupOperation::ConfigureMessageHub).unwrap();
    // On a Mac whose Chrome was never opened, the first Setup notes that this step is still to do.
    backend
        .apply(&SetupOperation::RegisterCerebellumNativeHost)
        .unwrap();
    for name in ["fusiform.jsonc", "broca.jsonc", "cerebellum.jsonc"] {
        let file = root.join(name);
        assert!(settings::write(&file, b"{}\n", &mut backend.inventory).unwrap());
    }
    let profile = subc_daemon::config_gate::standard::device_profile(&backend.paths.binary_home);
    assert!(settings::write(&profile, b"{}\n", &mut backend.inventory).unwrap());
    backend
        .inventory
        .commit_transaction(&mut FileRecovery)
        .unwrap();
    let before = files(root.path());
    let mut observed = installed_observation();
    observed.platform = PlatformObservation::Supported(AlphaTarget::DarwinArm64);
    let index = backend.artifacts.cloned_index().unwrap();
    let request = SetupRequest::install(Vec::new());
    backend.observe_module_steps(&request, &index, &mut observed);
    let plan = crate::setup::plan_setup(&observed, &request);
    assert!(plan.mutation_count() >= 6);
    let rendered = plan
        .operations
        .iter()
        .filter(|step| step.is_module_ensure())
        .map(ToString::to_string)
        .collect::<Vec<_>>();
    assert_eq!(
        rendered,
        [
            "ensure aft vault grants",
            "ensure mc vault grants",
            "ensure astrocyte vault grants",
            "ensure striatum vault grants",
            "ensure Broca deployment key: found 1 active key; ensures Broca's read grant on each",
            "ensure broca vault grants",
            "ensure cerebellum vault grants",
            "ensure Chrome native messaging with ck-cerebellum-native-host --register",
            "ensure plexus vault grants",
            "ensure callosum vault grants",
            "ensure thalamus vault grants",
            "ensure prefrontal vault grants and their keys",
            "ensure colliculus vault grants",
            "ensure engram vault grants",
        ]
    );
    assert!(!plan.operations.iter().any(|step| matches!(
        step,
        SetupOperation::InstallComponent { .. } | SetupOperation::ConfigureComponent { .. }
    )));
    backend.execute_transactions(&plan, false).unwrap();
    assert!(!backend.component_steps[&Component::Plexus].plexus_maintenance_changed);
    assert_eq!(files(root.path()), before);
}

#[test]
fn observed_broca_refusal_is_left_out_under_bare_setup_but_blocks_an_explicit_pick() {
    use crate::setup::model::PlanOutcome;
    for (listing, named) in [
        (r#"{"v":2,"credentials":[]}"#, "unsupported v=2"),
        (
            r#"{"v":1,"credentials":[{"id":"opaque:broca-deployment:0","state":"active"}]}"#,
            "opaque:broca-deployment:0",
        ),
    ] {
        let root = ScratchDir::new("setup-observable-broca-refusal");
        let mut backend = tests::backend_without_user_manager(&root);
        fs::write(
            &backend.paths.config_path,
            serde_json::json!({"version":1,"storage":{"backend":"sqlite","data_home":root.path()}})
                .to_string(),
        )
        .unwrap();
        let index = backend.artifacts.cloned_index().unwrap();
        backend.runner = Box::new(Fake {
            answers: VecDeque::from([(0, listing), (0, listing)]),
            ..Default::default()
        });
        for explicit in [false, true] {
            let request = SetupRequest::install(if explicit {
                vec![Component::Broca]
            } else {
                Vec::new()
            });
            let mut observed = installed_observation();
            backend.observe_module_steps(&request, &index, &mut observed);
            let plan = crate::setup::plan_setup(&observed, &request);
            assert!(!plan.validation.contains(&Component::Broca));
            assert_eq!(plan.is_authorized(), !explicit);
            assert!(
                plan.outcomes.iter().any(|outcome| match outcome {
                    PlanOutcome::Refusal { reason } => explicit && reason.contains(named),
                    PlanOutcome::LeftOut {
                        component: Component::Broca,
                        reason,
                    } => !explicit && reason.contains(named),
                    _ => false,
                }),
                "{plan:?}"
            );
        }
    }
}

#[test]
fn fresh_mac_extension_plan_precedes_enable_and_owned_old_program_gets_upgrade_hint() {
    use crate::setup::release_index::{fixture_component, IndexAsset, ReleaseIndex};
    let root = ScratchDir::new("setup-extension-release-plan");
    let mut backend = tests::backend_without_user_manager(&root);
    backend.platform = RuntimePlatform::Macos;
    fs::write(root.join("cerebellum.jsonc"), "{}\n").unwrap();
    let component = Component::Cerebellum;
    let request = SetupRequest::install(vec![component]);
    let asset = |digit: char| IndexAsset {
        url: "https://example.invalid/release.zip".into(),
        source_url: None,
        sha256: digit.to_string().repeat(64),
        bytes: 1,
        reports: None,
        executable_sha256: None,
    };
    let index = ReleaseIndex {
        schema: 1,
        channel: "alpha".into(),
        generated_at_ms: 0,
        components: BTreeMap::from([(
            component.label().into(),
            fixture_component(
                "v1.0.0",
                "1.0.0",
                BTreeMap::from([(
                    "darwin-arm64".into(),
                    BTreeMap::from([
                        ("ck-cerebellum".into(), asset('1')),
                        (extension::ASSET.into(), asset('2')),
                    ]),
                )]),
            ),
        )]),
    };
    let mut observed = installed_observation();
    observed.platform = PlatformObservation::Supported(AlphaTarget::DarwinArm64);
    observed
        .components
        .insert(component, ComponentState::Missing);
    backend.observe_module_steps(&request, &index, &mut observed);
    let plan = crate::setup::plan_setup(&observed, &request);
    let ext = plan
        .operations
        .iter()
        .position(|step| matches!(step, SetupOperation::EnsureCerebellumExtension { .. }))
        .unwrap();
    let enable = plan
        .operations
        .iter()
        .position(|step| step == &SetupOperation::EnableComponent { component })
        .unwrap();
    assert_eq!(
        plan.operations[ext - 3],
        SetupOperation::ConfigureComponent { component }
    );
    assert_eq!(
        plan.operations[ext - 2],
        SetupOperation::GrantComponentVault { component }
    );
    assert_eq!(
        plan.operations[ext - 1],
        SetupOperation::RegisterCerebellumNativeHost
    );
    assert!(ext < enable);
    assert!(plan.operations[ext]
        .to_string()
        .contains("chrome://extensions"));
    assert!(!plan
        .outcomes
        .iter()
        .any(|outcome| outcome.to_string().contains("refresh the Chrome extension")));
    assert!(!extension::Paths::new(&backend.paths.data_dir).live.exists());

    let mut observed = installed_observation();
    observed.platform = PlatformObservation::Supported(AlphaTarget::DarwinArm64);
    let program = backend.paths.binary_home.join("ck-cerebellum");
    fs::create_dir_all(&backend.paths.binary_home).unwrap();
    fs::write(&program, b"earlier release").unwrap();
    backend.inventory.record(
        "managed-binary",
        &program,
        Map::from_iter([("archive_sha256".into(), Value::String("3".repeat(64)))]),
    );
    backend.observe_module_steps(&request, &index, &mut observed);
    let plan = crate::setup::plan_setup(&observed, &request);
    assert!(!plan
        .operations
        .iter()
        .any(|step| matches!(step, SetupOperation::EnsureCerebellumExtension { .. })));
    assert!(plan.outcomes.iter().any(|outcome| outcome
        .to_string()
        .contains("run ck upgrade, then ck setup, to refresh the Chrome extension")));
}
